//! Runtime state and health metadata for services.
//!
//! These enums model the high-level lifecycle and health signals reported by
//! service controllers.
//!
//! # Examples
//! ```rust
//! use locald_core::state::{HealthStatus, ServiceState};
//!
//! let status = ServiceState::Stopped;
//! let next = ServiceState::Running;
//! assert!(status != next);
//! assert_eq!(HealthStatus::Unknown.to_string(), "unknown");
//! ```
use crate::service::ServiceKey;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Current health of a service as observed by locald.
///
/// Health typically progresses from `Unknown` to `Starting`, and eventually to
/// `Healthy` or `Unhealthy` once checks complete.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, JsonSchema)]
pub enum HealthStatus {
    /// No health information is available yet.
    #[default]
    Unknown,
    /// Health checks have begun but are not yet conclusive.
    Starting,
    /// The service has passed its health checks.
    Healthy,
    /// The service failed health checks.
    Unhealthy,
}

impl std::fmt::Display for HealthStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => write!(f, "unknown"),
            Self::Starting => write!(f, "starting"),
            Self::Healthy => write!(f, "healthy"),
            Self::Unhealthy => write!(f, "unhealthy"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, JsonSchema)]
pub enum HealthSource {
    #[default]
    None,
    Notify,
    Tcp,
    Explicit,
    Http,
    Command,
}

impl std::fmt::Display for HealthSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, "none"),
            Self::Notify => write!(f, "notify"),
            Self::Tcp => write!(f, "tcp"),
            Self::Explicit => write!(f, "explicit"),
            Self::Http => write!(f, "http"),
            Self::Command => write!(f, "command"),
        }
    }
}

/// High-level lifecycle state of a service.
///
/// Typical transitions are: `Stopped` -> `Building` -> `Running`, with
/// `Running` -> `Stopped` when a service is shut down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ServiceState {
    /// The service process is running and should be reachable.
    Running,
    /// The service is not currently running.
    Stopped,
    /// The service is preparing or building before start.
    Building,
    /// The service identity is fulfilled by an external publisher rather than
    /// a process owned by locald.
    #[serde(rename = "externally_managed")]
    ExternallyManaged,
}

impl std::fmt::Display for ServiceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => write!(f, "running"),
            Self::Stopped => write!(f, "stopped"),
            Self::Building => write!(f, "building"),
            Self::ExternallyManaged => write!(f, "externally_managed"),
        }
    }
}

/// Platform-native process birth identity captured while locald still owns a
/// running service process.
///
/// Each variant uses the highest-resolution stable value exposed by the host
/// platform. The value is paired with the recorded PID and process group before
/// locald authorizes a signal after a daemon restart.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(tag = "platform", rename_all = "snake_case")]
pub enum PersistedProcessBirth {
    /// Darwin process creation time from `proc_bsdinfo`.
    #[serde(rename = "macos")]
    Macos {
        start_seconds: u64,
        start_microseconds: u64,
    },
    /// Linux boot identity plus `/proc/<pid>/stat` start ticks.
    Linux { boot_id: String, start_ticks: u64 },
}

/// OS identity captured while locald still owns a running service process.
///
/// A PID alone is never sufficient authorization to signal a process after a
/// daemon restart because the operating system can reuse it. These fields let
/// startup reconciliation prove that the live process is the one locald
/// recorded before sending either a graceful or forceful signal.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct PersistedProcessIdentity {
    /// High-resolution birth authority. `None` exists only so state written by
    /// an older locald remains decodable; it never authorizes a live process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub birth: Option<PersistedProcessBirth>,
    pub process_group_id: i32,
    /// Executable observed at spawn time for diagnostics. A normal `exec`
    /// changes this path without changing process identity, so cleanup never
    /// treats it as authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<PathBuf>,
}

/// Minimal durable ownership record for one locald-owned service runtime.
///
/// Recovery only needs resource ownership evidence (service identity, locator,
/// process birth/group identity, container ID, and running status) — never a
/// serialized copy of `locald.toml` or transient health/port snapshots. Older
/// `state.json` files that still contain `config`, `port`, `health_status`, or
/// `health_source` remain cleanly decodable because serde ignores unknown fields.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PersistedServiceState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_key: Option<ServiceKey>,
    pub name: String,
    pub path: PathBuf,
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_identity: Option<PersistedProcessIdentity>,
    pub container_id: Option<String>,
    pub status: ServiceState,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct ServerState {
    pub services: Vec<PersistedServiceState>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service_state(process_identity: Option<PersistedProcessIdentity>) -> PersistedServiceState {
        PersistedServiceState {
            service_key: None,
            name: "example:web".to_owned(),
            path: PathBuf::from("/tmp/example"),
            pid: Some(42),
            process_identity,
            container_id: None,
            status: ServiceState::Running,
        }
    }

    #[test]
    fn legacy_service_state_without_process_identity_remains_readable() {
        let mut value = serde_json::to_value(service_state(None)).expect("serialize service state");
        value
            .as_object_mut()
            .expect("service state is an object")
            .remove("process_identity");

        let decoded: PersistedServiceState =
            serde_json::from_value(value).expect("deserialize legacy service state");
        assert!(decoded.process_identity.is_none());
        assert_eq!(decoded.pid, Some(42));
    }

    #[test]
    fn service_key_round_trip_preserves_instance_namespace() {
        let instance = "00000000-0000-4000-8000-000000000001"
            .parse()
            .expect("valid project instance ID");
        let key = ServiceKey::new(instance, "web");
        let mut state = service_state(None);
        state.service_key = Some(key.clone());

        let encoded = serde_json::to_vec(&state).expect("serialize keyed service state");
        let decoded: PersistedServiceState =
            serde_json::from_slice(&encoded).expect("deserialize keyed service state");

        assert_eq!(decoded.service_key, Some(key));
    }

    #[test]
    fn process_identity_round_trip_preserves_cleanup_authority() {
        for birth in [
            PersistedProcessBirth::Macos {
                start_seconds: 1_234,
                start_microseconds: 567_890,
            },
            PersistedProcessBirth::Linux {
                boot_id: "test-boot".to_owned(),
                start_ticks: 98_765,
            },
        ] {
            let identity = PersistedProcessIdentity {
                birth: Some(birth),
                process_group_id: 42,
                executable: Some(PathBuf::from("/bin/example")),
            };
            let encoded = serde_json::to_vec(&service_state(Some(identity.clone())))
                .expect("serialize fingerprinted service state");
            let decoded: PersistedServiceState =
                serde_json::from_slice(&encoded).expect("deserialize fingerprinted service state");

            assert_eq!(decoded.process_identity, Some(identity));
        }
    }

    #[test]
    fn legacy_seconds_only_process_identity_decodes_without_cleanup_authority() {
        let value = serde_json::json!({
            "name": "example:web",
            "config": crate::config::LocaldConfig::default(),
            "path": "/tmp/example",
            "pid": 42,
            "process_identity": {
                "start_time": 1234,
                "process_group_id": 42,
                "executable": "/bin/example"
            },
            "container_id": null,
            "port": 3000,
            "status": "running",
            "health_status": "Healthy",
            "health_source": "Tcp"
        });

        let decoded: PersistedServiceState =
            serde_json::from_value(value).expect("deserialize legacy process identity");
        let identity = decoded
            .process_identity
            .expect("preserve legacy process identity diagnostics");

        assert!(identity.birth.is_none());
        assert_eq!(identity.process_group_id, 42);
        assert_eq!(identity.executable, Some(PathBuf::from("/bin/example")));
    }

    #[test]
    fn persisted_service_state_serializes_only_ownership_ledger_fields() {
        let value = serde_json::to_value(service_state(None)).expect("serialize ownership ledger");
        let object = value
            .as_object()
            .expect("ownership ledger is a JSON object");
        assert!(!object.contains_key("config"));
        assert!(!object.contains_key("port"));
        assert!(!object.contains_key("health_status"));
        assert!(!object.contains_key("health_source"));
        assert_eq!(
            object.get("name").and_then(serde_json::Value::as_str),
            Some("example:web")
        );
        assert_eq!(
            object.get("pid").and_then(serde_json::Value::as_u64),
            Some(42)
        );
    }
}
