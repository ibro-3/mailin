//! Template operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- templates

    /// Insert or update a template for an account.
    pub fn upsert_template(
        &self,
        account: &AccountId,
        name: &str,
        subject: &str,
        body: &str,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let id: i64 = conn.query_row(
            "INSERT INTO templates (account_id, name, subject, body, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(account_id, name) DO UPDATE SET
                 subject = excluded.subject,
                 body = excluded.body,
                 updated_at = excluded.updated_at
             RETURNING id",
            params![account.to_string(), name, subject, body, now],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// List all templates for an account, ordered by name.
    pub fn list_templates(&self, account: &AccountId) -> Result<Vec<Template>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, account_id, name, subject, body, created_at, updated_at
             FROM templates
             WHERE account_id = ?1
             ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![account.to_string()], |row| {
            Ok(Template {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                name: row.get(2)?,
                subject: row.get(3)?,
                body: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Delete a template by name for an account.
    pub fn delete_template(&self, account: &AccountId, name: &str) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "DELETE FROM templates WHERE account_id = ?1 AND name = ?2",
            params![account.to_string(), name],
        )? > 0)
    }
}
