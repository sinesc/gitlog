//! Integration tests for the stash helpers in `src/gitlog.rs` (see
//! dev/gitstash-plan.md): a fresh repo, dirty worktrees and stash entries
//! in temporary directories.

mod common;

use common::{git, init_repo, write};
use gitlog::gitlog::{stash_apply, stash_list, stash_pop, stash_push};

/// A repo with one commit whose worktree has an uncommitted modification
/// of a.txt (and optionally a new untracked file).
fn dirty_repo(tag: &str, untracked: bool) -> std::path::PathBuf {
    let repo = init_repo(tag);
    write(&repo, "a.txt", "line1\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "first commit"]);
    write(&repo, "a.txt", "line1\nline2\n");
    if untracked {
        write(&repo, "new.txt", "untracked\n");
    }
    repo
}

#[test]
fn stash_list_empty_on_fresh_repo() {
    let repo = init_repo("stash-empty");
    assert!(stash_list(&repo).is_empty());
}

#[test]
fn push_creates_entry_and_cleans_worktree() {
    let repo = dirty_repo("stash-push", false);
    stash_push(&repo, None, false).unwrap();

    let list = stash_list(&repo);
    assert_eq!(list.len(), 1);
    let e = &list[0];
    assert_eq!(e.index, 0);
    assert_eq!(e.id, "stash@{0}");
    assert!(e.subject.starts_with("WIP on main"), "{}", e.subject);
    assert!(e.timestamp > 0);
    // the modification is gone from the worktree
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "line1\n");
}

#[test]
fn push_include_untracked() {
    let repo = dirty_repo("stash-untracked", true);

    // without the flag the untracked file stays behind
    stash_push(&repo, None, false).unwrap();
    assert!(repo.join("new.txt").exists());
    assert_eq!(stash_list(&repo).len(), 1);

    // ... so a second plain push finds "nothing to stash" (entry stays)
    stash_push(&repo, None, false).unwrap();
    assert_eq!(stash_list(&repo).len(), 1);

    // with the flag the untracked file is stashed too
    stash_push(&repo, None, true).unwrap();
    assert!(!repo.join("new.txt").exists());
    assert_eq!(stash_list(&repo).len(), 2);
    assert_eq!(stash_list(&repo)[0].id, "stash@{0}");
    assert_eq!(stash_list(&repo)[1].id, "stash@{1}");

    // popping both restores everything (newest first)
    stash_pop(&repo, 0).unwrap();
    stash_pop(&repo, 0).unwrap();
    assert!(stash_list(&repo).is_empty());
    assert!(repo.join("new.txt").exists());
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "line1\nline2\n");
}

#[test]
fn two_pushes_are_listed_newest_first() {
    let repo = dirty_repo("stash-two", false);
    stash_push(&repo, None, false).unwrap();
    write(&repo, "a.txt", "line1\nline2\nline3\n");
    stash_push(&repo, None, false).unwrap();

    let list = stash_list(&repo);
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "stash@{0}");
    assert_eq!(list[0].index, 0);
    assert_eq!(list[1].id, "stash@{1}");
    assert_eq!(list[1].index, 1);
    // timestamps can be equal within one second: only check the order
    assert!(list[0].timestamp >= list[1].timestamp);
    // the newest entry holds the newest state
    let subject = &list[0].subject;
    assert!(subject.starts_with("WIP on main"), "{subject}");
}

#[test]
fn push_with_message_sets_the_subject() {
    let repo = dirty_repo("stash-msg", false);
    stash_push(&repo, Some("my work in progress"), false).unwrap();

    let list = stash_list(&repo);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].subject, "On main: my work in progress");
}

#[test]
fn apply_keeps_entry_pop_removes_it() {
    let repo = dirty_repo("stash-apply", false);
    stash_push(&repo, None, false).unwrap();

    // apply restores the change but keeps the entry
    stash_apply(&repo, 0).unwrap();
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "line1\nline2\n");
    assert_eq!(stash_list(&repo).len(), 1);

    // pop restores the change and drops the entry
    write(&repo, "a.txt", "line1\n");
    stash_pop(&repo, 0).unwrap();
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "line1\nline2\n");
    assert!(stash_list(&repo).is_empty());
}

#[test]
fn pop_renumbers_remaining_entries() {
    let repo = dirty_repo("stash-renumber", false);
    stash_push(&repo, None, false).unwrap();
    write(&repo, "a.txt", "line1\nline2\nline3\n");
    stash_push(&repo, None, false).unwrap();

    // dropping the newest makes the older one stash@{0}
    stash_pop(&repo, 0).unwrap();
    let list = stash_list(&repo);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "stash@{0}");
    assert_eq!(list[0].index, 0);
}

#[test]
fn out_of_range_index_is_an_error() {
    let repo = dirty_repo("stash-range", false);
    stash_push(&repo, None, false).unwrap();
    assert!(stash_apply(&repo, 5).is_err());
    assert!(stash_pop(&repo, 5).is_err());
}