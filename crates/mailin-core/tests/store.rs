//! Store, search and outbox behaviour against a real SQLite database.

use mailin_core::{
    Account, AttachmentData, AttachmentMeta, FolderRole, FolderSyncState, FolderUpsert, NewMessage,
    OutboxState, Paths, Security, ServerSettings, Store,
};

fn account() -> Account {
    Account::new(
        "Ada Lovelace",
        "ada@example.com",
        ServerSettings::imap("imap.example.com", "ada@example.com"),
        ServerSettings::smtp_starttls("smtp.example.com", "ada@example.com"),
    )
}

fn store_with_account() -> (Store, Account) {
    let store = Store::open_in_memory().expect("store");
    let account = account();
    store.upsert_account(&account).expect("account");
    (store, account)
}

fn folder(store: &Store, account: &Account, name: &str, role: FolderRole) -> mailin_core::FolderId {
    let mut upsert = FolderUpsert::new(account.id, name);
    upsert.role = role;
    upsert.delimiter = "/".to_owned();
    store.upsert_folder(&upsert).expect("folder")
}

fn message(folder: mailin_core::FolderId, uid: u32, subject: &str) -> NewMessage {
    let mut message = NewMessage::new(folder, uid);
    message.subject = subject.to_owned();
    message.from_name = Some("Grace Hopper".to_owned());
    message.from_addr = Some("grace@example.com".to_owned());
    message.to_addrs = "ada@example.com".to_owned();
    message.received_at = 1_700_000_000 + i64::from(uid);
    message
}

#[test]
fn schema_is_created_and_migrations_are_idempotent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mailin.db");

    let store = Store::open(&path).expect("open");
    assert_eq!(
        store.schema_version().expect("version"),
        mailin_core::store::SCHEMA_VERSION
    );
    let account = account();
    store.upsert_account(&account).expect("account");
    drop(store);

    let reopened = Store::open(&path).expect("reopen");
    assert_eq!(
        reopened.schema_version().expect("version"),
        mailin_core::store::SCHEMA_VERSION
    );
    assert_eq!(reopened.list_accounts().expect("accounts"), vec![account]);
}

#[cfg(unix)]
#[test]
fn database_file_is_private() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mailin.db");
    let store = Store::open(&path).expect("open");
    drop(store);

    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn accounts_round_trip_including_security_and_sync_settings() {
    let (store, mut account) = store_with_account();
    account.imap.security = Security::StartTls;
    account.sync.folder_allowlist = vec!["INBOX".into(), "Archive".into()];
    store.upsert_account(&account).expect("update");

    let loaded = store.account(&account.id).expect("get").expect("present");
    assert_eq!(loaded, account);
}

#[test]
fn accounts_are_validated_before_insert() {
    let store = Store::open_in_memory().expect("store");
    let mut account = account();
    account.smtp.host.clear();
    assert!(store.upsert_account(&account).is_err());
    assert!(store.list_accounts().expect("list").is_empty());
}

#[test]
fn folders_are_listed_by_role_and_carry_counts() {
    let (store, account) = store_with_account();
    folder(&store, &account, "Archive/2024", FolderRole::Archive);
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let sent = folder(&store, &account, "Sent", FolderRole::Sent);

    let mut read = message(inbox, 1, "Read");
    read.flags = vec!["\\Seen".into()];
    store.upsert_message(&read).expect("read");
    store
        .upsert_message(&message(inbox, 2, "Unread"))
        .expect("unread");
    store
        .upsert_message(&message(sent, 1, "Re: Unread"))
        .expect("sent");

    let folders = store.list_folders(&account.id).expect("folders");
    let names: Vec<_> = folders.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["INBOX", "Sent", "Archive/2024"]);
    assert_eq!(folders[0].message_count, 2);
    assert_eq!(folders[0].unread_count, 1);
    assert_eq!(folders[0].role, FolderRole::Inbox);
    assert_eq!(folders[1].message_count, 1);
}

#[test]
fn folder_upsert_keeps_state_and_can_update_role() {
    let (store, account) = store_with_account();
    let mut upsert = FolderUpsert::new(account.id, "Inbox");
    upsert.role = FolderRole::Other;
    let id = store.upsert_folder(&upsert).expect("insert");

    let state = FolderSyncState {
        uid_validity: Some(42),
        uid_next: Some(100),
        highest_modseq: Some(7),
        last_synced_at: Some(1_700_000_000),
    };
    let mut update = FolderUpsert::new(account.id, "Inbox");
    update.role = FolderRole::Inbox;
    update.state = state;
    assert_eq!(store.upsert_folder(&update).expect("update"), id);

    let folder = store.folder(id).expect("get").expect("present");
    assert_eq!(folder.role, FolderRole::Inbox);
    assert_eq!(folder.sync_state(), state);
}

#[test]
fn messages_are_deduplicated_by_folder_and_uid() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);

    let first = store
        .upsert_message(&message(inbox, 7, "Hello"))
        .expect("insert");
    assert!(first.created);
    let second = store
        .upsert_message(&message(inbox, 7, "Hello again"))
        .expect("update");
    assert!(!second.created);
    assert_eq!(second.id, first.id);

    let messages = store.list_messages(inbox, 0, 10).expect("list");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].subject, "Hello again");
}

#[test]
fn same_uid_in_different_folders_is_allowed() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let sent = folder(&store, &account, "Sent", FolderRole::Sent);

    store
        .upsert_message(&message(inbox, 1, "in inbox"))
        .expect("a");
    store
        .upsert_message(&message(sent, 1, "in sent"))
        .expect("b");
    assert_eq!(store.count_messages(inbox).expect("count"), 1);
    assert_eq!(store.count_messages(sent).expect("count"), 1);
}

#[test]
fn messages_are_paginated_newest_first() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let batch: Vec<_> = (1..=10).map(|uid| message(inbox, uid, "msg")).collect();
    store.upsert_messages(&batch).expect("bulk");

    let first = store.list_messages(inbox, 0, 3).expect("page 1");
    assert_eq!(first.iter().map(|m| m.uid).collect::<Vec<_>>(), [10, 9, 8]);
    let second = store.list_messages(inbox, 3, 3).expect("page 2");
    assert_eq!(second.iter().map(|m| m.uid).collect::<Vec<_>>(), [7, 6, 5]);
    assert!(
        store
            .list_messages(inbox, 20, 3)
            .expect("past end")
            .is_empty()
    );
}

#[test]
fn body_survives_header_refresh_and_is_searchable() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let inserted = store
        .upsert_message(&message(inbox, 1, "Quarterly report"))
        .expect("insert");

    assert!(
        store
            .set_body(
                inserted.id,
                Some("The numbers look good"),
                None,
                Some("The numbers…")
            )
            .expect("body")
    );
    let refreshed = store
        .upsert_message(&message(inbox, 1, "Quarterly report"))
        .expect("refresh");
    assert!(!refreshed.created);

    let header = store.message(inserted.id).expect("get").expect("present");
    assert!(header.body_fetched);
    let (text, html) = store.body(inserted.id).expect("body").expect("present");
    assert_eq!(text.as_deref(), Some("The numbers look good"));
    assert_eq!(html, None);

    let hits = store.search(&account.id, "numbers", 10).expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, inserted.id);
}

#[test]
fn set_body_reports_missing_messages() {
    let store = Store::open_in_memory().expect("store");
    assert!(
        !store
            .set_body(mailin_core::MessageId(999), Some("x"), None, None)
            .expect("missing")
    );
}

#[test]
fn search_covers_headers_bodies_and_is_scoped_to_the_account() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);

    let mut from_grace = message(inbox, 1, "Compiler notes");
    from_grace.from_name = Some("Grace Hopper".into());
    from_grace.from_addr = Some("grace@example.com".into());
    store.upsert_message(&from_grace).expect("a");

    let mut from_ada = message(inbox, 2, "Analytical engine");
    from_ada.from_name = Some("Ada Lovelace".into());
    from_ada.from_addr = Some("ada@example.com".into());
    from_ada.to_addrs = "grace@example.com".into();
    let ada = store.upsert_message(&from_ada).expect("b");
    store
        .set_body(
            ada.id,
            Some("Difference engine and analytical engine"),
            None,
            None,
        )
        .expect("body");

    let by_sender = store.search(&account.id, "hopper", 10).expect("sender");
    assert_eq!(by_sender.len(), 1);
    assert_eq!(by_sender[0].uid, 1);

    // Recipients are indexed too, so "grace" matches both messages.
    let by_participant = store.search(&account.id, "grace", 10).expect("participant");
    assert_eq!(by_participant.len(), 2);

    let by_subject = store.search(&account.id, "engine", 10).expect("subject");
    assert_eq!(by_subject.len(), 1);
    assert_eq!(by_subject[0].uid, 2);

    let by_body = store.search(&account.id, "difference", 10).expect("body");
    assert_eq!(by_body.len(), 1);

    let empty = store.search(&account.id, "   ", 10).expect("empty");
    assert!(empty.is_empty());

    let punctuation = store
        .search(&account.id, "\"()*&^%", 10)
        .expect("punctuation");
    assert!(punctuation.is_empty());

    // A second account must never see the first account's mail.
    let other = Account::new(
        "Other",
        "other@example.com",
        ServerSettings::imap("imap.other.test", "other@example.com"),
        ServerSettings::smtp("smtp.other.test", "other@example.com"),
    );
    store.upsert_account(&other).expect("other account");
    let other_folder = folder(&store, &other, "INBOX", FolderRole::Inbox);
    store
        .upsert_message(&message(other_folder, 1, "Unrelated"))
        .expect("other message");
    let scoped = store.search(&account.id, "unrelated", 10).expect("scoped");
    assert!(scoped.is_empty());
}

#[test]
fn structured_search_with_filters_and_text_does_not_error() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let archive = folder(&store, &account, "Archive", FolderRole::Archive);

    // Unread, in INBOX, with a URL in the body.
    let mut one = message(inbox, 1, "Compiler notes");
    one.flags = vec![];
    let one_id = store.upsert_message(&one).expect("one").id;
    store
        .set_body(
            one_id,
            Some("See https://mailin.dev for details"),
            None,
            None,
        )
        .expect("body one");

    // Read, in the Archive folder.
    let mut two = message(archive, 2, "Compiler notes");
    two.flags = vec!["\\Seen".into()];
    store.upsert_message(&two).expect("two");

    // Structured filter only — previously errored with
    // "Incorrect number of bindings supplied".
    let by_sender = store
        .search_messages(&account.id, None, "from:grace", 10)
        .expect("from filter");
    assert_eq!(by_sender.len(), 2);

    // Filter combined with a folder scope and no FTS terms — the LIMIT
    // placeholder bookkeeping used to break here too.
    let scoped = store
        .search_messages(&account.id, Some(inbox), "from:grace", 10)
        .expect("scoped");
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].uid, 1);

    let unread = store
        .search_messages(&account.id, None, "is:unread", 10)
        .expect("unread filter");
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].uid, 1);

    // Filter + free-text term (FTS MATCH and structured filters both applied).
    let combined = store
        .search_messages(&account.id, None, "from:grace compiler", 10)
        .expect("combined");
    assert_eq!(combined.len(), 2);

    // A free-text term containing a colon must not reach FTS5 unquoted
    // ("no such column: https").
    let url = store
        .search_messages(&account.id, None, "https://mailin.dev", 10)
        .expect("url as term");
    assert_eq!(url.len(), 1);
    assert_eq!(url[0].uid, 1);

    let after = store
        .search_messages(&account.id, None, "from:grace after:2020-01-01", 10)
        .expect("after filter");
    assert_eq!(after.len(), 2);

    let reserved = store
        .search_messages(&account.id, None, "AND NEAR NOT", 10)
        .expect("reserved words");
    assert!(reserved.is_empty());
}

#[test]
fn flags_can_be_updated_and_are_parsed() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    store
        .upsert_message(&message(inbox, 1, "Hi"))
        .expect("insert");

    assert!(
        store
            .set_flags(inbox, 1, &["\\Seen".into(), "\\Flagged".into()])
            .expect("flags")
    );
    let header = store
        .message_by_uid(inbox, 1)
        .expect("get")
        .expect("present");
    assert!(header.is_seen());
    assert!(header.is_flagged());
    assert_eq!(store.unread_total(&account.id).expect("unread"), 0);
    assert!(!store.set_flags(inbox, 99, &[]).expect("missing"));
}

#[test]
fn attachments_are_replaced_atomically() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let inserted = store
        .upsert_message(&message(inbox, 1, "With files"))
        .expect("insert");

    let attachments = vec![
        AttachmentData {
            meta: AttachmentMeta {
                part_id: "1.1".into(),
                filename: Some("report.pdf".into()),
                mime_type: "application/pdf".into(),
                size: Some(2048),
                content_id: None,
                is_inline: false,
            },
            data: Some(b"%PDF".to_vec()),
        },
        AttachmentData {
            meta: AttachmentMeta {
                part_id: "1.2".into(),
                filename: None,
                mime_type: "image/png".into(),
                size: None,
                content_id: Some("logo".into()),
                is_inline: true,
            },
            data: Some(vec![0x89, b'P', b'N', b'G']),
        },
    ];
    store
        .replace_attachments(inserted.id, &attachments)
        .expect("replace");

    let loaded = store.list_attachments(inserted.id).expect("list");
    assert_eq!(
        loaded,
        attachments
            .iter()
            .map(|attachment| attachment.meta.clone())
            .collect::<Vec<_>>()
    );
    let report = store
        .attachment(inserted.id, "1.1")
        .expect("attachment")
        .expect("present");
    assert_eq!(report.data.as_deref(), Some(b"%PDF".as_slice()));
    assert_eq!(
        store
            .attachment_data(inserted.id, "1.2")
            .expect("data")
            .as_deref(),
        Some(&[0x89, b'P', b'N', b'G'][..])
    );
    assert!(
        store
            .attachment(inserted.id, "missing")
            .expect("missing")
            .is_none()
    );
    let header = store.message(inserted.id).expect("get").expect("present");
    assert!(header.has_attachments);

    store.replace_attachments(inserted.id, &[]).expect("clear");
    assert!(
        store
            .list_attachments(inserted.id)
            .expect("list")
            .is_empty()
    );
    let header = store.message(inserted.id).expect("get").expect("present");
    assert!(!header.has_attachments);
}

#[test]
fn deleting_by_uid_removes_the_index_entry() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let inserted = store
        .upsert_message(&message(inbox, 3, "Temporary"))
        .expect("insert");
    assert_eq!(
        store
            .search(&account.id, "temporary", 10)
            .expect("search")
            .len(),
        1
    );

    let removed = store.delete_message(inbox, 3).expect("delete");
    assert_eq!(removed, Some(inserted.id));
    assert!(
        store
            .search(&account.id, "temporary", 10)
            .expect("search")
            .is_empty()
    );
    assert_eq!(store.delete_message(inbox, 3).expect("delete again"), None);
}

#[test]
fn pruning_folders_removes_their_messages_from_the_index() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let old = folder(&store, &account, "Old/Bin", FolderRole::Other);
    store
        .upsert_message(&message(inbox, 1, "Keep me"))
        .expect("keep");
    store
        .upsert_message(&message(old, 1, "Remove me"))
        .expect("remove");

    let removed = store
        .prune_folders(&account.id, &["INBOX".to_owned()])
        .expect("prune");
    assert_eq!(removed, vec![old]);
    assert!(store.folder(old).expect("folder").is_none());
    assert!(
        store
            .search(&account.id, "remove", 10)
            .expect("search")
            .is_empty()
    );
    assert_eq!(
        store.search(&account.id, "keep", 10).expect("search").len(),
        1
    );

    // No folder list means "no information", never "delete everything".
    assert!(
        store
            .prune_folders(&account.id, &[])
            .expect("noop")
            .is_empty()
    );
    assert!(store.folder(inbox).expect("folder").is_some());
}

#[test]
fn deleting_an_account_cascades_and_clears_the_index() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    store
        .upsert_message(&message(inbox, 1, "Ephemeral"))
        .expect("insert");

    assert!(store.delete_account(&account.id).expect("delete"));
    assert!(store.list_accounts().expect("accounts").is_empty());
    assert!(store.list_folders(&account.id).expect("folders").is_empty());
    assert!(
        store
            .search(&account.id, "ephemeral", 10)
            .expect("search")
            .is_empty()
    );
    assert!(!store.delete_account(&account.id).expect("again"));
}

#[test]
fn retention_prunes_old_messages_and_bumps_the_watermark() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let sent = folder(&store, &account, "Sent", FolderRole::Sent);
    for uid in 1..=5u32 {
        store
            .upsert_message(&message(inbox, uid, &format!("inbox {uid}")))
            .expect("insert inbox");
    }
    for uid in 1..=3u32 {
        store
            .upsert_message(&message(sent, uid, &format!("sent {uid}")))
            .expect("insert sent");
    }

    // received_at = 1_700_000_000 + uid, so UIDs 1..=2 are older than the cutoff.
    let cutoff = 1_700_000_003;
    let mut affected = store
        .prune_messages_older_than(&account.id, cutoff)
        .expect("prune");
    affected.sort();
    assert_eq!(affected, vec![inbox, sent]);

    assert_eq!(store.count_messages(inbox).expect("count"), 3);
    assert_eq!(store.count_messages(sent).expect("count"), 1);
    assert_eq!(
        store.pruned_uids(inbox).expect("pruned"),
        std::collections::HashSet::from([1, 2])
    );
    assert_eq!(
        store.pruned_uids(sent).expect("pruned"),
        std::collections::HashSet::from([1, 2])
    );
    assert_eq!(
        store
            .search(&account.id, "inbox", 10)
            .expect("search")
            .len(),
        3
    );

    // Pruning again is a no-op.
    assert!(
        store
            .prune_messages_older_than(&account.id, cutoff)
            .expect("prune again")
            .is_empty()
    );

    // Reset clears the retention exclusions.
    store.reset_prune_watermark(inbox).expect("reset");
    assert!(store.pruned_uids(inbox).expect("pruned").is_empty());
}

#[test]
fn retention_excludes_only_the_exact_pruned_uids() {
    // Regression: an old-dated message APPENDed with a high UID must not hide
    // newer messages with lower UIDs. The old MAX(uid) watermark did.
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);

    // UID 500 carries an old date (an imported archive / Sent copy); UIDs
    // 10 and 11 are recent messages that happen to have lower UIDs.
    let mut old = message(inbox, 500, "imported archive");
    old.received_at = 1_600_000_000;
    store.upsert_message(&old).expect("old");
    for uid in [10u32, 11] {
        let mut recent = message(inbox, uid, &format!("recent {uid}"));
        recent.received_at = 1_700_000_000;
        store.upsert_message(&recent).expect("recent");
    }

    let cutoff = 1_650_000_000;
    store
        .prune_messages_older_than(&account.id, cutoff)
        .expect("prune");

    // Only UID 500 was discarded; the newer low-UID messages stay.
    assert_eq!(
        store.pruned_uids(inbox).expect("pruned"),
        std::collections::HashSet::from([500])
    );
    assert_eq!(store.count_messages(inbox).expect("count"), 2);

    // A full re-scan would re-import 10 and 11 if they were ever removed
    // locally, but never 500. Simulate the sync filter directly.
    let remote = std::collections::HashSet::from([10, 11, 500]);
    let local: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let pruned = store.pruned_uids(inbox).expect("pruned");
    let mut importable: Vec<u32> = remote
        .iter()
        .filter(|uid| !local.contains(*uid) && !pruned.contains(*uid))
        .copied()
        .collect();
    importable.sort_unstable();
    assert_eq!(importable, vec![10, 11]);
}

#[test]
fn outbox_lifecycle() {
    let (store, account) = store_with_account();
    let id = store
        .enqueue_outbox(
            &account.id,
            b"Subject: hi\r\n\r\nbody",
            r#"{"to":["a@b.c"]}"#,
        )
        .expect("enqueue");
    assert_eq!(store.outbox_len().expect("len"), 1);

    let entry = store.next_queued_outbox().expect("next").expect("present");
    assert_eq!(entry.id, id);
    assert_eq!(entry.state, OutboxState::Queued);
    assert_eq!(entry.raw, b"Subject: hi\r\n\r\nbody");
    assert_eq!(
        store.outbox_entry(id).expect("by id").expect("present").id,
        id
    );

    store
        .set_outbox_state(id, OutboxState::Failed, Some("550 rejected"))
        .expect("failed");
    let entry = store.next_queued_outbox().expect("next").expect("retry");
    assert_eq!(entry.attempts, 1);
    assert_eq!(entry.last_error.as_deref(), Some("550 rejected"));

    store
        .set_outbox_state(id, OutboxState::Sent, None)
        .expect("sent");
    assert_eq!(store.outbox_len().expect("len"), 0);
    assert!(store.next_queued_outbox().expect("next").is_none());
    assert!(store.delete_outbox(id).expect("delete"));
}

#[test]
fn outbox_gives_up_after_five_attempts() {
    let (store, account) = store_with_account();
    let id = store
        .enqueue_outbox(&account.id, b"raw", "{}")
        .expect("enqueue");
    for expected in 1..=5 {
        assert!(store.next_queued_outbox().expect("next").is_some());
        store
            .set_outbox_state(id, OutboxState::Failed, Some("try again"))
            .expect("fail");
        let entry = store.next_queued_outbox().expect("next");
        if expected == 5 {
            assert!(entry.is_none(), "must stop after five attempts");
        }
    }
}

#[test]
fn user_retry_requeues_an_exhausted_outbox_entry() {
    // Regression: Retry used to flip the state back to queued without
    // resetting `attempts`, so after five automatic failures the sender
    // never picked the entry up again — a silent no-op.
    let (store, account) = store_with_account();
    let id = store
        .enqueue_outbox(&account.id, b"raw", "{}")
        .expect("enqueue");
    for _ in 0..5 {
        store
            .set_outbox_state(id, OutboxState::Failed, Some("boom"))
            .expect("fail");
    }
    assert!(
        store.next_queued_outbox().expect("next").is_none(),
        "exhausted entry must not be auto-retried"
    );

    assert!(store.requeue_outbox(id).expect("requeue"));
    let entry = store
        .next_queued_outbox()
        .expect("next")
        .expect("a user retry must make the entry sendable again");
    assert_eq!(entry.id, id);
    assert_eq!(entry.attempts, 0);
    assert!(entry.last_error.is_none());
}

#[test]
fn bulk_upsert_is_transactional_and_reports_created_rows() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);

    let batch: Vec<_> = (1..=5_000).map(|uid| message(inbox, uid, "bulk")).collect();
    let results = store.upsert_messages(&batch).expect("bulk");
    assert_eq!(results.len(), 5_000);
    assert!(results.iter().all(|r| r.created));
    assert_eq!(store.count_messages(inbox).expect("count"), 5_000);

    let again = store.upsert_messages(&batch).expect("bulk again");
    assert!(again.iter().all(|r| !r.created));
    assert_eq!(store.count_messages(inbox).expect("count"), 5_000);
}

#[test]
fn upserting_a_message_into_a_missing_folder_fails() {
    let store = Store::open_in_memory().expect("store");
    let result = store.upsert_message(&message(mailin_core::FolderId(42), 1, "orphan"));
    assert!(result.is_err());
}

#[test]
fn paths_derive_database_location() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::with_root(dir.path());
    assert_eq!(paths.database_file(), dir.path().join("data/mailin.db"));
    paths.ensure().expect("ensure");
    assert!(paths.database_file().parent().expect("parent").is_dir());
}

#[test]
fn sync_helpers_track_uids_flags_and_clear_a_folder() {
    use std::collections::HashSet;

    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    for uid in 1..=3 {
        store
            .upsert_message(&message(inbox, uid, "sync helpers"))
            .expect("insert");
    }
    assert_eq!(
        store.message_uids(inbox).expect("uids"),
        HashSet::from([1, 2, 3])
    );

    let changed = store
        .set_flags_many(
            inbox,
            &[
                (1, vec!["\\Seen".to_owned()]),
                (99, vec!["\\Flagged".to_owned()]),
            ],
        )
        .expect("flags");
    assert_eq!(changed, 1, "unknown UIDs must be ignored");
    assert!(
        store
            .message_by_uid(inbox, 1)
            .expect("message")
            .expect("present")
            .is_seen()
    );

    assert_eq!(store.clear_folder_messages(inbox).expect("clear"), 3);
    assert_eq!(store.count_messages(inbox).expect("count"), 0);
    assert!(
        store
            .search(&account.id, "sync helpers", 10)
            .expect("search")
            .is_empty(),
        "clearing a folder must clear its index entries"
    );
}

#[test]
fn interrupted_outbox_sends_are_queued_again() {
    let (store, account) = store_with_account();
    let id = store
        .enqueue_outbox(&account.id, b"raw", "{}")
        .expect("enqueue");
    store
        .set_outbox_state(id, OutboxState::Sending, None)
        .expect("sending");

    assert_eq!(store.reset_outbox_sending().expect("reset"), 1);
    let entry = store.next_queued_outbox().expect("next").expect("present");
    assert_eq!(entry.state, OutboxState::Queued);
    assert_eq!(entry.attempts, 0);
}

#[test]
fn template_crud() {
    let (store, account) = store_with_account();

    // Create template
    let id = store
        .upsert_template(
            &account.id,
            "welcome",
            "Welcome {{name}}",
            "Hello {{name}},\n\nWelcome!",
        )
        .expect("upsert");
    assert!(id > 0);

    // List templates
    let templates = store.list_templates(&account.id).expect("list");
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].name, "welcome");
    assert_eq!(templates[0].subject, "Welcome {{name}}");
    assert_eq!(templates[0].body, "Hello {{name}},\n\nWelcome!");

    // Update template
    let id2 = store
        .upsert_template(
            &account.id,
            "welcome",
            "Welcome {{name}}!",
            "Hello {{name}}!\n\nWelcome aboard!",
        )
        .expect("update");
    assert_eq!(id, id2, "upsert returns same id");
    let templates = store.list_templates(&account.id).expect("list again");
    assert_eq!(templates[0].subject, "Welcome {{name}}!");
    assert_eq!(templates[0].body, "Hello {{name}}!\n\nWelcome aboard!");

    // Delete template
    assert!(
        store
            .delete_template(&account.id, "welcome")
            .expect("delete")
    );
    assert!(
        store
            .list_templates(&account.id)
            .expect("list empty")
            .is_empty()
    );
    assert!(
        !store
            .delete_template(&account.id, "welcome")
            .expect("delete missing")
    );
}

#[test]
fn templates_are_per_account() {
    let store = Store::open_in_memory().expect("store");
    let account1 = Account::new(
        "Ada",
        "ada@example.com",
        ServerSettings::imap("imap.example.com", "ada@example.com"),
        ServerSettings::smtp_starttls("smtp.example.com", "ada@example.com"),
    );
    let account2 = Account::new(
        "Bob",
        "bob@example.com",
        ServerSettings::imap("imap.example.com", "bob@example.com"),
        ServerSettings::smtp_starttls("smtp.example.com", "bob@example.com"),
    );
    store.upsert_account(&account1).expect("account1");
    store.upsert_account(&account2).expect("account2");

    store
        .upsert_template(&account1.id, "template", "Subj", "Body")
        .expect("upsert1");
    store
        .upsert_template(&account2.id, "template", "Subj2", "Body2")
        .expect("upsert2");

    let t1 = store.list_templates(&account1.id).expect("list1");
    let t2 = store.list_templates(&account2.id).expect("list2");
    assert_eq!(t1.len(), 1);
    assert_eq!(t2.len(), 1);
    assert_eq!(t1[0].subject, "Subj");
    assert_eq!(t2[0].subject, "Subj2");
}

#[test]
fn contact_crud() {
    let (store, account) = store_with_account();

    // Create contact
    let id = store
        .upsert_contact(&account.id, "grace@example.com", "Grace Hopper", false)
        .expect("upsert");
    assert!(id > 0);

    // List contacts
    let contacts = store.list_contacts(&account.id).expect("list");
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].email, "grace@example.com");
    assert_eq!(contacts[0].display_name, "Grace Hopper");
    assert_eq!(contacts[0].times_seen, 1);
    assert!(!contacts[0].manual);

    // Update contact (increment times_seen)
    let id2 = store
        .upsert_contact(&account.id, "grace@example.com", "Grace", false)
        .expect("update");
    assert_eq!(id, id2, "upsert returns same id");
    let contacts = store.list_contacts(&account.id).expect("list again");
    assert_eq!(contacts[0].times_seen, 2);
    assert_eq!(contacts[0].display_name, "Grace Hopper"); // original name preserved

    // Manual contact should set manual flag
    let _id3 = store
        .upsert_contact(&account.id, "manual@example.com", "Manual Entry", true)
        .expect("manual upsert");
    let contacts = store.list_contacts(&account.id).expect("list manual");
    let manual = contacts
        .iter()
        .find(|c| c.email == "manual@example.com")
        .expect("manual contact");
    assert!(manual.manual);

    // Delete contact
    assert!(
        store
            .delete_contact(&account.id, "grace@example.com")
            .expect("delete")
    );
    assert!(store.list_contacts(&account.id).expect("list empty").len() == 1); // only manual remains
    assert!(
        !store
            .delete_contact(&account.id, "grace@example.com")
            .expect("delete missing")
    );
}

#[test]
fn contacts_are_per_account() {
    let store = Store::open_in_memory().expect("store");
    let account1 = Account::new(
        "Ada",
        "ada@example.com",
        ServerSettings::imap("imap.example.com", "ada@example.com"),
        ServerSettings::smtp_starttls("smtp.example.com", "ada@example.com"),
    );
    let account2 = Account::new(
        "Bob",
        "bob@example.com",
        ServerSettings::imap("imap.example.com", "bob@example.com"),
        ServerSettings::smtp_starttls("smtp.example.com", "bob@example.com"),
    );
    store.upsert_account(&account1).expect("account1");
    store.upsert_account(&account2).expect("account2");

    store
        .upsert_contact(&account1.id, "contact@example.com", "Contact 1", false)
        .expect("upsert1");
    store
        .upsert_contact(&account2.id, "contact@example.com", "Contact 2", false)
        .expect("upsert2");

    let c1 = store.list_contacts(&account1.id).expect("list1");
    let c2 = store.list_contacts(&account2.id).expect("list2");
    assert_eq!(c1.len(), 1);
    assert_eq!(c2.len(), 1);
    assert_eq!(c1[0].display_name, "Contact 1");
    assert_eq!(c2[0].display_name, "Contact 2");
}

#[test]
fn contact_search_ranks_by_frequency_and_recency() {
    let (store, account) = store_with_account();

    // Add contacts with different times_seen
    store
        .upsert_contact(&account.id, "a@example.com", "A", false)
        .expect("a");
    store
        .upsert_contact(&account.id, "b@example.com", "B", false)
        .expect("b");
    store
        .upsert_contact(&account.id, "c@example.com", "C", false)
        .expect("c");
    // Manually increment times_seen for 'b'
    store
        .upsert_contact(&account.id, "b@example.com", "B", false)
        .expect("b again");
    store
        .upsert_contact(&account.id, "b@example.com", "B", false)
        .expect("b again");

    // Search for 'example' - should rank by times_seen DESC
    let results = store
        .search_contacts(&account.id, "example", 10)
        .expect("search");
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].email, "b@example.com"); // 3 times_seen
    assert_eq!(results[1].email, "a@example.com"); // 1 times_seen
    assert_eq!(results[2].email, "c@example.com"); // 1 times_seen

    // Prefix search
    let results = store
        .search_contacts(&account.id, "a@ex", 10)
        .expect("prefix search");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].email, "a@example.com");

    // Case insensitive
    let results = store
        .search_contacts(&account.id, "A@EX", 10)
        .expect("case insensitive");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].email, "a@example.com");

    // Limit
    let results = store
        .search_contacts(&account.id, "example", 2)
        .expect("limit");
    assert_eq!(results.len(), 2);
}

#[test]
fn rule_crud() {
    let (store, account) = store_with_account();

    // Create rule
    let id = store
        .upsert_rule(
            &account.id,
            "Test Rule",
            true,
            10,
            r#"[{"field": "from", "op": "contains", "value": "test"}]"#,
            r#"[{"kind": "move", "value": "Archive"}]"#,
            false,
        )
        .expect("upsert");
    assert!(id > 0);

    // List rules
    let rules = store.list_rules(&account.id).expect("list");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "Test Rule");
    assert!(rules[0].enabled);
    assert_eq!(rules[0].priority, 10);

    // Update rule
    let id2 = store
        .upsert_rule(
            &account.id,
            "Test Rule",
            false,
            20,
            r#"[{"field": "to", "op": "contains", "value": "update"}]"#,
            r#"[{"kind": "flag", "value": "\\Flagged"}]"#,
            true,
        )
        .expect("update");
    assert_eq!(id, id2);
    let rules = store.list_rules(&account.id).expect("list again");
    assert!(!rules[0].enabled);
    assert_eq!(rules[0].priority, 20);
    assert!(rules[0].stop);

    // Delete rule
    assert!(store.delete_rule(&account.id, "Test Rule").expect("delete"));
    assert!(
        store
            .list_rules(&account.id)
            .expect("list empty")
            .is_empty()
    );
    assert!(
        !store
            .delete_rule(&account.id, "Test Rule")
            .expect("delete missing")
    );
}

#[test]
fn rules_are_per_account() {
    let store = Store::open_in_memory().expect("store");
    let account1 = Account::new(
        "Ada",
        "ada@example.com",
        ServerSettings::imap("imap.example.com", "ada@example.com"),
        ServerSettings::smtp_starttls("smtp.example.com", "ada@example.com"),
    );
    let account2 = Account::new(
        "Bob",
        "bob@example.com",
        ServerSettings::imap("imap.example.com", "bob@example.com"),
        ServerSettings::smtp_starttls("smtp.example.com", "bob@example.com"),
    );
    store.upsert_account(&account1).expect("account1");
    store.upsert_account(&account2).expect("account2");

    store
        .upsert_rule(&account1.id, "rule", true, 0, "[]", "[]", false)
        .expect("upsert1");
    store
        .upsert_rule(&account2.id, "rule", true, 0, "[]", "[]", false)
        .expect("upsert2");

    let r1 = store.list_rules(&account1.id).expect("list1");
    let r2 = store.list_rules(&account2.id).expect("list2");
    assert_eq!(r1.len(), 1);
    assert_eq!(r2.len(), 1);
}

#[test]
fn pgp_mime_payloads_round_trip_and_replace() {
    use mailin_core::PgpMimeKind;

    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);
    let stored = store
        .upsert_message(&message(inbox, 1, "Encrypted"))
        .expect("insert");
    assert!(store.pgp_mime(stored.id).expect("get").is_none());

    store
        .upsert_pgp_mime(
            stored.id,
            PgpMimeKind::Encrypted,
            "-----BEGIN PGP MESSAGE-----\r\nAAAA\r\n-----END PGP MESSAGE-----",
            None,
        )
        .expect("insert payload");
    let payload = store.pgp_mime(stored.id).expect("get").expect("payload");
    assert_eq!(payload.kind, PgpMimeKind::Encrypted);
    assert!(payload.payload.contains("BEGIN PGP MESSAGE"));
    assert!(payload.signature.is_none());

    // Re-importing replaces instead of duplicating.
    store
        .upsert_pgp_mime(
            stored.id,
            PgpMimeKind::Signed,
            "Content-Type: text/plain\r\n\r\nhello\r\n",
            Some("-----BEGIN PGP SIGNATURE-----\r\nBBBB\r\n-----END PGP SIGNATURE-----"),
        )
        .expect("update payload");
    let payload = store.pgp_mime(stored.id).expect("get").expect("payload");
    assert_eq!(payload.kind, PgpMimeKind::Signed);
    assert!(payload.signature.is_some());

    // Deleting the message cascades to its payload.
    store
        .delete_message_by_id(stored.id)
        .expect("delete message");
    assert!(store.pgp_mime(stored.id).expect("get").is_none());
}

#[test]
fn thread_roots_group_replies_and_count_them() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);

    let mut root = NewMessage::new(inbox, 1);
    root.message_id = Some("root@example.com".into());
    root.subject = "Root".into();
    root.received_at = 1_700_000_000;
    store.upsert_message(&root).expect("root");

    for uid in [2u32, 3] {
        let mut reply = NewMessage::new(inbox, uid);
        reply.message_id = Some(format!("reply{uid}@example.com"));
        reply.thread_key = Some("root@example.com".into());
        reply.thread_root_key = Some("root@example.com".into());
        reply.subject = format!("Re: Root {uid}");
        reply.received_at = 1_700_000_000 + i64::from(uid);
        store.upsert_message(&reply).expect("reply");
    }

    let roots = store.get_thread_roots(inbox, 50).expect("roots");
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].thread_reply_count, 2);

    let replies = store
        .list_thread_replies("root@example.com")
        .expect("replies");
    assert_eq!(replies.len(), 2);
    assert!(replies.iter().all(|m| m.thread_depth == 0)); // depth computed later
}

#[test]
fn thread_root_reply_counts_are_correct_across_many_threads() {
    // Regression: reply counts used to be computed with two queries per root
    // (N+1 under the store mutex). One grouped query must give every root its
    // own count, not a shared or zero value.
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);

    let mut uid = 1u32;
    for thread in 0..25 {
        let key = format!("root{thread}@example.com");
        let mut root = NewMessage::new(inbox, uid);
        uid += 1;
        root.message_id = Some(key.clone());
        root.subject = format!("Thread {thread}");
        root.received_at = 1_700_000_000 + i64::from(uid);
        store.upsert_message(&root).expect("root");
        // Each thread gets a distinct number of replies (0..4).
        for _ in 0..(thread % 5) {
            let mut reply = NewMessage::new(inbox, uid);
            uid += 1;
            reply.message_id = Some(format!("m{uid}@example.com"));
            reply.thread_key = Some(key.clone());
            reply.thread_root_key = Some(key.clone());
            reply.subject = "Re:".into();
            reply.received_at = 1_700_000_000 + i64::from(uid);
            store.upsert_message(&reply).expect("reply");
        }
    }

    let roots = store.get_thread_roots(inbox, 100).expect("roots");
    assert_eq!(roots.len(), 25);
    for root in &roots {
        let key = root.message_id.as_deref().expect("root message id");
        let thread: u32 = key
            .trim_start_matches("root")
            .trim_end_matches("@example.com")
            .parse()
            .expect("thread number");
        assert_eq!(
            root.thread_reply_count,
            thread % 5,
            "wrong reply count for {key}"
        );
        assert_eq!(root.thread_depth, 0, "roots are depth 0");
    }
}

#[test]
fn unthreaded_messages_are_their_own_roots() {
    let (store, account) = store_with_account();
    let inbox = folder(&store, &account, "INBOX", FolderRole::Inbox);

    store
        .upsert_message(&message(inbox, 1, "Standalone"))
        .expect("msg");

    let roots = store.get_thread_roots(inbox, 50).expect("roots");
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].thread_reply_count, 0);

    // A message with no thread root key of its own has no replies.
    let key = roots[0]
        .thread_root_key
        .clone()
        .or(roots[0].message_id.clone());
    if let Some(key) = key {
        let replies = store.list_thread_replies(&key).expect("replies");
        assert!(replies.is_empty());
    }
}

#[test]
fn scheduled_actions_are_claimed_exactly_once() {
    let (store, account) = store_with_account();
    let id = store
        .schedule_action(
            &account.id,
            1_700_000_000,
            "snooze_message",
            "{\"message_id\":1}",
        )
        .expect("schedule");

    // The first claim wins; everyone else sees the action is gone.
    assert!(store.claim_scheduled_action(id).expect("first claim"));
    assert!(!store.claim_scheduled_action(id).expect("second claim"));

    // Claimed actions are no longer returned as due.
    assert!(store.due_actions().expect("due").is_empty());

    // The startup reset re-arms interrupted actions (crash recovery).
    assert_eq!(store.reset_running_scheduled_actions().expect("reset"), 1);
    let due = store.due_actions().expect("due after reset");
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, id);

    // Completing the action takes it out of the cycle entirely.
    assert!(store.set_action_state(id, "done", None).expect("complete"));
    assert!(store.due_actions().expect("due after done").is_empty());
}

#[test]
fn scheduled_action_payload_lookup_matches_typed_values() {
    let (store, account) = store_with_account();
    let payload = concat!(
        r#"{"message_id": 123, "return_to_folder_id": 4, "#,
        r#""snoozed_folder_id": 9, "rfc_message_id": "<abc@example.com>"}"#
    );
    let id = store
        .schedule_action(&account.id, 1_700_000_000, "snooze_message", payload)
        .expect("schedule");

    // A numeric JSON payload value matches its textual representation.
    assert!(
        store
            .find_scheduled_action_by_payload("snooze_message", "message_id", "123")
            .expect("by row id")
            .is_some()
    );

    // A string payload value matches as before.
    assert!(
        store
            .find_scheduled_action_by_payload(
                "snooze_message",
                "rfc_message_id",
                "<abc@example.com>"
            )
            .expect("by rfc id")
            .is_some()
    );

    // Non-matching value yields None.
    assert!(
        store
            .find_scheduled_action_by_payload(
                "snooze_message",
                "rfc_message_id",
                "<other@example.com>"
            )
            .expect("miss")
            .is_none()
    );

    // Claimed actions still match: manual unsnooze must find them even while
    // (or after) the scheduler claims them.
    assert!(store.claim_scheduled_action(id).expect("claim"));
    assert!(
        store
            .find_scheduled_action_by_payload(
                "snooze_message",
                "rfc_message_id",
                "<abc@example.com>"
            )
            .expect("after claim")
            .is_some()
    );
}
