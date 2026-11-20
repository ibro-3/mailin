//! Engine integration tests against a self-contained, in-process IMAP server.
//!
//! The engine's sync logic (UIDVALIDITY resets, deletion detection, flag
//! refreshes, folder discovery) had no tests against a real server — the
//! STARTTLS suite proved the harness pattern works, and this reuses it for
//! the sync paths. No Docker, no network: the server is a tokio task on
//! 127.0.0.1 speaking just enough IMAP for the engine, with a shared state
//! the test can mutate to simulate another client.
//!
//! Run with `cargo test -p mailin-core --test engine_it`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mailin_core::config::Paths;
use mailin_core::{
    Account, Config, Engine, FolderRole, Mailin, MemoryCredentials, Security, ServerSettings, Store,
};
use secrecy::SecretString;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const ADDRESS: &str = "ada@example.com";
const PASSWORD: &str = "correct-horse";

// --------------------------------------------------------------------- server

#[derive(Clone)]
struct FakeMessage {
    uid: u32,
    flags: Vec<String>,
    /// Raw RFC 5322 header block (no body needed for header sync).
    header: String,
}

struct FolderState {
    uid_validity: u32,
    messages: Vec<FakeMessage>,
}

/// The server's mail store, shared with the test so it can simulate another
/// client adding/removing messages or recreating a mailbox.
#[derive(Default)]
struct ServerState {
    folders: HashMap<String, FolderState>,
}

impl ServerState {
    fn add_folder(&mut self, name: &str, uid_validity: u32) {
        self.folders.insert(
            name.to_owned(),
            FolderState {
                uid_validity,
                messages: Vec::new(),
            },
        );
    }

    fn add_message(&mut self, folder: &str, uid: u32, subject: &str) {
        let header = format!(
            "From: Grace <grace@example.com>\r\nTo: {ADDRESS}\r\nSubject: {subject}\r\n\
             Message-ID: <m{uid}@example.com>\r\nDate: Tue, 1 Jul 2025 10:00:00 +0000\r\n"
        );
        if let Some(state) = self.folders.get_mut(folder) {
            state.messages.push(FakeMessage {
                uid,
                flags: Vec::new(),
                header,
            });
        }
    }

    fn remove_message(&mut self, folder: &str, uid: u32) {
        if let Some(state) = self.folders.get_mut(folder) {
            state.messages.retain(|message| message.uid != uid);
        }
    }
}

struct FakeServer {
    port: u16,
    state: Arc<Mutex<ServerState>>,
    thread: Option<std::thread::JoinHandle<()>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeServer {
    /// Start the server on its own thread and runtime. The engine under test
    /// runs on a *different* runtime, and the test thread blocks while
    /// waiting for sync — a server sharing the test runtime would never be
    /// polled and the whole thing would deadlock.
    fn start() -> Self {
        let mut state = ServerState::default();
        state.add_folder("INBOX", 1);
        state.add_folder("Archive", 1);
        state.add_message("INBOX", 1, "First");
        state.add_message("INBOX", 2, "Second");
        let state = Arc::new(Mutex::new(state));
        let state_for_thread = Arc::clone(&state);
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_for_thread = Arc::clone(&shutdown);
        let (port_tx, port_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("server runtime");
            runtime.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
                let port = listener.local_addr().expect("addr").port();
                let _ = port_tx.send(port);
                loop {
                    if shutdown_for_thread.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    let Ok(Ok((stream, _))) = accept else {
                        continue;
                    };
                    let state = Arc::clone(&state_for_thread);
                    tokio::spawn(async move {
                        let _ = serve_connection(stream, state).await;
                    });
                }
            });
        });
        let port = port_rx.recv().expect("server port");
        Self {
            port,
            state,
            thread: Some(thread),
            shutdown,
        }
    }

    fn stop(mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn read_line<S: AsyncReadExt + Unpin>(stream: &mut S) -> Option<String> {
    let mut bytes = Vec::new();
    loop {
        let byte = stream.read_u8().await.ok()?;
        bytes.push(byte);
        if byte == b'\n' {
            return Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
}

/// Parse a UID set ("1,3:5,7") into individual UIDs.
fn parse_uid_set(set: &str, known: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for part in set.split(',') {
        if let Some((lo, hi)) = part.split_once(':') {
            let lo: u32 = lo.parse().unwrap_or(0);
            let hi: u32 = if hi == "*" {
                known.iter().copied().max().unwrap_or(lo)
            } else {
                hi.parse().unwrap_or(lo)
            };
            for uid in lo..=hi {
                out.push(uid);
            }
        } else if let Ok(uid) = part.parse::<u32>() {
            out.push(uid);
        }
    }
    out
}

async fn serve_connection(
    mut stream: tokio::net::TcpStream,
    state: Arc<Mutex<ServerState>>,
) -> std::io::Result<()> {
    stream
        .write_all(b"* OK [CAPABILITY IMAP4rev1 UIDPLUS] fake server ready\r\n")
        .await?;
    let mut selected: Option<String> = None;
    while let Some(line) = read_line(&mut stream).await {
        let tag = line.split_whitespace().next().unwrap_or("t").to_owned();
        let mut parts = line.split_whitespace();
        let _tag = parts.next();
        let command = parts.next().unwrap_or("").to_ascii_uppercase();
        match command.as_str() {
            "CAPABILITY" => {
                stream
                    .write_all(b"* CAPABILITY IMAP4rev1 UIDPLUS\r\n")
                    .await?;
                stream
                    .write_all(format!("{tag} OK CAPABILITY completed\r\n").as_bytes())
                    .await?;
            }
            "LOGIN" | "AUTHENTICATE" => {
                stream
                    .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                    .await?;
            }
            "LIST" => {
                let names: Vec<String> = {
                    let state = state.lock().unwrap();
                    state.folders.keys().cloned().collect()
                };
                for name in names {
                    stream
                        .write_all(
                            format!("* LIST (\\HasNoChildren) \"/\" \"{name}\"\r\n").as_bytes(),
                        )
                        .await?;
                }
                stream
                    .write_all(format!("{tag} OK LIST completed\r\n").as_bytes())
                    .await?;
            }
            "SELECT" | "EXAMINE" => {
                let name = parts.next().unwrap_or("").trim_matches('"').to_owned();
                let info = {
                    let state = state.lock().unwrap();
                    state.folders.get(&name).map(|folder| {
                        (
                            folder.messages.len(),
                            folder.messages.iter().map(|m| m.uid).max().unwrap_or(0) + 1,
                            folder.uid_validity,
                        )
                    })
                };
                if let Some((count, uid_next, uid_validity)) = info {
                    stream
                        .write_all(
                            format!(
                                "* FLAGS (\\Seen \\Flagged \\Deleted)\r\n\
                                 * {count} EXISTS\r\n\
                                 * 0 RECENT\r\n\
                                 * OK [UIDVALIDITY {uid_validity}] UIDs valid\r\n\
                                 * OK [UIDNEXT {uid_next}] next UID\r\n",
                            )
                            .as_bytes(),
                        )
                        .await?;
                    stream
                        .write_all(format!("{tag} OK [READ-WRITE] SELECT completed\r\n").as_bytes())
                        .await?;
                    selected = Some(name);
                } else {
                    stream
                        .write_all(format!("{tag} NO no such mailbox\r\n").as_bytes())
                        .await?;
                }
            }
            "UID" => {
                let sub = parts.next().unwrap_or("").to_ascii_uppercase();
                let rest: Vec<&str> = parts.collect();
                // Snapshot what the command needs, then release the lock so
                // STORE can take it mutably below.
                let snapshot = {
                    let state = state.lock().unwrap();
                    selected.as_ref().map(|name| {
                        let messages = state
                            .folders
                            .get(name)
                            .map(|folder| folder.messages.clone())
                            .unwrap_or_default();
                        (name.clone(), messages)
                    })
                };
                let Some((folder_name, snapshot)) = snapshot else {
                    stream
                        .write_all(format!("{tag} NO no mailbox selected\r\n").as_bytes())
                        .await?;
                    continue;
                };
                match sub.as_str() {
                    "SEARCH" => {
                        // Support ALL and UID n:* (the incremental sync key).
                        let criteria = rest.join(" ");
                        let uids: Vec<u32> = if criteria.eq_ignore_ascii_case("ALL") {
                            snapshot.iter().map(|m| m.uid).collect()
                        } else if let Some(range) = criteria.strip_prefix("UID ") {
                            let known: Vec<u32> = snapshot.iter().map(|m| m.uid).collect();
                            parse_uid_set(range, &known)
                                .into_iter()
                                .filter(|uid| snapshot.iter().any(|m| m.uid == *uid))
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let list = uids
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join(" ");
                        stream
                            .write_all(format!("* SEARCH {list}\r\n").as_bytes())
                            .await?;
                        stream
                            .write_all(format!("{tag} OK SEARCH completed\r\n").as_bytes())
                            .await?;
                    }
                    "FETCH" => {
                        let set = rest.first().copied().unwrap_or("1:*");
                        let query = rest.get(1..).map(|r| r.join(" ")).unwrap_or_default();
                        let known: Vec<u32> = snapshot.iter().map(|m| m.uid).collect();
                        let uids = parse_uid_set(set, &known);
                        for message in &snapshot {
                            if !uids.contains(&message.uid) {
                                continue;
                            }
                            let flags = message.flags.join(" ");
                            let mut items = format!("UID {} FLAGS ({flags})", message.uid);
                            if query.contains("INTERNALDATE") {
                                items.push_str(" INTERNALDATE \"01-Jul-2025 10:00:00 +0000\"");
                            }
                            if query.contains("RFC822.SIZE") {
                                items.push_str(&format!(" RFC822.SIZE {}", message.header.len()));
                            }
                            if query.contains("BODY.PEEK[HEADER]") || query.contains("HEADER") {
                                items.push_str(&format!(
                                    " BODY[HEADER] {{{}}}\r\n{}",
                                    message.header.len(),
                                    message.header
                                ));
                            }
                            stream
                                .write_all(
                                    format!("* {} FETCH ({items})\r\n", message.uid).as_bytes(),
                                )
                                .await?;
                        }
                        stream
                            .write_all(format!("{tag} OK FETCH completed\r\n").as_bytes())
                            .await?;
                    }
                    "STORE" => {
                        // UID STORE <set> +FLAGS (\Seen) — apply to the state.
                        let set = rest.first().copied().unwrap_or("");
                        let known: Vec<u32> = snapshot.iter().map(|m| m.uid).collect();
                        let uids = parse_uid_set(set, &known);
                        let joined = rest.join(" ");
                        let adding = joined.contains("+FLAGS");
                        let flags: Vec<String> = joined
                            .find('(')
                            .and_then(|open| joined.find(')').map(|close| (open, close)))
                            .map(|(open, close)| {
                                joined[open + 1..close]
                                    .split_whitespace()
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if !flags.is_empty() {
                            let mut state = state.lock().unwrap();
                            if let Some(folder) = state.folders.get_mut(&folder_name) {
                                for message in &mut folder.messages {
                                    if uids.contains(&message.uid) {
                                        if adding {
                                            for flag in &flags {
                                                if !message
                                                    .flags
                                                    .iter()
                                                    .any(|f| f.eq_ignore_ascii_case(flag))
                                                {
                                                    message.flags.push(flag.clone());
                                                }
                                            }
                                        } else {
                                            message.flags.retain(|f| {
                                                !flags.iter().any(|x| f.eq_ignore_ascii_case(x))
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        stream
                            .write_all(format!("{tag} OK STORE completed\r\n").as_bytes())
                            .await?;
                    }
                    _ => {
                        stream
                            .write_all(format!("{tag} OK done\r\n").as_bytes())
                            .await?;
                    }
                }
            }
            "LOGOUT" => {
                stream.write_all(b"* BYE bye\r\n").await?;
                stream
                    .write_all(format!("{tag} OK LOGOUT completed\r\n").as_bytes())
                    .await?;
                return Ok(());
            }
            "NOOP" => {
                stream
                    .write_all(format!("{tag} OK NOOP completed\r\n").as_bytes())
                    .await?;
            }
            _ => {
                stream
                    .write_all(format!("{tag} OK done\r\n").as_bytes())
                    .await?;
            }
        }
    }
    Ok(())
}

// --------------------------------------------------------------------- client

fn client() -> Arc<Mailin> {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let paths = Paths::with_root(tempfile::tempdir().expect("temp dir").path());
    let config = Config::default();
    Arc::new(Mailin::with_parts(
        store,
        Arc::new(MemoryCredentials::new()),
        Arc::new(std::sync::RwLock::new(Some(config))),
        Arc::new(paths),
    ))
}

fn account(port: u16) -> Account {
    let mut imap = ServerSettings::imap("127.0.0.1", ADDRESS);
    imap.port = port;
    imap.security = Security::None;
    let mut smtp = ServerSettings::smtp_starttls("127.0.0.1", ADDRESS);
    smtp.port = port;
    smtp.security = Security::None;
    let mut account = Account::new("Ada", ADDRESS, imap, smtp);
    // No IDLE on the fake server: the engine polls, which keeps the test
    // deterministic. Poll fast so the assertions do not wait a minute.
    account.sync.poll_interval_secs = Some(15);
    account
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    condition()
}

fn inbox_id(mailin: &Mailin, account: &Account) -> mailin_core::FolderId {
    try_inbox_id(mailin, account).expect("inbox")
}

/// Like [`inbox_id`] but returns `None` until the folder exists, so polling
/// conditions can use it before the first sync completes.
fn try_inbox_id(mailin: &Mailin, account: &Account) -> Option<mailin_core::FolderId> {
    mailin
        .list_folders(&account.id)
        .ok()?
        .into_iter()
        .find(|folder| folder.role == FolderRole::Inbox)
        .map(|folder| folder.id)
}

/// Number of cached inbox messages, or `None` before the folder exists.
fn inbox_count(mailin: &Mailin, account: &Account) -> Option<usize> {
    let inbox = try_inbox_id(mailin, account)?;
    mailin
        .list_messages(inbox, 0, 100)
        .ok()
        .map(|messages| messages.len())
}

// ---------------------------------------------------------------------- tests

/// The engine discovers folders and populates the inbox from the server.
#[test]
fn engine_syncs_folders_and_headers() {
    let server = FakeServer::start();
    let mailin = client();
    let account = account(server.port);
    mailin
        .save_account(&account, Some(&SecretString::new(PASSWORD.into())))
        .expect("save account");
    let engine = Engine::start(Arc::clone(&mailin)).expect("engine");
    engine.sync_account(account.id);

    let synced = wait_until(Duration::from_secs(10), || {
        mailin
            .list_folders(&account.id)
            .map(|folders| folders.len() >= 2)
            .unwrap_or(false)
            && inbox_count(&mailin, &account) == Some(2)
    });
    assert!(synced, "the engine must discover folders and sync headers");
    let messages = mailin
        .list_messages(inbox_id(&mailin, &account), 0, 100)
        .expect("messages");
    assert!(messages.iter().any(|m| m.subject == "First"));
    assert!(messages.iter().any(|m| m.subject == "Second"));
    drop(engine);
    server.stop();
}

/// A full sync notices messages another client removed from the server.
#[test]
fn full_sync_detects_server_side_deletion() {
    let server = FakeServer::start();
    let mailin = client();
    let account = account(server.port);
    mailin
        .save_account(&account, Some(&SecretString::new(PASSWORD.into())))
        .expect("save account");
    let engine = Engine::start(Arc::clone(&mailin)).expect("engine");
    engine.sync_account(account.id);
    let populated = wait_until(Duration::from_secs(10), || {
        inbox_count(&mailin, &account) == Some(2)
    });
    assert!(populated, "initial sync must populate the inbox");
    let inbox = inbox_id(&mailin, &account);

    // Another client deletes a message on the server.
    server.state.lock().unwrap().remove_message("INBOX", 1);
    // A manual full sync of the folder must drop the local row.
    engine.sync_folder(inbox);
    let removed = wait_until(Duration::from_secs(10), || {
        mailin
            .list_messages(inbox, 0, 100)
            .map(|messages| messages.len() == 1 && messages[0].subject == "Second")
            .unwrap_or(false)
    });
    assert!(
        removed,
        "a full sync must remove messages deleted on the server"
    );
    drop(engine);
    server.stop();
}

/// A changed UIDVALIDITY drops the cached messages and re-syncs from scratch.
#[test]
fn uidvalidity_change_resets_the_folder_cache() {
    let server = FakeServer::start();
    let mailin = client();
    let account = account(server.port);
    mailin
        .save_account(&account, Some(&SecretString::new(PASSWORD.into())))
        .expect("save account");
    let engine = Engine::start(Arc::clone(&mailin)).expect("engine");
    engine.sync_account(account.id);
    assert!(
        wait_until(Duration::from_secs(10), || {
            inbox_count(&mailin, &account) == Some(2)
        }),
        "initial sync"
    );
    let inbox = inbox_id(&mailin, &account);

    // The server recreates the mailbox: new UIDVALIDITY, different messages.
    {
        let mut state = server.state.lock().unwrap();
        state.folders.get_mut("INBOX").unwrap().uid_validity = 99;
        state.folders.get_mut("INBOX").unwrap().messages.clear();
        state.add_message("INBOX", 500, "Recreated");
    }
    engine.sync_folder(inbox);
    let reset = wait_until(Duration::from_secs(10), || {
        mailin
            .list_messages(inbox, 0, 100)
            .map(|messages| {
                messages.len() == 1 && messages[0].subject == "Recreated" && messages[0].uid == 500
            })
            .unwrap_or(false)
    });
    assert!(
        reset,
        "a UIDVALIDITY change must drop stale rows and re-import"
    );
    drop(engine);
    server.stop();
}

/// New messages arriving on the server are picked up by a later sync.
#[test]
fn incremental_sync_imports_new_messages() {
    let server = FakeServer::start();
    let mailin = client();
    let account = account(server.port);
    mailin
        .save_account(&account, Some(&SecretString::new(PASSWORD.into())))
        .expect("save account");
    let engine = Engine::start(Arc::clone(&mailin)).expect("engine");
    engine.sync_account(account.id);
    assert!(
        wait_until(Duration::from_secs(10), || {
            inbox_count(&mailin, &account) == Some(2)
        }),
        "initial sync"
    );
    let inbox = inbox_id(&mailin, &account);

    server
        .state
        .lock()
        .unwrap()
        .add_message("INBOX", 3, "Third");
    engine.sync_folder(inbox);
    let arrived = wait_until(Duration::from_secs(10), || {
        mailin
            .list_messages(inbox, 0, 100)
            .map(|messages| messages.len() == 3)
            .unwrap_or(false)
    });
    assert!(arrived, "a later sync must import newly arrived messages");
    drop(engine);
    server.stop();
}

/// A flag set through the engine is stored locally and sent to the server.
#[test]
fn set_flags_updates_local_and_remote_state() {
    let server = FakeServer::start();
    let mailin = client();
    let account = account(server.port);
    mailin
        .save_account(&account, Some(&SecretString::new(PASSWORD.into())))
        .expect("save account");
    let engine = Engine::start(Arc::clone(&mailin)).expect("engine");
    engine.sync_account(account.id);
    assert!(
        wait_until(Duration::from_secs(10), || {
            inbox_count(&mailin, &account) == Some(2)
        }),
        "initial sync"
    );
    let inbox = inbox_id(&mailin, &account);
    let message = mailin
        .list_messages(inbox, 0, 100)
        .expect("messages")
        .into_iter()
        .find(|m| m.subject == "First")
        .expect("first message");
    assert!(!message.is_seen(), "the message starts unread");

    engine.bulk_set_flags(&[message.id], vec!["\\Seen".to_owned()], Vec::new());
    let seen_locally = wait_until(Duration::from_secs(10), || {
        mailin
            .list_messages(inbox, 0, 100)
            .ok()
            .and_then(|messages| messages.into_iter().find(|m| m.subject == "First"))
            .map(|m| m.is_seen())
            .unwrap_or(false)
    });
    assert!(seen_locally, "the flag must be applied to the local cache");
    let seen_remotely = wait_until(Duration::from_secs(10), || {
        server
            .state
            .lock()
            .unwrap()
            .folders
            .get("INBOX")
            .and_then(|folder| folder.messages.iter().find(|m| m.uid == message.uid))
            .map(|m| m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen")))
            .unwrap_or(false)
    });
    assert!(seen_remotely, "the flag must reach the server");
    drop(engine);
    server.stop();
}
