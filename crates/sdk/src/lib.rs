//! One Place plugin contract (`one-place-sdk`).
//!
//! This crate is the single boundary between the host (`one-place-core`)
//! and every provider plugin. It depends on nothing else in the workspace:
//! plugins depend only on it, the host depends only on it, so plugin and
//! host crates never depend on each other (ADR 0000).
//!
//! ## The shape of the contract
//!
//! - [`plugin::SourcePlugin::run`] entered once per instance start;
//!   enable/disable is `Shutdown` plus task drop — no pause/resume.
//! - One normalized vocabulary: [`item::Item`] — no read-state counter
//!   ever crosses this boundary. The host read model owns the
//!   bookkeeping; plugins only report [`item::Item::source_unread`] as
//!   they see it at the provider.
//! - Snapshots page in [`plugin::SyncBatch`]es under a fresh,
//!   never-reused snapshot UUID (see [`plugin::new_snapshot_id`]) and
//!   commit with [`plugin::PluginOutput::SnapshotDone`]; incremental
//!   batches carry a [`plugin::SyncBatch::cursor`] instead.
//! - Secrets live in the OS keychain via [`secrets::ScopedSecretStore`];
//!   tokens never appear in config or the database.
//!
//! Everything is transport-free: plugins get a shared `reqwest::Client`
//! and their options as a raw table they deserialize themselves.

pub mod auth;
pub mod cursor;
pub mod item;
pub mod plugin;
pub mod secrets;

pub use auth::{AuthPrompt, LoopbackConfig, Options, PluginContext};
pub use cursor::Cursor;
pub use item::{Attachment, Body, EventKind, Item, ItemKey};
pub use plugin::{
    new_snapshot_id, AuthAnswer, BatchError, Control, ControlMsg, Manifest, PluginError,
    PluginOutput, SourcePlugin, SourceStatus, SyncBatch, SyncState, MAX_BATCH_ITEMS,
};
pub use secrets::{InMemorySecretStore, KeychainStore, ScopedSecretStore, SecretStore};
