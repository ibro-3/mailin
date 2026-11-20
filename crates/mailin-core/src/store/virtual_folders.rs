//! Virtual-folder operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- virtual folders

    /// Create or update a virtual folder.
    pub fn upsert_virtual_folder(
        &self,
        account: &AccountId,
        name: &str,
        kind: VirtualFolderKind,
        query_json: &str,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let id: i64 = conn.query_row(
            "INSERT INTO virtual_folders (account_id, name, kind, query_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, name) DO UPDATE SET
                 kind = excluded.kind,
                 query_json = excluded.query_json
             RETURNING id",
            params![account.to_string(), name, kind as i64, query_json, now],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// List all virtual folders for an account.
    pub fn list_virtual_folders(&self, account: &AccountId) -> Result<Vec<VirtualFolder>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, account_id, name, kind, query_json, created_at
             FROM virtual_folders
             WHERE account_id = ?1
             ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![account.to_string()], |row| {
            Ok(VirtualFolder {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                name: row.get(2)?,
                kind: match row.get::<_, i64>(3)? {
                    0 => VirtualFolderKind::UnifiedInbox,
                    1 => VirtualFolderKind::Starred,
                    _ => VirtualFolderKind::AllMail,
                },
                query_json: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Delete a virtual folder by name for an account.
    pub fn delete_virtual_folder(&self, account: &AccountId, name: &str) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "DELETE FROM virtual_folders WHERE account_id = ?1 AND name = ?2",
            params![account.to_string(), name],
        )? > 0)
    }

    /// Get messages for a virtual folder (unified inbox, etc.)
    /// Returns (MessageHeader, FolderId, AccountId) tuples for cross-account display.
    pub fn list_messages_virtual(
        &self,
        kind: VirtualFolderKind,
        account_filter: &[AccountId],
        limit: u32,
        offset: u32,
    ) -> Result<Vec<(MessageHeader, FolderId, AccountId)>> {
        if kind == VirtualFolderKind::Starred {
            return self.list_flagged_messages(account_filter, limit, offset);
        }

        // An empty account filter would generate `IN ()`, which is a syntax
        // error. There is nothing to show in that case.
        if account_filter.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.lock()?;

        let folder_roles = match kind {
            VirtualFolderKind::UnifiedInbox => "'inbox'",
            VirtualFolderKind::AllMail => "'inbox','sent','archive','drafts'",
            _ => "'inbox'", // Should not happen, Starred handled above
        };

        // Numbered placeholders: ?1..?n are the accounts, then LIMIT/OFFSET.
        // SQLite numbers a bare `?` as 1, which would collide with `?1`.
        let account_placeholders = (1..=account_filter.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let limit_idx = account_filter.len() + 1;
        let offset_idx = account_filter.len() + 2;

        let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(offset_idx);
        for acc in account_filter {
            params.push(Box::new(acc.to_string()));
        }
        params.push(Box::new(limit as i64));
        params.push(Box::new(offset as i64));

        let sql = format!(
            "SELECT {MESSAGE_COLUMNS}, f.id as folder_id, f.account_id
             FROM messages m
             JOIN folders f ON f.id = m.folder_id
             WHERE f.role IN ({folder_roles}) AND f.account_id IN ({account_placeholders})
             ORDER BY m.received_at DESC, m.uid DESC
             LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
        );

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
            |row| {
                let flags: String = row.get(17)?;
                // MESSAGE_COLUMNS is 20 columns (0..=19); the two appended
                // columns are f.id at 20 and f.account_id at 21.
                let folder_id: i64 = row.get(20)?;
                let account_id_str: String = row.get(21)?;
                Ok((
                    MessageHeader {
                        id: MessageId(row.get(0)?),
                        folder_id: FolderId(row.get(1)?),
                        uid: row.get(2)?,
                        message_id: row.get(3)?,
                        thread_key: row.get(4)?,
                        thread_root_key: row.get(5)?,
                        thread_reply_count: row.get(6)?,
                        thread_depth: 0, // computed at read time if needed
                        subject: row.get(8)?,
                        from_name: row.get(9)?,
                        from_addr: row.get(10)?,
                        to_addrs: row.get(11)?,
                        cc_addrs: row.get(12)?,
                        sent_at: row.get(13)?,
                        received_at: row.get(14)?,
                        snippet: row.get(15)?,
                        size: row.get(16)?,
                        flags: flags.split_whitespace().map(str::to_owned).collect(),
                        has_attachments: row.get::<_, i64>(18)? != 0,
                        body_fetched: row.get::<_, i64>(19)? != 0,
                    },
                    FolderId(folder_id),
                    AccountId::parse(&account_id_str).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            17,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                ))
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// List messages that have the \Flagged flag (starred messages) across all folders.
    fn list_flagged_messages(
        &self,
        account_filter: &[AccountId],
        limit: u32,
        offset: u32,
    ) -> Result<Vec<(MessageHeader, FolderId, AccountId)>> {
        // An empty account filter would generate `IN ()`, a syntax error.
        if account_filter.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.lock()?;

        let account_placeholders = (1..=account_filter.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let limit_idx = account_filter.len() + 1;
        let offset_idx = account_filter.len() + 2;

        let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(offset_idx);
        for acc in account_filter {
            params.push(Box::new(acc.to_string()));
        }
        params.push(Box::new(limit as i64));
        params.push(Box::new(offset as i64));

        let sql = format!(
            "SELECT {MESSAGE_COLUMNS}, f.id as folder_id, f.account_id
             FROM messages m
             JOIN folders f ON f.id = m.folder_id
             WHERE instr(' ' || m.flags || ' ', ' \\Flagged ') > 0
               AND f.account_id IN ({account_placeholders})
             ORDER BY m.received_at DESC, m.uid DESC
             LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
        );

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
            |row| {
                let flags: String = row.get(17)?;
                // MESSAGE_COLUMNS is 20 columns (0..=19); appended columns are
                // f.id at 20 and f.account_id at 21.
                let folder_id: i64 = row.get(20)?;
                let account_id_str: String = row.get(21)?;
                Ok((
                    MessageHeader {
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
                        flags: flags.split_whitespace().map(str::to_owned).collect(),
                        has_attachments: row.get::<_, i64>(18)? != 0,
                        body_fetched: row.get::<_, i64>(19)? != 0,
                    },
                    FolderId(folder_id),
                    AccountId::parse(&account_id_str).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            17,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                ))
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Count unread messages for a virtual folder.
    pub fn count_unread_virtual(
        &self,
        kind: VirtualFolderKind,
        account_filter: &[AccountId],
    ) -> Result<u32> {
        // An empty account filter would generate `IN ()`, a syntax error.
        if account_filter.is_empty() {
            return Ok(0);
        }

        let conn = self.lock()?;

        let account_placeholders = account_filter
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![];
        for acc in account_filter {
            params.push(Box::new(acc.to_string()));
        }

        let sql = match kind {
            VirtualFolderKind::Starred => {
                format!(
                    "SELECT COUNT(*)
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     WHERE instr(' ' || m.flags || ' ', ' \\Flagged ') > 0
                       AND f.account_id IN ({})
                       AND instr(' ' || m.flags || ' ', ' \\Seen ') = 0",
                    account_placeholders
                )
            }
            _ => {
                let folder_roles = match kind {
                    VirtualFolderKind::UnifiedInbox => "'inbox'",
                    VirtualFolderKind::AllMail => "'inbox','sent','archive','drafts'",
                    _ => "'inbox'",
                };
                format!(
                    "SELECT COUNT(*)
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     WHERE f.role IN ({}) AND f.account_id IN ({})
                     AND instr(' ' || m.flags || ' ', ' \\Seen ') = 0",
                    folder_roles, account_placeholders
                )
            }
        };

        let count: i64 = conn.query_row(
            &sql,
            rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
            |row| row.get(0),
        )?;
        Ok(count as u32)
    }
}
