//! Fail-closed macOS installation, readiness, repair, and `LaunchAgent` helpers.

#![allow(clippy::redundant_pub_crate)] // Sibling CLI modules consume this platform layer.

pub(crate) mod fs;
pub(crate) mod helper;
pub(crate) mod launchctl;
pub(crate) mod paths;
mod quiesce;
mod report;
mod setup;
#[cfg(test)]
mod tests;

pub(crate) use fs::install_agent_bundle_for_current_user;
pub(crate) use quiesce::begin_teardown_transaction;
pub(crate) use report::{collect_preflight_report, collect_report};
#[cfg(test)]
pub(crate) use setup::render_launch_agent_plist;
pub(crate) use setup::{AGENT_BUNDLE_BYTES, run_setup};
