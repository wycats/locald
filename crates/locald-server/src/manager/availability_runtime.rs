use anyhow::{Context, Result};
use locald_core::ipc::Event;
use locald_core::service::ServiceKey;
use locald_core::{
    AvailabilityError, AvailabilityReason, AvailabilityStore, Clock, ConvergenceDecision,
    ProjectAvailability, ProjectInstanceId, ProjectLifecycleState, SystemClock, availability_path,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, RwLock, broadcast};
use tracing::warn;

pub(super) const AVAILABILITY_MAINTENANCE_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(30);
pub(super) const AVAILABILITY_BUSY_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_secs(1);
pub(super) const AVAILABILITY_RETRY_DELAYS: [std::time::Duration; 5] = [
    std::time::Duration::from_secs(30),
    std::time::Duration::from_mins(1),
    std::time::Duration::from_mins(2),
    std::time::Duration::from_mins(4),
    std::time::Duration::from_mins(5),
];

// This scope is entered only while holding a shared availability-transition
// permit. It lets a transition admitted before shutdown finish its semantic
// convergence while shutdown's exclusive permit waits to begin teardown.
tokio::task_local! {
    static AVAILABILITY_TRANSITION_ADMITTED: usize;
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("project instance {instance_id} startup was superseded by {decision:?}")]
pub(super) struct AvailabilityStartSuperseded {
    pub(super) instance_id: ProjectInstanceId,
    pub(super) decision: ConvergenceDecision,
    pub(super) state: ProjectLifecycleState,
    pub(super) reasons: Vec<AvailabilityReason>,
}

#[derive(Clone, Debug)]
pub(super) struct AvailabilityConvergenceOutcome {
    pub(super) decision: ConvergenceDecision,
    pub(super) availability: ProjectAvailability,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AvailabilityRuntimeIdentity {
    pub(super) configuration_revision: Option<u64>,
    pub(super) attempt_generation: u64,
    pub(super) service_runtimes: BTreeMap<ServiceKey, (u64, bool)>,
}

pub(super) struct AvailabilityActionFinalization {
    pub(super) result: Result<()>,
    pub(super) attempted_runtime_identity: Option<AvailabilityRuntimeIdentity>,
    pub(super) clear_on_success: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct AvailabilityRetryState {
    pub(super) failure_count: usize,
    /// `None` means an automatic attempt or the background queue has atomically
    /// claimed this instance, so there is no promised attempt time to project.
    pub(super) next_attempt_at: Option<SystemTime>,
}

#[derive(Debug)]
pub(super) struct AvailabilityRetryClaim {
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
    pub(super) fn disarm(&mut self) {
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

#[allow(clippy::redundant_pub_crate)]
pub(crate) struct AvailabilityRetryDispatch {
    pub(super) retry_instances_seen: HashSet<ProjectInstanceId>,
    #[allow(dead_code)] // Retained for Drop so queued retry claims stay withheld until sweep ends.
    pub(super) queued_retries: Vec<AvailabilityRetryClaim>,
}

#[derive(Debug)]
pub(super) enum AvailabilityRetryAttempt {
    Proceed,
    Claimed(AvailabilityRetryClaim),
    Deferred,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AvailabilityRetryMode {
    Automatic,
    AutomaticLifecycleOnly,
    Explicit,
    ConfigurationChange,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("availability transitions cannot be nested")]
pub(super) struct ReentrantAvailabilityTransition;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AvailabilityManagementState {
    Managed,
    PendingInitial,
    LegacyUnmanaged,
}

pub(super) struct PendingInitialAvailabilityGuard {
    instance_id: ProjectInstanceId,
    pending: Arc<StdMutex<HashSet<ProjectInstanceId>>>,
}

impl Drop for PendingInitialAvailabilityGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.instance_id);
    }
}

#[derive(Debug)]
pub(super) struct AvailabilityCoordinator {
    pub(super) runtime: Arc<Mutex<()>>,
}

impl AvailabilityCoordinator {
    pub(super) fn new() -> Self {
        Self {
            runtime: Arc::new(Mutex::new(())),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct AvailabilityConvergenceOptions {
    pub(super) verbose: bool,
    pub(super) apply_config_when_up: bool,
    pub(super) defer_config_reload_during_cooldown: bool,
    pub(super) service_readiness_timeout: std::time::Duration,
    pub(super) share_service_readiness_budget: bool,
    pub(super) retry_mode: AvailabilityRetryMode,
}

#[derive(Clone)]
pub(super) struct SharedAvailabilityClock(Arc<dyn Clock>);

impl SharedAvailabilityClock {
    pub(super) fn system() -> Self {
        Self(Arc::new(SystemClock))
    }

    #[cfg(test)]
    pub(super) fn new(clock: impl Clock + 'static) -> Self {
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

/// Owns daemon-side availability stores, retry scheduling/backoff, transition
/// gating, pending initial registration guards, runtime recovery identities,
/// and per-service stop suppressions.
#[derive(Clone, Debug)]
pub(super) struct AvailabilityRuntime {
    pending_initial: Arc<StdMutex<HashSet<ProjectInstanceId>>>,
    coordinators: Arc<Mutex<HashMap<ProjectInstanceId, Arc<AvailabilityCoordinator>>>>,
    retries: Arc<StdMutex<HashMap<ProjectInstanceId, AvailabilityRetryState>>>,
    runtime_recovery_identity:
        Arc<StdMutex<HashMap<ProjectInstanceId, AvailabilityRuntimeIdentity>>>,
    runtime_attempt_generations: Arc<StdMutex<HashMap<ProjectInstanceId, u64>>>,
    retry_changed: Arc<Notify>,
    transition_gate: Arc<RwLock<()>>,
    data_dir: PathBuf,
    clock: SharedAvailabilityClock,
    service_stop_suppressions: Arc<Mutex<HashSet<ServiceKey>>>,
    event_sender: broadcast::Sender<Event>,
}

impl AvailabilityRuntime {
    pub(super) fn new(
        data_dir: PathBuf,
        clock: SharedAvailabilityClock,
        event_sender: broadcast::Sender<Event>,
    ) -> Self {
        Self {
            pending_initial: Arc::new(StdMutex::new(HashSet::new())),
            coordinators: Arc::new(Mutex::new(HashMap::new())),
            retries: Arc::new(StdMutex::new(HashMap::new())),
            runtime_recovery_identity: Arc::new(StdMutex::new(HashMap::new())),
            runtime_attempt_generations: Arc::new(StdMutex::new(HashMap::new())),
            retry_changed: Arc::new(Notify::new()),
            transition_gate: Arc::new(RwLock::new(())),
            data_dir,
            clock,
            service_stop_suppressions: Arc::new(Mutex::new(HashSet::new())),
            event_sender,
        }
    }

    pub(super) fn now(&self) -> SystemTime {
        self.clock.now()
    }

    pub(super) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(super) async fn load(
        &self,
        instance_id: ProjectInstanceId,
    ) -> std::result::Result<AvailabilityStore<SharedAvailabilityClock>, AvailabilityError> {
        AvailabilityStore::load_with_clock(&self.data_dir, instance_id, self.clock.clone()).await
    }

    pub(super) async fn record_exists(&self, instance_id: ProjectInstanceId) -> Result<bool> {
        let path = availability_path(&self.data_dir, instance_id);
        tokio::fs::try_exists(&path)
            .await
            .with_context(|| format!("failed to inspect availability state `{}`", path.display()))
    }

    pub(super) fn begin_pending_initial(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<PendingInitialAvailabilityGuard> {
        let inserted = self
            .pending_initial
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(instance_id);
        anyhow::ensure!(
            inserted,
            "initial availability publication is already pending for project instance {instance_id}"
        );
        Ok(PendingInitialAvailabilityGuard {
            instance_id,
            pending: Arc::clone(&self.pending_initial),
        })
    }

    pub(super) fn is_pending_initial(&self, instance_id: ProjectInstanceId) -> bool {
        self.pending_initial
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&instance_id)
    }

    #[cfg(test)]
    pub(super) const fn pending_initial(&self) -> &Arc<StdMutex<HashSet<ProjectInstanceId>>> {
        &self.pending_initial
    }

    pub(super) fn transition_key(&self) -> usize {
        Arc::as_ptr(&self.transition_gate) as usize
    }

    pub(super) fn is_transition_admitted(&self) -> bool {
        AVAILABILITY_TRANSITION_ADMITTED
            .try_with(|admitted| *admitted == self.transition_key())
            .unwrap_or(false)
    }

    pub(super) const fn transition_gate(&self) -> &Arc<RwLock<()>> {
        &self.transition_gate
    }

    pub(super) async fn run_admitted_transition<Output, MakeTransition, Transition, CheckOpen>(
        &self,
        check_open: CheckOpen,
        make_transition: MakeTransition,
    ) -> Result<Output>
    where
        CheckOpen: FnOnce() -> Result<()>,
        MakeTransition: FnOnce() -> Transition,
        Transition: Future<Output = Result<Output>>,
    {
        if self.is_transition_admitted() {
            return Err(ReentrantAvailabilityTransition.into());
        }
        let transition_guard = self.transition_gate.read().await;
        check_open()?;
        let result = AVAILABILITY_TRANSITION_ADMITTED
            .scope(self.transition_key(), make_transition())
            .await;
        drop(transition_guard);
        result
    }

    pub(super) async fn coordinator(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Arc<AvailabilityCoordinator> {
        let mut coordinators = self.coordinators.lock().await;
        coordinators
            .entry(instance_id)
            .or_insert_with(|| Arc::new(AvailabilityCoordinator::new()))
            .clone()
    }

    pub(super) async fn try_runtime_guard(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Option<OwnedMutexGuard<()>> {
        let coordinator = self.coordinator(instance_id).await;
        coordinator.runtime.clone().try_lock_owned().ok()
    }

    pub(super) async fn sorted_coordinators(
        &self,
    ) -> Vec<(ProjectInstanceId, Arc<AvailabilityCoordinator>)> {
        let mut coordinators = {
            let coordinators = self.coordinators.lock().await;
            coordinators
                .iter()
                .map(|(instance_id, coordinator)| (*instance_id, coordinator.clone()))
                .collect::<Vec<_>>()
        };
        coordinators.sort_by_key(|(instance_id, _)| *instance_id);
        coordinators
    }

    pub(super) fn retry_delay(failure_count: usize) -> std::time::Duration {
        AVAILABILITY_RETRY_DELAYS[failure_count
            .saturating_sub(1)
            .min(AVAILABILITY_RETRY_DELAYS.len() - 1)]
    }

    fn notify_retry_changed(&self) {
        self.retry_changed.notify_one();
        let _ = self.event_sender.send(Event::ServiceListChanged);
    }

    pub(super) fn clear_retry(&self, instance_id: ProjectInstanceId) {
        let retry_removed = self
            .retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id)
            .is_some();
        let recovery_removed = self
            .runtime_recovery_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id)
            .is_some();
        if retry_removed || recovery_removed {
            self.notify_retry_changed();
        }
    }

    pub(super) fn ensure_retry_scheduled(&self, instance_id: ProjectInstanceId) {
        let now = self.now();
        let mut retries = self
            .retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inserted =
            if let std::collections::hash_map::Entry::Vacant(entry) = retries.entry(instance_id) {
                entry.insert(AvailabilityRetryState {
                    failure_count: 1,
                    next_attempt_at: Some(now + Self::retry_delay(1)),
                });
                true
            } else {
                false
            };
        drop(retries);
        if inserted {
            self.notify_retry_changed();
        }
    }

    pub(super) async fn hydrate_retries(&self, instance_ids: &[ProjectInstanceId]) {
        let now = self.now();
        for instance_id in instance_ids.iter().copied() {
            if self
                .retries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&instance_id)
            {
                continue;
            }
            let mut availability = match self.load(instance_id).await {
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
                    self.ensure_retry_scheduled(instance_id);
                }
                Ok(_) => {}
                Err(error) => {
                    warn!("Failed to hydrate availability retry for {instance_id}: {error:#}");
                }
            }
        }
    }

    pub(super) fn record_retry_failure(&self, instance_id: ProjectInstanceId) {
        let now = self.now();
        let mut retries = self
            .retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failure_count = retries
            .get(&instance_id)
            .map_or(1, |retry| retry.failure_count.saturating_add(1));
        retries.insert(
            instance_id,
            AvailabilityRetryState {
                failure_count,
                next_attempt_at: Some(now + Self::retry_delay(failure_count)),
            },
        );
        drop(retries);
        self.notify_retry_changed();
    }

    pub(super) fn automatic_retry_attempt(
        &self,
        instance_id: ProjectInstanceId,
    ) -> AvailabilityRetryAttempt {
        let now = self.now();
        let mut retries = self
            .retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inserted = !retries.contains_key(&instance_id);
        let retry = retries
            .entry(instance_id)
            .or_insert_with(|| AvailabilityRetryState {
                failure_count: 1,
                next_attempt_at: Some(now + Self::retry_delay(1)),
            });
        let attempt = match retry.next_attempt_at {
            Some(next_attempt_at) if now >= next_attempt_at => {
                let failure_count = retry.failure_count;
                retry.next_attempt_at = None;
                AvailabilityRetryAttempt::Claimed(AvailabilityRetryClaim {
                    retries: self.retries.clone(),
                    runtime_recovery_identities: self.runtime_recovery_identity.clone(),
                    retry_changed: self.retry_changed.clone(),
                    event_sender: self.event_sender.clone(),
                    clock: self.clock.clone(),
                    instance_id,
                    failure_count,
                    restore_delay: Self::retry_delay(failure_count),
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
            self.notify_retry_changed();
        }
        attempt
    }

    pub(super) fn queue_overdue_retry(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Option<AvailabilityRetryClaim> {
        let now = self.now();
        let mut retries = self
            .retries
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
            self.notify_retry_changed();
        }
        failure_count.map(|failure_count| AvailabilityRetryClaim {
            retries: self.retries.clone(),
            runtime_recovery_identities: self.runtime_recovery_identity.clone(),
            retry_changed: self.retry_changed.clone(),
            event_sender: self.event_sender.clone(),
            clock: self.clock.clone(),
            instance_id,
            failure_count,
            restore_delay: AVAILABILITY_BUSY_RETRY_DELAY,
            detached_retry: None,
            detached_recovery_identity: None,
            armed: true,
        })
    }

    pub(super) fn reset_retry_for_explicit_attempt(
        &self,
        instance_id: ProjectInstanceId,
    ) -> AvailabilityRetryClaim {
        let prior_retry = self
            .retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
        let recovery_identity = self
            .runtime_recovery_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
        if prior_retry.is_some() || recovery_identity.is_some() {
            self.notify_retry_changed();
        }
        let detached_retry = prior_retry.unwrap_or_else(|| AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(self.now() + Self::retry_delay(1)),
        });
        AvailabilityRetryClaim {
            retries: self.retries.clone(),
            runtime_recovery_identities: self.runtime_recovery_identity.clone(),
            retry_changed: self.retry_changed.clone(),
            event_sender: self.event_sender.clone(),
            clock: self.clock.clone(),
            instance_id,
            failure_count: detached_retry.failure_count,
            restore_delay: std::time::Duration::ZERO,
            detached_retry: Some(detached_retry),
            detached_recovery_identity: recovery_identity,
            armed: true,
        }
    }

    pub(super) fn retry_deadline(&self, instance_id: ProjectInstanceId) -> Option<SystemTime> {
        self.retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance_id)
            .and_then(|retry| retry.next_attempt_at)
    }

    pub(super) fn due_retry_instance_ids(
        &self,
        instance_ids: &[ProjectInstanceId],
    ) -> Vec<ProjectInstanceId> {
        let now = self.now();
        let retries = self
            .retries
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

    pub(super) fn sorted_due_retries(
        &self,
        instance_ids: &[ProjectInstanceId],
    ) -> Vec<(SystemTime, ProjectInstanceId)> {
        let now = self.now();
        let retries = self
            .retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut due_retries = instance_ids
            .iter()
            .filter_map(|instance_id| {
                retries
                    .get(instance_id)
                    .and_then(|retry| retry.next_attempt_at)
                    .filter(|deadline| *deadline <= now)
                    .map(|deadline| (deadline, *instance_id))
            })
            .collect::<Vec<_>>();
        drop(retries);
        due_retries.sort_unstable();
        due_retries
    }

    pub(super) fn schedule_overdue_retry(
        &self,
        instance_id: ProjectInstanceId,
        delay: std::time::Duration,
    ) -> Option<AvailabilityRetryState> {
        let now = self.now();
        let mut retries = self
            .retries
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
            self.notify_retry_changed();
        }
        scheduled
    }

    pub(super) fn defer_overdue_retry(&self, instance_id: ProjectInstanceId) {
        self.schedule_overdue_retry(instance_id, AVAILABILITY_BUSY_RETRY_DELAY);
    }

    pub(super) fn maintenance_delay(&self) -> std::time::Duration {
        let now = self.now();
        self.retries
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

    pub(super) async fn wait_for_maintenance(&self) {
        let periodic_deadline = tokio::time::Instant::now() + AVAILABILITY_MAINTENANCE_INTERVAL;
        loop {
            let retry_changed = self.retry_changed.notified();
            let retry_deadline = tokio::time::Instant::now() + self.maintenance_delay();
            tokio::select! {
                () = tokio::time::sleep_until(periodic_deadline.min(retry_deadline)) => return,
                () = retry_changed => {}
            }
        }
    }

    pub(super) fn retry_attempt(
        &self,
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        availability: &ProjectAvailability,
        retry_mode: AvailabilityRetryMode,
    ) -> AvailabilityRetryAttempt {
        if !matches!(decision, ConvergenceDecision::EnsureUp)
            || availability.last_convergence_error().is_none()
        {
            self.clear_retry(instance_id);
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
                self.reset_retry_for_explicit_attempt(instance_id),
            );
        }
        self.automatic_retry_attempt(instance_id)
    }

    #[cfg(test)]
    pub(super) const fn retries(
        &self,
    ) -> &Arc<StdMutex<HashMap<ProjectInstanceId, AvailabilityRetryState>>> {
        &self.retries
    }

    pub(super) fn set_runtime_recovery_identity(
        &self,
        instance_id: ProjectInstanceId,
        runtime_identity: Option<AvailabilityRuntimeIdentity>,
    ) {
        let mut recoveries = self
            .runtime_recovery_identity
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

    pub(super) fn advance_runtime_attempt_generation(&self, instance_id: ProjectInstanceId) {
        let mut generations = self
            .runtime_attempt_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = generations.entry(instance_id).or_default();
        *generation = generation.saturating_add(1);
    }

    pub(super) fn remove_runtime_attempt_generation(&self, instance_id: ProjectInstanceId) {
        self.runtime_attempt_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
    }

    pub(super) fn attempt_generation(&self, instance_id: ProjectInstanceId) -> u64 {
        self.runtime_attempt_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance_id)
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn snapshot_attempt_generations(&self) -> HashMap<ProjectInstanceId, u64> {
        self.runtime_attempt_generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn runtime_recovery_matches(
        &self,
        instance_id: ProjectInstanceId,
        runtime_identity: &AvailabilityRuntimeIdentity,
    ) -> bool {
        self.runtime_recovery_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance_id)
            .is_some_and(|pending| pending == runtime_identity)
    }

    pub(super) const fn service_stop_suppressions(&self) -> &Arc<Mutex<HashSet<ServiceKey>>> {
        &self.service_stop_suppressions
    }

    pub(super) async fn suppress_service_stop(&self, key: ServiceKey) {
        self.service_stop_suppressions.lock().await.insert(key);
    }

    pub(super) async fn is_service_stop_suppressed(&self, key: &ServiceKey) -> bool {
        self.service_stop_suppressions.lock().await.contains(key)
    }

    pub(super) async fn clear_service_stop_suppression(&self, key: &ServiceKey) {
        self.service_stop_suppressions.lock().await.remove(key);
    }

    pub(super) async fn clear_service_stop_suppressions_for(
        &self,
        service_keys: &HashSet<ServiceKey>,
    ) {
        self.service_stop_suppressions
            .lock()
            .await
            .retain(|key| !service_keys.contains(key));
    }

    pub(super) async fn clear_service_stop_suppressions(&self, instance_id: ProjectInstanceId) {
        self.service_stop_suppressions
            .lock()
            .await
            .retain(|key| key.instance() != instance_id);
    }

    pub(super) async fn suppressions_for_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Vec<ServiceKey> {
        self.service_stop_suppressions
            .lock()
            .await
            .iter()
            .filter(|key| key.instance() == instance_id)
            .cloned()
            .collect()
    }

    pub(super) async fn remove_suppressions_for_instances(
        &self,
        removed_set: &HashSet<ProjectInstanceId>,
    ) {
        self.service_stop_suppressions
            .lock()
            .await
            .retain(|key| !removed_set.contains(&key.instance()));
    }

    pub(super) const fn convergence_failure_reason(desired_up: bool) -> &'static str {
        if desired_up {
            "The last convergence attempt failed; locald will retry automatically. Resume retries immediately."
        } else {
            "The last convergence attempt toward stopped failed; locald will retry automatically."
        }
    }

    pub(super) async fn sweep_availability(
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

    pub(super) fn capture_availability_publication<Output>(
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

    pub(super) fn merge_availability_durability(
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

    pub(super) fn surface_availability_durability<Output>(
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
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::UNIX_EPOCH;
    use tempfile::tempdir;

    fn test_instance_id(n: u128) -> ProjectInstanceId {
        format!("00000000-0000-0000-0000-{n:012x}")
            .parse()
            .expect("valid test ProjectInstanceId")
    }

    #[derive(Clone, Debug)]
    struct TestClock {
        now: Arc<StdMutex<SystemTime>>,
    }

    impl TestClock {
        fn new(initial: SystemTime) -> Self {
            Self {
                now: Arc::new(StdMutex::new(initial)),
            }
        }

        fn advance(&self, delta: std::time::Duration) {
            let mut now = self.now.lock().unwrap();
            *now += delta;
        }

        fn current(&self) -> SystemTime {
            *self.now.lock().unwrap()
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> SystemTime {
            *self.now.lock().unwrap()
        }
    }

    #[derive(Clone, Debug)]
    enum RetryOp {
        RecordFailure { instance_idx: u128 },
        EnsureScheduled { instance_idx: u128 },
        AutomaticAttempt { instance_idx: u128 },
        QueueOverdue { instance_idx: u128 },
        ExplicitReset { instance_idx: u128 },
        ScheduleOverdue { instance_idx: u128, delay_secs: u64 },
        Clear { instance_idx: u128 },
        AdvanceClock { secs: u64 },
        FinishClaim { idx: usize, disarm: bool },
    }

    fn retry_op_strategy() -> impl Strategy<Value = RetryOp> {
        prop_oneof![
            3 => (1u128..=3).prop_map(|instance_idx| RetryOp::RecordFailure { instance_idx }),
            1 => (1u128..=3).prop_map(|instance_idx| RetryOp::EnsureScheduled { instance_idx }),
            3 => (1u128..=3).prop_map(|instance_idx| RetryOp::AutomaticAttempt { instance_idx }),
            2 => (1u128..=3).prop_map(|instance_idx| RetryOp::QueueOverdue { instance_idx }),
            2 => (1u128..=3).prop_map(|instance_idx| RetryOp::ExplicitReset { instance_idx }),
            1 => (1u128..=3, 1u64..=15).prop_map(|(instance_idx, delay_secs)| RetryOp::ScheduleOverdue { instance_idx, delay_secs }),
            1 => (1u128..=3).prop_map(|instance_idx| RetryOp::Clear { instance_idx }),
            2 => (1u64..=120).prop_map(|secs| RetryOp::AdvanceClock { secs }),
            3 => (any::<usize>(), any::<bool>()).prop_map(|(idx, disarm)| RetryOp::FinishClaim { idx, disarm }),
        ]
    }

    proptest! {
        #[test]
        fn prop_retry_state_machine_claims_backoffs_and_drop_restores(
            ops in prop::collection::vec(retry_op_strategy(), 1..40),
        ) {
            let dir = tempdir().expect("create retry prop dir");
            let clock = TestClock::new(UNIX_EPOCH + std::time::Duration::from_secs(10_000));
            let (event_tx, _) = broadcast::channel(64);
            let runtime = AvailabilityRuntime::new(
                dir.path().to_path_buf(),
                SharedAvailabilityClock::new(clock.clone()),
                event_tx,
            );
            let mut held_claims: Vec<(ProjectInstanceId, AvailabilityRetryClaim)> = Vec::new();

            for op in ops {
                match op {
                    RetryOp::RecordFailure { instance_idx } => {
                        let id = test_instance_id(instance_idx);
                        let prev = runtime.retries().lock().unwrap().get(&id).copied();
                        runtime.record_retry_failure(id);
                        let cur = runtime
                            .retries()
                            .lock()
                            .unwrap()
                            .get(&id)
                            .copied()
                            .expect("retry state recorded");
                        let expected_count = prev.map_or(1, |r| r.failure_count.saturating_add(1));
                        prop_assert_eq!(cur.failure_count, expected_count);
                        prop_assert_eq!(
                            cur.next_attempt_at,
                            Some(clock.current() + AvailabilityRuntime::retry_delay(expected_count))
                        );
                    }
                    RetryOp::EnsureScheduled { instance_idx } => {
                        let id = test_instance_id(instance_idx);
                        let prev = runtime.retries().lock().unwrap().get(&id).copied();
                        runtime.ensure_retry_scheduled(id);
                        let cur = runtime
                            .retries()
                            .lock()
                            .unwrap()
                            .get(&id)
                            .copied()
                            .expect("retry state present");
                        if let Some(prev) = prev {
                            prop_assert_eq!(cur, prev);
                        } else {
                            prop_assert_eq!(cur.failure_count, 1);
                            prop_assert_eq!(
                                cur.next_attempt_at,
                                Some(clock.current() + AvailabilityRuntime::retry_delay(1))
                            );
                        }
                    }
                    RetryOp::AutomaticAttempt { instance_idx } => {
                        let id = test_instance_id(instance_idx);
                        let prev = runtime.retries().lock().unwrap().get(&id).copied();
                        match runtime.automatic_retry_attempt(id) {
                            AvailabilityRetryAttempt::Claimed(claim) => {
                                let was_due = prev
                                    .is_some_and(|r| r.next_attempt_at.is_some_and(|d| d <= clock.current()));
                                prop_assert!(was_due);
                                prop_assert_eq!(runtime.retry_deadline(id), None);
                                prop_assert!(matches!(
                                    runtime.automatic_retry_attempt(id),
                                    AvailabilityRetryAttempt::Deferred
                                ));
                                held_claims.push((id, claim));
                            }
                            AvailabilityRetryAttempt::Deferred => {
                                let not_due_or_claimed = prev.is_none()
                                    || prev.is_some_and(|r| r.next_attempt_at.is_none_or(|d| d > clock.current()));
                                prop_assert!(not_due_or_claimed);
                            }
                            AvailabilityRetryAttempt::Proceed => unreachable!("automatic_retry_attempt never returns Proceed"),
                        }
                    }
                    RetryOp::QueueOverdue { instance_idx } => {
                        let id = test_instance_id(instance_idx);
                        let prev = runtime.retries().lock().unwrap().get(&id).copied();
                        match runtime.queue_overdue_retry(id) {
                            Some(claim) => {
                                prop_assert!(prev.is_some_and(|r| r.next_attempt_at.is_some_and(|d| d <= clock.current())));
                                prop_assert_eq!(runtime.retry_deadline(id), None);
                                held_claims.push((id, claim));
                            }
                            None => {
                                prop_assert!(prev.is_none_or(|r| r.next_attempt_at.is_none_or(|d| d > clock.current())));
                            }
                        }
                    }
                    RetryOp::ExplicitReset { instance_idx } => {
                        let id = test_instance_id(instance_idx);
                        runtime.set_runtime_recovery_identity(
                            id,
                            Some(AvailabilityRuntimeIdentity {
                                configuration_revision: Some(1),
                                attempt_generation: u64::try_from(instance_idx).unwrap(),
                                service_runtimes: BTreeMap::new(),
                            }),
                        );
                        let claim = runtime.reset_retry_for_explicit_attempt(id);
                        prop_assert!(!runtime.retries().lock().unwrap().contains_key(&id));
                        held_claims.push((id, claim));
                    }
                    RetryOp::ScheduleOverdue { instance_idx, delay_secs } => {
                        let id = test_instance_id(instance_idx);
                        let delay = std::time::Duration::from_secs(delay_secs);
                        let prev = runtime.retries().lock().unwrap().get(&id).copied();
                        let res = runtime.schedule_overdue_retry(id, delay);
                        let due = prev.is_some_and(|r| r.next_attempt_at.is_some_and(|d| d <= clock.current()));
                        prop_assert_eq!(res.is_some(), due);
                        if due {
                            prop_assert_eq!(runtime.retry_deadline(id), Some(clock.current() + delay));
                        }
                    }
                    RetryOp::Clear { instance_idx } => {
                        let id = test_instance_id(instance_idx);
                        runtime.clear_retry(id);
                        prop_assert!(!runtime.retries().lock().unwrap().contains_key(&id));
                    }
                    RetryOp::AdvanceClock { secs } => {
                        clock.advance(std::time::Duration::from_secs(secs));
                    }
                    RetryOp::FinishClaim { idx, disarm } => {
                        if !held_claims.is_empty() {
                            let pos = idx % held_claims.len();
                            let (id, mut claim) = held_claims.swap_remove(pos);
                            let prior = runtime.retries().lock().unwrap().get(&id).copied();
                            let detached_retry = claim.detached_retry;
                            let claim_failure_count = claim.failure_count;
                            let restore_delay = claim.restore_delay;
                            if disarm {
                                claim.disarm();
                            }
                            drop(claim);
                            let after = runtime.retries().lock().unwrap().get(&id).copied();
                            if disarm {
                                prop_assert_eq!(after, prior);
                            } else if let Some(detached) = detached_retry {
                                if prior.is_none() {
                                    prop_assert_eq!(after, Some(detached));
                                } else {
                                    prop_assert_eq!(after, prior);
                                }
                            } else if prior
                                == Some(AvailabilityRetryState {
                                    failure_count: claim_failure_count,
                                    next_attempt_at: None,
                                })
                            {
                                prop_assert_eq!(
                                    after,
                                    Some(AvailabilityRetryState {
                                        failure_count: claim_failure_count,
                                        next_attempt_at: Some(clock.current() + restore_delay),
                                    })
                                );
                            } else {
                                prop_assert_eq!(after, prior);
                            }
                        }
                    }
                }
                let delay = runtime.maintenance_delay();
                prop_assert!(delay <= AVAILABILITY_MAINTENANCE_INTERVAL);
            }
            drop(held_claims);
        }
    }

    proptest! {
        #[test]
        fn prop_pending_initial_recovery_identity_and_suppressions(
            ops in prop::collection::vec((1u128..=4, 0usize..3, any::<bool>()), 1..30),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let dir = tempdir().expect("create identity prop dir");
                let (event_tx, _) = broadcast::channel(64);
                let runtime = AvailabilityRuntime::new(
                    dir.path().to_path_buf(),
                    SharedAvailabilityClock::system(),
                    event_tx,
                );
                let mut guards: HashMap<ProjectInstanceId, PendingInitialAvailabilityGuard> =
                    HashMap::new();
                let mut suppressed: HashSet<ServiceKey> = HashSet::new();

                for (instance_num, service_idx, flag) in ops {
                    let id = test_instance_id(instance_num);
                    if flag {
                        match runtime.begin_pending_initial(id) {
                            Ok(guard) => {
                                prop_assert!(!guards.contains_key(&id));
                                prop_assert!(runtime.is_pending_initial(id));
                                guards.insert(id, guard);
                            }
                            Err(_) => {
                                prop_assert!(guards.contains_key(&id));
                            }
                        }
                    } else if guards.remove(&id).is_some() {
                        prop_assert!(!runtime.is_pending_initial(id));
                    }

                    let prev_gen = runtime.attempt_generation(id);
                    runtime.advance_runtime_attempt_generation(id);
                    prop_assert_eq!(runtime.attempt_generation(id), prev_gen + 1);
                    let expected_identity = AvailabilityRuntimeIdentity {
                        configuration_revision: Some(prev_gen + 1),
                        attempt_generation: prev_gen + 1,
                        service_runtimes: BTreeMap::new(),
                    };
                    runtime.set_runtime_recovery_identity(id, Some(expected_identity.clone()));
                    prop_assert!(runtime.runtime_recovery_matches(id, &expected_identity));
                    let stale_identity = AvailabilityRuntimeIdentity {
                        configuration_revision: Some(prev_gen),
                        attempt_generation: prev_gen,
                        service_runtimes: BTreeMap::new(),
                    };
                    prop_assert!(!runtime.runtime_recovery_matches(id, &stale_identity));

                    let key = ServiceKey::new(id, format!("svc-{service_idx}"));
                    if flag {
                        runtime.suppress_service_stop(key.clone()).await;
                        suppressed.insert(key.clone());
                        prop_assert!(runtime.is_service_stop_suppressed(&key).await);
                    } else if service_idx == 0 {
                        runtime.clear_service_stop_suppressions(id).await;
                        suppressed.retain(|k| k.instance() != id);
                        prop_assert!(!runtime.is_service_stop_suppressed(&key).await);
                    } else {
                        runtime.clear_service_stop_suppression(&key).await;
                        suppressed.remove(&key);
                        prop_assert!(!runtime.is_service_stop_suppressed(&key).await);
                    }
                    let actual_for_instance = runtime
                        .suppressions_for_instance(id)
                        .await
                        .into_iter()
                        .collect::<HashSet<_>>();
                    let expected_for_instance = suppressed
                        .iter()
                        .filter(|k| k.instance() == id)
                        .cloned()
                        .collect::<HashSet<_>>();
                    prop_assert_eq!(actual_for_instance, expected_for_instance);
                }

                drop(guards);
                for n in 1u128..=4 {
                    prop_assert!(!runtime.is_pending_initial(test_instance_id(n)));
                }
                Ok(())
            })?;
        }
    }
}
