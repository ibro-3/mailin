//! Search operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // ------------------------------------------------------------------ search

    /// Full text search over subject, participants and fetched bodies.
    pub fn search(
        &self,
        account: &AccountId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<MessageHeader>> {
        let Some(match_query) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS}
             FROM messages_fts
             JOIN messages m ON m.id = messages_fts.rowid
             JOIN folders f ON f.id = m.folder_id
             WHERE messages_fts MATCH ?1 AND f.account_id = ?2
             ORDER BY bm25(messages_fts, 10.0, 5.0, 3.0, 2.0, 1.0)
             LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                match_query,
                account.to_string(),
                i64::from(limit.clamp(1, 500))
            ],
            map_message,
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Enhanced search with structured query parsing (from:, to:, subject:, has:, is:, before:, after:).
    /// Searches within a specific folder or across all folders in an account.
    pub fn search_messages(
        &self,
        account: &AccountId,
        folder_id: Option<FolderId>,
        query: &str,
        limit: u32,
    ) -> Result<Vec<MessageHeader>> {
        use crate::search::{build_filter_where, build_fts_query, parse_search_query};

        let parsed = parse_search_query(query);
        let conn = self.lock()?;

        let (filter_sql, mut filter_params) = build_filter_where(&parsed.filters);
        let fts_query = build_fts_query(&parsed.fts_terms);

        let mut sql = format!(
            "SELECT {MESSAGE_COLUMNS}
             FROM messages m
             JOIN folders f ON f.id = m.folder_id
             WHERE f.account_id = ?"
        );

        // Bare `?` placeholders are numbered sequentially by SQLite in the
        // order they appear, so the structured filter clause produced by
        // `build_filter_where` (also bare `?`) lines up with the params
        // pushed here without any manual index bookkeeping.
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(account.to_string())];

        // Add folder filter if specified
        if let Some(folder) = folder_id {
            sql.push_str(" AND m.folder_id = ?");
            params.push(Box::new(folder.0));
        }

        // Add FTS query if present
        if let Some(fts) = fts_query {
            sql.push_str(
                " AND m.id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?)",
            );
            params.push(Box::new(fts));
        }

        // Add structured filters
        if filter_sql != "1=1" {
            sql.push_str(" AND ");
            sql.push_str(&filter_sql);
            params.append(&mut filter_params);
        }

        sql.push_str(" ORDER BY m.received_at DESC, m.uid DESC LIMIT ?");
        params.push(Box::new(i64::from(limit.clamp(1, 500))));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
            map_message,
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub fn unread_total(&self, account: &AccountId) -> Result<u32> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE f.account_id = ?1 AND instr(' ' || m.flags || ' ', ' \\Seen ') = 0",
            params![account.to_string()],
            |row| row.get(0),
        )?;
        Ok(count as u32)
    }
}
