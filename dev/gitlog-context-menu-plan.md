# gitlog history context menu - plan

Right-clicking a commit row in the `gitlog` history list (`src/main.rs`) opens a
context menu at the cursor with three entries plus a separator:

| Entry                                    | Action                                                        | Enabled when |
|------------------------------------------|---------------------------------------------------------------|--------------|
| Switch/checkout to this  /  Switch to `<branch>` | `git checkout <hash>` (detached) or `git checkout <branch>` | the commit is not the current HEAD |
| Create branch                            | popup with a branch-name input + "Switch to new branch" checkbox, then `git branch <name> <hash>` (+ checkout when checked) | always |
| ---------------------------------------- | separator                                                     |              |
| Edit commit                              | same as double-click: spawn `gitrebase <repo> <hash>`          | always |

Details:

- **Checkout target**: the *local* branch tips at the commit (see helper below;
  `Commit.branches` mixes local and remote branches, so it is not used here).
  When at least one local branch tip exists the label becomes
  `Switch to %{branch}` (first branch in refname order) and the action runs
  `git checkout <branch>`; otherwise `Switch/checkout to this` runs
  `git checkout <hash>` (detached HEAD). Multiple local branches at the same
  commit are possible (e.g. after a merge); the first one wins.
- **Checkout entry is disabled** when the clicked commit is the current HEAD
  (already checked out; compare the row's full hash against a new
  `head_hash` helper so abbreviations cannot mismatch).
- **Create branch** opens a dialog with the branch name and a
  `gtk::CheckButton` "Switch to new branch" (default unchecked). It always
  runs `git branch <name> <hash>`; when the checkbox is set it then also runs
  `git checkout <name>` (a checkout failure after a successful create is
  reported with the same error dialog; the branch stays created).
- Failures (checkout blocked by local changes, invalid/duplicate branch name)
  are shown in a modal error dialog with git's stderr, like gitcommit's
  context menu does.
- On success, both actions trigger the existing `start_load()` refresh so the
  window title (branch, `(detached @ …)`), the `[branch]` prefixes and the
  accent-colored tips update; `start_load` is already an `Arc<dyn Fn()>`
  cloned into the F5 handler and can be cloned into the menu handlers.
- Right-click does not change the tree selection (matches gitcommit's menu).

The menu itself reuses the proven gitcommit pattern (plain `gtk::Popover` with
`has_arrow(false)`, vertical `gtk::Box` with css classes `menu` and `ctx-menu`
of flat `gtk::Button` rows bound to a `gio::SimpleActionGroup`, positioned via
`set_pointing_to(Rectangle(x, y - 1, w, 1))` where
`w = popover.measure(Horizontal, -1).1`; see the code and comments in
`src/bin/gitcommit.rs`). `gtk::ModelButton` is not bound in gtk4-rs 0.11 and
`PopoverMenu` interferes with the tree keys, so plain buttons are the way.

## 1. New git helpers in `src/gitlog.rs`

Next to `branch_tips` / `current_branch` (uses the existing `run_git` /
`run_git_capture`):

```rust
/// Full 40-char hash of the current HEAD (`git rev-parse HEAD`).
pub fn head_hash(repo: &Path) -> Option<String> {
    // run_git_capture(repo, &["rev-parse", "HEAD"]); None when HEAD is
    // unborn (fresh repo with no commits)
}

/// Local branch names whose tip is exactly `hash` (empty when no local
/// branch points at it); refname order, e.g. ["main", "release"].
pub fn branches_at(repo: &Path, hash: &str) -> Vec<String> {
    // for-each-ref refs/heads --points-at <hash> --format=%(refname:short)
    // (run via run_git_capture-style Command, trim + filter empty lines)
}

/// Check out a commit (detached) or branch: `git checkout <target>`.
pub fn checkout(repo: &Path, target: &str) -> Result<(), String> {
    run_git(repo, &["checkout", target])
}

/// Create `name` at `hash` without checking it out.
pub fn create_branch(repo: &Path, name: &str, hash: &str) -> Result<(), String> {
    run_git(repo, &["branch", name, hash])
}
```

`run_git` already returns git's trimmed stderr as `Err(String)`, so the
actions can pipe failures straight into the error dialog.

## 2. Extract the double-click body (`src/main.rs`)

Move the body of the existing `log_tree.connect_row_activated` closure into a
free function so both paths share it:

```rust
/// Open `hash` in the gitrebase editor binary (sibling of the current
/// executable, PATH fallback), same as double-clicking the row.
fn open_edit_commit(repo: &str, rebase_bin: &std::path::Path, hash: &str) { /* spawn + eprintln on error */ }
```

`connect_row_activated` keeps its path->hash lookup and calls
`open_edit_commit`; the menu's "Edit commit" action does the same with the
hash snapshotted when the menu opens.

## 3. Error dialog helper

`src/main.rs` has none yet; copy gitcommit's:

```rust
fn error_dialog(parent: &gtk::Window, text: &str) {
    let dialog = gtk::MessageDialog::builder()
        .transient_for(parent)
        .modal(true)
        .message_type(gtk::MessageType::Error)
        .buttons(gtk::ButtonsType::Ok)
        .text(text)
        .build();
    dialog.connect_response(|dialog, _response| dialog.close());
    dialog.show();
}
```

(Check gitcommit's exact builder fields and mirror them.)

## 4. Menu + actions (in `connect_activate`, after `log_tree` is built)

- One `gtk::Popover` per window, parented to `log_tree`, with action group
  `"ctx"` inserted (`popover.insert_action_group("ctx", Some(&actions))`).
- Buttons: `ctx.checkout`, `ctx.create-branch`, separator
  (`gtk::Separator::new(gtk::Orientation::Horizontal)`), `ctx.edit-commit`.
  The gio crate has no action-label binding (no `ActionExt::set_label`, and
  `set_property("label", ...)` panics on GSimpleAction), so the checkout
  button carries its own label and the gesture handler re-sets it per row
  via `Button::set_label` (an action without a label does not override the
  button's text); sensitivity still follows the action. All static labels
  come from `t!(...)`.
- Snapshot state when the menu opens:

```rust
let ctx_commit: Rc<std::cell::RefCell<Option<(String /*hash*/, bool /*local_tip*/)>>> =
    Rc::default();
```

  In the gesture handler read the row (filtered-model path ->
  `log_filter.convert_path_to_child_path` -> `log_store.iter`), get `LOG_HASH`
  (the abbreviated hash is a valid rev for checkout/branch), look the
  `full_hash` up in `ui.commits` (via `LOG_IDX`) and compute:
  `is_head = Some(full_hash) == gl::head_hash(&repo).as_deref()`,
  `local_tip = !gl::branches_at(&repo, &hash).is_empty()` plus the branch
  name for the label. `act_checkout.set_enabled(!is_head)`.

- Action handlers (all borrow `ctx_commit`; no-op while `None`):
  - `checkout`: target = local branch name if present else the hash;
    `gl::checkout(&repo, &target)`; on `Err(e)` ->
    `error_dialog(&window, &t!("error.checkout_failed", error = &e))`; on ok
    -> `start_load()` (clone of the F5 closure).
  - `create-branch`: open the branch-name dialog below.
  - `edit-commit`: `open_edit_commit(&repo, &rebase_bin, &hash)`.
- CSS: add the three `.ctx-menu` rules from `src/bin/gitcommit.rs` to the
  existing `CssProvider` in `main.rs` (it currently only has the scrollbar
  and pane-separator rules).

## 5. Branch-name dialog

A modal `gtk::Dialog` titled `t!("ctx.create_branch")` with:

- content area: a vertical `gtk::Box` holding
  - a `gtk::Entry` (placeholder `t!("ctx.branch_placeholder")`,
    e.g. "branch-name"), width ~320, and
  - a `gtk::CheckButton` `t!("ctx.switch_to_new")` ("Switch to new branch",
    default **unchecked**).
- buttons: Cancel + OK (`t!("dialog.create")`, "Create"); OK is
  `sensitive(true)`, the handler ignores empty input rather than disabling.
- Pattern (no `Dialog::run()` in this gtk-rs version):
  `connect_response` -> on OK read + trim the entry and the checkbox state,
  on Cancel just `dialog.close()`; `set_property("modal", &true)`;
  `set_transient_for(&window)`; `show()`. Enter in the entry activates OK via
  `entry.connect_activate(move |e| dialog.response(gtk::ResponseType::Ok))`
  (capture a clone of the dialog; `response` triggers the same handler).
  The dialog is shown with `present()` instead of `show()`: `present()`
  asks the window manager to activate the dialog, so keyboard input goes
  to it immediately (with plain `show()` the entry appeared focused but
  the WM never gave the window focus - the user had to click first).
  In-window focus comes from building the dialog with
  `.focus_widget(&entry)` (applied at map time). The same `present()`
  applies to `error_dialog`.
- On OK: `gl::create_branch(&repo, &name, &hash)`; `Err(e)` ->
  `error_dialog` with `t!("error.create_branch_failed", error = &e)` and keep
  the input dialog closed (simplest; do not re-open). When the checkbox was
  set, follow up with `gl::checkout(&repo, &name)`; its `Err(e)` gets
  `error.checkout_failed` (the branch remains created either way). On
  success -> `start_load()` so the new `[branch]` prefix / window title
  appear.

## 6. Right-click gesture

Same shape as gitcommit's (see its plan §5):

```rust
let gesture = gtk::GestureClick::new();
gesture.set_button(gdk::BUTTON_SECONDARY);
gesture.connect_released(move |_g, _n, x, y| { /* snapshot, enable, position, popup */ });
log_tree.add_controller(gesture);
```

No row under the cursor -> return without popping up.

## 7. Localization

Add to **all seven** locale files (`locales/{en,de,fr,es,it,nl,pt}.json`,
2-space indent, `%{name}` placeholders):

- `ctx.checkout` (en "Switch/checkout to this", de "Wechseln/auschecken")
- `ctx.checkout_branch` (en "Switch to %{branch}", de "Wechseln zu %{branch}")
- `ctx.create_branch` (en "Create branch", de "Branch erstellen")
- `ctx.branch_placeholder` (en "branch-name", de "Branch-Name")
- `ctx.switch_to_new` (en "Switch to new branch", de "Zum neuen Branch wechseln")
- `ctx.edit_commit` (en "Edit commit", de "Commit bearbeiten")
- `dialog.create` (en "Create", de "Erstellen") - there is no generic
  "create"/"ok" key yet, so it is added
- `error.checkout_failed` (en "Checkout failed: %{error}", de "Checkout fehlgeschlagen: %{error}")
- `error.create_branch_failed` (en "Branch creation failed: %{error}", de "Branch-Erstellung fehlgeschlagen: %{error}")

`tests/translations.rs`: add the new keys to the key-coverage list and an
en/de value assertion in the existing ctx.* test.

## 8. Tests (tests/gitlog.rs, logic level; fixtures via tests/common)

- `branches_at_lists_local_tips_only`: create two local branches at one
  commit plus a remote-tracking ref (or just a second local branch);
  `branches_at` returns only the local names; a commit no local branch
  points at returns `[]`.
- `checkout_detaches_and_creates_branch`: `checkout(repo, &hash)` detaches
  HEAD at that commit (`current_branch` == ""); `create_branch(repo, "neu",
  &hash)` then `checkout(repo, "neu")` lands on the branch at that commit.
- `checkout_conflict_with_local_changes_errors`: modify a tracked file in a
  way that conflicts with the target commit, `checkout` returns `Err` with a
  non-empty message, HEAD unchanged.
- `head_hash_matches_current_head`: `head_hash` equals
  `git rev-parse HEAD` on a normal repo and on a detached checkout.
- GUI smoke check (headless, per project convention): Xvfb + `import`
  screenshots; seed the menu via a temporary `glib::timeout_add_local` that
  pops the popover at a fixed position (xdotool right-clicks do not reach
  the GTK window); verify separator placement, that both checkout labels
  appear for tip and non-tip rows, that the checkout entry is insensitive on
  the HEAD row, and that the dialog shows name input + checkbox; remove the
  hack afterwards.

## 9. Docs

Update the feature sentence in `README.md` (line ~61 mentions the
double-click into gitrebase) to mention the right-click menu.

## Commit

Single commit once reviewed (message past tense, e.g. "Added right-click
context menu to the gitlog history list"); do not commit before the user asks.