//! The ingestor: applies plugin output to the read model.
//!
//! Two rules are pinned here (plan rev 3, reviewed):
//!
//! 1. **The ingestor is the only writer of `items.version`.** Each batch
//!    is one transaction; versions are assigned inside it — `1` for new
//!    items, `prior + 1` where `diff_item` reports content changed, prior
//!    held otherwise. Plugins never see the counter.
//! 2. **Snapshots reconcile only on `SnapshotDone`, atomically.** Every
//!    batch carrying a snapshot id records a snapshot *attempt* (so a
//!    completed snapshot over an empty listing is distinguishable from
//!    an abandoned one) and stages its membership rows as it commits
//!    (so a crash after any page is recoverable); the reconcile deletes
//!    items the named snapshot did not see, writes the cursor, and
//!    clears that snapshot's staging — all in one transaction. A
//!    `SnapshotDone` with no attempt row for its id is ignored: that
//!    means its run was abandoned before any batch landed (the
//!    supervisor sweeps staging on task restart), and reconciling
//!    against it would delete everything. An attempted snapshot that
//!    saw zero items, by contrast, reconciles normally: it deletes
//!    every item of the instance and still saves the cursor.
//!
//! Provider-read flips (`source_unread` true -> false) advance
//! `triage.read_below_version` to the item's stored version, so reading at
//! the provider clears the item here.

use std::sync::Arc;

use one_place_sdk::{PluginOutput, SyncState};

use crate::store::{
    advance_read_below, apply_removals_scoped, clear_snapshot_staging,
    delete_items_absent_from_snapshot, diff_item, ensure_source, record_member,
    record_snapshot_attempt, save_cursor, snapshot_attempt_exists, write_item, Error, Store,
};

pub type Result<T> = std::result::Result<T, Error>;

/// Result of applying one plugin output. `inbox_changed` tells the caller
/// (supervisor/app service) whether to refresh visible pages/counts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IngestReport {
    pub instance: String,
    /// Rows written (new, changed, or re-asserted).
    pub written: usize,
    /// Rows whose version was assigned (new or content-changed).
    pub changed: usize,
    /// Rows deleted (snapshot reconcile or tombstones).
    pub deleted: usize,
    /// Rows whose local read cutoff was advanced by a provider-read flip.
    pub unread_cleared: usize,
    pub cursor_saved: bool,
    /// The snapshot id if this output reconciled one.
    pub reconciled: Option<String>,
    /// True when visible inbox content may have changed.
    pub inbox_changed: bool,
}

pub struct Ingestor {
    store: Arc<Store>,
}

impl Ingestor {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    /// The store this ingestor writes to (for AppService read queries).
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Apply one plugin output. `PluginOutput::Status` and `::Auth` are
    /// host-routing concerns, not read-model writes; they return a report
    /// with zeroed counts and `inbox_changed == false`.
    pub fn handle(&self, output: PluginOutput) -> Result<IngestReport> {
        match output {
            PluginOutput::Batch(batch) => self.apply_batch(&batch),
            PluginOutput::SnapshotDone {
                instance,
                snapshot_id,
                cursor,
            } => self.reconcile(&instance, &snapshot_id, cursor.as_ref()),
            PluginOutput::Status { instance, .. } => Ok(IngestReport {
                instance,
                ..Default::default()
            }),
            PluginOutput::Auth { instance, .. } => Ok(IngestReport {
                instance,
                ..Default::default()
            }),
        }
    }

    fn apply_batch(&self, batch: &one_place_sdk::SyncBatch) -> Result<IngestReport> {
        let mut report = IngestReport {
            instance: batch.instance.clone(),
            ..Default::default()
        };

        self.store.with_tx(|tx| {
            ensure_source(tx, &batch.instance)?;
            // Record that this snapshot run started — even for an
            // empty page batch — so its SnapshotDone can reconcile
            // (see the module docs). INSERT OR IGNORE makes repeat
            // pages of the same run idempotent.
            if let Some(snapshot_id) = &batch.snapshot_id {
                record_snapshot_attempt(tx, &batch.instance, snapshot_id)?;
            }
            for item in &batch.items {
                let diff = diff_item(tx, item)?;
                // Version policy — the only assignment site in the
                // codebase.
                let version = if !diff.existed {
                    1
                } else if diff.content_changed {
                    diff.prior_version + 1
                } else {
                    diff.prior_version
                };
                write_item(tx, item, version)?;
                report.written += 1;
                if !diff.existed || diff.content_changed {
                    report.changed += 1;
                }
                // Provider-read semantics (ADR 0003): a brand-new item
                // that arrives already read at the provider (GitHub
                // `all=true` listings) starts read locally; an existing
                // item flipping unread -> read advances its cutoff.
                if diff.unread_flipped_to_read || (!diff.existed && !item.source_unread) {
                    advance_read_below(tx, &item.key.instance, &item.key.native_id, version)?;
                    report.unread_cleared += 1;
                }
                if let Some(snapshot_id) = &batch.snapshot_id {
                    record_member(tx, &batch.instance, snapshot_id, &item.key.native_id)?;
                }
            }
            // Explicit tombstones apply immediately, in snapshot or
            // incremental batches alike. They cascade triage rows. A
            // batch-scoped folder (multi-folder plugins) confines the
            // deletion to rows stored under that folder so one folder's
            // sweep cannot delete a row another folder just upserted.
            report.deleted +=
                apply_removals_scoped(tx, &batch.removals, batch.removal_folder.as_deref())?;
            // Incremental batches commit their cursor with the items;
            // snapshot batches carry none (the cursor lands with the
            // SnapshotDone reconcile).
            if let Some(cursor) = &batch.cursor {
                save_cursor(tx, &batch.instance, cursor)?;
                report.cursor_saved = true;
            }
            report.inbox_changed = false;
            Ok(())
        })?;

        report.inbox_changed =
            report.changed > 0 || report.deleted > 0 || report.unread_cleared > 0;
        Ok(report)
    }

    fn reconcile(
        &self,
        instance: &str,
        snapshot_id: &str,
        cursor: Option<&one_place_sdk::Cursor>,
    ) -> Result<IngestReport> {
        let mut report = IngestReport {
            instance: instance.to_owned(),
            reconciled: Some(snapshot_id.to_owned()),
            ..Default::default()
        };

        self.store.with_tx(|tx| {
            // Completion is keyed on the attempt row, not the member
            // count: a snapshot that started (a batch was applied) but
            // saw zero items is a completed empty listing and must
            // reconcile — deleting every item and saving the cursor.
            // Only a SnapshotDone with no attempt at all (its staging
            // was swept on task restart before any batch landed) is an
            // abandoned run: reconciling that would delete everything
            // on a dead run's say-so, so it stays a firm skip.
            if !snapshot_attempt_exists(tx, instance, snapshot_id)? {
                tracing::warn!(
                    instance,
                    snapshot_id,
                    "SnapshotDone for an abandoned snapshot; skipping reconcile"
                );
                return Ok(());
            }
            report.deleted = delete_items_absent_from_snapshot(tx, instance, snapshot_id)?;
            clear_snapshot_staging(tx, instance, snapshot_id)?;
            if let Some(cursor) = cursor {
                save_cursor(tx, instance, cursor)?;
                report.cursor_saved = true;
            }
            report.inbox_changed = report.deleted > 0;
            Ok(())
        })?;

        Ok(report)
    }

    /// Health bookkeeping used by the supervisor when instances change
    /// state (so the rail reflects reality even before the first batch).
    pub fn set_health(&self, instance: &str, state: SyncState, detail: Option<&str>) -> Result<()> {
        self.store.set_source_health(instance, state, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use one_place_sdk::item::{EventKind, Item, ItemKey};
    use one_place_sdk::{new_snapshot_id, Cursor, SyncBatch};

    fn setup() -> (tempfile::TempDir, Ingestor) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
        (dir, Ingestor::new(Arc::new(store)))
    }

    fn item(instance: &str, native: &str, title: &str) -> Item {
        let mut item = Item::new(ItemKey::new(instance, native), EventKind::Message);
        item.title = title.to_owned();
        item.actor = "Wael".into();
        // Fixed timestamps: the provider's `occurred_at` is stable across
        // repeated fetches of the same event — the tests must model that
        // instead of laundering wall-clock noise into content diffs.
        item.occurred_at = fixed_ts();
        item
    }

    fn fixed_ts() -> chrono::DateTime<chrono::Utc> {
        "2026-12-19T01:00:00.000Z".parse().unwrap()
    }

    fn batch(
        instance: &str,
        snapshot: Option<&str>,
        items: Vec<Item>,
        cursor: Option<Cursor>,
    ) -> PluginOutput {
        PluginOutput::Batch(
            SyncBatch::new(instance, snapshot.map(str::to_owned), items, vec![], cursor)
                .expect("batch"),
        )
    }

    fn page_all(ing: &Ingestor) -> Vec<crate::store::ItemRow> {
        ing.store
            .page(&crate::store::PageQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap()
    }

    #[test]
    fn incremental_batch_writes_and_saves_cursor_atomically() {
        let (_dir, ing) = setup();
        let mut cursor = Cursor::new();
        cursor.set("etag", "w/1");
        let report = ing
            .handle(batch(
                "gh",
                None,
                vec![item("gh", "1", "a"), item("gh", "2", "b")],
                Some(cursor),
            ))
            .unwrap();
        assert_eq!(report.changed, 2);
        assert!(report.cursor_saved);
        assert!(report.inbox_changed);

        assert_eq!(page_all(&ing).len(), 2);
        assert_eq!(
            ing.store
                .load_cursor("gh")
                .unwrap()
                .unwrap()
                .get_str("etag"),
            Some("w/1")
        );
    }

    #[test]
    fn version_bumps_only_on_content_change() {
        let (_dir, ing) = setup();
        ing.handle(batch("gh", None, vec![item("gh", "1", "same")], None))
            .unwrap();
        let v1 = ing.store.get_item("gh", "1").unwrap().unwrap().version;

        // Re-send identical content (a page overlap): version held.
        let report = ing
            .handle(batch("gh", None, vec![item("gh", "1", "same")], None))
            .unwrap();
        assert_eq!(report.changed, 0);
        assert!(
            !report.inbox_changed,
            "no-op batch must not disturb the inbox"
        );
        assert_eq!(ing.store.get_item("gh", "1").unwrap().unwrap().version, v1);

        // Changed content: version bumps, item re-unreads.
        ing.handle(batch("gh", None, vec![item("gh", "1", "different")], None))
            .unwrap();
        let row = ing.store.get_item("gh", "1").unwrap().unwrap();
        assert_eq!(row.version, v1 + 1);
    }

    #[test]
    fn multi_page_snapshot_reconciles_on_done_in_one_tx() {
        let (_dir, ing) = setup();
        let store = &ing.store;
        // Pre-existing item the snapshot will NOT see: it must vanish
        // only at SnapshotDone, never at an intermediate batch.
        ing.handle(batch(
            "gh",
            None,
            vec![item("gh", "stale", "gone soon")],
            None,
        ))
        .unwrap();

        let snapshot = new_snapshot_id();
        ing.handle(batch(
            "gh",
            Some(&snapshot),
            vec![item("gh", "p1a", "one"), item("gh", "p1b", "two")],
            None,
        ))
        .unwrap();
        // Mid-snapshot: stale item still present (deletes wait for Done).
        assert!(store.get_item("gh", "stale").unwrap().is_some());

        ing.handle(batch(
            "gh",
            Some(&snapshot),
            vec![item("gh", "p2a", "three")],
            None,
        ))
        .unwrap();
        assert!(store.get_item("gh", "stale").unwrap().is_some());

        let mut cursor = Cursor::new();
        cursor.set("etag", "w/2");
        let report = ing
            .handle(PluginOutput::SnapshotDone {
                instance: "gh".into(),
                snapshot_id: snapshot.clone(),
                cursor: Some(cursor),
            })
            .unwrap();
        assert_eq!(report.deleted, 1);
        assert!(report.reconciled.is_some());
        assert!(report.cursor_saved);

        assert!(store.get_item("gh", "stale").unwrap().is_none());
        assert!(store.get_item("gh", "p1a").unwrap().is_some());
        assert!(store.get_item("gh", "p2a").unwrap().is_some());
        assert_eq!(
            store.load_cursor("gh").unwrap().unwrap().get_str("etag"),
            Some("w/2")
        );
        // Staging cleared for the finished snapshot.
        assert_eq!(staging_count(store, &snapshot), 0);
    }

    #[test]
    fn abandoned_snapshot_done_is_ignored_not_destructive() {
        let (_dir, ing) = setup();
        let store = &ing.store;
        ing.handle(batch(
            "gh",
            None,
            vec![item("gh", "keep", "important")],
            None,
        ))
        .unwrap();

        // A snapshot run started, staged one page, then died before Done.
        let dead = new_snapshot_id();
        ing.handle(batch(
            "gh",
            Some(&dead),
            vec![item("gh", "x", "partial")],
            None,
        ))
        .unwrap();

        // Supervisor restart sweeps staging BEFORE the new run.
        store.discard_staging("gh").unwrap();

        // The dead run's SnapshotDone arrives late: must be a no-op — in
        // particular it must NOT delete items as "not in snapshot".
        let report = ing
            .handle(PluginOutput::SnapshotDone {
                instance: "gh".into(),
                snapshot_id: dead,
                cursor: None,
            })
            .unwrap();
        assert_eq!(report.deleted, 0);
        assert!(!report.inbox_changed);
        assert!(store.get_item("gh", "keep").unwrap().is_some());
        assert!(store.get_item("gh", "x").unwrap().is_some());

        // The next snapshot works normally afterwards: `keep` was seen, the
        // orphaned `x` was not, so the reconcile removes exactly it.
        let fresh = new_snapshot_id();
        ing.handle(batch(
            "gh",
            Some(&fresh),
            vec![item("gh", "keep", "important")],
            None,
        ))
        .unwrap();
        let report = ing
            .handle(PluginOutput::SnapshotDone {
                instance: "gh".into(),
                snapshot_id: fresh,
                cursor: None,
            })
            .unwrap();
        assert_eq!(report.deleted, 1);
        assert!(store.get_item("gh", "keep").unwrap().is_some());
        assert!(store.get_item("gh", "x").unwrap().is_none());
    }

    #[test]
    fn empty_snapshot_reconciles_and_saves_cursor() {
        let (_dir, ing) = setup();
        let store = &ing.store;
        // Pre-existing items from an earlier sync.
        ing.handle(batch(
            "gl",
            None,
            vec![item("gl", "1", "todo one"), item("gl", "2", "todo two")],
            None,
        ))
        .unwrap();
        ing.handle(batch(
            "other",
            None,
            vec![item("other", "9", "unrelated")],
            None,
        ))
        .unwrap();

        // A completed snapshot whose listing is empty: the plugin emits
        // one empty batch carrying the snapshot id (GitLab does this for
        // an empty todos page), then SnapshotDone with its cursor.
        let snapshot = new_snapshot_id();
        let report = ing
            .handle(batch("gl", Some(&snapshot), vec![], None))
            .unwrap();
        assert_eq!(report.written, 0);
        // The attempt marker exists even though no member was staged.
        assert_eq!(attempt_count(store, &snapshot), 1);
        assert_eq!(staging_count(store, &snapshot), 0);
        // Nothing is deleted until SnapshotDone.
        assert_eq!(page_all(&ing).len(), 3);

        let mut cursor = Cursor::new();
        cursor.set("last_event_id", 42);
        let report = ing
            .handle(PluginOutput::SnapshotDone {
                instance: "gl".into(),
                snapshot_id: snapshot.clone(),
                cursor: Some(cursor),
            })
            .unwrap();
        assert_eq!(report.deleted, 2, "both gl items reconciled away");
        assert!(report.cursor_saved);
        assert!(report.inbox_changed);

        assert!(store.get_item("gl", "1").unwrap().is_none());
        assert!(store.get_item("gl", "2").unwrap().is_none());
        assert!(
            store.get_item("other", "9").unwrap().is_some(),
            "other instances untouched"
        );
        assert_eq!(
            store
                .load_cursor("gl")
                .unwrap()
                .unwrap()
                .get_i64("last_event_id"),
            Some(42),
            "cursor saved even though the snapshot was empty"
        );
        // Staging — members and attempts — cleared by the reconcile.
        assert_eq!(attempt_count(store, &snapshot), 0);
        assert_eq!(staging_count(store, &snapshot), 0);
    }

    #[test]
    fn snapshot_done_without_any_attempt_is_still_ignored() {
        let (_dir, ing) = setup();
        let store = &ing.store;
        ing.handle(batch(
            "gl",
            None,
            vec![item("gl", "keep", "important")],
            None,
        ))
        .unwrap();

        // SnapshotDone for a snapshot no batch ever carried (e.g. its
        // staging was swept before the batch applied): must stay a
        // no-op — no deletions, no cursor write.
        let mut cursor = Cursor::new();
        cursor.set("last_event_id", 99);
        let report = ing
            .handle(PluginOutput::SnapshotDone {
                instance: "gl".into(),
                snapshot_id: new_snapshot_id(),
                cursor: Some(cursor),
            })
            .unwrap();
        assert_eq!(report.deleted, 0);
        assert!(!report.cursor_saved);
        assert!(!report.inbox_changed);
        assert!(store.get_item("gl", "keep").unwrap().is_some());
        assert!(store.load_cursor("gl").unwrap().is_none());
    }

    #[test]
    fn provider_read_flip_clears_local_unread() {
        let (_dir, ing) = setup();
        let store = &ing.store;
        let mut unread_item = item("gh", "n", "needs you");
        unread_item.source_unread = true;
        unread_item.attention = true;
        ing.handle(batch("gh", None, vec![unread_item], None))
            .unwrap();
        assert!(store.get_item("gh", "n").unwrap().unwrap().unread());

        let mut read_item = item("gh", "n", "needs you");
        read_item.source_unread = false;
        read_item.attention = true;
        let report = ing
            .handle(batch("gh", None, vec![read_item], None))
            .unwrap();
        assert_eq!(report.unread_cleared, 1);
        assert!(report.inbox_changed);
        let row = store.get_item("gh", "n").unwrap().unwrap();
        assert!(!row.unread(), "provider read clears local unread");
        assert!(
            row.attention,
            "attention is content, unaffected by the flip"
        );
    }

    #[test]
    fn already_read_new_item_lands_read_not_unread() {
        let (_dir, ing) = setup();
        let store = &ing.store;
        let mut read_item = item("gh", "old-thread", "provider already read this");
        read_item.source_unread = false;
        let report = ing
            .handle(batch("gh", None, vec![read_item], None))
            .unwrap();
        assert_eq!(report.unread_cleared, 1);
        let row = store.get_item("gh", "old-thread").unwrap().unwrap();
        assert!(!row.unread(), "arrives-read items start read (ADR 0003)");
    }

    #[test]
    fn tombstones_delete_immediately_and_cascade_triage() {
        let (_dir, ing) = setup();
        let store = &ing.store;
        ing.handle(batch("gh", None, vec![item("gh", "1", "t")], None))
            .unwrap();
        store.mark_read(&ItemKey::new("gh", "1")).unwrap();
        let report = ing
            .handle(PluginOutput::Batch(
                SyncBatch::new("gh", None, vec![], vec![ItemKey::new("gh", "1")], None).unwrap(),
            ))
            .unwrap();
        assert_eq!(report.deleted, 1);
        assert!(report.inbox_changed);
        assert!(store.get_item("gh", "1").unwrap().is_none());
    }

    #[test]
    fn folder_scoped_tombstone_spares_rows_stored_under_another_folder() {
        let (_dir, ing) = setup();
        let store = &ing.store;

        // The message already moved: archive's sweep upserted it under
        // folder=archive (this is the order that used to lose it).
        let mut moved = item("work-mail", "m1", "moved mail");
        moved.kind = EventKind::Mail;
        moved.folder = Some("archive".into());
        ing.handle(batch("work-mail", None, vec![moved], None))
            .unwrap();

        // Inbox's sweep then reports @removed for the same id. Scoped to
        // inbox, the tombstone must not delete the archive row.
        let report = ing
            .handle(PluginOutput::Batch(
                SyncBatch::new(
                    "work-mail",
                    None,
                    vec![],
                    vec![ItemKey::new("work-mail", "m1")],
                    None,
                )
                .unwrap()
                .with_removal_folder("inbox"),
            ))
            .unwrap();
        assert_eq!(report.deleted, 0);
        let row = store.get_item("work-mail", "m1").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("archive"));

        // A removal scoped to the stored folder still deletes...
        let report = ing
            .handle(PluginOutput::Batch(
                SyncBatch::new(
                    "work-mail",
                    None,
                    vec![],
                    vec![ItemKey::new("work-mail", "m1")],
                    None,
                )
                .unwrap()
                .with_removal_folder("archive"),
            ))
            .unwrap();
        assert_eq!(report.deleted, 1);
        assert!(store.get_item("work-mail", "m1").unwrap().is_none());

        // ...and an unscoped removal (the default for every other
        // plugin) still deletes regardless of the stored folder.
        let mut moved = item("work-mail", "m1", "moved mail");
        moved.kind = EventKind::Mail;
        moved.folder = Some("archive".into());
        ing.handle(batch("work-mail", None, vec![moved], None))
            .unwrap();
        let report = ing
            .handle(PluginOutput::Batch(
                SyncBatch::new(
                    "work-mail",
                    None,
                    vec![],
                    vec![ItemKey::new("work-mail", "m1")],
                    None,
                )
                .unwrap(),
            ))
            .unwrap();
        assert_eq!(report.deleted, 1, "unscoped removals keep deleting");
        assert!(store.get_item("work-mail", "m1").unwrap().is_none());
    }

    fn staging_count(store: &Store, snapshot_id: &str) -> i64 {
        store
            .with_read(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM snapshot_members WHERE snapshot_id = ?1",
                    [snapshot_id],
                    |r| r.get(0),
                )
                .map_err(Error::Sqlite)
            })
            .unwrap()
    }

    fn attempt_count(store: &Store, snapshot_id: &str) -> i64 {
        store
            .with_read(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM snapshot_attempts WHERE snapshot_id = ?1",
                    [snapshot_id],
                    |r| r.get(0),
                )
                .map_err(Error::Sqlite)
            })
            .unwrap()
    }
}
