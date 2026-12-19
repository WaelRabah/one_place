-- 0004: snapshot attempts (started-snapshot markers).
--
-- `snapshot_members` only grows when a snapshot page carries items, so
-- a completed snapshot over an empty listing left no staging rows at
-- all — indistinguishable from an abandoned run — and its reconcile
-- (delete everything + save cursor) was skipped forever. This table
-- records that a snapshot run *started*: one row per (instance,
-- snapshot_id), written by the first batch that carries the id, even
-- an empty one. `SnapshotDone` reconciles iff an attempt row exists;
-- the supervisor's staging sweep clears attempts together with
-- members, so a `SnapshotDone` arriving after a restart without any
-- applied batch stays a no-op. The reconcile itself clears both
-- tables for its snapshot id.

CREATE TABLE snapshot_attempts (
  instance    TEXT NOT NULL,
  snapshot_id TEXT NOT NULL,
  started_at  TEXT NOT NULL,
  PRIMARY KEY (instance, snapshot_id)
);
CREATE INDEX idx_snapshot_attempts_instance
  ON snapshot_attempts (instance);
