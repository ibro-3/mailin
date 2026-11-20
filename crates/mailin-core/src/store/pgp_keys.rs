//! PGP-key operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- pgp_keys

    /// Insert or update a PGP key.
    pub fn upsert_pgp_key(
        &self,
        account: &AccountId,
        fingerprint: &str,
        user_ids: &[String],
        public_key: &str,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let user_ids_json = serde_json::to_string(user_ids).unwrap_or_default();
        let id: i64 = conn.query_row(
            "INSERT INTO pgp_keys (account_id, fingerprint, user_ids, public_key, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, fingerprint) DO UPDATE SET
                 user_ids = excluded.user_ids,
                 public_key = excluded.public_key
             RETURNING id",
            params![
                account.to_string(),
                fingerprint,
                user_ids_json,
                public_key,
                now
            ],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// List all PGP keys for an account.
    pub fn pgp_keys_for_account(&self, account: &AccountId) -> Result<Vec<PgpKey>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, account_id, fingerprint, user_ids, public_key, created_at
             FROM pgp_keys
             WHERE account_id = ?1
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![account.to_string()], |row| {
            let user_ids_json: String = row.get(3)?;
            let user_ids: Vec<String> = serde_json::from_str(&user_ids_json).unwrap_or_default();
            Ok(PgpKey {
                id: row.get(0)?,
                account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                fingerprint: row.get(2)?,
                user_ids,
                public_key: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Get a PGP key by fingerprint.
    pub fn pgp_key_by_fingerprint(
        &self,
        account: &AccountId,
        fingerprint: &str,
    ) -> Result<Option<PgpKey>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, account_id, fingerprint, user_ids, public_key, created_at
             FROM pgp_keys
             WHERE account_id = ?1 AND fingerprint = ?2",
            params![account.to_string(), fingerprint],
            |row| {
                let user_ids_json: String = row.get(3)?;
                let user_ids: Vec<String> =
                    serde_json::from_str(&user_ids_json).unwrap_or_default();
                Ok(PgpKey {
                    id: row.get(0)?,
                    account_id: AccountId::parse(&row.get::<_, String>(1)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                    fingerprint: row.get(2)?,
                    user_ids,
                    public_key: row.get(4)?,
                    created_at: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(Error::from)
    }

    /// Delete a PGP key by fingerprint.
    pub fn delete_pgp_key(&self, account: &AccountId, fingerprint: &str) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "DELETE FROM pgp_keys WHERE account_id = ?1 AND fingerprint = ?2",
            params![account.to_string(), fingerprint],
        )? > 0)
    }
}
