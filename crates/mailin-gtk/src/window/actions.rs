//! Toolbar/menu actions: sync, flags, moves and deletes.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // -------------------------------------------------------------- actions

    pub(super) fn sync_now(&self) {
        let (unified_inbox, selected) = {
            let selection = self.selection.borrow();
            (selection.unified_inbox, selection.account)
        };
        self.widgets.banner_row.set_reveal_child(false);
        if unified_inbox {
            // Sync every account; a silent no-op in unified mode is worse
            // than N sync passes.
            let ids: Vec<AccountId> = self
                .accounts
                .borrow()
                .iter()
                .map(|account| account.id)
                .collect();
            if ids.is_empty() {
                self.toast("No accounts to synchronize");
                return;
            }
            let count = ids.len();
            for id in ids {
                self.app.engine.sync_account(id);
            }
            self.toast(&format!("Synchronizing {count} accounts…"));
            return;
        }
        let Some(account) = selected else {
            return;
        };
        self.app.engine.sync_account(account);
        self.toast("Synchronizing…");
    }

    pub(super) fn move_message_to_folder(&self, message_id: MessageId, target_folder: FolderId) {
        // Find the source folder for undo.
        let source_folder = self
            .messages
            .borrow()
            .iter()
            .find(|m| m.id == message_id)
            .map(|m| m.folder_id);

        self.app.engine.move_messages(&[message_id], target_folder);

        // Refresh the visible list/folders so the move is reflected.
        self.refresh_folders();
        self.refresh_messages();

        if let Some(source_folder) = source_folder {
            self.toast_undo_move("Moved 1 message", &[(message_id, source_folder)]);
        }
    }

    /// (id, source folder) pairs for the given messages. Mixed selections
    /// store a pair per message so undo restores each to its origin.
    pub(super) fn undo_pairs(&self, ids: &[MessageId]) -> Vec<(MessageId, FolderId)> {
        let messages = self.messages.borrow();
        ids.iter()
            .filter_map(|id| {
                messages
                    .iter()
                    .find(|message| message.id == *id)
                    .map(|message| (message.id, message.folder_id))
            })
            .collect()
    }

    /// Show an undo toast for a folder-moving action. Per-message sources
    /// are encoded in the payload so mixed selections unwind correctly.
    pub(super) fn toast_undo_move(&self, text: &str, pairs: &[(MessageId, FolderId)]) {
        if pairs.is_empty() {
            return;
        }
        let param = pairs
            .iter()
            .map(|(message, folder)| format!("{}:{}", message.0, folder.0))
            .collect::<Vec<_>>()
            .join(",");
        let toast = adw::Toast::new(text);
        toast.set_button_label(Some("Undo"));
        toast.set_timeout(mailin_core::ui_constants::UNDO_WINDOW_SECS as u32);
        let window = self.widgets.window.clone();
        toast.connect_button_clicked(move |_| {
            let _ = gtk::prelude::WidgetExt::activate_action(
                &window,
                "undo-move-multi",
                Some(&param.to_variant()),
            );
        });
        add_announced_toast(&self.widgets.toast, &self.widgets.live_region, toast);
    }

    /// Undo a folder-moving action: move each message back to its source
    /// folder. Permanent deletes never reach this path.
    pub(super) fn undo_move_multi(&self, param: &str) {
        let mut groups: std::collections::HashMap<i64, Vec<MessageId>> =
            std::collections::HashMap::new();
        for pair in param.split(',') {
            let mut parts = pair.split(':');
            let (Some(message), Some(folder)) = (parts.next(), parts.next()) else {
                continue;
            };
            if let (Ok(message), Ok(folder)) = (message.parse::<i64>(), folder.parse::<i64>()) {
                groups.entry(folder).or_default().push(MessageId(message));
            }
        }
        for (folder, ids) in groups {
            self.app.engine.move_messages(&ids, FolderId(folder));
        }
        self.refresh_folders();
        self.refresh_messages();
        self.toast("Move undone");
    }

    pub(super) fn add_account(this: &Rc<Self>) {
        crate::account_dialog::present(
            &this.widgets.window,
            Rc::clone(&this.app),
            crate::account_dialog::AccountDialogMode::Add,
            None,
            {
                let this = Rc::clone(this);
                move |id| {
                    this.refresh_accounts();
                    this.select_account(id);
                }
            },
        );
    }

    pub(super) fn edit_account(this: &Rc<Self>) {
        let account = this.selection.borrow().account;
        let Some(account_id) = account else {
            this.toast("Switch to an account to edit its settings");
            return;
        };
        let Some(account) = this
            .accounts
            .borrow()
            .iter()
            .find(|a| a.id == account_id)
            .cloned()
        else {
            return;
        };
        crate::account_dialog::present(
            &this.widgets.window,
            Rc::clone(&this.app),
            crate::account_dialog::AccountDialogMode::Edit,
            Some(account),
            {
                let this = Rc::clone(this);
                move |id| {
                    this.refresh_accounts();
                    this.select_account(id);
                }
            },
        );
    }

    pub(super) fn remove_account(this: &Rc<Self>) {
        let account = this.selection.borrow().account;
        let Some(account_id) = account else {
            this.toast("Switch to an account to remove it");
            return;
        };
        let Some(account) = this
            .accounts
            .borrow()
            .iter()
            .find(|a| a.id == account_id)
            .cloned()
        else {
            return;
        };
        let mailin = this.app.mailin.clone();
        let this_ok = Rc::clone(this);
        let this_err = Rc::clone(this);
        let parent = this.widgets.window.clone().upcast::<gtk::Window>();
        crate::dialogs::confirm_remove_account(
            Some(&parent),
            mailin,
            &account,
            move || this_ok.refresh_accounts(),
            move |e| this_err.show_error(&e),
        );
    }

    // Folder management actions
    pub(super) fn create_folder(this: Rc<Self>) {
        let Some(account_id) = this.selection.borrow().account else {
            this.toast("Switch to an account to create a folder");
            return;
        };
        let dialog = adw::AlertDialog::builder()
            .heading("New folder")
            .body("Enter the name of the new folder. Use “/” to nest it, for example Archive/2025.")
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("create", "Create");
        dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("create"));
        dialog.set_close_response("cancel");

        let entry = adw::EntryRow::builder()
            .title("Folder name")
            .show_apply_button(true)
            .build();
        dialog.set_extra_child(Some(&entry));

        let app = this.app.clone();
        let this = Rc::clone(&this);
        let entry_for_response = entry.clone();
        let prior_focus = gtk::prelude::RootExt::focus(&this.widgets.window);
        let win = this.widgets.window.clone();
        let win_present = this.widgets.window.clone();
        dialog.connect_response(None, move |_dialog, response| {
            if response == "create" {
                let name = entry_for_response.text().trim().to_owned();
                if !name.is_empty() {
                    app.engine
                        .create_folder(account_id, name, "/".to_owned(), FolderRole::Other);
                    this.refresh_folders();
                }
            }
            if let Some(focus) = prior_focus.clone() {
                let _ = focus.grab_focus();
            } else {
                let _ = win.grab_focus();
            }
        });
        dialog.present(Some(&win_present));
        entry.grab_focus();
    }

    pub(super) fn rename_folder(this: Rc<Self>, folder_id: String) {
        let Ok(folder_id) = folder_id.parse::<i64>().map(FolderId) else {
            return;
        };
        let Some(folder) = this
            .folders
            .borrow()
            .iter()
            .find(|folder| folder.id == folder_id)
            .cloned()
        else {
            return;
        };
        if folder.id.is_virtual_ui() || folder.role != FolderRole::Other {
            this.toast("This folder cannot be renamed");
            return;
        }

        let dialog = adw::AlertDialog::builder()
            .heading("Rename folder")
            .body(format!("Choose a new name for “{}”.", folder.name))
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("rename", "Rename");
        dialog.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("rename"));
        dialog.set_close_response("cancel");

        let entry = adw::EntryRow::builder()
            .title("Folder name")
            .show_apply_button(true)
            .build();
        entry.set_text(&folder.name);
        dialog.set_extra_child(Some(&entry));

        let app = this.app.clone();
        let this = Rc::clone(&this);
        let entry_for_response = entry.clone();
        let prior_focus = gtk::prelude::RootExt::focus(&this.widgets.window);
        let win = this.widgets.window.clone();
        let win_present = this.widgets.window.clone();
        dialog.connect_response(None, move |_dialog, response| {
            if response == "rename" {
                let name = entry_for_response.text().trim().to_owned();
                if !name.is_empty() && name != folder.name {
                    app.engine.rename_folder(folder_id, name);
                    this.refresh_folders();
                }
            }
            if let Some(focus) = prior_focus.clone() {
                let _ = focus.grab_focus();
            } else {
                let _ = win.grab_focus();
            }
        });
        dialog.present(Some(&win_present));
        entry.grab_focus();
    }

    pub(super) fn delete_folder(this: Rc<Self>, folder_id: String) {
        let Ok(folder_id) = folder_id.parse::<i64>().map(FolderId) else {
            return;
        };
        if folder_id.is_virtual_ui() {
            this.toast("This folder cannot be deleted");
            return;
        }
        let Some(folder) = this
            .folders
            .borrow()
            .iter()
            .find(|folder| folder.id == folder_id)
            .cloned()
        else {
            return;
        };
        if folder.role != FolderRole::Other {
            this.toast("This folder cannot be deleted");
            return;
        }
        let confirm = adw::AlertDialog::builder()
            .heading(format!("Delete “{}”?", folder.name))
            .body("This removes the folder from the server. Messages inside it may be deleted as well.")
            .build();
        confirm.add_responses(&[("cancel", "Cancel"), ("delete", "Delete")]);
        confirm.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        confirm.set_default_response(Some("cancel"));
        confirm.set_close_response("cancel");

        let app = this.app.clone();
        let this = Rc::clone(&this);
        let prior_focus = gtk::prelude::RootExt::focus(&this.widgets.window);
        let window = this.widgets.window.clone();
        confirm.connect_response(None, move |_dialog, response| {
            if response == "delete" {
                app.engine.delete_folder(folder_id);
                this.refresh_folders();
            }
            if let Some(focus) = prior_focus.clone() {
                let _ = focus.grab_focus();
            }
        });
        confirm.present(Some(&window));
    }

    pub(super) fn subscribe_folder(this: Rc<Self>, folder_id: String, subscribe: bool) {
        let Ok(folder_id) = folder_id.parse::<i64>().map(FolderId) else {
            return;
        };
        if folder_id.is_virtual_ui() {
            return;
        }
        let is_system = this
            .folders
            .borrow()
            .iter()
            .find(|f| f.id == folder_id)
            .is_some_and(|f| f.role != FolderRole::Other);
        if is_system {
            return;
        }
        let app = this.app.clone();
        let this = Rc::clone(&this);
        glib::spawn_future_local(async move {
            app.engine.subscribe_folder(folder_id, subscribe);
            this.refresh_folders();
        });
    }

    pub(super) fn folder_properties(this: Rc<Self>, folder_id: String) {
        let Ok(folder_id) = folder_id.parse::<i64>().map(FolderId) else {
            return;
        };
        if folder_id.is_virtual_ui() {
            this.toast("This folder has no server properties");
            return;
        }
        let Some(folder) = this
            .folders
            .borrow()
            .iter()
            .find(|folder| folder.id == folder_id)
            .cloned()
        else {
            return;
        };

        let dialog = adw::AlertDialog::builder()
            .heading("Folder properties")
            .body(format!(
                "Details reported by the server for “{}”.",
                folder.name
            ))
            .build();
        dialog.add_response("close", "Close");
        dialog.set_default_response(Some("close"));
        dialog.set_close_response("close");
        let prior_focus = gtk::prelude::RootExt::focus(&this.widgets.window);
        let win = this.widgets.window.clone();
        let win_present = this.widgets.window.clone();
        dialog.connect_response(None, move |_d, _| {
            if let Some(focus) = prior_focus.clone() {
                let _ = focus.grab_focus();
            } else {
                let _ = win.grab_focus();
            }
        });

        let rows = gtk::ListBox::new();
        rows.set_selection_mode(gtk::SelectionMode::None);
        rows.add_css_class("boxed-list");
        let add_row = |title: &str, value: String| {
            let row = adw::ActionRow::builder()
                .title(title)
                .subtitle(value)
                .build();
            row.set_activatable(false);
            rows.append(&row);
        };
        add_row("Name", folder.name.clone());
        add_row("Role", folder.role.as_str().to_owned());
        add_row("Messages", folder.message_count.to_string());
        add_row("Unread", folder.unread_count.to_string());
        add_row(
            "Delimiter",
            if folder.delimiter.is_empty() {
                "None".to_owned()
            } else {
                folder.delimiter.clone()
            },
        );
        add_row(
            "UID validity",
            folder
                .uid_validity
                .map_or_else(|| "Unknown".to_owned(), |value| value.to_string()),
        );
        add_row(
            "Next UID",
            folder
                .uid_next
                .map_or_else(|| "Unknown".to_owned(), |value| value.to_string()),
        );
        add_row(
            "Highest mod-sequence",
            folder
                .highest_modseq
                .map_or_else(|| "Unknown".to_owned(), |value| value.to_string()),
        );
        add_row(
            "Last synchronized",
            folder
                .last_synced_at
                .map_or_else(|| "Never".to_owned(), format::full_date),
        );

        let scroller = gtk::ScrolledWindow::builder()
            .min_content_height(260)
            .min_content_width(360)
            .child(&rows)
            .build();
        dialog.set_extra_child(Some(&scroller));
        dialog.present(Some(&win_present));
    }
}
