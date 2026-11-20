//! Rule operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- rules

    /// Insert or update a rule for an account.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_rule(
        &self,
        account: &AccountId,
        name: &str,
        enabled: bool,
        priority: i64,
        conditions_json: &str,
        actions_json: &str,
        stop: bool,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let id: i64 = conn.query_row(
            "INSERT INTO rules (account_id, name, enabled, priority, conditions_json, actions_json, stop, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(account_id, name) DO UPDATE SET
                 enabled = excluded.enabled,
                 priority = excluded.priority,
                 conditions_json = excluded.conditions_json,
                 actions_json = excluded.actions_json,
                 stop = excluded.stop
             RETURNING id",
            params![
                account.to_string(),
                name,
                enabled as i64,
                priority,
                conditions_json,
                actions_json,
                stop as i64,
                now,
            ],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// List all rules for an account, ordered by priority DESC, id ASC.
    pub fn list_rules(&self, account: &AccountId) -> Result<Vec<Rule>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, account_id, name, enabled, priority, conditions_json, actions_json, stop, created_at
             FROM rules
             WHERE account_id = ?1
             ORDER BY priority DESC, id ASC",
        )?;
        let rows = stmt.query_map(params![account.to_string()], |row| {
            Ok(Rule {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                name: row.get(2)?,
                enabled: row.get::<_, i64>(3)? != 0,
                priority: row.get(4)?,
                conditions_json: row.get(5)?,
                actions_json: row.get(6)?,
                stop: row.get::<_, i64>(7)? != 0,
                created_at: row.get(8)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Delete a rule by name for an account.
    pub fn delete_rule(&self, account: &AccountId, name: &str) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "DELETE FROM rules WHERE account_id = ?1 AND name = ?2",
            params![account.to_string(), name],
        )? > 0)
    }
}
