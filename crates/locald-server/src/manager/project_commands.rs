use super::availability_runtime::{
    AvailabilityRetryMode, AvailabilityRuntime, AvailabilityStartSuperseded,
};
use super::lifecycle_transactions::ProjectReadProjection;
use super::project_projection::{AvailabilityReasonInput, build_availability_reasons};
use super::service_projection::format_https_domain_url;
use super::{
    PROXY_READINESS_TIMEOUT, ProcessManager, SERVICE_READINESS_TIMEOUT,
    domain_target_remains_compatible,
};
use crate::lifecycle_transaction::{
    CatalogTransactionImages, LifecycleTransaction, LifecycleTransactionKind,
};
use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
#[cfg(test)]
use locald_core::EnsureDemandResult;
use locald_core::ipc::{
    BootEvent, EnsureProjectResult, EnsureProjectState, EnsureProjectSuperseded,
    EnsuredServiceStatus,
};
use locald_core::state::{HealthStatus, ServiceState};
use locald_core::{
    AgentConversationKey, AvailabilityBatch, AvailabilityBatchOperation, CatalogPresence,
    ConvergenceDecision, DemandKey, DemandKind, DomainName, DomainTarget, ProjectAvailability,
    ProjectInstanceId, ProjectLifecycleState, RenewDemandResult, availability_path,
};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(super) enum EnsureProjectIntent {
    Demand(DemandKey),
    DemandRespectingPause(DemandKey),
    KeepAvailable,
}

impl ProcessManager {
    async fn availability_always_on_or(
        &self,
        instance_id: ProjectInstanceId,
        fallback_pinned: bool,
    ) -> Result<bool> {
        let availability_file = availability_path(self.availability.data_dir(), instance_id);
        let availability_exists = tokio::fs::try_exists(&availability_file)
            .await
            .with_context(|| {
                format!(
                    "failed to inspect availability state `{}`",
                    availability_file.display()
                )
            })?;
        if availability_exists {
            let mut availability = self.availability.load(instance_id).await?;
            Ok(availability.snapshot().await?.always_on())
        } else {
            Ok(fallback_pinned)
        }
    }

    pub async fn registry_list(&self) -> Result<Vec<locald_core::registry::ProjectEntry>> {
        let projects = self.publication.registry().lock().await.project_entries();
        let mut resolved = Vec::with_capacity(projects.len());
        for project in projects {
            let (canonical, resolution) = self.project_read_projection(&project.path).await;
            let entry = match resolution {
                ProjectReadProjection::Catalogued(record) => {
                    let pinned = self
                        .availability_always_on_or(record.instance_id, record.pinned)
                        .await?;
                    locald_core::registry::ProjectEntry {
                        path: canonical,
                        name: record.display_name,
                        pinned,
                        last_seen: record.last_seen,
                    }
                }
                ProjectReadProjection::UnresolvedLegacy => project,
                ProjectReadProjection::UnregisteredPhysical | ProjectReadProjection::Ambiguous => {
                    locald_core::registry::ProjectEntry {
                        path: canonical,
                        name: None,
                        pinned: false,
                        last_seen: project.last_seen,
                    }
                }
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

    /// Acquire or renew an ambient editor demand while respecting an explicit
    /// project Pause barrier.
    pub(super) async fn ensure_project_respecting_pause(
        &self,
        project_path: PathBuf,
        demand: DemandKey,
    ) -> Result<EnsureProjectResult> {
        self.ensure_project_with_intent(
            project_path,
            EnsureProjectIntent::DemandRespectingPause(demand),
            None,
            None,
            false,
            None,
        )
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

    pub(super) async fn ensure_project_for_start(
        &self,
        project_path: PathBuf,
        trusted_launch_path: Option<String>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
    ) -> Result<()> {
        let canonical = Self::canonicalize_path(&project_path);
        self.admit_and_converge_project(
            canonical,
            EnsureProjectIntent::Demand(DemandKey::manual_cli()),
            trusted_launch_path,
            event_tx,
            verbose,
            None,
            false,
        )
        .await
        .map(|_| ())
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
        self.run_admitted_availability_transition(|| {
            self.admit_and_converge_project(
                canonical,
                intent,
                trusted_launch_path,
                event_tx,
                verbose,
                agent_conversation,
                true,
            )
        })
        .await?
        .context("ensured project did not build a status projection")
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_and_converge_project(
        &self,
        canonical: PathBuf,
        intent: EnsureProjectIntent,
        trusted_launch_path: Option<String>,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        agent_conversation: Option<AgentConversationKey>,
        require_ready_projection: bool,
    ) -> Result<Option<EnsureProjectResult>> {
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
        if matches!(&intent, EnsureProjectIntent::DemandRespectingPause(_))
            && self.availability.record_exists(instance_id).await?
        {
            let availability = self
                .availability
                .load(instance_id)
                .await?
                .snapshot()
                .await?;
            if availability.is_paused() {
                drop(publication_guard);
                drop(pending_initial);
                return Err(Self::availability_start_superseded(
                    instance_id,
                    ConvergenceDecision::EnsureDown,
                    &availability,
                    self.availability.now(),
                )
                .into());
            }
        }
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
            EnsureProjectIntent::Demand(demand)
            | EnsureProjectIntent::DemandRespectingPause(demand) => {
                AvailabilityBatchOperation::EnsureDemand(demand)
            }
        });
        let durability_error = self
            .commit_project_lifecycle_change_locked(&publication_guard, target, &batch, |_| false)
            .await?;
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
        let outcome =
            AvailabilityRuntime::surface_availability_durability(convergence, durability_error)?;
        if !require_ready_projection {
            drop(pending_initial);
            return Ok(None);
        }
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
        Ok(Some(result))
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
                status
                    .domain
                    .as_ref()
                    .map(|domain| format_https_domain_url(domain, advertised_https_port))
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
                    demand.safe_label(),
                    pause_through_generation.is_none_or(|pause| demand.generation() > pause),
                )
            })
            .collect::<Vec<_>>();
        let reasons = build_availability_reasons(&AvailabilityReasonInput {
            presence: CatalogPresence::Active,
            state,
            desired: availability.desired_up_at(now),
            paused,
            always_on: availability.always_on(),
            has_convergence_error: availability.last_convergence_error().is_some(),
            suppressed_count: 0,
            live_demands: &live_demands,
        });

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
    #[cfg(test)]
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
            // Extending an already-live lease does not transition desired
            // availability, so avoid blocking passive 30s heartbeats behind
            // per-instance runtime locks and host syncs.
            if matches!(result, Some(RenewDemandResult::Renewed(_))) {
                AvailabilityRuntime::surface_availability_durability(Ok(()), durability_error)?;
                return Ok(true);
            }
            let convergence = self
                .converge_managed_instance_automatic(instance_id, None, false, false)
                .await;
            AvailabilityRuntime::surface_availability_durability(convergence, durability_error)?;
            Ok(false)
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
                AvailabilityRuntime::surface_availability_durability(cleanup, durability_error)?;
                return Ok(
                    changed.expect("successful availability publication returns its change result")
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
    #[cfg(test)]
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
        if let Some(mut target) = target {
            target
                .catalog_target
                .unregister_instance(target.instance_id)?;
            let surviving_paths = Self::catalog_paths(&target.catalog_target);
            retired_paths.retain(|path| !surviving_paths.contains(path));
            self.stop_project_instance_locked(target.instance_id)
                .await?;
            let batch = AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::Retire);
            let transaction = self
                .prepare_project_lifecycle_transaction(target, &batch)
                .await?;
            self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
                .await?;
        } else {
            let (catalog_base, mut catalog_target) = {
                let registry = self.publication.registry().lock().await;
                (registry.clone(), registry.clone())
            };
            catalog_target.unregister_project(&canonical)?;
            let surviving_paths = Self::catalog_paths(&catalog_target);
            retired_paths.retain(|path| !surviving_paths.contains(path));
            self.stop_project_locked(&canonical).await?;
            self.publish_catalog_transition_locked(
                &publication_guard,
                catalog_base,
                catalog_target,
            )
            .await
            .into_result()?;
        }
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
            self.services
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
            self.services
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
        Ok(())
    }

    pub(super) fn registry_set_always_on<'a>(
        &'a self,
        path: &'a Path,
        enabled: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.ensure_accepting_lifecycle_requests()?;
            let canonical = Self::canonicalize_path(path);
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
                self.publish_catalog_transition_locked(
                    &publication_guard,
                    catalog_base,
                    catalog_target,
                )
                .await
                .into_result()?;
                drop(publication_guard);
                return Ok(());
            };
            let publication_guard = self.publication.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let resolution = self.resolve_lifecycle_target(&canonical).await?;
            anyhow::ensure!(
                resolution.identity() == expected_resolution,
                "project identity changed during Always On update"
            );
            let target = resolution
                .into_mutation_target(&canonical, "Always On update")?
                .context("Project not found in registry")?;
            let instance_id = target.instance_id;
            let effective_at = self.availability.now();
            let batch = AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::SetAlwaysOn(enabled));
            let durability_error = self
                .commit_project_lifecycle_change_locked(
                    &publication_guard,
                    target,
                    &batch,
                    |was_paused| !enabled && was_paused,
                )
                .await?;
            drop(publication_guard);
            let convergence = if enabled {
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
                .await
            } else {
                self.converge_managed_instance_automatic(instance_id, None, false, false)
                    .await
            };
            AvailabilityRuntime::surface_availability_durability(convergence, durability_error)?;
            Ok(())
        })
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn registry_clean(&self) -> Result<usize> {
        self.registry_clean_retaining(&BTreeSet::new()).await
    }

    #[allow(clippy::significant_drop_tightening)]
    pub(super) async fn registry_clean_retaining(
        &self,
        extra_retained: &BTreeSet<ProjectInstanceId>,
    ) -> Result<usize> {
        self.ensure_accepting_lifecycle_requests()?;
        let initial_catalog = self.publication.snapshot_catalog().await;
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

        // Recover any birth-verified previous processes recorded in `state.json`
        // before pruning candidate instances (such as a NonGit project converted
        // to Git after an unclean exit). Retain any instance whose previous
        // workloads cannot be confirmed stopped so cleanup never abandons live
        // processes.
        let mut unrecovered_retained = BTreeSet::new();
        for instance_id in &initial_instance_ids {
            if extra_retained.contains(instance_id) {
                continue;
            }
            if let Err(error) = self
                .recover_previous_processes_for_instance(*instance_id, true)
                .await
            {
                tracing::warn!(
                    "Retaining project instance {instance_id} during registry clean because previous processes could not be confirmed stopped: {error:#}"
                );
                unrecovered_retained.insert(*instance_id);
            }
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

        let catalog_base = publication_guard
            .revalidate_catalog_coverage(
                &initial_instance_ids,
                &transition_paths,
                Self::catalog_paths,
            )
            .await?;

        let mut catalog_target = catalog_base.clone();
        let mut retained_always_on = extra_retained.clone();
        retained_always_on.extend(unrecovered_retained);
        for (instance_id, record) in &catalog_base.instances {
            if retained_always_on.contains(instance_id)
                || self
                    .availability_always_on_or(*instance_id, record.pinned)
                    .await?
            {
                retained_always_on.insert(*instance_id);
            }
        }
        let count = catalog_target.prune_missing_projects_retaining(&retained_always_on)?;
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
        let transaction = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_at,
            Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
            prepared_availability,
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
        for instance_id in &removed_instance_ids {
            self.clear_project_verification_state(*instance_id);
        }
        self.persist_state().await;
        drop(publication_guard);
        drop(runtime_projection_guard);
        drop(transition_guards);
        drop(availability_guards);
        Ok(count)
    }

    /// Forget one specific catalogued project instance by exact ID while
    /// preserving its on-disk project data and never touching any replacement
    /// checkout that may now occupy its former path.
    #[allow(clippy::significant_drop_tightening)]
    pub async fn registry_forget(&self, instance_id: ProjectInstanceId) -> Result<bool> {
        self.ensure_accepting_lifecycle_requests()?;
        let initial_catalog = self.publication.snapshot_catalog().await;
        let Some(initial_record) = initial_catalog.instances.get(&instance_id) else {
            return Ok(false);
        };
        let coordinator = self.availability.coordinator(instance_id).await;
        let _availability_guard = coordinator.runtime.clone().lock_owned().await;

        // Recover any birth-verified previous processes/containers recorded in
        // `state.json` before retiring the instance, without running
        // generated-file cleanup against a potentially replaced checkout.
        self.recover_previous_processes_for_instance(instance_id, true)
            .await?;

        let mut transition_paths =
            BTreeSet::from([Self::canonicalize_path(&initial_record.last_known_path)]);
        if let Some(current) = &initial_record.current_path {
            transition_paths.insert(Self::canonicalize_path(current));
        }
        transition_paths.extend(
            self.services
                .lock()
                .await
                .values()
                .filter(|service| service.instance_id == instance_id)
                .map(|service| Self::canonicalize_path(&service.path)),
        );
        let transition_guards = self.lock_config_transition_paths(&transition_paths).await;
        let runtime_projection_guard = self.runtime_projection_lock.read().await;
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;

        let catalog_base = self.publication.registry().lock().await.clone();
        let Some(record) = catalog_base.instances.get(&instance_id) else {
            return Ok(false);
        };
        let mut instance_paths = HashSet::from([Self::canonicalize_path(&record.last_known_path)]);
        if let Some(current) = &record.current_path {
            instance_paths.insert(Self::canonicalize_path(current));
        }
        anyhow::ensure!(
            instance_paths
                .iter()
                .all(|path| transition_paths.contains(path)),
            "project paths changed while forgetting instance {instance_id}; retry the command"
        );

        let mut catalog_target = catalog_base.clone();
        if !catalog_target.unregister_instance(instance_id)? {
            return Ok(false);
        }
        let surviving_paths = Self::catalog_paths(&catalog_target);
        let retired_paths = instance_paths
            .into_iter()
            .filter(|path| !surviving_paths.contains(path))
            .collect::<HashSet<_>>();

        self.stop_project_instance_locked(instance_id).await?;

        let effective_at = self.availability.now();
        let prepared_availability = if self.availability.record_exists(instance_id).await? {
            let mut availability = self.availability.load(instance_id).await?;
            vec![
                availability
                    .prepare_batch(
                        &AvailabilityBatch::new(effective_at)
                            .with_operation(AvailabilityBatchOperation::Retire),
                    )
                    .await?,
            ]
        } else {
            Vec::new()
        };
        let transaction = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_at,
            Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
            prepared_availability,
        )?;
        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;

        let removed_set = HashSet::from([instance_id]);
        self.retire_config_reload_paths(retired_paths, removed_set.clone())
            .await;
        {
            let mut services = self.services.lock().await;
            services.retain(|_, service| service.instance_id != instance_id);
            self.retire_log_buffers_for_instance(instance_id);
        }
        self.services
            .listener_runtimes()
            .lock()
            .await
            .retain(|key, _| key.instance() != instance_id);
        self.availability
            .remove_suppressions_for_instances(&removed_set)
            .await;
        self.clear_project_verification_state(instance_id);
        self.persist_state().await;
        drop(publication_guard);
        drop(runtime_projection_guard);
        drop(transition_guards);
        Ok(true)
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
                0 => ProjectReadProjection::Catalogued(
                    super::super::lifecycle_transactions::ProjectReadRecord {
                        instance_id,
                        path,
                        display_name: None,
                        presence: CatalogPresence::Active,
                        pinned: false,
                        last_seen: UNIX_EPOCH,
                    },
                ),
                1 => ProjectReadProjection::UnresolvedLegacy,
                2 => ProjectReadProjection::UnregisteredPhysical,
                _ => ProjectReadProjection::Ambiguous,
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
