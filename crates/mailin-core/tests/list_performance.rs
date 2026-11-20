//! Repeatable store-level benchmark for large mailboxes.
//!
//! Run with `cargo xtask bench-list` (or directly with
//! `cargo test -p mailin-core --test list_performance -- --ignored --nocapture`).
//! Ignored by default so normal `cargo test` stays fast and CI is not affected
//! by timing variance between runners.
//!
//! This measures the data layer only — SQL paging and FTS search — because
//! that is the part that can be benchmarked without a display. Widget
//! realisation in the GTK/WinUI lists is bounded by their page size; see the
//! Phase 4 notes for the remaining UI-level work.

use std::time::Instant;

use mailin_core::{Account, FolderRole, FolderUpsert, NewMessage, ServerSettings, Store};

fn account() -> Account {
    Account::new(
        "Ada Lovelace",
        "ada@example.com",
        ServerSettings::imap("imap.example.com", "ada@example.com"),
        ServerSettings::smtp_starttls("smtp.example.com", "ada@example.com"),
    )
}

fn seed(store: &Store, account: &Account, count: u32) -> mailin_core::FolderId {
    let mut folder = FolderUpsert::new(account.id, "INBOX");
    folder.role = FolderRole::Inbox;
    let folder_id = store.upsert_folder(&folder).expect("folder");

    // `upsert_messages` writes a whole page in one transaction, which is how
    // the sync engine fills a folder. Seed in the same shapes.
    for chunk_start in (0..count).step_by(500) {
        let chunk: Vec<NewMessage> = (chunk_start..(chunk_start + 500).min(count))
            .map(|uid| {
                let mut message = NewMessage::new(folder_id, uid);
                message.subject = format!("Benchmark message {uid} about invoices and receipts");
                message.from_name = Some("Grace Hopper".to_owned());
                message.from_addr = Some("grace@example.com".to_owned());
                message.to_addrs = "ada@example.com".to_owned();
                message.received_at = 1_700_000_000 + i64::from(uid);
                message.snippet = Some("A short preview of the message body.".to_owned());
                message
            })
            .collect();
        store.upsert_messages(&chunk).expect("upsert chunk");
    }
    folder_id
}

fn measure(label: &str, mut operation: impl FnMut()) {
    let started = Instant::now();
    operation();
    println!("{label}: {:?}", started.elapsed());
}

#[test]
#[ignore = "benchmark: run with `cargo xtask bench-list`"]
fn store_paging_at_10k_and_50k_messages() {
    for count in [10_000_u32, 50_000] {
        let store = Store::open_in_memory().expect("store");
        let account = account();
        store.upsert_account(&account).expect("account");

        let folder_id = seed(&store, &account, count);
        println!("\n--- {count} messages ---");

        measure("first page (offset 0, limit 100)", || {
            let page = store.list_messages(folder_id, 0, 100).expect("first page");
            assert_eq!(page.len(), 100);
        });

        let deep_offset = count - 100;
        measure("deep page (last 100)", || {
            let page = store
                .list_messages(folder_id, deep_offset, 100)
                .expect("deep page");
            assert_eq!(page.len(), 100);
        });

        measure("full-text search", || {
            let results = store
                .search_messages(&account.id, None, "invoices", 100)
                .expect("search");
            assert!(!results.is_empty());
        });
    }
}

#[test]
fn small_store_smoke() {
    let store = Store::open_in_memory().expect("store");
    let account = account();
    store.upsert_account(&account).expect("account");
    let folder_id = seed(&store, &account, 5);
    assert_eq!(
        store.list_messages(folder_id, 0, 100).expect("page").len(),
        5
    );
}
