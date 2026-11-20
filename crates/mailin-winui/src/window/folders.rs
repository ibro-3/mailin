//! Folder list, selection and folder operations.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // -------------------------------------------------------------- folders

    pub(super) fn refresh_folders(self: &Rc<Self>) {
        if self.state().selection.unified {
            let unread = self.app.mailin.unread_total_all().unwrap_or(0);
            let mut folders = vec![Folder {
                id: FolderId::UNIFIED_INBOX,
                account_id: mailin_core::AccountId::default(),
                name: "Unified Inbox".to_owned(),
                delimiter: "/".to_owned(),
                role: FolderRole::Other,
                uid_validity: None,
                uid_next: None,
                highest_modseq: None,
                last_synced_at: None,
                subscribed: true,
                message_count: 0,
                unread_count: unread,
            }];
            self.folder_events.replace();
            let _ = ui::clear(&self.widgets.folder_list);
            if let Ok(row) = folder_row(&folders[0], self) {
                let this = Rc::clone(self);
                let folder = folders[0].clone();
                if let Ok(revoker) = ui::on_click(&row, move || this.select_folder(folder.clone()))
                {
                    self.folder_events.keep(revoker);
                    let _ = ui::append(&self.widgets.folder_list, &row);
                }
            }
            self.hide_folder_status();
            self.state().selection.folder = Some(FolderId::UNIFIED_INBOX);
            self.state().folders = std::mem::take(&mut folders);
            self.refresh_messages();
            return;
        }
        let Some(account_id) = self.state().selection.account else {
            self.clear_folders();
            return;
        };
        let mut folders = match self.app.mailin.list_folders(&account_id) {
            Ok(folders) => folders,
            Err(error) => {
                self.show_error(&error.to_string());
                return;
            }
        };

        // Add virtual Outbox folder at the end
        let outbox_len = self.app.mailin.outbox_len().unwrap_or(0);
        if outbox_len > 0 {
            folders.push(Folder {
                id: FolderId::OUTBOX, // UI virtual: Outbox
                account_id,
                name: "Outbox".to_owned(),
                delimiter: "/".to_owned(),
                role: FolderRole::Other,
                uid_validity: None,
                uid_next: None,
                highest_modseq: None,
                last_synced_at: None,
                subscribed: true,
                message_count: outbox_len,
                // Queued mail is not "unread"; the badge renders
                // message_count instead.
                unread_count: 0,
            });
        }

        let selected_id = self.state().selection.folder;
        let index = mailin_core::resolve_folder_index(&folders, selected_id);

        let _ = ui::clear(&self.widgets.folder_list);
        self.folder_events.replace();
        for folder in &folders {
            if let Ok(row) = folder_row(folder, self) {
                let this = Rc::clone(self);
                let folder = folder.clone();
                if let Ok(revoker) = ui::on_click(&row, move || this.select_folder(folder.clone()))
                {
                    self.folder_events.keep(revoker);
                }
                let _ = ui::append(&self.widgets.folder_list, &row);
            }
        }
        if folders.is_empty() {
            self.set_folder_status(
                "Preparing folders…",
                "Folders appear after the first synchronization.",
                true,
            );
        } else {
            self.hide_folder_status();
        }
        self.state().folders = folders;

        match index {
            Some(index) => {
                // Look the folder up without indexing: the list may have
                // changed in the meantime.
                let Some(folder) = self.state().folders.get(index).cloned() else {
                    return;
                };
                if self.state().selection.folder != Some(folder.id) {
                    self.select_folder(folder);
                }
            }
            None => {
                // Only the virtual Outbox exists so far (or nothing at
                // all): keep a "preparing" state and select the Inbox as
                // soon as it arrives.
                let _ = self.widgets.list_title.SetText("Preparing your mailbox…");
                self.clear_messages();
                self.set_message_empty(
                    "Preparing your mailbox…",
                    "Folders appear after the first synchronization.",
                    None,
                );
            }
        }
    }

    pub(super) fn clear_folders(self: &Rc<Self>) {
        self.folder_events.replace();
        let _ = ui::clear(&self.widgets.folder_list);
        self.set_folder_status(
            "Preparing folders…",
            "Folders appear after the first synchronization.",
            true,
        );
        self.state().folders.clear();
        self.clear_messages();
    }

    pub(super) fn select_folder(self: &Rc<Self>, folder: Folder) {
        let is_outbox = folder.id.is_outbox();
        {
            let mut state = self.state();
            if state.selection.folder == Some(folder.id)
                && !state.selection.search
                && state.show_outbox == is_outbox
            {
                return;
            }
            state.selection.folder = Some(folder.id);
            state.selection.message = None;
            state.selection.search = false;
            state.selection.query.clear();
            state.selection.search_all = false;
            state.show_outbox = is_outbox;
            state.selection.limit = self.page_size();
        }
        // C4: remember the folder for this account across restarts, outside
        // the selection lock so config I/O never blocks UI state access.
        if let Some(account) = self.state().selection.account {
            let folder_id = folder.id;
            self.persist_ui(|config| {
                config.ui.last_folders.insert(account, folder_id);
            });
        }
        let _ = self.widgets.search.SetText("");
        let _ = self.widgets.list_title.SetText(&folder_title(&folder));
        // Rebuild the folder rows so the selected folder gets its tint.
        self.refresh_folders();
        self.show_reader_empty();
        self.refresh_messages();
        if !is_outbox && !folder.id.is_virtual_ui() {
            let stale = folder.last_synced_at.is_none_or(|synced| {
                format::now_unix().saturating_sub(synced)
                    >= mailin_core::ui_constants::STALE_FOLDER_SECS
            });
            if stale {
                self.app.engine.sync_folder(folder.id);
            }
        }
    }
}
