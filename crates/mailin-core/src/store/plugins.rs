//! Plugin operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- plugins

    /// Insert or update a plugin.
    pub fn upsert_plugin(
        &self,
        name: &str,
        version: &str,
        source_path: &str,
        enabled: bool,
        manifest_json: &str,
        permissions_json: &str,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let now = crate::now_unix();
        let id: i64 = conn.query_row(
            "INSERT INTO plugins (name, version, source_path, enabled, manifest_json, permissions_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(name) DO UPDATE SET
                 version = excluded.version,
                 source_path = excluded.source_path,
                 enabled = excluded.enabled,
                 manifest_json = excluded.manifest_json,
                 permissions_json = excluded.permissions_json
             RETURNING id",
            params![name, version, source_path, enabled as i64, manifest_json, permissions_json, now],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// List all plugins.
    pub fn list_plugins(&self) -> Result<Vec<Plugin>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT name, version, source_path, enabled, manifest_json, permissions_json, created_at
             FROM plugins
             ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Plugin {
                name: row.get(0)?,
                version: row.get(1)?,
                source_path: row.get(2)?,
                enabled: row.get::<_, i64>(3)? != 0,
                manifest_json: row.get(4)?,
                permissions_json: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Get a plugin by name.
    pub fn plugin(&self, name: &str) -> Result<Option<Plugin>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT name, version, source_path, enabled, manifest_json, permissions_json, created_at
             FROM plugins
             WHERE name = ?1",
            params![name],
            |row| {
                Ok(Plugin {
                    name: row.get(0)?,
                    version: row.get(1)?,
                    source_path: row.get(2)?,
                    enabled: row.get::<_, i64>(3)? != 0,
                    manifest_json: row.get(4)?,
                    permissions_json: row.get(5)?,
                    created_at: row.get(6)?,
                })
            },
        ).optional().map_err(Error::from)
    }

    /// Delete a plugin by name.
    pub fn delete_plugin(&self, name: &str) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute("DELETE FROM plugins WHERE name = ?1", params![name])? > 0)
    }
}
