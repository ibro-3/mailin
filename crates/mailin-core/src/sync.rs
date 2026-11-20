//! Bringing a folder's cached headers in line with the server.
//!
//! Full syncs run `UID SEARCH ALL`, add missing headers, drop messages that
//! disappeared and refresh every flag. Incremental syncs only ask for UIDs
//! newer than the highest cached one, which is what an IDLE wake-up or a poll
//! does.

use crate::account::AccountId;
use crate::client::{Event, Mailin};
use crate::error::Result;
use crate::imap::{ImapSession, RemoteFolder, RemoteHeader};
use crate::model::{Folder, FolderRole, FolderSyncState, NewMessage};
use crate::store::FolderUpsert;

/// Header fetches are batched to keep single IMAP responses modest.
const HEADER_CHUNK: usize = 50;
/// Above this size a full flag refresh would produce a huge response; the
/// flags of new messages are still stored with their headers.
const FLAG_REFRESH_LIMIT: usize = 50_000;

/// Parse a comma-separated address list into individual email addresses.
/// Handles "Name <email>" format, quoted names with commas, and bare emails.
pub(crate) fn parse_address_list(input: &str) -> Vec<String> {
    let addrs = match mailparse::addrparse(input) {
        Ok(list) => list,
        Err(_) => return Vec::new(),
    };
    let mut result = Vec::new();
    for addr in &*addrs {
        // Deref to Vec<MailAddr>
        match addr {
            mailparse::MailAddr::Single(info) => {
                result.push(info.addr.to_lowercase());
            }
            mailparse::MailAddr::Group(group) => {
                for info in &group.addrs {
                    result.push(info.addr.to_lowercase());
                }
            }
        }
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncMode {
    /// Add new messages, detect deletions and refresh flags.
    Full,
    /// Only add messages with UIDs newer than the highest cached UID.
    Incremental,
}

/// Create or update local rows for the folders reported by `LIST`. Returns the
/// refreshed folder list ordered for the UI.
pub(crate) fn refresh_folders(
    mailbox: &Mailin,
    account_id: AccountId,
    remote: &[RemoteFolder],
) -> Result<Vec<Folder>> {
    let store = mailbox.store();
    let mut keep = Vec::with_capacity(remote.len());
    for folder in remote.iter().filter(|folder| folder.is_selectable()) {
        let mut upsert = FolderUpsert::new(account_id, folder.name.clone());
        upsert.delimiter = folder.delimiter.clone();
        upsert.role = folder.role;
        store.upsert_folder(&upsert)?;
        keep.push(folder.name.clone());
    }

    let removed = store.prune_folders(&account_id, &keep)?;
    for folder_id in removed {
        mailbox.publish(Event::MessagesChanged { folder_id });
    }
    mailbox.publish(Event::FoldersChanged { account_id });
    store.list_folders(&account_id)
}

pub(crate) async fn sync_folder(
    session: &mut ImapSession,
    mailbox: &Mailin,
    folder: &Folder,
    mode: SyncMode,
) -> Result<()> {
    let selected = session.select(&folder.name).await?;
    let uid_validity = selected.uid_validity;
    let mut notify = folder.last_synced_at.is_some();
    let mut mode = mode;
    let mut state = folder.sync_state();

    // Only reset when the server actually sent a UIDVALIDITY: a missing value
    // must not be mistaken for a changed one and wipe the cache on every sync.
    if let (Some(old), Some(new)) = (state.uid_validity, uid_validity)
        && old != new
    {
        tracing::info!(
            folder = %folder.name,
            old = ?state.uid_validity,
            new = ?uid_validity,
            "UIDVALIDITY changed; dropping cached messages"
        );
        mailbox.store().clear_folder_messages(folder.id)?;
        mailbox.store().reset_prune_watermark(folder.id)?;
        state = FolderSyncState::default();
        mode = SyncMode::Full;
        // Re-downloading a mailbox is not a delivery: suppress notifications
        // for the whole rebuilt page.
        notify = false;
    }
    if state.uid_validity.is_none() && folder.last_synced_at.is_none() {
        mode = SyncMode::Full;
    }

    let local = mailbox.store().message_uids(folder.id)?;

    // CONDSTORE flag-delta sync:
    // If the server supports CONDSTORE and we have a previous modseq, fetch
    // only the messages whose flags have changed since the last sync.
    // This avoids the expensive full flag refresh on large folders.
    if mode == SyncMode::Incremental
        && session.supports_condstore()
        && let Some(last_modseq) = state.highest_modseq
    {
        // Search for messages with a MODSEQ greater than our last sync.
        // RFC 7162 §3.1.5 defines `MODSEQ` as the SEARCH key (`CHANGEDSINCE`
        // is a FETCH modifier, not a search criterion), so CONDSTORE servers
        // reject `UID SEARCH CHANGEDSINCE` with BAD.
        match session.search(&format!("MODSEQ {last_modseq}")).await {
            Ok(changed_uids) if !changed_uids.is_empty() => {
                tracing::debug!(
                    folder = %folder.name,
                    count = changed_uids.len(),
                    since_modseq = last_modseq,
                    "CONDSTORE MODSEQ found flag changes"
                );
                // Fetch flags only for changed messages. The CHANGEDSINCE
                // modifier closes the race where a flag change lands between
                // the SEARCH and the FETCH (see fetch_flags_changed_since).
                let changed_vec: Vec<u32> = changed_uids.into_iter().collect();
                let flag_updates = session
                    .fetch_flags_changed_since(&changed_vec, last_modseq)
                    .await?;
                mailbox.store().set_flags_many(folder.id, &flag_updates)?;
            }
            Ok(_) => {
                tracing::debug!(
                    folder = %folder.name,
                    since_modseq = last_modseq,
                    "no flag changes since last sync"
                );
            }
            Err(e) => {
                tracing::warn!(
                    folder = %folder.name,
                    error = %e,
                    "MODSEQ search failed, falling back to full flag refresh"
                );
            }
        }
    }

    let remote = match mode {
        SyncMode::Full => session.search("ALL").await?,
        SyncMode::Incremental => {
            let from = local.iter().copied().max().unwrap_or(0).saturating_add(1);
            // `UID n:*` may return the highest UID even when it is below `n`,
            // so filter the answer instead of trusting the range.
            session
                .search(&format!("UID {from}:*"))
                .await?
                .into_iter()
                .filter(|uid| *uid >= from)
                .collect()
        }
    };

    // UIDs the retention pass discarded on purpose are never re-imported,
    // even in a full re-scan. The exclusion is an exact set, not a watermark:
    // a MAX(uid) watermark would hide newer low-UID messages whenever an
    // old-dated message was APPENDed with a high UID.
    let pruned = mailbox
        .store()
        .pruned_uids(folder.id)
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read the pruned UIDs; keeping everything");
            std::collections::HashSet::new()
        });
    let new_uids = filter_new_uids(&remote, &local, &pruned);
    let new_count = new_uids.len();
    let mut created = 0usize;
    let mut created_ids: Vec<crate::model::MessageId> = Vec::new();
    for chunk in new_uids.chunks(HEADER_CHUNK) {
        let headers = session.fetch_headers(chunk).await?;
        let messages: Vec<NewMessage> = headers
            .iter()
            .map(|header| message_from_header(folder.id, header))
            .collect();
        // Bulk upsert + contact seeding is a whole transaction proportional
        // to the page size: run it on the blocking pool so it never stalls a
        // network runtime worker (there are only two).
        let store = mailbox.store_handle();
        let account_id = folder.account_id;
        let results = tokio::task::spawn_blocking(move || {
            let results = store.upsert_messages(&messages)?;
            // Seed contacts from new messages
            for message in &messages {
                // From address
                if let Some(addr) = &message.from_addr {
                    let name = message.from_name.as_deref().unwrap_or("");
                    let _ = store.upsert_contact(&account_id, addr, name, false);
                }
                // To addresses
                for addr in parse_address_list(&message.to_addrs) {
                    let _ = store.upsert_contact(&account_id, &addr, "", false);
                }
                // Cc addresses
                for addr in parse_address_list(&message.cc_addrs) {
                    let _ = store.upsert_contact(&account_id, &addr, "", false);
                }
            }
            Ok::<_, crate::error::Error>(results)
        })
        .await
        .map_err(|e| crate::error::Error::Config(format!("store task failed: {e}")))??;
        for result in results {
            if result.created {
                created += 1;
                created_ids.push(result.id);
            }
        }
    }

    let mut deleted = 0usize;
    if mode == SyncMode::Full {
        let gone: Vec<u32> = local.difference(&remote).copied().collect();
        if !gone.is_empty() {
            let store = mailbox.store_handle();
            let folder_id = folder.id;
            deleted = tokio::task::spawn_blocking(move || {
                let mut deleted = 0usize;
                for uid in gone {
                    if store.delete_message(folder_id, uid)?.is_some() {
                        deleted += 1;
                    }
                }
                Ok::<_, crate::error::Error>(deleted)
            })
            .await
            .map_err(|e| crate::error::Error::Config(format!("store task failed: {e}")))??;
        }
        if remote.len() <= FLAG_REFRESH_LIMIT {
            let flags = session.fetch_all_flags().await?;
            let store = mailbox.store_handle();
            let folder_id = folder.id;
            tokio::task::spawn_blocking(move || store.set_flags_many(folder_id, &flags))
                .await
                .map_err(|e| crate::error::Error::Config(format!("store task failed: {e}")))??;
        } else {
            // Skipping the flag refresh silently would leave read state stale
            // forever on huge folders without CONDSTORE; say so in the log.
            tracing::warn!(
                folder = %folder.name,
                messages = remote.len(),
                limit = FLAG_REFRESH_LIMIT,
                "folder too large for a full flag refresh; read state may lag until CONDSTORE deltas apply"
            );
        }
    }

    let new_state = FolderSyncState {
        uid_validity: uid_validity.or(state.uid_validity),
        uid_next: selected.uid_next,
        highest_modseq: selected.highest_modseq.or(state.highest_modseq),
        last_synced_at: Some(crate::now_unix()),
    };
    mailbox
        .store()
        .set_folder_sync_state(folder.id, &new_state)?;

    tracing::debug!(
        folder = %folder.name,
        mode = ?mode,
        fetched = new_count,
        created,
        deleted,
        "folder synchronized"
    );

    // Only announce mail that arrived after a first successful sync; the
    // initial population of a mailbox must not produce a burst of
    // notifications.
    if created > 0 && notify && folder.role == FolderRole::Inbox {
        mailbox.publish(Event::NewMessages {
            account_id: folder.account_id,
            folder_id: folder.id,
            count: u32::try_from(created).unwrap_or(u32::MAX),
            message_ids: created_ids,
        });
    }

    mailbox.publish(Event::MessagesChanged {
        folder_id: folder.id,
    });
    if created + deleted > 0 {
        mailbox.publish(Event::FoldersChanged {
            account_id: folder.account_id,
        });
    }
    Ok(())
}

pub(crate) fn message_from_header(
    folder_id: crate::model::FolderId,
    header: &RemoteHeader,
) -> NewMessage {
    let parsed = &header.parsed;
    NewMessage {
        folder_id,
        uid: header.uid,
        message_id: parsed.message_id.clone(),
        thread_key: parsed.thread_key.clone(),
        thread_root_key: parsed
            .thread_key
            .clone()
            .or_else(|| parsed.message_id.clone()),
        references: parsed.references.clone(),
        subject: parsed.subject.clone(),
        from_name: parsed.from_name.clone(),
        from_addr: parsed.from_addr.clone(),
        to_addrs: parsed.to_addrs.clone(),
        cc_addrs: parsed.cc_addrs.clone(),
        sent_at: parsed.sent_at,
        received_at: header
            .internal_date
            .or(parsed.sent_at)
            .unwrap_or_else(crate::now_unix),
        snippet: None,
        size: header.size,
        flags: header.flags.clone(),
        has_attachments: false,
    }
}

/// UIDs to import: remote UIDs that are not in `local` and above the
/// retention watermark (UIDs at or below it were discarded on purpose).
/// Returned in ascending order.
pub(crate) fn filter_new_uids(
    remote: &std::collections::HashSet<u32>,
    local: &std::collections::HashSet<u32>,
    pruned: &std::collections::HashSet<u32>,
) -> Vec<u32> {
    let mut new_uids: Vec<u32> = remote
        .iter()
        .filter(|uid| !local.contains(*uid) && !pruned.contains(*uid))
        .copied()
        .collect();
    new_uids.sort_unstable();
    new_uids
}

/// UIDs that exist remotely but not locally, in ascending order.
#[cfg(test)]
pub(crate) fn difference(
    local: &std::collections::HashSet<u32>,
    remote: &std::collections::HashSet<u32>,
) -> Vec<u32> {
    let mut uids: Vec<u32> = remote.difference(local).copied().collect();
    uids.sort_unstable();
    uids
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::imap::parse::ParsedHeader;

    fn header(uid: u32) -> RemoteHeader {
        RemoteHeader {
            uid,
            flags: vec!["\\Seen".into()],
            internal_date: Some(1_700_000_000),
            size: Some(2048),
            header: None,
            parsed: ParsedHeader {
                subject: "Subject".into(),
                from_name: Some("Ada".into()),
                from_addr: Some("ada@example.com".into()),
                to_addrs: "grace@example.com".into(),
                sent_at: Some(1_600_000_000),
                message_id: Some("id@example.com".into()),
                thread_key: Some("root@example.com".into()),
                ..ParsedHeader::default()
            },
        }
    }

    #[test]
    fn new_uids_are_sorted() {
        let local = HashSet::from([1, 3]);
        let remote = HashSet::from([4, 2, 3]);
        assert_eq!(difference(&local, &remote), vec![2, 4]);
    }

    #[test]
    fn filter_new_uids_honours_the_retention_exclusions() {
        let local = HashSet::from([1, 3]);
        let remote = HashSet::from([1, 2, 3, 4, 5]);
        let none = HashSet::new();
        assert_eq!(filter_new_uids(&remote, &local, &none), vec![2, 4, 5]);
        // Retention discarded UIDs 2 and 4: only 5 is importable.
        let pruned = HashSet::from([2, 4]);
        assert_eq!(filter_new_uids(&remote, &local, &pruned), vec![5]);
        // Everything new was discarded.
        let pruned = HashSet::from([2, 4, 5]);
        assert_eq!(filter_new_uids(&remote, &local, &pruned), Vec::<u32>::new());
    }

    #[test]
    fn a_high_uid_pruned_message_does_not_hide_newer_low_uids() {
        // Regression: an old-dated message APPENDed with a high UID (a Sent
        // copy, an imported archive) must not exclude newer messages with
        // lower UIDs from re-import. A MAX(uid) watermark did exactly that.
        let local = HashSet::from([10]);
        let remote = HashSet::from([10, 11, 12, 500]);
        // Only UID 500 was pruned (old date, high UID). 11 and 12 are newer
        // messages with lower UIDs and must still be importable.
        let pruned = HashSet::from([500]);
        assert_eq!(filter_new_uids(&remote, &local, &pruned), vec![11, 12]);
    }

    #[test]
    fn server_header_becomes_a_new_message() {
        let folder = crate::model::FolderId(7);
        let message = message_from_header(folder, &header(42));
        assert_eq!(message.folder_id, folder);
        assert_eq!(message.uid, 42);
        assert_eq!(message.subject, "Subject");
        assert_eq!(message.from_name.as_deref(), Some("Ada"));
        assert_eq!(message.from_addr.as_deref(), Some("ada@example.com"));
        assert_eq!(message.to_addrs, "grace@example.com");
        assert_eq!(message.message_id.as_deref(), Some("id@example.com"));
        assert_eq!(message.thread_key.as_deref(), Some("root@example.com"));
        assert_eq!(message.sent_at, Some(1_600_000_000));
        // INTERNALDATE wins over the Date header for ordering.
        assert_eq!(message.received_at, 1_700_000_000);
        assert_eq!(message.size, Some(2048));
        assert_eq!(message.flags, vec!["\\Seen".to_owned()]);
    }

    #[test]
    fn missing_internal_date_falls_back_to_the_date_header() {
        let mut header = header(7);
        header.internal_date = None;
        let message = message_from_header(crate::model::FolderId(1), &header);
        assert_eq!(message.received_at, 1_600_000_000);
    }
}
