//! Calendar operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- calendars

    /// Create or update a calendar.
    pub fn upsert_calendar(
        &self,
        account: &AccountId,
        href: &str,
        display_name: &str,
        color: Option<&str>,
        ctag: Option<&str>,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let id: i64 = conn.query_row(
            "INSERT INTO calendars (account_id, href, display_name, color, ctag, last_synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(account_id, href) DO UPDATE SET
                 display_name = excluded.display_name,
                 color = excluded.color,
                 ctag = excluded.ctag,
                 last_synced_at = excluded.last_synced_at
             RETURNING id",
            params![account.to_string(), href, display_name, color, ctag, now],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// List all calendars for an account.
    pub fn list_calendars(&self, account: &AccountId) -> Result<Vec<Calendar>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, account_id, href, display_name, color, ctag, last_synced_at
             FROM calendars
             WHERE account_id = ?1
             ORDER BY display_name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![account.to_string()], |row| {
            Ok(Calendar {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                href: row.get(2)?,
                display_name: row.get(3)?,
                color: row.get(4)?,
                ctag: row.get(5)?,
                last_synced_at: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Get a calendar by href.
    pub fn calendar_by_href(&self, account: &AccountId, href: &str) -> Result<Option<Calendar>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, account_id, href, display_name, color, ctag, last_synced_at
             FROM calendars
             WHERE account_id = ?1 AND href = ?2",
            params![account.to_string(), href],
            |row| {
                Ok(Calendar {
                    id: row.get(0)?,
                    account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                    href: row.get(2)?,
                    display_name: row.get(3)?,
                    color: row.get(4)?,
                    ctag: row.get(5)?,
                    last_synced_at: row.get(6)?,
                })
            },
        )
        .optional()
        .map_err(Error::from)
    }

    /// Update calendar ctag and last_synced_at.
    pub fn update_calendar_sync(&self, calendar_id: i64, ctag: Option<&str>) -> Result<()> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        conn.execute(
            "UPDATE calendars SET ctag = ?2, last_synced_at = ?3 WHERE id = ?1",
            params![calendar_id, ctag, now],
        )?;
        Ok(())
    }

    /// Update calendar ctag (alias for update_calendar_sync without timestamp change).
    pub fn update_calendar_ctag(&self, calendar_id: i64, ctag: &str) -> Result<()> {
        self.update_calendar_sync(calendar_id, Some(ctag))
    }

    /// Delete a calendar.
    pub fn delete_calendar(&self, calendar_id: i64) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute("DELETE FROM calendars WHERE id = ?1", params![calendar_id])? > 0)
    }
}
