//! One Place plugin contract (`one-place-sdk`).
//!
//! This crate is the single boundary between the host (`one-place-core`) and
//! every provider plugin. It depends on nothing else in the workspace, so a
//! plugin is independently testable and a new plugin never touches the host.
//!
//! The contract is implemented in later steps of the plan; this stub keeps the
//! workspace compiling from step 1.

pub mod auth;
pub mod cursor;
pub mod item;
pub mod plugin;
pub mod secrets;
