use crate::attachments::{
    AttachmentSource, EditorSession, ManualCliSession, ProjectFilter, ProjectListEntry,
    ProjectStatusInfo,
};
use crate::availability::{AvailabilityReason, DemandKey, ProjectLifecycleState};
use crate::config::{ServiceConfig, TypedServiceConfig};
use crate::identity::ProjectInstanceId;
use crate::state::{HealthSource, HealthStatus, ServiceState};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Maximum encoded size of one daemon IPC request.
pub const MAX_IPC_REQUEST_BYTES: usize = 64 * 1024;

/// Represents the stream a log message came from.
///
/// # Example
/// ```rust
/// use locald_core::ipc::LogStream;
/// let stream = LogStream::Stdout;
/// assert_eq!(stream.to_string(), "stdout");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    Stdout,
    Stderr,
}

/// The type of a service.
///
/// # Example
/// ```rust
/// use locald_core::ipc::ServiceType;
/// let service_type = ServiceType::Exec;
/// assert_eq!(service_type.to_string(), "exec");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum ServiceType {
    /// A generic executable service.
    #[default]
    Exec,
    /// A managed Postgres database service.
    Postgres,
    /// A background worker service (no port).
    Worker,
    /// A container-based service.
    Container,
    /// A static site service.
    Site,
    /// A stable service identity fulfilled by an authenticated external
    /// publisher rather than a locald-owned process.
    Published,
}

impl std::fmt::Display for ServiceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exec => write!(f, "exec"),
            Self::Postgres => write!(f, "postgres"),
            Self::Worker => write!(f, "worker"),
            Self::Container => write!(f, "container"),
            Self::Site => write!(f, "site"),
            Self::Published => write!(f, "published"),
        }
    }
}

impl From<&ServiceConfig> for ServiceType {
    fn from(config: &ServiceConfig) -> Self {
        match config {
            ServiceConfig::Typed(typed) => match typed {
                TypedServiceConfig::Exec(_) => Self::Exec,
                TypedServiceConfig::Postgres(_) => Self::Postgres,
                TypedServiceConfig::Worker(_) => Self::Worker,
                TypedServiceConfig::Container(_) => Self::Container,
                TypedServiceConfig::Site(_) => Self::Site,
                TypedServiceConfig::Published(_) => Self::Published,
            },
            ServiceConfig::Legacy(_) => Self::Exec,
        }
    }
}

/// Reachability state for a declared published service.
///
/// b.3.3 persists the declaration and can therefore report waiting, paused,
/// and missing states. The remaining states are part of the stable response
/// contract and become reachable when publisher leases and health-gated
/// routing land in the following slices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PublicationState {
    WaitingForPublisher,
    CheckingEndpoint,
    EndpointUnhealthy,
    Ready,
    RoutePaused,
    InstanceMissing,
}

impl std::fmt::Display for PublicationState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::WaitingForPublisher => "waiting_for_publisher",
            Self::CheckingEndpoint => "checking_endpoint",
            Self::EndpointUnhealthy => "endpoint_unhealthy",
            Self::Ready => "ready",
            Self::RoutePaused => "route_paused",
            Self::InstanceMissing => "instance_missing",
        })
    }
}

/// Privacy-safe publication status for one externally fulfilled service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PublicationStatus {
    pub state: PublicationState,
    /// Stable locald-owned semantic origin. This never contains the private
    /// upstream endpoint.
    pub origin: String,
    pub explanation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

impl std::fmt::Display for LogStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdout => write!(f, "stdout"),
            Self::Stderr => write!(f, "stderr"),
        }
    }
}

/// Status information for a single service.
///
/// # Example
/// ```rust
/// use locald_core::ipc::{ServiceStatus, ServiceType};
/// use locald_core::state::{ServiceState, HealthStatus, HealthSource};
///
/// let status = ServiceStatus {
///     open_url: None,
///     name: "web".to_string(),
///     instance_id: None,
///     service_name: None,
///     service_type: ServiceType::Exec,
///     pid: Some(1234),
///     port: Some(8080),
///     status: ServiceState::Running,
///     url: Some("http://web.local".to_string()),
///     connection_url: Some("http://localhost:8080".to_string()),
///     domain: Some("web.local".to_string()),
///     health_status: HealthStatus::Healthy,
///     health_source: HealthSource::Http,
///     path: None,
///     workspace: None,
///     constellation: None,
///     warnings: vec![],
///     publication: None,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServiceStatus {
    /// Optional browser destination within the service origin. Older clients
    /// continue using `url`, which retains its semantic-origin contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_url: Option<String>,
    /// The unique name of the service (e.g., "project:web").
    pub name: String,
    /// The physical project instance that owns this service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub instance_id: Option<ProjectInstanceId>,
    /// The configured service name within the owning project instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// The type of service (exec, postgres, worker, container, site).
    #[serde(default)]
    pub service_type: ServiceType,
    /// The process ID of the service, if running.
    pub pid: Option<u32>,
    /// The port the service is listening on, if any.
    pub port: Option<u16>,
    /// The current state of the service (running/stopped).
    pub status: ServiceState,
    /// The public URL for the service, if applicable.
    pub url: Option<String>,
    /// The connection URL for the service (e.g., postgres:// for databases, http://localhost:port for others).
    #[serde(default)]
    pub connection_url: Option<String>,
    /// The domain name for the service, if configured.
    pub domain: Option<String>,
    /// The health status of the service.
    #[serde(default)]
    pub health_status: HealthStatus,
    /// The source of the health check information.
    #[serde(default)]
    pub health_source: HealthSource,
    /// The file system path to the service's project root.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// The name of the workspace the service belongs to.
    #[serde(default)]
    pub workspace: Option<String>,
    /// The name of the constellation the service belongs to.
    #[serde(default)]
    pub constellation: Option<String>,
    /// Any warnings associated with the service (e.g. port mismatch).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// External-fulfillment state for a published service. Managed services
    /// omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<PublicationStatus>,
}

/// The terminal state returned by a successful project ensure operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnsureProjectState {
    /// Every required service satisfied its authoritative readiness contract.
    Ready,
}

/// Privacy-safe service status returned by a project ensure operation.
///
/// Internal service ports, PIDs, paths, and demand identities stay out of this
/// projection. Standard mode returns the semantic routed HTTPS URL without an
/// explicit port. Explicit sandbox mode includes its advertised HTTPS port so
/// the returned URL remains reachable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnsuredServiceStatus {
    pub name: String,
    #[serde(default)]
    pub service_type: ServiceType,
    pub status: ServiceState,
    #[serde(default)]
    pub health_status: HealthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<PublicationStatus>,
}

/// Final status and routed HTTPS URLs returned after ensuring one project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnsureProjectResult {
    pub project_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    pub state: EnsureProjectState,
    #[serde(default)]
    pub services: Vec<EnsuredServiceStatus>,
    #[serde(default)]
    pub urls: Vec<String>,
}

/// Privacy-safe terminal status when a later lifecycle decision supersedes an
/// in-flight project ensure.
///
/// This response deliberately omits instance IDs, convergence decisions,
/// ports, PIDs, demand identities, and activity generations. Callers receive
/// only enough authoritative state to explain why readiness was not reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnsureProjectSuperseded {
    pub project_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    pub state: ProjectLifecycleState,
    #[serde(default)]
    pub reasons: Vec<AvailabilityReason>,
}

/// A log entry from a service.
///
/// # Example
/// ```rust
/// use locald_core::ipc::{LogEntry, LogStream};
///
/// let entry = LogEntry {
///     timestamp: 1678886400,
///     service: "web".to_string(),
///     instance_id: None,
///     service_name: None,
///     service_domain: None,
///     stream: LogStream::Stdout,
///     message: "Server started".to_string(),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LogEntry {
    /// The timestamp of the log entry (Unix epoch seconds).
    pub timestamp: i64,
    /// The name of the service that generated the log.
    pub service: String,
    /// The physical project instance that generated the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub instance_id: Option<ProjectInstanceId>,
    /// The configured service name within the owning project instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// The canonical semantic domain for this exact project service instance.
    ///
    /// This is the stable, human-readable worktree discriminator used for log
    /// presentation. Machine filtering continues to use `instance_id` and
    /// `service_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_domain: Option<String>,
    /// The stream the log came from (stdout/stderr).
    pub stream: LogStream,
    /// The log message content.
    pub message: String,
}

/// Metrics for a service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServiceMetrics {
    /// The name of the service.
    pub name: String,
    /// The physical project instance measured by this sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub instance_id: Option<ProjectInstanceId>,
    /// The configured service name within the owning project instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// CPU usage percentage (0.0 - 100.0 * cores).
    pub cpu_percent: f32,
    /// Memory usage in bytes.
    pub memory_bytes: u64,
    /// Timestamp of the metric (Unix epoch seconds).
    pub timestamp: i64,
}

/// Runtime identity for the daemon currently serving IPC requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonIdentity {
    /// The daemon build version.
    pub version: String,
    /// The daemon process id.
    pub pid: u32,
    /// The executable path for the running daemon process.
    pub executable: PathBuf,
}

/// The mode for log streaming.
///
/// # Example
/// ```rust
/// use locald_core::ipc::LogMode;
/// let mode = LogMode::Follow;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum LogMode {
    /// Follow the log stream (like `tail -f`).
    Follow,
    /// Return a snapshot of recent logs and exit.
    #[default]
    Snapshot,
}

/// Requests sent from the CLI to the Server.
///
/// # Example
/// ```rust
/// use locald_core::ipc::{IpcRequest, LogMode};
///
/// let req = IpcRequest::Logs {
///     service: Some("web".to_string()),
///     project_path: None,
///     mode: LogMode::Follow,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum IpcRequest {
    /// Start or reuse a detached local command draft.
    TryProject {
        project_path: PathBuf,
        command: String,
        name: String,
        launch_path: String,
    },
    /// Save this checkout's draft without changing its runtime or availability.
    SaveDraft {
        project_path: PathBuf,
        configuration: String,
    },
    /// Stop and discard this checkout's unsaved declaration.
    DiscardDraft { project_path: PathBuf },
    /// Check if the server is alive.
    ///
    /// **Response:** `IpcResponse::Pong`
    Ping,
    /// Get the server version.
    ///
    /// **Response:** `IpcResponse::Version(String)`
    GetVersion,
    /// Get the daemon runtime identity.
    ///
    /// **Response:** `IpcResponse::DaemonIdentity(DaemonIdentity)`
    GetDaemonIdentity,
    /// Start a project or service at the given path.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    Start {
        /// The path to the project root or configuration file.
        project_path: PathBuf,
        /// Enable verbose output for build steps.
        #[serde(default)]
        verbose: bool,
        /// The invoking CLI's trusted host-process search path.
        ///
        /// The daemon accepts this value only after authenticating the local
        /// IPC peer. Older clients omit it and cannot establish launch
        /// context for host-process services.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_path: Option<String>,
        /// Retry-stable log-following CLI session paired with this Start.
        ///
        /// Current following clients provide it so the daemon can journal the
        /// compatibility owner and both of its demands before convergence.
        /// Older clients omit it after publishing a generic CLI attachment;
        /// the daemon pairs that owner through kernel-authenticated peer PID.
        /// Non-following clients omit it without a process attachment and
        /// receive the ordinary Manual CLI demand.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manual_cli_session: Option<ManualCliSession>,
    },
    /// Stop a service by name.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    Stop { name: String },
    /// Restart a service by name.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    Restart { name: String },
    /// Reset a service (stop and clear data) by name.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    Reset { name: String },
    /// Stop all locald-managed services without pausing project availability.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    StopAll,
    /// Restart all running services.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    RestartAll,
    /// Get the status of all services.
    ///
    /// **Response:** `IpcResponse::Status(Vec<ServiceStatus>)`
    Status,
    /// Synchronize the hosts file from the daemon-owned domain index.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    SyncHosts,
    /// Read the authoritative hostnames that require hosts-file mappings.
    ///
    /// **Response:** `IpcResponse::HostsDomains`
    GetHostsDomains,
    /// Shut down the server.
    ///
    /// **Response:** `IpcResponse::Ok`
    Shutdown,
    /// Stream logs for a service.
    ///
    /// **Response:** Newline-delimited JSON. Successful records are `LogEntry`
    /// values; project-resolution failures are sent as `IpcResponse::Error`.
    Logs {
        /// Optional service name filter.
        service: Option<String>,
        /// Optional project locator used to exclude unrelated project logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_path: Option<PathBuf>,
        /// The mode for log streaming (Follow or Snapshot).
        #[serde(default)]
        mode: LogMode,
    },
    /// Get the AI context (current state).
    ///
    /// **Response:** `IpcResponse::AiContext(String)`
    AiContext,
    /// Get the JSON schema for the configuration.
    ///
    /// **Response:** `IpcResponse::AiSchema(String)`
    AiSchema,
    /// List projects in the registry.
    ///
    /// **Response:** `IpcResponse::RegistryList(Vec<ProjectEntry>)`
    RegistryList,
    /// Pin a project in the registry.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    RegistryPin {
        /// The path to the project to pin.
        project_path: PathBuf,
    },
    /// Unpin a project from the registry.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    RegistryUnpin {
        /// The path to the project to unpin.
        project_path: PathBuf,
    },
    /// Forget missing catalog records while preserving project data.
    ///
    /// **Response:** `IpcResponse::RegistryCleaned(usize)`
    RegistryClean,
    /// Register a project attachment.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    ProjectAttach {
        /// The path to the project to attach.
        project_path: PathBuf,
        /// The source of the attachment.
        source: AttachmentSource,
        /// Whether this is a standalone attach rather than the prelude to an
        /// older client's streamed Start request.
        ///
        /// This affects only generic CLI compatibility owners. Editor owners
        /// always converge immediately. Older clients omit the field.
        #[serde(default)]
        standalone: bool,
    },
    /// Remove a project attachment.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    ProjectDetach {
        /// The path to the project to detach.
        project_path: PathBuf,
        /// Optional attachment source filter.
        #[serde(default)]
        source: Option<AttachmentSource>,
    },
    /// Get the status of a project.
    ///
    /// **Response:** `IpcResponse::ProjectStatus(ProjectStatusInfo)`
    ProjectStatus {
        /// The path to the project to inspect.
        project_path: PathBuf,
    },
    /// Stop every locald-managed service in one project, then start them in
    /// declared dependency order. Externally published services remain untouched.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    ProjectRestart {
        /// The path to the project to restart.
        project_path: PathBuf,
    },
    /// List known projects with attachment state.
    ///
    /// **Response:** `IpcResponse::ProjectList(Vec<ProjectListEntry>)`
    ProjectList {
        /// Optional filter for list results.
        #[serde(default)]
        filter: Option<ProjectFilter>,
    },
    /// Semantically activate or refocus one authenticated VS Code window,
    /// converge its project, and wait for readiness.
    ///
    /// **Response:** `IpcResponse::ProjectEnsured(EnsureProjectResult)` or
    /// `IpcResponse::ProjectEnsureSuperseded(EnsureProjectSuperseded)`
    EditorEnsureProject {
        /// The path to the project root or configuration file.
        project_path: PathBuf,
        /// Private editor provenance validated against the IPC peer.
        editor: EditorSession,
    },
    /// Passively renew one live VS Code window demand.
    ///
    /// This never creates an owner or crosses a project pause.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    EditorRenewProject {
        /// The path to the project root or configuration file.
        project_path: PathBuf,
        /// Private editor provenance validated against the IPC peer.
        editor: EditorSession,
    },
    /// Release one authenticated VS Code window demand.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    EditorReleaseProject {
        /// The path to the project root or configuration file.
        project_path: PathBuf,
        /// Private editor provenance validated against the IPC peer.
        editor: EditorSession,
    },
    /// Inspect the project ambiently associated with an authenticated agent
    /// conversation without creating availability demand or starting services.
    ///
    /// **Response:** `IpcResponse::AgentProject(AgentProjectStatus)`
    AgentInspectProject {
        /// Private host context derived by the locald MCP adapter.
        context: crate::AgentWorkspaceContext,
    },
    /// Semantically ensure the project ambiently associated with an
    /// authenticated agent conversation and wait for readiness.
    ///
    /// **Response:** `IpcResponse::AgentProject(AgentProjectStatus)`
    AgentEnsureProject {
        /// Private host context derived by the locald MCP adapter.
        context: crate::AgentWorkspaceContext,
        /// Trusted host-process search path inherited by the adapter. It seeds
        /// launch context only when the project has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_path: Option<String>,
    },
    /// Resolve the stable physical project identity fenced into publisher
    /// operations without registering, starting, or attaching to the project.
    ///
    /// The daemon authenticates this ordinary local IPC request as the same
    /// operating-system user. Git-backed projects can resolve before their
    /// first catalog registration because their identity lives in Git
    /// administrative metadata.
    ///
    /// **Response:** `IpcResponse::PublishedEndpointProject(ProjectInstanceId)`
    ResolvePublishedEndpointProject {
        /// Absolute UTF-8 path used only as a server-side project locator.
        project_locator: PathBuf,
    },
    /// Discover the dedicated versioned publisher transport through the
    /// authenticated ordinary daemon socket.
    ///
    /// **Response:** `IpcResponse::PublishedEndpointProtocolInfo` when the
    /// transport is active, or `IpcResponse::PublishedEndpointProtocolUnavailable`
    /// while it is not being advertised.
    GetPublishedEndpointProtocolInfo,
    /// Acquire or renew one semantic demand, converge the project, and wait
    /// until every required service is ready.
    ///
    /// **Response:** `IpcResponse::ProjectEnsured(EnsureProjectResult)` or
    /// `IpcResponse::ProjectEnsureSuperseded(EnsureProjectSuperseded)`
    EnsureProject {
        /// The path to the project root or configuration file.
        project_path: PathBuf,
        /// An ownerless semantic demand. Trusted editor and agent adapters
        /// derive owner-bearing demands server-side from authenticated context.
        demand: DemandKey,
        /// Stream boot and build events before the final readiness response.
        #[serde(default)]
        verbose: bool,
        /// Trusted host-process search path supplied by an explicit local CLI
        /// ensure. The daemon authenticates the IPC peer before accepting it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_path: Option<String>,
    },
    /// Passively renew a live semantic demand without crossing a pause barrier.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    RenewProjectDemand {
        /// The path to the project root or configuration file.
        project_path: PathBuf,
        /// An ownerless demand previously acquired through `EnsureProject`.
        demand: DemandKey,
    },
    /// Pause a project through its current activity generation.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    PauseProject {
        /// The path to the project root or configuration file.
        project_path: PathBuf,
    },
    /// Enable or disable daemon-owned Always On policy.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    SetAlwaysOn {
        /// The path to the project root or configuration file.
        project_path: PathBuf,
        enabled: bool,
    },
    /// Force-start services for a project.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    ProjectForceStart {
        /// The path to the project to start.
        project_path: PathBuf,
    },
    /// Force-stop services for a project.
    ///
    /// **Response:** `IpcResponse::Ok` or `IpcResponse::Error`
    ProjectForceStop {
        /// The path to the project to stop.
        project_path: PathBuf,
    },
    /// Get the resolved environment variables for a service.
    ///
    /// **Response:** `IpcResponse::ServiceEnv(HashMap<String, String>)`
    GetServiceEnv { name: String },
    /// Run an ephemeral container.
    ///
    /// **Response:** `IpcResponse::Ok` (detached) or Stream of `Event::Log` (attached)
    RunContainer {
        /// The image to run (e.g., "alpine:latest").
        image: String,
        /// The command to run in the container.
        command: Option<Vec<String>>,
        /// Whether to run in interactive mode (TTY).
        #[serde(default)]
        interactive: bool,
        /// Whether to run in detached mode.
        #[serde(default)]
        detached: bool,
    },
}

/// Responses sent from the Server to the CLI.
///
/// # Example
/// ```rust
/// use locald_core::ipc::IpcResponse;
/// let res = IpcResponse::Ok;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum IpcResponse {
    /// Response to Ping.
    Pong,
    /// Response to GetVersion.
    Version(String),
    /// Response to GetDaemonIdentity.
    DaemonIdentity(DaemonIdentity),
    /// Generic success response.
    Ok,
    /// Response to Status request.
    Status(Vec<ServiceStatus>),
    /// Authoritative exact hostnames that require hosts-file mappings.
    HostsDomains(Vec<crate::DomainName>),
    /// Generic error response.
    Error(String),
    /// Response to AiContext request.
    AiContext(String),
    /// Response to AiSchema request.
    AiSchema(String),
    /// Response to RegistryList request.
    RegistryList(Vec<crate::registry::ProjectEntry>),
    /// Response to RegistryClean request.
    RegistryCleaned(usize),
    /// Response to GetServiceEnv request.
    ServiceEnv(std::collections::HashMap<String, String>),
    /// Response to ProjectStatus request.
    ProjectStatus(ProjectStatusInfo),
    /// Response to ProjectList request.
    ProjectList(Vec<ProjectListEntry>),
    /// Privacy-safe project state for an ambient agent conversation.
    AgentProject(crate::AgentProjectStatus),
    /// Stable physical identity resolved for an authenticated endpoint
    /// publisher. The caller carries this value as a fence; it never selects
    /// project authority by itself.
    PublishedEndpointProject(#[schemars(with = "String")] ProjectInstanceId),
    /// Exact dedicated-transport discovery information. This response is
    /// reachable only after the publisher listener has been activated.
    PublishedEndpointProtocolInfo(locald_publisher_protocol::PublishedEndpointProtocolInfo),
    /// The daemon is reachable but is not advertising a complete publisher
    /// transport. This response intentionally carries no socket or epoch.
    PublishedEndpointProtocolUnavailable,
    /// Response to EnsureProject request.
    ProjectEnsured(EnsureProjectResult),
    /// A later lifecycle decision prevented EnsureProject from reaching Ready.
    ProjectEnsureSuperseded(EnsureProjectSuperseded),
}

/// Events broadcasted by the Server.
///
/// # Example
/// ```rust
/// use locald_core::ipc::{Event, LogEntry, LogStream};
///
/// let event = Event::Log(LogEntry {
///     timestamp: 123,
///     service: "web".to_string(),
///     instance_id: None,
///     service_name: None,
///     service_domain: None,
///     stream: LogStream::Stdout,
///     message: "hello".to_string(),
/// });
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data")]
pub enum Event {
    /// The server is about to send the current recent-log snapshot.
    LogReplayStarted,
    /// A new log entry.
    Log(LogEntry),
    /// The recent-log snapshot is complete; following logs are live.
    LogReplayFinished,
    /// One exact project instance retired and its dashboard log history should
    /// leave the live observability surface.
    LogInstanceRetired(#[schemars(with = "String")] ProjectInstanceId),
    /// A service status update.
    ServiceUpdate(Box<ServiceStatus>),
    /// The authoritative service list or a catalog-backed status projection
    /// changed and should be fetched again.
    ServiceListChanged,
    /// Service metrics update.
    Metrics(ServiceMetrics),
}

/// Events emitted during the boot process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data")]
pub enum BootEvent {
    /// A step has started.
    StepStarted { id: String, description: String },
    /// Progress update for a step.
    StepProgress { id: String, message: String },
    /// A step has finished.
    StepFinished {
        id: String,
        result: Result<(), String>,
    },
    /// Log output associated with a step.
    Log {
        id: String,
        line: String,
        stream: LogStream,
    },
}

impl ServiceStatus {
    /// Create a new ServiceStatus with default values.
    ///
    /// # Example
    /// ```
    /// use locald_core::ipc::ServiceStatus;
    /// use locald_core::state::ServiceState;
    ///
    /// let status = ServiceStatus::new("web", ServiceState::Running);
    /// assert_eq!(status.name, "web");
    /// assert_eq!(status.status, ServiceState::Running);
    /// ```
    pub fn new(name: impl Into<String>, status: ServiceState) -> Self {
        Self {
            name: name.into(),
            open_url: None,
            instance_id: None,
            service_name: None,
            service_type: ServiceType::default(),
            pid: None,
            port: None,
            status,
            url: None,
            connection_url: None,
            domain: None,
            health_status: HealthStatus::Unknown,
            health_source: HealthSource::None,
            path: None,
            workspace: None,
            constellation: None,
            warnings: Vec::new(),
            publication: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EnsureProjectResult, EnsureProjectState, EnsureProjectSuperseded, EnsuredServiceStatus,
        IpcRequest, IpcResponse, LogMode, ServiceType,
    };
    use crate::agent::{
        AGENT_ADAPTER_PROTOCOL_VERSION, AgentConversationKey, AgentProjectRegistration,
        AgentProjectStatus, AgentServiceStatus, AgentWorkspaceContext,
    };
    use crate::attachments::{AttachmentSource, EditorSession};
    use crate::availability::{AvailabilityReason, DemandKey, ProjectLifecycleState};
    use crate::state::{HealthStatus, ServiceState};
    use std::path::PathBuf;

    #[test]
    fn legacy_project_attach_defaults_to_a_start_prelude() {
        let mut encoded = serde_json::to_value(IpcRequest::ProjectAttach {
            project_path: PathBuf::from("/project"),
            source: AttachmentSource::CLI { pid: 42 },
            standalone: true,
        })
        .expect("serialize project attachment");
        encoded
            .get_mut("ProjectAttach")
            .and_then(serde_json::Value::as_object_mut)
            .expect("project attachment payload")
            .remove("standalone");

        let decoded: IpcRequest =
            serde_json::from_value(encoded).expect("deserialize legacy project attachment");

        assert!(matches!(
            decoded,
            IpcRequest::ProjectAttach {
                source: AttachmentSource::CLI { pid: 42 },
                standalone: false,
                ..
            }
        ));
    }

    #[test]
    fn ensure_project_round_trips_ownerless_demand_and_sanitized_result() {
        let request = IpcRequest::EnsureProject {
            project_path: PathBuf::from("/project/locald.toml"),
            demand: DemandKey::manual_cli(),
            verbose: true,
            launch_path: Some("/opt/homebrew/bin:/usr/bin".to_owned()),
        };
        let encoded = serde_json::to_value(&request).expect("serialize ensure request");
        let request: IpcRequest =
            serde_json::from_value(encoded).expect("deserialize ensure request");
        assert!(matches!(
            request,
            IpcRequest::EnsureProject { verbose: true, .. }
        ));

        let response = IpcResponse::ProjectEnsured(EnsureProjectResult {
            project_path: PathBuf::from("/project"),
            project_name: Some("project".to_owned()),
            state: EnsureProjectState::Ready,
            services: vec![EnsuredServiceStatus {
                name: "project:web".to_owned(),
                service_type: ServiceType::Exec,
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
                url: Some("https://project.localhost".to_owned()),
                publication: None,
            }],
            urls: vec!["https://project.localhost".to_owned()],
        });
        let encoded = serde_json::to_value(&response).expect("serialize ensure response");
        let rendered = encoded.to_string();
        assert!(!rendered.contains("private-conversation"));
        assert!(!rendered.contains("\"pid\""));
        assert!(!rendered.contains("\"port\""));
        let decoded: IpcResponse =
            serde_json::from_value(encoded).expect("deserialize ensure response");
        assert_eq!(decoded, response);
    }

    #[test]
    fn ensure_supersession_round_trips_only_privacy_safe_lifecycle_context() {
        let response = IpcResponse::ProjectEnsureSuperseded(EnsureProjectSuperseded {
            project_path: PathBuf::from("/project"),
            project_name: Some("project".to_owned()),
            state: ProjectLifecycleState::Paused,
            reasons: vec![AvailabilityReason {
                code: "paused".to_owned(),
                message: "The project is paused through its current activity.".to_owned(),
            }],
        });

        let encoded = serde_json::to_value(&response).expect("serialize superseded ensure");
        let rendered = encoded.to_string();
        assert!(rendered.contains("\"state\":\"paused\""));
        assert!(rendered.contains("\"code\":\"paused\""));
        for private_field in [
            "\"pid\"",
            "\"port\"",
            "instance_id",
            "generation",
            "decision",
            "private-conversation",
        ] {
            assert!(
                !rendered.contains(private_field),
                "supersession response leaked `{private_field}`: {rendered}"
            );
        }
        let decoded: IpcResponse =
            serde_json::from_value(encoded).expect("deserialize superseded ensure");
        assert_eq!(decoded, response);
    }

    #[test]
    fn editor_lifecycle_requests_round_trip_private_host_provenance() {
        let project_path = PathBuf::from("/project");
        let editor =
            EditorSession::new("window-a".to_owned(), 42).expect("construct editor session");
        let requests = [
            IpcRequest::EditorEnsureProject {
                project_path: project_path.clone(),
                editor: editor.clone(),
            },
            IpcRequest::EditorRenewProject {
                project_path: project_path.clone(),
                editor: editor.clone(),
            },
            IpcRequest::EditorReleaseProject {
                project_path,
                editor,
            },
        ];

        for request in requests {
            assert!(
                !format!("{request:?}").contains("window-a"),
                "daemon request logging must redact the private window identity"
            );
            let encoded = serde_json::to_value(&request).expect("serialize editor request");
            let rendered = encoded.to_string();
            assert!(rendered.contains("window-a"));
            assert!(!rendered.contains("\"demand\""));
            assert!(!rendered.contains("\"owner\""));
            let decoded: IpcRequest =
                serde_json::from_value(encoded).expect("deserialize editor request");
            assert_eq!(decoded, request);
        }
    }

    #[test]
    fn project_restart_round_trips_its_exact_locator() {
        let request = IpcRequest::ProjectRestart {
            project_path: PathBuf::from("/work/project"),
        };

        let encoded = serde_json::to_value(&request).expect("serialize project restart");
        let decoded: IpcRequest =
            serde_json::from_value(encoded).expect("deserialize project restart");

        assert_eq!(decoded, request);
    }

    #[test]
    fn published_endpoint_project_resolution_round_trips_its_identity_fence() {
        let request = IpcRequest::ResolvePublishedEndpointProject {
            project_locator: PathBuf::from("/work/project"),
        };
        let response = IpcResponse::PublishedEndpointProject(
            "2f94e30c-f910-4f44-9bd3-e62a0b339ea5"
                .parse()
                .expect("parse project instance identity"),
        );

        let encoded_request = serde_json::to_value(&request).expect("serialize resolution");
        assert_eq!(
            encoded_request,
            serde_json::json!({
                "ResolvePublishedEndpointProject": {
                    "project_locator": "/work/project"
                }
            })
        );
        let decoded_request: IpcRequest =
            serde_json::from_value(encoded_request).expect("deserialize resolution");
        let encoded_response = serde_json::to_value(&response).expect("serialize identity");
        assert_eq!(
            encoded_response,
            serde_json::json!({
                "PublishedEndpointProject": "2f94e30c-f910-4f44-9bd3-e62a0b339ea5"
            })
        );
        let decoded_response: IpcResponse =
            serde_json::from_value(encoded_response).expect("deserialize identity");

        assert_eq!(decoded_request, request);
        assert_eq!(decoded_response, response);
    }

    #[test]
    fn publisher_protocol_discovery_round_trips_active_and_inactive_states() {
        use locald_publisher_protocol::{AbsolutePath, DaemonEpoch, PublishedEndpointProtocolInfo};

        let request = IpcRequest::GetPublishedEndpointProtocolInfo;
        let info = PublishedEndpointProtocolInfo::v1(
            DaemonEpoch::from_bytes([3; 16]),
            AbsolutePath::parse("/tmp/locald-data/run/publisher-v1.sock")
                .expect("parse publisher socket"),
        );
        let encoded_request = serde_json::to_value(&request).expect("serialize discovery");
        assert_eq!(
            encoded_request,
            serde_json::json!("GetPublishedEndpointProtocolInfo")
        );
        let decoded_request: IpcRequest =
            serde_json::from_value(encoded_request).expect("deserialize discovery");
        assert_eq!(decoded_request, request);

        let active = IpcResponse::PublishedEndpointProtocolInfo(info.clone());
        let encoded_active = serde_json::to_value(&active).expect("serialize active discovery");
        assert_eq!(
            encoded_active,
            serde_json::json!({
                "PublishedEndpointProtocolInfo": {
                    "protocol_version": 1,
                    "daemon_epoch": info.daemon_epoch().expose_secret(),
                    "publisher_socket": "/tmp/locald-data/run/publisher-v1.sock",
                    "preparation_timeout_ms": 60_000,
                    "attempt_ttl_ms": 15_000,
                    "lease_ttl_ms": 30_000,
                    "renew_target_ms": 10_000,
                    "wait_timeout_ms": 30_000,
                    "frame_timeout_ms": 5_000
                }
            })
        );
        let decoded_active: IpcResponse =
            serde_json::from_value(encoded_active).expect("deserialize active discovery");
        assert_eq!(decoded_active, active);

        let inactive = IpcResponse::PublishedEndpointProtocolUnavailable;
        let encoded_inactive =
            serde_json::to_value(&inactive).expect("serialize inactive discovery");
        assert_eq!(
            encoded_inactive,
            serde_json::json!("PublishedEndpointProtocolUnavailable")
        );
        let decoded_inactive: IpcResponse =
            serde_json::from_value(encoded_inactive).expect("deserialize inactive discovery");
        assert_eq!(decoded_inactive, inactive);
    }

    #[test]
    fn agent_requests_and_status_round_trip_without_raw_private_provenance() {
        let private_identity = "issuer=codex;conversation=private-agent-thread";
        let context = AgentWorkspaceContext {
            protocol_version: AGENT_ADAPTER_PROTOCOL_VERSION,
            conversation: AgentConversationKey::digest(private_identity)
                .expect("digest private conversation"),
            workspace_roots: vec![PathBuf::from("/workspace")],
            sandbox_cwd: None,
            process_cwd: Some(PathBuf::from("/workspace")),
        };
        let requests = [
            IpcRequest::AgentInspectProject {
                context: context.clone(),
            },
            IpcRequest::AgentEnsureProject {
                context,
                launch_path: Some("/usr/bin:/bin".to_owned()),
            },
        ];

        for request in requests {
            let encoded = serde_json::to_value(&request).expect("serialize agent request");
            let rendered = encoded.to_string();
            assert!(!rendered.contains(private_identity));
            assert!(!rendered.contains("private-agent-thread"));
            let decoded: IpcRequest =
                serde_json::from_value(encoded).expect("deserialize agent request");
            assert_eq!(decoded, request);
        }

        let response = IpcResponse::AgentProject(AgentProjectStatus {
            registration: AgentProjectRegistration::Registered,
            project_path: PathBuf::from("/workspace"),
            project_name: Some("workspace".to_owned()),
            worktree: None,
            availability: None,
            services: vec![AgentServiceStatus {
                name: "web".to_owned(),
                service_type: ServiceType::Exec,
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
                url: Some("https://workspace.localhost".to_owned()),
                publication: None,
            }],
            urls: vec!["https://workspace.localhost".to_owned()],
        });
        let encoded = serde_json::to_value(&response).expect("serialize agent response");
        let rendered = encoded.to_string();
        for forbidden in [
            "\"pid\"",
            "\"port\"",
            "instance_id",
            "demand_id",
            "activity_generation",
            "private-agent-thread",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "agent response leaked `{forbidden}`: {rendered}"
            );
        }
        let decoded: IpcResponse =
            serde_json::from_value(encoded).expect("deserialize agent response");
        assert_eq!(decoded, response);
    }

    #[test]
    fn legacy_start_and_ensure_requests_default_to_no_launch_context() {
        let start: IpcRequest = serde_json::from_value(serde_json::json!({
            "Start": {
                "project_path": "/project",
                "verbose": false
            }
        }))
        .expect("deserialize legacy Start request");
        assert!(matches!(
            start,
            IpcRequest::Start {
                launch_path: None,
                ..
            }
        ));

        let mut encoded = serde_json::to_value(IpcRequest::EnsureProject {
            project_path: PathBuf::from("/project"),
            demand: DemandKey::manual_cli(),
            verbose: true,
            launch_path: Some("/usr/bin".to_owned()),
        })
        .expect("serialize EnsureProject request");
        let ensure_payload = encoded
            .get_mut("EnsureProject")
            .and_then(serde_json::Value::as_object_mut)
            .expect("EnsureProject payload");
        ensure_payload.remove("launch_path");
        ensure_payload.remove("verbose");
        let ensure: IpcRequest =
            serde_json::from_value(encoded).expect("deserialize legacy EnsureProject request");
        assert!(matches!(
            ensure,
            IpcRequest::EnsureProject {
                launch_path: None,
                verbose: false,
                ..
            }
        ));
    }

    #[test]
    fn legacy_log_requests_default_to_unscoped_status() {
        let request: IpcRequest = serde_json::from_value(serde_json::json!({
            "Logs": {
                "service": "example:web",
                "mode": "snapshot"
            }
        }))
        .expect("deserialize legacy Logs request");

        assert_eq!(
            request,
            IpcRequest::Logs {
                service: Some("example:web".to_owned()),
                project_path: None,
                mode: LogMode::Snapshot,
            }
        );
    }

    #[test]
    fn semantic_lifecycle_requests_round_trip() {
        let project_path = PathBuf::from("/project");
        let demand = DemandKey::manual_cli();
        let requests = [
            IpcRequest::RenewProjectDemand {
                project_path: project_path.clone(),
                demand,
            },
            IpcRequest::PauseProject {
                project_path: project_path.clone(),
            },
            IpcRequest::SetAlwaysOn {
                project_path,
                enabled: true,
            },
        ];

        for request in requests {
            let encoded = serde_json::to_value(&request).expect("serialize lifecycle request");
            let decoded: IpcRequest =
                serde_json::from_value(encoded).expect("deserialize lifecycle request");
            assert_eq!(decoded, request);
        }
    }
}
