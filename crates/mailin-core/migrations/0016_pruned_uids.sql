-- Retention: record the exact UIDs the retention pass discarded, per folder.
--
-- The old prune_watermark (MAX(uid) of date-pruned messages) assumed UIDs and
-- message dates rise together. They do not: an old-dated message APPENDed with
-- a high UID (a Sent copy, an imported archive) raised the watermark above
-- newer messages with lower UIDs, and sync then refused to re-import those
-- newer messages forever — a silent data-hiding failure.
--
-- An explicit set has no such assumption: only the UIDs actually pruned are
-- excluded from re-import. The prune_watermark column stays for compatibility
-- but is no longer consulted by sync.
CREATE TABLE pruned_uids (
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    uid       INTEGER NOT NULL,
    PRIMARY KEY (folder_id, uid)
);
