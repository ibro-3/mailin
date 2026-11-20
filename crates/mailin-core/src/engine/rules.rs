//! Rule application (experimental) and the shared rule-action helpers.
//!
//! Split out of `engine.rs` (move-only): these functions share the engine's
//! state, command type and helpers, which stay in the parent module.

use super::*;

/// Apply the account's rules to a set of messages (`experimental` only).
#[cfg(feature = "experimental")]
pub(super) async fn apply_rules(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
    _folder_id: FolderId,
    message_ids: &[MessageId],
) -> Result<()> {
    use crate::rules::{RegexCache, eval_rule, parse_actions};

    let store = state.mailbox.store();
    let rules = store.list_rules(&account.id)?;
    if rules.is_empty() {
        return Ok(());
    }

    let mut regex_cache = RegexCache::default();

    for message_id in message_ids {
        let Some(message) = state.mailbox.message(*message_id)? else {
            continue;
        };

        // Get body if available for body conditions
        let body_text = if message.body_fetched {
            store.body(message.id)?.and_then(|(text, _html)| text)
        } else {
            None
        };

        for rule in &rules {
            if eval_rule(rule, &message, body_text.as_deref(), &mut regex_cache) {
                let actions = parse_actions(rule);
                for action in actions {
                    execute_rule_action(session, state, account, &action, message_id).await?;
                }
                if rule.stop {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Rules are compiled out of this build. The command reports an explicit
/// error instead of silently succeeding, so a caller can never believe the
/// rules ran. See the `experimental` feature.
#[cfg(not(feature = "experimental"))]
pub(super) async fn apply_rules(
    _session: &mut ImapSession,
    _state: &Arc<EngineState>,
    _account: &Account,
    _folder_id: FolderId,
    _message_ids: &[MessageId],
) -> Result<()> {
    Err(Error::Config(
        "rules are not available in this build (experimental feature disabled)".into(),
    ))
}

// Only called by the experimental rules path, but it uses no `rules`-module
// types, so keep it compiled to avoid a dead-code warning on IMAP helpers.
#[cfg_attr(not(feature = "experimental"), allow(dead_code))]
pub(super) async fn execute_rule_action(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
    action: &crate::model::RuleAction,
    message_id: &MessageId,
) -> Result<()> {
    use crate::model::FolderRole;

    let folders = state.mailbox.list_folders(&account.id)?;
    let Some(message) = state.mailbox.message(*message_id)? else {
        return Ok(());
    };
    let Some(source) = folders.iter().find(|f| f.id == message.folder_id) else {
        return Ok(());
    };

    // Resolve a rule value that names a folder by ID or by role.
    let resolve_target = |value: &str| -> Option<&crate::model::Folder> {
        if let Ok(folder_id) = value.parse::<i64>() {
            folders.iter().find(|f| f.id.0 == folder_id)
        } else {
            find_role(&folders, value.parse().unwrap_or(FolderRole::Other))
        }
    };

    match action.kind.as_str() {
        "move" => {
            if let Some(target) = resolve_target(&action.value) {
                rule_move(session, state, &message, source, target).await?;
            }
        }
        "copy" => {
            if let Some(target) = resolve_target(&action.value) {
                rule_copy(session, state, &message, source, target).await?;
            }
        }
        "flag" => {
            rule_flag(
                session,
                state,
                &message,
                source,
                std::slice::from_ref(&action.value),
                &[],
            )
            .await?;
        }
        "unflag" => {
            rule_flag(
                session,
                state,
                &message,
                source,
                &[],
                std::slice::from_ref(&action.value),
            )
            .await?;
        }
        "mark_read" => {
            rule_flag(
                session,
                state,
                &message,
                source,
                &["\\Seen".to_string()],
                &[],
            )
            .await?;
        }
        "mark_unread" => {
            rule_flag(
                session,
                state,
                &message,
                source,
                &[],
                &["\\Seen".to_string()],
            )
            .await?;
        }
        "trash" => {
            let Some(trash) = find_role(&folders, FolderRole::Trash) else {
                return Err(Error::Config("no Trash folder".into()));
            };
            if source.id != trash.id {
                rule_move(session, state, &message, source, trash).await?;
            }
        }
        "archive" => {
            let Some(archive) = find_role(&folders, FolderRole::Archive) else {
                return Err(Error::Config("no Archive folder".into()));
            };
            rule_move(session, state, &message, source, archive).await?;
        }
        "junk" => {
            let Some(junk) = find_role(&folders, FolderRole::Junk) else {
                return Err(Error::Config("no Junk folder".into()));
            };
            rule_move(session, state, &message, source, junk).await?;
        }
        "snooze" => {
            // Value is due_at timestamp
            if let Ok(due_at) = action.value.parse::<i64>() {
                let Some(snoozed) = find_role(&folders, FolderRole::Snoozed) else {
                    return Err(Error::Config("no Snoozed folder".into()));
                };
                state.mailbox.store().schedule_action(
                    &account.id,
                    due_at,
                    "snooze_message",
                    &serde_json::to_string(&crate::model::SnoozePayload {
                        message_id: message_id.0,
                        return_to_folder_id: message.folder_id.0,
                        snoozed_folder_id: snoozed.id.0,
                        rfc_message_id: message.message_id.clone(),
                    })?,
                )?;
                // Wake the scheduler so the action does not wait for its poll.
                state.scheduled.notify_one();
                rule_move(session, state, &message, source, snoozed).await?;
            }
        }
        "stop" => {
            // Stop processing further rules
            return Ok(());
        }
        _ => {}
    }
    Ok(())
}

/// Move one message to another folder and patch the local cache: select the
/// source, issue the IMAP move, drop the local row, announce both folders.
/// Shared by every rule action that relocates a message (move/trash/archive/
/// junk/snooze) so the optimistic-update sequence cannot drift between them.
#[cfg_attr(not(feature = "experimental"), allow(dead_code))]
pub(super) async fn rule_move(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    message: &crate::model::MessageHeader,
    source: &crate::model::Folder,
    target: &crate::model::Folder,
) -> Result<()> {
    session.select(&source.name).await?;
    session.move_messages(&[message.uid], &target.name).await?;
    let _ = state.mailbox.store().delete_message_by_id(message.id)?;
    state.mailbox.publish(Event::MessagesChanged {
        folder_id: source.id,
    });
    state.mailbox.publish(Event::MessagesChanged {
        folder_id: target.id,
    });
    Ok(())
}

/// Copy one message to another folder without removing it from the source.
#[cfg_attr(not(feature = "experimental"), allow(dead_code))]
pub(super) async fn rule_copy(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    message: &crate::model::MessageHeader,
    source: &crate::model::Folder,
    target: &crate::model::Folder,
) -> Result<()> {
    session.select(&source.name).await?;
    session.copy_messages(&[message.uid], &target.name).await?;
    state.mailbox.publish(Event::MessagesChanged {
        folder_id: target.id,
    });
    Ok(())
}

/// Add/remove flags on one message and patch the local cache to match.
/// Shared by flag/unflag/mark_read/mark_unread.
#[cfg_attr(not(feature = "experimental"), allow(dead_code))]
pub(super) async fn rule_flag(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    message: &crate::model::MessageHeader,
    source: &crate::model::Folder,
    add: &[String],
    remove: &[String],
) -> Result<()> {
    session.select(&source.name).await?;
    session.store_flags(message.uid, add, remove).await?;
    let mut flags = message.flags.clone();
    for flag in add {
        if !flags.iter().any(|f| f.eq_ignore_ascii_case(flag)) {
            flags.push(flag.clone());
        }
    }
    flags.retain(|f| !remove.iter().any(|r| f.eq_ignore_ascii_case(r)));
    state
        .mailbox
        .store()
        .set_flags(source.id, message.uid, &flags)?;
    state.mailbox.publish(Event::MessagesChanged {
        folder_id: source.id,
    });
    Ok(())
}

pub(super) async fn empty_trash(
    session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
) -> Result<()> {
    let folders = state.mailbox.list_folders(&account.id)?;
    let Some(trash) = find_role(&folders, FolderRole::Trash) else {
        return Err(Error::Config("the account has no Trash folder".into()));
    };
    session.select(&trash.name).await?;
    let mut uids: Vec<u32> = session.search("ALL").await?.into_iter().collect();
    uids.sort_unstable();
    if !uids.is_empty() {
        session.delete_messages(&uids).await?;
    }
    state.mailbox.store().clear_folder_messages(trash.id)?;
    state.mailbox.publish(Event::MessagesChanged {
        folder_id: trash.id,
    });
    Ok(())
}

pub(super) fn find_role(folders: &[Folder], role: FolderRole) -> Option<&Folder> {
    folders.iter().find(|folder| folder.role == role)
}
