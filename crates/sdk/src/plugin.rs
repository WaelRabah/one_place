//! The plugin contract: lifecycle, control channel, and output stream.
//!
//! The host (`one-place-core`) owns one [`SourcePlugin`] task per configured
//! source *instance*. A plugin never spawns its own runtime machinery for
//! host communication: it runs inside a host task, receives
//! [`ControlMsg`]s through a bounded [`Control`] channel the supervisor
//! holds the sending side of, and pushes [`PluginOutput`]s through the
//! `out` channel. Enable/disable is modeled as `Shutdown` plus task drop —
//! there is no pause/resume protocol, so a plugin can always assume a
//! fresh, linear start when its `run` is entered.

use std::time::Duration;

use tokio::sync::mpsc;

use crate::auth::PluginContext;
use crate::cursor::Cursor;
use crate::item::{Item, ItemKey};

/// Maximum number of items accepted in a single [`SyncBatch`]. Batches are
/// per-page: a provider with more data must page across several batches
/// within one snapshot id.
pub const MAX_BATCH_ITEMS: usize = 500;

/// Static plugin description, shown in the UI rail and settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Short id used in logs (`github`, `slack`, …).
    pub id: &'static str,
    /// Human-readable name.
    pub name: &'static str,
}

/// The single entry point every provider implements.
///
/// `run` is entered once per instance start. It should:
///
/// - process each [`ControlMsg`] promptly (the channel is bounded — see
///   [`ControlMsg`]); an unresponsive plugin that never drains its control
///   channel gets its task dropped by the supervisor;
/// - emit [`PluginOutput::Batch`] pages, then
///   [`PluginOutput::SnapshotDone`] when a snapshot is consistent,
/// - return `Ok(())` on graceful [`ControlMsg::Shutdown`].
#[async_trait::async_trait]
pub trait SourcePlugin: Send + Sync + 'static {
    /// The plugin's static manifest.
    fn manifest(&self) -> Manifest;

    /// Run one instance of this plugin until shutdown.
    async fn run(
        &self,
        ctx: PluginContext,
        control: Control,
        out: mpsc::Sender<PluginOutput>,
    ) -> Result<(), PluginError>;
}

/// Host → plugin control. The supervisor owns the one
/// `mpsc::Sender<ControlMsg>` per instance; the channel is bounded (32) and
/// the supervisor drops the task if sending fails — plugins must keep
/// draining it.
pub type Control = mpsc::Receiver<ControlMsg>;

#[derive(Debug, Clone)]
pub enum ControlMsg {
    /// Request an out-of-band sync now (user hit refresh).
    Refresh,
    /// Answer to an [`crate::auth::AuthPrompt`] this plugin emitted.
    AuthAnswer(AuthAnswer),
    /// Shut down gracefully; `run` should return `Ok(())` promptly.
    Shutdown,
}

/// What the plugin asked for, and how the user answered.
#[derive(Debug, Clone)]
pub enum AuthAnswer {
    /// A pasted secret (PAT, bot token, …).
    Secret(String),
    /// The browser redirect landed; carries the full redirect URL (query
    /// and/or fragment) so the plugin can complete its flow.
    Redirect(String),
}

/// Everything a plugin pushes to the host.
#[derive(Debug, Clone)]
pub enum PluginOutput {
    /// A page of items. Must not exceed [`MAX_BATCH_ITEMS`].
    Batch(SyncBatch),
    /// A snapshot is complete and consistent; the host may reconcile.
    SnapshotDone {
        instance: String,
        snapshot_id: String,
        cursor: Option<Cursor>,
    },
    /// Health/state report for the rail.
    Status {
        instance: String,
        status: SourceStatus,
    },
    /// A pending login flow surfaced to the user.
    Auth {
        instance: String,
        prompt: crate::auth::AuthPrompt,
    },
}

/// Instance health as reported by the plugin / supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceStatus {
    pub state: SyncState,
    /// Human-readable detail (error message, retry hint, …).
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncState {
    /// Needs login before it can sync.
    NeedsAuth,
    /// Actively syncing.
    Syncing,
    /// Last sync landed; healthy.
    Healthy,
    /// Backing off after a rate limit or transport error.
    Backoff,
    /// Configured off.
    Disabled,
}

impl SourceStatus {
    pub fn new(state: SyncState) -> Self {
        Self {
            state,
            detail: None,
        }
    }

    pub fn with_detail(state: SyncState, detail: impl Into<String>) -> Self {
        Self {
            state,
            detail: Some(detail.into()),
        }
    }
}

/// One page of a sync, plus optional snapshot bookkeeping.
///
/// Snapshot protocol: the first page of a snapshot generates a **fresh,
/// never-before-used UUID** (see [`new_snapshot_id`]) and every page of
/// that snapshot repeats it in `snapshot_id` with items accumulating; the
/// final page is followed by [`PluginOutput::SnapshotDone`] with the same
/// id. Pages carry no `cursor` — the cursor is committed with the
/// snapshot. Non-snapshot (incremental) batches carry a `cursor` instead
/// and leave `snapshot_id` as `None`.
#[derive(Debug, Clone)]
pub struct SyncBatch {
    pub instance: String,
    /// **Fresh UUID per snapshot run, never reused across runs or
    /// restarts.** `None` for incremental batches.
    pub snapshot_id: Option<String>,
    pub items: Vec<Item>,
    /// Explicit deletions of items the provider no longer returns.
    pub removals: Vec<ItemKey>,
    /// When `Some(folder)`, this batch's `removals` only delete stored
    /// rows whose folder equals `folder` (see [`SyncBatch::with_removal_folder`]).
    /// `None` keeps the historical unscoped behavior: a removal deletes
    /// the row whatever folder it is stored under.
    pub removal_folder: Option<String>,
    /// Commit together with this batch (incremental only).
    pub cursor: Option<Cursor>,
}

impl SyncBatch {
    /// Build a batch, validating the item cap and snapshot-id shape.
    pub fn new(
        instance: impl Into<String>,
        snapshot_id: Option<String>,
        items: Vec<Item>,
        removals: Vec<ItemKey>,
        cursor: Option<Cursor>,
    ) -> Result<Self, BatchError> {
        if items.len() > MAX_BATCH_ITEMS {
            return Err(BatchError::TooManyItems {
                count: items.len(),
                max: MAX_BATCH_ITEMS,
            });
        }
        if let Some(id) = snapshot_id.as_deref() {
            if id.len() < 8 {
                return Err(BatchError::MalformedSnapshotId(id.to_owned()));
            }
        }
        let instance = instance.into();
        for item in &items {
            if item.key.instance != instance {
                return Err(BatchError::ForeignItem {
                    item_instance: item.key.instance.clone(),
                });
            }
        }
        Ok(Self {
            instance,
            snapshot_id,
            items,
            removals,
            removal_folder: None,
            cursor,
        })
    }

    /// Scope this batch's `removals` to rows stored under `folder`:
    /// the ingestor only deletes a row when the stored row's folder
    /// matches. Multi-folder plugins (graph-mail) sweep folders
    /// sequentially, so a message that just moved folder A → B is
    /// upserted by B's sweep and must not be deleted by A's later
    /// `@removed` tombstone in the same round. Unscoped batches (the
    /// default, [`SyncBatch::new`]) keep the historical behavior.
    pub fn with_removal_folder(mut self, folder: impl Into<String>) -> Self {
        self.removal_folder = Some(folder.into());
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BatchError {
    #[error("batch has {count} items; cap is {max} — page across several batches")]
    TooManyItems { count: usize, max: usize },
    #[error("snapshot id {_0:?} is not a fresh UUID — generate a new one per snapshot run")]
    MalformedSnapshotId(String),
    #[error("item belongs to instance {item_instance:?}, not the batch instance")]
    ForeignItem { item_instance: String },
}

/// A fresh snapshot id. Generates a new UUID v4 every call; plugins must
/// call this once per snapshot run and reuse the returned value for every
/// page of that run, never across runs.
pub fn new_snapshot_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Errors a plugin's `run` may fail with. The supervisor maps these to
/// backoff/needs-auth states.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("transport error: {0}")]
    Transport(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("rate limited; retry after {retry_after:?}")]
    RateLimit { retry_after: Option<Duration> },
    #[error("bad configuration: {0}")]
    Config(String),
    #[error("{0}")]
    Other(String),
}

/// Waits for the next control message while also yielding to a periodic
/// tick, so plugin loops can `select!` over polling and control without
/// duplicating channel plumbing.
///
/// Returns `None` when the channel closed without `Shutdown` (task drop).
pub async fn next_control(control: &mut Control) -> Option<ControlMsg> {
    control.recv().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(instance: &str, native: &str) -> Item {
        Item::new(
            ItemKey::new(instance, native),
            crate::item::EventKind::Message,
        )
    }

    #[test]
    fn batch_rejects_more_than_500_items() {
        let items: Vec<Item> = (0..MAX_BATCH_ITEMS + 1)
            .map(|i| item("gh", &i.to_string()))
            .collect();
        let err = SyncBatch::new("gh", None, items, vec![], None).unwrap_err();
        assert!(matches!(
            err,
            BatchError::TooManyItems {
                count: 501,
                max: 500
            }
        ));
    }

    #[test]
    fn batch_accepts_exactly_500_items() {
        let items: Vec<Item> = (0..MAX_BATCH_ITEMS)
            .map(|i| item("gh", &i.to_string()))
            .collect();
        assert!(SyncBatch::new("gh", None, items, vec![], None).is_ok());
    }

    #[test]
    fn batch_rejects_foreign_instance_items() {
        let err = SyncBatch::new("gh", None, vec![item("gl", "x")], vec![], None).unwrap_err();
        assert!(matches!(err, BatchError::ForeignItem { .. }));
    }

    #[test]
    fn snapshot_ids_are_unique_per_call() {
        assert_ne!(new_snapshot_id(), new_snapshot_id());
    }

    #[test]
    fn removal_folder_defaults_unscoped_and_scopes_on_demand() {
        let batch =
            SyncBatch::new("gh", None, vec![], vec![ItemKey::new("gh", "1")], None).unwrap();
        assert_eq!(batch.removal_folder, None, "unscoped by default");
        let batch = batch.with_removal_folder("inbox");
        assert_eq!(batch.removal_folder.as_deref(), Some("inbox"));
    }
}
