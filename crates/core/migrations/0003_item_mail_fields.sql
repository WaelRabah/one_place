-- 0003: mail reading fields on items.
--
-- `folder` is the provider folder label (Graph `inbox`, `sentitems`, …);
-- NULL for non-mail items. Rows written before this migration keep a NULL
-- folder: the legacy single-folder mail plugin could be configured with
-- any folder name, so SQL cannot know which one pre-existing mail rows
-- belong to. The app backfills NULL mail folders from the legacy config
-- (`folder` option, default `inbox`) when it opens — see
-- `Store::backfill_legacy_mail_folder`.
-- `recipients_json` / `attachments_json` are JSON arrays (display-string
-- recipients and attachment metadata), defaulting to '[]' so existing
-- rows read back as empty lists without a backfill.
-- The folder index backs the page folder filter and per-folder counts.

ALTER TABLE items ADD COLUMN folder TEXT;
ALTER TABLE items ADD COLUMN recipients_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE items ADD COLUMN attachments_json TEXT NOT NULL DEFAULT '[]';

CREATE INDEX idx_items_folder ON items (folder);
