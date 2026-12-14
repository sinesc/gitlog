use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

extern crate gtk4 as gtk;

use gtk::glib;
use gtk::prelude::*;
use rust_i18n::t;

rust_i18n::i18n!("locales", fallback = "en");

use gitlog::gitlog as gl;
use gitlog::i18n;

const LOG_HASH: u32 = 0;
const LOG_SUBJECT: u32 = 1;
const LOG_COMMITTER: u32 = 2;
const LOG_DATE: u32 = 3;
const LOG_IDX: u32 = 4; // index into the commit cache (hidden)
const LOG_TIP: u32 = 5; // 1 if the commit is a branch tip (hidden)
const LOG_SEARCH: u32 = 6; // lowercase "hash subject author committer" for the filter (hidden)

const F_NAME: u32 = 0;
const F_ADDED: u32 = 1;
const F_DELETED: u32 = 2;
const F_SIZE: u32 = 3;
const F_ACTION: u32 = 4;

type SizeCache = HashMap<String, HashMap<String, u64>>;

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Renames are displayed as "old => new"; the tree only knows the new path.
fn lookup_path(display_name: &str) -> &str {
    display_name.rsplit("=>").next().unwrap_or(display_name).trim()
}

/// The pre-rename path of a rename ("a => b" -> "a"); "b" otherwise.
fn lookup_old_path(display_name: &str) -> &str {
    display_name.split("=>").next().unwrap_or(display_name).trim()
}

/// Writes the blob of `path` at `rev` to `dest`; false when the file does
/// not exist at that revision (i.e. it was added or deleted at that side).
fn write_blob(repo: &std::path::Path, rev: &str, path: &str, dest: &std::path::Path) -> bool {
    let Ok(out) = std::process::Command::new("git")
        .args(["-C", &repo.to_string_lossy().into_owned(), "show", &format!("{rev}:{path}")])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    std::fs::write(dest, &out.stdout).is_ok()
}

fn numstat(n: Option<i64>) -> String {
    match n {
        Some(0) => "0".into(),
        Some(n) => n.to_string(),
        None => "•".into(), // binary file
    }
}

/// Localized label for a file change action, looked up in the locale files.
fn action_label(action: gl::Action) -> String {
    match action {
        gl::Action::Added => t!("action.added").into_owned(),
        gl::Action::Modified => t!("action.modified").into_owned(),
        gl::Action::Deleted => t!("action.deleted").into_owned(),
        gl::Action::Renamed => t!("action.renamed").into_owned(),
    }
}

fn add_text_column(
    tree: &gtk::TreeView,
    title: &str,
    col: u32,
    expand: bool,
    ellipsize: bool,
    cell: &gtk::CellRendererText,
) {
    let column = gtk::TreeViewColumn::builder().title(title).build();
    if ellipsize {
        // keep long text from pushing the other columns off-screen
        cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
    }
    column.pack_start(cell, !expand);
    column.add_attribute(cell, "text", col as i32);
    column.set_expand(expand);
    tree.append_column(&column);
}

/// Expanding text columns use a fixed base width (grow, never shrink the
/// neighbours) instead of their natural (full-text) width.
fn make_expanding(tree: &gtk::TreeView, col: u32, base_width: i32) {
    if let Some(c) = tree.columns().get(col as usize) {
        c.set_sizing(gtk::TreeViewColumnSizing::Fixed);
        c.set_fixed_width(base_width);
    }
}

/// Messages from background threads, drained on the main loop.
enum Msg {
    Commit(gl::Commit),
    Sizes { hash: String, map: HashMap<String, u64> },
}

/// The commit the history context menu was opened for.
#[derive(Clone)]
struct CtxCommit {
    /// Abbreviated hash, as shown in the list (a valid rev)
    hash: String,
    /// First local branch whose tip is this commit (the checkout target;
    /// `None` means the commit is checked out detached)
    branch: Option<String>,
}

fn error_dialog(parent: &gtk::Window, text: &str) {
    let dialog = gtk::MessageDialog::builder()
        .transient_for(parent)
        .message_type(gtk::MessageType::Error)
        .text(text)
        .buttons(gtk::ButtonsType::Ok)
        .build();
    dialog.set_property("modal", &true);
    dialog.connect_response(|dialog, _response| dialog.close());
    // present() so the error dialog is activated (and comes to front)
    // without the user having to click it first
    dialog.present();
}

/// Open one commit's details in the gitrebase editor binary; the action
/// behind double-clicking a history row and the context menu's
/// "Edit commit" entry.
fn open_edit_commit(repo: &std::path::Path, rebase_bin: &std::path::Path, hash: &str) {
    if let Err(e) = std::process::Command::new(rebase_bin)
        .args([repo.to_string_lossy().as_ref(), hash])
        .spawn()
    {
        eprintln!("gitlog: cannot open gitrebase: {e}");
    }
}

/// One flat menu row button bound to an action; closes the popover on click
/// (the label of an action-bound button follows the action's label).
fn menu_button(popover: &gtk::Popover, label: &str, action: &str) -> gtk::Button {
    let item = gtk::Button::builder().label(label).build();
    item.add_css_class("flat");
    // left-align the label like a menu row (the label is the button's child)
    if let Some(child) = item.child().and_then(|w| w.downcast::<gtk::Label>().ok()) {
        child.set_xalign(0.0);
    }
    item.set_action_name(Some(action));
    let pop = popover.clone();
    item.connect_clicked(move |_b| pop.popdown());
    item
}

/// Modal "create branch" dialog: a branch name input plus a "switch to the
/// new branch" checkbox. On OK it runs `git branch <name> <hash>` (and
/// `git checkout <name>` when the checkbox is set), then calls `done` so
/// the caller can refresh; git failures go into an error dialog.
fn create_branch_dialog(
    win: &gtk::Window,
    repo: &std::path::Path,
    hash: &str,
    done: Arc<dyn Fn()>,
) {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.set_margin_start(12);
    box_.set_margin_end(12);
    box_.set_margin_top(12);
    box_.set_margin_bottom(4);
    let entry = gtk::Entry::builder()
        .placeholder_text(&*t!("ctx.branch_placeholder"))
        .width_request(320)
        .build();
    // the entry has the keyboard focus as soon as the dialog maps, so the
    // branch name can be typed without clicking into it first
    let dialog = gtk::Dialog::builder()
        .title(&*t!("ctx.create_branch"))
        .transient_for(win)
        .focus_widget(&entry)
        .build();
    dialog.set_property("modal", &true);
    dialog.add_button(&*t!("commit.cancel"), gtk::ResponseType::Cancel);
    dialog.add_button(&*t!("dialog.create"), gtk::ResponseType::Ok);
    let switch = gtk::CheckButton::with_label(&*t!("ctx.switch_to_new"));
    box_.append(&entry);
    box_.append(&switch);
    dialog.content_area().append(&box_);
    // Enter in the entry acts like the OK button
    let dlg = dialog.clone();
    let entry_for_key = entry.clone();
    entry.connect_activate(move |_e| dlg.response(gtk::ResponseType::Ok));

    let repo = repo.to_path_buf();
    let hash = hash.to_string();
    let win = win.clone();
    let entry_c = entry_for_key;
    let switch_c = switch;
    dialog.connect_response(move |dialog, response| {
        if response != gtk::ResponseType::Ok {
            dialog.close();
            return;
        }
        let name = entry_c.text().trim().to_string();
        if name.is_empty() {
            dialog.close();
            return;
        }
        let to_switch = switch_c.is_active();
        dialog.close();
        match gl::create_branch(&repo, &name, &hash) {
            Ok(()) => {
                if to_switch {
                    if let Err(e) = gl::checkout(&repo, &name) {
                        error_dialog(&win, &t!("error.checkout_failed", error = &e));
                    }
                }
                done();
            }
            Err(e) => {
                error_dialog(&win, &t!("error.create_branch_failed", error = &e));
            }
        }
    });
    // present() rather than show(): it additionally asks the window
    // manager to activate the dialog, so the entry (the dialog's focus
    // widget) receives keyboard input right away without clicking first
    dialog.present();
}

struct Ui {
    commits: Arc<Mutex<Vec<gl::Commit>>>,
    sizes: Arc<Mutex<SizeCache>>,
    selected_hash: Arc<Mutex<Option<String>>>,
    log_store: gtk::ListStore,
    log_tree: gtk::TreeView,
    // cell of the message column, kept so branch tips can be coloured
    log_subject_cell: gtk::CellRendererText,
    files_store: gtk::ListStore,
    files_tree: gtk::TreeView,
    message_view: gtk::TextView,
    repo: PathBuf,
    locale: &'static str,
}

impl Ui {
    fn insert_commit(&self, commit: gl::Commit) {
        let idx = self.commits.lock().unwrap().len() as i64;
        let iter = self.log_store.append();
        // mark commits whose committer differs from the author (bot, amend…)
        let committer = if commit.committer != commit.author {
            format!("*{}", commit.committer)
        } else {
            commit.committer.clone()
        };
        // mark commits whose committer date differs from the author date
        // (amend, rebase…); the date shown is the author date
        let mut date = i18n::format_timestamp(commit.timestamp, self.locale);
        if commit.committer_timestamp != commit.timestamp {
            date.insert_str(0, "*");
        }
        // searchable text for the filter: hash, subject and author/committer
        // (which carry name and email), all lowercase for a case-insensitive
        // match against the lowercased query
        let search = format!(
            "{} {} {} {}",
            commit.hash, commit.subject, commit.author, commit.committer
        )
        .to_lowercase();
        // branch tips are marked in the list, e.g. "[master] [origin/master] msg"
        let subject = if commit.branches.is_empty() {
            commit.subject.clone()
        } else {
            let mut prefixed = String::new();
            for b in &commit.branches {
                prefixed.push_str(&format!("[{b}] "));
            }
            prefixed.push_str(&commit.subject);
            prefixed
        };
        self.log_store.set(
            &iter,
            &[
                (LOG_HASH, &commit.hash),
                (LOG_SUBJECT, &subject),
                (LOG_COMMITTER, &committer),
                (LOG_DATE, &date),
                (LOG_IDX, &idx),
                (LOG_TIP, &i32::from(!commit.branches.is_empty())),
                (LOG_SEARCH, &search),
            ],
        );
        self.commits.lock().unwrap().push(commit);
    }

    /// Returns `Some(hash)` if file sizes for the commit still need fetching.
    fn show_commit(&self, idx: i64) -> Option<String> {
        let Some(commit) = self.commits.lock().unwrap().get(idx as usize).cloned() else {
            return None;
        };
        *self.selected_hash.lock().unwrap() = Some(commit.hash.clone());
        // header: committer always, author only when it differs from the
        // committer, plus the full hash
        let mut text = t!("commit.committer", name = &commit.committer).into_owned();
        text.push('\n');
        if commit.committer != commit.author {
            text.push_str(&t!("commit.author", name = &commit.author));
            text.push('\n');
        }
        text.push_str(&t!("commit.hash", hash = &commit.full_hash));
        text.push_str("\n\n");
        text.push_str(&commit.message);
        self.message_view.buffer().set_text(&text);

        self.files_store.clear();
        let cached = self
            .sizes
            .lock()
            .unwrap()
            .get(&commit.hash)
            .cloned()
            .unwrap_or_default();
        for f in &commit.files {
            let iter = self.files_store.append();
            let size = cached
                .get(lookup_path(&f.name))
                .map(|s| human_size(*s))
                .unwrap_or_else(|| "…".into());
            self.files_store.set(
                &iter,
                &[
                    (F_NAME, &f.name),
                    (F_ADDED, &numstat(f.added)),
                    (F_DELETED, &numstat(f.deleted)),
                    (F_SIZE, &size),
                    (F_ACTION, &action_label(f.action)),
                ],
            );
        }
        // lazily fetch file sizes for this commit (one `git ls-tree` per commit)
        let needs_sizes = !self.sizes.lock().unwrap().contains_key(&commit.hash);
        needs_sizes.then(|| commit.hash)
    }

    fn update_sizes(&self, hash: String, map: HashMap<String, u64>) {
        self.sizes.lock().unwrap().insert(hash.clone(), map.clone());
        if self.selected_hash.lock().unwrap().as_deref() != Some(hash.as_str()) {
            return;
        }
        let Some(mut iter) = self.files_store.iter_first() else {
            return;
        };
        loop {
            let name: String = self.files_store.get(&iter, F_NAME as i32);
            let size = map
                .get(lookup_path(&name))
                .map(|s| human_size(*s))
                .unwrap_or_else(|| "–".into());
            self.files_store.set(&iter, &[(F_SIZE, &size)]);
            if !self.files_store.iter_next(&mut iter) {
                break;
            }
        }
    }
}

fn main() -> ExitCode {
    // no argument: commit in the current folder (e.g. launched from a
    // terminal that is already inside the project)
    let folder = env::args().nth(1).unwrap_or_else(|| ".".to_string());
    let repo = match PathBuf::from(&folder).canonicalize() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("gitlog: cannot open {folder}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if !gl::is_repo(&repo) {
        eprintln!("gitlog: {folder} is not a git repository");
        return ExitCode::FAILURE;
    }

    // UI language: detected once from the system locale (phase 1; no UI switch)
    let locale = i18n::detect_locale();
    rust_i18n::set_locale(locale);

    let app = gtk::Application::builder()
        .application_id("dev.example.gitlog")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    app.connect_activate(move |app| {
        // Thicker scrollbars: the default theme's 6px overlay sliders are
        // nearly impossible to grab (they also overlap the paned handles).
        if let Some(display) = gtk::gdk::Display::default() {
            let provider = gtk::CssProvider::new();
            provider.load_from_data(
                "scrollbar.horizontal slider { min-height: 12px; margin: 2px; }
                 scrollbar.vertical slider { min-width: 12px; margin: 2px; }
                 /* visible separators above and below the middle pane */
                 .pane-separator { border-top: 2px solid @borders; border-bottom: 2px solid @borders; margin: 2px; }
                 /* context-menu rows (plain buttons, see menu_button) */
                 .ctx-menu > button.flat { padding: 6px 10px; min-height: 0; }
                 .ctx-menu > button.flat:active:not(:disabled) { background-color: alpha(currentColor, 0.18); }
                 .ctx-menu > button.flat:focus-visible { outline: 2px solid accent-color; outline-offset: -2px;}",
            );
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }

        // ---- shared state ----------------------------------------------------
        // commit channel: the only sender lives in the load thread, so the
        // Disconnected error tells us when the load is finished. The receiver
        // (and the load itself) can be replaced on refresh (F5).
        let commit_rx_slot: Arc<Mutex<Option<std::sync::mpsc::Receiver<Msg>>>> =
            Arc::new(Mutex::new(None));
        let load_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
        // size channel: senders are cloned into selection handlers, long-lived
        let (size_tx, size_rx) = std::sync::mpsc::channel::<Msg>();
        let ui = Arc::new(Ui {
            commits: Arc::new(Mutex::new(Vec::new())),
            sizes: Arc::new(Mutex::new(HashMap::new())),
            selected_hash: Arc::new(Mutex::new(None)),
            log_store: gtk::ListStore::new(&[
                glib::Type::STRING,
                glib::Type::STRING,
                glib::Type::STRING,
                glib::Type::STRING,
                glib::Type::I64,
                glib::Type::I32,
                glib::Type::STRING,
            ]),
            log_tree: gtk::TreeView::builder().build(),
            log_subject_cell: gtk::CellRendererText::new(),
            files_store: gtk::ListStore::new(&[
                glib::Type::STRING,
                glib::Type::STRING,
                glib::Type::STRING,
                glib::Type::STRING,
                glib::Type::STRING,
            ]),
            files_tree: gtk::TreeView::builder().build(),
            message_view: gtk::TextView::builder()
                .editable(false)
                .cursor_visible(false)
                .wrap_mode(gtk::WrapMode::Word)
                .left_margin(8)
                .right_margin(8)
                .top_margin(8)
                .build(),
            repo: repo.clone(),
            locale,
        });
        // attach models now that the stores exist
        let log_filter = gtk::TreeModelFilter::new(&ui.log_store, None);
        ui.log_tree.set_model(Some(&log_filter));
        ui.files_tree.set_model(Some(&ui.files_store));

        // ---- window & layout ---------------------------------------------------
        let repo_name = repo
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let branch = gl::head_info(&repo);
        let title = t!("title.loading", repo = &repo_name, branch = &branch);
        let window = gtk::Window::builder()
            .title(title)
            .default_width(1100)
            .default_height(760)
            .build();
        window.set_application(Some(app));

        let outer = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let inner = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();

        // top pane: branch label + filter + log list
        let top_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let filter_entry = gtk::SearchEntry::builder().build();
        let placeholder = t!("filter.placeholder");
        filter_entry.set_placeholder_text(Some(&placeholder));

        add_text_column(
            &ui.log_tree,
            &t!("col.hash"),
            LOG_HASH,
            false,
            false,
            &gtk::CellRendererText::new(),
        );
        if let Some(hash_col) = ui.log_tree.columns().get(0) {
            hash_col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
            hash_col.set_fixed_width(90);
        }
        add_text_column(
            &ui.log_tree,
            &t!("col.message"),
            LOG_SUBJECT,
            true,
            true,
            &ui.log_subject_cell,
        );
        // branch tips are accented so they stand out in the list; the data
        // func runs before every draw, so the colour is reset for normal
        // rows (the named colour is resolved once; Adwaita's accent as fallback)
        let accent = glib::Object::new::<gtk::StyleContext>()
            .lookup_color("accent")
            .unwrap_or(gtk::gdk::RGBA::new(0.208, 0.518, 0.894, 1.0));
        if let Some(column) = ui.log_tree.columns().get(LOG_SUBJECT as usize) {
            let tip_cell = ui.log_subject_cell.clone();
            column.set_cell_data_func(
                &tip_cell,
                move |_column, cell, model, iter| {
                    let tip: i32 = model.get(iter, LOG_TIP as i32);
                    if let Some(text) = cell.downcast_ref::<gtk::CellRendererText>() {
                        match tip {
                            1 => text.set_foreground_rgba(Some(&accent)),
                            _ => text.set_foreground_rgba(None),
                        }
                    }
                },
            );
        }
        make_expanding(&ui.log_tree, LOG_SUBJECT, 320);
        add_text_column(
            &ui.log_tree,
            &t!("col.committer"),
            LOG_COMMITTER,
            false,
            false,
            &gtk::CellRendererText::new(),
        );
        add_text_column(
            &ui.log_tree,
            &t!("col.date"),
            LOG_DATE,
            false,
            false,
            &gtk::CellRendererText::new(),
        );

        let log_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .build();
        // Non-overlay: the scrollbar keeps its own space instead of floating
        // over the content (where it is hard to grab and overlaps the
        // paned handle).
        log_scroll.set_overlay_scrolling(false);
        log_scroll.set_child(Some(&ui.log_tree));

        top_box.append(&filter_entry);
        top_box.append(&log_scroll);

        // middle pane: full commit message
        ui.message_view
            .buffer()
            .set_text(&t!("status.loading"));
        let message_scroll = gtk::ScrolledWindow::builder().build();
        message_scroll.add_css_class("pane-separator");
        message_scroll.set_child(Some(&ui.message_view));

        // bottom pane: changed files
        add_text_column(
            &ui.files_tree,
            &t!("file.name"),
            F_NAME,
            true,
            true,
            &gtk::CellRendererText::new(),
        );
        make_expanding(&ui.files_tree, F_NAME, 400);
        for (col, title, align) in [
            (F_ADDED, t!("file.added"), 1.0),
            (F_DELETED, t!("file.deleted"), 1.0),
            (F_SIZE, t!("file.size"), 1.0),
            (F_ACTION, t!("file.action"), 0.0),
        ] {
            add_text_column(
                &ui.files_tree,
                &title,
                col,
                false,
                false,
                &gtk::CellRendererText::new(),
            );
            if let Some(c) = ui.files_tree.columns().get(col as usize) {
                c.set_sizing(gtk::TreeViewColumnSizing::Fixed);
                c.set_fixed_width(90);
                c.set_alignment(align);
            }
        }
        let files_scroll = gtk::ScrolledWindow::builder().build();
        files_scroll.set_child(Some(&ui.files_tree));

        // double-click a file: open its changes at the selected commit in
        // meld (spreadsheets in LibreOffice Calc's Compare Sheets)
        {
            let files_store = ui.files_store.clone();
            let selected_hash = ui.selected_hash.clone();
            let repo = ui.repo.clone();
            ui.files_tree.connect_row_activated(move |_tree, path, _column| {
                let Some(iter) = files_store.iter(path) else {
                    return;
                };
                let name: String = files_store.get(&iter, F_NAME as i32);
                let Some(hash) = selected_hash.lock().unwrap().clone() else {
                    return;
                };
                // temp files per (process, commit); left in the temp dir for
                // the lifetime of the meld instance
                let dir = std::env::temp_dir()
                    .join(format!("gitlog-{}-{hash}", std::process::id()));
                if std::fs::create_dir_all(&dir).is_err() {
                    return;
                }
                // flat names so subdirectory paths stay valid; LibreOffice
                // picks the compare filter from the extension, so the parent
                // copy of a spreadsheet keeps one as well
                let base_new = lookup_path(&name).rsplit('/').next().unwrap_or("file");
                let base_old = lookup_old_path(&name).rsplit('/').next().unwrap_or("file");
                let new_file = dir.join(base_new);
                let old_file = match std::path::Path::new(base_old)
                    .extension()
                    .and_then(|e| e.to_str())
                {
                    Some(ext) if gl::is_spreadsheet(base_old) => {
                        let stem = base_old.trim_end_matches(&format!(".{ext}"));
                        dir.join(format!("{stem}.head.{ext}"))
                    }
                    _ => dir.join(format!("{base_old}.old")),
                };
                // added files have no parent version, deleted files none now
                let parent_ok =
                    write_blob(&repo, &format!("{hash}^"), lookup_old_path(&name), &old_file);
                let commit_ok = write_blob(&repo, &hash, lookup_path(&name), &new_file);
                if gl::is_spreadsheet(base_new) {
                    // Calc needs two real spreadsheets; added or deleted
                    // files only have one side, so just open that one
                    let opened = match (parent_ok, commit_ok) {
                        (true, true) => gl::compare_with_calc(&new_file, &old_file),
                        (true, false) => gl::open_in_calc(&old_file),
                        (false, true) => gl::open_in_calc(&new_file),
                        (false, false) => Ok(()),
                    };
                    if let Err(e) = opened {
                        eprintln!("gitlog: {e}");
                    }
                    return;
                }
                if let Err(e) = std::process::Command::new("meld")
                    .args([&old_file, &new_file])
                    .spawn()
                {
                    eprintln!("gitlog: cannot open meld: {e}");
                }
            });
        }

        inner.set_start_child(Some(&top_box));
        inner.set_end_child(Some(&message_scroll));
        outer.set_start_child(Some(&inner));
        outer.set_end_child(Some(&files_scroll));
        window.set_child(Some(&outer));
        outer.set_position(490);
        inner.set_position(300);

        // ---- commit list filtering ---------------------------------------------
        {
            // GTK4 (>=4.18) asserts if set_visible_func is called twice, so the
            // function is installed once and reads the query from shared state;
            // each keystroke only updates the query and calls refilter().
            let query: Arc<std::cell::RefCell<String>> =
                Arc::new(std::cell::RefCell::new(String::new()));
            let q = Arc::clone(&query);
            log_filter.set_visible_func(move |model, iter| {
                // The filter may be consulted while a row is being inserted
                // (before its cells are set), so read tolerantly.
                let haystack: String = model
                    .get_value(iter, LOG_SEARCH as i32)
                    .get()
                    .unwrap_or_default();
                let q = q.borrow();
                q.is_empty() || haystack.contains(q.as_str())
            });
            let lf = log_filter.clone();
            filter_entry.connect_search_changed(move |entry| {
                *query.borrow_mut() = entry.text().to_lowercase();
                lf.refilter();
            });
        }

        // ---- commit selection: message + files ----------------------------------
        {
            let ui = Arc::clone(&ui);
            let log_tree = ui.log_tree.clone();
            let log_store = ui.log_store.clone();
            let log_filter = log_filter.clone();
            let selection = log_tree.selection();
            let sel = selection.clone();
            selection.connect_changed(move |_| {
                // paths from the selection refer to the filtered model,
                // convert to the underlying store first
                let (paths, _model) = sel.selected_rows();
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                let Some(store_path) = log_filter.convert_path_to_child_path(&path) else {
                    return;
                };
                let Some(store_iter) = log_store.iter(&store_path) else {
                    return;
                };
                let idx: i64 = log_store.get(&store_iter, LOG_IDX as i32);
                let Some(hash) = ui.show_commit(idx) else {
                    return;
                };
                let repo = ui.repo.clone();
                let tx = size_tx.clone();
                std::thread::spawn(move || {
                    let map = gl::file_sizes(&repo, &hash);
                    let _ = tx.send(Msg::Sizes { hash, map });
                });
            });
        }

        // ---- edit commit details: double-click a commit ------------------------
        // the sibling binary next to this executable (works both in
        // the build tree and after install.sh); PATH as fallback
        let rebase_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("gitrebase")))
            .filter(|p| p.exists())
            .unwrap_or_else(|| std::path::PathBuf::from("gitrebase"));
        {
            let log_tree = ui.log_tree.clone();
            let log_store = ui.log_store.clone();
            let log_filter = log_filter.clone();
            let repo = ui.repo.clone();
            let rebase_bin = rebase_bin.clone();
            log_tree.connect_row_activated(move |_tree, path, _column| {
                // same filtered-model path conversion as the
                // selection-changed handler
                let Some(store_path) = log_filter.convert_path_to_child_path(path) else {
                    return;
                };
                let Some(iter) = log_store.iter(&store_path) else {
                    return;
                };
                let h: String = log_store.get(&iter, LOG_HASH as i32);
                open_edit_commit(&repo, &rebase_bin, &h);
            });
        }

        // ---- background load (restarted on F5) ---------------------------------
        let start_load: Arc<dyn Fn()> = Arc::new({
            let ui = Arc::clone(&ui);
            let repo = repo.clone();
            let commit_rx_slot = Arc::clone(&commit_rx_slot);
            let load_cancel = Arc::clone(&load_cancel);
            move || {
                // stop the previous load (if any): its sender then hits a
                // closed channel, and the reader loop sees the cancel flag
                if let Some(c) = load_cancel.lock().unwrap().take() {
                    c.store(true, Ordering::Relaxed);
                }
                // start from an empty list
                ui.log_store.clear();
                ui.commits.lock().unwrap().clear();
                ui.sizes.lock().unwrap().clear();
                *ui.selected_hash.lock().unwrap() = None;
                let (commit_tx, commit_rx) = std::sync::mpsc::channel::<Msg>();
                *commit_rx_slot.lock().unwrap() = Some(commit_rx);
                let cancel = Arc::new(AtomicBool::new(false));
                *load_cancel.lock().unwrap() = Some(cancel.clone());
                let repo = repo.clone();
                std::thread::spawn(move || {
                    gl::load_commits(
                        &repo,
                        &cancel,
                        move |commit| commit_tx.send(Msg::Commit(commit)).is_ok(),
                    );
                });
            }
        });
        // ---- context menu (right click on a commit row) -------------------------
        // Switch/checkout to the commit (or to its local branch), create a
        // branch at it, and edit its commit details (the double-click
        // action), in the same plain-Popover + SimpleActionGroup menu shape
        // as gitcommit's file list. The checkout entry is insensitive when
        // the row is the current HEAD (nothing to switch to).
        {
            let tree = ui.log_tree.clone();
            let tree_for_ctrl = tree.clone();
            let log_store = ui.log_store.clone();
            let log_filter = log_filter.clone();
            let commits = ui.commits.clone();
            let repo = ui.repo.clone();
            let win = window.clone();
            let rebase_bin = rebase_bin.clone();
            let start_load = start_load.clone();
            // the commit the menu was opened for; the action handlers read it
            let ctx_commit: std::rc::Rc<std::cell::RefCell<Option<CtxCommit>>> =
                std::rc::Rc::default();

            let actions = gtk::gio::SimpleActionGroup::new();
            let act_checkout = gtk::gio::SimpleAction::new("checkout", None);
            let act_create_branch = gtk::gio::SimpleAction::new("create-branch", None);
            let act_edit = gtk::gio::SimpleAction::new("edit-commit", None);

            {
                let ctx = ctx_commit.clone();
                let repo = repo.clone();
                let win = win.clone();
                let start_load = start_load.clone();
                act_checkout.connect_activate(move |_a, _p| {
                    let Some(c) = ctx.borrow().clone() else { return };
                    // branch tip -> check the branch out, otherwise detach
                    let target = c.branch.clone().unwrap_or(c.hash.clone());
                    match gl::checkout(&repo, &target) {
                        Ok(()) => start_load(),
                        Err(e) => {
                            error_dialog(&win, &t!("error.checkout_failed", error = &e));
                        }
                    }
                });
            }
            {
                let ctx = ctx_commit.clone();
                let repo = repo.clone();
                let win = win.clone();
                let start_load = start_load.clone();
                act_create_branch.connect_activate(move |_a, _p| {
                    let Some(c) = ctx.borrow().clone() else { return };
                    create_branch_dialog(&win, &repo, &c.hash, start_load.clone());
                });
            }
            {
                let ctx = ctx_commit.clone();
                let repo = repo.clone();
                let rebase_bin = rebase_bin.clone();
                act_edit.connect_activate(move |_a, _p| {
                    let Some(c) = ctx.borrow().clone() else { return };
                    open_edit_commit(&repo, &rebase_bin, &c.hash);
                });
            }
            actions.add_action(&act_checkout);
            actions.add_action(&act_create_branch);
            actions.add_action(&act_edit);

            let popover = gtk::Popover::builder().has_arrow(false).build();
            popover.set_parent(&tree);
            popover.insert_action_group("ctx", Some(&actions));
            let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
            menu_box.add_css_class("menu");
            menu_box.add_css_class("ctx-menu");
            popover.set_child(Some(&menu_box));
            // the checkout row's label is re-set per row in the gesture
            // handler (the gio crate has no action-label binding, so the
            // button carries the label itself; an action without a label
            // does not override the button's own text)
            let btn_checkout = menu_button(&popover, &t!("ctx.checkout"), "ctx.checkout");
            menu_box.append(&btn_checkout);
            menu_box.append(&menu_button(&popover, &t!("ctx.create_branch"), "ctx.create-branch"));
            menu_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            menu_box.append(&menu_button(&popover, &t!("ctx.edit_commit"), "ctx.edit-commit"));

            let gesture = gtk::GestureClick::new();
            gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
            // snapshot the row under a (filtered-model) path: checkout
            // label/enabled state + the commit for the actions; false when
            // the path has no row
            let snapshot = {
                let log_store = log_store.clone();
                let log_filter = log_filter.clone();
                let commits = commits.clone();
                let repo = repo.clone();
                let ctx_commit = ctx_commit.clone();
                let act_checkout = act_checkout.clone();
                let btn_checkout = btn_checkout.clone();
                move |path: &gtk::TreePath| -> bool {
                    // paths from the view refer to the filtered model
                    let Some(store_path) =
                        log_filter.convert_path_to_child_path(path)
                    else {
                        return false;
                    };
                    let Some(iter) = log_store.iter(&store_path) else { return false };
                    let hash: String = log_store.get(&iter, LOG_HASH as i32);
                    let idx: i64 = log_store.get(&iter, LOG_IDX as i32);
                    let full = commits
                        .lock()
                        .unwrap()
                        .get(idx as usize)
                        .map(|c| c.full_hash.clone())
                        .unwrap_or_default();
                    // the label names the local branch when one tips at the
                    // commit; otherwise the checkout detaches at the commit
                    let branches = gl::branches_at(&repo, &hash);
                    let branch = branches.first().cloned();
                    let label = if let Some(b) = &branch {
                        t!("ctx.checkout_branch", branch = b).into_owned()
                    } else {
                        t!("ctx.checkout").into_owned()
                    };
                    btn_checkout.set_label(&label);
                    // nothing to switch when the row is the current HEAD
                    act_checkout.set_enabled(
                        gl::head_hash(&repo).as_deref() != Some(full.as_str()),
                    );
                    *ctx_commit.borrow_mut() = Some(CtxCommit { hash, branch });
                    true
                }
            };
            // dest_row_at_pos is deprecated in GTK 4 (TreeView itself is);
            // it is still the way to find the row under a click position
            #[allow(deprecated)]
            gesture.connect_released(move |_g, _seq, x, y| {
                // widget-relative coordinates of the click
                let Some((Some(path), _pos)) = tree.dest_row_at_pos(x as i32, y as i32) else {
                    return;
                };
                if !snapshot(&path) {
                    return;
                }
                // the popover is centered on the pointing rectangle by
                // default; shifting it right by half its width and up by
                // the 1px rect height puts its top-left corner at the
                // cursor (GTK still keeps the final position on screen)
                popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                let w = popover.measure(gtk::Orientation::Horizontal, -1).1;
                popover.set_offset(w / 2, -1);
                popover.popup();
            });
            tree_for_ctrl.add_controller(gesture);
        }

        // F5: refresh the commit list
        {
            let start_load = Arc::clone(&start_load);
            let key_ctrl = gtk::EventControllerKey::new();
            key_ctrl.connect_key_pressed(move |_ctrl, keyval, _code, _mods| {
                if keyval == gtk::gdk::Key::F5 {
                    start_load();
                }
                // let the key propagate (nothing else binds F5)
                glib::Propagation::Proceed
            });
            window.add_controller(key_ctrl);
        }
        {
            let load_cancel = Arc::clone(&load_cancel);
            window.connect_destroy(move |_| {
                if let Some(c) = load_cancel.lock().unwrap().take() {
                    c.store(true, Ordering::Relaxed);
                }
            });
        }
        {
            let commit_rx_slot = Arc::clone(&commit_rx_slot);
            let size_rx = Arc::new(Mutex::new(size_rx));
            let ui = Arc::clone(&ui);
            let win = window.clone();
            let repo = repo.clone();
            let repo_name = repo_name.clone();
            let log_scroll = log_scroll.clone();
            let _id = glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
                {
                    let mut slot = commit_rx_slot.lock().unwrap();
                    if let Some(rx) = slot.as_ref() {
                        let mut done = false;
                        loop {
                            match rx.try_recv() {
                        Ok(Msg::Commit(commit)) => {
                            let first = ui.commits.lock().unwrap().is_empty();
                            ui.insert_commit(commit);
                            if first {
                                let path = gtk::TreePath::from_indices(&[0]);
                                gtk::prelude::TreeViewExt::set_cursor(&ui.log_tree, &path, None, true);
                                // GTK can leave the scrolled window offset when the
                                // first rows land around the initial allocation
                                // (first commit hidden, second at the top), so the
                                // view is forced to the top commit both now and
                                // again once the initial allocation has settled.
                                let adj = log_scroll.vadjustment();
                                adj.set_value(0.0);
                                let settled = adj.clone();
                                let _ = glib::timeout_add_local(
                                    std::time::Duration::from_millis(150),
                                    move || {
                                        settled.set_value(0.0);
                                        glib::ControlFlow::Break
                                    },
                                );
                            }
                        }
                                Ok(_) => break,
                                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                    // background load finished
                                    let n = ui.commits.lock().unwrap().len();
                                    win.set_title(Some(&t!(
                                        "title.done",
                                        repo = &repo_name,
                                        branch = &gl::head_info(&repo),
                                        count = n
                                    )));
                                    done = true;
                                    break;
                                }
                                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                            }
                        }
                        // drop the dead receiver so it is not polled again
                        if done {
                            *slot = None;
                        }
                    }
                }
                let rx = size_rx.lock().unwrap();
                loop {
                    match rx.try_recv() {
                        Ok(Msg::Sizes { hash, map }) => {
                            ui.update_sizes(hash, map);
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                glib::ControlFlow::Continue
            });
        }
        start_load();

        window.show();
    });

    // run with only the program name: the folder argument must not be
    // interpreted by GApplication as a file to open
    let prog = env::args().next().unwrap_or_default();
    ExitCode::from(app.run_with_args(&[prog]).get())
}
