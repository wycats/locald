use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

use crate::DemandKey;

const MAX_EDITOR_WINDOW_ID_BYTES: usize = 256;

/// One trusted host-editor session presented to the daemon adapter.
///
/// The daemon validates the host process against the kernel-authenticated IPC
/// peer before deriving the private availability owner. Normal status surfaces
/// expose only the safe `VS Code window` demand category.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditorSession {
    window_id: String,
    host_pid: u32,
}

impl fmt::Debug for EditorSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EditorSession")
            .field("window_id", &"<private>")
            .field("host_pid", &"<private>")
            .finish()
    }
}

impl EditorSession {
    pub fn new(window_id: String, host_pid: u32) -> Result<Self> {
        let session = Self {
            window_id,
            host_pid,
        };
        session.validate()?;
        Ok(session)
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.window_id.is_empty(),
            "VS Code window identity must not be empty"
        );
        anyhow::ensure!(
            self.window_id.len() <= MAX_EDITOR_WINDOW_ID_BYTES,
            "VS Code window identity exceeds {MAX_EDITOR_WINDOW_ID_BYTES} bytes"
        );
        anyhow::ensure!(
            self.window_id.trim() == self.window_id,
            "VS Code window identity must not have surrounding whitespace"
        );
        anyhow::ensure!(
            !self.window_id.chars().any(char::is_control),
            "VS Code window identity must not contain control characters"
        );
        anyhow::ensure!(
            self.host_pid > 0,
            "VS Code host process ID must be positive"
        );
        Ok(())
    }

    #[must_use]
    pub fn window_id(&self) -> &str {
        &self.window_id
    }

    #[must_use]
    pub const fn host_pid(&self) -> u32 {
        self.host_pid
    }

    pub fn demand_key(&self) -> Result<DemandKey> {
        self.validate()?;
        DemandKey::vs_code_window(&self.window_id)
            .map_err(|error| anyhow::anyhow!("invalid VS Code window demand: {error}"))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub enum ProjectFilter {
    Active,
    AlwaysOn,
    Recent,
    All,
}

/// Structured outcome of a completed local draft attempt.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DraftTerminalOutcome {
    /// The draft command exited with status 0.
    Succeeded,
    /// The draft command exited with an error or failed before becoming ready.
    Failed,
}

/// A local declaration that has not yet been saved in the checkout.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct DraftInfo {
    /// Exact configuration offered for saving, with no captured environment.
    pub configuration: String,
    /// Why the last attempt ended; explicit Resume may retry it.
    pub terminal: Option<String>,
    /// Typed terminal outcome when the last attempt ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_outcome: Option<DraftTerminalOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ProjectStatusInfo {
    /// Present while this checkout uses a local draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<DraftInfo>,
    pub project_path: PathBuf,
    pub project_name: Option<String>,
    pub is_running: bool,
    #[serde(default)]
    pub services: Vec<String>,
    /// Full service details (ports, URLs, health, etc.)
    #[serde(default)]
    pub service_details: Vec<crate::ipc::ServiceStatus>,
    /// Daemon-owned desired availability and observed project lifecycle state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<crate::availability::ProjectAvailabilityStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ProjectListEntry {
    /// Present while this checkout uses a local draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<DraftInfo>,
    pub project_path: PathBuf,
    pub project_name: Option<String>,
    pub is_running: bool,
    pub section: ProjectSection,
    /// Daemon-owned desired availability and observed project lifecycle state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<crate::availability::ProjectAvailabilityStatus>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub enum ProjectSection {
    Active,
    AlwaysOn,
    Recent,
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn editor_session_validates_private_window_provenance() {
        let session =
            EditorSession::new("window-session".to_owned(), 42).expect("valid editor session");
        assert_eq!(session.window_id(), "window-session");
        assert_eq!(session.host_pid(), 42);
        assert_eq!(
            session.demand_key().expect("derive VS Code window demand"),
            DemandKey::vs_code_window("window-session").expect("construct expected demand")
        );

        assert!(EditorSession::new(String::new(), 42).is_err());
        assert!(EditorSession::new(" window".to_owned(), 42).is_err());
        assert!(EditorSession::new("window\nid".to_owned(), 42).is_err());
        assert!(EditorSession::new("x".repeat(MAX_EDITOR_WINDOW_ID_BYTES + 1), 42).is_err());
        assert!(EditorSession::new("window".to_owned(), 0).is_err());
    }

    #[test]
    fn editor_session_round_trips_without_exposing_a_demand_key() {
        let session =
            EditorSession::new("private-window".to_owned(), 42).expect("valid editor session");
        let json = serde_json::to_string(&session).expect("serialize editor session");
        let decoded: EditorSession =
            serde_json::from_str(&json).expect("deserialize editor session");

        assert_eq!(decoded, session);
        let debug = format!("{session:?}");
        assert!(!debug.contains("private-window"));
        assert!(!debug.contains("42"));
        assert!(!json.contains("owner"));
        assert!(!json.contains("demand"));
    }
}
