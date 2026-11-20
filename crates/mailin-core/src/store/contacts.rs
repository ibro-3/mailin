//! Contact operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- contacts

    /// Insert or update a contact for an account.
    /// Increments times_seen and updates last_used_at.
    /// Preserves existing display_name if new one is empty.
    pub fn upsert_contact(
        &self,
        account: &AccountId,
        email: &str,
        display_name: &str,
        manual: bool,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let id: i64 = conn.query_row(
            "INSERT INTO contacts (account_id, email, display_name, last_used_at, times_seen, manual)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)
             ON CONFLICT(account_id, email) DO UPDATE SET
                 display_name = CASE 
                     WHEN contacts.display_name = '' OR contacts.display_name IS NULL 
                     THEN excluded.display_name 
                     ELSE contacts.display_name 
                 END,
                 last_used_at = excluded.last_used_at,
                 times_seen = contacts.times_seen + 1,
                 manual = contacts.manual | excluded.manual
             RETURNING id",
            params![account.to_string(), email, display_name, now, manual as i64],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// List all contacts for an account, ordered by times_seen DESC, last_used_at DESC.
    pub fn list_contacts(&self, account: &AccountId) -> Result<Vec<Contact>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, account_id, email, display_name, last_used_at, times_seen, manual
             FROM contacts
             WHERE account_id = ?1
             ORDER BY times_seen DESC, last_used_at DESC NULLS LAST",
        )?;
        let rows = stmt.query_map(params![account.to_string()], |row| {
            Ok(Contact {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                email: row.get(2)?,
                display_name: row.get(3)?,
                last_used_at: row.get(4)?,
                times_seen: row.get(5)?,
                manual: row.get::<_, i64>(6)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Search contacts by prefix match on email or display_name.
    /// Results ordered by times_seen DESC, last_used_at DESC.
    pub fn search_contacts(
        &self,
        account: &AccountId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Contact>> {
        let conn = self.lock()?;
        let pattern = format!("%{}%", query.to_lowercase());
        let mut stmt = conn.prepare(
            "SELECT id, account_id, email, display_name, last_used_at, times_seen, manual
             FROM contacts
             WHERE account_id = ?1 AND (lower(email) LIKE ?2 OR lower(display_name) LIKE ?2)
             ORDER BY times_seen DESC, last_used_at DESC NULLS LAST
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![account.to_string(), pattern, limit as i64], |row| {
            Ok(Contact {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                email: row.get(2)?,
                display_name: row.get(3)?,
                last_used_at: row.get(4)?,
                times_seen: row.get(5)?,
                manual: row.get::<_, i64>(6)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Delete a contact by email for an account.
    pub fn delete_contact(&self, account: &AccountId, email: &str) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "DELETE FROM contacts WHERE account_id = ?1 AND email = ?2",
            params![account.to_string(), email],
        )? > 0)
    }
}
