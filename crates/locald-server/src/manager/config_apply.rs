use super::availability_runtime::PendingInitialAvailabilityGuard;
use super::catalog_publication_store::PublicationGuard;
use super::publisher_runtime::PublisherColdAdmission;
use super::service_reconcile::{ConfigTransitionPlan, PrepublicationStopOptions};
#[cfg(test)]
use super::test_hooks::{HookPoint, TestCounter};
use super::{CataloguedLifecycleTarget, ProcessManager, SERVICE_READINESS_TIMEOUT};
use crate::config_loader::ConfigLoader;
use crate::generated_files::PreparedGeneratedFileSet;
#[cfg(feature = "experimental-plugins")]
use crate::plugins;
use crate::port_allocator::PortGuard;
use crate::publication::PublisherCandidateAcquisitionPreparation;
use anyhow::{Context, Result};
use locald_core::config::{LocaldConfig, ServiceConfig};
use locald_core::ipc::BootEvent;
use locald_core::registry::Registry;
use locald_core::service::ServiceKey;
use locald_core::{
    AgentConversationKey, AvailabilityBatch, DomainIndex, ProjectDiscovery, ProjectInstanceId,
};
use locald_publisher_protocol as publisher_protocol;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Clone, Copy, Debug)]
pub(super) enum ConfigIdentityExpectation {
    Existing(ProjectInstanceId),
    Initial(ConfigPhysicalIdentity),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ConfigPhysicalIdentity {
    Git(ProjectInstanceId),
    NonGit,
}

impl ConfigPhysicalIdentity {
    pub(super) fn from_discovery(discovery: &ProjectDiscovery) -> Self {
        match discovery {
            ProjectDiscovery::Git { resolved, .. } => {
                Self::Git(resolved.identity.project_instance_id)
            }
            ProjectDiscovery::NonGit { .. } => Self::NonGit,
        }
    }
}

impl ConfigIdentityExpectation {
    pub(super) const fn expected_instance_id(self) -> Option<ProjectInstanceId> {
        match self {
            Self::Existing(instance_id)
            | Self::Initial(ConfigPhysicalIdentity::Git(instance_id)) => Some(instance_id),
            Self::Initial(ConfigPhysicalIdentity::NonGit) => None,
        }
    }

    pub(super) const fn requires_existing_catalog(self) -> bool {
        matches!(self, Self::Existing(_))
    }

    pub(super) const fn is_initial(self) -> bool {
        matches!(self, Self::Initial(_))
    }

    pub(super) const fn initial_physical_identity(self) -> Option<ConfigPhysicalIdentity> {
        match self {
            Self::Initial(identity) => Some(identity),
            Self::Existing(_) => None,
        }
    }
}

pub(super) struct ConfigApplyOutcome {
    pub(super) instance_id: ProjectInstanceId,
    pub(super) pending_initial: Option<PendingInitialAvailabilityGuard>,
    pub(super) publisher_preparation: Option<PublisherCandidateAcquisitionPreparation>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ConfigApplyOptions<'a> {
    pub(super) start_services: bool,
    pub(super) service_activation: Option<&'a str>,
    pub(super) service_readiness_timeout: std::time::Duration,
    pub(super) share_service_readiness_budget: bool,
    pub(super) agent_conversation: Option<&'a AgentConversationKey>,
    pub(super) preserve_projection_for_config: Option<&'a LocaldConfig>,
    pub(super) publisher_cold_admission: Option<PublisherColdAdmission<'a>>,
}

impl<'a> ConfigApplyOptions<'a> {
    pub(super) const fn foreground(
        start_services: bool,
        service_activation: Option<&'a str>,
    ) -> Self {
        Self {
            start_services,
            service_activation,
            service_readiness_timeout: SERVICE_READINESS_TIMEOUT,
            share_service_readiness_budget: false,
            agent_conversation: None,
            preserve_projection_for_config: None,
            publisher_cold_admission: None,
        }
    }

    pub(super) const fn start_all_with_readiness_timeout(
        service_readiness_timeout: std::time::Duration,
        share_service_readiness_budget: bool,
    ) -> Self {
        Self {
            start_services: true,
            service_activation: None,
            service_readiness_timeout,
            share_service_readiness_budget,
            agent_conversation: None,
            preserve_projection_for_config: None,
            publisher_cold_admission: None,
        }
    }

    pub(super) const fn with_agent_conversation(
        mut self,
        agent_conversation: &'a AgentConversationKey,
    ) -> Self {
        self.agent_conversation = Some(agent_conversation);
        self
    }

    pub(super) const fn preserving_projection_for(mut self, config: &'a LocaldConfig) -> Self {
        self.preserve_projection_for_config = Some(config);
        self
    }

    pub(super) const fn with_publisher_cold_admission(
        mut self,
        admission: PublisherColdAdmission<'a>,
    ) -> Self {
        self.publisher_cold_admission = Some(admission);
        self
    }
}

struct LoadedConfigForApply {
    path: PathBuf,
    physical_identity_before_config: ConfigPhysicalIdentity,
    config: LocaldConfig,
    dot_env_vars: HashMap<String, String>,
    plugin_port_guards: Vec<PortGuard>,
    preserve_configuration_projection: bool,
    sorted_services: Vec<String>,
    service_stop_suppressions: HashSet<ServiceKey>,
    advertised_https_port: Option<u16>,
}

struct PreparedCatalogRegistration {
    is_linked_worktree: bool,
    catalog_base: Registry,
    candidate: Registry,
    instance_id: ProjectInstanceId,
    domain_slug: Option<String>,
    service_activation: Option<HashSet<ServiceKey>>,
    desired_service_names: HashSet<ServiceKey>,
    trusted_launch_path: Option<String>,
    generated_start_candidates: Vec<(ServiceKey, String)>,
    pending_initial: Option<PendingInitialAvailabilityGuard>,
    published_service_list_changed: bool,
    publisher_preparation: Option<PublisherCandidateAcquisitionPreparation>,
}

enum PreparedCatalogStep {
    Joined(ConfigApplyOutcome),
    Proceed(Box<PreparedCatalogRegistration>),
}

struct CommittedConfigPublication {
    commit_result: Result<()>,
    instance_id: ProjectInstanceId,
    reusable_service_envs: HashMap<ServiceKey, HashMap<String, String>>,
    prepared_generated_files: HashMap<ServiceKey, PreparedGeneratedFileSet>,
    pending_initial: Option<PendingInitialAvailabilityGuard>,
    trusted_launch_path: Option<String>,
    service_activation: Option<HashSet<ServiceKey>>,
    publisher_preparation: Option<PublisherCandidateAcquisitionPreparation>,
}

impl ProcessManager {
    #[cfg(test)]
    pub async fn apply_config(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
    ) -> Result<()> {
        self.apply_config_for_instance(path, event_tx, verbose, None, false)
            .await
    }

    pub(super) async fn apply_config_for_instance(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        expected_instance: Option<ProjectInstanceId>,
        reject_forgotten: bool,
    ) -> Result<()> {
        self.apply_config_for_instance_with_options(
            path,
            event_tx,
            verbose,
            expected_instance,
            reject_forgotten,
            ConfigApplyOptions::foreground(true, None),
        )
        .await
    }

    pub(super) async fn apply_config_for_instance_with_options(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        expected_instance: Option<ProjectInstanceId>,
        reject_forgotten: bool,
        options: ConfigApplyOptions<'_>,
    ) -> Result<()> {
        if let Some(instance_id) = expected_instance {
            self.ensure_project_verified(instance_id).await?;
        }
        let transition = self.acquire_locator_transition(&path).await;
        if reject_forgotten
            && self
                .watch_cleanup
                .is_path_forgotten(transition.path())
                .await
        {
            return Ok(());
        }
        self.apply_config_locked(
            transition.path_buf(),
            event_tx,
            verbose,
            expected_instance.map(ConfigIdentityExpectation::Existing),
            options,
        )
        .await
        .map(|_| ())
    }

    async fn load_and_validate_config_for_apply(
        &self,
        path: PathBuf,
        event_tx: Option<&tokio::sync::mpsc::Sender<BootEvent>>,
        expected_instance: Option<ConfigIdentityExpectation>,
        preserve_projection_for_config: Option<&LocaldConfig>,
        publisher_cold_admission: Option<PublisherColdAdmission<'_>>,
    ) -> Result<LoadedConfigForApply> {
        self.ensure_accepting_lifecycle_requests()?;
        self.publisher
            .ensure_cold_admission_current(publisher_cold_admission)?;
        let discovery_before_config = self
            .publisher
            .await_cold_admission(
                publisher_cold_admission,
                self.discover_config_project(path.clone()),
            )
            .await??;
        let physical_identity_before_config =
            ConfigPhysicalIdentity::from_discovery(&discovery_before_config);
        if let Some(expected_initial) =
            expected_instance.and_then(ConfigIdentityExpectation::initial_physical_identity)
        {
            anyhow::ensure!(
                physical_identity_before_config == expected_initial,
                "project identity changed before initial config loading"
            );
        }
        if let Some(tx) = event_tx {
            let _ = tx
                .send(BootEvent::StepStarted {
                    id: "config".to_string(),
                    description: "Loading configuration".to_string(),
                })
                .await;
        }

        #[cfg(test)]
        if publisher_cold_admission.is_some() {
            self.test_hooks.inc(TestCounter::PublisherPrevalidationWork);
        }
        #[allow(unused_mut)]
        let (mut config, dot_env_vars) = self
            .publisher
            .await_cold_admission(publisher_cold_admission, self.load_managed_config(&path))
            .await??;

        #[cfg(feature = "experimental-plugins")]
        let plugin_port_guards = {
            // Apply plugins to configuration
            // Plugin discovery and application failures are logged but do not fail startup
            // The returned guards keep plugin-allocated ports reserved until services bind
            self.publisher
                .ensure_cold_admission_current(publisher_cold_admission)?;
            let mut guards =
                match plugins::apply_plugins_to_config(&mut config, &path, &self.port_allocator) {
                    Ok(guards) => guards,
                    Err(e) => {
                        warn!("Plugin processing failed: {}", e);
                        Vec::new()
                    }
                };
            self.publisher
                .ensure_cold_admission_current(publisher_cold_admission)?;
            // Release plugin guard listeners so services can bind to their allocated ports.
            // Guards still track ports as pending until they drop at end of scope.
            for guard in &mut guards {
                guard.release_listener();
            }
            guards
        };
        #[cfg(not(feature = "experimental-plugins"))]
        let plugin_port_guards: Vec<crate::port_allocator::PortGuard> = Vec::new();
        let preserve_configuration_projection = preserve_projection_for_config
            .is_some_and(|admitted_config| admitted_config == &config);

        // Validate the complete post-plugin configuration before publishing
        // identity or domain ownership.
        ConfigLoader::validate_service_names(&config)?;
        let sorted_services = ConfigLoader::resolve_startup_order(&config)?
            .into_iter()
            .filter(|service_name| !config.services[service_name].is_published())
            .collect::<Vec<_>>();
        ConfigLoader::validate_listener_declarations(&config)?;
        crate::generated_files::validate_declarations(&config)?;
        for (service_name, service_config) in &config.services {
            let (effective_env, _) =
                Self::effective_service_env(&config, &dot_env_vars, service_config, None);
            ConfigLoader::validate_env_references(&effective_env, &config, service_name)
                .with_context(|| {
                    format!("service `{service_name}` contains an invalid environment reference")
                })?;
        }
        let service_stop_suppressions = self
            .publisher
            .await_cold_admission(
                publisher_cold_admission,
                self.availability.service_stop_suppressions().lock(),
            )
            .await?
            .clone();
        let advertised_https_port = if config.services.values().any(ServiceConfig::is_published) {
            Some(
                self.publisher
                    .await_cold_admission(publisher_cold_admission, self.proxy_ports.lock())
                    .await?
                    .1
                    .context("published services require an advertised HTTPS proxy listener")?,
            )
        } else {
            None
        };
        #[cfg(test)]
        self.publisher
            .await_cold_admission(
                publisher_cold_admission,
                self.wait_at_hook(HookPoint::ConfigPublication),
            )
            .await?;

        Ok(LoadedConfigForApply {
            path,
            physical_identity_before_config,
            config,
            dot_env_vars,
            plugin_port_guards,
            preserve_configuration_projection,
            sorted_services,
            service_stop_suppressions,
            advertised_https_port,
        })
    }

    async fn prepare_candidate_catalog_and_reserve_publisher(
        &self,
        loaded: &LoadedConfigForApply,
        expected_instance: Option<ConfigIdentityExpectation>,
        options: ConfigApplyOptions<'_>,
    ) -> Result<PreparedCatalogStep> {
        let LoadedConfigForApply {
            path,
            physical_identity_before_config,
            config,
            dot_env_vars,
            preserve_configuration_projection,
            service_stop_suppressions,
            advertised_https_port,
            ..
        } = loaded;
        let ConfigApplyOptions {
            start_services,
            service_activation,
            agent_conversation,
            publisher_cold_admission,
            ..
        } = options;

        // Discovery and project preparation may wait on this checkout. They do
        // not own the shared publication boundary; another project can finish
        // its configuration while this one is still being inspected.
        let discovery = self
            .publisher
            .await_cold_admission(
                publisher_cold_admission,
                self.discover_config_project(path.clone()),
            )
            .await??;
        let physical_identity_at_publication = ConfigPhysicalIdentity::from_discovery(&discovery);
        anyhow::ensure!(
            physical_identity_at_publication == *physical_identity_before_config,
            "project identity changed while loading configuration"
        );
        let initial_registration =
            expected_instance.is_some_and(ConfigIdentityExpectation::is_initial);
        let is_linked_worktree = discovery.is_linked_worktree();
        let catalog_base = self
            .publisher
            .await_cold_admission(publisher_cold_admission, self.publication.registry().lock())
            .await?
            .clone();
        // Registration also checks historical locator conflicts. Keep its
        // native filesystem work off both the executor and shared locks.
        let mut candidate = catalog_base.clone();
        let registration_discovery = discovery.clone();
        let display_name = config.project.name.clone();
        let known_instance = expected_instance
            .filter(|expectation| expectation.requires_existing_catalog())
            .and_then(ConfigIdentityExpectation::expected_instance_id);
        let permit = self
            .publisher
            .await_cold_admission(
                publisher_cold_admission,
                self.acquire_config_discovery_slot(),
            )
            .await??;
        let registration = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let instance_id = if let Some(instance_id) = known_instance {
                candidate.refresh_project_at_known_locator(
                    instance_id,
                    registration_discovery,
                    Some(display_name),
                )?
            } else {
                candidate.register_project(registration_discovery, Some(display_name))?
            };
            Ok::<_, anyhow::Error>((candidate, instance_id))
        });
        let (mut candidate, instance_id) = self
            .publisher
            .await_cold_admission(publisher_cold_admission, registration)
            .await???;
        let previous_published_projection =
            Self::admitted_published_service_projection(&catalog_base, instance_id);
        let previous_display_name = catalog_base
            .instances
            .get(&instance_id)
            .and_then(|record| record.display_name.clone());
        let candidate_display_name = candidate
            .instances
            .get(&instance_id)
            .and_then(|record| record.display_name.clone());
        if let Some(agent_conversation) = agent_conversation {
            candidate
                .bind_agent_conversation(agent_conversation.clone(), instance_id)
                .context(
                    "ambient agent conversation is already bound to another project instance",
                )?;
        }
        let domain_slug =
            candidate.ensure_worktree_domain_slug(instance_id, is_linked_worktree, None)?;
        if config
            .worktrees
            .as_ref()
            .and_then(|worktrees| worktrees.domain.as_ref())
            .is_some()
        {
            warn!(
                "project `{}` uses deprecated `[worktrees].domain`; locald now preserves its automatically allocated worktree domain",
                config.project.name
            );
        }
        let service_activation = service_activation
            .map(|selected| Self::service_activation_closure(instance_id, config, selected))
            .transpose()?;
        let desired_service_names = config
            .services
            .iter()
            .filter(|(_, service_config)| !service_config.is_published())
            .map(|(service_name, _)| Self::service_key(instance_id, service_name.clone()))
            .collect::<HashSet<_>>();
        let trusted_launch_path = self
            .publisher
            .await_cold_admission(
                publisher_cold_admission,
                self.trusted_launch_path_if_present(instance_id),
            )
            .await??;
        let mut generated_start_candidates = Vec::new();
        if start_services {
            for (service_name, service_config) in &config.services {
                if service_config.is_published() {
                    continue;
                }
                let key = Self::service_key(instance_id, service_name.clone());
                let remains_stopped = service_stop_suppressions.contains(&key)
                    && !service_activation
                        .as_ref()
                        .is_some_and(|activated| activated.contains(&key));
                if remains_stopped {
                    continue;
                }
                let (effective_env, _) = Self::effective_service_env(
                    config,
                    dot_env_vars,
                    service_config,
                    trusted_launch_path.as_deref(),
                );
                Self::ensure_host_launch_context(
                    &config.project.name,
                    service_name,
                    service_config,
                    &effective_env,
                )?;
                generated_start_candidates.push((key, service_name.clone()));
            }
        }
        if let Some(expectation) = expected_instance {
            if expectation.requires_existing_catalog() {
                let expected_instance = expectation
                    .expected_instance_id()
                    .expect("existing config expectation has an instance ID");
                anyhow::ensure!(
                    catalog_base.instances.contains_key(&expected_instance),
                    "project instance {expected_instance} is no longer catalogued"
                );
            }
            if let Some(expected_instance) = expectation.expected_instance_id() {
                anyhow::ensure!(
                    instance_id == expected_instance,
                    "project identity changed while applying config: expected {expected_instance}, discovered {instance_id}"
                );
            }
        }
        let pending_initial = if initial_registration {
            Some(self.availability.begin_pending_initial(instance_id)?)
        } else {
            None
        };
        let claims = Self::build_domain_claims(instance_id, config, domain_slug.as_deref())?;
        let mut published_admissions = match advertised_https_port {
            Some(port) => {
                Self::build_published_service_admissions(instance_id, config, &claims, *port)?
            }
            None => Vec::new(),
        };
        published_admissions.sort_by(|left, right| left.service_name.cmp(&right.service_name));
        let has_published_projection =
            !previous_published_projection.is_empty() || !published_admissions.is_empty();
        let published_service_list_changed = previous_published_projection != published_admissions
            || (has_published_projection && previous_display_name != candidate_display_name);
        if !preserve_configuration_projection
            || !candidate.configuration_projection_matches(
                instance_id,
                claims.clone(),
                published_admissions.clone(),
            )?
        {
            candidate.replace_configuration_projection(
                instance_id,
                claims,
                published_admissions,
            )?;
        }
        let publisher_preparation = if let Some(admission) = publisher_cold_admission {
            if admission.key.instance() != instance_id {
                return Err(anyhow::Error::new(publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::ProjectInstanceMismatch,
                    "the validated catalog candidate belongs to a different project instance",
                    Some("resolve the project through locald again before retrying".to_owned()),
                )));
            }
            let declaration = match candidate
                .published_declaration_by_key(admission.key)
                .cloned()
            {
                Some(declaration) => declaration,
                None => {
                    let service_exists = config
                        .services
                        .keys()
                        .any(|service_name| service_name.as_str() == admission.key.name().as_str());
                    let (code, message, action) = if service_exists {
                        (
                            publisher_protocol::StableErrorCode::ServiceNotPublished,
                            format!(
                                "service `{}` is managed by locald but has no published declaration",
                                admission.key.name()
                            ),
                            Some(
                                "mark the service as published in locald.toml, then retry"
                                    .to_owned(),
                            ),
                        )
                    } else {
                        (
                            publisher_protocol::StableErrorCode::ServiceNotFound,
                            format!(
                                "service `{}` does not exist in the validated project configuration",
                                admission.key.name()
                            ),
                            Some(
                                "use an exact service name from the project's locald.toml"
                                    .to_owned(),
                            ),
                        )
                    };
                    return Err(anyhow::Error::new(publisher_protocol::ProtocolError::new(
                        code, message, action,
                    )));
                }
            };
            if !self
                .publisher
                .begin_operations()
                .mark_validated(admission.key, admission.operation_id)
            {
                return Err(anyhow::Error::new(publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::OperationCanceled,
                    "publisher preparation is no longer current after declaration validation",
                    None,
                )));
            }
            let preparation = self
                .publisher
                .authority()
                .reserve_candidate_acquisition(
                    admission.deadline,
                    declaration,
                    admission.principal.clone(),
                    admission.replacement,
                )
                .await
                .map_err(anyhow::Error::new)?;
            let waiter = match &preparation {
                PublisherCandidateAcquisitionPreparation::Required(permit) => {
                    permit.completion_waiter()
                }
                PublisherCandidateAcquisitionPreparation::Joined(waiter) => waiter.clone(),
            };
            self.publisher.monitor_candidate_preparation(
                admission.key.clone(),
                admission.operation_id,
                waiter,
            );
            Some(preparation)
        } else {
            None
        };

        if publisher_preparation.as_ref().is_some_and(|preparation| {
            matches!(
                preparation,
                PublisherCandidateAcquisitionPreparation::Joined(_)
            )
        }) {
            return Ok(PreparedCatalogStep::Joined(ConfigApplyOutcome {
                instance_id,
                pending_initial,
                publisher_preparation,
            }));
        }

        Ok(PreparedCatalogStep::Proceed(Box::new(
            PreparedCatalogRegistration {
                is_linked_worktree,
                catalog_base,
                candidate,
                instance_id,
                domain_slug,
                service_activation,
                desired_service_names,
                trusted_launch_path,
                generated_start_candidates,
                pending_initial,
                published_service_list_changed,
                publisher_preparation,
            },
        )))
    }

    async fn prepare_stops_and_commit_config_publication(
        &self,
        loaded: &LoadedConfigForApply,
        mut prepared: PreparedCatalogRegistration,
        expected_instance: Option<ConfigIdentityExpectation>,
        options: ConfigApplyOptions<'_>,
    ) -> Result<CommittedConfigPublication> {
        let mut publisher_preparation = prepared.publisher_preparation.take();
        let post_result = Box::pin(self.run_post_reservation_publication_steps(
            loaded,
            prepared,
            expected_instance,
            options,
            &mut publisher_preparation,
        ))
        .await;
        let mut committed = match post_result {
            Ok(committed) => committed,
            Err(error) => {
                self.publisher
                    .fail_candidate_after_config_error(&mut publisher_preparation, &error)
                    .await;
                return Err(error);
            }
        };
        if let Err(error) = committed.commit_result {
            self.publisher
                .fail_candidate_after_config_error(&mut publisher_preparation, &error)
                .await;
            return Err(error);
        }
        committed.publisher_preparation = publisher_preparation;
        Ok(committed)
    }

    async fn run_post_reservation_publication_steps(
        &self,
        loaded: &LoadedConfigForApply,
        prepared: PreparedCatalogRegistration,
        expected_instance: Option<ConfigIdentityExpectation>,
        options: ConfigApplyOptions<'_>,
        publisher_preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
    ) -> Result<CommittedConfigPublication> {
        let LoadedConfigForApply {
            path,
            physical_identity_before_config,
            config,
            dot_env_vars,
            preserve_configuration_projection,
            sorted_services,
            advertised_https_port,
            ..
        } = loaded;
        let ConfigApplyOptions {
            start_services,
            service_readiness_timeout,
            agent_conversation,
            publisher_cold_admission,
            ..
        } = options;
        let PreparedCatalogRegistration {
            is_linked_worktree,
            catalog_base,
            candidate,
            instance_id,
            domain_slug,
            service_activation,
            desired_service_names,
            trusted_launch_path,
            generated_start_candidates,
            pending_initial,
            published_service_list_changed,
            ..
        } = prepared;

        let initial_registration =
            expected_instance.is_some_and(ConfigIdentityExpectation::is_initial);

        #[cfg(test)]
        if publisher_preparation.is_some() {
            self.publisher
                .await_candidate_convergence(
                    publisher_cold_admission,
                    publisher_preparation,
                    self.wait_at_hook(HookPoint::PublisherCandidateConvergence),
                )
                .await?;
        }
        let candidate_domain_index = Arc::new(candidate.domain_index().clone());

        // Publish declared generated-source paths to the existing project
        // watcher before source preparation can reject this transition.
        // Correcting a malformed or newly created nested source must be
        // enough to retry convergence without another locald.toml edit.
        self.publisher
            .await_candidate_convergence(
                publisher_cold_admission,
                publisher_preparation,
                self.update_generated_source_watches(instance_id, path, config),
            )
            .await?;

        if start_services {
            // Explicit start must recover restored retained projections before
            // preflight, independently of asynchronous watcher delivery. Finish
            // this cleanup without cancellation so failed ownership records
            // are returned to the deferred queue before checking admission again.
            self.retry_deferred_generated_file_cleanups_for_instance(instance_id)
                .await;
            self.publisher.ensure_candidate_convergence_current(
                publisher_cold_admission,
                publisher_preparation.as_ref(),
            )?;
        }

        let mut prepared_start_generated_files = HashMap::new();
        for (key, service_name) in generated_start_candidates {
            let service_config = config
                .services
                .get(&service_name)
                .expect("generated start candidate belongs to the loaded config");
            let allowed_existing = self
                .services
                .lock()
                .await
                .get(&key)
                .and_then(|service| service.generated_files.clone());
            if let Some(prepared_files) = self
                .publisher.await_candidate_convergence(
                    publisher_cold_admission,
                    publisher_preparation,
                    async {
                        crate::generated_files::prepare_for_materialization(
                            self.availability.data_dir(),
                            path,
                            &key,
                            service_config,
                            allowed_existing.as_ref(),
                        )
                        .await
                        .with_context(|| {
                            format!(
                                "failed to prepare generated files for service `{service_name}` before the runtime transition"
                            )
                        })
                    },
                )
                .await??
            {
                prepared_start_generated_files.insert(key, prepared_files);
            }
        }

        // Keep the previous claim set published until every removed or
        // restart-required service has stopped. A failed stop retains both
        // ownership and the retryable service record.
        let ConfigTransitionPlan {
            removed_service_names,
            restart_service_names,
            reusable_service_envs,
            stopped_service_projections,
            prepared_generated_files: planned_generated_files,
        } = Box::pin(self.publisher.await_candidate_convergence(
            publisher_cold_admission,
            publisher_preparation,
            self.prepublication_stop_plan(
                instance_id,
                config,
                candidate_domain_index,
                dot_env_vars,
                trusted_launch_path.as_deref(),
                PrepublicationStopOptions {
                    sorted_services,
                    desired_service_names: &desired_service_names,
                    readiness_probe_budget: service_readiness_timeout,
                    project_path: path,
                },
            ),
        ))
        .await??;
        // Every service that will start was validated before any healthy
        // dependent can be stopped. Active-controller planning may have
        // observed a newer source snapshot, so its preparation wins.
        prepared_start_generated_files.extend(planned_generated_files);
        let prepared_generated_files = prepared_start_generated_files;
        if start_services
            && expected_instance.is_some_and(ConfigIdentityExpectation::requires_existing_catalog)
        {
            self.publisher
                .await_candidate_convergence(
                    publisher_cold_admission,
                    publisher_preparation,
                    self.availability_authorizes_start(instance_id),
                )
                .await??;
        }
        for key in &removed_service_names {
            self.publisher.ensure_candidate_convergence_current(
                publisher_cold_admission,
                publisher_preparation.as_ref(),
            )?;
            info!(
                "Service {} removed from config, stopping before domain publication...",
                key.display_name(&config.project.name)
            );
            self.stop_service_instance_locked(key).await?;
            self.publisher.ensure_candidate_convergence_current(
                publisher_cold_admission,
                publisher_preparation.as_ref(),
            )?;
        }
        for key in &restart_service_names {
            self.publisher.ensure_candidate_convergence_current(
                publisher_cold_admission,
                publisher_preparation.as_ref(),
            )?;
            info!(
                "Service {} changed, stopping before domain publication...",
                key.display_name(&config.project.name)
            );
            self.stop_service_instance_locked(key).await?;
            self.publisher.ensure_candidate_convergence_current(
                publisher_cold_admission,
                publisher_preparation.as_ref(),
            )?;
        }

        // Preparation may have allowed another project to publish. Inspect
        // the checkout before entering the global transaction, then apply
        // this project's prepared change to the current complete catalog.
        let final_discovery = self
            .publisher
            .await_candidate_convergence(
                publisher_cold_admission,
                publisher_preparation,
                self.discover_config_project(path.clone()),
            )
            .await??;
        anyhow::ensure!(
            ConfigPhysicalIdentity::from_discovery(&final_discovery)
                == *physical_identity_before_config,
            "project identity changed while preparing configuration"
        );
        let (catalog_base, candidate, lifecycle_publication_guard) = loop {
            let current_catalog = self.publication.registry().lock().await.clone();
            let original = catalog_base.clone();
            let prepared_candidate = candidate.clone();
            let current = current_catalog.clone();
            let discovery = final_discovery.clone();
            let config = config.clone();
            let domain_slug = domain_slug.clone();
            let conversation = agent_conversation.cloned();
            let advertised_https_port = *advertised_https_port;
            let preserve_configuration_projection = *preserve_configuration_projection;
            let permit = self
                .publisher
                .await_candidate_convergence(
                    publisher_cold_admission,
                    publisher_preparation,
                    self.acquire_config_discovery_slot(),
                )
                .await??;
            let rebase = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                Self::rebase_prepared_config_catalog(
                    &original,
                    &prepared_candidate,
                    &current,
                    discovery,
                    instance_id,
                    &config,
                    domain_slug.as_deref(),
                    advertised_https_port,
                    conversation.as_ref(),
                    preserve_configuration_projection,
                )
            });
            let rebased = self
                .publisher
                .await_candidate_convergence(
                    publisher_cold_admission,
                    publisher_preparation,
                    rebase,
                )
                .await???;
            let guard = self
                .publisher
                .await_candidate_convergence(
                    publisher_cold_admission,
                    publisher_preparation,
                    self.publication.lock(),
                )
                .await?;
            self.ensure_accepting_lifecycle_requests()?;
            self.ensure_lifecycle_publication_available()?;
            if *self.publication.registry().lock().await != current_catalog {
                drop(guard);
                continue;
            }
            break (current_catalog, rebased, guard);
        };
        let _ = is_linked_worktree;
        if start_services
            && expected_instance.is_some_and(ConfigIdentityExpectation::requires_existing_catalog)
        {
            self.availability_authorizes_start_locked(instance_id)
                .await?;
        }
        let (commit_result, published_domain_index) = self
            .commit_catalog_with_publication_guard(
                &lifecycle_publication_guard,
                initial_registration,
                instance_id,
                path,
                catalog_base,
                candidate,
                publisher_cold_admission,
                publisher_preparation,
            )
            .await?;

        // The catalog rename is the ownership commit point. Synchronize hosts
        // from that exact snapshot even when the parent-directory fsync reports
        // PublishedNotDurable, then surface the durability result. Removed
        // service records leave runtime state at the same publication point.
        let persisted_state_after_drop =
            if let Some(published_domain_index) = published_domain_index {
                self.apply_committed_service_projections(
                    path,
                    config,
                    published_domain_index,
                    &reusable_service_envs,
                    &stopped_service_projections,
                    &removed_service_names,
                    published_service_list_changed,
                )
                .await;
                true
            } else {
                false
            };
        drop(lifecycle_publication_guard);
        if persisted_state_after_drop {
            self.persist_state().await;
        }

        Ok(CommittedConfigPublication {
            commit_result,
            instance_id,
            reusable_service_envs,
            prepared_generated_files,
            pending_initial,
            trusted_launch_path,
            service_activation,
            publisher_preparation: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_catalog_with_publication_guard(
        &self,
        publication_guard: &PublicationGuard<'_>,
        initial_registration: bool,
        instance_id: ProjectInstanceId,
        path: &Path,
        catalog_base: Registry,
        candidate: Registry,
        publisher_cold_admission: Option<PublisherColdAdmission<'_>>,
        publisher_preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
    ) -> Result<(Result<()>, Option<DomainIndex>)> {
        if initial_registration {
            // A first registration must not leave a catalogued instance
            // without availability authority if the daemon exits before
            // the caller publishes its first demand. Establish an idle
            // availability record in the same replayable transaction as
            // the catalog and compatibility projection; the immediately
            // following lifecycle operation adds the caller's demand. A
            // deferred legacy project receives its already-planned policy,
            // live demands, and pause in this same transaction.
            let target = CataloguedLifecycleTarget {
                instance_id,
                path: path.to_path_buf(),
                catalog_base,
                catalog_target: candidate,
            };
            let transaction = self
                .publisher
                .await_candidate_convergence(
                    publisher_cold_admission,
                    publisher_preparation,
                    self.prepare_project_lifecycle_transaction(
                        target,
                        &AvailabilityBatch::new(self.availability.now()),
                    ),
                )
                .await??;
            self.publisher.ensure_candidate_convergence_current(
                publisher_cold_admission,
                publisher_preparation.as_ref(),
            )?;
            // Once the journaled transition starts, it must finish or
            // roll back without task cancellation. A timeout observed
            // during this await fences authority completion below and any
            // successor remains ordered behind this path transition.
            Ok(self
                .create_and_apply_lifecycle_transaction_with_catalog_outcome_locked(
                    publication_guard,
                    &transaction,
                )
                .await
                .into_parts())
        } else {
            self.publisher.ensure_candidate_convergence_current(
                publisher_cold_admission,
                publisher_preparation.as_ref(),
            )?;
            // Catalog/hosts publication is similarly indivisible once
            // entered; cancellation is checked again by the caller before
            // candidate authority can become an acquisition attempt.
            Ok(self
                .publish_catalog_transition_locked(publication_guard, catalog_base, candidate)
                .await
                .into_parts())
        }
    }

    pub(super) async fn apply_config_locked(
        &self,
        path: PathBuf,
        event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
        verbose: bool,
        expected_instance: Option<ConfigIdentityExpectation>,
        options: ConfigApplyOptions<'_>,
    ) -> Result<ConfigApplyOutcome> {
        let mut loaded = self
            .load_and_validate_config_for_apply(
                path,
                event_tx.as_ref(),
                expected_instance,
                options.preserve_projection_for_config,
                options.publisher_cold_admission,
            )
            .await?;

        let prepared = match self
            .prepare_candidate_catalog_and_reserve_publisher(&loaded, expected_instance, options)
            .await?
        {
            PreparedCatalogStep::Joined(outcome) => return Ok(outcome),
            PreparedCatalogStep::Proceed(prepared) => *prepared,
        };

        let mut committed = self
            .prepare_stops_and_commit_config_publication(
                &loaded,
                prepared,
                expected_instance,
                options,
            )
            .await?;
        let instance_id = committed.instance_id;

        // Runtime logs begin only after the project instance is resolved and
        // its ownership is published. Bind verbose boot output to that exact
        // instance so concurrent worktree starts cannot observe one another.
        let _log_guard = if verbose {
            event_tx
                .as_ref()
                .map(|tx| self.forward_boot_logs_for_instance(instance_id, tx.clone()))
        } else {
            None
        };

        if let Some(service_names) = &committed.service_activation {
            self.availability
                .clear_service_stop_suppressions_for(service_names)
                .await;
        }

        if let Some(tx) = &event_tx {
            let _ = tx
                .send(BootEvent::StepFinished {
                    id: "config".to_string(),
                    result: Ok(()),
                })
                .await;
        }

        if !options.start_services {
            return Ok(ConfigApplyOutcome {
                instance_id,
                pending_initial: committed.pending_initial,
                publisher_preparation: committed.publisher_preparation,
            });
        }

        let staged_service_runtimes = self
            .stage_all_service_runtimes(
                instance_id,
                &loaded.path,
                &loaded.config,
                &loaded.sorted_services,
                &committed.reusable_service_envs,
                &mut loaded.plugin_port_guards,
                &mut committed.prepared_generated_files,
            )
            .await?;

        self.start_and_await_services(
            instance_id,
            &loaded.path,
            &loaded.config,
            &loaded.dot_env_vars,
            committed.trusted_launch_path.as_deref(),
            loaded.sorted_services,
            committed.reusable_service_envs,
            staged_service_runtimes,
            event_tx.as_ref(),
            options.service_readiness_timeout,
            options.share_service_readiness_budget,
        )
        .await?;

        self.refresh_generated_source_watches(instance_id, &loaded.path, &loaded.config, false)
            .await;
        self.persist_state().await;
        if !self.loaded_generated_sources_match(instance_id).await {
            info!(
                "Generated-file source changed while applying config for {}; queuing reload",
                loaded.path.display()
            );
            self.queue_config_reload(&loaded.path).await;
        }
        drop(loaded.plugin_port_guards);
        Ok(ConfigApplyOutcome {
            instance_id,
            pending_initial: committed.pending_initial,
            publisher_preparation: committed.publisher_preparation,
        })
    }
}

impl ProcessManager {
    pub(super) async fn discover_config_project(&self, path: PathBuf) -> Result<ProjectDiscovery> {
        let permit = self.acquire_config_discovery_slot().await?;
        // Cancellation of an admission request must not release the capacity
        // of native discovery that is still running on the blocking pool.
        tokio::spawn(async move {
            let _permit = permit;
            Registry::discover(path).await.map_err(anyhow::Error::from)
        })
        .await?
    }

    /// Rebase a prepared project without replacing changes another project
    /// committed while preparation was pending. A changed project generation or
    /// domain allocation invalidates the preparation instead of silently using
    /// runtime bindings derived from a different configuration.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rebase_prepared_config_catalog(
        original: &Registry,
        prepared: &Registry,
        current: &Registry,
        discovery: ProjectDiscovery,
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        prepared_domain_slug: Option<&str>,
        advertised_https_port: Option<u16>,
        agent_conversation: Option<&AgentConversationKey>,
        preserve_configuration_projection: bool,
    ) -> Result<Registry> {
        anyhow::ensure!(
            original.configuration_revision(instance_id)
                == current.configuration_revision(instance_id),
            "project configuration changed while preparing instance {instance_id}; retry the transition"
        );
        let mut candidate = current.clone();
        // Non-Git identity is allocated when first discovered. Rebuilding the
        // candidate must keep that allocation rather than invent another ID.
        if !original.instances.contains_key(&instance_id)
            && matches!(discovery, ProjectDiscovery::NonGit { .. })
        {
            anyhow::ensure!(
                !candidate.instances.values().any(|record| {
                    record.current_path.as_deref() == Some(discovery.project_root())
                }),
                "project path acquired another identity while preparing configuration"
            );
            let mut record = prepared.instances[&instance_id].clone();
            record.configuration_revision = 0;
            record.domain_claims.clear();
            let project = prepared.projects[&record.project_id].clone();
            candidate.projects.insert(project.id, project);
            candidate.instances.insert(instance_id, record);
        }
        let is_linked_worktree = discovery.is_linked_worktree();
        let registered = if original.instances.contains_key(&instance_id) {
            candidate.refresh_project_at_known_locator(
                instance_id,
                discovery,
                Some(config.project.name.clone()),
            )?
        } else {
            candidate.register_project(discovery, Some(config.project.name.clone()))?
        };
        anyhow::ensure!(
            registered == instance_id,
            "project identity changed at configuration publication"
        );
        if let Some(conversation) = agent_conversation {
            candidate.bind_agent_conversation(conversation.clone(), instance_id)?;
        }
        let domain_slug =
            candidate.ensure_worktree_domain_slug(instance_id, is_linked_worktree, None)?;
        anyhow::ensure!(
            domain_slug.as_deref() == prepared_domain_slug,
            "project domain allocation changed while preparing configuration; retry the transition"
        );
        let claims = Self::build_domain_claims(instance_id, config, domain_slug.as_deref())?;
        let published = match advertised_https_port {
            Some(port) => {
                Self::build_published_service_admissions(instance_id, config, &claims, port)?
            }
            None => Vec::new(),
        };
        if !preserve_configuration_projection
            || !candidate.configuration_projection_matches(
                instance_id,
                claims.clone(),
                published.clone(),
            )?
        {
            candidate.replace_configuration_projection(instance_id, claims, published)?;
        }
        anyhow::ensure!(
            candidate.configuration_revision(instance_id)
                == prepared.configuration_revision(instance_id),
            "project configuration generation changed at publication"
        );
        Ok(candidate)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use locald_core::config::{
        ExecServiceConfig, ProjectConfig, PublishedServiceConfig, TypedServiceConfig,
    };
    use locald_core::{ProjectIdentity, ResolvedProjectIdentity};
    use proptest::prelude::*;

    fn test_instance_id(n: u128) -> ProjectInstanceId {
        format!("00000000-0000-0000-0000-{n:012x}")
            .parse()
            .expect("valid test ProjectInstanceId")
    }

    fn git_discovery(root: PathBuf, instance_id: ProjectInstanceId) -> ProjectDiscovery {
        ProjectDiscovery::Git {
            resolved: Box::new(ResolvedProjectIdentity {
                identity: ProjectIdentity {
                    repository_id: "00000000-0000-0000-0000-000000000001"
                        .parse()
                        .expect("valid test RepositoryId"),
                    worktree_id: "00000000-0000-0000-0000-000000000002"
                        .parse()
                        .expect("valid test WorktreeId"),
                    project_id: "00000000-0000-0000-0000-000000000003"
                        .parse()
                        .expect("valid test ProjectId"),
                    project_instance_id: instance_id,
                },
                common_git_dir: root.join(".git"),
                worktree_git_dir: root.join(".git"),
                worktree_root: root.clone(),
                project_root: root,
                repository_relative_project_root: PathBuf::from("."),
            }),
            branch: Some("main".to_owned()),
            head: Some("deadbeef".to_owned()),
        }
    }

    proptest! {
        #[test]
        fn prop_config_identity_expectation_and_apply_options(
            is_git in any::<bool>(),
            id_seed in 1u128..=8,
            start_services in any::<bool>(),
            has_activation in any::<bool>(),
            has_conv in any::<bool>(),
            share_budget in any::<bool>(),
            timeout_secs in 1u64..=120,
        ) {
            let root = PathBuf::from("/tmp/config-apply-prop");
            let instance_id = test_instance_id(id_seed);
            let discovery = if is_git {
                git_discovery(root, instance_id)
            } else {
                ProjectDiscovery::NonGit { project_root: root }
            };
            let physical = ConfigPhysicalIdentity::from_discovery(&discovery);
            let initial = ConfigIdentityExpectation::Initial(physical);
            prop_assert!(initial.is_initial());
            prop_assert!(!initial.requires_existing_catalog());
            prop_assert_eq!(initial.initial_physical_identity(), Some(physical));
            prop_assert_eq!(
                initial.expected_instance_id(),
                if is_git { Some(instance_id) } else { None }
            );

            let existing = ConfigIdentityExpectation::Existing(instance_id);
            prop_assert!(!existing.is_initial());
            prop_assert!(existing.requires_existing_catalog());
            prop_assert_eq!(existing.initial_physical_identity(), None);
            prop_assert_eq!(existing.expected_instance_id(), Some(instance_id));

            let conv = AgentConversationKey::digest("prop-conversation-id").unwrap();
            let config = LocaldConfig::default();
            let activation = if has_activation { Some("web") } else { None };
            let mut fg = ConfigApplyOptions::foreground(start_services, activation);
            if has_conv {
                fg = fg.with_agent_conversation(&conv);
            }
            fg = fg.preserving_projection_for(&config);
            prop_assert_eq!(fg.start_services, start_services);
            prop_assert_eq!(fg.service_activation, activation);
            prop_assert_eq!(fg.service_readiness_timeout, SERVICE_READINESS_TIMEOUT);
            prop_assert!(!fg.share_service_readiness_budget);
            prop_assert_eq!(fg.agent_conversation.is_some(), has_conv);
            prop_assert!(fg.preserve_projection_for_config.is_some());

            let bg = ConfigApplyOptions::start_all_with_readiness_timeout(
                std::time::Duration::from_secs(timeout_secs),
                share_budget,
            );
            prop_assert!(bg.start_services);
            prop_assert_eq!(bg.service_activation, None);
            prop_assert_eq!(bg.service_readiness_timeout, std::time::Duration::from_secs(timeout_secs));
            prop_assert_eq!(bg.share_service_readiness_budget, share_budget);
        }
    }

    proptest! {
        #[test]
        fn prop_startup_order_excludes_published_services_and_preserves_dependency_order(
            service_flags in prop::collection::vec(any::<bool>(), 1..=6),
            edge_mask in prop::collection::vec(any::<bool>(), 15),
        ) {
            let mut config = LocaldConfig {
                project: ProjectConfig {
                    name: "dag-prop".to_owned(),
                    ..ProjectConfig::default()
                },
                ..LocaldConfig::default()
            };
            let mut edge_idx = 0usize;
            for (i, &is_published) in service_flags.iter().enumerate() {
                let name = format!("svc-{i}");
                if is_published {
                    config.services.insert(
                        name,
                        ServiceConfig::Typed(TypedServiceConfig::Published(
                            PublishedServiceConfig {
                                domains: None,
                                health_check: None,
                            },
                        )),
                    );
                } else {
                    let mut deps = Vec::new();
                    for (j, &dep_is_published) in service_flags.iter().take(i).enumerate() {
                        let use_edge = edge_mask[edge_idx % edge_mask.len()];
                        edge_idx += 1;
                        if use_edge && !dep_is_published {
                            deps.push(format!("svc-{j}"));
                        }
                    }
                    let mut exec = ExecServiceConfig {
                        command: Some("true".to_owned()),
                        workdir: None,
                        build: None,
                        common: Default::default(),
                    };
                    exec.common.depends_on = deps;
                    config
                        .services
                        .insert(name, ServiceConfig::Typed(TypedServiceConfig::Exec(exec)));
                }
            }

            let sorted_managed = ConfigLoader::resolve_startup_order(&config)
                .expect("acyclic service graph resolves")
                .into_iter()
                .filter(|service_name| !config.services[service_name].is_published())
                .collect::<Vec<_>>();

            let positions: HashMap<&str, usize> = sorted_managed
                .iter()
                .enumerate()
                .map(|(pos, name)| (name.as_str(), pos))
                .collect();

            for (name, svc) in &config.services {
                if svc.is_published() {
                    prop_assert!(!positions.contains_key(name.as_str()));
                } else {
                    let pos = positions[name.as_str()];
                    for dep in svc.depends_on() {
                        prop_assert!(positions[dep.as_str()] < pos);
                    }
                }
            }
        }
    }
}
