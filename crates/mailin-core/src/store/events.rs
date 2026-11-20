//! Calendar-event operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // --------------------------------------------------------------- events

    /// Insert or update an event.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_event(
        &self,
        calendar_id: i64,
        uid: &str,
        summary: &str,
        start_at: i64,
        end_at: i64,
        all_day: bool,
        location: Option<&str>,
        description: Option<&str>,
        attendees_json: &str,
        ics_raw: &str,
        etag: Option<&str>,
    ) -> Result<i64> {
        let conn = self.lock()?;
        let id: i64 = conn.query_row(
            "INSERT INTO events (calendar_id, uid, summary, start_at, end_at, all_day, location, description, attendees_json, ics_raw, etag)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(calendar_id, uid) DO UPDATE SET
                 summary = excluded.summary,
                 start_at = excluded.start_at,
                 end_at = excluded.end_at,
                 all_day = excluded.all_day,
                 location = excluded.location,
                 description = excluded.description,
                 attendees_json = excluded.attendees_json,
                 ics_raw = excluded.ics_raw,
                 etag = excluded.etag
             RETURNING id",
            params![calendar_id, uid, summary, start_at, end_at, all_day as i64, location, description, attendees_json, ics_raw, etag],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// Insert or update an event from a CalendarEvent struct.
    pub fn upsert_calendar_event(&self, event: &CalendarEvent) -> Result<i64> {
        self.upsert_event(
            event.calendar_id,
            &event.uid,
            &event.summary,
            event.start_at,
            event.end_at,
            event.all_day,
            event.location.as_deref(),
            event.description.as_deref(),
            &event.attendees_json,
            &event.ics_raw,
            event.etag.as_deref(),
        )
    }

    /// List events for a calendar within a time range.
    pub fn list_events(
        &self,
        calendar_id: i64,
        start: i64,
        end: i64,
    ) -> Result<Vec<CalendarEvent>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, calendar_id, uid, summary, start_at, end_at, all_day, location, description, attendees_json, ics_raw, etag
             FROM events
             WHERE calendar_id = ?1 AND end_at >= ?2 AND start_at <= ?3
             ORDER BY start_at",
        )?;
        let rows = stmt.query_map(params![calendar_id, start, end], |row| {
            Ok(CalendarEvent {
                id: row.get(0)?,
                calendar_id: row.get(1)?,
                uid: row.get(2)?,
                summary: row.get(3)?,
                start_at: row.get(4)?,
                end_at: row.get(5)?,
                all_day: row.get::<_, i64>(6)? != 0,
                location: row.get(7)?,
                description: row.get(8)?,
                attendees_json: row.get(9)?,
                ics_raw: row.get(10)?,
                etag: row.get(11)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// Get an event by UID.
    pub fn event_by_uid(&self, calendar_id: i64, uid: &str) -> Result<Option<CalendarEvent>> {
        let conn = self.lock()?;
        conn.query_row(
        "SELECT id, calendar_id, uid, summary, start_at, end_at, all_day, location, description, attendees_json, ics_raw, etag
         FROM events
         WHERE calendar_id = ?1 AND uid = ?2",
        params![calendar_id, uid],
        |row| {
            Ok(CalendarEvent {
                id: row.get(0)?,
                calendar_id: row.get(1)?,
                uid: row.get(2)?,
                summary: row.get(3)?,
                start_at: row.get(4)?,
                end_at: row.get(5)?,
                all_day: row.get::<_, i64>(6)? != 0,
                location: row.get(7)?,
                description: row.get(8)?,
                attendees_json: row.get(9)?,
                ics_raw: row.get(10)?,
                etag: row.get(11)?,
            })
        }).optional().map_err(Error::from)
    }

    /// Delete an event by UID.
    pub fn delete_event(&self, calendar_id: i64, uid: &str) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "DELETE FROM events WHERE calendar_id = ?1 AND uid = ?2",
            params![calendar_id, uid],
        )? > 0)
    }
}
