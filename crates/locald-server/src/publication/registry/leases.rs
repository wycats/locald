//! Acquisition, renewal, release, health-probing, routing, and rebind transitions.

use super::{
    ACQUISITION_ATTEMPT_TTL, AcquisitionAttempt, AcquisitionAttemptHandle, AcquisitionReplay,
    AuthorityToken, BeginAcquisitionAttempt, BeginRebind, BeginRebindCandidate, Duration,
    HealthFence, HealthProbePermit, LEASE_TTL, LeaseGrant, LeaseHandle, ListenerIdentity,
    LiveLease, ObservedEndpointHealth, OperationCancellationController, OperationPermit,
    PublicationOutcome, PublicationProjection, PublicationRegistry, PublicationRegistryError,
    PublicationState, PublishedRouteSelection, PublisherPrincipal, REBIND_ATTEMPT_TTL, RENEW_AFTER,
    ReadinessWaitFence, RebindAttempt, RebindAttemptHandle, RebindFence, RebindPhase,
    RebindRequest, RetainedListenerCapability, SemanticOrigin, ServiceKey, SlotState,
    TerminalAttemptFailure, TrafficScope, TrafficScopeKind, WAIT_READY_TTL,
};

impl PublicationRegistry {
    pub(in crate::publication) fn begin_acquisition_attempt(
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

    pub(in crate::publication) fn acquire(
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

    pub(in crate::publication) fn renew(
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

    pub(in crate::publication) fn release(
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

    pub(in crate::publication) fn begin_wait_ready(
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

    pub(in crate::publication) fn wait_projection(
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

    pub(in crate::publication) fn begin_health_probe(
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

    pub(in crate::publication) fn commit_health_result(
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

    pub(in crate::publication) fn select_route(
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

    pub(in crate::publication) fn begin_rebind(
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

    pub(in crate::publication) fn begin_rebind_candidate(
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

    pub(in crate::publication) fn commit_rebind(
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

    pub(in crate::publication) fn fail_rebind(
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

    pub(in crate::publication) fn replace_terminal_rebind(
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
}
