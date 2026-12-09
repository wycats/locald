use super::types::{
    ACQUISITION_ATTEMPT_TTL, AcquisitionAttemptHandle, AttemptState, AuthorityToken,
    BeginAcquisitionAttempt, BeginCandidatePreparation, BeginRebind, BeginRebindCandidate,
    CandidatePreparationFence, DaemonEpoch, DeclarationAuthority, HealthFence, HealthProbePermit,
    LEASE_TTL, LeaseGrant, LeaseHandle, LeaseSchedule, ListenerIdentity, ObservedEndpointHealth,
    OperationCancellationController, OperationPermit, PREPARATION_TTL, PublicationClockError,
    PublicationEffects, PublicationInstant, PublicationOutcome, PublicationProjection,
    PublicationRegistryError, PublishedRouteSelection, PublisherPreparationDeadline,
    PublisherPrincipal, REBIND_ATTEMPT_TTL, RENEW_AFTER, ReadinessWaitFence, RebindAttemptHandle,
    RebindFence, RetainedListenerCapability, SharedPublicationClock, TerminalAttemptFailure,
    TrafficScope, TrafficScopeKind, WAIT_READY_TTL,
};
use locald_core::ipc::PublicationState;
use locald_core::{ProjectInstanceId, PublishedServiceDeclaration, SemanticOrigin, ServiceKey};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
#[cfg(test)]
use std::sync::{Arc, atomic::AtomicBool};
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

    pub(super) fn projection(&self, key: &ServiceKey) -> Option<PublicationProjection> {
        self.slots.get(key).map(|slot| PublicationProjection {
            state: if self
                .verification_pending_instances
                .contains(&key.instance())
            {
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
        })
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
        let (_, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        PublicationOutcome::ok(self.projection(key), effects)
    }

    pub(super) fn reconcile_declarations(
        &mut self,
        instance: ProjectInstanceId,
        configuration_revision: u64,
        declarations: impl IntoIterator<Item = PublishedServiceDeclaration>,
    ) -> PublicationOutcome<()> {
        self.reconcile_declarations_with_admission(
            instance,
            configuration_revision,
            declarations,
            DeclarationAdmission::Ordinary,
        )
    }

    /// Registry half of the outer catalog transition that atomically admits
    /// this exact retired project instance and its complete declaration set.
    pub(super) fn reconcile_admitted_reregistration(
        &mut self,
        instance: ProjectInstanceId,
        configuration_revision: u64,
        declarations: impl IntoIterator<Item = PublishedServiceDeclaration>,
    ) -> PublicationOutcome<()> {
        self.reconcile_declarations_with_admission(
            instance,
            configuration_revision,
            declarations,
            DeclarationAdmission::AdmittedReregistration,
        )
    }

    pub(super) fn reconcile_declarations_with_admission(
        &mut self,
        instance: ProjectInstanceId,
        configuration_revision: u64,
        declarations: impl IntoIterator<Item = PublishedServiceDeclaration>,
        admission: DeclarationAdmission,
    ) -> PublicationOutcome<()> {
        let (_, mut effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let mut candidates = BTreeMap::new();
        for declaration in declarations.into_iter().map(DeclarationAuthority) {
            if declaration.0.project_instance_id != instance
                || declaration.0.configuration_revision != configuration_revision
                || configuration_revision == 0
            {
                return PublicationOutcome::err(
                    PublicationRegistryError::DeclarationConflict,
                    effects,
                );
            }
            let key = declaration.key();
            if candidates
                .insert(key, declaration.clone())
                .is_some_and(|existing| existing != declaration)
            {
                return PublicationOutcome::err(
                    PublicationRegistryError::DeclarationConflict,
                    effects,
                );
            }
        }

        let current_state = self.configuration_states.get(&instance).copied();
        let current_revision = match (current_state, admission) {
            (Some(InstanceConfigurationState::Active(current)), DeclarationAdmission::Ordinary) => {
                Some(current)
            }
            (
                Some(InstanceConfigurationState::Retired(current)),
                DeclarationAdmission::AdmittedReregistration,
            ) if configuration_revision > current => Some(current),
            (None, DeclarationAdmission::Ordinary) => None,
            (Some(InstanceConfigurationState::Retired(_)), DeclarationAdmission::Ordinary)
            | (
                Some(InstanceConfigurationState::Active(_)) | None,
                DeclarationAdmission::AdmittedReregistration,
            ) => {
                return PublicationOutcome::err(
                    PublicationRegistryError::DeclarationConflict,
                    effects,
                );
            }
            (
                Some(InstanceConfigurationState::Retired(_)),
                DeclarationAdmission::AdmittedReregistration,
            ) => {
                return PublicationOutcome::err(
                    PublicationRegistryError::DeclarationConflict,
                    effects,
                );
            }
        };
        if current_revision.is_some_and(|current| configuration_revision < current) {
            return PublicationOutcome::err(PublicationRegistryError::DeclarationConflict, effects);
        }
        if current_revision == Some(configuration_revision) {
            let current = self
                .slots
                .iter()
                .filter(|(key, _)| key.instance() == instance)
                .map(|(key, slot)| (key.clone(), slot.declaration.clone()))
                .collect::<BTreeMap<_, _>>();
            if current != candidates {
                return PublicationOutcome::err(
                    PublicationRegistryError::DeclarationConflict,
                    effects,
                );
            }
            // Reaffirming the current catalog is not a competing publication.
            // Another project's commit may do this while this instance has
            // reserved its next candidate outside the shared publication lock.
            // Only a changed generation below can supersede that candidate.
            return PublicationOutcome::ok((), effects);
        }
        let may_transfer_authority = admission == DeclarationAdmission::Ordinary
            && current_revision.and_then(|current| current.checked_add(1))
                == Some(configuration_revision);

        // Configuration convergence is one complete generation. Preflight
        // every compatible live transfer before retiring candidate authority,
        // removing declarations, or mutating an earlier service.
        let transfer_would_overflow = candidates.iter().any(|(key, candidate)| {
            let Some(slot) = self.slots.get(key) else {
                return false;
            };
            candidate != &slot.declaration
                && may_transfer_authority
                && slot.declaration.routing_equivalent(candidate)
                && !slot.declaration.health_equivalent(candidate)
                && matches!(
                    &slot.state,
                    SlotState::Live(lease)
                        if lease.health_policy_revision == u64::MAX
                            || lease.traffic_scope.revision == u64::MAX
                )
        });
        if transfer_would_overflow {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        }

        // A Begin operation may have reserved the exact validated candidate
        // before journaled hosts/catalog convergence. Preserve only that exact
        // declaration; every older or divergent candidate loses authority.
        self.retain_exact_candidate_preparations(instance, &candidates, &mut effects);

        let removed = self
            .slots
            .keys()
            .filter(|key| key.instance() == instance && !candidates.contains_key(*key))
            .cloned()
            .collect::<Vec<_>>();
        for key in removed {
            if let Some(mut slot) = self.slots.remove(&key) {
                Self::retire_slot_state(&key, &mut slot, &mut effects);
                effects.projection_changed.insert(key);
            }
        }

        for (key, candidate) in candidates {
            let Some(slot) = self.slots.get_mut(&key) else {
                self.slots.insert(
                    key.clone(),
                    PublicationSlot {
                        declaration: candidate,
                        paused: self.paused_instances.contains(&instance),
                        pause_generation: 0,
                        missing: self.missing_instances.contains(&instance),
                        last_generation: 0,
                        state: SlotState::Vacant,
                    },
                );
                effects.projection_changed.insert(key);
                continue;
            };

            if candidate == slot.declaration {
                continue;
            }

            let routing_equivalent = slot.declaration.routing_equivalent(&candidate);
            let health_equivalent = slot.declaration.health_equivalent(&candidate);
            match &mut slot.state {
                SlotState::Live(lease) if may_transfer_authority && routing_equivalent => {
                    Self::transfer_compatible_rebind_replay(
                        lease,
                        candidate.0.configuration_revision,
                        health_equivalent,
                    );
                    if !health_equivalent {
                        lease.health_policy_revision += 1;
                        Self::replace_traffic_scope(lease, TrafficScopeKind::ProbeOnly)
                            .expect("complete configuration transfer was preflighted");
                        lease.health = ObservedEndpointHealth::Checking;
                        lease.probe_in_flight = false;
                        effects.probe_required.insert(key.clone());
                    }
                }
                SlotState::Vacant if may_transfer_authority && routing_equivalent => {}
                SlotState::Vacant | SlotState::Attempt(_) | SlotState::Live(_) => {
                    Self::retire_slot_state(&key, slot, &mut effects);
                }
            }
            slot.declaration = candidate;
            effects.projection_changed.insert(key);
        }

        self.configuration_states.insert(
            instance,
            InstanceConfigurationState::Active(configuration_revision),
        );

        PublicationOutcome::ok((), effects)
    }

    pub(super) fn begin_candidate_preparation(
        &mut self,
        admission_deadline: &PublisherPreparationDeadline,
        declaration: PublishedServiceDeclaration,
        principal: PublisherPrincipal,
        replacement: Option<locald_publisher_protocol::AcquisitionAttemptHandle>,
    ) -> PublicationOutcome<BeginCandidatePreparation> {
        let (now, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if admission_deadline.epoch != self.epoch {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        if admission_deadline.is_forced_expired() || admission_deadline.deadline <= now {
            return PublicationOutcome::err(PublicationRegistryError::AttemptExpired, effects);
        }
        let declaration = DeclarationAuthority(declaration);
        let key = declaration.key();
        if self
            .verification_pending_instances
            .contains(&key.instance())
        {
            return PublicationOutcome::err(
                PublicationRegistryError::InstanceVerificationPending,
                effects,
            );
        }
        if declaration.0.configuration_revision == 0 {
            return PublicationOutcome::err(PublicationRegistryError::DeclarationConflict, effects);
        }
        if let Some(current) = self.candidate_preparations.get(&key) {
            if current.fence.principal == principal
                && current.fence.declaration == declaration
                && current.fence.replacement == replacement
            {
                return PublicationOutcome::ok(
                    BeginCandidatePreparation::Joined(current.fence.clone()),
                    effects,
                );
            }
            return PublicationOutcome::err(
                PublicationRegistryError::AcquisitionInProgress,
                effects,
            );
        }
        if let Some(replacement) = &replacement {
            let Some(current) = self.acquisition_handle_for_wire(replacement) else {
                return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
            };
            if current.service != key {
                return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
            }
        }
        if let Some(slot) = self
            .slots
            .get(&key)
            .filter(|slot| slot.declaration == declaration)
        {
            match &slot.state {
                SlotState::Attempt(attempt) if attempt.principal != principal => {
                    return PublicationOutcome::err(
                        PublicationRegistryError::AcquisitionInProgress,
                        effects,
                    );
                }
                SlotState::Live(_) => {
                    return PublicationOutcome::err(
                        PublicationRegistryError::AlreadyPublished,
                        effects,
                    );
                }
                SlotState::Vacant | SlotState::Attempt(_) => {}
            }
        }
        let fence = CandidatePreparationFence {
            epoch: self.epoch.clone(),
            service: key.clone(),
            token: AuthorityToken::random(),
            principal,
            declaration,
            replacement,
            deadline: admission_deadline.deadline,
        };
        let (cancellation, cancellation_observer) = OperationCancellationController::pair();
        self.candidate_preparations.insert(
            key,
            CandidatePreparation {
                fence: fence.clone(),
                cancellation,
            },
        );
        PublicationOutcome::ok(
            BeginCandidatePreparation::Started(OperationPermit {
                fence,
                cancellation: cancellation_observer,
            }),
            effects,
        )
    }

    pub(super) fn begin_candidate_preparation_deadline(
        &mut self,
    ) -> PublicationOutcome<PublisherPreparationDeadline> {
        let (now, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let deadline = match now.checked_add(PREPARATION_TTL) {
            Ok(deadline) => deadline,
            Err(error) => return PublicationOutcome::err(error, effects),
        };
        PublicationOutcome::ok(
            PublisherPreparationDeadline {
                epoch: self.epoch.clone(),
                deadline,
                #[cfg(test)]
                forced_expired: Arc::new(AtomicBool::new(false)),
            },
            effects,
        )
    }

    pub(super) fn candidate_preparation_deadline_remaining(
        &mut self,
        deadline: &PublisherPreparationDeadline,
    ) -> PublicationOutcome<Duration> {
        let (now, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if deadline.epoch != self.epoch {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        if deadline.is_forced_expired() {
            return PublicationOutcome::err(PublicationRegistryError::AttemptExpired, effects);
        }
        let Some(remaining) = deadline.deadline.duration_since(now) else {
            return PublicationOutcome::err(PublicationRegistryError::AttemptExpired, effects);
        };
        if remaining.is_zero() {
            return PublicationOutcome::err(PublicationRegistryError::AttemptExpired, effects);
        }
        PublicationOutcome::ok(remaining, effects)
    }

    pub(super) fn take_candidate_preparation(
        &mut self,
        fence: &CandidatePreparationFence,
    ) -> PublicationOutcome<()> {
        let (now, mut effects) = match self.begin_transition_except(&fence.service) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(current) = self.candidate_preparations.get(&fence.service) else {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        };
        if current.fence.deadline <= now {
            let current = self
                .candidate_preparations
                .remove(&fence.service)
                .expect("candidate preparation exists");
            current.cancellation.cancel();
            effects.timed_out_preparations.insert(current.fence.token);
            return PublicationOutcome::err(PublicationRegistryError::AttemptExpired, effects);
        }
        let declaration_is_current = self
            .slots
            .get(&fence.service)
            .is_some_and(|slot| !slot.missing && slot.declaration == fence.declaration);
        let revision_is_current = matches!(
            self.configuration_states.get(&fence.service.instance()),
            Some(InstanceConfigurationState::Active(revision))
                if *revision == fence.declaration.0.configuration_revision
        );
        if current.fence != *fence || !declaration_is_current || !revision_is_current {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        self.candidate_preparations.remove(&fence.service);
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn fail_candidate_preparation(
        &mut self,
        fence: &CandidatePreparationFence,
    ) -> PublicationOutcome<()> {
        let (_, effects) = match self.begin_transition_except(&fence.service) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(current) = self.candidate_preparations.get(&fence.service) else {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        };
        if current.fence != *fence {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        self.candidate_preparations.remove(&fence.service);
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn retain_exact_candidate_preparations(
        &mut self,
        instance: ProjectInstanceId,
        declarations: &BTreeMap<ServiceKey, DeclarationAuthority>,
        effects: &mut PublicationEffects,
    ) {
        let retired = self
            .candidate_preparations
            .iter()
            .filter(|(key, preparation)| {
                key.instance() == instance
                    && declarations.get(*key) != Some(&preparation.fence.declaration)
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in retired {
            if let Some(preparation) = self.candidate_preparations.remove(&key) {
                preparation.cancellation.cancel();
                effects.retired_preparations.insert(preparation.fence.token);
            }
        }
    }

    pub(super) fn begin_acquisition_attempt(
        &mut self,
        key: &ServiceKey,
        principal: PublisherPrincipal,
    ) -> PublicationOutcome<BeginAcquisitionAttempt> {
        let (now, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if self
            .verification_pending_instances
            .contains(&key.instance())
        {
            return PublicationOutcome::err(
                PublicationRegistryError::InstanceVerificationPending,
                effects,
            );
        }
        let Some(slot) = self.slots.get_mut(key) else {
            return PublicationOutcome::err(PublicationRegistryError::ServiceNotDeclared, effects);
        };
        if slot.missing {
            return PublicationOutcome::err(PublicationRegistryError::InstanceMissing, effects);
        }
        let result = match &slot.state {
            SlotState::Vacant => {
                let Some(generation) = slot.last_generation.checked_add(1) else {
                    return PublicationOutcome::err(
                        PublicationRegistryError::GenerationOverflow,
                        effects,
                    );
                };
                let deadline = match now.checked_add(ACQUISITION_ATTEMPT_TTL) {
                    Ok(deadline) => deadline,
                    Err(error) => return PublicationOutcome::err(error, effects),
                };
                let handle = AcquisitionAttemptHandle {
                    epoch: self.epoch.clone(),
                    service: key.clone(),
                    generation,
                    token: AuthorityToken::random(),
                };
                let origin = slot.declaration.0.origin.clone();
                slot.last_generation = generation;
                slot.state = SlotState::Attempt(Box::new(AcquisitionAttempt {
                    handle: handle.clone(),
                    principal,
                    origin: origin.clone(),
                    configuration_revision: slot.declaration.0.configuration_revision,
                    deadline,
                }));
                BeginAcquisitionAttempt::Started {
                    handle,
                    origin,
                    expires_in: ACQUISITION_ATTEMPT_TTL,
                }
            }
            SlotState::Attempt(attempt) if attempt.principal == principal => {
                BeginAcquisitionAttempt::Existing {
                    handle: attempt.handle.clone(),
                    origin: attempt.origin.clone(),
                    expires_in: attempt.deadline.duration_since(now).unwrap_or_default(),
                }
            }
            SlotState::Attempt(_) => {
                return PublicationOutcome::err(
                    PublicationRegistryError::AcquisitionInProgress,
                    effects,
                );
            }
            SlotState::Live(_) => {
                return PublicationOutcome::err(
                    PublicationRegistryError::AlreadyPublished,
                    effects,
                );
            }
        };
        PublicationOutcome::ok(result, effects)
    }

    pub(super) fn acquire(
        &mut self,
        handle: &AcquisitionAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> PublicationOutcome<LeaseGrant> {
        let (now, mut effects) = match self.begin_transition_except(&handle.service) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if handle.epoch != self.epoch {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        let Some(slot) = self.slots.get_mut(&handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        };
        if slot.declaration.0.origin != *acknowledged_origin {
            return PublicationOutcome::err(PublicationRegistryError::OriginMismatch, effects);
        }

        if matches!(&slot.state, SlotState::Live(lease) if lease.deadline <= now) {
            Self::retire_slot_state(&handle.service, slot, &mut effects);
            return PublicationOutcome::err(PublicationRegistryError::AttemptExpired, effects);
        }

        let listener = capability.identity().clone();
        if let SlotState::Live(lease) = &slot.state {
            let replay = &lease.acquisition_replay;
            if replay.handle == *handle
                && lease.principal == *principal
                && replay.listener == listener
                && replay.acknowledged_origin == *acknowledged_origin
            {
                if lease.binding_revision != 1 {
                    return PublicationOutcome::err(
                        PublicationRegistryError::BindingReplaced,
                        effects,
                    );
                }
                return PublicationOutcome::ok(Self::lease_grant(lease, now), effects);
            }
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }

        let SlotState::Attempt(attempt) = &slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        };
        if attempt.deadline <= now {
            Self::retire_slot_state(&handle.service, slot, &mut effects);
            return PublicationOutcome::err(PublicationRegistryError::AttemptExpired, effects);
        }
        if attempt.handle != *handle || attempt.principal != *principal {
            return PublicationOutcome::err(PublicationRegistryError::AttemptMismatch, effects);
        }
        if slot.declaration.0.configuration_revision != attempt.configuration_revision {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        let deadline = match now.checked_add(LEASE_TTL) {
            Ok(deadline) => deadline,
            Err(error) => return PublicationOutcome::err(error, effects),
        };
        let renew_at = match now.checked_add(RENEW_AFTER) {
            Ok(renew_at) => renew_at,
            Err(error) => return PublicationOutcome::err(error, effects),
        };
        let lease_handle = LeaseHandle {
            epoch: self.epoch.clone(),
            service: handle.service.clone(),
            generation: handle.generation,
            token: AuthorityToken::random(),
        };
        let lease = LiveLease {
            handle: lease_handle,
            principal: principal.clone(),
            binding_revision: 1,
            renewal_revision: 0,
            renew_at,
            deadline,
            capability,
            acknowledged_origin: acknowledged_origin.clone(),
            acquisition_replay: AcquisitionReplay {
                handle: handle.clone(),
                listener,
                acknowledged_origin: acknowledged_origin.clone(),
            },
            rebind: None,
            health_policy_revision: 1,
            health: ObservedEndpointHealth::Checking,
            traffic_scope: TrafficScope::new(1, TrafficScopeKind::ProbeOnly),
            probe_in_flight: false,
        };
        let grant = Self::lease_grant(&lease, now);
        slot.state = SlotState::Live(Box::new(lease));
        effects.projection_changed.insert(handle.service.clone());
        effects.probe_required.insert(handle.service.clone());
        PublicationOutcome::ok(grant, effects)
    }

    pub(super) fn renew(
        &mut self,
        handle: &LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> PublicationOutcome<LeaseGrant> {
        let (now, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(slot) = self.slots.get_mut(&handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if lease.handle != *handle || lease.principal != *principal || lease.deadline <= now {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        let Some(renewal_revision) = lease.renewal_revision.checked_add(1) else {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        };
        let deadline = match now.checked_add(LEASE_TTL) {
            Ok(deadline) => deadline,
            Err(error) => return PublicationOutcome::err(error, effects),
        };
        let renew_at = match now.checked_add(RENEW_AFTER) {
            Ok(renew_at) => renew_at,
            Err(error) => return PublicationOutcome::err(error, effects),
        };
        lease.renewal_revision = renewal_revision;
        lease.renew_at = renew_at;
        lease.deadline = deadline;
        PublicationOutcome::ok(Self::lease_grant(lease, now), effects)
    }

    pub(super) fn release(
        &mut self,
        handle: &LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> PublicationOutcome<()> {
        let (_, mut effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(slot) = self.slots.get_mut(&handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if !matches!(&slot.state, SlotState::Live(lease) if lease.handle == *handle && lease.principal == *principal)
        {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        Self::retire_slot_state(&handle.service, slot, &mut effects);
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn begin_wait_ready(
        &mut self,
        handle: &LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: u64,
    ) -> PublicationOutcome<ReadinessWaitFence> {
        let (now, mut effects) = match self.begin_transition_except(&handle.service) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(slot) = self.slots.get_mut(&handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if matches!(&slot.state, SlotState::Live(lease) if lease.deadline <= now) {
            Self::retire_slot_state(&handle.service, slot, &mut effects);
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        let SlotState::Live(lease) = &slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if lease.handle != *handle || lease.principal != *principal {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        if lease.binding_revision != expected_binding_revision {
            return PublicationOutcome::err(PublicationRegistryError::BindingReplaced, effects);
        }
        match now.checked_add(WAIT_READY_TTL) {
            Ok(deadline) => PublicationOutcome::ok(
                ReadinessWaitFence {
                    deadline,
                    pause_generation: slot.pause_generation,
                    paused_at_capture: slot.paused,
                },
                effects,
            ),
            Err(error) => PublicationOutcome::err(error, effects),
        }
    }

    pub(super) fn wait_projection(
        &mut self,
        handle: &LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: u64,
        wait_fence: &ReadinessWaitFence,
    ) -> PublicationOutcome<(PublicationProjection, Duration)> {
        let (now, mut effects) = match self.begin_transition_except(&handle.service) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(slot) = self.slots.get_mut(&handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if matches!(&slot.state, SlotState::Live(lease) if lease.deadline <= now) {
            Self::retire_slot_state(&handle.service, slot, &mut effects);
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        let SlotState::Live(lease) = &slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if lease.handle != *handle || lease.principal != *principal {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        if lease.binding_revision != expected_binding_revision {
            return PublicationOutcome::err(PublicationRegistryError::BindingReplaced, effects);
        }
        let pause_generation_changed = slot.pause_generation != wait_fence.pause_generation;
        let pause_observed =
            wait_fence.paused_at_capture || slot.paused || pause_generation_changed;
        let wait_remaining = if pause_observed {
            Duration::ZERO
        } else {
            let Some(wait_remaining) = wait_fence.deadline.duration_since(now) else {
                return PublicationOutcome::err(
                    PublicationRegistryError::WaitDeadlineElapsed,
                    effects,
                );
            };
            if wait_remaining.is_zero() {
                return PublicationOutcome::err(
                    PublicationRegistryError::WaitDeadlineElapsed,
                    effects,
                );
            }
            wait_remaining
        };
        let projection = PublicationProjection {
            state: if slot.missing {
                PublicationState::InstanceMissing
            } else if pause_observed {
                PublicationState::RoutePaused
            } else {
                match lease.health {
                    ObservedEndpointHealth::Checking => PublicationState::CheckingEndpoint,
                    ObservedEndpointHealth::Unhealthy => PublicationState::EndpointUnhealthy,
                    ObservedEndpointHealth::Healthy
                        if lease.traffic_scope.kind == TrafficScopeKind::Routable =>
                    {
                        PublicationState::Ready
                    }
                    ObservedEndpointHealth::Healthy => PublicationState::CheckingEndpoint,
                }
            },
            origin: slot.declaration.0.origin.clone(),
            health_policy: slot.declaration.0.health_policy.clone(),
        };
        PublicationOutcome::ok((projection, wait_remaining), effects)
    }

    pub(super) fn begin_health_probe(
        &mut self,
        key: &ServiceKey,
    ) -> PublicationOutcome<Option<HealthProbePermit>> {
        let (now, mut effects) = match self.begin_transition_except(key) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(slot) = self.slots.get_mut(key) else {
            return PublicationOutcome::ok(None, effects);
        };
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::ok(None, effects);
        };
        if lease.deadline <= now {
            Self::retire_slot_state(key, slot, &mut effects);
            return PublicationOutcome::ok(None, effects);
        }
        if slot.missing || lease.probe_in_flight {
            return PublicationOutcome::ok(None, effects);
        }
        let Some(port) = lease.capability.loopback_port() else {
            return PublicationOutcome::ok(None, effects);
        };
        lease.probe_in_flight = true;
        PublicationOutcome::ok(
            Some(HealthProbePermit {
                fence: HealthFence {
                    lease: lease.handle.clone(),
                    binding_revision: lease.binding_revision,
                    traffic_scope_revision: lease.traffic_scope.revision,
                    health_policy_revision: lease.health_policy_revision,
                },
                port,
                origin: lease.acknowledged_origin.clone(),
                policy: slot.declaration.0.health_policy.clone(),
                cancellation: lease.traffic_scope.observer.clone(),
                capability_guard: lease.capability.clone_guard(),
            }),
            effects,
        )
    }

    pub(super) fn commit_health_result(
        &mut self,
        permit: &HealthProbePermit,
        healthy: bool,
    ) -> PublicationOutcome<bool> {
        let (now, mut effects) = match self.begin_transition_except(&permit.fence.lease.service) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let key = &permit.fence.lease.service;
        let Some(slot) = self.slots.get_mut(key) else {
            return PublicationOutcome::ok(false, effects);
        };
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::ok(false, effects);
        };
        let current = lease.handle == permit.fence.lease
            && lease.binding_revision == permit.fence.binding_revision
            && lease.traffic_scope.revision == permit.fence.traffic_scope_revision
            && lease.health_policy_revision == permit.fence.health_policy_revision
            && lease.deadline > now;
        if !current {
            return PublicationOutcome::ok(false, effects);
        }

        let replacement =
            if healthy && !slot.paused && lease.traffic_scope.kind == TrafficScopeKind::ProbeOnly {
                Some(TrafficScopeKind::Routable)
            } else if !healthy && lease.traffic_scope.kind == TrafficScopeKind::Routable {
                Some(TrafficScopeKind::ProbeOnly)
            } else {
                None
            };
        if replacement.is_some() && lease.traffic_scope.revision == u64::MAX {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        }

        lease.probe_in_flight = false;
        let before_health = lease.health;
        let before_scope = lease.traffic_scope.kind;
        lease.health = if healthy {
            ObservedEndpointHealth::Healthy
        } else {
            ObservedEndpointHealth::Unhealthy
        };
        if let Some(kind) = replacement {
            if let Err(error) = Self::replace_traffic_scope(lease, kind) {
                return PublicationOutcome::err(error, effects);
            }
            // Replacing the scope cancels the permit that owns the current
            // driver. Hand continuous monitoring to a driver for the exact
            // successor scope instead of silently ending it.
            effects.probe_required.insert(key.clone());
        }
        if before_scope != lease.traffic_scope.kind
            || (!slot.paused && before_health != lease.health)
        {
            effects.projection_changed.insert(key.clone());
        }
        PublicationOutcome::ok(true, effects)
    }

    pub(super) fn select_route(
        &mut self,
        key: &ServiceKey,
    ) -> PublicationOutcome<Option<PublishedRouteSelection>> {
        let (now, mut effects) = match self.begin_transition_except(key) {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if self
            .verification_pending_instances
            .contains(&key.instance())
        {
            return PublicationOutcome::ok(None, effects);
        }
        let Some(slot) = self.slots.get_mut(key) else {
            return PublicationOutcome::ok(None, effects);
        };
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::ok(None, effects);
        };
        if lease.deadline <= now {
            Self::retire_slot_state(key, slot, &mut effects);
            return PublicationOutcome::ok(None, effects);
        }
        if slot.paused
            || slot.missing
            || lease.health != ObservedEndpointHealth::Healthy
            || lease.traffic_scope.kind != TrafficScopeKind::Routable
            || lease.traffic_scope.observer.is_cancelled()
            || lease.acknowledged_origin != slot.declaration.0.origin
        {
            return PublicationOutcome::ok(None, effects);
        }
        let Some(port) = lease.capability.loopback_port() else {
            return PublicationOutcome::ok(None, effects);
        };
        PublicationOutcome::ok(
            Some(PublishedRouteSelection {
                port,
                binding_revision: lease.binding_revision,
                traffic_scope_revision: lease.traffic_scope.revision,
                semantic_origin: lease.acknowledged_origin.clone(),
                cancellation: lease.traffic_scope.observer.clone(),
                capability_guard: lease.capability.clone_guard(),
            }),
            effects,
        )
    }

    pub(super) fn begin_rebind(
        &mut self,
        lease_handle: &LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: u64,
    ) -> PublicationOutcome<BeginRebind> {
        let (now, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(slot) = self.slots.get_mut(&lease_handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if lease.handle != *lease_handle || lease.principal != *principal || lease.deadline <= now {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        if lease.binding_revision != expected_binding_revision {
            return PublicationOutcome::err(PublicationRegistryError::BindingReplaced, effects);
        }
        let result = match &lease.rebind {
            Some(attempt)
                if attempt.principal == *principal
                    && attempt.expected_binding_revision == expected_binding_revision =>
            {
                BeginRebind::Existing {
                    handle: attempt.handle.clone(),
                    state: attempt.state(),
                    origin: slot.declaration.0.origin.clone(),
                    expires_in: attempt.deadline.duration_since(now).unwrap_or_default(),
                }
            }
            Some(_) => {
                return PublicationOutcome::err(
                    PublicationRegistryError::RebindInProgress,
                    effects,
                );
            }
            None => {
                let deadline = match now.checked_add(REBIND_ATTEMPT_TTL) {
                    Ok(deadline) => deadline,
                    Err(error) => return PublicationOutcome::err(error, effects),
                };
                let handle = RebindAttemptHandle {
                    epoch: self.epoch.clone(),
                    service: lease_handle.service.clone(),
                    lease_generation: lease_handle.generation,
                    token: AuthorityToken::random(),
                };
                lease.rebind = Some(RebindAttempt {
                    handle: handle.clone(),
                    principal: principal.clone(),
                    expected_binding_revision,
                    deadline,
                    phase: RebindPhase::Pending,
                });
                BeginRebind::Started {
                    handle,
                    origin: slot.declaration.0.origin.clone(),
                    expires_in: REBIND_ATTEMPT_TTL,
                }
            }
        };
        PublicationOutcome::ok(result, effects)
    }

    pub(super) fn begin_rebind_candidate(
        &mut self,
        handle: &RebindAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &SemanticOrigin,
        listener: &ListenerIdentity,
    ) -> PublicationOutcome<BeginRebindCandidate> {
        let (now, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if handle.epoch != self.epoch {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        let Some(slot) = self.slots.get_mut(&handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if slot.declaration.0.origin != *acknowledged_origin {
            return PublicationOutcome::err(PublicationRegistryError::OriginMismatch, effects);
        }
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if lease.principal != *principal || lease.deadline <= now {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        let Some(attempt) = &mut lease.rebind else {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        };
        if attempt.handle != *handle || attempt.principal != *principal {
            return PublicationOutcome::err(PublicationRegistryError::AttemptMismatch, effects);
        }
        let fence = RebindFence {
            handle: handle.clone(),
            lease: lease.handle.clone(),
            principal: principal.clone(),
            listener: listener.clone(),
            acknowledged_origin: acknowledged_origin.clone(),
            expected_binding_revision: attempt.expected_binding_revision,
            configuration_revision: slot.declaration.0.configuration_revision,
            deadline: attempt.deadline,
        };
        let result = match &attempt.phase {
            RebindPhase::Pending => {
                let (cancellation, cancellation_observer) = OperationCancellationController::pair();
                attempt.phase = RebindPhase::InFlight {
                    request: RebindRequest {
                        fence: fence.clone(),
                    },
                    cancellation,
                };
                BeginRebindCandidate::Started(OperationPermit {
                    fence,
                    cancellation: cancellation_observer,
                })
            }
            RebindPhase::InFlight { request, .. } if request.fence == fence => {
                BeginRebindCandidate::Joined(request.fence.clone())
            }
            RebindPhase::TerminalFailure { request, failure } if request.fence == fence => {
                BeginRebindCandidate::Terminal(*failure)
            }
            RebindPhase::TerminalSuccess {
                request,
                installed_binding_revision,
            } if request.fence == fence
                && lease.binding_revision == *installed_binding_revision =>
            {
                BeginRebindCandidate::Replay(Self::lease_grant(lease, now))
            }
            RebindPhase::InFlight { .. }
            | RebindPhase::TerminalFailure { .. }
            | RebindPhase::TerminalSuccess { .. } => {
                return PublicationOutcome::err(PublicationRegistryError::AttemptMismatch, effects);
            }
        };
        PublicationOutcome::ok(result, effects)
    }

    pub(super) fn commit_rebind(
        &mut self,
        fence: &RebindFence,
        capability: RetainedListenerCapability,
    ) -> PublicationOutcome<LeaseGrant> {
        let (now, mut effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        if capability.identity() != &fence.listener {
            return PublicationOutcome::err(PublicationRegistryError::AttemptMismatch, effects);
        }
        let Some(slot) = self.slots.get_mut(&fence.handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        let matches_lease = lease.handle == fence.lease;
        let matches_principal = lease.principal == fence.principal;
        let matches_binding = lease.binding_revision == fence.expected_binding_revision;
        let matches_declaration = slot.declaration.0.configuration_revision
            == fence.configuration_revision
            && slot.declaration.0.origin == fence.acknowledged_origin;
        let matches_rebind = matches!(
            &lease.rebind,
            Some(attempt)
                if attempt.handle == fence.handle
                    && matches!(
                        &attempt.phase,
                        RebindPhase::InFlight { request, .. } if request.fence == *fence
                    )
        );
        if !(matches_lease
            && matches_principal
            && matches_binding
            && lease.deadline > now
            && matches_declaration
            && matches_rebind)
        {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        let Some(binding_revision) = lease.binding_revision.checked_add(1) else {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        };
        let Some(traffic_scope_revision) = lease.traffic_scope.revision.checked_add(1) else {
            return PublicationOutcome::err(PublicationRegistryError::GenerationOverflow, effects);
        };
        effects
            .retired_capabilities
            .push(std::mem::replace(&mut lease.capability, capability));
        lease.traffic_scope.cancel();
        lease.binding_revision = binding_revision;
        lease.traffic_scope = TrafficScope::new(
            traffic_scope_revision,
            if slot.paused {
                TrafficScopeKind::ProbeOnly
            } else {
                TrafficScopeKind::Routable
            },
        );
        lease.health = ObservedEndpointHealth::Healthy;
        lease.probe_in_flight = false;
        lease.acknowledged_origin = fence.acknowledged_origin.clone();
        lease.rebind = Some(RebindAttempt {
            handle: fence.handle.clone(),
            principal: fence.principal.clone(),
            expected_binding_revision: fence.expected_binding_revision,
            deadline: fence.deadline,
            phase: RebindPhase::TerminalSuccess {
                request: RebindRequest {
                    fence: fence.clone(),
                },
                installed_binding_revision: binding_revision,
            },
        });
        effects.probe_required.insert(fence.handle.service.clone());
        PublicationOutcome::ok(Self::lease_grant(lease, now), effects)
    }

    pub(super) fn fail_rebind(
        &mut self,
        fence: &RebindFence,
        failure: TerminalAttemptFailure,
    ) -> PublicationOutcome<()> {
        let (_, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(slot) = self.slots.get_mut(&fence.handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        let Some(attempt) = &mut lease.rebind else {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        };
        if !matches!(&attempt.phase, RebindPhase::InFlight { request, .. } if request.fence == *fence)
        {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        attempt.phase = RebindPhase::TerminalFailure {
            request: RebindRequest {
                fence: fence.clone(),
            },
            failure,
        };
        PublicationOutcome::ok((), effects)
    }

    pub(super) fn replace_terminal_rebind(
        &mut self,
        lease_handle: &LeaseHandle,
        principal: &PublisherPrincipal,
        current: &RebindAttemptHandle,
        expected_binding_revision: u64,
    ) -> PublicationOutcome<RebindAttemptHandle> {
        let (now, effects) = match self.begin_transition() {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };
        let Some(slot) = self.slots.get_mut(&lease_handle.service) else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        let SlotState::Live(lease) = &mut slot.state else {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        };
        if lease.handle != *lease_handle
            || lease.principal != *principal
            || lease.binding_revision != expected_binding_revision
            || lease.deadline <= now
        {
            return PublicationOutcome::err(PublicationRegistryError::LeaseLost, effects);
        }
        let Some(attempt) = &lease.rebind else {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        };
        if attempt.handle != *current
            || attempt.principal != *principal
            || !matches!(
                attempt.phase,
                RebindPhase::TerminalFailure { .. } | RebindPhase::TerminalSuccess { .. }
            )
        {
            return PublicationOutcome::err(PublicationRegistryError::AttemptStale, effects);
        }
        let deadline = match now.checked_add(REBIND_ATTEMPT_TTL) {
            Ok(deadline) => deadline,
            Err(error) => return PublicationOutcome::err(error, effects),
        };
        let handle = RebindAttemptHandle {
            epoch: self.epoch.clone(),
            service: lease_handle.service.clone(),
            lease_generation: lease_handle.generation,
            token: AuthorityToken::random(),
        };
        lease.rebind = Some(RebindAttempt {
            handle: handle.clone(),
            principal: principal.clone(),
            expected_binding_revision,
            deadline,
            phase: RebindPhase::Pending,
        });
        PublicationOutcome::ok(handle, effects)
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
        let preparations = self
            .candidate_preparations
            .keys()
            .filter(|key| key.instance() == instance)
            .cloned()
            .collect::<Vec<_>>();
        for key in preparations {
            if let Some(preparation) = self.candidate_preparations.remove(&key) {
                preparation.cancellation.cancel();
                effects.retired_preparations.insert(preparation.fence.token);
            }
        }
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
            let candidate_keys = self
                .candidate_preparations
                .keys()
                .filter(|key| key.instance() == instance)
                .cloned()
                .collect::<Vec<_>>();
            for key in candidate_keys {
                if let Some(preparation) = self.candidate_preparations.remove(&key) {
                    preparation.cancellation.cancel();
                    effects.retired_preparations.insert(preparation.fence.token);
                }
            }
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
        let candidate_keys = self
            .candidate_preparations
            .keys()
            .filter(|key| key.instance() == instance)
            .cloned()
            .collect::<Vec<_>>();
        for key in candidate_keys {
            if let Some(preparation) = self.candidate_preparations.remove(&key) {
                preparation.cancellation.cancel();
                effects.retired_preparations.insert(preparation.fence.token);
            }
        }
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
        let candidate_keys = self
            .candidate_preparations
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for key in candidate_keys {
            if let Some(preparation) = self.candidate_preparations.remove(&key) {
                preparation.cancellation.cancel();
                effects.retired_preparations.insert(preparation.fence.token);
            }
        }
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

    pub(super) fn begin_transition<T>(
        &mut self,
    ) -> Result<(PublicationInstant, PublicationEffects), PublicationOutcome<T>> {
        self.begin_transition_inner(None)
    }

    pub(super) fn begin_transition_except<T>(
        &mut self,
        excluded: &ServiceKey,
    ) -> Result<(PublicationInstant, PublicationEffects), PublicationOutcome<T>> {
        self.begin_transition_inner(Some(excluded))
    }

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
        let expired_candidates = self
            .candidate_preparations
            .iter()
            .filter(|(key, preparation)| {
                excluded != Some(*key) && preparation.fence.deadline <= now
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in expired_candidates {
            if let Some(preparation) = self.candidate_preparations.remove(&key) {
                preparation.cancellation.cancel();
                effects
                    .timed_out_preparations
                    .insert(preparation.fence.token);
            }
        }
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
        let candidate_keys = self
            .candidate_preparations
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for key in candidate_keys {
            if let Some(preparation) = self.candidate_preparations.remove(&key) {
                preparation.cancellation.cancel();
                effects.retired_preparations.insert(preparation.fence.token);
            }
        }
        for (key, slot) in &mut self.slots {
            Self::retire_slot_state(key, slot, &mut effects);
        }
        effects
    }
}
