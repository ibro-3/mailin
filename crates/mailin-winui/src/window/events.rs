//! Event pump: draining engine events into widget updates.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // ---------------------------------------------------------------- events

    pub(super) fn drain_events(self: &Rc<Self>, events: &Mutex<broadcast::Receiver<Event>>) {
        let mut accounts_changed = false;
        let mut folders_changed = false;
        let mut messages_changed = false;
        let mut body_ready = None;
        // Every error of this drain cycle is collected, not just the last:
        // two accounts failing in the same 200 ms window must both surface
        // (matches the GTK front-end's aggregated banner).
        let mut cycle_errors: Vec<(Option<mailin_core::AccountId>, String, String, bool)> =
            Vec::new();
        let mut new_messages = Vec::new();
        let mut outbox_changed = false;

        {
            let mut events = events.lock().unwrap_or_else(|error| error.into_inner());
            loop {
                match events.try_recv() {
                    Ok(Event::AccountsChanged) => accounts_changed = true,
                    Ok(Event::FoldersChanged { .. }) => folders_changed = true,
                    Ok(Event::MessagesChanged { folder_id }) => {
                        let state = self.state();
                        if state.selection.search || state.selection.folder == Some(folder_id) {
                            messages_changed = true;
                        }
                    }
                    Ok(Event::NewMessages {
                        account_id,
                        count,
                        message_ids,
                        ..
                    }) => new_messages.push((account_id, count, message_ids)),
                    Ok(Event::BodyReady { message_id }) => body_ready = Some(message_id),
                    Ok(Event::OutboxChanged) => outbox_changed = true,
                    Ok(Event::AccountError {
                        account_id,
                        message,
                        retryable,
                        details,
                    }) => {
                        self.account_errors
                            .borrow_mut()
                            .insert(account_id, message.clone());
                        cycle_errors.push((Some(account_id), message, details, retryable));
                    }
                    Ok(Event::ScheduledActionRan { .. }) => {
                        // A scheduled action moved messages around: refresh the
                        // folders and the message list.
                        folders_changed = true;
                        messages_changed = true;
                    }
                    Ok(Event::ActionFailed {
                        account_id,
                        message,
                        retryable,
                        details,
                    }) => cycle_errors.push((Some(account_id), message, details, retryable)),
                    Ok(Event::SyncStatusChanged { account_id, status }) => {
                        // The button follows every account's sync state, so a
                        // sync of a background account also disables it.
                        let syncing = status == mailin_core::model::SyncStatus::Syncing;
                        self.update_syncing_accounts(account_id, syncing);
                        {
                            let mut started = self.sync_started.borrow_mut();
                            if syncing {
                                started.entry(account_id).or_insert_with(format::now_unix);
                            } else {
                                started.remove(&account_id);
                            }
                        }
                        if status != mailin_core::model::SyncStatus::Error {
                            self.account_errors.borrow_mut().remove(&account_id);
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
            if self.state().selection.message == Some(message_id) {
                self.render_body(message_id);
                self.render_attachments(message_id);
                if let Some(message) = self.selected_message() {
                    self.render_headers(&message);
                    self.update_actions(&message);
                }
            }
        }
        for (account_id, count, message_ids) in new_messages {
            let account = self
                .state()
                .accounts
                .iter()
                .find(|account| account.id == account_id)
                .map(|account| account.email.clone())
                .unwrap_or_else(|| "Mailin".to_owned());
            let text = format!(
                "{} in {account}",
                mailin_core::plural(count, "new message", "new messages")
            );
            self.show_banner(&text);
            self.show_toast_notification(account_id, &text, &message_ids);
        }
        if outbox_changed {
            // Read the flag and drop the guard first: refresh_messages() and
            // refresh_folders() lock `state` again, which would deadlock here.
            let show_outbox = self.state().show_outbox;
            if show_outbox {
                self.refresh_messages();
            } else {
                self.refresh_folders();
            }
        }
        if !cycle_errors.is_empty() {
            self.show_cycle_errors(&cycle_errors);
        }
        self.update_sync_status_chip();
    }

    /// Surface every error of one drain cycle in a single banner, with the
    /// untruncated details of all of them behind the Details button — the
    /// same treatment the GTK front-end gives aggregated errors.
    pub(super) fn show_cycle_errors(
        &self,
        errors: &[(Option<mailin_core::AccountId>, String, String, bool)],
    ) {
        let collapsed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let title = if errors.len() == 1 {
            format!("Problem: {}", collapsed(&errors[0].1))
        } else {
            format!("{} problems occurred", errors.len())
        };
        let accounts = self.state().accounts.clone();
        let details = errors
            .iter()
            .map(|(account_id, _, details, _)| {
                let details = collapsed(details);
                match account_id {
                    Some(account_id) => {
                        let label = accounts
                            .iter()
                            .find(|account| account.id == *account_id)
                            .map(|account| account.email.clone())
                            .unwrap_or_else(|| account_id.to_string());
                        format!("{label}:\n  {details}")
                    }
                    None => details,
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let all_retryable = errors.iter().all(|(_, _, _, retryable)| *retryable);
        *self.error_details.borrow_mut() = details;
        self.show_banner_severity(&title, mailin_winui_sys::InfoBarSeverity::Error);
        let _ = ui::set_visible(&self.widgets.banner_details, true);
        let _ = ui::set_visible(&self.widgets.banner_retry, all_retryable);
        tracing::warn!(count = errors.len(), "errors surfaced in the UI");
    }
}
