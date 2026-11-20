//! Message operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // ---------------------------------------------------------------- messages

    /// Insert or refresh a single header. Existing bodies and read state are
    /// preserved; UID is only unique inside a folder.
    pub fn upsert_message(&self, message: &NewMessage) -> Result<UpsertedMessage> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let result = upsert_message_in(&tx, message)?;
        tx.commit()?;
        Ok(result)
    }

    /// Batched form used by the sync worker; one transaction for the whole page.
    pub fn upsert_messages(&self, messages: &[NewMessage]) -> Result<Vec<UpsertedMessage>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut results = Vec::with_capacity(messages.len());
        for message in messages {
            results.push(upsert_message_in(&tx, message)?);
        }
        tx.commit()?;
        Ok(results)
    }

    pub fn message(&self, id: MessageId) -> Result<Option<MessageHeader>> {
        let conn = self.lock()?;
        let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages m WHERE m.id = ?1");
        conn.query_row(&sql, params![id.0], map_message)
            .optional()
            .map_err(Error::from)
    }

    pub fn message_by_uid(&self, folder: FolderId, uid: u32) -> Result<Option<MessageHeader>> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages m WHERE m.folder_id = ?1 AND m.uid = ?2"
        );
        conn.query_row(&sql, params![folder.0, uid], map_message)
            .optional()
            .map_err(Error::from)
    }

    /// Find a message in `folder` by its RFC 5322 `Message-ID` header.
    ///
    /// Unlike the local row id or the IMAP UID, the `Message-ID` survives the
    /// move to another folder, so it is the stable identity for messages that
    /// are relocated (e.g. snoozed and later restored).
    pub fn message_by_rfc_id(
        &self,
        folder: FolderId,
        rfc_message_id: &str,
    ) -> Result<Option<MessageHeader>> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages m
             WHERE m.folder_id = ?1 AND m.message_id = ?2
             ORDER BY m.received_at DESC, m.uid DESC
             LIMIT 1"
        );
        conn.query_row(&sql, params![folder.0, rfc_message_id], map_message)
            .optional()
            .map_err(Error::from)
    }

    pub fn list_messages(
        &self,
        folder: FolderId,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<MessageHeader>> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages m
             WHERE m.folder_id = ?1
             ORDER BY m.received_at DESC, m.uid DESC
             LIMIT ?2 OFFSET ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![folder.0, i64::from(limit), i64::from(offset)],
            map_message,
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub fn count_messages(&self, folder: FolderId) -> Result<u32> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE folder_id = ?1",
            params![folder.0],
            |row| row.get(0),
        )?;
        Ok(count as u32)
    }

    /// UIDs currently cached for a folder, used to compute incremental ranges
    /// and to detect messages that disappeared from the server.
    pub fn message_uids(&self, folder: FolderId) -> Result<std::collections::HashSet<u32>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT uid FROM messages WHERE folder_id = ?1")?;
        let rows = stmt.query_map(params![folder.0], |row| row.get::<_, u32>(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Error::from)
    }

    /// Remove every cached message of a folder, for example after its
    /// UIDVALIDITY changed and the old UIDs became meaningless.
    pub fn clear_folder_messages(&self, folder: FolderId) -> Result<u32> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid IN (
                 SELECT id FROM messages WHERE folder_id = ?1)",
            params![folder.0],
        )?;
        let removed = tx.execute(
            "DELETE FROM messages WHERE folder_id = ?1",
            params![folder.0],
        )?;
        tx.commit()?;
        Ok(removed as u32)
    }

    /// Delete cached messages older than `cutoff` (unix seconds) for
    /// `account`, along with their bodies, attachments and search index rows
    /// (all removed via cascade or explicitly). The per-folder prune
    /// watermark is bumped to the highest discarded UID so the sync never
    /// re-imports the pruned messages. Returns the folders that lost rows.
    /// Server mail is never touched.
    pub fn prune_messages_older_than(
        &self,
        account: &AccountId,
        cutoff: i64,
    ) -> Result<Vec<FolderId>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let folder_ids: Vec<i64> = tx
            .prepare("SELECT id FROM folders WHERE account_id = ?1")?
            .query_map(params![account.to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut affected = Vec::new();
        for folder_id in folder_ids {
            // Record the exact UIDs being discarded. A MAX(uid) watermark
            // would assume UIDs and dates rise together; an old-dated message
            // APPENDed with a high UID would then hide newer low-UID messages
            // from re-import forever.
            let pruned: Vec<i64> = tx
                .prepare("SELECT uid FROM messages WHERE folder_id = ?1 AND received_at < ?2")?
                .query_map(params![folder_id, cutoff], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            tx.execute(
                "DELETE FROM messages_fts WHERE rowid IN (
                     SELECT id FROM messages WHERE folder_id = ?1 AND received_at < ?2)",
                params![folder_id, cutoff],
            )?;
            let removed = tx.execute(
                "DELETE FROM messages WHERE folder_id = ?1 AND received_at < ?2",
                params![folder_id, cutoff],
            )?;
            if removed > 0 {
                for uid in pruned {
                    tx.execute(
                        "INSERT OR IGNORE INTO pruned_uids (folder_id, uid) VALUES (?1, ?2)",
                        params![folder_id, uid],
                    )?;
                }
                affected.push(FolderId(folder_id));
            }
        }
        tx.commit()?;
        Ok(affected)
    }

    /// The exact UIDs the retention pass discarded in `folder`. Sync never
    /// re-imports these, so a full re-scan does not resurrect messages the
    /// user's retention setting discarded.
    pub fn pruned_uids(&self, folder: FolderId) -> Result<std::collections::HashSet<u32>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT uid FROM pruned_uids WHERE folder_id = ?1")?;
        let rows = stmt.query_map(params![folder.0], |row| row.get::<_, i64>(0))?;
        let mut uids = std::collections::HashSet::new();
        for row in rows {
            let uid = row?;
            if let Ok(uid) = u32::try_from(uid) {
                uids.insert(uid);
            }
        }
        Ok(uids)
    }

    /// Forget the retention exclusions for `folder` (its UIDVALIDITY changed
    /// and UIDs got renumbered, so the old pruned set is meaningless).
    pub fn reset_prune_watermark(&self, folder: FolderId) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE folders SET prune_watermark = 0 WHERE id = ?1",
            params![folder.0],
        )?;
        conn.execute(
            "DELETE FROM pruned_uids WHERE folder_id = ?1",
            params![folder.0],
        )?;
        Ok(())
    }

    /// Mark a folder as needing a full resync by clearing its last_synced_at timestamp.
    pub fn refresh_folder(&self, folder: FolderId) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE folders SET last_synced_at = NULL WHERE id = ?1",
            params![folder.0],
        )?;
        Ok(())
    }

    /// Apply flag updates for many messages in one transaction. UIDs that are
    /// no longer cached are ignored.
    pub fn set_flags_many(&self, folder: FolderId, updates: &[(u32, Vec<String>)]) -> Result<u32> {
        if updates.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut changed = 0u32;
        {
            let mut stmt =
                tx.prepare("UPDATE messages SET flags = ?3 WHERE folder_id = ?1 AND uid = ?2")?;
            for (uid, flags) in updates {
                changed += stmt.execute(params![folder.0, uid, flags.join(" ")])? as u32;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn set_flags(&self, folder: FolderId, uid: u32, flags: &[String]) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE messages SET flags = ?3 WHERE folder_id = ?1 AND uid = ?2",
            params![folder.0, uid, flags.join(" ")],
        )?;
        Ok(changed > 0)
    }

    /// Store the parsed body and index its plain text. `snippet` is only used
    /// when the header does not have one yet.
    pub fn set_body(
        &self,
        id: MessageId,
        text_plain: Option<&str>,
        html: Option<&str>,
        snippet: Option<&str>,
    ) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM messages WHERE id = ?1",
                params![id.0],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO bodies (message_id, text_plain, html, fetched_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(message_id) DO UPDATE SET
                 text_plain = COALESCE(excluded.text_plain, bodies.text_plain),
                 html = COALESCE(excluded.html, bodies.html),
                 fetched_at = excluded.fetched_at",
            params![id.0, text_plain, html, crate::now_unix()],
        )?;
        tx.execute(
            "UPDATE messages SET body_state = 1, snippet = COALESCE(?2, snippet) WHERE id = ?1",
            params![id.0, snippet],
        )?;
        let updated = tx.execute(
            "UPDATE messages_fts SET body = ?2 WHERE rowid = ?1",
            params![id.0, text_plain],
        )?;
        if updated == 0 {
            insert_fts_from_message(&tx, id)?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn body(&self, id: MessageId) -> Result<Option<(Option<String>, Option<String>)>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT text_plain, html FROM bodies WHERE message_id = ?1",
            params![id.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(Error::from)
    }

    pub fn delete_message(&self, folder: FolderId, uid: u32) -> Result<Option<MessageId>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let id: Option<i64> = tx
            .query_row(
                "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                params![folder.0, uid],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(None);
        };
        tx.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
        tx.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(Some(MessageId(id)))
    }

    /// Remove one cached message by its local id. Used after the server has
    /// moved or permanently deleted it.
    pub fn delete_message_by_id(&self, id: MessageId) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id.0])?;
        let removed = tx.execute("DELETE FROM messages WHERE id = ?1", params![id.0])?;
        tx.commit()?;
        Ok(removed > 0)
    }
}
