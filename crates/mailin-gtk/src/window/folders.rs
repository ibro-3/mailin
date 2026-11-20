//! Folder list, selection and folder operations.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // -------------------------------------------------------------- folders

    pub(super) fn refresh_folders(&self) {
        // Copy the needed selection fields out first: the apply step below
        // calls clear_folders(), which mutates `selection` again. Holding the
        // immutable borrow across that call would panic (double borrow).
        let (unified_inbox, account_id) = {
            let selection = self.selection.borrow();
            (selection.unified_inbox, selection.account)
        };
        // A sync storm must not start a thread per event: remember that
        // another refresh is needed and run it once the current fetch ends.
        if self.folders_inflight.get() {
            self.folders_pending.set(true);
            return;
        }
        self.folders_inflight.set(true);
        let generation = self.folders_generation.get().wrapping_add(1);
        self.folders_generation.set(generation);

        enum FolderFetch {
            Unified(u32),
            Empty,
            Failed(String),
            Folders(Vec<Folder>),
        }

        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let window_id = self.window_id.get();
        background::spawn_result(
            move || -> FolderFetch {
                if unified_inbox {
                    return FolderFetch::Unified(mailin.unread_total_all().unwrap_or(0));
                }
                let Some(account_id) = account_id else {
                    return FolderFetch::Empty;
                };
                match mailin.list_folders(&account_id) {
                    Ok(mut folders) => {
                        // Add the virtual Outbox after the role folders but
                        // before user-created folders (C6). It is always shown
                        // so the user can inspect it even when it is empty.
                        let outbox_len = mailin.outbox_len().unwrap_or(0);
                        let outbox_index = folders
                            .iter()
                            .position(|folder| folder.role == FolderRole::Other)
                            .unwrap_or(folders.len());
                        folders.insert(
                            outbox_index,
                            Folder {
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
                            },
                        );
                        FolderFetch::Folders(folders)
                    }
                    Err(error) => FolderFetch::Failed(error.to_string()),
                }
            },
            move |result| {
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id {
                    // A newer window replaced this one; its own refresh wins.
                    return;
                }
                this.folders_inflight.set(false);
                if this.folders_pending.get() {
                    // The state changed while this fetch was running: run one
                    // more refresh with the current selection.
                    this.folders_pending.set(false);
                    this.refresh_folders();
                    return;
                }
                if this.closed.get() || this.folders_generation.get() != generation {
                    return;
                }
                let Ok(fetch) = result else {
                    tracing::error!("the folder refresh worker failed");
                    return;
                };
                match fetch {
                    FolderFetch::Empty => this.clear_folders(),
                    FolderFetch::Failed(error) => this.show_error(&error),
                    FolderFetch::Unified(unread_total) => this.show_unified_folder(unread_total),
                    FolderFetch::Folders(folders) => this.show_account_folders(folders),
                }
            },
        );
    }

    /// Render the unified-inbox folder list from a background fetch.
    pub(super) fn show_unified_folder(&self, unread_total: u32) {
        // In unified inbox mode, show just "Unified Inbox" as the only folder
        self.clear_folders();
        let unified_folder = Folder {
            id: FolderId::UNIFIED_INBOX, // UI virtual: Unified Inbox
            account_id: AccountId::default(),
            name: "Unified Inbox".to_owned(),
            delimiter: "/".to_owned(),
            role: FolderRole::Other,
            uid_validity: None,
            uid_next: None,
            highest_modseq: None,
            last_synced_at: None,
            subscribed: true,
            message_count: 0,
            unread_count: unread_total,
        };

        self.programmatic.set(true);
        clear_list(&self.widgets.folder_list);
        self.widgets
            .folder_list
            .append(&folder_row(&unified_folder));
        if let Some(row) = self.widgets.folder_list.row_at_index(0) {
            self.widgets.folder_list.select_row(Some(&row));
        } else {
            tracing::warn!("unified folder row missing after append");
        }
        self.widgets.folder_stack.set_visible_child_name("list");
        *self.folders.borrow_mut() = vec![unified_folder];
        self.programmatic.set(false);
    }

    /// Render a single account's folder list from a background fetch
    /// (always including the virtual Outbox).
    pub(super) fn show_account_folders(&self, folders: Vec<Folder>) {
        let selected_id = self.selection.borrow().folder;
        let index = mailin_core::resolve_folder_index(&folders, selected_id);
        let has_real_folder = mailin_core::has_real_folder(&folders);

        self.programmatic.set(true);
        clear_list(&self.widgets.folder_list);
        for folder in &folders {
            self.widgets.folder_list.append(&folder_row(folder));
        }
        if let Some(index) = index
            && let Some(row) = self.widgets.folder_list.row_at_index(index as i32)
        {
            self.widgets.folder_list.select_row(Some(&row));
        }
        self.widgets
            .folder_stack
            .set_visible_child_name(if has_real_folder { "list" } else { "syncing" });
        self.programmatic.set(false);
        *self.folders.borrow_mut() = folders;

        match index {
            Some(index) => {
                // Folders have arrived: the slow part is over, so advance
                // onboarding to the header-fetch stage (C1).
                if has_real_folder {
                    self.advance_first_run(2, "Fetching headers…");
                }
                let folder = self.folders.borrow()[index].clone();
                if self.selection.borrow().folder != Some(folder.id) {
                    let _ = self.select_folder(&folder);
                }
            }
            None => {
                // Only the virtual Outbox exists so far (or nothing at
                // all): keep the list in a "preparing" state and select the
                // Inbox as soon as it arrives.
                self.widgets.list_title.set_text("Preparing your mailbox…");
                self.clear_messages();
                self.set_message_empty_state(EmptyState::Preparing, None);
            }
        }
    }

    pub(super) fn clear_folders(&self) {
        self.programmatic.set(true);
        clear_list(&self.widgets.folder_list);
        self.widgets.folder_stack.set_visible_child_name("empty");
        self.programmatic.set(false);
        self.folders.borrow_mut().clear();
        self.clear_messages();
    }

    pub(super) fn select_folder(&self, folder: &Folder) -> mailin_core::Result<()> {
        let is_outbox = folder.id.is_outbox();
        {
            let mut selection = self.selection.borrow_mut();
            if selection.folder == Some(folder.id)
                && !selection.search
                && selection.show_outbox == is_outbox
            {
                return Ok(());
            }
            selection.folder = Some(folder.id);
            selection.message = None;
            selection.search = false;
            selection.query.clear();
            selection.show_outbox = is_outbox;
            selection.limit = self.page_size();
        }
        self.reset_scroll.set(true);
        // Remember the folder for this account (C4) so returning users land
        // where they left off, even across restarts.
        if let Some(account_id) = self.selection.borrow().account {
            self.app
                .config
                .borrow_mut()
                .ui
                .last_folders
                .insert(account_id, folder.id);
            self.save_config();
        }
        // The message menu shows the outbox actions only in the outbox view.
        self.rebuild_message_menu();
        self.reset_mobile_nav();
        self.programmatic.set(true);
        self.widgets.search.set_text("");
        self.programmatic.set(false);
        self.widgets.list_title.set_text(&folder_title(folder));
        self.show_reader_empty();
        self.refresh_messages();
        if !is_outbox {
            let stale = folder.last_synced_at.is_none_or(|synced| {
                format::now_unix().saturating_sub(synced)
                    >= mailin_core::ui_constants::STALE_FOLDER_SECS
            });
            if stale {
                // Marking the folder for a resync is a store write: keep it
                // off the main thread so selecting a folder never stalls.
                let mailin = std::sync::Arc::clone(&self.app.mailin);
                let folder_id = folder.id;
                background::spawn_result(
                    move || {
                        mailin
                            .store()
                            .refresh_folder(folder_id)
                            .map_err(|error| error.to_string())
                    },
                    move |result| match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            tracing::warn!("could not mark the folder for a resync: {error}");
                        }
                        Err(failed) => {
                            tracing::warn!(
                                "could not mark the folder for a resync: {}",
                                failed.message
                            );
                        }
                    },
                );
            }
        }
        self.update_context_actions();
        Ok(())
    }

    pub(super) fn select_folder_by_id(&self, folder_id: FolderId) {
        if let Ok(Some(folder)) = self.app.mailin.folder(folder_id) {
            let _ = self.select_folder(&folder);
        }
    }
}
