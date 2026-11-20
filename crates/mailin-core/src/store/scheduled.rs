//! Scheduled-action operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- scheduled actions

    /// Schedule a new action to run at the specified time.
    pub fn schedule_action(
        &self,
        account: &AccountId,
        due_at: i64,
        kind: &str,
        payload_json: &str,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let id: i64 = conn.query_row(
            "INSERT INTO scheduled_actions (account_id, due_at, kind, payload_json, state, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)
             RETURNING id",
            params![account.to_string(), due_at, kind, payload_json, now],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// Get all pending actions that are due (due_at <= now).
    pub fn due_actions(&self) -> Result<Vec<ScheduledAction>> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let mut stmt = conn.prepare(
            "SELECT id, account_id, due_at, kind, payload_json, state, created_at, last_error
             FROM scheduled_actions
             WHERE state = 'pending' AND due_at <= ?1
             ORDER BY due_at",
        )?;
        let rows = stmt.query_map(params![now], |row| {
            Ok(ScheduledAction {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                due_at: row.get(2)?,
                kind: row.get(3)?,
                payload_json: row.get(4)?,
                state: row.get(5)?,
                created_at: row.get(6)?,
                last_error: row.get(7)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Update the state of a scheduled action.
    pub fn set_action_state(&self, id: i64, state: &str, error: Option<&str>) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE scheduled_actions SET state = ?2, last_error = ?3 WHERE id = ?1",
            params![id, state, error],
        )?;
        Ok(changed > 0)
    }

    /// Claim a scheduled action for execution. Returns `true` only for the
    /// caller that flipped a `pending` action to `running`, so a slow
    /// execution can never be dispatched twice from the same queue.
    pub fn claim_scheduled_action(&self, id: i64) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE scheduled_actions SET state = 'running' WHERE id = ?1 AND state = 'pending'",
            params![id],
        )?;
        Ok(changed > 0)
    }

    /// Re-arm actions that were claimed but never finished, e.g. because the
    /// process died mid-execution. Mirrors [`Store::reset_outbox_sending`].
    pub fn reset_running_scheduled_actions(&self) -> Result<u32> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE scheduled_actions SET state = 'pending' WHERE state = 'running'",
            [],
        )?;
        Ok(changed as u32)
    }

    /// Find a scheduled action by kind and a field in its payload JSON.
    /// Returns the first pending or running action matching the criteria.
    pub fn find_scheduled_action_by_payload(
        &self,
        kind: &str,
        payload_field: &str,
        payload_value: &str,
    ) -> Result<Option<ScheduledAction>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, account_id, due_at, kind, payload_json, state, created_at, last_error
             FROM scheduled_actions
             WHERE state IN ('pending', 'running') AND kind = ?1
             ORDER BY due_at",
        )?;
        let rows = stmt.query_map(params![kind], |row| {
            Ok(ScheduledAction {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                due_at: row.get(2)?,
                kind: row.get(3)?,
                payload_json: row.get(4)?,
                state: row.get(5)?,
                created_at: row.get(6)?,
                last_error: row.get(7)?,
            })
        })?;
        for row in rows {
            let action = row?;
            if let Ok(payload) = serde_json::from_str::<serde_json::Value>(&action.payload_json)
                && payload
                    .get(payload_field)
                    .is_some_and(|value| json_value_equals(value, payload_value))
            {
                return Ok(Some(action));
            }
        }
        Ok(None)
    }
}
