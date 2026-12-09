use super::availability_runtime::{
    AvailabilityRetryMode, AvailabilityRuntime, AvailabilityRuntimeIdentity,
    AvailabilityStartSuperseded,
};
use super::lifecycle_transactions::LifecycleTargetResolution;
use super::{
    PROXY_READINESS_TIMEOUT, ProcessManager, SERVICE_READINESS_TIMEOUT, ServiceStatusListSnapshot,
    domain_target_remains_compatible,
};
use crate::lifecycle_transaction::{
    AttachmentTransactionImages, CatalogTransactionImages, LifecycleTransaction,
    LifecycleTransactionKind,
};
use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use locald_core::attachments::{
    AttachmentSource, ProjectFilter, ProjectListEntry, ProjectSection, ProjectStatusInfo,
};
use locald_core::ipc::{
    BootEvent, EnsureProjectResult, EnsureProjectState, EnsureProjectSuperseded,
    EnsuredServiceStatus, ServiceStatus,
};
#[cfg(test)]
use locald_core::registry::Registry;
use locald_core::state::{HealthStatus, ServiceState};
use locald_core::{
    AgentConversationKey, AvailabilityBatch, AvailabilityBatchOperation, AvailabilityDemandStatus,
    AvailabilityReason, CatalogPresence, ConvergenceDecision, DemandKey, DemandKind, DomainName,
    DomainTarget, EnsureDemandResult, ProjectAvailability, ProjectAvailabilityStatus,
    ProjectInstanceId, ProjectLifecycleState, RenewDemandResult, availability_path,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(super) enum EnsureProjectIntent {
    Demand(DemandKey),
    KeepAvailable,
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

impl ProcessManager {
    pub async fn registry_list(&self) -> Result<Vec<locald_core::registry::ProjectEntry>> {
        let projects = self.publication.registry().lock().await.project_entries();
        let mut resolved = Vec::with_capacity(projects.len());
        for project in projects {
            let (canonical, resolution) = self.project_read_projection(&project.path).await;
            let entry = match resolution {
                LifecycleTargetResolution::Catalogued(target) => {
                    let record = target
                        .catalog_target
                        .instances
                        .get(&target.instance_id)
                        .context("resolved catalog instance is missing from its target image")?;
                    locald_core::registry::ProjectEntry {
                        path: canonical,
                        name: record.display_name.clone(),
                        pinned: record.pinned,
                        last_seen: record.last_seen,
                    }
                }
                LifecycleTargetResolution::UnresolvedLegacy => project,
                LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous => locald_core::registry::ProjectEntry {
                    path: canonical,
                    name: None,
                    pinned: false,
                    last_seen: project.last_seen,
                },
            };
            resolved.push(entry);
        }
        resolved.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(resolved)
    }

    /// Acquire or renew one semantic demand and return only after the project
    /// has converged to authoritative readiness.
    pub async fn ensure_project(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
    ) -> Result<EnsureProjectResult> {
        self.ensure_project_with_trusted_launch_path(project_path, demand, None, None, false, None)
            .await
    }

    /// Resume the active project that owns one concrete domain and wait for readiness.
    ///
    /// Domain-backed surfaces use this instead of exposing a filesystem path or
    /// starting one service outside the authoritative project lifecycle.
    pub async fn ensure_project_for_domain(&self, domain: &str) -> Result<EnsureProjectResult> {
        let domain = domain
            .parse::<DomainName>()
            .with_context(|| format!("invalid locald project domain `{domain}`"))?;
        let initial_target = {
            let index = self.publication.domain_index().snapshot();
            match index.resolve(domain.as_str()) {
                Some(target @ DomainTarget::Service { .. }) => target.clone(),
                Some(DomainTarget::Platform { .. }) | None => {
                    anyhow::bail!("domain `{domain}` is not owned by a locald project")
                }
            }
        };
        let DomainTarget::Service {
            project_instance_id: instance_id,
            ..
        } = &initial_target
        else {
            unreachable!("the initial target was checked as a project service");
        };
        let instance_id = *instance_id;
        let project_path = self
            .active_path_for_instance(instance_id)
            .await
            .with_context(|| {
                format!(
                    "domain `{domain}` belongs to project instance {instance_id}, but that project is not available at a current path"
                )
            })?;

        let result = self
            .ensure_project(project_path, DemandKey::explicit_resume())
            .await?;

        let still_owned = {
            let index = self.publication.domain_index().snapshot();
            domain_target_remains_compatible(&index, &domain, &initial_target)
        };
        anyhow::ensure!(
            still_owned,
            "domain `{domain}` changed targets while its project was resuming"
        );
        Ok(result)
    }

    pub(crate) async fn ensure_project_from_ipc(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
        trusted_launch_path: Option<String>,
    ) -> Result<EnsureProjectResult> {
        self.ensure_project_with_trusted_launch_path(
            project_path,
            demand,
            trusted_launch_path,
            None,
            false,
            None,
        )
        .await
    }

    pub(crate) async fn ensure_project_from_ipc_with_events(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
        trusted_launch_path: Option<String>,
        event_tx: tokio::sync::mpsc::Sender<BootEvent>,
    ) -> Result<EnsureProjectResult> {
        self.ensure_project_with_trusted_launch_path(
            project_path,
            demand,
            trusted_launch_path,
            Some(event_tx),
            true,
            None,
        )
        .await
    }

    pub(super) async fn ensure_project_with_trusted_launch_path(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
        trusted_launch_path: Option<String>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        agent_conversation: Option<AgentConversationKey>,
    ) -> Result<EnsureProjectResult> {
        demand
            .validate()
            .map_err(|error| anyhow::anyhow!("invalid EnsureProject demand: {error}"))?;
        anyhow::ensure!(
            demand.kind() != DemandKind::LegacyProcessAttachment,
            "EnsureProject does not accept legacy process-attachment demands"
        );
        self.ensure_project_with_intent(
            project_path,
            EnsureProjectIntent::Demand(demand),
            trusted_launch_path,
            event_tx,
            verbose,
            agent_conversation,
        )
        .await
    }

    pub(super) async fn ensure_project_with_intent(
        &self,
        project_path: PathBuf,
        intent: EnsureProjectIntent,
        trusted_launch_path: Option<String>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        agent_conversation: Option<AgentConversationKey>,
    ) -> Result<EnsureProjectResult> {
        let canonical = Self::normalize_ensure_project_root(project_path).await?;
        self.wait_for_https_proxy_listener().await?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let (instance_id, pending_initial) = self
                .resolve_or_register_ensure_project(&canonical, agent_conversation.as_ref())
                .await?;
            if matches!(&intent, EnsureProjectIntent::Demand(demand)
                if demand.kind() == DemandKind::StoppedPageResume)
            {
                // Only an explicit Resume repeats uncertain previous-process
                // cleanup. Background convergence retains its first result.
                self.retry_previous_runtime_for_instance(instance_id)
                    .await?;
                self.ensure_project_verified(instance_id).await?;
            }
            if let Some(conversation) = &agent_conversation {
                self.bind_agent_conversation(conversation, instance_id)
                    .await?;
            }

            // Runtime convergence owns the outer per-instance lock and may
            // briefly acquire lifecycle publication while it is held. Every
            // publication-first lifecycle path releases publication before it
            // waits here, preserving one-way nesting. Retain this guard through
            // final status and authorization so a service stop cannot invalidate
            // a Ready response before it is returned.
            let coordinator = self.availability.coordinator(instance_id).await;
            let _runtime_guard = coordinator.runtime.lock().await;
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.publication.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let target = self
                .resolve_lifecycle_target(&canonical)
                .await?
                .into_catalogued()
                .context("validated project registration did not produce a catalog instance")?;
            anyhow::ensure!(
                target.instance_id == instance_id,
                "project identity changed during ensure: expected {instance_id}, discovered {}",
                target.instance_id
            );
            let mut batch = AvailabilityBatch::new(self.availability.now());
            let trusted_launch_path = if agent_conversation.is_some()
                && self
                    .trusted_launch_path_if_present(instance_id)
                    .await?
                    .is_some()
            {
                None
            } else {
                trusted_launch_path
            };
            if let Some(path) = trusted_launch_path {
                batch.push(AvailabilityBatchOperation::SetTrustedLaunchPath(Some(path)));
            }
            batch.push(match intent {
                EnsureProjectIntent::KeepAvailable => AvailabilityBatchOperation::SetAlwaysOn(true),
                EnsureProjectIntent::Demand(demand) => {
                    AvailabilityBatchOperation::EnsureDemand(demand)
                }
            });
            let durability_error = if target.catalog_base == target.catalog_target {
                let mut availability = self.availability.load(instance_id).await?;
                let was_paused = availability.snapshot().await?.is_paused();
                let (_, durability_error) = AvailabilityRuntime::capture_availability_publication(
                    availability.apply_batch(&batch).await,
                )?;
                self.publish_publisher_pause_transition(instance_id, was_paused, false)
                    .await?;
                durability_error
            } else {
                // Discovery reactivates a catalogued instance in the target
                // image. Publish that reactivation and the new demand through
                // one replayable transaction before runtime convergence.
                let transaction = self
                    .prepare_project_lifecycle_transaction(target, &batch, None)
                    .await?;
                self.create_and_apply_lifecycle_transaction_locked(
                    &publication_guard,
                    &transaction,
                )
                .await?;
                None
            };
            anyhow::ensure!(
                self.active_path_for_instance(instance_id).await.is_some(),
                "project instance {instance_id} is no longer active"
            );
            drop(publication_guard);

            self.availability
                .clear_service_stop_suppressions(instance_id)
                .await;
            let convergence = self
                .converge_managed_instance_outcome_locked(
                    instance_id,
                    event_tx,
                    verbose,
                    true,
                    SERVICE_READINESS_TIMEOUT,
                    AvailabilityRetryMode::Explicit,
                )
                .await;
            let outcome = AvailabilityRuntime::surface_availability_durability(
                convergence,
                durability_error,
            )?;
            if !matches!(outcome.decision, ConvergenceDecision::EnsureUp) {
                return Err(Self::availability_start_superseded(
                    instance_id,
                    outcome.decision,
                    &outcome.availability,
                    self.availability.now(),
                )
                .into());
            }

            self.sync_hosts()
                .await
                .context("failed to synchronize ensured project domain claims")?;
            let result = self.ensure_project_result(instance_id).await?;
            let _publication_guard = self.publication.lock().await;
            self.availability_authorizes_start_locked(instance_id)
                .await?;
            drop(pending_initial);
            Ok(result)
        })
        .await
    }

    pub(super) async fn normalize_ensure_project_root(project_path: PathBuf) -> Result<PathBuf> {
        let display = project_path.display().to_string();
        tokio::task::spawn_blocking(move || {
            Self::normalize_ensure_project_root_blocking(&project_path)
        })
        .await
        .with_context(|| format!("project locator normalization task failed for `{display}`"))?
    }

    pub(super) fn normalize_ensure_project_root_blocking(project_path: &Path) -> Result<PathBuf> {
        let absolute = std::path::absolute(project_path)
            .with_context(|| format!("failed to absolutize `{}`", project_path.display()))?;
        let metadata = match std::fs::metadata(&absolute) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect project locator `{}`", absolute.display())
                });
            }
        };
        let is_config_locator = absolute
            .file_name()
            .is_some_and(|name| name == "locald.toml" || name == "Procfile");
        let root_locator = match metadata {
            Some(metadata) if metadata.is_file() => {
                anyhow::ensure!(
                    is_config_locator,
                    "project locator `{}` is a file other than `locald.toml` or `Procfile`",
                    absolute.display()
                );
                absolute.parent().with_context(|| {
                    format!(
                        "project configuration file `{}` has no parent directory",
                        absolute.display()
                    )
                })?
            }
            Some(metadata) if metadata.is_dir() => absolute.as_path(),
            Some(_) => {
                anyhow::bail!(
                    "project locator `{}` is neither a directory nor a regular supported project configuration file (`locald.toml` or `Procfile`)",
                    absolute.display()
                )
            }
            None if is_config_locator => absolute.parent().with_context(|| {
                format!(
                    "project configuration file `{}` has no parent directory",
                    absolute.display()
                )
            })?,
            None => absolute.as_path(),
        };
        locald_core::normalize_project_locator(root_locator)
            .with_context(|| format!("failed to normalize `{}`", root_locator.display()))
    }

    pub(super) async fn wait_for_https_proxy_listener(&self) -> Result<()> {
        tokio::time::timeout(PROXY_READINESS_TIMEOUT, async {
            loop {
                self.ensure_accepting_new_lifecycle_request()?;
                let ports_changed = self.proxy_ports_changed.notified();
                tokio::pin!(ports_changed);
                let _ = ports_changed.as_mut().enable();
                let https = self.proxy_ports.lock().await.1;
                if https.is_some() {
                    return Ok(());
                }
                ports_changed.await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "locald's HTTPS proxy listener did not become ready within {}s; inspect daemon logs and run `locald doctor`; repair standard mode with `sudo locald admin setup`, or provide valid local CA material in sandbox mode",
                PROXY_READINESS_TIMEOUT.as_secs()
            )
        })?
    }

    pub(super) async fn ensure_project_result(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<EnsureProjectResult> {
        let advertised_https_port = self
            .proxy_ports
            .lock()
            .await
            .1
            .context("ensured project has no advertised HTTPS proxy listener")?;
        let (project_path, project_name) = {
            let registry = self.publication.registry().lock().await;
            let record = registry
                .instances
                .get(&instance_id)
                .context("ensured project instance is no longer catalogued")?;
            let project_path = record
                .current_path
                .clone()
                .context("ensured project instance has no active path")?;
            (project_path, record.display_name.clone())
        };
        let mut statuses = self
            .list_with_instance_owners(Some(instance_id))
            .await
            .into_iter()
            .map(|(_, status)| status)
            .collect::<Vec<_>>();
        statuses.sort_by(|left, right| left.name.cmp(&right.name));
        anyhow::ensure!(
            !statuses.is_empty(),
            "project instance {instance_id} has no required services"
        );

        let mut urls = BTreeSet::new();
        let mut services = Vec::with_capacity(statuses.len());
        for status in statuses {
            let is_published = status.service_type == locald_core::ipc::ServiceType::Published;
            if !is_published {
                anyhow::ensure!(
                    status.status == ServiceState::Running
                        && status.health_status == HealthStatus::Healthy,
                    "service `{}` did not remain ready while finalizing EnsureProject",
                    status.name
                );
            }
            let routed_url = if status.url.is_some() {
                status.domain.as_ref().map(|domain| {
                    if advertised_https_port == 443 {
                        format!("https://{domain}")
                    } else {
                        format!("https://{domain}:{advertised_https_port}")
                    }
                })
            } else {
                None
            };
            if let Some(url) = &routed_url {
                urls.insert(url.clone());
            }
            services.push(EnsuredServiceStatus {
                name: status.name,
                service_type: status.service_type,
                status: status.status,
                health_status: status.health_status,
                url: routed_url,
                publication: status.publication,
            });
        }

        Ok(EnsureProjectResult {
            project_path,
            project_name,
            state: EnsureProjectState::Ready,
            services,
            urls: urls.into_iter().collect(),
        })
    }

    pub(super) fn availability_start_superseded(
        instance_id: ProjectInstanceId,
        decision: ConvergenceDecision,
        availability: &ProjectAvailability,
        now: SystemTime,
    ) -> AvailabilityStartSuperseded {
        let paused = availability.is_paused();
        let state = if paused {
            ProjectLifecycleState::Paused
        } else {
            match decision {
                ConvergenceDecision::EnsureDown => ProjectLifecycleState::Stopped,
                ConvergenceDecision::PreserveRuntimeUntil { .. } => {
                    ProjectLifecycleState::CoolingDown
                }
                ConvergenceDecision::EnsureUp => ProjectLifecycleState::Starting,
            }
        };
        let pause_through_generation = availability.pause_through_generation();
        let live_demands = availability
            .live_demands_at(now)
            .map(|demand| {
                (
                    demand.kind(),
                    demand.safe_label().to_owned(),
                    pause_through_generation.is_none_or(|pause| demand.generation() > pause),
                )
            })
            .collect::<Vec<_>>();
        let has_effective_demand = live_demands.iter().any(|(_, _, effective)| *effective);
        let mut reasons = Vec::new();
        if paused {
            reasons.push(AvailabilityReason {
                code: "paused".to_owned(),
                message: "The project is paused through its current activity; resume it to start a new activity generation.".to_owned(),
            });
        }
        if availability.last_convergence_error().is_some() {
            reasons.push(AvailabilityReason {
                code: "convergence_failed".to_owned(),
                message: AvailabilityRuntime::convergence_failure_reason(
                    availability.desired_up_at(now),
                )
                .to_owned(),
            });
        }
        if matches!(state, ProjectLifecycleState::CoolingDown) {
            reasons.push(AvailabilityReason {
                code: "cooling_down".to_owned(),
                message: "The last demand ended; locald is preserving the runtime briefly."
                    .to_owned(),
            });
        }
        if !availability.desired_up_at(now)
            && !paused
            && !availability.always_on()
            && !has_effective_demand
        {
            reasons.push(AvailabilityReason {
                code: "no_live_demand".to_owned(),
                message:
                    "No live demand currently requires this project; resume it when you need it."
                        .to_owned(),
            });
        }
        if availability.always_on() {
            reasons.push(AvailabilityReason {
                code: "always_on".to_owned(),
                message: "Always On policy is enabled.".to_owned(),
            });
        }
        for (kind, safe_label, effective) in live_demands {
            reasons.push(AvailabilityReason {
                code: format!("demand_{}", demand_kind_code(kind)),
                message: if effective {
                    format!("{safe_label} demand is active.")
                } else {
                    format!("{safe_label} demand remains live behind the last pause.")
                },
            });
        }

        AvailabilityStartSuperseded {
            instance_id,
            decision,
            state,
            reasons,
        }
    }

    pub(crate) async fn ensure_project_superseded_result(
        &self,
        requested_path: &Path,
        error: &anyhow::Error,
    ) -> Result<Option<EnsureProjectSuperseded>> {
        let Some(superseded) = error.downcast_ref::<AvailabilityStartSuperseded>() else {
            return Ok(None);
        };
        let (project_path, project_name) = {
            let registry = self.publication.registry().lock().await;
            registry.instances.get(&superseded.instance_id).map_or_else(
                || (requested_path.to_path_buf(), None),
                |record| {
                    (
                        record
                            .current_path
                            .clone()
                            .unwrap_or_else(|| requested_path.to_path_buf()),
                        record.display_name.clone(),
                    )
                },
            )
        };

        Ok(Some(EnsureProjectSuperseded {
            project_path,
            project_name,
            state: superseded.state,
            reasons: superseded.reasons.clone(),
        }))
    }

    /// Acquire or renew semantic availability and converge the project runtime.
    ///
    /// This is the daemon-owned primitive used by compatibility and future
    /// lifecycle IPC. Public readiness semantics are layered on it separately.
    pub async fn project_ensure_availability(
        &self,
        project_path: &Path,
        demand: DemandKey,
    ) -> Result<EnsureDemandResult> {
        let (instance_id, _) = self
            .required_availability_instance_for_path(project_path)
            .await?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.publication.lock().await;
            self.ensure_lifecycle_publication_available()?;
            anyhow::ensure!(
                self.active_path_for_instance(instance_id).await.is_some(),
                "project instance {instance_id} is no longer active"
            );
            let mut availability = self.availability.load(instance_id).await?;
            let was_paused = availability.snapshot().await?.is_paused();
            let (result, durability_error) = AvailabilityRuntime::capture_availability_publication(
                availability.ensure_demand(demand).await,
            )?;
            self.publish_publisher_pause_transition(instance_id, was_paused, false)
                .await?;
            drop(publication_guard);
            let coordinator = self.availability.coordinator(instance_id).await;
            let _runtime_guard = coordinator.runtime.lock().await;
            self.availability
                .clear_service_stop_suppressions(instance_id)
                .await;
            let convergence = self
                .converge_managed_instance_locked(
                    instance_id,
                    None,
                    false,
                    false,
                    SERVICE_READINESS_TIMEOUT,
                )
                .await;
            AvailabilityRuntime::surface_availability_durability(convergence, durability_error)?;
            Ok(result.expect("successful availability publication returns its demand result"))
        })
        .await
    }

    /// Passively renew a live demand without crossing a pause barrier.
    pub async fn project_renew_availability(
        &self,
        project_path: &Path,
        demand: &DemandKey,
    ) -> Result<bool> {
        let (instance_id, _) = self
            .required_availability_instance_for_path(project_path)
            .await?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.publication.lock().await;
            self.ensure_lifecycle_publication_available()?;
            anyhow::ensure!(
                self.active_path_for_instance(instance_id).await.is_some(),
                "project instance {instance_id} is no longer active"
            );
            let mut availability = self.availability.load(instance_id).await?;
            let (result, durability_error) = AvailabilityRuntime::capture_availability_publication(
                availability.renew_demand(demand).await,
            )?;
            drop(publication_guard);
            let convergence = self
                .converge_managed_instance_automatic(instance_id, None, false, false)
                .await;
            AvailabilityRuntime::surface_availability_durability(convergence, durability_error)?;
            Ok(matches!(result, Some(RenewDemandResult::Renewed(_))))
        })
        .await
    }

    /// Release one semantic availability demand and converge the runtime.
    pub async fn project_release_availability(
        &self,
        project_path: &Path,
        demand: &DemandKey,
    ) -> Result<()> {
        let Some((instance_id, _)) = self.availability_instance_for_path(project_path).await else {
            return Ok(());
        };
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.publication.lock().await;
            self.ensure_lifecycle_publication_available()?;
            if !self.availability.record_exists(instance_id).await? {
                return Ok(());
            }
            let mut availability = self.availability.load(instance_id).await?;
            let (_, durability_error) = AvailabilityRuntime::capture_availability_publication(
                availability.release_demand(demand).await,
            )?;
            drop(publication_guard);
            let convergence = self
                .converge_managed_instance_automatic(instance_id, None, false, false)
                .await;
            AvailabilityRuntime::surface_availability_durability(convergence, durability_error)?;
            Ok(())
        })
        .await
    }

    /// Enable or disable durable Always On policy and converge the runtime.
    pub async fn project_set_always_on(&self, project_path: &Path, enabled: bool) -> Result<()> {
        self.run_admitted_availability_transition(|| async {
            self.registry_set_always_on(project_path, enabled).await
        })
        .await
    }

    /// Pause a project through its current activity generation and stop it.
    pub async fn project_pause_availability(&self, project_path: &Path) -> Result<bool> {
        let (instance_id, _) = self
            .required_availability_instance_for_path(project_path)
            .await?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let publication_guard = self.publication.lock().await;
            self.ensure_lifecycle_publication_available()?;
            // Pause decreases authority. It must also work for a previously
            // Missing checkout whose exact saved locator is still being checked.
            // Unlike Resume, it needs a retained identity, not proof to run it.
            let pending = self.project_verification_pending(instance_id);
            let retained = self
                .publication
                .registry()
                .lock()
                .await
                .instances
                .contains_key(&instance_id);
            anyhow::ensure!(
                retained && (pending || self.active_path_for_instance(instance_id).await.is_some()),
                "project instance {instance_id} is no longer active"
            );
            let mut availability = self.availability.load(instance_id).await?;
            let was_paused = availability.snapshot().await?.is_paused();
            let (changed, durability_error) =
                AvailabilityRuntime::capture_availability_publication(
                    availability.pause_project().await,
                )?;
            self.publish_publisher_pause_transition(instance_id, was_paused, true)
                .await?;
            drop(publication_guard);
            // Pause persists even while checkout verification is pending.
            // Recorded birth/group evidence can independently stop an old
            // owned process, without touching generated files in the checkout.
            if self.project_verification_pending(instance_id) {
                let cleanup = self
                    .recover_previous_processes_for_instance(instance_id, true)
                    .await;
                return AvailabilityRuntime::surface_availability_durability(
                    cleanup.map(|()| changed.expect("published Pause result")),
                    durability_error,
                );
            }
            let convergence = self
                .converge_managed_instance(instance_id, None, false, false)
                .await;
            AvailabilityRuntime::surface_availability_durability(convergence, durability_error)?;
            Ok(changed.expect("successful availability publication returns its change result"))
        })
        .await
    }

    /// Re-evaluate one availability-managed project from authoritative state.
    ///
    /// Returns `None` while the project still uses the legacy lifecycle model.
    pub async fn converge_project_availability(
        &self,
        project_path: &Path,
    ) -> Result<Option<ConvergenceDecision>> {
        let Some((instance_id, _)) = self.availability_instance_for_path(project_path).await else {
            return Ok(None);
        };
        if !self.availability_is_managed(instance_id).await? {
            return Ok(None);
        }
        self.converge_managed_instance_automatic(instance_id, None, false, false)
            .await
            .map(Some)
    }

    pub async fn remove_project(&self, project_path: &Path) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(project_path);
        let lifecycle_guard = self.attachments.lock_transition().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        let expected_resolution = initial_resolution.identity();
        let initial_target =
            initial_resolution.into_mutation_target(&canonical, "project removal")?;
        let expected_instance = initial_target.as_ref().map(|target| target.instance_id);
        let availability_guard = if let Some(instance_id) = expected_instance {
            let coordinator = self.availability.coordinator(instance_id).await;
            Some(coordinator.runtime.clone().lock_owned().await)
        } else {
            None
        };

        let mut transition_paths = BTreeSet::from([canonical.clone()]);
        if let Some(target) = &initial_target {
            transition_paths.extend(Self::catalogued_lifecycle_paths(target));
            transition_paths.extend(
                self.services
                    .lock()
                    .await
                    .values()
                    .filter(|service| service.instance_id == target.instance_id)
                    .map(|service| Self::canonicalize_path(&service.path)),
            );
        }
        let transition_guards = self.lock_config_transition_paths(&transition_paths).await;
        let runtime_projection_guard = self.runtime_projection_lock.read().await;
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;

        let resolution = self.resolve_lifecycle_target(&canonical).await?;
        anyhow::ensure!(
            resolution.identity() == expected_resolution,
            "project identity changed while removal was waiting for lifecycle ownership; retry the removal"
        );
        let target = resolution.into_mutation_target(&canonical, "project removal")?;
        if let Some(target) = &target {
            anyhow::ensure!(
                Self::catalogued_lifecycle_paths(target).is_subset(&transition_paths),
                "project paths changed while removal was waiting for lifecycle ownership; retry the removal"
            );
        }

        let mut retired_paths = transition_paths.iter().cloned().collect::<HashSet<_>>();
        let effective_at = self.availability.now();
        let transaction = if let Some(mut target) = target {
            target.catalog_target.unregister_project(&canonical)?;
            let surviving_paths = Self::catalog_paths(&target.catalog_target);
            retired_paths.retain(|path| !surviving_paths.contains(path));
            let attachment_base = self.attachments.snapshot().await;
            let mut attachment_target = attachment_base.clone();
            for path in &retired_paths {
                attachment_target.replace_project(path, Vec::new(), false);
            }
            let owned_paths = attachment_base
                .instance_owners
                .iter()
                .filter_map(|(path, owner)| (*owner == target.instance_id).then_some(path.clone()))
                .collect::<Vec<_>>();
            for path in owned_paths {
                attachment_target.replace_project(&path, Vec::new(), false);
            }
            self.stop_project_instance_locked(target.instance_id)
                .await?;
            let batch = AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::Retire);
            self.prepare_project_lifecycle_transaction(
                target,
                &batch,
                (attachment_base != attachment_target)
                    .then(|| AttachmentTransactionImages::new(attachment_base, attachment_target)),
            )
            .await?
        } else {
            let (catalog_base, mut catalog_target) = {
                let registry = self.publication.registry().lock().await;
                (registry.clone(), registry.clone())
            };
            catalog_target.unregister_project(&canonical)?;
            let surviving_paths = Self::catalog_paths(&catalog_target);
            retired_paths.retain(|path| !surviving_paths.contains(path));
            let attachment_base = self.attachments.snapshot().await;
            let mut attachment_target = attachment_base.clone();
            for path in &retired_paths {
                attachment_target.replace_project(path, Vec::new(), false);
            }
            self.stop_project_locked(&canonical).await?;
            LifecycleTransaction::new(
                LifecycleTransactionKind::LifecycleMutation,
                effective_at,
                Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
                Vec::new(),
                (attachment_base != attachment_target)
                    .then(|| AttachmentTransactionImages::new(attachment_base, attachment_target)),
            )?
        };
        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;
        if let Some(instance_id) = expected_instance {
            self.availability
                .clear_service_stop_suppressions(instance_id)
                .await;
        }

        if let Some(instance_id) = expected_instance {
            self.retire_config_reload_paths(retired_paths, HashSet::from([instance_id]))
                .await;
            let mut services = self.services.lock().await;
            services.retain(|_, service| service.instance_id != instance_id);
            self.retire_log_buffers_for_instance(instance_id);
            drop(services);
            self.publisher
                .listener_runtimes()
                .lock()
                .await
                .retain(|key, _| key.instance() != instance_id);
        } else {
            let (surviving_keys, retired_instances) = {
                let mut services = self.services.lock().await;
                let removed_instances = services
                    .values()
                    .filter(|service| Self::canonicalize_path(&service.path) == canonical)
                    .map(|service| service.instance_id)
                    .collect::<HashSet<_>>();
                services.retain(|_, service| Self::canonicalize_path(&service.path) != canonical);
                let surviving_instances = services
                    .values()
                    .map(|service| service.instance_id)
                    .collect::<HashSet<_>>();
                let retired_instances = removed_instances
                    .difference(&surviving_instances)
                    .copied()
                    .collect::<HashSet<_>>();
                for instance_id in &retired_instances {
                    self.retire_log_buffers_for_instance(*instance_id);
                }
                (
                    services.keys().cloned().collect::<HashSet<_>>(),
                    retired_instances,
                )
            };
            self.retire_config_reload_paths(retired_paths, retired_instances)
                .await;
            self.publisher
                .listener_runtimes()
                .lock()
                .await
                .retain(|key, _| surviving_keys.contains(key));
        }
        self.persist_state().await;
        drop(publication_guard);
        drop(runtime_projection_guard);
        drop(transition_guards);
        drop(availability_guard);
        drop(lifecycle_guard);
        Ok(())
    }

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

        let mut reasons = Vec::new();
        if presence == CatalogPresence::Missing {
            reasons.push(AvailabilityReason {
                code: "missing".to_owned(),
                message: "The catalogued project worktree is missing.".to_owned(),
            });
        }
        if paused {
            reasons.push(AvailabilityReason {
                code: "paused".to_owned(),
                message: "The project is paused through its current activity; resume it to start a new activity generation.".to_owned(),
            });
        }
        if last_error.is_some() {
            reasons.push(AvailabilityReason {
                code: "convergence_failed".to_owned(),
                message: AvailabilityRuntime::convergence_failure_reason(desired).to_owned(),
            });
        }
        if !suppressed.is_empty() {
            reasons.push(AvailabilityReason {
                code: "service_override".to_owned(),
                message: format!(
                    "{} service-level stop override{} active.",
                    suppressed.len(),
                    if suppressed.len() == 1 {
                        " is"
                    } else {
                        "s are"
                    }
                ),
            });
        }
        if matches!(state, ProjectLifecycleState::CoolingDown) {
            reasons.push(AvailabilityReason {
                code: "cooling_down".to_owned(),
                message: "The last demand ended; locald is preserving the runtime briefly."
                    .to_owned(),
            });
        }
        if matches!(state, ProjectLifecycleState::Degraded) && !desired {
            reasons.push(AvailabilityReason {
                code: "runtime_above_desired_state".to_owned(),
                message: "The runtime is still up while locald converges it toward stopped."
                    .to_owned(),
            });
        }
        if !desired
            && !paused
            && !availability.always_on()
            && !has_effective_demand
            && presence == CatalogPresence::Active
        {
            reasons.push(AvailabilityReason {
                code: "no_live_demand".to_owned(),
                message:
                    "No live demand currently requires this project; resume it when you need it."
                        .to_owned(),
            });
        }
        if availability.always_on() {
            reasons.push(AvailabilityReason {
                code: "always_on".to_owned(),
                message: "Always On policy is enabled.".to_owned(),
            });
        }
        for (demand, effective) in &live_demands {
            reasons.push(AvailabilityReason {
                code: format!("demand_{}", demand_kind_code(demand.kind)),
                message: if *effective {
                    format!("{} demand is active.", demand.safe_label)
                } else {
                    format!(
                        "{} demand remains live behind the last pause.",
                        demand.safe_label
                    )
                },
            });
        }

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
                Ok(draft) => (draft.and_then(|draft| draft.terminal), None),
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
        if let Some(terminal) = terminal {
            status.next_transition_at = None;
            status
                .reasons
                .retain(|reason| reason.code != "convergence_failed");
            status.reasons.push(AvailabilityReason {
                code: "draft_attempt_ended".to_owned(),
                message: terminal.clone(),
            });
            if !status.paused && terminal.starts_with("Finished.") {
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
            state: ProjectLifecycleState::Starting,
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
        resolution: &LifecycleTargetResolution,
    ) -> Option<(&'static str, &'static str)> {
        match resolution {
            LifecycleTargetResolution::Catalogued(_) => None,
            LifecycleTargetResolution::UnresolvedLegacy => Some((
                "unresolved_legacy_identity",
                "This legacy project identity has not resolved; run `locald up` from its worktree to reconcile it.",
            )),
            LifecycleTargetResolution::UnregisteredPhysical { .. } => Some((
                "unregistered",
                "This project is not registered; run `locald up` to make it available.",
            )),
            LifecycleTargetResolution::Ambiguous => Some((
                "ambiguous_identity",
                "This project path is ambiguous; run `locald up` from the intended worktree.",
            )),
        }
    }

    pub async fn project_status(&self, project_path: &Path) -> Result<ProjectStatusInfo> {
        let (canonical, resolution) = self.project_read_projection(project_path).await;
        let unresolved_reason = Self::unresolved_project_availability_reason(&resolution);
        let (project_name, instance_id, presence) = match &resolution {
            LifecycleTargetResolution::Catalogued(target) => (
                target
                    .catalog_target
                    .instances
                    .get(&target.instance_id)
                    .and_then(|record| record.display_name.clone()),
                Some(target.instance_id),
                target
                    .catalog_target
                    .instances
                    .get(&target.instance_id)
                    .map_or(CatalogPresence::Missing, |record| record.presence),
            ),
            LifecycleTargetResolution::UnresolvedLegacy => {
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
            LifecycleTargetResolution::UnregisteredPhysical { .. }
            | LifecycleTargetResolution::Ambiguous => (None, None, CatalogPresence::Missing),
        };

        let attachments = {
            let attachments = self.attachments.lock().await;
            let snapshot = attachments.snapshot();
            match resolution {
                LifecycleTargetResolution::Catalogued(_) => {
                    Self::compatibility_attachments_for_display(&snapshot, &canonical, instance_id)
                }
                LifecycleTargetResolution::UnresolvedLegacy => {
                    Self::compatibility_attachments_for_display(&snapshot, &canonical, None)
                }
                LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous => Vec::new(),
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
            attachments,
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

        let attachment_snapshot = {
            let attachments = self.attachments.lock().await;
            attachments.snapshot()
        };

        let mut all_projects = HashSet::new();
        for path in registry_projects.keys() {
            all_projects.insert(path.clone());
        }
        all_projects.extend(attachment_snapshot.attachments.keys().cloned());
        all_projects.extend(attachment_snapshot.manually_stopped.iter().cloned());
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
            let (instance_id, project_name, pinned, presence, attachments_for) = match resolution {
                LifecycleTargetResolution::Catalogued(target) => {
                    let record = target.catalog_target.instances.get(&target.instance_id);
                    (
                        Some(target.instance_id),
                        record.and_then(|record| record.display_name.clone()),
                        record.is_some_and(|record| record.pinned),
                        record.map_or(CatalogPresence::Missing, |record| record.presence),
                        Self::compatibility_attachments_for_display(
                            &attachment_snapshot,
                            &canonical,
                            Some(target.instance_id),
                        ),
                    )
                }
                LifecycleTargetResolution::UnresolvedLegacy => {
                    let record = registry
                        .unresolved_legacy
                        .get(&canonical)
                        .or_else(|| registry.unresolved_legacy.get(&path));
                    (
                        None,
                        record.and_then(|record| record.display_name.clone()),
                        record.is_some_and(|record| record.pinned),
                        CatalogPresence::Missing,
                        Self::compatibility_attachments_for_display(
                            &attachment_snapshot,
                            &canonical,
                            None,
                        ),
                    )
                }
                LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous => {
                    (None, None, false, CatalogPresence::Missing, Vec::new())
                }
            };
            let service_details = match instance_id {
                Some(instance_id) => statuses_by_instance
                    .get(&instance_id)
                    .cloned()
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let availability = match instance_id {
                Some(instance_id) => {
                    let runtime_identity = runtime_identities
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
            let attachment_section = Self::compatibility_section_for_display(&attachments_for);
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
            let section = if has_live_demand || attachment_section == ProjectSection::Active {
                ProjectSection::Active
            } else if availability
                .as_ref()
                .is_some_and(|availability| availability.always_on)
                || pinned
                || attachment_section == ProjectSection::AlwaysOn
            {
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
                attachments: attachments_for,
                is_running,
                section,
                availability,
            };

            let include = match &filter {
                ProjectFilter::All => true,
                ProjectFilter::Active => entry.section == ProjectSection::Active,
                ProjectFilter::Pinned => entry.section == ProjectSection::AlwaysOn,
                ProjectFilter::Recent => entry.section == ProjectSection::Recent,
            };

            if include {
                entries.push(entry);
            }
        }

        entries.sort_by(|a, b| a.project_path.cmp(&b.project_path));
        Ok(entries)
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn registry_pin(&self, path: &std::path::Path) -> Result<()> {
        self.registry_set_always_on(path, true).await
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn registry_unpin(&self, path: &std::path::Path) -> Result<()> {
        self.registry_set_always_on(path, false).await
    }

    pub(super) fn registry_set_always_on<'a>(
        &'a self,
        path: &'a Path,
        enabled: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.ensure_accepting_lifecycle_requests()?;
            let canonical = Self::canonicalize_path(path);
            let transition_guard = self.attachments.lock_transition().await;
            self.ensure_accepting_lifecycle_requests()?;
            let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
            let expected_resolution = initial_resolution.identity();
            let initial_target =
                initial_resolution.into_mutation_target(&canonical, "Always On update")?;
            let Some(_initial_target) = initial_target else {
                let publication_guard = self.publication.lock().await;
                self.ensure_lifecycle_publication_available()?;
                let resolution = self.resolve_lifecycle_target(&canonical).await?;
                anyhow::ensure!(
                    resolution.identity() == expected_resolution,
                    "project identity materialized while Always On was waiting for lifecycle ownership; retry the command"
                );
                let confirmed_target =
                    resolution.into_mutation_target(&canonical, "Always On update")?;
                anyhow::ensure!(
                    confirmed_target.is_none(),
                    "project identity materialized while Always On was waiting for lifecycle ownership; retry the command"
                );
                let (catalog_base, mut catalog_target) = {
                    let registry = self.publication.registry().lock().await;
                    (registry.clone(), registry.clone())
                };
                let changed = if enabled {
                    catalog_target.pin_project(&canonical)
                } else {
                    catalog_target.unpin_project(&canonical)
                };
                anyhow::ensure!(changed, "Project not found in registry");
                let attachment_base = self.attachments.snapshot().await;
                let mut attachment_target = attachment_base.clone();
                let compatibility = attachment_target.project(&canonical);
                attachment_target.replace_project(
                    &canonical,
                    compatibility
                        .attachments
                        .into_iter()
                        .filter(|attachment| {
                            enabled || !matches!(attachment.source, AttachmentSource::Pin)
                        })
                        .collect(),
                    compatibility.manually_stopped && !enabled,
                );
                let transaction = LifecycleTransaction::new(
                    LifecycleTransactionKind::LifecycleMutation,
                    self.availability.now(),
                    Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
                    Vec::new(),
                    (attachment_base != attachment_target).then(|| {
                        AttachmentTransactionImages::new(attachment_base, attachment_target)
                    }),
                )?;
                self.create_and_apply_lifecycle_transaction_locked(
                    &publication_guard,
                    &transaction,
                )
                .await?;
                drop(publication_guard);
                drop(transition_guard);
                return Ok(());
            };
            let publication_guard = self.publication.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let resolution = self.resolve_lifecycle_target(&canonical).await?;
            anyhow::ensure!(
                resolution.identity() == expected_resolution,
                "project identity changed during Always On update"
            );
            let mut target = resolution
                .into_mutation_target(&canonical, "Always On update")?
                .context("Project not found in registry")?;
            let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
            let changed = if enabled {
                target.catalog_target.pin_project(&canonical)
            } else {
                target.catalog_target.unpin_project(&canonical)
            };
            anyhow::ensure!(changed, "Project not found in registry");
            let instance_id = target.instance_id;
            let effective_at = self.availability.now();
            let include_deferred = !self.availability.record_exists(instance_id).await?;
            let attachment_base = self.attachments.snapshot().await;
            let mut attachment_target = attachment_base.clone();
            if enabled {
                for path in &lifecycle_paths {
                    if Self::attachment_path_is_owned_by_target(&attachment_base, &target, path)
                        || (include_deferred
                            && Self::attachment_path_can_initialize_target(
                                &attachment_base,
                                &target,
                                path,
                            ))
                    {
                        let compatibility = attachment_target.project(path);
                        attachment_target.replace_project(path, compatibility.attachments, false);
                    } else if path == &canonical {
                        attachment_target.replace_project(path, Vec::new(), false);
                    }
                }
            } else {
                for path in &lifecycle_paths {
                    if !(Self::attachment_path_is_owned_by_target(&attachment_base, &target, path)
                        || include_deferred
                            && Self::attachment_path_can_initialize_target(
                                &attachment_base,
                                &target,
                                path,
                            ))
                    {
                        if path == &canonical {
                            attachment_target.replace_project(path, Vec::new(), false);
                        }
                        continue;
                    }
                    let compatibility = attachment_target.project(path);
                    attachment_target.replace_project(
                        path,
                        compatibility
                            .attachments
                            .into_iter()
                            .filter(|attachment| {
                                !matches!(attachment.source, AttachmentSource::Pin)
                            })
                            .collect(),
                        compatibility.manually_stopped,
                    );
                }
            }
            let batch = AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::SetAlwaysOn(enabled));
            let transaction = self
                .prepare_project_lifecycle_transaction(
                    target,
                    &batch,
                    (attachment_base != attachment_target).then(|| {
                        AttachmentTransactionImages::new(attachment_base, attachment_target)
                    }),
                )
                .await?;
            self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
                .await?;
            drop(publication_guard);
            drop(transition_guard);
            if enabled {
                let coordinator = self.availability.coordinator(instance_id).await;
                let _runtime_guard = coordinator.runtime.lock().await;
                self.availability
                    .clear_service_stop_suppressions(instance_id)
                    .await;
                self.converge_managed_instance_locked(
                    instance_id,
                    None,
                    false,
                    false,
                    SERVICE_READINESS_TIMEOUT,
                )
                .await?;
            } else {
                self.converge_managed_instance_automatic(instance_id, None, false, false)
                    .await?;
            }
            Ok(())
        })
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn registry_clean(&self) -> Result<usize> {
        self.ensure_accepting_lifecycle_requests()?;
        let lifecycle_guard = self.attachments.lock_transition().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_catalog = self.publication.registry().lock().await.clone();
        let initial_instance_ids = initial_catalog
            .instances
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let mut availability_guards = Vec::with_capacity(initial_instance_ids.len());
        for instance_id in &initial_instance_ids {
            let coordinator = self.availability.coordinator(*instance_id).await;
            availability_guards.push(coordinator.runtime.clone().lock_owned().await);
        }

        let mut transition_paths = Self::catalog_paths(&initial_catalog)
            .into_iter()
            .collect::<BTreeSet<_>>();
        transition_paths.extend(
            self.services
                .lock()
                .await
                .values()
                .map(|service| Self::canonicalize_path(&service.path)),
        );
        let transition_guards = self.lock_config_transition_paths(&transition_paths).await;
        let runtime_projection_guard = self.runtime_projection_lock.write().await;
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;

        let catalog_base = self.publication.registry().lock().await.clone();
        anyhow::ensure!(
            catalog_base
                .instances
                .keys()
                .copied()
                .eq(initial_instance_ids.iter().copied()),
            "project catalog changed while cleanup was waiting for lifecycle ownership; retry cleanup"
        );
        anyhow::ensure!(
            Self::catalog_paths(&catalog_base)
                .into_iter()
                .all(|path| transition_paths.contains(&path)),
            "project paths changed while cleanup was waiting for lifecycle ownership; retry cleanup"
        );

        let mut catalog_target = catalog_base.clone();
        for (instance_id, record) in &catalog_base.instances {
            let availability_file = availability_path(self.availability.data_dir(), *instance_id);
            let availability_exists = tokio::fs::try_exists(&availability_file)
                .await
                .with_context(|| {
                    format!(
                        "failed to inspect availability state `{}`",
                        availability_file.display()
                    )
                })?;
            let always_on = if availability_exists {
                let mut availability = self.availability.load(*instance_id).await?;
                availability.snapshot().await?.always_on()
            } else {
                record.pinned
            };
            catalog_target
                .instances
                .get_mut(instance_id)
                .expect("catalog target contains every base instance")
                .pinned = always_on;
        }
        let count = catalog_target.prune_missing_projects()?;
        let removed_instance_ids = catalog_base
            .instances
            .keys()
            .filter(|instance_id| !catalog_target.instances.contains_key(instance_id))
            .copied()
            .collect::<Vec<_>>();
        if catalog_target == catalog_base {
            return Ok(count);
        }

        let removed_set = removed_instance_ids.iter().copied().collect::<HashSet<_>>();
        let surviving_paths = Self::catalog_paths(&catalog_target);
        let mut removed_paths = Self::catalog_paths(&catalog_base)
            .into_iter()
            .filter(|path| !surviving_paths.contains(path))
            .collect::<HashSet<_>>();
        removed_paths.extend(
            self.services
                .lock()
                .await
                .values()
                .filter(|service| removed_set.contains(&service.instance_id))
                .map(|service| Self::canonicalize_path(&service.path))
                .filter(|path| !surviving_paths.contains(path)),
        );

        for instance_id in &removed_instance_ids {
            self.stop_project_instance_locked(*instance_id).await?;
        }
        let uncatalogued_stop_paths = self
            .services
            .lock()
            .await
            .values()
            .filter(|service| {
                !removed_set.contains(&service.instance_id)
                    && removed_paths.contains(&Self::canonicalize_path(&service.path))
            })
            .map(|service| Self::canonicalize_path(&service.path))
            .collect::<BTreeSet<_>>();
        for path in &uncatalogued_stop_paths {
            self.stop_project_locked(path).await?;
        }

        let effective_at = self.availability.now();
        let mut prepared_availability = Vec::with_capacity(removed_instance_ids.len());
        for instance_id in &removed_instance_ids {
            let mut availability = self.availability.load(*instance_id).await?;
            prepared_availability.push(
                availability
                    .prepare_batch(
                        &AvailabilityBatch::new(effective_at)
                            .with_operation(AvailabilityBatchOperation::Retire),
                    )
                    .await?,
            );
        }
        let attachment_base = self.attachments.snapshot().await;
        let mut attachment_target = attachment_base.clone();
        for path in &removed_paths {
            attachment_target.replace_project(path, Vec::new(), false);
        }
        let removed_owner_paths = attachment_base
            .instance_owners
            .iter()
            .filter_map(|(path, owner)| removed_set.contains(owner).then_some(path.clone()))
            .collect::<Vec<_>>();
        for path in removed_owner_paths {
            attachment_target.replace_project(&path, Vec::new(), false);
        }
        let transaction = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_at,
            Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
            prepared_availability,
            (attachment_base != attachment_target)
                .then(|| AttachmentTransactionImages::new(attachment_base, attachment_target)),
        )?;
        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;
        let retired_paths = removed_paths.clone();
        self.retire_config_reload_paths(removed_paths, removed_set.clone())
            .await;
        {
            let mut services = self.services.lock().await;
            services.retain(|_, service| {
                !removed_set.contains(&service.instance_id)
                    && !retired_paths.contains(&Self::canonicalize_path(&service.path))
            });
            for instance_id in &removed_instance_ids {
                self.retire_log_buffers_for_instance(*instance_id);
            }
        }
        self.availability
            .remove_suppressions_for_instances(&removed_set)
            .await;
        self.persist_state().await;
        drop(publication_guard);
        drop(runtime_projection_guard);
        drop(transition_guards);
        drop(availability_guards);
        drop(lifecycle_guard);
        Ok(count)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn test_instance_id(n: u128) -> ProjectInstanceId {
        format!("00000000-0000-0000-0000-{n:012x}")
            .parse()
            .expect("valid test ProjectInstanceId")
    }

    proptest! {
        #[test]
        fn prop_inactive_and_unresolved_project_availability_helpers(
            is_missing in any::<bool>(),
            reason_code in "[a-z_]{3,16}",
            reason_msg in "[a-zA-Z0-9 ]{1,32}",
            variant in 0u8..4,
            id_seed in 1u128..=32,
        ) {
            let presence = if is_missing {
                CatalogPresence::Missing
            } else {
                CatalogPresence::Active
            };
            let status = ProcessManager::inactive_project_availability(
                presence,
                &reason_code,
                reason_msg.clone(),
            );
            prop_assert!(!status.desired);
            prop_assert!(!status.always_on);
            prop_assert!(!status.paused);
            prop_assert_eq!(
                status.state,
                if is_missing {
                    ProjectLifecycleState::Missing
                } else {
                    ProjectLifecycleState::Stopped
                }
            );
            prop_assert_eq!(status.reasons.len(), 1);
            prop_assert_eq!(&status.reasons[0].code, &reason_code);
            prop_assert_eq!(&status.reasons[0].message, &reason_msg);

            let instance_id = test_instance_id(id_seed);
            let path = PathBuf::from(format!("/tmp/unresolved-{id_seed}"));
            let resolution = match variant {
                0 => LifecycleTargetResolution::Catalogued(Box::new(
                    super::super::lifecycle_transactions::CataloguedLifecycleTarget {
                        instance_id,
                        path: path.clone(),
                        catalog_base: Registry::with_path(path.join("catalog.json")),
                        catalog_target: Registry::with_path(path.join("catalog.json")),
                    },
                )),
                1 => LifecycleTargetResolution::UnresolvedLegacy,
                2 => LifecycleTargetResolution::UnregisteredPhysical { instance_id },
                _ => LifecycleTargetResolution::Ambiguous,
            };
            let unresolved = ProcessManager::unresolved_project_availability_reason(&resolution);
            match variant {
                0 => prop_assert_eq!(unresolved, None),
                1 => prop_assert_eq!(unresolved.map(|(c, _)| c), Some("unresolved_legacy_identity")),
                2 => prop_assert_eq!(unresolved.map(|(c, _)| c), Some("unregistered")),
                _ => prop_assert_eq!(unresolved.map(|(c, _)| c), Some("ambiguous_identity")),
            }
        }

        #[test]
        fn prop_availability_start_superseded_classifies_decision_and_pause(
            is_down in any::<bool>(),
            deadline_secs in 1u64..=3600,
            id_seed in 1u128..=32,
        ) {
            let instance_id = test_instance_id(id_seed);
            let now = UNIX_EPOCH + Duration::from_secs(100);
            let decision = if is_down {
                ConvergenceDecision::EnsureDown
            } else {
                ConvergenceDecision::PreserveRuntimeUntil {
                    deadline: UNIX_EPOCH + Duration::from_secs(deadline_secs),
                }
            };
            let snapshot = ProjectAvailability::default();
            let superseded = ProcessManager::availability_start_superseded(
                instance_id,
                decision,
                &snapshot,
                now,
            );
            prop_assert_eq!(superseded.decision, decision);
            prop_assert!(!superseded.to_string().is_empty());
        }
    }
}
