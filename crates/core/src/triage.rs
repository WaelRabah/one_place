//! Triage: the user's local actions on items — read, unread, dismiss —
//! including thread-wide variants. Reads and dismissals live in the
//! `triage` overlay, never in items, so provider syncs never clobber
//! local decisions; the interplay with `version` is defined in
//! `store::ItemRow::unread`.

use std::sync::Arc;

use one_place_sdk::item::ItemKey;

use crate::store::{ItemRow, Result, Store};

/// A local triage action the user can take on an item or a whole thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriageAction {
    Read,
    Unread,
    Dismiss,
    Undismiss,
}

pub struct Triage {
    store: Arc<Store>,
}

impl Triage {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    /// The store triage works against (for AppService read-through).
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn mark_read(&self, key: &ItemKey) -> Result<()> {
        self.store.mark_read(key)
    }

    /// Mark a whole thread read atomically (root + replies, one store
    /// transaction); see `Store::mark_thread_read`.
    pub fn mark_thread_read(&self, key: &ItemKey) -> Result<()> {
        self.store.mark_thread_read(key)
    }

    pub fn mark_unread(&self, key: &ItemKey) -> Result<()> {
        self.store.mark_unread(key)
    }

    pub fn dismiss(&self, key: &ItemKey) -> Result<()> {
        self.store.dismiss(key)
    }

    pub fn undismiss(&self, key: &ItemKey) -> Result<()> {
        self.store.undismiss(key)
    }

    /// Apply one action to an item and everything in its thread.
    /// Returns the rows acted on (0 when the item does not exist).
    pub fn apply_to_thread(
        &self,
        instance: &str,
        native_id: &str,
        action: TriageAction,
    ) -> Result<Vec<ItemRow>> {
        let thread = self.store.thread_for(instance, native_id)?;
        for row in &thread {
            let key = ItemKey::new(&row.instance, &row.native_id);
            match action {
                TriageAction::Read => self.store.mark_read(&key)?,
                TriageAction::Unread => self.store.mark_unread(&key)?,
                TriageAction::Dismiss => self.store.dismiss(&key)?,
                TriageAction::Undismiss => self.store.undismiss(&key)?,
            }
        }
        Ok(thread)
    }

    /// Bulk "mark all read": everything, or everything from one instance.
    pub fn mark_all_read(&self, instance: Option<&str>) -> Result<u64> {
        self.store.mark_read_all(instance)
    }

    /// Mark read down to (and including) a position in the inbox.
    pub fn mark_read_to(&self, position: &ItemKey) -> Result<u64> {
        self.store.mark_read_below(position)
    }

    /// Nudge an unread count without error for the "is there anything
    /// left" check the UI uses after key actions. `None` instance =
    /// every instance (no allowlist: triage counts are global truths).
    pub fn unread_count(&self, instance: Option<&str>) -> Result<u64> {
        Ok(self.store.counts(instance, &None)?.unread)
    }
}
