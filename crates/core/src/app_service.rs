//! AppService: the host's command + query surface. The UI (and tests)
//! hold an `Arc<AppService>` and nothing else of the host.
//!
//! - Queries are synchronous: WAL SQLite keyset/index scans, sized for
//!   interactive use. Anything heavier moves to the ingestor's task.
//! - Commands are the triage actions plus supervisor controls (wired in
//!   step 7); both emit [`HostEvent`]s on a broadcast channel.
//! - The event stream coalesces by design: receivers may lag and miss
//!   duplicates, never distinct kinds — a lagged UI re-queries and is
//!   always consistent, because the read model is the single truth.

use std::sync::Arc;

use one_place_sdk::item::ItemKey;
use one_place_sdk::SyncState;
use tokio::sync::broadcast;

use crate::ingestor::{IngestReport, Ingestor};
use crate::store::{ConversationSummary, Counts, ItemRow, PageQuery, Result, Store};
use crate::triage::{Triage, TriageAction};

const EVENT_CAPACITY: usize = 256;

/// Events the host broadcasts. Small enough to clone freely; the payload
/// tells the UI *what* to re-query, never the data itself.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// Items were added/changed/deleted; refresh visible pages + counts.
    InboxChanged,
    /// A source's health changed; refresh the rail.
    Health { instance: String, state: SyncState },
    /// The set of configured sources changed; rebuild the rail.
    SourcesChanged,
    /// A plugin asked the user to log in.
    Auth {
        instance: String,
        prompt: one_place_sdk::AuthPrompt,
    },
}

pub struct AppService {
    inner: Arc<Inner>,
}

struct Inner {
    store: Arc<Store>,
    triage: Triage,
    events: broadcast::Sender<HostEvent>,
}

impl AppService {
    pub fn new(store: Arc<Store>) -> Self {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            inner: Arc::new(Inner {
                triage: Triage::new(store.clone()),
                store,
                events,
            }),
        }
    }

    /// Build an AppService over a fresh store owned by an ingestor — used
    /// by the composition root in `one-place` (step 7+).
    pub fn with_ingestor(store: Arc<Store>) -> (Self, Ingestor) {
        let service = Self::new(store);
        let ingestor = Ingestor::new(Arc::clone(&service.inner.store));
        (service, ingestor)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HostEvent> {
        self.inner.events.subscribe()
    }

    fn emit(&self, event: HostEvent) {
        // A send error means no receivers: nothing to do, the next
        // subscriber re-queries on arrival.
        let _ = self.inner.events.send(event);
    }

    // -----------------------------------------------------------------
    // Queries
    // -----------------------------------------------------------------

    pub fn page(&self, query: &PageQuery) -> Result<Vec<ItemRow>> {
        self.inner.store.page(query)
    }

    /// `enabled`: the unified-view allowlist (`None` = all, `Some([])`
    /// = zeros); ignored when `instance` names a single source.
    pub fn counts(&self, instance: Option<&str>, enabled: &Option<Vec<String>>) -> Result<Counts> {
        self.inner.store.counts(instance, enabled)
    }

    /// Conversation roll-ups, optionally restricted to one source
    /// instance: latest activity first, unread/attention counts per
    /// conversation (dismissed items excluded). `enabled` is the
    /// unified-view allowlist, same tri-state contract as `counts`
    /// (`None` = all, `Some(list)` = those only, `Some([])` = nothing);
    /// it composes with `source` — a non-allowlisted instance's
    /// conversations never appear, even when named explicitly.
    pub fn conversations(
        &self,
        source: Option<&str>,
        enabled: &Option<Vec<String>>,
    ) -> Result<Vec<ConversationSummary>> {
        self.inner.store.conversations(source, enabled)
    }

    pub fn thread_for(&self, instance: &str, native_id: &str) -> Result<Vec<ItemRow>> {
        self.inner.store.thread_for(instance, native_id)
    }

    /// `enabled`: SQL-side instance allowlist (`None` = all,
    /// `Some([])` = no hits), applied before the limit.
    pub fn search(
        &self,
        query: &str,
        enabled: &Option<Vec<String>>,
        limit: u32,
    ) -> Result<Vec<ItemRow>> {
        self.inner.store.search(query, enabled, limit)
    }

    pub fn item(&self, key: &ItemKey) -> Result<Option<ItemRow>> {
        self.inner.store.get_item(&key.instance, &key.native_id)
    }

    pub fn source_health(&self) -> Result<Vec<(String, String, SyncState)>> {
        self.inner.store.source_health()
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.inner.store
    }

    // -----------------------------------------------------------------
    // Triage commands
    // -----------------------------------------------------------------

    pub fn mark_read(&self, key: &ItemKey) -> Result<()> {
        self.inner.triage.mark_read(key)?;
        self.emit(HostEvent::InboxChanged);
        Ok(())
    }

    /// Mark a whole thread read atomically (root + replies, one store
    /// transaction), including a socket-arrived parent whose own
    /// `thread_id` is NULL.
    pub fn mark_thread_read(&self, key: &ItemKey) -> Result<()> {
        self.inner.triage.mark_thread_read(key)?;
        self.emit(HostEvent::InboxChanged);
        Ok(())
    }

    pub fn mark_unread(&self, key: &ItemKey) -> Result<()> {
        self.inner.triage.mark_unread(key)?;
        self.emit(HostEvent::InboxChanged);
        Ok(())
    }

    pub fn dismiss(&self, key: &ItemKey) -> Result<()> {
        self.inner.triage.dismiss(key)?;
        self.emit(HostEvent::InboxChanged);
        Ok(())
    }

    pub fn undismiss(&self, key: &ItemKey) -> Result<()> {
        self.inner.triage.undismiss(key)?;
        self.emit(HostEvent::InboxChanged);
        Ok(())
    }

    /// Apply a triage action to an item and its whole thread.
    pub fn triage_thread(
        &self,
        instance: &str,
        native_id: &str,
        action: TriageAction,
    ) -> Result<usize> {
        let rows = self
            .inner
            .triage
            .apply_to_thread(instance, native_id, action)?;
        self.emit(HostEvent::InboxChanged);
        Ok(rows.len())
    }

    /// Mark everything (or everything from one instance) read.
    pub fn mark_all_read(&self, instance: Option<&str>) -> Result<u64> {
        let n = self.inner.triage.mark_all_read(instance)?;
        self.emit(HostEvent::InboxChanged);
        Ok(n)
    }

    // -----------------------------------------------------------------
    // Supervisor bridge (wired in step 7)
    // -----------------------------------------------------------------

    /// The supervisor calls this after each plugin output it applied.
    pub fn notify_ingest(&self, report: &IngestReport) {
        if report.inbox_changed {
            self.emit(HostEvent::InboxChanged);
        }
    }

    /// The supervisor calls this when instance health moves.
    pub fn notify_health(&self, instance: &str, state: SyncState) {
        self.emit(HostEvent::Health {
            instance: instance.to_owned(),
            state,
        });
    }

    /// The supervisor calls this when a plugin surfaces a login flow.
    pub fn notify_auth(&self, instance: &str, prompt: one_place_sdk::AuthPrompt) {
        self.emit(HostEvent::Auth {
            instance: instance.to_owned(),
            prompt,
        });
    }

    /// The supervisor calls this when the configured source set changes.
    pub fn notify_sources_changed(&self) {
        self.emit(HostEvent::SourcesChanged);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use one_place_sdk::item::{EventKind, Item};
    use one_place_sdk::{new_snapshot_id, PluginOutput, SyncBatch};

    fn setup() -> (tempfile::TempDir, AppService, Ingestor) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
        let (service, ingestor) = AppService::with_ingestor(Arc::new(store));
        let _ = service.subscribe();
        (dir, service, ingestor)
    }

    fn item(instance: &str, native: &str, title: &str) -> Item {
        let mut item = Item::new(ItemKey::new(instance, native), EventKind::Message);
        item.title = title.to_owned();
        item.actor = "Wael".into();
        item.occurred_at = "2026-12-19T01:00:00.000Z".parse().unwrap();
        item.source_unread = true;
        item
    }

    fn feed(ing: &Ingestor, instance: &str, items: Vec<Item>) -> IngestReport {
        ing.handle(PluginOutput::Batch(
            SyncBatch::new(instance, Some(new_snapshot_id()), items, vec![], None).unwrap(),
        ))
        .unwrap()
    }

    fn page(service: &AppService, instance: Option<&str>) -> Vec<ItemRow> {
        service
            .page(&PageQuery {
                instance: instance.map(str::to_owned),
                limit: 100,
                ..Default::default()
            })
            .unwrap()
    }

    #[test]
    fn commands_emit_events_and_change_queries() {
        let (_dir, service, ing) = setup();
        feed(&ing, "gh", vec![item("gh", "1", "a"), item("gh", "2", "b")]);

        let mut events = service.subscribe();
        service.mark_read(&ItemKey::new("gh", "1")).unwrap();
        assert!(matches!(events.try_recv(), Ok(HostEvent::InboxChanged)));

        let counts = service.counts(None, &None).unwrap();
        assert_eq!(counts.unread, 1);
        assert_eq!(counts.total, 2);

        service.mark_all_read(None).unwrap();
        assert_eq!(service.counts(None, &None).unwrap().unread, 0);
    }

    #[test]
    fn thread_triage_reads_whole_thread() {
        let (_dir, service, ing) = setup();
        let mut parent = item("slack", "1000", "q");
        parent.thread_id = Some("1000".into());
        let mut reply = item("slack", "1001", "a");
        reply.thread_id = Some("1000".into());
        feed(&ing, "slack", vec![parent, reply]);

        let touched = service
            .triage_thread("slack", "1000", TriageAction::Read)
            .unwrap();
        assert_eq!(touched, 2);
        assert_eq!(service.counts(Some("slack"), &None).unwrap().unread, 0);

        let dismissed = service
            .triage_thread("slack", "1000", TriageAction::Dismiss)
            .unwrap();
        assert_eq!(dismissed, 2);
        assert!(page(&service, Some("slack")).is_empty());
    }

    #[test]
    fn conversations_and_mark_thread_read_wrappers() {
        let (_dir, service, ing) = setup();
        let mut parent = item("slack", "C1:1000", "q");
        parent.conversation_id = Some("C1".into());
        parent.context_label = Some("#eng".into());
        parent.thread_id = None; // socket-arrived parent
        let mut reply = item("slack", "C1:1001", "a");
        reply.conversation_id = Some("C1".into());
        reply.context_label = Some("#eng".into());
        reply.thread_id = Some("C1:1000".into());
        let mut other = item("slack", "C2:1", "b");
        other.conversation_id = Some("C2".into());
        other.occurred_at = "2026-12-19T02:00:00.000Z".parse().unwrap();
        feed(&ing, "slack", vec![parent, reply, other]);

        // conversations(): one summary per conversation, latest first.
        let summaries = service.conversations(Some("slack"), &None).unwrap();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].conversation_id, "C2");
        assert_eq!(summaries[0].label, "C2", "no context_label -> id fallback");
        assert_eq!(summaries[1].conversation_id, "C1");
        assert_eq!(summaries[1].label, "#eng");
        assert_eq!(summaries[1].unread, 2);
        assert!(service
            .conversations(Some("nope"), &None)
            .unwrap()
            .is_empty());
        // Unified view respects the enabled allowlist; empty means none.
        assert_eq!(
            service
                .conversations(None, &Some(vec!["slack".to_owned()]))
                .unwrap()
                .len(),
            2
        );
        assert!(service
            .conversations(None, &Some(Vec::new()))
            .unwrap()
            .is_empty());
        // Explicit source composes with the allowlist rather than
        // bypassing it.
        assert!(service
            .conversations(Some("slack"), &Some(Vec::new()))
            .unwrap()
            .is_empty());

        // page() carries the conversation filter through.
        let c1 = service
            .page(&PageQuery {
                conversation_id: Some("C1".into()),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(c1.len(), 2);
        assert!(c1
            .iter()
            .all(|r| r.conversation_id.as_deref() == Some("C1")));

        // mark_thread_read(): the wrapper marks the whole thread (socket
        // parent included) read and emits InboxChanged.
        let mut events = service.subscribe();
        service
            .mark_thread_read(&ItemKey::new("slack", "C1:1000"))
            .unwrap();
        assert!(matches!(events.try_recv(), Ok(HostEvent::InboxChanged)));
        let after = service.conversations(Some("slack"), &None).unwrap();
        let c1_after = after
            .iter()
            .find(|c| c.conversation_id == "C1")
            .expect("C1 summary");
        assert_eq!(c1_after.unread, 0);
        // The other conversation is untouched.
        assert_eq!(service.counts(Some("slack"), &None).unwrap().unread, 1);
    }

    #[test]
    fn notify_ingest_only_fires_on_real_changes() {
        let (_dir, service, ing) = setup();
        let mut events = service.subscribe();

        let report = feed(&ing, "gh", vec![item("gh", "1", "a")]);
        service.notify_ingest(&report);
        assert!(matches!(events.try_recv(), Ok(HostEvent::InboxChanged)));

        // No-op re-send: report.inbox_changed is false; no event.
        let report = feed(&ing, "gh", vec![item("gh", "1", "a")]);
        assert!(!report.inbox_changed);
        service.notify_ingest(&report);
        assert!(events.try_recv().is_err());
    }
}
