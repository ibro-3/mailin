//! Account worker: supervision, connection lifecycle, IDLE and command dispatch.
//!
//! Split out of `engine.rs` (move-only): these functions share the engine's
//! state, command type and helpers, which stay in the parent module.

use super::*;

pub(super) async fn supervise(
    state: Arc<EngineState>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut scheduled_actions: mpsc::UnboundedReceiver<(AccountId, ScheduledAction)>,
) {
    let mut workers: HashMap<AccountId, mpsc::UnboundedSender<Command>> = HashMap::new();
    let sender = tokio::spawn(outbox::outbox_sender(state.clone()));
    // scheduled_worker is now spawned in Engine::start

    // Start the workers of accounts that want background synchronization. A
    // worker connects and syncs the inbox on its own.
    if let Ok(accounts) = state.mailbox.list_accounts() {
        for account in accounts {
            if account.sync.background_sync {
                ensure_worker(&mut workers, &state, account.id);
            }
        }
    }

    loop {
        tokio::select! {
            command = commands.recv() => {
                if let Some(command) = command {
                    if matches!(command, Command::Shutdown) {
                        break;
                    }
                    // Batch commands fan out per account; everything else
                    // routes to a single worker. The command value itself is
                    // forwarded unchanged — there is no second enum to
                    // convert into.
                    let batches: Vec<(AccountId, Command)> = match command {
                        Command::BulkSetFlags { message_ids, add, remove } => {
                            group_by_account(&state, message_ids)
                                .into_iter()
                                .map(|(account_id, message_ids)| {
                                    (account_id, Command::BulkSetFlags {
                                        message_ids,
                                        add: add.clone(),
                                        remove: remove.clone(),
                                    })
                                })
                                .collect()
                        }
                        Command::MoveMessages { message_ids, target } => {
                            group_by_account(&state, message_ids)
                                .into_iter()
                                .map(|(account_id, message_ids)| {
                                    (account_id, Command::MoveMessages { message_ids, target })
                                })
                                .collect()
                        }
                        Command::SnoozeMessages { message_ids, due_at } => {
                            group_by_account(&state, message_ids)
                                .into_iter()
                                .map(|(account_id, message_ids)| {
                                    (account_id, Command::SnoozeMessages { message_ids, due_at })
                                })
                                .collect()
                        }
                        Command::UnsnoozeMessages { message_ids } => {
                            group_by_account(&state, message_ids)
                                .into_iter()
                                .map(|(account_id, message_ids)| {
                                    (account_id, Command::UnsnoozeMessages { message_ids })
                                })
                                .collect()
                        }
                        command => {
                            match command_account(&state, &command) {
                                Some(account_id) => vec![(account_id, command)],
                                None => Vec::new(),
                            }
                        }
                    };
                    for (account_id, command) in batches {
                        let worker = ensure_worker(&mut workers, &state, account_id);
                        let _ = worker.send(command);
                    }
                } else {
                    break;
                }
            }
            scheduled_action = scheduled_actions.recv() => {
                if let Some((account_id, action)) = scheduled_action {
                    let worker = ensure_worker(&mut workers, &state, account_id);
                    let _ = worker.send(Command::ExecuteScheduledAction { action });
                }
            }
        }
    }

    for worker in workers.values() {
        let _ = worker.send(Command::Stop);
    }
    sender.abort();
    let _ = sender.await;
}

pub(super) fn ensure_worker(
    workers: &mut HashMap<AccountId, mpsc::UnboundedSender<Command>>,
    state: &Arc<EngineState>,
    account_id: AccountId,
) -> mpsc::UnboundedSender<Command> {
    if let Some(sender) = workers.get(&account_id) {
        if !sender.is_closed() {
            return sender.clone();
        }
        // The task exited (for example because the account was removed);
        // replace it so the command is not dropped.
        workers.remove(&account_id);
    }

    let (sender, receiver) = mpsc::unbounded_channel();
    let state = state.clone();
    tokio::spawn(async move {
        account_worker(state, account_id, receiver).await;
    });
    workers.insert(account_id, sender.clone());
    sender
}

pub(super) fn account_for_folder(state: &EngineState, folder_id: FolderId) -> Option<AccountId> {
    state
        .mailbox
        .folder(folder_id)
        .ok()
        .flatten()
        .map(|folder| folder.account_id)
}

pub(super) fn account_for_message(state: &EngineState, message_id: MessageId) -> Option<AccountId> {
    let message = state.mailbox.message(message_id).ok().flatten()?;
    account_for_folder(state, message.folder_id)
}

/// Group a batch of messages by their account, so one command per account
/// can be sent to the right worker.
pub(super) fn group_by_account(
    state: &EngineState,
    message_ids: Vec<MessageId>,
) -> Vec<(AccountId, Vec<MessageId>)> {
    let mut by_account: HashMap<AccountId, Vec<MessageId>> = HashMap::new();
    for message_id in message_ids {
        if let Some(account_id) = account_for_message(state, message_id) {
            by_account.entry(account_id).or_default().push(message_id);
        }
    }
    by_account.into_iter().collect()
}

/// The account a single-target command routes to, or `None` when the target
/// no longer exists (the command is then dropped, as before).
pub(super) fn command_account(state: &EngineState, command: &Command) -> Option<AccountId> {
    match command {
        Command::SyncAccount(account_id)
        | Command::SyncCalendars(account_id)
        | Command::EmptyTrash(account_id)
        | Command::SaveDraft { account_id, .. }
        | Command::DiscardDraft { account_id, .. }
        | Command::RetryOutbox { account_id, .. }
        | Command::CancelOutbox { account_id, .. }
        | Command::CreateFolder { account_id, .. } => Some(*account_id),
        Command::SyncFolder(folder_id)
        | Command::ApplyRules { folder_id, .. }
        | Command::RenameFolder { folder_id, .. }
        | Command::DeleteFolder(folder_id)
        | Command::SubscribeFolder { folder_id, .. } => account_for_folder(state, *folder_id),
        Command::FetchBody(message_id)
        | Command::RefreshBody(message_id)
        | Command::SetFlags { message_id, .. } => account_for_message(state, *message_id),
        // Batch commands are fanned out by the supervisor; Stop/Shutdown are
        // control signals, never routed here.
        Command::BulkSetFlags { .. }
        | Command::MoveMessages { .. }
        | Command::SnoozeMessages { .. }
        | Command::UnsnoozeMessages { .. }
        | Command::ExecuteScheduledAction { .. }
        | Command::Stop
        | Command::Shutdown => None,
    }
}

pub(super) async fn account_worker(
    state: Arc<EngineState>,
    account_id: AccountId,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    let mut pending = VecDeque::new();
    let mut backoff = INITIAL_BACKOFF;

    loop {
        let mut account = match state.mailbox.account(&account_id) {
            Ok(Some(account)) => account,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%account_id, %error, "could not load the account");
                if !wait_with_backoff(&mut commands, &mut pending, backoff).await {
                    return;
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };

        // Refresh an expiring OAuth2 access token before connecting. The
        // refreshed token is persisted so a restart does not need another
        // round-trip.
        if let Err(error) = refresh_oauth_tokens(&state, &mut account).await {
            state.mailbox.publish(Event::AccountError {
                account_id,
                message: error.friendly(),
                retryable: is_retryable(&error),
                details: error.to_string(),
            });
            tracing::warn!(%account_id, %error, "could not refresh OAuth2 tokens");
            if !wait_with_backoff(&mut commands, &mut pending, backoff).await {
                return;
            }
            backoff = next_backoff(backoff);
            continue;
        }

        // For OAuth2 accounts, we need the access token instead of a password
        let auth_creds = match outbox::imap_credential(&state, &account).await {
            Ok(creds) => creds,
            Err(error) => {
                state.mailbox.publish(Event::AccountError {
                    account_id,
                    message: error.friendly(),
                    retryable: is_retryable(&error),
                    details: error.to_string(),
                });
                tracing::warn!(%account_id, %error, "could not obtain the IMAP credential");
                if !wait_with_backoff(&mut commands, &mut pending, backoff).await {
                    return;
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };

        let started = Instant::now();
        match run_session(&state, &account, auth_creds, &mut commands, &mut pending).await {
            Ok(()) => return,
            Err(error) => {
                match &error {
                    // A command the user asked for failed: say what didn't
                    // work, without suggesting a full sync as "Retry".
                    Error::ActionFailed { .. } => {
                        state.mailbox.publish(Event::ActionFailed {
                            account_id,
                            message: error.friendly(),
                            retryable: false,
                            details: error.to_string(),
                        });
                    }
                    _ => {
                        state.mailbox.publish(Event::AccountError {
                            account_id,
                            message: error.friendly(),
                            retryable: is_retryable(&error),
                            details: error.to_string(),
                        });
                    }
                }
                // Network/connection failures -> Offline, others -> Error.
                // Match the structured io::ErrorKind first; narrow, explicit
                // phrases are used for string-wrapped network errors so
                // server-side failures such as "connection limit exceeded"
                // are not misreported as the client being offline.
                let is_offline = is_offline_error(&error);
                let status = if is_offline {
                    SyncStatus::Offline
                } else {
                    SyncStatus::Error
                };
                folders::set_sync_status(&state, account_id, status);
                tracing::warn!(%account_id, %error, "account session failed");
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = INITIAL_BACKOFF;
                }
                if !wait_with_backoff(&mut commands, &mut pending, backoff).await {
                    return;
                }
                backoff = next_backoff(backoff);
            }
        }
    }
}

/// Whether an error from a sync/session indicates a connectivity problem
/// rather than a protocol, auth or configuration failure.
///
/// Structured `io::Error` kinds are trusted; everything else is matched
/// against specific network phrases (not the bare word "connection", so
/// server-side errors like "connection limit exceeded" classify as `Error`).
pub(super) fn worker_action_name(command: &Command) -> &'static str {
    match command {
        Command::MoveMessages { target, .. } => match target {
            MoveTarget::Archive => "archive the messages",
            MoveTarget::Trash => "move the messages to Trash",
            MoveTarget::Junk => "mark the messages as Junk",
            MoveTarget::Inbox => "move the messages to Inbox",
            MoveTarget::Permanent => "permanently delete the messages",
            MoveTarget::Folder(_) => "move the messages",
        },
        Command::EmptyTrash(_) => "empty Trash",
        Command::SaveDraft { .. } => "save the draft",
        Command::DiscardDraft { .. } => "discard the draft",
        Command::RetryOutbox { .. } => "retry sending the message",
        Command::CancelOutbox { .. } => "cancel the message",
        Command::SetFlags { .. } | Command::BulkSetFlags { .. } => "update the messages",
        Command::SnoozeMessages { .. } => "snooze the messages",
        Command::UnsnoozeMessages { .. } => "unsnooze the messages",
        Command::ApplyRules { .. } => "apply the rules",
        _ => "run a command",
    }
}

/// Attach the operation a worker was performing to its failure, so the UI can
/// tell the user what didn't work instead of a bare transport error.
pub(super) fn action_failed(action: &'static str, error: Error) -> Error {
    Error::ActionFailed {
        action: action.into(),
        reason: error.to_string(),
    }
}

pub(super) fn is_offline_error(error: &Error) -> bool {
    if let Error::Io(io) = error {
        return matches!(
            io.kind(),
            std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::NetworkUnreachable
                | std::io::ErrorKind::HostUnreachable
                | std::io::ErrorKind::AddrNotAvailable
        );
    }
    let text = error.to_string().to_lowercase();
    [
        "connection refused",
        "connection reset",
        "connection timed out",
        "connection closed",
        "connection aborted",
        "dns failure",
        "dns resolution",
        "name or service not known",
        "network unreachable",
        "host unreachable",
        "no route to host",
        "timed out",
        "broken pipe",
        "not connected",
        "eof",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Whether an account session failure should offer the user a "Retry" action.
///
/// Only connectivity failures are retryable: a re-sync may succeed once the
/// network or server comes back. Auth, configuration, protocol and
/// server-side failures keep failing until something changes, so offering
/// Retry is noise. (User-initiated action failures are published as
/// `ActionFailed` and never reach the retryable path.)
pub(super) fn is_retryable(error: &Error) -> bool {
    is_offline_error(error)
}

pub(super) fn next_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_BACKOFF)
}

/// Refresh the OAuth2 access tokens in place when they are about to expire.
///
/// A no-op for password accounts, accounts without a refresh token, and tokens
/// that are still valid. New tokens are written back to the store so they
/// survive a restart.
///
/// IMAP and SMTP are refreshed independently when they use different grants
/// (different provider, client id or refresh token — or only one side is an
/// OAuth2 account). When both sides share the same grant, a single refresh
/// covers both; refreshing twice would break providers that rotate refresh
/// tokens on every exchange.
pub(super) async fn refresh_oauth_tokens(
    state: &Arc<EngineState>,
    account: &mut Account,
) -> Result<()> {
    if account.imap.auth_method != AuthMethod::OAuth2
        && account.smtp.auth_method != AuthMethod::OAuth2
    {
        return Ok(());
    }

    // Access tokens are not persisted, so the freshly loaded account copy
    // always starts with an empty token. A cached grant from this process
    // avoids a token round-trip on every operation.
    let cached = state.oauth_grants.read().ok().map(|grants| {
        grants
            .get(&account.id)
            .cloned()
            .unwrap_or_else(OAuthGrantCache::default)
    });

    let mut imap_tokens = account.imap.oauth2.clone();
    let mut smtp_tokens = account.smtp.oauth2.clone();
    if account.imap.auth_method == AuthMethod::OAuth2
        && let Some(fresh) = cached
            .as_ref()
            .and_then(|cache| cache.imap.as_ref())
            .filter(|token| !token.access_token.is_empty() && !token.is_expired())
    {
        imap_tokens = fresh.clone();
    }
    if account.smtp.auth_method == AuthMethod::OAuth2
        && let Some(fresh) = cached
            .as_ref()
            .and_then(|cache| cache.smtp.as_ref())
            .filter(|token| !token.access_token.is_empty() && !token.is_expired())
    {
        smtp_tokens = fresh.clone();
    }

    // A grant whose access token is missing or expired must be refreshed.
    let imap_needs = account.imap.auth_method == AuthMethod::OAuth2
        && !imap_tokens.refresh_token.is_empty()
        && (imap_tokens.access_token.is_empty() || imap_tokens.is_expired());
    let smtp_needs = account.smtp.auth_method == AuthMethod::OAuth2
        && !smtp_tokens.refresh_token.is_empty()
        && (smtp_tokens.access_token.is_empty() || smtp_tokens.is_expired());

    if !imap_needs && !smtp_needs {
        account.imap.oauth2 = imap_tokens;
        account.smtp.oauth2 = smtp_tokens;
        return Ok(());
    }

    let shared_grant = account.imap.auth_method == AuthMethod::OAuth2
        && account.smtp.auth_method == AuthMethod::OAuth2
        && account.imap.oauth2.provider == account.smtp.oauth2.provider
        && account.imap.oauth2.client_id == account.smtp.oauth2.client_id
        && account.imap.oauth2.refresh_token == account.smtp.oauth2.refresh_token;

    // Refresh from the account's current refresh token: it is the one just
    // loaded from the keyring and therefore newer than any cached grant.
    if shared_grant {
        // One login, one refresh. Assign the result to both sides so the
        // shared grant stays consistent even if only one side is expired.
        let mut source = imap_tokens.clone();
        source.refresh_token = account.imap.oauth2.refresh_token.clone();
        let refreshed = refresh_tokens(&source).await?;
        imap_tokens = refreshed.clone();
        smtp_tokens = refreshed;
    } else {
        if imap_needs {
            let mut source = imap_tokens.clone();
            source.refresh_token = account.imap.oauth2.refresh_token.clone();
            imap_tokens = refresh_tokens(&source).await?;
        }
        if smtp_needs {
            let mut source = smtp_tokens.clone();
            source.refresh_token = account.smtp.oauth2.refresh_token.clone();
            smtp_tokens = refresh_tokens(&source).await?;
        }
    }

    account.imap.oauth2 = imap_tokens;
    account.smtp.oauth2 = smtp_tokens;

    // Persist the refresh tokens (the access token is skipped) and remember
    // the grant in memory for the rest of the process.
    state.mailbox.save_account(account, None)?;
    let mut grants = state
        .oauth_grants
        .write()
        .map_err(|_| Error::LockPoisoned)?;
    let entry = grants.entry(account.id).or_default();
    if account.imap.auth_method == AuthMethod::OAuth2 {
        entry.imap = Some(account.imap.oauth2.clone());
    }
    if account.smtp.auth_method == AuthMethod::OAuth2 {
        entry.smtp = Some(account.smtp.oauth2.clone());
    }
    Ok(())
}

pub(super) async fn refresh_tokens(tokens: &OAuth2Tokens) -> Result<OAuth2Tokens> {
    let provider = tokens.provider;
    let client_id = tokens.client_id.clone();
    let refresh_token = tokens.refresh_token.clone();
    tokio::task::spawn_blocking(move || crate::oauth::refresh(provider, &client_id, &refresh_token))
        .await
        .map_err(|error| Error::OAuth(format!("token refresh task failed: {error}")))?
}

/// Wait before reconnecting, but keep accepting commands. Returns `false` when
/// the worker should stop.
pub(super) async fn wait_with_backoff(
    commands: &mut mpsc::UnboundedReceiver<Command>,
    pending: &mut VecDeque<Command>,
    duration: Duration,
) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return true,
            command = commands.recv() => match command {
                Some(Command::Stop) | None => return false,
                Some(command) => pending.push_back(command),
            },
        }
    }
}

/// Run one IMAP connection until it fails or a stop is requested. `Ok(())`
/// means the worker was asked to stop.
pub(super) async fn run_session(
    state: &Arc<EngineState>,
    account: &Account,
    auth_creds: secrecy::SecretString,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    pending: &mut VecDeque<Command>,
) -> Result<()> {
    let tls = crate::tls::client_config()?;
    let password_or_token = auth_creds.expose_secret();
    let mut session = ImapSession::connect(&account.imap, password_or_token, tls).await?;
    folders::set_sync_status(state, account.id, SyncStatus::Syncing);
    let remote = session.list_folders().await?;
    sync::refresh_folders(&state.mailbox, account.id, &remote)?;

    let global_poll = state
        .mailbox
        .config_snapshot()
        .map(|config| config.sync.poll_interval_secs);
    let poll = poll_interval(account.sync.poll_interval_secs, global_poll);
    let idle_capable = session.supports_idle();

    if let Some(inbox) = folders::inbox_folder(state, account) {
        let mode = folders::initial_mode(&inbox);
        folders::sync_folder_logged(&mut session, state, inbox.id, mode).await;
    }
    // One retention sweep per session, right after the initial sync: drop
    // cached messages older than the configured number of days. This only
    // deletes local rows; the server is never touched.
    folders::retention_sweep(state, account);
    folders::set_sync_status(state, account.id, SyncStatus::Connected);
    folders::set_last_sync_at(state, account.id, crate::now_unix());

    let mut last_full = Instant::now();

    loop {
        // Pending commands were queued while the worker was reconnecting.
        if let Some(command) = pending.pop_front() {
            let action = worker_action_name(&command);
            if handle_command(&mut session, state, account, command)
                .await
                .map_err(|error| action_failed(action, error))?
            {
                session.logout().await;
                return Ok(());
            }
            continue;
        }
        match commands.try_recv() {
            Ok(Command::Stop) => {
                session.logout().await;
                return Ok(());
            }
            Ok(command) => {
                let action = worker_action_name(&command);
                if handle_command(&mut session, state, account, command)
                    .await
                    .map_err(|error| action_failed(action, error))?
                {
                    session.logout().await;
                    return Ok(());
                }
                continue;
            }
            Err(mpsc::error::TryRecvError::Empty) => {}
            Err(mpsc::error::TryRecvError::Disconnected) => {
                session.logout().await;
                return Ok(());
            }
        }

        let command;

        if idle_capable {
            if let Some(inbox) = folders::inbox_folder(state, account) {
                session.select(&inbox.name).await?;
                let (restored, received, new_data) = idle_wait(session, poll, commands).await?;
                session = restored;
                command = received;
                // Apply what the server announced while we were idle. An
                // EXPUNGE/VANISHED means messages were removed: an
                // incremental sync would never notice, so refresh fully.
                let unsolicited = session.drain_unsolicited();
                if unsolicited.expunged {
                    folders::sync_folder_logged(&mut session, state, inbox.id, SyncMode::Full)
                        .await;
                } else if new_data || unsolicited.new_data || command.is_none() {
                    // A wake-up means new mail; a timeout is our polling tick.
                    folders::sync_folder_logged(
                        &mut session,
                        state,
                        inbox.id,
                        SyncMode::Incremental,
                    )
                    .await;
                }
            } else {
                command = wait_for_command(poll, commands).await;
            }
        } else {
            command = wait_for_command(poll, commands).await;
            // Polling ticks also refresh the inbox, but a stop request should
            // not wait for a network round trip.
            let inbox = if matches!(command, Some(Command::Stop)) {
                None
            } else {
                folders::inbox_folder(state, account)
            };
            if let Some(inbox) = inbox {
                let unsolicited = session.drain_unsolicited();
                let mode = if unsolicited.expunged {
                    SyncMode::Full
                } else {
                    SyncMode::Incremental
                };
                folders::sync_folder_logged(&mut session, state, inbox.id, mode).await;
            }
        }

        if let Some(command) = command {
            let action = worker_action_name(&command);
            if handle_command(&mut session, state, account, command)
                .await
                .map_err(|error| action_failed(action, error))?
            {
                session.logout().await;
                return Ok(());
            }
        }

        if last_full.elapsed() >= FULL_SYNC_INTERVAL {
            if let Some(inbox) = folders::inbox_folder(state, account) {
                folders::sync_folder_logged(&mut session, state, inbox.id, SyncMode::Full).await;
            }
            // Deletions and flag changes made by other clients in folders the
            // user actually reads must not wait for a manual sync: refresh
            // every recently-synced folder on the same cadence. The inbox is
            // already covered above.
            if let Ok(folders) = state.mailbox.list_folders(&account.id) {
                let now = crate::now_unix();
                for folder in folders {
                    if folder.role == FolderRole::Inbox
                        || !folders::folder_allowed(account, &folder)
                    {
                        continue;
                    }
                    let recently_used = folder
                        .last_synced_at
                        .is_some_and(|at| now - at <= RECENT_FOLDER_WINDOW_SECS);
                    if recently_used {
                        folders::sync_folder_logged(&mut session, state, folder.id, SyncMode::Full)
                            .await;
                    }
                }
            }
            last_full = Instant::now();
        }
    }
}

pub(super) async fn wait_for_command(
    wait: Duration,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> Option<Command> {
    match tokio::time::timeout(wait, commands.recv()).await {
        Ok(Some(command)) => Some(command),
        Ok(None) => Some(Command::Stop),
        Err(_) => None,
    }
}

/// Enter IDLE and wait for server activity, a timeout or a queued command.
///
/// Returns the restored session, the command that interrupted the wait (if
/// any) and whether the server announced new data.
pub(super) async fn idle_wait(
    session: ImapSession,
    wait: Duration,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> Result<(ImapSession, Option<Command>, bool)> {
    let condstore = session.supports_condstore();
    let idle = session.supports_idle();
    let supports_move = session.supports_move();
    let supports_uidplus = session.supports_uidplus();
    let mut handle = session.into_session().idle();
    handle
        .init()
        .await
        .map_err(|e| Error::Imap(format!("IDLE failed: {e}")))?;

    let (future, interrupt) = handle.wait_with_timeout(wait);
    let mut future = Box::pin(future);
    let mut command = None;
    let mut new_data = false;

    tokio::select! {
        result = &mut future => {
            match result.map_err(|e| Error::Imap(format!("IDLE failed: {e}")))? {
                IdleResponse::NewData(_) => new_data = true,
                IdleResponse::Timeout | IdleResponse::ManualInterrupt => {}
            }
        }
        received = commands.recv() => {
            command = Some(received.unwrap_or(Command::Stop));
            // Dropping the stop source interrupts the idle stream.
            drop(interrupt);
            let _ = (&mut future).await;
        }
    }

    drop(future);
    let inner = handle
        .done()
        .await
        .map_err(|e| Error::Imap(format!("IDLE failed: {e}")))?;
    Ok((
        ImapSession::from_session(inner, condstore, idle, supports_move, supports_uidplus),
        command,
        new_data,
    ))
}

/// Handle one command. Returns `true` when the worker should stop.
pub(super) async fn handle_command(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
    command: Command,
) -> Result<bool> {
    match command {
        // Stop ends the worker; Shutdown is a supervisor-level signal that
        // never reaches a worker, but treat it the same way defensively.
        Command::Stop | Command::Shutdown => return Ok(true),
        Command::SyncAccount(_) => {
            let remote = session.list_folders().await?;
            let folders = sync::refresh_folders(&state.mailbox, account.id, &remote)?;
            for folder in folders
                .into_iter()
                .filter(|folder| folders::folder_allowed(account, folder))
            {
                folders::sync_folder_logged(session, state, folder.id, SyncMode::Full).await;
            }
        }
        Command::SyncFolder(folder_id) => {
            if let Some(folder) = state.mailbox.folder(folder_id)? {
                let mode = folders::initial_mode(&folder);
                folders::sync_folder_logged(session, state, folder_id, mode).await;
            }
        }
        Command::SyncCalendars(_) => {
            calendars::sync_calendars(session, state, account).await?;
        }
        Command::FetchBody(message_id) => {
            actions::fetch_body(session, state, message_id, false).await?;
        }
        Command::RefreshBody(message_id) => {
            actions::fetch_body(session, state, message_id, true).await?;
        }
        Command::SetFlags {
            message_id,
            add,
            remove,
        } => {
            actions::set_flags(session, state, message_id, &add, &remove).await?;
        }
        Command::BulkSetFlags {
            message_ids,
            add,
            remove,
        } => {
            actions::bulk_set_flags(session, state, &message_ids, &add, &remove).await?;
        }
        Command::MoveMessages {
            message_ids,
            target,
        } => {
            actions::move_messages(session, state, account, &message_ids, target).await?;
        }
        Command::EmptyTrash(_) => {
            rules::empty_trash(session, state, account).await?;
        }
        Command::SaveDraft { draft, .. } => {
            folders::save_draft(session, state, account, *draft).await?;
        }
        Command::DiscardDraft { draft_key, .. } => {
            folders::discard_draft(session, state, account, &draft_key).await?;
        }
        Command::RetryOutbox { entry_id, .. } => {
            state.mailbox.retry_outbox(entry_id)?;
            // The entry is queued again: wake the sender so it does not sit
            // out the rest of its 60-second wait.
            state.outbox.notify_one();
        }
        Command::CancelOutbox { entry_id, .. } => {
            state.mailbox.cancel_outbox(entry_id)?;
        }
        Command::SnoozeMessages {
            message_ids,
            due_at,
        } => {
            actions::snooze_messages(session, state, account, &message_ids, due_at).await?;
        }
        Command::UnsnoozeMessages { message_ids } => {
            actions::unsnooze_messages(session, state, account, &message_ids).await?;
        }
        Command::ApplyRules {
            folder_id,
            message_ids,
        } => {
            rules::apply_rules(session, state, account, folder_id, &message_ids).await?;
        }
        Command::CreateFolder {
            account_id,
            name,
            delimiter,
            role,
        } => {
            folders::create_folder_imap(session, state, account_id, &name, &delimiter, role)
                .await?;
        }
        Command::RenameFolder {
            folder_id,
            new_name,
        } => {
            folders::rename_folder_imap(session, state, folder_id, &new_name).await?;
        }
        Command::DeleteFolder(folder_id) => {
            folders::delete_folder_imap(session, state, folder_id).await?;
        }
        Command::SubscribeFolder {
            folder_id,
            subscribe,
        } => {
            folders::subscribe_folder_imap(session, state, folder_id, subscribe).await?;
        }
        Command::ExecuteScheduledAction { action } => {
            // The worker path must record the terminal state itself; otherwise
            // `due_actions()` keeps returning the action and it is re-dispatched
            // every 60 seconds forever.
            match outbox::execute_scheduled_action_with_session(session, state, account, &action)
                .await
            {
                Ok(()) => {
                    let _ = state
                        .mailbox
                        .store()
                        .set_action_state(action.id, "done", None);
                }
                Err(e) => {
                    tracing::warn!(action_id = action.id, %e, "scheduled action failed");
                    let _ = state.mailbox.store().set_action_state(
                        action.id,
                        "failed",
                        Some(&e.to_string()),
                    );
                }
            }
        }
    }
    Ok(false)
}
