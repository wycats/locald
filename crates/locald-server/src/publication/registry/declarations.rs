//! Declaration reconciliation and candidate-preparation fencing.

use super::{
    AuthorityToken, BTreeMap, BTreeSet, BeginCandidatePreparation, CandidatePreparation,
    CandidatePreparationFence, DeclarationAdmission, DeclarationAuthority, Duration,
    InstanceConfigurationState, ObservedEndpointHealth, OperationCancellationController,
    OperationPermit, PREPARATION_TTL, ProjectInstanceId, PublicationEffects, PublicationOutcome,
    PublicationRegistry, PublicationRegistryError, PublicationSlot, PublishedServiceDeclaration,
    PublisherPreparationDeadline, PublisherPrincipal, ServiceKey, SlotState, TrafficScopeKind,
};
#[cfg(test)]
use std::sync::{Arc, atomic::AtomicBool};

impl PublicationRegistry {
    pub(in crate::publication) fn reconcile_declarations(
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
    pub(in crate::publication) fn reconcile_admitted_reregistration(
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

    pub(in crate::publication) fn reconcile_declarations_with_admission(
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

    pub(in crate::publication) fn begin_candidate_preparation(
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

    pub(in crate::publication) fn begin_candidate_preparation_deadline(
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

    pub(in crate::publication) fn candidate_preparation_deadline_remaining(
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

    pub(in crate::publication) fn take_candidate_preparation(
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

    pub(in crate::publication) fn fail_candidate_preparation(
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

    pub(in crate::publication) fn retire_candidate_preparations(
        &mut self,
        mut predicate: impl FnMut(&ServiceKey, &CandidatePreparation) -> bool,
        target_tokens: &mut BTreeSet<AuthorityToken>,
    ) {
        let retired = self
            .candidate_preparations
            .iter()
            .filter(|(key, preparation)| predicate(key, preparation))
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in retired {
            if let Some(preparation) = self.candidate_preparations.remove(&key) {
                preparation.cancellation.cancel();
                target_tokens.insert(preparation.fence.token);
            }
        }
    }

    pub(in crate::publication) fn retain_exact_candidate_preparations(
        &mut self,
        instance: ProjectInstanceId,
        declarations: &BTreeMap<ServiceKey, DeclarationAuthority>,
        effects: &mut PublicationEffects,
    ) {
        self.retire_candidate_preparations(
            |key, preparation| {
                key.instance() == instance
                    && declarations.get(key) != Some(&preparation.fence.declaration)
            },
            &mut effects.retired_preparations,
        );
    }
}
