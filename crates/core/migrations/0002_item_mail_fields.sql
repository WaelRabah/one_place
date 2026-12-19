-- 0002: mail reading fields on items.
--
-- `folder` is the provider folder label (Graph `inbox`, `sentitems`, …);
-- NULL for non-mail items. Rows written before this migration get the
-- backfill below: the legacy single-folder mail plugin only ever synced
-- `inbox`, so pre-existing mail rows are inbox mail.
-- `recipients_json` / `attachments_json` are JSON arrays (display-string
-- recipients and attachment metadata), defaulting to '[]' so existing
-- rows read back as empty lists without a backfill.
-- The folder index backs the page folder filter and per-folder counts.

ALTER TABLE items ADD COLUMN folder TEXT;
ALTER TABLE items ADD COLUMN recipients_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE items ADD COLUMN attachments_json TEXT NOT NULL DEFAULT '[]';

-- Backfill: pre-0002 mail rows were synced by the legacy single-folder
-- plugin (inbox only), so they belong under the inbox chip instead of
-- staying NULL-foldered (and thus invisible under any folder filter).
UPDATE items SET folder = 'inbox' WHERE kind = 'mail' AND folder IS NULL;

CREATE INDEX idx_items_folder ON items (folder);
