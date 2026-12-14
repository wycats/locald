mod declarations;
mod leases;

use super::types::{
    ACQUISITION_ATTEMPT_TTL, AcquisitionAttemptHandle, AttemptState, AuthorityToken,
    BeginAcquisitionAttempt, BeginCandidatePreparation, BeginRebind, BeginRebindCandidate,
    CandidatePreparationFence, DaemonEpoch, DeclarationAuthority, EndpointDecision, HealthFence,
    HealthProbePermit, LEASE_TTL, LeaseGrant, LeaseHandle, LeaseSchedule, ListenerIdentity,
    ObservedEndpointHealth, OperationCancellationController, OperationPermit, PREPARATION_TTL,
    PublicationClockError, PublicationEffects, PublicationInstant, PublicationOutcome,
    PublicationProjection, PublicationRegistryError, PublishedRouteSelection,
    PublisherPreparationDeadline, PublisherPrincipal, REBIND_ATTEMPT_TTL, RENEW_AFTER,
    ReadinessWaitFence, RebindAttemptHandle, RebindFence, RetainedListenerCapability,
    SharedPublicationClock, TerminalAttemptFailure, TrafficScope, TrafficScopeKind, WAIT_READY_TTL,
};
use locald_core::ipc::PublicationState;
use locald_core::{ProjectInstanceId, PublishedServiceDeclaration, SemanticOrigin, ServiceKey};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

#[derive(Debug)]
pub(super) struct AcquisitionAttempt {
    pub(super) handle: AcquisitionAttemptHandle,
    pub(super) principal: PublisherPrincipal,
    pub(super) origin: SemanticOrigin,
    pub(super) configuration_revision: u64,
    pub(super) deadline: PublicationInstant,
}

#[derive(Debug)]
pub(super) struct AcquisitionReplay {
    pub(super) handle: AcquisitionAttemptHandle,
    pub(super) listener: ListenerIdentity,
    pub(super) acknowledged_origin: SemanticOrigin,
}

#[derive(Debug)]
pub(super) struct RebindRequest {
    pub(super) fence: RebindFence,
}

#[derive(Debug)]
pub(super) enum RebindPhase {
    Pending,
    InFlight {
        request: RebindRequest,
        cancellation: OperationCancellationController,
    },
    TerminalFailure {
        request: RebindRequest,
        failure: TerminalAttemptFailure,
    },
    TerminalSuccess {
        request: RebindRequest,
        installed_binding_revision: u64,
    },
}

#[derive(Debug)]
pub(super) struct RebindAttempt {
    pub(super) handle: RebindAttemptHandle,
    pub(super) principal: PublisherPrincipal,
    pub(super) expected_binding_revision: u64,
    pub(super) deadline: PublicationInstant,
    pub(super) phase: RebindPhase,
}

impl RebindAttempt {
    pub(super) fn state(&self) -> AttemptState {
        match self.phase {
            RebindPhase::Pending => AttemptState::Pending,
            RebindPhase::InFlight { .. } => AttemptState::InFlight,
            RebindPhase::TerminalFailure { .. } | RebindPhase::TerminalSuccess { .. } => {
                AttemptState::Terminal
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct LiveLease {
    pub(super) handle: LeaseHandle,
    pub(super) principal: PublisherPrincipal,
    pub(super) binding_revision: u64,
    pub(super) renewal_revision: u64,
    pub(super) renew_at: PublicationInstant,
    pub(super) deadline: PublicationInstant,
    pub(super) capability: RetainedListenerCapability,
    pub(super) acknowledged_origin: SemanticOrigin,
    pub(super) acquisition_replay: AcquisitionReplay,
    pub(super) rebind: Option<RebindAttempt>,
    pub(super) health_policy_revision: u64,
    pub(super) health: ObservedEndpointHealth,
    pub(super) traffic_scope: TrafficScope,
    pub(super) probe_in_flight: bool,
}

#[derive(Debug)]
pub(super) enum SlotState {
    Vacant,
    Attempt(Box<AcquisitionAttempt>),
    Live(Box<LiveLease>),
}

#[derive(Debug)]
pub(super) struct PublicationSlot {
    pub(super) declaration: DeclarationAuthority,
    pub(super) paused: bool,
    /// Monotonic fence for exact readiness waits. Resume clears current policy
    /// but never erases the fact that a wait crossed a pause transition.
    pub(super) pause_generation: u64,
    pub(super) missing: bool,
    pub(super) last_generation: u64,
    pub(super) state: SlotState,
}

#[derive(Debug)]
pub(super) struct CandidatePreparation {
    pub(super) fence: CandidatePreparationFence,
    pub(super) cancellation: OperationCancellationController,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InstanceConfigurationState {
    Active(u64),
    Retired(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeclarationAdmission {
    Ordinary,
    AdmittedReregistration,
}

/// Pure, synchronous, constant-space publication authority registry.
pub(super) struct PublicationRegistry {
    pub(super) clock: SharedPublicationClock,
    pub(super) epoch: DaemonEpoch,
    pub(super) last_now: Option<PublicationInstant>,
    pub(super) configuration_states: BTreeMap<ProjectInstanceId, InstanceConfigurationState>,
    /// Current project-level route policy, retained across declaration changes.
    pub(super) paused_instances: BTreeSet<ProjectInstanceId>,
    /// Current project-instance presence policy, retained across declarations.
    pub(super) missing_instances: BTreeSet<ProjectInstanceId>,
    /// Startup verification is independent of user Pause and catalog presence.
    pub(super) verification_pending_instances: BTreeSet<ProjectInstanceId>,
    /// Every authoritative policy publication fences an earlier hydration read.
    pub(super) policy_revisions: BTreeMap<ProjectInstanceId, u64>,
    pub(super) candidate_preparations: BTreeMap<ServiceKey, CandidatePreparation>,
    pub(super) slots: BTreeMap<ServiceKey, PublicationSlot>,
}

impl fmt::Debug for PublicationRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublicationRegistry")
            .field("epoch", &"<redacted>")
            .field("slot_count", &self.slots.len())
            .finish_non_exhaustive()
    }
}

impl PublicationRegistry {
    pub(super) fn new(clock: SharedPublicationClock) -> Self {
        Self {
            clock,
            epoch: DaemonEpoch::random(),
            last_now: None,
            configuration_states: BTreeMap::new(),
            paused_instances: BTreeSet::new(),
            missing_instances: BTreeSet::new(),
            verification_pending_instances: BTreeSet::new(),
            policy_revisions: BTreeMap::new(),
            candidate_preparations: BTreeMap::new(),
            slots: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn with_epoch(clock: SharedPublicationClock, epoch: DaemonEpoch) -> Self {
        Self {
            clock,
            epoch,
            last_now: None,
            configuration_states: BTreeMap::new(),
            paused_instances: BTreeSet::new(),
            missing_instances: BTreeSet::new(),
            verification_pending_instances: BTreeSet::new(),
            policy_revisions: BTreeMap::new(),
            candidate_preparations: BTreeMap::new(),
            slots: BTreeMap::new(),
        }
    }

    pub(super) fn epoch(&self) -> DaemonEpoch {
        self.epoch.clone()
    }

    #[cfg(test)]
    pub(super) fn declared_len(&self) -> usize {
        self.slots.len()
    }

    pub(super) fn slot_projection(
        verification_pending: bool,
        slot: &PublicationSlot,
    ) -> PublicationProjection {
        PublicationProjection {
            state: if verification_pending {
                PublicationState::WaitingForPublisher
            } else if slot.missing {
                PublicationState::InstanceMissing
            } else if slot.paused {
                PublicationState::RoutePaused
            } else {
                match &slot.state {
                    SlotState::Live(lease) => match lease.health {
                        ObservedEndpointHealth::Checking => PublicationState::CheckingEndpoint,
                        ObservedEndpointHealth::Unhealthy => PublicationState::EndpointUnhealthy,
                        ObservedEndpointHealth::Healthy
                            if lease.traffic_scope.kind == TrafficScopeKind::Routable =>
                        {
                            PublicationState::Ready
                        }
                        ObservedEndpointHealth::Healthy => PublicationState::CheckingEndpoint,
                    },
                    SlotState::Vacant | SlotState::Attempt(_) => {
                        PublicationState::WaitingForPublisher
                    }
                }
            },
            origin: slot.declaration.0.origin.clone(),
            health_policy: slot.declaration.0.health_policy.clone(),
        }
    }

    pub(super) fn slot_route(
        verification_pending: bool,
        slot: &PublicationSlot,
    ) -> Option<PublishedRouteSelection> {
        if verification_pending || slot.paused || slot.missing {
            return None;
        }
        let SlotState::Live(lease) = &slot.state else {
            return None;
        };
        if lease.health != ObservedEndpointHealth::Healthy
            || lease.traffic_scope.kind != TrafficScopeKind::Routable
            || lease.traffic_scope.observer.is_cancelled()
            || lease.acknowledged_origin != slot.declaration.0.origin
        {
            return None;
        }
        let port = lease.capability.loopback_port()?;
        Some(PublishedRouteSelection {
            port,
            binding_revision: lease.binding_revision,
            traffic_scope_revision: lease.traffic_scope.revision,
            semantic_origin: lease.acknowledged_origin.clone(),
            cancellation: lease.traffic_scope.observer.clone(),
            capability_guard: lease.capability.clone_guard(),
        })
    }

    pub(super) fn slot_next_deadline(slot: &PublicationSlot) -> Option<PublicationInstant> {
        match &slot.state {
            SlotState::Vacant => None,
            SlotState::Attempt(attempt) => Some(attempt.deadline),
            SlotState::Live(lease) => Some(
                lease
                    .rebind
                    .as_ref()
                    .map_or(lease.deadline, |rebind| lease.deadline.min(rebind.deadline)),
            ),
        }
    }

    pub(super) fn projection(&self, key: &ServiceKey) -> Option<PublicationProjection> {
        let verification_pending = self
            .verification_pending_instances
            .contains(&key.instance());
        self.slots
            .get(key)
            .map(|slot| Self::slot_projection(verification_pending, slot))
    }

    /// Evaluate one endpoint's public projection, optional revocable route, and
    /// next relevant deadline against a single clock observation.
    pub(in crate::publication) fn evaluate_endpoint(
        &mut self,
        key: &ServiceKey,
        include_route: bool,
    ) -> PublicationOutcome<Option<EndpointDecision>> {
        let (now, mut effects) = match self.begin_transition_except(key) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let verification_pending = self
            .verification_pending_instances
            .contains(&key.instance());
        let Some(slot) = self.slots.get_mut(key) else {
            return PublicationOutcome::ok(None, effects);
        };
        match &slot.state {
            SlotState::Attempt(attempt) if attempt.deadline <= now => {
                Self::retire_slot_state(key, slot, &mut effects);
            }
            SlotState::Live(lease) if lease.deadline <= now => {
                Self::retire_slot_state(key, slot, &mut effects);
            }
            SlotState::Live(_) => {
                if let SlotState::Live(lease) = &mut slot.state
                    && lease
                        .rebind
                        .as_ref()
                        .is_some_and(|rebind| rebind.deadline <= now)
                {
                    Self::clear_rebind(lease);
                }
            }
            SlotState::Vacant | SlotState::Attempt(_) => {}
        }
        let projection = Self::slot_projection(verification_pending, slot);
        let route = if include_route && projection.state == PublicationState::Ready {
            Self::slot_route(verification_pending, slot)
        } else {
            None
        };
        let next_deadline = Self::slot_next_deadline(slot);
        PublicationOutcome::ok(
            Some(EndpointDecision {
                projection,
                route,
                next_deadline,
            }),
            effects,
        )
    }

    pub(super) fn acquisition_handle_for_wire(
        &self,
        wire: &locald_publisher_protocol::AcquisitionAttemptHandle,
    ) -> Option<AcquisitionAttemptHandle> {
        self.slots.values().find_map(|slot| match &slot.state {
            SlotState::Attempt(attempt) if attempt.handle.wire() == *wire => {
                Some(attempt.handle.clone())
            }
            SlotState::Live(lease) if lease.acquisition_replay.handle.wire() == *wire => {
                Some(lease.acquisition_replay.handle.clone())
            }
            SlotState::Vacant | SlotState::Attempt(_) | SlotState::Live(_) => None,
        })
    }

    pub(super) fn rebind_handle_for_wire(
        &self,
        wire: &locald_publisher_protocol::RebindAttemptHandle,
    ) -> Option<RebindAttemptHandle> {
        self.slots.values().find_map(|slot| match &slot.state {
            SlotState::Live(lease) => lease
                .rebind
                .as_ref()
                .filter(|attempt| attempt.handle.wire() == *wire)
                .map(|attempt| attempt.handle.clone()),
            SlotState::Vacant | SlotState::Attempt(_) => None,
        })
    }

    pub(super) fn lease_handle_for_wire(
        &self,
        wire: &locald_publisher_protocol::LeaseHandle,
    ) -> Option<LeaseHandle> {
        self.slots.values().find_map(|slot| match &slot.state {
            SlotState::Live(lease) if lease.handle.wire() == *wire => Some(lease.handle.clone()),
            SlotState::Vacant | SlotState::Attempt(_) | SlotState::Live(_) => None,
        })
    }

    /// Read one public projection after enforcing all elapsed authority.
    pub(super) fn snapshot(
        &mut self,
        key: &ServiceKey,
    ) -> PublicationOutcome<Option<PublicationProjection>> {
        let PublicationOutcome { result, effects } = self.evaluate_endpoint(key, false);
        PublicationOutcome {
            result: result.map(|decision| decision.map(|decision| decision.projection)),
            effects,
        }
    }

    pub(super) fn set_verification_pending(
        &mut self,
        instance: ProjectInstanceId,
    ) -> PublicationOutcome<()> {
        let (_, mut effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        self.verification_pending_instances.insert(instance);
        self.retire_candidate_preparations(
            |key, _| key.instance() == instance,
            &mut effects.retired_preparations,
        );
        for (key, slot) in &mut self.slots {
            if key.instance() == instance {
                Self::retire_slot_state(key, slot, &mut effects);
                effects.projection_changed.insert(key.clone());
            }
        }
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn set_paused(
        &mut self,
        instance: ProjectInstanceId,
        paused: bool,
    ) -> PublicationOutcome<()> {
        let (_, mut effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(policy_revision) = self
            .policy_revisions
            .get(&instance)
            .copied()
            .unwrap_or_default()
            .checked_add(1)
        else {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        };
        if paused
            && self.slots.iter().any(|(key, slot)| {
                key.instance() == instance && !slot.paused && slot.pause_generation == u64::MAX
            })
        {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        }
        if self.slots.iter().any(|(key, slot)| {
            key.instance() == instance
                && slot.paused != paused
                && matches!(&slot.state, SlotState::Live(lease) if lease.traffic_scope.revision == u64::MAX)
        }) {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        }
        self.policy_revisions.insert(instance, policy_revision);
        if paused {
            self.paused_instances.insert(instance);
        } else {
            self.paused_instances.remove(&instance);
        }
        for (key, slot) in &mut self.slots {
            if key.instance() != instance || slot.paused == paused {
                continue;
            }
            if paused {
                slot.pause_generation = slot
                    .pause_generation
                    .checked_add(1)
                    .expect("pause generation was preflighted");
            }
            slot.paused = paused;
            if let SlotState::Live(lease) = &mut slot.state {
                Self::retire_nonreplayable_rebind(lease);
                if let Err(error) = Self::replace_traffic_scope(lease, TrafficScopeKind::ProbeOnly)
                {
                    return PublicationOutcome::err(error, effects);
                }
                lease.health = ObservedEndpointHealth::Checking;
                lease.probe_in_flight = false;
                effects.probe_required.insert(key.clone());
            }
            effects.projection_changed.insert(key.clone());
        }
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn set_missing(
        &mut self,
        instance: ProjectInstanceId,
        missing: bool,
    ) -> PublicationOutcome<()> {
        let (_, mut effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if missing {
            self.missing_instances.insert(instance);
            self.retire_candidate_preparations(
                |key, _| key.instance() == instance,
                &mut effects.retired_preparations,
            );
        } else {
            self.missing_instances.remove(&instance);
        }
        for (key, slot) in &mut self.slots {
            if key.instance() != instance || slot.missing == missing {
                continue;
            }
            if missing {
                Self::retire_slot_state(key, slot, &mut effects);
            }
            slot.missing = missing;
            effects.projection_changed.insert(key.clone());
        }
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn retire_instance(
        &mut self,
        instance: ProjectInstanceId,
    ) -> PublicationOutcome<()> {
        let (_, mut effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        self.paused_instances.remove(&instance);
        self.missing_instances.remove(&instance);
        let high_water_revision = match self.configuration_states.get(&instance).copied() {
            Some(
                InstanceConfigurationState::Active(revision)
                | InstanceConfigurationState::Retired(revision),
            ) => revision,
            None => 0,
        };
        self.configuration_states.insert(
            instance,
            InstanceConfigurationState::Retired(high_water_revision),
        );
        self.retire_candidate_preparations(
            |key, _| key.instance() == instance,
            &mut effects.retired_preparations,
        );
        let keys = self
            .slots
            .keys()
            .filter(|key| key.instance() == instance)
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            if let Some(mut slot) = self.slots.remove(&key) {
                Self::retire_slot_state(&key, &mut slot, &mut effects);
                effects.projection_changed.insert(key);
            }
        }
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn wake_barrier(&mut self, trustworthy: bool) -> PublicationOutcome<()> {
        if !trustworthy {
            let effects = self.retire_all_authority();
            self.last_now = None;
            return PublicationOutcome::err(PublicationRegistryError::ClockUnavailable, effects);
        }
        let (_, mut effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if self.slots.values().any(
            |slot| matches!(&slot.state, SlotState::Live(lease) if lease.traffic_scope.revision == u64::MAX),
        ) {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        }
        self.retire_candidate_preparations(|_, _| true, &mut effects.retired_preparations);
        for (key, slot) in &mut self.slots {
            match &mut slot.state {
                SlotState::Live(lease) => {
                    Self::retire_nonreplayable_rebind(lease);
                    if let Err(error) =
                        Self::replace_traffic_scope(lease, TrafficScopeKind::ProbeOnly)
                    {
                        return PublicationOutcome::err(error, effects);
                    }
                    lease.health = ObservedEndpointHealth::Checking;
                    lease.probe_in_flight = false;
                    effects.probe_required.insert(key.clone());
                }
                SlotState::Vacant | SlotState::Attempt(_) => {}
            }
        }
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn shutdown(&mut self) -> PublicationEffects {
        self.retire_all_authority()
    }

    pub(super) fn next_deadline(&mut self) -> PublicationOutcome<Option<Duration>> {
        let now = match self.observe_now() {
            Ok(now) => now,
            Err(failure) => {
                let (error, effects) = *failure;
                return PublicationOutcome::err(error, effects);
            }
        };
        let deadline = self
            .slots
            .values()
            .filter_map(|slot| match &slot.state {
                SlotState::Vacant => None,
                SlotState::Attempt(attempt) => Some(attempt.deadline),
                SlotState::Live(lease) => {
                    Some(lease.rebind.as_ref().map_or(lease.deadline, |attempt| {
                        lease.deadline.min(attempt.deadline)
                    }))
                }
            })
            .chain(
                self.candidate_preparations
                    .values()
                    .map(|preparation| preparation.fence.deadline),
            )
            .min();
        PublicationOutcome::ok(
            deadline.map(|deadline| deadline.duration_since(now).unwrap_or_default()),
            PublicationEffects::default(),
        )
    }

    pub(super) fn sweep_deadlines(&mut self) -> PublicationOutcome<()> {
        let (_, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        PublicationOutcome::ok((), effects)
    }

    #[cfg(test)]
    pub(super) fn timeout_candidate_preparation(
        &mut self,
        key: &ServiceKey,
    ) -> PublicationOutcome<bool> {
        let (_, mut effects) = match self.begin_transition_except(key) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(preparation) = self.candidate_preparations.remove(key) else {
            return PublicationOutcome::ok(false, effects);
        };
        preparation.cancellation.cancel();
        effects
            .timed_out_preparations
            .insert(preparation.fence.token);
        PublicationOutcome::ok(true, effects)
    }

    pub(super) fn lease_grant(lease: &LiveLease, now: PublicationInstant) -> LeaseGrant {
        let expires_in = lease.deadline.duration_since(now).unwrap_or_default();
        LeaseGrant {
            lease: lease.handle.clone(),
            binding_revision: lease.binding_revision,
            origin: lease.acknowledged_origin.clone(),
            schedule: LeaseSchedule {
                renew_after: lease
                    .renew_at
                    .duration_since(now)
                    .unwrap_or_default()
                    .min(expires_in),
                expires_in,
            },
        }
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn begin_transition<T>(
        &mut self,
    ) -> Result<(PublicationInstant, PublicationEffects), PublicationOutcome<T>> {
        self.begin_transition_inner(None)
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn begin_transition_except<T>(
        &mut self,
        excluded: &ServiceKey,
    ) -> Result<(PublicationInstant, PublicationEffects), PublicationOutcome<T>> {
        self.begin_transition_inner(Some(excluded))
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn begin_transition_inner<T>(
        &mut self,
        excluded: Option<&ServiceKey>,
    ) -> Result<(PublicationInstant, PublicationEffects), PublicationOutcome<T>> {
        match self.observe_now() {
            Ok(now) => Ok((now, self.expire_elapsed(now, excluded))),
            Err(failure) => {
                let (error, effects) = *failure;
                Err(PublicationOutcome::err(error, effects))
            }
        }
    }

    pub(super) fn observe_now(
        &mut self,
    ) -> Result<PublicationInstant, Box<(PublicationRegistryError, PublicationEffects)>> {
        let now = match self.clock.now() {
            Ok(now) => now,
            Err(PublicationClockError::Unavailable) => {
                let effects = self.retire_all_authority();
                self.last_now = None;
                return Err(Box::new((
                    PublicationRegistryError::ClockUnavailable,
                    effects,
                )));
            }
        };
        if self.last_now.is_some_and(|last| now < last) {
            let effects = self.retire_all_authority();
            self.last_now = Some(now);
            return Err(Box::new((
                PublicationRegistryError::ClockRegressed,
                effects,
            )));
        }
        self.last_now = Some(now);
        Ok(now)
    }

    pub(super) fn expire_elapsed(
        &mut self,
        now: PublicationInstant,
        excluded: Option<&ServiceKey>,
    ) -> PublicationEffects {
        let mut effects = PublicationEffects::default();
        self.retire_candidate_preparations(
            |key, preparation| excluded != Some(key) && preparation.fence.deadline <= now,
            &mut effects.timed_out_preparations,
        );
        for (key, slot) in &mut self.slots {
            if excluded == Some(key) {
                continue;
            }
            let elapsed = match &slot.state {
                SlotState::Attempt(attempt) => attempt.deadline <= now,
                SlotState::Live(lease) => lease.deadline <= now,
                SlotState::Vacant => false,
            };
            if elapsed {
                Self::retire_slot_state(key, slot, &mut effects);
            } else if let SlotState::Live(lease) = &mut slot.state {
                if lease
                    .rebind
                    .as_ref()
                    .is_some_and(|attempt| attempt.deadline <= now)
                {
                    Self::clear_rebind(lease);
                }
            }
        }
        effects
    }

    pub(super) fn retire_slot_state(
        key: &ServiceKey,
        slot: &mut PublicationSlot,
        effects: &mut PublicationEffects,
    ) {
        let previous = std::mem::replace(&mut slot.state, SlotState::Vacant);
        match previous {
            SlotState::Live(lease) => {
                let mut lease = *lease;
                lease.traffic_scope.cancel();
                Self::clear_rebind(&mut lease);
                effects.retired_capabilities.push(lease.capability);
                effects.projection_changed.insert(key.clone());
            }
            SlotState::Vacant | SlotState::Attempt(_) => {}
        }
    }

    pub(super) fn cancel_rebind_if_in_flight(attempt: &RebindAttempt) {
        if let RebindPhase::InFlight { cancellation, .. } = &attempt.phase {
            cancellation.cancel();
        }
    }

    pub(super) fn clear_rebind(lease: &mut LiveLease) {
        if let Some(attempt) = lease.rebind.take() {
            Self::cancel_rebind_if_in_flight(&attempt);
        }
    }

    pub(super) fn retire_nonreplayable_rebind(lease: &mut LiveLease) {
        let terminal_replay_is_current =
            lease
                .rebind
                .as_ref()
                .is_some_and(|attempt| match &attempt.phase {
                    RebindPhase::TerminalFailure { .. } => true,
                    RebindPhase::TerminalSuccess {
                        installed_binding_revision,
                        ..
                    } => *installed_binding_revision == lease.binding_revision,
                    RebindPhase::Pending | RebindPhase::InFlight { .. } => false,
                });
        if !terminal_replay_is_current {
            Self::clear_rebind(lease);
        }
    }

    pub(super) fn transfer_compatible_rebind_replay(
        lease: &mut LiveLease,
        configuration_revision: u64,
        health_equivalent: bool,
    ) {
        let Some(mut attempt) = lease.rebind.take() else {
            return;
        };
        let targets_current_binding = attempt.expected_binding_revision == lease.binding_revision;
        let preserve = match &mut attempt.phase {
            RebindPhase::TerminalSuccess {
                request,
                installed_binding_revision,
            } if *installed_binding_revision == lease.binding_revision => {
                request.fence.configuration_revision = configuration_revision;
                true
            }
            RebindPhase::TerminalFailure { request, .. }
                if health_equivalent && targets_current_binding =>
            {
                request.fence.configuration_revision = configuration_revision;
                true
            }
            RebindPhase::Pending
            | RebindPhase::InFlight { .. }
            | RebindPhase::TerminalFailure { .. }
            | RebindPhase::TerminalSuccess { .. } => false,
        };
        if preserve {
            lease.rebind = Some(attempt);
        } else {
            Self::cancel_rebind_if_in_flight(&attempt);
        }
    }

    pub(super) fn replace_traffic_scope(
        lease: &mut LiveLease,
        kind: TrafficScopeKind,
    ) -> Result<(), PublicationRegistryError> {
        let revision = lease
            .traffic_scope
            .revision
            .checked_add(1)
            .ok_or(PublicationRegistryError::GenerationOverflow)?;
        lease.traffic_scope.cancel();
        lease.traffic_scope = TrafficScope::new(revision, kind);
        Ok(())
    }

    pub(super) fn retire_all_authority(&mut self) -> PublicationEffects {
        let mut effects = PublicationEffects::default();
        self.retire_candidate_preparations(|_, _| true, &mut effects.retired_preparations);
        for (key, slot) in &mut self.slots {
            Self::retire_slot_state(key, slot, &mut effects);
        }
        effects
    }
}
