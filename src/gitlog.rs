//! Git data access: parses `git log` output, queries file sizes and runs the
//! git commands behind the commit, push and rebase windows. Tested by the
//! integration tests in `tests/` (no tests inside this file).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

const SEP: char = '\x1f'; // unit separator inside one record
const MARK: char = '\x01'; // start-of-record marker

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Clone)]
pub struct FileStat {
    pub name: String,
    /// None for binary files
    pub added: Option<i64>,
    /// None for binary files
    pub deleted: Option<i64>,
    pub action: Action,
}

#[derive(Clone)]
pub struct Commit {
    /// Abbreviated hash, as shown in the commit list
    pub hash: String,
    /// Full 40-char hash
    pub full_hash: String,
    /// Names of local/remote branches whose tip is this commit (empty for
    /// commits that are not at the tip of any branch)
    pub branches: Vec<String>,
    pub subject: String,
    pub message: String,
    pub author: String,
    pub committer: String,
    /// Author unix timestamp; localized in the UI (see `i18n::format_timestamp`).
    pub timestamp: i64,
    /// Committer unix timestamp; differs from `timestamp` when the commit was
    /// amended, rebased or produced by a bot (marked with `*` in the list).
    pub committer_timestamp: i64,
    pub files: Vec<FileStat>,
}

fn git(repo: &Path, args: &[&str]) -> std::io::Result<std::process::Child> {
    let mut cmd = Command::new("git");
    cmd.args(["-C", &repo.to_string_lossy()]);
    cmd.args(args);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::null());
    cmd.env("LC_ALL", "C");
    cmd.spawn()
}

pub fn is_repo(repo: &Path) -> bool {
    Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// "branch name" or "(detached @ short-hash)"
/// Name of the checked-out branch ("" in detached HEAD).
pub fn current_branch(repo: &Path) -> String {
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "branch", "--show-current"])
        .output()
        .ok()
        .map(|o| o.stdout)
        .unwrap_or_default();
    String::from_utf8(output).unwrap_or_default().trim().to_string()
}

/// "branch name" or "(detached @ short-hash)"
pub fn head_info(repo: &Path) -> String {
    let branch = current_branch(repo);
    if branch.is_empty() {
        let sha = std::str::from_utf8(
            &Command::new("git")
                .args(["-C", &repo.to_string_lossy(), "rev-parse", "--short", "HEAD"])
                .output()
                .ok()
                .map(|o| o.stdout)
                .unwrap_or_default(),
        )
        .unwrap_or("?")
        .trim()
        .to_string();
        format!("(detached @ {sha})")
    } else {
        branch
    }
}

/// Names of the configured remotes, in `git remote` order.
pub fn remotes(repo: &Path) -> Vec<String> {
    let Ok(output) = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "remote"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Map of full commit hash -> branch names (local and remote) whose tip
/// is that commit, in refname order.
pub fn branch_tips(repo: &Path) -> HashMap<String, Vec<String>> {
    let Ok(output) = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "for-each-ref",
            "refs/heads",
            "refs/remotes",
            "--format=%(refname)\x01%(objectname)\x01%(refname:short)",
        ])
        .output()
    else {
        return HashMap::new();
    };
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((refname, rest)) = line.split_once('\x01') else { continue };
        let Some((hash, name)) = rest.split_once('\x01') else { continue };
        // Skip symbolic HEAD refs (e.g. refs/remotes/origin/HEAD); their
        // refname:short collapses to just the remote name ("origin"), which
        // would show up as a phantom branch tip. Their target branch is
        // listed on its own.
        if refname.trim().ends_with("/HEAD") {
            continue;
        }
        map.entry(hash.trim().to_string())
            .or_default()
            .push(name.to_string());
    }
    map
}

/// Full 40-char hash of the current HEAD; `None` for a repository without
/// commits (unborn HEAD).
pub fn head_hash(repo: &Path) -> Option<String> {
    run_git_capture(repo, &["rev-parse", "HEAD"], &[])
        .ok()
        .filter(|s| !s.is_empty())
}

/// Local branch names whose tip is exactly `hash` (empty when no local
/// branch points at it), in refname order. Remote refs are not included.
pub fn branches_at(repo: &Path, hash: &str) -> Vec<String> {
    let Ok(output) = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "for-each-ref",
            "refs/heads",
            &format!("--points-at={hash}"),
            "--format=%(refname:short)",
        ])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Check out a commit (detached HEAD) or a branch.
pub fn checkout(repo: &Path, target: &str) -> Result<(), String> {
    run_git(repo, &["checkout", target])
}

/// Options for one `git checkout` (the gitcheckout window); see
/// `checkout_opts` for the command mapping.
#[derive(Clone, Default)]
pub struct CheckoutOpts {
    /// Create (and check out) a new branch at `target` (-b, or -B with
    /// `overwrite`).
    pub create: Option<String>,
    /// Set the upstream of the resulting local branch (--track).
    pub track: bool,
    /// Check out `target` detached (--detach).
    pub detach: bool,
    /// Reset an existing branch instead of failing (-B; implies `create`).
    pub overwrite: bool,
}

/// `git checkout` with options; `target` is a branch name (possibly
/// "remote/branch"), a tag or a commit hash.
pub fn checkout_opts(
    repo: &Path,
    target: &str,
    opts: &CheckoutOpts,
) -> Result<(), String> {
    let mut args = vec!["checkout".to_string()];
    if opts.track {
        args.push("--track".into());
    }
    if opts.detach {
        args.push("--detach".into());
    }
    if let Some(name) = &opts.create {
        args.push(if opts.overwrite { "-B" } else { "-b" }.into());
        args.push(name.clone());
    }
    args.push(target.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_git(repo, &refs)
}

/// All branches: local names first (sorted), then remote-tracking branches
/// as "remote/branch" (sorted); the second tuple element is `true` for
/// remote entries. Symbolic `refs/remotes/*/HEAD` refs are skipped.
pub fn branches_all(repo: &Path) -> Vec<(String, bool)> {
    let Ok(output) = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "for-each-ref",
            "refs/heads",
            "refs/remotes",
            "--format=%(refname)\x01%(refname:short)",
        ])
        .output()
    else {
        return Vec::new();
    };
    let mut local: Vec<String> = Vec::new();
    let mut remote: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((refname, short)) = line.split_once('\x01') else { continue };
        let refname = refname.trim();
        let short = short.trim();
        if short.is_empty() {
            continue;
        }
        if let Some(name) = refname.strip_prefix("refs/heads/") {
            local.push(name.to_string());
        } else if let Some(name) = refname.strip_prefix("refs/remotes/") {
            // skip symbolic HEAD refs (e.g. refs/remotes/origin/HEAD)
            if name.ends_with("/HEAD") {
                continue;
            }
            remote.push(short.to_string());
        }
    }
    local.sort();
    remote.sort();
    local
        .into_iter()
        .map(|n| (n, false))
        .chain(remote.into_iter().map(|n| (n, true)))
        .collect()
}

/// All tag names, alphabetically.
pub fn tags_list(repo: &Path) -> Vec<String> {
    let Ok(output) = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "tag", "--sort=refname"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Create branch `name` at `hash` without checking it out.
pub fn create_branch(repo: &Path, name: &str, hash: &str) -> Result<(), String> {
    run_git(repo, &["branch", name, hash])
}

/// File sizes (bytes) of all files at the given commit, keyed by path.
pub fn file_sizes(repo: &Path, hash: &str) -> HashMap<String, u64> {
    let Ok(output) = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "ls-tree", "-r", "-l", hash])
        .output()
    else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        // "<mode> <type> <size>\t<path>"
        let (meta, path) = match line.split_once('\t') {
            Some(p) => p,
            None => continue,
        };
        if let Some(size) = meta.split_whitespace().last() {
            if let Ok(size) = size.parse() {
                map.insert(path.to_string(), size);
            }
        }
    }
    map
}

/// A file entry for the commit UI: a working-tree change against `HEAD`
/// (or, in amend mode, a file of the previous commit).
#[derive(Clone, Debug)]
pub struct WorkFile {
    /// Path used for git operations (the new path for renames)
    pub path: String,
    /// Display name; renames are shown as "old => new"
    pub display_name: String,
    pub action: Action,
    /// None for binary files or files with no line-count diff (untracked)
    pub added: Option<i64>,
    pub deleted: Option<i64>,
    /// Already in the index (used to pre-check the stage checkbox)
    pub staged: bool,
    /// File exists at `HEAD` (false for untracked files)
    pub in_head: bool,
}

/// numstat shows renames as "old => new"; the index/tree only know the new path.
fn numstat_path(p: &str) -> &str {
    p.rsplit("=>").next().unwrap_or(p).trim()
}

fn is_count(t: &str) -> bool {
    !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// `git diff --name-status [args]`; returns (path, action, display name).
fn name_status(repo: &Path, args: &[&str]) -> Vec<(String, Action, String)> {
    let Ok(output) = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "-c", "core.quotepath=false", "diff", "--name-status"])
        .args(args)
        .output()
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        // "<X>[<score>]\t<file>" or "<R/C><score>\t<old>\t<new>"
        let mut f = line.splitn(3, '\t');
        let (Some(code), Some(first), new) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let letter = code.chars().next().unwrap();
        let action = match letter {
            'A' | 'C' => Action::Added,
            'D' => Action::Deleted,
            'R' => Action::Renamed,
            _ => Action::Modified,
        };
        let (path, display) = match new {
            Some(new) => (new.to_string(), format!("{first} => {new}")),
            None => (first.to_string(), first.to_string()),
        };
        out.push((path, action, display));
    }
    out
}

/// `git diff --numstat [args]`; returns path -> (added, deleted).
fn numstat_map(repo: &Path, args: &[&str]) -> HashMap<String, (Option<i64>, Option<i64>)> {
    let Ok(output) = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "-c", "core.quotepath=false", "diff", "--numstat"])
        .args(args)
        .output()
    else {
        return HashMap::new();
    };
    let count = |s: &str| if s == "-" { None } else { s.parse().ok() };
    let mut map = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut f = line.splitn(3, '\t');
        let (Some(a), Some(d), Some(p)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if is_count(a) && is_count(d) {
            map.insert(numstat_path(p).to_string(), (count(a), count(d)));
        }
    }
    map
}

/// Untracked files (from `git status --porcelain=v1 -uall`).
/// `-uall` matters: with the default `-unormal` git collapses a directory
/// whose content is entirely untracked into a single `dir/` entry, so the
/// commit window would show the folder instead of the files inside it.
pub fn untracked_files(repo: &Path) -> Vec<String> {
    let Ok(output) = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("?? ").map(|p| p.to_string()))
        .collect()
}

/// Files that differ between the working tree and `HEAD`, plus untracked
/// files. Renames are shown as "old => new" and carry the new path.
pub fn worktree_changes(repo: &Path) -> Vec<WorkFile> {
    let counts = numstat_map(repo, &["-M", "HEAD"]);
    let staged: HashSet<String> = name_status(repo, &["-M", "--cached", "HEAD"])
        .into_iter()
        .map(|(p, _, _)| p)
        .collect();
    let mut files: Vec<WorkFile> = name_status(repo, &["-M", "HEAD"])
        .into_iter()
        .map(|(path, action, display_name)| {
            let (added, deleted) = counts.get(&path).copied().unwrap_or((None, None));
            WorkFile {
                path: path.clone(),
                display_name,
                action,
                added,
                deleted,
                staged: staged.contains(&path),
                in_head: true,
            }
        })
        .collect();
    for path in untracked_files(repo) {
        files.push(WorkFile {
            display_name: path.clone(),
            path,
            action: Action::Added,
            added: None,
            deleted: None,
            staged: false,
            in_head: false,
        });
    }
    files
}

/// True if the repository has at least one commit.
pub fn has_head(repo: &Path) -> bool {
    Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "rev-parse", "--verify", "-q", "HEAD"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Files of the previous commit (`None` if there is no commit yet). All are
/// in the index, so `staged` and `in_head` are set.
pub fn head_files(repo: &Path) -> Option<Vec<WorkFile>> {
    if !has_head(repo) {
        return None;
    }
    // git shows only one diff format at a time, and `show` (instead of
    // `diff HEAD^ HEAD`) also works for the root commit
    let mut output = String::new();
    for format in ["--name-status", "--numstat"] {
        if let Ok(out) = Command::new("git")
            .args([
                "-C", &repo.to_string_lossy(), "-c", "core.quotepath=false",
                "show", "-M", format, "--format=", "HEAD",
            ])
            .output()
        {
            output.push_str(&String::from_utf8_lossy(&out.stdout));
        }
    }
    let mut files: Vec<WorkFile> = Vec::new();
    let mut counts: HashMap<String, (Option<i64>, Option<i64>)> = HashMap::new();
    for line in output.lines() {
        let mut f = line.splitn(3, '\t');
        let (Some(a), Some(b), rest) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if is_count(a) && is_count(b) {
            // numstat: "<added>\t<deleted>\t<path>"
            if let Some(path) = rest {
                counts.insert(
                    numstat_path(path).to_string(),
                    (a.parse().ok(), b.parse().ok()),
                );
            }
        } else if matches!(a.chars().next(), Some('A' | 'M' | 'D' | 'R' | 'C' | 'T')) {
            // name-status: "<X>[<score>]\t<file>" or "<R/C><score>\t<old>\t<new>"
            let action = match a.chars().next() {
                Some('A') | Some('C') => Action::Added,
                Some('D') => Action::Deleted,
                Some('R') => Action::Renamed,
                _ => Action::Modified,
            };
            let (path, display_name) = match rest {
                Some(new) => (new.to_string(), format!("{b} => {new}")),
                None => (b.to_string(), b.to_string()),
            };
            files.push(WorkFile {
                path: path.clone(),
                display_name,
                action,
                added: None,
                deleted: None,
                staged: true,
                in_head: true,
            });
        }
    }
    for f in &mut files {
        if let Some((added, deleted)) = counts.get(&f.path) {
            f.added = *added;
            f.deleted = *deleted;
        }
    }
    Some(files)
}

/// Full message of the previous commit (trailing newlines trimmed).
pub fn head_message(repo: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "log", "-1", "--format=%B", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let message = String::from_utf8_lossy(&output.stdout);
    Some(message.trim_end_matches('\n').to_string())
}

/// Runs a git command with extra environment variables; returns the
/// trimmed stderr on failure.
pub fn run_git_env(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<(), String> {
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy()])
        .args(args)
        .envs(env.iter().copied())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if msg.is_empty() { "git command failed".into() } else { msg })
    }
}

/// Runs a git command; returns the trimmed stderr on failure.
pub fn run_git(repo: &Path, args: &[&str]) -> Result<(), String> {
    run_git_env(repo, args, &[])
}

// ---- pull / fetch support (see dev/gitpull-plan.md) -------------------------

/// Remote and branch of the current branch's upstream, e.g.
/// ("origin", "main"). `None` on a detached HEAD or without upstream.
/// Git forbids slashes in remote names, so the first slash separates the
/// two parts; the branch part itself may contain slashes.
pub fn upstream_of(repo: &Path) -> Option<(String, String)> {
    let output = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let (remote, branch) = text.split_once('/')?;
    Some((remote.to_string(), branch.to_string()))
}

/// Absolute path of the git directory (also correct for worktrees, where
/// `.git` is a file pointing at the real location).
pub fn git_dir(repo: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "rev-parse", "--absolute-git-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

/// True while a merge is stopped mid-conflict (`MERGE_HEAD` exists).
pub fn merge_in_progress(repo: &Path) -> bool {
    git_dir(repo)
        .map(|d| d.join("MERGE_HEAD").exists())
        .unwrap_or(false)
}

/// Progress of a running rebase: (step, total, head branch). Reads the
/// state directory of the modern "merge" backend (`rebase-merge/`) first
/// and falls back to the legacy `rebase-apply/` names. `None` when no
/// rebase is in progress.
pub fn rebase_progress(repo: &Path) -> Option<(u32, u32, String)> {
    let dir = git_dir(repo)?;
    let read = |d: &Path, num_file: &str, total_file: &str| -> Option<(u32, u32, String)> {
        let step: u32 = std::fs::read_to_string(d.join(num_file)).ok()?
            .trim()
            .parse()
            .ok()?;
        let total: u32 = std::fs::read_to_string(d.join(total_file)).ok()?
            .trim()
            .parse()
            .ok()?;
        let head = std::fs::read_to_string(d.join("head-name")).ok()?;
        let head = head.trim();
        let head = head.strip_prefix("refs/heads/").unwrap_or(head).to_string();
        Some((step, total, head))
    };
    read(&dir.join("rebase-merge"), "msgnum", "end")
        .or_else(|| read(&dir.join("rebase-apply"), "num", "total"))
}

/// Unmerged (conflicted) paths from `git status --porcelain=v1 -uall`,
/// each with its XY status code (`"UU"`, `"AA"`, `"DD"`, `"AU"`, `"UA"`,
/// `"DU"`, `"UD"`, `"AT"`, `"TA"`).
pub fn unmerged_files(repo: &Path) -> Vec<(String, String)> {
    let Ok(output) = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        // porcelain lines are "XY <path>"
        .filter_map(|line| {
            let xy = line.get(..2)?;
            let path = line.get(3..)?;
            let conflicted =
                xy.contains('U') || xy == "AA" || xy == "DD" || xy == "AT" || xy == "TA";
            conflicted.then(|| (path.to_string(), xy.to_string()))
        })
        .collect()
}

/// The three conflict stages of a path: base (`:1`), ours (`:2`),
/// theirs (`:3`). Missing stages (add/add has no base, a delete lacks
/// one side) come back as `None`.
pub fn conflict_blobs(repo: &Path, path: &str) -> (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>) {
    let blob = |stage: u8| {
        Command::new("git")
            .args(["-C", &repo.to_string_lossy(), "show", &format!(":{stage}:{path}")])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    (blob(1), blob(2), blob(3))
}

/// Finish a resolved merge with git's auto-generated merge message
/// (`--no-edit` avoids spawning an editor).
pub fn commit_merge(repo: &Path) -> Result<(), String> {
    run_git(repo, &["commit", "--no-edit"])
}

/// Continue a resolved rebase step. `GIT_EDITOR=true` auto-confirms the
/// pre-filled commit message, so no interactive editor is spawned.
pub fn rebase_continue(repo: &Path) -> Result<(), String> {
    run_git_env(repo, &["rebase", "--continue"], &[("GIT_EDITOR", "true")])
}

/// Run a git command with extra environment variables, returning the
/// trimmed stdout+stderr on success (the combined text is what the pull
/// windows show when git silently skipped something, e.g. a rebase that
/// dropped a commit). `run_git` discards the output instead.
pub fn run_git_capture(
    repo: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<String, String> {
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy()])
        .args(args)
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if msg.is_empty() { "git command failed".into() } else { msg });
    }
    let mut text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !err.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&err);
    }
    Ok(text)
}

/// A local commit: sha, subject and patch-id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCommit {
    pub sha: String,
    pub subject: String,
    /// Stable patch-id; empty when the commit has no diff of its own
    /// (a merge commit, or an empty commit)
    pub patch_id: String,
}

/// `git show <sha> | git patch-id --stable` -> the stable patch id (""
/// when the commit produces no patch).
fn patch_id(repo: &Path, sha: &str) -> String {
    let shown = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "show", sha])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = shown else { return String::new() };
    if !out.status.success() {
        return String::new();
    }
    let mut child = match Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "patch-id", "--stable"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return String::new(),
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        let _ = stdin.write_all(&out.stdout);
    }
    let done = child.wait_with_output().ok();
    match done {
        Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    }
}

/// Local-only commits reachable from `rev` but not from `upstream`,
/// newest first (git's own log order).
pub fn local_commits(repo: &Path, upstream: &str, rev: &str) -> Vec<LocalCommit> {
    let output = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "show",
            "-s",
            "--format=%H%x1f%s",
            &format!("{upstream}..{rev}"),
        ])
        .stderr(Stdio::null())
        .output();
    let Ok(out) = output else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            let (Some(sha), Some(subject)) = (fields.next(), fields.next()) else {
                return None;
            };
            Some(LocalCommit {
                sha: sha.to_string(),
                subject: subject.to_string(),
                patch_id: patch_id(repo, sha),
            })
        })
        .collect()
}

/// The local commits of `old_head` that a rebase pull dropped: entries of
/// the old local-only list with no counterpart in the new one. A replayed
/// commit keeps its patch-id and subject while its sha changes, so the
/// counterpart match uses the patch-id first and the subject as a
/// fallback (commits whose patch became empty have neither in the new
/// history). Limitation: two local commits sharing a subject can mask
/// each other.
pub fn dropped_rebase_commits(
    repo: &Path,
    upstream: &str,
    old_head: &str,
    new_head: &str,
) -> Vec<LocalCommit> {
    let before = local_commits(repo, upstream, old_head);
    let after = local_commits(repo, upstream, new_head);
    before
        .into_iter()
        .filter(|c| {
            let matched = after.iter().any(|a| {
                (!c.patch_id.is_empty() && a.patch_id == c.patch_id) || a.subject == c.subject
            });
            !matched
        })
        .collect()
}

/// The ref a `pull <remote> [<branch>]` rebased onto, best effort: the
/// first candidate that resolves to a commit. Candidates: the selected
/// `<remote>/<branch>` (when the entry is not empty), `<remote>/<current
/// branch>`, the current branch's own upstream, `FETCH_HEAD`.
pub fn pull_upstream_ref(repo: &Path, remote: &str, branch: &str) -> Option<String> {
    let current = current_branch(repo);
    let mut candidates: Vec<String> = Vec::new();
    if !branch.is_empty() {
        candidates.push(format!("{remote}/{branch}"));
    }
    if !current.is_empty() {
        candidates.push(format!("{remote}/{current}"));
    }
    if let Some((r, b)) = upstream_of(repo) {
        candidates.push(format!("{r}/{b}"));
    }
    candidates.push("FETCH_HEAD".into());
    candidates.into_iter().find(|name| {
        Command::new("git")
            .args([
                "-C",
                &repo.to_string_lossy(),
                "rev-parse",
                "--verify",
                "-q",
                &format!("{name}^{{commit}}"),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

/// Stage the working-tree state of one path.
pub fn stage_path(repo: &Path, path: &str) -> Result<(), String> {
    run_git(repo, &["add", "-A", "--", path])
}

/// Remove one path from the index, keeping the working-tree file.
pub fn unstage_path(repo: &Path, path: &str) -> Result<(), String> {
    run_git(repo, &["restore", "--staged", "--", path])
}

/// Reset index and working tree of one path back to HEAD (discards the
/// uncommitted changes of that file; recreates it when it was deleted).
pub fn restore_path(repo: &Path, path: &str) -> Result<(), String> {
    run_git(repo, &["restore", "--source=HEAD", "--staged", "--worktree", "--", path])
}

// ---- stash support (see dev/gitstash-plan.md) ------------------------------

/// One entry of the stash list, newest first (the order of refs/stash).
#[derive(Clone)]
pub struct StashEntry {
    /// 0 for stash@{0}
    pub index: usize,
    /// "stash@{0}"
    pub id: String,
    /// "WIP on main: abc1234 last commit subject"
    pub subject: String,
    /// Creation time, unix seconds; localized in the UI (`i18n::format_timestamp`).
    pub timestamp: i64,
}

/// `git stash list`, newest first; empty when there are no stashes.
pub fn stash_list(repo: &Path) -> Vec<StashEntry> {
    // stash list forwards its options to git log; %ct is the creation time
    // of the stash commit
    let Ok(output) = Command::new("git")
        .args(["-C", &repo.to_string_lossy()])
        .args(["stash", "list", "--format=%gd\x1f%s\x1f%ct"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(SEP);
            let id = fields.next()?;
            let subject = fields.next()?;
            let timestamp = fields.next()?.parse::<i64>().ok()?;
            // "%gd" is "stash@{n}": pull the number out so the UI does not
            // have to parse it again
            let index = id
                .trim_start_matches("stash@{")
                .trim_end_matches('}')
                .parse::<usize>()
                .ok()?;
            Some(StashEntry {
                index,
                id: id.to_string(),
                subject: subject.to_string(),
                timestamp,
            })
        })
        .collect()
}

/// `git stash push`, with an optional message and untracked files.
pub fn stash_push(
    repo: &Path,
    message: Option<&str>,
    include_untracked: bool,
) -> Result<(), String> {
    let mut args = vec!["stash", "push"];
    if let Some(m) = message {
        args.push("--message");
        args.push(m);
    }
    if include_untracked {
        args.push("--include-untracked");
    }
    run_git(repo, &args)
}

/// `git stash pop stash@{index}`; a conflicting pop keeps the entry.
pub fn stash_pop(repo: &Path, index: usize) -> Result<(), String> {
    run_git(repo, &["stash", "pop", &format!("stash@{{{index}}}")])
}

/// `git stash apply stash@{index}`; keeps the entry.
pub fn stash_apply(repo: &Path, index: usize) -> Result<(), String> {
    run_git(repo, &["stash", "apply", &format!("stash@{{{index}}}")])
}

/// Append one pattern line to `<repo>/.gitignore` (the file is created when
/// missing); a pattern that is already present verbatim is not added again.
pub fn append_gitignore(repo: &Path, pattern: &str) -> Result<(), String> {
    let file = repo.join(".gitignore");
    let existing = match std::fs::read_to_string(&file) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.to_string()),
    };
    if existing.lines().any(|l| l.trim() == pattern) {
        return Ok(());
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(pattern);
    out.push('\n');
    std::fs::write(&file, out).map_err(|e| e.to_string())
}

/// Remove one path from the index only (the working-tree file stays);
/// a path that is not in the index is not an error.
pub fn rm_cached_path(repo: &Path, path: &str) -> Result<(), String> {
    run_git(repo, &["rm", "-q", "-r", "--cached", "--ignore-unmatch", "--", path])
}

/// Drop one file's change from the commit that is about to be amended by
/// resetting its index entry to the *parent* commit: a file the previous
/// commit modified stays in the amended commit with its old content (the
/// modification becomes an ordinary uncommitted work-tree change instead
/// of being committed as a deletion), a file the previous commit deleted
/// comes back, and a file it added is removed from the index (it does not
/// exist at `HEAD^`, so the restore fails and `git rm --cached` applies).
/// The working-tree file is never touched.
pub fn uncommit_path(repo: &Path, path: &str) -> Result<(), String> {
    if run_git(repo, &["restore", "--staged", "--source=HEAD^", "--", path]).is_ok() {
        return Ok(());
    }
    rm_cached_path(repo, path)
}

/// True when the index matches `HEAD`, i.e. nothing is staged to commit.
pub fn index_matches_head(repo: &Path) -> bool {
    Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "diff", "--cached", "--quiet", "HEAD"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `git commit [-m message] [--amend]`; returns the trimmed stderr on failure.
pub fn do_commit(repo: &Path, message: &str, amend: bool) -> Result<(), String> {
    let mut args: Vec<String> = vec!["commit".into()];
    if amend {
        args.push("--amend".into());
    }
    args.push("-m".into());
    args.push(message.to_string());
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy()])
        .args(&args)
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if msg.is_empty() { "git command failed".into() } else { msg })
    }
}

/// File rows for amend mode: the files of the previous commit merged with
/// the working-copy changes; everything is pre-checked (a file the user
/// unchecks leaves the amended commit).
pub fn amend_files(repo: &Path) -> Vec<WorkFile> {
    let mut files = head_files(repo).unwrap_or_default();
    for w in worktree_changes(repo) {
        // a rename row carries the *new* path: also match the head row of
        // the old path, otherwise the file appears twice (once from the
        // previous commit, once as "old => new") and committing fails
        // because the old path no longer exists
        let old_path = w.display_name.split("=>").next().unwrap_or("").trim();
        let is_rename = w.action == Action::Renamed;
        match files
            .iter_mut()
            .find(|f| f.path == w.path || (is_rename && f.path == old_path))
        {
            // changed in the work tree: keep the "in head" flag, show the
            // current diff against HEAD
            Some(h) => {
                h.path = w.path.clone();
                h.display_name = w.display_name;
                h.action = w.action;
                h.added = w.added;
                h.deleted = w.deleted;
            }
            None => files.push(w),
        }
    }
    files
}

/// One row of the commit window's file list: the file, whether its checkbox
/// is set, whether it is part of the previous commit and whether it is
/// already staged.
pub struct StageRow {
    pub path: String,
    /// For rename rows the old path (needed to undo a rename from an
    /// amended commit); `None` otherwise.
    pub old_path: Option<String>,
    pub checked: bool,
    pub in_head: bool,
    pub staged: bool,
}

/// Applies the checkbox selection to the index and creates the commit.
/// On error the index may be partially updated, which the user can inspect
/// and repair; the window stays open.
pub fn commit_checked(repo: &Path, rows: &[StageRow], amend: bool, message: &str) -> Result<(), String> {
    for row in rows {
        if amend {
            if !row.checked {
                if row.in_head {
                    // undo the previous commit's change for this file: the
                    // amended commit gets the parent's version (or, for a
                    // file the previous commit added, no version at all);
                    // the work tree file stays as an uncommitted change
                    uncommit_path(repo, &row.path)?;
                    if let Some(old) = &row.old_path {
                        uncommit_path(repo, old)?;
                    }
                } else if row.staged {
                    // staged work tree file: just take it out of the index
                    unstage_path(repo, &row.path)?;
                }
            } else {
                stage_path(repo, &row.path)?;
            }
        } else if row.checked && !row.staged {
            stage_path(repo, &row.path)?;
        } else if !row.checked && row.staged {
            unstage_path(repo, &row.path)?;
        }
    }
    if !amend && index_matches_head(repo) {
        return Err(rust_i18n::t!("error.nothing_staged").into_owned());
    }
    do_commit(repo, message, amend)
}

/// Structural check of "YYYY-MM-DD HH:MM:SS" (the values themselves are not
/// checked - git rejects dates that do not exist).
pub fn is_date_string(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 19 {
        return false;
    }
    (0..4).all(|i| b[i].is_ascii_digit())
        && b[4] == b'-'
        && (5..7).all(|i| b[i].is_ascii_digit())
        && b[7] == b'-'
        && (8..10).all(|i| b[i].is_ascii_digit())
        && b[10] == b' '
        && (11..13).all(|i| b[i].is_ascii_digit())
        && b[13] == b':'
        && (14..16).all(|i| b[i].is_ascii_digit())
        && b[16] == b':'
        && (17..19).all(|i| b[i].is_ascii_digit())
}

/// The editable fields of one existing commit (the rebase window).
pub struct CommitDetails {
    pub author: String,
    pub author_email: String,
    /// "YYYY-MM-DD HH:MM:SS" in local time
    pub author_date: String,
    pub committer: String,
    pub committer_email: String,
    /// "YYYY-MM-DD HH:MM:SS" in local time
    pub committer_date: String,
    pub message: String,
}

/// Reads the author/committer fields and the message of one commit.
/// Dates come back in local time; the NUL-separated format keeps names
/// and emails with spaces or `<>` intact.
pub fn commit_details(repo: &Path, hash: &str) -> Result<CommitDetails, String> {
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy()])
        .args([
            "log",
            "-1",
            "--date=format-local:%Y-%m-%d %H:%M:%S",
            "--format=%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%B",
            hash,
        ])
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if msg.is_empty() { "git command failed".into() } else { msg });
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let fields: Vec<&str> = text.split('\0').collect();
    if fields.len() < 7 {
        return Err("unexpected git output".into());
    }
    Ok(CommitDetails {
        author: fields[0].to_string(),
        author_email: fields[1].to_string(),
        author_date: fields[2].to_string(),
        committer: fields[3].to_string(),
        committer_email: fields[4].to_string(),
        committer_date: fields[5].to_string(),
        // %B carries trailing newlines; trim them
        message: fields[6].trim_end_matches('\n').to_string(),
    })
}

/// True if the commit is reachable from any remote-tracking branch.
pub fn is_pushed(repo: &Path, hash: &str) -> bool {
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "branch", "-r", "--contains", hash])
        .output()
        .ok();
    output
        .filter(|o| o.status.success())
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false)
    }

/// Rewrites the details of one commit (the tree is not changed).
/// The HEAD commit is amended in place; other ancestors of the current
/// HEAD are re-created with `git commit-tree` together with every
/// descendant (each descendant keeps its tree, message, author and
/// original committer — only the hashes change; a `git rebase` replay
/// would replace the committer of the descendants with the local
/// identity). Local branches whose tip lies inside the rewritten history
/// move with it (tags are left alone). Requires a clean work tree.
pub fn edit_commit_details(repo: &Path, hash: &str, d: &CommitDetails) -> Result<(), String> {
    // the rebase requires a clean work tree; keeping it uniform for the
    // plain-amend path too
    let status = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "status", "--porcelain"])
        .output()
        .map_err(|e| e.to_string())?;
    if !status
        .status
        .success()
        || !String::from_utf8_lossy(&status.stdout).trim().is_empty()
    {
        return Err("uncommitted changes in the work tree".into());
    }

    // full hash (also verifies the argument)
    let full = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "rev-parse",
            "-q",
            "--verify",
            &format!("{hash}^{{commit}}"),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !full.status.success() {
        return Err(format!("commit {hash} not found"));
    }
    let full = String::from_utf8_lossy(&full.stdout).trim().to_string();

    // `git commit --amend` with the new identity: `--author` and `--date`
    // set the author fields, the GIT_COMMITTER_* environment sets the
    // committer fields (dates in local time, as git reads them)
    let amend = || {
        let author = format!("{} <{}>", d.author, d.author_email);
        let mut cmd = Command::new("git");
        cmd.args(["-C", &repo.to_string_lossy()]);
        cmd.args([
            "commit",
            "--amend",
            "-m",
            &d.message,
            "--author",
            &author,
            "--date",
            &d.author_date,
        ]);
        cmd.env("GIT_COMMITTER_NAME", &d.committer);
        cmd.env("GIT_COMMITTER_EMAIL", &d.committer_email);
        cmd.env("GIT_COMMITTER_DATE", &d.committer_date);
        cmd.stderr(Stdio::piped());
        let output = cmd.output().map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if msg.is_empty() { "git commit --amend failed".into() } else { msg })
        }
    };

    let head = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "rev-parse", "-q", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
    if full == head {
        // checked-out tip: a plain amend is enough
        return amend();
    }

    // git with captured stdout, like `run_git` but returning the output
    let git_out = |args: &[&str]| -> Result<String, String> {
        let output = Command::new("git")
            .args(["-C", &repo.to_string_lossy()])
            .args(args)
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        } else {
            let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if msg.is_empty() { "git command failed".into() } else { msg })
        }
    };

    // 1. the edited commit: same tree and parents, new details
    let tree = git_out(&["rev-parse", "-q", "--verify", &format!("{full}^{{tree}}")])?;
    let parents = git_out(&["log", "-1", "--format=%P", &full])?;
    let mut cmd = Command::new("git");
    cmd.args(["-C", &repo.to_string_lossy(), "commit-tree", &tree]);
    for p in parents.split_whitespace() {
        cmd.arg("-p").arg(p);
    }
    cmd.arg("-m").arg(&d.message);
    cmd.env("GIT_AUTHOR_NAME", &d.author);
    cmd.env("GIT_AUTHOR_EMAIL", &d.author_email);
    cmd.env("GIT_AUTHOR_DATE", &d.author_date);
    cmd.env("GIT_COMMITTER_NAME", &d.committer);
    cmd.env("GIT_COMMITTER_EMAIL", &d.committer_email);
    cmd.env("GIT_COMMITTER_DATE", &d.committer_date);
    cmd.stderr(Stdio::piped());
    let output = cmd.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if msg.is_empty() { "git commit-tree failed".into() } else { msg });
    }
    let edited = String::from_utf8_lossy(&output.stdout).trim().to_string();

    // git with captured, untrimmed stdout (for the commit messages, whose
    // trailing newline is part of the data)
    let git_out_raw = |args: &[&str]| -> Result<String, String> {
        let output = Command::new("git")
            .args(["-C", &repo.to_string_lossy()])
            .args(args)
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if msg.is_empty() { "git command failed".into() } else { msg })
        }
    };

    // 2. the descendant commits of the current tip, oldest first (topo
    // order guarantees parents come before children)
    let list = git_out(&["rev-list", "--topo-order", "--reverse", &format!("{full}..{head}")])?;
    let mut rewritten: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    rewritten.insert(full.clone(), edited);
    for h in list.lines() {
        let fields = git_out(&[
            "log",
            "-1",
            "--format=%T%x00%P%x00%an%x00%ae%x00%at%x00%cn%x00%ce%x00%ct",
            h,
        ])?;
        let f: Vec<&str> = fields.split('\0').collect();
        if f.len() != 8 {
            return Err("unexpected git output".into());
        }
        let (tree, ps, an, ae, at, cn, ce, ct) = (f[0], f[1], f[2], f[3], f[4], f[5], f[6], f[7]);
        let message = git_out_raw(&["log", "-1", "--format=%B", h])?;
        let mut cmd = Command::new("git");
        cmd.args(["-C", &repo.to_string_lossy(), "commit-tree", tree]);
        for p in ps.split_whitespace() {
            // parents that were re-created point at their new hashes
            let np = rewritten.get(p).cloned().unwrap_or_else(|| p.to_string());
            cmd.arg("-p").arg(&np);
        }
        // author and committer come from the original commit (raw
        // timestamps); `git commit-tree` would otherwise take both from
        // the local identity; the message is piped in verbatim
        cmd.env("GIT_AUTHOR_NAME", an);
        cmd.env("GIT_AUTHOR_EMAIL", ae);
        cmd.env("GIT_AUTHOR_DATE", at);
        cmd.env("GIT_COMMITTER_NAME", cn);
        cmd.env("GIT_COMMITTER_EMAIL", ce);
        cmd.env("GIT_COMMITTER_DATE", ct);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), message.as_bytes())
            .map_err(|e| e.to_string())?;
        let output = child.wait_with_output().map_err(|e| e.to_string())?;
        if !output.status.success() {
            let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if msg.is_empty() { "git commit-tree failed".into() } else { msg });
        }
        let new = String::from_utf8_lossy(&output.stdout).trim().to_string();
        rewritten.insert(h.to_string(), new);
    }
    let Some(new_tip) = rewritten.get(&head) else {
        // empty range: the commit is not an ancestor of the current tip
        return Err("commit is not on the current branch".into());
    };

    // 3. point the local branches at their new tips. Branches whose tip
    // is inside the rewritten history (e.g. a merged side branch) move
    // too; tags are left alone. The current branch is last, guarded by
    // the old tip so a concurrent update is not clobbered.
    let symref = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "symbolic-ref", "-q", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    let refname = if symref.status.success() {
        String::from_utf8_lossy(&symref.stdout).trim().to_string()
    } else {
        "HEAD".into()
    };
    let heads = git_out(&["for-each-ref", "--format=%(refname)%00%(objectname)", "refs/heads"])?;
    for line in heads.lines() {
        let mut it = line.split('\0');
        let Some((name, obj)) = it.next().zip(it.next()) else {
            continue;
        };
        if name == refname {
            continue;
        }
        if let Some(new) = rewritten.get(obj) {
            run_git(
                repo,
                &["update-ref", "-m", "gitrebase: edit commit details", name, new],
            )?;
        }
    }
    if refname == "HEAD" {
        run_git(repo, &["update-ref", "-m", "gitrebase: edit commit details", "HEAD", new_tip, &head])
    } else {
        run_git(
            repo,
            &["update-ref", "-m", "gitrebase: edit commit details", &refname, new_tip, &head],
        )
    }
}

/// Streams commits (newest first) into `on_commit`.
/// `on_commit` returning `false` stops the load.
pub fn load_commits<F: FnMut(Commit) -> bool>(
    repo: &Path,
    cancel: &AtomicBool,
    mut on_commit: F,
) {
    // committer/author as "name <email>" so a rename or amending bot can be
    // spotted at a glance
    let tips = branch_tips(repo);
    let pretty =
        format!("{MARK}%h{SEP}%H{SEP}%an <%ae>{SEP}%cn <%ce>{SEP}%at{SEP}%ct{SEP}%s{SEP}%B");
    let mut child = match git(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            "-M",
            "--raw",
            "--numstat",
            &format!("--pretty=format:{pretty}"),
        ],
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("gitlog: failed to run git log: {e}");
            return;
        }
    };
    let stdout = child.stdout.take().expect("stdout piped");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();

    // record in flight
    let mut pending: Option<(String, String, String, String, i64, i64)> =
        None; // short-hash, full-hash, author, committer, author-ts, committer-ts
    let mut subject = String::new();
    let mut message: Vec<String> = Vec::new();
    let mut files: Vec<FileStat> = Vec::new();
    // status letters from --raw lines, consumed in order by --numstat lines
    let mut actions: VecDeque<Action> = VecDeque::new();

    let mut send = |c: Commit| on_commit(c);

    let mut flush = |pending: &mut Option<(String, String, String, String, i64, i64)>,
                    subject: &str,
                    message: &mut Vec<String>,
                    files: &mut Vec<FileStat>,
                    actions: &mut VecDeque<Action>|
     -> bool {
        if let Some((hash, full, author, committer, ts, cts)) = pending.take() {
            let branches = tips.get(&full).cloned().unwrap_or_default();
            let commit = Commit {
                hash,
                full_hash: full,
                branches,
                subject: subject.to_string(),
                // %B carries trailing newlines; trim them
                message: message.join("\n").trim_end_matches('\n').to_string(),
                author,
                committer,
                timestamp: ts,
                committer_timestamp: cts,
                files: std::mem::take(files),
            };
            actions.clear();
            message.clear();
            send(commit)
        } else {
            true
        }
    };

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("gitlog: error reading git output: {e}");
                break;
            }
        }
        let line = line.trim_end_matches(['\n', '\r']);

        if let Some(rest) = line.strip_prefix(MARK) {
            if !flush(
                &mut pending,
                &subject,
                &mut message,
                &mut files,
                &mut actions,
            )
                || cancel.load(Ordering::Relaxed)
            {
                break;
            }
            let fields: Vec<&str> = rest.split(SEP).collect();
            // fields: 0=short-hash 1=full-hash 2=author 3=committer 4=author-ts
            //         5=committer-ts 6=subject 7=%B body
            if fields.len() < 8 {
                continue;
            }
            pending = Some((
                fields[0].to_string(),
                fields[1].to_string(),
                fields[2].to_string(),
                fields[3].to_string(),
                fields[4].parse().unwrap_or(0),
                fields[5].parse().unwrap_or(0),
            ));
            subject = fields[6].to_string();
            message = vec![fields[7].to_string()];
            continue;
        }

        if pending.is_none() {
            continue;
        }

        // raw line: ":<mode> <mode> <oldsha> <newsha>\t<STATUS>\t<path>"
        if line.starts_with(':') {
            if let Some((head, _rest)) = line[1..].split_once('\t') {
                // STATUS (A/M/D/R100/C/T) is the last space-separated token
                if let Some(status) = head.split_whitespace().last() {
                    let letter = status.chars().next().unwrap();
                    let action = match letter {
                        'A' | 'C' => Action::Added,
                        'D' => Action::Deleted,
                        'R' => Action::Renamed,
                        _ => Action::Modified,
                    };
                    actions.push_back(action);
                }
            }
            continue;
        }

        // numstat line: "<added>\t<deleted>\t<path>"  (dashes for binary)
        let mut parts = line.splitn(3, '\t');
        if let (Some(added_s), Some(deleted_s), Some(path)) =
            (parts.next(), parts.next(), parts.next())
        {
            // accept if both parse as numbers, or both are dashes (binary)
            let is_count = |s: &str| s.is_empty() || s.chars().all(|c| c.is_ascii_digit() || c == '-');
            if is_count(added_s) && is_count(deleted_s) {
                let action = actions.pop_front().unwrap_or(Action::Modified);
                files.push(FileStat {
                    name: path.to_string(),
                    added: added_s.parse().ok(),
                    deleted: deleted_s.parse().ok(),
                    action,
                });
                continue;
            }
        }

        // otherwise: continuation of the commit message
        message.push(line.to_string());
    }

    if !flush(
        &mut pending,
        &subject,
        &mut message,
        &mut files,
        &mut actions,
    ) {
        // receiver gone, fine
    }
    let _ = child.wait();
}

// ---- spreadsheet diffs via LibreOffice Calc ---------------------------------
//
// meld cannot show a meaningful diff of ODS/XLSX binaries. LibreOffice Calc has
// a built-in "Compare Sheets" feature (.uno:CompareDocuments) that marks every
// changed cell in the document and lists the changes; it is normally driven
// from a file-picker dialog, but the slot also accepts a URL argument, which a
// small Basic macro can pass. gitcommit installs that driver macro into the
// LibreOffice user profile ("My Macros") and starts:
//
//   libreoffice <work-file> macro:///Standard.GitcommitDiff.CompareWith(<head-url>)
//
// A document argument is required (a lone macro URL is never dispatched).
// The macro verifies that a Calc document is actually open before it
// dispatches, because with a first-start profile (Tip-of-the-Day dialog) it
// can otherwise run before the command-line document finished loading.
// Verified against LibreOffice 25.8: a running LibreOffice instance picks up
// newly written Basic modules lazily, so no restart is ever needed.

/// File extensions whose diffs LibreOffice Calc handles better than meld.
pub fn is_spreadsheet(path: &str) -> bool {
    // no .ots/.xlt: LibreOffice would open those as templates (new document)
    matches!(
        std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("ods") | Some("xlsx") | Some("xlsm") | Some("xls")
    )
}

/// Percent-encodes a path as a `file://` URL: the URL travels inside a
/// command-line macro argument, so blanks, commas, parentheses and URL
/// syntax characters must not survive literally (LibreOffice decodes them
/// again when it uses the URL).
pub fn file_url(p: &Path) -> String {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut url = String::from("file://");
    for b in abs.to_string_lossy().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~') {
            url.push(*b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

/// Basic source of the compare driver (module GitcommitDiff, sub CompareWith).
/// Kept minimal on purpose: iterating the open components or loading the
/// document from the macro itself crashes LibreOffice while the command-line
/// document is still loading, so it only uses a guarded ThisComponent.
const CALC_DRIVER: &str = "\
' Driver installed by gitcommit: runs Calc's built-in Compare Sheets on the
' working copy that gitcommit opened, against the HEAD copy (a file:// URL).
Sub CompareWith(sOtherUrl As String)
    Dim oDoc As Object
    oDoc = ThisComponent
    If IsNull(oDoc) Or IsEmpty(oDoc) Then Exit Sub
    If HasUnoInterfaces(oDoc, \"com.sun.star.lang.XServiceInfo\") Then
        If Not oDoc.supportsService(\"com.sun.star.sheet.SpreadsheetDocument\") Then
            Exit Sub
        End If
    Else
        Exit Sub
    End If
    Dim a(0) As New com.sun.star.beans.PropertyValue
    a(0).Name = \"URL\"
    a(0).Value = sOtherUrl
    Dim oHelper As Object
    oHelper = CreateUnoService(\"com.sun.star.frame.DispatchHelper\")
    oHelper.executeDispatch(oDoc.CurrentController.Frame, \".uno:CompareDocuments\", \"\", 0, a())
    ' The compare marks themselves mark the document as modified although the
    ' user changed nothing; clear that so closing does not ask to save. Real
    ' edits or accepting changes set the flag again.
    oDoc.setModified(False)
End Sub
";

/// XML-escapes text for a LibreOffice Basic module (.xba) file.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Standard library directory of the LibreOffice user profile ("My Macros").
/// Only the `basic` container of an already-initialised profile is trusted;
/// the Standard sub directory is then created on demand by the driver install.
pub fn lo_standard_lib_dir() -> Option<std::path::PathBuf> {
    let config = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => std::path::PathBuf::from(v),
        _ => {
            let home = std::env::var_os("HOME")?;
            std::path::PathBuf::from(home).join(".config")
        }
    };
    // "libreoffice/4" is the profile name of every LibreOffice since 4.x
    let basic = config.join("libreoffice").join("4").join("user").join("basic");
    basic.is_dir().then(|| basic.join("Standard"))
}

/// Writes the driver module into the profile's Standard library and registers
/// it in the library index; true when the macro can be invoked afterwards.
pub fn install_calc_driver(standard_dir: &Path) -> bool {
    if std::fs::create_dir_all(standard_dir).is_err() {
        return false;
    }
    let xba = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE script:module PUBLIC \"-//OpenOffice.org//DTD OfficeDocument 1.0//EN\" \"module.dtd\">\n\
         <script:module xmlns:script=\"http://openoffice.org/2000/script\" \
         script:name=\"GitcommitDiff\" script:language=\"StarBasic\">{}</script:module>",
        xml_escape(CALC_DRIVER)
    );
    if std::fs::write(standard_dir.join("GitcommitDiff.xba"), xba).is_err() {
        return false;
    }
    // register the module in the library index unless it is already listed
    let index = standard_dir.join("script.xlb");
    let current = std::fs::read_to_string(&index).unwrap_or_default();
    let updated = if current.contains("library:name=\"GitcommitDiff\"") {
        return true;
    } else if let Some(pos) = current.rfind("</library:library>") {
        format!(
            "{} <library:element library:name=\"GitcommitDiff\"/>\n{}",
            &current[..pos],
            &current[pos..]
        )
    } else {
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE library:library PUBLIC \"-//OpenOffice.org//DTD OfficeDocument 1.0//EN\" \"library.dtd\">\n\
         <library:library xmlns:library=\"http://openoffice.org/2000/library\" \
         library:name=\"Standard\" library:readonly=\"false\" library:passwordprotected=\"false\">\n\
         \x20<library:element library:name=\"GitcommitDiff\"/>\n\
         </library:library>"
            .to_string()
    };
    std::fs::write(&index, updated).is_ok()
}

/// Names under which the LibreOffice launcher is installed on typical distros.
const LO_BINARIES: [&str; 3] = ["libreoffice", "soffice", "localc"];

/// Runs one LibreOffice command line, trying each launcher name in turn.
fn spawn_libreoffice(args: &[&std::path::Path]) -> Result<(), String> {
    let mut last = None;
    for exe in LO_BINARIES {
        let mut cmd = Command::new(exe);
        cmd.args(args);
        match cmd.spawn() {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => last = Some(e),
        }
    }
    Err(match last {
        Some(e) => format!("cannot start LibreOffice: {e}"),
        None => format!(
            "no LibreOffice launcher found (tried {})",
            LO_BINARIES.join(", ")
        ),
    })
}

/// Opens `file` in LibreOffice without running a compare.
pub fn open_in_calc(file: &Path) -> Result<(), String> {
    spawn_libreoffice(&[file])
}

/// Opens `work_file` in LibreOffice Calc and runs its built-in Compare Sheets
/// against `other_file` (the HEAD copy). When the profile is not usable yet,
/// only the file is opened so the user can start the compare manually.
pub fn compare_with_calc(work_file: &Path, other_file: &Path) -> Result<(), String> {
    let macro_url = match lo_standard_lib_dir() {
        Some(dir) if install_calc_driver(&dir) => Some(format!(
            "macro:///Standard.GitcommitDiff.CompareWith({})",
            file_url(other_file)
        )),
        _ => {
            eprintln!(
                "gitcommit: LibreOffice profile not found, opening the file \
                 without comparison (use Sheet > Compare Spreadsheet)"
            );
            None
        }
    };
    match &macro_url {
        Some(m) => spawn_libreoffice(&[work_file, std::path::Path::new(m)]),
        None => open_in_calc(work_file),
    }
}
