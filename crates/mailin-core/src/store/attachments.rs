//! Attachment operations of the local store.
//!
//! Split out of `store/mod.rs` (move-only): the methods still belong to
//! [`Store`] and share its connection, lock and row mappers.

use super::*;

impl Store {
    // -------------------------------------------------------------- attachments

    pub fn replace_attachments(
        &self,
        message: MessageId,
        attachments: &[AttachmentData],
    ) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM attachments WHERE message_id = ?1",
            params![message.0],
        )?;
        for a in attachments {
            let meta = &a.meta;
            tx.execute(
                "INSERT INTO attachments
                     (message_id, part_id, filename, mime_type, size, content_id, is_inline, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    message.0,
                    meta.part_id,
                    meta.filename,
                    meta.mime_type,
                    meta.size,
                    meta.content_id,
                    i64::from(meta.is_inline),
                    a.data,
                ],
            )?;
        }
        tx.execute(
            "UPDATE messages SET has_attachments = ?2 WHERE id = ?1",
            params![message.0, i64::from(!attachments.is_empty())],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_attachments(&self, message: MessageId) -> Result<Vec<AttachmentMeta>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT part_id, filename, mime_type, size, content_id, is_inline
             FROM attachments WHERE message_id = ?1 ORDER BY part_id",
        )?;
        let rows = stmt.query_map(params![message.0], |row| {
            Ok(AttachmentMeta {
                part_id: row.get(0)?,
                filename: row.get(1)?,
                mime_type: row.get(2)?,
                size: row.get(3)?,
                content_id: row.get(4)?,
                is_inline: row.get::<_, i64>(5)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    /// One attachment with its decoded bytes. `data` is `None` for metadata
    /// cached before attachment bytes were stored.
    pub fn attachment(&self, message: MessageId, part_id: &str) -> Result<Option<AttachmentData>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT part_id, filename, mime_type, size, content_id, is_inline, data
             FROM attachments WHERE message_id = ?1 AND part_id = ?2",
            params![message.0, part_id],
            |row| {
                Ok(AttachmentData {
                    meta: AttachmentMeta {
                        part_id: row.get(0)?,
                        filename: row.get(1)?,
                        mime_type: row.get(2)?,
                        size: row.get(3)?,
                        content_id: row.get(4)?,
                        is_inline: row.get::<_, i64>(5)? != 0,
                    },
                    data: row.get(6)?,
                })
            },
        )
        .optional()
        .map_err(Error::from)
    }

    pub fn attachment_data(&self, message: MessageId, part_id: &str) -> Result<Option<Vec<u8>>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT data FROM attachments WHERE message_id = ?1 AND part_id = ?2",
            params![message.0, part_id],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .optional()
        .map(|value| value.flatten())
        .map_err(Error::from)
    }
}
