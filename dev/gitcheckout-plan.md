# Plan: `gitcheckout` (checkout window)

Adds a sixth binary `src/bin/gitcheckout.rs` (auto-discovered by cargo, no
`Cargo.toml` change), UI layout cloned from `gitpush`/`gitpull`: a small
form window with grouped `GtkFrame` sections and Cancel/Checkout buttons at
the bottom. All git logic goes into `src/gitlog.rs` (testable), the binary
only wires widgets to it (existing rule of thumb).

## 1. UI layout

Mirrors `gitpush` exactly: `default_width(720)`, no default height, `vexpand`
form box so the buttons stay at the bottom, same CSS provider (12px scrollbar
sliders + `.checkout-buttons { margin: 6px; }`), app id
`dev.example.gitcheckout`, `NON_UNIQUE` flag, same CLI pattern
(`gitcheckout <folder>`, canonicalize + `is_repo`, `run_with_args(&[prog])`),
same locale detection (`i18n::detect_locale`), same selectable-text
`error_dialog` helper (copied from gitpush; helpers cannot be shared across
binaries).

```
Window  title: t!("checkout.title", branch)  -> "git checkout - main"
└─ Box(vertical)
   ├─ Frame "Checkout"  (checkout.group.target)
   │  ├─ Row: RadioButton "Branch" + ComboBoxText (hexpand)
   │  │        local branches (plain names), then remote branches
   │  │        ("origin/foo"), each group sorted alphabetically;
   │  │        *refs/remotes/*/HEAD* skipped (gl::branches_all)
   │  ├─ Row: RadioButton "Tag" + ComboBoxText (hexpand, gl::tags_list)
   │  └─ Row: RadioButton "Commit" + Entry (hexpand,
   │           placeholder t!("checkout.commit_hash"))
   ├─ Frame "Options"  (checkout.group.options)
   │  ├─ Row: CheckButton "Create new branch" + Entry (hexpand,
   │  │        placeholder t!("checkout.new_branch_name"))
   │  ├─ CheckButton "Track remote"            (margin_start 24)
   │  └─ CheckButton "Overwrite branch if exists" (margin_start 24)
   └─ Box(horizontal, end-aligned): Button "Cancel" | Button "Checkout"
      (suggested-action)
```

- Radio group: three `gtk::CheckButton`s, the 2nd/3rd joined via
  `.group(&branch_radio)` (the gitpull "action radios" pattern - a joined
  CheckButton renders as a radio in GTK 4). Default active = Branch.
- Branch combo: items from a new `gl::branches_all()` returning
  `Vec<(String, bool)>` (display name, is_remote), keeping the flag in a
  parallel `Vec<bool>` in the binary so "Track remote" can detect a remote
  selection. Active item = the current branch (`gl::current_branch()`) when
  present, else index 0.
- Tag combo: active = index 0. Commit entry: empty.
- Initial sensitivity (recomputed by one `update_sensitivity()` fn):
  - tag combo / commit entry insensitive (Branch radio active);
  - new-branch entry, "Track remote", "Overwrite" insensitive.

### Sensitivity rules (recomputed on every radio toggle, branch-combo
### change and "Create new branch" toggle)

| control                | sensitive when |
|------------------------|----------------|
| branch combo           | Branch radio active |
| tag combo              | Tag radio active |
| commit entry           | Commit radio active |
| new-branch entry       | "Create new branch" checked |
| overwrite check        | "Create new branch" checked |
| track remote check     | Branch radio active AND selected branch entry is remote |

On becoming insensitive the widgets are also **unchecked/cleared is NOT
needed for combos**; follow the gitpull pattern and `set_active(false)` the
checkboxes that just became insensitive so stale state never leaks into the
command. Selecting a different branch entry re-evaluates the Track rule
(e.g. switching from `origin/x` to local `x` unchecks Track).

## 2. Command construction (data layer, `src/gitlog.rs`)

```rust
/// (display name, is_remote) for all branches: local first (sorted),
/// then remote-tracking branches as "remote/branch" (sorted). Skips
/// refs/remotes/*/HEAD symbolic refs.
pub fn branches_all(repo: &Path) -> Vec<(String, bool)> {
    // git for-each-ref refs/heads refs/remotes
    //     --format=%(refname)%x01%(refname:short)
    // refs/heads/<n>  -> (n, false);  refs/remotes/<r>/<b> -> (r/b, true)
    // skip refnames ending in "/HEAD"; collect, sort each group by name
}

/// All tag names, alphabetically.
pub fn tags_list(repo: &Path) -> Vec<String> {
    // git tag --sort=refname
}

/// Options for one checkout (see the matrix below).
pub struct CheckoutOpts {
    pub create: Option<String>, // -b/-B <name> <target>
    pub track: bool,            // --track (remote target, no create)
    pub detach: bool,           // --detach (remote target, no create, no track)
    pub overwrite: bool,        // -B instead of -b
}

/// git checkout with options; `target` is a branch name ("origin/foo"),
/// a tag or a commit hash.
pub fn checkout_opts(
    repo: &Path,
    target: &str,
    opts: &CheckoutOpts,
) -> Result<(), String> {
    let mut args = vec!["checkout".to_string()];
    if opts.track { args.push("--track".into()); }
    if opts.detach { args.push("--detach".into()); }
    match (&opts.create, opts.overwrite) {
        (Some(n), true)  => { args.push("-B".into()); args.push(n.clone()); }
        (Some(n), false) => { args.push("-b".into()); args.push(n.clone()); }
        (None, _) => {}
    }
    args.push(target.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_git(repo, &refs)
}
```

### Command matrix (built in the binary from the widgets)

| mode / state                       | command |
|------------------------------------|---------|
| local branch                       | `checkout <branch>` |
| remote branch, Track on            | `checkout --track <remote/branch>` (DWIM: creates a local tracking branch) |
| remote branch, Track off           | `checkout --detach <remote/branch>` |
| tag                                | `checkout <tag>` (git detaches by itself) |
| commit hash                        | `checkout <hash>` |
| + "Create new branch" (`name`)     | prepend `-b <name>` (`-B <name>` with Overwrite) before the target |
| + Create-new + remote target, Track on  | `checkout --track -b <name> <remote/branch>` (new branch with upstream set) |

(Detach is never combined with Create-new: a new branch is checked out, so
it cannot be detached.)

### Execution

Checkout is a local, fast operation (no network) and runs **synchronously
on the main thread** - no background thread/busy guard/process-exit dance
like gitpush: an interrupted `git checkout` can leave a half-updated
worktree, so killing the process mid-flight would be wrong, and a plain
blocking call keeps the semantics exact. On `Err` show `error_dialog` with
the existing `error.checkout_failed` key; on `Ok` close the window.

### Validation on the Checkout click (before running git)

- Branch/Tag mode: combo has an active item (guaranteed unless the repo has
  no branches/tags at all - then show `checkout.error.empty_target`).
- Commit mode: entry non-empty after trim, else
  `checkout.error.empty_commit`.
- "Create new branch" checked: name non-empty after trim, else
  `checkout.error.empty_new_branch`. (Invalid branch names are rejected by
  git itself and land in the error dialog.)

## 3. i18n (all 7 locales in lockstep: en, de, fr, es, it, nl, pt)

New keys (en values):

```json
"checkout.title":                 "git checkout - %{branch}",
"checkout.group.target":          "Checkout",
"checkout.group.options":         "Options",
"checkout.branch":                "Branch",
"checkout.tag":                   "Tag",
"checkout.commit":                "Commit",
"checkout.commit_hash":           "commit hash",
"checkout.new_branch":            "Create new branch",
"checkout.new_branch_name":       "new branch name",
"checkout.track_remote":          "Track remote",
"checkout.overwrite":             "Overwrite branch if exists",
"checkout.cancel":                "Cancel",
"checkout.checkout":              "Checkout",
"checkout.error.empty_target":    "There is nothing to check out.",
"checkout.error.empty_commit":    "Enter a commit hash.",
"checkout.error.empty_new_branch":"Enter a name for the new branch."
```

Reuse existing keys: `error.checkout_failed` ("Checkout failed: %{error}"),
`error.close`. `src/i18n.rs` / locale machinery unchanged. Add
`checkout_title_resolves_in_every_locale`-style tests in
`tests/translations.rs` (explicit `locale = "..."`, never touch the global
locale).

## 4. Tests (`tests/gitlog.rs` + shared fixtures in `tests/common/`)

- `branches_all`: fixture with local branches `main` + `feature`, bare
  remote with `alpha`/`beta` fetched (plus a symbolic `origin/HEAD`):
  result = `[("feature",false),("main",false),("alpha",true),("beta",true)]`
  (local group first, each sorted, no HEAD phantom).
- `tags_list`: two tags -> sorted order.
- `checkout_opts` matrix (e2e on fixtures):
  - local branch: `current_branch()` switches;
  - remote + track: `upstream_of()` is `Some(("origin","foo"))` afterwards;
  - remote + detach: `current_branch()` reports detached HEAD and
    `head_hash()` == remote tip;
  - tag: detached at the tagged commit;
  - commit hash: detached at that hash;
  - `-b`: new branch created and checked out at the target commit, source
    branch untouched;
  - `-B`: pre-existing branch at another commit is reset to the target
    (verify via `head_hash()`).

Manual GUI checklist (Xvfb + `import` screenshots per project notes):
default state, radio switching sensitivity, Track enabling only on remote
selection, create-new gating of name/overwrite, successful local checkout,
remote checkout with/without track, error dialog on a bogus hash.

## 5. Packaging & docs

- `build.sh`: add
  `target/release/gitcheckout [path-to-git-repo]  # checkout window`
  to the "Run with" block.
- `install.sh`: `install -m 0755 target/release/gitcheckout "$BIN_DIR/gitcheckout"`,
  one summary `echo` line.
- `README.md`: `gitcheckout` in the binary list and the Run-with examples.
- `AGENTS.md`: binary list sentence gains `gitcheckout`.
- `res/gitcheckout.nemo_action`: clone of `gitpush.nemo_action` with
  `Name=Git Checkout`, `Exec=gitcheckout %F`, same `Conditions=exec
  <check-git-dir.sh "%F">`.
- `install.sh`: `gitcheckout_comment` in every locale `case` arm, the
  `install_action` line, binary install + the two summary `echo` lines.

## 6. Milestones

1. **Data layer**: `branches_all`, `tags_list`, `CheckoutOpts` +
   `checkout_opts` in `src/gitlog.rs` + §4 tests green.
2. **i18n**: keys in all 7 locales + translation tests.
3. **UI**: `src/bin/gitcheckout.rs` (form layout, radios, combos, entry,
   sensitivity rules, validation), checkout wiring, error dialog.
4. **Packaging & docs** (§5) + manual GUI test run.

## 7. Open questions (resolved by this plan - flag anything you disagree with)

- **Branch list content**: local branches first, then remote-tracking
  branches, each alphabetically sorted; remote entries shown as
  `origin/branch`. Lists come from the *existing* remote-tracking refs -
  gitcheckout does NOT fetch first (a stale list can be refreshed by
  running gitpull first). Say the word if you want a fetch on startup.
- **"Track remote" + "Create new branch"**: compatible. Track is sensitive
  whenever the selected branch entry is remote; it sets the upstream of the
  resulting local branch - the DWIM branch (no Create-new) or the newly
  named one (`checkout --track -b <name> <remote/branch>`). With Create-new
  and Track off the new branch simply starts at the remote ref without an
  upstream.
- **No background thread**: checkout runs synchronously (blocks the window
  briefly on huge checkouts); rationale in §2.