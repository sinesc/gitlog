//! gitstash: a stash window for a git repository (see dev/gitstash-plan.md).
//!
//! A small form like gitcheckout: a "Stash" frame with three radio rows
//! (Push plus a message entry with an "include untracked" checkbox below,
//! Pop, Apply plus a dropdown of stash references), a list of all stash
//! entries below and Cancel/action buttons at the bottom whose label
//! follows the active radio. The action
//! itself runs synchronously: stashing is a local operation without network,
//! so the app simply blocks until git is done; on error a dialog with a
//! selectable text view is shown.

use std::cell::Cell;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;

extern crate gtk4 as gtk;

use gtk::prelude::*;
use rust_i18n::t;

rust_i18n::i18n!("locales", fallback = "en");

use gitlog::gitlog as gl;
use gitlog::i18n;

/// Error dialog with a **selectable** text view (same as gitpush/gitpull/
/// gitcheckout): the user can select and copy the message, e.g. to search
/// for it.
fn error_dialog(parent: &gtk::Window, text: &str) {
    let dialog = gtk::Dialog::builder()
        .transient_for(parent)
        .modal(true)
        .default_width(640)
        .default_height(320)
        .build();
    let view = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(true)
        .wrap_mode(gtk::WrapMode::Char)
        .left_margin(8)
        .right_margin(8)
        .top_margin(8)
        .build();
    view.buffer().set_text(text);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .build();
    scroll.set_child(Some(&view));
    dialog.content_area().append(&scroll);
    dialog
        .add_button(&t!("error.close"), gtk::ResponseType::Close)
        .grab_focus();
    dialog.connect_response(|dialog, _response| dialog.close());
    dialog.show();
}

/// One labelled row of the stash frame: a radio button + a field that
/// fills the rest of the row (same as gitcheckout).
fn add_radio_row<W: IsA<gtk::Widget>>(form: &gtk::Box, radio: &gtk::CheckButton, widget: &W) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_start(8)
        .margin_bottom(4)
        .build();
    // a fixed width keeps the fields aligned across the rows
    radio.set_width_request(90);
    row.append(radio);
    row.append(widget);
    form.append(&row);
}

/// All widgets whose state depends on the radio selection and the stash
/// list; `sync_guard` keeps the list-selection <-> dropdown sync from
/// re-triggering itself.
#[derive(Clone)]
struct Fields {
    push_radio: gtk::CheckButton,
    pop_radio: gtk::CheckButton,
    apply_radio: gtk::CheckButton,
    message_entry: gtk::Entry,
    untracked_check: gtk::CheckButton,
    stash_combo: gtk::ComboBoxText,
    tree_selection: gtk::TreeSelection,
    action_button: gtk::Button,
    /// False when the repository has no stash entries.
    has_stashes: bool,
    sync_guard: Rc<Cell<bool>>,
}

/// Index of the selected stash entry (first selected row), if any.
fn selected_index(f: &Fields) -> Option<usize> {
    let (paths, _model) = f.tree_selection.selected_rows();
    let path = paths.first()?;
    path.indices().first().copied().map(|n| n as usize)
}

/// Recomputes the action button label and the sensitivity of every control
/// from the radio selection and the stash list (the gitcheckout pattern).
fn update_state(f: &Fields) {
    let push = f.push_radio.is_active();
    let pop = f.pop_radio.is_active();
    let apply = f.apply_radio.is_active();

    let label: String = if push {
        f.push_radio.label().unwrap_or_default().to_string()
    } else if pop {
        f.pop_radio.label().unwrap_or_default().to_string()
    } else {
        f.apply_radio.label().unwrap_or_default().to_string()
    };
    f.action_button.set_label(&label);

    // Pop/Apply (and their dropdown) need at least one stash entry
    f.pop_radio.set_sensitive(f.has_stashes);
    f.apply_radio.set_sensitive(f.has_stashes);
    f.stash_combo.set_sensitive(apply && f.has_stashes);

    // the message and the checkbox belong to Push only
    f.message_entry.set_sensitive(push);
    f.untracked_check.set_sensitive(push);

    // Push always works; Pop/Apply need a selected entry (with an empty
    // list Push is forced active, so this cannot normally block anything)
    f.action_button
        .set_sensitive(push || (f.has_stashes && selected_index(f).is_some()));
}

fn main() -> ExitCode {
    // no argument: stash in the current folder (as in gitlog/gitcommit)
    let folder = env::args().nth(1).unwrap_or_else(|| ".".to_string());
    let repo = match PathBuf::from(&folder).canonicalize() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("gitstash: cannot open {folder}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if !gl::is_repo(&repo) {
        eprintln!("gitstash: {folder} is not a git repository");
        return ExitCode::FAILURE;
    }

    // UI language: detected once from the system locale (as in gitlog)
    let locale = i18n::detect_locale();
    rust_i18n::set_locale(locale);

    let app = gtk::Application::builder()
        .application_id("dev.example.gitstash")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    app.connect_activate(move |app| {
        // Thicker scrollbars (same as gitlog); button margin via CSS
        // (GtkBox lost the `margin` property in GTK 4.18)
        if let Some(display) = gtk::gdk::Display::default() {
            let provider = gtk::CssProvider::new();
            provider.load_from_data(
                "scrollbar.horizontal slider { min-height: 12px; margin: 2px; }
                 scrollbar.vertical slider { min-width: 12px; margin: 2px; }
                 .stash-buttons { margin: 6px; }",
            );
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }

        let stashes = gl::stash_list(&repo);

        // no default height would fit tightly around the content; a fixed
        // height gives the stash list more room
        let window = gtk::Window::builder()
            .title(t!("stash.title").as_ref())
            .default_width(720)
            .default_height(400)
            .build();
        window.set_application(Some(app));

        // ---- form: the three actions ---------------------------------------
        let push_radio = gtk::CheckButton::builder()
            .label(t!("stash.push").as_ref())
            .build();
        let pop_radio = gtk::CheckButton::builder()
            .label(t!("stash.pop").as_ref())
            .group(&push_radio)
            .build();
        let apply_radio = gtk::CheckButton::builder()
            .label(t!("stash.apply").as_ref())
            .group(&push_radio)
            .build();
        push_radio.set_active(true);

        // plain checkbox, NOT part of the radio group; below the message
        let untracked_check = gtk::CheckButton::builder()
            .label(t!("stash.include_untracked").as_ref())
            .margin_start(24)
            .margin_bottom(4)
            .build();

        let stash_combo = gtk::ComboBoxText::new();
        stash_combo.set_hexpand(true);
        for stash in &stashes {
            stash_combo.append_text(&stash.id);
        }
        if !stashes.is_empty() {
            stash_combo.set_active(Some(0));
        }

        let message_entry = gtk::Entry::builder().hexpand(true).build();
        message_entry.set_placeholder_text(Some(t!("stash.message").as_ref()));

        let form_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .build();
        add_radio_row(&form_box, &push_radio, &message_entry);
        form_box.append(&untracked_check);
        // Pop has no field: an empty spacer keeps the rows aligned
        let pop_spacer = gtk::Label::builder().halign(gtk::Align::Start).build();
        add_radio_row(&form_box, &pop_radio, &pop_spacer);
        add_radio_row(&form_box, &apply_radio, &stash_combo);
        let stash_frame = gtk::Frame::builder()
            .label(t!("stash.group.stash").as_ref())
            .margin_start(8)
            .margin_end(8)
            .margin_bottom(8)
            .build();
        stash_frame.set_child(Some(&form_box));

        // ---- stash list ----------------------------------------------------
        let stash_store = gtk::ListStore::new(&[
            glib::Type::STRING,
            glib::Type::STRING,
            glib::Type::STRING,
        ]);
        for stash in &stashes {
            let iter = stash_store.append();
            stash_store.set(
                &iter,
                &[
                    (0, &stash.id.to_value()),
                    (1, &stash.subject.to_value()),
                    (2, &i18n::format_timestamp(stash.timestamp, locale).to_value()),
                ],
            );
        }

        let stash_tree = gtk::TreeView::builder().model(&stash_store).build();
        for (title, column) in [
            (t!("stash.col.id"), 0u32),
            (t!("stash.col.message"), 1),
            (t!("stash.col.created"), 2),
        ] {
            let cell = gtk::CellRendererText::new();
            if column == 1 {
                cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
            }
            let col = gtk::TreeViewColumn::builder().title(title.as_ref()).build();
            col.pack_start(&cell, column == 1);
            col.add_attribute(&cell, "text", column as i32);
            if column != 1 {
                // fixed base widths so the message column takes the rest
                col.set_sizing(gtk::TreeViewColumnSizing::Fixed);
                col.set_fixed_width(if column == 0 { 110 } else { 175 });
            } else {
                col.set_expand(true);
            }
            stash_tree.append_column(&col);
        }

        let stash_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .build();
        stash_scroll.set_overlay_scrolling(false);
        stash_scroll.set_child(Some(&stash_tree));

        let tree_selection = stash_tree.selection();
        if !stashes.is_empty() {
            // first entry (newest) selected initially
            let path = gtk::TreePath::from_indices(&[0]);
            tree_selection.select_path(&path);
        }

        // ---- buttons ---------------------------------------------------------
        let cancel_button = gtk::Button::builder()
            .label(t!("stash.cancel").as_ref())
            .build();
        let action_button = gtk::Button::builder()
            .label(t!("stash.push").as_ref())
            .build();
        action_button.add_css_class("suggested-action");
        let button_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .build();
        button_box.add_css_class("stash-buttons");
        button_box.set_halign(gtk::Align::End);
        button_box.append(&cancel_button);
        button_box.append(&action_button);

        let outer = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        outer.append(&stash_frame);
        outer.append(&stash_scroll);
        outer.append(&button_box);
        window.set_child(Some(&outer));

        // ---- state: radios, dropdown and list selection -----------------------
        let fields = Fields {
            push_radio: push_radio.clone(),
            pop_radio: pop_radio.clone(),
            apply_radio: apply_radio.clone(),
            message_entry: message_entry.clone(),
            untracked_check: untracked_check.clone(),
            stash_combo: stash_combo.clone(),
            tree_selection: tree_selection.clone(),
            action_button: action_button.clone(),
            has_stashes: !stashes.is_empty(),
            sync_guard: Rc::new(Cell::new(false)),
        };
        for radio in [push_radio.clone(), pop_radio.clone(), apply_radio.clone()] {
            let f = fields.clone();
            radio.connect_toggled(move |_| update_state(&f));
        }
        {
            // dropdown -> list selection
            let f = fields.clone();
            stash_combo.connect_changed(move |combo| {
                if f.sync_guard.get() {
                    return;
                }
                let Some(index) = combo.active() else {
                    return;
                };
                // NOTE: TreePath::from_string returns None on this GTK build;
                // from_indices is the working way to build a path
                let path = gtk::TreePath::from_indices(&[index as i32]);
                f.sync_guard.set(true);
                f.tree_selection.select_path(&path);
                f.sync_guard.set(false);
                update_state(&f);
            });
        }
        {
            // list selection -> dropdown
            let f = fields.clone();
            tree_selection.connect_changed(move |_| {
                if f.sync_guard.get() {
                    return;
                }
                let index = selected_index(&f);
                f.sync_guard.set(true);
                f.stash_combo.set_active(index.map(|i| i as u32));
                f.sync_guard.set(false);
                update_state(&f);
            });
        }
        update_state(&fields);

        // ---- action ------------------------------------------------------------
        // synchronous: local operation, no network (see the module docs)
        {
            let f = fields.clone();
            let win = window.clone();
            let repo = repo.clone();
            action_button.connect_clicked(move |_| {
                let result = if f.push_radio.is_active() {
                    let message = f.message_entry.text().trim().to_string();
                    let message = (!message.is_empty()).then_some(message);
                    gl::stash_push(&repo, message.as_deref(), f.untracked_check.is_active())
                } else {
                    // Pop/Apply need a selected entry; the button is
                    // insensitive without one, but be defensive anyway
                    let Some(index) = selected_index(&f) else {
                        return;
                    };
                    if f.pop_radio.is_active() {
                        gl::stash_pop(&repo, index)
                    } else {
                        gl::stash_apply(&repo, index)
                    }
                };
                match result {
                    Ok(()) => win.close(),
                    Err(e) => error_dialog(&win, &t!("stash.error.failed", error = &e)),
                }
            });
        }

        // ---- cancel ---------------------------------------------------------------
        {
            let win = window.clone();
            cancel_button.connect_clicked(move |_| win.close());
        }

        window.show();
    });

    // run with only the program name: the folder argument must not be
    // interpreted by GApplication as a file to open (same as gitlog)
    let prog = env::args().next().unwrap_or_default();
    ExitCode::from(app.run_with_args(&[prog]).get())
}