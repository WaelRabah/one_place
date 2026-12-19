//! One Place host (`one-place-core`): UI-agnostic supervisor, ingestor,
//! SQLite read model, triage overlay, and `AppService`.
//!
//! The host is the sole owner of `item.version` (see ADR 0000): plugins emit
//! content, the ingestor assigns versions inside each batch transaction.
//! Filled in across steps 4–7 of the implementation plan.

pub mod app_service;
pub mod auth;
pub mod config;
pub mod ingestor;
pub mod store;
pub mod supervisor;
pub mod triage;
