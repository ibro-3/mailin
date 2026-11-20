//! Threading operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // ---------------------------------------------------------------- threading

    /// Get thread roots for a folder (conversation view).
    /// Returns root messages with their reply count.
    pub fn get_thread_roots(&self, folder: FolderId, limit: u32) -> Result<Vec<MessageHeader>> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS}
             FROM messages m
             WHERE m.folder_id = ?1 AND (m.thread_root_key = m.message_id OR m.thread_root_key IS NULL)
             ORDER BY m.received_at DESC, m.uid DESC
             LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![folder.0, i64::from(limit)], map_message)?;
        let mut roots: Vec<MessageHeader> = rows.collect::<rusqlite::Result<Vec<_>>>()?;

        // One grouped query for all reply counts instead of two queries per
        // root (the old N+1 ran hundreds of queries under the store mutex on
        // a 200-root page). Roots are depth 0 by definition, so no per-root
        // depth computation is needed here.
        let mut counts: HashMap<String, u32> = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT thread_root_key, COUNT(*) FROM messages
                 WHERE folder_id = ?1 AND thread_root_key IS NOT NULL
                   AND (message_id IS NULL OR message_id != thread_root_key)
                 GROUP BY thread_root_key",
            )?;
            let rows = stmt.query_map(params![folder.0], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (key, count) = row?;
                counts.insert(key, count as u32);
            }
        }
        for root in &mut roots {
            let root_key = root.thread_root_key.as_ref().or(root.message_id.as_ref());
            if let Some(key) = root_key {
                root.thread_reply_count = counts.get(key).copied().unwrap_or(0);
            }
        }

        Ok(roots)
    }

    /// Get all replies for a thread root, ordered by date.
    pub fn list_thread_replies(&self, thread_root_key: &str) -> Result<Vec<MessageHeader>> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS}
             FROM messages m
             WHERE thread_root_key = ?1
               AND (m.message_id IS NULL OR m.message_id != ?1)
             ORDER BY m.received_at ASC, m.uid ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![thread_root_key], map_message)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }
}
