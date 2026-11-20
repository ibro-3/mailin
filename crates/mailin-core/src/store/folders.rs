//! Folder operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // ----------------------------------------------------------------- folders

    pub fn upsert_folder(&self, folder: &FolderUpsert) -> Result<FolderId> {
        let conn = self.lock()?;
        let id = conn.query_row(
            "INSERT INTO folders
                 (account_id, name, delimiter, role, uid_validity, uid_next, highest_modseq, last_synced_at, subscribed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(account_id, name) DO UPDATE SET
                 delimiter = excluded.delimiter,
                 role = excluded.role,
                 uid_validity = COALESCE(excluded.uid_validity, folders.uid_validity),
                 uid_next = COALESCE(excluded.uid_next, folders.uid_next),
                 highest_modseq = COALESCE(excluded.highest_modseq, folders.highest_modseq),
                 last_synced_at = COALESCE(excluded.last_synced_at, folders.last_synced_at)
             RETURNING id",
            params![
                folder.account_id.to_string(),
                folder.name,
                folder.delimiter,
                folder.role.as_str(),
                folder.state.uid_validity,
                folder.state.uid_next,
                modseq_to_sql(folder.state.highest_modseq),
                folder.state.last_synced_at,
                folder.subscribed,
            ],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(FolderId(id))
    }

    pub fn set_folder_subscribed(&self, id: FolderId, subscribed: bool) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE folders SET subscribed = ?2 WHERE id = ?1",
            params![id.0, subscribed],
        )?;
        Ok(())
    }

    pub fn list_folders(&self, account: &AccountId) -> Result<Vec<Folder>> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {FOLDER_COLUMNS} FROM folders f
             WHERE f.account_id = ?1
             ORDER BY CASE f.role
                 WHEN 'inbox' THEN 0 WHEN 'drafts' THEN 1 WHEN 'sent' THEN 2
                 WHEN 'archive' THEN 3 WHEN 'junk' THEN 4 WHEN 'trash' THEN 5
                 ELSE 6 END, f.name COLLATE NOCASE"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![account.to_string()], map_folder)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub fn folder(&self, id: FolderId) -> Result<Option<Folder>> {
        let conn = self.lock()?;
        let sql = format!("SELECT {FOLDER_COLUMNS} FROM folders f WHERE f.id = ?1");
        conn.query_row(&sql, params![id.0], map_folder)
            .optional()
            .map_err(Error::from)
    }

    pub fn folder_by_name(&self, account: &AccountId, name: &str) -> Result<Option<Folder>> {
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {FOLDER_COLUMNS} FROM folders f WHERE f.account_id = ?1 AND f.name = ?2"
        );
        conn.query_row(&sql, params![account.to_string(), name], map_folder)
            .optional()
            .map_err(Error::from)
    }

    pub fn set_folder_sync_state(&self, id: FolderId, state: &FolderSyncState) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE folders SET
                 uid_validity = ?2, uid_next = ?3, highest_modseq = ?4, last_synced_at = ?5
             WHERE id = ?1",
            params![
                id.0,
                state.uid_validity,
                state.uid_next,
                modseq_to_sql(state.highest_modseq),
                state.last_synced_at,
            ],
        )?;
        Ok(())
    }

    /// Remove folders that the server no longer reports. An empty `keep` list
    /// is treated as "no information" and deletes nothing.
    pub fn prune_folders(&self, account: &AccountId, keep: &[String]) -> Result<Vec<FolderId>> {
        if keep.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut stale = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT id, name FROM folders WHERE account_id = ?1")?;
            let rows = stmt.query_map(params![account.to_string()], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, name) = row?;
                if !keep.iter().any(|kept| kept == &name) {
                    stale.push(FolderId(id));
                }
            }
        }
        for folder in &stale {
            delete_folder_in(&tx, *folder)?;
        }
        tx.commit()?;
        Ok(stale)
    }

    pub fn delete_folder(&self, id: FolderId) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let removed = delete_folder_in(&tx, id)?;
        tx.commit()?;
        Ok(removed)
    }
}
