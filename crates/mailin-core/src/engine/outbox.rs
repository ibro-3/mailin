//! Outbox sender, scheduled actions and SMTP delivery.
//!
//! Split out of `engine.rs` (move-only): these functions share the engine's
//! state, command type and helpers, which stay in the parent module.

use super::*;

pub(super) async fn outbox_sender(state: Arc<EngineState>) {
    if let Err(error) = state.mailbox.store().reset_outbox_sending() {
        tracing::warn!(%error, "could not reset interrupted outbox entries");
    }

    loop {
        match state.mailbox.next_outgoing() {
            Ok(Some(entry)) => {
                if let Err(error) = deliver(&state, &entry).await {
                    tracing::warn!(outbox = entry.id, %error, "sending failed");
                    let _ = state.mailbox.store().set_outbox_state(
                        entry.id,
                        OutboxState::Failed,
                        Some(&error.to_string()),
                    );
                    state.mailbox.publish(Event::OutboxChanged);
                    // Back off before the next attempt, but wake up at once
                    // when the user retries an entry in the meantime.
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                        _ = state.outbox.notified() => {}
                    }
                }
            }
            Ok(None) => {
                let _ =
                    tokio::time::timeout(Duration::from_secs(60), state.outbox.notified()).await;
            }
            Err(error) => {
                tracing::warn!(%error, "could not read the outbox");
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

/// Background worker that executes scheduled actions (snooze, send-later, etc.)
pub(super) async fn scheduled_worker(state: Arc<EngineState>) {
    if let Err(error) = state.mailbox.store().reset_running_scheduled_actions() {
        tracing::warn!(%error, "could not reset interrupted scheduled actions");
    }

    loop {
        // Process all due actions
        let actions = match state.mailbox.store().due_actions() {
            Ok(actions) => actions,
            Err(e) => {
                tracing::warn!(%e, "failed to fetch due scheduled actions");
                tokio::time::sleep(Duration::from_secs(60)).await;
                continue;
            }
        };

        for action in actions {
            // Claim the action before dispatching so a slow execution can
            // never be re-dispatched on the next 60-second tick. Exactly one
            // caller flips `pending` → `running`; everyone else skips it.
            match state.mailbox.store().claim_scheduled_action(action.id) {
                Ok(true) => {}
                Ok(false) => continue, // Already claimed or finished elsewhere.
                Err(error) => {
                    tracing::warn!(
                        action_id = action.id,
                        %error,
                        "could not claim scheduled action"
                    );
                    continue;
                }
            }

            // Try to send to account worker first
            let account_id = action.account_id;
            let action_clone = action.clone();
            if state
                .scheduled_actions_sender
                .send((account_id, action))
                .is_err()
            {
                // Worker not running, execute directly as fallback (creates new connection)
                let state = state.clone();
                tokio::spawn(async move {
                    let result = execute_scheduled_action(&state, &action_clone).await;
                    if let Err(e) = result {
                        tracing::warn!(action_id = action_clone.id, %e, "scheduled action failed (fallback)");
                        let _ = state.mailbox.store().set_action_state(
                            action_clone.id,
                            "failed",
                            Some(&e.to_string()),
                        );
                    } else {
                        let _ =
                            state
                                .mailbox
                                .store()
                                .set_action_state(action_clone.id, "done", None);
                    }
                });
            }
        }

        // Wait for next check: either 60 seconds or until a new action is
        // scheduled.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            _ = state.scheduled.notified() => {}
        }
    }
}

pub(super) async fn execute_scheduled_action_with_session(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    _account: &Account,
    action: &ScheduledAction,
) -> Result<()> {
    match action.kind.as_str() {
        "snooze_message" => {
            let payload: SnoozePayload = serde_json::from_str(&action.payload_json)?;
            let return_folder_id = FolderId(payload.return_to_folder_id);

            // Move message back to original folder
            let folders = state.mailbox.list_folders(&action.account_id)?;
            let Some(snoozed) = rules::find_role(&folders, FolderRole::Snoozed) else {
                return Err(Error::Config("no Snoozed folder".into()));
            };
            let Some(return_folder) = folders.iter().find(|f| f.id == return_folder_id) else {
                return Err(Error::Config("return folder not found".into()));
            };

            // The local row id in the payload points at the row that was
            // deleted when the message was moved into Snoozed. Syncing the
            // Snoozed folder re-inserts it under a *new* row id (and possibly a
            // new UID), so resolve it by its stable RFC 5322 Message-ID first,
            // falling back to the recorded row id only if the header is absent.
            let message = match payload.rfc_message_id.as_deref() {
                Some(rfc_id) => state
                    .mailbox
                    .store()
                    .message_by_rfc_id(snoozed.id, rfc_id)?,
                None => None,
            };
            let message = match message {
                Some(message) => Some(message),
                None if payload.rfc_message_id.is_none() => {
                    state.mailbox.message(MessageId(payload.message_id))?
                }
                None => None,
            };

            let Some(message) = message else {
                return Ok(()); // Already gone
            };

            if message.folder_id != snoozed.id {
                return Ok(()); // Not in snoozed folder anymore
            }

            let uids = vec![message.uid];
            session.select(&snoozed.name).await?;
            session.move_messages(&uids, &return_folder.name).await?;

            let _ = state.mailbox.store().delete_message_by_id(message.id)?;
            state.mailbox.publish(Event::MessagesChanged {
                folder_id: snoozed.id,
            });
            state.mailbox.publish(Event::MessagesChanged {
                folder_id: return_folder_id,
            });
            Ok(())
        }
        _ => Err(Error::Config(format!(
            "unknown scheduled action kind: {}",
            action.kind
        ))),
    }
}

// Keep the old function for any direct calls (e.g., from tests), but it creates a new connection
pub(super) async fn execute_scheduled_action(
    state: &Arc<EngineState>,
    action: &ScheduledAction,
) -> Result<()> {
    // This is the fallback for when there's no worker running
    // It creates a new connection (not ideal but works for manual triggers)
    let account = state
        .mailbox
        .account(&action.account_id)?
        .ok_or(Error::AccountNotFound(action.account_id))?;
    let mut refreshed = account.clone();
    worker::refresh_oauth_tokens(state, &mut refreshed).await?;
    let imap_secret = imap_credential(state, &refreshed).await?;
    let mut session = crate::imap::ImapSession::connect(
        &refreshed.imap,
        imap_secret.expose_secret(),
        crate::tls::client_config()?,
    )
    .await?;
    execute_scheduled_action_with_session(&mut session, state, &refreshed, action).await
}

/// The IMAP credential for `account`: the OAuth2 access token when the
/// account authenticates with XOAUTH2, otherwise the stored password.
///
/// Each protocol uses its own credential — an SMTP token must never reach
/// the IMAP server and vice versa.
pub(super) async fn imap_credential(
    state: &Arc<EngineState>,
    account: &Account,
) -> Result<secrecy::SecretString> {
    if account.imap.auth_method == AuthMethod::OAuth2 {
        if account.imap.oauth2.access_token.is_empty() {
            return Err(Error::Credentials(
                "no OAuth2 access token is available for IMAP".into(),
            ));
        }
        Ok(secrecy::SecretString::new(
            account.imap.oauth2.access_token.clone().into(),
        ))
    } else {
        state.mailbox.password(&account.id)
    }
}

/// The SMTP credential for `account`.
pub(super) async fn smtp_credential(
    state: &Arc<EngineState>,
    account: &Account,
) -> Result<secrecy::SecretString> {
    if account.smtp.auth_method == AuthMethod::OAuth2 {
        if account.smtp.oauth2.access_token.is_empty() {
            return Err(Error::Credentials(
                "no OAuth2 access token is available for SMTP".into(),
            ));
        }
        Ok(secrecy::SecretString::new(
            account.smtp.oauth2.access_token.clone().into(),
        ))
    } else {
        state.mailbox.smtp_password(&account.id)
    }
}

pub(super) async fn deliver(state: &Arc<EngineState>, entry: &OutboxEntry) -> Result<()> {
    let mut account = state
        .mailbox
        .account(&entry.account_id)?
        .ok_or(Error::AccountNotFound(entry.account_id))?;

    // SMTP may be used before the IMAP worker has refreshed an expiring token.
    worker::refresh_oauth_tokens(state, &mut account).await?;
    let smtp_secret = smtp_credential(state, &account).await?;
    let password_or_token = smtp_secret.expose_secret();

    let envelope: OutgoingEnvelope = serde_json::from_str(&entry.envelope_json)?;

    state
        .mailbox
        .store()
        .set_outbox_state(entry.id, OutboxState::Sending, None)?;
    state.mailbox.publish(Event::OutboxChanged);

    crate::smtp::send(&account.smtp, password_or_token, &entry.raw, &envelope).await?;

    // The message is on its way. From here on, a failure to bookkeep must
    // never become a re-send: the entry stays in `sending` (not `failed`), so
    // it is not picked up by `next_queued_outbox` again this session. Marking
    // it `Sent` here is only a local convenience for the outbox view; a lost
    // marker is an accounting problem, not a delivery problem.
    if let Err(error) = state
        .mailbox
        .store()
        .set_outbox_state(entry.id, OutboxState::Sent, None)
    {
        tracing::error!(
            outbox = entry.id,
            %error,
            "message was sent but the outbox entry could not be marked as sent"
        );
        state.mailbox.publish(Event::OutboxChanged);
        return Ok(());
    }
    state.mailbox.publish(Event::OutboxChanged);

    append_to_sent(state, &account, &entry.raw).await;
    Ok(())
}

pub(super) async fn append_to_sent(state: &Arc<EngineState>, account: &Account, raw: &[u8]) {
    let sent = match state.mailbox.list_folders(&account.id) {
        Ok(folders) => folders
            .into_iter()
            .find(|folder| folder.role == FolderRole::Sent),
        Err(error) => {
            tracing::warn!(%error, "could not list folders for the Sent copy");
            return;
        }
    };
    let Some(sent) = sent else { return };

    // The Sent copy must authenticate with the IMAP credential, not with
    // whatever token the SMTP path used.
    let imap_secret = match imap_credential(state, account).await {
        Ok(secret) => secret,
        Err(error) => {
            tracing::warn!(%error, "could not obtain the IMAP credential for the Sent copy");
            return;
        }
    };

    let tls = match crate::tls::client_config() {
        Ok(tls) => tls,
        Err(error) => {
            tracing::warn!(%error, "could not prepare TLS for the Sent copy");
            return;
        }
    };
    match ImapSession::connect(&account.imap, imap_secret.expose_secret(), tls).await {
        Ok(mut session) => {
            if let Err(error) = session.append(&sent.name, "(\\Seen)", raw).await {
                tracing::warn!(folder = %sent.name, %error, "could not append to Sent");
            }
            session.logout().await;
        }
        Err(error) => {
            tracing::warn!(%error, "could not connect to store a copy in Sent");
        }
    }
}
