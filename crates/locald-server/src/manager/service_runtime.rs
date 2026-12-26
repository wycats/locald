#[cfg(test)]
use super::SERVICE_READINESS_TIMEOUT;
use super::availability_runtime::AvailabilityRuntime;
use super::config_apply::{ConfigApplyOptions, ConfigIdentityExpectation};
use super::runtime_recovery::PreviousRuntimeRecovery;
use super::{
    DaemonShuttingDown, ProcessManager, SERVICE_READINESS_POLL_INTERVAL, Service,
    ServiceNotFoundError, ServiceRuntime,
};
use crate::config_loader::ConfigLoader;
use crate::generated_files::GeneratedFileSet;
use crate::health::ReadinessRequirement;
use crate::port_allocator::PortGuard;
use crate::state::StateManager;
use anyhow::{Context, Result};
use futures_util::FutureExt;
use locald_core::config::{LocaldConfig, ServiceConfig, TypedServiceConfig};
use locald_core::service::{ListenerName, ServiceController, ServiceKey, ServiceRuntimeBindings};
use locald_core::state::{
    HealthSource, HealthStatus, PersistedServiceState, ServerState, ServiceState,
};
use locald_core::{DomainIndex, ProjectInstanceId};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, MutexGuard, OwnedMutexGuard};
use tracing::{error, info, warn};

enum ReadinessStepOutcome {
    Ready,
    Pending,
    Failed(String),
    TimedOut {
        requirement_description: String,
        runtime_status: ServiceState,
        controller_health: HealthStatus,
        last_status: HealthStatus,
        last_source: HealthSource,
        retryable_runtime: bool,
        readiness_changed: bool,
    },
}

struct SelectedServiceTransition {
    key: ServiceKey,
    instance_id: ProjectInstanceId,
    path: PathBuf,
    // Drop in reverse acquisition order (locator(runtime_projection -> transition) -> availability).
    _locator_guard: super::instance_coordinator::LocatorTransitionGuard,
    _availability_guard: OwnedMutexGuard<()>,
}

#[derive(Debug)]
pub(super) struct ServiceListenerRuntime {
    pub(super) bindings: ServiceRuntimeBindings,
    pub(super) guards: Vec<PortGuard>,
}

/// Owns the live service table, sticky named listener runtimes, controller
/// generation counter, ownership persistence boundary, and recovery snapshots.
#[derive(Clone, Debug)]
pub(super) struct ServiceTable {
    map: Arc<Mutex<HashMap<ServiceKey, Service>>>,
    listener_runtimes: Arc<Mutex<HashMap<ServiceKey, ServiceListenerRuntime>>>,
    state_manager: Arc<StateManager>,
    persistence_lock: Arc<Mutex<()>>,
    // Exact observations of controller ownership, keyed by generation. A busy
    // project retains this evidence while another project persists its state.
    recovery_snapshots: Arc<StdMutex<HashMap<ServiceKey, (u64, PersistedServiceState)>>>,
    previous_runtime: Arc<StdMutex<PreviousRuntimeRecovery>>,
    next_controller_generation: Arc<AtomicU64>,
}

impl ServiceTable {
    pub(super) fn new(state_manager: Arc<StateManager>) -> Self {
        Self {
            map: Arc::new(Mutex::new(HashMap::new())),
            listener_runtimes: Arc::new(Mutex::new(HashMap::new())),
            state_manager,
            persistence_lock: Arc::new(Mutex::new(())),
            recovery_snapshots: Arc::new(StdMutex::new(HashMap::new())),
            previous_runtime: Arc::new(StdMutex::new(PreviousRuntimeRecovery::default())),
            next_controller_generation: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(super) async fn lock(&self) -> MutexGuard<'_, HashMap<ServiceKey, Service>> {
        self.map.lock().await
    }

    pub(super) fn shared_map(&self) -> Arc<Mutex<HashMap<ServiceKey, Service>>> {
        Arc::clone(&self.map)
    }

    pub(super) const fn listener_runtimes(
        &self,
    ) -> &Arc<Mutex<HashMap<ServiceKey, ServiceListenerRuntime>>> {
        &self.listener_runtimes
    }

    pub(super) async fn release_listener_guards(&self, key: &ServiceKey) {
        if let Some(runtime) = self.listener_runtimes.lock().await.get_mut(key) {
            runtime.guards.clear();
        }
    }

    pub(super) async fn remove_listener_runtime(&self, key: &ServiceKey) {
        self.listener_runtimes.lock().await.remove(key);
    }

    pub(super) fn state_manager(&self) -> &Arc<StateManager> {
        &self.state_manager
    }

    pub(super) async fn lock_persistence(&self) -> MutexGuard<'_, ()> {
        self.persistence_lock.lock().await
    }

    pub(super) fn cached_recovery_snapshot(
        &self,
        key: &ServiceKey,
        generation: u64,
    ) -> Option<PersistedServiceState> {
        self.recovery_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .filter(|(cached_generation, _)| *cached_generation == generation)
            .map(|(_, state)| state.clone())
    }

    pub(super) fn record_recovery_snapshot(
        &self,
        key: ServiceKey,
        generation: u64,
        snapshot: PersistedServiceState,
    ) {
        self.recovery_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, (generation, snapshot));
    }

    pub(super) fn previous_runtime(&self) -> &Arc<StdMutex<PreviousRuntimeRecovery>> {
        &self.previous_runtime
    }

    pub(super) fn next_generation(&self) -> u64 {
        self.next_controller_generation
            .fetch_add(1, AtomicOrdering::Relaxed)
    }
}

impl ProcessManager {
    pub(super) fn postgres_data_dir(key: &ServiceKey) -> PathBuf {
        crate::service::postgres::data_dir_for(key)
    }

    pub(super) fn ensure_postgres_resource_namespace_ready(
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

    pub(super) fn ensure_postgres_resource_namespace_paths_ready(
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

    pub(super) fn postgres_reset_data_dirs_for_paths(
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

    pub(super) async fn persist_state_checked(&self) -> Result<()> {
        self.persist_state_for_instance_checked(None).await
    }

    pub(super) async fn persist_state_for_instance_checked(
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
        let _persistence_guard = self.services.lock_persistence().await;
        let mut services_data = Vec::new();
        {
            let services = self.services.lock().await;
            for (key, service) in services.iter() {
                services_data.push((
                    key.clone(),
                    Self::service_display_name(key, service),
                    service.instance_id,
                    service.path.clone(),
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
        for (service_key, name, instance_id, path, runtime, generation) in services_data {
            let (pid, process_identity, status, container_id) = match runtime {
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
                        let cached = self
                            .services
                            .cached_recovery_snapshot(&service_key, generation)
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
                    let ownership = (pid, process_identity, state.status, container_id);
                    if required {
                        required_guards.push(guard);
                    }
                    ownership
                }
                ServiceRuntime::None => {
                    (None, None, locald_core::state::ServiceState::Stopped, None)
                }
            };

            let snapshot = PersistedServiceState {
                service_key: Some(service_key.clone()),
                name,
                path,
                pid,
                process_identity,
                container_id,
                status,
            };
            self.services
                .record_recovery_snapshot(service_key, generation, snapshot.clone());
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

        let result = self.services.state_manager().save(&state).await;
        drop(required_guards);
        result
    }

    pub(super) async fn persist_state(&self) {
        if let Err(error) = self.persist_state_checked().await {
            error!("Failed to persist state: {error}");
        }
    }

    /// Restore only daemon-owned availability policy.
    pub(crate) async fn restore_policy_owned_projects(&self) {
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
            self.availability.hydrate_retries(&[instance_id]).await;
            self.converge_background_availability_instance(instance_id)
                .await;
        }))
        .await;

        // Auto-forget verified-missing non-Always-On checkouts once startup
        // verification has finished (including checkouts whose on-disk
        // identity changed and transitioned to `Missing` without adopting the
        // replacement). Retain Always-On checkouts (so they stay visible under
        // Missing) and any still-unverified instances.
        if !self.is_shutting_down() {
            let retained: std::collections::BTreeSet<_> = {
                let registry = self.publication.registry().lock().await;
                registry
                    .instances
                    .iter()
                    .filter(|(instance_id, record)| {
                        record.presence != locald_core::CatalogPresence::Missing
                            || record.current_path.is_some()
                            || self.project_verification_pending(**instance_id)
                    })
                    .map(|(instance_id, _)| *instance_id)
                    .collect()
            };
            let has_missing_candidate = {
                let registry = self.publication.registry().lock().await;
                registry.instances.len() > retained.len()
            };
            if has_missing_candidate {
                match self.registry_clean_retaining(&retained).await {
                    Ok(0) => {}
                    Ok(removed) => {
                        info!(
                            "Auto-forgot {removed} missing non-Always-On project checkout(s) on startup"
                        );
                    }
                    Err(error) => {
                        warn!(
                            "Failed to auto-forget missing non-Always-On checkouts on startup: {error:#}"
                        );
                    }
                }
            }
        }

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

    pub(super) fn readiness_is_satisfied(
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

    pub(super) fn take_reserved_port_guard(
        guards: &mut Vec<crate::port_allocator::PortGuard>,
        port: u16,
    ) -> Option<crate::port_allocator::PortGuard> {
        guards
            .iter()
            .position(|guard| guard.port() == port)
            .map(|index| guards.swap_remove(index))
    }

    pub(super) async fn publish_successful_readiness_probe(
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

    pub(super) const fn readiness_requires_controller_health(
        requirement: &ReadinessRequirement,
    ) -> bool {
        matches!(
            requirement,
            ReadinessRequirement::ControllerAndAssignedPortTcp { .. }
        )
    }

    #[cfg(test)]
    pub(super) async fn wait_for_health(
        &self,
        name: &str,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        self.wait_for_health_with_timeout(name, instance_id, SERVICE_READINESS_TIMEOUT)
            .await
    }

    async fn evaluate_service_readiness(
        &self,
        key: &ServiceKey,
        name: &str,
        instance_id: ProjectInstanceId,
        at_deadline: bool,
    ) -> Result<ReadinessStepOutcome> {
        let (controller, controller_generation, requirement) = {
            let services = self.services.lock().await;
            let service = services
                .get(key)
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
                    if at_deadline {
                        anyhow::bail!("service `{name}` has no runtime at its readiness deadline");
                    }
                    anyhow::bail!("service `{name}` has no runtime during readiness");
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
        let mut services = self.services.lock().await;
        let service = services
            .get_mut(key)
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
                .with_context(|| format!("service `{name}` has an invalid readiness contract"))?;
        anyhow::ensure!(
            current_requirement == requirement,
            "service `{name}` changed its readiness contract during readiness"
        );

        let mark_ready = |service: &mut Service| {
            service.pending_port_guard = None;
            if service.health_status != HealthStatus::Healthy {
                service.health_status = HealthStatus::Healthy;
                service.health_source = HealthSource::Explicit;
                Self::advance_service_projection(service);
            }
        };

        if !at_deadline {
            if state.status == ServiceState::Stopped {
                return Ok(ReadinessStepOutcome::Failed(format!(
                    "runtime stopped before satisfying {}; last readiness was {} ({})",
                    requirement.description(),
                    service.health_status,
                    service.health_source
                )));
            }
            if Self::readiness_requires_controller_health(&requirement)
                && state.health_status == HealthStatus::Unhealthy
            {
                return Ok(ReadinessStepOutcome::Failed(format!(
                    "controller reported unhealthy before satisfying {}",
                    requirement.description()
                )));
            }
            let controller_ready = Self::readiness_is_satisfied(
                &requirement,
                service.health_status,
                state.status,
                state.health_status,
                owned_process_id,
            );
            if controller_ready {
                mark_ready(service);
                return Ok(ReadinessStepOutcome::Ready);
            }
            return Ok(ReadinessStepOutcome::Pending);
        }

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
        if ready {
            mark_ready(service);
            return Ok(ReadinessStepOutcome::Ready);
        }
        let retryable_runtime = state.status != ServiceState::Stopped
            && (!Self::readiness_requires_controller_health(&requirement)
                || state.health_status != HealthStatus::Unhealthy)
            && has_durable_process_ownership;
        let readiness_changed = !retryable_runtime
            && (service.health_status != HealthStatus::Unhealthy
                || service.health_source != requirement.health_source());
        if readiness_changed {
            service.health_status = HealthStatus::Unhealthy;
            service.health_source = requirement.health_source();
            Self::advance_service_projection(service);
        }
        Ok(ReadinessStepOutcome::TimedOut {
            requirement_description: requirement.description(),
            runtime_status: state.status,
            controller_health: state.health_status,
            last_status,
            last_source,
            retryable_runtime,
            readiness_changed,
        })
    }

    pub(super) async fn wait_for_health_with_timeout(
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
            match self
                .evaluate_service_readiness(&key, name, instance_id, false)
                .await?
            {
                ReadinessStepOutcome::Ready => {
                    self.broadcast_service_update(&key).await;
                    return Ok(());
                }
                ReadinessStepOutcome::Failed(reason) => {
                    self.mark_readiness_failed(name, instance_id).await?;
                    anyhow::bail!("service `{name}` failed readiness: {reason}");
                }
                ReadinessStepOutcome::Pending | ReadinessStepOutcome::TimedOut { .. } => {}
            }

            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    match self
                        .evaluate_service_readiness(&key, name, instance_id, true)
                        .await?
                    {
                        ReadinessStepOutcome::Ready => {
                            self.broadcast_service_update(&key).await;
                            return Ok(());
                        }
                        ReadinessStepOutcome::TimedOut {
                            requirement_description,
                            runtime_status,
                            controller_health,
                            last_status,
                            last_source,
                            retryable_runtime,
                            readiness_changed,
                        } => {
                            self.persist_state_checked().await?;
                            if readiness_changed {
                                self.broadcast_service_update(&key).await;
                            }
                            anyhow::bail!(
                                "service `{name}` timed out after {}s waiting for {requirement_description}; last runtime was {runtime_status} with controller health {controller_health}, last readiness was {last_status} ({last_source}), and the owned runtime {}",
                                readiness_timeout.as_secs(),
                                if retryable_runtime {
                                    "remains in progress"
                                } else {
                                    "requires replacement"
                                }
                            );
                        }
                        ReadinessStepOutcome::Pending | ReadinessStepOutcome::Failed(_) => {
                            unreachable!("deadline readiness evaluation only returns Ready or TimedOut")
                        }
                    }
                }
                () = tokio::time::sleep(SERVICE_READINESS_POLL_INTERVAL) => {}
            }
        }
    }

    pub(super) async fn mark_readiness_failed(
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
    pub(super) async fn get_service_field(
        &self,
        name: &str,
        field: &str,
        expected_instance: ProjectInstanceId,
    ) -> Result<String> {
        self.get_service_field_from_domain_index(name, field, expected_instance, None)
            .await
    }

    pub(super) async fn resolve_env_with_candidate_bindings(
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
    pub(super) async fn get_service_field_from_domain_index(
        &self,
        name: &str,
        field: &str,
        expected_instance: ProjectInstanceId,
        domain_index: Option<Arc<DomainIndex>>,
    ) -> Result<String> {
        if field == "origin" {
            let domain_index =
                domain_index.unwrap_or_else(|| self.publication.domain_index().snapshot());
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
            return Ok(super::service_projection::format_https_domain_url(
                &domain,
                advertised_https_port,
            ));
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
                .services
                .listener_runtimes()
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
                    ServiceConfig::Typed(_) => Ok(format!("http://localhost:{port}")),
                }
            }
            _ => anyhow::bail!("Unknown field {field} for service {name}"),
        }
    }

    pub(super) async fn allocate_listener_runtime(
        &self,
        key: &ServiceKey,
        service_config: &ServiceConfig,
        primary_port: Option<u16>,
        display_name: &str,
    ) -> Result<ServiceListenerRuntime> {
        let previous = self
            .services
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

    pub(super) async fn release_listener_guards(&self, key: &ServiceKey) {
        self.services.release_listener_guards(key).await;
    }

    pub(super) async fn remove_listener_runtime(&self, key: &ServiceKey) {
        self.services.remove_listener_runtime(key).await;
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

    pub async fn stop_for_project(&self, project_path: Option<&Path>, name: &str) -> Result<()> {
        let instance_id = self
            .resolve_project_instance_for_selector(project_path)
            .await?;
        self.stop_selected_service(instance_id, name).await
    }

    pub(crate) async fn stop_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<()> {
        self.stop_selected_service(Some(instance_id), name).await
    }

    async fn lock_selected_service_transition(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
        operation: &str,
    ) -> Result<Option<SelectedServiceTransition>> {
        loop {
            let Some(key) = self.resolve_selected_service_key(instance_id, name).await? else {
                self.reject_published_service_operation(instance_id, name, operation)
                    .await?;
                return Ok(None);
            };
            let instance_id = key.instance();
            let coordinator = self.availability.coordinator(instance_id).await;
            let availability_guard = coordinator.runtime.clone().lock_owned().await;
            let Some(locator_guard) = self.lock_service_runtime_transition(&key).await else {
                return Ok(None);
            };
            if self.get_service_path_by_key(&key).await.is_none() {
                continue;
            }
            let path = locator_guard.path_buf();
            return Ok(Some(SelectedServiceTransition {
                key,
                instance_id,
                path,
                _locator_guard: locator_guard,
                _availability_guard: availability_guard,
            }));
        }
    }

    pub(super) async fn stop_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        let Some(selected) = self
            .lock_selected_service_transition(instance_id, name, "stop")
            .await?
        else {
            return Ok(());
        };
        self.ensure_accepting_lifecycle_requests()?;
        self.stop_service_locked(&selected.key, &selected.path)
            .await?;
        self.availability
            .suppress_service_stop(selected.key.clone())
            .await;
        Ok(())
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

    pub(super) async fn start_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        self.run_admitted_availability_transition(|| self.start_service_admitted(instance_id, name))
            .await
    }

    pub(super) async fn start_service_admitted(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        let Some(selected) = self
            .lock_selected_service_transition(instance_id, name, "start")
            .await?
        else {
            return Err(ServiceNotFoundError.into());
        };
        self.ensure_accepting_lifecycle_requests()?;
        let durability_error = self
            .ensure_service_start_availability_locked(selected.instance_id)
            .await?;
        self.drafts.set_terminal(&selected.path, None).await?;
        self.watch_config(selected.path.clone()).await;
        let start = self
            .apply_config_locked(
                selected.path.clone(),
                None,
                false,
                Some(ConfigIdentityExpectation::Existing(selected.instance_id)),
                ConfigApplyOptions::foreground(true, Some(name)),
            )
            .await
            .map(|_| ());
        let start = match start {
            Ok(()) => {
                self.finish_explicit_runtime_recovery_if_ready(selected.instance_id)
                    .await
            }
            Err(error) => Err(error),
        };
        AvailabilityRuntime::surface_availability_durability(start, durability_error)
    }

    pub(super) async fn stop_service_locked(
        &self,
        key: &ServiceKey,
        project_path: &Path,
    ) -> Result<()> {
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

    pub(super) async fn stop_service_instance_locked(&self, key: &ServiceKey) -> Result<()> {
        self.stop_service_instance_runtime_locked(key).await?;
        self.persist_state().await;
        self.broadcast_service_update(key).await;
        Ok(())
    }

    pub(super) async fn stop_service_instance_runtime_locked(
        &self,
        key: &ServiceKey,
    ) -> Result<()> {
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

    #[cfg(test)]
    pub async fn stop_project(&self, project_path: &Path) -> Result<()> {
        self.stop_project_unless_shutting_down(project_path).await
    }

    #[cfg(test)]
    pub(super) async fn stop_project_unless_shutting_down(
        &self,
        project_path: &Path,
    ) -> Result<()> {
        let instance_id = self
            .availability_instance_for_path(project_path)
            .await
            .map(|(instance_id, _)| instance_id);
        let (project_path, _instance_guard, _locator_guard) = match instance_id {
            Some(instance_id) => {
                let guard = self
                    .acquire_instance_transition(instance_id, project_path, || async { Ok(()) })
                    .await?;
                (guard.path_buf(), Some(guard), None)
            }
            None => {
                let guard = self.acquire_locator_transition(project_path).await;
                (guard.path_buf(), None, Some(guard))
            }
        };
        if self.is_shutting_down() {
            return Ok(());
        }
        self.stop_project_locked(&project_path).await?;
        self.persist_state().await;
        Ok(())
    }

    pub(super) async fn stop_project_locked(&self, project_path: &Path) -> Result<()> {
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

    pub(super) async fn stop_project_instance_locked(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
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

    pub async fn restart_for_project(&self, project_path: Option<&Path>, name: &str) -> Result<()> {
        let instance_id = self
            .resolve_project_instance_for_selector(project_path)
            .await?;
        self.restart_selected_service(instance_id, name).await
    }

    pub(crate) async fn restart_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<()> {
        self.restart_selected_service(Some(instance_id), name).await
    }

    pub(super) async fn restart_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        let Some(selected) = self
            .lock_selected_service_transition(instance_id, name, "restart")
            .await?
        else {
            return Err(ServiceNotFoundError.into());
        };
        let admitted_config = self
            .services
            .lock()
            .await
            .get(&selected.key)
            .map(|service| service.config.clone())
            .context("selected service lost its admitted configuration during restart")?;
        self.ensure_accepting_lifecycle_requests()?;
        self.availability_authorizes_start(selected.instance_id)
            .await?;
        self.stop_service_locked(&selected.key, &selected.path)
            .await?;
        self.availability
            .clear_service_stop_suppression(&selected.key)
            .await;
        self.drafts.set_terminal(&selected.path, None).await?;
        self.watch_config(selected.path.clone()).await;
        self.apply_config_locked(
            selected.path.clone(),
            None,
            false,
            Some(ConfigIdentityExpectation::Existing(selected.instance_id)),
            ConfigApplyOptions::foreground(true, None).preserving_projection_for(&admitted_config),
        )
        .await
        .map(|_| ())?;
        self.finish_explicit_runtime_recovery_if_ready(selected.instance_id)
            .await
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

    pub(super) async fn restart_project_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let project_path = self
            .active_path_for_instance(instance_id)
            .await
            .context("catalogued project instance has no active path")?;
        self.restart_project_instance_at_path(instance_id, project_path)
            .await
    }

    pub(super) async fn restart_project_instance_at_path(
        &self,
        instance_id: ProjectInstanceId,
        project_path: PathBuf,
    ) -> Result<()> {
        let transition = self
            .acquire_instance_transition(instance_id, &project_path, || async {
                self.ensure_accepting_lifecycle_requests()?;
                self.availability_authorizes_start(instance_id).await
            })
            .await?;
        let project_path = transition.path_buf();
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
        self.availability
            .clear_service_stop_suppressions(instance_id)
            .await;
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

    pub async fn reset_for_project(&self, project_path: Option<&Path>, name: &str) -> Result<()> {
        let instance_id = self
            .resolve_project_instance_for_selector(project_path)
            .await?;
        self.reset_selected_service(instance_id, name).await
    }

    pub(crate) async fn reset_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<()> {
        self.reset_selected_service(Some(instance_id), name).await
    }

    pub(super) async fn reset_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        info!("Resetting service {}", name);

        let Some(selected) = self
            .lock_selected_service_transition(instance_id, name, "reset")
            .await?
        else {
            return Err(anyhow::Error::new(ServiceNotFoundError)
                .context(format!("Service {name} not found")));
        };
        let key = &selected.key;
        let instance_id = selected.instance_id;
        let path = &selected.path;
        self.ensure_accepting_lifecycle_requests()?;
        self.availability_authorizes_start(instance_id).await?;

        let reset_data_dirs = {
            let services = self.services.lock().await;
            let Some(service) = services.get(key) else {
                anyhow::bail!("Service {name} not found");
            };
            if matches!(
                &service.service_config,
                ServiceConfig::Typed(TypedServiceConfig::Postgres(_))
            ) {
                let display_name = Self::service_display_name(key, service);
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
                    key,
                    &display_name,
                    legacy_candidate_count,
                    Self::postgres_data_dir(key),
                    crate::service::postgres::legacy_data_dir(&display_name),
                )?
            } else {
                Vec::new()
            }
        };

        // 1. Stop the service
        self.stop_service_locked(key, path).await?;
        self.availability.clear_service_stop_suppression(key).await;

        // Clear sticky port on reset
        {
            let mut services = self.services.lock().await;
            if let Some(service) = services.get_mut(key) {
                service.sticky_port = None;
            }
        }
        self.remove_listener_runtime(key).await;

        // 2. Wipe data (if applicable). An exact, unambiguous reset also
        // retires the pre-instance Postgres directory so the namespaced
        // service can restart cleanly.
        for dir in reset_data_dirs {
            if dir.exists() {
                info!("Removing data directory {:?}", dir);
                if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                    #[cfg(any(feature = "experimental-cnb", feature = "experimental-containers"))]
                    {
                        warn!(
                            "Failed to remove data directory: {}. Attempting privileged cleanup...",
                            e
                        );
                        locald_builder::ShimRuntime::cleanup_path(&dir)
                            .await
                            .context("Failed to remove data directory (privileged)")?;
                    }
                    #[cfg(not(any(
                        feature = "experimental-cnb",
                        feature = "experimental-containers"
                    )))]
                    {
                        return Err(e).context("Failed to remove data directory");
                    }
                }
            }
        }

        // 3. Restart while retaining the same project transition boundary.
        self.watch_config(path.clone()).await;
        self.apply_config_locked(
            path.clone(),
            None,
            false,
            Some(ConfigIdentityExpectation::Existing(instance_id)),
            ConfigApplyOptions::foreground(true, None),
        )
        .await?;

        self.finish_explicit_runtime_recovery_if_ready(instance_id)
            .await
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.shutting_down.store(true, AtomicOrdering::Release);
        self.project_verification.notify_stop();
        self.watch_cleanup.clear_watchers().await;
        // Drain transitions admitted before the shutdown request. Later
        // readers observe `shutting_down` before entering the admitted scope.
        let availability_shutdown_guard = self.availability.transition_gate().write().await;
        drop(availability_shutdown_guard);
        // Availability convergence deliberately avoids the global runtime
        // projection lock so unrelated projects can stop independently. Drain
        // every coordinator that existed when shutdown began before taking the
        // global teardown lock. A coordinator created after this snapshot sees
        // `shutting_down` at the convergence boundary before any runtime action.
        let coordinators = self.availability.sorted_coordinators().await;
        let mut availability_guards = Vec::with_capacity(coordinators.len());
        for (_, coordinator) in &coordinators {
            availability_guards.push(coordinator.runtime.lock().await);
        }
        let _runtime_projection_guard = self.runtime_projection_lock.write().await;
        self.watch_cleanup.clear_watchers().await;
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
        self.services
            .listener_runtimes()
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
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn test_instance_id(n: u128) -> ProjectInstanceId {
        format!("00000000-0000-0000-0000-{n:012x}")
            .parse()
            .expect("valid test ProjectInstanceId")
    }

    fn health_status_strategy() -> impl Strategy<Value = HealthStatus> {
        prop_oneof![
            Just(HealthStatus::Unknown),
            Just(HealthStatus::Starting),
            Just(HealthStatus::Healthy),
            Just(HealthStatus::Unhealthy),
        ]
    }

    fn service_state_strategy() -> impl Strategy<Value = ServiceState> {
        prop_oneof![
            Just(ServiceState::Stopped),
            Just(ServiceState::Building),
            Just(ServiceState::Running),
        ]
    }

    fn requirement_strategy() -> impl Strategy<Value = ReadinessRequirement> {
        let interval = std::time::Duration::from_secs(1);
        let timeout = std::time::Duration::from_secs(1);
        prop_oneof![
            Just(ReadinessRequirement::ProcessRunning),
            (1024u16..=65000).prop_map(|port| ReadinessRequirement::AssignedPortTcp { port }),
            (1024u16..=65000)
                .prop_map(|port| ReadinessRequirement::ControllerAndAssignedPortTcp { port }),
            (1024u16..=65000).prop_map(move |port| ReadinessRequirement::ExplicitTcp {
                port,
                interval,
                timeout,
            }),
            (1024u16..=65000).prop_map(move |port| ReadinessRequirement::ExplicitHttp {
                port,
                path: "/health".to_owned(),
                interval,
                timeout,
            }),
            Just(ReadinessRequirement::ExplicitCommand {
                command: "true".to_owned(),
                interval,
                timeout,
            }),
        ]
    }

    proptest! {
        #[test]
        fn prop_service_table_generation_monotonicity_and_snapshot_gating(
            steps in 1usize..=20,
            id_seed in 1u128..=32,
            pid in proptest::option::of(1u32..=9999),
        ) {
            let dir = tempfile::tempdir().expect("tempdir");
            let table = ServiceTable::new(Arc::new(StateManager::with_path(
                dir.path().join("state.json"),
            )));
            let mut prev = 0u64;
            for _ in 0..steps {
                let gen_id = table.next_generation();
                prop_assert!(gen_id > prev);
                prev = gen_id;
            }
            let key = ProcessManager::service_key(test_instance_id(id_seed), "web".to_owned());
            let snapshot = PersistedServiceState {
                service_key: Some(key.clone()),
                name: "app:web".to_owned(),
                path: dir.path().to_path_buf(),
                pid,
                process_identity: None,
                container_id: None,
                status: ServiceState::Running,
            };
            table.record_recovery_snapshot(key.clone(), prev, snapshot);
            let cached = table.cached_recovery_snapshot(&key, prev);
            prop_assert!(cached.is_some());
            let cached = cached.expect("snapshot for matching generation");
            prop_assert_eq!(cached.service_key, Some(key.clone()));
            prop_assert_eq!(cached.name, "app:web");
            prop_assert_eq!(cached.pid, pid);
            prop_assert_eq!(cached.status, ServiceState::Running);
            prop_assert!(table.cached_recovery_snapshot(&key, prev + 1).is_none());
        }

        #[test]
        fn prop_readiness_requirement_and_satisfaction_contract(
            req in requirement_strategy(),
            projected_health in health_status_strategy(),
            runtime_status in service_state_strategy(),
            controller_health in health_status_strategy(),
            owned_pid in proptest::option::of(1u32..=9999),
        ) {
            let requires_ctrl = ProcessManager::readiness_requires_controller_health(&req);
            prop_assert_eq!(
                requires_ctrl,
                matches!(req, ReadinessRequirement::ControllerAndAssignedPortTcp { .. })
            );
            let satisfied = ProcessManager::readiness_is_satisfied(
                &req,
                projected_health,
                runtime_status,
                controller_health,
                owned_pid,
            );
            let expected = match req {
                ReadinessRequirement::ProcessRunning => {
                    runtime_status == ServiceState::Running && owned_pid.is_some()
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
            };
            prop_assert_eq!(satisfied, expected);
        }
    }
}
