//! # locald-server
//!
//! `locald-server` is the core daemon for the `locald` system. It manages the lifecycle of services,
//! handles IPC requests from the CLI, and proxies HTTP/HTTPS traffic.
//!
//! ## Lifecycle
//!
//! 1.  **Startup**: [`run_with_preflight`] initializes the `ProcessManager`, `ProxyManager`, and `NotifyServer`.
//! 2.  **Restoration**: It attempts to restore the state of previously running services.
//! 3.  **Event Loop**: It listens for IPC requests and process exit notifications.
//! 4.  **Shutdown**: It gracefully stops all services and cleans up resources.
//!
//! ## Entry Points
//!
//! *   **Main Loop**: [`run_with_preflight`](crate::run_with_preflight)
//! *   **Configuration**: [`config_loader::ConfigLoader`]
//!
//! ## Warning
//!
//! This crate is primarily intended for internal use by the `locald` binary.
//! The API is not guaranteed to be stable.

// =========================================================================
//  Strict Lints: Safety, Hygiene, and Documentation
// =========================================================================

// 1. Logic & Safety
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/wycats/dotlocal/phase-23-advanced-service-config/locald-docs/public/favicon.svg"
)]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/wycats/dotlocal/phase-23-advanced-service-config/locald-docs/public/favicon.svg"
)]
#![allow(clippy::let_underscore_must_use)] // Don't swallow errors with `let _`
#![warn(clippy::await_holding_lock)] // Prevent Async Deadlocks (Critical)
#![allow(clippy::manual_let_else)] // Enforces clean "Guard Clause" style
#![allow(clippy::unwrap_used)] // Allowed for legacy invariants while we audit and replace unwraps
#![allow(clippy::expect_used)] // Force error propagation
#![warn(clippy::wildcard_enum_match_arm)] // Force explicit enum matching
#![warn(clippy::redundant_pattern_matching)] // Catch redundant matches
#![warn(unreachable_pub)] // Warn if an item is pub but not reachable from crate root
#![warn(clippy::match_wildcard_for_single_variants)] // Catch `_ =>` when only one variant remains
#![warn(clippy::must_use_candidate)] // Suggest `#[must_use]` for pure functions
#![warn(clippy::unused_async)] // Catch async functions that don't await

// 2. Numeric Safety (Critical for PIDs/Ports)
#![warn(clippy::cast_possible_truncation)] // Warn on u64 -> u32 (potential data loss)
#![allow(clippy::cast_possible_wrap)] // Warn on u32 -> i32 (potential overflow)

// 3. Observability
#![allow(clippy::print_stdout)] // Ban println! (Use tracing::info!)
#![allow(clippy::print_stderr)] // Ban eprintln! (Use tracing::error!)

// 4. Import Hygiene
#![warn(clippy::wildcard_imports)] // Ban `use crate::*` (Explicit imports only)
#![allow(clippy::shadow_unrelated)] // Ban accidental variable shadowing

// 5. Documentation
#![allow(missing_docs)] // TODO: Enable later
#![allow(clippy::missing_errors_doc)] // TODO: Enable later

// 6. Other
#![allow(deprecated)]
#![allow(clippy::ptr_arg)]
#![allow(clippy::missing_const_for_fn)]
#![allow(clippy::collapsible_if)]
#![allow(clippy::match_same_arms)]
#![allow(clippy::significant_drop_tightening)]
#![allow(clippy::map_unwrap_or)]
#![allow(clippy::unnecessary_debug_formatting)]
#![allow(clippy::uninlined_format_args)]

mod agent_context;
#[doc(hidden)]
pub mod api;
#[doc(hidden)]
pub mod assets;
mod boot;
pub(crate) mod catalog_publication;
#[doc(hidden)]
// pub mod cert; // Moved to locald-utils
pub mod config_loader;
#[doc(hidden)]
pub mod container;
pub(crate) mod drafts;
// This module is an internal sibling API. Keep its surface explicitly
// crate-scoped instead of exporting generated runtime-file internals.
#[allow(clippy::redundant_pub_crate)]
pub(crate) mod generated_files;
#[doc(hidden)]
pub mod health;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod helper_client;
#[doc(hidden)]
pub mod ipc;
pub(crate) mod lifecycle_migration;
pub(crate) mod lifecycle_transaction;
#[doc(hidden)]
pub mod logging;
#[doc(hidden)]
pub mod manager;
#[doc(hidden)]
pub mod plugins;
#[doc(hidden)]
pub mod port_allocator;
#[doc(hidden)]
// pub mod notify; // Moved to locald-utils
#[doc(hidden)]
pub mod proxy;
mod publication;
mod publisher_dispatch;
mod publisher_transport;
#[doc(hidden)]
pub mod runtime;
#[doc(hidden)]
pub mod service;
#[doc(hidden)]
pub mod shim_client;
#[doc(hidden)]
pub mod state;
#[doc(hidden)]
pub mod static_server;
mod tls;
#[doc(hidden)]
pub mod toolbar;

#[cfg(test)]
mod proxy_test;
#[cfg(test)]
mod test_create;

pub use boot::{ShutdownReason, run_with_preflight};

async fn path_entry_exists(path: &std::path::Path) -> std::io::Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(source),
    }
}
