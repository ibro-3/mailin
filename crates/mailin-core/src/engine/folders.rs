//! Folder management, draft storage and sync bookkeeping.
//!
//! Split out of `engine.rs` (move-only): these functions share the engine's
//! state, command type and helpers, which stay in the parent module.

use super::*;

pub(super) async fn save_draft(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
    mut draft: OutgoingMessage,
) -> Result<()> {
    let folders = state.mailbox.list_folders(&account.id)?;
    let Some(drafts) = rules::find_role(&folders, FolderRole::Drafts).cloned() else {
        return Err(Error::Config(
            "the account has no Drafts folder; create one on the server first".into(),
        ));
    };
    if draft.draft_key.is_none() {
        draft.draft_key = Some(crate::compose::new_draft_key(&draft.from_addr));
    }
    let raw = draft.build_draft()?;

    session.select(&drafts.name).await?;
    if let Some(key) = draft.draft_key.clone() {
        discard_draft_key(session, state, &drafts, &key).await?;
    }
    session
        .append(&drafts.name, "(\\Draft \\Seen)", &raw)
        .await?;
    sync_folder_logged(session, state, drafts.id, SyncMode::Full).await;
    Ok(())
}

pub(super) async fn discard_draft(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
    draft_key: &str,
) -> Result<()> {
    let folders = state.mailbox.list_folders(&account.id)?;
    let Some(drafts) = rules::find_role(&folders, FolderRole::Drafts).cloned() else {
        return Ok(());
    };
    session.select(&drafts.name).await?;
    discard_draft_key(session, state, &drafts, draft_key).await
}

pub(super) async fn discard_draft_key(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    drafts: &Folder,
    draft_key: &str,
) -> Result<()> {
    let key = draft_key
        .trim()
        .trim_matches(['<', '>'])
        .replace(['"', '\r', '\n'], "");
    if key.is_empty() {
        return Ok(());
    }
    let query = format!("HEADER Message-ID \"<{key}>\"");
    let mut uids: Vec<u32> = session.search(&query).await?.into_iter().collect();
    uids.sort_unstable();
    if uids.is_empty() {
        return Ok(());
    }
    session.delete_messages(&uids).await?;
    for uid in uids {
        let _ = state.mailbox.store().delete_message(drafts.id, uid)?;
    }
    state.mailbox.publish(Event::MessagesChanged {
        folder_id: drafts.id,
    });
    Ok(())
}

/// Create a new folder via IMAP and locally.
pub(super) async fn create_folder_imap(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account_id: AccountId,
    name: &str,
    _delimiter: &str,
    _role: FolderRole,
) -> Result<()> {
    session.create_folder(name).await?;
    let remote = session.list_folders().await?;
    sync::refresh_folders(&state.mailbox, account_id, &remote)?;
    Ok(())
}

/// Rename a folder via IMAP and locally.
pub(super) async fn rename_folder_imap(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    folder_id: FolderId,
    new_name: &str,
) -> Result<()> {
    let Some(folder) = state.mailbox.folder(folder_id)? else {
        return Ok(());
    };
    session.rename_folder(&folder.name, new_name).await?;
    let remote = session.list_folders().await?;
    sync::refresh_folders(&state.mailbox, folder.account_id, &remote)?;
    Ok(())
}

/// Delete a folder via IMAP and locally.
pub(super) async fn delete_folder_imap(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    folder_id: FolderId,
) -> Result<()> {
    let Some(folder) = state.mailbox.folder(folder_id)? else {
        return Ok(());
    };
    session.delete_folder(&folder.name).await?;
    let _ = state.mailbox.store().delete_folder(folder_id)?;
    Ok(())
}

/// Subscribe or unsubscribe from a folder via IMAP.
pub(super) async fn subscribe_folder_imap(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    folder_id: FolderId,
    subscribe: bool,
) -> Result<()> {
    let Some(folder) = state.mailbox.folder(folder_id)? else {
        return Ok(());
    };
    if subscribe {
        session.subscribe_folder(&folder.name).await?;
    } else {
        session.unsubscribe_folder(&folder.name).await?;
    }
    // Persist the user's intent (M3a-4). `upsert_folder` preserves subscribed
    // on conflict, so refresh_folders will not clobber this.
    state
        .mailbox
        .store()
        .set_folder_subscribed(folder_id, subscribe)?;
    let remote = session.list_folders().await?;
    sync::refresh_folders(&state.mailbox, folder.account_id, &remote)?;
    Ok(())
}

pub(super) async fn sync_folder_logged(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    folder_id: FolderId,
    mode: SyncMode,
) {
    let folder = match state.mailbox.folder(folder_id) {
        Ok(Some(folder)) => folder,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%folder_id, %error, "could not load the folder");
            return;
        }
    };
    if let Err(error) = sync::sync_folder(session, &state.mailbox, &folder, mode).await {
        tracing::warn!(folder = %folder.name, %error, "folder synchronization failed");
        return;
    }

    // Draft bodies are needed as soon as the user resumes one, and there are
    // usually only a handful, so fetch them eagerly.
    if folder.role == FolderRole::Drafts
        && let Ok(messages) = state.mailbox.store().list_messages(folder.id, 0, 200)
    {
        for message in messages {
            if !message.body_fetched
                && let Err(error) = actions::fetch_body(session, state, message.id, false).await
            {
                tracing::debug!(%error, "could not fetch a draft body");
            }
        }
    }

    // Eager body sync: fetch bodies for headers the store does not have
    // yet instead of waiting for the user to open each message. Bounded
    // per folder sync; the poll re-fills the remainder.
    let eager = state
        .mailbox
        .config_snapshot()
        .is_some_and(|config| config.sync.body_sync == crate::config::BodySyncPolicy::Eager);
    const MAX_EAGER_BODIES: usize = 50;
    if eager && let Ok(messages) = state.mailbox.store().list_messages(folder.id, 0, 200) {
        for message in messages
            .into_iter()
            .filter(|message| !message.body_fetched)
            .take(MAX_EAGER_BODIES)
        {
            if let Err(error) = actions::fetch_body(session, state, message.id, false).await {
                tracing::debug!(%error, "could not fetch a body eagerly");
            }
        }
    }
}

/// Drop cached messages older than the configured number of days in every
/// folder of `account`, and tell the UIs that their lists shrank. Local
/// only: the server is never touched, and the retention watermark stops the
/// next sync from re-importing the pruned messages.
pub(super) fn retention_sweep(state: &Arc<EngineState>, account: &Account) {
    let Some(days) = state
        .mailbox
        .config_snapshot()
        .map(|config| config.sync.retention_days)
    else {
        return;
    };
    if days == 0 {
        return;
    }
    let cutoff = crate::now_unix() - i64::from(days) * 86_400;
    match state
        .mailbox
        .store()
        .prune_messages_older_than(&account.id, cutoff)
    {
        Ok(folders) => {
            if !folders.is_empty() {
                tracing::info!(
                    account = %account.email,
                    folders = folders.len(),
                    retention_days = days,
                    "retention pruned cached messages"
                );
                for folder_id in &folders {
                    state.mailbox.publish(Event::MessagesChanged {
                        folder_id: *folder_id,
                    });
                }
                state.mailbox.publish(Event::FoldersChanged {
                    account_id: account.id,
                });
            }
        }
        Err(error) => {
            tracing::warn!(%error, "retention sweep failed");
        }
    }
}

pub(super) fn inbox_folder(state: &EngineState, account: &Account) -> Option<Folder> {
    state
        .mailbox
        .list_folders(&account.id)
        .ok()?
        .into_iter()
        .find(|folder| folder.role == FolderRole::Inbox && folder_allowed(account, folder))
}

pub(super) fn folder_allowed(account: &Account, folder: &Folder) -> bool {
    account.sync.folder_allowlist.is_empty()
        || account
            .sync
            .folder_allowlist
            .iter()
            .any(|name| name == &folder.name)
}

pub(super) fn initial_mode(folder: &Folder) -> SyncMode {
    if folder.last_synced_at.is_none() {
        SyncMode::Full
    } else {
        SyncMode::Incremental
    }
}

/// Update the sync status for an account and emit the change event.
pub(super) fn set_sync_status(state: &Arc<EngineState>, account_id: AccountId, status: SyncStatus) {
    let mut guard = state
        .sync_status
        .write()
        .unwrap_or_else(|err| err.into_inner());
    let changed = guard.get(&account_id).is_none_or(|old| *old != status);
    if changed {
        guard.insert(account_id, status);
        state
            .mailbox
            .publish(ClientEvent::SyncStatusChanged { account_id, status });
    }
}

/// Update the last successful sync timestamp for an account.
pub(super) fn set_last_sync_at(state: &Arc<EngineState>, account_id: AccountId, timestamp: i64) {
    state
        .last_sync_at
        .write()
        .unwrap_or_else(|err| err.into_inner())
        .insert(account_id, timestamp);
}
