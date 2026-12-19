-- 0001: initial read model.
--
-- Design notes (plan rev 3, reviewed):
-- * `items.version` is assigned ONLY by the host ingestor inside its batch
--   transaction: incremented where content changed, held otherwise.
--   Plugins never see or set it.
-- * `items_fts` mirrors title_md + body_md as EXTERNAL CONTENT (content=
--   'items'), so the index never stores a second copy of item bodies.
--
--   DEVIATION from the plan text (recorded here on purpose): the plan
--   specifies one trigger "AFTER INSERT OR UPDATE OF title_md, body_md ON
--   items". SQLite does not support multi-event triggers (verified against
--   sqlite 3.54: `INSERT OR UPDATE` fails to parse), so the reviewed
--   semantics are expressed as the standard external-content trio below:
--   INSERT, UPDATE OF title_md/body_md, DELETE. The property the review
--   cared about — read-only touches (unread flips, dismissal, version
--   holds) do NOT fire the re-index — is preserved exactly, because
--   `UPDATE OF title_md, body_md` only fires when those columns are
--   assigned in the statement.
-- * Foreground keys triage -> items with ON DELETE CASCADE so staging and
--   reconciliation never orphan triage rows.
-- * Occurrence times are RFC3339 UTC with fixed millisecond precision, so
--   TEXT ordering equals chronological ordering and the keyset cursor
--   (occurred_at DESC, instance DESC, native_id DESC) is a plain
--   lexicographic comparison.

-- (schema_migrations itself is bootstrapped by the runner before any
--  migration executes; migrations only handle user data.)

CREATE TABLE sources (
  instance     TEXT PRIMARY KEY,
  plugin       TEXT NOT NULL,
  health       TEXT NOT NULL DEFAULT 'disabled',
  health_detail TEXT
);

CREATE TABLE items (
  instance     TEXT NOT NULL,
  native_id    TEXT NOT NULL,
  kind         TEXT NOT NULL,
  actor        TEXT NOT NULL DEFAULT '',
  title_md     TEXT NOT NULL DEFAULT '',
  body_md      TEXT NOT NULL DEFAULT '',
  url          TEXT,
  thread_id    TEXT,
  thread_order INTEGER,
  version      INTEGER NOT NULL DEFAULT 1,
  source_unread INTEGER NOT NULL DEFAULT 0,
  attention    INTEGER NOT NULL DEFAULT 0,
  occurred_at  TEXT NOT NULL,
  first_seen_at TEXT NOT NULL,
  PRIMARY KEY (instance, native_id)
);

CREATE INDEX idx_items_occurred
  ON items (occurred_at DESC, instance DESC, native_id DESC);
CREATE INDEX idx_items_thread ON items (thread_id);
CREATE INDEX idx_items_kind ON items (kind);

-- Local read/dismiss overlay. read_below_version references the
-- host-assigned items.version; an item is unread iff
-- items.version > read_below_version.
CREATE TABLE triage (
  instance          TEXT NOT NULL,
  native_id         TEXT NOT NULL,
  read_below_version INTEGER NOT NULL DEFAULT 0,
  dismissed_at      TEXT,
  PRIMARY KEY (instance, native_id),
  FOREIGN KEY (instance, native_id)
    REFERENCES items (instance, native_id) ON DELETE CASCADE
);

-- Persisted sync position per instance (structured JSON, defined by the
-- plugin and opaque to the host besides size).
CREATE TABLE cursors (
  instance   TEXT PRIMARY KEY,
  value_json TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- Snapshot staging: which native_ids one in-flight snapshot has seen.
-- Reconcile deletes items NOT IN this set and clears only this snapshot's
-- rows; an instance task restart sweeps all of the instance's rows.
CREATE TABLE snapshot_members (
  instance    TEXT NOT NULL,
  snapshot_id TEXT NOT NULL,
  native_id   TEXT NOT NULL,
  PRIMARY KEY (snapshot_id, native_id)
);
CREATE INDEX idx_snapshot_members_instance
  ON snapshot_members (instance);

-- Provider identity resolution (Slack user id -> display name, …).
CREATE TABLE identities (
  instance     TEXT NOT NULL,
  provider_id  TEXT NOT NULL,
  display_name TEXT NOT NULL,
  PRIMARY KEY (instance, provider_id)
);

-- Full-text search over item content, external content.
CREATE VIRTUAL TABLE items_fts USING fts5(
  title_md,
  body_md,
  content='items',
  content_rowid='rowid'
);

CREATE TRIGGER items_fts_ai AFTER INSERT ON items BEGIN
  INSERT INTO items_fts (rowid, title_md, body_md)
  VALUES (new.rowid, new.title_md, new.body_md);
END;

CREATE TRIGGER items_fts_au AFTER UPDATE OF title_md, body_md ON items BEGIN
  INSERT INTO items_fts (items_fts, rowid, title_md, body_md)
  VALUES ('delete', old.rowid, old.title_md, old.body_md);
  INSERT INTO items_fts (rowid, title_md, body_md)
  VALUES (new.rowid, new.title_md, new.body_md);
END;

CREATE TRIGGER items_fts_ad AFTER DELETE ON items BEGIN
  INSERT INTO items_fts (items_fts, rowid, title_md, body_md)
  VALUES ('delete', old.rowid, old.title_md, old.body_md);
END;
