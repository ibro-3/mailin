//! Folder picker shown when messages are moved with "Move to Folder…".
//!
//! A searchable list of the account's folders inside an `adw::Dialog`.
//! Picking a row (double-click, Enter, or the Move button) hands the folder
//! id back to the caller, which issues the move.

use std::cell::RefCell;
use std::rc::Rc;

use libadwaita as adw;

use adw::prelude::*;
use gtk::pango;
use gtk::prelude::*;
use mailin_core::{Account, Folder, FolderId};

use crate::window::{folder_title, role_icon};

/// Show the picker for `parent`. `exclude` is the folder the messages are
/// already in; the outbox (`FolderId(-1)`) is never offered.
pub fn show(
    parent: &adw::ApplicationWindow,
    folders: &[Folder],
    exclude: Option<FolderId>,
    on_pick: impl Fn(FolderId) + 'static,
) {
    show_inner(parent, folders, exclude, None, on_pick);
}

/// Picker for selections that span accounts (the unified inbox). Folders are
/// listed under their account's address so the destination is unambiguous.
/// `exclude` does not apply: a mixed selection has no single source folder,
/// and moving a message into its own folder is a no-op in the engine.
pub fn show_grouped(
    parent: &adw::ApplicationWindow,
    accounts: &[Account],
    folders: &[Folder],
    on_pick: impl Fn(FolderId) + 'static,
) {
    show_inner(parent, folders, None, Some(accounts), on_pick);
}

fn show_inner(
    parent: &adw::ApplicationWindow,
    folders: &[Folder],
    exclude: Option<FolderId>,
    accounts: Option<&[Account]>,
    on_pick: impl Fn(FolderId) + 'static,
) {
    let title = adw::WindowTitle::new("Move to Folder", "");
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&title));

    let move_button = gtk::Button::with_label("Move");
    move_button.add_css_class("suggested-action");
    move_button.set_sensitive(false);
    header.pack_end(&move_button);

    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search folders")
        .width_chars(20)
        .build();
    // Placeholder text isn't reliably announced as a name; set it explicitly.
    {
        use gtk::accessible::Property;
        search.update_property(&[Property::Label("Search folders")]);
    }

    // Only real folders can be destinations — virtual rows (Unified Inbox
    // id 0, Outbox id -1) are never valid move targets — and only one row is
    // selected at a time, so a row index maps straight into this vector.
    let candidates: Vec<Folder> = folders
        .iter()
        .filter(|folder| !folder.id.is_virtual_ui() && Some(folder.id) != exclude)
        .cloned()
        .collect();

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .activate_on_single_click(false)
        .build();
    list.add_css_class("navigation-sidebar");
    match accounts {
        Some(accounts) => {
            // Group destinations by account, in account order. Headers are
            // non-selectable rows, so `row.index()` no longer maps into
            // `candidates`; each folder row carries its id instead.
            for account in accounts {
                let owned: Vec<&Folder> = candidates
                    .iter()
                    .filter(|folder| folder.account_id == account.id)
                    .collect();
                if owned.is_empty() {
                    continue;
                }
                list.append(&account_header(&account.email));
                for folder in owned {
                    list.append(&folder_row_with_id(folder));
                }
            }
        }
        None => {
            for folder in &candidates {
                list.append(&folder_row(folder));
            }
        }
    }

    let empty = adw::StatusPage::builder()
        .icon_name("folder-symbolic")
        .title("No folders")
        .description(if accounts.is_some() {
            "No account has folders to move messages into."
        } else {
            "This account has no other folders to move messages into."
        })
        .build();
    let stack = gtk::Stack::new();
    stack.add_named(&list, Some("list"));
    stack.add_named(&empty, Some("empty"));
    stack.set_visible_child_name(if candidates.is_empty() {
        "empty"
    } else {
        "list"
    });

    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&stack)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&header);
    content.append(&search);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&scroller);

    let dialog = adw::Dialog::builder()
        .child(&content)
        .content_width(380)
        .content_height(480)
        .build();

    let chosen: Rc<RefCell<Option<FolderId>>> = Rc::new(RefCell::new(None));
    let on_pick = Rc::new(on_pick);

    list.connect_row_selected({
        let candidates = candidates.clone();
        let grouped = accounts.is_some();
        let chosen = Rc::clone(&chosen);
        let move_button = move_button.clone();
        move |list_box, row| {
            let folder_id = row.as_ref().and_then(|row| {
                if grouped {
                    // Headers carry no id; folder rows carry theirs.
                    row.widget_name().parse::<i64>().ok().map(FolderId)
                } else {
                    candidates
                        .get(usize::try_from(row.index()).ok()?)
                        .map(|folder| folder.id)
                }
            });
            *chosen.borrow_mut() = folder_id;
            move_button.set_sensitive(folder_id.is_some() && list_box.selected_row().is_some());
        }
    });

    // Keep the rows in sync with the filter text. Rows are hidden rather than
    // removed so the index mapping stays intact.
    search.connect_search_changed({
        let list = list.clone();
        let candidates = candidates.clone();
        let grouped = accounts.is_some();
        move |entry| {
            let needle = entry.text().to_lowercase();
            if grouped {
                // Match folder rows by name; keep an account header visible
                // while any of its folders matches, hide it otherwise.
                let mut header: Option<gtk::ListBoxRow> = None;
                let mut header_has_match = false;
                let mut index = 0;
                while let Some(row) = list.row_at_index(index) {
                    index += 1;
                    if row.widget_name().is_empty() {
                        if let Some(previous) = header.take() {
                            previous.set_visible(header_has_match);
                        }
                        header = Some(row);
                        header_has_match = false;
                        continue;
                    }
                    let matches = needle.is_empty()
                        || row
                            .tooltip_text()
                            .is_some_and(|name| name.to_lowercase().contains(&needle));
                    row.set_visible(matches);
                    header_has_match |= matches;
                }
                if let Some(previous) = header {
                    previous.set_visible(header_has_match);
                }
            } else {
                for (index, folder) in candidates.iter().enumerate() {
                    let matches = needle.is_empty()
                        || folder_title(folder).to_lowercase().contains(&needle)
                        || folder.name.to_lowercase().contains(&needle);
                    if let Some(row) = list.row_at_index(index as i32) {
                        row.set_visible(matches);
                    }
                }
            }
            // A hidden selected row would leave a stale destination behind;
            // unselecting fires `row_selected`, which clears the choice. A
            // selection whose row is still visible is kept, so filtering then
            // clicking "Move" keeps working.
            if let Some(row) = list.selected_row()
                && !row.is_visible()
            {
                list.unselect_row(&row);
            }
        }
    });

    let apply = {
        let dialog = dialog.clone();
        let chosen = Rc::clone(&chosen);
        let on_pick = Rc::clone(&on_pick);
        move || {
            if let Some(folder_id) = chosen.borrow_mut().take() {
                dialog.close();
                on_pick(folder_id);
            }
        }
    };

    move_button.connect_clicked({
        let apply = apply.clone();
        move |_| apply()
    });
    list.connect_row_activated({
        let apply = apply.clone();
        move |_, _| apply()
    });

    // M3a-5: focus search and restore focus to the main window on close.
    let prior_focus = gtk::prelude::RootExt::focus(parent);
    dialog.connect_closed({
        let parent = parent.clone();
        move |_| {
            if let Some(focus) = prior_focus.clone() {
                let _ = focus.grab_focus();
            } else {
                let _ = parent.grab_focus();
            }
        }
    });
    dialog.present(Some(parent));
    search.grab_focus();
}

fn folder_row(folder: &Folder) -> gtk::ListBoxRow {
    let row = folder_row_with_id(folder);
    // Single-account mode maps the row index straight into the candidate
    // vector, so the id is not needed on the row itself.
    row.set_widget_name("");
    row
}

/// Folder row carrying its id in the widget name (grouped mode). The tooltip
/// holds the full folder path and doubles as the search key.
fn folder_row_with_id(folder: &Folder) -> gtk::ListBoxRow {
    let icon = gtk::Image::from_icon_name(role_icon(folder.role));
    let label = gtk::Label::builder()
        .label(folder_title(folder))
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .hexpand(true)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    content.set_margin_top(6);
    content.set_margin_bottom(6);
    content.set_margin_start(10);
    content.set_margin_end(10);
    content.append(&icon);
    content.append(&label);

    let row = gtk::ListBoxRow::builder().child(&content).build();
    row.set_widget_name(&folder.id.0.to_string());
    row.set_tooltip_text(Some(&folder.name));
    row
}

/// Non-selectable account heading for the grouped picker. An empty widget
/// name marks it as a header (folder rows carry their id there).
fn account_header(email: &str) -> gtk::ListBoxRow {
    let label = gtk::Label::builder()
        .label(email)
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["heading"])
        .build();
    label.set_margin_top(12);
    label.set_margin_bottom(6);
    label.set_margin_start(10);
    label.set_margin_end(10);
    let row = gtk::ListBoxRow::builder().child(&label).build();
    row.set_selectable(false);
    row.set_activatable(false);
    row.set_widget_name("");
    row
}
