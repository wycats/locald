//! Project availability status and project-list projections.

use super::availability_runtime::{AvailabilityRuntime, AvailabilityRuntimeIdentity};
use super::lifecycle_transactions::ProjectReadProjection;
use super::{ProcessManager, ServiceStatusListSnapshot};
use anyhow::Result;
use locald_core::ipc::ServiceStatus;
use locald_core::project::{ProjectFilter, ProjectListEntry, ProjectSection, ProjectStatusInfo};
use locald_core::state::{HealthStatus, ServiceState};
use locald_core::{
    AvailabilityDemandStatus, AvailabilityReason, CatalogPresence, DemandKind,
    ProjectAvailabilityStatus, ProjectInstanceId, ProjectLifecycleState,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

pub(super) struct AvailabilityReasonInput<'a> {
    pub(super) presence: CatalogPresence,
    pub(super) state: ProjectLifecycleState,
    pub(super) desired: bool,
    pub(super) paused: bool,
    pub(super) always_on: bool,
    pub(super) has_convergence_error: bool,
    pub(super) suppressed_count: usize,
    pub(super) live_demands: &'a [(DemandKind, &'a str, bool)],
}

pub(super) fn build_availability_reasons(
    input: &AvailabilityReasonInput<'_>,
) -> Vec<AvailabilityReason> {
    let has_effective_demand = input
        .live_demands
        .iter()
        .any(|(_, _, effective)| *effective);
    let mut reasons = Vec::new();
    if input.presence == CatalogPresence::Missing {
        reasons.push(AvailabilityReason {
            code: "missing".to_owned(),
            message: "The catalogued project worktree is missing.".to_owned(),
        });
    }
    if input.paused {
        reasons.push(AvailabilityReason {
            code: "paused".to_owned(),
            message: "The project is paused through its current activity; resume it to start a new activity generation.".to_owned(),
        });
    }
    if input.has_convergence_error {
        reasons.push(AvailabilityReason {
            code: "convergence_failed".to_owned(),
            message: AvailabilityRuntime::convergence_failure_reason(input.desired).to_owned(),
        });
    }
    if input.suppressed_count > 0 {
        reasons.push(AvailabilityReason {
            code: "service_override".to_owned(),
            message: format!(
                "{} service-level stop override{} active.",
                input.suppressed_count,
                if input.suppressed_count == 1 {
                    " is"
                } else {
                    "s are"
                }
            ),
        });
    }
    if matches!(input.state, ProjectLifecycleState::CoolingDown) {
        reasons.push(AvailabilityReason {
            code: "cooling_down".to_owned(),
            message: "The last demand ended; locald is preserving the runtime briefly.".to_owned(),
        });
    }
    if matches!(input.state, ProjectLifecycleState::Degraded) && !input.desired {
        reasons.push(AvailabilityReason {
            code: "runtime_above_desired_state".to_owned(),
            message: "The runtime is still up while locald converges it toward stopped.".to_owned(),
        });
    }
    if !input.desired
        && !input.paused
        && !input.always_on
        && !has_effective_demand
        && input.presence == CatalogPresence::Active
    {
        reasons.push(AvailabilityReason {
            code: "no_live_demand".to_owned(),
            message: "No live demand currently requires this project; resume it when you need it."
                .to_owned(),
        });
    }
    if input.always_on {
        reasons.push(AvailabilityReason {
            code: "always_on".to_owned(),
            message: "Always On policy is enabled.".to_owned(),
        });
    }
    for (kind, safe_label, effective) in input.live_demands {
        reasons.push(AvailabilityReason {
            code: format!("demand_{}", demand_kind_code(*kind)),
            message: if *effective {
                format!("{safe_label} demand is active.")
            } else {
                format!("{safe_label} demand remains live behind the last pause.")
            },
        });
    }
    reasons
}

pub(super) const fn demand_kind_code(kind: DemandKind) -> &'static str {
    match kind {
        DemandKind::ManualCli => "manual_cli",
        DemandKind::VsCodeWindow => "vs_code_window",
        DemandKind::AgentConversation => "agent_conversation",
        DemandKind::StoppedPageResume => "stopped_page_resume",
    }
}

impl ProcessManager {
    #[cfg(test)]
    pub(super) async fn project_availability_status(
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

    pub(super) async fn project_availability_status_with_runtime_identity(
        &self,
        instance_id: ProjectInstanceId,
        presence: CatalogPresence,
        services: &[ServiceStatus],
        runtime_identity: &AvailabilityRuntimeIdentity,
    ) -> Result<Option<ProjectAvailabilityStatus>> {
        if self.project_verification_pending(instance_id) {
            return Ok(Some(self.pending_project_verification_status(instance_id)));
        }
        if !self.availability.record_exists(instance_id).await? {
            return Ok(None);
        }

        let now = self.availability.now();
        let mut store = self.availability.load(instance_id).await?;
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
            .availability
            .suppressions_for_instance(instance_id)
            .await;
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
            && self
                .availability
                .runtime_recovery_matches(instance_id, runtime_identity);
        let last_error = (!recovered_runtime)
            .then(|| availability.last_convergence_error().map(ToOwned::to_owned))
            .flatten();
        let convergence_failed = desired && last_error.is_some();
        let retry_deadline = convergence_failed
            .then(|| self.availability.retry_deadline(instance_id))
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

        let demand_reason_rows = live_demands
            .iter()
            .map(|(demand, effective)| (demand.kind, demand.safe_label.as_str(), *effective))
            .collect::<Vec<_>>();
        let reasons = build_availability_reasons(&AvailabilityReasonInput {
            presence,
            state,
            desired,
            paused,
            always_on: availability.always_on(),
            has_convergence_error: last_error.is_some(),
            suppressed_count: suppressed.len(),
            live_demands: &demand_reason_rows,
        });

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
                Ok(draft) => (
                    draft.and_then(|draft| {
                        let outcome = draft.resolved_terminal_outcome()?;
                        draft.terminal.map(|message| (outcome, message))
                    }),
                    None,
                ),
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
        if let Some((outcome, terminal)) = terminal {
            status.next_transition_at = None;
            status
                .reasons
                .retain(|reason| reason.code != "convergence_failed");
            status.reasons.push(AvailabilityReason {
                code: "draft_attempt_ended".to_owned(),
                message: terminal,
            });
            if !status.paused && outcome == locald_core::DraftTerminalOutcome::Succeeded {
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

    pub(super) fn pending_project_verification_status(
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
            state: ProjectLifecycleState::Verifying,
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

    pub(super) fn inactive_project_availability(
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

    pub(super) fn unresolved_project_availability_reason(
        resolution: &ProjectReadProjection,
    ) -> Option<(&'static str, &'static str)> {
        match resolution {
            ProjectReadProjection::Catalogued(_) => None,
            ProjectReadProjection::UnresolvedLegacy => Some((
                "unresolved_legacy_identity",
                "This legacy project identity has not resolved; run `locald up` from its worktree to reconcile it.",
            )),
            ProjectReadProjection::UnregisteredPhysical => Some((
                "unregistered",
                "This project is not registered; run `locald up` to make it available.",
            )),
            ProjectReadProjection::Ambiguous => Some((
                "ambiguous_identity",
                "This project path is ambiguous; run `locald up` from the intended worktree.",
            )),
        }
    }

    pub async fn project_status(&self, project_path: &Path) -> Result<ProjectStatusInfo> {
        let (canonical, resolution) = self.project_read_projection(project_path).await;
        let unresolved_reason = Self::unresolved_project_availability_reason(&resolution);
        let (project_name, instance_id, presence) = match &resolution {
            ProjectReadProjection::Catalogued(record) => (
                record.display_name.clone(),
                Some(record.instance_id),
                record.presence,
            ),
            ProjectReadProjection::UnresolvedLegacy => {
                let registry = self.publication.registry().lock().await;
                (
                    registry
                        .unresolved_legacy
                        .get(&canonical)
                        .and_then(|record| record.display_name.clone()),
                    None,
                    CatalogPresence::Missing,
                )
            }
            ProjectReadProjection::UnregisteredPhysical | ProjectReadProjection::Ambiguous => {
                (None, None, CatalogPresence::Missing)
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
            let registry = self.publication.registry().lock().await;
            (registry.clone(), registry.project_entries_by_path())
        };

        let mut all_projects = HashSet::new();
        for path in registry_projects.keys() {
            all_projects.insert(path.clone());
        }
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
            let (instance_id, project_name, fallback_pinned, presence) = match resolution {
                ProjectReadProjection::Catalogued(record) => (
                    Some(record.instance_id),
                    record.display_name,
                    record.pinned,
                    record.presence,
                ),
                ProjectReadProjection::UnresolvedLegacy => {
                    let record = registry
                        .unresolved_legacy
                        .get(&canonical)
                        .or_else(|| registry.unresolved_legacy.get(&path));
                    (
                        None,
                        record.and_then(|record| record.display_name.clone()),
                        record.is_some_and(|record| record.pinned),
                        CatalogPresence::Missing,
                    )
                }
                ProjectReadProjection::UnregisteredPhysical | ProjectReadProjection::Ambiguous => {
                    (None, None, false, CatalogPresence::Missing)
                }
            };
            let service_details = match instance_id {
                Some(instance_id) => statuses_by_instance
                    .get(&instance_id)
                    .cloned()
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let (availability, has_authoritative_availability) = match instance_id {
                Some(instance_id) => {
                    let runtime_identity = runtime_identities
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
                        .await?
                    {
                        Some(status) => (Some(status), true),
                        None => (
                            Some(Self::inactive_project_availability(
                                presence,
                                "no_availability_state",
                                "No availability demand or policy has been recorded; run `locald up` to start the project."
                                    .to_owned(),
                            )),
                            false,
                        ),
                    }
                }
                None => (
                    unresolved_reason.map(|(code, reason)| {
                        Self::inactive_project_availability(presence, code, reason.to_owned())
                    }),
                    false,
                ),
            };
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
            let is_always_on = if has_authoritative_availability {
                availability
                    .as_ref()
                    .is_some_and(|availability| availability.always_on)
            } else {
                fallback_pinned
            };
            let section = if has_live_demand {
                ProjectSection::Active
            } else if is_always_on {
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
                is_running,
                section,
                availability,
            };

            let include = match &filter {
                ProjectFilter::All => true,
                ProjectFilter::Active => entry.section == ProjectSection::Active,
                ProjectFilter::AlwaysOn => entry.section == ProjectSection::AlwaysOn,
                ProjectFilter::Recent => entry.section == ProjectSection::Recent,
            };

            if include {
                entries.push(entry);
            }
        }

        entries.sort_by(|a, b| a.project_path.cmp(&b.project_path));
        Ok(entries)
    }
}
