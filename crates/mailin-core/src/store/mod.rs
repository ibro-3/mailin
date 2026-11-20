//! Local SQLite cache: accounts, folders, message headers, bodies,
//! attachments, the outbox and the full text index.
//!
//! A single connection behind a mutex keeps the writer story simple: SQLite in
//! WAL mode allows concurrent readers, and the core's network workers batch
//! their writes. If profiling shows contention we can add a read pool without
//! changing this module's API.

mod migrations;

use std::collections::HashMap;
#[cfg(unix)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::account::{Account, AccountId};
use crate::error::{Error, Result};
use crate::model::{
    AttachmentData, AttachmentMeta, Calendar, CalendarEvent, Contact, Folder, FolderId, FolderRole,
    FolderSyncState, MessageHeader, MessageId, NewMessage, OutboxEntry, OutboxState, PgpKey,
    Plugin, Rule, ScheduledAction, Template, UpsertedMessage, VirtualFolder, VirtualFolderKind,
};

pub use migrations::SCHEMA_VERSION;

const MESSAGE_COLUMNS: &str = "m.id, m.folder_id, m.uid, m.message_id, m.thread_key, m.thread_root_key, m.thread_reply_count, m.refs, m.subject, \
     m.from_name, m.from_addr, m.to_addrs, m.cc_addrs, m.sent_at, m.received_at, m.snippet, \
     m.size, m.flags, m.has_attachments, m.body_state";

const FOLDER_COLUMNS: &str = "f.id, f.account_id, f.name, f.delimiter, f.role, f.uid_validity, \
     f.uid_next, f.highest_modseq, f.last_synced_at, f.subscribed, \
     (SELECT COUNT(*) FROM messages m WHERE m.folder_id = f.id), \
     (SELECT COUNT(*) FROM messages m WHERE m.folder_id = f.id \
        AND instr(' ' || m.flags || ' ', ' \\Seen ') = 0)";

/// Fields needed to create or refresh a folder row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderUpsert {
    pub account_id: AccountId,
    pub name: String,
    pub delimiter: String,
    pub role: FolderRole,
    pub state: FolderSyncState,
    /// Preserved on conflict by default; set explicitly via `set_folder_subscribed`.
    pub subscribed: bool,
}

impl FolderUpsert {
    pub fn new(account_id: AccountId, name: impl Into<String>) -> Self {
        Self {
            account_id,
            name: name.into(),
            delimiter: "/".to_owned(),
            role: FolderRole::Other,
            state: FolderSyncState::default(),
            subscribed: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    db_path: PathBuf,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)?;
            // Restrict what we just created; a pre-existing user directory
            // is left alone.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let conn = Connection::open(path)?;
        // Fail fast on a damaged cache file instead of migrating or reading
        // a broken database. The front-ends turn this error into the
        // recovery dialog; resetting moves the file aside, never deletes it.
        match conn.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0)) {
            Ok(result) if result == "ok" => {}
            Ok(result) => return Err(Error::DatabaseCorrupt(result)),
            Err(error) => return Err(Error::DatabaseCorrupt(error.to_string())),
        }
        // D1: snapshot the database before touching it with a migration.
        migrations::backup_before_migrate(&conn, path);
        let mut conn = conn;
        Self::configure(&mut conn)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
                Ok(()) => {}
                Err(error) => tracing::warn!(
                    %error,
                    path = %path.display(),
                    "could not restrict database permissions"
                ),
            }
            // WAL/SHM sidecars carry cached message data too.
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = path.as_os_str().to_owned();
                sidecar.push(suffix);
                match fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o600)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => tracing::warn!(
                        %error,
                        path = ?sidecar,
                        "could not restrict database sidecar permissions"
                    ),
                }
            }
        }
        let db_path = path.to_path_buf();
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path,
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        Self::configure(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: PathBuf::from(":memory:"),
        })
    }

    /// Get the database file path.
    pub fn path(&self) -> &Path {
        &self.db_path
    }

    /// Get the data directory (parent of the database file).
    pub fn data_dir(&self) -> PathBuf {
        self.db_path.parent().unwrap_or(&self.db_path).to_path_buf()
    }

    fn configure(conn: &mut Connection) -> Result<()> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )?;
        Self::migrate(conn)?;
        Ok(())
    }

    fn migrate(conn: &mut Connection) -> Result<()> {
        let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        for (version, sql) in migrations::MIGRATIONS {
            if *version <= current {
                continue;
            }
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;
            tracing::debug!(version, "applied database migration");
        }
        Ok(())
    }

    /// Schema version currently stored in the database file.
    pub fn schema_version(&self) -> Result<i64> {
        let conn = self.lock()?;
        Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| Error::LockPoisoned)
    }
}

mod accounts;
mod attachments;
mod calendars;
mod contacts;
mod events;
mod folders;
mod messages;
mod outbox;
mod pgp_keys;
mod pgp_mime;
mod plugins;
mod rules;
mod scheduled;
mod search;
mod templates;
mod threading;
mod virtual_folders;

// -------------------------------------------------------------------- helpers
fn modseq_to_sql(value: Option<u64>) -> Option<i64> {
    value.map(|v| v.min(i64::MAX as u64) as i64)
}

fn modseq_from_sql(value: i64) -> u64 {
    value.max(0) as u64
}

fn delete_folder_in(tx: &Transaction<'_>, folder: FolderId) -> Result<bool> {
    tx.execute(
        "DELETE FROM messages_fts WHERE rowid IN (
             SELECT id FROM messages WHERE folder_id = ?1)",
        params![folder.0],
    )?;
    let removed = tx.execute("DELETE FROM folders WHERE id = ?1", params![folder.0])?;
    Ok(removed > 0)
}

fn upsert_message_in(tx: &Transaction<'_>, message: &NewMessage) -> Result<UpsertedMessage> {
    let folder_exists: Option<i64> = tx
        .query_row(
            "SELECT id FROM folders WHERE id = ?1",
            params![message.folder_id.0],
            |row| row.get(0),
        )
        .optional()?;
    if folder_exists.is_none() {
        return Err(Error::FolderNotFound(message.folder_id.0));
    }

    let flags = message.flags.join(" ");
    let thread_root_key = message
        .thread_root_key
        .as_ref()
        .or(message.thread_key.as_ref())
        .or(message.message_id.as_ref());
    let existing: Option<i64> = tx
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
            params![message.folder_id.0, message.uid],
            |row| row.get(0),
        )
        .optional()?;

    let (id, created) = match existing {
        Some(id) => {
            tx.execute(
                "UPDATE messages SET
                     message_id = ?2, thread_key = ?3, thread_root_key = ?4, refs = ?5,
                     subject = ?6, from_name = ?7, from_addr = ?8, to_addrs = ?9, cc_addrs = ?10,
                     sent_at = ?11, received_at = ?12, size = ?13, flags = ?14, has_attachments = ?15,
                     snippet = COALESCE(?16, snippet)
                 WHERE id = ?1",
                params![
                    id,
                    message.message_id,
                    message.thread_key,
                    thread_root_key,
                    message.references,
                    message.subject,
                    message.from_name,
                    message.from_addr,
                    message.to_addrs,
                    message.cc_addrs,
                    message.sent_at,
                    message.received_at,
                    message.size,
                    flags,
                    i64::from(message.has_attachments),
                    message.snippet,
                ],
            )?;
            (id, false)
        }
        None => {
            tx.execute(
                "INSERT INTO messages
                     (folder_id, uid, message_id, thread_key, thread_root_key, refs, subject, from_name, from_addr,
                      to_addrs, cc_addrs, sent_at, received_at, snippet, size, flags, has_attachments)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    message.folder_id.0,
                    message.uid,
                    message.message_id,
                    message.thread_key,
                    thread_root_key,
                    message.references,
                    message.subject,
                    message.from_name,
                    message.from_addr,
                    message.to_addrs,
                    message.cc_addrs,
                    message.sent_at,
                    message.received_at,
                    message.snippet,
                    message.size,
                    flags,
                    i64::from(message.has_attachments),
                ],
            )?;
            (tx.last_insert_rowid(), true)
        }
    };

    upsert_fts_headers(tx, MessageId(id), message)?;
    Ok(UpsertedMessage {
        id: MessageId(id),
        created,
    })
}

fn upsert_fts_headers(tx: &Transaction<'_>, id: MessageId, message: &NewMessage) -> Result<()> {
    let updated = tx.execute(
        "UPDATE messages_fts
         SET subject = ?2, from_name = ?3, from_addr = ?4, to_addrs = ?5
         WHERE rowid = ?1",
        params![
            id.0,
            message.subject,
            message.from_name,
            message.from_addr,
            message.to_addrs,
        ],
    )?;
    if updated == 0 {
        tx.execute(
            "INSERT INTO messages_fts (rowid, subject, from_name, from_addr, to_addrs, body)
             VALUES (?1, ?2, ?3, ?4, ?5, '')",
            params![
                id.0,
                message.subject,
                message.from_name,
                message.from_addr,
                message.to_addrs,
            ],
        )?;
    }
    Ok(())
}

/// Rebuild an FTS row from the message table, used when a body arrives for a
/// message whose index row was lost.
fn insert_fts_from_message(tx: &Transaction<'_>, id: MessageId) -> Result<()> {
    tx.execute(
        "INSERT INTO messages_fts (rowid, subject, from_name, from_addr, to_addrs, body)
         SELECT m.id, m.subject, m.from_name, m.from_addr, m.to_addrs, ''
         FROM messages m WHERE m.id = ?1",
        params![id.0],
    )?;
    Ok(())
}

fn map_message(row: &Row<'_>) -> rusqlite::Result<MessageHeader> {
    let flags: String = row.get(17)?;
    Ok(MessageHeader {
        id: MessageId(row.get(0)?),
        folder_id: FolderId(row.get(1)?),
        uid: row.get(2)?,
        message_id: row.get(3)?,
        thread_key: row.get(4)?,
        thread_root_key: row.get(5)?,
        thread_reply_count: row.get(6)?,
        thread_depth: 0,
        subject: row.get(8)?,
        from_name: row.get(9)?,
        from_addr: row.get(10)?,
        to_addrs: row.get(11)?,
        cc_addrs: row.get(12)?,
        sent_at: row.get(13)?,
        received_at: row.get(14)?,
        snippet: row.get(15)?,
        size: row.get(16)?,
        flags: flags
            .split_whitespace()
            .map(std::string::ToString::to_string)
            .collect(),
        has_attachments: row.get::<_, i64>(18)? != 0,
        body_fetched: row.get::<_, i64>(19)? != 0,
    })
}

fn map_folder(row: &Row<'_>) -> rusqlite::Result<Folder> {
    let role: String = row.get(4)?;
    Ok(Folder {
        id: FolderId(row.get(0)?),
        account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
        })?,
        name: row.get(2)?,
        delimiter: row.get(3)?,
        role: role.parse().unwrap_or_default(),
        uid_validity: row.get(5)?,
        uid_next: row.get(6)?,
        highest_modseq: row.get::<_, Option<i64>>(7)?.map(modseq_from_sql),
        last_synced_at: row.get(8)?,
        subscribed: row.get::<_, i64>(9)? != 0,
        message_count: row.get::<_, i64>(10)? as u32,
        unread_count: row.get::<_, i64>(11)? as u32,
    })
}

fn map_outbox(row: &Row<'_>) -> rusqlite::Result<OutboxEntry> {
    let state: String = row.get(4)?;
    Ok(OutboxEntry {
        id: row.get(0)?,
        account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
        })?,
        raw: row.get(2)?,
        envelope_json: row.get(3)?,
        state: OutboxState::from_store(&state),
        attempts: row.get(5)?,
        last_error: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

/// Type-aware comparison between a JSON payload value and a candidate string.
/// Numbers and booleans are compared by their textual representation, so
/// `message_id: 123` matches a candidate of `"123"` while `as_str()` alone
/// would never match a non-string JSON value.
fn json_value_equals(value: &serde_json::Value, candidate: &str) -> bool {
    match value {
        serde_json::Value::String(s) => s == candidate,
        serde_json::Value::Number(number) => number.to_string() == candidate,
        serde_json::Value::Bool(boolean) => boolean.to_string() == candidate,
        _ => false,
    }
}

/// Turn user input into a safe FTS5 query: every term becomes a quoted prefix
/// term joined with AND. Returns `None` when nothing searchable is left.
fn fts_query(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split_whitespace()
        .map(|term| {
            term.chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '@' | '.' | '-' | '_' | '+'))
                .collect::<String>()
        })
        .filter(|term| !term.is_empty())
        .take(8)
        .collect();
    if terms.is_empty() {
        return None;
    }
    Some(
        terms
            .iter()
            .map(|term| format!("\"{term}\"*"))
            .collect::<Vec<_>>()
            .join(" AND "),
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_query_quotes_and_prefixes_terms() {
        assert_eq!(
            fts_query("hello world"),
            Some("\"hello\"* AND \"world\"*".into())
        );
        assert_eq!(fts_query("  "), None);
        assert_eq!(fts_query("!!!"), None);
        assert_eq!(fts_query("a\"b"), Some("\"ab\"*".into()));
        assert_eq!(
            fts_query("ada@example.com"),
            Some("\"ada@example.com\"*".into())
        );
    }

    #[test]
    fn fts_query_limits_terms() {
        let query = fts_query("a b c d e f g h i j").expect("query");
        assert_eq!(query.matches(" AND ").count(), 7);
    }
}
