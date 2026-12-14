//! gitcheckout: a checkout window for a git repository
//! (see dev/gitcheckout-plan.md).
//!
//! A small form like gitpush/gitpull: a "Checkout" frame with three radio
//! rows (branch plus a dropdown of local/remote branches, tag plus a
//! dropdown, commit plus a hash entry) and an "Options" frame (create new
//! branch plus name entry, track remote, overwrite branch if exists), with
//! Cancel/Checkout buttons
//! at the bottom. The checkout itself runs synchronously: it is a local
//! operation without network, and killing a `git checkout` mid-flight could
//! leave a half-updated worktree, so the app simply blocks until git is
//! done; on error a dialog with a selectable text view is shown.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

extern crate gtk4 as gtk;

use gtk::prelude::*;
use rust_i18n::t;

rust_i18n::i18n!("locales", fallback = "en");

use gitlog::gitlog as gl;
use gitlog::i18n;

/// Error dialog with a **selectable** text view (same as gitpush/gitpull):
/// the user can select and copy the message, e.g. to search for it.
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

/// One labelled row of the target frame: a radio button + a field that
/// fills the rest of the row.
fn add_radio_row<W: IsA<gtk::Widget>>(form: &gtk::Box, radio: &gtk::CheckButton, widget: &W) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_start(8)
        .margin_bottom(4)
        .build();
    // a fixed width keeps the three fields aligned across the rows
    radio.set_width_request(90);
    row.append(radio);
    row.append(widget);
    form.append(&row);
}

/// All widgets whose sensitivity depends on the current selection.
#[derive(Clone)]
struct Fields {
    branch_radio: gtk::CheckButton,
    tag_radio: gtk::CheckButton,
    commit_radio: gtk::CheckButton,
    branch_combo: gtk::ComboBoxText,
    tag_combo: gtk::ComboBoxText,
    commit_entry: gtk::Entry,
    create_check: gtk::CheckButton,
    new_branch_entry: gtk::Entry,
    track_check: gtk::CheckButton,
    overwrite_check: gtk::CheckButton,
    /// Parallel to the branch dropdown items: `true` for remote entries.
    remote_flags: Vec<bool>,
}

/// Recomputes the sensitivity of every field from the radio selection,
/// the branch dropdown entry and the "create new branch" checkbox;
/// checkboxes that just became insensitive are unchecked so their state
/// can never leak into the command (the gitpull pattern).
fn update_sensitivity(f: &Fields) {
    let branch_active = f.branch_radio.is_active();
    f.branch_combo.set_sensitive(branch_active);
    f.tag_combo.set_sensitive(f.tag_radio.is_active());
    f.commit_entry.set_sensitive(f.commit_radio.is_active());

    let create = f.create_check.is_active();
    f.new_branch_entry.set_sensitive(create);
    f.overwrite_check.set_sensitive(create);
    if !create {
        f.overwrite_check.set_active(false);
    }

    // "Track remote" only makes sense for a remote branch selection; with
    // "Create new branch" it sets the upstream of the new branch
    let selected_remote = f
        .branch_combo
        .active()
        .and_then(|i| f.remote_flags.get(i as usize).copied())
        .unwrap_or(false);
    let track_enabled = branch_active && selected_remote;
    f.track_check.set_sensitive(track_enabled);
    if !track_enabled {
        f.track_check.set_active(false);
    }
}

fn main() -> ExitCode {
    // no argument: check out in the current folder (as in gitlog/gitcommit)
    let folder = env::args().nth(1).unwrap_or_else(|| ".".to_string());
    let repo = match PathBuf::from(&folder).canonicalize() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("gitcheckout: cannot open {folder}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if !gl::is_repo(&repo) {
        eprintln!("gitcheckout: {folder} is not a git repository");
        return ExitCode::FAILURE;
    }

    // UI language: detected once from the system locale (as in gitlog)
    let locale = i18n::detect_locale();
    rust_i18n::set_locale(locale);

    let app = gtk::Application::builder()
        .application_id("dev.example.gitcheckout")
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
                 .checkout-buttons { margin: 6px; }",
            );
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }

        // (display name, is_remote) for the branch dropdown; the flags are
        // kept in parallel so "Track remote" can detect a remote selection
        let branches = gl::branches_all(&repo);
        let remote_flags: Vec<bool> = branches.iter().map(|(_, r)| *r).collect();
        let tags = gl::tags_list(&repo);
        let title_branch = gl::head_info(&repo);
        // no default height: the window fits tightly around the content
        let window = gtk::Window::builder()
            .title(t!("checkout.title", branch = &title_branch).as_ref())
            .default_width(720)
            .build();
        window.set_application(Some(app));

        // ---- form: two grouped sections ---------------------------------------
        // group 1: the checkout target (branch / tag / commit)
        let branch_radio = gtk::CheckButton::builder()
            .label(t!("checkout.branch").as_ref())
            .build();
        let tag_radio = gtk::CheckButton::builder()
            .label(t!("checkout.tag").as_ref())
            .group(&branch_radio)
            .build();
        let commit_radio = gtk::CheckButton::builder()
            .label(t!("checkout.commit").as_ref())
            .group(&branch_radio)
            .build();
        branch_radio.set_active(true);

        let branch_combo = gtk::ComboBoxText::new();
        branch_combo.set_hexpand(true);
        let mut current_idx = 0;
        let current = gl::current_branch(&repo);
        for (i, (name, _)) in branches.iter().enumerate() {
            branch_combo.append_text(name);
            if !current.is_empty() && *name == current {
                current_idx = i;
            }
        }
        if !branches.is_empty() {
            branch_combo.set_active(Some(current_idx as u32));
        }

        let tag_combo = gtk::ComboBoxText::new();
        tag_combo.set_hexpand(true);
        for tag in &tags {
            tag_combo.append_text(tag);
        }
        if !tags.is_empty() {
            tag_combo.set_active(Some(0));
        }

        let commit_entry = gtk::Entry::builder().hexpand(true).build();
        commit_entry.set_placeholder_text(Some(t!("checkout.commit_hash").as_ref()));

        let target_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(8)
            .margin_end(8)
            .margin_bottom(8)
            .build();
        add_radio_row(&target_box, &branch_radio, &branch_combo);
        add_radio_row(&target_box, &tag_radio, &tag_combo);
        add_radio_row(&target_box, &commit_radio, &commit_entry);
        let target_frame = gtk::Frame::builder()
            .label(t!("checkout.group.target").as_ref())
            .margin_start(8)
            .margin_top(8)
            .margin_end(8)
            .margin_bottom(8)
            .build();
        target_frame.set_child(Some(&target_box));

        // group 2: options
        let create_check = gtk::CheckButton::builder()
            .label(t!("checkout.new_branch").as_ref())
            .build();
        let new_branch_entry = gtk::Entry::builder().hexpand(true).build();
        new_branch_entry.set_placeholder_text(Some(t!("checkout.new_branch_name").as_ref()));
        let track_check = gtk::CheckButton::builder()
            .label(t!("checkout.track_remote").as_ref())
            .margin_start(24)
            .build();
        let overwrite_check = gtk::CheckButton::builder()
            .label(t!("checkout.overwrite").as_ref())
            .margin_start(24)
            .build();
        let create_row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .margin_start(8)
            .margin_bottom(4)
            .build();
        create_row.append(&create_check);
        create_row.append(&new_branch_entry);
        let options_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(8)
            .margin_end(8)
            .margin_bottom(8)
            .build();
        options_box.append(&create_row);
        options_box.append(&track_check);
        options_box.append(&overwrite_check);
        let options_frame = gtk::Frame::builder()
            .label(t!("checkout.group.options").as_ref())
            .margin_start(8)
            .margin_top(8)
            .margin_end(8)
            .margin_bottom(8)
            .build();
        options_frame.set_child(Some(&options_box));

        // vexpand so the buttons stay at the bottom of the window
        let form = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .vexpand(true)
            .build();
        form.append(&target_frame);
        form.append(&options_frame);

        // ---- buttons -----------------------------------------------------------
        let cancel_button = gtk::Button::builder()
            .label(t!("checkout.cancel").as_ref())
            .build();
        let checkout_button = gtk::Button::builder()
            .label(t!("checkout.checkout").as_ref())
            .build();
        checkout_button.add_css_class("suggested-action");
        let button_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .build();
        button_box.add_css_class("checkout-buttons");
        button_box.set_halign(gtk::Align::End);
        button_box.append(&cancel_button);
        button_box.append(&checkout_button);

        let outer = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        outer.append(&form);
        outer.append(&button_box);
        window.set_child(Some(&outer));

        // ---- sensitivity -------------------------------------------------------
        {
            let fields = Fields {
                branch_radio: branch_radio.clone(),
                tag_radio: tag_radio.clone(),
                commit_radio: commit_radio.clone(),
                branch_combo: branch_combo.clone(),
                tag_combo: tag_combo.clone(),
                commit_entry: commit_entry.clone(),
                create_check: create_check.clone(),
                new_branch_entry: new_branch_entry.clone(),
                track_check: track_check.clone(),
                overwrite_check: overwrite_check.clone(),
                remote_flags: remote_flags.clone(),
            };
            for radio in [branch_radio.clone(), tag_radio.clone(), commit_radio.clone()] {
                let f = fields.clone();
                radio.connect_toggled(move |_| update_sensitivity(&f));
            }
            {
                let f = fields.clone();
                branch_combo.connect_changed(move |_| update_sensitivity(&f));
            }
            {
                let f = fields.clone();
                create_check.connect_toggled(move |_| update_sensitivity(&f));
            }
            update_sensitivity(&fields);
        }

        // ---- checkout ------------------------------------------------------------
        // synchronous: local operation, no network (see the module docs)
        {
            let br = branch_radio.clone();
            let tr = tag_radio.clone();
            let bc = branch_combo.clone();
            let tc = tag_combo.clone();
            let ce = commit_entry.clone();
            let cc = create_check.clone();
            let ne = new_branch_entry.clone();
            let tk = track_check.clone();
            let ow = overwrite_check.clone();
            let flags = remote_flags.clone();
            let win = window.clone();
            let repo = repo.clone();
            checkout_button.connect_clicked(move |_| {
                // the selected target, depending on the active radio
                let target = if br.is_active() {
                    bc.active_text().unwrap_or_default().to_string()
                } else if tr.is_active() {
                    tc.active_text().unwrap_or_default().to_string()
                } else {
                    ce.text().trim().to_string()
                };
                let empty_key = if br.is_active() || tr.is_active() {
                    t!("checkout.error.empty_target")
                } else {
                    t!("checkout.error.empty_commit")
                };
                if target.is_empty() {
                    error_dialog(&win, empty_key.as_ref());
                    return;
                }
                let create = cc.is_active().then(|| ne.text().trim().to_string());
                if cc.is_active() && create.as_deref() == Some("") {
                    error_dialog(&win, &t!("checkout.error.empty_new_branch"));
                    return;
                }
                // --detach only applies to a remote branch target that is
                // neither tracked nor a start point for a new branch; git
                // detaches at tags/hashes by itself
                let selected_remote = bc
                    .active()
                    .and_then(|i| flags.get(i as usize).copied())
                    .unwrap_or(false);
                let detach = br.is_active() && selected_remote && !tk.is_active() && create.is_none();
                let opts = gl::CheckoutOpts {
                    create,
                    track: tk.is_active(),
                    detach,
                    overwrite: ow.is_active(),
                };
                match gl::checkout_opts(&repo, &target, &opts) {
                    Ok(()) => win.close(),
                    Err(e) => error_dialog(&win, &t!("error.checkout_failed", error = &e)),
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