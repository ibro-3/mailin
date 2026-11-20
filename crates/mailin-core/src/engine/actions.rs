//! Message actions: UIDVALIDITY checks, body fetch, flags, moves and snooze.
//!
//! Split out of `engine.rs` (move-only): these functions share the engine's
//! state, command type and helpers, which stay in the parent module.

use super::*;

/// SELECT a folder on the server and verify the reported UIDVALIDITY against
/// the locally cached one.
///
/// When the server recreated the mailbox, every cached UID points at a
/// different message now. The folder cache is dropped and an error is
/// returned; the next sync repopulates it with the new UIDs.
pub(super) async fn select_and_check_uidvalidity(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    folder: &Folder,
) -> Result<()> {
    let mailbox = session.select(&folder.name).await?;
    if let (Some(remote), Some(local)) = (mailbox.uid_validity, folder.uid_validity)
        && remote != local
    {
        tracing::warn!(
            folder = %folder.name,
            remote,
            local,
            "UIDVALIDITY mismatch; invalidating cached UIDs"
        );
        state.mailbox.store().clear_folder_messages(folder.id)?;
        state.mailbox.publish(Event::MessagesChanged {
            folder_id: folder.id,
        });
        return Err(Error::Imap(format!(
            "UIDVALIDITY changed for {} (was {local}, now {remote}); folder cache invalidated — the next sync will refetch, please retry",
            folder.name
        )));
    }
    Ok(())
}

pub(super) async fn fetch_body(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    message_id: MessageId,
    force: bool,
) -> Result<()> {
    let Some(message) = state.mailbox.message(message_id)? else {
        return Ok(());
    };
    if message.body_fetched && !force {
        return Ok(());
    }
    let Some(folder) = state.mailbox.folder(message.folder_id)? else {
        return Ok(());
    };
    select_and_check_uidvalidity(session, state, &folder).await?;
    let Some(raw) = session.fetch_body(message.uid).await? else {
        return Ok(());
    };

    let (header, body) = crate::imap::parse::parse_message(&raw);
    let store = state.mailbox.store();
    if store.set_body(
        message_id,
        body.text.as_deref(),
        body.html.as_deref(),
        body.snippet.as_deref(),
    )? {
        store.replace_attachments(message_id, &body.attachments)?;
        if let Some(pgp) = &body.pgp {
            store.upsert_pgp_mime(message_id, pgp.kind, &pgp.payload, pgp.signature.as_deref())?;
        }
        state.mailbox.publish(Event::BodyReady { message_id });
        state.mailbox.publish(Event::MessagesChanged {
            folder_id: folder.id,
        });
        // Apply rules that depend on body content. Route through the engine's
        // rule path: `Mailin::apply_rules`/`Store::apply_rules` is a no-op, so
        // calling it here silently drops every body-dependent rule. Only the
        // experimental build has rules; in a default build the call would
        // error and tear down the session on every body fetch.
        #[cfg(feature = "experimental")]
        if let Some(account) = state.mailbox.account(&folder.account_id)? {
            rules::apply_rules(session, state, &account, folder.id, &[message_id]).await?;
        }
    }
    // Seed contacts from full message headers
    let account_id = folder.account_id;
    if let Some(addr) = &header.from_addr {
        let name = header.from_name.as_deref().unwrap_or("");
        let _ = store.upsert_contact(&account_id, addr, name, false);
    }
    for addr in crate::sync::parse_address_list(&header.to_addrs) {
        let _ = store.upsert_contact(&account_id, &addr, "", false);
    }
    for addr in crate::sync::parse_address_list(&header.cc_addrs) {
        let _ = store.upsert_contact(&account_id, &addr, "", false);
    }
    Ok(())
}

pub(super) async fn set_flags(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    message_id: MessageId,
    add: &[String],
    remove: &[String],
) -> Result<()> {
    let Some(message) = state.mailbox.message(message_id)? else {
        return Ok(());
    };
    let Some(folder) = state.mailbox.folder(message.folder_id)? else {
        return Ok(());
    };
    select_and_check_uidvalidity(session, state, &folder).await?;
    session.store_flags(message.uid, add, remove).await?;

    let mut flags = message.flags.clone();
    for flag in add {
        if !flags
            .iter()
            .any(|current| current.eq_ignore_ascii_case(flag))
        {
            flags.push(flag.clone());
        }
    }
    flags.retain(|current| {
        !remove
            .iter()
            .any(|removed| current.eq_ignore_ascii_case(removed))
    });
    state
        .mailbox
        .store()
        .set_flags(folder.id, message.uid, &flags)?;
    state.mailbox.publish(Event::MessagesChanged {
        folder_id: folder.id,
    });
    Ok(())
}

/// Apply flag changes to many messages at once. Messages are grouped by
/// source folder so a bulk action costs one `SELECT` and at most two
/// `UID STORE` commands per folder instead of a round-trip per message.
pub(super) async fn bulk_set_flags(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    message_ids: &[MessageId],
    add: &[String],
    remove: &[String],
) -> Result<()> {
    if message_ids.is_empty() || (add.is_empty() && remove.is_empty()) {
        return Ok(());
    }

    let mut groups: HashMap<FolderId, Vec<_>> = HashMap::new();
    for message_id in message_ids {
        let Some(message) = state.mailbox.message(*message_id)? else {
            continue;
        };
        groups.entry(message.folder_id).or_default().push(message);
    }

    for (folder_id, messages) in groups {
        let Some(folder) = state.mailbox.folder(folder_id)? else {
            continue;
        };
        let uids: Vec<u32> = messages.iter().map(|message| message.uid).collect();
        select_and_check_uidvalidity(session, state, &folder).await?;
        session.store_flags_many(&uids, add, remove).await?;

        let updates: Vec<(u32, Vec<String>)> = messages
            .iter()
            .map(|message| {
                let mut flags = message.flags.clone();
                for flag in add {
                    if !flags
                        .iter()
                        .any(|current| current.eq_ignore_ascii_case(flag))
                    {
                        flags.push(flag.clone());
                    }
                }
                flags.retain(|current| {
                    !remove
                        .iter()
                        .any(|removed| current.eq_ignore_ascii_case(removed))
                });
                (message.uid, flags)
            })
            .collect();
        state.mailbox.store().set_flags_many(folder_id, &updates)?;
        state.mailbox.publish(Event::MessagesChanged { folder_id });
    }
    Ok(())
}

pub(super) async fn move_messages(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
    message_ids: &[MessageId],
    target: MoveTarget,
) -> Result<()> {
    let folders = state.mailbox.list_folders(&account.id)?;

    // Group by source folder and destination so a multi-select move uses one
    // UID command per folder instead of one connection round-trip per message.
    let mut groups: MoveGroups = HashMap::new();
    for message_id in message_ids {
        let Some(message) = state.mailbox.message(*message_id)? else {
            continue;
        };
        let Some(source) = folders.iter().find(|folder| folder.id == message.folder_id) else {
            continue;
        };

        let (destination, permanent_in_trash) = match target {
            MoveTarget::Folder(folder_id) => {
                (folders.iter().find(|folder| folder.id == folder_id), false)
            }
            // Deleting a message that already sits in Trash is permanent. This
            // is an intentional `None` destination, not a missing Trash folder.
            MoveTarget::Trash if source.role == FolderRole::Trash => (None, true),
            MoveTarget::Trash => (rules::find_role(&folders, FolderRole::Trash), false),
            MoveTarget::Archive => (rules::find_role(&folders, FolderRole::Archive), false),
            MoveTarget::Junk => (rules::find_role(&folders, FolderRole::Junk), false),
            MoveTarget::Inbox => (rules::find_role(&folders, FolderRole::Inbox), false),
            MoveTarget::Permanent => (None, true),
        };

        if matches!(target, MoveTarget::Folder(_)) && destination.is_none() {
            return Err(Error::FolderNotFound(match target {
                MoveTarget::Folder(folder_id) => folder_id.0,
                _ => 0,
            }));
        }
        if matches!(
            target,
            MoveTarget::Trash | MoveTarget::Archive | MoveTarget::Junk | MoveTarget::Inbox
        ) && destination.is_none()
            && !permanent_in_trash
        {
            return Err(Error::Config(format!(
                "the account has no {} folder",
                match target {
                    MoveTarget::Trash => "Trash",
                    MoveTarget::Archive => "Archive",
                    MoveTarget::Junk => "Junk",
                    _ => "Inbox",
                }
            )));
        }

        let destination = destination.map(|folder| folder.id);
        if destination == Some(source.id) {
            continue;
        }
        groups
            .entry((source.id, destination))
            .or_default()
            .push((*message_id, message.uid));
    }

    let mut destinations = Vec::new();
    for ((source_id, destination), items) in groups {
        let Some(source) = folders.iter().find(|folder| folder.id == source_id) else {
            continue;
        };
        let uids: Vec<u32> = items.iter().map(|(_, uid)| *uid).collect();
        select_and_check_uidvalidity(session, state, source).await?;

        if let Some(destination) = destination {
            let Some(target_folder) = folders.iter().find(|folder| folder.id == destination) else {
                return Err(Error::FolderNotFound(destination.0));
            };
            session.move_messages(&uids, &target_folder.name).await?;
            destinations.push(destination);
        } else {
            session.delete_messages(&uids).await?;
        }

        for (message_id, _) in &items {
            let _ = state.mailbox.store().delete_message_by_id(*message_id)?;
        }
        state.mailbox.publish(Event::MessagesChanged {
            folder_id: source_id,
        });
    }

    // Pull the moved messages into the destination cache immediately rather
    // than waiting for the next background poll.
    destinations.sort();
    destinations.dedup();
    for folder_id in destinations {
        folders::sync_folder_logged(session, state, folder_id, SyncMode::Full).await;
    }
    Ok(())
}

pub(super) async fn snooze_messages(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
    message_ids: &[MessageId],
    due_at: i64,
) -> Result<()> {
    let folders = state.mailbox.list_folders(&account.id)?;
    let Some(snoozed) = rules::find_role(&folders, FolderRole::Snoozed) else {
        return Err(Error::Config(
            "the account has no Snoozed folder; create one on the server first".into(),
        ));
    };

    // Group by source folder
    let mut groups: SnoozeGroups = HashMap::new();
    for message_id in message_ids {
        let Some(message) = state.mailbox.message(*message_id)? else {
            continue;
        };
        groups.entry(message.folder_id).or_default().push((
            *message_id,
            message.uid,
            message.folder_id,
            message.message_id.clone(),
        ));
    }

    for (source_id, items) in groups {
        let Some(source) = folders.iter().find(|f| f.id == source_id) else {
            continue;
        };
        let uids: Vec<u32> = items.iter().map(|(_, uid, _, _)| *uid).collect();
        session.select(&source.name).await?;
        session.move_messages(&uids, &snoozed.name).await?;

        for (message_id, _, return_to_folder_id, rfc_message_id) in items {
            // Remove from source cache
            let _ = state.mailbox.store().delete_message_by_id(message_id)?;
            // Schedule unsnooze
            let payload = crate::model::SnoozePayload {
                message_id: message_id.0,
                return_to_folder_id: return_to_folder_id.0,
                snoozed_folder_id: snoozed.id.0,
                rfc_message_id,
            };
            let payload_json = serde_json::to_string(&payload)?;
            state.mailbox.store().schedule_action(
                &account.id,
                due_at,
                "snooze_message",
                &payload_json,
            )?;
            // Wake the scheduler so the action does not wait for its poll.
            state.scheduled.notify_one();
            state.mailbox.publish(Event::MessagesChanged {
                folder_id: source_id,
            });
        }
    }

    // Sync the Snoozed folder to pull in the moved messages
    folders::sync_folder_logged(session, state, snoozed.id, SyncMode::Full).await;
    Ok(())
}

pub(super) async fn unsnooze_messages(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
    message_ids: &[MessageId],
) -> Result<()> {
    let folders = state.mailbox.list_folders(&account.id)?;
    let Some(snoozed) = rules::find_role(&folders, FolderRole::Snoozed) else {
        return Ok(()); // No snoozed folder, nothing to do
    };

    let store = state.mailbox.store();

    for message_id in message_ids {
        let Some(message) = state.mailbox.message(*message_id)? else {
            continue;
        };
        if message.folder_id != snoozed.id {
            continue;
        };

        // Find the scheduled action to get return_to_folder_id. Match by the
        // RFC 5322 `Message-ID` first: it survives the move into the Snoozed
        // folder and the re-sync that re-inserts the row under a new local
        // row id/UID. The recorded `message_id` (a local row id) only matches
        // when the folder was never re-synced, so use it as a fallback.
        let action = match message.message_id.as_deref() {
            Some(rfc_id) => store.find_scheduled_action_by_payload(
                "snooze_message",
                "rfc_message_id",
                rfc_id,
            )?,
            None => None,
        };
        let action = match action {
            Some(action) => Some(action),
            None => store.find_scheduled_action_by_payload(
                "snooze_message",
                "message_id",
                &message_id.0.to_string(),
            )?,
        };

        let return_folder_id = action
            .as_ref()
            .and_then(|a| {
                serde_json::from_str::<crate::model::SnoozePayload>(&a.payload_json)
                    .ok()
                    .map(|p| FolderId(p.return_to_folder_id))
            })
            .or_else(|| rules::find_role(&folders, FolderRole::Inbox).map(|f| f.id));

        if let Some(return_folder_id) = return_folder_id
            && let Some(return_folder) = folders.iter().find(|f| f.id == return_folder_id)
        {
            let uids = vec![message.uid];
            session.select(&snoozed.name).await?;
            session.move_messages(&uids, &return_folder.name).await?;
            let _ = store.delete_message_by_id(*message_id)?;
            if let Some(a) = action {
                store.set_action_state(a.id, "done", None)?;
            }
            state.mailbox.publish(Event::MessagesChanged {
                folder_id: snoozed.id,
            });
            state.mailbox.publish(Event::MessagesChanged {
                folder_id: return_folder_id,
            });
        }
    }

    Ok(())
}
