use super::availability_runtime::{
    AvailabilityActionFinalization, AvailabilityConvergenceOptions, AvailabilityConvergenceOutcome,
    AvailabilityManagementState, AvailabilityRetryAttempt, AvailabilityRetryClaim,
    AvailabilityRetryDispatch, AvailabilityRetryMode, AvailabilityRuntime,
    AvailabilityRuntimeIdentity, AvailabilityStartSuperseded, SharedAvailabilityClock,
};
use super::config_apply::ConfigApplyOptions;
use super::{
    BACKGROUND_SERVICE_READINESS_TIMEOUT, DaemonShuttingDown, LifecycleTargetResolution,
    ProcessManager, SERVICE_READINESS_TIMEOUT, ServiceRuntime,
};
use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use locald_core::ipc::BootEvent;
use locald_core::registry::Registry;
use locald_core::service::ServiceKey;
use locald_core::state::{HealthStatus, ServiceState};
use locald_core::{
    AvailabilityError, AvailabilityStore, CatalogPresence, ConvergenceDecision, DemandKey,
    ProjectAvailability, ProjectInstanceId,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::sync::OwnedMutexGuard;
use tracing::warn;

struct PreparedConvergenceIteration {
    availability: AvailabilityStore<SharedAvailabilityClock>,
    decision: ConvergenceDecision,
    snapshot: ProjectAvailability,
    retry_claim: Option<AvailabilityRetryClaim>,
}

enum ConvergenceIterationPrep {
    Return(AvailabilityConvergenceOutcome),
    Proceed(Box<PreparedConvergenceIteration>),
}

struct ExecutedConvergenceAction {
    action: Result<()>,
    clear_on_success: bool,
    attempted_runtime_identity: Option<AvailabilityRuntimeIdentity>,
}

enum ConvergenceIterationStep {
    Continue,
    Return(AvailabilityConvergenceOutcome),
}

const fn should_share_background_readiness_budget(
    retry_mode: AvailabilityRetryMode,
    service_readiness_timeout: std::time::Duration,
) -> bool {
    matches!(
        retry_mode,
        AvailabilityRetryMode::Automatic | AvailabilityRetryMode::AutomaticLifecycleOnly
    ) && service_readiness_timeout.as_secs() == BACKGROUND_SERVICE_READINESS_TIMEOUT.as_secs()
        && service_readiness_timeout.subsec_nanos()
            == BACKGROUND_SERVICE_READINESS_TIMEOUT.subsec_nanos()
}

const fn should_apply_config_without_readiness_check(
    apply_config_when_up: bool,
    has_pending_reload: bool,
    has_last_convergence_error: bool,
) -> bool {
    apply_config_when_up || has_pending_reload || has_last_convergence_error
}

const fn should_record_retry_failure_on_publication_error(
    decision: ConvergenceDecision,
    has_retry_claim: bool,
) -> bool {
    matches!(decision, ConvergenceDecision::EnsureUp) && !has_retry_claim
}

const fn should_record_retry_failure_after_failed_action(decision: ConvergenceDecision) -> bool {
    matches!(decision, ConvergenceDecision::EnsureUp)
}

impl ProcessManager {
    pub(super) async fn availability_runtime_identity(
        &self,
        instance_id: ProjectInstanceId,
    ) -> AvailabilityRuntimeIdentity {
        let configuration_revision = self
            .publication
            .registry()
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
        let attempt_generation = self.availability.attempt_generation(instance_id);
        AvailabilityRuntimeIdentity {
            configuration_revision,
            attempt_generation,
            service_runtimes,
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
            let registry = self.publication.registry().lock().await;
            registry.instances.keys().copied().collect::<Vec<_>>()
        };
        let due_instance_ids = self.availability.due_retry_instance_ids(&instance_ids);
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
            if let Some(claim) = self.availability.queue_overdue_retry(instance_id) {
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

    pub(super) async fn converge_due_project_availability_retries_for(
        &self,
        instance_ids: &[ProjectInstanceId],
    ) -> AvailabilityRetryDispatch {
        let due_retries = self.availability.sorted_due_retries(instance_ids);

        // Reserve the one background projection slot with the first idle
        // project. Once selected, every other due retry enters a deadline-free
        // queue so status promises only attempt times that locald can honor.
        let mut active_retry = None;
        let mut skipped_busy_retries = Vec::new();
        for (_, instance_id) in due_retries.iter().copied() {
            if let Some(runtime_guard) = self.availability.try_runtime_guard(instance_id).await {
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
                    self.availability
                        .queue_overdue_retry(instance_id)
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
                if let Some(claim) = self.availability.queue_overdue_retry(instance_id) {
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

    pub(super) async fn converge_background_availability_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        self.converge_background_availability_instance_with_mode(
            instance_id,
            AvailabilityRetryMode::Automatic,
        )
        .await
    }

    pub(super) async fn converge_background_availability_lifecycle_only(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        self.converge_background_availability_instance_with_mode(
            instance_id,
            AvailabilityRetryMode::AutomaticLifecycleOnly,
        )
        .await
    }

    pub(super) async fn converge_background_availability_instance_with_mode(
        &self,
        instance_id: ProjectInstanceId,
        retry_mode: AvailabilityRetryMode,
    ) -> bool {
        if self.is_shutting_down() {
            return false;
        }
        let Some(runtime_guard) = self.availability.try_runtime_guard(instance_id).await else {
            self.availability.defer_overdue_retry(instance_id);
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
                        self.availability.defer_overdue_retry(instance_id);
                    }
                }
                true
            }
            Ok(false) => false,
            Err(error) => {
                warn!("Failed to inspect availability for {instance_id}: {error:#}");
                self.availability.defer_overdue_retry(instance_id);
                false
            }
        }
    }

    pub(super) async fn availability_instance_for_path(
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
            let registry = self.publication.registry().lock().await;
            let mut candidate = registry.clone();
            let instance_id = candidate.register_project(discovery, None).ok()?;
            return registry
                .instances
                .contains_key(&instance_id)
                .then_some((instance_id, canonical));
        }

        let registry = self.publication.registry().lock().await;
        registry.instances.iter().find_map(|(instance_id, record)| {
            (record.presence == CatalogPresence::Active
                && record.current_path.as_deref() == Some(canonical.as_path()))
            .then_some((*instance_id, canonical.clone()))
        })
    }

    pub(super) async fn required_availability_instance_for_path(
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

    pub(super) async fn availability_management_state(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<AvailabilityManagementState> {
        if self.availability.record_exists(instance_id).await? {
            return Ok(AvailabilityManagementState::Managed);
        }
        if self.availability.is_pending_initial(instance_id) {
            return Ok(AvailabilityManagementState::PendingInitial);
        }
        anyhow::ensure!(
            self.publication
                .lifecycle_journal()
                .migration_marker()
                .await?
                .is_none(),
            "project instance {instance_id} is missing availability state after lifecycle-v2 migration; restart locald to recover authoritative lifecycle state"
        );
        Ok(AvailabilityManagementState::LegacyUnmanaged)
    }

    pub(super) async fn availability_is_managed(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<bool> {
        Ok(matches!(
            self.availability_management_state(instance_id).await?,
            AvailabilityManagementState::Managed
        ))
    }

    pub(super) async fn ensure_service_start_availability_locked(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<Option<anyhow::Error>> {
        let _publication_guard = self.publication.lock().await;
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
        let mut availability = self.availability.load(instance_id).await?;
        let was_paused = availability.snapshot().await?.is_paused();
        let (_, durability_error) = AvailabilityRuntime::capture_availability_publication(
            availability
                .ensure_demand(DemandKey::stopped_page_resume())
                .await,
        )?;
        self.publish_publisher_pause_transition(instance_id, was_paused, false)
            .await?;
        Ok(durability_error)
    }

    pub(super) async fn finish_explicit_runtime_recovery(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let _publication_guard = self.publication.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {}
            AvailabilityManagementState::PendingInitial => anyhow::bail!(
                "project instance {instance_id} is awaiting its initial availability publication"
            ),
            AvailabilityManagementState::LegacyUnmanaged => return Ok(()),
        }
        let mut availability = self.availability.load(instance_id).await?;
        let (_, durability_error) = AvailabilityRuntime::capture_availability_publication(
            availability.clear_convergence_error().await,
        )?;
        self.availability.clear_retry(instance_id);
        AvailabilityRuntime::surface_availability_durability(Ok(()), durability_error)
    }

    pub(super) async fn finish_explicit_runtime_recovery_if_ready(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        if self.project_runtime_is_fully_ready(instance_id).await {
            self.finish_explicit_runtime_recovery(instance_id).await
        } else {
            Ok(())
        }
    }

    pub(super) async fn availability_authorizes_start(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let _publication_guard = self.publication.lock().await;
        self.availability_authorizes_start_locked(instance_id).await
    }

    pub(super) async fn availability_authorizes_start_locked(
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
        self.ensure_managed_ensure_up_authorized_locked(instance_id)
            .await
    }

    pub(super) async fn availability_allows_inflight_transition(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let _publication_guard = self.publication.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        self.ensure_managed_ensure_up_authorized_locked(instance_id)
            .await
    }

    async fn ensure_managed_ensure_up_authorized_locked(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {}
            AvailabilityManagementState::PendingInitial => anyhow::bail!(
                "project instance {instance_id} is awaiting its initial availability publication"
            ),
            AvailabilityManagementState::LegacyUnmanaged => return Ok(()),
        }
        let mut availability = self.availability.load(instance_id).await?;
        let decision = availability.sweep_and_decide().await?;
        if matches!(decision, ConvergenceDecision::EnsureUp) {
            Ok(())
        } else {
            let snapshot = availability.snapshot().await?;
            Err(Self::availability_start_superseded(
                instance_id,
                decision,
                &snapshot,
                self.availability.now(),
            )
            .into())
        }
    }

    pub(super) async fn active_path_for_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Option<PathBuf> {
        let registry = self.publication.registry().lock().await;
        registry.instances.get(&instance_id).and_then(|record| {
            (record.presence == CatalogPresence::Active)
                .then(|| record.current_path.clone())
                .flatten()
        })
    }

    pub(super) async fn watch_active_instance(&self, instance_id: ProjectInstanceId) {
        if self.is_shutting_down() {
            return;
        }
        if let Some(path) = self.active_path_for_instance(instance_id).await {
            let (path, transition_lock) = self.transition_lock_for_path(&path).await;
            let _transition_guard = transition_lock.lock().await;
            if !self.is_shutting_down() && self.path_matches_instance(&path, instance_id).await {
                self.watch_cleanup.unforget_path(&path).await;
                self.watch_config(path).await;
            }
        }
    }

    pub(super) async fn path_matches_instance(
        &self,
        path: &Path,
        instance_id: ProjectInstanceId,
    ) -> bool {
        let record = self
            .publication
            .registry()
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

    pub(super) async fn project_runtime_exists(&self, instance_id: ProjectInstanceId) -> bool {
        let services = self.services.lock().await;
        services.values().any(|service| {
            service.instance_id == instance_id
                && (matches!(&service.runtime_state, ServiceRuntime::Controller(_))
                    || service.health_status != HealthStatus::Unknown)
        })
    }

    pub(super) async fn project_runtime_is_ready(&self, instance_id: ProjectInstanceId) -> bool {
        let suppressed = self
            .availability
            .suppressions_for_instance(instance_id)
            .await
            .into_iter()
            .collect::<HashSet<_>>();
        self.project_runtime_is_ready_except(instance_id, &suppressed)
            .await
    }

    pub(super) async fn project_runtime_is_fully_ready(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        self.project_runtime_is_ready_except(instance_id, &HashSet::new())
            .await
    }

    pub(super) async fn project_runtime_is_ready_except(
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
            let registry = self.publication.registry().lock().await;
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

    pub(super) async fn stop_project_instance(&self, instance_id: ProjectInstanceId) -> Result<()> {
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
        if let Some(record) = self
            .publication
            .registry()
            .lock()
            .await
            .instances
            .get(&instance_id)
        {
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

    pub(super) async fn reload_catalogued_instance(
        &self,
        instance_id: ProjectInstanceId,
        requested_path: PathBuf,
    ) -> Result<()> {
        let coordinator = self.availability.coordinator(instance_id).await;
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

        let reload_options = AvailabilityConvergenceOptions {
            verbose: false,
            apply_config_when_up: true,
            defer_config_reload_during_cooldown: true,
            service_readiness_timeout: SERVICE_READINESS_TIMEOUT,
            share_service_readiness_budget: false,
            retry_mode: AvailabilityRetryMode::ConfigurationChange,
        };

        match self.availability_management_state(instance_id).await? {
            AvailabilityManagementState::Managed => {
                self.converge_availability_locked(
                    instance_id,
                    requested_path,
                    None,
                    reload_options,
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
                self.converge_availability_locked(instance_id, None, None, reload_options)
                    .await?;
                Ok(())
            }
            AvailabilityManagementState::PendingInitial
            | AvailabilityManagementState::LegacyUnmanaged => action,
        }
    }

    pub(super) async fn converge_managed_instance(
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

    pub(super) async fn converge_managed_instance_automatic(
        &self,
        instance_id: ProjectInstanceId,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        apply_config_when_up: bool,
    ) -> Result<ConvergenceDecision> {
        let coordinator = self.availability.coordinator(instance_id).await;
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

    pub(super) async fn converge_managed_instance_with_readiness_timeout(
        &self,
        instance_id: ProjectInstanceId,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        apply_config_when_up: bool,
        service_readiness_timeout: std::time::Duration,
    ) -> Result<ConvergenceDecision> {
        let coordinator = self.availability.coordinator(instance_id).await;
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

    pub(super) async fn converge_managed_instance_locked(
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

    pub(super) async fn converge_managed_instance_locked_with_mode(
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

    pub(super) async fn converge_managed_instance_outcome_locked(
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
                    share_service_readiness_budget: should_share_background_readiness_budget(
                        retry_mode,
                        service_readiness_timeout,
                    ),
                    retry_mode,
                },
            )
            .await?;
        if !was_active && self.active_path_for_instance(instance_id).await.is_some() {
            self.watch_active_instance(instance_id).await;
        }
        Ok(outcome)
    }

    pub(super) fn converge_availability_locked(
        &self,
        instance_id: ProjectInstanceId,
        requested_path: Option<PathBuf>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        options: AvailabilityConvergenceOptions,
    ) -> BoxFuture<'_, Result<AvailabilityConvergenceOutcome>> {
        Box::pin(async move {
            let mut durability_error = None;
            let result = self
                .converge_availability_loop(
                    instance_id,
                    requested_path,
                    event_tx,
                    options,
                    &mut durability_error,
                )
                .await;
            AvailabilityRuntime::surface_availability_durability(result, durability_error)
        })
    }

    async fn converge_availability_loop(
        &self,
        instance_id: ProjectInstanceId,
        mut requested_path: Option<PathBuf>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        options: AvailabilityConvergenceOptions,
        durability_error: &mut Option<anyhow::Error>,
    ) -> Result<AvailabilityConvergenceOutcome> {
        loop {
            let mut prepared = match self
                .prepare_convergence_iteration(instance_id, options.retry_mode, durability_error)
                .await?
            {
                ConvergenceIterationPrep::Return(outcome) => return Ok(outcome),
                ConvergenceIterationPrep::Proceed(prepared) => *prepared,
            };

            let (project_path, restore_error) = self
                .resolve_convergence_project_path(
                    instance_id,
                    requested_path.take(),
                    prepared.decision,
                    options.retry_mode,
                )
                .await;

            let Some(project_path) = project_path else {
                return self
                    .converge_missing_project_path(
                        &mut prepared.availability,
                        instance_id,
                        prepared.decision,
                        restore_error,
                        prepared.retry_claim.as_mut(),
                    )
                    .await;
            };

            let executed = self
                .execute_convergence_action(
                    instance_id,
                    &project_path,
                    prepared.decision,
                    &prepared.snapshot,
                    event_tx.as_ref(),
                    options,
                    prepared.retry_claim.is_some(),
                )
                .await?;

            match self
                .finalize_convergence_iteration(
                    &mut prepared.availability,
                    instance_id,
                    prepared.decision,
                    executed,
                    prepared.retry_claim.as_mut(),
                    durability_error,
                )
                .await?
            {
                ConvergenceIterationStep::Continue => {}
                ConvergenceIterationStep::Return(outcome) => return Ok(outcome),
            }
        }
    }

    async fn prepare_convergence_iteration(
        &self,
        instance_id: ProjectInstanceId,
        retry_mode: AvailabilityRetryMode,
        durability_error: &mut Option<anyhow::Error>,
    ) -> Result<ConvergenceIterationPrep> {
        self.ensure_accepting_lifecycle_requests()?;
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let mut availability = self.availability.load(instance_id).await?;
        let (decision, sweep_durability_error) =
            AvailabilityRuntime::sweep_availability(&mut availability).await?;
        AvailabilityRuntime::merge_availability_durability(
            durability_error,
            sweep_durability_error,
        );
        let snapshot = availability.snapshot().await?;
        if matches!(decision, ConvergenceDecision::EnsureUp)
            && !matches!(retry_mode, AvailabilityRetryMode::Explicit)
            && let Some(path) = self.active_path_for_instance(instance_id).await
            && self
                .drafts
                .read(&path)
                .await?
                .is_some_and(|draft| draft.terminal.is_some())
        {
            self.availability.clear_retry(instance_id);
            return Ok(ConvergenceIterationPrep::Return(
                AvailabilityConvergenceOutcome {
                    decision,
                    availability: snapshot,
                },
            ));
        }
        let retry_claim =
            match self
                .availability
                .retry_attempt(instance_id, decision, &snapshot, retry_mode)
            {
                AvailabilityRetryAttempt::Proceed => None,
                AvailabilityRetryAttempt::Claimed(claim) => Some(claim),
                AvailabilityRetryAttempt::Deferred => {
                    drop(publication_guard);
                    return Ok(ConvergenceIterationPrep::Return(
                        AvailabilityConvergenceOutcome {
                            decision,
                            availability: snapshot,
                        },
                    ));
                }
            };
        drop(publication_guard);
        Ok(ConvergenceIterationPrep::Proceed(Box::new(
            PreparedConvergenceIteration {
                availability,
                decision,
                snapshot,
                retry_claim,
            },
        )))
    }

    async fn resolve_convergence_project_path(
        &self,
        instance_id: ProjectInstanceId,
        requested_path: Option<PathBuf>,
        decision: ConvergenceDecision,
        retry_mode: AvailabilityRetryMode,
    ) -> (Option<PathBuf>, Option<anyhow::Error>) {
        let mut project_path = requested_path.or(self.active_path_for_instance(instance_id).await);
        let mut restore_error = None;
        if project_path.is_none() && matches!(decision, ConvergenceDecision::EnsureUp) {
            match self
                .try_restore_missing_project_for_convergence(
                    instance_id,
                    matches!(retry_mode, AvailabilityRetryMode::Explicit),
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
        (project_path, restore_error)
    }

    async fn converge_missing_project_path(
        &self,
        availability: &mut AvailabilityStore<SharedAvailabilityClock>,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        restore_error: Option<anyhow::Error>,
        retry_claim: Option<&mut AvailabilityRetryClaim>,
    ) -> Result<AvailabilityConvergenceOutcome> {
        let action = self.stop_project_instance(instance_id).await;
        let _publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        if matches!(decision, ConvergenceDecision::EnsureUp) && action.is_ok() {
            let message = restore_error.map_or_else(
                || format!("project instance {instance_id} is missing from the filesystem"),
                |error| format!("{error:#}"),
            );
            self.availability
                .set_runtime_recovery_identity(instance_id, None);
            let publication = availability.record_convergence_error(message.clone()).await;
            let result = self.finish_failed_availability_action(
                instance_id,
                decision,
                anyhow::anyhow!(message),
                publication,
                retry_claim,
            );
            return match result {
                Ok(_) => unreachable!("a failed availability action cannot succeed"),
                Err(error) => Err(error),
            };
        }
        let decision = self
            .finish_availability_action_locked(
                availability,
                instance_id,
                decision,
                AvailabilityActionFinalization {
                    result: action,
                    attempted_runtime_identity: None,
                    clear_on_success: matches!(decision, ConvergenceDecision::EnsureDown),
                },
                retry_claim,
            )
            .await?;
        let availability = availability.snapshot().await?;
        Ok(AvailabilityConvergenceOutcome {
            decision,
            availability,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_convergence_action(
        &self,
        instance_id: ProjectInstanceId,
        project_path: &Path,
        decision: ConvergenceDecision,
        snapshot: &ProjectAvailability,
        event_tx: Option<&tokio::sync::mpsc::Sender<BootEvent>>,
        options: AvailabilityConvergenceOptions,
        has_retry_claim: bool,
    ) -> Result<ExecutedConvergenceAction> {
        let runtime_identity_before_action = self.availability_runtime_identity(instance_id).await;
        let (action, clear_on_success, applied_config) = match decision {
            ConvergenceDecision::EnsureUp => {
                let has_pending_reload = self.watch_cleanup.has_pending_reload(instance_id).await;
                let should_apply = should_apply_config_without_readiness_check(
                    options.apply_config_when_up,
                    has_pending_reload,
                    snapshot.last_convergence_error().is_some(),
                ) || !self.project_runtime_is_ready(instance_id).await;
                if should_apply {
                    let action = async {
                        self.draft_attempt_gate(
                            project_path,
                            instance_id,
                            matches!(options.retry_mode, AvailabilityRetryMode::Explicit),
                        )
                        .await?;
                        self.apply_config_for_instance_with_options(
                            project_path.to_path_buf(),
                            event_tx.cloned(),
                            options.verbose,
                            Some(instance_id),
                            false,
                            ConfigApplyOptions::start_all_with_readiness_timeout(
                                options.service_readiness_timeout,
                                options.share_service_readiness_budget && has_retry_claim,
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
                        Some(self.draft_completed_outcome(instance_id).await.unwrap_or_else(|| {
                            "The command did not become ready. Inspect its logs, repair the command, then Resume to retry.".to_owned()
                        }))
                    } else {
                        None
                    };
                    self.drafts.record_attempt(project_path, failure).await?;
                    (action, true, true)
                } else {
                    (Ok(()), true, false)
                }
            }
            ConvergenceDecision::PreserveRuntimeUntil { .. } => {
                if options.defer_config_reload_during_cooldown {
                    self.watch_cleanup.mark_pending_reload(instance_id).await;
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
            self.watch_cleanup.clear_pending_reload(instance_id).await;
        }
        let attempted_runtime_identity = if applied_config {
            let identity_after_action = self.availability_runtime_identity(instance_id).await;
            (identity_after_action != runtime_identity_before_action)
                .then_some(identity_after_action)
        } else {
            None
        };

        Ok(ExecutedConvergenceAction {
            action,
            clear_on_success,
            attempted_runtime_identity,
        })
    }

    async fn finalize_convergence_iteration(
        &self,
        availability: &mut AvailabilityStore<SharedAvailabilityClock>,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        executed: ExecutedConvergenceAction,
        retry_claim: Option<&mut AvailabilityRetryClaim>,
        durability_error: &mut Option<anyhow::Error>,
    ) -> Result<ConvergenceIterationStep> {
        let ExecutedConvergenceAction {
            action,
            clear_on_success,
            attempted_runtime_identity,
        } = executed;
        let _publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let (latest_decision, latest_durability_error) =
            AvailabilityRuntime::sweep_availability(availability).await?;
        AvailabilityRuntime::merge_availability_durability(
            durability_error,
            latest_durability_error,
        );
        if action
            .as_ref()
            .is_err_and(|error| error.downcast_ref::<DaemonShuttingDown>().is_some())
        {
            let Err(error) = action else {
                unreachable!("checked error action")
            };
            return Err(error);
        }
        if latest_decision != decision {
            match &action {
                Ok(()) if clear_on_success => {
                    let (_, clear_durability_error) =
                        AvailabilityRuntime::capture_availability_publication(
                            availability.clear_convergence_error().await,
                        )?;
                    AvailabilityRuntime::merge_availability_durability(
                        durability_error,
                        clear_durability_error,
                    );
                }
                Err(error)
                    if error
                        .downcast_ref::<AvailabilityStartSuperseded>()
                        .is_none() =>
                {
                    let (_, record_durability_error) =
                        AvailabilityRuntime::capture_availability_publication(
                            availability
                                .record_convergence_error(format!("{error:#}"))
                                .await,
                        )
                        .map_err(|record_error| {
                            record_error.context(format!(
                                "failed to record availability convergence error after: {error:#}"
                            ))
                        })?;
                    AvailabilityRuntime::merge_availability_durability(
                        durability_error,
                        record_durability_error,
                    );
                }
                Ok(()) | Err(_) => {}
            }
            return Ok(ConvergenceIterationStep::Continue);
        }

        if action.as_ref().is_err_and(|error| {
            error
                .downcast_ref::<AvailabilityStartSuperseded>()
                .is_some()
        }) {
            return Ok(ConvergenceIterationStep::Continue);
        }

        let decision = self
            .finish_availability_action_locked(
                availability,
                instance_id,
                decision,
                AvailabilityActionFinalization {
                    result: action,
                    attempted_runtime_identity,
                    clear_on_success,
                },
                retry_claim,
            )
            .await?;
        let availability = availability.snapshot().await?;
        Ok(ConvergenceIterationStep::Return(
            AvailabilityConvergenceOutcome {
                decision,
                availability,
            },
        ))
    }

    pub(super) async fn finish_availability_action_locked(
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
                self.availability
                    .set_runtime_recovery_identity(instance_id, recovery_identity);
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

    pub(super) fn finish_successful_availability_action(
        &self,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        clear_publication: std::result::Result<bool, AvailabilityError>,
        retry_claim: Option<&mut AvailabilityRetryClaim>,
    ) -> Result<ConvergenceDecision> {
        let clear_durability_error =
            match AvailabilityRuntime::capture_availability_publication(clear_publication) {
                Ok((_, durability_error)) => durability_error,
                Err(clear_error) => {
                    if should_record_retry_failure_on_publication_error(
                        decision,
                        retry_claim.is_some(),
                    ) {
                        self.availability.record_retry_failure(instance_id);
                    }
                    return Err(
                        clear_error.context("failed to clear availability convergence error")
                    );
                }
            };
        self.availability.clear_retry(instance_id);
        if let Some(claim) = retry_claim {
            claim.disarm();
        }
        AvailabilityRuntime::surface_availability_durability(Ok(decision), clear_durability_error)
    }

    pub(super) fn finish_failed_availability_action(
        &self,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        error: anyhow::Error,
        publication: std::result::Result<bool, AvailabilityError>,
        retry_claim: Option<&mut AvailabilityRetryClaim>,
    ) -> Result<ConvergenceDecision> {
        let record_durability_error =
            match AvailabilityRuntime::capture_availability_publication(publication) {
                Ok((_, durability_error)) => durability_error,
                Err(record_error) => {
                    if should_record_retry_failure_on_publication_error(
                        decision,
                        retry_claim.is_some(),
                    ) {
                        self.availability.record_retry_failure(instance_id);
                    }
                    return Err(error.context(format!(
                        "failed to record availability convergence error: {record_error}"
                    )));
                }
            };
        if should_record_retry_failure_after_failed_action(decision) {
            self.availability.record_retry_failure(instance_id);
        } else {
            self.availability.clear_retry(instance_id);
        }
        if let Some(claim) = retry_claim {
            claim.disarm();
        }
        AvailabilityRuntime::surface_availability_durability(Err(error), record_durability_error)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn retry_mode_strategy() -> impl Strategy<Value = AvailabilityRetryMode> {
        prop_oneof![
            Just(AvailabilityRetryMode::Explicit),
            Just(AvailabilityRetryMode::ConfigurationChange),
            Just(AvailabilityRetryMode::Automatic),
            Just(AvailabilityRetryMode::AutomaticLifecycleOnly),
        ]
    }

    fn decision_strategy() -> impl Strategy<Value = ConvergenceDecision> {
        prop_oneof![
            Just(ConvergenceDecision::EnsureUp),
            Just(ConvergenceDecision::EnsureDown),
            (0u64..=3600).prop_map(|secs| ConvergenceDecision::PreserveRuntimeUntil {
                deadline: UNIX_EPOCH + Duration::from_secs(secs),
            }),
        ]
    }

    proptest! {
        #[test]
        fn prop_background_readiness_budget_and_ensure_up_apply_predicate(
            retry_mode in retry_mode_strategy(),
            timeout_secs in 0u64..=600,
            apply_when_up in any::<bool>(),
            has_pending_reload in any::<bool>(),
            has_last_error in any::<bool>(),
            runtime_ready in any::<bool>(),
        ) {
            let timeout = Duration::from_secs(timeout_secs);
            let shares_budget = should_share_background_readiness_budget(retry_mode, timeout);
            let is_automatic = matches!(
                retry_mode,
                AvailabilityRetryMode::Automatic | AvailabilityRetryMode::AutomaticLifecycleOnly
            );
            prop_assert_eq!(
                shares_budget,
                is_automatic && timeout == BACKGROUND_SERVICE_READINESS_TIMEOUT
            );

            let applies_without_check = should_apply_config_without_readiness_check(
                apply_when_up,
                has_pending_reload,
                has_last_error,
            );
            let applies = applies_without_check || !runtime_ready;
            if apply_when_up || has_pending_reload || has_last_error {
                prop_assert!(applies_without_check);
                prop_assert!(applies);
            } else {
                prop_assert!(!applies_without_check);
                prop_assert_eq!(applies, !runtime_ready);
            }
        }

        #[test]
        fn prop_retry_failure_bookkeeping_rules_follow_ensure_up_and_claim_ownership(
            decision in decision_strategy(),
            has_retry_claim in any::<bool>(),
        ) {
            let records_on_pub_err =
                should_record_retry_failure_on_publication_error(decision, has_retry_claim);
            let records_on_failed_action =
                should_record_retry_failure_after_failed_action(decision);

            match decision {
                ConvergenceDecision::EnsureUp => {
                    prop_assert!(records_on_failed_action);
                    prop_assert_eq!(records_on_pub_err, !has_retry_claim);
                }
                ConvergenceDecision::EnsureDown
                | ConvergenceDecision::PreserveRuntimeUntil { .. } => {
                    prop_assert!(!records_on_failed_action);
                    prop_assert!(!records_on_pub_err);
                }
            }
        }
    }
}
