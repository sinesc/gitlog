# Plan: `gitstash` (stash window)

Adds a seventh binary `src/bin/gitstash.rs` (auto-discovered by cargo, no
`Cargo.toml` change): a small window like `gitcheckout` with a
`GtkFrame` of three radio rows (Push with an "include untracked" checkbox /
Pop / Apply + dropdown of stash references), a list of all stash entries
below, and Cancel/action buttons at the bottom. All git logic goes into `src/gitlog.rs` (testable), the binary
only wires widgets to it (existing rule of thumb).

## 1. Library: `src/gitlog.rs`

```rust
/// One entry of the stash list, newest first (the order of refs/stash).
pub struct StashEntry {
    pub index: usize,     // 0 for stash@{0}
    pub id: String,       // "stash@{0}"
    pub subject: String,  // "WIP on main: abc1234 last commit subject"
    pub timestamp: i64,   // creation time, unix seconds
}

pub fn stash_list(repo: &Path) -> Vec<StashEntry> {
    // git stash list --format=%gd%x1f%s%x1f%ct  (one entry per line,
    // fields separated by 0x1f; empty output -> empty Vec)
    // id = "%gd" -> "stash@{n}", index parsed from it.
}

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

pub fn stash_pop(repo: &Path, index: usize) -> Result<(), String> {
    run_git(repo, &["stash", "pop", &format!("stash@{{{index}}}")])
}

pub fn stash_apply(repo: &Path, index: usize) -> Result<(), String> {
    run_git(repo, &["stash", "apply", &format!("stash@{{{index}}}")])
}
```

Notes:

- `git stash list` forwards its options to `git log`, so `--format` works;
  `%ct` is the stash commit's creation time in unix seconds. Display format
  is the binary's job (see below), so the library returns raw `i64`.
- Push is `git stash push`, optionally with `--message` (the entry in the
  Push row; omitted when empty) and `--include-untracked` (the checkbox
  below it); without the flag git stashes tracked changes only.
- All actions are local operations: no network, no editor (unlike pull,
  `git stash pop/apply` never opens one).

## 2. UI layout (`src/bin/gitstash.rs`)

Cloned from `gitcheckout` (same module skeleton): `default_width(720)`,
`default_height(400)` (gives the stash list more room), `vexpand` on the list's scrolled window so the buttons stay
at the bottom, same CSS provider (12px scrollbar sliders +
`.stash-buttons { margin: 6px; }`), app id `dev.example.gitstash`,
`NON_UNIQUE` flag, CLI pattern `gitstash <folder>` (canonicalize +
`is_repo`, `run_with_args(&[prog])`), locale detection via
`i18n::detect_locale`, same selectable-text `error_dialog` helper (copied
from gitcheckout; helpers cannot be shared across binaries).

```
Window  title: t!("stash.title")  -> "git stash"
└─ Box(vertical)
   ├─ Frame "Stash"  (stash.group.stash)
   │  ├─ Row: radio "Push" + Entry (hexpand, placeholder t!("stash.message"))
   │  ├─ CheckButton "Include untracked" (margin_start 24; a plain
   │  │        CheckButton, NOT part of the radio group; both it and the
   │  │        message entry are sensitive only while Push is active)
   │  ├─ Row: radio "Pop"
   │  ├─ Row: radio "Apply" + ComboBoxText (hexpand)
   │  │        filled with the stash ids, "stash@{0}" first
   │  └─ (radio rows use the gitcheckout add_radio_row helper;
   │      radios are joined CheckButtons - the established pattern here)
   ├─ ScrolledWindow (vexpand) > TreeView, 3 columns, NO sort headers:
   │  │  "Stash"   -> StashEntry.id
   │  │  "Message" -> StashEntry.subject
   │  │  "Created" -> i18n::format_timestamp(ts, locale)
   │  └─ ListStore<[&str, &str, &str]>; rows appended newest-first,
   │     first row selected initially
   └─ Box(horizontal, end-aligned): Button "Cancel" | action Button
      (suggested-action, label = "Push"/"Pop"/"Apply" per the active radio)
```

- `GtkTreeView` (confirmed): the codebase only uses TreeView so far and the
  data is a small table - `git stash list` order (newest first) is shown
  as-is, no column sorting.
- One `update_state()` fn recomputes everything on radio toggle / selection
  change:
  - action button label = label of the active radio's action;
  - dropdown sensitive only when the Apply radio is active and stashes exist;
  - Pop/Apply radios insensitive when there are no stashes (Push always on);
  - action button insensitive when (Pop or Apply active) and nothing is
    selected (cannot normally happen: first entry is pre-selected and Pop/
    Apply are disabled with an empty list).
- Selection <-> dropdown sync, both directions, guarded against loops with
  a `Cell<bool>` flag:
  - message entry and the checkbox are sensitive only while Push is active;
  - combo `connect_changed` -> `tree_selection.select_path(&TreePath::from_indices(&[index]))`;
    (NOTE: `TreePath::from_string("[0]")` returns `None` on this GTK build -
    use `from_indices`);
  - selection `connect_changed` -> `combo.set_active(Some(i))`;
  - setting the same index/path re-emits nothing, but the guard makes it
    robust anyway (the gitcheckout sensitivity pattern).
- Action button handler, synchronous like gitcheckout:
  - Push   -> `gl::stash_push(&repo, message, untracked)` where `message`
    is the trimmed entry text as `Some` (or `None` when empty);
    git exits 0 with "No local changes to save" when there is nothing to
    stash - not an error, just close;
  - Pop    -> `gl::stash_pop(&repo, index)`;
  - Apply  -> `gl::stash_apply(&repo, index)`;
  - `Ok` -> `win.close()`; `Err(e)` -> `error_dialog` with
    `t!("stash.error.failed", error = &e)` (a failing pop keeps the stash
    entry, the user can retry or resolve conflicts; the window stays open
    only for errors).

## 3. i18n: `locales/*.json` (all 7, lockstep, `%{name}` placeholders)

Add to each of en/de/fr/es/it/nl/pt (next to the existing `checkout.*`
block):

```json
"stash.title": "git stash",
"stash.group.stash": "Stash",
"stash.push": "Push",
"stash.pop": "Pop",
"stash.apply": "Apply",
"stash.cancel": "Cancel",
"stash.col.id": "Stash",
"stash.col.message": "Message",
"stash.col.created": "Created",
"stash.include_untracked": "Include untracked files",
"stash.message": "message",
"stash.error.failed": "Stash action failed: %{error}"
```

(Only `stash.title`, `stash.error.failed` and the column headers are real
translations per language; Push/Pop/Apply stay English in all locales, as
git terms.)

## 4. Tests: `tests/gitstash.rs` (new integration test binary, auto-discovered)

Uses `tests/common/mod.rs` helpers (`init_repo`, `git`, `git_out`; create a
repo with an initial commit and a dirty worktree per test):

- `stash_list` on a fresh repo -> empty vec;
- dirty worktree + `stash_push(Some("my work in progress"), false)` ->
  subject is exactly "On main: my work in progress";
- dirty worktree + `stash_push(None, false)` -> one entry: id `stash@{0}`, subject
  starts with `"WIP on <branch>"`, timestamp > 0, worktree clean again;
- dirty worktree + new untracked file + `stash_push(None, false)` -> the
  untracked file stays in the worktree; `stash_push(None, true)` -> it is
  stashed (and restored by `stash_pop`);
- two pushes -> `stash@{0}`/`stash@{1}` with descending timestamps
  (timestamps can be equal within one second: assert only the ids/order);
- `stash_apply` -> changes back in the worktree, entry still listed;
- `stash_pop` -> changes back, entry gone (and remaining entries renumber);
- error paths: pop/apply with an out-of-range index returns `Err`.

Run: `cargo test --test gitstash` (cargo lives in `~/.cargo/bin`, or use
`./build.sh`).

## 5. Install / Nemo integration

- `install.sh`: add `install -m 0755 "$TARGET_DIR/release/gitstash" "$BIN_DIR/gitstash"`,
  a `gitstash_comment` translation in all 7 locale branches of the case,
  and `install_action res/gitstash.nemo_action "$gitstash_comment"`.
- New `res/gitstash.nemo_action`, cloned from `res/gitcheckout.nemo_action`
  with `Name=Git Stash`, `Exec=gitstash %F`. The `Conditions=` line must
  keep the whole `exec <check-git-dir.sh "%F">` wrapped in double quotes
  (quotes and `<...>` wrap the entire value - existing gotcha).
