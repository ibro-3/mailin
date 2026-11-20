//! Outbox operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // ------------------------------------------------------------------ outbox

    pub fn enqueue_outbox(
        &self,
        account: &AccountId,
        raw: &[u8],
        envelope_json: &str,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        conn.execute(
            "INSERT INTO outbox (account_id, raw, envelope_json, state, attempts, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'queued', 0, ?4, ?4)",
            params![account.to_string(), raw, envelope_json, now],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Oldest message that still deserves a send attempt.
    pub fn next_queued_outbox(&self) -> Result<Option<OutboxEntry>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, account_id, raw, envelope_json, state, attempts, last_error, created_at, updated_at
             FROM outbox
             WHERE state IN ('queued', 'failed') AND attempts < 5
             ORDER BY created_at, id
             LIMIT 1",
            [],
            map_outbox,
        )
        .optional()
        .map_err(Error::from)
    }

    /// One outbox entry by id, for send-status displays and diagnostics.
    pub fn outbox_entry(&self, id: i64) -> Result<Option<OutboxEntry>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, account_id, raw, envelope_json, state, attempts, last_error, created_at, updated_at
             FROM outbox
             WHERE id = ?1",
            params![id],
            map_outbox,
        )
        .optional()
        .map_err(Error::from)
    }

    pub fn set_outbox_state(
        &self,
        id: i64,
        state: OutboxState,
        error: Option<&str>,
    ) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE outbox SET state = ?2, last_error = ?3, updated_at = ?4,
                 attempts = attempts + CASE WHEN ?2 = 'failed' THEN 1 ELSE 0 END
             WHERE id = ?1",
            params![id, state.as_str(), error, crate::now_unix()],
        )?;
        Ok(changed > 0)
    }

    /// User-initiated retry: requeue the entry **and reset the attempt
    /// counter**. `next_queued_outbox` skips entries with `attempts >= 5`,
    /// so flipping the state alone made Retry a silent no-op after the
    /// automatic retries were exhausted.
    pub fn requeue_outbox(&self, id: i64) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE outbox SET state = 'queued', last_error = NULL, attempts = 0,
                 updated_at = ?2
             WHERE id = ?1",
            params![id, crate::now_unix()],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_outbox(&self, id: i64) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute("DELETE FROM outbox WHERE id = ?1", params![id])? > 0)
    }

    /// A crash can leave entries in `sending`; treat them as queued again so
    /// they are retried after a restart.
    pub fn reset_outbox_sending(&self) -> Result<u32> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE outbox SET state = 'queued', updated_at = ?1 WHERE state = 'sending'",
            params![crate::now_unix()],
        )?;
        Ok(changed as u32)
    }

    pub fn outbox_len(&self) -> Result<u32> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM outbox WHERE state != 'sent'",
            [],
            |row| row.get(0),
        )?;
        Ok(count as u32)
    }

    pub fn list_outbox(&self, account: &AccountId) -> Result<Vec<OutboxEntry>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, account_id, raw, envelope_json, state, attempts, last_error, created_at, updated_at
             FROM outbox
             WHERE account_id = ?1 AND state != 'sent'
             ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map(params![account.to_string()], map_outbox)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }
}
