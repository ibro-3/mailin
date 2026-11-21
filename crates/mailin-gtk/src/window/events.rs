//! Event pump: draining engine events into widget updates.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // --------------------------------------------------------------- events

    pub(super) fn drain_events(&self, events: &mut broadcast::Receiver<ClientEvent>) {
        let mut accounts_changed = false;
        let mut folders_changed = false;
        let mut messages_changed = false;
        let mut body_ready = None;
        // Every error of this drain cycle; an aggregate banner is shown at
        // the end instead of only the last one.
        let mut account_errors: Vec<BannerError> = Vec::new();
        let mut outbox_changed = false;
        let mut new_messages = Vec::new();
        let mut sync_status_changed = false;

        loop {
            match events.try_recv() {
                Ok(ClientEvent::AccountsChanged) => accounts_changed = true,
                Ok(ClientEvent::FoldersChanged { .. }) => folders_changed = true,
                Ok(ClientEvent::MessagesChanged { folder_id }) => {
                    let selection = self.selection.borrow();
                    if selection.search || selection.folder == Some(folder_id) {
                        messages_changed = true;
                    }
                }
                Ok(ClientEvent::NewMessages {
                    account_id,
                    count,
                    message_ids,
                    ..
                }) => new_messages.push((account_id, count, message_ids)),
                Ok(ClientEvent::BodyReady { message_id }) => body_ready = Some(message_id),
                Ok(ClientEvent::OutboxChanged) => outbox_changed = true,
                Ok(ClientEvent::AccountError {
                    account_id,
                    message,
                    retryable,
                    details,
                })
                | Ok(ClientEvent::ActionFailed {
                    account_id,
                    message,
                    retryable,
                    details,
                }) => account_errors.push(BannerError {
                    account_id: Some(account_id),
                    friendly: message,
                    retryable,
                    details,
                }),
                Ok(ClientEvent::ScheduledActionRan { .. }) => {
                    // Scheduled action completed, refresh folders and messages
                    folders_changed = true;
                    messages_changed = true;
                }
                Ok(ClientEvent::SyncStatusChanged { account_id, status }) => {
                    let mut map = self.sync_status.borrow_mut();
                    map.insert(account_id, status);
                    sync_status_changed = true;
                    drop(map);
                    if matches!(status, SyncStatus::Syncing | SyncStatus::Connected) {
                        self.advance_first_run(1, "Discovering folders…");
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Lagged(_)) => {
                    // A slow UI is allowed to miss events: refresh everything
                    // that is visible instead.
                    accounts_changed = true;
                    folders_changed = true;
                    messages_changed = true;
                }
                Err(TryRecvError::Closed) => break,
            }
        }

        if accounts_changed {
            self.refresh_accounts();
        } else if folders_changed {
            self.refresh_folders();
        }
        if messages_changed {
            self.refresh_messages();
        }
        if let Some(message_id) = body_ready {
            self.resolve_pending_attachment(message_id);
            if self.selection.borrow().message == Some(message_id) {
                self.render_body(message_id);
                self.render_attachments(message_id);
                if let Some(message) = self.selected_message() {
                    self.render_headers(&message);
                    self.update_actions(&message);
                }
            }
        }
        for (account_id, count, message_ids) in new_messages {
            self.notify_new_mail(account_id, count, &message_ids);
        }
        if !account_errors.is_empty() {
            self.show_errors(&account_errors);
        }
        if sync_status_changed {
            self.update_sync_status_chip();
            // Keep the empty page honest when the connection drops (C2).
            if self.widgets.list_stack.visible_child_name().as_deref() == Some("empty") {
                let state = self.empty_state_for_selection();
                if matches!(state, EmptyState::Offline | EmptyState::Error) {
                    self.set_message_empty_state(state, None);
                }
            }
        }
        if outbox_changed {
            // If we're viewing the outbox, refresh it. Otherwise refresh folders
            // to update the badge count.
            let selection = self.selection.borrow();
            if selection.show_outbox {
                self.refresh_messages();
            } else {
                self.refresh_folders();
            }
        }
    }

    /// Desktop notification for background mail. Clicking it activates the
    /// application through the default action. Buttons act on exactly the
    /// messages that arrived in this sync — never on the whole unread inbox.
    /// When the arriving ids are unknown the buttons are omitted entirely:
    /// acting on "all unread" would archive mail the notification never named.
    pub(super) fn notify_new_mail(
        &self,
        account_id: AccountId,
        count: u32,
        message_ids: &[MessageId],
    ) {
        let application_active = self
            .widgets
            .window
            .application()
            .is_some_and(|application| {
                application
                    .windows()
                    .iter()
                    .any(|window| window.is_active())
            });
        if !self.app.config.borrow().ui.notifications || application_active {
            return;
        }
        let Some(application) = self.widgets.window.application() else {
            return;
        };
        let account = self
            .accounts
            .borrow()
            .iter()
            .find(|account| account.id == account_id)
            .map(|account| account.email.clone())
            .unwrap_or_else(|| "Mailin".to_owned());

        // Parameter for notification actions: account_id plus the message IDs
        // this notification is about (comma-separated). Without ids there is
        // nothing safe to act on, so no action buttons are offered.
        let param = if message_ids.is_empty() {
            None
        } else {
            Some(format!(
                "{}:{}",
                account_id,
                message_ids
                    .iter()
                    .map(|id| id.0.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ))
        };

        let notification = gio::Notification::new(mailin_core::plural_noun(
            count,
            "New message",
            "New messages",
        ));
        notification.set_body(Some(&format!(
            "{} in {account}",
            mailin_core::plural(count, "new message", "new messages")
        )));
        notification.set_default_action("app.present");

        if let Some(param) = param {
            // Add "Mark as read" button
            notification.add_button(
                "Mark as read",
                &format!("app.notification-mark-read::{}", param),
            );
            // Add "Archive" button
            notification.add_button("Archive", &format!("app.notification-archive::{}", param));
        }

        application.send_notification(Some(&format!("mailin-{account_id}")), &notification);
    }

    /// Show one banner for every error of a drain cycle. The banner's
    /// action is "Retry" when every error is connectivity-related (a
    /// re-sync may succeed) and "Details" otherwise; the unprettified error
    /// text is one dialog away instead of being truncated.
    pub(super) fn show_errors(&self, errors: &[BannerError]) {
        let all_retryable = errors.iter().all(|error| error.retryable);
        let collapsed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let title = if errors.len() == 1 {
            format!("Problem: {}", collapsed(&errors[0].friendly))
        } else {
            format!("{} problems occurred", errors.len())
        };
        let accounts = self.accounts.borrow();
        let details = errors
            .iter()
            .map(|error| {
                let details = collapsed(&error.details);
                match error.account_id {
                    Some(account_id) => {
                        let label = accounts
                            .iter()
                            .find(|account| account.id == account_id)
                            .map(|account| account.email.clone())
                            .unwrap_or_else(|| account_id.to_string());
                        format!("{label}:\n  {details}")
                    }
                    None => details,
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        drop(accounts);
        *self.error_details.borrow_mut() = details;
        self.error_button_is_retry.set(all_retryable);
        self.widgets
            .banner
            .set_button_label(Some(if all_retryable { "Retry" } else { "Details" }));
        self.widgets.banner.set_title(&title);
        self.widgets.banner_row.set_reveal_child(true);
        tracing::warn!(count = errors.len(), "errors surfaced in the UI");
    }

    /// Single-error convenience wrapper for background-worker failures
    /// (fetch/store errors, not core events). Same banner treatment.
    pub(super) fn show_error(&self, message: &str) {
        self.show_errors(&[BannerError {
            account_id: None,
            friendly: message.to_owned(),
            retryable: false,
            details: message.to_owned(),
        }]);
    }

    /// Open a dialog with the unprettified text of the current error
    /// banner — for support and bug reports. Never empty for a banner set
    /// by [`Self::show_errors`].
    /// Build the message-menu model for the current view. A `gio::Menu`
    /// section cannot be hidden, so the outbox actions (Retry/Discard/Edit)
    /// are only included while the outbox is being shown.
    pub(super) fn rebuild_message_menu(&self) {
        let show_outbox = self.selection.borrow().show_outbox;
        let menu = gio::Menu::new();
        menu.append(Some("_Archive"), Some("win.archive"));
        menu.append(Some("Move to _trash"), Some("win.delete"));
        menu.append(Some("Move to _folder…"), Some("win.move"));
        menu.append(Some("Mark as _junk"), Some("win.junk"));
        menu.append(Some("_Not junk"), Some("win.not-junk"));
        if show_outbox {
            let outbox_section = gio::Menu::new();
            outbox_section.append(Some("_Retry"), Some("win.outbox-retry"));
            outbox_section.append(Some("_Discard"), Some("win.outbox-discard"));
            outbox_section.append(Some("_Edit"), Some("win.outbox-edit"));
            menu.append_section(None, &outbox_section);
        }
        let destructive = gio::Menu::new();
        destructive.append(Some("Delete _permanently"), Some("win.delete-permanent"));
        destructive.append(Some("_Empty trash"), Some("win.empty-trash"));
        menu.append_section(None, &destructive);
        self.widgets.message_menu_button.set_menu_model(Some(&menu));
    }

    pub(super) fn show_error_details(&self) {
        let text = self.error_details.borrow().clone();
        if text.is_empty() {
            return;
        }
        let dialog = adw::AlertDialog::builder()
            .heading("Technical details")
            .body("The unedited error text, for support or bug reports.")
            .build();
        dialog.add_response("close", "Close");
        dialog.set_default_response(Some("close"));
        dialog.set_close_response("close");
        let view = gtk::TextView::new();
        view.set_editable(false);
        view.set_monospace(true);
        view.set_wrap_mode(gtk::WrapMode::WordChar);
        view.buffer().set_text(&text);
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_min_content_width(440);
        scroll.set_min_content_height(150);
        scroll.set_max_content_height(320);
        scroll.set_child(Some(&view));
        dialog.set_extra_child(Some(&scroll));
        let window = self.widgets.window.clone();
        dialog.choose(Some(&window), None::<&gio::Cancellable>, |_| {});
    }
}
