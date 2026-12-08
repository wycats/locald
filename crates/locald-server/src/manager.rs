#![allow(clippy::collapsible_if)]
#![allow(clippy::option_if_let_else)]
mod agent_workspace;
mod availability_convergence;
mod availability_runtime;
mod config_apply;
mod drafts;
mod lifecycle_transactions;
mod log_hub;
mod project_commands;
mod project_verification;
mod publication_store;
mod publisher_runtime;
mod runtime_recovery;
mod service_runtime;
#[cfg(test)]
mod test_hooks;
mod watch_cleanup;
#[cfg(test)]
use availability_runtime::{
    AVAILABILITY_BUSY_RETRY_DELAY, AVAILABILITY_MAINTENANCE_INTERVAL,
    AvailabilityActionFinalization, AvailabilityManagementState, AvailabilityRetryAttempt,
    AvailabilityRetryMode, AvailabilityRetryState, AvailabilityStartSuperseded,
    ReentrantAvailabilityTransition,
};
use availability_runtime::{
    AvailabilityRuntime, AvailabilityRuntimeIdentity, PendingInitialAvailabilityGuard,
    SharedAvailabilityClock,
};
use config_apply::{ConfigApplyOptions, ConfigIdentityExpectation, ConfigPhysicalIdentity};
#[cfg(test)]
use config_apply::{ConfigTransitionPlan, PrepublicationStopOptions};
use lifecycle_transactions::{
    CataloguedLifecycleTarget, CataloguedStartRequest, LifecycleAttachments,
    LifecycleTargetResolution,
};
pub(crate) use log_hub::InstanceLogEntry;
#[cfg(test)]
use log_hub::LogBuffer;
use log_hub::LogHub;
pub use publication_store::HostSetWriter;
use publication_store::{
    CatalogPublicationOutcome, PublicationContext, PublicationGuard, PublicationStore,
};
#[cfg(test)]
use publisher_runtime::PublisherBeginOperations;
use publisher_runtime::{
    PublisherAcquisitionOperation, PublisherBeginAdmission, PublisherBeginCompletion,
    PublisherBeginOwnerAdmissionGuard, PublisherBeginRequest, PublisherColdAdmission,
    PublisherRuntime, ServiceListenerRuntime,
};
use service_runtime::ServiceTable;
#[cfg(test)]
use test_hooks::{ConfigPublicationHook, HookPoint, TestCounter, TestHooks};
use watch_cleanup::{GENERATED_FILE_CLEANUP_WARNING, WatchAndCleanup};
#[cfg(test)]
use watch_cleanup::{
    collect_invalidated_generated_watch_paths, config_reload_event_is_relevant,
    enqueue_config_reload, generated_projection_watch_paths, generated_source_watch_candidates,
    projection_reconciliation_event_is_relevant,
};

#[cfg(test)]
use crate::catalog_publication::catalog_schema_version;
#[cfg(test)]
use crate::catalog_publication::{
    CatalogPublicationPhase, CatalogPublicationTransaction, host_set_for_catalog,
};
use crate::config_loader::ConfigLoader;
use crate::generated_files::GeneratedFileSet;
use crate::health::HealthMonitor;
#[cfg(test)]
use crate::health::ReadinessRequirement;
#[cfg(test)]
use crate::lifecycle_migration::{
    availability_demand_for_attachment_source, manual_cli_session_demand,
    plan_project_lifecycle_migration,
};
#[cfg(test)]
use crate::lifecycle_transaction::{
    AttachmentTransactionImages, CatalogTransactionImages, LegacyV1File, LifecycleTransaction,
    LifecycleTransactionKind, LifecycleTransactionPhase,
};
use crate::port_allocator::PortAllocator;
#[cfg(test)]
use crate::publication::PublisherAcquisitionPreparation;
use crate::publication::{
    PublisherAuthority, PublisherCandidateAcquisitionPreparation, PublisherPreparationWaiter,
    PublisherPrincipal, RetainedListenerCapability,
};
use crate::runtime::Runtime;
use crate::state::StateManager;
use anyhow::{Context, Result};
#[cfg(test)]
use locald_core::Clock;
#[cfg(test)]
use locald_core::attachments::{Attachment, AttachmentStoreSnapshot, EditorSession};
#[cfg(test)]
use locald_core::attachments::{AttachmentSource, ProjectFilter, ProjectSection};
use locald_core::attachments::{AttachmentStore, ManualCliSession};
use locald_core::config::{LocaldConfig, ServiceConfig, TypedServiceConfig};
#[cfg(test)]
use locald_core::ipc::EnsureProjectState;
use locald_core::ipc::{
    BootEvent, Event, LogEntry, PublicationState, PublicationStatus, ServiceStatus,
};
use locald_core::registry::Registry;
use locald_core::resolver::ServiceResolver;
#[cfg(test)]
use locald_core::service::ServiceContext;
use locald_core::service::{
    ListenerName, ServiceController, ServiceFactory, ServiceKey, ServiceName,
    ServiceRuntimeBindings,
};
use locald_core::state::{HealthSource, HealthStatus, ServiceState};
#[cfg(test)]
use locald_core::state::{PersistedProcessIdentity, PersistedServiceState, ServerState};
use locald_core::{
    AgentConversationKey, CatalogPresence, DemandKind, DomainClaim, DomainIndex, DomainName,
    DomainPattern, DomainTarget, ProjectAvailabilityStatus, ProjectDiscovery, ProjectInstanceId,
    PublishedHttpHealthPolicy, PublishedServiceAdmission, PublishedServiceDeclaration,
    SemanticOrigin, SharedDomainIndex, sanitize_project_name_for_dns,
    sanitize_service_name_for_dns,
};
#[cfg(test)]
use locald_core::{
    AgentProjectRegistration, AgentWorkspaceContext, AvailabilityBatch, AvailabilityBatchOperation,
    ConvergenceDecision, DemandKey, ProjectLifecycleState, availability_path,
};
#[cfg(test)]
use locald_core::{AvailabilityError, AvailabilityStore};
#[cfg(test)]
use locald_hosts::HostSet;
use locald_publisher_protocol as publisher_protocol;
#[cfg(test)]
use nix::sys::signal::Signal;
#[cfg(test)]
use notify::{RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
#[cfg(test)]
use std::time::SystemTime;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, RwLock, broadcast};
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
const PROXY_READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const SERVICE_READINESS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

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

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("Service not found")]
pub struct ServiceNotFoundError;

struct ServiceStatusListSnapshot {
    entries: Vec<(ProjectInstanceId, ServiceStatus)>,
    runtime_identities: HashMap<ProjectInstanceId, AvailabilityRuntimeIdentity>,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("locald is shutting down")]
struct DaemonShuttingDown;

struct TaskGuard(tokio::task::JoinHandle<()>);
impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ServiceProjectionToken {
    instance_id: ProjectInstanceId,
    controller_generation: u64,
    projection_generation: u64,
    has_controller: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RuntimeRestorePlan;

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
    services: ServiceTable,
    logs: LogHub,
    pub event_sender: broadcast::Sender<Event>,
    runtime: Arc<Runtime>,
    proxy_ports: Arc<Mutex<(Option<u16>, Option<u16>)>>, // (http, https)
    proxy_ports_changed: Arc<Notify>,
    watch_cleanup: WatchAndCleanup,
    publication: PublicationStore,
    publisher: PublisherRuntime,
    attachments: LifecycleAttachments,
    availability: AvailabilityRuntime,
    health_monitor: HealthMonitor,
    factories: Vec<Arc<dyn ServiceFactory>>,
    port_allocator: PortAllocator,
    config_transition_locks: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    drafts: crate::drafts::DraftStore,
    draft_operations: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    runtime_projection_lock: Arc<RwLock<()>>,
    project_verification: Arc<project_verification::ProjectVerification>,
    shutting_down: Arc<AtomicBool>,
    #[cfg(test)]
    test_hooks: Arc<TestHooks>,
}

impl ProcessManager {
    async fn allocate_listener_runtime(
        &self,
        key: &ServiceKey,
        service_config: &ServiceConfig,
        primary_port: Option<u16>,
        display_name: &str,
    ) -> Result<ServiceListenerRuntime> {
        let previous = self
            .publisher
            .listener_runtimes()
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

    async fn release_listener_guards(&self, key: &ServiceKey) {
        self.publisher.release_listener_guards(key).await;
    }

    async fn remove_listener_runtime(&self, key: &ServiceKey) {
        self.publisher.remove_listener_runtime(key).await;
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(AtomicOrdering::Acquire)
    }

    pub(crate) async fn wait_for_availability_maintenance(&self) {
        self.availability.wait_for_maintenance().await;
    }

    async fn trusted_launch_path_if_present(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<Option<String>> {
        if !self.availability.record_exists(instance_id).await? {
            return Ok(None);
        }
        let mut availability = self.availability.load(instance_id).await?;
        Ok(availability
            .snapshot()
            .await?
            .trusted_launch_path()
            .map(ToOwned::to_owned))
    }

    fn ensure_accepting_new_lifecycle_request(&self) -> Result<()> {
        if self.is_shutting_down() {
            Err(DaemonShuttingDown.into())
        } else {
            Ok(())
        }
    }

    fn ensure_accepting_lifecycle_requests(&self) -> Result<()> {
        let availability_transition_admitted = self.availability.is_transition_admitted();
        if self.is_shutting_down() && !availability_transition_admitted {
            Err(DaemonShuttingDown.into())
        } else {
            Ok(())
        }
    }

    fn publication_context(&self) -> PublicationContext<'_> {
        PublicationContext {
            publisher_authority: self.publisher.authority(),
            publisher_transition_lock: self.publisher.transition_lock(),
            #[cfg(test)]
            test_hooks: &self.test_hooks,
        }
    }

    fn ensure_lifecycle_publication_available(&self) -> Result<()> {
        self.publication.ensure_lifecycle_publication_available()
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
        self.availability
            .run_admitted_transition(
                || self.ensure_accepting_new_lifecycle_request(),
                make_transition,
            )
            .await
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
        let (event_tx, _) = broadcast::channel(100);
        let logs = LogHub::new(external_log_sender, event_tx.clone());

        let services = ServiceTable::new(state_manager);
        let proxy_ports = Arc::new(Mutex::new((None, None)));
        let proxy_ports_changed = Arc::new(Notify::new());

        let (publication, publisher_authority) =
            PublicationStore::new(registry, &availability_data_dir)?;
        let publisher = PublisherRuntime::new(publisher_authority);
        let drafts = crate::drafts::DraftStore::new(&availability_data_dir);
        let availability =
            AvailabilityRuntime::new(availability_data_dir, availability_clock, event_tx.clone());

        let health_monitor = HealthMonitor::new(
            services.shared_map(),
            event_tx.clone(),
            proxy_ports.clone(),
            publication.domain_index().clone(),
        );

        let runtime = Arc::new(Runtime::new(notify_socket_path));

        let factories: Vec<Arc<dyn ServiceFactory>> = vec![
            Arc::new(crate::service::postgres::PostgresFactory),
            Arc::new(crate::service::site::SiteFactory),
            Arc::new(crate::service::exec::ExecFactory::new(
                runtime.process.clone(),
            )),
        ];

        Ok(Self {
            services,
            logs,
            event_sender: event_tx,
            runtime,
            proxy_ports,
            proxy_ports_changed,
            watch_cleanup: WatchAndCleanup::new(),
            publication,
            publisher,
            attachments: LifecycleAttachments::new(attachments),
            availability,
            health_monitor,
            factories,
            port_allocator: PortAllocator::new(),
            config_transition_locks: Arc::new(Mutex::new(HashMap::new())),
            drafts,
            draft_operations: Arc::new(Mutex::new(HashMap::new())),
            runtime_projection_lock: Arc::new(RwLock::new(())),
            project_verification: Arc::new(project_verification::ProjectVerification::default()),
            shutting_down: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            test_hooks: Arc::new(TestHooks::new()),
        })
    }

    #[cfg(test)]
    pub fn set_host_set_writer(&mut self, writer: Arc<dyn HostSetWriter>) {
        self.publication.set_host_set_writer(writer);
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
        self.publication.use_sandbox_host_set_writer();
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
            let paused = match self.availability.load(record.id).await {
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
                    let projection = self.publisher.authority().projection(&key).await;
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
        PublisherRuntime::published_state_guidance(state)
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
        let registry = self.publication.registry().lock().await;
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
        self.publication.domain_index().clone()
    }

    /// Return the authoritative exact hostnames that require hosts-file mappings.
    #[must_use]
    pub fn hosts_domains(&self) -> Vec<String> {
        self.publication.hosts_domains()
    }

    /// Return validated exact names for a privileged hosts-file writer.
    #[must_use]
    pub fn hosts_domain_names(&self) -> Vec<DomainName> {
        self.publication.hosts_domain_names()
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
        PublisherRuntime::build_published_service_admissions(
            instance_id,
            config,
            claims,
            advertised_https_port,
        )
    }

    fn admitted_published_service_projection(
        registry: &Registry,
        instance_id: ProjectInstanceId,
    ) -> Vec<PublishedServiceAdmission> {
        PublisherRuntime::admitted_published_service_projection(registry, instance_id)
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

    fn domain_for_service(&self, instance_id: ProjectInstanceId, name: &str) -> Option<String> {
        self.publication
            .domain_index()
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
        let _publisher_transition = self.publisher.transition_lock().lock().await;
        self.publisher
            .authority()
            .set_project_paused(instance_id, is_paused)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
            .context("failed to publish project pause policy to endpoint authority")?;
        let has_published_declarations = self
            .publication
            .registry()
            .lock()
            .await
            .published_declarations_for_instance(instance_id)
            .is_some_and(|declarations| !declarations.is_empty());
        if changed && has_published_declarations {
            let _ = self.event_sender.send(Event::ServiceListChanged);
        }
        Ok(changed && has_published_declarations)
    }

    #[must_use]
    pub fn log_sender(&self) -> &broadcast::Sender<LogEntry> {
        self.logs.log_sender()
    }

    pub(crate) fn instance_log_sender(&self) -> &broadcast::Sender<InstanceLogEntry> {
        self.logs.instance_log_sender()
    }

    fn retire_log_buffers_for_instance(&self, instance_id: ProjectInstanceId) {
        self.availability.clear_retry(instance_id);
        self.availability
            .remove_runtime_attempt_generation(instance_id);
        self.logs.retire_instance(instance_id);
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
            .publication
            .domain_index()
            .snapshot()
            .domain_for_service(key.instance(), &entry.service)
            .map(ToString::to_string);

        // The services guard is the lifecycle fence for both validation and
        // publication. Retirement takes the same services -> log_buffers lock
        // order, so a validated log cannot recreate a buffer after purge.
        #[cfg(test)]
        self.wait_at_hook(HookPoint::BroadcastLogValidation).await;

        info!("Broadcasting log for {}: {}", entry.service, entry.message);
        self.logs.record_and_emit_event(&key, &entry);
        drop(services);

        self.logs.broadcast_live(key.instance(), entry);
    }

    fn forward_boot_logs_for_instance(
        &self,
        instance_id: ProjectInstanceId,
        tx: tokio::sync::mpsc::Sender<BootEvent>,
    ) -> TaskGuard {
        self.logs.forward_boot_logs(instance_id, tx)
    }

    #[must_use]
    pub fn get_recent_logs(&self) -> Vec<LogEntry> {
        self.logs.recent_logs(None)
    }

    /// Atomically subscribe to daemon events and capture the recent-log
    /// snapshot that precedes them.
    pub(crate) fn subscribe_events_with_log_snapshot(
        &self,
    ) -> (broadcast::Receiver<Event>, Vec<LogEntry>) {
        self.logs.subscribe_events_with_snapshot()
    }

    #[must_use]
    pub fn get_recent_logs_for_instance(
        &self,
        instance_id: Option<ProjectInstanceId>,
    ) -> Vec<LogEntry> {
        self.logs.recent_logs(instance_id)
    }

    #[cfg(test)]
    pub(crate) fn record_log_for_sse_test(&self, key: ServiceKey, entry: LogEntry) {
        self.logs.record_for_sse_test(key, entry);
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
        self.publisher.clone_authority()
    }

    /// Reconcile durable catalog identity and availability pause policy into
    /// the daemon-lifetime publisher authority before transport discovery is
    /// advertised.
    pub(crate) async fn hydrate_publisher_availability_state(&self) -> Result<()> {
        let _publication_guard = self.publication.lock().await;
        let _publisher_transition = self.publisher.transition_lock().lock().await;
        self.ensure_lifecycle_publication_available()?;
        let catalog = self.publication.registry().lock().await.clone();
        for instance_id in catalog.instances.keys().copied() {
            if self.project_verification_pending(instance_id) {
                self.publisher
                    .authority()
                    .set_project_verification_pending(instance_id)
                    .await
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            }
        }
        self.publisher
            .authority()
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
            .publisher
            .authority()
            .project_policy_revision(instance_id)
            .await;
        let paused = self
            .availability
            .load(instance_id)
            .await?
            .snapshot()
            .await?
            .is_paused();
        let _publication_guard = self.publication.lock().await;
        let _publisher_transition = self.publisher.transition_lock().lock().await;
        self.ensure_lifecycle_publication_available()?;
        self.publisher
            .authority()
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
        let expected_is_pending = self
            .publication
            .registry()
            .lock()
            .await
            .instances
            .keys()
            .any(|instance| {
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
        let admission = self.publisher.begin_operations().admit(&key, request)?;
        let receiver = match admission {
            PublisherBeginAdmission::Joined(receiver) => receiver,
            PublisherBeginAdmission::Owner { id, receiver } => {
                if let Err(error) = lifecycle_availability {
                    self.publisher
                        .begin_operations()
                        .finish(&key, id, Err(error));
                    return PublisherRuntime::wait_for_begin(receiver).await;
                }
                let admission_guard = PublisherBeginOwnerAdmissionGuard::new(
                    self.publisher.begin_operations().clone(),
                    key.clone(),
                    id,
                );
                let deadline = match self
                    .publisher
                    .authority()
                    .begin_candidate_preparation_deadline()
                    .await
                {
                    Ok(deadline) => deadline,
                    Err(error) => {
                        self.publisher
                            .begin_operations()
                            .finish(&key, id, Err(error));
                        admission_guard.disarm();
                        return PublisherRuntime::wait_for_begin(receiver).await;
                    }
                };
                if !self
                    .publisher
                    .begin_operations()
                    .set_deadline(&key, id, deadline.clone())
                {
                    admission_guard.disarm();
                    return PublisherRuntime::wait_for_begin(receiver).await;
                }
                self.publisher.monitor_admission_deadline(
                    key.clone(),
                    id,
                    deadline.clone(),
                    receiver.clone(),
                );
                let worker_manager = self.clone();
                let completion_publisher = self.publisher.clone();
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
                    completion_publisher
                        .begin_operations()
                        .finish(&completion_key, id, completion);
                });
                admission_guard.disarm();
                receiver
            }
        };
        PublisherRuntime::wait_for_begin(receiver).await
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
                .publisher
                .authority()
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
                    self.publisher.transition_lock().lock().await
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
        self.publisher
            .authority()
            .complete_candidate_acquisition_preparation(*permit)
            .await
    }

    fn monitor_publisher_candidate_preparation(
        &self,
        key: ServiceKey,
        operation_id: u64,
        waiter: PublisherPreparationWaiter,
    ) {
        self.publisher
            .monitor_candidate_preparation(key, operation_id, waiter);
    }

    fn ensure_publisher_cold_admission_current(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
    ) -> Result<()> {
        self.publisher.ensure_cold_admission_current(admission)
    }

    fn ensure_publisher_candidate_convergence_current(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        preparation: Option<&PublisherCandidateAcquisitionPreparation>,
    ) -> Result<()> {
        self.publisher
            .ensure_candidate_convergence_current(admission, preparation)
    }

    async fn await_publisher_cold_admission<T, F>(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = T>,
    {
        self.publisher.await_cold_admission(admission, future).await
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
        self.publisher
            .await_candidate_convergence(admission, preparation, future)
            .await
    }

    async fn fail_publisher_candidate_after_config_error(
        &self,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        error: &anyhow::Error,
    ) {
        self.publisher
            .fail_candidate_after_config_error(preparation, error)
            .await;
    }

    async fn fail_publisher_candidate_with_protocol_error(
        &self,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        protocol_error: publisher_protocol::ProtocolError,
    ) {
        self.publisher
            .fail_candidate_with_protocol_error(preparation, protocol_error)
            .await;
    }

    fn publisher_config_admission_error(
        error: &anyhow::Error,
    ) -> publisher_protocol::ProtocolError {
        PublisherRuntime::config_admission_error(error)
    }

    pub(crate) async fn acquire_published_endpoint(
        &self,
        handle: &publisher_protocol::AcquisitionAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &publisher_protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> Result<publisher_protocol::AcquireResult, publisher_protocol::ProtocolError> {
        self.publisher
            .acquire(handle, principal, acknowledged_origin, capability, || {
                self.ensure_publisher_mutation_available()
            })
            .await
    }

    pub(crate) async fn renew_published_endpoint(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> Result<publisher_protocol::RenewResult, publisher_protocol::ProtocolError> {
        self.publisher
            .renew(handle, principal, || {
                self.ensure_publisher_mutation_available()
            })
            .await
    }

    pub(crate) async fn begin_published_endpoint_rebind(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: publisher_protocol::BindingRevision,
        replacement: Option<&publisher_protocol::RebindAttemptHandle>,
    ) -> Result<publisher_protocol::BeginRebindResult, publisher_protocol::ProtocolError> {
        self.publisher
            .begin_rebind(
                handle,
                principal,
                expected_binding_revision,
                replacement,
                || self.ensure_publisher_mutation_available(),
            )
            .await
    }

    pub(crate) async fn rebind_published_endpoint(
        &self,
        handle: &publisher_protocol::RebindAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &publisher_protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> Result<publisher_protocol::RebindResult, publisher_protocol::ProtocolError> {
        self.publisher
            .rebind(handle, principal, acknowledged_origin, capability, || {
                self.ensure_publisher_mutation_available()
            })
            .await
    }

    pub(crate) async fn release_published_endpoint(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> Result<publisher_protocol::ReleaseResult, publisher_protocol::ProtocolError> {
        self.publisher
            .release(handle, principal, || {
                self.ensure_publisher_mutation_available()
            })
            .await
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
        self.publication.ensure_publisher_lifecycle_available()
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

    /// Prioritize active catalog entries before already-missing entries so
    /// FIFO slot queuing checks working checkouts ahead of historical missing ones.
    async fn ordered_catalog_instance_ids(&self) -> Vec<ProjectInstanceId> {
        let registry = self.publication.registry().lock().await;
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

    pub async fn sync_hosts(&self) -> Result<()> {
        self.publication.sync_hosts().await
    }

    async fn publish_catalog_transition_locked(
        &self,
        publication: &PublicationGuard<'_>,
        catalog_base: Registry,
        catalog_target: Registry,
    ) -> CatalogPublicationOutcome {
        publication
            .publish_catalog_transition(catalog_base, catalog_target, self.publication_context())
            .await
    }

    async fn publish_catalog_transition_kind_locked(
        &self,
        publication: &PublicationGuard<'_>,
        catalog_base: Registry,
        catalog_target: Registry,
        schema_migration: bool,
        catalog_source_version: u32,
    ) -> CatalogPublicationOutcome {
        publication
            .publish_catalog_transition_kind(
                catalog_base,
                catalog_target,
                schema_migration,
                catalog_source_version,
                self.publication_context(),
            )
            .await
    }

    /// Recover catalog/domain/hosts publication before any daemon listener is
    /// admitted. Malformed or identity-mismatched authority remains intact and
    /// blocks startup.
    pub(crate) async fn recover_catalog_publication_state(&self) -> Result<()> {
        self.publication
            .recover_catalog_publication(self.publisher.authority())
            .await
    }

    /// Journal and materialize the v5-to-v6 catalog transition before daemon
    /// listeners or observational status surfaces become available.
    ///
    /// `ProjectCatalog` decodes v5 into an equal logical v6 image for recovery,
    /// but this explicit transition is the only normal-daemon path allowed to
    /// replace the raw durable predecessor. Its exact backup is established
    /// before the prepared publication journal.
    pub(crate) async fn migrate_catalog_schema_if_needed(&self) -> Result<()> {
        self.publication
            .migrate_catalog_schema_if_needed(self.publication_context())
            .await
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
        self.watch_cleanup.unforget_path(&path).await;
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
        if self.watch_cleanup.is_path_forgotten(&path).await {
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
        let canonical_path = Self::canonicalize_path(&path);
        let reload_manager = self.clone();
        let projection_manager = self.clone();
        self.watch_cleanup
            .watch_project(
                canonical_path,
                Arc::clone(&self.shutting_down),
                move |reload_path| {
                    let manager = reload_manager.clone();
                    async move {
                        if let Err(error) = manager.reload_config(reload_path).await {
                            error!("Failed to reload config: {error}");
                        }
                    }
                },
                move |projection_path, changed_paths| {
                    let manager = projection_manager.clone();
                    async move {
                        manager
                            .reconcile_generated_projection_event(&projection_path, &changed_paths)
                            .await;
                    }
                },
            )
            .await;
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
        let active_service_configs = self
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
        self.watch_cleanup
            .refresh_generated_source_watches(
                instance_id,
                &project_path,
                config,
                &active_service_configs,
                pending_candidate,
            )
            .await;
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
        self.watch_cleanup
            .pending_projection_event_is_relevant(&Self::canonicalize_path(project_path), paths)
            .await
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
        self.watch_cleanup
            .queue_config_reload(&Self::canonicalize_path(project_path))
            .await;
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
        self.watch_cleanup.retire_paths(paths, instance_ids).await;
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

    async fn clear_generated_file_owner(&self, generated_files: &GeneratedFileSet) {
        let mut services = self.services.lock().await;
        for service in services.values_mut() {
            if service.generated_files.as_ref() == Some(generated_files) {
                service.generated_files = None;
            }
        }
    }

    async fn refresh_generated_file_cleanup_warning(&self, key: &ServiceKey) -> bool {
        let cleanup_pending = self.watch_cleanup.has_pending_cleanup_for_key(key).await;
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
                self.watch_cleanup
                    .remove_deferred_cleanup(generated_files)
                    .await;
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
        self.watch_cleanup.defer_cleanup(key, generated_files).await;
        self.clear_generated_file_owner(generated_files).await;
        self.refresh_generated_file_cleanup_warning(key).await;
    }

    async fn retry_deferred_generated_file_cleanups_matching(
        &self,
        should_retry: impl FnMut(&watch_cleanup::DeferredGeneratedFileCleanup) -> bool,
    ) -> bool {
        self.retry_deferred_generated_file_cleanups_matching_with(
            should_retry,
            |generated_files| async move { generated_files.cleanup().await },
        )
        .await
    }

    async fn retry_deferred_generated_file_cleanups_matching_with<F, Fut>(
        &self,
        should_retry: impl FnMut(&watch_cleanup::DeferredGeneratedFileCleanup) -> bool,
        cleanup_files: F,
    ) -> bool
    where
        F: FnMut(GeneratedFileSet) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let outcome = self
            .watch_cleanup
            .retry_deferred_cleanups_matching_with(should_retry, cleanup_files)
            .await;
        for cleared in outcome.cleared_sets {
            self.clear_generated_file_owner(&cleared).await;
        }
        for key in outcome.affected_keys {
            if self.refresh_generated_file_cleanup_warning(&key).await {
                self.broadcast_service_update(&key).await;
            }
        }
        outcome.completed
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
        let attempt_generations = self.availability.snapshot_attempt_generations();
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
                let registry = self.publication.registry().lock().await;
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

    pub async fn resolve_service_by_domain(
        &self,
        domain: &str,
    ) -> Option<locald_core::resolver::DomainResolution> {
        let (claimed_instance_id, service_name) = {
            let index = self.publication.domain_index().snapshot();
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
            let catalog = self.publication.registry().lock().await;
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
                .publisher
                .authority()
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
            let index = self.publication.domain_index().snapshot();
            let instance_id = match index.resolve(domain) {
                Some(DomainTarget::Service {
                    project_instance_id,
                    ..
                }) => *project_instance_id,
                Some(DomainTarget::Platform { .. }) | None => return None,
            };
            let presence = self
                .publication
                .registry()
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
        let registry = self.publication.registry().lock().await;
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
            let registry = self.publication.registry().lock().await;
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
