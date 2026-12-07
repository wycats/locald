#![allow(clippy::collapsible_if)]
#![allow(clippy::option_if_let_else)]
mod drafts;
mod project_verification;
mod runtime_recovery;
#[cfg(test)]
mod test_hooks;
#[cfg(test)]
use test_hooks::{ConfigPublicationHook, HookPoint, TestCounter, TestHooks};

enum EnsureProjectIntent {
    Demand(DemandKey),
    KeepAvailable,
}
use crate::agent_context::resolve_agent_workspace;
use crate::catalog_publication::{
    CatalogPublicationJournal, CatalogPublicationPhase, CatalogPublicationTransaction,
    catalog_schema_version, ensure_v5_backup, ensure_v5_recovery_backup, host_set_for_catalog,
};
use crate::config_loader::ConfigLoader;
use crate::generated_files::{
    GeneratedFileSet, PreparedGeneratedFileSet, retained_generated_file_set,
};
use crate::health::{HealthMonitor, ReadinessRequirement};
use crate::lifecycle_migration::{
    availability_demand_for_attachment_source, manual_cli_session_demand,
    plan_project_lifecycle_migration,
};
use crate::lifecycle_transaction::{
    AttachmentTransactionImages, CatalogTransactionImages, LegacyV1File, LifecycleJournal,
    LifecycleTransaction, LifecycleTransactionKind, LifecycleTransactionPhase,
    validate_attachment_authority,
};
use crate::plugins;
use crate::port_allocator::{PortAllocator, PortGuard};
#[cfg(test)]
use crate::publication::PublisherAcquisitionPreparation;
use crate::publication::{
    PublisherAuthority, PublisherCandidateAcquisitionPreparation, PublisherPreparationDeadline,
    PublisherPreparationWaiter, PublisherPrincipal, RetainedListenerCapability,
};
use crate::runtime::Runtime;
use crate::state::StateManager;
use anyhow::{Context, Result};
use futures_util::{FutureExt, StreamExt, future::BoxFuture};
use locald_core::attachments::{
    Attachment, AttachmentCompatibilityEvidence, AttachmentSource, AttachmentStore,
    AttachmentStoreSnapshot, EditorSession, ManualCliSession, ProjectFilter, ProjectListEntry,
    ProjectSection, ProjectStatusInfo,
};
use locald_core::config::{LocaldConfig, ServiceConfig, TypedServiceConfig};
use locald_core::ipc::{
    BootEvent, EnsureProjectResult, EnsureProjectState, EnsureProjectSuperseded,
    EnsuredServiceStatus, Event, LogEntry, PublicationState, PublicationStatus, ServiceStatus,
};
use locald_core::registry::Registry;
use locald_core::resolver::ServiceResolver;
use locald_core::service::{
    ListenerName, ServiceContext, ServiceController, ServiceFactory, ServiceKey, ServiceName,
    ServiceRuntimeBindings,
};
#[cfg(test)]
use locald_core::state::PersistedProcessIdentity;
use locald_core::state::{
    HealthSource, HealthStatus, PersistedServiceState, ServerState, ServiceState,
};
use locald_core::{
    AgentConversationKey, AgentProjectRegistration, AgentProjectStatus, AgentServiceStatus,
    AgentWorkspaceContext, AgentWorktreeStatus, AvailabilityBatch, AvailabilityBatchOperation,
    AvailabilityDemandStatus, AvailabilityError, AvailabilityReason, AvailabilityStore,
    CatalogError, CatalogPresence, Clock, ConvergenceDecision, DemandKey, DemandKind, DomainClaim,
    DomainError, DomainIndex, DomainName, DomainPattern, DomainTarget, EnsureDemandResult,
    ProjectAvailability, ProjectAvailabilityStatus, ProjectDiscovery, ProjectInstanceId,
    ProjectInstanceOrigin, ProjectLifecycleState, PublishedHttpHealthPolicy,
    PublishedServiceAdmission, PublishedServiceDeclaration, RenewDemandResult, SemanticOrigin,
    SharedDomainIndex, SystemClock, availability_path, sanitize_project_name_for_dns,
    sanitize_service_name_for_dns,
};
use locald_hosts::HostSet;
use locald_publisher_protocol as publisher_protocol;
#[cfg(test)]
use nix::sys::signal::Signal;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, RwLock, broadcast, watch};
use tracing::{error, info, warn};

const LOG_BUFFER_SIZE: usize = 2000;
// Service commands commonly perform a cold application build before binding
// their endpoint. Keep that work bounded without treating a normal build like
// the much shorter daemon-proxy startup check.
const SERVICE_READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(5);
// Background convergence gives one due retry a bounded projection window at a
// time. Other projects keep their runtime coordinators available for explicit
// lifecycle work while they wait in the daemon-managed retry queue.
const BACKGROUND_SERVICE_READINESS_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);
const AVAILABILITY_MAINTENANCE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const AVAILABILITY_BUSY_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);
const AVAILABILITY_RETRY_DELAYS: [std::time::Duration; 5] = [
    std::time::Duration::from_secs(30),
    std::time::Duration::from_mins(1),
    std::time::Duration::from_mins(2),
    std::time::Duration::from_mins(4),
    std::time::Duration::from_mins(5),
];
const PROXY_READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const SERVICE_READINESS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
const MAX_PUBLISHER_BEGIN_OPERATIONS: usize = 256;

fn domain_target_remains_compatible(
    index: &DomainIndex,
    domain: &DomainName,
    expected: &DomainTarget,
) -> bool {
    let current = index.resolve(domain.as_str());
    match (expected, current) {
        (
            DomainTarget::Service {
                project_instance_id: expected_instance,
                service_name: None,
                ..
            },
            Some(DomainTarget::Service {
                project_instance_id: current_instance,
                ..
            }),
        ) => expected_instance == current_instance,
        (
            DomainTarget::Service {
                project_instance_id: expected_instance,
                service_name: Some(expected_service),
                ..
            },
            Some(DomainTarget::Service {
                project_instance_id: current_instance,
                service_name: Some(current_service),
                ..
            }),
        ) => expected_instance == current_instance && expected_service == current_service,
        _ => current == Some(expected),
    }
}

const fn demand_kind_code(kind: DemandKind) -> &'static str {
    match kind {
        DemandKind::ManualCli => "manual_cli",
        DemandKind::VsCodeWindow => "vs_code_window",
        DemandKind::AgentConversation => "agent_conversation",
        DemandKind::LegacyProcessAttachment => "legacy_process_attachment",
        DemandKind::StoppedPageResume => "stopped_page_resume",
    }
}

// This scope is entered only while holding a shared availability-transition
// permit. It lets a transition admitted before shutdown finish its semantic
// convergence while shutdown's exclusive permit waits to begin teardown.
tokio::task_local! {
    static AVAILABILITY_TRANSITION_ADMITTED: usize;
}

#[derive(Debug)]
struct LogBuffer {
    buffer: VecDeque<LogEntry>,
    capacity: usize,
}

impl LogBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            buffer: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn push(&mut self, entry: LogEntry) {
        if self.buffer.len() >= self.capacity {
            self.buffer.pop_front();
        }
        self.buffer.push_back(entry);
    }

    fn get_all(&self) -> Vec<LogEntry> {
        self.buffer.iter().cloned().collect()
    }
}

#[derive(Debug)]
struct InstanceLogBuffer {
    instance_id: ProjectInstanceId,
    logs: LogBuffer,
}

#[derive(Clone, Debug)]
pub(crate) struct InstanceLogEntry {
    pub(crate) instance_id: ProjectInstanceId,
    pub(crate) entry: LogEntry,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("Service not found")]
pub struct ServiceNotFoundError;

#[derive(Clone, Debug, thiserror::Error)]
#[error("project instance {instance_id} startup was superseded by {decision:?}")]
struct AvailabilityStartSuperseded {
    instance_id: ProjectInstanceId,
    decision: ConvergenceDecision,
    state: ProjectLifecycleState,
    reasons: Vec<AvailabilityReason>,
}

#[derive(Clone, Debug)]
struct AvailabilityConvergenceOutcome {
    decision: ConvergenceDecision,
    availability: ProjectAvailability,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AvailabilityRuntimeIdentity {
    configuration_revision: Option<u64>,
    attempt_generation: u64,
    service_runtimes: BTreeMap<ServiceKey, (u64, bool)>,
}

struct ServiceStatusListSnapshot {
    entries: Vec<(ProjectInstanceId, ServiceStatus)>,
    runtime_identities: HashMap<ProjectInstanceId, AvailabilityRuntimeIdentity>,
}

struct AvailabilityActionFinalization {
    result: Result<()>,
    attempted_runtime_identity: Option<AvailabilityRuntimeIdentity>,
    clear_on_success: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AvailabilityRetryState {
    failure_count: usize,
    /// `None` means an automatic attempt or the background queue has atomically
    /// claimed this instance, so there is no promised attempt time to project.
    next_attempt_at: Option<SystemTime>,
}

#[derive(Debug)]
struct AvailabilityRetryClaim {
    retries: Arc<StdMutex<HashMap<ProjectInstanceId, AvailabilityRetryState>>>,
    runtime_recovery_identities:
        Arc<StdMutex<HashMap<ProjectInstanceId, AvailabilityRuntimeIdentity>>>,
    retry_changed: Arc<Notify>,
    event_sender: broadcast::Sender<Event>,
    clock: SharedAvailabilityClock,
    instance_id: ProjectInstanceId,
    failure_count: usize,
    restore_delay: std::time::Duration,
    detached_retry: Option<AvailabilityRetryState>,
    detached_recovery_identity: Option<AvailabilityRuntimeIdentity>,
    armed: bool,
}

impl AvailabilityRetryClaim {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AvailabilityRetryClaim {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut retries = self
            .retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let restored = if let Some(detached_retry) = self.detached_retry.take() {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                retries.entry(self.instance_id)
            {
                entry.insert(detached_retry);
                true
            } else {
                false
            }
        } else if let Some(retry) = retries.get_mut(&self.instance_id) {
            let restored =
                retry.failure_count == self.failure_count && retry.next_attempt_at.is_none();
            if restored {
                retry.next_attempt_at = Some(self.clock.now() + self.restore_delay);
            }
            restored
        } else {
            false
        };
        drop(retries);
        let recovery_restored =
            self.detached_recovery_identity
                .take()
                .is_some_and(|recovery_identity| {
                    let mut recoveries = self
                        .runtime_recovery_identities
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        recoveries.entry(self.instance_id)
                    {
                        entry.insert(recovery_identity);
                        true
                    } else {
                        false
                    }
                });
        if restored || recovery_restored {
            self.retry_changed.notify_one();
            let _ = self.event_sender.send(Event::ServiceListChanged);
        }
    }
}

pub(crate) struct AvailabilityRetryDispatch {
    retry_instances_seen: HashSet<ProjectInstanceId>,
    queued_retries: Vec<AvailabilityRetryClaim>,
}

#[derive(Debug)]
enum AvailabilityRetryAttempt {
    Proceed,
    Claimed(AvailabilityRetryClaim),
    Deferred,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AvailabilityRetryMode {
    Automatic,
    AutomaticLifecycleOnly,
    Explicit,
    ConfigurationChange,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("locald is shutting down")]
struct DaemonShuttingDown;

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("availability transitions cannot be nested")]
struct ReentrantAvailabilityTransition;

#[async_trait::async_trait]
pub trait HostSetWriter: Send + Sync + 'static {
    async fn replace_complete(&self, hosts: HostSet) -> Result<()>;
}

#[derive(Debug, thiserror::Error)]
#[error("complete hosts synchronization failed")]
struct CompleteHostSetSyncFailure;

struct DefaultHostSetWriter;

#[async_trait::async_trait]
impl HostSetWriter for DefaultHostSetWriter {
    async fn replace_complete(&self, hosts: HostSet) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            return crate::helper_client::sync_hosts(hosts.as_strings()).await;
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let shim_path = match locald_utils::shim::find_privileged()? {
                Some(path) => path,
                None => {
                    anyhow::bail!(
                        "locald-shim is not installed or not setuid root. Run `sudo locald admin setup` to configure it."
                    );
                }
            };

            info!("Auto-syncing hosts using {}", shim_path.display());

            let output = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let mut command = locald_utils::shim::tokio_command(&shim_path);
                command
                    .arg("admin")
                    .arg("sync-hosts")
                    .args(hosts.iter())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let child = locald_utils::process_spawn::ProcessSpawnBarrier::global()
                    .spawn_tokio_command(&mut command)?;
                child.wait_with_output().await
            })
            .await??;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stderr = stderr.trim();
                if stderr.is_empty() {
                    anyhow::bail!("Failed to sync hosts");
                }
                anyhow::bail!("Failed to sync hosts: {}", stderr);
            }

            return Ok(());
        }

        #[cfg(not(unix))]
        {
            let _ = hosts;
            anyhow::bail!(
                "standard-mode hosts publication is unsupported on this platform; use explicit sandbox mode"
            );
        }
    }
}

struct SandboxHostSetWriter;

#[async_trait::async_trait]
impl HostSetWriter for SandboxHostSetWriter {
    async fn replace_complete(&self, _hosts: HostSet) -> Result<()> {
        Ok(())
    }
}

impl fmt::Debug for dyn HostSetWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HostSetWriter")
    }
}

struct TaskGuard(tokio::task::JoinHandle<()>);
impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ConfigWatcher {
    watcher: RecommendedWatcher,
    reload_tx: tokio::sync::mpsc::Sender<()>,
    generated_sources: Arc<StdMutex<HashSet<PathBuf>>>,
    generated_projections: Arc<StdMutex<HashSet<PathBuf>>>,
    pending_generated_projections: HashSet<PathBuf>,
    generated_directories: HashSet<PathBuf>,
    invalidated_generated_watch_paths: Arc<StdMutex<HashSet<PathBuf>>>,
}

impl fmt::Debug for ConfigWatcher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigWatcher")
            .field("generated_directories", &self.generated_directories)
            .finish_non_exhaustive()
    }
}

fn config_reload_event_is_relevant(
    paths: &[PathBuf],
    generated_sources: &HashSet<PathBuf>,
) -> bool {
    paths.iter().any(|path| {
        path.ends_with("locald.toml")
            || path.ends_with("Procfile")
            || path.ends_with(".env")
            || generated_source_event_path_is_relevant(path, generated_sources)
    })
}

fn projection_reconciliation_event_is_relevant(
    paths: &[PathBuf],
    generated_projections: &HashSet<PathBuf>,
) -> bool {
    paths
        .iter()
        .any(|path| generated_source_event_path_is_relevant(path, generated_projections))
}

fn generated_source_event_path_is_relevant(
    path: &Path,
    generated_sources: &HashSet<PathBuf>,
) -> bool {
    generated_sources
        .iter()
        .any(|source| source == path || source.starts_with(path))
        || locald_core::normalize_project_locator(path).is_ok_and(|canonical| {
            generated_sources
                .iter()
                .any(|source| source == &canonical || source.starts_with(&canonical))
        })
}

fn collect_invalidated_generated_watch_paths(
    paths: &[PathBuf],
    generated_sources: &HashSet<PathBuf>,
) -> HashSet<PathBuf> {
    let mut invalidated = HashSet::new();
    for path in paths {
        if !generated_source_event_path_is_relevant(path, generated_sources) {
            continue;
        }
        invalidated.insert(path.clone());
        if let Ok(canonical) = locald_core::normalize_project_locator(path) {
            invalidated.insert(canonical);
        }
    }
    invalidated
}

fn generated_projection_watch_paths(project_path: &Path, projection: &str) -> HashSet<PathBuf> {
    let configured = project_path.join(projection);
    let mut paths = HashSet::from([configured.clone()]);
    // Resolve the existing parent even before the projection is materialized.
    // Native events use that parent's canonical spelling; retain the lexical
    // path as well so ancestor replacement remains observable.
    if let Ok(canonical) = locald_core::normalize_project_locator(&configured) {
        if canonical.starts_with(project_path) {
            paths.insert(canonical);
        }
    }
    paths
}

fn generated_source_watch_candidates(project_path: &Path, source_path: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let Some(mut directory) = source_path.parent() else {
        return candidates;
    };
    while directory.starts_with(project_path) && directory != project_path {
        // A lexical path beneath a symlink would attach the backend watch to
        // the symlink's current target. Keep walking to the first real lexical
        // ancestor so replacing the link itself remains observable; the
        // canonical source path independently watches the current target.
        if std::fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_dir())
            && std::fs::canonicalize(directory).is_ok_and(|canonical| {
                canonical == directory && canonical.starts_with(project_path)
            })
        {
            candidates.push(directory.to_path_buf());
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        directory = parent;
    }
    candidates
}

fn enqueue_config_reload(
    reload_tx: &tokio::sync::mpsc::Sender<()>,
) -> std::result::Result<bool, tokio::sync::mpsc::error::TrySendError<()>> {
    match reload_tx.try_send(()) {
        Ok(()) => Ok(true),
        Err(tokio::sync::mpsc::error::TrySendError::Full(())) => Ok(false),
        Err(error @ tokio::sync::mpsc::error::TrySendError::Closed(())) => Err(error),
    }
}

#[derive(Clone, Debug)]
struct ConcurrencyGuard {
    lock: Arc<Mutex<()>>,
}

impl ConcurrencyGuard {
    fn new() -> Self {
        Self {
            lock: Arc::new(Mutex::new(())),
        }
    }

    async fn run<F, Fut>(&self, f: F) -> Result<()>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        let _guard = self.lock.lock().await;
        f().await
    }
}

#[derive(Clone)]
pub(crate) enum ServiceRuntime {
    Controller(Arc<tokio::sync::Mutex<dyn ServiceController>>),
    None,
}

impl fmt::Debug for ServiceRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Controller(c) => f.debug_tuple("Controller").field(c).finish(),
            Self::None => write!(f, "None"),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Service {
    pub instance_id: ProjectInstanceId,
    pub controller_generation: u64,
    pub projection_generation: u64,
    pub config: LocaldConfig,
    #[allow(clippy::struct_field_names)]
    pub service_config: ServiceConfig,
    pub resolved_env: HashMap<String, String>,
    pub runtime_state: ServiceRuntime,
    pub sticky_port: Option<u16>,
    /// Keeps an allocator-selected endpoint reserved while its controller is
    /// still building or otherwise waiting to prove readiness.
    pub pending_port_guard: Option<crate::port_allocator::PortGuard>,
    /// The exact instance-scoped runtime files owned by this controller.
    pub generated_files: Option<GeneratedFileSet>,
    pub path: PathBuf,
    pub health_status: HealthStatus,
    pub health_source: HealthSource,
    pub warnings: Vec<String>,
}

impl Service {}

#[derive(Debug)]
struct ServiceListenerRuntime {
    bindings: ServiceRuntimeBindings,
    guards: Vec<PortGuard>,
}

#[derive(Debug)]
struct StagedServiceRuntime {
    port: Option<u16>,
    port_guard: Option<PortGuard>,
    listener_runtime: ServiceListenerRuntime,
    readiness: ReadinessRequirement,
    generated_files: Option<GeneratedFileSet>,
}

#[derive(Debug)]
struct ConfigTransitionPlan {
    removed_service_names: Vec<ServiceKey>,
    restart_service_names: Vec<ServiceKey>,
    reusable_service_envs: HashMap<ServiceKey, HashMap<String, String>>,
    stopped_service_projections:
        HashMap<ServiceKey, (ServiceConfig, Option<HashMap<String, String>>)>,
    prepared_generated_files: HashMap<ServiceKey, PreparedGeneratedFileSet>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeferredGeneratedFileCleanup {
    instance_id: Option<ProjectInstanceId>,
    keys: HashSet<ServiceKey>,
    generated_files: GeneratedFileSet,
}

const GENERATED_FILE_CLEANUP_WARNING: &str =
    "Generated-file cleanup is pending; locald retained ownership and will retry.";

#[derive(Clone, Copy, Debug)]
struct PrepublicationStopOptions<'a> {
    sorted_services: &'a [String],
    desired_service_names: &'a HashSet<ServiceKey>,
    readiness_probe_budget: std::time::Duration,
    project_path: &'a Path,
}

#[derive(Debug)]
struct CataloguedLifecycleTarget {
    instance_id: ProjectInstanceId,
    path: PathBuf,
    catalog_base: Registry,
    catalog_target: Registry,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LifecycleTargetIdentity {
    Catalogued(ProjectInstanceId),
    UnregisteredPhysical(ProjectInstanceId),
    UnresolvedLegacy,
    Ambiguous,
}

#[derive(Debug)]
enum LifecycleTargetResolution {
    Catalogued(Box<CataloguedLifecycleTarget>),
    UnregisteredPhysical { instance_id: ProjectInstanceId },
    UnresolvedLegacy,
    Ambiguous,
}

#[derive(Clone, Copy, Debug)]
enum ConfigIdentityExpectation {
    Existing(ProjectInstanceId),
    Initial(ConfigPhysicalIdentity),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConfigPhysicalIdentity {
    Git(ProjectInstanceId),
    NonGit,
}

impl ConfigPhysicalIdentity {
    fn from_discovery(discovery: &ProjectDiscovery) -> Self {
        match discovery {
            ProjectDiscovery::Git { resolved, .. } => {
                Self::Git(resolved.identity.project_instance_id)
            }
            ProjectDiscovery::NonGit { .. } => Self::NonGit,
        }
    }
}

impl ConfigIdentityExpectation {
    const fn expected_instance_id(self) -> Option<ProjectInstanceId> {
        match self {
            Self::Existing(instance_id)
            | Self::Initial(ConfigPhysicalIdentity::Git(instance_id)) => Some(instance_id),
            Self::Initial(ConfigPhysicalIdentity::NonGit) => None,
        }
    }

    const fn requires_existing_catalog(self) -> bool {
        matches!(self, Self::Existing(_))
    }

    const fn is_initial(self) -> bool {
        matches!(self, Self::Initial(_))
    }

    const fn initial_physical_identity(self) -> Option<ConfigPhysicalIdentity> {
        match self {
            Self::Initial(identity) => Some(identity),
            Self::Existing(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AvailabilityManagementState {
    Managed,
    PendingInitial,
    LegacyUnmanaged,
}

impl LifecycleTargetResolution {
    fn identity(&self) -> LifecycleTargetIdentity {
        match self {
            Self::Catalogued(target) => LifecycleTargetIdentity::Catalogued(target.instance_id),
            Self::UnregisteredPhysical { instance_id } => {
                LifecycleTargetIdentity::UnregisteredPhysical(*instance_id)
            }
            Self::UnresolvedLegacy => LifecycleTargetIdentity::UnresolvedLegacy,
            Self::Ambiguous => LifecycleTargetIdentity::Ambiguous,
        }
    }

    fn catalogued_instance_id(&self) -> Option<ProjectInstanceId> {
        match self {
            Self::Catalogued(target) => Some(target.instance_id),
            Self::UnregisteredPhysical { .. } | Self::UnresolvedLegacy | Self::Ambiguous => None,
        }
    }

    fn into_catalogued(self) -> Option<CataloguedLifecycleTarget> {
        match self {
            Self::Catalogued(target) => Some(*target),
            Self::UnregisteredPhysical { .. } | Self::UnresolvedLegacy | Self::Ambiguous => None,
        }
    }

    fn into_mutation_target(
        self,
        project_path: &Path,
        operation: &str,
    ) -> Result<Option<CataloguedLifecycleTarget>> {
        match self {
            Self::Catalogued(target) => Ok(Some(*target)),
            Self::UnresolvedLegacy => Ok(None),
            Self::UnregisteredPhysical { instance_id } => anyhow::bail!(
                "{operation} requires the physical project at `{}` to be registered as {instance_id}; run `locald up` from that worktree first",
                project_path.display()
            ),
            Self::Ambiguous => anyhow::bail!(
                "{operation} cannot resolve `{}` because it matches multiple catalogued project instances",
                project_path.display()
            ),
        }
    }
}

struct PendingInitialAvailabilityGuard {
    instance_id: ProjectInstanceId,
    pending: Arc<StdMutex<HashSet<ProjectInstanceId>>>,
}

struct AtomicPublicationInFlightGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for AtomicPublicationInFlightGuard {
    fn drop(&mut self) {
        self.flag.store(false, AtomicOrdering::Release);
    }
}

struct ConfigApplyOutcome {
    instance_id: ProjectInstanceId,
    pending_initial: Option<PendingInitialAvailabilityGuard>,
    publisher_preparation: Option<PublisherCandidateAcquisitionPreparation>,
}

type PublisherBeginCompletion =
    Result<publisher_protocol::BeginAcquisitionResult, publisher_protocol::ProtocolError>;
type PublisherBeginSender = watch::Sender<Option<PublisherBeginCompletion>>;

#[derive(Clone, PartialEq, Eq)]
struct PublisherBeginRequest {
    principal: PublisherPrincipal,
    replacement: Option<publisher_protocol::AcquisitionAttemptHandle>,
}

struct PublisherBeginOperation {
    id: u64,
    request: PublisherBeginRequest,
    sender: PublisherBeginSender,
    validated: bool,
    deadline: Option<PublisherPreparationDeadline>,
}

#[derive(Default)]
struct PublisherBeginOperationState {
    entries: HashMap<ServiceKey, PublisherBeginOperation>,
    unvalidated_by_instance: HashMap<ProjectInstanceId, ServiceKey>,
}

#[derive(Clone)]
struct PublisherBeginOperations {
    state: Arc<StdMutex<PublisherBeginOperationState>>,
    next_id: Arc<AtomicU64>,
    max_operations: usize,
}

impl fmt::Debug for PublisherBeginOperations {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublisherBeginOperations")
            .field("state", &"<redacted publisher operations>")
            .finish_non_exhaustive()
    }
}

enum PublisherBeginAdmission {
    Owner {
        id: u64,
        receiver: watch::Receiver<Option<PublisherBeginCompletion>>,
    },
    Joined(watch::Receiver<Option<PublisherBeginCompletion>>),
}

struct PublisherBeginOwnerAdmissionGuard {
    operations: PublisherBeginOperations,
    key: ServiceKey,
    id: u64,
    armed: bool,
}

impl PublisherBeginOwnerAdmissionGuard {
    fn new(operations: PublisherBeginOperations, key: ServiceKey, id: u64) -> Self {
        Self {
            operations,
            key,
            id,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PublisherBeginOwnerAdmissionGuard {
    fn drop(&mut self) {
        if self.armed {
            self.operations.finish(
                &self.key,
                self.id,
                Err(publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::OperationCanceled,
                    "publisher preparation admission was canceled",
                    None,
                )),
            );
        }
    }
}

impl PublisherBeginOperations {
    fn new() -> Self {
        Self::with_max_operations(MAX_PUBLISHER_BEGIN_OPERATIONS)
    }

    fn with_max_operations(max_operations: usize) -> Self {
        Self {
            state: Arc::new(StdMutex::new(PublisherBeginOperationState::default())),
            next_id: Arc::new(AtomicU64::new(1)),
            max_operations,
        }
    }

    fn admit(
        &self,
        key: &ServiceKey,
        request: PublisherBeginRequest,
    ) -> Result<PublisherBeginAdmission, publisher_protocol::ProtocolError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(current) = state.entries.get(key) {
            if current.request == request {
                return Ok(PublisherBeginAdmission::Joined(current.sender.subscribe()));
            }
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::AcquisitionInProgress,
                "another publisher request owns preparation for this service",
                Some("wait for the current preparation to finish, then retry".to_owned()),
            ));
        }
        if state.unvalidated_by_instance.contains_key(&key.instance()) {
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::AcquisitionInProgress,
                "another unvalidated publisher request is being admitted for this project instance",
                Some("wait for declaration validation to finish, then retry".to_owned()),
            ));
        }
        if state.entries.len() >= self.max_operations {
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::Internal,
                "publisher preparation capacity is temporarily exhausted",
                Some(
                    "wait for an in-flight publisher preparation to finish, then retry".to_owned(),
                ),
            ));
        }
        let id = self.next_id.fetch_add(1, AtomicOrdering::Relaxed);
        let (sender, receiver) = watch::channel(None);
        state
            .unvalidated_by_instance
            .insert(key.instance(), key.clone());
        state.entries.insert(
            key.clone(),
            PublisherBeginOperation {
                id,
                request,
                sender,
                validated: false,
                deadline: None,
            },
        );
        Ok(PublisherBeginAdmission::Owner { id, receiver })
    }

    /// Convert the project-level provisional slot into the exact validated
    /// service slot. The operation ID fences a timed-out predecessor from
    /// validating or reserving authority after a successor was admitted.
    fn mark_validated(&self, key: &ServiceKey, id: u64) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(operation) = state.entries.get_mut(key) else {
            return false;
        };
        if operation.id != id {
            return false;
        }
        operation.validated = true;
        if state.unvalidated_by_instance.get(&key.instance()) == Some(key) {
            state.unvalidated_by_instance.remove(&key.instance());
        }
        true
    }

    fn set_deadline(
        &self,
        key: &ServiceKey,
        id: u64,
        deadline: PublisherPreparationDeadline,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(operation) = state.entries.get_mut(key) else {
            return false;
        };
        if operation.id != id {
            return false;
        }
        operation.deadline = Some(deadline);
        true
    }

    #[cfg(test)]
    fn deadline(&self, key: &ServiceKey) -> Option<PublisherPreparationDeadline> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(key)
            .and_then(|operation| operation.deadline.clone())
    }

    fn is_current(&self, key: &ServiceKey, id: u64) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(key)
            .is_some_and(|operation| operation.id == id)
    }

    fn finish(&self, key: &ServiceKey, id: u64, completion: PublisherBeginCompletion) {
        let sender = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .entries
                .get(key)
                .is_none_or(|operation| operation.id != id)
            {
                return;
            }
            let operation = state
                .entries
                .remove(key)
                .expect("publisher operation was just fenced by ID");
            if !operation.validated
                && state.unvalidated_by_instance.get(&key.instance()) == Some(key)
            {
                state.unvalidated_by_instance.remove(&key.instance());
            }
            Some(operation.sender)
        };
        if let Some(sender) = sender {
            sender.send_replace(Some(completion));
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PublisherColdAdmission<'a> {
    operation_id: u64,
    key: &'a ServiceKey,
    deadline: &'a PublisherPreparationDeadline,
    principal: &'a PublisherPrincipal,
    replacement: Option<&'a publisher_protocol::AcquisitionAttemptHandle>,
}

struct PublisherAcquisitionOperation {
    arguments: publisher_protocol::BeginAcquisitionArguments,
    principal: PublisherPrincipal,
    project_locator: PathBuf,
    resolved: ProjectInstanceId,
    key: ServiceKey,
    operation_id: u64,
    deadline: PublisherPreparationDeadline,
}

/// The result of publishing one catalog target together with the authority to
/// project that target into runtime state.
///
/// A catalog rename can make the target authoritative before a later journal
/// operation reports an error. Conversely, durable-catalog verification can
/// deliberately disable routing while the in-memory registry still contains
/// that target. Callers must therefore consume this explicit outcome instead
/// of reconstructing publication authority from registry equality.
struct CatalogPublicationOutcome {
    completion: Result<()>,
    published_domain_index: Option<DomainIndex>,
}

impl CatalogPublicationOutcome {
    fn into_result(self) -> Result<()> {
        self.completion
    }

    fn into_parts(self) -> (Result<()>, Option<DomainIndex>) {
        (self.completion, self.published_domain_index)
    }
}

#[derive(Clone, Copy, Debug)]
struct ConfigApplyOptions<'a> {
    start_services: bool,
    service_activation: Option<&'a str>,
    service_readiness_timeout: std::time::Duration,
    share_service_readiness_budget: bool,
    agent_conversation: Option<&'a AgentConversationKey>,
    preserve_projection_for_config: Option<&'a LocaldConfig>,
    publisher_cold_admission: Option<PublisherColdAdmission<'a>>,
}

impl<'a> ConfigApplyOptions<'a> {
    const fn foreground(start_services: bool, service_activation: Option<&'a str>) -> Self {
        Self {
            start_services,
            service_activation,
            service_readiness_timeout: SERVICE_READINESS_TIMEOUT,
            share_service_readiness_budget: false,
            agent_conversation: None,
            preserve_projection_for_config: None,
            publisher_cold_admission: None,
        }
    }

    const fn start_all_with_readiness_timeout(
        service_readiness_timeout: std::time::Duration,
        share_service_readiness_budget: bool,
    ) -> Self {
        Self {
            start_services: true,
            service_activation: None,
            service_readiness_timeout,
            share_service_readiness_budget,
            agent_conversation: None,
            preserve_projection_for_config: None,
            publisher_cold_admission: None,
        }
    }

    const fn with_agent_conversation(
        mut self,
        agent_conversation: &'a AgentConversationKey,
    ) -> Self {
        self.agent_conversation = Some(agent_conversation);
        self
    }

    const fn preserving_projection_for(mut self, config: &'a LocaldConfig) -> Self {
        self.preserve_projection_for_config = Some(config);
        self
    }

    const fn with_publisher_cold_admission(
        mut self,
        admission: PublisherColdAdmission<'a>,
    ) -> Self {
        self.publisher_cold_admission = Some(admission);
        self
    }
}

impl Drop for PendingInitialAvailabilityGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.instance_id);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ServiceProjectionToken {
    instance_id: ProjectInstanceId,
    controller_generation: u64,
    projection_generation: u64,
    has_controller: bool,
}

#[derive(Debug)]
struct AvailabilityCoordinator {
    runtime: Arc<Mutex<()>>,
}

impl AvailabilityCoordinator {
    fn new() -> Self {
        Self {
            runtime: Arc::new(Mutex::new(())),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct AvailabilityConvergenceOptions {
    verbose: bool,
    apply_config_when_up: bool,
    defer_config_reload_during_cooldown: bool,
    service_readiness_timeout: std::time::Duration,
    share_service_readiness_budget: bool,
    retry_mode: AvailabilityRetryMode,
}

struct CataloguedStartRequest {
    event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
    verbose: bool,
    manual_cli_session: Option<ManualCliSession>,
    legacy_cli_peer_pid: Option<u32>,
    trusted_launch_path: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttachmentDemandActivity {
    Compatibility,
    SemanticEnsure,
}

#[derive(Debug, Default)]
pub(crate) struct RuntimeRestorePlan;

#[derive(Clone)]
struct SharedAvailabilityClock(Arc<dyn Clock>);

impl SharedAvailabilityClock {
    fn system() -> Self {
        Self(Arc::new(SystemClock))
    }

    #[cfg(test)]
    fn new(clock: impl Clock + 'static) -> Self {
        Self(Arc::new(clock))
    }
}

impl fmt::Debug for SharedAvailabilityClock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SharedAvailabilityClock")
    }
}

impl Clock for SharedAvailabilityClock {
    fn now(&self) -> SystemTime {
        self.0.now()
    }
}

impl ServiceProjectionToken {
    fn matches(self, service: &Service) -> bool {
        self.instance_id == service.instance_id
            && self.controller_generation == service.controller_generation
            && self.projection_generation == service.projection_generation
            && self.has_controller == matches!(service.runtime_state, ServiceRuntime::Controller(_))
    }
}

/// Manages the lifecycle of services (processes, containers, databases).
///
/// The `ProcessManager` is the central brain of `locald`. It handles:
/// - Starting and stopping services.
/// - Monitoring health and status.
/// - Persisting state across restarts.
/// - Broadcasting logs and events.
pub(crate) enum RuntimeSnapshot {
    Static {
        is_running: bool,
        pid: Option<u32>,
        port: Option<u16>,
    },
    Controller(Arc<tokio::sync::Mutex<dyn ServiceController>>),
    /// Dashboard reads cannot queue behind prepare/start/stop in another project.
    ControllerReadOnly(Arc<tokio::sync::Mutex<dyn ServiceController>>),
}

#[derive(Clone, Debug)]
pub struct ProcessManager {
    services: Arc<Mutex<HashMap<ServiceKey, Service>>>,
    listener_runtimes: Arc<Mutex<HashMap<ServiceKey, ServiceListenerRuntime>>>,
    pub log_sender: broadcast::Sender<LogEntry>,
    pub(crate) instance_log_sender: broadcast::Sender<InstanceLogEntry>,
    pub event_sender: broadcast::Sender<Event>,
    log_buffers: Arc<StdMutex<HashMap<ServiceKey, InstanceLogBuffer>>>,
    state_manager: Arc<StateManager>,
    runtime: Arc<Runtime>,
    proxy_ports: Arc<Mutex<(Option<u16>, Option<u16>)>>, // (http, https)
    proxy_ports_changed: Arc<Notify>,
    watchers: Arc<Mutex<HashMap<PathBuf, ConfigWatcher>>>,
    registry: Arc<Mutex<Registry>>,
    domain_index: SharedDomainIndex,
    publisher_authority: PublisherAuthority,
    publisher_begin_operations: PublisherBeginOperations,
    publisher_transition_lock: Arc<Mutex<()>>,
    attachments: Arc<Mutex<AttachmentStore>>,
    attachment_transition_lock: Arc<Mutex<()>>,
    lifecycle_publication_lock: Arc<Mutex<()>>,
    lifecycle_recovery_required: Arc<AtomicBool>,
    catalog_publication_recovery_required: Arc<AtomicBool>,
    catalog_publication_in_flight: Arc<AtomicBool>,
    pending_initial_availability: Arc<StdMutex<HashSet<ProjectInstanceId>>>,
    health_monitor: HealthMonitor,
    factories: Vec<Arc<dyn ServiceFactory>>,
    hosts_sync_guard: ConcurrencyGuard,
    host_set_writer: Arc<dyn HostSetWriter>,
    port_allocator: PortAllocator,
    config_transition_locks: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    availability_coordinators: Arc<Mutex<HashMap<ProjectInstanceId, Arc<AvailabilityCoordinator>>>>,
    availability_retries: Arc<StdMutex<HashMap<ProjectInstanceId, AvailabilityRetryState>>>,
    availability_runtime_recovery_identity:
        Arc<StdMutex<HashMap<ProjectInstanceId, AvailabilityRuntimeIdentity>>>,
    availability_runtime_attempt_generations: Arc<StdMutex<HashMap<ProjectInstanceId, u64>>>,
    availability_retry_changed: Arc<Notify>,
    availability_transition_gate: Arc<RwLock<()>>,
    pending_config_reloads: Arc<Mutex<HashSet<ProjectInstanceId>>>,
    forgotten_reload_paths: Arc<Mutex<HashSet<PathBuf>>>,
    // A named service stop is a daemon-memory, one-off runtime override. It
    // survives automatic availability convergence without rewriting project
    // availability, and explicit lifecycle actions or daemon restart clear it.
    service_stop_suppressions: Arc<Mutex<HashSet<ServiceKey>>>,
    deferred_generated_file_cleanups: Arc<Mutex<Vec<DeferredGeneratedFileCleanup>>>,
    generated_file_cleanup_retry_lock: Arc<Mutex<()>>,
    drafts: crate::drafts::DraftStore,
    draft_operations: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    availability_data_dir: PathBuf,
    availability_clock: SharedAvailabilityClock,
    lifecycle_journal: LifecycleJournal,
    catalog_publication_journal: CatalogPublicationJournal,
    runtime_projection_lock: Arc<RwLock<()>>,
    project_verification: Arc<project_verification::ProjectVerification>,
    checkout_inspection_slots: Arc<tokio::sync::Semaphore>,
    config_discovery_slots: Arc<tokio::sync::Semaphore>,
    checkout_inspection_stop: Arc<Notify>,
    state_persistence_lock: Arc<Mutex<()>>,
    // Exact observations of controller ownership, keyed by generation. A busy
    // project retains this evidence while another project persists its state.
    runtime_recovery_snapshots: Arc<StdMutex<HashMap<ServiceKey, (u64, PersistedServiceState)>>>,
    previous_runtime: Arc<StdMutex<runtime_recovery::PreviousRuntimeRecovery>>,
    next_controller_generation: Arc<AtomicU64>,
    shutting_down: Arc<AtomicBool>,
    #[cfg(test)]
    test_hooks: Arc<TestHooks>,
}

async fn load_durable_catalog_image(path: &Path) -> Result<Option<Registry>> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(source).with_context(|| {
                format!("failed to inspect durable catalog `{}`", path.display())
            });
        }
    };
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "durable catalog `{}` is not a regular file",
        path.display()
    );
    let parent = path.parent().with_context(|| {
        format!(
            "durable catalog `{}` has no parent directory",
            path.display()
        )
    })?;
    let mut paths = locald_core::CatalogPaths::for_data_dir(parent);
    paths.catalog = path.to_path_buf();
    // Recovery compares logical catalog images. Decode supported predecessor
    // schemas through the same non-publishing migration path used at startup,
    // so an interrupted upgrade does not introduce a third durable image.
    let catalog = Registry::load_from_paths_for_lifecycle_recovery(paths, false)
        .await
        .with_context(|| format!("failed to load durable catalog `{}`", path.display()))?;
    Ok(Some(catalog))
}

impl ProcessManager {
    fn postgres_data_dir(key: &ServiceKey) -> PathBuf {
        crate::service::postgres::data_dir_for(key)
    }

    fn ensure_postgres_resource_namespace_ready(
        key: &ServiceKey,
        display_name: &str,
    ) -> Result<()> {
        let namespaced = crate::service::postgres::data_dir_for(key);
        let legacy = crate::service::postgres::legacy_data_dir(display_name);
        Self::ensure_postgres_resource_namespace_paths_ready(
            key,
            display_name,
            &namespaced,
            &legacy,
        )
    }

    fn ensure_postgres_resource_namespace_paths_ready(
        key: &ServiceKey,
        display_name: &str,
        namespaced: &Path,
        legacy: &Path,
    ) -> Result<()> {
        anyhow::ensure!(
            !legacy.exists() || namespaced.exists(),
            "service `{display_name}` has legacy Postgres data at {}; the data remains untouched, but it must be adopted into project instance {} before this service can start",
            legacy.display(),
            key.instance()
        );
        Ok(())
    }

    fn postgres_reset_data_dirs_for_paths(
        key: &ServiceKey,
        display_name: &str,
        legacy_candidate_count: usize,
        namespaced: PathBuf,
        legacy: PathBuf,
    ) -> Result<Vec<PathBuf>> {
        if legacy.exists() {
            anyhow::ensure!(
                legacy_candidate_count == 1,
                "service `{display_name}` has legacy Postgres data at {} that is ambiguous across {legacy_candidate_count} project instances; adopt the data into project instance {} before resetting it",
                legacy.display(),
                key.instance()
            );
            Ok(vec![namespaced, legacy])
        } else {
            Ok(vec![namespaced])
        }
    }

    async fn allocate_listener_runtime(
        &self,
        key: &ServiceKey,
        service_config: &ServiceConfig,
        primary_port: Option<u16>,
        display_name: &str,
    ) -> Result<ServiceListenerRuntime> {
        let previous = self
            .listener_runtimes
            .lock()
            .await
            .get(key)
            .map_or_else(BTreeMap::new, |runtime| {
                runtime.bindings.listeners().clone()
            });
        let mut listeners = BTreeMap::new();
        let mut guards = Vec::with_capacity(service_config.listeners().len());

        for configured_name in service_config.listeners() {
            let name = ListenerName::new(configured_name.clone());
            let guard = if let Some(sticky_port) = previous.get(&name) {
                if let Some(guard) = self.port_allocator.try_allocate_specific(*sticky_port) {
                    info!(
                        "Reusing listener {configured_name} port {sticky_port} for service {display_name}"
                    );
                    guard
                } else {
                    warn!(
                        "Listener {configured_name} sticky port {sticky_port} for service {display_name} is taken, assigning a new port"
                    );
                    self.port_allocator.allocate()?
                }
            } else {
                self.port_allocator.allocate()?
            };
            anyhow::ensure!(
                Some(guard.port()) != primary_port,
                "listener `{configured_name}` for service `{display_name}` collided with its primary port"
            );
            let port = guard.port();
            listeners.insert(name, port);
            guards.push(guard);
        }

        Ok(ServiceListenerRuntime {
            bindings: ServiceRuntimeBindings::new(primary_port, listeners),
            guards,
        })
    }

    async fn stage_service_runtime(
        &self,
        path: &Path,
        key: &ServiceKey,
        display_name: &str,
        service_config: &ServiceConfig,
        plugin_port_guards: &mut Vec<PortGuard>,
        prepared_generated_files: Option<PreparedGeneratedFileSet>,
    ) -> Result<StagedServiceRuntime> {
        let needs_port = ReadinessRequirement::service_requires_port(service_config);
        let (port, port_guard) = if !needs_port {
            (None, None)
        } else if let Some(configured) = service_config.port() {
            let guard = Self::take_reserved_port_guard(plugin_port_guards, configured)
                .or_else(|| self.port_allocator.try_allocate_specific(configured))
                .with_context(|| {
                    format!(
                        "configured port {configured} for service `{display_name}` is unavailable"
                    )
                })?;
            (Some(configured), Some(guard))
        } else {
            let sticky = self
                .services
                .lock()
                .await
                .get(key)
                .and_then(|service| service.sticky_port);
            let guard = if let Some(sticky) = sticky {
                if let Some(guard) = self.port_allocator.try_allocate_specific(sticky) {
                    info!("Reusing sticky port {sticky} for service {display_name}");
                    guard
                } else {
                    warn!(
                        "Sticky port {sticky} for service {display_name} is taken, assigning new port"
                    );
                    self.port_allocator.allocate()?
                }
            } else {
                self.port_allocator.allocate()?
            };
            (Some(guard.port()), Some(guard))
        };

        let listener_runtime = self
            .allocate_listener_runtime(key, service_config, port, display_name)
            .await?;
        let readiness =
            ReadinessRequirement::for_service(service_config, port).with_context(|| {
                format!("service `{display_name}` has an invalid readiness contract")
            })?;
        if matches!(
            service_config,
            ServiceConfig::Typed(TypedServiceConfig::Postgres(_))
        ) {
            Self::ensure_postgres_resource_namespace_ready(key, display_name)?;
        }
        let generated_files_result = if let Some(prepared) = prepared_generated_files {
            crate::generated_files::materialize_prepared(
                &self.availability_data_dir,
                key,
                &listener_runtime.bindings,
                &prepared,
            )
            .await
            .map(Some)
        } else {
            crate::generated_files::materialize(
                &self.availability_data_dir,
                path,
                key,
                service_config,
                &listener_runtime.bindings,
            )
            .await
        };
        let generated_files = match generated_files_result {
            Ok(generated_files) => generated_files,
            Err(error) => {
                if let Some(generated_files) = retained_generated_file_set(&error) {
                    self.defer_generated_file_cleanup(key, &generated_files)
                        .await;
                }
                return Err(error);
            }
        };
        Ok(StagedServiceRuntime {
            port,
            port_guard,
            listener_runtime,
            readiness,
            generated_files,
        })
    }

    async fn cleanup_staged_service_runtimes(
        &self,
        staged: &HashMap<ServiceKey, StagedServiceRuntime>,
    ) -> Result<()> {
        let mut errors = Vec::new();
        for (key, runtime) in staged {
            if let Some(generated_files) = &runtime.generated_files {
                if let Err(error) = self
                    .cleanup_generated_files_or_defer(key, generated_files)
                    .await
                {
                    errors.push(format!("{}: {error:#}", key.resource_id()));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(
                "staged generated-file cleanup encountered {} error(s): {}",
                errors.len(),
                errors.join("; ")
            )
        }
    }

    async fn validate_staged_service_projections(
        &self,
        staged: &HashMap<ServiceKey, StagedServiceRuntime>,
    ) -> Result<()> {
        for (key, runtime) in staged {
            let Some(generated_files) = &runtime.generated_files else {
                continue;
            };
            anyhow::ensure!(
                generated_files.projections_match().await,
                "generated-file projection changed before controller creation for service `{}`",
                key.name()
            );
        }
        Ok(())
    }

    async fn validate_service_projections_before_controller(
        &self,
        key: &ServiceKey,
        generated_files: Option<&GeneratedFileSet>,
    ) -> Result<()> {
        let Some(generated_files) = generated_files else {
            return Ok(());
        };
        anyhow::ensure!(
            generated_files.projections_match().await,
            "generated-file projection changed immediately before controller creation for service `{}`",
            key.name()
        );
        Ok(())
    }

    async fn release_listener_guards(&self, key: &ServiceKey) {
        if let Some(runtime) = self.listener_runtimes.lock().await.get_mut(key) {
            runtime.guards.clear();
        }
    }

    async fn remove_listener_runtime(&self, key: &ServiceKey) {
        self.listener_runtimes.lock().await.remove(key);
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(AtomicOrdering::Acquire)
    }

    fn availability_now(&self) -> SystemTime {
        self.availability_clock.now()
    }

    fn availability_retry_delay(failure_count: usize) -> std::time::Duration {
        AVAILABILITY_RETRY_DELAYS[failure_count
            .saturating_sub(1)
            .min(AVAILABILITY_RETRY_DELAYS.len() - 1)]
    }

    fn notify_availability_retry_changed(&self) {
        self.availability_retry_changed.notify_one();
        let _ = self.event_sender.send(Event::ServiceListChanged);
    }

    fn clear_availability_retry(&self, instance_id: ProjectInstanceId) {
        let retry_removed = self
            .availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id)
            .is_some();
        let recovery_removed = self
            .availability_runtime_recovery_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id)
            .is_some();
        if retry_removed || recovery_removed {
            self.notify_availability_retry_changed();
        }
    }

    fn set_availability_runtime_recovery_identity(
        &self,
        instance_id: ProjectInstanceId,
        runtime_identity: Option<AvailabilityRuntimeIdentity>,
    ) {
        let mut recoveries = self
            .availability_runtime_recovery_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match runtime_identity {
            Some(runtime_identity) => {
                recoveries.insert(instance_id, runtime_identity);
            }
            None => {
                recoveries.remove(&instance_id);
            }
        }
    }

    fn advance_availability_runtime_attempt_generation(&self, instance_id: ProjectInstanceId) {
        let mut generations = self
            .availability_runtime_attempt_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = generations.entry(instance_id).or_default();
        *generation = generation.saturating_add(1);
    }

    fn availability_runtime_recovery_matches(
        &self,
        instance_id: ProjectInstanceId,
        runtime_identity: &AvailabilityRuntimeIdentity,
    ) -> bool {
        self.availability_runtime_recovery_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance_id)
            .is_some_and(|pending| pending == runtime_identity)
    }

    async fn availability_runtime_identity(
        &self,
        instance_id: ProjectInstanceId,
    ) -> AvailabilityRuntimeIdentity {
        let configuration_revision = self
            .registry
            .lock()
            .await
            .configuration_revision(instance_id);
        let service_runtimes = self
            .services
            .lock()
            .await
            .iter()
            .filter(|(key, _)| key.instance() == instance_id)
            .map(|(key, service)| {
                (
                    key.clone(),
                    (
                        service.controller_generation,
                        matches!(&service.runtime_state, ServiceRuntime::Controller(_)),
                    ),
                )
            })
            .collect();
        let attempt_generation = self
            .availability_runtime_attempt_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance_id)
            .copied()
            .unwrap_or_default();
        AvailabilityRuntimeIdentity {
            configuration_revision,
            attempt_generation,
            service_runtimes,
        }
    }

    fn ensure_availability_retry_scheduled(&self, instance_id: ProjectInstanceId) {
        let now = self.availability_now();
        let mut retries = self
            .availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inserted =
            if let std::collections::hash_map::Entry::Vacant(entry) = retries.entry(instance_id) {
                entry.insert(AvailabilityRetryState {
                    failure_count: 1,
                    next_attempt_at: Some(now + Self::availability_retry_delay(1)),
                });
                true
            } else {
                false
            };
        drop(retries);
        if inserted {
            self.notify_availability_retry_changed();
        }
    }

    async fn hydrate_availability_retries(&self, instance_ids: &[ProjectInstanceId]) {
        let now = self.availability_now();
        for instance_id in instance_ids.iter().copied() {
            if self
                .availability_retries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&instance_id)
            {
                continue;
            }
            let mut availability = match self.load_availability(instance_id).await {
                Ok(availability) => availability,
                Err(error) => {
                    warn!("Failed to hydrate availability retry for {instance_id}: {error:#}");
                    continue;
                }
            };
            match availability.snapshot().await {
                Ok(snapshot)
                    if snapshot.desired_up_at(now)
                        && snapshot.last_convergence_error().is_some() =>
                {
                    self.ensure_availability_retry_scheduled(instance_id);
                }
                Ok(_) => {}
                Err(error) => {
                    warn!("Failed to hydrate availability retry for {instance_id}: {error:#}");
                }
            }
        }
    }

    fn record_availability_retry_failure(&self, instance_id: ProjectInstanceId) {
        let now = self.availability_now();
        let mut retries = self
            .availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failure_count = retries
            .get(&instance_id)
            .map_or(1, |retry| retry.failure_count.saturating_add(1));
        retries.insert(
            instance_id,
            AvailabilityRetryState {
                failure_count,
                next_attempt_at: Some(now + Self::availability_retry_delay(failure_count)),
            },
        );
        drop(retries);
        self.notify_availability_retry_changed();
    }

    fn automatic_availability_retry_attempt(
        &self,
        instance_id: ProjectInstanceId,
    ) -> AvailabilityRetryAttempt {
        let now = self.availability_now();
        let mut retries = self
            .availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inserted = !retries.contains_key(&instance_id);
        let retry = retries
            .entry(instance_id)
            .or_insert_with(|| AvailabilityRetryState {
                failure_count: 1,
                next_attempt_at: Some(now + Self::availability_retry_delay(1)),
            });
        let attempt = match retry.next_attempt_at {
            Some(next_attempt_at) if now >= next_attempt_at => {
                let failure_count = retry.failure_count;
                retry.next_attempt_at = None;
                AvailabilityRetryAttempt::Claimed(AvailabilityRetryClaim {
                    retries: self.availability_retries.clone(),
                    runtime_recovery_identities: self
                        .availability_runtime_recovery_identity
                        .clone(),
                    retry_changed: self.availability_retry_changed.clone(),
                    event_sender: self.event_sender.clone(),
                    clock: self.availability_clock.clone(),
                    instance_id,
                    failure_count,
                    restore_delay: Self::availability_retry_delay(failure_count),
                    detached_retry: None,
                    detached_recovery_identity: None,
                    armed: true,
                })
            }
            Some(_) | None => AvailabilityRetryAttempt::Deferred,
        };
        let changed = inserted || matches!(&attempt, AvailabilityRetryAttempt::Claimed(_));
        drop(retries);
        if changed {
            self.notify_availability_retry_changed();
        }
        attempt
    }

    fn queue_overdue_availability_retry(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Option<AvailabilityRetryClaim> {
        let now = self.availability_now();
        let mut retries = self
            .availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failure_count = retries.get_mut(&instance_id).and_then(|retry| {
            retry
                .next_attempt_at
                .is_some_and(|next_attempt_at| next_attempt_at <= now)
                .then(|| {
                    retry.next_attempt_at = None;
                    retry.failure_count
                })
        });
        drop(retries);
        if failure_count.is_some() {
            self.notify_availability_retry_changed();
        }
        failure_count.map(|failure_count| AvailabilityRetryClaim {
            retries: self.availability_retries.clone(),
            runtime_recovery_identities: self.availability_runtime_recovery_identity.clone(),
            retry_changed: self.availability_retry_changed.clone(),
            event_sender: self.event_sender.clone(),
            clock: self.availability_clock.clone(),
            instance_id,
            failure_count,
            restore_delay: AVAILABILITY_BUSY_RETRY_DELAY,
            detached_retry: None,
            detached_recovery_identity: None,
            armed: true,
        })
    }

    fn reset_availability_retry_for_explicit_attempt(
        &self,
        instance_id: ProjectInstanceId,
    ) -> AvailabilityRetryClaim {
        let prior_retry = self
            .availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
        let recovery_identity = self
            .availability_runtime_recovery_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
        if prior_retry.is_some() || recovery_identity.is_some() {
            self.notify_availability_retry_changed();
        }
        let detached_retry = prior_retry.unwrap_or_else(|| AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(self.availability_now() + Self::availability_retry_delay(1)),
        });
        AvailabilityRetryClaim {
            retries: self.availability_retries.clone(),
            runtime_recovery_identities: self.availability_runtime_recovery_identity.clone(),
            retry_changed: self.availability_retry_changed.clone(),
            event_sender: self.event_sender.clone(),
            clock: self.availability_clock.clone(),
            instance_id,
            failure_count: detached_retry.failure_count,
            restore_delay: std::time::Duration::ZERO,
            detached_retry: Some(detached_retry),
            detached_recovery_identity: recovery_identity,
            armed: true,
        }
    }

    fn availability_retry_deadline(&self, instance_id: ProjectInstanceId) -> Option<SystemTime> {
        self.availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance_id)
            .and_then(|retry| retry.next_attempt_at)
    }

    fn schedule_overdue_availability_retry(
        &self,
        instance_id: ProjectInstanceId,
        delay: std::time::Duration,
    ) -> Option<AvailabilityRetryState> {
        let now = self.availability_now();
        let mut retries = self
            .availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let scheduled = retries.get_mut(&instance_id).and_then(|retry| {
            retry
                .next_attempt_at
                .is_some_and(|next_attempt_at| next_attempt_at <= now)
                .then(|| {
                    retry.next_attempt_at = Some(now + delay);
                    *retry
                })
        });
        drop(retries);
        if scheduled.is_some() {
            self.notify_availability_retry_changed();
        }
        scheduled
    }

    fn defer_overdue_availability_retry(&self, instance_id: ProjectInstanceId) {
        self.schedule_overdue_availability_retry(instance_id, AVAILABILITY_BUSY_RETRY_DELAY);
    }

    fn availability_maintenance_delay(&self) -> std::time::Duration {
        let now = self.availability_now();
        self.availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter_map(|retry| retry.next_attempt_at)
            .map(|deadline| deadline.duration_since(now).unwrap_or_default())
            .min()
            .map_or(AVAILABILITY_MAINTENANCE_INTERVAL, |delay| {
                delay.min(AVAILABILITY_MAINTENANCE_INTERVAL)
            })
    }

    pub(crate) async fn wait_for_availability_maintenance(&self) {
        let periodic_deadline = tokio::time::Instant::now() + AVAILABILITY_MAINTENANCE_INTERVAL;
        loop {
            let retry_changed = self.availability_retry_changed.notified();
            let retry_deadline =
                tokio::time::Instant::now() + self.availability_maintenance_delay();
            tokio::select! {
                () = tokio::time::sleep_until(periodic_deadline.min(retry_deadline)) => return,
                () = retry_changed => {}
            }
        }
    }

    fn availability_retry_attempt(
        &self,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        availability: &ProjectAvailability,
        retry_mode: AvailabilityRetryMode,
    ) -> AvailabilityRetryAttempt {
        if !matches!(decision, ConvergenceDecision::EnsureUp)
            || availability.last_convergence_error().is_none()
        {
            self.clear_availability_retry(instance_id);
            return AvailabilityRetryAttempt::Proceed;
        }
        if matches!(retry_mode, AvailabilityRetryMode::AutomaticLifecycleOnly) {
            return AvailabilityRetryAttempt::Deferred;
        }
        if matches!(
            retry_mode,
            AvailabilityRetryMode::Explicit | AvailabilityRetryMode::ConfigurationChange
        ) {
            return AvailabilityRetryAttempt::Claimed(
                self.reset_availability_retry_for_explicit_attempt(instance_id),
            );
        }
        self.automatic_availability_retry_attempt(instance_id)
    }

    fn convergence_failure_reason(desired_up: bool) -> &'static str {
        if desired_up {
            "The last convergence attempt failed; locald will retry automatically. Resume retries immediately."
        } else {
            "The last convergence attempt toward stopped failed; locald will retry automatically."
        }
    }

    async fn load_availability(
        &self,
        instance_id: ProjectInstanceId,
    ) -> std::result::Result<AvailabilityStore<SharedAvailabilityClock>, AvailabilityError> {
        AvailabilityStore::load_with_clock(
            &self.availability_data_dir,
            instance_id,
            self.availability_clock.clone(),
        )
        .await
    }

    async fn trusted_launch_path_if_present(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<Option<String>> {
        if !self.availability_record_exists(instance_id).await? {
            return Ok(None);
        }
        let mut availability = self.load_availability(instance_id).await?;
        Ok(availability
            .snapshot()
            .await?
            .trusted_launch_path()
            .map(ToOwned::to_owned))
    }

    fn availability_transition_key(&self) -> usize {
        Arc::as_ptr(&self.availability_transition_gate) as usize
    }

    fn ensure_accepting_new_lifecycle_request(&self) -> Result<()> {
        if self.is_shutting_down() {
            Err(DaemonShuttingDown.into())
        } else {
            Ok(())
        }
    }

    fn ensure_accepting_lifecycle_requests(&self) -> Result<()> {
        let availability_transition_admitted = AVAILABILITY_TRANSITION_ADMITTED
            .try_with(|admitted| *admitted == self.availability_transition_key())
            .unwrap_or(false);
        if self.is_shutting_down() && !availability_transition_admitted {
            Err(DaemonShuttingDown.into())
        } else {
            Ok(())
        }
    }

    fn ensure_lifecycle_publication_available(&self) -> Result<()> {
        anyhow::ensure!(
            !self
                .lifecycle_recovery_required
                .load(AtomicOrdering::Acquire),
            "lifecycle state requires daemon restart so the active transaction can be recovered before more lifecycle changes"
        );
        anyhow::ensure!(
            !self
                .catalog_publication_recovery_required
                .load(AtomicOrdering::Acquire),
            "catalog and domain state require daemon restart so the active publication can be recovered before more lifecycle changes"
        );
        Ok(())
    }

    /// Admit one availability transition and drain it before teardown.
    ///
    /// The transition may call lifecycle helpers on this manager after the
    /// shutdown request is published. It must not call [`Self::shutdown`],
    /// which waits for this method's own shared permit. Nested availability
    /// transitions are rejected before they can request another read permit.
    async fn run_admitted_availability_transition<Output, MakeTransition, Transition>(
        &self,
        make_transition: MakeTransition,
    ) -> Result<Output>
    where
        MakeTransition: FnOnce() -> Transition,
        Transition: std::future::Future<Output = Result<Output>>,
    {
        let reentrant = AVAILABILITY_TRANSITION_ADMITTED
            .try_with(|admitted| *admitted == self.availability_transition_key())
            .unwrap_or(false);
        if reentrant {
            return Err(ReentrantAvailabilityTransition.into());
        }
        let transition_guard = self.availability_transition_gate.read().await;
        self.ensure_accepting_new_lifecycle_request()?;
        let result = AVAILABILITY_TRANSITION_ADMITTED
            .scope(self.availability_transition_key(), make_transition())
            .await;
        drop(transition_guard);
        result
    }

    pub async fn get_service_controller(
        &self,
        name: &str,
    ) -> Option<Arc<tokio::sync::Mutex<dyn ServiceController>>> {
        let services = self.services.lock().await;
        let key = Self::unique_service_key(&services, name).ok().flatten()?;
        Self::controller_for_key(&services, &key)
    }

    pub(crate) async fn get_instance_service_controller(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Option<Arc<tokio::sync::Mutex<dyn ServiceController>>> {
        let services = self.services.lock().await;
        let key = Self::service_key_for_instance(&services, instance_id, name)?;
        Self::controller_for_key(&services, &key)
    }

    fn controller_for_key(
        services: &HashMap<ServiceKey, Service>,
        key: &ServiceKey,
    ) -> Option<Arc<tokio::sync::Mutex<dyn ServiceController>>> {
        if let Some(service) = services.get(key) {
            if let ServiceRuntime::Controller(c) = &service.runtime_state {
                return Some(c.clone());
            }
        }
        None
    }

    /// Create a new `ProcessManager`.
    ///
    /// # Arguments
    ///
    /// * `notify_socket_path` - Path to the Unix socket for `sd_notify` messages.
    /// * `state_manager` - State persistence manager.
    /// * `registry` - Project registry.
    pub fn new(
        notify_socket_path: PathBuf,
        state_manager: Arc<StateManager>,
        registry: Arc<Mutex<Registry>>,
        attachments: Arc<Mutex<AttachmentStore>>,
        external_log_sender: Option<broadcast::Sender<LogEntry>>,
    ) -> Result<Self> {
        #[cfg(test)]
        let availability_data_dir = state_manager
            .path()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("locald-test-data");
        #[cfg(not(test))]
        let availability_data_dir = locald_core::storage::data_dir();
        Self::new_with_availability_data_dir(
            notify_socket_path,
            state_manager,
            registry,
            attachments,
            external_log_sender,
            availability_data_dir,
        )
    }

    fn new_with_availability_data_dir(
        notify_socket_path: PathBuf,
        state_manager: Arc<StateManager>,
        registry: Arc<Mutex<Registry>>,
        attachments: Arc<Mutex<AttachmentStore>>,
        external_log_sender: Option<broadcast::Sender<LogEntry>>,
        availability_data_dir: PathBuf,
    ) -> Result<Self> {
        Self::new_with_availability_data_dir_and_clock(
            notify_socket_path,
            state_manager,
            registry,
            attachments,
            external_log_sender,
            availability_data_dir,
            SharedAvailabilityClock::system(),
        )
    }

    fn new_with_availability_data_dir_and_clock(
        notify_socket_path: PathBuf,
        state_manager: Arc<StateManager>,
        registry: Arc<Mutex<Registry>>,
        attachments: Arc<Mutex<AttachmentStore>>,
        external_log_sender: Option<broadcast::Sender<LogEntry>>,
        availability_data_dir: PathBuf,
        availability_clock: SharedAvailabilityClock,
    ) -> Result<Self> {
        let (tx, _) = if let Some(tx) = external_log_sender {
            (tx, broadcast::channel(1).1) // Dummy receiver
        } else {
            broadcast::channel(100)
        };
        let (instance_log_tx, _) = broadcast::channel(100);
        let (event_tx, _) = broadcast::channel(100);

        let services = Arc::new(Mutex::new(HashMap::new()));
        let proxy_ports = Arc::new(Mutex::new((None, None)));
        let proxy_ports_changed = Arc::new(Notify::new());

        let (domain_index, publisher_authority, catalog_publication_journal) = {
            let registry_snapshot = registry
                .try_lock()
                .context("project identity catalog is busy during manager initialization")?;
            (
                SharedDomainIndex::new(registry_snapshot.domain_index().clone()),
                PublisherAuthority::new(&registry_snapshot)
                    .map_err(|error| anyhow::anyhow!(error.to_string()))
                    .context("failed to initialize published endpoint authority")?,
                CatalogPublicationJournal::for_catalog_path(registry_snapshot.storage_path())
                    .context("failed to initialize catalog publication journal")?,
            )
        };

        let health_monitor = HealthMonitor::new(
            services.clone(),
            event_tx.clone(),
            proxy_ports.clone(),
            domain_index.clone(),
        );

        let runtime = Arc::new(Runtime::new(notify_socket_path));

        let factories: Vec<Arc<dyn ServiceFactory>> = vec![
            Arc::new(crate::service::postgres::PostgresFactory),
            Arc::new(crate::service::site::SiteFactory),
            Arc::new(crate::service::exec::ExecFactory::new(
                runtime.process.clone(),
            )),
        ];

        let lifecycle_journal = LifecycleJournal::at(&availability_data_dir);
        Ok(Self {
            services,
            listener_runtimes: Arc::new(Mutex::new(HashMap::new())),
            log_sender: tx,
            instance_log_sender: instance_log_tx,
            event_sender: event_tx,
            log_buffers: Arc::new(StdMutex::new(HashMap::new())),
            state_manager,
            runtime,
            proxy_ports,
            proxy_ports_changed,
            watchers: Arc::new(Mutex::new(HashMap::new())),
            registry,
            domain_index,
            publisher_authority,
            publisher_begin_operations: PublisherBeginOperations::new(),
            publisher_transition_lock: Arc::new(Mutex::new(())),
            attachments,
            attachment_transition_lock: Arc::new(Mutex::new(())),
            lifecycle_publication_lock: Arc::new(Mutex::new(())),
            lifecycle_recovery_required: Arc::new(AtomicBool::new(false)),
            catalog_publication_recovery_required: Arc::new(AtomicBool::new(false)),
            catalog_publication_in_flight: Arc::new(AtomicBool::new(false)),
            pending_initial_availability: Arc::new(StdMutex::new(HashSet::new())),
            health_monitor,
            factories,
            hosts_sync_guard: ConcurrencyGuard::new(),
            host_set_writer: Arc::new(DefaultHostSetWriter),
            port_allocator: PortAllocator::new(),
            config_transition_locks: Arc::new(Mutex::new(HashMap::new())),
            availability_coordinators: Arc::new(Mutex::new(HashMap::new())),
            availability_retries: Arc::new(StdMutex::new(HashMap::new())),
            availability_runtime_recovery_identity: Arc::new(StdMutex::new(HashMap::new())),
            availability_runtime_attempt_generations: Arc::new(StdMutex::new(HashMap::new())),
            availability_retry_changed: Arc::new(Notify::new()),
            availability_transition_gate: Arc::new(RwLock::new(())),
            pending_config_reloads: Arc::new(Mutex::new(HashSet::new())),
            forgotten_reload_paths: Arc::new(Mutex::new(HashSet::new())),
            service_stop_suppressions: Arc::new(Mutex::new(HashSet::new())),
            deferred_generated_file_cleanups: Arc::new(Mutex::new(Vec::new())),
            generated_file_cleanup_retry_lock: Arc::new(Mutex::new(())),
            drafts: crate::drafts::DraftStore::new(&availability_data_dir),
            draft_operations: Arc::new(Mutex::new(HashMap::new())),
            availability_data_dir,
            availability_clock,
            lifecycle_journal,
            catalog_publication_journal,
            runtime_projection_lock: Arc::new(RwLock::new(())),
            project_verification: Arc::new(project_verification::ProjectVerification::default()),
            checkout_inspection_slots: project_verification::inspection_slots(),
            config_discovery_slots: project_verification::inspection_slots(),
            checkout_inspection_stop: Arc::new(Notify::new()),
            state_persistence_lock: Arc::new(Mutex::new(())),
            runtime_recovery_snapshots: Arc::new(StdMutex::new(HashMap::new())),
            previous_runtime: Arc::new(StdMutex::new(
                runtime_recovery::PreviousRuntimeRecovery::default(),
            )),
            next_controller_generation: Arc::new(AtomicU64::new(1)),
            shutting_down: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            test_hooks: Arc::new(TestHooks::new()),
        })
    }

    #[cfg(test)]
    pub fn set_host_set_writer(&mut self, writer: Arc<dyn HostSetWriter>) {
        self.host_set_writer = writer;
    }

    #[cfg(test)]
    pub fn set_host_syncer(&mut self, writer: Arc<dyn HostSetWriter>) {
        self.set_host_set_writer(writer);
    }

    #[cfg(test)]
    fn set_pause_hook(&self, point: HookPoint, hook: ConfigPublicationHook) {
        self.test_hooks.set_pause(point, hook);
    }

    #[cfg(test)]
    async fn wait_at_hook(&self, point: HookPoint) {
        self.test_hooks.wait_at(point).await;
    }

    #[cfg(test)]
    fn test_counter(&self, counter: TestCounter) -> u64 {
        self.test_hooks.count(counter)
    }

    #[cfg(test)]
    fn set_readiness_wait_hook(&self, hook: Arc<Notify>) {
        self.test_hooks.set_readiness_wait(hook);
    }

    #[cfg(test)]
    fn readiness_wait_timeout(&self) -> Option<std::time::Duration> {
        self.test_hooks.readiness_wait_timeout()
    }

    pub(crate) fn use_sandbox_host_set_writer(&mut self) {
        self.host_set_writer = Arc::new(SandboxHostSetWriter);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn build_service_status(
        instance_id: ProjectInstanceId,
        configured_name: String,
        name: String,
        domain: Option<String>,
        path: Option<PathBuf>,
        proxy_ports: (Option<u16>, Option<u16>),
        mut health_status: HealthStatus,
        health_source: HealthSource,
        snapshot: RuntimeSnapshot,
        service_config: Option<&ServiceConfig>,
        workspace: Option<String>,
        constellation: Option<String>,
        mut warnings: Vec<String>,
    ) -> ServiceStatus {
        use locald_core::ipc::ServiceType;

        let (status, pid, port) = match snapshot {
            RuntimeSnapshot::Static {
                is_running,
                pid,
                port,
            } => (
                if is_running {
                    locald_core::state::ServiceState::Running
                } else {
                    locald_core::state::ServiceState::Stopped
                },
                pid,
                port,
            ),
            RuntimeSnapshot::Controller(c) => {
                let state = c.lock().await.read_state().await;
                (state.status, state.pid, state.port)
            }
            RuntimeSnapshot::ControllerReadOnly(c) => {
                let state = c.try_lock().ok().and_then(|controller| {
                    futures_util::FutureExt::now_or_never(controller.read_state())
                });
                match state {
                    Some(state) => (state.status, state.pid, state.port),
                    None => {
                        health_status = HealthStatus::Starting;
                        warnings.push(
                            "Service status is waiting for the current operation to finish."
                                .to_owned(),
                        );
                        (ServiceState::Building, None, None)
                    }
                }
            }
        };

        // Determine service type from config
        let service_type = service_config.map_or_else(ServiceType::default, ServiceType::from);

        // Owned routed domains remain meaningful while a service is stopped:
        // the proxy still serves locald's stopped/paused surface there. Raw
        // localhost URLs remain live-runtime diagnostics.
        let url = if matches!(service_type, ServiceType::Postgres | ServiceType::Worker) {
            None
        } else if let Some(domain) = domain.as_ref() {
            let (proxy_http, proxy_https) = proxy_ports;
            if let Some(port) = proxy_https {
                if port == 443 {
                    Some(format!("https://{domain}"))
                } else {
                    Some(format!("https://{domain}:{port}"))
                }
            } else if let Some(port) = proxy_http {
                if port == 80 {
                    Some(format!("http://{domain}"))
                } else {
                    Some(format!("http://{domain}:{port}"))
                }
            } else {
                Some(format!("https://{domain}"))
            }
        } else if status == locald_core::state::ServiceState::Running {
            port.map(|port| format!("http://localhost:{port}"))
        } else {
            None
        };

        // Compute the connection URL (raw connection string)
        let connection_url = if status == locald_core::state::ServiceState::Running {
            match service_config {
                Some(ServiceConfig::Typed(TypedServiceConfig::Postgres(_))) => {
                    port.map(|p| format!("postgres://postgres@localhost:{p}/postgres"))
                }
                _ => port.map(|p| format!("http://localhost:{p}")),
            }
        } else {
            None
        };

        let open_url = url
            .as_deref()
            .and_then(|origin| service_config.and_then(|config| config.open_url(origin)));
        ServiceStatus {
            open_url,
            name: name.clone(),
            instance_id: Some(instance_id),
            service_name: Some(configured_name),
            service_type,
            pid,
            port,
            status,
            url,
            connection_url,
            health_status,
            health_source,
            path,
            domain,
            workspace,
            constellation,
            warnings,
            publication: None,
        }
    }

    async fn published_service_status(
        &self,
        record: &locald_core::catalog::ProjectInstanceRecord,
        declaration: &PublishedServiceDeclaration,
    ) -> ServiceStatus {
        self.published_service_status_with_state(record, declaration, None)
            .await
    }

    async fn published_service_status_with_state(
        &self,
        record: &locald_core::catalog::ProjectInstanceRecord,
        declaration: &PublishedServiceDeclaration,
        exact_state: Option<PublicationState>,
    ) -> ServiceStatus {
        use locald_core::ipc::ServiceType;

        let (publication_state, explanation, next_step) = if self
            .project_verification_pending(record.id)
        {
            let error = self.project_verification_error(record.id);
            (
                PublicationState::WaitingForPublisher,
                error.as_ref().map_or_else(
                    || "locald is checking this project's checkout, availability setting, and previous processes before allowing traffic.".to_owned(),
                    |error| format!("locald could not finish this project's startup checks: {error}"),
                ),
                Some(if error.is_some() {
                    "Inspect this project's status for the failed check. Other projects remain available."
                } else {
                    "Wait for this project's startup checks to finish. Other projects remain available."
                }.to_owned()),
            )
        } else if record.presence == CatalogPresence::Missing {
            Self::published_state_guidance(PublicationState::InstanceMissing)
        } else if let Some(exact_state) = exact_state {
            // Domain routing obtained this state atomically with its optional
            // request-scoped route. Reopening durable availability here would
            // add per-request filesystem I/O and could only make the exact
            // authority result stale.
            Self::published_state_guidance(exact_state)
        } else {
            let paused = match self.load_availability(record.id).await {
                Ok(mut availability) => availability
                    .snapshot()
                    .await
                    .map(|availability| availability.is_paused()),
                Err(error) => Err(error),
            };
            match paused {
                Ok(true) => Self::published_state_guidance(PublicationState::RoutePaused),
                Ok(false) => {
                    let key = ServiceKey::new(
                        record.id,
                        ServiceName::new(declaration.service_name.as_str()),
                    );
                    let projection = self.publisher_authority.projection(&key).await;
                    match projection {
                        Ok(Some((state, _))) => Self::published_state_guidance(state),
                        Ok(None) => {
                            Self::published_state_guidance(PublicationState::WaitingForPublisher)
                        }
                        Err(error) => {
                            warn!(
                                "failed to read publication authority for service {} in instance {}: {error}",
                                declaration.service_name, declaration.project_instance_id
                            );
                            (
                                    PublicationState::WaitingForPublisher,
                                    "The stable service identity is declared, but locald could not verify its publisher authority."
                                        .to_owned(),
                                    Some(
                                        "Inspect locald status, then retry from the owning workflow."
                                            .to_owned(),
                                    ),
                                )
                        }
                    }
                }
                Err(error) => {
                    warn!(
                        "failed to read availability while projecting published service {} in instance {}: {error}",
                        declaration.service_name, declaration.project_instance_id
                    );
                    (
                            PublicationState::WaitingForPublisher,
                            "The stable service identity is declared, but locald could not verify its lifecycle state."
                                .to_owned(),
                            Some(
                                "Inspect project status, then start the service with its owning workflow."
                                    .to_owned(),
                            ),
                        )
                }
            }
        };
        let origin = declaration.origin.to_string();
        let domain = declaration
            .origin
            .domain()
            .ok()
            .map(|domain| domain.to_string());
        let project_name = record.display_name.as_deref();
        let configured_name = declaration.service_name.as_str().to_owned();
        let name = project_name.map_or_else(
            || configured_name.clone(),
            |project_name| format!("{project_name}:{configured_name}"),
        );

        ServiceStatus {
            name,
            instance_id: Some(record.id),
            service_name: Some(configured_name),
            service_type: ServiceType::Published,
            open_url: None,
            pid: None,
            port: None,
            status: ServiceState::ExternallyManaged,
            url: Some(origin.clone()),
            connection_url: None,
            domain,
            health_status: match publication_state {
                PublicationState::CheckingEndpoint | PublicationState::RoutePaused => {
                    HealthStatus::Starting
                }
                PublicationState::EndpointUnhealthy => HealthStatus::Unhealthy,
                PublicationState::Ready => HealthStatus::Healthy,
                PublicationState::WaitingForPublisher | PublicationState::InstanceMissing => {
                    HealthStatus::Unknown
                }
            },
            health_source: HealthSource::Http,
            path: record
                .current_path
                .clone()
                .or_else(|| Some(record.last_known_path.clone())),
            workspace: None,
            constellation: None,
            warnings: Vec::new(),
            publication: Some(PublicationStatus {
                state: publication_state,
                origin,
                explanation,
                next_step,
            }),
        }
    }

    fn published_state_guidance(
        state: PublicationState,
    ) -> (PublicationState, String, Option<String>) {
        let (explanation, next_step) = match state {
            PublicationState::WaitingForPublisher => (
                "The stable service identity is declared, but no external publisher currently fulfills it.",
                Some("Start the service with its owning workflow."),
            ),
            PublicationState::CheckingEndpoint => (
                "The owning workflow has published an exact endpoint, but locald has not authorized it for routing yet.",
                Some("Wait for locald to verify the published endpoint."),
            ),
            PublicationState::EndpointUnhealthy => (
                "The owning workflow is publishing this service, but its exact endpoint is unhealthy.",
                Some("Inspect the owning workflow and its `/api/health` endpoint."),
            ),
            PublicationState::Ready => (
                "The owning workflow is publishing a healthy endpoint through this stable origin.",
                None,
            ),
            PublicationState::RoutePaused => (
                "The project route is paused; locald is preserving this published origin without routing it.",
                Some("Resume the project to allow its owning workflow to restore publication."),
            ),
            PublicationState::InstanceMissing => (
                "The worktree for this published service is missing; locald is preserving its stable origin without routing it.",
                Some(
                    "Restore the worktree, or explicitly forget the project if this identity is no longer needed.",
                ),
            ),
        };
        (state, explanation.to_owned(), next_step.map(str::to_owned))
    }

    pub async fn set_http_port(&self, port: Option<u16>) {
        self.proxy_ports.lock().await.0 = port;
        self.proxy_ports_changed.notify_waiters();
    }

    pub async fn set_https_port(&self, port: Option<u16>) {
        self.proxy_ports.lock().await.1 = port;
        self.proxy_ports_changed.notify_waiters();
    }

    pub(crate) async fn validate_published_origins_for_https_listener(
        &self,
        advertised_https_port: Option<u16>,
    ) -> Result<()> {
        let registry = self.registry.lock().await;
        match advertised_https_port {
            Some(port) => registry
                .validate_published_origins_for_https_port(port)
                .context(
                    "durable published-service origins do not match this daemon's HTTPS listener",
                ),
            None => {
                anyhow::ensure!(
                    registry.published_declarations().next().is_none(),
                    "durable published-service origins require a working HTTPS listener; repair sandbox CA material and explicitly re-admit each published project configuration"
                );
                Ok(())
            }
        }
    }

    fn reap_dead_services(_name: &str, _service: &mut Service) {
        // Controllers handle their own reaping/status updates
    }

    /// Return a cloneable domain-ownership snapshot handle for routing and TLS.
    #[must_use]
    pub fn domain_index(&self) -> SharedDomainIndex {
        self.domain_index.clone()
    }

    /// Return the authoritative exact hostnames that require hosts-file mappings.
    #[must_use]
    pub fn hosts_domains(&self) -> Vec<String> {
        self.hosts_domain_names()
            .into_iter()
            .map(|domain| domain.to_string())
            .collect()
    }

    /// Return validated exact names for a privileged hosts-file writer.
    #[must_use]
    pub fn hosts_domain_names(&self) -> Vec<DomainName> {
        let index = self.domain_index.snapshot();
        #[cfg(target_os = "macos")]
        {
            index.macos_hosts_domain_names()
        }
        #[cfg(not(target_os = "macos"))]
        {
            index.hosts_domain_names()
        }
    }

    fn build_domain_claims(
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        domain_slug: Option<&str>,
    ) -> Result<Vec<DomainClaim>> {
        let base_domain = config.project.domain.clone().unwrap_or_else(|| {
            format!(
                "{}.localhost",
                sanitize_project_name_for_dns(&config.project.name)
            )
        });
        let mut base_domain = base_domain.parse::<DomainName>().with_context(|| {
            format!(
                "project `{}` has an invalid exact base domain `{base_domain}`",
                config.project.name
            )
        })?;
        if let Some(domain_slug) = domain_slug {
            // Worktree instances occupy a dedicated, readable DNS level:
            // <service>.<slug>.on.<project-domain>. This keeps mutable service
            // sets from ever colliding with persistent worktree slugs.
            base_domain = base_domain
                .with_prefix("on")
                .and_then(|worktree_namespace| worktree_namespace.with_prefix(domain_slug))
                .with_context(|| {
                    format!(
                        "project `{}` has an invalid persistent worktree slug `{domain_slug}`",
                        config.project.name
                    )
                })?;
        }
        let mut service_names = config.services.keys().cloned().collect::<Vec<_>>();
        service_names.sort();

        let mut claims = Vec::with_capacity(service_names.len());
        for service_name in service_names {
            let service_config = &config.services[&service_name];
            let runtime_name = format!("{}:{service_name}", config.project.name);
            match service_config.domains() {
                None => {
                    let domain = if service_name == "web" {
                        base_domain.clone()
                    } else {
                        let label = sanitize_service_name_for_dns(&service_name);
                        base_domain.with_prefix(&label).with_context(|| {
                            format!("service `{service_name}` has an invalid domain")
                        })?
                    };
                    claims.push(DomainClaim::service(domain, instance_id, runtime_name));
                }
                Some(configured_domains) => {
                    let mut has_primary = false;
                    for configured_domain in configured_domains {
                        let pattern =
                            Self::relative_service_domain(&base_domain, configured_domain)
                                .with_context(|| {
                                    format!(
                                        "service `{service_name}` has invalid relative domain claim `{configured_domain}`"
                                    )
                                })?;
                        let primary = pattern.is_exact() && !has_primary;
                        has_primary |= primary;
                        claims.push(DomainClaim::service_pattern(
                            pattern,
                            instance_id,
                            runtime_name.clone(),
                            primary,
                        ));
                    }
                }
            }
        }
        Ok(claims)
    }

    fn build_published_service_admissions(
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        claims: &[DomainClaim],
        advertised_https_port: u16,
    ) -> Result<Vec<PublishedServiceAdmission>> {
        let mut admissions = Vec::new();
        for (configured_name, service_config) in &config.services {
            let Some(published) = service_config.published() else {
                continue;
            };
            let runtime_name = format!("{}:{configured_name}", config.project.name);
            let mut domain_claims = BTreeSet::new();
            let mut primary_domain = None;
            for claim in claims {
                let DomainTarget::Service {
                    project_instance_id,
                    service_name: Some(service_name),
                    primary,
                } = &claim.target
                else {
                    continue;
                };
                if *project_instance_id != instance_id || service_name != &runtime_name {
                    continue;
                }
                domain_claims.insert(claim.domain.clone());
                if *primary {
                    anyhow::ensure!(
                        primary_domain.is_none(),
                        "published service `{configured_name}` has more than one primary domain"
                    );
                    let DomainPattern::Exact(domain) = &claim.domain else {
                        anyhow::bail!(
                            "published service `{configured_name}` has a wildcard primary domain"
                        );
                    };
                    primary_domain = Some(domain.clone());
                }
            }
            let primary_domain = primary_domain.with_context(|| {
                format!("published service `{configured_name}` has no primary exact domain")
            })?;
            let health = published.normalized_health_check();
            admissions.push(PublishedServiceAdmission {
                service_name: ServiceName::new(configured_name.clone()),
                origin: SemanticOrigin::https(&primary_domain, advertised_https_port),
                domain_claims,
                health_policy: PublishedHttpHealthPolicy::new(
                    health.path(),
                    health.interval_secs(),
                    health.timeout_secs(),
                )?,
            });
        }
        Ok(admissions)
    }

    fn admitted_published_service_projection(
        registry: &Registry,
        instance_id: ProjectInstanceId,
    ) -> Vec<PublishedServiceAdmission> {
        registry
            .published_declarations_for_instance(instance_id)
            .into_iter()
            .flat_map(|declarations| declarations.values())
            .map(|declaration| PublishedServiceAdmission {
                service_name: declaration.service_name.clone(),
                origin: declaration.origin.clone(),
                domain_claims: declaration.domain_claims.clone(),
                health_policy: declaration.health_policy.clone(),
            })
            .collect()
    }

    fn relative_service_domain(
        instance_root: &DomainName,
        configured: &str,
    ) -> Result<DomainPattern> {
        if configured == "@" {
            return Ok(DomainPattern::exact(instance_root.clone()));
        }
        if let Some(relative_suffix) = configured.strip_prefix("*.") {
            anyhow::ensure!(
                !relative_suffix.contains('*'),
                "only one leftmost `*.` wildcard label is supported"
            );
            anyhow::ensure!(
                instance_root.as_str() == "localhost"
                    || instance_root.as_str().ends_with(".localhost"),
                "wildcard service domains require a `.localhost` project namespace because custom suffixes do not have wildcard DNS resolution"
            );
            let suffix = format!("{relative_suffix}.{instance_root}")
                .parse::<DomainName>()
                .context("invalid wildcard suffix")?;
            return Ok(DomainPattern::wildcard(suffix));
        }
        anyhow::ensure!(
            !configured.contains('*'),
            "only a leftmost `*.` wildcard label is supported"
        );
        let domain = format!("{configured}.{instance_root}")
            .parse::<DomainName>()
            .context("invalid exact relative domain")?;
        Ok(DomainPattern::exact(domain))
    }

    fn effective_service_env(
        config: &LocaldConfig,
        dot_env_vars: &HashMap<String, String>,
        service_config: &ServiceConfig,
        trusted_launch_path: Option<&str>,
    ) -> (HashMap<String, String>, Option<String>) {
        let mut combined_env = HashMap::new();
        if Self::uses_host_launch_path(service_config)
            && let Some(path) = trusted_launch_path
        {
            combined_env.insert("PATH".to_owned(), path.to_owned());
        }
        combined_env.extend(dot_env_vars.clone());
        combined_env.extend(service_config.env().clone());

        let injected_database = if combined_env.contains_key("DATABASE_URL") {
            None
        } else {
            service_config.depends_on().iter().find_map(|dependency| {
                matches!(
                    config.services.get(dependency),
                    Some(ServiceConfig::Typed(TypedServiceConfig::Postgres(_)))
                )
                .then(|| dependency.clone())
            })
        };

        if let Some(dependency) = &injected_database {
            combined_env.insert(
                "DATABASE_URL".to_owned(),
                format!("${{services.{dependency}.url}}"),
            );
        }

        (combined_env, injected_database)
    }

    fn uses_host_launch_path(service_config: &ServiceConfig) -> bool {
        match service_config {
            ServiceConfig::Legacy(config)
            | ServiceConfig::Typed(TypedServiceConfig::Exec(config)) => config.build.is_none(),
            ServiceConfig::Typed(TypedServiceConfig::Worker(_)) => true,
            ServiceConfig::Typed(TypedServiceConfig::Site(config)) => !config.build.is_empty(),
            ServiceConfig::Typed(
                TypedServiceConfig::Postgres(_)
                | TypedServiceConfig::Container(_)
                | TypedServiceConfig::Published(_),
            ) => false,
        }
    }

    fn ensure_host_launch_context(
        project_name: &str,
        service_name: &str,
        service_config: &ServiceConfig,
        effective_env: &HashMap<String, String>,
    ) -> Result<()> {
        anyhow::ensure!(
            !Self::uses_host_launch_path(service_config) || effective_env.contains_key("PATH"),
            "missing_launch_context: project `{project_name}` requires a trusted PATH to launch host service `{service_name}`; run `locald up` once from an interactive shell"
        );
        Ok(())
    }

    fn configured_service_name<'a>(full_name: &'a str, config: &LocaldConfig) -> &'a str {
        full_name
            .strip_prefix(config.project.name.as_str())
            .and_then(|suffix| suffix.strip_prefix(':'))
            .unwrap_or(full_name)
    }

    fn service_key(
        instance_id: ProjectInstanceId,
        configured_name: impl Into<ServiceName>,
    ) -> ServiceKey {
        ServiceKey::new(instance_id, configured_name)
    }

    fn service_display_name(key: &ServiceKey, service: &Service) -> String {
        key.display_name(&service.config.project.name)
    }

    fn service_key_for_instance(
        services: &HashMap<ServiceKey, Service>,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Option<ServiceKey> {
        if let Some(key) = services
            .keys()
            .find(|key| key.instance() == instance_id && key.name().as_str() == name)
        {
            return Some(key.clone());
        }
        if let Some(key) = services.iter().find_map(|(key, service)| {
            (key.instance() == instance_id && Self::service_display_name(key, service) == name)
                .then(|| key.clone())
        }) {
            return Some(key);
        }
        let legacy_configured_name = name
            .split_once(':')
            .map(|(_, configured_name)| configured_name);
        services.keys().find_map(|key| {
            (key.instance() == instance_id && legacy_configured_name == Some(key.name().as_str()))
                .then(|| key.clone())
        })
    }

    fn unique_service_key(
        services: &HashMap<ServiceKey, Service>,
        name: &str,
    ) -> Result<Option<ServiceKey>> {
        let mut matches = services
            .iter()
            .filter(|(key, service)| Self::service_display_name(key, service) == name)
            .map(|(key, _)| key.clone());
        let first = matches.next();
        if let Some(second) = matches.next() {
            let first = first.as_ref().expect("second match requires first match");
            anyhow::bail!(
                "service `{name}` is ambiguous across project instances {} and {}",
                first.instance(),
                second.instance()
            );
        }
        Ok(first)
    }

    fn service_activation_closure(
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        selected_service: &str,
    ) -> Result<HashSet<ServiceKey>> {
        let selected = Self::configured_service_name(selected_service, config);
        anyhow::ensure!(
            config.services.contains_key(selected),
            "service `{selected_service}` is not present in the current project configuration"
        );
        anyhow::ensure!(
            !config.services[selected].is_published(),
            "service `{selected_service}` is externally managed; use its owning workflow to start or resume its publisher"
        );

        let mut pending = vec![selected.to_owned()];
        let mut local_names = HashSet::new();
        while let Some(name) = pending.pop() {
            if !local_names.insert(name.clone()) {
                continue;
            }
            let service = config.services.get(&name).with_context(|| {
                format!("service `{name}` disappeared from its dependency graph")
            })?;
            pending.extend(service.depends_on().iter().cloned());
        }

        Ok(local_names
            .into_iter()
            .map(|name| Self::service_key(instance_id, name))
            .collect())
    }

    fn requires_durable_process_ownership(service_config: &ServiceConfig) -> bool {
        matches!(
            service_config,
            ServiceConfig::Legacy(_)
                | ServiceConfig::Typed(
                    TypedServiceConfig::Exec(_)
                        | TypedServiceConfig::Worker(_)
                        | TypedServiceConfig::Container(_)
                )
        )
    }

    pub(crate) fn advance_service_projection(service: &mut Service) -> u64 {
        service.projection_generation = service.projection_generation.wrapping_add(1);
        service.projection_generation
    }

    async fn prepublication_stop_plan(
        &self,
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        candidate_domain_index: Arc<DomainIndex>,
        dot_env_vars: &HashMap<String, String>,
        trusted_launch_path: Option<&str>,
        options: PrepublicationStopOptions<'_>,
    ) -> Result<ConfigTransitionPlan> {
        let PrepublicationStopOptions {
            sorted_services,
            desired_service_names,
            readiness_probe_budget,
            project_path,
        } = options;
        let mut removed_service_names = {
            let services = self.services.lock().await;
            services
                .iter()
                .filter(|(key, _)| {
                    key.instance() == instance_id && !desired_service_names.contains(*key)
                })
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        };
        removed_service_names.sort();

        let mut changed_services = HashSet::new();
        let mut restart_service_names = Vec::new();
        let mut reusable_service_envs = HashMap::new();
        let mut stopped_service_projections = HashMap::new();
        let mut prepared_generated_files = HashMap::new();

        for service_name in sorted_services {
            let service_config = &config.services[service_name];
            let dependency_will_change = service_config
                .depends_on()
                .iter()
                .any(|dependency| changed_services.contains(dependency));
            let (combined_env, _) = Self::effective_service_env(
                config,
                dot_env_vars,
                service_config,
                trusted_launch_path,
            );
            let manager = self.clone();
            let expected_instance = instance_id;
            let candidate_domain_index = Arc::clone(&candidate_domain_index);
            let resolved_env =
                ConfigLoader::resolve_env(&combined_env, config, move |name, field| {
                    let manager = manager.clone();
                    let candidate_domain_index = Arc::clone(&candidate_domain_index);
                    async move {
                        manager
                            .get_service_field_from_domain_index(
                                &name,
                                &field,
                                expected_instance,
                                Some(candidate_domain_index),
                            )
                            .await
                    }
                })
                .await
                .ok();
            let key = Self::service_key(instance_id, service_name.clone());
            let full_name = key.display_name(&config.project.name);
            let service_snapshot = {
                let services = self.services.lock().await;
                services.get(&key).map(|service| {
                    let controller = match &service.runtime_state {
                        ServiceRuntime::Controller(controller) => Some(controller.clone()),
                        ServiceRuntime::None => None,
                    };
                    (
                        service.instance_id,
                        service.path.clone(),
                        service.config.project.name.clone(),
                        service.service_config.clone(),
                        service.resolved_env.clone(),
                        controller,
                        service.health_status,
                        service.sticky_port,
                        service.generated_files.clone(),
                    )
                })
            };

            let (has_controller, is_up_to_date, is_stopped_projection, prepared_generated_file_set) =
                match service_snapshot {
                    Some((loaded_instance, loaded_path, _, _, _, Some(_), _, _, _))
                        if loaded_instance != instance_id =>
                    {
                        anyhow::bail!(
                            "service `{full_name}` is still loaded by project instance {loaded_instance} at {}; stop that project before starting instance {instance_id}",
                            loaded_path.display()
                        );
                    }
                    Some((
                        _,
                        loaded_path,
                        loaded_project_name,
                        current_config,
                        current_env,
                        Some(controller),
                        health_status,
                        sticky_port,
                        generated_files,
                    )) => {
                        let controller_guard = controller.lock().await;
                        let runtime_state = controller_guard.read_state().await;
                        let owned_process_id = controller_guard.owned_process_id();
                        let has_process_identity = controller_guard.process_identity().is_some();
                        drop(controller_guard);
                        let has_durable_process_ownership =
                            !Self::requires_durable_process_ownership(service_config)
                                || (owned_process_id.is_some() && has_process_identity);
                        let environment_matches = resolved_env
                            .as_ref()
                            .is_some_and(|resolved_env| current_env == *resolved_env);
                        let prepared_generated_file_set =
                            crate::generated_files::prepare_for_materialization(
                                &self.availability_data_dir,
                                project_path,
                                &key,
                                service_config,
                                generated_files.as_ref(),
                            )
                        .await
                        .with_context(|| {
                            format!(
                                "failed to prepare generated files for active service `{full_name}`"
                            )
                        })?;
                        let generated_sources_match = match (
                            generated_files.as_ref(),
                            prepared_generated_file_set.as_ref(),
                        ) {
                            (Some(generated_files), Some(prepared)) => {
                                generated_files.matches_prepared(prepared).await
                            }
                            (None, None) => true,
                            _ => false,
                        };
                        let static_configuration_matches = !dependency_will_change
                            && has_durable_process_ownership
                            && loaded_project_name == config.project.name
                            && current_config.runtime_eq(service_config)
                            && generated_sources_match
                            && environment_matches;
                        let runtime_is_reusable =
                            match (runtime_state.status, health_status, service_config) {
                                (ServiceState::Running, HealthStatus::Healthy, _) => true,
                                (
                                    ServiceState::Running,
                                    HealthStatus::Starting,
                                    ServiceConfig::Typed(TypedServiceConfig::Site(_)),
                                ) if static_configuration_matches => {
                                    let requirement = ReadinessRequirement::for_service(
                                    service_config,
                                    sticky_port,
                                )
                                .with_context(|| {
                                    format!(
                                        "service `{full_name}` has an invalid readiness contract"
                                    )
                                })?;
                                    let probe_succeeded = requirement
                                        .probe_once(
                                            Some(&loaded_path),
                                            &current_env,
                                            readiness_probe_budget,
                                        )
                                        .await;
                                    if probe_succeeded {
                                        self.publish_successful_readiness_probe(
                                            &full_name,
                                            instance_id,
                                            &controller,
                                            &requirement,
                                        )
                                        .await
                                    } else {
                                        false
                                    }
                                }
                                (ServiceState::Running, HealthStatus::Starting, _) => true,
                                (
                                    ServiceState::Building,
                                    HealthStatus::Starting,
                                    ServiceConfig::Typed(TypedServiceConfig::Site(_)),
                                ) => true,
                                _ => false,
                            };
                        (
                            true,
                            static_configuration_matches && runtime_is_reusable,
                            false,
                            prepared_generated_file_set,
                        )
                    }
                    Some((_, _, _, _, _, None, _, _, _)) => (false, false, true, None),
                    None => (false, false, false, None),
                };

            if is_stopped_projection {
                stopped_service_projections
                    .insert(key.clone(), (service_config.clone(), resolved_env.clone()));
            }

            if !is_up_to_date {
                changed_services.insert(service_name.clone());
                if has_controller {
                    if let Some(prepared) = prepared_generated_file_set {
                        prepared_generated_files.insert(key.clone(), prepared);
                    }
                    restart_service_names.push(key);
                }
            } else if let Some(resolved_env) = resolved_env {
                reusable_service_envs.insert(key, resolved_env);
            }
        }

        // Dependents are later in startup order, so reverse it for shutdown.
        restart_service_names.reverse();
        Ok(ConfigTransitionPlan {
            removed_service_names,
            restart_service_names,
            reusable_service_envs,
            stopped_service_projections,
            prepared_generated_files,
        })
    }

    fn domain_for_service(&self, instance_id: ProjectInstanceId, name: &str) -> Option<String> {
        self.domain_index
            .snapshot()
            .domain_for_service(instance_id, name)
            .map(ToString::to_string)
    }

    #[allow(clippy::significant_drop_tightening)]
    async fn get_service_status(
        &self,
        key: &ServiceKey,
    ) -> Option<(ServiceStatus, ServiceProjectionToken)> {
        let proxy_ports = { *self.proxy_ports.lock().await };
        let (
            domain,
            path,
            health_status,
            health_source,
            snapshot,
            service_config,
            workspace,
            constellation,
            warnings,
            projection,
            display_name,
        ) = {
            let mut services = self.services.lock().await;
            let service = services.get_mut(key)?;
            let display_name = Self::service_display_name(key, service);
            // We reap here to ensure status is up to date for single service query too
            Self::reap_dead_services(&display_name, service);

            let snapshot = match &service.runtime_state {
                ServiceRuntime::Controller(c) => RuntimeSnapshot::Controller(c.clone()),
                ServiceRuntime::None => RuntimeSnapshot::Static {
                    is_running: false,
                    pid: None,
                    port: None,
                },
            };

            (
                self.domain_for_service(service.instance_id, &display_name),
                Some(service.path.clone()),
                service.health_status,
                service.health_source,
                snapshot,
                service.service_config.clone(),
                service.config.project.workspace.clone(),
                service.config.project.constellation.clone(),
                service.warnings.clone(),
                ServiceProjectionToken {
                    instance_id: service.instance_id,
                    controller_generation: service.controller_generation,
                    projection_generation: service.projection_generation,
                    has_controller: matches!(service.runtime_state, ServiceRuntime::Controller(_)),
                },
                display_name,
            )
        };

        Some((
            Self::build_service_status(
                key.instance(),
                key.name().as_str().to_owned(),
                display_name,
                domain,
                path,
                proxy_ports,
                health_status,
                health_source,
                snapshot,
                Some(&service_config),
                workspace,
                constellation,
                warnings,
            )
            .await,
            projection,
        ))
    }

    async fn broadcast_service_update(&self, key: &ServiceKey) {
        if let Some((status, projection)) = self.get_service_status(key).await {
            let services = self.services.lock().await;
            if services
                .get(key)
                .is_some_and(|service| projection.matches(service))
            {
                let _ = self
                    .event_sender
                    .send(Event::ServiceUpdate(Box::new(status)));
            }
        }
    }

    async fn publish_publisher_pause_transition(
        &self,
        instance_id: ProjectInstanceId,
        was_paused: bool,
        is_paused: bool,
    ) -> Result<bool> {
        let changed = was_paused != is_paused;
        // Always reaffirm the durable value. A prior lifecycle transaction can
        // have committed while a resume barrier was pending; retrying the
        // idempotent lifecycle operation must heal endpoint authority rather
        // than returning early from the durable no-op.
        let _publisher_transition = self.publisher_transition_lock.lock().await;
        self.publisher_authority
            .set_project_paused(instance_id, is_paused)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
            .context("failed to publish project pause policy to endpoint authority")?;
        let has_published_declarations = self
            .registry
            .lock()
            .await
            .published_declarations_for_instance(instance_id)
            .is_some_and(|declarations| !declarations.is_empty());
        if changed && has_published_declarations {
            let _ = self.event_sender.send(Event::ServiceListChanged);
        }
        Ok(changed && has_published_declarations)
    }

    fn retire_log_buffers_for_instance(&self, instance_id: ProjectInstanceId) {
        self.clear_availability_retry(instance_id);
        self.availability_runtime_attempt_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
        #[allow(clippy::expect_used)]
        let mut buffers = self.log_buffers.lock().expect("log buffer mutex poisoned");
        buffers.retain(|key, _| key.instance() != instance_id);
        let _ = self
            .event_sender
            .send(Event::LogInstanceRetired(instance_id));
    }

    async fn broadcast_log(
        &self,
        key: ServiceKey,
        controller_generation: u64,
        mut entry: LogEntry,
    ) {
        let services = self.services.lock().await;
        let Some(service) = services.get(&key).filter(|service| {
            service.controller_generation == controller_generation
                && matches!(service.runtime_state, ServiceRuntime::Controller(_))
        }) else {
            return;
        };
        entry.instance_id = Some(key.instance());
        entry.service_name = Some(key.name().as_str().to_owned());
        entry.service = Self::service_display_name(&key, service);
        entry.service_domain = self
            .domain_index
            .snapshot()
            .domain_for_service(key.instance(), &entry.service)
            .map(ToString::to_string);

        // The services guard is the lifecycle fence for both validation and
        // publication. Retirement takes the same services -> log_buffers lock
        // order, so a validated log cannot recreate a buffer after purge.
        #[cfg(test)]
        self.wait_at_hook(HookPoint::BroadcastLogValidation).await;

        info!("Broadcasting log for {}: {}", entry.service, entry.message);
        // Publish the buffered entry and its live event under the same lock.
        // This gives SSE subscribers an atomic snapshot/live cut: a log is
        // either present in the captured snapshot or arrives on the receiver.
        {
            #[allow(clippy::expect_used)]
            let mut buffers = self.log_buffers.lock().expect("log buffer mutex poisoned");
            let buffer = buffers
                .entry(key.clone())
                .or_insert_with(|| InstanceLogBuffer {
                    instance_id: key.instance(),
                    logs: LogBuffer::new(LOG_BUFFER_SIZE),
                });
            buffer.logs.push(entry.clone());
            let _ = self.event_sender.send(Event::Log(entry.clone()));
        }
        drop(services);

        // Broadcast (ignore error if no receivers)
        let _ = self.instance_log_sender.send(InstanceLogEntry {
            instance_id: key.instance(),
            entry: entry.clone(),
        });
        let _ = self.log_sender.send(entry.clone());
    }

    fn forward_boot_logs_for_instance(
        &self,
        instance_id: ProjectInstanceId,
        tx: tokio::sync::mpsc::Sender<BootEvent>,
    ) -> TaskGuard {
        let mut rx = self.instance_log_sender.subscribe();
        TaskGuard(tokio::spawn(async move {
            while let Ok(entry) = rx.recv().await {
                if entry.instance_id != instance_id {
                    continue;
                }
                let entry = entry.entry;
                let _ = tx
                    .send(BootEvent::Log {
                        id: entry.service,
                        line: entry.message,
                        stream: entry.stream,
                    })
                    .await;
            }
        }))
    }

    #[must_use]
    pub fn get_recent_logs(&self) -> Vec<LogEntry> {
        self.get_recent_logs_for_instance(None)
    }

    /// Atomically subscribe to daemon events and capture the recent-log
    /// snapshot that precedes them.
    pub(crate) fn subscribe_events_with_log_snapshot(
        &self,
    ) -> (broadcast::Receiver<Event>, Vec<LogEntry>) {
        #[allow(clippy::expect_used)]
        let buffers = self.log_buffers.lock().expect("log buffer mutex poisoned");
        let receiver = self.event_sender.subscribe();
        let recent_logs = Self::collect_recent_logs(&buffers, None);
        (receiver, recent_logs)
    }

    #[must_use]
    pub fn get_recent_logs_for_instance(
        &self,
        instance_id: Option<ProjectInstanceId>,
    ) -> Vec<LogEntry> {
        #[allow(clippy::expect_used)]
        let buffers = self.log_buffers.lock().expect("log buffer mutex poisoned");
        Self::collect_recent_logs(&buffers, instance_id)
    }

    fn collect_recent_logs(
        buffers: &HashMap<ServiceKey, InstanceLogBuffer>,
        instance_id: Option<ProjectInstanceId>,
    ) -> Vec<LogEntry> {
        let mut all_logs = Vec::new();
        for buffer in buffers.values() {
            if instance_id.is_some_and(|instance_id| buffer.instance_id != instance_id) {
                continue;
            }
            all_logs.extend(buffer.logs.get_all());
        }
        all_logs.sort_by_key(|e| e.timestamp);
        all_logs
    }

    #[cfg(test)]
    pub(crate) fn record_log_for_sse_test(&self, key: ServiceKey, entry: LogEntry) {
        #[allow(clippy::expect_used)]
        let mut buffers = self.log_buffers.lock().expect("log buffer mutex poisoned");
        let buffer = buffers
            .entry(key.clone())
            .or_insert_with(|| InstanceLogBuffer {
                instance_id: key.instance(),
                logs: LogBuffer::new(LOG_BUFFER_SIZE),
            });
        buffer.logs.push(entry.clone());
        let _ = self.event_sender.send(Event::Log(entry));
    }

    pub async fn project_instance_for_logs(
        &self,
        project_path: &Path,
    ) -> Result<ProjectInstanceId> {
        self.required_availability_instance_for_path(project_path)
            .await
            .map(|(instance_id, _)| instance_id)
    }

    /// Resolve the stable project-instance identity fenced into publisher
    /// acquisition requests without registering, starting, or attaching to
    /// the project.
    pub(crate) async fn resolve_published_endpoint_project_instance(
        &self,
        project_locator: &Path,
    ) -> Result<ProjectInstanceId> {
        anyhow::ensure!(
            project_locator.is_absolute(),
            "published endpoint project locator must be an absolute path"
        );
        anyhow::ensure!(
            project_locator.to_str().is_some(),
            "published endpoint project locator must be valid UTF-8"
        );
        if self
            .pending_catalog_projection_for_path(project_locator)
            .await
            .is_some()
        {
            anyhow::bail!(
                "locald is still checking the catalogued project at {}; retry publisher resolution after its startup checks finish",
                project_locator.display()
            );
        }

        match self.resolve_lifecycle_target(project_locator).await? {
            LifecycleTargetResolution::Catalogued(target) => Ok(target.instance_id),
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => Ok(instance_id),
            LifecycleTargetResolution::UnresolvedLegacy => anyhow::bail!(
                "published endpoint project identity is not stable yet; run `locald up` once from this non-Git project before publishing it"
            ),
            LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                "published endpoint project locator matches multiple catalogued project instances"
            ),
        }
    }

    /// Return the daemon-lifetime authority used by the dedicated publisher
    /// transport after a request has crossed the manager's preparation gate.
    #[must_use]
    pub(crate) fn publisher_authority(&self) -> PublisherAuthority {
        self.publisher_authority.clone()
    }

    /// Reconcile durable catalog identity and availability pause policy into
    /// the daemon-lifetime publisher authority before transport discovery is
    /// advertised.
    pub(crate) async fn hydrate_publisher_availability_state(&self) -> Result<()> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        let _publisher_transition = self.publisher_transition_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let catalog = self.registry.lock().await.clone();
        for instance_id in catalog.instances.keys().copied() {
            if self.project_verification_pending(instance_id) {
                self.publisher_authority
                    .set_project_verification_pending(instance_id)
                    .await
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            }
        }
        self.publisher_authority
            .reconcile_catalog(&catalog)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
            .context("failed to reconcile publisher declarations during startup")?;

        Ok(())
    }

    /// Publish only this project's verified policy. Reading its durable record
    /// must not hold either global publication lock. A concurrent policy change
    /// wins over the snapshot read here.
    pub(crate) async fn hydrate_project_publisher_availability_state(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let revision = self
            .publisher_authority
            .project_policy_revision(instance_id)
            .await;
        let paused = self
            .load_availability(instance_id)
            .await?
            .snapshot()
            .await?
            .is_paused();
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        let _publisher_transition = self.publisher_transition_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        self.publisher_authority
            .hydrate_project_policy(instance_id, revision, paused)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Resolve and prepare one declared published service under the same
    /// lifecycle/domain/hosts serialization boundary as configuration
    /// publication.
    pub(crate) async fn begin_published_endpoint_acquisition(
        &self,
        arguments: publisher_protocol::BeginAcquisitionArguments,
        principal: PublisherPrincipal,
    ) -> Result<publisher_protocol::BeginAcquisitionResult, publisher_protocol::ProtocolError> {
        self.ensure_accepting_new_lifecycle_request()
            .map_err(|error| {
                publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::Internal,
                    error.to_string(),
                    Some("restart locald so lifecycle recovery can finish".to_owned()),
                )
            })?;
        let project_locator = arguments.project_locator.as_path().to_path_buf();

        // The expected stable identity is supplied by the caller. Reject its
        // pending startup gate before touching the checkout or admitting work.
        let expected_is_pending = self.registry.lock().await.instances.keys().any(|instance| {
            instance.as_uuid() == arguments.expected_project_instance_id.as_uuid()
                && self.project_verification_pending(*instance)
        });
        if expected_is_pending {
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::Internal,
                "locald is still checking this project's checkout, availability setting, and previous processes",
                Some("retry after this project's startup checks finish".to_owned()),
            ));
        }

        let resolved = self
            .resolve_published_endpoint_project_instance(&project_locator)
            .await
            .map_err(|error| {
                publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::ProjectNotFound,
                    error.to_string(),
                    Some("run `locald up` once from this project, then retry".to_owned()),
                )
            })?;
        if resolved.as_uuid() != arguments.expected_project_instance_id.as_uuid() {
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::ProjectInstanceMismatch,
                "the project locator no longer resolves to the expected physical worktree",
                Some("resolve the project through locald again before retrying".to_owned()),
            ));
        }
        let key = ServiceKey::new(resolved, ServiceName::new(arguments.service_name.as_str()));
        let lifecycle_availability = self
            .ensure_publisher_lifecycle_available()
            .map_err(|error| {
                publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::Internal,
                    error.to_string(),
                    Some("restart locald so lifecycle recovery can finish".to_owned()),
                )
            });
        let request = PublisherBeginRequest {
            principal: principal.clone(),
            replacement: arguments.replace_terminal_attempt_handle.clone(),
        };
        let admission = self.publisher_begin_operations.admit(&key, request)?;
        let receiver = match admission {
            PublisherBeginAdmission::Joined(receiver) => receiver,
            PublisherBeginAdmission::Owner { id, receiver } => {
                if let Err(error) = lifecycle_availability {
                    self.publisher_begin_operations.finish(&key, id, Err(error));
                    return Self::wait_for_publisher_begin(receiver).await;
                }
                let admission_guard = PublisherBeginOwnerAdmissionGuard::new(
                    self.publisher_begin_operations.clone(),
                    key.clone(),
                    id,
                );
                let deadline = match self
                    .publisher_authority
                    .begin_candidate_preparation_deadline()
                    .await
                {
                    Ok(deadline) => deadline,
                    Err(error) => {
                        self.publisher_begin_operations.finish(&key, id, Err(error));
                        admission_guard.disarm();
                        return Self::wait_for_publisher_begin(receiver).await;
                    }
                };
                if !self
                    .publisher_begin_operations
                    .set_deadline(&key, id, deadline.clone())
                {
                    admission_guard.disarm();
                    return Self::wait_for_publisher_begin(receiver).await;
                }
                self.monitor_publisher_admission_deadline(
                    key.clone(),
                    id,
                    deadline.clone(),
                    receiver.clone(),
                );
                let worker_manager = self.clone();
                let completion_manager = self.clone();
                let worker_key = key.clone();
                let completion_key = key.clone();
                let worker = tokio::spawn(async move {
                    worker_manager
                        .execute_published_endpoint_acquisition(PublisherAcquisitionOperation {
                            arguments,
                            principal,
                            project_locator,
                            resolved,
                            key: worker_key,
                            operation_id: id,
                            deadline,
                        })
                        .await
                });
                tokio::spawn(async move {
                    let completion = match worker.await {
                        Ok(completion) => completion,
                        Err(error) => Err(publisher_protocol::ProtocolError::new(
                            publisher_protocol::StableErrorCode::Internal,
                            format!("publisher preparation worker failed: {error}"),
                            Some("retry publication after locald recovers".to_owned()),
                        )),
                    };
                    completion_manager.publisher_begin_operations.finish(
                        &completion_key,
                        id,
                        completion,
                    );
                });
                admission_guard.disarm();
                receiver
            }
        };
        Self::wait_for_publisher_begin(receiver).await
    }

    async fn execute_published_endpoint_acquisition(
        &self,
        operation: PublisherAcquisitionOperation,
    ) -> PublisherBeginCompletion {
        let PublisherAcquisitionOperation {
            arguments,
            principal,
            project_locator,
            resolved,
            key,
            operation_id,
            deadline,
        } = operation;
        // The manager operation is already visible to same-request joiners and
        // competing principals before any cold config or hosts work begins.
        let publisher_cold_admission = PublisherColdAdmission {
            operation_id,
            key: &key,
            deadline: &deadline,
            principal: &principal,
            replacement: arguments.replace_terminal_attempt_handle.as_ref(),
        };
        let mut preparation = Some(
            self.admit_published_endpoint_config_if_needed(
                &project_locator,
                resolved,
                publisher_cold_admission,
            )
            .await
            .map_err(|error| Self::publisher_config_admission_error(&error))?,
        );

        // An exact authority join observes the owner's already-running
        // convergence. It must not repeat post-admission Git discovery or wait
        // behind manager locks after that owner has completed or been fenced.
        if matches!(
            preparation.as_ref(),
            Some(PublisherCandidateAcquisitionPreparation::Joined(_))
        ) {
            let Some(PublisherCandidateAcquisitionPreparation::Joined(waiter)) = preparation.take()
            else {
                unreachable!("joined preparation was just matched");
            };
            return self
                .publisher_authority
                .wait_for_candidate_preparation(waiter)
                .await;
        }

        let revalidated = match self
            .await_publisher_candidate_convergence(
                Some(publisher_cold_admission),
                &mut preparation,
                async {
                    #[cfg(test)]
                    {
                        self.wait_at_hook(HookPoint::PublisherPostAdmissionRevalidation)
                            .await;
                        self.test_hooks
                            .inc(TestCounter::PublisherPostAdmissionRevalidation);
                    }
                    self.resolve_published_endpoint_project_instance(&project_locator)
                        .await
                },
            )
            .await
        {
            Ok(Ok(revalidated)) => revalidated,
            Ok(Err(error)) => {
                let protocol_error = publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::ProjectNotFound,
                    error.to_string(),
                    Some("resolve the project through locald again before retrying".to_owned()),
                );
                self.fail_publisher_candidate_with_protocol_error(
                    &mut preparation,
                    protocol_error.clone(),
                )
                .await;
                return Err(protocol_error);
            }
            Err(error) => {
                let protocol_error = Self::publisher_config_admission_error(&error);
                self.fail_publisher_candidate_with_protocol_error(
                    &mut preparation,
                    protocol_error.clone(),
                )
                .await;
                return Err(protocol_error);
            }
        };
        if revalidated != resolved {
            let error = publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::ProjectInstanceMismatch,
                "the project identity changed while its published declaration was being admitted",
                Some("resolve the project through locald again before retrying".to_owned()),
            );
            self.fail_publisher_candidate_with_protocol_error(&mut preparation, error.clone())
                .await;
            return Err(error);
        }

        let _transition = match self
            .await_publisher_candidate_convergence(
                Some(publisher_cold_admission),
                &mut preparation,
                async {
                    #[cfg(test)]
                    {
                        self.wait_at_hook(HookPoint::PublisherFinalTransition).await;
                        self.test_hooks
                            .inc(TestCounter::PublisherFinalTransitionWait);
                    }
                    self.publisher_transition_lock.lock().await
                },
            )
            .await
        {
            Ok(transition) => transition,
            Err(error) => {
                let protocol_error = Self::publisher_config_admission_error(&error);
                self.fail_publisher_candidate_with_protocol_error(
                    &mut preparation,
                    protocol_error.clone(),
                )
                .await;
                return Err(protocol_error);
            }
        };
        let Some(PublisherCandidateAcquisitionPreparation::Required(permit)) = preparation.take()
        else {
            unreachable!("joined preparation returned before post-admission convergence");
        };
        self.publisher_authority
            .complete_candidate_acquisition_preparation(*permit)
            .await
    }

    async fn wait_for_publisher_begin(
        mut receiver: watch::Receiver<Option<PublisherBeginCompletion>>,
    ) -> PublisherBeginCompletion {
        loop {
            let completion = receiver.borrow().clone();
            if let Some(completion) = completion {
                return completion;
            }
            if receiver.changed().await.is_err() {
                return Err(publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::OperationCanceled,
                    "publisher preparation coordination ended before completion",
                    None,
                ));
            }
        }
    }

    fn monitor_publisher_candidate_preparation(
        &self,
        key: ServiceKey,
        operation_id: u64,
        waiter: PublisherPreparationWaiter,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            let completion = manager
                .publisher_authority
                .wait_for_candidate_preparation(waiter)
                .await;
            manager
                .publisher_begin_operations
                .finish(&key, operation_id, completion);
        });
    }

    fn monitor_publisher_admission_deadline(
        &self,
        key: ServiceKey,
        operation_id: u64,
        deadline: PublisherPreparationDeadline,
        completion: watch::Receiver<Option<PublisherBeginCompletion>>,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                error = manager
                    .publisher_authority
                    .wait_for_candidate_preparation_deadline(deadline) => {
                    manager.publisher_begin_operations.finish(
                        &key,
                        operation_id,
                        Err(error),
                    );
                }
                _ = Self::wait_for_publisher_begin(completion) => {}
            }
        });
    }

    fn publisher_candidate_canceled_protocol_error() -> publisher_protocol::ProtocolError {
        publisher_protocol::ProtocolError::new(
            publisher_protocol::StableErrorCode::OperationCanceled,
            "publisher candidate convergence is no longer current",
            None,
        )
    }

    fn publisher_candidate_canceled_error() -> anyhow::Error {
        anyhow::Error::new(Self::publisher_candidate_canceled_protocol_error())
    }

    fn ensure_publisher_cold_admission_current(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
    ) -> Result<()> {
        if let Some(admission) = admission {
            if !self
                .publisher_begin_operations
                .is_current(admission.key, admission.operation_id)
            {
                return Err(Self::publisher_candidate_canceled_error());
            }
        }
        Ok(())
    }

    async fn await_publisher_cold_admission<T, F>(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = T>,
    {
        self.ensure_publisher_cold_admission_current(admission)?;
        let output = if let Some(admission) = admission {
            tokio::select! {
                biased;
                error = self.publisher_authority.wait_for_candidate_preparation_deadline(
                    admission.deadline.clone(),
                ) => {
                    return Err(anyhow::Error::new(error));
                }
                output = future => output,
            }
        } else {
            future.await
        };
        self.ensure_publisher_cold_admission_current(admission)?;
        Ok(output)
    }

    fn ensure_publisher_candidate_convergence_current(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        preparation: Option<&PublisherCandidateAcquisitionPreparation>,
    ) -> Result<()> {
        let Some(admission) = admission else {
            return Ok(());
        };
        if !self
            .publisher_begin_operations
            .is_current(admission.key, admission.operation_id)
        {
            return Err(Self::publisher_candidate_canceled_error());
        }
        if preparation.is_some_and(|preparation| {
            matches!(
                preparation,
                PublisherCandidateAcquisitionPreparation::Required(permit)
                    if permit.is_cancelled()
            )
        }) {
            return Err(Self::publisher_candidate_canceled_error());
        }
        Ok(())
    }

    async fn await_publisher_candidate_convergence<T, F>(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = T>,
    {
        self.ensure_publisher_candidate_convergence_current(admission, preparation.as_ref())?;
        let output = match (admission, preparation.as_mut()) {
            (Some(admission), Some(PublisherCandidateAcquisitionPreparation::Required(permit))) => {
                tokio::select! {
                    biased;
                    () = permit.cancelled() => {
                        return Err(Self::publisher_candidate_canceled_error());
                    }
                    error = self.publisher_authority.wait_for_candidate_preparation_deadline(
                        admission.deadline.clone(),
                    ) => {
                        return Err(anyhow::Error::new(error));
                    }
                    output = future => output,
                }
            }
            (Some(admission), _) => {
                tokio::select! {
                    biased;
                    error = self.publisher_authority.wait_for_candidate_preparation_deadline(
                        admission.deadline.clone(),
                    ) => {
                        return Err(anyhow::Error::new(error));
                    }
                    output = future => output,
                }
            }
            (None, Some(PublisherCandidateAcquisitionPreparation::Required(permit))) => {
                tokio::select! {
                    biased;
                    () = permit.cancelled() => {
                        return Err(Self::publisher_candidate_canceled_error());
                    }
                    output = future => output,
                }
            }
            (None, _) => future.await,
        };
        self.ensure_publisher_candidate_convergence_current(admission, preparation.as_ref())?;
        Ok(output)
    }

    async fn fail_publisher_candidate_after_config_error(
        &self,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        error: &anyhow::Error,
    ) {
        self.fail_publisher_candidate_with_protocol_error(
            preparation,
            Self::publisher_config_admission_error(error),
        )
        .await;
    }

    async fn fail_publisher_candidate_with_protocol_error(
        &self,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        protocol_error: publisher_protocol::ProtocolError,
    ) {
        let Some(PublisherCandidateAcquisitionPreparation::Required(permit)) = preparation.take()
        else {
            return;
        };
        let _ = self
            .publisher_authority
            .fail_candidate_acquisition_preparation(*permit, protocol_error)
            .await;
    }

    fn publisher_config_admission_error(
        error: &anyhow::Error,
    ) -> publisher_protocol::ProtocolError {
        if let Some(protocol_error) = error.downcast_ref::<publisher_protocol::ProtocolError>() {
            return protocol_error.clone();
        }
        if error.downcast_ref::<CompleteHostSetSyncFailure>().is_some() {
            return publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::HostsSyncFailed,
                format!("could not synchronize the complete locald hosts set: {error}"),
                Some(
                    "repair `sudo locald admin setup` and hosts synchronization, then retry"
                        .to_owned(),
                ),
            );
        }
        if let Some(domain_error) = error
            .downcast_ref::<DomainError>()
            .filter(|domain_error| Self::is_cross_instance_domain_conflict(domain_error))
        {
            return publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::DomainConflict,
                domain_error.to_string(),
                Some(
                    "choose a domain not claimed by another project instance, then retry"
                        .to_owned(),
                ),
            );
        }
        publisher_protocol::ProtocolError::new(
            publisher_protocol::StableErrorCode::Internal,
            format!("locald could not finish publisher declaration admission: {error}"),
            Some(
                "retry after locald state changes; restart locald if the error persists".to_owned(),
            ),
        )
    }

    fn is_cross_instance_domain_conflict(error: &DomainError) -> bool {
        let DomainError::Conflict {
            existing,
            requested,
            ..
        } = error
        else {
            return false;
        };
        let DomainTarget::Service {
            project_instance_id: existing_instance,
            ..
        } = existing.as_ref()
        else {
            return false;
        };
        let DomainTarget::Service {
            project_instance_id: requested_instance,
            ..
        } = requested.as_ref()
        else {
            return false;
        };
        existing_instance != requested_instance
    }

    pub(crate) async fn acquire_published_endpoint(
        &self,
        handle: &publisher_protocol::AcquisitionAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &publisher_protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> Result<publisher_protocol::AcquireResult, publisher_protocol::ProtocolError> {
        let _publication_guard = self.publisher_transition_lock.lock().await;
        self.ensure_publisher_mutation_available()?;
        self.publisher_authority
            .acquire(handle, principal, acknowledged_origin, capability)
            .await
    }

    pub(crate) async fn renew_published_endpoint(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> Result<publisher_protocol::RenewResult, publisher_protocol::ProtocolError> {
        let _publication_guard = self.publisher_transition_lock.lock().await;
        self.ensure_publisher_mutation_available()?;
        self.publisher_authority.renew(handle, principal).await
    }

    pub(crate) async fn begin_published_endpoint_rebind(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: publisher_protocol::BindingRevision,
        replacement: Option<&publisher_protocol::RebindAttemptHandle>,
    ) -> Result<publisher_protocol::BeginRebindResult, publisher_protocol::ProtocolError> {
        let _publication_guard = self.publisher_transition_lock.lock().await;
        self.ensure_publisher_mutation_available()?;
        self.publisher_authority
            .begin_rebind(handle, principal, expected_binding_revision, replacement)
            .await
    }

    pub(crate) async fn rebind_published_endpoint(
        &self,
        handle: &publisher_protocol::RebindAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &publisher_protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> Result<publisher_protocol::RebindResult, publisher_protocol::ProtocolError> {
        self.ensure_publisher_mutation_available()?;
        self.publisher_authority
            .rebind(handle, principal, acknowledged_origin, capability)
            .await
    }

    pub(crate) async fn release_published_endpoint(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> Result<publisher_protocol::ReleaseResult, publisher_protocol::ProtocolError> {
        let _publication_guard = self.publisher_transition_lock.lock().await;
        self.ensure_publisher_mutation_available()?;
        self.publisher_authority.release(handle, principal).await
    }

    fn ensure_publisher_mutation_available(&self) -> Result<(), publisher_protocol::ProtocolError> {
        self.ensure_accepting_new_lifecycle_request()
            .and_then(|()| self.ensure_publisher_lifecycle_available())
            .map_err(|error| {
                publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::Internal,
                    error.to_string(),
                    Some("restart locald so lifecycle recovery can finish".to_owned()),
                )
            })
    }

    fn ensure_publisher_lifecycle_available(&self) -> Result<()> {
        let healthy_publication_in_flight = self
            .catalog_publication_in_flight
            .load(AtomicOrdering::Acquire);
        let lifecycle_recovery_required = self
            .lifecycle_recovery_required
            .load(AtomicOrdering::Acquire);
        anyhow::ensure!(
            !lifecycle_recovery_required || healthy_publication_in_flight,
            "lifecycle state requires daemon restart before publisher operations"
        );
        let catalog_recovery_required = self
            .catalog_publication_recovery_required
            .load(AtomicOrdering::Acquire);
        anyhow::ensure!(
            !catalog_recovery_required || healthy_publication_in_flight,
            "catalog publication requires daemon restart before publisher operations"
        );
        Ok(())
    }

    async fn admit_published_endpoint_config_if_needed(
        &self,
        project_locator: &Path,
        expected_instance: ProjectInstanceId,
        publisher_admission: PublisherColdAdmission<'_>,
    ) -> Result<PublisherCandidateAcquisitionPreparation> {
        let (project_path, transition_lock) = self
            .await_publisher_cold_admission(
                Some(publisher_admission),
                self.transition_lock_for_path(project_locator),
            )
            .await?;
        let _transition_guard = self
            .await_publisher_cold_admission(Some(publisher_admission), transition_lock.lock())
            .await?;
        let _runtime_projection_guard = self
            .await_publisher_cold_admission(
                Some(publisher_admission),
                self.runtime_projection_lock.read(),
            )
            .await?;

        let resolution = self
            .await_publisher_cold_admission(
                Some(publisher_admission),
                self.resolve_lifecycle_target(&project_path),
            )
            .await??;
        let expectation = match resolution {
            LifecycleTargetResolution::Catalogued(target) => {
                anyhow::ensure!(
                    target.instance_id == expected_instance,
                    "project identity changed before published declaration admission"
                );
                ConfigIdentityExpectation::Existing(expected_instance)
            }
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => {
                anyhow::ensure!(
                    instance_id == expected_instance,
                    "project identity changed before published declaration admission"
                );
                ConfigIdentityExpectation::Initial(ConfigPhysicalIdentity::Git(expected_instance))
            }
            LifecycleTargetResolution::UnresolvedLegacy => anyhow::bail!(
                "non-Git projects require one ordinary locald registration before publication"
            ),
            LifecycleTargetResolution::Ambiguous => {
                anyhow::bail!("project locator matches multiple catalogued project instances")
            }
        };

        let outcome = self
            .apply_config_locked(
                project_path,
                None,
                false,
                Some(expectation),
                ConfigApplyOptions::foreground(false, None)
                    .with_publisher_cold_admission(publisher_admission),
            )
            .await?;
        anyhow::ensure!(
            outcome.instance_id == expected_instance,
            "project identity changed while admitting published configuration"
        );
        drop(outcome.pending_initial);
        outcome
            .publisher_preparation
            .context("published config admission completed without candidate preparation authority")
    }

    async fn persist_state_checked(&self) -> Result<()> {
        self.persist_state_for_instance_checked(None).await
    }

    async fn persist_state_for_instance_checked(
        &self,
        required_instance: Option<ProjectInstanceId>,
    ) -> Result<()> {
        // A project's fresh ownership read may wait for its controller. Do
        // that before taking the shared persistence boundary so another app
        // can still publish its own recovery evidence in the meantime.
        let required_controllers = {
            let services = self.services.lock().await;
            services
                .iter()
                .filter_map(|(key, service)| {
                    if required_instance != Some(service.instance_id) {
                        return None;
                    }
                    match &service.runtime_state {
                        ServiceRuntime::Controller(controller) => Some((
                            key.clone(),
                            service.controller_generation,
                            controller.clone(),
                        )),
                        ServiceRuntime::None => None,
                    }
                })
                .collect::<Vec<_>>()
        };
        let mut required_observations = HashMap::new();
        for (key, generation, controller) in required_controllers {
            let guard = controller.clone().lock_owned().await;
            let state = guard.read_state().await;
            required_observations.insert(key, (generation, controller, guard, state));
        }
        let _persistence_guard = self.state_persistence_lock.lock().await;
        let mut services_data = Vec::new();
        {
            let services = self.services.lock().await;
            for (key, service) in services.iter() {
                services_data.push((
                    key.clone(),
                    Self::service_display_name(key, service),
                    service.instance_id,
                    service.config.clone(),
                    service.path.clone(),
                    service.health_status,
                    service.health_source,
                    service.runtime_state.clone(),
                    service.controller_generation,
                ));
            }
        }

        let mut service_states = Vec::new();
        // Retain required controller ownership through the durable save. The
        // fresh observation cannot be replaced by a later start/stop while it
        // waits behind a different project's disk publication.
        let mut required_guards = Vec::new();
        for (
            service_key,
            name,
            instance_id,
            config,
            path,
            health_status,
            health_source,
            runtime,
            generation,
        ) in services_data
        {
            let (pid, process_identity, port, status, container_id) = match runtime {
                ServiceRuntime::Controller(c) => {
                    let required = required_instance == Some(instance_id);
                    let (guard, observation) = if required {
                        let (observed_generation, observed_controller, guard, state) =
                            required_observations
                                .remove(&service_key)
                                .with_context(|| {
                                    format!("service `{name}` changed while collecting ownership")
                                })?;
                        anyhow::ensure!(
                            observed_generation == generation
                                && Arc::ptr_eq(&observed_controller, &c),
                            "service `{name}` changed controller while collecting ownership"
                        );
                        (Some(guard), Some(state))
                    } else {
                        let guard = c.clone().try_lock_owned().ok();
                        let observation = guard
                            .as_ref()
                            .and_then(|guard| guard.read_state().now_or_never());
                        (guard, observation)
                    };
                    let Some(state) = observation else {
                        let cached = self.runtime_recovery_snapshots
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get(&service_key)
                            .filter(|(cached_generation, _)| *cached_generation == generation)
                            .map(|(_, state)| state.clone())
                            .with_context(|| format!(
                                "service `{name}` has no ownership snapshot for its busy controller generation"
                            ))?;
                        service_states.push((instance_id, cached));
                        continue;
                    };
                    let guard = guard.expect("runtime observation requires controller ownership");
                    let container_id = guard.get_metadata("container_id");
                    let pid = guard.owned_process_id().or_else(|| {
                        (state.status == ServiceState::Running)
                            .then_some(state.pid)
                            .flatten()
                    });
                    let process_identity = pid.and_then(|_| guard.process_identity());
                    let ownership = (
                        pid,
                        process_identity,
                        state.port,
                        state.status,
                        container_id,
                    );
                    if required {
                        required_guards.push(guard);
                    }
                    ownership
                }
                ServiceRuntime::None => (
                    None,
                    None,
                    None,
                    locald_core::state::ServiceState::Stopped,
                    None,
                ),
            };

            let snapshot = PersistedServiceState {
                service_key: Some(service_key.clone()),
                name,
                config,
                path,
                pid,
                process_identity,
                container_id,
                port,
                status,
                health_status,
                health_source,
            };
            self.runtime_recovery_snapshots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(service_key, (generation, snapshot.clone()));
            service_states.push((instance_id, snapshot));
        }
        anyhow::ensure!(
            required_observations.is_empty(),
            "a required controller was removed while collecting ownership"
        );

        let mut state = ServerState {
            services: service_states
                .into_iter()
                .map(|(_, service)| service)
                .collect(),
        };

        // A different project becoming healthy must not erase ownership
        // evidence that this daemon has not yet confirmed safe to release.
        state
            .services
            .extend(self.retained_previous_runtime_records());

        let result = self.state_manager.save(&state).await;
        drop(required_guards);
        result
    }

    async fn persist_state(&self) {
        if let Err(error) = self.persist_state_checked().await {
            error!("Failed to persist state: {error}");
        }
    }

    /// Prioritize active catalog entries before already-missing entries so
    /// FIFO slot queuing checks working checkouts ahead of historical missing ones.
    async fn ordered_catalog_instance_ids(&self) -> Vec<ProjectInstanceId> {
        let registry = self.registry.lock().await;
        let mut active = Vec::new();
        let mut missing = Vec::new();
        for (&instance_id, record) in &registry.instances {
            if record.presence == CatalogPresence::Missing && record.current_path.is_none() {
                missing.push(instance_id);
            } else {
                active.push(instance_id);
            }
        }
        active.extend(missing);
        active
    }

    async fn acquire_config_discovery_slot(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
        project_verification::acquire_slot(
            &self.config_discovery_slots,
            project_verification::SlotPolicy::Wait(project_verification::INSPECTION_WAIT_TIMEOUT),
            &self.checkout_inspection_stop,
            &self.shutting_down,
            project_verification::CONFIG_DISCOVERY_BUSY_MESSAGE,
        )
        .await
    }

    /// Restore only daemon-owned availability policy.
    pub(crate) async fn restore_policy_owned_projects(&self, _plan: RuntimeRestorePlan) {
        if self.is_shutting_down() {
            return;
        }
        let instance_ids = self.ordered_catalog_instance_ids().await;
        // Each project owns its verification, retry history and convergence.
        // Awaiting the group does not serialize preparation or readiness.
        futures_util::future::join_all(instance_ids.into_iter().map(|instance_id| async move {
            if let Err(error) = self.ensure_project_verified(instance_id).await {
                warn!("Project {instance_id} remains unverified: {error:#}");
                return;
            }
            self.hydrate_availability_retries(&[instance_id]).await;
            self.converge_background_availability_instance(instance_id)
                .await;
        }))
        .await;

        let _runtime_projection_guard = self.runtime_projection_lock.read().await;
        if !self.is_shutting_down() {
            self.persist_state().await;
        }
    }

    pub async fn handle_notify(&self, pid: u32) {
        let candidates = {
            let services = self.services.lock().await;
            services
                .iter()
                .filter_map(|(name, service)| match &service.runtime_state {
                    ServiceRuntime::Controller(controller) => Some((
                        name.clone(),
                        service.instance_id,
                        service.controller_generation,
                        controller.clone(),
                    )),
                    ServiceRuntime::None => None,
                })
                .collect::<Vec<_>>()
        };

        for (key, instance_id, controller_generation, controller) in candidates {
            let state = controller.lock().await.read_state().await;
            if state.pid != Some(pid) {
                continue;
            }

            {
                let services = self.services.lock().await;
                let Some(service) = services.get(&key).filter(|service| {
                    service.instance_id == instance_id
                        && service.controller_generation == controller_generation
                        && matches!(
                            &service.runtime_state,
                            ServiceRuntime::Controller(current) if Arc::ptr_eq(current, &controller)
                        )
                }) else {
                    continue;
                };
                let Ok(requirement) =
                    ReadinessRequirement::for_service(&service.service_config, service.sticky_port)
                else {
                    let name = Self::service_display_name(&key, service);
                    warn!(
                        "Ignoring readiness notification for service {name} with an invalid readiness contract"
                    );
                    return;
                };
                // READY=1 remains observable compatibility input, but it
                // cannot replace the service's authoritative readiness
                // contract. Endpoint services prove their assigned endpoint;
                // portless workers prove owned-process liveness.
                let name = Self::service_display_name(&key, service);
                info!(
                    "Ignoring readiness notification for service {name}; its {} remains authoritative",
                    requirement.description()
                );
            }
            return;
        }
    }

    fn readiness_is_satisfied(
        requirement: &ReadinessRequirement,
        projected_health: HealthStatus,
        runtime_status: ServiceState,
        controller_health: HealthStatus,
        owned_process_id: Option<u32>,
    ) -> bool {
        match requirement {
            ReadinessRequirement::ProcessRunning => {
                runtime_status == ServiceState::Running && owned_process_id.is_some()
            }
            ReadinessRequirement::ControllerAndAssignedPortTcp { .. } => {
                projected_health == HealthStatus::Healthy
                    && controller_health == HealthStatus::Healthy
            }
            ReadinessRequirement::ExplicitHttp { .. }
            | ReadinessRequirement::ExplicitTcp { .. }
            | ReadinessRequirement::ExplicitCommand { .. }
            | ReadinessRequirement::AssignedPortTcp { .. } => {
                projected_health == HealthStatus::Healthy
            }
        }
    }

    fn take_reserved_port_guard(
        guards: &mut Vec<crate::port_allocator::PortGuard>,
        port: u16,
    ) -> Option<crate::port_allocator::PortGuard> {
        guards
            .iter()
            .position(|guard| guard.port() == port)
            .map(|index| guards.swap_remove(index))
    }

    async fn publish_successful_readiness_probe(
        &self,
        name: &str,
        instance_id: ProjectInstanceId,
        controller: &Arc<tokio::sync::Mutex<dyn ServiceController>>,
        requirement: &ReadinessRequirement,
    ) -> bool {
        let key = {
            let services = self.services.lock().await;
            Self::service_key_for_instance(&services, instance_id, name)
        };
        let Some(key) = key else {
            return false;
        };
        let (runtime_state, owned_process_id) = {
            let controller = controller.lock().await;
            (controller.read_state().await, controller.owned_process_id())
        };
        if !Self::readiness_is_satisfied(
            requirement,
            HealthStatus::Healthy,
            runtime_state.status,
            runtime_state.health_status,
            owned_process_id,
        ) {
            return false;
        }

        let (accepted, changed) = {
            let mut services = self.services.lock().await;
            services
                .get_mut(&key)
                .filter(|service| {
                    service.instance_id == instance_id
                        && matches!(
                            &service.runtime_state,
                            ServiceRuntime::Controller(current)
                                if Arc::ptr_eq(current, controller)
                        )
                })
                .map_or((false, false), |service| {
                    let changed = service.health_status != HealthStatus::Healthy
                        || service.health_source != requirement.health_source()
                        || service.pending_port_guard.is_some();
                    service.health_status = HealthStatus::Healthy;
                    service.health_source = requirement.health_source();
                    service.pending_port_guard = None;
                    if changed {
                        Self::advance_service_projection(service);
                    }
                    (true, changed)
                })
        };
        if changed {
            self.broadcast_service_update(&key).await;
        }
        accepted
    }

    const fn readiness_requires_controller_health(requirement: &ReadinessRequirement) -> bool {
        matches!(
            requirement,
            ReadinessRequirement::ControllerAndAssignedPortTcp { .. }
        )
    }

    #[cfg(test)]
    async fn wait_for_health(&self, name: &str, instance_id: ProjectInstanceId) -> Result<()> {
        self.wait_for_health_with_timeout(name, instance_id, SERVICE_READINESS_TIMEOUT)
            .await
    }

    async fn wait_for_health_with_timeout(
        &self,
        name: &str,
        instance_id: ProjectInstanceId,
        readiness_timeout: std::time::Duration,
    ) -> Result<()> {
        let key = {
            let services = self.services.lock().await;
            Self::service_key_for_instance(&services, instance_id, name)
        }
        .with_context(|| format!("service `{name}` disappeared during readiness"))?;
        let deadline = tokio::time::Instant::now() + readiness_timeout;
        #[cfg(test)]
        self.test_hooks.notify_readiness_wait(readiness_timeout);

        loop {
            if self.is_shutting_down() {
                return Err(DaemonShuttingDown.into());
            }
            self.availability_allows_inflight_transition(instance_id)
                .await?;
            let (controller, controller_generation, requirement) = {
                let services = self.services.lock().await;
                let service = services
                    .get(&key)
                    .with_context(|| format!("service `{name}` disappeared during readiness"))?;
                anyhow::ensure!(
                    service.instance_id == instance_id,
                    "service `{name}` changed project instances during readiness"
                );
                let requirement =
                    ReadinessRequirement::for_service(&service.service_config, service.sticky_port)
                        .with_context(|| {
                            format!("service `{name}` has an invalid readiness contract")
                        })?;
                let controller = match &service.runtime_state {
                    ServiceRuntime::Controller(controller) => controller.clone(),
                    ServiceRuntime::None => {
                        anyhow::bail!("service `{name}` has no runtime during readiness")
                    }
                };
                (controller, service.controller_generation, requirement)
            };
            let (state, owned_process_id) = {
                let controller = controller.lock().await;
                (controller.read_state().await, controller.owned_process_id())
            };
            let observation = {
                let mut services = self.services.lock().await;
                let service = services
                    .get_mut(&key)
                    .with_context(|| format!("service `{name}` disappeared during readiness"))?;
                anyhow::ensure!(
                    service.instance_id == instance_id,
                    "service `{name}` changed project instances during readiness"
                );
                anyhow::ensure!(
                    service.controller_generation == controller_generation
                        && matches!(
                            &service.runtime_state,
                            ServiceRuntime::Controller(current) if Arc::ptr_eq(current, &controller)
                        ),
                    "service `{name}` changed controllers during readiness"
                );
                let current_requirement =
                    ReadinessRequirement::for_service(&service.service_config, service.sticky_port)
                        .with_context(|| {
                            format!("service `{name}` has an invalid readiness contract")
                        })?;
                anyhow::ensure!(
                    current_requirement == requirement,
                    "service `{name}` changed its readiness contract during readiness"
                );

                if state.status == ServiceState::Stopped {
                    Some(Err(format!(
                        "runtime stopped before satisfying {}; last readiness was {} ({})",
                        requirement.description(),
                        service.health_status,
                        service.health_source
                    )))
                } else if Self::readiness_requires_controller_health(&requirement)
                    && state.health_status == HealthStatus::Unhealthy
                {
                    Some(Err(format!(
                        "controller reported unhealthy before satisfying {}",
                        requirement.description()
                    )))
                } else {
                    let controller_ready = Self::readiness_is_satisfied(
                        &requirement,
                        service.health_status,
                        state.status,
                        state.health_status,
                        owned_process_id,
                    );
                    if controller_ready {
                        service.pending_port_guard = None;
                        if service.health_status != HealthStatus::Healthy {
                            service.health_status = HealthStatus::Healthy;
                            service.health_source = HealthSource::Explicit;
                            Self::advance_service_projection(service);
                        }
                        Some(Ok(()))
                    } else {
                        None
                    }
                }
            };

            match observation {
                Some(Ok(())) => {
                    self.broadcast_service_update(&key).await;
                    return Ok(());
                }
                Some(Err(reason)) => {
                    self.mark_readiness_failed(name, instance_id).await?;
                    anyhow::bail!("service `{name}` failed readiness: {reason}");
                }
                None => {}
            }

            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    let (controller, controller_generation, requirement) = {
                        let services = self.services.lock().await;
                        let service = services
                            .get(&key)
                            .with_context(|| format!("service `{name}` disappeared during readiness"))?;
                        anyhow::ensure!(
                            service.instance_id == instance_id,
                            "service `{name}` changed project instances during readiness"
                        );
                        let requirement = ReadinessRequirement::for_service(
                            &service.service_config,
                            service.sticky_port,
                        )
                        .with_context(|| format!("service `{name}` has an invalid readiness contract"))?;
                        let controller = match &service.runtime_state {
                            ServiceRuntime::Controller(controller) => controller.clone(),
                            ServiceRuntime::None => {
                                anyhow::bail!("service `{name}` has no runtime at its readiness deadline")
                            }
                        };
                        (controller, service.controller_generation, requirement)
                    };
                    let (state, owned_process_id, has_process_identity) = {
                        let controller = controller.lock().await;
                        (
                            controller.read_state().await,
                            controller.owned_process_id(),
                            controller.process_identity().is_some(),
                        )
                    };
                    let (
                        ready,
                        retryable_runtime,
                        last_status,
                        last_source,
                        readiness_changed,
                    ) = {
                        let mut services = self.services.lock().await;
                        let service = services
                            .get_mut(&key)
                            .with_context(|| format!("service `{name}` disappeared during readiness"))?;
                        anyhow::ensure!(
                            service.instance_id == instance_id,
                            "service `{name}` changed project instances during readiness"
                        );
                        anyhow::ensure!(
                            service.controller_generation == controller_generation
                                && matches!(
                                    &service.runtime_state,
                                    ServiceRuntime::Controller(current) if Arc::ptr_eq(current, &controller)
                                ),
                            "service `{name}` changed controllers during readiness"
                        );
                        let current_requirement = ReadinessRequirement::for_service(
                            &service.service_config,
                            service.sticky_port,
                        )
                        .with_context(|| format!("service `{name}` has an invalid readiness contract"))?;
                        anyhow::ensure!(
                            current_requirement == requirement,
                            "service `{name}` changed its readiness contract during readiness"
                        );
                        let has_durable_process_ownership =
                            !Self::requires_durable_process_ownership(&service.service_config)
                                || (owned_process_id.is_some() && has_process_identity);
                        let last_status = service.health_status;
                        let last_source = service.health_source;
                        let ready = state.status != ServiceState::Stopped
                            && Self::readiness_is_satisfied(
                            &requirement,
                            service.health_status,
                            state.status,
                            state.health_status,
                            owned_process_id,
                        );
                        let retryable_runtime = !ready
                            && state.status != ServiceState::Stopped
                            && (!Self::readiness_requires_controller_health(&requirement)
                                || state.health_status != HealthStatus::Unhealthy)
                            && has_durable_process_ownership;
                        if ready {
                            service.pending_port_guard = None;
                            if service.health_status != HealthStatus::Healthy {
                                service.health_status = HealthStatus::Healthy;
                                service.health_source = HealthSource::Explicit;
                                Self::advance_service_projection(service);
                            }
                        }
                        let readiness_changed = !ready
                            && !retryable_runtime
                            && (service.health_status != HealthStatus::Unhealthy
                                || service.health_source != requirement.health_source());
                        if readiness_changed {
                            service.health_status = HealthStatus::Unhealthy;
                            service.health_source = requirement.health_source();
                            Self::advance_service_projection(service);
                        }
                        (
                            ready,
                            retryable_runtime,
                            last_status,
                            last_source,
                            readiness_changed,
                        )
                    };
                    if ready {
                        self.broadcast_service_update(&key).await;
                        return Ok(());
                    }
                    let (runtime_status, controller_health) = (state.status, state.health_status);
                    self.persist_state_checked().await?;
                    if readiness_changed {
                        self.broadcast_service_update(&key).await;
                    }
                    anyhow::bail!(
                        "service `{name}` timed out after {}s waiting for {}; last runtime was {} with controller health {}, last readiness was {} ({}), and the owned runtime {}",
                        readiness_timeout.as_secs(),
                        requirement.description(),
                        runtime_status,
                        controller_health,
                        last_status,
                        last_source,
                        if retryable_runtime {
                            "remains in progress"
                        } else {
                            "requires replacement"
                        }
                    );
                }
                () = tokio::time::sleep(SERVICE_READINESS_POLL_INTERVAL) => {}
            }
        }
    }

    async fn mark_readiness_failed(
        &self,
        name: &str,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let key = {
            let services = self.services.lock().await;
            Self::service_key_for_instance(&services, instance_id, name)
        }
        .with_context(|| format!("service `{name}` disappeared during readiness failure"))?;
        let changed = {
            let mut services = self.services.lock().await;
            let service = services.get_mut(&key).with_context(|| {
                format!("service `{name}` disappeared during readiness failure")
            })?;
            anyhow::ensure!(
                service.instance_id == instance_id,
                "service `{name}` changed project instances during readiness failure"
            );
            let requirement =
                ReadinessRequirement::for_service(&service.service_config, service.sticky_port)
                    .with_context(|| {
                        format!("service `{name}` has an invalid readiness contract")
                    })?;
            let source = requirement.health_source();
            let changed =
                service.health_status != HealthStatus::Unhealthy || service.health_source != source;
            if changed {
                service.health_status = HealthStatus::Unhealthy;
                service.health_source = source;
                Self::advance_service_projection(service);
            }
            changed
        };
        self.persist_state_checked().await?;
        if changed {
            self.broadcast_service_update(&key).await;
        }
        Ok(())
    }

    #[allow(clippy::significant_drop_tightening)]
    async fn get_service_field(
        &self,
        name: &str,
        field: &str,
        expected_instance: ProjectInstanceId,
    ) -> Result<String> {
        self.get_service_field_from_domain_index(name, field, expected_instance, None)
            .await
    }

    async fn resolve_env_with_candidate_bindings(
        &self,
        env: &HashMap<String, String>,
        config: &LocaldConfig,
        expected_instance: ProjectInstanceId,
        candidate_service_name: &str,
        candidate_bindings: &ServiceRuntimeBindings,
        candidate_generated_files: Option<&GeneratedFileSet>,
    ) -> Result<HashMap<String, String>> {
        let manager = self.clone();
        let candidate_service_name = candidate_service_name.to_owned();
        let candidate_bindings = candidate_bindings.clone();
        let candidate_generated_files = candidate_generated_files.cloned();
        ConfigLoader::resolve_env(env, config, move |service_name, field| {
            let manager = manager.clone();
            let candidate_service_name = candidate_service_name.clone();
            let candidate_bindings = candidate_bindings.clone();
            let candidate_generated_files = candidate_generated_files.clone();
            async move {
                if service_name == candidate_service_name {
                    if field == "port" {
                        return candidate_bindings
                            .primary_port()
                            .map(|port| port.to_string())
                            .with_context(|| {
                                format!("service `{service_name}` has no primary port")
                            });
                    }
                    if let Some(listener_name) = ListenerName::from_port_field(&field) {
                        return candidate_bindings
                            .listener_port(listener_name)
                            .map(|port| port.to_string())
                            .with_context(|| {
                                format!(
                                    "service `{service_name}` has no listener `{listener_name}`"
                                )
                            });
                    }
                    if let Some(generated_name) =
                        crate::generated_files::generated_name_from_path_field(&field)
                    {
                        let path = candidate_generated_files
                            .as_ref()
                            .and_then(|generated| generated.path(generated_name))
                            .with_context(|| {
                                format!(
                                    "service `{service_name}` has no generated file `{generated_name}`"
                                )
                            })?;
                        return path.to_str().map(str::to_owned).with_context(|| {
                            format!(
                                "service `{service_name}` generated file `{generated_name}` has a non-UTF-8 path"
                            )
                        });
                    }
                }
                manager
                    .get_service_field(&service_name, &field, expected_instance)
                    .await
            }
        })
        .await
    }

    #[allow(clippy::significant_drop_tightening)]
    async fn get_service_field_from_domain_index(
        &self,
        name: &str,
        field: &str,
        expected_instance: ProjectInstanceId,
        domain_index: Option<Arc<DomainIndex>>,
    ) -> Result<String> {
        if field == "origin" {
            let domain_index = domain_index.unwrap_or_else(|| self.domain_index.snapshot());
            let domain = domain_index
                .domain_for_service(expected_instance, name)
                .map(ToString::to_string)
                .with_context(|| {
                    format!("service `{name}` has no exact domain for a semantic origin")
                })?;
            self.wait_for_https_proxy_listener().await?;
            let advertised_https_port = self
                .proxy_ports
                .lock()
                .await
                .1
                .context("locald's HTTPS proxy listener stopped before origin resolution")?;
            return Ok(Self::agent_https_url(&domain, advertised_https_port));
        }

        // Re-acquire lock to get port, or just get it all at once?
        // The issue is holding the lock across await points or significant drops.
        // Let's get everything we need in one go.
        let (key, service_config, port_result, generated_path) = {
            let services = self.services.lock().await;
            let key = if let Some(key) =
                Self::service_key_for_instance(&services, expected_instance, name)
            {
                key
            } else if let Some(key) = Self::unique_service_key(&services, name)? {
                anyhow::bail!(
                    "service `{name}` belongs to project instance {}, not requesting instance {expected_instance}",
                    key.instance()
                );
            } else {
                anyhow::bail!("Service {name} not found");
            };
            let service = services
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("Service {name} not found"))?;
            anyhow::ensure!(
                service.instance_id == expected_instance,
                "service `{name}` belongs to project instance {}, not requesting instance {expected_instance}",
                service.instance_id
            );

            let port_result = match &service.runtime_state {
                ServiceRuntime::Controller(c) => Err(c.clone()),
                ServiceRuntime::None => Ok(None),
            };
            let generated_path = crate::generated_files::generated_name_from_path_field(field)
                .and_then(|generated_name| {
                    service
                        .generated_files
                        .as_ref()
                        .and_then(|generated| generated.path(generated_name))
                        .map(Path::to_path_buf)
                });

            (key, service.config.clone(), port_result, generated_path)
        };

        if let Some(generated_name) = crate::generated_files::generated_name_from_path_field(field)
        {
            let path = generated_path.with_context(|| {
                format!("Service {name} has no generated file `{generated_name}`")
            })?;
            return path.to_str().map(str::to_owned).with_context(|| {
                format!("Service {name} generated file `{generated_name}` has a non-UTF-8 path")
            });
        }

        if let Some(listener_name) = ListenerName::from_port_field(field) {
            return self
                .listener_runtimes
                .lock()
                .await
                .get(&key)
                .and_then(|runtime| runtime.bindings.listener_port(listener_name))
                .map(|port| port.to_string())
                .with_context(|| {
                    format!("Service {name} has no listener `{listener_name}` binding")
                });
        }

        let port = match port_result {
            Ok(p) => p,
            Err(c) => c.lock().await.read_state().await.port,
        };

        match field {
            "port" => Ok(port
                .ok_or_else(|| anyhow::anyhow!("Service {name} has no port"))?
                .to_string()),
            "host" => Ok("localhost".to_string()),
            "url" => {
                let short_name = Self::configured_service_name(name, &service_config);
                let svc_config = service_config
                    .services
                    .get(short_name)
                    .ok_or_else(|| anyhow::anyhow!("Config for {name} not found"))?;

                let port = port.ok_or_else(|| anyhow::anyhow!("Service {name} has no port"))?;

                match svc_config {
                    ServiceConfig::Typed(TypedServiceConfig::Postgres(_)) => Ok(format!(
                        "postgres://postgres:postgres@localhost:{port}/postgres"
                    )),
                    ServiceConfig::Typed(_) | ServiceConfig::Legacy(_) => {
                        Ok(format!("http://localhost:{port}"))
                    }
                }
            }
            _ => anyhow::bail!("Unknown field {field} for service {name}"),
        }
    }

    pub async fn sync_hosts(&self) -> Result<()> {
        let manager = self.clone();
        let writer = self.host_set_writer.clone();

        locald_utils::startup::measure_async(
            "hosts.sync",
            self.hosts_sync_guard.run(move || {
                let manager = manager.clone();
                let writer = writer.clone();
                async move {
                    let hosts = locald_utils::startup::measure("hosts.projection", || {
                        HostSet::try_from_strings(manager.hosts_domains())
                            .context("authoritative domain index produced an invalid hosts set")
                    })?;
                    locald_utils::startup::measure_async(
                        "hosts.writer",
                        writer.replace_complete(hosts),
                    )
                    .await
                }
            }),
        )
        .await
    }

    async fn preserve_prepared_catalog_publication_failure_locked(
        &self,
        transaction: &CatalogPublicationTransaction,
        failure: anyhow::Error,
    ) -> anyhow::Error {
        self.catalog_publication_recovery_required
            .store(true, AtomicOrdering::Release);
        self.domain_index.store(DomainIndex::default());
        match self.catalog_publication_journal.create(transaction).await {
            Ok(()) => failure,
            Err(journal_error) => anyhow::anyhow!(
                "{failure:#}; failed to preserve prepared catalog publication recovery authority: {journal_error}"
            ),
        }
    }

    async fn require_exact_durable_catalog_locked(
        &self,
        expected: &Registry,
        role: &str,
    ) -> Result<()> {
        let path = expected.storage_path();
        let durable = load_durable_catalog_image(path)
            .await
            .with_context(|| format!("failed to verify the {role} durable catalog image"))?;
        let durable = durable.with_context(|| {
            format!("the {role} durable catalog `{}` is missing", path.display())
        })?;
        anyhow::ensure!(
            durable == *expected,
            "the {role} durable catalog `{}` does not match its exact journal image",
            path.display()
        );
        Ok(())
    }

    async fn restore_missing_or_require_exact_durable_catalog_locked(
        &self,
        expected: &Registry,
        role: &str,
    ) -> Result<()> {
        let path = expected.storage_path();
        match load_durable_catalog_image(path)
            .await
            .with_context(|| format!("failed to inspect the {role} durable catalog image"))?
        {
            Some(durable) => {
                anyhow::ensure!(
                    durable == *expected,
                    "the {role} durable catalog `{}` does not match its exact journal image",
                    path.display()
                );
            }
            None => {
                let publication = {
                    let mut registry = self.registry.lock().await;
                    anyhow::ensure!(
                        *registry == *expected,
                        "the in-memory catalog changed before restoring the missing {role} image"
                    );
                    registry.commit_candidate(expected.clone()).await
                };
                match publication {
                    Ok(()) | Err(CatalogError::PublishedNotDurable { .. }) => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("failed to restore the missing {role} image")
                        });
                    }
                }
                self.require_exact_durable_catalog_locked(expected, role)
                    .await?;
            }
        }
        Ok(())
    }

    async fn publish_catalog_transition_locked(
        &self,
        catalog_base: Registry,
        catalog_target: Registry,
    ) -> CatalogPublicationOutcome {
        self.publish_catalog_transition_kind_locked(
            catalog_base,
            catalog_target,
            false,
            locald_core::catalog::CATALOG_VERSION,
        )
        .await
    }

    async fn publish_catalog_transition_kind_locked(
        &self,
        catalog_base: Registry,
        catalog_target: Registry,
        schema_migration: bool,
        catalog_source_version: u32,
    ) -> CatalogPublicationOutcome {
        let mut published_domain_index = None;
        let completion: Result<()> = async {
        self
            .catalog_publication_in_flight
            .compare_exchange(
                false,
                true,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            )
            .map_err(|_| anyhow::anyhow!("another catalog publication is already in flight"))?;
        let _in_flight_guard = AtomicPublicationInFlightGuard {
            flag: Arc::clone(&self.catalog_publication_in_flight),
        };
        let previous_hosts = host_set_for_catalog(&catalog_base)
            .context("failed to derive the previous complete hosts projection")?;
        let candidate_hosts = host_set_for_catalog(&catalog_target)
            .context("failed to derive the candidate complete hosts projection")?;
        let transaction = if schema_migration {
            anyhow::ensure!(
                catalog_base == catalog_target,
                "catalog schema migration must preserve one equal logical image"
            );
            CatalogPublicationTransaction::new_v5_migration(
                catalog_target.clone(),
                &candidate_hosts,
            )?
        } else if catalog_source_version == locald_core::catalog::CATALOG_VERSION {
            CatalogPublicationTransaction::new(
                catalog_base.clone(),
                catalog_target.clone(),
                &previous_hosts,
                &candidate_hosts,
            )?
        } else {
            CatalogPublicationTransaction::new_from_catalog_source(
                catalog_base.clone(),
                catalog_target.clone(),
                &previous_hosts,
                &candidate_hosts,
                catalog_source_version,
            )?
        };
        let generation = transaction.target_generation();
        let catalog_path = transaction.catalog_path().to_path_buf();

        // The lifecycle publication mutex serializes catalog candidates. The
        // hosts guard additionally keeps explicit repair calls from observing
        // or publishing a mixed generation while this transaction is active.
        let _hosts_guard = self.hosts_sync_guard.lock.lock().await;
        let current = self.registry.lock().await.clone();
        anyhow::ensure!(
            current == catalog_base || current == catalog_target,
            "catalog publication generation {generation} no longer matches its exact base or target"
        );

        // An outer lifecycle journal can crash after this complete publication
        // clears but before it advances its own phase. Its replay is already at
        // the target, so only the complete HostSet and live projection need to
        // be reaffirmed.
        let durable_catalog = load_durable_catalog_image(&catalog_path).await;
        if current == catalog_target
            && !transaction.is_schema_migration()
            && transaction.catalog_source_version()
                == locald_core::catalog::CATALOG_VERSION
        {
            match durable_catalog {
                Ok(Some(durable)) if durable == catalog_target => {
                    self.host_set_writer
                        .replace_complete(candidate_hosts)
                        .await
                        .context("failed to reaffirm the target complete hosts projection")?;
                    let _publisher_transition = self.publisher_transition_lock.lock().await;
                    self.catalog_publication_in_flight
                        .store(false, AtomicOrdering::Release);
                    self.publisher_authority
                        .reconcile_catalog(&catalog_target)
                        .await
                        .map_err(|error| anyhow::anyhow!(error.to_string()))
                        .context("failed to reaffirm published endpoint authority")?;
                    self.domain_index
                        .store(catalog_target.domain_index().clone());
                    published_domain_index = Some(catalog_target.domain_index().clone());
                    return Ok(());
                }
                Ok(None) if catalog_base == catalog_target => {
                    // Cold-v1 recovery still needs the normal journaled path to
                    // materialize its first durable catalog image.
                }
                Ok(None) => {
                    let failure = anyhow::anyhow!(
                        "catalog publication generation {generation} has its target only in memory; restart locald to recover the missing durable catalog"
                    );
                    return Err(self
                        .preserve_prepared_catalog_publication_failure_locked(&transaction, failure)
                        .await);
                }
                Ok(Some(_)) => {
                    let failure = anyhow::anyhow!(
                        "catalog publication generation {generation} has its target only in memory because the durable catalog does not match its exact target"
                    );
                    return Err(self
                        .preserve_prepared_catalog_publication_failure_locked(&transaction, failure)
                        .await);
                }
                Err(error) => {
                    let failure = error.context(format!(
                        "catalog publication generation {generation} cannot verify its durable target"
                    ));
                    return Err(self
                        .preserve_prepared_catalog_publication_failure_locked(&transaction, failure)
                        .await);
                }
            }
        } else {
            match durable_catalog {
                Ok(None) => {
                    // A prepared outer lifecycle migration can own the first
                    // publication of a catalog that has no predecessor file.
                }
                Ok(Some(durable)) if durable == catalog_base => {}
                Ok(Some(_)) => {
                    let failure = anyhow::anyhow!(
                        "catalog publication generation {generation} cannot begin because the durable catalog does not match its exact base"
                    );
                    return Err(self
                        .preserve_prepared_catalog_publication_failure_locked(&transaction, failure)
                        .await);
                }
                Err(error) => {
                    let failure = error.context(format!(
                        "catalog publication generation {generation} cannot verify its durable base"
                    ));
                    return Err(self
                        .preserve_prepared_catalog_publication_failure_locked(&transaction, failure)
                        .await);
                }
            }
        }

        self.catalog_publication_recovery_required
            .store(true, AtomicOrdering::Release);
        self.catalog_publication_journal
            .create(&transaction)
            .await
            .context("failed to prepare catalog publication recovery authority")?;

        if let Err(candidate_error) = self.host_set_writer.replace_complete(candidate_hosts).await {
            let failure = candidate_error
                .context(CompleteHostSetSyncFailure)
                .context("failed to apply the candidate complete hosts projection");
            return Err(self
                .fail_catalog_publication_before_state_commit_locked(&transaction, failure)
                .await);
        }

        if let Err(error) = self
            .catalog_publication_journal
            .advance(
                generation,
                CatalogPublicationPhase::Prepared,
                CatalogPublicationPhase::HostsApplied,
                &catalog_path,
            )
            .await
        {
            let failure = anyhow::Error::new(error)
                .context("failed to record the applied complete hosts projection");
            return Err(self
                .fail_catalog_publication_before_state_commit_locked(&transaction, failure)
                .await);
        }

        if *self.registry.lock().await != catalog_base {
            let failure = anyhow::anyhow!(
                "catalog publication generation {generation} base changed before state commit"
            );
            return Err(self
                .fail_catalog_publication_before_state_commit_locked(&transaction, failure)
                .await);
        }

        // Active lease operations continue against the prior authority while
        // hosts convergence is blocked. Serialize only the catalog commit,
        // exact durable verification, and authority reconciliation boundary.
        let publisher_transition = self.publisher_transition_lock.lock().await;
        self.catalog_publication_in_flight
            .store(false, AtomicOrdering::Release);
        let publication = {
            let mut registry = self.registry.lock().await;
            let publication = registry.commit_candidate(catalog_target.clone()).await;
            if publication.is_ok()
                || matches!(&publication, Err(CatalogError::PublishedNotDurable { .. }))
            {
                self.domain_index.store(registry.domain_index().clone());
            }
            publication
        };
        match publication {
            Ok(()) | Err(CatalogError::PublishedNotDurable { .. }) => {}
            Err(error) => {
                let failure = anyhow::Error::new(error)
                    .context("failed to publish the candidate catalog and domain projection");
                return Err(self
                    .fail_catalog_publication_before_state_commit_locked(&transaction, failure)
                    .await);
            }
        }

        #[cfg(test)]
        self.wait_at_hook(HookPoint::CatalogVerification).await;

        if let Err(error) = self
            .require_exact_durable_catalog_locked(&catalog_target, "committed target")
            .await
        {
            self.domain_index.store(DomainIndex::default());
            return Err(error.context(format!(
                "catalog publication generation {generation} cannot confirm its committed target; project routing is disabled until restart"
            )));
        }

        self.publisher_authority
            .reconcile_catalog(&catalog_target)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
            .context("failed to publish the committed endpoint authority")?;

        // From this point onward the durable target has been verified. Keep
        // that explicit authority even if advancing or clearing the recovery
        // journal reports a later error.
        published_domain_index = Some(catalog_target.domain_index().clone());

        self.catalog_publication_journal
            .advance(
                generation,
                CatalogPublicationPhase::HostsApplied,
                CatalogPublicationPhase::StateCommitted,
                &catalog_path,
            )
            .await
            .context("failed to record the committed catalog and domain projection")?;
        self.catalog_publication_journal
            .clear(generation, &catalog_path)
            .await
            .context("failed to clear the committed catalog publication")?;
        self.catalog_publication_recovery_required
            .store(false, AtomicOrdering::Release);
        drop(publisher_transition);
        Ok(())
        }
        .await;
        CatalogPublicationOutcome {
            completion,
            published_domain_index,
        }
    }

    async fn fail_catalog_publication_before_state_commit_locked(
        &self,
        transaction: &CatalogPublicationTransaction,
        failure: anyhow::Error,
    ) -> anyhow::Error {
        match self
            .restore_previous_hosts_and_abort_catalog_publication_locked(transaction)
            .await
        {
            Ok(()) => failure,
            Err(abort_error) => {
                // The durable journal remains startup authority, but the
                // running daemon must not keep serving either generation when
                // it cannot complete that authority's chosen rollback.
                self.domain_index.store(DomainIndex::default());
                let failure_summary = failure.to_string();
                failure.context(format!(
                    "{failure_summary}; failed to durably abort and restore the pre-catalog publication; project routing is disabled until restart: {abort_error:#}"
                ))
            }
        }
    }

    async fn restore_previous_hosts_and_abort_catalog_publication_locked(
        &self,
        transaction: &CatalogPublicationTransaction,
    ) -> Result<()> {
        let generation = transaction.target_generation();
        let catalog_path = transaction.catalog_path();
        anyhow::ensure!(
            *self.registry.lock().await == *transaction.catalog_base(),
            "catalog publication generation {generation} cannot restore previous hosts because the catalog is no longer its exact base"
        );
        let current = match self.catalog_publication_journal.load(catalog_path).await {
            Ok(Some(current)) => current,
            Ok(None) => anyhow::bail!("catalog publication disappeared while aborting"),
            Err(load_error) => {
                // Invalid evidence cannot direct a future roll-forward; keep
                // it byte-for-byte for diagnosis while restoring the visible
                // host projection to the still-authoritative catalog base.
                self.host_set_writer
                    .replace_complete(transaction.previous_hosts()?)
                    .await
                    .context("failed to restore previous hosts after invalid abort authority")?;
                return Err(load_error)
                    .context("failed to load the catalog publication while aborting");
            }
        };
        anyhow::ensure!(
            current.target_generation() == generation,
            "catalog publication generation {generation} was replaced by {} while aborting",
            current.target_generation()
        );
        let expected = match current.phase() {
            CatalogPublicationPhase::Prepared => CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::HostsApplied => CatalogPublicationPhase::HostsApplied,
            // Rewriting the same terminal image re-establishes durability
            // before any host rollback side effect.
            CatalogPublicationPhase::Aborted => CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::StateCommitted => {
                anyhow::bail!(
                    "catalog publication generation {generation} reached state_committed before its pre-catalog failure could be aborted"
                );
            }
        };
        if let Err(first_error) = self
            .catalog_publication_journal
            .advance(
                generation,
                expected,
                CatalogPublicationPhase::Aborted,
                catalog_path,
            )
            .await
        {
            self.catalog_publication_journal
                .advance(
                    generation,
                    expected,
                    CatalogPublicationPhase::Aborted,
                    catalog_path,
                )
                .await
                .with_context(|| {
                    format!(
                        "failed twice to record the aborted catalog publication; first failure: {first_error}"
                    )
                })?;
        }
        self.host_set_writer
            .replace_complete(transaction.previous_hosts()?)
            .await
            .context("failed to restore the previous complete hosts projection")?;
        self.restore_missing_or_require_exact_durable_catalog_locked(
            transaction.catalog_base(),
            "aborted base",
        )
        .await?;
        self.catalog_publication_journal
            .clear(generation, catalog_path)
            .await
            .context("failed to clear the aborted catalog publication")?;
        self.catalog_publication_recovery_required
            .store(false, AtomicOrdering::Release);
        Ok(())
    }

    /// Recover catalog/domain/hosts publication before any daemon listener is
    /// admitted. Malformed or identity-mismatched authority remains intact and
    /// blocks startup.
    pub(crate) async fn recover_catalog_publication_state(&self) -> Result<()> {
        self.catalog_publication_recovery_required
            .store(true, AtomicOrdering::Release);
        let mut result = self.recover_catalog_publication_state_locked().await;
        if result.is_ok() {
            let catalog = self.registry.lock().await.clone();
            result = self
                .publisher_authority
                .reconcile_catalog(&catalog)
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))
                .context("failed to recover published endpoint authority");
        }
        self.catalog_publication_recovery_required
            .store(result.is_err(), AtomicOrdering::Release);
        if result.is_err() {
            self.domain_index.store(DomainIndex::default());
        }
        result
    }

    async fn recover_catalog_publication_state_locked(&self) -> Result<()> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        let _hosts_guard = self.hosts_sync_guard.lock.lock().await;
        let catalog_path = self.registry.lock().await.storage_path().to_path_buf();
        let Some(transaction) = self
            .catalog_publication_journal
            .load(&catalog_path)
            .await
            .context("failed to load catalog publication recovery authority")?
        else {
            return Ok(());
        };
        if transaction.source_requires_v5_backup() {
            ensure_v5_recovery_backup(
                &catalog_path,
                &[transaction.catalog_base(), transaction.catalog_target()],
            )
            .await
            .context("failed to preserve version-5 catalog evidence before publication recovery")?;
        }
        let generation = transaction.target_generation();
        let current = self.registry.lock().await.clone();

        match transaction.phase() {
            CatalogPublicationPhase::Prepared | CatalogPublicationPhase::Aborted => {
                anyhow::ensure!(
                    current == *transaction.catalog_base(),
                    "catalog publication generation {generation} must recover its previous hosts from the exact base catalog"
                );
                if transaction.phase() == CatalogPublicationPhase::Prepared {
                    self.catalog_publication_journal
                        .advance(
                            generation,
                            CatalogPublicationPhase::Prepared,
                            CatalogPublicationPhase::Aborted,
                            &catalog_path,
                        )
                        .await
                        .context("failed to record recovered catalog publication rollback")?;
                }
                self.host_set_writer
                    .replace_complete(transaction.previous_hosts()?)
                    .await
                    .context("failed to restore the previous complete hosts projection")?;
                self.restore_missing_or_require_exact_durable_catalog_locked(
                    transaction.catalog_base(),
                    "recovered base",
                )
                .await?;
                self.domain_index
                    .store(transaction.catalog_base().domain_index().clone());
                self.catalog_publication_journal
                    .clear(generation, &catalog_path)
                    .await
                    .context("failed to clear recovered catalog publication rollback")?;
            }
            CatalogPublicationPhase::HostsApplied => {
                anyhow::ensure!(
                    current == *transaction.catalog_base()
                        || current == *transaction.catalog_target(),
                    "catalog publication generation {generation} no longer matches its exact base or target"
                );
                if current == *transaction.catalog_base() {
                    let publication = {
                        let mut registry = self.registry.lock().await;
                        let publication = registry
                            .commit_candidate(transaction.catalog_target().clone())
                            .await;
                        if publication.is_ok()
                            || matches!(&publication, Err(CatalogError::PublishedNotDurable { .. }))
                        {
                            self.domain_index.store(registry.domain_index().clone());
                        }
                        publication
                    };
                    match publication {
                        Ok(()) | Err(CatalogError::PublishedNotDurable { .. }) => {}
                        Err(error) => {
                            return Err(error).context(
                                "failed to roll the prepared catalog and domain projection forward",
                            );
                        }
                    }
                } else {
                    self.domain_index
                        .store(transaction.catalog_target().domain_index().clone());
                }
                self.restore_missing_or_require_exact_durable_catalog_locked(
                    transaction.catalog_target(),
                    "recovered target",
                )
                .await?;
                self.catalog_publication_journal
                    .advance(
                        generation,
                        CatalogPublicationPhase::HostsApplied,
                        CatalogPublicationPhase::StateCommitted,
                        &catalog_path,
                    )
                    .await
                    .context("failed to record recovered catalog state commit")?;
                self.host_set_writer
                    .replace_complete(transaction.candidate_hosts()?)
                    .await
                    .context("failed to reaffirm the candidate complete hosts projection")?;
                self.catalog_publication_journal
                    .clear(generation, &catalog_path)
                    .await
                    .context("failed to clear recovered catalog publication")?;
            }
            CatalogPublicationPhase::StateCommitted => {
                anyhow::ensure!(
                    current == *transaction.catalog_target(),
                    "catalog publication generation {generation} is committed, but its exact target catalog is not authoritative"
                );
                self.require_exact_durable_catalog_locked(
                    transaction.catalog_target(),
                    "committed recovery target",
                )
                .await?;
                self.domain_index
                    .store(transaction.catalog_target().domain_index().clone());
                self.host_set_writer
                    .replace_complete(transaction.candidate_hosts()?)
                    .await
                    .context("failed to reaffirm the committed complete hosts projection")?;
                self.catalog_publication_journal
                    .clear(generation, &catalog_path)
                    .await
                    .context("failed to clear recovered committed catalog publication")?;
            }
        }
        Ok(())
    }

    /// Journal and materialize the v5-to-v6 catalog transition before daemon
    /// listeners or observational status surfaces become available.
    ///
    /// `ProjectCatalog` decodes v5 into an equal logical v6 image for recovery,
    /// but this explicit transition is the only normal-daemon path allowed to
    /// replace the raw durable predecessor. Its exact backup is established
    /// before the prepared publication journal.
    pub(crate) async fn migrate_catalog_schema_if_needed(&self) -> Result<()> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let catalog = self.registry.lock().await.clone();
        let catalog_path = catalog.storage_path().to_path_buf();
        match catalog_schema_version(&catalog_path)
            .await
            .context("failed to inspect the durable project catalog schema")?
        {
            Some(version) if version == u64::from(locald_core::catalog::CATALOG_VERSION) => Ok(()),
            Some(version) if version == u64::from(locald_core::catalog::CATALOG_VERSION - 1) => {
                ensure_v5_backup(&catalog_path)
                    .await
                    .context("failed to preserve the exact version-5 project catalog")?;
                self.publish_catalog_transition_kind_locked(
                    catalog.clone(),
                    catalog,
                    true,
                    locald_core::catalog::CATALOG_VERSION - 1,
                )
                .await
                .into_result()
                .context("failed to publish the version-6 project catalog")?;
                let published_version = catalog_schema_version(&catalog_path)
                    .await
                    .context("failed to verify the published project catalog schema")?;
                anyhow::ensure!(
                    published_version == Some(u64::from(locald_core::catalog::CATALOG_VERSION)),
                    "catalog schema migration completed without publishing version {}",
                    locald_core::catalog::CATALOG_VERSION
                );
                Ok(())
            }
            Some(version) => anyhow::bail!(
                "durable project catalog uses unsupported schema version {version}; expected {} or its version-5 migration predecessor",
                locald_core::catalog::CATALOG_VERSION
            ),
            None => anyhow::bail!("durable project catalog disappeared before schema migration"),
        }
    }

    /// Starts a project from the given path.
    ///
    /// This method:
    /// 1. Sets up a file watcher for configuration changes.
    /// 2. Loads and applies the configuration (starting services).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The configuration file cannot be read or parsed.
    /// - Services fail to start.
    /// - Dependencies cannot be satisfied.
    pub async fn start(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
    ) -> Result<()> {
        self.start_with_manual_cli_session(path, event_tx, verbose, None)
            .await
    }

    pub async fn start_with_manual_cli_session(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        manual_cli_session: Option<ManualCliSession>,
    ) -> Result<()> {
        self.start_with_request_provenance(path, event_tx, verbose, manual_cli_session, None, None)
            .await
    }

    pub(crate) async fn start_from_ipc(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        manual_cli_session: Option<ManualCliSession>,
        legacy_cli_peer_pid: Option<u32>,
        trusted_launch_path: Option<String>,
    ) -> Result<()> {
        self.start_with_request_provenance(
            path,
            event_tx,
            verbose,
            manual_cli_session,
            legacy_cli_peer_pid,
            trusted_launch_path,
        )
        .await
    }

    async fn start_with_request_provenance(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        manual_cli_session: Option<ManualCliSession>,
        legacy_cli_peer_pid: Option<u32>,
        trusted_launch_path: Option<String>,
    ) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let path = Self::canonicalize_path(&path);
        let expected_initial = match self.resolve_lifecycle_target(&path).await? {
            LifecycleTargetResolution::Catalogued(target) => {
                return self
                    .start_catalogued_instance(
                        target.instance_id,
                        path,
                        CataloguedStartRequest {
                            event_tx,
                            verbose,
                            manual_cli_session,
                            legacy_cli_peer_pid,
                            trusted_launch_path,
                        },
                    )
                    .await;
            }
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => {
                ConfigPhysicalIdentity::Git(instance_id)
            }
            LifecycleTargetResolution::UnresolvedLegacy => ConfigPhysicalIdentity::NonGit,
            LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                "project start cannot resolve `{}` because it matches multiple catalogued project instances",
                path.display()
            ),
        };

        let (instance_id, pending) = self
            .start_runtime(path.clone(), None, false, expected_initial)
            .await?;
        let result = self
            .start_catalogued_instance(
                instance_id,
                path,
                CataloguedStartRequest {
                    event_tx,
                    verbose,
                    manual_cli_session,
                    legacy_cli_peer_pid,
                    trusted_launch_path,
                },
            )
            .await;
        drop(pending);
        result
    }

    async fn start_runtime(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        initial_identity: ConfigPhysicalIdentity,
    ) -> Result<(ProjectInstanceId, PendingInitialAvailabilityGuard)> {
        let (path, transition_lock) = self.transition_lock_for_path(&path).await;
        let _transition_guard = transition_lock.lock().await;
        self.start_runtime_locked(path, event_tx, verbose, initial_identity, None)
            .await
    }

    async fn start_runtime_locked(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        initial_identity: ConfigPhysicalIdentity,
        agent_conversation: Option<&AgentConversationKey>,
    ) -> Result<(ProjectInstanceId, PendingInitialAvailabilityGuard)> {
        let _runtime_projection_guard = self.runtime_projection_lock.read().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.forgotten_reload_paths.lock().await.remove(&path);
        // Install the watcher while the same transition still owns tombstone
        // reactivation. Events during a slow build/readiness wait are queued;
        // their reload will take this lock after the initial apply finishes.
        self.watch_config(path.clone()).await;
        let mut options = ConfigApplyOptions::foreground(false, None);
        if let Some(agent_conversation) = agent_conversation {
            options = options.with_agent_conversation(agent_conversation);
        }
        let outcome = self
            .apply_config_locked(
                path,
                event_tx,
                verbose,
                Some(ConfigIdentityExpectation::Initial(initial_identity)),
                options,
            )
            .await?;
        let pending = outcome
            .pending_initial
            .context("initial config publication did not retain availability ownership")?;
        Ok((outcome.instance_id, pending))
    }

    async fn resolve_or_register_ensure_project(
        &self,
        project_path: &Path,
        agent_conversation: Option<&AgentConversationKey>,
    ) -> Result<(ProjectInstanceId, Option<PendingInitialAvailabilityGuard>)> {
        let (canonical, transition_lock) = self.transition_lock_for_path(project_path).await;
        let _transition_guard = transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        match self.resolve_lifecycle_target(&canonical).await? {
            LifecycleTargetResolution::Catalogued(target) => Ok((target.instance_id, None)),
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => {
                let (registered, pending) = self
                    .start_runtime_locked(
                        canonical,
                        None,
                        false,
                        ConfigPhysicalIdentity::Git(instance_id),
                        agent_conversation,
                    )
                    .await?;
                Ok((registered, Some(pending)))
            }
            LifecycleTargetResolution::UnresolvedLegacy => {
                let (registered, pending) = self
                    .start_runtime_locked(
                        canonical,
                        None,
                        false,
                        ConfigPhysicalIdentity::NonGit,
                        agent_conversation,
                    )
                    .await?;
                Ok((registered, Some(pending)))
            }
            LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                "project ensure cannot resolve `{}` because it matches multiple catalogued project instances",
                project_path.display()
            ),
        }
    }

    async fn reload_config(&self, path: PathBuf) -> Result<()> {
        if self.is_shutting_down() {
            return Ok(());
        }
        let path = Self::canonicalize_path(&path);
        if self.forgotten_reload_paths.lock().await.contains(&path) {
            return Ok(());
        }
        match self.resolve_lifecycle_target(&path).await? {
            LifecycleTargetResolution::Catalogued(target) => {
                self.reload_catalogued_instance(target.instance_id, path)
                    .await
            }
            LifecycleTargetResolution::UnregisteredPhysical { .. }
            | LifecycleTargetResolution::UnresolvedLegacy
            | LifecycleTargetResolution::Ambiguous => Ok(()),
        }
    }

    async fn watch_config(&self, path: PathBuf) {
        if self.is_shutting_down() {
            return;
        }
        let path = Self::canonicalize_path(&path);
        if self.forgotten_reload_paths.lock().await.contains(&path) {
            return;
        }
        {
            let watchers = self.watchers.lock().await;
            if watchers.contains_key(&path) {
                return;
            }
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(100);
        let manager = self.clone();
        let path_clone = path.clone();

        // Spawn debouncer task
        tokio::spawn(async move {
            loop {
                // Wait for first event
                if rx.recv().await.is_none() {
                    break;
                }

                // Debounce loop
                loop {
                    let timeout = tokio::time::sleep(std::time::Duration::from_millis(500));
                    tokio::select! {
                        res = rx.recv() => {
                            if res.is_none() {
                                return;
                            }
                            // Received another event, loop again (reset timeout)
                        }
                        () = timeout => {
                            // Timeout expired, trigger reload
                            info!("Reloading config for {:?}", path_clone);
                            if let Err(e) = manager.reload_config(path_clone.clone()).await {
                                error!("Failed to reload config: {e}");
                            }
                            break; // Break inner loop, go back to waiting for first event
                        }
                    }
                }
            }
        });

        let (projection_tx, mut projection_rx) = tokio::sync::mpsc::channel::<Vec<PathBuf>>(100);
        let projection_manager = self.clone();
        let projection_project_path = path.clone();
        tokio::spawn(async move {
            loop {
                let Some(paths) = projection_rx.recv().await else {
                    break;
                };
                let mut changed_paths = paths.into_iter().collect::<HashSet<_>>();
                loop {
                    let timeout = tokio::time::sleep(std::time::Duration::from_millis(500));
                    tokio::select! {
                        event = projection_rx.recv() => {
                            let Some(paths) = event else { return; };
                            changed_paths.extend(paths);
                        }
                        () = timeout => {
                            projection_manager.reconcile_generated_projection_event(
                                &projection_project_path,
                                &changed_paths.into_iter().collect::<Vec<_>>(),
                            ).await;
                            break;
                        }
                    }
                }
            }
        });

        let handle = tokio::runtime::Handle::current();
        let generated_sources = Arc::new(StdMutex::new(HashSet::<PathBuf>::new()));
        let callback_generated_sources = Arc::clone(&generated_sources);
        let generated_projections = Arc::new(StdMutex::new(HashSet::<PathBuf>::new()));
        let callback_generated_projections = Arc::clone(&generated_projections);
        let invalidated_generated_watch_paths = Arc::new(StdMutex::new(HashSet::<PathBuf>::new()));
        let callback_invalidated_generated_watch_paths =
            Arc::clone(&invalidated_generated_watch_paths);
        let callback_tx = tx.clone();
        let callback_projection_tx = projection_tx.clone();

        let watcher_res = notify::recommended_watcher(
            move |res: Result<notify::Event, notify::Error>| match res {
                Ok(event) => {
                    if event.kind.is_modify() || event.kind.is_create() || event.kind.is_remove() {
                        let (config_relevant, projection_relevant, invalidated) = {
                            let generated_sources = callback_generated_sources
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let generated_projections = callback_generated_projections
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let watched_generated_paths = generated_sources
                                .iter()
                                .chain(generated_projections.iter())
                                .cloned()
                                .collect::<HashSet<_>>();
                            let invalidating_watch = event.kind.is_remove()
                                || matches!(
                                    event.kind,
                                    notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                                );
                            let invalidated = invalidating_watch.then(|| {
                                collect_invalidated_generated_watch_paths(
                                    &event.paths,
                                    &watched_generated_paths,
                                )
                            });
                            (
                                config_reload_event_is_relevant(&event.paths, &generated_sources),
                                projection_reconciliation_event_is_relevant(
                                    &event.paths,
                                    &generated_projections,
                                ),
                                invalidated,
                            )
                        };

                        if let Some(invalidated) = invalidated {
                            callback_invalidated_generated_watch_paths
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .extend(invalidated);
                        }

                        if config_relevant {
                            info!("Config changed: {:?}", event.paths);
                            let tx = callback_tx.clone();
                            handle.spawn(async move {
                                let _ = tx.send(()).await;
                            });
                        }
                        if projection_relevant {
                            info!("Generated-file projection changed: {:?}", event.paths);
                            let tx = callback_projection_tx.clone();
                            let paths = event.paths;
                            handle.spawn(async move {
                                let _ = tx.send(paths).await;
                            });
                        }
                    }
                }
                Err(e) => error!("Watch error: {e}"),
            },
        );

        match watcher_res {
            Ok(mut watcher) => {
                if let Err(e) = watcher.watch(&path, RecursiveMode::NonRecursive) {
                    error!("Failed to watch config: {e}");
                } else {
                    if self.forgotten_reload_paths.lock().await.contains(&path) {
                        return;
                    }
                    let mut watchers = self.watchers.lock().await;
                    if self.is_shutting_down() {
                        return;
                    }
                    watchers.insert(
                        path,
                        ConfigWatcher {
                            watcher,
                            reload_tx: tx,
                            generated_sources,
                            generated_projections,
                            pending_generated_projections: HashSet::new(),
                            generated_directories: HashSet::new(),
                            invalidated_generated_watch_paths,
                        },
                    );
                }
            }
            Err(e) => error!("Failed to create watcher: {e}"),
        }
    }

    async fn update_generated_source_watches(
        &self,
        instance_id: ProjectInstanceId,
        project_path: &Path,
        config: &LocaldConfig,
    ) {
        self.refresh_generated_source_watches(instance_id, project_path, config, true)
            .await;
    }

    async fn refresh_generated_source_watches(
        &self,
        instance_id: ProjectInstanceId,
        project_path: &Path,
        config: &LocaldConfig,
        pending_candidate: bool,
    ) {
        let project_path = Self::canonicalize_path(project_path);
        let mut desired_sources = HashSet::new();
        let mut desired_projections = HashSet::new();
        let active_services = self
            .services
            .lock()
            .await
            .values()
            .filter(|service| {
                service.instance_id == instance_id
                    && Self::canonicalize_path(&service.path) == project_path
                    && service.generated_files.is_some()
            })
            .map(|service| service.service_config.clone())
            .collect::<Vec<_>>();
        let pending_projections = if pending_candidate {
            config
                .services
                .values()
                .flat_map(|service| service.generated().values())
                .filter_map(|generated| generated.project_path.as_ref())
                .flat_map(|path| generated_projection_watch_paths(&project_path, path))
                .collect()
        } else {
            HashSet::new()
        };
        // Candidate preparation may fail while the previous runtime remains
        // live. Keep its source/projection watches until runtime publication
        // succeeds and this union is refreshed from the new active services.
        for service in config.services.values().chain(active_services.iter()) {
            for generated in service.generated().values() {
                let configured = project_path.join(&generated.source);
                desired_sources.insert(configured.clone());
                if let Ok(canonical) = std::fs::canonicalize(&configured) {
                    if canonical.starts_with(&project_path) {
                        desired_sources.insert(canonical);
                    }
                }
                if let Some(projection) = &generated.project_path {
                    desired_projections
                        .extend(generated_projection_watch_paths(&project_path, projection));
                }
            }
        }
        // A replaced configuration can leave an older projection generation
        // awaiting safe cleanup. Its recorded paths remain repair inputs until
        // cleanup succeeds, even when neither current declaration names them.
        let deferred_paths = self
            .deferred_generated_file_cleanups
            .lock()
            .await
            .iter()
            .filter(|cleanup| cleanup.instance_id == Some(instance_id))
            .flat_map(|cleanup| cleanup.generated_files.projection_paths())
            .collect::<Vec<_>>();
        for (recorded_root, relative_path) in deferred_paths {
            if recorded_root == project_path {
                let configured = recorded_root.join(relative_path);
                desired_projections.insert(configured.clone());
                if let Ok(canonical) = locald_core::normalize_project_locator(&configured) {
                    if canonical.starts_with(&project_path) {
                        desired_projections.insert(canonical);
                    }
                }
            }
        }
        let mut watchers = self.watchers.lock().await;
        let Some(config_watcher) = watchers.get_mut(&project_path) else {
            return;
        };
        config_watcher.pending_generated_projections = pending_projections;
        let watcher_sources = desired_sources.clone();
        *config_watcher
            .generated_sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = desired_sources;
        config_watcher
            .generated_projections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&desired_projections);
        let watcher_paths = desired_projections
            .into_iter()
            .chain(watcher_sources)
            .collect::<HashSet<_>>();

        let invalidated = std::mem::take(
            &mut *config_watcher
                .invalidated_generated_watch_paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let stale_directories = config_watcher
            .generated_directories
            .iter()
            .filter(|directory| {
                invalidated
                    .iter()
                    .any(|path| *directory == path || directory.starts_with(path))
            })
            .cloned()
            .collect::<Vec<_>>();
        for directory in stale_directories {
            config_watcher.generated_directories.remove(&directory);
            match config_watcher.watcher.unwatch(&directory) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        &error.kind,
                        notify::ErrorKind::WatchNotFound | notify::ErrorKind::PathNotFound
                    ) => {}
                Err(error) => warn!(
                    "Failed to discard invalidated generated-file watch {}: {error}",
                    directory.display()
                ),
            }
        }

        let mut retained_directories = HashSet::new();
        for source in &watcher_paths {
            // Try the deepest existing directory first. If it disappears
            // between discovery and `watch`, fall back through its existing
            // ancestors. The previous ancestor watch remains active until a
            // deeper replacement has been installed successfully.
            for directory in generated_source_watch_candidates(&project_path, source) {
                if config_watcher.generated_directories.contains(&directory) {
                    retained_directories.insert(directory);
                    break;
                }
                match config_watcher
                    .watcher
                    .watch(&directory, RecursiveMode::NonRecursive)
                {
                    Ok(()) => {
                        config_watcher
                            .generated_directories
                            .insert(directory.clone());
                        retained_directories.insert(directory);
                        break;
                    }
                    Err(error) => {
                        warn!(
                            "Failed to watch generated-file directory {}: {error}",
                            directory.display()
                        );
                    }
                }
            }
        }

        let removed = config_watcher
            .generated_directories
            .difference(&retained_directories)
            .cloned()
            .collect::<Vec<_>>();
        for directory in removed {
            match config_watcher.watcher.unwatch(&directory) {
                Ok(()) => {
                    config_watcher.generated_directories.remove(&directory);
                }
                Err(error) => {
                    warn!(
                        "Failed to stop watching generated-file directory {}: {error}",
                        directory.display()
                    );
                    if !directory.is_dir() {
                        // A backend commonly drops a watch when its directory
                        // disappears, then reports that no watch remains to
                        // remove. Keep bookkeeping aligned so recreation can
                        // install a fresh watch.
                        config_watcher.generated_directories.remove(&directory);
                    }
                }
            }
        }
    }

    async fn loaded_generated_sources_match(&self, instance_id: ProjectInstanceId) -> bool {
        let generated_files = {
            let services = self.services.lock().await;
            services
                .values()
                .filter(|service| service.instance_id == instance_id)
                .filter_map(|service| {
                    service.generated_files.clone().map(|generated| {
                        (
                            generated,
                            service.path.clone(),
                            service.service_config.clone(),
                        )
                    })
                })
                .collect::<Vec<_>>()
        };

        for (generated, project_root, service_config) in generated_files {
            if !generated
                .sources_match(&project_root, &service_config)
                .await
            {
                return false;
            }
        }
        true
    }

    async fn pending_projection_event_is_relevant(
        &self,
        project_path: &Path,
        paths: &[PathBuf],
    ) -> bool {
        let watchers = self.watchers.lock().await;
        watchers
            .get(&Self::canonicalize_path(project_path))
            .is_some_and(|watcher| {
                projection_reconciliation_event_is_relevant(
                    paths,
                    &watcher.pending_generated_projections,
                )
            })
    }

    async fn reconcile_generated_projection_event(&self, project_path: &Path, paths: &[PathBuf]) {
        if self.is_shutting_down() {
            return;
        }
        let pending_candidate_changed = self
            .pending_projection_event_is_relevant(project_path, paths)
            .await;
        let instance_id = match self.resolve_lifecycle_target(project_path).await {
            Ok(LifecycleTargetResolution::Catalogued(target)) => Some(target.instance_id),
            Ok(_) => None,
            Err(error) => {
                warn!(
                    "Failed to resolve generated-file projection event for {}: {error}",
                    project_path.display()
                );
                None
            }
        };
        let active_projection_changed = if let Some(instance_id) = instance_id {
            self.generated_projection_change_requires_reconciliation(instance_id)
                .await
        } else {
            false
        };
        if pending_candidate_changed || active_projection_changed {
            info!(
                "Generated-file projection changed for {}; queuing reconciliation",
                project_path.display()
            );
            self.queue_config_reload(project_path).await;
        }
    }

    async fn generated_projection_change_requires_reconciliation(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        let recovered_retained_projection = self
            .retry_deferred_generated_file_cleanups_for_instance(instance_id)
            .await;
        recovered_retained_projection || !self.loaded_generated_sources_match(instance_id).await
    }

    async fn queue_config_reload(&self, project_path: &Path) {
        let project_path = Self::canonicalize_path(project_path);
        let reload_tx = self
            .watchers
            .lock()
            .await
            .get(&project_path)
            .map(|watcher| watcher.reload_tx.clone());
        if let Some(reload_tx) = reload_tx {
            match enqueue_config_reload(&reload_tx) {
                Ok(true) => {}
                Ok(false) => info!(
                    "Generated-file source recheck for {} is already queued",
                    project_path.display()
                ),
                Err(error) => {
                    warn!(
                        "Failed to queue generated-file source recheck for {}: {error}",
                        project_path.display()
                    );
                }
            }
        }
    }

    async fn retire_config_reload_paths(
        &self,
        paths: HashSet<PathBuf>,
        instance_ids: HashSet<ProjectInstanceId>,
    ) {
        let paths = paths
            .into_iter()
            .map(|path| Self::canonicalize_path(&path))
            .collect::<HashSet<_>>();
        self.forgotten_reload_paths
            .lock()
            .await
            .extend(paths.iter().cloned());
        self.pending_config_reloads
            .lock()
            .await
            .retain(|instance_id| !instance_ids.contains(instance_id));
        self.watchers
            .lock()
            .await
            .retain(|path, _| !paths.contains(path));
    }

    pub async fn apply_config(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
    ) -> Result<()> {
        self.apply_config_for_instance(path, event_tx, verbose, None, false)
            .await
    }

    async fn apply_config_for_instance(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        expected_instance: Option<ProjectInstanceId>,
        reject_forgotten: bool,
    ) -> Result<()> {
        self.apply_config_for_instance_with_options(
            path,
            event_tx,
            verbose,
            expected_instance,
            reject_forgotten,
            ConfigApplyOptions::foreground(true, None),
        )
        .await
    }

    async fn apply_config_for_instance_with_options(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        expected_instance: Option<ProjectInstanceId>,
        reject_forgotten: bool,
        options: ConfigApplyOptions<'_>,
    ) -> Result<()> {
        if let Some(instance_id) = expected_instance {
            self.ensure_project_verified(instance_id).await?;
        }
        let (path, transition_lock) = self.transition_lock_for_path(&path).await;
        let _transition_guard = transition_lock.lock().await;
        let _runtime_projection_guard = self.runtime_projection_lock.read().await;
        if reject_forgotten && self.forgotten_reload_paths.lock().await.contains(&path) {
            return Ok(());
        }
        self.apply_config_locked(
            path,
            event_tx,
            verbose,
            expected_instance.map(ConfigIdentityExpectation::Existing),
            options,
        )
        .await
        .map(|_| ())
    }

    async fn discover_config_project(&self, path: PathBuf) -> Result<ProjectDiscovery> {
        let permit = self.acquire_config_discovery_slot().await?;
        // Cancellation of an admission request must not release the capacity
        // of native discovery that is still running on the blocking pool.
        tokio::spawn(async move {
            let _permit = permit;
            Registry::discover(path).await.map_err(anyhow::Error::from)
        })
        .await?
    }

    /// Rebase a prepared project without replacing changes another project
    /// committed while preparation was pending. A changed project generation or
    /// domain allocation invalidates the preparation instead of silently using
    /// runtime bindings derived from a different configuration.
    #[allow(clippy::too_many_arguments)]
    fn rebase_prepared_config_catalog(
        original: &Registry,
        prepared: &Registry,
        current: &Registry,
        discovery: ProjectDiscovery,
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        prepared_domain_slug: Option<&str>,
        advertised_https_port: Option<u16>,
        agent_conversation: Option<&AgentConversationKey>,
        preserve_configuration_projection: bool,
    ) -> Result<Registry> {
        anyhow::ensure!(
            original.configuration_revision(instance_id)
                == current.configuration_revision(instance_id),
            "project configuration changed while preparing instance {instance_id}; retry the transition"
        );
        let mut candidate = current.clone();
        // Non-Git identity is allocated when first discovered. Rebuilding the
        // candidate must keep that allocation rather than invent another ID.
        if !original.instances.contains_key(&instance_id)
            && matches!(discovery, ProjectDiscovery::NonGit { .. })
        {
            anyhow::ensure!(
                !candidate.instances.values().any(|record| {
                    record.current_path.as_deref() == Some(discovery.project_root())
                }),
                "project path acquired another identity while preparing configuration"
            );
            let mut record = prepared.instances[&instance_id].clone();
            record.configuration_revision = 0;
            record.domain_claims.clear();
            let project = prepared.projects[&record.project_id].clone();
            candidate.projects.insert(project.id, project);
            candidate.instances.insert(instance_id, record);
        }
        let is_linked_worktree = discovery.is_linked_worktree();
        let registered = if original.instances.contains_key(&instance_id) {
            candidate.refresh_project_at_known_locator(
                instance_id,
                discovery,
                Some(config.project.name.clone()),
            )?
        } else {
            candidate.register_project(discovery, Some(config.project.name.clone()))?
        };
        anyhow::ensure!(
            registered == instance_id,
            "project identity changed at configuration publication"
        );
        if let Some(conversation) = agent_conversation {
            candidate.bind_agent_conversation(conversation.clone(), instance_id)?;
        }
        let domain_slug =
            candidate.ensure_worktree_domain_slug(instance_id, is_linked_worktree, None)?;
        anyhow::ensure!(
            domain_slug.as_deref() == prepared_domain_slug,
            "project domain allocation changed while preparing configuration; retry the transition"
        );
        let claims = Self::build_domain_claims(instance_id, config, domain_slug.as_deref())?;
        let published = match advertised_https_port {
            Some(port) => {
                Self::build_published_service_admissions(instance_id, config, &claims, port)?
            }
            None => Vec::new(),
        };
        if !preserve_configuration_projection
            || !candidate.configuration_projection_matches(
                instance_id,
                claims.clone(),
                published.clone(),
            )?
        {
            candidate.replace_configuration_projection(instance_id, claims, published)?;
        }
        anyhow::ensure!(
            candidate.configuration_revision(instance_id)
                == prepared.configuration_revision(instance_id),
            "project configuration generation changed at publication"
        );
        Ok(candidate)
    }

    async fn apply_config_locked(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        expected_instance: Option<ConfigIdentityExpectation>,
        options: ConfigApplyOptions<'_>,
    ) -> Result<ConfigApplyOutcome> {
        let ConfigApplyOptions {
            start_services,
            service_activation,
            service_readiness_timeout,
            share_service_readiness_budget,
            agent_conversation,
            preserve_projection_for_config,
            publisher_cold_admission,
        } = options;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_publisher_cold_admission_current(publisher_cold_admission)?;
        let discovery_before_config = self
            .await_publisher_cold_admission(
                publisher_cold_admission,
                self.discover_config_project(path.clone()),
            )
            .await??;
        let physical_identity_before_config =
            ConfigPhysicalIdentity::from_discovery(&discovery_before_config);
        if let Some(expected_initial) =
            expected_instance.and_then(ConfigIdentityExpectation::initial_physical_identity)
        {
            anyhow::ensure!(
                physical_identity_before_config == expected_initial,
                "project identity changed before initial config loading"
            );
        }
        if let Some(tx) = &event_tx {
            let _ = tx
                .send(BootEvent::StepStarted {
                    id: "config".to_string(),
                    description: "Loading configuration".to_string(),
                })
                .await;
        }

        #[cfg(test)]
        if publisher_cold_admission.is_some() {
            self.test_hooks.inc(TestCounter::PublisherPrevalidationWork);
        }
        let (mut config, dot_env_vars) = self
            .await_publisher_cold_admission(
                publisher_cold_admission,
                self.load_managed_config(&path),
            )
            .await??;

        // Apply plugins to configuration
        // Plugin discovery and application failures are logged but do not fail startup
        // The returned guards keep plugin-allocated ports reserved until services bind
        self.ensure_publisher_cold_admission_current(publisher_cold_admission)?;
        let mut plugin_port_guards =
            match plugins::apply_plugins_to_config(&mut config, &path, &self.port_allocator) {
                Ok(guards) => guards,
                Err(e) => {
                    warn!("Plugin processing failed: {}", e);
                    Vec::new()
                }
            };
        self.ensure_publisher_cold_admission_current(publisher_cold_admission)?;

        // Release plugin guard listeners so services can bind to their allocated ports.
        // Guards still track ports as pending until they drop at end of scope.
        for guard in &mut plugin_port_guards {
            guard.release_listener();
        }
        let preserve_configuration_projection = preserve_projection_for_config
            .is_some_and(|admitted_config| admitted_config == &config);

        // Validate the complete post-plugin configuration before publishing
        // identity or domain ownership.
        ConfigLoader::validate_service_names(&config)?;
        let sorted_services = ConfigLoader::resolve_startup_order(&config)?
            .into_iter()
            .filter(|service_name| !config.services[service_name].is_published())
            .collect::<Vec<_>>();
        ConfigLoader::validate_listener_declarations(&config)?;
        crate::generated_files::validate_declarations(&config)?;
        for (service_name, service_config) in &config.services {
            let (effective_env, _) =
                Self::effective_service_env(&config, &dot_env_vars, service_config, None);
            ConfigLoader::validate_env_references(&effective_env, &config, service_name)
                .with_context(|| {
                    format!("service `{service_name}` contains an invalid environment reference")
                })?;
        }
        let service_stop_suppressions = self
            .await_publisher_cold_admission(
                publisher_cold_admission,
                self.service_stop_suppressions.lock(),
            )
            .await?
            .clone();
        let advertised_https_port = if config.services.values().any(ServiceConfig::is_published) {
            Some(
                self.await_publisher_cold_admission(
                    publisher_cold_admission,
                    self.proxy_ports.lock(),
                )
                .await?
                .1
                .context("published services require an advertised HTTPS proxy listener")?,
            )
        } else {
            None
        };
        #[cfg(test)]
        self.await_publisher_cold_admission(
            publisher_cold_admission,
            self.wait_at_hook(HookPoint::ConfigPublication),
        )
        .await?;
        // Discovery and project preparation may wait on this checkout. They do
        // not own the shared publication boundary; another project can finish
        // its configuration while this one is still being inspected.
        let mut lifecycle_publication_guard = None;
        let discovery = self
            .await_publisher_cold_admission(
                publisher_cold_admission,
                self.discover_config_project(path.clone()),
            )
            .await??;
        let physical_identity_at_publication = ConfigPhysicalIdentity::from_discovery(&discovery);
        anyhow::ensure!(
            physical_identity_at_publication == physical_identity_before_config,
            "project identity changed while loading configuration"
        );
        let initial_registration =
            expected_instance.is_some_and(ConfigIdentityExpectation::is_initial);
        let (
            commit_result,
            instance_id,
            removed_service_names,
            published_domain_index,
            published_service_list_changed,
            mut reusable_service_envs,
            stopped_service_projections,
            mut prepared_generated_files,
            pending_initial,
            trusted_launch_path,
            service_activation,
            mut publisher_preparation,
        ) = {
            let is_linked_worktree = discovery.is_linked_worktree();
            let catalog_base = self
                .await_publisher_cold_admission(publisher_cold_admission, self.registry.lock())
                .await?
                .clone();
            // Registration also checks historical locator conflicts. Keep its
            // native filesystem work off both the executor and shared locks.
            let mut candidate = catalog_base.clone();
            let registration_discovery = discovery.clone();
            let display_name = config.project.name.clone();
            let known_instance = expected_instance
                .filter(|expectation| expectation.requires_existing_catalog())
                .and_then(ConfigIdentityExpectation::expected_instance_id);
            let permit = self
                .await_publisher_cold_admission(
                    publisher_cold_admission,
                    self.acquire_config_discovery_slot(),
                )
                .await??;
            let registration = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let instance_id = if let Some(instance_id) = known_instance {
                    candidate.refresh_project_at_known_locator(
                        instance_id,
                        registration_discovery,
                        Some(display_name),
                    )?
                } else {
                    candidate.register_project(registration_discovery, Some(display_name))?
                };
                Ok::<_, anyhow::Error>((candidate, instance_id))
            });
            let (mut candidate, instance_id) = self
                .await_publisher_cold_admission(publisher_cold_admission, registration)
                .await???;
            let previous_published_projection =
                Self::admitted_published_service_projection(&catalog_base, instance_id);
            let previous_display_name = catalog_base
                .instances
                .get(&instance_id)
                .and_then(|record| record.display_name.clone());
            let candidate_display_name = candidate
                .instances
                .get(&instance_id)
                .and_then(|record| record.display_name.clone());
            if let Some(agent_conversation) = agent_conversation {
                candidate
                    .bind_agent_conversation(agent_conversation.clone(), instance_id)
                    .context(
                        "ambient agent conversation is already bound to another project instance",
                    )?;
            }
            let domain_slug =
                candidate.ensure_worktree_domain_slug(instance_id, is_linked_worktree, None)?;
            if config
                .worktrees
                .as_ref()
                .and_then(|worktrees| worktrees.domain.as_ref())
                .is_some()
            {
                warn!(
                    "project `{}` uses deprecated `[worktrees].domain`; locald now preserves its automatically allocated worktree domain",
                    config.project.name
                );
            }
            let service_activation = service_activation
                .map(|selected| Self::service_activation_closure(instance_id, &config, selected))
                .transpose()?;
            let desired_service_names = config
                .services
                .iter()
                .filter(|(_, service_config)| !service_config.is_published())
                .map(|(service_name, _)| Self::service_key(instance_id, service_name.clone()))
                .collect::<HashSet<_>>();
            let trusted_launch_path = self
                .await_publisher_cold_admission(
                    publisher_cold_admission,
                    self.trusted_launch_path_if_present(instance_id),
                )
                .await??;
            let mut generated_start_candidates = Vec::new();
            if start_services {
                for (service_name, service_config) in &config.services {
                    if service_config.is_published() {
                        continue;
                    }
                    let key = Self::service_key(instance_id, service_name.clone());
                    let remains_stopped = service_stop_suppressions.contains(&key)
                        && !service_activation
                            .as_ref()
                            .is_some_and(|activated| activated.contains(&key));
                    if remains_stopped {
                        continue;
                    }
                    let (effective_env, _) = Self::effective_service_env(
                        &config,
                        &dot_env_vars,
                        service_config,
                        trusted_launch_path.as_deref(),
                    );
                    Self::ensure_host_launch_context(
                        &config.project.name,
                        service_name,
                        service_config,
                        &effective_env,
                    )?;
                    generated_start_candidates.push((key, service_name.clone()));
                }
            }
            if let Some(expectation) = expected_instance {
                if expectation.requires_existing_catalog() {
                    let expected_instance = expectation
                        .expected_instance_id()
                        .expect("existing config expectation has an instance ID");
                    anyhow::ensure!(
                        catalog_base.instances.contains_key(&expected_instance),
                        "project instance {expected_instance} is no longer catalogued"
                    );
                }
                if let Some(expected_instance) = expectation.expected_instance_id() {
                    anyhow::ensure!(
                        instance_id == expected_instance,
                        "project identity changed while applying config: expected {expected_instance}, discovered {instance_id}"
                    );
                }
            }
            let pending_initial = if initial_registration {
                let inserted = self
                    .pending_initial_availability
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(instance_id);
                anyhow::ensure!(
                    inserted,
                    "initial availability publication is already pending for project instance {instance_id}"
                );
                Some(PendingInitialAvailabilityGuard {
                    instance_id,
                    pending: Arc::clone(&self.pending_initial_availability),
                })
            } else {
                None
            };
            let claims = Self::build_domain_claims(instance_id, &config, domain_slug.as_deref())?;
            let mut published_admissions = match advertised_https_port {
                Some(port) => {
                    Self::build_published_service_admissions(instance_id, &config, &claims, port)?
                }
                None => Vec::new(),
            };
            published_admissions.sort_by(|left, right| left.service_name.cmp(&right.service_name));
            let has_published_projection =
                !previous_published_projection.is_empty() || !published_admissions.is_empty();
            let published_service_list_changed = previous_published_projection
                != published_admissions
                || (has_published_projection && previous_display_name != candidate_display_name);
            if !preserve_configuration_projection
                || !candidate.configuration_projection_matches(
                    instance_id,
                    claims.clone(),
                    published_admissions.clone(),
                )?
            {
                candidate.replace_configuration_projection(
                    instance_id,
                    claims,
                    published_admissions,
                )?;
            }
            let mut publisher_preparation = if let Some(admission) = publisher_cold_admission {
                if admission.key.instance() != instance_id {
                    return Err(anyhow::Error::new(publisher_protocol::ProtocolError::new(
                        publisher_protocol::StableErrorCode::ProjectInstanceMismatch,
                        "the validated catalog candidate belongs to a different project instance",
                        Some("resolve the project through locald again before retrying".to_owned()),
                    )));
                }
                let declaration = match candidate
                    .published_declaration_by_key(admission.key)
                    .cloned()
                {
                    Some(declaration) => declaration,
                    None => {
                        let service_exists = config.services.keys().any(|service_name| {
                            service_name.as_str() == admission.key.name().as_str()
                        });
                        let (code, message, action) = if service_exists {
                            (
                                publisher_protocol::StableErrorCode::ServiceNotPublished,
                                format!(
                                    "service `{}` is managed by locald but has no published declaration",
                                    admission.key.name()
                                ),
                                Some(
                                    "mark the service as published in locald.toml, then retry"
                                        .to_owned(),
                                ),
                            )
                        } else {
                            (
                                publisher_protocol::StableErrorCode::ServiceNotFound,
                                format!(
                                    "service `{}` does not exist in the validated project configuration",
                                    admission.key.name()
                                ),
                                Some(
                                    "use an exact service name from the project's locald.toml"
                                        .to_owned(),
                                ),
                            )
                        };
                        return Err(anyhow::Error::new(publisher_protocol::ProtocolError::new(
                            code, message, action,
                        )));
                    }
                };
                if !self
                    .publisher_begin_operations
                    .mark_validated(admission.key, admission.operation_id)
                {
                    return Err(anyhow::Error::new(publisher_protocol::ProtocolError::new(
                        publisher_protocol::StableErrorCode::OperationCanceled,
                        "publisher preparation is no longer current after declaration validation",
                        None,
                    )));
                }
                let preparation = self
                    .publisher_authority
                    .reserve_candidate_acquisition(
                        admission.deadline,
                        declaration,
                        admission.principal.clone(),
                        admission.replacement,
                    )
                    .await
                    .map_err(anyhow::Error::new)?;
                let waiter = match &preparation {
                    PublisherCandidateAcquisitionPreparation::Required(permit) => {
                        permit.completion_waiter()
                    }
                    PublisherCandidateAcquisitionPreparation::Joined(waiter) => waiter.clone(),
                };
                self.monitor_publisher_candidate_preparation(
                    admission.key.clone(),
                    admission.operation_id,
                    waiter,
                );
                Some(preparation)
            } else {
                None
            };

            if publisher_preparation.as_ref().is_some_and(|preparation| {
                matches!(
                    preparation,
                    PublisherCandidateAcquisitionPreparation::Joined(_)
                )
            }) {
                return Ok(ConfigApplyOutcome {
                    instance_id,
                    pending_initial,
                    publisher_preparation,
                });
            }

            let post_reservation = Box::pin(async {
            #[cfg(test)]
            if publisher_preparation.is_some() {
                self.await_publisher_candidate_convergence(
                    publisher_cold_admission,
                    &mut publisher_preparation,
                    self.wait_at_hook(HookPoint::PublisherCandidateConvergence),
                )
                .await?;
            }
            let candidate_domain_index = Arc::new(candidate.domain_index().clone());

            // Publish declared generated-source paths to the existing project
            // watcher before source preparation can reject this transition.
            // Correcting a malformed or newly created nested source must be
            // enough to retry convergence without another locald.toml edit.
            self.await_publisher_candidate_convergence(
                publisher_cold_admission,
                &mut publisher_preparation,
                self.update_generated_source_watches(instance_id, &path, &config),
            )
            .await?;

            if start_services {
                // Explicit start must recover restored retained projections before
                // preflight, independently of asynchronous watcher delivery. Finish
                // this cleanup without cancellation so failed ownership records
                // are returned to the deferred queue before checking admission again.
                self.retry_deferred_generated_file_cleanups_for_instance(instance_id)
                    .await;
                self.ensure_publisher_candidate_convergence_current(
                    publisher_cold_admission,
                    publisher_preparation.as_ref(),
                )?;
            }

            let mut prepared_start_generated_files = HashMap::new();
            for (key, service_name) in generated_start_candidates {
                let service_config = config
                    .services
                    .get(&service_name)
                    .expect("generated start candidate belongs to the loaded config");
                let allowed_existing = self
                    .services
                    .lock()
                    .await
                    .get(&key)
                    .and_then(|service| service.generated_files.clone());
                if let Some(prepared) = self
                    .await_publisher_candidate_convergence(
                        publisher_cold_admission,
                        &mut publisher_preparation,
                        async {
                            crate::generated_files::prepare_for_materialization(
                                &self.availability_data_dir,
                                &path,
                                &key,
                                service_config,
                                allowed_existing.as_ref(),
                            )
                                .await
                                .with_context(|| {
                                    format!(
                                        "failed to prepare generated files for service `{service_name}` before the runtime transition"
                                    )
                                })
                        },
                    )
                    .await??
                {
                    prepared_start_generated_files.insert(key, prepared);
                }
            }

            // Keep the previous claim set published until every removed or
            // restart-required service has stopped. A failed stop retains both
            // ownership and the retryable service record.
            let ConfigTransitionPlan {
                removed_service_names,
                restart_service_names,
                reusable_service_envs,
                stopped_service_projections,
                prepared_generated_files: planned_generated_files,
            } = self
                .await_publisher_candidate_convergence(
                    publisher_cold_admission,
                    &mut publisher_preparation,
                    self.prepublication_stop_plan(
                        instance_id,
                        &config,
                        candidate_domain_index,
                        &dot_env_vars,
                        trusted_launch_path.as_deref(),
                        PrepublicationStopOptions {
                            sorted_services: &sorted_services,
                            desired_service_names: &desired_service_names,
                            readiness_probe_budget: service_readiness_timeout,
                            project_path: &path,
                        },
                    ),
                )
                .await??;
            // Every service that will start was validated before any healthy
            // dependent can be stopped. Active-controller planning may have
            // observed a newer source snapshot, so its preparation wins.
            prepared_start_generated_files.extend(planned_generated_files);
            let prepared_generated_files = prepared_start_generated_files;
            if start_services
                && expected_instance
                    .is_some_and(ConfigIdentityExpectation::requires_existing_catalog)
            {
                self.await_publisher_candidate_convergence(
                    publisher_cold_admission,
                    &mut publisher_preparation,
                    self.availability_authorizes_start(instance_id),
                )
                .await??;
            }
            for key in &removed_service_names {
                self.ensure_publisher_candidate_convergence_current(
                    publisher_cold_admission,
                    publisher_preparation.as_ref(),
                )?;
                info!(
                    "Service {} removed from config, stopping before domain publication...",
                    key.display_name(&config.project.name)
                );
                self.stop_service_instance_locked(key).await?;
                self.ensure_publisher_candidate_convergence_current(
                    publisher_cold_admission,
                    publisher_preparation.as_ref(),
                )?;
            }
            for key in &restart_service_names {
                self.ensure_publisher_candidate_convergence_current(
                    publisher_cold_admission,
                    publisher_preparation.as_ref(),
                )?;
                info!(
                    "Service {} changed, stopping before domain publication...",
                    key.display_name(&config.project.name)
                );
                self.stop_service_instance_locked(key).await?;
                self.ensure_publisher_candidate_convergence_current(
                    publisher_cold_admission,
                    publisher_preparation.as_ref(),
                )?;
            }

            // Preparation may have allowed another project to publish. Inspect
            // the checkout before entering the global transaction, then apply
            // this project's prepared change to the current complete catalog.
            let final_discovery = self
                .await_publisher_candidate_convergence(
                    publisher_cold_admission,
                    &mut publisher_preparation,
                    self.discover_config_project(path.clone()),
                )
                .await??;
            anyhow::ensure!(
                ConfigPhysicalIdentity::from_discovery(&final_discovery)
                    == physical_identity_before_config,
                "project identity changed while preparing configuration"
            );
            let (catalog_base, candidate) = loop {
                let current_catalog = self.registry.lock().await.clone();
                let original = catalog_base.clone();
                let prepared = candidate.clone();
                let current = current_catalog.clone();
                let discovery = final_discovery.clone();
                let config = config.clone();
                let domain_slug = domain_slug.clone();
                let conversation = agent_conversation.cloned();
                let permit = self
                    .await_publisher_candidate_convergence(
                        publisher_cold_admission,
                        &mut publisher_preparation,
                        self.acquire_config_discovery_slot(),
                    )
                    .await??;
                let rebase = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    Self::rebase_prepared_config_catalog(
                        &original, &prepared, &current, discovery, instance_id,
                        &config, domain_slug.as_deref(), advertised_https_port,
                        conversation.as_ref(), preserve_configuration_projection,
                    )
                });
                let rebased = self.await_publisher_candidate_convergence(
                    publisher_cold_admission, &mut publisher_preparation, rebase,
                ).await???;
                let guard = self.await_publisher_candidate_convergence(
                    publisher_cold_admission, &mut publisher_preparation,
                    self.lifecycle_publication_lock.lock(),
                ).await?;
                self.ensure_accepting_lifecycle_requests()?;
                self.ensure_lifecycle_publication_available()?;
                if *self.registry.lock().await != current_catalog {
                    drop(guard);
                    continue;
                }
                lifecycle_publication_guard = Some(guard);
                break (current_catalog, rebased);
            };
            if start_services
                && expected_instance.is_some_and(ConfigIdentityExpectation::requires_existing_catalog)
            {
                self.availability_authorizes_start_locked(instance_id).await?;
            }
            let (commit_result, published_domain_index) = if initial_registration {
                // A first registration must not leave a catalogued instance
                // without availability authority if the daemon exits before
                // the caller publishes its first demand. Establish an idle
                // availability record in the same replayable transaction as
                // the catalog and compatibility projection; the immediately
                // following lifecycle operation adds the caller's demand. A
                // deferred legacy project receives its already-planned policy,
                // live demands, and pause in this same transaction.
                let attachment_base = self.attachments.lock().await.snapshot();
                let target = CataloguedLifecycleTarget {
                    instance_id,
                    path: path.clone(),
                    catalog_base,
                    catalog_target: candidate,
                };
                let transaction = self
                    .await_publisher_candidate_convergence(
                        publisher_cold_admission,
                        &mut publisher_preparation,
                        self.prepare_project_lifecycle_transaction(
                            target,
                            &AvailabilityBatch::new(self.availability_now()),
                            attachment_base.clone(),
                            attachment_base,
                        ),
                    )
                    .await??;
                self.ensure_publisher_candidate_convergence_current(
                    publisher_cold_admission,
                    publisher_preparation.as_ref(),
                )?;
                // Once the journaled transition starts, it must finish or
                // roll back without task cancellation. A timeout observed
                // during this await fences authority completion below and any
                // successor remains ordered behind this path transition.
                self.create_and_apply_lifecycle_transaction_with_catalog_outcome_locked(
                    &transaction,
                )
                .await
                .into_parts()
            } else {
                self.ensure_publisher_candidate_convergence_current(
                    publisher_cold_admission,
                    publisher_preparation.as_ref(),
                )?;
                // Catalog/hosts publication is similarly indivisible once
                // entered; cancellation is checked again by the caller before
                // candidate authority can become an acquisition attempt.
                self.publish_catalog_transition_locked(catalog_base, candidate)
                    .await
                    .into_parts()
            };
            Ok::<_, anyhow::Error>((
                commit_result,
                instance_id,
                removed_service_names,
                published_domain_index,
                published_service_list_changed,
                reusable_service_envs,
                stopped_service_projections,
                prepared_generated_files,
                pending_initial,
                trusted_launch_path,
                service_activation,
            ))
            })
            .await;
            match post_reservation {
                Ok((
                    commit_result,
                    instance_id,
                    removed_service_names,
                    published_domain_index,
                    published_service_list_changed,
                    reusable_service_envs,
                    stopped_service_projections,
                    prepared_generated_files,
                    pending_initial,
                    trusted_launch_path,
                    service_activation,
                )) => (
                    commit_result,
                    instance_id,
                    removed_service_names,
                    published_domain_index,
                    published_service_list_changed,
                    reusable_service_envs,
                    stopped_service_projections,
                    prepared_generated_files,
                    pending_initial,
                    trusted_launch_path,
                    service_activation,
                    publisher_preparation,
                ),
                Err(error) => {
                    self.fail_publisher_candidate_after_config_error(
                        &mut publisher_preparation,
                        &error,
                    )
                    .await;
                    return Err(error);
                }
            }
        };

        // The catalog rename is the ownership commit point. Synchronize hosts
        // from that exact snapshot even when the parent-directory fsync reports
        // PublishedNotDurable, then surface the durability result. Removed
        // service records leave runtime state at the same publication point.
        if let Some(published_domain_index) = published_domain_index {
            let mut published_stopped_service_names = Vec::new();
            {
                let mut services = self.services.lock().await;
                for (key, resolved_env) in &reusable_service_envs {
                    if let Some(service) = services.get_mut(key) {
                        service.config = config.clone();
                        // Browser metadata follows the committed configuration
                        // without replacing its process or readiness contract.
                        if let Some(candidate) = config.services.get(key.name().as_str()) {
                            service.service_config.update_browser_destination(candidate);
                        }
                        service.path.clone_from(&path);
                        service.resolved_env.clone_from(resolved_env);
                        Self::advance_service_projection(service);
                    }
                }
                for (key, (service_config, resolved_env)) in &stopped_service_projections {
                    if let Some(service) = services
                        .get_mut(key)
                        .filter(|service| matches!(&service.runtime_state, ServiceRuntime::None))
                    {
                        service.config = config.clone();
                        service.service_config.clone_from(service_config);
                        service.path.clone_from(&path);
                        service.resolved_env = resolved_env.clone().unwrap_or_default();
                        service.health_status = HealthStatus::Unknown;
                        service.health_source = HealthSource::None;
                        service.warnings.clear();
                        Self::advance_service_projection(service);
                        published_stopped_service_names.push(key.clone());
                    }
                }
                for key in &removed_service_names {
                    services.remove(key);
                }
                self.domain_index.store(published_domain_index);
            }
            if !removed_service_names.is_empty() {
                let mut listener_runtimes = self.listener_runtimes.lock().await;
                for key in &removed_service_names {
                    listener_runtimes.remove(key);
                }
            }
            for key in &published_stopped_service_names {
                self.refresh_generated_file_cleanup_warning(key).await;
                self.broadcast_service_update(key).await;
            }
            if published_service_list_changed {
                let _ = self.event_sender.send(Event::ServiceListChanged);
            }
            if !removed_service_names.is_empty() {
                let removed_service_names = removed_service_names.iter().cloned().collect();
                self.clear_service_stop_suppressions_for(instance_id, &removed_service_names)
                    .await;
            }
            drop(lifecycle_publication_guard);
            self.persist_state().await;
        } else {
            drop(lifecycle_publication_guard);
        }
        if let Err(error) = commit_result {
            self.fail_publisher_candidate_after_config_error(&mut publisher_preparation, &error)
                .await;
            return Err(error);
        }

        // Runtime logs begin only after the project instance is resolved and
        // its ownership is published. Bind verbose boot output to that exact
        // instance so concurrent worktree starts cannot observe one another.
        let _log_guard = if verbose {
            event_tx
                .as_ref()
                .map(|tx| self.forward_boot_logs_for_instance(instance_id, tx.clone()))
        } else {
            None
        };

        if let Some(service_names) = &service_activation {
            self.clear_service_stop_suppressions_for(instance_id, service_names)
                .await;
        }

        if let Some(tx) = &event_tx {
            let _ = tx
                .send(BootEvent::StepFinished {
                    id: "config".to_string(),
                    result: Ok(()),
                })
                .await;
        }

        if !start_services {
            return Ok(ConfigApplyOutcome {
                instance_id,
                pending_initial,
                publisher_preparation,
            });
        }

        // Allocate bindings and publish every generated projection before any
        // candidate controller is created. This is the startup atomicity
        // boundary: a late collision or projection failure cannot leave an
        // earlier service process running against a partially published set.
        let mut staged_service_runtimes = HashMap::new();
        for service_name in &sorted_services {
            let key = Self::service_key(instance_id, service_name.clone());
            if self.service_stop_suppressions.lock().await.contains(&key)
                || reusable_service_envs.contains_key(&key)
            {
                continue;
            }
            let service_config = &config.services[service_name];
            let display_name = key.display_name(&config.project.name);
            let prepared = prepared_generated_files.remove(&key);
            match self
                .stage_service_runtime(
                    &path,
                    &key,
                    &display_name,
                    service_config,
                    &mut plugin_port_guards,
                    prepared,
                )
                .await
            {
                Ok(staged) => {
                    staged_service_runtimes.insert(key, staged);
                }
                Err(error) => {
                    if let Err(cleanup_error) = self
                        .cleanup_staged_service_runtimes(&staged_service_runtimes)
                        .await
                    {
                        return Err(error.context(format!(
                            "failed to roll back already-published generated-file projections: {cleanup_error:#}"
                        )));
                    }
                    return Err(error);
                }
            }
        }

        if let Err(error) = self
            .validate_staged_service_projections(&staged_service_runtimes)
            .await
        {
            if let Err(cleanup_error) = self
                .cleanup_staged_service_runtimes(&staged_service_runtimes)
                .await
            {
                return Err(error.context(format!(
                    "failed to roll back generated-file projections rejected at the controller-creation boundary: {cleanup_error:#}"
                )));
            }
            return Err(error);
        }

        // A valid managed configuration has reached runtime convergence. This
        // generation advances even when every controller is reusable, so late
        // readiness can be attributed to this exact attempt without treating
        // a configuration-loading failure as a runtime attempt.
        self.advance_availability_runtime_attempt_generation(instance_id);
        let service_readiness_deadline = share_service_readiness_budget
            .then(|| tokio::time::Instant::now() + service_readiness_timeout);

        let service_start_result: Result<()> = async {
        for service_name in sorted_services {
            anyhow::ensure!(
                self.path_matches_instance(&path, instance_id).await,
                "project identity changed before service runtime creation for instance {instance_id}"
            );
            self.availability_allows_inflight_transition(instance_id)
                .await?;
            let service_config = &config.services[&service_name];
            let key = Self::service_key(instance_id, service_name.clone());
            info!(
                "Service {}:{} config: {:?}",
                config.project.name, service_name, service_config
            );
            let name = key.display_name(&config.project.name);
            if self.service_stop_suppressions.lock().await.contains(&key) {
                info!("Service {name} remains stopped until an explicit lifecycle action");
                continue;
            }

            // A domain-only reload updates the shared claim snapshot and the
            // service's display configuration using the authoritative
            // prepublication reuse decision.
            if reusable_service_envs.remove(&key).is_some() {
                let reused_health = self
                    .services
                    .lock()
                    .await
                    .get(&key)
                    .map(|service| service.health_status);
                if let Some(health_status) = reused_health {
                    info!("Service {name} already has a matching owned runtime");
                    if let Some(tx) = &event_tx {
                        let _ = tx
                            .send(BootEvent::StepStarted {
                                id: name.clone(),
                                description: format!("Waiting for service {name}"),
                            })
                            .await;
                    }
                    match health_status {
                        HealthStatus::Healthy => {}
                        HealthStatus::Starting => {
                            let readiness_timeout = service_readiness_deadline.map_or(
                                service_readiness_timeout,
                                |deadline| {
                                    deadline.saturating_duration_since(tokio::time::Instant::now())
                                },
                            );
                            self.wait_for_health_with_timeout(
                                &name,
                                instance_id,
                                readiness_timeout,
                            )
                            .await?;
                        }
                        status @ (HealthStatus::Unknown | HealthStatus::Unhealthy) => {
                            anyhow::bail!(
                                "service `{name}` became {status} while reusing its owned runtime"
                            );
                        }
                    }
                    if let Some(tx) = &event_tx {
                        let _ = tx
                            .send(BootEvent::StepFinished {
                                id: name.clone(),
                                result: Ok(()),
                            })
                            .await;
                    }
                    self.broadcast_service_update(&key).await;
                    continue;
                }
            }

            let (combined_env, injected_database) = Self::effective_service_env(
                &config,
                &dot_env_vars,
                service_config,
                trusted_launch_path.as_deref(),
            );
            if let Some(dependency) = injected_database {
                info!(
                    "Auto-injected DATABASE_URL for {name} from Postgres dependency {dependency}"
                );
            }

            let has_controller = {
                let services = self.services.lock().await;
                services.get(&key).is_some_and(|service| {
                    matches!(&service.runtime_state, ServiceRuntime::Controller(_))
                })
            };
            anyhow::ensure!(
                !has_controller,
                "service `{name}` changed after prepublication transition planning"
            );

            let staged = staged_service_runtimes
                .remove(&key)
                .with_context(|| format!("service `{name}` has no staged runtime resources"))?;
            let port = staged.port;
            let mut port_guard = staged.port_guard;
            let listener_runtime = staged.listener_runtime;
            let readiness = staged.readiness;
            let mut generated_files = staged.generated_files;
            let resolved_env = self
                .resolve_env_with_candidate_bindings(
                    &combined_env,
                    &config,
                    instance_id,
                    &name,
                    &listener_runtime.bindings,
                    generated_files.as_ref(),
                )
                .await;
            let resolved_env = match resolved_env {
                Ok(resolved) => resolved,
                Err(error) => {
                    if let Some(generated_files) = &generated_files {
                        if let Err(cleanup_error) = self
                            .cleanup_generated_files_or_defer(&key, generated_files)
                            .await
                        {
                            return Err(error.context(format!(
                                "generated-file cleanup was deferred after environment resolution failed: {cleanup_error:#}"
                            )));
                        }
                    }
                    return Err(error);
                }
            };

            info!(
                "Starting service {name} with primary port {:?} and {} named listeners",
                port,
                listener_runtime.bindings.listeners().len()
            );

            if let Some(tx) = &event_tx {
                let _ = tx
                    .send(BootEvent::StepStarted {
                        id: name.clone(),
                        description: format!("Starting service {}", name),
                    })
                    .await;
            }

            let mut handled = false;
            for factory in &self.factories {
                if factory.can_handle(service_config) {
                    if let Err(error) = self
                        .validate_service_projections_before_controller(
                            &key,
                            generated_files.as_ref(),
                        )
                        .await
                    {
                        if let Some(generated_files) = &generated_files
                            && let Err(cleanup_error) = self
                                .cleanup_generated_files_or_defer(&key, generated_files)
                                .await
                        {
                            return Err(error.context(format!(
                                "generated-file cleanup was deferred after final controller-boundary validation failed: {cleanup_error:#}"
                            )));
                        }
                        return Err(error);
                    }
                    info!("Using factory for service {}", name);
                    let ctx = ServiceContext {
                        key: key.clone(),
                        project_root: path.clone(),
                        bindings: listener_runtime.bindings.clone(),
                        env: resolved_env.clone(),
                    };

                    let controller = factory.create(name.clone(), service_config, &ctx);
                    let controller_generation = self
                        .next_controller_generation
                        .fetch_add(1, AtomicOrdering::Relaxed);

                    // Hook up logs immediately so we catch build logs
                    let manager = self.clone();
                    let controller_logs = {
                        let c = controller.lock().await;
                        let state = c.read_state().await;
                        let pid = c.owned_process_id().or_else(|| {
                            (state.status == ServiceState::Running)
                                .then_some(state.pid)
                                .flatten()
                        });
                        let snapshot = PersistedServiceState {
                            service_key: Some(key.clone()),
                            name: name.clone(),
                            config: config.clone(),
                            path: path.clone(),
                            pid,
                            process_identity: pid.and_then(|_| c.process_identity()),
                            container_id: c.get_metadata("container_id"),
                            port: state.port,
                            status: state.status,
                            health_status: HealthStatus::Starting,
                            health_source: HealthSource::None,
                        };
                        self.runtime_recovery_snapshots
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(key.clone(), (controller_generation, snapshot));
                        c.logs().await
                    };
                    // Insert into map immediately so status is visible
                    {
                        self.listener_runtimes
                            .lock()
                            .await
                            .insert(key.clone(), listener_runtime);
                        let mut services = self.services.lock().await;
                        services.insert(
                            key.clone(),
                            Service {
                                instance_id,
                                controller_generation,
                                projection_generation: 1,
                                config: config.clone(),
                                service_config: service_config.clone(),
                                resolved_env: resolved_env.clone(),
                                runtime_state: ServiceRuntime::Controller(controller.clone()),
                                sticky_port: port,
                                pending_port_guard: port_guard.take(),
                                generated_files: generated_files.take(),
                                path: path.clone(),
                                health_status: HealthStatus::Starting,
                                health_source: HealthSource::None,
                                warnings: Vec::new(),
                            },
                        );
                    }
                    let log_key = key.clone();
                    tokio::spawn(async move {
                        let mut logs = controller_logs;
                        while let Some(entry) = logs.next().await {
                            manager
                                .broadcast_log(log_key.clone(), controller_generation, entry)
                                .await;
                        }
                    });

                    self.broadcast_service_update(&key).await;

                    let prepare_result = {
                        let mut c = controller.lock().await;
                        c.prepare().await.context("Failed to prepare service")
                    };
                    if let Err(prepare_error) = prepare_result {
                        let cleanup = self.stop_service_instance_locked(&key).await;
                        return match cleanup {
                            Ok(()) => Err(prepare_error),
                            Err(cleanup_error) => Err(prepare_error.context(format!(
                                "failed to stop service `{name}` after preparation failed: {cleanup_error:#}"
                            ))),
                        };
                        // Broadcast update after prepare (state might be Building)
                    }
                    self.broadcast_service_update(&key).await;

                    let generated_files = self
                        .services
                        .lock()
                        .await
                        .get(&key)
                        .expect("service was published with its controller")
                        .generated_files
                        .clone();
                    let start_authorization = async {
                        self.availability_authorizes_start(instance_id).await?;
                        anyhow::ensure!(
                            self.path_matches_instance(&path, instance_id).await,
                            "project identity changed while preparing service `{name}` for instance {instance_id}"
                        );
                        if let Some(generated_files) = &generated_files {
                            anyhow::ensure!(
                                generated_files.projections_match().await,
                                "generated-file projection changed during preparation before process start for service `{name}`"
                            );
                        }
                        Ok::<(), anyhow::Error>(())
                    }
                    .await;
                    if let Err(superseded) = start_authorization {
                        let cleanup = self.stop_service_instance_locked(&key).await;
                        if let Err(cleanup_error) = cleanup {
                            return Err(superseded.context(format!(
                                "failed to stop service `{name}` after its prepared start was no longer authorized: {cleanup_error:#}"
                            )));
                        }
                        return Err(superseded);
                    }

                    // Keep every socket reserved through potentially long
                    // preparation work. Release them only when the controller
                    // is about to bind, while retaining allocator ownership
                    // until the service stops.
                    {
                        let mut services = self.services.lock().await;
                        if let Some(guard) = services
                            .get_mut(&key)
                            .expect("service was published with its controller")
                            .pending_port_guard
                            .as_mut()
                        {
                            guard.release_listener();
                        }
                    }
                    for guard in &mut self
                        .listener_runtimes
                        .lock()
                        .await
                        .get_mut(&key)
                        .expect("listener runtime was published with its controller")
                        .guards
                    {
                        guard.release_listener();
                    }

                    let start_result = {
                        let mut c = controller.lock().await;
                        // Listener release and controller acquisition can wait
                        // after preparation authorization. Recheck project
                        // identity and Pause as well as generated projections
                        // with the controller held, directly at start.
                        let final_authorization = async {
                            anyhow::ensure!(
                                self.path_matches_instance(&path, instance_id).await,
                                "project identity changed at process start for service `{name}`"
                            );
                            self.availability_authorizes_start(instance_id).await
                        }.await;
                        if let Err(error) = final_authorization {
                            drop(c);
                            let cleanup = self.stop_service_instance_locked(&key).await;
                            return match cleanup {
                                Ok(()) => Err(error),
                                Err(cleanup_error) => Err(error.context(format!(
                                    "failed to stop service `{name}` after final start authorization failed: {cleanup_error:#}"
                                ))),
                            };
                        }
                        if let Some(generated_files) = &generated_files {
                            if !generated_files.projections_match().await {
                                drop(c);
                                let error = anyhow::anyhow!(
                                    "generated-file projection changed after listener release before process start for service `{name}`"
                                );
                                let cleanup = self.stop_service_instance_locked(&key).await;
                                return match cleanup {
                                    Ok(()) => Err(error),
                                    Err(cleanup_error) => Err(error.context(format!(
                                        "failed to stop service `{name}` after final projection validation failed: {cleanup_error:#}"
                                    ))),
                                };
                            }
                        }
                        c.start().await.context("Failed to start service")
                    };
                    if let Err(start_error) = start_result {
                        if let Err(persistence_error) = self
                            .persist_state_for_instance_checked(Some(instance_id)).await
                        {
                            let rollback_result =
                                self.stop_service_instance_runtime_locked(&key).await;
                            let retry_persistence_result = self
                                .persist_state_for_instance_checked(Some(instance_id)).await;
                            self.broadcast_service_update(&key).await;

                            let recovery = match (rollback_result, retry_persistence_result) {
                                (Ok(()), Ok(())) => format!(
                                    "failed to persist retained ownership after service `{name}` start failure: {persistence_error:#}; the retained controller was stopped and the cleaned state was persisted"
                                ),
                                (Ok(()), Err(retry_persistence_error)) => format!(
                                    "failed to persist retained ownership after service `{name}` start failure: {persistence_error:#}; the retained controller was stopped, but persisting the cleaned state also failed: {retry_persistence_error:#}"
                                ),
                                (Err(rollback_error), Ok(())) => format!(
                                    "failed to persist retained ownership after service `{name}` start failure: {persistence_error:#}; rollback stop failed: {rollback_error:#}; the still-retained ownership was persisted on retry"
                                ),
                                (Err(rollback_error), Err(retry_persistence_error)) => format!(
                                    "failed to persist retained ownership after service `{name}` start failure: {persistence_error:#}; rollback stop failed: {rollback_error:#}; persisting the still-retained ownership also failed: {retry_persistence_error:#}"
                                ),
                            };
                            return Err(start_error.context(recovery));
                        }
                        return Err(start_error);
                    }

                    let state = controller.lock().await.read_state().await;

                    // Keep the allocator-selected endpoint authoritative for
                    // readiness and sticky reuse.
                    {
                        let mut services = self.services.lock().await;
                        if let Some(service) = services.get_mut(&key) {
                            service.sticky_port = port;
                        }
                    }

                    // A successful spawn is a crash-recovery boundary. Publish
                    // its controller-owned process identity before readiness
                    // can block or a later service can start. If publication
                    // fails, synchronously stop this controller so locald never
                    // leaves behind a child that the next daemon cannot own.
                    if let Err(persistence_error) = self
                        .persist_state_for_instance_checked(Some(instance_id)).await
                    {
                        let rollback_result = self.stop_service_instance_runtime_locked(&key).await;
                        self.persist_state().await;
                        self.broadcast_service_update(&key).await;

                        if let Err(rollback_error) = rollback_result {
                            anyhow::bail!(
                                "failed to persist ownership for started service `{name}`: {persistence_error:#}; rollback stop also failed: {rollback_error:#}"
                            );
                        }
                        return Err(persistence_error).with_context(|| {
                            format!(
                                "failed to persist ownership for started service `{name}`; the service was stopped"
                            )
                        });
                    }

                    self.broadcast_service_update(&key).await;

                    self.health_monitor.spawn_check(
                        key.clone(),
                        name.clone(),
                        controller_generation,
                        readiness.clone(),
                        port,
                        state.pid,
                        None,
                        Some(path.clone()),
                    );

                    handled = true;
                    break;
                }
            }

            if !handled {
                if let Some(generated_files) = &generated_files {
                    if let Err(cleanup_error) = self
                        .cleanup_generated_files_or_defer(&key, generated_files)
                        .await
                    {
                        anyhow::bail!(
                            "No factory found for service {name}; generated-file cleanup was deferred: {cleanup_error:#}"
                        );
                    }
                }
                anyhow::bail!("No factory found for service {name}");
            }

            // Wait for health before starting next service (which might depend on this one)
            info!("Waiting for service {} to be ready...", name);
            let readiness_timeout = service_readiness_deadline
                .map_or(service_readiness_timeout, |deadline| {
                    deadline.saturating_duration_since(tokio::time::Instant::now())
                });
            if let Err(e) = self
                .wait_for_health_with_timeout(&name, instance_id, readiness_timeout)
                .await
            {
                error!("Dependency failed: {}", e);
                return Err(e);
            }

            if let Some(tx) = &event_tx {
                let _ = tx
                    .send(BootEvent::StepFinished {
                        id: name.clone(),
                        result: Ok(()),
                    })
                    .await;
            }
        }
        Ok(())
        }
        .await;
        if let Err(error) = service_start_result {
            if let Err(cleanup_error) = self
                .cleanup_staged_service_runtimes(&staged_service_runtimes)
                .await
            {
                return Err(error.context(format!(
                    "failed to roll back unconsumed generated-file projections: {cleanup_error:#}"
                )));
            }
            return Err(error);
        }
        debug_assert!(staged_service_runtimes.is_empty());

        self.refresh_generated_source_watches(instance_id, &path, &config, false)
            .await;
        self.persist_state().await;
        if !self.loaded_generated_sources_match(instance_id).await {
            info!(
                "Generated-file source changed while applying config for {}; queuing reload",
                path.display()
            );
            self.queue_config_reload(&path).await;
        }
        Ok(ConfigApplyOutcome {
            instance_id,
            pending_initial,
            publisher_preparation,
        })
    }

    /// Stops a specific service by name.
    ///
    /// This method:
    /// 1. Identifies the runtime type (Process, Container, Postgres).
    /// 2. Sends the configured stop signal (default: SIGTERM).
    /// 3. Cleans up associated resources (containers, PTYs).
    /// 4. Persists the new state.
    ///
    /// # Errors
    ///
    /// Returns an error if the service state cannot be persisted, though
    /// cleanup errors are generally logged as warnings rather than returned.
    pub async fn stop(&self, name: &str) -> Result<()> {
        self.stop_selected_service(None, name).await
    }

    pub(crate) async fn stop_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<()> {
        self.stop_selected_service(Some(instance_id), name).await
    }

    async fn stop_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        loop {
            let Some(key) = self.resolve_selected_service_key(instance_id, name).await? else {
                self.reject_published_service_operation(instance_id, name, "stop")
                    .await?;
                return Ok(());
            };
            let instance_id = key.instance();
            let coordinator = self.availability_coordinator(instance_id).await;
            let _availability_guard = coordinator.runtime.lock().await;
            let Some((path, _transition_guard, _runtime_projection_guard)) =
                self.lock_service_runtime_transition(&key).await
            else {
                return Ok(());
            };
            if self.get_service_path_by_key(&key).await.is_none() {
                continue;
            }
            self.ensure_accepting_lifecycle_requests()?;
            self.stop_service_locked(&key, &path).await?;
            self.service_stop_suppressions.lock().await.insert(key);
            return Ok(());
        }
    }

    /// Starts one explicitly selected service while preserving independent
    /// service-stop overrides in the same project.
    pub async fn start_service(&self, name: &str) -> Result<()> {
        self.start_selected_service(None, name).await
    }

    pub(crate) async fn start_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<()> {
        self.start_selected_service(Some(instance_id), name).await
    }

    async fn start_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        self.run_admitted_availability_transition(|| self.start_service_admitted(instance_id, name))
            .await
    }

    async fn start_service_admitted(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        loop {
            let Some(key) = self.resolve_selected_service_key(instance_id, name).await? else {
                self.reject_published_service_operation(instance_id, name, "start")
                    .await?;
                return Err(ServiceNotFoundError.into());
            };
            let instance_id = key.instance();
            let coordinator = self.availability_coordinator(instance_id).await;
            let _availability_guard = coordinator.runtime.lock().await;
            let Some((path, _transition_guard, _runtime_projection_guard)) =
                self.lock_service_runtime_transition(&key).await
            else {
                return Err(ServiceNotFoundError.into());
            };
            if self.get_service_path_by_key(&key).await.is_none() {
                continue;
            }
            self.ensure_accepting_lifecycle_requests()?;
            let durability_error = self
                .ensure_service_start_availability_locked(instance_id)
                .await?;
            self.drafts.set_terminal(&path, None).await?;
            self.watch_config(path.clone()).await;
            let start = self
                .apply_config_locked(
                    path,
                    None,
                    false,
                    Some(ConfigIdentityExpectation::Existing(instance_id)),
                    ConfigApplyOptions::foreground(true, Some(name)),
                )
                .await
                .map(|_| ());
            let start = match start {
                Ok(()) => {
                    self.finish_explicit_runtime_recovery_if_ready(instance_id)
                        .await
                }
                Err(error) => Err(error),
            };
            return Self::surface_availability_durability(start, durability_error);
        }
    }

    async fn stop_service_locked(&self, key: &ServiceKey, project_path: &Path) -> Result<()> {
        {
            let services = self.services.lock().await;
            if let Some(service) = services.get(key) {
                let name = Self::service_display_name(key, service);
                anyhow::ensure!(
                    Self::canonicalize_path(&service.path) == project_path,
                    "service `{name}` changed project during lifecycle transition"
                );
            } else {
                return Ok(());
            }
        }

        self.stop_service_instance_locked(key).await
    }

    async fn stop_service_instance_locked(&self, key: &ServiceKey) -> Result<()> {
        self.stop_service_instance_runtime_locked(key).await?;
        self.persist_state().await;
        self.broadcast_service_update(key).await;
        Ok(())
    }

    async fn clear_generated_file_owner(&self, generated_files: &GeneratedFileSet) {
        let mut services = self.services.lock().await;
        for service in services.values_mut() {
            if service.generated_files.as_ref() == Some(generated_files) {
                service.generated_files = None;
            }
        }
    }

    async fn refresh_generated_file_cleanup_warning(&self, key: &ServiceKey) -> bool {
        let cleanup_pending = self
            .deferred_generated_file_cleanups
            .lock()
            .await
            .iter()
            .any(|pending| pending.keys.contains(key));
        let mut services = self.services.lock().await;
        let Some(service) = services.get_mut(key) else {
            return false;
        };
        let had_warning = service
            .warnings
            .iter()
            .any(|warning| warning == GENERATED_FILE_CLEANUP_WARNING);
        service
            .warnings
            .retain(|warning| warning != GENERATED_FILE_CLEANUP_WARNING);
        if cleanup_pending {
            service
                .warnings
                .push(GENERATED_FILE_CLEANUP_WARNING.to_owned());
        }
        let changed = had_warning != cleanup_pending;
        if changed {
            Self::advance_service_projection(service);
        }
        changed
    }

    async fn cleanup_generated_files_or_defer(
        &self,
        key: &ServiceKey,
        generated_files: &GeneratedFileSet,
    ) -> Result<()> {
        match generated_files.cleanup().await {
            Ok(()) => {
                self.deferred_generated_file_cleanups
                    .lock()
                    .await
                    .retain(|pending| pending.generated_files != *generated_files);
                self.clear_generated_file_owner(generated_files).await;
                self.refresh_generated_file_cleanup_warning(key).await;
                Ok(())
            }
            Err(error) => {
                self.defer_generated_file_cleanup(key, generated_files)
                    .await;
                Err(error)
            }
        }
    }

    async fn defer_generated_file_cleanup(
        &self,
        key: &ServiceKey,
        generated_files: &GeneratedFileSet,
    ) {
        let mut deferred = self.deferred_generated_file_cleanups.lock().await;
        if !deferred
            .iter()
            .any(|pending| pending.generated_files == *generated_files)
        {
            deferred.push(DeferredGeneratedFileCleanup {
                instance_id: Some(key.instance()),
                keys: HashSet::from([key.clone()]),
                generated_files: generated_files.clone(),
            });
        }
        drop(deferred);
        self.clear_generated_file_owner(generated_files).await;
        self.refresh_generated_file_cleanup_warning(key).await;
    }

    async fn retry_deferred_generated_file_cleanups_matching(
        &self,
        should_retry: impl FnMut(&DeferredGeneratedFileCleanup) -> bool,
    ) -> bool {
        self.retry_deferred_generated_file_cleanups_matching_with(
            should_retry,
            |generated_files| async move { generated_files.cleanup().await },
        )
        .await
    }

    async fn retry_deferred_generated_file_cleanups_matching_with<F, Fut>(
        &self,
        mut should_retry: impl FnMut(&DeferredGeneratedFileCleanup) -> bool,
        mut cleanup_files: F,
    ) -> bool
    where
        F: FnMut(GeneratedFileSet) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let _retry_guard = self.generated_file_cleanup_retry_lock.lock().await;
        // Retain ownership in the shared queue while filesystem work awaits.
        // Watch refreshes and cancellation must both keep seeing its paths.
        let pending = self
            .deferred_generated_file_cleanups
            .lock()
            .await
            .iter()
            .filter(|cleanup| should_retry(cleanup))
            .cloned()
            .collect::<Vec<_>>();
        let mut affected_keys = HashSet::new();
        let mut completed = false;
        for cleanup in pending {
            affected_keys.extend(cleanup.keys.iter().cloned());
            match cleanup_files(cleanup.generated_files.clone()).await {
                Ok(()) => {
                    completed = true;
                    self.deferred_generated_file_cleanups
                        .lock()
                        .await
                        .retain(|pending| pending.generated_files != cleanup.generated_files);
                    self.clear_generated_file_owner(&cleanup.generated_files)
                        .await;
                }
                Err(error) => {
                    if cleanup.keys.is_empty() {
                        warn!(
                            "Failed to retry generated-file cleanup retained during startup: {error:#}"
                        );
                    } else {
                        let mut service_names = cleanup
                            .keys
                            .iter()
                            .map(|key| key.name().to_string())
                            .collect::<Vec<_>>();
                        service_names.sort();
                        warn!(
                            "Failed to retry deferred generated-file cleanup for services {}: {error:#}",
                            service_names.join(", ")
                        );
                    }
                }
            }
        }
        for key in affected_keys {
            if self.refresh_generated_file_cleanup_warning(&key).await {
                self.broadcast_service_update(&key).await;
            }
        }
        completed
    }

    async fn retry_deferred_generated_file_cleanups_for_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        self.retry_deferred_generated_file_cleanups_matching(|cleanup| {
            cleanup.instance_id == Some(instance_id)
        })
        .await
    }

    async fn retry_deferred_generated_file_cleanups(&self) {
        self.retry_deferred_generated_file_cleanups_matching(|_| true)
            .await;
    }

    async fn stop_service_instance_runtime_locked(&self, key: &ServiceKey) -> Result<()> {
        self.retry_deferred_generated_file_cleanups().await;
        let (runtime_state, name) = {
            let services = self.services.lock().await;
            if let Some(service) = services.get(key) {
                (
                    service.runtime_state.clone(),
                    Self::service_display_name(key, service),
                )
            } else {
                return Ok(());
            }
        };

        match runtime_state {
            ServiceRuntime::Controller(c) => {
                let stop_result = c.lock().await.stop().await;
                if let Err(e) = stop_result {
                    warn!("Failed to stop service {name}: {e}");
                    return Err(e).with_context(|| format!("failed to stop service `{name}`"));
                }
                let mut services = self.services.lock().await;
                if let Some(service) = services.get_mut(key) {
                    let same_controller = matches!(
                        &service.runtime_state,
                        ServiceRuntime::Controller(current) if Arc::ptr_eq(current, &c)
                    );
                    anyhow::ensure!(
                        same_controller,
                        "service `{name}` changed controller during lifecycle transition"
                    );
                    service.runtime_state = ServiceRuntime::None;
                    service.pending_port_guard = None;
                }
            }
            ServiceRuntime::None => {
                let mut services = self.services.lock().await;
                if let Some(service) = services.get_mut(key) {
                    service.pending_port_guard = None;
                }
            }
        }
        self.release_listener_guards(key).await;
        let generated_files = {
            let services = self.services.lock().await;
            services
                .get(key)
                .and_then(|service| service.generated_files.clone())
        };
        if let Some(generated_files) = generated_files {
            if let Err(error) = self
                .cleanup_generated_files_or_defer(key, &generated_files)
                .await
            {
                warn!("Failed to clean generated files for stopped service {name}: {error:#}");
            }
        }
        // Clear health and broadcast after stop
        {
            let mut services = self.services.lock().await;
            if let Some(service) = services.get_mut(key) {
                // Note: We do NOT clear sticky_port here, so we can reuse it on restart.
                service.health_status = HealthStatus::Unknown;
                Self::advance_service_projection(service);
            }
        }
        Ok(())
    }

    pub async fn stop_all(&self) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let mut managed_services = self
            .services
            .lock()
            .await
            .keys()
            .map(|key| (key.instance(), key.name().to_string()))
            .collect::<Vec<_>>();
        managed_services.sort();

        for (instance_id, service_name) in managed_services {
            if let Err(error) = self.stop_instance_service(instance_id, &service_name).await {
                error!(
                    "Failed to stop managed service {service_name} in project instance {instance_id}: {error}"
                );
            }
        }
        Ok(())
    }

    pub async fn stop_project(&self, project_path: &Path) -> Result<()> {
        self.stop_project_unless_shutting_down(project_path).await
    }

    async fn stop_project_unless_shutting_down(&self, project_path: &Path) -> Result<()> {
        let instance_id = self
            .availability_instance_for_path(project_path)
            .await
            .map(|(instance_id, _)| instance_id);
        let coordinator = match instance_id {
            Some(instance_id) => Some(self.availability_coordinator(instance_id).await),
            None => None,
        };
        let _availability_guard = match coordinator.as_ref() {
            Some(coordinator) => Some(coordinator.runtime.lock().await),
            None => None,
        };
        let (project_path, transition_lock) = self.transition_lock_for_path(project_path).await;
        let _transition_guard = transition_lock.lock().await;
        let _runtime_projection_guard = self.runtime_projection_lock.read().await;
        if self.is_shutting_down() {
            return Ok(());
        }
        self.stop_project_locked(&project_path).await?;
        self.persist_state().await;
        Ok(())
    }

    async fn stop_project_locked(&self, project_path: &Path) -> Result<()> {
        let service_keys: Vec<ServiceKey> = {
            let services = self.services.lock().await;
            services
                .iter()
                .filter(|(_, service)| Self::canonicalize_path(&service.path) == project_path)
                .map(|(key, _)| key.clone())
                .collect()
        };

        for key in service_keys {
            self.stop_service_locked(&key, project_path).await?;
        }
        Ok(())
    }

    /// Stop an unresolved legacy project before retiring its last durable
    /// compatibility owner.
    ///
    /// The attachment projection is the retry authority for a project that
    /// does not yet have a catalog identity. Keep it published until both the
    /// runtime stop and its state snapshot are durable. If either operation
    /// fails, the next reconciliation sweep observes the same owner evidence
    /// and retries the stop. A daemon exit after the stop but before lifecycle
    /// publication is likewise harmless: the retry performs an idempotent stop
    /// before retiring the stale owner.
    async fn stop_unresolved_project_and_publish_attachment_transaction(
        &self,
        project_path: &Path,
        expected_resolution: LifecycleTargetIdentity,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        let (project_path, transition_lock) = self.transition_lock_for_path(project_path).await;
        let _transition_guard = transition_lock.lock().await;
        let _runtime_projection_guard = self.runtime_projection_lock.read().await;
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;

        let resolution = self.resolve_lifecycle_target(&project_path).await?;
        anyhow::ensure!(
            resolution.identity() == expected_resolution
                && matches!(resolution, LifecycleTargetResolution::UnresolvedLegacy),
            "project identity changed while unresolved owner cleanup was waiting for runtime ownership; retry the cleanup"
        );

        self.stop_project_locked(&project_path).await?;
        self.persist_state_checked().await?;

        // The caller must release the publication lock before waiting for the
        // path/runtime stop boundary. An unrelated project may publish new
        // catalog and compatibility images in that interval, so reapply only
        // this project's intended compatibility projection to the complete
        // authoritative state after publication is reacquired. This keeps a
        // normal cross-project race from creating a journal whose stale base
        // can never be replayed.
        anyhow::ensure!(
            transaction.kind() == LifecycleTransactionKind::LifecycleMutation
                && transaction.availability().is_empty(),
            "unresolved owner cleanup requires an attachment-only lifecycle mutation"
        );
        let intended_project = transaction.attachments().target().project(&project_path);
        let mut intended_only = transaction.attachments().base().clone();
        intended_only.replace_project(
            &project_path,
            intended_project.attachments.clone(),
            intended_project.manually_stopped,
        );
        if let Some(instance_id) = intended_project.instance_owner {
            intended_only.set_instance_owner(&project_path, instance_id);
        } else {
            intended_only.clear_instance_owner(&project_path);
        }
        anyhow::ensure!(
            intended_only == *transaction.attachments().target(),
            "unresolved owner cleanup may mutate only its exact project compatibility projection"
        );

        let catalog = self.registry.lock().await.clone();
        let attachment_base = self.attachments.lock().await.snapshot();
        let mut attachment_target = attachment_base.clone();
        attachment_target.replace_project(
            &project_path,
            intended_project.attachments,
            intended_project.manually_stopped,
        );
        if let Some(instance_id) = intended_project.instance_owner {
            attachment_target.set_instance_owner(&project_path, instance_id);
        } else {
            attachment_target.clear_instance_owner(&project_path);
        }
        let rebased = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            transaction.effective_at(),
            Some(CatalogTransactionImages::new(catalog.clone(), catalog)?),
            Vec::new(),
            AttachmentTransactionImages::new(attachment_base, attachment_target),
        )?;
        self.create_and_apply_lifecycle_transaction_locked(&rebased)
            .await
    }

    async fn stop_project_instance_locked(&self, instance_id: ProjectInstanceId) -> Result<()> {
        let service_keys: Vec<ServiceKey> = {
            let services = self.services.lock().await;
            services
                .iter()
                .filter(|(_, service)| service.instance_id == instance_id)
                .map(|(key, _)| key.clone())
                .collect()
        };
        if service_keys.is_empty() {
            return Ok(());
        }

        let mut stopped_service_keys = Vec::new();
        for key in service_keys {
            if let Err(error) = self.stop_service_instance_runtime_locked(&key).await {
                self.persist_state().await;
                for stopped_key in stopped_service_keys {
                    self.broadcast_service_update(&stopped_key).await;
                }
                return Err(error);
            }
            stopped_service_keys.push(key);
        }
        self.persist_state().await;
        for key in stopped_service_keys {
            self.broadcast_service_update(&key).await;
        }
        Ok(())
    }

    pub async fn restart(&self, name: &str) -> Result<()> {
        self.restart_selected_service(None, name).await
    }

    pub(crate) async fn restart_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<()> {
        self.restart_selected_service(Some(instance_id), name).await
    }

    async fn restart_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        loop {
            let Some(key) = self.resolve_selected_service_key(instance_id, name).await? else {
                self.reject_published_service_operation(instance_id, name, "restart")
                    .await?;
                return Err(ServiceNotFoundError.into());
            };
            let instance_id = key.instance();
            let coordinator = self.availability_coordinator(instance_id).await;
            let _availability_guard = coordinator.runtime.lock().await;
            let Some((path, _transition_guard, _runtime_projection_guard)) =
                self.lock_service_runtime_transition(&key).await
            else {
                return Err(ServiceNotFoundError.into());
            };
            if self.get_service_path_by_key(&key).await.is_none() {
                continue;
            }
            let admitted_config = self
                .services
                .lock()
                .await
                .get(&key)
                .map(|service| service.config.clone())
                .context("selected service lost its admitted configuration during restart")?;
            self.ensure_accepting_lifecycle_requests()?;
            self.availability_authorizes_start(instance_id).await?;
            self.stop_service_locked(&key, &path).await?;
            self.clear_service_stop_suppression(&key).await;
            self.drafts.set_terminal(&path, None).await?;
            self.watch_config(path.clone()).await;
            self.apply_config_locked(
                path,
                None,
                false,
                Some(ConfigIdentityExpectation::Existing(instance_id)),
                ConfigApplyOptions::foreground(true, None)
                    .preserving_projection_for(&admitted_config),
            )
            .await
            .map(|_| ())?;
            return self
                .finish_explicit_runtime_recovery_if_ready(instance_id)
                .await;
        }
    }

    pub async fn restart_project(&self, project_path: &Path) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(project_path);
        let target = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_mutation_target(&canonical, "project restart")?
            .context("project restart requires a catalogued project instance")?;
        self.restart_project_instance_at_path(target.instance_id, canonical)
            .await
    }

    async fn restart_project_instance(&self, instance_id: ProjectInstanceId) -> Result<()> {
        let project_path = self
            .active_path_for_instance(instance_id)
            .await
            .context("catalogued project instance has no active path")?;
        self.restart_project_instance_at_path(instance_id, project_path)
            .await
    }

    async fn restart_project_instance_at_path(
        &self,
        instance_id: ProjectInstanceId,
        project_path: PathBuf,
    ) -> Result<()> {
        let coordinator = self.availability_coordinator(instance_id).await;
        let _availability_guard = coordinator.runtime.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.availability_authorizes_start(instance_id).await?;
        let (project_path, transition_lock) = self.transition_lock_for_path(&project_path).await;
        let _transition_guard = transition_lock.lock().await;
        let _runtime_projection_guard = self.runtime_projection_lock.read().await;
        anyhow::ensure!(
            self.path_matches_instance(&project_path, instance_id).await,
            "project instance {instance_id} changed path during restart"
        );
        self.availability_authorizes_start(instance_id).await?;
        let admitted_config = {
            let services = self.services.lock().await;
            let mut configs = services
                .values()
                .filter(|service| service.instance_id == instance_id)
                .map(|service| service.config.clone());
            let admitted = configs
                .next()
                .context("project restart requires at least one locald-managed service")?;
            anyhow::ensure!(
                configs.all(|config| config == admitted),
                "project instance {instance_id} has inconsistent admitted service configurations"
            );
            admitted
        };
        self.stop_project_instance_locked(instance_id).await?;
        self.clear_service_stop_suppressions(instance_id).await;
        self.watch_config(project_path.clone()).await;
        self.apply_config_locked(
            project_path,
            None,
            false,
            Some(ConfigIdentityExpectation::Existing(instance_id)),
            ConfigApplyOptions::foreground(true, None).preserving_projection_for(&admitted_config),
        )
        .await
        .map(|_| ())?;
        self.finish_explicit_runtime_recovery(instance_id).await
    }

    pub async fn restart_all(&self) -> Result<()> {
        let mut instance_ids = {
            let services = self.services.lock().await;
            services
                .values()
                .map(|service| service.instance_id)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        };
        instance_ids.sort();

        for instance_id in instance_ids {
            if let Err(error) = self.restart_project_instance(instance_id).await {
                error!("Failed to restart project instance {instance_id}: {error}");
            }
        }
        Ok(())
    }

    /// Resets a service to its initial state.
    ///
    /// This method:
    /// 1. Stops the service.
    /// 2. Clears any sticky port assignment.
    /// 3. Wipes data directories (for stateful services like Postgres).
    /// 4. Restarts the service.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The service cannot be stopped.
    /// - Data directories cannot be removed.
    /// - The service fails to restart.
    pub async fn reset(&self, name: &str) -> Result<()> {
        self.reset_selected_service(None, name).await
    }

    pub(crate) async fn reset_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<()> {
        self.reset_selected_service(Some(instance_id), name).await
    }

    async fn reset_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        info!("Resetting service {}", name);

        let Some(key) = self.resolve_selected_service_key(instance_id, name).await? else {
            self.reject_published_service_operation(instance_id, name, "reset")
                .await?;
            anyhow::bail!("Service {name} not found");
        };
        let instance_id = key.instance();
        let coordinator = self.availability_coordinator(instance_id).await;
        let _availability_guard = coordinator.runtime.lock().await;
        let Some((path, _transition_guard, _runtime_projection_guard)) =
            self.lock_service_runtime_transition(&key).await
        else {
            anyhow::bail!("Service {name} not found");
        };
        anyhow::ensure!(
            self.get_service_path_by_key(&key).await.is_some(),
            "service `{name}` changed project instance during reset"
        );
        self.ensure_accepting_lifecycle_requests()?;
        self.availability_authorizes_start(instance_id).await?;

        let reset_data_dirs = {
            let services = self.services.lock().await;
            let Some(service) = services.get(&key) else {
                anyhow::bail!("Service {name} not found");
            };
            if matches!(
                &service.service_config,
                ServiceConfig::Typed(TypedServiceConfig::Postgres(_))
            ) {
                let display_name = Self::service_display_name(&key, service);
                let legacy_candidate_count = services
                    .iter()
                    .filter(|(candidate_key, candidate)| {
                        matches!(
                            &candidate.service_config,
                            ServiceConfig::Typed(TypedServiceConfig::Postgres(_))
                        ) && Self::service_display_name(candidate_key, candidate) == display_name
                    })
                    .count();
                Self::postgres_reset_data_dirs_for_paths(
                    &key,
                    &display_name,
                    legacy_candidate_count,
                    Self::postgres_data_dir(&key),
                    crate::service::postgres::legacy_data_dir(&display_name),
                )?
            } else {
                Vec::new()
            }
        };

        // 1. Stop the service
        self.stop_service_locked(&key, &path).await?;
        self.clear_service_stop_suppression(&key).await;

        // Clear sticky port on reset
        {
            let mut services = self.services.lock().await;
            if let Some(service) = services.get_mut(&key) {
                service.sticky_port = None;
            }
        }
        self.remove_listener_runtime(&key).await;

        // 2. Wipe data (if applicable). An exact, unambiguous reset also
        // retires the pre-instance Postgres directory so the namespaced
        // service can restart cleanly.
        for dir in reset_data_dirs {
            if dir.exists() {
                info!("Removing data directory {:?}", dir);
                if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                    warn!(
                        "Failed to remove data directory: {}. Attempting privileged cleanup...",
                        e
                    );
                    // use locald_builder::ShimRuntime;
                    locald_builder::ShimRuntime::cleanup_path(&dir)
                        .await
                        .context("Failed to remove data directory (privileged)")?;
                }
            }
        }

        // 3. Restart while retaining the same project transition boundary.
        self.watch_config(path.clone()).await;
        self.apply_config_locked(
            path,
            None,
            false,
            Some(ConfigIdentityExpectation::Existing(instance_id)),
            ConfigApplyOptions::foreground(true, None),
        )
        .await?;

        self.finish_explicit_runtime_recovery_if_ready(instance_id)
            .await
    }

    pub async fn list(&self) -> Vec<ServiceStatus> {
        self.list_with_instance_owners(None)
            .await
            .into_iter()
            .map(|(_, status)| status)
            .collect()
    }

    async fn list_with_instance_owners(
        &self,
        instance_filter: Option<ProjectInstanceId>,
    ) -> Vec<(ProjectInstanceId, ServiceStatus)> {
        self.list_with_instance_owner_snapshot(instance_filter)
            .await
            .entries
    }

    async fn list_with_instance_owner_snapshot(
        &self,
        instance_filter: Option<ProjectInstanceId>,
    ) -> ServiceStatusListSnapshot {
        let proxy_ports = { *self.proxy_ports.lock().await };
        let mut snapshots = Vec::new();
        let mut managed_keys = HashSet::new();
        let attempt_generations = self
            .availability_runtime_attempt_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut runtime_identities = HashMap::new();

        {
            let mut services = self.services.lock().await;

            // First pass: Reap dead processes
            for (key, service) in services.iter_mut() {
                let name = Self::service_display_name(key, service);
                Self::reap_dead_services(&name, service);
            }

            // Second pass: Collect snapshots
            for (key, service) in services.iter() {
                if instance_filter.is_some_and(|instance_id| service.instance_id != instance_id) {
                    continue;
                }
                managed_keys.insert(key.clone());
                runtime_identities
                    .entry(service.instance_id)
                    .or_insert_with(|| AvailabilityRuntimeIdentity {
                        configuration_revision: None,
                        attempt_generation: attempt_generations
                            .get(&service.instance_id)
                            .copied()
                            .unwrap_or_default(),
                        service_runtimes: BTreeMap::new(),
                    })
                    .service_runtimes
                    .insert(
                        key.clone(),
                        (
                            service.controller_generation,
                            matches!(&service.runtime_state, ServiceRuntime::Controller(_)),
                        ),
                    );
                let snapshot = match &service.runtime_state {
                    ServiceRuntime::Controller(c) => RuntimeSnapshot::ControllerReadOnly(c.clone()),
                    ServiceRuntime::None => RuntimeSnapshot::Static {
                        is_running: false,
                        pid: None,
                        port: None,
                    },
                };

                snapshots.push((
                    service.instance_id,
                    key.name().as_str().to_owned(),
                    Self::service_display_name(key, service),
                    self.domain_for_service(
                        service.instance_id,
                        &Self::service_display_name(key, service),
                    ),
                    Some(service.path.clone()),
                    service.health_status,
                    service.health_source,
                    snapshot,
                    service.service_config.clone(),
                    service.config.project.workspace.clone(),
                    service.config.project.constellation.clone(),
                    service.warnings.clone(),
                ));
            }
        }

        let published =
            {
                let registry = self.registry.lock().await;
                for instance_id in registry.instances.keys().copied().filter(|instance_id| {
                    instance_filter.is_none_or(|filter| filter == *instance_id)
                }) {
                    runtime_identities
                        .entry(instance_id)
                        .or_insert_with(|| AvailabilityRuntimeIdentity {
                            configuration_revision: None,
                            attempt_generation: attempt_generations
                                .get(&instance_id)
                                .copied()
                                .unwrap_or_default(),
                            service_runtimes: BTreeMap::new(),
                        })
                        .configuration_revision = registry.configuration_revision(instance_id);
                }
                let mut published = Vec::new();
                for (instance_id, declarations) in registry.published_declarations() {
                    if instance_filter.is_some_and(|filter| filter != instance_id) {
                        continue;
                    }
                    let Some(record) = registry.instances.get(&instance_id).cloned() else {
                        continue;
                    };
                    for declaration in declarations.values() {
                        let key = ServiceKey::new(instance_id, declaration.service_name.clone());
                        if !managed_keys.contains(&key) {
                            published.push((record.clone(), declaration.clone()));
                        }
                    }
                }
                published
            };

        let mut results = Vec::new();
        for (
            instance_id,
            configured_name,
            name,
            domain,
            path,
            health_status,
            health_source,
            snapshot,
            service_config,
            workspace,
            constellation,
            warnings,
        ) in snapshots
        {
            results.push((
                instance_id,
                Self::build_service_status(
                    instance_id,
                    configured_name,
                    name,
                    domain,
                    path,
                    proxy_ports,
                    health_status,
                    health_source,
                    snapshot,
                    Some(&service_config),
                    workspace,
                    constellation,
                    warnings,
                )
                .await,
            ));
        }
        for (record, declaration) in published {
            let instance_id = record.id;
            results.push((
                instance_id,
                self.published_service_status(&record, &declaration).await,
            ));
        }
        results.sort_by(|(left_instance, left), (right_instance, right)| {
            left_instance
                .cmp(right_instance)
                .then_with(|| left.name.cmp(&right.name))
        });
        ServiceStatusListSnapshot {
            entries: results,
            runtime_identities,
        }
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.shutting_down.store(true, AtomicOrdering::Release);
        self.checkout_inspection_stop.notify_waiters();
        self.watchers.lock().await.clear();
        // Drain transitions admitted before the shutdown request. Later
        // readers observe `shutting_down` before entering the admitted scope.
        let availability_shutdown_guard = self.availability_transition_gate.write().await;
        drop(availability_shutdown_guard);
        let _attachment_transition_guard = self.attachment_transition_lock.lock().await;
        // Availability convergence deliberately avoids the global runtime
        // projection lock so unrelated projects can stop independently. Drain
        // every coordinator that existed when shutdown began before taking the
        // global teardown lock. A coordinator created after this snapshot sees
        // `shutting_down` at the convergence boundary before any runtime action.
        let mut coordinators = {
            let coordinators = self.availability_coordinators.lock().await;
            coordinators
                .iter()
                .map(|(instance_id, coordinator)| (*instance_id, coordinator.clone()))
                .collect::<Vec<_>>()
        };
        coordinators.sort_by_key(|(instance_id, _)| *instance_id);
        let mut availability_guards = Vec::with_capacity(coordinators.len());
        for (_, coordinator) in &coordinators {
            availability_guards.push(coordinator.runtime.lock().await);
        }
        let _runtime_projection_guard = self.runtime_projection_lock.write().await;
        self.watchers.lock().await.clear();
        let controllers_to_stop = {
            let services = self.services.lock().await;
            services
                .iter()
                .filter_map(|(key, service)| match &service.runtime_state {
                    ServiceRuntime::Controller(controller) => Some((
                        key.clone(),
                        Self::service_display_name(key, service),
                        controller.clone(),
                    )),
                    ServiceRuntime::None => None,
                })
                .collect::<Vec<_>>()
        };

        // Keep ownership in the manager until cleanup confirms success. A
        // failed or cancelled shutdown must leave the same controller available
        // for inspection and a later explicit cleanup attempt.
        let results = futures_util::future::join_all(controllers_to_stop.into_iter().map(
            |(key, name, controller)| async move {
                let result = controller.lock().await.stop().await;
                (key, name, controller, result)
            },
        ))
        .await;
        let mut failures = Vec::new();
        let retained = {
            let mut services = self.services.lock().await;
            for (key, name, controller, result) in results {
                if let Err(error) = result {
                    warn!("Failed to stop service {name}: {error:#}");
                    failures.push(format!("{name}: {error:#}"));
                } else if let Some(service) = services.get_mut(&key)
                    && matches!(
                        &service.runtime_state,
                        ServiceRuntime::Controller(current) if Arc::ptr_eq(current, &controller)
                    )
                {
                    service.runtime_state = ServiceRuntime::None;
                }
            }
            let mut retained = HashSet::new();
            for (key, service) in services.iter_mut() {
                if matches!(service.runtime_state, ServiceRuntime::Controller(_)) {
                    retained.insert(key.clone());
                } else {
                    service.pending_port_guard = None;
                }
            }
            retained
        };
        self.listener_runtimes
            .lock()
            .await
            .retain(|key, _| retained.contains(key));
        drop(availability_guards);
        failures.sort();
        anyhow::ensure!(
            failures.is_empty() && retained.is_empty(),
            "service shutdown is incomplete; retained ownership for {} service(s): {}",
            retained.len(),
            if failures.is_empty() {
                "runtime ownership changed before cleanup was confirmed".to_owned()
            } else {
                failures.join("; ")
            }
        );
        Ok(())
    }

    pub async fn resolve_service_by_domain(
        &self,
        domain: &str,
    ) -> Option<locald_core::resolver::DomainResolution> {
        let (claimed_instance_id, service_name) = {
            let index = self.domain_index.snapshot();
            match index.resolve(domain) {
                Some(DomainTarget::Service {
                    project_instance_id,
                    service_name: Some(service_name),
                    ..
                }) => (*project_instance_id, service_name.clone()),
                Some(DomainTarget::Service {
                    service_name: None, ..
                }) => return Some(locald_core::resolver::DomainResolution::OwnershipOnly),
                Some(DomainTarget::Platform { .. }) | None => return None,
            }
        };
        if self.project_verification_pending(claimed_instance_id) {
            // Keep the domain claimed. Falling through would expose a platform
            // surface or route using a previous, unverified runtime.
            return Some(locald_core::resolver::DomainResolution::OwnershipOnly);
        }
        let published = {
            let catalog = self.registry.lock().await;
            let record = catalog.instances.get(&claimed_instance_id);
            let declaration = catalog
                .published_declarations_for_instance(claimed_instance_id)
                .and_then(|declarations| {
                    declarations.values().find(|declaration| {
                        declaration.service_name.as_str() == service_name
                            || record
                                .and_then(|record| record.display_name.as_deref())
                                .is_some_and(|project_name| {
                                    service_name
                                        == format!(
                                            "{project_name}:{}",
                                            declaration.service_name.as_str()
                                        )
                                })
                    })
                });
            record.cloned().zip(declaration.cloned())
        };
        if let Some((record, declaration)) = published {
            let key = ServiceKey::new(
                declaration.project_instance_id,
                declaration.service_name.clone(),
            );
            let canonical_host = declaration.origin.domain().ok();
            let requested_is_primary = canonical_host
                .as_ref()
                .is_some_and(|canonical| canonical.as_str().eq_ignore_ascii_case(domain));
            let exact = self
                .publisher_authority
                .projection_and_route(&key, requested_is_primary)
                .await;
            let (exact_state, route) = Self::validated_published_projection(
                &declaration,
                requested_is_primary,
                exact.ok().flatten(),
            );
            let status = self
                .published_service_status_with_state(&record, &declaration, Some(exact_state))
                .await;
            if let Some(publication) = status.publication {
                if publication.state == PublicationState::Ready
                    && let Some(route) = route
                {
                    return Some(locald_core::resolver::DomainResolution::PublishedReady {
                        name: status.name,
                        publication,
                        route,
                    });
                }
                return Some(
                    locald_core::resolver::DomainResolution::PublishedUnavailable {
                        name: status.name,
                        publication,
                    },
                );
            }
        }
        let runtime = {
            let services = self.services.lock().await;
            Self::service_key_for_instance(&services, claimed_instance_id, &service_name).and_then(
                |key| {
                    services.get(&key).map(|service| {
                        (service.runtime_state.clone(), service.controller_generation)
                    })
                },
            )
        };
        match runtime {
            None => Some(locald_core::resolver::DomainResolution::OwnershipOnly),
            Some((ServiceRuntime::None, runtime_generation)) => {
                Some(locald_core::resolver::DomainResolution::Service {
                    name: service_name,
                    port: None,
                    status: locald_core::state::ServiceState::Stopped,
                    runtime_generation,
                })
            }
            Some((ServiceRuntime::Controller(controller), runtime_generation)) => {
                let runtime = controller.lock().await.read_state().await;
                let port = (runtime.status == locald_core::state::ServiceState::Running)
                    .then_some(runtime.port)
                    .flatten();
                Some(locald_core::resolver::DomainResolution::Service {
                    name: service_name,
                    port,
                    status: runtime.status,
                    runtime_generation,
                })
            }
        }
    }

    fn validated_published_projection(
        declaration: &PublishedServiceDeclaration,
        requested_is_primary: bool,
        exact: Option<(
            PublicationState,
            SemanticOrigin,
            PublishedHttpHealthPolicy,
            Option<locald_core::resolver::PublishedRoute>,
        )>,
    ) -> (
        PublicationState,
        Option<locald_core::resolver::PublishedRoute>,
    ) {
        match exact {
            Some((state, authority_origin, authority_health_policy, route))
                if authority_origin == declaration.origin
                    && authority_health_policy == declaration.health_policy
                    && (state != PublicationState::Ready
                        || route.is_some()
                        || !requested_is_primary) =>
            {
                (state, route)
            }
            Some(_) | None => (PublicationState::WaitingForPublisher, None),
        }
    }

    pub async fn project_availability_by_domain(
        &self,
        domain: &str,
    ) -> Option<ProjectAvailabilityStatus> {
        let (instance_id, presence) = {
            let index = self.domain_index.snapshot();
            let instance_id = match index.resolve(domain) {
                Some(DomainTarget::Service {
                    project_instance_id,
                    ..
                }) => *project_instance_id,
                Some(DomainTarget::Platform { .. }) | None => return None,
            };
            let presence = self
                .registry
                .lock()
                .await
                .instances
                .get(&instance_id)
                .map_or(CatalogPresence::Missing, |record| record.presence);
            (instance_id, presence)
        };
        if self.project_verification_pending(instance_id) {
            return Some(self.pending_project_verification_status(instance_id));
        }
        let service_snapshot = self
            .list_with_instance_owner_snapshot(Some(instance_id))
            .await;
        let service_details = service_snapshot
            .entries
            .into_iter()
            .map(|(_, status)| status)
            .collect::<Vec<_>>();
        let runtime_identity = service_snapshot
            .runtime_identities
            .get(&instance_id)
            .cloned()
            .unwrap_or_else(|| AvailabilityRuntimeIdentity {
                configuration_revision: None,
                attempt_generation: 0,
                service_runtimes: BTreeMap::new(),
            });
        match self
            .project_availability_status_with_runtime_identity(
                instance_id,
                presence,
                &service_details,
                &runtime_identity,
            )
            .await
        {
            Ok(Some(status)) => Some(status),
            Ok(None) => Some(Self::inactive_project_availability(
                presence,
                "no_availability_state",
                "No availability demand or policy has been recorded; resume the project to start it."
                    .to_owned(),
            )),
            Err(error) => {
                warn!(
                    "failed to construct availability status for domain `{domain}` and instance {instance_id}: {error:#}"
                );
                None
            }
        }
    }

    pub async fn registry_list(&self) -> Result<Vec<locald_core::registry::ProjectEntry>> {
        let projects = self.registry.lock().await.project_entries();
        let mut resolved = Vec::with_capacity(projects.len());
        for project in projects {
            let (canonical, resolution) = self.project_read_projection(&project.path).await;
            let entry = match resolution {
                LifecycleTargetResolution::Catalogued(target) => {
                    let record = target
                        .catalog_target
                        .instances
                        .get(&target.instance_id)
                        .context("resolved catalog instance is missing from its target image")?;
                    locald_core::registry::ProjectEntry {
                        path: canonical,
                        name: record.display_name.clone(),
                        pinned: record.pinned,
                        last_seen: record.last_seen,
                    }
                }
                LifecycleTargetResolution::UnresolvedLegacy => project,
                LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous => locald_core::registry::ProjectEntry {
                    path: canonical,
                    name: None,
                    pinned: false,
                    last_seen: project.last_seen,
                },
            };
            resolved.push(entry);
        }
        resolved.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(resolved)
    }

    /// A durable locator is enough to display a pending instance. Discovery is
    /// owned by its verification worker, never by a dashboard poll.
    async fn pending_catalog_projection_for_path(
        &self,
        path: &Path,
    ) -> Option<LifecycleTargetResolution> {
        let catalog = self.registry.lock().await.clone();
        let candidates = catalog
            .instances
            .iter()
            .filter_map(|(instance, record)| {
                (record.current_path.as_deref() == Some(path) || record.last_known_path == path)
                    .then_some(*instance)
            })
            .collect::<Vec<_>>();
        if !candidates
            .iter()
            .any(|instance| self.project_verification_pending(*instance))
        {
            return None;
        }
        let [instance] = candidates.as_slice() else {
            return Some(LifecycleTargetResolution::Ambiguous);
        };
        Some(LifecycleTargetResolution::Catalogued(Box::new(
            CataloguedLifecycleTarget {
                instance_id: *instance,
                path: path.to_path_buf(),
                catalog_target: catalog.clone(),
                catalog_base: catalog,
            },
        )))
    }

    async fn project_read_projection(&self, path: &Path) -> (PathBuf, LifecycleTargetResolution) {
        if let Some(pending) = self.pending_catalog_projection_for_path(path).await {
            return (path.to_path_buf(), pending);
        }
        let canonical = Self::canonicalize_path(path);
        let resolution = self.resolve_lifecycle_projection(&canonical).await;
        (canonical, resolution)
    }

    /// Resolve live identity when possible while retaining the durable catalog
    /// projection when a saved locator cannot currently be inspected.
    /// Lifecycle mutations continue to use `resolve_lifecycle_target` directly
    /// so discovery failures remain fail-closed.
    async fn resolve_lifecycle_projection(&self, project_path: &Path) -> LifecycleTargetResolution {
        if let Some(pending) = self.pending_catalog_projection_for_path(project_path).await {
            return pending;
        }
        match self.resolve_lifecycle_target(project_path).await {
            Ok(resolution) => resolution,
            Err(error) => {
                let path = Self::canonicalize_path(project_path);
                warn!(
                    "Failed to refresh project identity for read-only projection at {}: {error}",
                    path.display()
                );
                self.catalog_projection_for_path(path).await
            }
        }
    }

    async fn catalog_projection_for_path(&self, path: PathBuf) -> LifecycleTargetResolution {
        let catalog_base = self.registry.lock().await.clone();
        let mut candidates = catalog_base
            .instances
            .iter()
            .filter_map(|(id, record)| {
                (record.current_path.as_deref() == Some(path.as_path())
                    || Self::canonicalize_path(&record.last_known_path) == path)
                    .then_some(*id)
            })
            .collect::<BTreeSet<_>>();
        if let Some(instance_id) = catalog_base.legacy_paths.get(&path) {
            candidates.insert(*instance_id);
        }
        match candidates.len() {
            0 => LifecycleTargetResolution::UnresolvedLegacy,
            1 => LifecycleTargetResolution::Catalogued(Box::new(CataloguedLifecycleTarget {
                instance_id: candidates
                    .into_iter()
                    .next()
                    .expect("one projection candidate exists"),
                path,
                catalog_target: catalog_base.clone(),
                catalog_base,
            })),
            _ => LifecycleTargetResolution::Ambiguous,
        }
    }

    async fn resolve_lifecycle_target(
        &self,
        project_path: &Path,
    ) -> Result<LifecycleTargetResolution> {
        let path = Self::canonicalize_path(project_path);
        let discovery = match Registry::discover(path.clone()).await {
            Ok(discovery) => Some(discovery),
            Err(error) if path.exists() => return Err(error.into()),
            Err(_) => None,
        };
        let registry = self.registry.lock().await;
        let catalog_base = registry.clone();
        let mut catalog_target = catalog_base.clone();
        let instance_id = if let Some(discovery) = discovery {
            let stable_physical_identity = matches!(&discovery, ProjectDiscovery::Git { .. });
            let instance_id = catalog_target.register_project(discovery, None)?;
            if !catalog_base.instances.contains_key(&instance_id) {
                return Ok(if stable_physical_identity {
                    LifecycleTargetResolution::UnregisteredPhysical { instance_id }
                } else {
                    LifecycleTargetResolution::UnresolvedLegacy
                });
            }
            instance_id
        } else {
            let mut candidates = catalog_base
                .instances
                .iter()
                .filter_map(|(id, record)| {
                    (record.current_path.as_deref() == Some(path.as_path())
                        || Self::canonicalize_path(&record.last_known_path) == path)
                        .then_some(*id)
                })
                .collect::<BTreeSet<_>>();
            if let Some(instance_id) = catalog_base.legacy_paths.get(&path) {
                candidates.insert(*instance_id);
            }
            match candidates.len() {
                0 => return Ok(LifecycleTargetResolution::UnresolvedLegacy),
                1 => candidates
                    .into_iter()
                    .next()
                    .expect("one lifecycle candidate exists"),
                _ => return Ok(LifecycleTargetResolution::Ambiguous),
            }
        };
        Ok(LifecycleTargetResolution::Catalogued(Box::new(
            CataloguedLifecycleTarget {
                instance_id,
                path,
                catalog_base,
                catalog_target,
            },
        )))
    }

    fn catalogued_lifecycle_paths(target: &CataloguedLifecycleTarget) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::from([Self::canonicalize_path(&target.path)]);
        for catalog in [&target.catalog_base, &target.catalog_target] {
            if let Some(record) = catalog.instances.get(&target.instance_id) {
                paths.insert(Self::canonicalize_path(&record.last_known_path));
                paths.extend(
                    record
                        .current_path
                        .iter()
                        .map(|path| Self::canonicalize_path(path)),
                );
            }
            paths.extend(
                catalog
                    .legacy_paths
                    .iter()
                    .filter(|(_, instance_id)| **instance_id == target.instance_id)
                    .map(|(path, _)| Self::canonicalize_path(path)),
            );
        }
        paths
    }

    fn catalog_paths(catalog: &Registry) -> HashSet<PathBuf> {
        catalog
            .instances
            .values()
            .flat_map(|record| {
                std::iter::once(record.last_known_path.clone())
                    .chain(record.current_path.iter().cloned())
            })
            .chain(catalog.legacy_paths.keys().cloned())
            .chain(catalog.unresolved_legacy.keys().cloned())
            .map(|path| Self::canonicalize_path(&path))
            .collect()
    }

    fn catalog_maps_legacy_path_to_instance(
        catalog: &Registry,
        project_path: &Path,
        instance_id: ProjectInstanceId,
    ) -> bool {
        let project_path = Self::canonicalize_path(project_path);
        catalog.legacy_paths.get(&project_path) == Some(&instance_id)
    }

    fn attachment_path_is_owned_by_target(
        snapshot: &AttachmentStoreSnapshot,
        target: &CataloguedLifecycleTarget,
        project_path: &Path,
    ) -> bool {
        snapshot.instance_owner(project_path) == Some(target.instance_id)
    }

    fn attachment_path_can_initialize_target(
        snapshot: &AttachmentStoreSnapshot,
        target: &CataloguedLifecycleTarget,
        project_path: &Path,
    ) -> bool {
        Self::attachment_path_is_owned_by_target(snapshot, target, project_path)
            || (snapshot.instance_owner(project_path).is_none()
                && (Self::catalog_maps_legacy_path_to_instance(
                    &target.catalog_base,
                    project_path,
                    target.instance_id,
                ) || Self::catalog_maps_legacy_path_to_instance(
                    &target.catalog_target,
                    project_path,
                    target.instance_id,
                )))
    }

    fn compatibility_evidence_for_target(
        snapshot: &AttachmentStoreSnapshot,
        target: &CataloguedLifecycleTarget,
        effective_at: SystemTime,
    ) -> AttachmentCompatibilityEvidence {
        let mut combined = AttachmentCompatibilityEvidence {
            project_path: Self::canonicalize_path(&target.path),
            attachments: Vec::new(),
            manually_stopped: false,
        };
        for path in Self::catalogued_lifecycle_paths(target) {
            if !Self::attachment_path_can_initialize_target(snapshot, target, &path) {
                continue;
            }
            let evidence =
                snapshot.compatibility_evidence_at(&path, effective_at, Self::legacy_pid_alive);
            combined.attachments.extend(evidence.attachments);
            combined.manually_stopped |= evidence.manually_stopped;
        }
        combined
    }

    fn claim_compatibility_projection(
        snapshot: &mut AttachmentStoreSnapshot,
        project_path: &Path,
        instance_id: ProjectInstanceId,
        mut attachments: Vec<Attachment>,
        manually_stopped: bool,
        claimed_at: SystemTime,
    ) {
        let claims_owner = !attachments.is_empty() || manually_stopped;
        if claims_owner {
            for attachment in &mut attachments {
                if matches!(
                    attachment.source,
                    AttachmentSource::Editor { pid: None, .. }
                ) {
                    attachment.created_at = claimed_at;
                }
            }
        }
        snapshot.replace_project(project_path, attachments, manually_stopped);
        if claims_owner {
            snapshot.set_instance_owner(project_path, instance_id);
        }
    }

    async fn availability_record_exists(&self, instance_id: ProjectInstanceId) -> Result<bool> {
        let path = availability_path(&self.availability_data_dir, instance_id);
        tokio::fs::try_exists(&path)
            .await
            .with_context(|| format!("failed to inspect availability state `{}`", path.display()))
    }

    fn normalize_runtime_evidence_for_initial_migration(
        evidence: &mut AttachmentCompatibilityEvidence,
        effective_at: SystemTime,
    ) {
        for item in &mut evidence.attachments {
            if matches!(item.attachment.source, AttachmentSource::Runtime) {
                item.attachment.created_at = effective_at;
                item.alive = true;
            }
        }
    }

    fn retain_explicit_attachment_owners_for_initial_migration(
        evidence: &mut AttachmentCompatibilityEvidence,
        availability_batch: &AvailabilityBatch,
    ) -> Result<()> {
        let ensured_demands = availability_batch
            .operations()
            .iter()
            .filter_map(|operation| match operation {
                AvailabilityBatchOperation::EnsureDemand(demand) => Some(demand),
                AvailabilityBatchOperation::Initialize
                | AvailabilityBatchOperation::RenewDemand(_)
                | AvailabilityBatchOperation::RevalidateDemand(_)
                | AvailabilityBatchOperation::ImportDemand { .. }
                | AvailabilityBatchOperation::ReleaseDemand(_)
                | AvailabilityBatchOperation::SetAlwaysOn(_)
                | AvailabilityBatchOperation::PauseProject
                | AvailabilityBatchOperation::SetTrustedLaunchPath(_)
                | AvailabilityBatchOperation::Retire => None,
            })
            .collect::<BTreeSet<_>>();
        for item in &mut evidence.attachments {
            if let Some(demand) =
                availability_demand_for_attachment_source(&item.attachment.source)?
                && ensured_demands.contains(&demand)
            {
                // This owner was admitted by the lifecycle request being
                // journaled, rather than merely discovered in legacy state.
                // Publish the owner and its demand together; the normal reaper
                // handles a process that exits at this boundary.
                item.alive = true;
            }
        }
        Ok(())
    }

    fn compatibility_projection_for_existing_availability(
        attachments: Vec<Attachment>,
        availability: &ProjectAvailability,
    ) -> Result<Vec<Attachment>> {
        let demand_keys = availability
            .demands()
            .iter()
            .map(|lease| lease.key().clone())
            .collect::<BTreeSet<_>>();
        attachments
            .into_iter()
            .filter_map(|attachment| match &attachment.source {
                AttachmentSource::Pin => availability.always_on().then_some(Ok(attachment)),
                AttachmentSource::Editor { .. }
                | AttachmentSource::CLI { .. }
                | AttachmentSource::ManualCLI(_) => {
                    match availability_demand_for_attachment_source(&attachment.source) {
                        Ok(Some(key)) if demand_keys.contains(&key) => Some(Ok(attachment)),
                        Ok(_) => None,
                        Err(error) => Some(Err(error)),
                    }
                }
                AttachmentSource::Runtime => None,
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    async fn prepare_project_lifecycle_transaction(
        &self,
        mut target: CataloguedLifecycleTarget,
        availability_batch: &AvailabilityBatch,
        attachment_base: AttachmentStoreSnapshot,
        mut attachment_target: AttachmentStoreSnapshot,
    ) -> Result<LifecycleTransaction> {
        let retires = availability_batch
            .operations()
            .iter()
            .any(|operation| matches!(operation, AvailabilityBatchOperation::Retire));
        let availability_state = if retires {
            None
        } else {
            Some(
                self.availability_management_state(target.instance_id)
                    .await?,
            )
        };
        let effective_batch = if retires
            || matches!(
                availability_state,
                Some(AvailabilityManagementState::Managed)
            ) {
            availability_batch.clone()
        } else {
            debug_assert!(matches!(
                availability_state,
                Some(
                    AvailabilityManagementState::PendingInitial
                        | AvailabilityManagementState::LegacyUnmanaged
                )
            ));
            let inherited_always_on = target
                .catalog_base
                .instances
                .get(&target.instance_id)
                .is_some_and(|record| record.pinned)
                || target
                    .catalog_target
                    .instances
                    .get(&target.instance_id)
                    .is_some_and(|record| record.pinned);
            let mut evidence = Self::compatibility_evidence_for_target(
                &attachment_target,
                &target,
                availability_batch.effective_at(),
            );
            Self::retain_explicit_attachment_owners_for_initial_migration(
                &mut evidence,
                availability_batch,
            )?;
            let plan = plan_project_lifecycle_migration(
                inherited_always_on,
                &evidence,
                availability_batch.effective_at(),
            )?;

            for path in Self::catalogued_lifecycle_paths(&target) {
                if Self::attachment_path_can_initialize_target(&attachment_target, &target, &path)
                    || path == Self::canonicalize_path(&target.path)
                {
                    attachment_target.replace_project(&path, Vec::new(), false);
                }
            }
            Self::claim_compatibility_projection(
                &mut attachment_target,
                &target.path,
                target.instance_id,
                plan.compatibility_attachments,
                plan.compatibility_manually_stopped,
                availability_batch.effective_at(),
            );

            let mut combined = plan.availability_batch;
            let mut final_always_on = plan.always_on;
            for operation in availability_batch.operations() {
                if let AvailabilityBatchOperation::SetAlwaysOn(enabled) = operation {
                    final_always_on = *enabled;
                }
                combined.push(operation.clone());
            }
            if let Some(record) = target.catalog_target.instances.get_mut(&target.instance_id) {
                record.pinned = final_always_on;
            }
            combined
        };
        let mut availability = self.load_availability(target.instance_id).await?;
        let prepared = availability.prepare_batch(&effective_batch).await?;
        Ok(LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_batch.effective_at(),
            Some(CatalogTransactionImages::new(
                target.catalog_base,
                target.catalog_target,
            )?),
            vec![prepared],
            AttachmentTransactionImages::new(attachment_base, attachment_target),
        )?)
    }

    fn attachment_demands_for_target(
        snapshot: &AttachmentStoreSnapshot,
        target: &CataloguedLifecycleTarget,
        project_paths: &BTreeSet<PathBuf>,
        include_deferred: bool,
    ) -> Result<BTreeSet<DemandKey>> {
        project_paths
            .iter()
            .filter(|project_path| {
                if include_deferred {
                    Self::attachment_path_can_initialize_target(snapshot, target, project_path)
                } else {
                    Self::attachment_path_is_owned_by_target(snapshot, target, project_path)
                }
            })
            .flat_map(|project_path| snapshot.project(project_path).attachments)
            .map(|attachment| attachment.source)
            .filter_map(
                |attachment| match availability_demand_for_attachment_source(&attachment) {
                    Ok(Some(demand)) => Some(Ok(demand)),
                    Ok(None) => None,
                    Err(error) => Some(Err(error)),
                },
            )
            .collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }

    fn removed_manual_cli_demands(
        base: &AttachmentStoreSnapshot,
        target: &AttachmentStoreSnapshot,
        project_paths: &BTreeSet<PathBuf>,
    ) -> Result<BTreeSet<DemandKey>> {
        project_paths
            .iter()
            .flat_map(|path| {
                let retained = target.project(path).attachments;
                base.project(path)
                    .attachments
                    .into_iter()
                    .filter(move |attachment| !retained.contains(attachment))
            })
            .filter_map(|attachment| match &attachment.source {
                AttachmentSource::ManualCLI(session) => Some(manual_cli_session_demand(session)),
                AttachmentSource::Editor { .. }
                | AttachmentSource::CLI { .. }
                | AttachmentSource::Runtime
                | AttachmentSource::Pin => None,
            })
            .collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }

    fn live_owner_renewal_operations(
        demands: &BTreeSet<DemandKey>,
    ) -> Vec<AvailabilityBatchOperation> {
        demands
            .iter()
            .cloned()
            .map(AvailabilityBatchOperation::RevalidateDemand)
            .collect()
    }

    pub async fn project_attach(
        &self,
        project_path: PathBuf,
        source: AttachmentSource,
    ) -> Result<()> {
        Box::pin(self.project_attach_with_convergence(
            project_path,
            source,
            true,
            AttachmentDemandActivity::Compatibility,
        ))
        .await
        .map(drop)
    }

    pub(crate) async fn project_attach_from_ipc(
        &self,
        project_path: PathBuf,
        source: AttachmentSource,
        standalone: bool,
    ) -> Result<()> {
        let converge_after_publication =
            standalone || !matches!(&source, AttachmentSource::CLI { .. });
        Box::pin(self.project_attach_with_convergence(
            project_path,
            source,
            converge_after_publication,
            AttachmentDemandActivity::Compatibility,
        ))
        .await
        .map(drop)
    }

    pub(crate) async fn editor_ensure_project(
        &self,
        project_path: PathBuf,
        editor: &EditorSession,
    ) -> Result<EnsureProjectResult> {
        let project_path = Self::normalize_ensure_project_root(project_path).await?;
        self.wait_for_https_proxy_listener().await?;
        Box::pin(self.project_attach_with_convergence(
            project_path,
            editor.attachment_source(),
            true,
            AttachmentDemandActivity::SemanticEnsure,
        ))
        .await?
        .context("semantic editor ensure completed without a readiness result")
    }

    pub(crate) async fn editor_renew_project(
        &self,
        project_path: &Path,
        editor: &EditorSession,
    ) -> Result<bool> {
        let project_path = Self::normalize_ensure_project_root(project_path.to_path_buf()).await?;
        let source = editor.attachment_source();
        let demand = availability_demand_for_attachment_source(&source)?
            .context("VS Code editor session did not produce an availability demand")?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let transition_guard = self.attachment_transition_lock.lock().await;
            self.ensure_accepting_lifecycle_requests()?;
            let initial_target = self
                .resolve_lifecycle_target(&project_path)
                .await?
                .into_catalogued()
                .context("VS Code editor project is not registered in the identity catalog")?;
            let expected_instance = initial_target.instance_id;
            let publication_guard = self.lifecycle_publication_lock.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let target = self
                .resolve_lifecycle_target(&project_path)
                .await?
                .into_catalogued()
                .context("VS Code editor project is not registered in the identity catalog")?;
            anyhow::ensure!(
                target.instance_id == expected_instance,
                "project identity changed during editor heartbeat publication"
            );

            let effective_at = self.availability_now();
            let mut availability = self.load_availability(expected_instance).await?;
            let renews_live_owner = availability
                .snapshot()
                .await?
                .live_demands_at(effective_at)
                .any(|lease| lease.key() == &demand);
            let attachment_base = self.attachments.lock().await.snapshot();
            let mut attachment_target = attachment_base.clone();
            if renews_live_owner {
                let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
                let mut refreshed = false;
                for path in lifecycle_paths {
                    if Self::attachment_path_is_owned_by_target(&attachment_base, &target, &path) {
                        refreshed |=
                            attachment_target.refresh_attachment(&path, &source, effective_at);
                    }
                }
                anyhow::ensure!(
                    refreshed,
                    "live VS Code window demand has no matching compatibility owner"
                );
            }
            let batch = AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::RenewDemand(demand));
            let transaction = self
                .prepare_project_lifecycle_transaction(
                    target,
                    &batch,
                    attachment_base,
                    attachment_target,
                )
                .await?;
            self.create_and_apply_lifecycle_transaction_locked(&transaction)
                .await?;
            drop(publication_guard);
            drop(transition_guard);
            self.converge_managed_instance_automatic(expected_instance, None, false, false)
                .await?;
            Ok(renews_live_owner)
        })
        .await
    }

    pub(crate) async fn editor_release_project(
        &self,
        project_path: PathBuf,
        editor: &EditorSession,
    ) -> Result<()> {
        let project_path = Self::normalize_ensure_project_root(project_path).await?;
        Box::pin(self.project_detach(project_path, Some(editor.attachment_source()))).await
    }

    #[allow(clippy::significant_drop_tightening)]
    async fn project_attach_with_convergence(
        &self,
        project_path: PathBuf,
        source: AttachmentSource,
        converge_after_publication: bool,
        activity: AttachmentDemandActivity,
    ) -> Result<Option<EnsureProjectResult>> {
        anyhow::ensure!(
            !matches!(&source, AttachmentSource::Runtime),
            "Runtime attachment evidence is accepted only from persisted legacy state"
        );
        anyhow::ensure!(
            !matches!(&source, AttachmentSource::ManualCLI(_)),
            "Manual CLI owners are published atomically by their paired Start request"
        );
        if matches!(&source, AttachmentSource::Pin) {
            self.registry_set_always_on(&project_path, true).await?;
            return Ok(None);
        }
        self.ensure_accepting_lifecycle_requests()?;
        let demand = availability_demand_for_attachment_source(&source)?
            .context("only editor and CLI sources may create a live project attachment")?;
        let canonical = Self::canonicalize_path(&project_path);
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        let pending_initial = match initial_resolution {
            LifecycleTargetResolution::Catalogued(_) => None,
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => {
                // First registration keeps complete config validation ahead of
                // identity publication. The new availability owner is published
                // immediately after that validated transition.
                let (_, pending) = self
                    .start_runtime(
                        canonical.clone(),
                        None,
                        false,
                        ConfigPhysicalIdentity::Git(instance_id),
                    )
                    .await?;
                Some(pending)
            }
            LifecycleTargetResolution::UnresolvedLegacy => {
                let (_, pending) = self
                    .start_runtime(
                        canonical.clone(),
                        None,
                        false,
                        ConfigPhysicalIdentity::NonGit,
                    )
                    .await?;
                Some(pending)
            }
            LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                "project attach cannot resolve `{}` because it matches multiple catalogued project instances",
                canonical.display()
            ),
        };

        let transition_guard = self.attachment_transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let expected_instance = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_catalogued()
            .context("validated project registration did not produce a catalog instance")?
            .instance_id;
        let publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let target = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_catalogued()
            .context("validated project registration did not produce a catalog instance")?;
        anyhow::ensure!(
            target.instance_id == expected_instance,
            "project identity changed during attachment publication"
        );
        let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
        let instance_id = target.instance_id;
        let effective_at = self.availability_now();
        let include_deferred = !self.availability_record_exists(instance_id).await?;
        let (attachment_base, attachment_target, renews_existing_owner) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let mut candidate = attachments.clone();
            for path in &lifecycle_paths {
                if Self::attachment_path_is_owned_by_target(&base, &target, path)
                    || (include_deferred
                        && Self::attachment_path_can_initialize_target(&base, &target, path))
                {
                    candidate.reap_stale_attachments_for_with(
                        path,
                        effective_at,
                        Self::legacy_pid_alive,
                    );
                } else if path == &canonical {
                    candidate.forget_project(path);
                }
            }
            let reaped = candidate.snapshot();
            let renews_existing_owner = Self::attachment_demands_for_target(
                &reaped,
                &target,
                &lifecycle_paths,
                include_deferred,
            )?
            .contains(&demand);
            let clears_compatibility_pause =
                !renews_existing_owner || activity == AttachmentDemandActivity::SemanticEnsure;
            for path in &lifecycle_paths {
                if Self::attachment_path_is_owned_by_target(&reaped, &target, path)
                    || (include_deferred
                        && Self::attachment_path_can_initialize_target(&reaped, &target, path))
                {
                    candidate.detach(path, &source);
                    if clears_compatibility_pause {
                        candidate.clear_stopped(path);
                    }
                }
            }
            candidate.attach(Attachment {
                project_path: canonical.clone(),
                source: source.clone(),
                created_at: effective_at,
            })?;
            candidate.set_instance_owner(&canonical, instance_id);
            if clears_compatibility_pause {
                candidate.clear_stopped(&canonical);
            }
            (base, candidate.snapshot(), renews_existing_owner)
        };
        let before_demands = Self::attachment_demands_for_target(
            &attachment_base,
            &target,
            &lifecycle_paths,
            include_deferred,
        )?;
        let after_demands = Self::attachment_demands_for_target(
            &attachment_target,
            &target,
            &lifecycle_paths,
            include_deferred,
        )?;
        let removed_manual_cli_demands = Self::removed_manual_cli_demands(
            &attachment_base,
            &attachment_target,
            &lifecycle_paths,
        )?;
        let mut batch = AvailabilityBatch::new(effective_at);
        for removed in before_demands.difference(&after_demands) {
            batch.push(AvailabilityBatchOperation::ReleaseDemand(removed.clone()));
        }
        for demand in removed_manual_cli_demands {
            // Opportunistic stale-owner reaping must retire both halves of a
            // paired Manual CLI session before the new attachment is
            // published. The process demand appears in the generic delta;
            // the session-owned Manual demand is provenance-specific.
            batch.push(AvailabilityBatchOperation::ReleaseDemand(demand));
        }
        if renews_existing_owner && activity == AttachmentDemandActivity::Compatibility {
            // Legacy ProjectAttach is also used automatically after VS Code
            // rediscovers a daemon. Keep an established owner passive so that
            // recovery cannot cross a user pause. a.3.5 splits semantic editor
            // activation/refocus from heartbeat and recovery renewal.
            let renewal = BTreeSet::from([demand]);
            for operation in Self::live_owner_renewal_operations(&renewal) {
                batch.push(operation);
            }
        } else {
            batch.push(AvailabilityBatchOperation::EnsureDemand(demand));
        }
        let transaction = self
            .prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?;
        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        drop(pending_initial);
        drop(publication_guard);
        drop(transition_guard);
        if !converge_after_publication {
            if !renews_existing_owner {
                // A new semantic owner resumes normal project management even
                // when an older field-less CLI reserves startup for its
                // immediately following Start request. Clear one-off service
                // stops at this attach boundary so a later explicit stop still
                // wins while the bounded compatibility fallback is waiting.
                let coordinator = self.availability_coordinator(instance_id).await;
                let _runtime_guard = coordinator.runtime.lock().await;
                self.clear_service_stop_suppressions(instance_id).await;
            }
            // Older CLIs publish this process owner immediately before opening
            // their streamed Start request. Keep this adapter to publication so
            // startup and its boot events remain owned by that next request. If
            // the process exits without sending Start, preserve the legacy
            // standalone command by converging after its owner is gone.
            if let AttachmentSource::CLI { pid } = source {
                self.converge_legacy_cli_after_process_exit(instance_id, pid);
            }
            return Ok(None);
        }
        if activity == AttachmentDemandActivity::SemanticEnsure {
            let coordinator = self.availability_coordinator(instance_id).await;
            let _runtime_guard = coordinator.runtime.lock().await;
            self.clear_service_stop_suppressions(instance_id).await;
            let outcome = self
                .converge_managed_instance_outcome_locked(
                    instance_id,
                    None,
                    false,
                    true,
                    SERVICE_READINESS_TIMEOUT,
                    AvailabilityRetryMode::Explicit,
                )
                .await?;
            if !matches!(outcome.decision, ConvergenceDecision::EnsureUp) {
                return Err(Self::availability_start_superseded(
                    instance_id,
                    outcome.decision,
                    &outcome.availability,
                    self.availability_now(),
                )
                .into());
            }
            self.sync_hosts()
                .await
                .context("failed to synchronize editor project domain claims")?;
            let result = self.ensure_project_result(instance_id).await?;
            let _publication_guard = self.lifecycle_publication_lock.lock().await;
            self.availability_authorizes_start_locked(instance_id)
                .await?;
            return Ok(Some(result));
        }
        if renews_existing_owner {
            self.converge_managed_instance_automatic(instance_id, None, false, false)
                .await?;
        } else {
            let coordinator = self.availability_coordinator(instance_id).await;
            let _runtime_guard = coordinator.runtime.lock().await;
            self.clear_service_stop_suppressions(instance_id).await;
            self.converge_managed_instance_locked(
                instance_id,
                None,
                false,
                false,
                SERVICE_READINESS_TIMEOUT,
            )
            .await?;
        }
        Ok(None)
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn project_detach(
        &self,
        project_path: PathBuf,
        source: Option<AttachmentSource>,
    ) -> Result<()> {
        anyhow::ensure!(
            !matches!(&source, Some(AttachmentSource::Runtime)),
            "Runtime attachment evidence is retained for the availability migration"
        );
        if matches!(&source, Some(AttachmentSource::Pin)) {
            return self.registry_set_always_on(&project_path, false).await;
        }
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(&project_path);
        let transition_guard = self.attachment_transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        let expected_resolution = initial_resolution.identity();
        let initial_target =
            initial_resolution.into_mutation_target(&canonical, "project detach")?;
        let expected_instance = initial_target.as_ref().map(|target| target.instance_id);
        let publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let resolution = self.resolve_lifecycle_target(&canonical).await?;
        anyhow::ensure!(
            resolution.identity() == expected_resolution,
            "project identity changed during attachment release"
        );
        let target = resolution.into_mutation_target(&canonical, "project detach")?;
        let lifecycle_paths = target.as_ref().map_or_else(
            || BTreeSet::from([canonical.clone()]),
            Self::catalogued_lifecycle_paths,
        );
        let effective_at = self.availability_now();
        let include_deferred = match expected_instance {
            Some(instance_id) => !self.availability_record_exists(instance_id).await?,
            None => false,
        };
        let (attachment_base, attachment_target, stop_unresolved_legacy) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let mut candidate = attachments.clone();
            let mut stop_unresolved_legacy = false;
            for path in &lifecycle_paths {
                let attributable = target.as_ref().is_none_or(|target| {
                    Self::attachment_path_is_owned_by_target(&base, target, path)
                        || (include_deferred
                            && Self::attachment_path_can_initialize_target(&base, target, path))
                });
                if !attributable {
                    continue;
                }
                let removed_last_live_owner = if let Some(source) = &source {
                    candidate.detach(path, source)
                } else {
                    candidate.detach_all_non_pin(path)
                };
                stop_unresolved_legacy |=
                    target.is_none() && removed_last_live_owner && !candidate.is_stopped(path);
                let projection = candidate.snapshot().project(path);
                if projection.attachments.is_empty() && !projection.manually_stopped {
                    candidate.clear_instance_owner(path);
                }
            }
            (base, candidate.snapshot(), stop_unresolved_legacy)
        };
        let removed_manual_cli_demands = Self::removed_manual_cli_demands(
            &attachment_base,
            &attachment_target,
            &lifecycle_paths,
        )?;
        let (before_demands, after_demands) = if let Some(target) = &target {
            (
                Self::attachment_demands_for_target(
                    &attachment_base,
                    target,
                    &lifecycle_paths,
                    include_deferred,
                )?,
                Self::attachment_demands_for_target(
                    &attachment_target,
                    target,
                    &lifecycle_paths,
                    include_deferred,
                )?,
            )
        } else {
            (BTreeSet::new(), BTreeSet::new())
        };
        let mut batch = AvailabilityBatch::new(effective_at);
        for removed in before_demands.difference(&after_demands) {
            batch.push(AvailabilityBatchOperation::ReleaseDemand(removed.clone()));
        }
        if expected_instance.is_some() {
            for demand in removed_manual_cli_demands {
                // Exact and bulk detach release only the Manual sessions
                // removed by this attachment transaction. Singleton Manual
                // policy from ForceStart or Runtime migration is independent.
                batch.push(AvailabilityBatchOperation::ReleaseDemand(demand));
            }
        }
        let transaction = if let Some(target) = target {
            self.prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?
        } else {
            let catalog = self.registry.lock().await.clone();
            LifecycleTransaction::new(
                LifecycleTransactionKind::LifecycleMutation,
                effective_at,
                Some(CatalogTransactionImages::new(catalog.clone(), catalog)?),
                Vec::new(),
                AttachmentTransactionImages::new(attachment_base, attachment_target),
            )?
        };
        if stop_unresolved_legacy {
            drop(publication_guard);
            self.stop_unresolved_project_and_publish_attachment_transaction(
                &canonical,
                expected_resolution,
                &transaction,
            )
            .await?;
            drop(transition_guard);
            return Ok(());
        }

        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        drop(publication_guard);
        drop(transition_guard);
        if let Some(instance_id) = expected_instance {
            self.converge_managed_instance_automatic(instance_id, None, false, false)
                .await?;
        }
        Ok(())
    }

    async fn reconcile_legacy_attachment_project(&self, project_path: PathBuf) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(&project_path);
        let transition_guard = self.attachment_transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        if matches!(
            initial_resolution,
            LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous
        ) {
            return Ok(());
        }
        let expected_resolution = initial_resolution.identity();
        let expected_instance = initial_resolution.catalogued_instance_id();
        let publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let resolution = self.resolve_lifecycle_target(&canonical).await?;
        if matches!(
            resolution,
            LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous
        ) {
            return Ok(());
        }
        anyhow::ensure!(
            resolution.identity() == expected_resolution,
            "project identity changed during compatibility attachment reconciliation"
        );
        let target = resolution.into_catalogued();
        let lifecycle_paths = target.as_ref().map_or_else(
            || BTreeSet::from([canonical.clone()]),
            Self::catalogued_lifecycle_paths,
        );
        let effective_at = self.availability_now();
        let include_deferred = match expected_instance {
            Some(instance_id) => !self.availability_record_exists(instance_id).await?,
            None => false,
        };
        let (attachment_base, attachment_target, renewed_demands, stop_unresolved_legacy) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let evidence = lifecycle_paths
                .iter()
                .filter(|path| {
                    target.as_ref().is_none_or(|target| {
                        Self::attachment_path_is_owned_by_target(&base, target, path)
                            || (include_deferred
                                && Self::attachment_path_can_initialize_target(&base, target, path))
                    })
                })
                .map(|path| {
                    base.compatibility_evidence_at(path, effective_at, Self::legacy_pid_alive)
                })
                .collect::<Vec<_>>();
            let mut candidate = base.clone();
            let mut renewed_demands = BTreeSet::new();
            let mut stop_unresolved_legacy = false;
            for evidence in evidence {
                let projected_owner_before_reap = evidence
                    .attachments
                    .iter()
                    .any(|item| !matches!(item.attachment.source, AttachmentSource::Runtime));
                for item in evidence.attachments {
                    if !item.alive {
                        candidate.remove_exact_attachment(&evidence.project_path, &item.attachment);
                        continue;
                    }
                    if matches!(
                        item.attachment.source,
                        AttachmentSource::CLI { .. }
                            | AttachmentSource::ManualCLI(_)
                            | AttachmentSource::Editor { pid: Some(_), .. }
                    ) && let Some(demand) =
                        availability_demand_for_attachment_source(&item.attachment.source)?
                    {
                        renewed_demands.insert(demand);
                        if let AttachmentSource::ManualCLI(session) = &item.attachment.source {
                            renewed_demands.insert(manual_cli_session_demand(session)?);
                        }
                    }
                }
                let projection = candidate.project(&evidence.project_path);
                let projected_owner_after_reap = projection
                    .attachments
                    .iter()
                    .any(|attachment| !matches!(attachment.source, AttachmentSource::Runtime));
                stop_unresolved_legacy |= target.is_none()
                    && projected_owner_before_reap
                    && !projected_owner_after_reap
                    && !projection.manually_stopped;
                if projection.attachments.is_empty() && !projection.manually_stopped {
                    candidate.clear_instance_owner(&evidence.project_path);
                }
            }
            (base, candidate, renewed_demands, stop_unresolved_legacy)
        };
        let (before_demands, after_demands) = if let Some(target) = &target {
            (
                Self::attachment_demands_for_target(
                    &attachment_base,
                    target,
                    &lifecycle_paths,
                    include_deferred,
                )?,
                Self::attachment_demands_for_target(
                    &attachment_target,
                    target,
                    &lifecycle_paths,
                    include_deferred,
                )?,
            )
        } else {
            (BTreeSet::new(), BTreeSet::new())
        };
        let removed_manual_cli_demands = Self::removed_manual_cli_demands(
            &attachment_base,
            &attachment_target,
            &lifecycle_paths,
        )?;
        let mut batch = AvailabilityBatch::new(effective_at);
        for removed in before_demands.difference(&after_demands) {
            batch.push(AvailabilityBatchOperation::ReleaseDemand(removed.clone()));
        }
        if expected_instance.is_some() {
            for demand in removed_manual_cli_demands {
                batch.push(AvailabilityBatchOperation::ReleaseDemand(demand));
            }
        }
        let live_demands = renewed_demands
            .intersection(&after_demands)
            .cloned()
            .collect::<BTreeSet<_>>();
        if expected_instance.is_some() {
            for operation in Self::live_owner_renewal_operations(&live_demands) {
                batch.push(operation);
            }
        }
        if batch.is_empty() && attachment_base == attachment_target {
            return Ok(());
        }
        let transaction = if let Some(target) = target {
            self.prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?
        } else {
            let catalog = self.registry.lock().await.clone();
            LifecycleTransaction::new(
                LifecycleTransactionKind::LifecycleMutation,
                effective_at,
                Some(CatalogTransactionImages::new(catalog.clone(), catalog)?),
                Vec::new(),
                AttachmentTransactionImages::new(attachment_base, attachment_target),
            )?
        };
        if stop_unresolved_legacy {
            drop(publication_guard);
            self.stop_unresolved_project_and_publish_attachment_transaction(
                &canonical,
                expected_resolution,
                &transaction,
            )
            .await?;
            drop(transition_guard);
            return Ok(());
        }

        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        drop(publication_guard);
        drop(transition_guard);
        Ok(())
    }

    pub async fn project_force_start(&self, project_path: PathBuf) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(&project_path);
        let pending_initial = match self.resolve_lifecycle_target(&canonical).await? {
            LifecycleTargetResolution::Catalogued(target) => {
                self.retry_previous_runtime_for_instance(target.instance_id)
                    .await?;
                self.ensure_project_verified(target.instance_id).await?;
                None
            }
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => {
                let (_, pending) = self
                    .start_runtime(
                        canonical.clone(),
                        None,
                        false,
                        ConfigPhysicalIdentity::Git(instance_id),
                    )
                    .await?;
                Some(pending)
            }
            LifecycleTargetResolution::UnresolvedLegacy => {
                let (_, pending) = self
                    .start_runtime(
                        canonical.clone(),
                        None,
                        false,
                        ConfigPhysicalIdentity::NonGit,
                    )
                    .await?;
                Some(pending)
            }
            LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                "project start cannot resolve `{}` because it matches multiple catalogued project instances",
                canonical.display()
            ),
        };
        let transition_guard = self.attachment_transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let expected_instance = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_catalogued()
            .context("validated project registration did not produce a catalog instance")?
            .instance_id;
        let coordinator = self.availability_coordinator(expected_instance).await;
        let availability_guard = coordinator.runtime.lock().await;
        let publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let target = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_catalogued()
            .context("validated project registration did not produce a catalog instance")?;
        anyhow::ensure!(
            target.instance_id == expected_instance,
            "project identity changed during forced start"
        );
        let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
        let instance_id = target.instance_id;
        let effective_at = self.availability_now();
        let include_deferred = !self.availability_record_exists(instance_id).await?;
        let (attachment_base, attachment_target) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let mut candidate = attachments.clone();
            for path in &lifecycle_paths {
                if Self::attachment_path_is_owned_by_target(&base, &target, path)
                    || (include_deferred
                        && Self::attachment_path_can_initialize_target(&base, &target, path))
                {
                    candidate.clear_stopped(path);
                } else if path == &canonical {
                    candidate.forget_project(path);
                }
            }
            (base, candidate.snapshot())
        };
        let batch = AvailabilityBatch::new(effective_at).with_operation(
            AvailabilityBatchOperation::EnsureDemand(DemandKey::manual_cli()),
        );
        let transaction = self
            .prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?;
        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        self.clear_service_stop_suppressions(instance_id).await;
        drop(pending_initial);
        drop(publication_guard);
        drop(availability_guard);
        drop(transition_guard);
        self.converge_managed_instance(instance_id, None, false, false)
            .await?;
        Ok(())
    }

    pub async fn project_force_stop(&self, project_path: PathBuf) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(&project_path);
        let transition_guard = self.attachment_transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        let expected_resolution = initial_resolution.identity();
        let publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let resolution = self.resolve_lifecycle_target(&canonical).await?;
        anyhow::ensure!(
            resolution.identity() == expected_resolution,
            "project identity changed during forced stop"
        );
        let target = resolution
            .into_mutation_target(&canonical, "project stop")?
            .context("project stop requires a catalogued project instance")?;
        let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
        let instance_id = target.instance_id;
        let effective_at = self.availability_now();
        let include_deferred = !self.availability_record_exists(instance_id).await?;
        let (attachment_base, attachment_target) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let mut candidate = attachments.clone();
            for path in &lifecycle_paths {
                if Self::attachment_path_is_owned_by_target(&base, &target, path)
                    || (include_deferred
                        && Self::attachment_path_can_initialize_target(&base, &target, path))
                {
                    candidate.clear_stopped(path);
                } else if path == &canonical {
                    candidate.forget_project(path);
                }
            }
            candidate.mark_stopped(&canonical);
            candidate.set_instance_owner(&canonical, instance_id);
            (base, candidate.snapshot())
        };
        let batch = AvailabilityBatch::new(effective_at)
            .with_operation(AvailabilityBatchOperation::PauseProject);
        let transaction = self
            .prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?;
        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        drop(publication_guard);
        drop(transition_guard);
        self.converge_managed_instance(instance_id, None, false, false)
            .await?;
        Ok(())
    }

    /// Acquire or renew one semantic demand and return only after the project
    /// has converged to authoritative readiness.
    pub async fn ensure_project(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
    ) -> Result<EnsureProjectResult> {
        self.ensure_project_with_trusted_launch_path(project_path, demand, None, None, false, None)
            .await
    }

    /// Inspect the project selected by private ambient agent context.
    ///
    /// The operation may persist the first conversation-to-instance binding
    /// for an already registered project. It never creates availability
    /// demand, registers a new project, or starts services.
    pub(crate) async fn agent_inspect_project(
        &self,
        context: &AgentWorkspaceContext,
    ) -> Result<AgentProjectStatus> {
        let workspace = resolve_agent_workspace(context).await?;
        let discovery = Registry::discover(workspace.clone()).await?;
        let registered_instance = {
            let registry = self.registry.lock().await;
            Self::validate_agent_binding_target(&registry, &context.conversation, &discovery)?;
            Self::registered_instance_for_discovery(&registry, &discovery)
        };

        if let Some(instance_id) = registered_instance {
            if self
                .reconcile_and_bind_agent_conversation(
                    &context.conversation,
                    &discovery,
                    instance_id,
                )
                .await?
            {
                self.agent_project_status_for_instance(instance_id).await
            } else {
                self.agent_unregistered_project_status(discovery).await
            }
        } else {
            self.agent_unregistered_project_status(discovery).await
        }
    }

    /// Ensure the project selected by private ambient agent context.
    ///
    /// Conversation ownership is derived server-side after authenticating the
    /// locald MCP adapter. The binding is durable before the availability
    /// demand is published.
    pub(crate) async fn agent_ensure_project(
        &self,
        context: &AgentWorkspaceContext,
        trusted_launch_path: Option<String>,
    ) -> Result<AgentProjectStatus> {
        let workspace = resolve_agent_workspace(context).await?;
        let discovery = Registry::discover(workspace.clone()).await?;
        {
            let registry = self.registry.lock().await;
            Self::validate_agent_binding_target(&registry, &context.conversation, &discovery)?;
        }
        let demand = DemandKey::agent_conversation_key(&context.conversation)
            .map_err(|error| anyhow::anyhow!("invalid agent demand identity: {error}"))?;
        self.ensure_project_with_trusted_launch_path(
            workspace,
            demand,
            trusted_launch_path,
            None,
            false,
            Some(context.conversation.clone()),
        )
        .await?;
        let instance_id = {
            let registry = self.registry.lock().await;
            registry
                .agent_binding(&context.conversation)
                .context("agent ensure completed without a durable conversation binding")?
        };
        self.agent_project_status_for_instance(instance_id).await
    }

    fn registered_instance_for_discovery(
        registry: &Registry,
        discovery: &ProjectDiscovery,
    ) -> Option<ProjectInstanceId> {
        match discovery.git_project_instance_id() {
            Some(instance_id) => registry
                .instances
                .contains_key(&instance_id)
                .then_some(instance_id),
            None => Self::non_git_instance_for_path(registry, discovery.project_root()),
        }
    }

    fn non_git_instance_for_path(registry: &Registry, path: &Path) -> Option<ProjectInstanceId> {
        registry
            .instances
            .iter()
            .filter(|(_, record)| matches!(record.origin, ProjectInstanceOrigin::NonGit))
            .filter(|(_, record)| {
                record.current_path.as_deref() == Some(path) || record.last_known_path == path
            })
            .max_by_key(|(id, record)| {
                (
                    record.current_path.as_deref() == Some(path),
                    record.last_seen,
                    **id,
                )
            })
            .map(|(id, _)| *id)
    }

    fn validate_agent_binding_target(
        registry: &Registry,
        conversation: &AgentConversationKey,
        discovery: &ProjectDiscovery,
    ) -> Result<()> {
        let Some(bound_instance) = registry.agent_binding(conversation) else {
            return Ok(());
        };
        let discovered_instance = discovery
            .git_project_instance_id()
            .or_else(|| Self::non_git_instance_for_path(registry, discovery.project_root()));
        let same_target = discovered_instance == Some(bound_instance)
            || (discovered_instance.is_none()
                && registry
                    .instances
                    .get(&bound_instance)
                    .is_some_and(|record| {
                        matches!(record.origin, ProjectInstanceOrigin::NonGit)
                            && (record.current_path.as_deref() == Some(discovery.project_root())
                                || record.last_known_path == discovery.project_root())
                    }));
        if same_target {
            return Ok(());
        }
        let bound_path = registry
            .instances
            .get(&bound_instance)
            .map(|record| {
                record
                    .current_path
                    .as_deref()
                    .unwrap_or(&record.last_known_path)
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| "its original locald worktree".to_owned());
        anyhow::bail!(
            "this agent conversation is already bound to `{bound_path}`; ambient context now resolves to `{}` and cannot silently retarget the conversation",
            discovery.project_root().display()
        )
    }

    async fn bind_agent_conversation(
        &self,
        conversation: &AgentConversationKey,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let registry = self.registry.lock().await;
        match registry.agent_binding(conversation) {
            Some(bound) if bound == instance_id => return Ok(()),
            Some(_) => {
                return Err(CatalogError::AgentBindingConflict).context(
                    "agent conversation binding changed during ambient project resolution",
                );
            }
            None => {}
        }
        let catalog_base = registry.clone();
        let mut candidate = catalog_base.clone();
        candidate.bind_agent_conversation(conversation.clone(), instance_id)?;
        drop(registry);
        self.publish_catalog_transition_locked(catalog_base, candidate)
            .await
            .into_result()
            .context("failed to persist the ambient agent conversation binding")
    }

    async fn reconcile_and_bind_agent_conversation(
        &self,
        conversation: &AgentConversationKey,
        discovery: &ProjectDiscovery,
        instance_id: ProjectInstanceId,
    ) -> Result<bool> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let registry = self.registry.lock().await;
        let catalog_base = registry.clone();
        let mut candidate = catalog_base.clone();
        if !candidate.instances.contains_key(&instance_id) {
            return Ok(false);
        }
        if Self::agent_discovery_requires_reconciliation(&candidate, instance_id, discovery) {
            let reconciled = candidate
                .register_project(discovery.clone(), None)
                .context("failed to reconcile ambient project metadata")?;
            anyhow::ensure!(
                reconciled == instance_id,
                "ambient project identity changed while reconciling its catalog metadata"
            );
        }
        candidate.bind_agent_conversation(conversation.clone(), instance_id)?;
        if candidate == *registry {
            return Ok(true);
        }
        drop(registry);
        self.publish_catalog_transition_locked(catalog_base, candidate)
            .await
            .into_result()
            .context("failed to persist ambient project metadata and conversation binding")?;
        Ok(true)
    }

    fn agent_discovery_requires_reconciliation(
        registry: &Registry,
        instance_id: ProjectInstanceId,
        discovery: &ProjectDiscovery,
    ) -> bool {
        let Some(instance) = registry.instances.get(&instance_id) else {
            return true;
        };
        if instance.current_path.as_deref() != Some(discovery.project_root())
            || instance.presence != CatalogPresence::Active
        {
            return true;
        }
        match discovery {
            ProjectDiscovery::Git {
                resolved,
                branch,
                head,
            } => {
                let Some(repository) = registry.repositories.get(&resolved.identity.repository_id)
                else {
                    return true;
                };
                let Some(worktree) = registry.worktrees.get(&resolved.identity.worktree_id) else {
                    return true;
                };
                repository.current_git_dir.as_deref() != Some(&resolved.common_git_dir)
                    || repository.presence != CatalogPresence::Active
                    || worktree.current_path.as_deref() != Some(&resolved.worktree_root)
                    || worktree.presence != CatalogPresence::Active
                    || worktree.branch != *branch
                    || worktree.head != *head
            }
            ProjectDiscovery::NonGit { .. } => false,
        }
    }

    async fn agent_unregistered_project_status(
        &self,
        discovery: ProjectDiscovery,
    ) -> Result<AgentProjectStatus> {
        let project_path = discovery.project_root().to_path_buf();
        let (config, _) = self
            .load_managed_config(&project_path)
            .await
            .with_context(|| {
                format!(
                    "failed to load ambient locald project `{}`",
                    project_path.display()
                )
            })?;
        let worktree = match &discovery {
            ProjectDiscovery::Git {
                resolved,
                branch,
                head,
            } => Some(AgentWorktreeStatus {
                linked: discovery.is_linked_worktree(),
                label: resolved
                    .worktree_root
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
                domain_slug: None,
                branch: branch.clone(),
                head: head.clone(),
            }),
            ProjectDiscovery::NonGit { .. } => None,
        };
        let mut services = config
            .services
            .iter()
            .map(|(name, service)| {
                let published = service.is_published();
                AgentServiceStatus {
                    name: name.clone(),
                    service_type: locald_core::ipc::ServiceType::from(service),
                    status: if published {
                        ServiceState::ExternallyManaged
                    } else {
                        ServiceState::Stopped
                    },
                    health_status: HealthStatus::Unknown,
                    url: None,
                    publication: None,
                }
            })
            .collect::<Vec<_>>();
        services.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(AgentProjectStatus {
            registration: AgentProjectRegistration::Unregistered,
            project_path,
            project_name: Some(config.project.name),
            worktree,
            availability: None,
            services,
            urls: Vec::new(),
        })
    }

    async fn agent_project_status_for_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<AgentProjectStatus> {
        let (project_path, mut project_name, presence, worktree) = {
            let registry = self.registry.lock().await;
            let record = registry
                .instances
                .get(&instance_id)
                .context("ambient agent project is no longer catalogued")?;
            let project_path = record
                .current_path
                .clone()
                .unwrap_or_else(|| record.last_known_path.clone());
            let worktree = match record.origin {
                ProjectInstanceOrigin::Git { worktree_id } => {
                    let worktree = registry.worktrees.get(&worktree_id).with_context(
                        || "ambient agent project references missing worktree metadata",
                    )?;
                    Some(AgentWorktreeStatus {
                        linked: record.domain_slug.is_some(),
                        label: worktree.display_name.clone().or_else(|| {
                            worktree
                                .current_path
                                .as_deref()
                                .unwrap_or(&worktree.last_known_path)
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                        }),
                        domain_slug: record.domain_slug.clone(),
                        branch: worktree.branch.clone(),
                        head: worktree.head.clone(),
                    })
                }
                ProjectInstanceOrigin::NonGit => None,
            };
            (
                project_path,
                record.display_name.clone(),
                record.presence,
                worktree,
            )
        };

        let configured_services = if presence == CatalogPresence::Active {
            let (config, _) = self
                .load_managed_config(&project_path)
                .await
                .with_context(|| {
                    format!(
                        "failed to load catalogued ambient locald project `{}`",
                        project_path.display()
                    )
                })?;
            if project_name.is_none() {
                project_name = Some(config.project.name);
            }
            Some(config.services)
        } else {
            None
        };
        let service_snapshot = self
            .list_with_instance_owner_snapshot(Some(instance_id))
            .await;
        let runtime_identity = service_snapshot
            .runtime_identities
            .get(&instance_id)
            .cloned()
            .unwrap_or_else(|| AvailabilityRuntimeIdentity {
                configuration_revision: None,
                attempt_generation: 0,
                service_runtimes: BTreeMap::new(),
            });
        let mut runtime_statuses = service_snapshot
            .entries
            .into_iter()
            .map(|(_, status)| status)
            .collect::<Vec<_>>();
        runtime_statuses.sort_by(|left, right| {
            left.service_name
                .as_deref()
                .unwrap_or(&left.name)
                .cmp(right.service_name.as_deref().unwrap_or(&right.name))
        });
        let availability = self
            .project_availability_status_with_runtime_identity(
                instance_id,
                presence,
                &runtime_statuses,
                &runtime_identity,
            )
            .await?
            .or_else(|| {
                Some(Self::inactive_project_availability(
                    presence,
                    "no_availability_state",
                    "No availability demand or policy has been recorded; call `ensure_available` to start the project."
                        .to_owned(),
                ))
            })
            .map(Self::agent_safe_availability);
        let advertised_https_port = self.proxy_ports.lock().await.1;
        let mut urls = BTreeSet::new();
        let mut services = runtime_statuses
            .into_iter()
            .map(|status| {
                let name = status.service_name.unwrap_or(status.name);
                let url = if matches!(
                    status.service_type,
                    locald_core::ipc::ServiceType::Postgres | locald_core::ipc::ServiceType::Worker
                ) {
                    None
                } else if status.domain.is_some() {
                    status.url
                } else {
                    None
                };
                if let Some(url) = &url {
                    urls.insert(url.clone());
                }
                (
                    name.clone(),
                    AgentServiceStatus {
                        name,
                        service_type: status.service_type,
                        status: status.status,
                        health_status: status.health_status,
                        url,
                        publication: status.publication,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        if let Some(configured_services) = configured_services {
            for (name, service) in configured_services {
                services.entry(name.clone()).or_insert_with(|| {
                    let service_type = locald_core::ipc::ServiceType::from(&service);
                    let url = if matches!(
                        service_type,
                        locald_core::ipc::ServiceType::Postgres
                            | locald_core::ipc::ServiceType::Worker
                    ) {
                        None
                    } else {
                        let runtime_name = project_name
                            .as_deref()
                            .map(|project_name| format!("{project_name}:{name}"));
                        runtime_name
                            .as_deref()
                            .and_then(|runtime_name| {
                                self.domain_for_service(instance_id, runtime_name)
                            })
                            .and_then(|domain| {
                                advertised_https_port
                                    .map(|port| Self::agent_https_url(&domain, port))
                            })
                    };
                    if let Some(url) = &url {
                        urls.insert(url.clone());
                    }
                    AgentServiceStatus {
                        name,
                        service_type,
                        status: if service_type == locald_core::ipc::ServiceType::Published {
                            ServiceState::ExternallyManaged
                        } else {
                            ServiceState::Stopped
                        },
                        health_status: HealthStatus::Unknown,
                        url,
                        publication: None,
                    }
                });
            }
        }
        Ok(AgentProjectStatus {
            registration: AgentProjectRegistration::Registered,
            project_path,
            project_name,
            worktree,
            availability,
            services: services.into_values().collect(),
            urls: urls.into_iter().collect(),
        })
    }

    fn agent_safe_availability(
        mut availability: ProjectAvailabilityStatus,
    ) -> ProjectAvailabilityStatus {
        if availability.last_error.is_some() {
            availability.last_error = Some(
                "The last project convergence attempt failed; inspect the project logs for details."
                    .to_owned(),
            );
        }
        availability
    }

    fn agent_https_url(domain: &str, advertised_https_port: u16) -> String {
        match advertised_https_port {
            443 => format!("https://{domain}"),
            port => format!("https://{domain}:{port}"),
        }
    }

    /// Resume the active project that owns one concrete domain and wait for readiness.
    ///
    /// Domain-backed surfaces use this instead of exposing a filesystem path or
    /// starting one service outside the authoritative project lifecycle.
    pub async fn ensure_project_for_domain(&self, domain: &str) -> Result<EnsureProjectResult> {
        let domain = domain
            .parse::<DomainName>()
            .with_context(|| format!("invalid locald project domain `{domain}`"))?;
        let initial_target = {
            let index = self.domain_index.snapshot();
            match index.resolve(domain.as_str()) {
                Some(target @ DomainTarget::Service { .. }) => target.clone(),
                Some(DomainTarget::Platform { .. }) | None => {
                    anyhow::bail!("domain `{domain}` is not owned by a locald project")
                }
            }
        };
        let DomainTarget::Service {
            project_instance_id: instance_id,
            ..
        } = &initial_target
        else {
            unreachable!("the initial target was checked as a project service");
        };
        let instance_id = *instance_id;
        let project_path = self
            .active_path_for_instance(instance_id)
            .await
            .with_context(|| {
                format!(
                    "domain `{domain}` belongs to project instance {instance_id}, but that project is not available at a current path"
                )
            })?;

        let result = self
            .ensure_project(project_path, DemandKey::explicit_resume())
            .await?;

        let still_owned = {
            let index = self.domain_index.snapshot();
            domain_target_remains_compatible(&index, &domain, &initial_target)
        };
        anyhow::ensure!(
            still_owned,
            "domain `{domain}` changed targets while its project was resuming"
        );
        Ok(result)
    }

    pub(crate) async fn ensure_project_from_ipc(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
        trusted_launch_path: Option<String>,
    ) -> Result<EnsureProjectResult> {
        self.ensure_project_with_trusted_launch_path(
            project_path,
            demand,
            trusted_launch_path,
            None,
            false,
            None,
        )
        .await
    }

    pub(crate) async fn ensure_project_from_ipc_with_events(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
        trusted_launch_path: Option<String>,
        event_tx: tokio::sync::mpsc::Sender<BootEvent>,
    ) -> Result<EnsureProjectResult> {
        self.ensure_project_with_trusted_launch_path(
            project_path,
            demand,
            trusted_launch_path,
            Some(event_tx),
            true,
            None,
        )
        .await
    }

    async fn ensure_project_with_trusted_launch_path(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
        trusted_launch_path: Option<String>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        agent_conversation: Option<AgentConversationKey>,
    ) -> Result<EnsureProjectResult> {
        demand
            .validate()
            .map_err(|error| anyhow::anyhow!("invalid EnsureProject demand: {error}"))?;
        anyhow::ensure!(
            demand.kind() != DemandKind::LegacyProcessAttachment,
            "EnsureProject does not accept legacy process-attachment demands"
        );
        self.ensure_project_with_intent(
            project_path,
            EnsureProjectIntent::Demand(demand),
            trusted_launch_path,
            event_tx,
            verbose,
            agent_conversation,
        )
        .await
    }

    async fn ensure_project_with_intent(
        &self,
        project_path: PathBuf,
        intent: EnsureProjectIntent,
        trusted_launch_path: Option<String>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        agent_conversation: Option<AgentConversationKey>,
    ) -> Result<EnsureProjectResult> {
        let canonical = Self::normalize_ensure_project_root(project_path).await?;
        self.wait_for_https_proxy_listener().await?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let (instance_id, pending_initial) = self
                .resolve_or_register_ensure_project(&canonical, agent_conversation.as_ref())
                .await?;
            if matches!(&intent, EnsureProjectIntent::Demand(demand)
                if demand.kind() == DemandKind::StoppedPageResume)
            {
                // Only an explicit Resume repeats uncertain previous-process
                // cleanup. Background convergence retains its first result.
                self.retry_previous_runtime_for_instance(instance_id)
                    .await?;
                self.ensure_project_verified(instance_id).await?;
            }
            if let Some(conversation) = &agent_conversation {
                self.bind_agent_conversation(conversation, instance_id)
                    .await?;
            }

            // Runtime convergence owns the outer per-instance lock and may
            // briefly acquire lifecycle publication while it is held. Every
            // publication-first lifecycle path releases publication before it
            // waits here, preserving one-way nesting. Retain this guard through
            // final status and authorization so a service stop cannot invalidate
            // a Ready response before it is returned.
            let coordinator = self.availability_coordinator(instance_id).await;
            let _runtime_guard = coordinator.runtime.lock().await;
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.lifecycle_publication_lock.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let target = self
                .resolve_lifecycle_target(&canonical)
                .await?
                .into_catalogued()
                .context("validated project registration did not produce a catalog instance")?;
            anyhow::ensure!(
                target.instance_id == instance_id,
                "project identity changed during ensure: expected {instance_id}, discovered {}",
                target.instance_id
            );
            let mut batch = AvailabilityBatch::new(self.availability_now());
            let trusted_launch_path = if agent_conversation.is_some()
                && self
                    .trusted_launch_path_if_present(instance_id)
                    .await?
                    .is_some()
            {
                None
            } else {
                trusted_launch_path
            };
            if let Some(path) = trusted_launch_path {
                batch.push(AvailabilityBatchOperation::SetTrustedLaunchPath(Some(path)));
            }
            batch.push(match intent {
                EnsureProjectIntent::KeepAvailable => AvailabilityBatchOperation::SetAlwaysOn(true),
                EnsureProjectIntent::Demand(demand) => {
                    AvailabilityBatchOperation::EnsureDemand(demand)
                }
            });
            let durability_error = if target.catalog_base == target.catalog_target {
                let mut availability = self.load_availability(instance_id).await?;
                let was_paused = availability.snapshot().await?.is_paused();
                let (_, durability_error) =
                    Self::capture_availability_publication(availability.apply_batch(&batch).await)?;
                self.publish_publisher_pause_transition(instance_id, was_paused, false)
                    .await?;
                durability_error
            } else {
                // Discovery reactivates a catalogued instance in the target
                // image. Publish that reactivation and the new demand through
                // one replayable transaction before runtime convergence.
                let attachment_snapshot = self.attachments.lock().await.snapshot();
                let transaction = self
                    .prepare_project_lifecycle_transaction(
                        target,
                        &batch,
                        attachment_snapshot.clone(),
                        attachment_snapshot,
                    )
                    .await?;
                self.create_and_apply_lifecycle_transaction_locked(&transaction)
                    .await?;
                None
            };
            anyhow::ensure!(
                self.active_path_for_instance(instance_id).await.is_some(),
                "project instance {instance_id} is no longer active"
            );
            drop(publication_guard);

            self.clear_service_stop_suppressions(instance_id).await;
            let convergence = self
                .converge_managed_instance_outcome_locked(
                    instance_id,
                    event_tx,
                    verbose,
                    true,
                    SERVICE_READINESS_TIMEOUT,
                    AvailabilityRetryMode::Explicit,
                )
                .await;
            let outcome = Self::surface_availability_durability(convergence, durability_error)?;
            if !matches!(outcome.decision, ConvergenceDecision::EnsureUp) {
                return Err(Self::availability_start_superseded(
                    instance_id,
                    outcome.decision,
                    &outcome.availability,
                    self.availability_now(),
                )
                .into());
            }

            self.sync_hosts()
                .await
                .context("failed to synchronize ensured project domain claims")?;
            let result = self.ensure_project_result(instance_id).await?;
            let _publication_guard = self.lifecycle_publication_lock.lock().await;
            self.availability_authorizes_start_locked(instance_id)
                .await?;
            drop(pending_initial);
            Ok(result)
        })
        .await
    }

    async fn normalize_ensure_project_root(project_path: PathBuf) -> Result<PathBuf> {
        let display = project_path.display().to_string();
        tokio::task::spawn_blocking(move || {
            Self::normalize_ensure_project_root_blocking(&project_path)
        })
        .await
        .with_context(|| format!("project locator normalization task failed for `{display}`"))?
    }

    fn normalize_ensure_project_root_blocking(project_path: &Path) -> Result<PathBuf> {
        let absolute = std::path::absolute(project_path)
            .with_context(|| format!("failed to absolutize `{}`", project_path.display()))?;
        let metadata = match std::fs::metadata(&absolute) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect project locator `{}`", absolute.display())
                });
            }
        };
        let is_config_locator = absolute
            .file_name()
            .is_some_and(|name| name == "locald.toml" || name == "Procfile");
        let root_locator = match metadata {
            Some(metadata) if metadata.is_file() => {
                anyhow::ensure!(
                    is_config_locator,
                    "project locator `{}` is a file other than `locald.toml` or `Procfile`",
                    absolute.display()
                );
                absolute.parent().with_context(|| {
                    format!(
                        "project configuration file `{}` has no parent directory",
                        absolute.display()
                    )
                })?
            }
            Some(metadata) if metadata.is_dir() => absolute.as_path(),
            Some(_) => {
                anyhow::bail!(
                    "project locator `{}` is neither a directory nor a regular supported project configuration file (`locald.toml` or `Procfile`)",
                    absolute.display()
                )
            }
            None if is_config_locator => absolute.parent().with_context(|| {
                format!(
                    "project configuration file `{}` has no parent directory",
                    absolute.display()
                )
            })?,
            None => absolute.as_path(),
        };
        locald_core::normalize_project_locator(root_locator)
            .with_context(|| format!("failed to normalize `{}`", root_locator.display()))
    }

    async fn wait_for_https_proxy_listener(&self) -> Result<()> {
        tokio::time::timeout(PROXY_READINESS_TIMEOUT, async {
            loop {
                self.ensure_accepting_new_lifecycle_request()?;
                let ports_changed = self.proxy_ports_changed.notified();
                tokio::pin!(ports_changed);
                let _ = ports_changed.as_mut().enable();
                let https = self.proxy_ports.lock().await.1;
                if https.is_some() {
                    return Ok(());
                }
                ports_changed.await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "locald's HTTPS proxy listener did not become ready within {}s; inspect daemon logs and run `locald doctor`; repair standard mode with `sudo locald admin setup`, or provide valid local CA material in sandbox mode",
                PROXY_READINESS_TIMEOUT.as_secs()
            )
        })?
    }

    async fn ensure_project_result(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<EnsureProjectResult> {
        let advertised_https_port = self
            .proxy_ports
            .lock()
            .await
            .1
            .context("ensured project has no advertised HTTPS proxy listener")?;
        let (project_path, project_name) = {
            let registry = self.registry.lock().await;
            let record = registry
                .instances
                .get(&instance_id)
                .context("ensured project instance is no longer catalogued")?;
            let project_path = record
                .current_path
                .clone()
                .context("ensured project instance has no active path")?;
            (project_path, record.display_name.clone())
        };
        let mut statuses = self
            .list_with_instance_owners(Some(instance_id))
            .await
            .into_iter()
            .map(|(_, status)| status)
            .collect::<Vec<_>>();
        statuses.sort_by(|left, right| left.name.cmp(&right.name));
        anyhow::ensure!(
            !statuses.is_empty(),
            "project instance {instance_id} has no required services"
        );

        let mut urls = BTreeSet::new();
        let mut services = Vec::with_capacity(statuses.len());
        for status in statuses {
            let is_published = status.service_type == locald_core::ipc::ServiceType::Published;
            if !is_published {
                anyhow::ensure!(
                    status.status == ServiceState::Running
                        && status.health_status == HealthStatus::Healthy,
                    "service `{}` did not remain ready while finalizing EnsureProject",
                    status.name
                );
            }
            let routed_url = if status.url.is_some() {
                status.domain.as_ref().map(|domain| {
                    if advertised_https_port == 443 {
                        format!("https://{domain}")
                    } else {
                        format!("https://{domain}:{advertised_https_port}")
                    }
                })
            } else {
                None
            };
            if let Some(url) = &routed_url {
                urls.insert(url.clone());
            }
            services.push(EnsuredServiceStatus {
                name: status.name,
                service_type: status.service_type,
                status: status.status,
                health_status: status.health_status,
                url: routed_url,
                publication: status.publication,
            });
        }

        Ok(EnsureProjectResult {
            project_path,
            project_name,
            state: EnsureProjectState::Ready,
            services,
            urls: urls.into_iter().collect(),
        })
    }

    fn availability_start_superseded(
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        availability: &ProjectAvailability,
        now: SystemTime,
    ) -> AvailabilityStartSuperseded {
        let paused = availability.is_paused();
        let state = if paused {
            ProjectLifecycleState::Paused
        } else {
            match decision {
                ConvergenceDecision::EnsureDown => ProjectLifecycleState::Stopped,
                ConvergenceDecision::PreserveRuntimeUntil { .. } => {
                    ProjectLifecycleState::CoolingDown
                }
                ConvergenceDecision::EnsureUp => ProjectLifecycleState::Starting,
            }
        };
        let pause_through_generation = availability.pause_through_generation();
        let live_demands = availability
            .live_demands_at(now)
            .map(|demand| {
                (
                    demand.kind(),
                    demand.safe_label().to_owned(),
                    pause_through_generation.is_none_or(|pause| demand.generation() > pause),
                )
            })
            .collect::<Vec<_>>();
        let has_effective_demand = live_demands.iter().any(|(_, _, effective)| *effective);
        let mut reasons = Vec::new();
        if paused {
            reasons.push(AvailabilityReason {
                code: "paused".to_owned(),
                message: "The project is paused through its current activity; resume it to start a new activity generation.".to_owned(),
            });
        }
        if availability.last_convergence_error().is_some() {
            reasons.push(AvailabilityReason {
                code: "convergence_failed".to_owned(),
                message: Self::convergence_failure_reason(availability.desired_up_at(now))
                    .to_owned(),
            });
        }
        if matches!(state, ProjectLifecycleState::CoolingDown) {
            reasons.push(AvailabilityReason {
                code: "cooling_down".to_owned(),
                message: "The last demand ended; locald is preserving the runtime briefly."
                    .to_owned(),
            });
        }
        if !availability.desired_up_at(now)
            && !paused
            && !availability.always_on()
            && !has_effective_demand
        {
            reasons.push(AvailabilityReason {
                code: "no_live_demand".to_owned(),
                message:
                    "No live demand currently requires this project; resume it when you need it."
                        .to_owned(),
            });
        }
        if availability.always_on() {
            reasons.push(AvailabilityReason {
                code: "always_on".to_owned(),
                message: "Always On policy is enabled.".to_owned(),
            });
        }
        for (kind, safe_label, effective) in live_demands {
            reasons.push(AvailabilityReason {
                code: format!("demand_{}", demand_kind_code(kind)),
                message: if effective {
                    format!("{safe_label} demand is active.")
                } else {
                    format!("{safe_label} demand remains live behind the last pause.")
                },
            });
        }

        AvailabilityStartSuperseded {
            instance_id,
            decision,
            state,
            reasons,
        }
    }

    pub(crate) async fn ensure_project_superseded_result(
        &self,
        requested_path: &Path,
        error: &anyhow::Error,
    ) -> Result<Option<EnsureProjectSuperseded>> {
        let Some(superseded) = error.downcast_ref::<AvailabilityStartSuperseded>() else {
            return Ok(None);
        };
        let (project_path, project_name) = {
            let registry = self.registry.lock().await;
            registry.instances.get(&superseded.instance_id).map_or_else(
                || (requested_path.to_path_buf(), None),
                |record| {
                    (
                        record
                            .current_path
                            .clone()
                            .unwrap_or_else(|| requested_path.to_path_buf()),
                        record.display_name.clone(),
                    )
                },
            )
        };

        Ok(Some(EnsureProjectSuperseded {
            project_path,
            project_name,
            state: superseded.state,
            reasons: superseded.reasons.clone(),
        }))
    }

    /// Acquire or renew semantic availability and converge the project runtime.
    ///
    /// This is the daemon-owned primitive used by compatibility and future
    /// lifecycle IPC. Public readiness semantics are layered on it separately.
    pub async fn project_ensure_availability(
        &self,
        project_path: &Path,
        demand: DemandKey,
    ) -> Result<EnsureDemandResult> {
        let (instance_id, _) = self
            .required_availability_instance_for_path(project_path)
            .await?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.lifecycle_publication_lock.lock().await;
            self.ensure_lifecycle_publication_available()?;
            anyhow::ensure!(
                self.active_path_for_instance(instance_id).await.is_some(),
                "project instance {instance_id} is no longer active"
            );
            let mut availability = self.load_availability(instance_id).await?;
            let was_paused = availability.snapshot().await?.is_paused();
            let (result, durability_error) =
                Self::capture_availability_publication(availability.ensure_demand(demand).await)?;
            self.publish_publisher_pause_transition(instance_id, was_paused, false)
                .await?;
            drop(publication_guard);
            let coordinator = self.availability_coordinator(instance_id).await;
            let _runtime_guard = coordinator.runtime.lock().await;
            self.clear_service_stop_suppressions(instance_id).await;
            let convergence = self
                .converge_managed_instance_locked(
                    instance_id,
                    None,
                    false,
                    false,
                    SERVICE_READINESS_TIMEOUT,
                )
                .await;
            Self::surface_availability_durability(convergence, durability_error)?;
            Ok(result.expect("successful availability publication returns its demand result"))
        })
        .await
    }

    /// Passively renew a live demand without crossing a pause barrier.
    pub async fn project_renew_availability(
        &self,
        project_path: &Path,
        demand: &DemandKey,
    ) -> Result<bool> {
        let (instance_id, _) = self
            .required_availability_instance_for_path(project_path)
            .await?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.lifecycle_publication_lock.lock().await;
            self.ensure_lifecycle_publication_available()?;
            anyhow::ensure!(
                self.active_path_for_instance(instance_id).await.is_some(),
                "project instance {instance_id} is no longer active"
            );
            let mut availability = self.load_availability(instance_id).await?;
            let (result, durability_error) =
                Self::capture_availability_publication(availability.renew_demand(demand).await)?;
            drop(publication_guard);
            let convergence = self
                .converge_managed_instance_automatic(instance_id, None, false, false)
                .await;
            Self::surface_availability_durability(convergence, durability_error)?;
            Ok(matches!(result, Some(RenewDemandResult::Renewed(_))))
        })
        .await
    }

    /// Enable or disable durable Always On policy and converge the runtime.
    pub async fn project_set_always_on(&self, project_path: &Path, enabled: bool) -> Result<()> {
        self.run_admitted_availability_transition(|| async {
            self.registry_set_always_on(project_path, enabled).await
        })
        .await
    }

    /// Pause a project through its current activity generation and stop it.
    pub async fn project_pause_availability(&self, project_path: &Path) -> Result<bool> {
        let (instance_id, _) = self
            .required_availability_instance_for_path(project_path)
            .await?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.lifecycle_publication_lock.lock().await;
            self.ensure_lifecycle_publication_available()?;
            // Pause decreases authority. It must also work for a previously
            // Missing checkout whose exact saved locator is still being checked.
            // Unlike Resume, it needs a retained identity, not proof to run it.
            let pending = self.project_verification_pending(instance_id);
            let retained = self
                .registry
                .lock()
                .await
                .instances
                .contains_key(&instance_id);
            anyhow::ensure!(
                retained && (pending || self.active_path_for_instance(instance_id).await.is_some()),
                "project instance {instance_id} is no longer active"
            );
            let mut availability = self.load_availability(instance_id).await?;
            let was_paused = availability.snapshot().await?.is_paused();
            let (changed, durability_error) =
                Self::capture_availability_publication(availability.pause_project().await)?;
            self.publish_publisher_pause_transition(instance_id, was_paused, true)
                .await?;
            drop(publication_guard);
            // Pause persists even while checkout verification is pending.
            // Recorded birth/group evidence can independently stop an old
            // owned process, without touching generated files in the checkout.
            if self.project_verification_pending(instance_id) {
                let cleanup = self
                    .recover_previous_processes_for_instance(instance_id, true)
                    .await;
                return Self::surface_availability_durability(
                    cleanup.map(|()| changed.expect("published Pause result")),
                    durability_error,
                );
            }
            let convergence = self
                .converge_managed_instance(instance_id, None, false, false)
                .await;
            Self::surface_availability_durability(convergence, durability_error)?;
            Ok(changed.expect("successful availability publication returns its change result"))
        })
        .await
    }

    /// Recover a published lifecycle intent before admitting IPC, then import
    /// the legacy compatibility stores exactly once.
    pub(crate) async fn recover_and_migrate_lifecycle_state(&self) -> Result<()> {
        self.mark_catalog_projects_unverified().await;
        self.lifecycle_recovery_required
            .store(true, AtomicOrdering::Release);
        let result = Box::pin(self.recover_and_migrate_lifecycle_state_locked()).await;
        if result.is_ok() {
            // A replayed transaction may add instances to the authoritative
            // catalog. They need the same gate as instances in its base image.
            self.mark_catalog_projects_unverified().await;
        }
        self.lifecycle_recovery_required
            .store(result.is_err(), AtomicOrdering::Release);
        result
    }

    async fn recover_and_migrate_lifecycle_state_locked(&self) -> Result<()> {
        let lock_timing = locald_utils::startup::Timing::begin("lifecycle.recovery_locks");
        let _transition_guard = self.attachment_transition_lock.lock().await;
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        lock_timing.complete();
        let preflight = locald_utils::startup::measure_async(
            "lifecycle.journal_preflight",
            self.lifecycle_journal.preflight(),
        )
        .await?;
        let (transaction, marker) = preflight.into_parts();
        if let Some(mut transaction) = transaction {
            let catalog_path = self.registry.lock().await.storage_path().to_path_buf();
            transaction.normalize_catalog_storage_path(&catalog_path);
            if let Some(images) = transaction
                .catalog()
                .filter(|images| images.source_requires_v5_backup())
            {
                ensure_v5_recovery_backup(&catalog_path, &[images.base(), images.target()])
                    .await
                    .context(
                        "failed to preserve version-5 catalog evidence before lifecycle recovery",
                    )?;
            }
            locald_utils::startup::measure_async(
                "lifecycle.transaction_replay",
                self.apply_lifecycle_transaction_locked(&transaction),
            )
            .await?;
        }
        let migration_complete =
            marker.is_some() || self.lifecycle_journal.migration_marker().await?.is_some();
        if migration_complete {
            let catalog = self.registry.lock().await.clone();
            let attachments = self.attachments.lock().await.snapshot();
            validate_attachment_authority(&attachments, &catalog, "authoritative")?;
            // Completed migration establishes durable shared authority. Each
            // project's policy and checkout are verified independently before
            // activation; neither an unreadable locator nor a policy file is
            // permission to mutate the catalog or block unrelated projects.
            self.sync_hosts()
                .await
                .context("failed to reconcile domain claims after lifecycle recovery")?;
            return Ok(());
        }

        let effective_at = self.availability_now();
        let (catalog_base, catalog_path) = {
            let registry = self.registry.lock().await;
            (registry.clone(), registry.storage_path().to_path_buf())
        };
        let durable_catalog_version = catalog_schema_version(&catalog_path)
            .await
            .context("failed to inspect the catalog schema before lifecycle migration")?;
        let catalog_source_version = match durable_catalog_version {
            Some(version)
                if (2..=u64::from(locald_core::catalog::CATALOG_VERSION)).contains(&version) =>
            {
                u32::try_from(version)
                    .context("supported catalog source version does not fit in u32")?
            }
            Some(version) => anyhow::bail!(
                "durable project catalog uses unsupported schema version {version} during initial lifecycle migration"
            ),
            None => locald_core::catalog::CATALOG_VERSION,
        };
        if catalog_source_version == locald_core::catalog::CATALOG_VERSION - 1 {
            ensure_v5_recovery_backup(&catalog_path, &[&catalog_base])
                .await
                .context(
                    "failed to preserve version-5 catalog evidence before initial lifecycle migration",
                )?;
        }
        let (attachment_base, attachment_path, evidence) = {
            let attachments = self.attachments.lock().await;
            (
                attachments.snapshot(),
                attachments.storage_path().to_path_buf(),
                attachments.compatibility_evidence_at(effective_at, Self::legacy_pid_alive),
            )
        };

        self.lifecycle_journal
            .backup_v1_file(LegacyV1File::Catalog, &catalog_path)
            .await?;
        let legacy_registry_path = catalog_path
            .parent()
            .map(|parent| parent.join("registry.json"))
            .unwrap_or_else(Registry::legacy_registry_path);
        self.lifecycle_journal
            .backup_v1_file(LegacyV1File::Registry, &legacy_registry_path)
            .await?;
        self.lifecycle_journal
            .backup_v1_file(LegacyV1File::Attachments, &attachment_path)
            .await?;
        self.lifecycle_journal
            .backup_v1_file(LegacyV1File::RuntimeState, self.state_manager.path())
            .await?;

        let mut evidence_by_instance =
            BTreeMap::<ProjectInstanceId, AttachmentCompatibilityEvidence>::new();
        let mut deferred_evidence = Vec::new();
        for item in evidence {
            let Some(instance_id) =
                Self::catalog_instance_for_legacy_path(&catalog_base, &item.project_path)
            else {
                deferred_evidence.push(item);
                continue;
            };
            let entry = evidence_by_instance.entry(instance_id).or_insert_with(|| {
                AttachmentCompatibilityEvidence {
                    project_path: item.project_path.clone(),
                    attachments: Vec::new(),
                    manually_stopped: false,
                }
            });
            entry.attachments.extend(item.attachments);
            entry.manually_stopped |= item.manually_stopped;
        }

        let mut prepared_availability = Vec::with_capacity(catalog_base.instances.len());
        let mut attachment_target = AttachmentStoreSnapshot::default();
        let mut catalog_target = catalog_base.clone();
        for (instance_id, record) in &catalog_base.instances {
            let project_path = record
                .current_path
                .clone()
                .unwrap_or_else(|| record.last_known_path.clone());
            let mut evidence = evidence_by_instance.remove(instance_id).unwrap_or_else(|| {
                AttachmentCompatibilityEvidence {
                    project_path: project_path.clone(),
                    attachments: Vec::new(),
                    manually_stopped: false,
                }
            });
            let availability_file = availability_path(&self.availability_data_dir, *instance_id);
            let availability_exists = crate::path_entry_exists(&availability_file)
                .await
                .with_context(|| {
                    format!(
                        "failed to inspect availability state `{}`",
                        availability_file.display()
                    )
                })?;
            if !availability_exists {
                Self::normalize_runtime_evidence_for_initial_migration(&mut evidence, effective_at);
            }
            let plan = plan_project_lifecycle_migration(record.pinned, &evidence, effective_at)?;
            let mut availability = self.load_availability(*instance_id).await?;
            let (always_on, compatibility_attachments, compatibility_manually_stopped) =
                if availability_exists {
                    let authoritative = availability.snapshot().await?;
                    prepared_availability.push(
                        availability
                            .prepare_batch(&AvailabilityBatch::new(effective_at))
                            .await?,
                    );
                    (
                        authoritative.always_on(),
                        Self::compatibility_projection_for_existing_availability(
                            plan.compatibility_attachments,
                            &authoritative,
                        )?,
                        authoritative.is_paused(),
                    )
                } else {
                    prepared_availability
                        .push(availability.prepare_batch(&plan.availability_batch).await?);
                    (
                        plan.always_on,
                        plan.compatibility_attachments,
                        plan.compatibility_manually_stopped,
                    )
                };
            if let Some(target_record) = catalog_target.instances.get_mut(instance_id) {
                target_record.pinned = always_on;
            }
            Self::claim_compatibility_projection(
                &mut attachment_target,
                &project_path,
                *instance_id,
                compatibility_attachments,
                compatibility_manually_stopped,
                effective_at,
            );
        }
        for mut evidence in deferred_evidence {
            let evidence_path = Self::canonicalize_path(&evidence.project_path);
            let unresolved_paths = catalog_base
                .unresolved_legacy
                .keys()
                .filter(|path| Self::canonicalize_path(path) == evidence_path)
                .cloned()
                .collect::<Vec<_>>();
            let catalog_pinned = unresolved_paths.iter().any(|path| {
                catalog_base
                    .unresolved_legacy
                    .get(path)
                    .is_some_and(|record| record.pinned)
            });
            Self::normalize_runtime_evidence_for_initial_migration(&mut evidence, effective_at);
            let plan = plan_project_lifecycle_migration(catalog_pinned, &evidence, effective_at)?;
            for path in unresolved_paths {
                if let Some(record) = catalog_target.unresolved_legacy.get_mut(&path) {
                    record.pinned = plan.always_on;
                }
            }
            let mut compatibility_attachments = plan
                .compatibility_attachments
                .into_iter()
                .filter(|attachment| !matches!(attachment.source, AttachmentSource::Pin))
                .collect::<Vec<_>>();
            if let Some(runtime) = evidence
                .attachments
                .iter()
                .filter(|item| matches!(item.attachment.source, AttachmentSource::Runtime))
                .max_by_key(|item| item.attachment.created_at)
            {
                let mut runtime = runtime.attachment.clone();
                runtime.project_path.clone_from(&evidence.project_path);
                compatibility_attachments.push(runtime);
            }
            attachment_target.replace_project(
                &evidence.project_path,
                compatibility_attachments,
                plan.compatibility_manually_stopped,
            );
        }

        let transaction = LifecycleTransaction::new(
            LifecycleTransactionKind::LegacyV1Migration,
            effective_at,
            Some(CatalogTransactionImages::new_from_catalog_source(
                catalog_base,
                catalog_target,
                catalog_source_version,
            )?),
            prepared_availability,
            AttachmentTransactionImages::new(attachment_base, attachment_target),
        )?;
        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        self.sync_hosts()
            .await
            .context("failed to reconcile domain claims after lifecycle migration")
    }

    async fn create_and_apply_lifecycle_transaction_locked(
        &self,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        self.create_and_apply_lifecycle_transaction_with_catalog_outcome_locked(transaction)
            .await
            .into_result()
    }

    async fn create_and_apply_lifecycle_transaction_with_catalog_outcome_locked(
        &self,
        transaction: &LifecycleTransaction,
    ) -> CatalogPublicationOutcome {
        if let Err(error) = self.lifecycle_journal.create(transaction).await {
            self.lifecycle_recovery_required
                .store(true, AtomicOrdering::Release);
            return CatalogPublicationOutcome {
                completion: Err(error.into()),
                published_domain_index: None,
            };
        }
        self.lifecycle_recovery_required
            .store(true, AtomicOrdering::Release);
        let outcome = self
            .apply_lifecycle_transaction_with_catalog_outcome_locked(transaction)
            .await;
        if outcome.completion.is_ok() {
            self.lifecycle_recovery_required
                .store(false, AtomicOrdering::Release);
        }
        outcome
    }

    async fn apply_lifecycle_transaction_locked(
        &self,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        self.apply_lifecycle_transaction_with_catalog_outcome_locked(transaction)
            .await
            .into_result()
    }

    async fn apply_lifecycle_transaction_with_catalog_outcome_locked(
        &self,
        transaction: &LifecycleTransaction,
    ) -> CatalogPublicationOutcome {
        let mut published_domain_index = None;
        let completion: Result<()> = async {
        let id = transaction.id();
        let mut phase = transaction.phase();
        self.verify_completed_lifecycle_transaction_phases(transaction)
            .await?;

        if phase == LifecycleTransactionPhase::Prepared {
            if let Some(images) = transaction.catalog() {
                let outcome = self
                    .publish_catalog_transition_kind_locked(
                        images.base().clone(),
                        images.target().clone(),
                        false,
                        images.catalog_source_version(),
                    )
                    .await;
                let (catalog_result, published) = outcome.into_parts();
                published_domain_index = published;
                catalog_result.with_context(|| {
                    format!("failed to publish lifecycle transaction {id} catalog and domain state")
                })?;
            }
            self.lifecycle_journal
                .advance(
                    id,
                    LifecycleTransactionPhase::Prepared,
                    LifecycleTransactionPhase::CatalogPublished,
                )
                .await?;
            phase = LifecycleTransactionPhase::CatalogPublished;
        }

        if phase == LifecycleTransactionPhase::CatalogPublished {
            for prepared in transaction.availability() {
                let was_paused = prepared
                    .expected()
                    .availability()
                    .is_some_and(ProjectAvailability::is_paused);
                let is_paused = prepared
                    .target()
                    .availability()
                    .is_some_and(ProjectAvailability::is_paused);
                let mut availability = self
                    .load_availability(prepared.project_instance_id())
                    .await?;
                let publication = availability.apply_prepared_batch(prepared).await;
                let authoritative = publication.is_ok()
                    || matches!(
                        &publication,
                        Err(AvailabilityError::PublishedNotDurable { .. })
                    );
                if authoritative {
                    self.publish_publisher_pause_transition(
                            prepared.project_instance_id(),
                            was_paused,
                            is_paused,
                        )
                        .await?;
                }
                publication?;
            }
            self.lifecycle_journal
                .advance(
                    id,
                    LifecycleTransactionPhase::CatalogPublished,
                    LifecycleTransactionPhase::AvailabilityPublished,
                )
                .await?;
            phase = LifecycleTransactionPhase::AvailabilityPublished;
        }

        if phase == LifecycleTransactionPhase::AvailabilityPublished {
            let images = transaction.attachments();
            let mut attachments = self.attachments.lock().await;
            let current = attachments.snapshot();
            anyhow::ensure!(
                current == *images.base() || current == *images.target(),
                "lifecycle transaction {id} attachment base no longer matches authoritative state"
            );
            attachments
                .replace_snapshot(images.target().clone())
                .await?;
            self.lifecycle_journal
                .advance(
                    id,
                    LifecycleTransactionPhase::AvailabilityPublished,
                    LifecycleTransactionPhase::CompatibilityPublished,
                )
                .await?;
            phase = LifecycleTransactionPhase::CompatibilityPublished;
        }

        if phase == LifecycleTransactionPhase::CompatibilityPublished {
            if transaction.kind() == LifecycleTransactionKind::LegacyV1Migration {
                self.lifecycle_journal
                    .mark_migration_complete(id, transaction.effective_at())
                    .await?;
            }
            self.lifecycle_journal
                .advance(
                    id,
                    LifecycleTransactionPhase::CompatibilityPublished,
                    LifecycleTransactionPhase::Complete,
                )
                .await?;
            phase = LifecycleTransactionPhase::Complete;
        }

        if phase == LifecycleTransactionPhase::Complete {
            self.lifecycle_journal.clear(id).await?;
        }
        Ok(())
        }
        .await;
        CatalogPublicationOutcome {
            completion,
            published_domain_index,
        }
    }

    async fn verify_completed_lifecycle_transaction_phases(
        &self,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        let phase = transaction.phase();

        if phase.requires_catalog_target()
            && let Some(images) = transaction.catalog()
        {
            let current = self.registry.lock().await.clone();
            anyhow::ensure!(
                current == *images.target(),
                "lifecycle transaction {} is at phase {phase:?}, but its catalog target is not authoritative",
                transaction.id()
            );
        }
        if phase.requires_availability_targets() {
            for prepared in transaction.availability() {
                let mut availability = self
                    .load_availability(prepared.project_instance_id())
                    .await?;
                let observed = availability
                    .prepare_batch(&AvailabilityBatch::new(transaction.effective_at()))
                    .await?;
                anyhow::ensure!(
                    observed.expected() == prepared.target(),
                    "lifecycle transaction {} is at phase {phase:?}, but availability for {} is not at its target",
                    transaction.id(),
                    prepared.project_instance_id()
                );
            }
        }
        if phase.requires_compatibility_target() {
            let current = self.attachments.lock().await.snapshot();
            anyhow::ensure!(
                current == *transaction.attachments().target(),
                "lifecycle transaction {} is at phase {phase:?}, but its compatibility target is not authoritative",
                transaction.id()
            );
        }
        Ok(())
    }

    fn catalog_instance_for_legacy_path(
        catalog: &Registry,
        path: &Path,
    ) -> Option<ProjectInstanceId> {
        let path = Self::canonicalize_path(path);
        let mut candidates = BTreeSet::new();
        for (instance_id, record) in &catalog.instances {
            if record.current_path.as_deref() == Some(path.as_path())
                || Self::canonicalize_path(&record.last_known_path) == path
            {
                candidates.insert(*instance_id);
            }
        }
        if let Some(instance_id) = catalog.legacy_paths.get(&path) {
            candidates.insert(*instance_id);
        }
        (candidates.len() == 1)
            .then(|| candidates.into_iter().next())
            .flatten()
    }

    fn compatibility_attachments_for_display(
        snapshot: &AttachmentStoreSnapshot,
        project_path: &Path,
        displayed_instance: Option<ProjectInstanceId>,
    ) -> Vec<Attachment> {
        let projection = snapshot.project(project_path);
        let visible = match (projection.instance_owner, displayed_instance) {
            (Some(owner), Some(instance_id)) => owner == instance_id,
            (None, None) => true,
            _ => false,
        };
        if visible {
            projection
                .attachments
                .into_iter()
                .map(|mut attachment| {
                    match attachment.source {
                        AttachmentSource::ManualCLI(session) => {
                            // The retry-stable session UUID is daemon-owned lifecycle
                            // provenance. Compatibility status keeps the safe owner
                            // category and process label without publishing that ID.
                            attachment.source = AttachmentSource::CLI { pid: session.pid() };
                        }
                        AttachmentSource::Editor { name, .. } => {
                            // Window IDs and extension-host PIDs are private
                            // adapter provenance. Availability status already
                            // carries the safe owner category and lease.
                            attachment.source = AttachmentSource::Editor {
                                name,
                                id: "<private>".to_owned(),
                                pid: None,
                            };
                        }
                        AttachmentSource::CLI { .. }
                        | AttachmentSource::Runtime
                        | AttachmentSource::Pin => {}
                    }
                    attachment
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    fn compatibility_section_for_display(attachments: &[Attachment]) -> ProjectSection {
        if attachments.iter().any(|attachment| {
            !matches!(
                attachment.source,
                AttachmentSource::Pin | AttachmentSource::Runtime
            )
        }) {
            ProjectSection::Active
        } else if attachments
            .iter()
            .any(|attachment| matches!(attachment.source, AttachmentSource::Pin))
        {
            ProjectSection::AlwaysOn
        } else {
            ProjectSection::Recent
        }
    }

    fn legacy_pid_alive(pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
            Ok(()) | Err(nix::errno::Errno::EPERM) => true,
            Err(_) => false,
        }
    }

    fn converge_legacy_cli_after_process_exit(&self, instance_id: ProjectInstanceId, pid: u32) {
        let manager = self.clone();
        tokio::spawn(async move {
            // Historical `project attach --source cli` is a one-shot command,
            // while historical `up` keeps the same process alive and follows
            // immediately with Start. A bounded exit watch preserves the
            // otherwise wire-identical standalone command without retaining a
            // task for the lifetime of a log-following owner.
            for _ in 0..40 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if manager.is_shutting_down() {
                    return;
                }
                if Self::legacy_pid_alive(pid) {
                    continue;
                }
                if let Err(error) = manager
                    .converge_managed_instance_automatic(instance_id, None, false, false)
                    .await
                    && !manager.is_shutting_down()
                {
                    warn!(
                        "Failed to converge field-less CLI attachment for project instance {instance_id} after process {pid} exited: {error:#}"
                    );
                }
                return;
            }
        });
    }

    /// Re-evaluate one availability-managed project from authoritative state.
    ///
    /// Returns `None` while the project still uses the legacy lifecycle model.
    pub async fn converge_project_availability(
        &self,
        project_path: &Path,
    ) -> Result<Option<ConvergenceDecision>> {
        let Some((instance_id, _)) = self.availability_instance_for_path(project_path).await else {
            return Ok(None);
        };
        if !self.availability_is_managed(instance_id).await? {
            return Ok(None);
        }
        self.converge_managed_instance_automatic(instance_id, None, false, false)
            .await
            .map(Some)
    }

    pub async fn remove_project(&self, project_path: &Path) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(project_path);
        let lifecycle_guard = self.attachment_transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        let expected_resolution = initial_resolution.identity();
        let initial_target =
            initial_resolution.into_mutation_target(&canonical, "project removal")?;
        let expected_instance = initial_target.as_ref().map(|target| target.instance_id);
        let availability_guard = if let Some(instance_id) = expected_instance {
            let coordinator = self.availability_coordinator(instance_id).await;
            Some(coordinator.runtime.clone().lock_owned().await)
        } else {
            None
        };

        let mut transition_paths = BTreeSet::from([canonical.clone()]);
        if let Some(target) = &initial_target {
            transition_paths.extend(Self::catalogued_lifecycle_paths(target));
            transition_paths.extend(
                self.services
                    .lock()
                    .await
                    .values()
                    .filter(|service| service.instance_id == target.instance_id)
                    .map(|service| Self::canonicalize_path(&service.path)),
            );
        }
        let transition_guards = self.lock_config_transition_paths(&transition_paths).await;
        let runtime_projection_guard = self.runtime_projection_lock.read().await;
        let publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;

        let resolution = self.resolve_lifecycle_target(&canonical).await?;
        anyhow::ensure!(
            resolution.identity() == expected_resolution,
            "project identity changed while removal was waiting for lifecycle ownership; retry the removal"
        );
        let target = resolution.into_mutation_target(&canonical, "project removal")?;
        if let Some(target) = &target {
            anyhow::ensure!(
                Self::catalogued_lifecycle_paths(target).is_subset(&transition_paths),
                "project paths changed while removal was waiting for lifecycle ownership; retry the removal"
            );
        }

        let mut retired_paths = transition_paths.iter().cloned().collect::<HashSet<_>>();
        let effective_at = self.availability_now();
        let transaction = if let Some(mut target) = target {
            target.catalog_target.unregister_project(&canonical)?;
            let surviving_paths = Self::catalog_paths(&target.catalog_target);
            retired_paths.retain(|path| !surviving_paths.contains(path));
            let attachment_base = self.attachments.lock().await.snapshot();
            let mut attachment_target = attachment_base.clone();
            for path in &retired_paths {
                attachment_target.replace_project(path, Vec::new(), false);
            }
            let owned_paths = attachment_base
                .instance_owners
                .iter()
                .filter_map(|(path, owner)| (*owner == target.instance_id).then_some(path.clone()))
                .collect::<Vec<_>>();
            for path in owned_paths {
                attachment_target.replace_project(&path, Vec::new(), false);
            }
            self.stop_project_instance_locked(target.instance_id)
                .await?;
            let batch = AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::Retire);
            self.prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?
        } else {
            let (catalog_base, mut catalog_target) = {
                let registry = self.registry.lock().await;
                (registry.clone(), registry.clone())
            };
            catalog_target.unregister_project(&canonical)?;
            let surviving_paths = Self::catalog_paths(&catalog_target);
            retired_paths.retain(|path| !surviving_paths.contains(path));
            let attachment_base = self.attachments.lock().await.snapshot();
            let mut attachment_target = attachment_base.clone();
            for path in &retired_paths {
                attachment_target.replace_project(path, Vec::new(), false);
            }
            self.stop_project_locked(&canonical).await?;
            LifecycleTransaction::new(
                LifecycleTransactionKind::LifecycleMutation,
                effective_at,
                Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
                Vec::new(),
                AttachmentTransactionImages::new(attachment_base, attachment_target),
            )?
        };
        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        if let Some(instance_id) = expected_instance {
            self.clear_service_stop_suppressions(instance_id).await;
        }

        if let Some(instance_id) = expected_instance {
            self.retire_config_reload_paths(retired_paths, HashSet::from([instance_id]))
                .await;
            let mut services = self.services.lock().await;
            services.retain(|_, service| service.instance_id != instance_id);
            self.retire_log_buffers_for_instance(instance_id);
            drop(services);
            self.listener_runtimes
                .lock()
                .await
                .retain(|key, _| key.instance() != instance_id);
        } else {
            let (surviving_keys, retired_instances) = {
                let mut services = self.services.lock().await;
                let removed_instances = services
                    .values()
                    .filter(|service| Self::canonicalize_path(&service.path) == canonical)
                    .map(|service| service.instance_id)
                    .collect::<HashSet<_>>();
                services.retain(|_, service| Self::canonicalize_path(&service.path) != canonical);
                let surviving_instances = services
                    .values()
                    .map(|service| service.instance_id)
                    .collect::<HashSet<_>>();
                let retired_instances = removed_instances
                    .difference(&surviving_instances)
                    .copied()
                    .collect::<HashSet<_>>();
                for instance_id in &retired_instances {
                    self.retire_log_buffers_for_instance(*instance_id);
                }
                (
                    services.keys().cloned().collect::<HashSet<_>>(),
                    retired_instances,
                )
            };
            self.retire_config_reload_paths(retired_paths, retired_instances)
                .await;
            self.listener_runtimes
                .lock()
                .await
                .retain(|key, _| surviving_keys.contains(key));
        }
        self.persist_state().await;
        drop(publication_guard);
        drop(runtime_projection_guard);
        drop(transition_guards);
        drop(availability_guard);
        drop(lifecycle_guard);
        Ok(())
    }

    #[cfg(test)]
    async fn project_availability_status(
        &self,
        instance_id: ProjectInstanceId,
        presence: CatalogPresence,
        services: &[ServiceStatus],
    ) -> Result<Option<ProjectAvailabilityStatus>> {
        let runtime_identity = self.availability_runtime_identity(instance_id).await;
        self.project_availability_status_with_runtime_identity(
            instance_id,
            presence,
            services,
            &runtime_identity,
        )
        .await
    }

    async fn project_availability_status_with_runtime_identity(
        &self,
        instance_id: ProjectInstanceId,
        presence: CatalogPresence,
        services: &[ServiceStatus],
        runtime_identity: &AvailabilityRuntimeIdentity,
    ) -> Result<Option<ProjectAvailabilityStatus>> {
        if self.project_verification_pending(instance_id) {
            return Ok(Some(self.pending_project_verification_status(instance_id)));
        }
        if !self.availability_record_exists(instance_id).await? {
            return Ok(None);
        }

        let now = self.availability_now();
        let mut store = self.load_availability(instance_id).await?;
        let availability = store.snapshot().await?;
        let pause_through_generation = availability.pause_through_generation();
        let live_demands = availability
            .live_demands_at(now)
            .map(|demand| {
                (
                    AvailabilityDemandStatus {
                        kind: demand.kind(),
                        safe_label: demand.safe_label().to_owned(),
                        expires_at: demand.expires_at(),
                    },
                    pause_through_generation.is_none_or(|pause| demand.generation() > pause),
                )
            })
            .collect::<Vec<_>>();
        let has_effective_demand = live_demands.iter().any(|(_, effective)| *effective);
        let suppressed_keys = self
            .service_stop_suppressions
            .lock()
            .await
            .iter()
            .filter(|key| key.instance() == instance_id)
            .cloned()
            .collect::<Vec<_>>();
        let suppressed = {
            let loaded_services = self.services.lock().await;
            suppressed_keys
                .iter()
                .filter_map(|key| {
                    loaded_services
                        .get(key)
                        .map(|service| Self::service_display_name(key, service))
                })
                .collect::<HashSet<_>>()
        };
        let managed_services = services
            .iter()
            .filter(|service| service.service_type != locald_core::ipc::ServiceType::Published)
            .collect::<Vec<_>>();
        let has_published_service = services
            .iter()
            .any(|service| service.service_type == locald_core::ipc::ServiceType::Published);
        let unsuppressed = managed_services
            .iter()
            .copied()
            .filter(|service| !suppressed.contains(&service.name))
            .collect::<Vec<_>>();
        let runtime_running = managed_services
            .iter()
            .any(|service| service.status == ServiceState::Running);
        let runtime_ready = suppressed.is_empty()
            && (!managed_services.is_empty() || has_published_service)
            && managed_services.iter().all(|service| {
                service.status == ServiceState::Running
                    && service.health_status == HealthStatus::Healthy
            });
        let runtime_starting = unsuppressed.iter().any(|service| {
            service.status == ServiceState::Building
                || service.health_status == HealthStatus::Starting
        });
        let desired = availability.desired_up_at(now);
        let paused = availability.is_paused();
        let recovered_runtime = presence == CatalogPresence::Active
            && desired
            && runtime_ready
            && self.availability_runtime_recovery_matches(instance_id, runtime_identity);
        let last_error = (!recovered_runtime)
            .then(|| availability.last_convergence_error().map(ToOwned::to_owned))
            .flatten();
        let convergence_failed = desired && last_error.is_some();
        let retry_deadline = convergence_failed
            .then(|| self.availability_retry_deadline(instance_id))
            .flatten();
        let state = if presence == CatalogPresence::Missing {
            ProjectLifecycleState::Missing
        } else if paused {
            ProjectLifecycleState::Paused
        } else if desired {
            if last_error.is_some() {
                ProjectLifecycleState::Failed
            } else if runtime_ready {
                ProjectLifecycleState::Ready
            } else if !suppressed.is_empty() {
                ProjectLifecycleState::Degraded
            } else if runtime_starting || !runtime_running {
                ProjectLifecycleState::Starting
            } else {
                ProjectLifecycleState::Degraded
            }
        } else if runtime_running {
            if availability.shutdown_deferred_at(now) {
                ProjectLifecycleState::CoolingDown
            } else {
                ProjectLifecycleState::Degraded
            }
        } else {
            ProjectLifecycleState::Stopped
        };

        let mut reasons = Vec::new();
        if presence == CatalogPresence::Missing {
            reasons.push(AvailabilityReason {
                code: "missing".to_owned(),
                message: "The catalogued project worktree is missing.".to_owned(),
            });
        }
        if paused {
            reasons.push(AvailabilityReason {
                code: "paused".to_owned(),
                message: "The project is paused through its current activity; resume it to start a new activity generation.".to_owned(),
            });
        }
        if last_error.is_some() {
            reasons.push(AvailabilityReason {
                code: "convergence_failed".to_owned(),
                message: Self::convergence_failure_reason(desired).to_owned(),
            });
        }
        if !suppressed.is_empty() {
            reasons.push(AvailabilityReason {
                code: "service_override".to_owned(),
                message: format!(
                    "{} service-level stop override{} active.",
                    suppressed.len(),
                    if suppressed.len() == 1 {
                        " is"
                    } else {
                        "s are"
                    }
                ),
            });
        }
        if matches!(state, ProjectLifecycleState::CoolingDown) {
            reasons.push(AvailabilityReason {
                code: "cooling_down".to_owned(),
                message: "The last demand ended; locald is preserving the runtime briefly."
                    .to_owned(),
            });
        }
        if matches!(state, ProjectLifecycleState::Degraded) && !desired {
            reasons.push(AvailabilityReason {
                code: "runtime_above_desired_state".to_owned(),
                message: "The runtime is still up while locald converges it toward stopped."
                    .to_owned(),
            });
        }
        if !desired
            && !paused
            && !availability.always_on()
            && !has_effective_demand
            && presence == CatalogPresence::Active
        {
            reasons.push(AvailabilityReason {
                code: "no_live_demand".to_owned(),
                message:
                    "No live demand currently requires this project; resume it when you need it."
                        .to_owned(),
            });
        }
        if availability.always_on() {
            reasons.push(AvailabilityReason {
                code: "always_on".to_owned(),
                message: "Always On policy is enabled.".to_owned(),
            });
        }
        for (demand, effective) in &live_demands {
            reasons.push(AvailabilityReason {
                code: format!("demand_{}", demand_kind_code(demand.kind)),
                message: if *effective {
                    format!("{} demand is active.", demand.safe_label)
                } else {
                    format!(
                        "{} demand remains live behind the last pause.",
                        demand.safe_label
                    )
                },
            });
        }

        let final_demand_expiry = if desired
            && !paused
            && !availability.always_on()
            && has_effective_demand
            && live_demands
                .iter()
                .filter(|(_, effective)| *effective)
                .all(|(demand, _)| demand.expires_at.is_some())
        {
            // The lifecycle changes only when the final live demand expires.
            // Earlier owner expiries leave the project desired-up.
            live_demands
                .iter()
                .filter(|(_, effective)| *effective)
                .filter_map(|(demand, _)| demand.expires_at)
                .max()
        } else {
            None
        };
        let next_transition_at = if convergence_failed {
            match (retry_deadline, final_demand_expiry) {
                (Some(retry), Some(expiry)) => Some(retry.min(expiry)),
                (retry, expiry) => retry.or(expiry),
            }
        } else if matches!(state, ProjectLifecycleState::CoolingDown) {
            availability.shutdown_cooldown_until()
        } else {
            final_demand_expiry
        };
        let demands = live_demands
            .into_iter()
            .filter_map(|(demand, effective)| effective.then_some(demand))
            .collect();

        let (terminal, draft_error) = if let Some(path) =
            self.active_path_for_instance(instance_id).await
        {
            match self.drafts.read_metadata(&path).await {
                Ok(draft) => (draft.and_then(|draft| draft.terminal), None),
                Err(error) => (
                    None,
                    Some(format!(
                        "Cannot read this project's local draft: {error:#}. Its saved record has been retained."
                    )),
                ),
            }
        } else {
            (None, None)
        };
        let mut status = ProjectAvailabilityStatus {
            desired,
            state,
            always_on: availability.always_on(),
            paused,
            reasons,
            demands,
            next_transition_at,
            last_error,
        };
        if let Some(terminal) = terminal {
            status.next_transition_at = None;
            status
                .reasons
                .retain(|reason| reason.code != "convergence_failed");
            status.reasons.push(AvailabilityReason {
                code: "draft_attempt_ended".to_owned(),
                message: terminal.clone(),
            });
            if !status.paused && terminal.starts_with("Finished.") {
                status.state = ProjectLifecycleState::Stopped;
                status.last_error = None;
            }
        }
        if let Some(message) = draft_error {
            // A damaged draft must remain visible without hiding every other
            // project from the dashboard's project-list request.
            status.next_transition_at = None;
            status.last_error = Some(message.clone());
            status.reasons.push(AvailabilityReason {
                code: "draft_unreadable".to_owned(),
                message,
            });
            if !status.paused {
                status.state = ProjectLifecycleState::Degraded;
            }
        }
        Ok(Some(status))
    }

    fn pending_project_verification_status(
        &self,
        instance_id: ProjectInstanceId,
    ) -> ProjectAvailabilityStatus {
        let error = self.project_verification_error(instance_id);
        let message = match &error {
            Some(error) => format!("locald could not finish this project's startup checks: {error}. Its saved availability setting is retained; the project cannot start or receive traffic until these checks pass."),
            None => "locald is checking this project's checkout, availability setting, and previous processes. Its availability setting is not yet verified; it has not started or routed this project.".to_owned(),
        };
        ProjectAvailabilityStatus {
            desired: false,
            state: ProjectLifecycleState::Starting,
            always_on: false,
            paused: false,
            reasons: vec![AvailabilityReason {
                code: "project_verification_pending".to_owned(),
                message: message.clone(),
            }],
            demands: Vec::new(),
            next_transition_at: None,
            last_error: error.map(|_| message),
        }
    }

    fn inactive_project_availability(
        presence: CatalogPresence,
        reason_code: &str,
        reason: String,
    ) -> ProjectAvailabilityStatus {
        ProjectAvailabilityStatus {
            desired: false,
            state: if presence == CatalogPresence::Missing {
                ProjectLifecycleState::Missing
            } else {
                ProjectLifecycleState::Stopped
            },
            always_on: false,
            paused: false,
            reasons: vec![AvailabilityReason {
                code: reason_code.to_owned(),
                message: reason,
            }],
            demands: Vec::new(),
            next_transition_at: None,
            last_error: None,
        }
    }

    fn unresolved_project_availability_reason(
        resolution: &LifecycleTargetResolution,
    ) -> Option<(&'static str, &'static str)> {
        match resolution {
            LifecycleTargetResolution::Catalogued(_) => None,
            LifecycleTargetResolution::UnresolvedLegacy => Some((
                "unresolved_legacy_identity",
                "This legacy project identity has not resolved; run `locald up` from its worktree to reconcile it.",
            )),
            LifecycleTargetResolution::UnregisteredPhysical { .. } => Some((
                "unregistered",
                "This project is not registered; run `locald up` to make it available.",
            )),
            LifecycleTargetResolution::Ambiguous => Some((
                "ambiguous_identity",
                "This project path is ambiguous; run `locald up` from the intended worktree.",
            )),
        }
    }

    pub async fn project_status(&self, project_path: &Path) -> Result<ProjectStatusInfo> {
        let (canonical, resolution) = self.project_read_projection(project_path).await;
        let unresolved_reason = Self::unresolved_project_availability_reason(&resolution);
        let (project_name, instance_id, presence) = match &resolution {
            LifecycleTargetResolution::Catalogued(target) => (
                target
                    .catalog_target
                    .instances
                    .get(&target.instance_id)
                    .and_then(|record| record.display_name.clone()),
                Some(target.instance_id),
                target
                    .catalog_target
                    .instances
                    .get(&target.instance_id)
                    .map_or(CatalogPresence::Missing, |record| record.presence),
            ),
            LifecycleTargetResolution::UnresolvedLegacy => {
                let registry = self.registry.lock().await;
                (
                    registry
                        .unresolved_legacy
                        .get(&canonical)
                        .and_then(|record| record.display_name.clone()),
                    None,
                    CatalogPresence::Missing,
                )
            }
            LifecycleTargetResolution::UnregisteredPhysical { .. }
            | LifecycleTargetResolution::Ambiguous => (None, None, CatalogPresence::Missing),
        };

        let attachments = {
            let attachments = self.attachments.lock().await;
            let snapshot = attachments.snapshot();
            match resolution {
                LifecycleTargetResolution::Catalogued(_) => {
                    Self::compatibility_attachments_for_display(&snapshot, &canonical, instance_id)
                }
                LifecycleTargetResolution::UnresolvedLegacy => {
                    Self::compatibility_attachments_for_display(&snapshot, &canonical, None)
                }
                LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous => Vec::new(),
            }
        };

        let service_snapshot = match instance_id {
            Some(instance_id) => {
                self.list_with_instance_owner_snapshot(Some(instance_id))
                    .await
            }
            None => ServiceStatusListSnapshot {
                entries: Vec::new(),
                runtime_identities: HashMap::new(),
            },
        };
        let statuses = service_snapshot
            .entries
            .iter()
            .map(|(_, status)| status.clone())
            .collect::<Vec<_>>();
        let mut services = Vec::new();
        let mut service_details = Vec::new();
        let mut is_running = false;

        for status in statuses {
            if status.status == ServiceState::Running {
                is_running = true;
            }
            services.push(status.name.clone());
            service_details.push(status);
        }
        let availability = match instance_id {
            Some(instance_id) => {
                let runtime_identity = service_snapshot
                    .runtime_identities
                    .get(&instance_id)
                    .cloned()
                    .unwrap_or_else(|| AvailabilityRuntimeIdentity {
                        configuration_revision: None,
                        attempt_generation: 0,
                        service_runtimes: BTreeMap::new(),
                    });
                self.project_availability_status_with_runtime_identity(
                    instance_id,
                    presence,
                    &service_details,
                    &runtime_identity,
                )
                .await?
                .or_else(|| {
                    Some(Self::inactive_project_availability(
                        presence,
                        "no_availability_state",
                        "No availability demand or policy has been recorded; run `locald up` to start the project."
                            .to_owned(),
                    ))
                })
            }
            None => unresolved_reason.map(|(code, reason)| {
                Self::inactive_project_availability(presence, code, reason.to_owned())
            }),
        };

        Ok(ProjectStatusInfo {
            draft: self.draft_info(&canonical).await?,
            project_path: canonical,
            project_name,
            attachments,
            is_running,
            services,
            service_details,
            availability,
        })
    }

    pub async fn project_list(
        &self,
        filter: Option<ProjectFilter>,
    ) -> Result<Vec<ProjectListEntry>> {
        let (registry, registry_projects) = {
            let registry = self.registry.lock().await;
            (registry.clone(), registry.project_entries_by_path())
        };

        let attachment_snapshot = {
            let attachments = self.attachments.lock().await;
            attachments.snapshot()
        };

        let mut all_projects = HashSet::new();
        for path in registry_projects.keys() {
            all_projects.insert(path.clone());
        }
        all_projects.extend(attachment_snapshot.attachments.keys().cloned());
        all_projects.extend(attachment_snapshot.manually_stopped.iter().cloned());
        match self.drafts.unsaved_paths().await {
            Ok(paths) => all_projects.extend(paths),
            Err(error) => tracing::warn!("Cannot list local drafts: {error:#}"),
        }

        let service_snapshot = self.list_with_instance_owner_snapshot(None).await;
        let runtime_identities = service_snapshot.runtime_identities;
        let mut running_instances = HashSet::new();
        let mut statuses_by_instance = HashMap::<ProjectInstanceId, Vec<ServiceStatus>>::new();

        for (instance_id, status) in service_snapshot.entries {
            if status.status == ServiceState::Running {
                running_instances.insert(instance_id);
            }
            statuses_by_instance
                .entry(instance_id)
                .or_default()
                .push(status);
        }

        let mut entries = Vec::new();
        let filter = filter.unwrap_or(ProjectFilter::All);
        for path in all_projects {
            let (canonical, resolution) = self.project_read_projection(&path).await;
            let unresolved_reason = Self::unresolved_project_availability_reason(&resolution);
            let (instance_id, project_name, pinned, presence, attachments_for) = match resolution {
                LifecycleTargetResolution::Catalogued(target) => {
                    let record = target.catalog_target.instances.get(&target.instance_id);
                    (
                        Some(target.instance_id),
                        record.and_then(|record| record.display_name.clone()),
                        record.is_some_and(|record| record.pinned),
                        record.map_or(CatalogPresence::Missing, |record| record.presence),
                        Self::compatibility_attachments_for_display(
                            &attachment_snapshot,
                            &canonical,
                            Some(target.instance_id),
                        ),
                    )
                }
                LifecycleTargetResolution::UnresolvedLegacy => {
                    let record = registry
                        .unresolved_legacy
                        .get(&canonical)
                        .or_else(|| registry.unresolved_legacy.get(&path));
                    (
                        None,
                        record.and_then(|record| record.display_name.clone()),
                        record.is_some_and(|record| record.pinned),
                        CatalogPresence::Missing,
                        Self::compatibility_attachments_for_display(
                            &attachment_snapshot,
                            &canonical,
                            None,
                        ),
                    )
                }
                LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous => {
                    (None, None, false, CatalogPresence::Missing, Vec::new())
                }
            };
            let service_details = match instance_id {
                Some(instance_id) => statuses_by_instance
                    .get(&instance_id)
                    .cloned()
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let availability = match instance_id {
                Some(instance_id) => {
                    let runtime_identity = runtime_identities
                        .get(&instance_id)
                        .cloned()
                        .unwrap_or_else(|| AvailabilityRuntimeIdentity {
                            configuration_revision: None,
                            attempt_generation: 0,
                            service_runtimes: BTreeMap::new(),
                        });
                    self.project_availability_status_with_runtime_identity(
                        instance_id,
                        presence,
                        &service_details,
                        &runtime_identity,
                    )
                    .await?
                    .or_else(|| {
                        Some(Self::inactive_project_availability(
                            presence,
                            "no_availability_state",
                            "No availability demand or policy has been recorded; run `locald up` to start the project."
                                .to_owned(),
                        ))
                    })
                }
                None => unresolved_reason.map(|(code, reason)| {
                    Self::inactive_project_availability(presence, code, reason.to_owned())
                }),
            };
            let attachment_section = Self::compatibility_section_for_display(&attachments_for);
            let has_live_demand = availability
                .as_ref()
                .is_some_and(|availability| !availability.demands.is_empty());
            let runtime_is_active = availability.as_ref().is_some_and(|availability| {
                matches!(
                    availability.state,
                    ProjectLifecycleState::Starting
                        | ProjectLifecycleState::Ready
                        | ProjectLifecycleState::Degraded
                        | ProjectLifecycleState::Failed
                        | ProjectLifecycleState::CoolingDown
                )
            });
            let section = if has_live_demand || attachment_section == ProjectSection::Active {
                ProjectSection::Active
            } else if availability
                .as_ref()
                .is_some_and(|availability| availability.always_on)
                || pinned
                || attachment_section == ProjectSection::AlwaysOn
            {
                ProjectSection::AlwaysOn
            } else if runtime_is_active {
                ProjectSection::Active
            } else {
                ProjectSection::Recent
            };
            let is_running = instance_id.is_some_and(|id| running_instances.contains(&id));

            let entry = ProjectListEntry {
                draft: self.draft_info(&canonical).await?,
                project_path: canonical,
                project_name,
                attachments: attachments_for,
                is_running,
                section,
                availability,
            };

            let include = match &filter {
                ProjectFilter::All => true,
                ProjectFilter::Active => entry.section == ProjectSection::Active,
                ProjectFilter::Pinned => entry.section == ProjectSection::AlwaysOn,
                ProjectFilter::Recent => entry.section == ProjectSection::Recent,
            };

            if include {
                entries.push(entry);
            }
        }

        entries.sort_by(|a, b| a.project_path.cmp(&b.project_path));
        Ok(entries)
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn registry_pin(&self, path: &std::path::Path) -> Result<()> {
        self.registry_set_always_on(path, true).await
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn registry_unpin(&self, path: &std::path::Path) -> Result<()> {
        self.registry_set_always_on(path, false).await
    }

    fn registry_set_always_on<'a>(
        &'a self,
        path: &'a Path,
        enabled: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.ensure_accepting_lifecycle_requests()?;
            let canonical = Self::canonicalize_path(path);
            let transition_guard = self.attachment_transition_lock.lock().await;
            self.ensure_accepting_lifecycle_requests()?;
            let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
            let expected_resolution = initial_resolution.identity();
            let initial_target =
                initial_resolution.into_mutation_target(&canonical, "Always On update")?;
            let Some(_initial_target) = initial_target else {
                let publication_guard = self.lifecycle_publication_lock.lock().await;
                self.ensure_lifecycle_publication_available()?;
                let resolution = self.resolve_lifecycle_target(&canonical).await?;
                anyhow::ensure!(
                    resolution.identity() == expected_resolution,
                    "project identity materialized while Always On was waiting for lifecycle ownership; retry the command"
                );
                let confirmed_target =
                    resolution.into_mutation_target(&canonical, "Always On update")?;
                anyhow::ensure!(
                    confirmed_target.is_none(),
                    "project identity materialized while Always On was waiting for lifecycle ownership; retry the command"
                );
                let (catalog_base, mut catalog_target) = {
                    let registry = self.registry.lock().await;
                    (registry.clone(), registry.clone())
                };
                let changed = if enabled {
                    catalog_target.pin_project(&canonical)
                } else {
                    catalog_target.unpin_project(&canonical)
                };
                anyhow::ensure!(changed, "Project not found in registry");
                let attachment_base = self.attachments.lock().await.snapshot();
                let mut attachment_target = attachment_base.clone();
                let compatibility = attachment_target.project(&canonical);
                attachment_target.replace_project(
                    &canonical,
                    compatibility
                        .attachments
                        .into_iter()
                        .filter(|attachment| {
                            enabled || !matches!(attachment.source, AttachmentSource::Pin)
                        })
                        .collect(),
                    compatibility.manually_stopped && !enabled,
                );
                let transaction = LifecycleTransaction::new(
                    LifecycleTransactionKind::LifecycleMutation,
                    self.availability_now(),
                    Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
                    Vec::new(),
                    AttachmentTransactionImages::new(attachment_base, attachment_target),
                )?;
                self.create_and_apply_lifecycle_transaction_locked(&transaction)
                    .await?;
                drop(publication_guard);
                drop(transition_guard);
                return Ok(());
            };
            let publication_guard = self.lifecycle_publication_lock.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let resolution = self.resolve_lifecycle_target(&canonical).await?;
            anyhow::ensure!(
                resolution.identity() == expected_resolution,
                "project identity changed during Always On update"
            );
            let mut target = resolution
                .into_mutation_target(&canonical, "Always On update")?
                .context("Project not found in registry")?;
            let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
            let changed = if enabled {
                target.catalog_target.pin_project(&canonical)
            } else {
                target.catalog_target.unpin_project(&canonical)
            };
            anyhow::ensure!(changed, "Project not found in registry");
            let instance_id = target.instance_id;
            let effective_at = self.availability_now();
            let include_deferred = !self.availability_record_exists(instance_id).await?;
            let attachment_base = self.attachments.lock().await.snapshot();
            let mut attachment_target = attachment_base.clone();
            if enabled {
                for path in &lifecycle_paths {
                    if Self::attachment_path_is_owned_by_target(&attachment_base, &target, path)
                        || (include_deferred
                            && Self::attachment_path_can_initialize_target(
                                &attachment_base,
                                &target,
                                path,
                            ))
                    {
                        let compatibility = attachment_target.project(path);
                        attachment_target.replace_project(path, compatibility.attachments, false);
                    } else if path == &canonical {
                        attachment_target.replace_project(path, Vec::new(), false);
                    }
                }
            } else {
                for path in &lifecycle_paths {
                    if !(Self::attachment_path_is_owned_by_target(&attachment_base, &target, path)
                        || include_deferred
                            && Self::attachment_path_can_initialize_target(
                                &attachment_base,
                                &target,
                                path,
                            ))
                    {
                        if path == &canonical {
                            attachment_target.replace_project(path, Vec::new(), false);
                        }
                        continue;
                    }
                    let compatibility = attachment_target.project(path);
                    attachment_target.replace_project(
                        path,
                        compatibility
                            .attachments
                            .into_iter()
                            .filter(|attachment| {
                                !matches!(attachment.source, AttachmentSource::Pin)
                            })
                            .collect(),
                        compatibility.manually_stopped,
                    );
                }
            }
            let batch = AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::SetAlwaysOn(enabled));
            let transaction = self
                .prepare_project_lifecycle_transaction(
                    target,
                    &batch,
                    attachment_base,
                    attachment_target,
                )
                .await?;
            self.create_and_apply_lifecycle_transaction_locked(&transaction)
                .await?;
            drop(publication_guard);
            drop(transition_guard);
            if enabled {
                let coordinator = self.availability_coordinator(instance_id).await;
                let _runtime_guard = coordinator.runtime.lock().await;
                self.clear_service_stop_suppressions(instance_id).await;
                self.converge_managed_instance_locked(
                    instance_id,
                    None,
                    false,
                    false,
                    SERVICE_READINESS_TIMEOUT,
                )
                .await?;
            } else {
                self.converge_managed_instance_automatic(instance_id, None, false, false)
                    .await?;
            }
            Ok(())
        })
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn registry_clean(&self) -> Result<usize> {
        self.ensure_accepting_lifecycle_requests()?;
        let lifecycle_guard = self.attachment_transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_catalog = self.registry.lock().await.clone();
        let initial_instance_ids = initial_catalog
            .instances
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let mut availability_guards = Vec::with_capacity(initial_instance_ids.len());
        for instance_id in &initial_instance_ids {
            let coordinator = self.availability_coordinator(*instance_id).await;
            availability_guards.push(coordinator.runtime.clone().lock_owned().await);
        }

        let mut transition_paths = Self::catalog_paths(&initial_catalog)
            .into_iter()
            .collect::<BTreeSet<_>>();
        transition_paths.extend(
            self.services
                .lock()
                .await
                .values()
                .map(|service| Self::canonicalize_path(&service.path)),
        );
        let transition_guards = self.lock_config_transition_paths(&transition_paths).await;
        let runtime_projection_guard = self.runtime_projection_lock.write().await;
        let publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;

        let catalog_base = self.registry.lock().await.clone();
        anyhow::ensure!(
            catalog_base
                .instances
                .keys()
                .copied()
                .eq(initial_instance_ids.iter().copied()),
            "project catalog changed while cleanup was waiting for lifecycle ownership; retry cleanup"
        );
        anyhow::ensure!(
            Self::catalog_paths(&catalog_base)
                .into_iter()
                .all(|path| transition_paths.contains(&path)),
            "project paths changed while cleanup was waiting for lifecycle ownership; retry cleanup"
        );

        let mut catalog_target = catalog_base.clone();
        for (instance_id, record) in &catalog_base.instances {
            let availability_file = availability_path(&self.availability_data_dir, *instance_id);
            let availability_exists = tokio::fs::try_exists(&availability_file)
                .await
                .with_context(|| {
                    format!(
                        "failed to inspect availability state `{}`",
                        availability_file.display()
                    )
                })?;
            let always_on = if availability_exists {
                let mut availability = self.load_availability(*instance_id).await?;
                availability.snapshot().await?.always_on()
            } else {
                record.pinned
            };
            catalog_target
                .instances
                .get_mut(instance_id)
                .expect("catalog target contains every base instance")
                .pinned = always_on;
        }
        let count = catalog_target.prune_missing_projects()?;
        let removed_instance_ids = catalog_base
            .instances
            .keys()
            .filter(|instance_id| !catalog_target.instances.contains_key(instance_id))
            .copied()
            .collect::<Vec<_>>();
        if catalog_target == catalog_base {
            return Ok(count);
        }

        let removed_set = removed_instance_ids.iter().copied().collect::<HashSet<_>>();
        let surviving_paths = Self::catalog_paths(&catalog_target);
        let mut removed_paths = Self::catalog_paths(&catalog_base)
            .into_iter()
            .filter(|path| !surviving_paths.contains(path))
            .collect::<HashSet<_>>();
        removed_paths.extend(
            self.services
                .lock()
                .await
                .values()
                .filter(|service| removed_set.contains(&service.instance_id))
                .map(|service| Self::canonicalize_path(&service.path))
                .filter(|path| !surviving_paths.contains(path)),
        );

        for instance_id in &removed_instance_ids {
            self.stop_project_instance_locked(*instance_id).await?;
        }
        let uncatalogued_stop_paths = self
            .services
            .lock()
            .await
            .values()
            .filter(|service| {
                !removed_set.contains(&service.instance_id)
                    && removed_paths.contains(&Self::canonicalize_path(&service.path))
            })
            .map(|service| Self::canonicalize_path(&service.path))
            .collect::<BTreeSet<_>>();
        for path in &uncatalogued_stop_paths {
            self.stop_project_locked(path).await?;
        }

        let effective_at = self.availability_now();
        let mut prepared_availability = Vec::with_capacity(removed_instance_ids.len());
        for instance_id in &removed_instance_ids {
            let mut availability = self.load_availability(*instance_id).await?;
            prepared_availability.push(
                availability
                    .prepare_batch(
                        &AvailabilityBatch::new(effective_at)
                            .with_operation(AvailabilityBatchOperation::Retire),
                    )
                    .await?,
            );
        }
        let attachment_base = self.attachments.lock().await.snapshot();
        let mut attachment_target = attachment_base.clone();
        for path in &removed_paths {
            attachment_target.replace_project(path, Vec::new(), false);
        }
        let removed_owner_paths = attachment_base
            .instance_owners
            .iter()
            .filter_map(|(path, owner)| removed_set.contains(owner).then_some(path.clone()))
            .collect::<Vec<_>>();
        for path in removed_owner_paths {
            attachment_target.replace_project(&path, Vec::new(), false);
        }
        let transaction = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_at,
            Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
            prepared_availability,
            AttachmentTransactionImages::new(attachment_base, attachment_target),
        )?;
        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        let retired_paths = removed_paths.clone();
        self.retire_config_reload_paths(removed_paths, removed_set.clone())
            .await;
        {
            let mut services = self.services.lock().await;
            services.retain(|_, service| {
                !removed_set.contains(&service.instance_id)
                    && !retired_paths.contains(&Self::canonicalize_path(&service.path))
            });
            for instance_id in &removed_instance_ids {
                self.retire_log_buffers_for_instance(*instance_id);
            }
        }
        self.service_stop_suppressions
            .lock()
            .await
            .retain(|key| !removed_set.contains(&key.instance()));
        self.persist_state().await;
        drop(publication_guard);
        drop(runtime_projection_guard);
        drop(transition_guards);
        drop(availability_guards);
        drop(lifecycle_guard);
        Ok(count)
    }

    pub(crate) async fn reconcile_legacy_attachment_owners(&self) -> Result<()> {
        if self.is_shutting_down() {
            return Ok(());
        }
        let effective_at = self.availability_now();
        let project_paths = {
            let snapshot = self.attachments.lock().await.snapshot();
            // Do not canonicalize every saved locator merely to enumerate
            // maintenance work. Pending and unowned legacy records are retained
            // until their own verification or an explicit lifecycle action.
            let instances = snapshot
                .instance_owners
                .values()
                .copied()
                .filter(|instance| !self.project_verification_pending(*instance))
                .collect::<BTreeSet<_>>();
            instances
                .into_iter()
                .flat_map(|instance| {
                    snapshot
                        .owned_compatibility_evidence_at(
                            instance,
                            effective_at,
                            Self::legacy_pid_alive,
                        )
                        .into_iter()
                        .map(|evidence| evidence.project_path)
                })
                .collect::<Vec<_>>()
        };

        let mut failures = Vec::new();
        for path in project_paths {
            if let Err(error) = self.reconcile_legacy_attachment_project(path.clone()).await {
                failures.push(format!("`{}`: {error:#}", path.display()));
            }
        }
        if !failures.is_empty() {
            anyhow::bail!(
                "failed to reconcile {} legacy attachment project(s): {}",
                failures.len(),
                failures.join("; ")
            );
        }
        Ok(())
    }

    async fn reconcile_legacy_attachment_owners_for_instances(
        &self,
        instance_ids: &HashSet<ProjectInstanceId>,
    ) -> HashSet<ProjectInstanceId> {
        if self.is_shutting_down() || instance_ids.is_empty() {
            return HashSet::new();
        }
        let project_paths = {
            let attachments = self.attachments.lock().await;
            let snapshot = attachments.snapshot();
            snapshot
                .instance_owners
                .iter()
                .filter(|(_, instance_id)| {
                    instance_ids.contains(instance_id)
                        && !self.project_verification_pending(**instance_id)
                })
                .map(|(project_path, instance_id)| (*instance_id, project_path.clone()))
                .collect::<Vec<_>>()
        };

        let mut failed_instances = HashSet::new();
        for (instance_id, path) in project_paths {
            if let Err(error) = self.reconcile_legacy_attachment_project(path.clone()).await {
                failed_instances.insert(instance_id);
                warn!(
                    "Failed to revalidate due-retry project attachment `{}`: {error:#}",
                    path.display()
                );
            }
        }
        failed_instances
    }

    pub async fn reap_and_stop_orphans(&self) {
        if let Err(error) = self.reconcile_legacy_attachment_owners().await {
            warn!("Failed to reconcile legacy project attachments: {error:#}");
        }
    }

    /// Re-evaluate every project that has entered the availability lifecycle.
    pub async fn converge_all_project_availability(&self) {
        self.converge_all_project_availability_with_prior_dispatch(None)
            .await;
    }

    pub(crate) async fn converge_all_project_availability_after_retry_dispatch(
        &self,
        prior_dispatch: AvailabilityRetryDispatch,
    ) {
        self.converge_all_project_availability_with_prior_dispatch(Some(prior_dispatch))
            .await;
    }

    async fn converge_all_project_availability_with_prior_dispatch(
        &self,
        prior_dispatch: Option<AvailabilityRetryDispatch>,
    ) {
        if self.is_shutting_down() {
            return;
        }
        self.retry_deferred_generated_file_cleanups().await;
        let instance_ids = self.ordered_catalog_instance_ids().await;
        let dispatch = self
            .converge_due_project_availability_retries_for(&instance_ids)
            .await;
        let mut retry_instances_seen_this_sweep = prior_dispatch
            .as_ref()
            .map_or_else(HashSet::new, |dispatch| {
                dispatch.retry_instances_seen.clone()
            });
        retry_instances_seen_this_sweep.extend(dispatch.retry_instances_seen.iter().copied());

        futures_util::future::join_all(instance_ids.into_iter().map(|instance_id| {
            let lifecycle_only = retry_instances_seen_this_sweep.contains(&instance_id);
            async move {
                if lifecycle_only {
                    self.converge_background_availability_lifecycle_only(instance_id)
                        .await;
                } else {
                    self.converge_background_availability_instance(instance_id)
                        .await;
                }
            }
        }))
        .await;
        // Publishing queued follow-up deadlines is the final act of the full
        // sweep, after ordinary lifecycle work can no longer consume them in
        // this maintenance pass.
        drop(dispatch);
        drop(prior_dispatch);
    }

    /// Dispatch only retry deadlines that have arrived, without sweeping
    /// unrelated lifecycle leases. The maintenance loop uses this before the
    /// bulk compatibility-owner reaper so a slow unrelated owner cannot hide
    /// an advertised retry deadline. Live owners of the due instances are
    /// revalidated first.
    pub(crate) async fn converge_due_project_availability_retries(
        &self,
    ) -> AvailabilityRetryDispatch {
        if self.is_shutting_down() {
            return AvailabilityRetryDispatch {
                retry_instances_seen: HashSet::new(),
                queued_retries: Vec::new(),
            };
        }
        let instance_ids = {
            let registry = self.registry.lock().await;
            registry.instances.keys().copied().collect::<Vec<_>>()
        };
        let due_instance_ids = self.due_availability_retry_instance_ids(&instance_ids);
        let due_instance_set = due_instance_ids.iter().copied().collect::<HashSet<_>>();
        let failed_revalidations = self
            .reconcile_legacy_attachment_owners_for_instances(&due_instance_set)
            .await;
        let eligible_instance_ids = due_instance_ids
            .into_iter()
            .filter(|instance_id| !failed_revalidations.contains(instance_id))
            .collect::<Vec<_>>();
        let mut dispatch = self
            .converge_due_project_availability_retries_for(&eligible_instance_ids)
            .await;
        for instance_id in failed_revalidations {
            dispatch.retry_instances_seen.insert(instance_id);
            if let Some(claim) = self.queue_overdue_availability_retry(instance_id) {
                dispatch.queued_retries.push(claim);
            }
        }
        for instance_id in dispatch.retry_instances_seen.iter().copied() {
            self.converge_background_availability_lifecycle_only(instance_id)
                .await;
            if self.is_shutting_down() {
                break;
            }
        }
        dispatch
    }

    fn due_availability_retry_instance_ids(
        &self,
        instance_ids: &[ProjectInstanceId],
    ) -> Vec<ProjectInstanceId> {
        let now = self.availability_now();
        let retries = self
            .availability_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        instance_ids
            .iter()
            .filter(|instance_id| {
                retries
                    .get(instance_id)
                    .and_then(|retry| retry.next_attempt_at)
                    .is_some_and(|deadline| deadline <= now)
            })
            .copied()
            .collect()
    }

    async fn converge_due_project_availability_retries_for(
        &self,
        instance_ids: &[ProjectInstanceId],
    ) -> AvailabilityRetryDispatch {
        let mut due_retries = {
            let now = self.availability_now();
            let retries = self
                .availability_retries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            instance_ids
                .iter()
                .filter_map(|instance_id| {
                    retries
                        .get(instance_id)
                        .and_then(|retry| retry.next_attempt_at)
                        .filter(|deadline| *deadline <= now)
                        .map(|deadline| (deadline, *instance_id))
                })
                .collect::<Vec<_>>()
        };
        due_retries.sort_unstable();

        // Reserve the one background projection slot with the first idle
        // project. Once selected, every other due retry enters a deadline-free
        // queue so status promises only attempt times that locald can honor.
        let mut active_retry = None;
        let mut skipped_busy_retries = Vec::new();
        for (_, instance_id) in due_retries.iter().copied() {
            if let Some(runtime_guard) = self.try_availability_runtime_guard(instance_id).await {
                active_retry = Some((instance_id, runtime_guard));
                break;
            }
            skipped_busy_retries.push(instance_id);
        }

        let mut retry_instances_seen_this_sweep = HashSet::new();
        let queued_retries = if let Some((active_retry, runtime_guard)) = active_retry {
            retry_instances_seen_this_sweep.insert(active_retry);
            let queued_retries = due_retries
                .into_iter()
                .filter(|(_, instance_id)| *instance_id != active_retry)
                .filter_map(|(_, instance_id)| {
                    self.queue_overdue_availability_retry(instance_id)
                        .inspect(|_| {
                            retry_instances_seen_this_sweep.insert(instance_id);
                        })
                })
                .collect::<Vec<_>>();
            self.converge_background_availability_instance_with_guard(active_retry, runtime_guard)
                .await;
            queued_retries
        } else {
            let mut queued_retries = Vec::new();
            for instance_id in skipped_busy_retries {
                retry_instances_seen_this_sweep.insert(instance_id);
                if let Some(claim) = self.queue_overdue_availability_retry(instance_id) {
                    queued_retries.push(claim);
                }
            }
            queued_retries
        };

        AvailabilityRetryDispatch {
            retry_instances_seen: retry_instances_seen_this_sweep,
            queued_retries,
        }
    }

    async fn converge_background_availability_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        self.converge_background_availability_instance_with_mode(
            instance_id,
            AvailabilityRetryMode::Automatic,
        )
        .await
    }

    async fn converge_background_availability_lifecycle_only(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        self.converge_background_availability_instance_with_mode(
            instance_id,
            AvailabilityRetryMode::AutomaticLifecycleOnly,
        )
        .await
    }

    async fn converge_background_availability_instance_with_mode(
        &self,
        instance_id: ProjectInstanceId,
        retry_mode: AvailabilityRetryMode,
    ) -> bool {
        if self.is_shutting_down() {
            return false;
        }
        let Some(runtime_guard) = self.try_availability_runtime_guard(instance_id).await else {
            self.defer_overdue_availability_retry(instance_id);
            return false;
        };
        self.converge_background_availability_instance_with_guard_and_mode(
            instance_id,
            runtime_guard,
            retry_mode,
        )
        .await
    }

    async fn converge_background_availability_instance_with_guard(
        &self,
        instance_id: ProjectInstanceId,
        runtime_guard: OwnedMutexGuard<()>,
    ) -> bool {
        self.converge_background_availability_instance_with_guard_and_mode(
            instance_id,
            runtime_guard,
            AvailabilityRetryMode::Automatic,
        )
        .await
    }

    async fn converge_background_availability_instance_with_guard_and_mode(
        &self,
        instance_id: ProjectInstanceId,
        _runtime_guard: OwnedMutexGuard<()>,
        retry_mode: AvailabilityRetryMode,
    ) -> bool {
        if self.is_shutting_down() {
            return false;
        }
        match self.availability_is_managed(instance_id).await {
            Ok(true) => {
                match self
                    .converge_managed_instance_locked_with_mode(
                        instance_id,
                        None,
                        false,
                        false,
                        BACKGROUND_SERVICE_READINESS_TIMEOUT,
                        retry_mode,
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(error) => {
                        warn!("Failed to converge availability for {instance_id}: {error:#}");
                        self.defer_overdue_availability_retry(instance_id);
                    }
                }
                true
            }
            Ok(false) => false,
            Err(error) => {
                warn!("Failed to inspect availability for {instance_id}: {error:#}");
                self.defer_overdue_availability_retry(instance_id);
                false
            }
        }
    }

    async fn availability_instance_for_path(
        &self,
        path: &Path,
    ) -> Option<(ProjectInstanceId, PathBuf)> {
        if let Some(resolution) = self.pending_catalog_projection_for_path(path).await {
            // This grants no new physical identity. Decreasing authority (Pause)
            // must remain possible while the exact saved locator is being checked.
            return match resolution {
                LifecycleTargetResolution::Catalogued(target) => {
                    Some((target.instance_id, target.path))
                }
                LifecycleTargetResolution::Ambiguous
                | LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::UnresolvedLegacy => None,
            };
        }
        let canonical = Self::canonicalize_path(path);
        if let Ok(discovery) = Registry::discover(canonical.clone()).await {
            let registry = self.registry.lock().await;
            let mut candidate = registry.clone();
            let instance_id = candidate.register_project(discovery, None).ok()?;
            return registry
                .instances
                .contains_key(&instance_id)
                .then_some((instance_id, canonical));
        }

        let registry = self.registry.lock().await;
        registry.instances.iter().find_map(|(instance_id, record)| {
            (record.presence == CatalogPresence::Active
                && record.current_path.as_deref() == Some(canonical.as_path()))
            .then_some((*instance_id, canonical.clone()))
        })
    }

    async fn required_availability_instance_for_path(
        &self,
        path: &Path,
    ) -> Result<(ProjectInstanceId, PathBuf)> {
        self.availability_instance_for_path(path)
            .await
            .with_context(|| {
                format!(
                    "project `{}` is not registered in the identity catalog",
                    path.display()
                )
            })
    }

    async fn availability_management_state(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<AvailabilityManagementState> {
        let path = availability_path(&self.availability_data_dir, instance_id);
        if tokio::fs::try_exists(&path)
            .await
            .with_context(|| format!("failed to inspect availability state `{}`", path.display()))?
        {
            return Ok(AvailabilityManagementState::Managed);
        }
        if self
            .pending_initial_availability
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&instance_id)
        {
            return Ok(AvailabilityManagementState::PendingInitial);
        }
        anyhow::ensure!(
            self.lifecycle_journal.migration_marker().await?.is_none(),
            "project instance {instance_id} is missing availability state after lifecycle-v2 migration; restart locald to recover authoritative lifecycle state"
        );
        Ok(AvailabilityManagementState::LegacyUnmanaged)
    }

    async fn availability_is_managed(&self, instance_id: ProjectInstanceId) -> Result<bool> {
        Ok(matches!(
            self.availability_management_state(instance_id).await?,
            AvailabilityManagementState::Managed
        ))
    }

    async fn sweep_availability(
        availability: &mut AvailabilityStore<SharedAvailabilityClock>,
    ) -> Result<(ConvergenceDecision, Option<anyhow::Error>)> {
        match availability.sweep_and_decide().await {
            Ok(decision) => Ok((decision, None)),
            Err(error @ AvailabilityError::PublishedNotDurable { .. }) => {
                let decision = availability.sweep_and_decide().await.with_context(|| {
                    format!(
                        "availability was published with incomplete durability ({error}); failed to read the published decision"
                    )
                })?;
                Ok((decision, Some(error.into())))
            }
            Err(error) => Err(error.into()),
        }
    }

    fn capture_availability_publication<Output>(
        result: std::result::Result<Output, AvailabilityError>,
    ) -> Result<(Option<Output>, Option<anyhow::Error>)> {
        match result {
            Ok(output) => Ok((Some(output), None)),
            Err(error @ AvailabilityError::PublishedNotDurable { .. }) => {
                Ok((None, Some(error.into())))
            }
            Err(error) => Err(error.into()),
        }
    }

    fn merge_availability_durability(
        current: &mut Option<anyhow::Error>,
        next: Option<anyhow::Error>,
    ) {
        let Some(next) = next else {
            return;
        };
        *current = Some(match current.take() {
            Some(previous) => previous.context(format!(
                "an additional availability publication had incomplete durability: {next:#}"
            )),
            None => next,
        });
    }

    fn surface_availability_durability<Output>(
        result: Result<Output>,
        durability_error: Option<anyhow::Error>,
    ) -> Result<Output> {
        match (result, durability_error) {
            (Ok(_), Some(error)) => Err(error),
            (Err(action_error), Some(error)) => Err(action_error.context(format!(
                "availability state was published with incomplete durability: {error:#}"
            ))),
            (result, None) => result,
        }
    }

    async fn ensure_service_start_availability_locked(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<Option<anyhow::Error>> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {}
            AvailabilityManagementState::PendingInitial => anyhow::bail!(
                "project instance {instance_id} is awaiting its initial availability publication"
            ),
            AvailabilityManagementState::LegacyUnmanaged => return Ok(None),
        }
        anyhow::ensure!(
            self.active_path_for_instance(instance_id).await.is_some(),
            "project instance {instance_id} is no longer active"
        );
        let mut availability = self.load_availability(instance_id).await?;
        let was_paused = availability.snapshot().await?.is_paused();
        let (_, durability_error) = Self::capture_availability_publication(
            availability
                .ensure_demand(DemandKey::stopped_page_resume())
                .await,
        )?;
        self.publish_publisher_pause_transition(instance_id, was_paused, false)
            .await?;
        Ok(durability_error)
    }

    async fn finish_explicit_runtime_recovery(&self, instance_id: ProjectInstanceId) -> Result<()> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {}
            AvailabilityManagementState::PendingInitial => anyhow::bail!(
                "project instance {instance_id} is awaiting its initial availability publication"
            ),
            AvailabilityManagementState::LegacyUnmanaged => return Ok(()),
        }
        let mut availability = self.load_availability(instance_id).await?;
        let (_, durability_error) =
            Self::capture_availability_publication(availability.clear_convergence_error().await)?;
        self.clear_availability_retry(instance_id);
        Self::surface_availability_durability(Ok(()), durability_error)
    }

    async fn finish_explicit_runtime_recovery_if_ready(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        if self.project_runtime_is_fully_ready(instance_id).await {
            self.finish_explicit_runtime_recovery(instance_id).await
        } else {
            Ok(())
        }
    }

    async fn availability_authorizes_start(&self, instance_id: ProjectInstanceId) -> Result<()> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        self.availability_authorizes_start_locked(instance_id).await
    }

    async fn availability_authorizes_start_locked(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        anyhow::ensure!(
            !self.project_verification_pending(instance_id),
            "project instance {instance_id} is still awaiting verification"
        );
        self.ensure_previous_runtime_recovered(instance_id).await?;
        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {}
            AvailabilityManagementState::PendingInitial => anyhow::bail!(
                "project instance {instance_id} is awaiting its initial availability publication"
            ),
            AvailabilityManagementState::LegacyUnmanaged => return Ok(()),
        }
        let mut availability = self.load_availability(instance_id).await?;
        let decision = availability.sweep_and_decide().await?;
        if matches!(decision, ConvergenceDecision::EnsureUp) {
            Ok(())
        } else {
            let snapshot = availability.snapshot().await?;
            Err(Self::availability_start_superseded(
                instance_id,
                decision,
                &snapshot,
                self.availability_now(),
            )
            .into())
        }
    }

    async fn availability_allows_inflight_transition(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let _publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {}
            AvailabilityManagementState::PendingInitial => anyhow::bail!(
                "project instance {instance_id} is awaiting its initial availability publication"
            ),
            AvailabilityManagementState::LegacyUnmanaged => return Ok(()),
        }
        let mut availability = self.load_availability(instance_id).await?;
        let decision = availability.sweep_and_decide().await?;
        if matches!(decision, ConvergenceDecision::EnsureUp) {
            Ok(())
        } else {
            let snapshot = availability.snapshot().await?;
            Err(Self::availability_start_superseded(
                instance_id,
                decision,
                &snapshot,
                self.availability_now(),
            )
            .into())
        }
    }

    async fn availability_coordinator(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Arc<AvailabilityCoordinator> {
        let mut coordinators = self.availability_coordinators.lock().await;
        coordinators
            .entry(instance_id)
            .or_insert_with(|| Arc::new(AvailabilityCoordinator::new()))
            .clone()
    }

    async fn active_path_for_instance(&self, instance_id: ProjectInstanceId) -> Option<PathBuf> {
        let registry = self.registry.lock().await;
        registry.instances.get(&instance_id).and_then(|record| {
            (record.presence == CatalogPresence::Active)
                .then(|| record.current_path.clone())
                .flatten()
        })
    }

    async fn watch_active_instance(&self, instance_id: ProjectInstanceId) {
        if self.is_shutting_down() {
            return;
        }
        if let Some(path) = self.active_path_for_instance(instance_id).await {
            let (path, transition_lock) = self.transition_lock_for_path(&path).await;
            let _transition_guard = transition_lock.lock().await;
            if !self.is_shutting_down() && self.path_matches_instance(&path, instance_id).await {
                self.forgotten_reload_paths.lock().await.remove(&path);
                self.watch_config(path).await;
            }
        }
    }

    async fn path_matches_instance(&self, path: &Path, instance_id: ProjectInstanceId) -> bool {
        let record = self
            .registry
            .lock()
            .await
            .instances
            .get(&instance_id)
            .cloned();
        let Some(record) = record else {
            return false;
        };
        if record.current_path.as_deref() != Some(path) {
            return false;
        }
        self.inspect_catalog_locator(path, &record)
            .await
            .unwrap_or(false)
    }

    async fn project_runtime_exists(&self, instance_id: ProjectInstanceId) -> bool {
        let services = self.services.lock().await;
        services.values().any(|service| {
            service.instance_id == instance_id
                && (matches!(&service.runtime_state, ServiceRuntime::Controller(_))
                    || service.health_status != HealthStatus::Unknown)
        })
    }

    async fn project_runtime_is_ready(&self, instance_id: ProjectInstanceId) -> bool {
        let suppressed = self
            .service_stop_suppressions
            .lock()
            .await
            .iter()
            .filter(|key| key.instance() == instance_id)
            .cloned()
            .collect::<HashSet<_>>();
        self.project_runtime_is_ready_except(instance_id, &suppressed)
            .await
    }

    async fn project_runtime_is_fully_ready(&self, instance_id: ProjectInstanceId) -> bool {
        self.project_runtime_is_ready_except(instance_id, &HashSet::new())
            .await
    }

    async fn project_runtime_is_ready_except(
        &self,
        instance_id: ProjectInstanceId,
        suppressed: &HashSet<ServiceKey>,
    ) -> bool {
        let runtimes = {
            let services = self.services.lock().await;
            services
                .iter()
                .filter(|(_, service)| service.instance_id == instance_id)
                .map(|(name, service)| {
                    (
                        name.clone(),
                        service.runtime_state.clone(),
                        service.health_status,
                    )
                })
                .collect::<Vec<_>>()
        };
        if runtimes.is_empty() {
            let registry = self.registry.lock().await;
            return registry
                .published_declarations_for_instance(instance_id)
                .is_some_and(|declarations| !declarations.is_empty());
        }

        for (name, runtime, health_status) in runtimes {
            if suppressed.contains(&name) {
                continue;
            }
            if health_status != HealthStatus::Healthy {
                return false;
            }
            match runtime {
                ServiceRuntime::None => return false,
                ServiceRuntime::Controller(controller) => {
                    if controller.lock().await.read_state().await.status != ServiceState::Running {
                        return false;
                    }
                }
            }
        }
        true
    }

    async fn clear_service_stop_suppression(&self, key: &ServiceKey) {
        self.service_stop_suppressions.lock().await.remove(key);
    }

    async fn clear_service_stop_suppressions_for(
        &self,
        _instance_id: ProjectInstanceId,
        service_keys: &HashSet<ServiceKey>,
    ) {
        self.service_stop_suppressions
            .lock()
            .await
            .retain(|key| !service_keys.contains(key));
    }

    async fn clear_service_stop_suppressions(&self, instance_id: ProjectInstanceId) {
        self.service_stop_suppressions
            .lock()
            .await
            .retain(|key| key.instance() != instance_id);
    }

    async fn stop_project_instance(&self, instance_id: ProjectInstanceId) -> Result<()> {
        let mut paths = {
            let services = self.services.lock().await;
            services
                .values()
                .filter(|service| service.instance_id == instance_id)
                .map(|service| Self::canonicalize_path(&service.path))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        };
        if let Some(record) = self.registry.lock().await.instances.get(&instance_id) {
            paths.push(Self::canonicalize_path(&record.last_known_path));
            paths.extend(
                record
                    .current_path
                    .iter()
                    .map(|path| Self::canonicalize_path(path)),
            );
        }
        paths.sort();
        paths.dedup();

        let mut transition_guards = Vec::with_capacity(paths.len());
        for path in paths {
            let (_, transition_lock) = self.transition_lock_for_path(&path).await;
            transition_guards.push(transition_lock.lock_owned().await);
        }
        let result = self.stop_project_instance_locked(instance_id).await;
        drop(transition_guards);
        result
    }

    async fn start_catalogued_instance(
        &self,
        instance_id: ProjectInstanceId,
        requested_path: PathBuf,
        request: CataloguedStartRequest,
    ) -> Result<()> {
        let CataloguedStartRequest {
            event_tx,
            verbose,
            manual_cli_session,
            legacy_cli_peer_pid,
            trusted_launch_path,
        } = request;
        let transition_guard = self.attachment_transition_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let coordinator = self.availability_coordinator(instance_id).await;
        let availability_guard = coordinator.runtime.lock().await;
        let publication_guard = self.lifecycle_publication_lock.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let requested_path = Self::canonicalize_path(&requested_path);
        let target = match self.resolve_lifecycle_target(&requested_path).await? {
            LifecycleTargetResolution::Catalogued(target) if target.instance_id == instance_id => {
                target
            }
            LifecycleTargetResolution::Catalogued(target) => anyhow::bail!(
                "project identity changed during start: expected {instance_id}, discovered {}",
                target.instance_id
            ),
            LifecycleTargetResolution::UnregisteredPhysical {
                instance_id: discovered,
            } => anyhow::bail!(
                "project identity changed during start: expected {instance_id}, discovered unregistered physical instance {discovered}"
            ),
            LifecycleTargetResolution::UnresolvedLegacy | LifecycleTargetResolution::Ambiguous => {
                let active_path = self
                    .active_path_for_instance(instance_id)
                    .await
                    .context("catalogued project instance has no active path")?;
                match self.resolve_lifecycle_target(&active_path).await? {
                    LifecycleTargetResolution::Catalogued(target)
                        if target.instance_id == instance_id =>
                    {
                        target
                    }
                    LifecycleTargetResolution::Catalogued(target) => anyhow::bail!(
                        "catalogued project instance {instance_id} resolves to {} at its active path",
                        target.instance_id
                    ),
                    LifecycleTargetResolution::UnregisteredPhysical {
                        instance_id: discovered,
                    } => anyhow::bail!(
                        "catalogued project instance {instance_id} was replaced by unregistered physical instance {discovered} at its active path"
                    ),
                    LifecycleTargetResolution::UnresolvedLegacy
                    | LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                        "catalogued project instance {instance_id} cannot be resolved at its active path"
                    ),
                }
            }
        };
        let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
        let effective_at = self.availability_now();
        let include_deferred = !self.availability_record_exists(instance_id).await?;
        let attachment_base = self.attachments.lock().await.snapshot();
        let mut attachment_target = attachment_base.clone();
        for path in &lifecycle_paths {
            if !(Self::attachment_path_is_owned_by_target(&attachment_base, &target, path)
                || include_deferred
                    && Self::attachment_path_can_initialize_target(&attachment_base, &target, path))
            {
                if path == &requested_path {
                    attachment_target.replace_project(path, Vec::new(), false);
                }
                continue;
            }
            let mut compatibility = attachment_target.project(path);
            if let Some(session) = manual_cli_session {
                let source = session.attachment_source();
                compatibility
                    .attachments
                    .retain(|attachment| attachment.source != source);
            }
            attachment_target.replace_project(path, compatibility.attachments, false);
        }
        let legacy_cli_demand = if manual_cli_session.is_none() {
            legacy_cli_peer_pid
                .and_then(|peer_pid| {
                    lifecycle_paths
                        .iter()
                        .filter(|path| {
                            Self::attachment_path_is_owned_by_target(
                                &attachment_base,
                                &target,
                                path,
                            ) || include_deferred
                                && Self::attachment_path_can_initialize_target(
                                    &attachment_base,
                                    &target,
                                    path,
                                )
                        })
                        .flat_map(|path| attachment_base.project(path).attachments)
                        .find_map(|attachment| match attachment.source {
                            AttachmentSource::CLI { pid } if pid == peer_pid => {
                                Some(AttachmentSource::CLI { pid })
                            }
                            AttachmentSource::Editor { .. }
                            | AttachmentSource::CLI { .. }
                            | AttachmentSource::ManualCLI(_)
                            | AttachmentSource::Runtime
                            | AttachmentSource::Pin => None,
                        })
                })
                .map(|source| availability_demand_for_attachment_source(&source))
                .transpose()?
                .flatten()
        } else {
            None
        };
        let mut batch = AvailabilityBatch::new(effective_at);
        if let Some(path) = trusted_launch_path {
            batch.push(AvailabilityBatchOperation::SetTrustedLaunchPath(Some(path)));
        }
        if let Some(session) = manual_cli_session {
            let source = session.attachment_source();
            let mut compatibility = attachment_target.project(&requested_path).attachments;
            compatibility.retain(|attachment| attachment.source != source);
            compatibility.push(Attachment {
                project_path: requested_path.clone(),
                source: source.clone(),
                created_at: effective_at,
            });
            attachment_target.replace_project(&requested_path, compatibility, false);
            attachment_target.set_instance_owner(&requested_path, instance_id);
            batch.push(AvailabilityBatchOperation::EnsureDemand(
                manual_cli_session_demand(&session)?,
            ));
            batch.push(AvailabilityBatchOperation::EnsureDemand(
                availability_demand_for_attachment_source(&source)?
                    .context("Manual CLI session must have a process-bound demand")?,
            ));
        } else if let Some(demand) = legacy_cli_demand {
            // A pre-session CLI already published its process attachment on a
            // preceding connection. Kernel peer provenance lets this streamed
            // Start renew that exact owner instead of creating an ownerless
            // four-hour Manual demand that its legacy Detach cannot release.
            batch.push(AvailabilityBatchOperation::EnsureDemand(demand));
        } else {
            batch.push(AvailabilityBatchOperation::EnsureDemand(
                DemandKey::manual_cli(),
            ));
        }
        let transaction = self
            .prepare_project_lifecycle_transaction(
                *target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?;
        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await?;
        self.clear_service_stop_suppressions(instance_id).await;
        drop(publication_guard);
        drop(availability_guard);
        drop(transition_guard);

        if let Some(path) = self.active_path_for_instance(instance_id).await {
            self.watch_config(path).await;
        }
        self.converge_managed_instance(instance_id, event_tx, verbose, true)
            .await?;
        Ok(())
    }

    async fn reload_catalogued_instance(
        &self,
        instance_id: ProjectInstanceId,
        requested_path: PathBuf,
    ) -> Result<()> {
        let coordinator = self.availability_coordinator(instance_id).await;
        let _runtime_guard = coordinator.runtime.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let requested_path = if self
            .path_matches_instance(&requested_path, instance_id)
            .await
        {
            Some(Self::canonicalize_path(&requested_path))
        } else {
            None
        };

        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {
                self.converge_availability_locked(
                    instance_id,
                    requested_path,
                    None,
                    AvailabilityConvergenceOptions {
                        verbose: false,
                        apply_config_when_up: true,
                        defer_config_reload_during_cooldown: true,
                        service_readiness_timeout: SERVICE_READINESS_TIMEOUT,
                        share_service_readiness_budget: false,
                        retry_mode: AvailabilityRetryMode::ConfigurationChange,
                    },
                )
                .await?;
                return Ok(());
            }
            AvailabilityManagementState::PendingInitial => return Ok(()),
            AvailabilityManagementState::LegacyUnmanaged => {}
        }

        let path = requested_path
            .or(self.active_path_for_instance(instance_id).await)
            .context("catalogued project instance has no active path")?;
        let action = self
            .apply_config_for_instance(path, None, false, Some(instance_id), true)
            .await;

        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {
                self.converge_availability_locked(
                    instance_id,
                    None,
                    None,
                    AvailabilityConvergenceOptions {
                        verbose: false,
                        apply_config_when_up: true,
                        defer_config_reload_during_cooldown: true,
                        service_readiness_timeout: SERVICE_READINESS_TIMEOUT,
                        share_service_readiness_budget: false,
                        retry_mode: AvailabilityRetryMode::ConfigurationChange,
                    },
                )
                .await?;
                Ok(())
            }
            AvailabilityManagementState::PendingInitial
            | AvailabilityManagementState::LegacyUnmanaged => action,
        }
    }

    async fn converge_managed_instance(
        &self,
        instance_id: ProjectInstanceId,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        apply_config_when_up: bool,
    ) -> Result<ConvergenceDecision> {
        self.converge_managed_instance_with_readiness_timeout(
            instance_id,
            event_tx,
            verbose,
            apply_config_when_up,
            SERVICE_READINESS_TIMEOUT,
        )
        .await
    }

    async fn converge_managed_instance_automatic(
        &self,
        instance_id: ProjectInstanceId,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        apply_config_when_up: bool,
    ) -> Result<ConvergenceDecision> {
        let coordinator = self.availability_coordinator(instance_id).await;
        let _runtime_guard = coordinator.runtime.lock().await;
        self.converge_managed_instance_locked_with_mode(
            instance_id,
            event_tx,
            verbose,
            apply_config_when_up,
            SERVICE_READINESS_TIMEOUT,
            AvailabilityRetryMode::Automatic,
        )
        .await
    }

    async fn try_availability_runtime_guard(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Option<OwnedMutexGuard<()>> {
        let coordinator = self.availability_coordinator(instance_id).await;
        coordinator.runtime.clone().try_lock_owned().ok()
    }

    async fn converge_managed_instance_with_readiness_timeout(
        &self,
        instance_id: ProjectInstanceId,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        apply_config_when_up: bool,
        service_readiness_timeout: std::time::Duration,
    ) -> Result<ConvergenceDecision> {
        let coordinator = self.availability_coordinator(instance_id).await;
        let _runtime_guard = coordinator.runtime.lock().await;
        self.converge_managed_instance_locked(
            instance_id,
            event_tx,
            verbose,
            apply_config_when_up,
            service_readiness_timeout,
        )
        .await
    }

    async fn converge_managed_instance_locked(
        &self,
        instance_id: ProjectInstanceId,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        apply_config_when_up: bool,
        service_readiness_timeout: std::time::Duration,
    ) -> Result<ConvergenceDecision> {
        self.converge_managed_instance_locked_with_mode(
            instance_id,
            event_tx,
            verbose,
            apply_config_when_up,
            service_readiness_timeout,
            AvailabilityRetryMode::Explicit,
        )
        .await
    }

    async fn converge_managed_instance_locked_with_mode(
        &self,
        instance_id: ProjectInstanceId,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        apply_config_when_up: bool,
        service_readiness_timeout: std::time::Duration,
        retry_mode: AvailabilityRetryMode,
    ) -> Result<ConvergenceDecision> {
        Ok(self
            .converge_managed_instance_outcome_locked(
                instance_id,
                event_tx,
                verbose,
                apply_config_when_up,
                service_readiness_timeout,
                retry_mode,
            )
            .await?
            .decision)
    }

    async fn converge_managed_instance_outcome_locked(
        &self,
        instance_id: ProjectInstanceId,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        apply_config_when_up: bool,
        service_readiness_timeout: std::time::Duration,
        retry_mode: AvailabilityRetryMode,
    ) -> Result<AvailabilityConvergenceOutcome> {
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_project_verified(instance_id).await?;
        let was_active = self.active_path_for_instance(instance_id).await.is_some();
        self.watch_active_instance(instance_id).await;
        let outcome = self
            .converge_availability_locked(
                instance_id,
                None,
                event_tx,
                AvailabilityConvergenceOptions {
                    verbose,
                    apply_config_when_up,
                    defer_config_reload_during_cooldown: false,
                    service_readiness_timeout,
                    share_service_readiness_budget: matches!(
                        retry_mode,
                        AvailabilityRetryMode::Automatic
                            | AvailabilityRetryMode::AutomaticLifecycleOnly
                    ) && service_readiness_timeout
                        == BACKGROUND_SERVICE_READINESS_TIMEOUT,
                    retry_mode,
                },
            )
            .await?;
        if !was_active && self.active_path_for_instance(instance_id).await.is_some() {
            self.watch_active_instance(instance_id).await;
        }
        Ok(outcome)
    }

    async fn converge_availability_locked(
        &self,
        instance_id: ProjectInstanceId,
        mut requested_path: Option<PathBuf>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        options: AvailabilityConvergenceOptions,
    ) -> Result<AvailabilityConvergenceOutcome> {
        let mut durability_error = None;
        loop {
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.lifecycle_publication_lock.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let mut availability = match self.load_availability(instance_id).await {
                Ok(availability) => availability,
                Err(error) => {
                    return Self::surface_availability_durability(
                        Err(error.into()),
                        durability_error,
                    );
                }
            };
            let (decision, sweep_durability_error) =
                match Self::sweep_availability(&mut availability).await {
                    Ok(result) => result,
                    Err(error) => {
                        return Self::surface_availability_durability(Err(error), durability_error);
                    }
                };
            Self::merge_availability_durability(&mut durability_error, sweep_durability_error);
            let snapshot = match availability.snapshot().await {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    return Self::surface_availability_durability(
                        Err(error.into()),
                        durability_error,
                    );
                }
            };
            if matches!(decision, ConvergenceDecision::EnsureUp)
                && !matches!(options.retry_mode, AvailabilityRetryMode::Explicit)
                && let Some(path) = self.active_path_for_instance(instance_id).await
                && self
                    .drafts
                    .read(&path)
                    .await?
                    .is_some_and(|draft| draft.terminal.is_some())
            {
                self.clear_availability_retry(instance_id);
                return Self::surface_availability_durability(
                    Ok(AvailabilityConvergenceOutcome {
                        decision,
                        availability: snapshot,
                    }),
                    durability_error,
                );
            }
            let mut retry_claim = match self.availability_retry_attempt(
                instance_id,
                decision,
                &snapshot,
                options.retry_mode,
            ) {
                AvailabilityRetryAttempt::Proceed => None,
                AvailabilityRetryAttempt::Claimed(claim) => Some(claim),
                AvailabilityRetryAttempt::Deferred => {
                    drop(publication_guard);
                    return Self::surface_availability_durability(
                        Ok(AvailabilityConvergenceOutcome {
                            decision,
                            availability: snapshot,
                        }),
                        durability_error,
                    );
                }
            };
            drop(publication_guard);
            let mut project_path = requested_path
                .take()
                .or(self.active_path_for_instance(instance_id).await);
            let mut restore_error = None;
            if project_path.is_none() && matches!(decision, ConvergenceDecision::EnsureUp) {
                match self
                    .try_restore_missing_project_for_convergence(
                        instance_id,
                        matches!(options.retry_mode, AvailabilityRetryMode::Explicit),
                    )
                    .await
                {
                    Ok(Some(restored)) => {
                        project_path = Some(restored);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        restore_error = Some(error);
                    }
                }
            }

            let Some(project_path) = project_path else {
                let action = self.stop_project_instance(instance_id).await;
                let _publication_guard = self.lifecycle_publication_lock.lock().await;
                self.ensure_lifecycle_publication_available()?;
                if matches!(decision, ConvergenceDecision::EnsureUp) && action.is_ok() {
                    let message = restore_error.map_or_else(
                        || format!("project instance {instance_id} is missing from the filesystem"),
                        |error| format!("{error:#}"),
                    );
                    self.set_availability_runtime_recovery_identity(instance_id, None);
                    let publication = availability.record_convergence_error(message.clone()).await;
                    let result = self.finish_failed_availability_action(
                        instance_id,
                        decision,
                        anyhow::anyhow!(message),
                        publication,
                        retry_claim.as_mut(),
                    );
                    let result = match result {
                        Ok(_) => unreachable!("a failed availability action cannot succeed"),
                        Err(error) => Err(error),
                    };
                    return Self::surface_availability_durability(result, durability_error);
                }
                let result = match self
                    .finish_availability_action_locked(
                        &mut availability,
                        instance_id,
                        decision,
                        AvailabilityActionFinalization {
                            result: action,
                            attempted_runtime_identity: None,
                            clear_on_success: matches!(decision, ConvergenceDecision::EnsureDown),
                        },
                        retry_claim.as_mut(),
                    )
                    .await
                {
                    Ok(decision) => availability.snapshot().await.map_or_else(
                        |error| Err(error.into()),
                        |availability| {
                            Ok(AvailabilityConvergenceOutcome {
                                decision,
                                availability,
                            })
                        },
                    ),
                    Err(error) => Err(error),
                };
                return Self::surface_availability_durability(result, durability_error);
            };

            let runtime_identity_before_action =
                self.availability_runtime_identity(instance_id).await;
            let (action, clear_on_success, applied_config) = match decision {
                ConvergenceDecision::EnsureUp => {
                    let has_pending_reload = self
                        .pending_config_reloads
                        .lock()
                        .await
                        .contains(&instance_id);
                    let should_apply = options.apply_config_when_up
                        || has_pending_reload
                        || snapshot.last_convergence_error().is_some()
                        || !self.project_runtime_is_ready(instance_id).await;
                    if should_apply {
                        let action = async {
                            self.draft_attempt_gate(&project_path, instance_id, matches!(options.retry_mode, AvailabilityRetryMode::Explicit)).await?;
                            self.apply_config_for_instance_with_options(
                                project_path.clone(),
                                event_tx.clone(),
                                options.verbose,
                                Some(instance_id),
                                false,
                                ConfigApplyOptions::start_all_with_readiness_timeout(
                                    options.service_readiness_timeout,
                                    options.share_service_readiness_budget
                                        && retry_claim.is_some(),
                                ),
                            )
                            .await?;
                            anyhow::ensure!(
                                self.project_runtime_is_ready(instance_id).await,
                                "project instance {instance_id} did not become ready after availability convergence"
                            );
                            Ok(())
                        }
                        .await;
                        let failure = if action.is_err() {
                            Some(self.draft_completed_outcome(instance_id).await.unwrap_or_else(|| "The command did not become ready. Inspect its logs, repair the command, then Resume to retry.".to_owned()))
                        } else {
                            None
                        };
                        self.drafts.record_attempt(&project_path, failure).await?;
                        (action, true, true)
                    } else {
                        (Ok(()), true, false)
                    }
                }
                ConvergenceDecision::PreserveRuntimeUntil { .. } => {
                    if options.defer_config_reload_during_cooldown {
                        self.pending_config_reloads.lock().await.insert(instance_id);
                    }
                    (Ok(()), false, false)
                }
                ConvergenceDecision::EnsureDown => {
                    if self.project_runtime_exists(instance_id).await {
                        (self.stop_project_instance(instance_id).await, true, false)
                    } else {
                        (Ok(()), true, false)
                    }
                }
            };

            if action.is_ok() && applied_config {
                self.pending_config_reloads
                    .lock()
                    .await
                    .remove(&instance_id);
            }
            let attempted_runtime_identity = if applied_config {
                let identity_after_action = self.availability_runtime_identity(instance_id).await;
                (identity_after_action != runtime_identity_before_action)
                    .then_some(identity_after_action)
            } else {
                None
            };

            let _publication_guard = self.lifecycle_publication_lock.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let (latest_decision, latest_durability_error) =
                match Self::sweep_availability(&mut availability).await {
                    Ok(result) => result,
                    Err(error) => {
                        return Self::surface_availability_durability(Err(error), durability_error);
                    }
                };
            Self::merge_availability_durability(&mut durability_error, latest_durability_error);
            if action
                .as_ref()
                .is_err_and(|error| error.downcast_ref::<DaemonShuttingDown>().is_some())
            {
                let Err(error) = action else {
                    unreachable!("checked error action")
                };
                return Self::surface_availability_durability(Err(error), durability_error);
            }
            if latest_decision != decision {
                match &action {
                    Ok(()) if clear_on_success => {
                        let (_, clear_durability_error) =
                            match Self::capture_availability_publication(
                                availability.clear_convergence_error().await,
                            ) {
                                Ok(result) => result,
                                Err(error) => {
                                    return Self::surface_availability_durability(
                                        Err(error),
                                        durability_error,
                                    );
                                }
                            };
                        Self::merge_availability_durability(
                            &mut durability_error,
                            clear_durability_error,
                        );
                    }
                    Err(error)
                        if error
                            .downcast_ref::<AvailabilityStartSuperseded>()
                            .is_none() =>
                    {
                        let (_, record_durability_error) =
                            match Self::capture_availability_publication(
                                availability
                                    .record_convergence_error(format!("{error:#}"))
                                    .await,
                            ) {
                                Ok(result) => result,
                                Err(record_error) => {
                                    return Self::surface_availability_durability(
                                        Err(record_error.context(format!(
                                            "failed to record availability convergence error after: {error:#}"
                                        ))),
                                        durability_error,
                                    );
                                }
                            };
                        Self::merge_availability_durability(
                            &mut durability_error,
                            record_durability_error,
                        );
                    }
                    Ok(()) | Err(_) => {}
                }
                continue;
            }

            if action.as_ref().is_err_and(|error| {
                error
                    .downcast_ref::<AvailabilityStartSuperseded>()
                    .is_some()
            }) {
                continue;
            }

            let result = match self
                .finish_availability_action_locked(
                    &mut availability,
                    instance_id,
                    decision,
                    AvailabilityActionFinalization {
                        result: action,
                        attempted_runtime_identity,
                        clear_on_success,
                    },
                    retry_claim.as_mut(),
                )
                .await
            {
                Ok(decision) => availability.snapshot().await.map_or_else(
                    |error| Err(error.into()),
                    |availability| {
                        Ok(AvailabilityConvergenceOutcome {
                            decision,
                            availability,
                        })
                    },
                ),
                Err(error) => Err(error),
            };
            return Self::surface_availability_durability(result, durability_error);
        }
    }

    async fn finish_availability_action_locked(
        &self,
        availability: &mut AvailabilityStore<SharedAvailabilityClock>,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        finalization: AvailabilityActionFinalization,
        retry_claim: Option<&mut AvailabilityRetryClaim>,
    ) -> Result<ConvergenceDecision> {
        self.ensure_lifecycle_publication_available()?;
        match finalization.result {
            Ok(()) => {
                let clear_publication = if finalization.clear_on_success {
                    availability.clear_convergence_error().await
                } else {
                    Ok(false)
                };
                self.finish_successful_availability_action(
                    instance_id,
                    decision,
                    clear_publication,
                    retry_claim,
                )
            }
            Err(error) => {
                let recovery_identity = if matches!(decision, ConvergenceDecision::EnsureUp)
                    && !self.project_runtime_is_ready(instance_id).await
                {
                    finalization.attempted_runtime_identity
                } else {
                    None
                };
                self.set_availability_runtime_recovery_identity(instance_id, recovery_identity);
                let message = format!("{error:#}");
                let publication = availability.record_convergence_error(message).await;
                self.finish_failed_availability_action(
                    instance_id,
                    decision,
                    error,
                    publication,
                    retry_claim,
                )
            }
        }
    }

    fn finish_successful_availability_action(
        &self,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        clear_publication: std::result::Result<bool, AvailabilityError>,
        retry_claim: Option<&mut AvailabilityRetryClaim>,
    ) -> Result<ConvergenceDecision> {
        let clear_durability_error = match Self::capture_availability_publication(clear_publication)
        {
            Ok((_, durability_error)) => durability_error,
            Err(clear_error) => {
                if matches!(decision, ConvergenceDecision::EnsureUp) && retry_claim.is_none() {
                    self.record_availability_retry_failure(instance_id);
                }
                return Err(clear_error.context("failed to clear availability convergence error"));
            }
        };
        self.clear_availability_retry(instance_id);
        if let Some(claim) = retry_claim {
            claim.disarm();
        }
        Self::surface_availability_durability(Ok(decision), clear_durability_error)
    }

    fn finish_failed_availability_action(
        &self,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        error: anyhow::Error,
        publication: std::result::Result<bool, AvailabilityError>,
        retry_claim: Option<&mut AvailabilityRetryClaim>,
    ) -> Result<ConvergenceDecision> {
        let record_durability_error = match Self::capture_availability_publication(publication) {
            Ok((_, durability_error)) => durability_error,
            Err(record_error) => {
                if matches!(decision, ConvergenceDecision::EnsureUp) && retry_claim.is_none() {
                    self.record_availability_retry_failure(instance_id);
                }
                return Err(error.context(format!(
                    "failed to record availability convergence error: {record_error}"
                )));
            }
        };
        if matches!(decision, ConvergenceDecision::EnsureUp) {
            self.record_availability_retry_failure(instance_id);
        } else {
            self.clear_availability_retry(instance_id);
        }
        if let Some(claim) = retry_claim {
            claim.disarm();
        }
        Self::surface_availability_durability(Err(error), record_durability_error)
    }

    fn canonicalize_path(path: &Path) -> PathBuf {
        locald_core::normalize_project_locator(path).unwrap_or_else(|_| path.to_path_buf())
    }

    async fn transition_lock_for_path(&self, path: &Path) -> (PathBuf, Arc<Mutex<()>>) {
        let canonical = Self::canonicalize_path(path);
        let transition_lock = {
            let mut locks = self.config_transition_locks.lock().await;
            locks
                .entry(canonical.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        (canonical, transition_lock)
    }

    async fn lock_config_transition_paths(
        &self,
        paths: &BTreeSet<PathBuf>,
    ) -> Vec<OwnedMutexGuard<()>> {
        let mut guards = Vec::with_capacity(paths.len());
        for path in paths {
            let (_, transition_lock) = self.transition_lock_for_path(path).await;
            guards.push(transition_lock.lock_owned().await);
        }
        guards
    }

    async fn lock_service_runtime_transition(
        &self,
        key: &ServiceKey,
    ) -> Option<(
        PathBuf,
        OwnedMutexGuard<()>,
        tokio::sync::OwnedRwLockReadGuard<()>,
    )> {
        loop {
            let path = self.get_service_path_by_key(key).await?;
            let (canonical, transition_lock) = self.transition_lock_for_path(&path).await;
            let transition_guard = transition_lock.lock_owned().await;
            let runtime_projection_guard = self.runtime_projection_lock.clone().read_owned().await;
            match self.get_service_path_by_key(key).await {
                Some(current_path) if Self::canonicalize_path(&current_path) == canonical => {
                    return Some((canonical, transition_guard, runtime_projection_guard));
                }
                Some(_) => {
                    drop(runtime_projection_guard);
                    drop(transition_guard);
                }
                None => return None,
            }
        }
    }

    pub async fn get_service_path(&self, name: &str) -> Option<PathBuf> {
        let services = self.services.lock().await;
        let key = Self::unique_service_key(&services, name).ok().flatten()?;
        services.get(&key).map(|s| s.path.clone())
    }

    async fn resolve_unique_service_key(&self, name: &str) -> Result<Option<ServiceKey>> {
        let services = self.services.lock().await;
        Self::unique_service_key(&services, name)
    }

    async fn resolve_instance_service_key(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Option<ServiceKey> {
        let services = self.services.lock().await;
        Self::service_key_for_instance(&services, instance_id, name)
    }

    async fn resolve_selected_service_key(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<Option<ServiceKey>> {
        let managed = match instance_id {
            Some(instance_id) => Ok(self.resolve_instance_service_key(instance_id, name).await),
            None => self.resolve_unique_service_key(name).await,
        }?;
        if let Some(managed_key) = &managed
            && let Some(published_key) = self
                .resolve_selected_published_service_key(instance_id, name)
                .await?
        {
            anyhow::bail!(
                "service selector `{name}` is ambiguous between managed instance {} and externally published instance {}; select the intended project instance explicitly",
                managed_key.instance(),
                published_key.instance()
            );
        }
        Ok(managed)
    }

    async fn resolve_selected_published_service_key(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<Option<ServiceKey>> {
        let registry = self.registry.lock().await;
        let mut matches = Vec::new();
        for (candidate_instance, declarations) in registry.published_declarations() {
            if instance_id.is_some_and(|expected| expected != candidate_instance) {
                continue;
            }
            let display_name = registry
                .instances
                .get(&candidate_instance)
                .and_then(|record| record.display_name.as_deref());
            for service_name in declarations.keys() {
                let full_name =
                    display_name.map(|project_name| format!("{project_name}:{service_name}"));
                if service_name.as_str() == name || full_name.as_deref() == Some(name) {
                    matches.push(ServiceKey::new(candidate_instance, service_name.clone()));
                }
            }
        }
        let first = matches.pop();
        if let Some(other) = matches.pop() {
            let first = first
                .as_ref()
                .expect("second published match requires first");
            anyhow::bail!(
                "published service `{name}` is ambiguous across project instances {} and {}",
                first.instance(),
                other.instance()
            );
        }
        Ok(first)
    }

    async fn selected_published_service_status(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<Option<ServiceStatus>> {
        let Some(key) = self
            .resolve_selected_published_service_key(instance_id, name)
            .await?
        else {
            return Ok(None);
        };
        let projection = {
            let registry = self.registry.lock().await;
            registry
                .instances
                .get(&key.instance())
                .cloned()
                .zip(registry.published_declaration_by_key(&key).cloned())
        };
        let Some((record, declaration)) = projection else {
            return Ok(None);
        };
        Ok(Some(
            self.published_service_status(&record, &declaration).await,
        ))
    }

    async fn reject_published_service_operation(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
        operation: &str,
    ) -> Result<()> {
        if self
            .resolve_selected_published_service_key(instance_id, name)
            .await?
            .is_some()
        {
            anyhow::bail!(
                "service `{name}` is externally managed; locald cannot {operation} its process, binding, route, or data. Use the service's owning workflow instead; no lifecycle state was changed"
            );
        }
        Ok(())
    }

    pub(crate) async fn reject_published_service_logs(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        if self
            .resolve_selected_published_service_key(instance_id, name)
            .await?
            .is_some()
        {
            anyhow::bail!(
                "service `{name}` is externally managed; locald does not own its process logs. Inspect logs through the service's owning workflow"
            );
        }
        Ok(())
    }

    async fn get_service_path_by_key(&self, key: &ServiceKey) -> Option<PathBuf> {
        let services = self.services.lock().await;
        services.get(key).map(|service| service.path.clone())
    }

    pub async fn get_service_env(&self, name: &str) -> Result<HashMap<String, String>> {
        let key = self
            .resolve_selected_service_key(None, name)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Service {name} not found"));
        let key = match key {
            Ok(key) => key,
            Err(error) => {
                self.reject_published_service_operation(
                    None,
                    name,
                    "provide a runtime environment for",
                )
                .await?;
                return Err(error);
            }
        };
        let Some((_path, _transition_guard, _runtime_projection_guard)) =
            self.lock_service_runtime_transition(&key).await
        else {
            anyhow::bail!("Service {name} not found");
        };

        let (instance_id, config, service_config, path, port_result, sticky_port) = {
            let services = self.services.lock().await;
            let service = services
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("Service {name} not found"))?;

            let port_result = match &service.runtime_state {
                ServiceRuntime::Controller(c) => Err(c.clone()),
                ServiceRuntime::None => Ok(None),
            };

            (
                service.instance_id,
                service.config.clone(),
                service.service_config.clone(),
                service.path.clone(),
                port_result,
                service.sticky_port,
            )
        };

        let port = match port_result {
            Ok(p) => p,
            Err(c) => c.lock().await.read_state().await.port,
        };

        // Load .env if exists
        let env_path = path.join(".env");
        let mut dot_env_vars = HashMap::new();
        if env_path.exists() {
            if let Ok(iter) = dotenvy::from_path_iter(&env_path) {
                for (k, v) in iter.flatten() {
                    dot_env_vars.insert(k, v);
                }
            }
        }

        let trusted_launch_path = self.trusted_launch_path_if_present(instance_id).await?;
        let (mut combined_env, _) = Self::effective_service_env(
            &config,
            &dot_env_vars,
            &service_config,
            trusted_launch_path.as_deref(),
        );
        Self::ensure_host_launch_context(
            &config.project.name,
            Self::configured_service_name(name, &config),
            &service_config,
            &combined_env,
        )?;

        if let Some(p) = port.or(sticky_port) {
            combined_env.insert("PORT".to_string(), p.to_string());
        }

        let manager = self.clone();
        let lookup = move |service_name: String, field: String| {
            let manager = manager.clone();
            async move {
                manager
                    .get_service_field(&service_name, &field, instance_id)
                    .await
            }
        };

        let resolved_env = ConfigLoader::resolve_env(&combined_env, &config, lookup).await?;
        Ok(resolved_env)
    }

    /// Inspects the runtime details of a service.
    ///
    /// Returns a JSON value containing:
    /// - Configuration
    /// - PID / Container ID
    /// - Port assignments
    /// - Health status
    ///
    /// # Errors
    ///
    /// Returns an error if the service is not found.
    #[allow(clippy::significant_drop_tightening)]
    pub async fn inspect(&self, name: &str) -> Result<serde_json::Value> {
        self.inspect_selected_service(None, name).await
    }

    pub(crate) async fn inspect_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<serde_json::Value> {
        self.inspect_selected_service(Some(instance_id), name).await
    }

    #[allow(clippy::significant_drop_tightening)]
    async fn inspect_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<serde_json::Value> {
        let key = self.resolve_selected_service_key(instance_id, name).await?;
        let Some(key) = key else {
            if let Some(status) = self
                .selected_published_service_status(instance_id, name)
                .await?
            {
                return Ok(serde_json::json!({
                    "name": status.name,
                    "instance_id": status.instance_id,
                    "service_type": status.service_type,
                    "pid": null,
                    "container_id": null,
                    "port": null,
                    "path": status.path,
                    "status": status.status,
                    "health_status": status.health_status,
                    "health_source": status.health_source,
                    "domain": status.domain,
                    "url": status.url,
                    "warnings": status.warnings,
                    "publication": status.publication,
                    "config": { "type": "published" },
                }));
            }
            anyhow::bail!("Service not found");
        };
        let proxy_ports = { *self.proxy_ports.lock().await };
        let (service_config, path, health_status, health_source, runtime_info, domain, warnings) = {
            let services = self.services.lock().await;
            let service = services
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("Service not found"))?;

            let short_name = Self::configured_service_name(name, &service.config);
            let config = service.config.services.get(short_name).cloned();

            let runtime_info = match &service.runtime_state {
                ServiceRuntime::Controller(c) => Err(c.clone()),
                ServiceRuntime::None => Ok((None::<u32>, None::<String>, None::<u16>, false)),
            };

            (
                config,
                service.path.clone(),
                service.health_status,
                service.health_source,
                runtime_info,
                self.domain_for_service(service.instance_id, name),
                service.warnings.clone(),
            )
        };

        let (pid, container_id, port, status) = match runtime_info {
            Ok((pid, container_id, port, is_running)) => (
                pid,
                container_id,
                port,
                if is_running {
                    locald_core::state::ServiceState::Running
                } else {
                    locald_core::state::ServiceState::Stopped
                },
            ),
            Err(c) => {
                let state = c.lock().await.read_state().await;
                (state.pid, None, state.port, state.status)
            }
        };

        let url = if status == locald_core::state::ServiceState::Running && port.is_some() {
            domain.as_ref().map_or_else(
                || port.map(|p| format!("http://localhost:{p}")),
                |d| {
                    let (proxy_http, proxy_https) = proxy_ports;
                    if let Some(p) = proxy_https {
                        if p == 443 {
                            Some(format!("https://{d}"))
                        } else {
                            Some(format!("https://{d}:{p}"))
                        }
                    } else if let Some(p) = proxy_http {
                        if p == 80 {
                            Some(format!("http://{d}"))
                        } else {
                            Some(format!("http://{d}:{p}"))
                        }
                    } else {
                        // Default to HTTPS (implied port 443)
                        Some(format!("https://{d}"))
                    }
                },
            )
        } else {
            None
        };

        let mut info = serde_json::json!({
            "name": name,
            "instance_id": key.instance(),
            "pid": pid,
            "container_id": container_id,
            "port": port,
            "path": path,
            "health_status": health_status,
            "health_source": health_source,
            "domain": domain,
            "url": url,
            "warnings": warnings,
        });

        if let Some(obj) = info.as_object_mut() {
            obj.insert("config".to_string(), serde_json::to_value(&service_config)?);
        }

        Ok(info)
    }

    pub fn spawn_metrics_collector(&self) {
        let manager = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                interval.tick().await;
                manager.collect_metrics().await;
            }
        });
    }

    async fn collect_metrics(&self) {
        let services = {
            let services = self.services.lock().await;
            services
                .iter()
                .map(|(name, service)| {
                    (
                        name.clone(),
                        service.instance_id,
                        service.controller_generation,
                        service.runtime_state.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };

        for (name, instance_id, controller_generation, runtime) in services {
            if let ServiceRuntime::Controller(c) = runtime {
                let metrics = {
                    let c = c.lock().await;
                    c.metrics().await
                };

                if let Ok(Some(mut m)) = metrics {
                    let services = self.services.lock().await;
                    let current_display_name = services.get(&name).and_then(|service| {
                        (service.instance_id == instance_id
                            && service.controller_generation == controller_generation
                            && matches!(service.runtime_state, ServiceRuntime::Controller(_)))
                        .then(|| Self::service_display_name(&name, service))
                    });
                    if let Some(display_name) = current_display_name {
                        m.name = display_name;
                        m.instance_id = Some(instance_id);
                        m.service_name = Some(name.name().as_str().to_owned());
                        let _ = self.event_sender.send(Event::Metrics(m));
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl ServiceResolver for ProcessManager {
    async fn resolve_service_by_domain(
        &self,
        domain: &str,
    ) -> Option<locald_core::resolver::DomainResolution> {
        self.resolve_service_by_domain(domain).await
    }
    async fn project_availability_by_domain(
        &self,
        domain: &str,
    ) -> Option<ProjectAvailabilityStatus> {
        self.project_availability_by_domain(domain).await
    }
    async fn set_http_port(&self, port: Option<u16>) {
        self.set_http_port(port).await;
    }
    async fn set_https_port(&self, port: Option<u16>) {
        self.set_https_port(port).await;
    }
}

#[cfg(test)]
mod tests;
