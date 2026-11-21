//! Compose entry points: new, reply, forward and drafts.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // --------------------------------------------------------------- compose

    pub(super) fn compose_reply(self: &Rc<Self>, all: bool) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let Some(account_id) = self.state().selection.account else {
            self.show_banner("Select an account first.");
            return;
        };
        // Reading the account asks the keyring for its credentials and the
        // body comes from the store: both happen on a worker (the GTK client
        // does the same) so the click never stalls.
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || -> Result<OutgoingMessage, String> {
                let account = mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "The selected account is no longer available.".to_owned())?;
                let body = mailin
                    .message_body(message.id)
                    .ok()
                    .flatten()
                    .and_then(|(text, _)| text)
                    .filter(|text| !text.trim().is_empty())
                    .or_else(|| message.snippet.clone());
                Ok(if all {
                    compose::reply_all(&account, &message, body.as_deref())
                } else {
                    compose::reply(&account, &message, body.as_deref())
                })
            },
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                match result {
                    Ok(Ok(draft)) => {
                        this.open_compose(draft);
                    }
                    Ok(Err(error)) => this.show_error(&error),
                    Err(failed) => this.show_error(&failed.message),
                }
            },
        );
    }

    pub(super) fn compose_forward(self: &Rc<Self>) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let Some(account_id) = self.state().selection.account else {
            self.show_banner("Select an account first.");
            return;
        };
        // Keyring + body read on a worker, like compose_reply.
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || -> Result<OutgoingMessage, String> {
                let account = mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "The selected account is no longer available.".to_owned())?;
                let body = mailin
                    .message_body(message.id)
                    .ok()
                    .flatten()
                    .and_then(|(text, _)| text)
                    .or_else(|| message.snippet.clone());
                Ok(compose::forward(&account, &message, body.as_deref()))
            },
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                match result {
                    Ok(Ok(draft)) => {
                        this.open_compose(draft);
                    }
                    Ok(Err(error)) => this.show_error(&error),
                    Err(failed) => this.show_error(&failed.message),
                }
            },
        );
    }

    /// Open a brand-new composer. The signature comes from the account, whose
    /// read asks the keyring: fetch it on a worker so the click never stalls.
    pub(super) fn open_compose_new(self: &Rc<Self>) {
        let account_id = self.state().selection.account;
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || {
                account_id
                    .and_then(|account_id| mailin.account(&account_id).ok().flatten())
                    .map(|account| mailin_core::compose::signature_block(&account.signature))
                    .unwrap_or_default()
            },
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                let signature = result.unwrap_or_default();
                this.open_compose(OutgoingMessage {
                    body: signature,
                    ..OutgoingMessage::default()
                });
            },
        );
    }

    pub(super) fn open_compose(self: &Rc<Self>, draft: OutgoingMessage) {
        self.open_compose_checked(draft);
    }

    /// Open the composer and report whether it opened. Callers that move a
    /// message (the outbox "Edit" action) need the answer: the queued entry
    /// must only be cancelled once the draft is on screen.
    pub(super) fn open_compose_checked(self: &Rc<Self>, draft: OutgoingMessage) -> bool {
        let Some(account_id) = self.state().selection.account else {
            self.show_banner("Add an account before composing mail");
            return false;
        };
        let this = Rc::clone(self);
        match compose::present(Arc::clone(&self.app), account_id, draft, move || {
            // Show a real toast so the user sees confirmation even if the
            // main window is behind other windows.
            this.show_simple_toast("Mailin", "Message queued in the outbox");
        }) {
            Ok(_) => true,
            Err(error) => {
                self.show_error(&format!("Could not open the composer: {error:#}"));
                false
            }
        }
    }

    // M3b-3: the plain reply action (not reply-all) for the Ctrl+R accelerator.
    pub(super) fn open_reply(self: &Rc<Self>) {
        self.compose_reply(false);
    }

    // Folder management actions (for context menu)
    pub(super) fn new_folder_action(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let this = Rc::clone(self);
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                self.show_error(&format!("Could not get window root: {error:#}"));
                return;
            }
        };
        // Use a simple text input dialog for folder name
        let Some(dialog) = self.require(mailin_winui_sys::ContentDialog::new(), "create dialog")
        else {
            return;
        };
        let Some(title) = self.require(ui::text("New Folder"), "build dialog text") else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(panel) = self.require(
            ui::stack_sm(mailin_winui_sys::Orientation::Vertical),
            "lay out dialog",
        ) else {
            return;
        };
        ui::margin_lg(&panel).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let Some(input) = self.require(
            ui::text_box("Folder name", Some("Folder name")),
            "create text box",
        ) else {
            return;
        };
        ui::append(&panel, &input).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let _ = ui::set_content(&dialog, &panel);
        let _ = dialog.SetPrimaryButtonText("Create");
        let _ = dialog.SetCloseButtonText("Cancel");
        // Enter submits the new folder name.
        let _ = dialog.SetDefaultButton(mailin_winui_sys::ContentDialogButton::Primary);
        let this_clone = this.clone();
        // EventRevoker unsubscribes on drop: keep the subscription alive for
        // as long as the dialog is shown, or the button is inert.
        self.dialog_events.replace();
        if let Ok(revoker) = dialog.PrimaryButtonClick(move |_, _| {
            let name = ui::text_value(&input).trim().to_string();
            if !name.is_empty() {
                this_clone.app.engine.create_folder(
                    account_id,
                    name,
                    "/".to_owned(),
                    FolderRole::Other,
                );
                this_clone.refresh_folders();
            }
        }) {
            self.dialog_events.keep(revoker);
        }
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    pub(super) fn rename_folder_action(self: &Rc<Self>, folder_id_str: &str) {
        let Ok(folder_id) = folder_id_str.parse::<i64>() else {
            return;
        };
        let this = Rc::clone(self);
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                self.show_error(&format!("Could not get window root: {error:#}"));
                return;
            }
        };
        // Find current folder name
        let folders = this.state().folders.clone();
        let Some(folder) = folders.iter().find(|f| f.id.0 == folder_id) else {
            return;
        };
        // System and virtual folders cannot be renamed (matches GTK).
        if !mailin_core::folder_is_user_managed(folder) {
            self.show_banner("This folder cannot be renamed");
            return;
        }
        let Some(dialog) = self.require(mailin_winui_sys::ContentDialog::new(), "create dialog")
        else {
            return;
        };
        let Some(title) = self.require(ui::text("Rename Folder"), "build dialog text") else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(panel) = self.require(
            ui::stack_sm(mailin_winui_sys::Orientation::Vertical),
            "lay out dialog",
        ) else {
            return;
        };
        ui::margin_lg(&panel).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let Some(input) = self.require(
            ui::text_box("New folder name", Some("New folder name")),
            "create text box",
        ) else {
            return;
        };
        input.SetText(&folder.name).unwrap_or_else(|error| {
            self.show_error(&format!("Could not fill dialog text box: {error}"));
        });
        ui::append(&panel, &input).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let _ = ui::set_content(&dialog, &panel);
        let _ = dialog.SetPrimaryButtonText("Rename");
        let _ = dialog.SetCloseButtonText("Cancel");
        // Enter submits the new name.
        let _ = dialog.SetDefaultButton(mailin_winui_sys::ContentDialogButton::Primary);
        let this_clone = this.clone();
        // Keep the subscription alive while the dialog is shown (dropping
        // the EventRevoker would unsubscribe the button immediately).
        self.dialog_events.replace();
        if let Ok(revoker) = dialog.PrimaryButtonClick(move |_, _| {
            let name = ui::text_value(&input).trim().to_string();
            if !name.is_empty() {
                this_clone
                    .app
                    .engine
                    .rename_folder(FolderId(folder_id), name);
                this_clone.refresh_folders();
            }
        }) {
            self.dialog_events.keep(revoker);
        }
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    pub(super) fn delete_folder_action(self: &Rc<Self>, folder_id_str: &str) {
        let Ok(folder_id) = folder_id_str.parse::<i64>() else {
            return;
        };
        let this = Rc::clone(self);
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                self.show_error(&format!("Could not get window root: {error:#}"));
                return;
            }
        };
        // System and virtual folders cannot be deleted (matches GTK).
        let folders = this.state().folders.clone();
        match folders.iter().find(|f| f.id.0 == folder_id) {
            Some(folder) if mailin_core::folder_is_user_managed(folder) => {}
            _ => {
                self.show_banner("This folder cannot be deleted");
                return;
            }
        }
        let Some(dialog) = self.require(mailin_winui_sys::ContentDialog::new(), "create dialog")
        else {
            return;
        };
        let Some(title) = self.require(ui::text("Delete Folder"), "build dialog text") else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(panel) = self.require(
            ui::stack_sm(mailin_winui_sys::Orientation::Vertical),
            "lay out dialog",
        ) else {
            return;
        };
        ui::margin_lg(&panel).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let Some(msg) = self.require(
            ui::text("Are you sure you want to delete this folder? This action cannot be undone."),
            "build dialog text",
        ) else {
            return;
        };
        ui::append(&panel, &msg).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let _ = ui::set_content(&dialog, &panel);
        let _ = dialog.SetPrimaryButtonText("Delete");
        let _ = dialog.SetCloseButtonText("Cancel");
        let _ = dialog.SetDefaultButton(mailin_winui_sys::ContentDialogButton::Close);
        let this_clone = this.clone();
        // Keep the subscription alive while the dialog is shown (dropping
        // the EventRevoker would unsubscribe the button immediately).
        self.dialog_events.replace();
        if let Ok(revoker) = dialog.PrimaryButtonClick(move |_, _| {
            this_clone.app.engine.delete_folder(FolderId(folder_id));
            this_clone.refresh_folders();
        }) {
            self.dialog_events.keep(revoker);
        }
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    /// Ask for confirmation, then permanently remove everything in the
    /// selected account's Trash. Offered from the Trash folder's flyout.
    pub(super) fn empty_trash_action(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let this = Rc::clone(self);
        self.confirm_destructive(
            "Empty Trash?",
            "Every message in Trash will be permanently deleted. This action cannot be undone.",
            "Empty Trash",
            move || {
                this.app.engine.empty_trash(account_id);
                this.refresh_folders();
                this.refresh_messages();
                this.show_banner("Trash emptied");
            },
        );
    }

    pub(super) fn subscribe_folder_action(self: &Rc<Self>, folder_id_str: &str, subscribe: bool) {
        let Ok(folder_id) = folder_id_str.parse::<i64>() else {
            return;
        };
        let this = Rc::clone(self);
        this.app
            .engine
            .subscribe_folder(FolderId(folder_id), subscribe);
        this.refresh_folders();
    }

    pub(super) fn folder_properties_action(self: &Rc<Self>, folder_id_str: &str) {
        let Ok(folder_id) = folder_id_str.parse::<i64>() else {
            return;
        };
        let this = Rc::clone(self);
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                self.show_error(&format!("Could not get window root: {error:#}"));
                return;
            }
        };
        let folders = this.state().folders.clone();
        let Some(folder) = folders.iter().find(|f| f.id.0 == folder_id) else {
            return;
        };
        let Some(dialog) = self.require(mailin_winui_sys::ContentDialog::new(), "create dialog")
        else {
            return;
        };
        let Some(title) = self.require(ui::text("Folder Properties"), "build dialog text") else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(panel) = self.require(
            ui::stack_sm(mailin_winui_sys::Orientation::Vertical),
            "lay out dialog",
        ) else {
            return;
        };
        ui::margin_lg(&panel).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let info = format!(
            "Name: {}\nRole: {}\nSubscribed: {}\nUnread: {}\nTotal messages: {}",
            folder.name,
            folder.role.label(),
            if folder.subscribed { "Yes" } else { "No" },
            folder.unread_count,
            folder.message_count
        );
        let Some(msg) = self.require(ui::text(&info), "build dialog text") else {
            return;
        };
        ui::append(&panel, &msg).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let _ = ui::set_content(&dialog, &panel);
        let _ = dialog.SetCloseButtonText("Close");
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    pub(super) fn add_account(self: &Rc<Self>) {
        let this = Rc::clone(self);
        match account_dialog::present(
            Arc::clone(&self.app),
            account_dialog::AccountDialogMode::Add,
            None,
            move |id| {
                this.refresh_accounts();
                this.select_account(id);
            },
        ) {
            Ok(_) => {}
            Err(error) => self.show_error(&format!("Could not open the account wizard: {error:#}")),
        }
    }

    pub(super) fn edit_account(self: &Rc<Self>) {
        let this = Rc::clone(self);
        let account = self.state().selection.account;
        let Some(account_id) = account else { return };
        let Some(account) = self
            .state()
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .cloned()
        else {
            return;
        };
        match account_dialog::present(
            Arc::clone(&self.app),
            account_dialog::AccountDialogMode::Edit,
            Some(account),
            move |id| {
                this.refresh_accounts();
                this.select_account(id);
            },
        ) {
            Ok(_) => {}
            Err(error) => self.show_error(&format!("Could not open the account wizard: {error:#}")),
        }
    }

    /// Remove the selected account in the background.
    ///
    /// The account wizard's *Remove Account* button is today's removal path;
    /// this direct entry point is kept for parity with the GTK account menu.
    #[allow(dead_code)]
    pub(super) fn remove_account_id(self: &Rc<Self>, account_id: mailin_core::AccountId) {
        let Some(account) = self
            .state()
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .cloned()
        else {
            return;
        };
        let this = Rc::clone(self);
        self.confirm_destructive(
            "Remove account?",
            &format!(
                "Remove “{}” ({})? This deletes all local data for this account and cannot be undone.",
                account.display_name, account.email
            ),
            "Remove",
            move || {
                // Deleting the account publishes `AccountsChanged`, which the
                // event pump turns into a pane refresh on the UI thread.
                let mailin = Arc::clone(&this.app.mailin);
                std::thread::spawn(move || {
                    if let Err(error) = mailin.remove_account(&account.id) {
                        tracing::warn!(%error, "could not remove the account");
                    }
                });
            },
        );
    }

    /// Show the keyboard shortcuts help dialog.
    pub(super) fn show_shortcuts_help(self: &Rc<Self>) {
        // Re-activate the help dialog when it is already open. The dialog is
        // cloned out of the cell first: showing it can close it again, and
        // the close handler needs the cell mutably.
        let existing = self.widgets.shortcuts_window.borrow().clone();
        if let Some(existing) = existing {
            let _ = existing.ShowAsync();
            return;
        }

        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                tracing::error!(%error, "could not get the window's XAML root");
                return;
            }
        };

        let shortcuts_dialog = match build_shortcuts_window(&xaml_root) {
            Ok(dialog) => dialog,
            Err(error) => {
                tracing::error!(%error, "could not create the shortcuts dialog");
                return;
            }
        };

        *self.widgets.shortcuts_window.borrow_mut() = Some(shortcuts_dialog.clone());

        // Drop the cached reference once the dialog closes so the next F1
        // opens a fresh one.
        let this = Rc::clone(self);
        match shortcuts_dialog.Closed(move |_, _| {
            *this.widgets.shortcuts_window.borrow_mut() = None;
        }) {
            Ok(revoker) => self.events.keep(revoker),
            Err(error) => {
                tracing::warn!(%error, "could not watch the shortcuts dialog for closing")
            }
        }

        let _ = shortcuts_dialog.ShowAsync();
    }

    /// Show a small About dialog. Settings and shortcuts have their own
    /// surfaces; this one gives the app menu a third, discoverable destination.
    pub(super) fn show_about(self: &Rc<Self>) {
        let Ok(xaml_root) = ui::window_xaml_root(&self.widgets.window) else {
            tracing::error!("could not get the window's XAML root");
            return;
        };
        let build = || -> Result<()> {
            let dialog = ContentDialog::new().context("could not create the about dialog")?;
            dialog.SetTitle(&ui::text("About Mailin")?)?;
            dialog.SetPrimaryButtonText("Close")?;
            dialog.SetDefaultButton(ContentDialogButton::Primary)?;
            ui::set_xaml_root(&dialog, &xaml_root)?;

            let content = ui::stack(Orientation::Vertical, 8.0)?;
            ui::append(&content, &ui::heading2("Mailin")?)?;
            ui::append(
                &content,
                &ui::text("A native mail client for IMAP and SMTP.")?,
            )?;
            ui::append(
                &content,
                &ui::text(&format!("Version {}", env!("CARGO_PKG_VERSION")))?,
            )?;
            ui::append(&content, &ui::caption("MIT OR Apache-2.0")?)?;
            ui::set_content(&dialog, &content)?;
            self.keep_dialog(dialog.clone());
            let _ = dialog.ShowAsync();
            Ok(())
        };
        if let Err(error) = build() {
            tracing::error!(%error, "could not show the about dialog");
        }
    }

    pub(super) fn show_preferences(self: &Rc<Self>) {
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                tracing::error!(%error, "could not get the window's XAML root");
                return;
            }
        };
        let this = Rc::clone(self);
        let this_remove = Rc::clone(self);
        if let Err(error) = crate::preferences::show_preferences(
            &self.app,
            &xaml_root,
            &self.events,
            move || this.apply_config(),
            move |id| this_remove.remove_account_id(id),
        ) {
            tracing::error!(%error, "could not show the preferences dialog");
        }
    }
}
