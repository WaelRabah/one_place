-- 0003: mail reading fields on items.
--
-- `folder` is the provider folder label (Graph `inbox`, `sentitems`, …);
-- NULL for non-mail items. Pre-0003 mail rows are left with a NULL folder:
-- the legacy folder (configurable, default `inbox`) is not knowable in SQL.
-- The app backfills them at open from the configured legacy folder via
-- Store::backfill_legacy_mail_folder, which only touches NULL-foldered mail
-- rows of that instance.
-- `recipients_json` / `attachments_json` are JSON arrays (display-string
-- recipients and attachment metadata), defaulting to '[]' so existing
-- rows read back as empty lists without a backfill.
-- The folder index backs the page folder filter and per-folder counts.

ALTER TABLE items ADD COLUMN folder TEXT;
ALTER TABLE items ADD COLUMN recipients_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE items ADD COLUMN attachments_json TEXT NOT NULL DEFAULT '[]';

CREATE INDEX idx_items_folder ON items (folder);
