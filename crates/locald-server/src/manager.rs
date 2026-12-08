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
mod service_projection;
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
    AvailabilityRuntime, PendingInitialAvailabilityGuard, SharedAvailabilityClock,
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
use publisher_runtime::PublisherRuntime;
#[cfg(test)]
use publisher_runtime::{
    PublisherBeginAdmission, PublisherBeginCompletion, PublisherBeginOperations,
    PublisherBeginRequest, ServiceListenerRuntime,
};
use service_projection::{ServiceStatusListSnapshot, domain_target_remains_compatible};
use service_runtime::ServiceTable;
#[cfg(test)]
use test_hooks::{ConfigPublicationHook, HookPoint, TestCounter, TestHooks};
use watch_cleanup::WatchAndCleanup;
#[cfg(test)]
use watch_cleanup::{
    GENERATED_FILE_CLEANUP_WARNING, collect_invalidated_generated_watch_paths,
    config_reload_event_is_relevant, enqueue_config_reload, generated_projection_watch_paths,
    generated_source_watch_candidates, projection_reconciliation_event_is_relevant,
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
use crate::publication::{
    PublisherAcquisitionPreparation, PublisherPrincipal, RetainedListenerCapability,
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
use locald_core::ipc::{BootEvent, Event, LogEntry};
#[cfg(test)]
use locald_core::ipc::{EnsureProjectState, PublicationState};
use locald_core::registry::Registry;
use locald_core::resolver::ServiceResolver;
#[cfg(test)]
use locald_core::service::{ListenerName, ServiceContext, ServiceRuntimeBindings};
use locald_core::service::{ServiceController, ServiceFactory, ServiceKey, ServiceName};
use locald_core::state::{HealthSource, HealthStatus};
#[cfg(test)]
use locald_core::state::{
    PersistedProcessIdentity, PersistedServiceState, ServerState, ServiceState,
};
use locald_core::{
    AgentConversationKey, CatalogPresence, DomainName, ProjectAvailabilityStatus,
    ProjectInstanceId, SharedDomainIndex,
};
#[cfg(test)]
use locald_core::{
    AgentProjectRegistration, AgentWorkspaceContext, AvailabilityBatch, AvailabilityBatchOperation,
    ConvergenceDecision, DemandKey, DemandKind, DomainClaim, DomainIndex, DomainPattern,
    DomainTarget, ProjectDiscovery, ProjectLifecycleState, PublishedHttpHealthPolicy,
    SemanticOrigin, availability_path,
};
#[cfg(test)]
use locald_core::{AvailabilityError, AvailabilityStore};
#[cfg(test)]
use locald_hosts::HostSet;
#[cfg(test)]
use locald_publisher_protocol as publisher_protocol;
#[cfg(test)]
use nix::sys::signal::Signal;
#[cfg(test)]
use notify::{RecursiveMode, Watcher};
#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
#[cfg(test)]
use std::time::SystemTime;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, RwLock, broadcast};
use tracing::info;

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

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("Service not found")]
pub struct ServiceNotFoundError;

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

#[derive(Debug, Default)]
pub(crate) struct RuntimeRestorePlan;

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

    pub async fn set_http_port(&self, port: Option<u16>) {
        self.proxy_ports.lock().await.0 = port;
        self.proxy_ports_changed.notify_waiters();
    }

    pub async fn set_https_port(&self, port: Option<u16>) {
        self.proxy_ports.lock().await.1 = port;
        self.proxy_ports_changed.notify_waiters();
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
