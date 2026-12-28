//! Shared utilities for locald.

/// Menu bar agent management utilities (macOS).
#[cfg(target_os = "macos")]
pub mod agent;
/// Certificate management utilities.
pub mod cert;
/// Cgroup v2 helpers (Linux only).
#[cfg(target_os = "linux")]
pub mod cgroup;
/// Container detection helpers.
pub mod container;
/// Daemon ownership and control before application readiness.
#[cfg(unix)]
pub mod daemon;
/// Port discovery utilities.
pub mod discovery;
/// Environment variable utilities.
pub mod env;
/// Filesystem utilities.
pub mod fs;
/// IPC utilities.
pub mod ipc;
/// Bounded, fail-closed Linux system trust store and browser NSS management.
#[cfg(target_os = "linux")]
pub mod linux_trust;
#[cfg(all(unix, not(target_os = "linux"), test))]
#[allow(dead_code)]
mod linux_trust;
/// Bounded, fail-closed macOS system trust readiness and repair.
#[cfg(target_os = "macos")]
pub mod macos_trust;
/// Notification server utilities (Linux only).
#[cfg(target_os = "linux")]
pub mod notify;
/// Postgres management utilities.
pub mod postgres;
/// Privileged capability acquisition + readiness reporting.
pub mod privileged;
/// Probe utilities.
pub mod probe;
/// Process management utilities.
pub mod process;
/// Process-spawn and descriptor-acquisition coordination.
pub mod process_spawn;
/// Project management utilities.
pub mod project;
/// Shim management utilities.
pub mod shim;
/// Paired diagnostics for potentially blocking startup operations.
pub mod startup;
/// Shared Unix `SCM_RIGHTS` control-message receipt and macOS audit-token helpers.
#[cfg(unix)]
pub mod unix_cmsg;
