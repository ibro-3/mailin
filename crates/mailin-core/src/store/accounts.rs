//! Account operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // ---------------------------------------------------------------- accounts

    pub fn upsert_account(&self, account: &Account) -> Result<()> {
        account.validate()?;
        let settings = serde_json::to_string(account)?;
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, settings_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                 email = excluded.email,
                 display_name = excluded.display_name,
                 settings_json = excluded.settings_json",
            params![
                account.id.to_string(),
                account.email,
                account.display_name,
                settings,
                crate::now_unix(),
            ],
        )?;
        Ok(())
    }

    pub fn account(&self, id: &AccountId) -> Result<Option<Account>> {
        let conn = self.lock()?;
        let settings: Option<String> = conn
            .query_row(
                "SELECT settings_json FROM accounts WHERE id = ?1",
                params![id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        settings
            .map(|json| serde_json::from_str(&json).map_err(Error::from))
            .transpose()
    }

    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT settings_json FROM accounts ORDER BY display_name COLLATE NOCASE")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut accounts = Vec::new();
        for row in rows {
            accounts.push(serde_json::from_str(&row?)?);
        }
        Ok(accounts)
    }

    pub fn delete_account(&self, id: &AccountId) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid IN (
                 SELECT m.id FROM messages m
                 JOIN folders f ON f.id = m.folder_id
                 WHERE f.account_id = ?1)",
            params![id.to_string()],
        )?;
        let removed = tx.execute(
            "DELETE FROM accounts WHERE id = ?1",
            params![id.to_string()],
        )?;
        tx.commit()?;
        Ok(removed > 0)
    }
}
