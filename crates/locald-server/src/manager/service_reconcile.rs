use super::publisher_runtime::ServiceListenerRuntime;
use super::{ProcessManager, Service, ServiceRuntime};
use crate::config_loader::ConfigLoader;
use crate::generated_files::{
    GeneratedFileSet, PreparedGeneratedFileSet, retained_generated_file_set,
};
use crate::health::ReadinessRequirement;
use crate::port_allocator::PortGuard;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use locald_core::config::{LocaldConfig, ServiceConfig, TypedServiceConfig};
use locald_core::ipc::{BootEvent, Event};
use locald_core::service::{ServiceContext, ServiceKey};
use locald_core::state::{HealthSource, HealthStatus, PersistedServiceState, ServiceState};
use locald_core::{DomainIndex, ProjectInstanceId};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use tracing::{error, info, warn};

#[derive(Debug)]
pub(super) struct StagedServiceRuntime {
    pub(super) port: Option<u16>,
    pub(super) port_guard: Option<PortGuard>,
    pub(super) listener_runtime: ServiceListenerRuntime,
    pub(super) readiness: ReadinessRequirement,
    pub(super) generated_files: Option<GeneratedFileSet>,
}

pub(super) type StoppedServiceProjections =
    HashMap<ServiceKey, (ServiceConfig, Option<HashMap<String, String>>)>;

#[derive(Debug)]
pub(super) struct ConfigTransitionPlan {
    pub(super) removed_service_names: Vec<ServiceKey>,
    pub(super) restart_service_names: Vec<ServiceKey>,
    pub(super) reusable_service_envs: HashMap<ServiceKey, HashMap<String, String>>,
    pub(super) stopped_service_projections: StoppedServiceProjections,
    pub(super) prepared_generated_files: HashMap<ServiceKey, PreparedGeneratedFileSet>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PrepublicationStopOptions<'a> {
    pub(super) sorted_services: &'a [String],
    pub(super) desired_service_names: &'a HashSet<ServiceKey>,
    pub(super) readiness_probe_budget: std::time::Duration,
    pub(super) project_path: &'a Path,
}

impl ProcessManager {
    pub(super) async fn stage_service_runtime(
        &self,
        path: &Path,
        key: &ServiceKey,
        display_name: &str,
        service_config: &ServiceConfig,
        plugin_port_guards: &mut Vec<PortGuard>,
        prepared_generated_files: Option<PreparedGeneratedFileSet>,
    ) -> Result<StagedServiceRuntime> {
        let needs_port = ReadinessRequirement::service_requires_port(service_config);
        let (port, port_guard) = if !needs_port {
            (None, None)
        } else if let Some(configured) = service_config.port() {
            let guard = Self::take_reserved_port_guard(plugin_port_guards, configured)
                .or_else(|| self.port_allocator.try_allocate_specific(configured))
                .with_context(|| {
                    format!(
                        "configured port {configured} for service `{display_name}` is unavailable"
                    )
                })?;
            (Some(configured), Some(guard))
        } else {
            let sticky = self
                .services
                .lock()
                .await
                .get(key)
                .and_then(|service| service.sticky_port);
            let guard = if let Some(sticky) = sticky {
                if let Some(guard) = self.port_allocator.try_allocate_specific(sticky) {
                    info!("Reusing sticky port {sticky} for service {display_name}");
                    guard
                } else {
                    warn!(
                        "Sticky port {sticky} for service {display_name} is taken, assigning new port"
                    );
                    self.port_allocator.allocate()?
                }
            } else {
                self.port_allocator.allocate()?
            };
            (Some(guard.port()), Some(guard))
        };

        let listener_runtime = self
            .allocate_listener_runtime(key, service_config, port, display_name)
            .await?;
        let readiness =
            ReadinessRequirement::for_service(service_config, port).with_context(|| {
                format!("service `{display_name}` has an invalid readiness contract")
            })?;
        if matches!(
            service_config,
            ServiceConfig::Typed(TypedServiceConfig::Postgres(_))
        ) {
            Self::ensure_postgres_resource_namespace_ready(key, display_name)?;
        }
        let generated_files_result = if let Some(prepared) = prepared_generated_files {
            crate::generated_files::materialize_prepared(
                self.availability.data_dir(),
                key,
                &listener_runtime.bindings,
                &prepared,
            )
            .await
            .map(Some)
        } else {
            crate::generated_files::materialize(
                self.availability.data_dir(),
                path,
                key,
                service_config,
                &listener_runtime.bindings,
            )
            .await
        };
        let generated_files = match generated_files_result {
            Ok(generated_files) => generated_files,
            Err(error) => {
                if let Some(generated_files) = retained_generated_file_set(&error) {
                    self.defer_generated_file_cleanup(key, &generated_files)
                        .await;
                }
                return Err(error);
            }
        };
        Ok(StagedServiceRuntime {
            port,
            port_guard,
            listener_runtime,
            readiness,
            generated_files,
        })
    }

    pub(super) async fn cleanup_staged_service_runtimes(
        &self,
        staged: &HashMap<ServiceKey, StagedServiceRuntime>,
    ) -> Result<()> {
        let mut errors = Vec::new();
        for (key, runtime) in staged {
            if let Some(generated_files) = &runtime.generated_files {
                if let Err(error) = self
                    .cleanup_generated_files_or_defer(key, generated_files)
                    .await
                {
                    errors.push(format!("{}: {error:#}", key.resource_id()));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(
                "staged generated-file cleanup encountered {} error(s): {}",
                errors.len(),
                errors.join("; ")
            )
        }
    }

    pub(super) async fn validate_staged_service_projections(
        &self,
        staged: &HashMap<ServiceKey, StagedServiceRuntime>,
    ) -> Result<()> {
        for (key, runtime) in staged {
            let Some(generated_files) = &runtime.generated_files else {
                continue;
            };
            anyhow::ensure!(
                generated_files.projections_match().await,
                "generated-file projection changed before controller creation for service `{}`",
                key.name()
            );
        }
        Ok(())
    }

    pub(super) async fn validate_service_projections_before_controller(
        &self,
        key: &ServiceKey,
        generated_files: Option<&GeneratedFileSet>,
    ) -> Result<()> {
        let Some(generated_files) = generated_files else {
            return Ok(());
        };
        anyhow::ensure!(
            generated_files.projections_match().await,
            "generated-file projection changed immediately before controller creation for service `{}`",
            key.name()
        );
        Ok(())
    }

    pub(super) async fn prepublication_stop_plan(
        &self,
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        candidate_domain_index: Arc<DomainIndex>,
        dot_env_vars: &HashMap<String, String>,
        trusted_launch_path: Option<&str>,
        options: PrepublicationStopOptions<'_>,
    ) -> Result<ConfigTransitionPlan> {
        let PrepublicationStopOptions {
            sorted_services,
            desired_service_names,
            readiness_probe_budget,
            project_path,
        } = options;
        let mut removed_service_names = {
            let services = self.services.lock().await;
            services
                .iter()
                .filter(|(key, _)| {
                    key.instance() == instance_id && !desired_service_names.contains(*key)
                })
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        };
        removed_service_names.sort();

        let mut changed_services = HashSet::new();
        let mut restart_service_names = Vec::new();
        let mut reusable_service_envs = HashMap::new();
        let mut stopped_service_projections = HashMap::new();
        let mut prepared_generated_files = HashMap::new();

        for service_name in sorted_services {
            let service_config = &config.services[service_name];
            let dependency_will_change = service_config
                .depends_on()
                .iter()
                .any(|dependency| changed_services.contains(dependency));
            let (combined_env, _) = Self::effective_service_env(
                config,
                dot_env_vars,
                service_config,
                trusted_launch_path,
            );
            let manager = self.clone();
            let expected_instance = instance_id;
            let candidate_domain_index = Arc::clone(&candidate_domain_index);
            let resolved_env =
                ConfigLoader::resolve_env(&combined_env, config, move |name, field| {
                    let manager = manager.clone();
                    let candidate_domain_index = Arc::clone(&candidate_domain_index);
                    async move {
                        manager
                            .get_service_field_from_domain_index(
                                &name,
                                &field,
                                expected_instance,
                                Some(candidate_domain_index),
                            )
                            .await
                    }
                })
                .await
                .ok();
            let key = Self::service_key(instance_id, service_name.clone());
            let full_name = key.display_name(&config.project.name);
            let service_snapshot = {
                let services = self.services.lock().await;
                services.get(&key).map(|service| {
                    let controller = match &service.runtime_state {
                        ServiceRuntime::Controller(controller) => Some(controller.clone()),
                        ServiceRuntime::None => None,
                    };
                    (
                        service.instance_id,
                        service.path.clone(),
                        service.config.project.name.clone(),
                        service.service_config.clone(),
                        service.resolved_env.clone(),
                        controller,
                        service.health_status,
                        service.sticky_port,
                        service.generated_files.clone(),
                    )
                })
            };

            let (has_controller, is_up_to_date, is_stopped_projection, prepared_generated_file_set) =
                match service_snapshot {
                    Some((loaded_instance, loaded_path, _, _, _, Some(_), _, _, _))
                        if loaded_instance != instance_id =>
                    {
                        anyhow::bail!(
                            "service `{full_name}` is still loaded by project instance {loaded_instance} at {}; stop that project before starting instance {instance_id}",
                            loaded_path.display()
                        );
                    }
                    Some((
                        _,
                        loaded_path,
                        loaded_project_name,
                        current_config,
                        current_env,
                        Some(controller),
                        health_status,
                        sticky_port,
                        generated_files,
                    )) => {
                        let controller_guard = controller.lock().await;
                        let runtime_state = controller_guard.read_state().await;
                        let owned_process_id = controller_guard.owned_process_id();
                        let has_process_identity = controller_guard.process_identity().is_some();
                        drop(controller_guard);
                        let has_durable_process_ownership =
                            !Self::requires_durable_process_ownership(service_config)
                                || (owned_process_id.is_some() && has_process_identity);
                        let environment_matches = resolved_env
                            .as_ref()
                            .is_some_and(|resolved_env| current_env == *resolved_env);
                        let prepared_generated_file_set =
                            crate::generated_files::prepare_for_materialization(
                                self.availability.data_dir(),
                                project_path,
                                &key,
                                service_config,
                                generated_files.as_ref(),
                            )
                            .await
                            .with_context(|| {
                                format!(
                                    "failed to prepare generated files for active service `{full_name}`"
                                )
                            })?;
                        let generated_sources_match = match (
                            generated_files.as_ref(),
                            prepared_generated_file_set.as_ref(),
                        ) {
                            (Some(generated_files), Some(prepared)) => {
                                generated_files.matches_prepared(prepared).await
                            }
                            (None, None) => true,
                            _ => false,
                        };
                        let static_configuration_matches = !dependency_will_change
                            && has_durable_process_ownership
                            && loaded_project_name == config.project.name
                            && current_config.runtime_eq(service_config)
                            && generated_sources_match
                            && environment_matches;
                        let runtime_is_reusable =
                            match (runtime_state.status, health_status, service_config) {
                                (ServiceState::Running, HealthStatus::Healthy, _) => true,
                                (
                                    ServiceState::Running,
                                    HealthStatus::Starting,
                                    ServiceConfig::Typed(TypedServiceConfig::Site(_)),
                                ) if static_configuration_matches => {
                                    let requirement = ReadinessRequirement::for_service(
                                    service_config,
                                    sticky_port,
                                )
                                .with_context(|| {
                                    format!(
                                        "service `{full_name}` has an invalid readiness contract"
                                    )
                                })?;
                                    let probe_succeeded = requirement
                                        .probe_once(
                                            Some(&loaded_path),
                                            &current_env,
                                            readiness_probe_budget,
                                        )
                                        .await;
                                    if probe_succeeded {
                                        self.publish_successful_readiness_probe(
                                            &full_name,
                                            instance_id,
                                            &controller,
                                            &requirement,
                                        )
                                        .await
                                    } else {
                                        false
                                    }
                                }
                                (ServiceState::Running, HealthStatus::Starting, _) => true,
                                (
                                    ServiceState::Building,
                                    HealthStatus::Starting,
                                    ServiceConfig::Typed(TypedServiceConfig::Site(_)),
                                ) => true,
                                _ => false,
                            };
                        (
                            true,
                            static_configuration_matches && runtime_is_reusable,
                            false,
                            prepared_generated_file_set,
                        )
                    }
                    Some((_, _, _, _, _, None, _, _, _)) => (false, false, true, None),
                    None => (false, false, false, None),
                };

            if is_stopped_projection {
                stopped_service_projections
                    .insert(key.clone(), (service_config.clone(), resolved_env.clone()));
            }

            if !is_up_to_date {
                changed_services.insert(service_name.clone());
                if has_controller {
                    if let Some(prepared) = prepared_generated_file_set {
                        prepared_generated_files.insert(key.clone(), prepared);
                    }
                    restart_service_names.push(key);
                }
            } else if let Some(resolved_env) = resolved_env {
                reusable_service_envs.insert(key, resolved_env);
            }
        }

        // Dependents are later in startup order, so reverse it for shutdown.
        restart_service_names.reverse();
        Ok(ConfigTransitionPlan {
            removed_service_names,
            restart_service_names,
            reusable_service_envs,
            stopped_service_projections,
            prepared_generated_files,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn apply_committed_service_projections(
        &self,
        path: &Path,
        config: &LocaldConfig,
        published_domain_index: DomainIndex,
        reusable_service_envs: &HashMap<ServiceKey, HashMap<String, String>>,
        stopped_service_projections: &StoppedServiceProjections,
        removed_service_names: &[ServiceKey],
        published_service_list_changed: bool,
    ) {
        let mut published_stopped_service_names = Vec::new();
        {
            let mut services = self.services.lock().await;
            for (key, resolved_env) in reusable_service_envs {
                if let Some(service) = services.get_mut(key) {
                    service.config = config.clone();
                    // Browser metadata follows the committed configuration
                    // without replacing its process or readiness contract.
                    if let Some(candidate) = config.services.get(key.name().as_str()) {
                        service.service_config.update_browser_destination(candidate);
                    }
                    service.path = path.to_path_buf();
                    service.resolved_env.clone_from(resolved_env);
                    Self::advance_service_projection(service);
                }
            }
            for (key, (service_config, resolved_env)) in stopped_service_projections {
                if let Some(service) = services
                    .get_mut(key)
                    .filter(|service| matches!(&service.runtime_state, ServiceRuntime::None))
                {
                    service.config = config.clone();
                    service.service_config.clone_from(service_config);
                    service.path = path.to_path_buf();
                    service.resolved_env = resolved_env.clone().unwrap_or_default();
                    service.health_status = HealthStatus::Unknown;
                    service.health_source = HealthSource::None;
                    service.warnings.clear();
                    Self::advance_service_projection(service);
                    published_stopped_service_names.push(key.clone());
                }
            }
            for key in removed_service_names {
                services.remove(key);
            }
            self.publication
                .domain_index()
                .store(published_domain_index);
        }
        if !removed_service_names.is_empty() {
            let mut listener_runtimes = self.publisher.listener_runtimes().lock().await;
            for key in removed_service_names {
                listener_runtimes.remove(key);
            }
        }
        for key in &published_stopped_service_names {
            self.refresh_generated_file_cleanup_warning(key).await;
            self.broadcast_service_update(key).await;
        }
        if published_service_list_changed {
            let _ = self.event_sender.send(Event::ServiceListChanged);
        }
        if !removed_service_names.is_empty() {
            let removed_service_names = removed_service_names.iter().cloned().collect();
            self.availability
                .clear_service_stop_suppressions_for(&removed_service_names)
                .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn stage_all_service_runtimes(
        &self,
        instance_id: ProjectInstanceId,
        path: &Path,
        config: &LocaldConfig,
        sorted_services: &[String],
        reusable_service_envs: &HashMap<ServiceKey, HashMap<String, String>>,
        plugin_port_guards: &mut Vec<PortGuard>,
        prepared_generated_files: &mut HashMap<ServiceKey, PreparedGeneratedFileSet>,
    ) -> Result<HashMap<ServiceKey, StagedServiceRuntime>> {
        // Allocate bindings and publish every generated projection before any
        // candidate controller is created. This is the startup atomicity
        // boundary: a late collision or projection failure cannot leave an
        // earlier service process running against a partially published set.
        let mut staged_service_runtimes = HashMap::new();
        for service_name in sorted_services {
            let key = Self::service_key(instance_id, service_name.clone());
            if self.availability.is_service_stop_suppressed(&key).await
                || reusable_service_envs.contains_key(&key)
            {
                continue;
            }
            let service_config = &config.services[service_name];
            let display_name = key.display_name(&config.project.name);
            let prepared = prepared_generated_files.remove(&key);
            match self
                .stage_service_runtime(
                    path,
                    &key,
                    &display_name,
                    service_config,
                    plugin_port_guards,
                    prepared,
                )
                .await
            {
                Ok(staged) => {
                    staged_service_runtimes.insert(key, staged);
                }
                Err(error) => {
                    if let Err(cleanup_error) = self
                        .cleanup_staged_service_runtimes(&staged_service_runtimes)
                        .await
                    {
                        return Err(error.context(format!(
                            "failed to roll back already-published generated-file projections: {cleanup_error:#}"
                        )));
                    }
                    return Err(error);
                }
            }
        }

        if let Err(error) = self
            .validate_staged_service_projections(&staged_service_runtimes)
            .await
        {
            if let Err(cleanup_error) = self
                .cleanup_staged_service_runtimes(&staged_service_runtimes)
                .await
            {
                return Err(error.context(format!(
                    "failed to roll back generated-file projections rejected at the controller-creation boundary: {cleanup_error:#}"
                )));
            }
            return Err(error);
        }

        Ok(staged_service_runtimes)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_and_await_services(
        &self,
        instance_id: ProjectInstanceId,
        path: &Path,
        config: &LocaldConfig,
        dot_env_vars: &HashMap<String, String>,
        trusted_launch_path: Option<&str>,
        sorted_services: Vec<String>,
        mut reusable_service_envs: HashMap<ServiceKey, HashMap<String, String>>,
        mut staged_service_runtimes: HashMap<ServiceKey, StagedServiceRuntime>,
        event_tx: Option<&tokio::sync::mpsc::Sender<BootEvent>>,
        service_readiness_timeout: std::time::Duration,
        share_service_readiness_budget: bool,
    ) -> Result<()> {
        // A valid managed configuration has reached runtime convergence. This
        // generation advances even when every controller is reusable, so late
        // readiness can be attributed to this exact attempt without treating
        // a configuration-loading failure as a runtime attempt.
        self.availability
            .advance_runtime_attempt_generation(instance_id);
        let service_readiness_deadline = share_service_readiness_budget
            .then(|| tokio::time::Instant::now() + service_readiness_timeout);

        let service_start_result: Result<()> = async {
            for service_name in sorted_services {
                anyhow::ensure!(
                    self.path_matches_instance(path, instance_id).await,
                    "project identity changed before service runtime creation for instance {instance_id}"
                );
                self.availability_allows_inflight_transition(instance_id)
                    .await?;
                let service_config = &config.services[&service_name];
                let key = Self::service_key(instance_id, service_name.clone());
                info!(
                    "Service {}:{} config: {:?}",
                    config.project.name, service_name, service_config
                );
                let name = key.display_name(&config.project.name);
                if self.availability.is_service_stop_suppressed(&key).await {
                    info!("Service {name} remains stopped until an explicit lifecycle action");
                    continue;
                }

                // A domain-only reload updates the shared claim snapshot and the
                // service's display configuration using the authoritative
                // prepublication reuse decision.
                if reusable_service_envs.remove(&key).is_some() {
                    if self
                        .await_reused_service_health(
                            instance_id,
                            &key,
                            &name,
                            event_tx,
                            service_readiness_timeout,
                            service_readiness_deadline,
                        )
                        .await?
                    {
                        continue;
                    }
                }

                self.start_single_staged_service(
                    instance_id,
                    path,
                    config,
                    dot_env_vars,
                    trusted_launch_path,
                    service_config,
                    &key,
                    &name,
                    &mut staged_service_runtimes,
                    event_tx,
                    service_readiness_timeout,
                    service_readiness_deadline,
                )
                .await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = service_start_result {
            if let Err(cleanup_error) = self
                .cleanup_staged_service_runtimes(&staged_service_runtimes)
                .await
            {
                return Err(error.context(format!(
                    "failed to roll back unconsumed generated-file projections: {cleanup_error:#}"
                )));
            }
            return Err(error);
        }
        debug_assert!(staged_service_runtimes.is_empty());
        Ok(())
    }

    async fn await_reused_service_health(
        &self,
        instance_id: ProjectInstanceId,
        key: &ServiceKey,
        name: &str,
        event_tx: Option<&tokio::sync::mpsc::Sender<BootEvent>>,
        service_readiness_timeout: std::time::Duration,
        service_readiness_deadline: Option<tokio::time::Instant>,
    ) -> Result<bool> {
        let reused_health = self
            .services
            .lock()
            .await
            .get(key)
            .map(|service| service.health_status);
        let Some(health_status) = reused_health else {
            return Ok(false);
        };
        info!("Service {name} already has a matching owned runtime");
        if let Some(tx) = event_tx {
            let _ = tx
                .send(BootEvent::StepStarted {
                    id: name.to_owned(),
                    description: format!("Waiting for service {name}"),
                })
                .await;
        }
        match health_status {
            HealthStatus::Healthy => {}
            HealthStatus::Starting => {
                let readiness_timeout = service_readiness_deadline
                    .map_or(service_readiness_timeout, |deadline| {
                        deadline.saturating_duration_since(tokio::time::Instant::now())
                    });
                self.wait_for_health_with_timeout(name, instance_id, readiness_timeout)
                    .await?;
            }
            status @ (HealthStatus::Unknown | HealthStatus::Unhealthy) => {
                anyhow::bail!("service `{name}` became {status} while reusing its owned runtime");
            }
        }
        if let Some(tx) = event_tx {
            let _ = tx
                .send(BootEvent::StepFinished {
                    id: name.to_owned(),
                    result: Ok(()),
                })
                .await;
        }
        self.broadcast_service_update(key).await;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn start_single_staged_service(
        &self,
        instance_id: ProjectInstanceId,
        path: &Path,
        config: &LocaldConfig,
        dot_env_vars: &HashMap<String, String>,
        trusted_launch_path: Option<&str>,
        service_config: &ServiceConfig,
        key: &ServiceKey,
        name: &str,
        staged_service_runtimes: &mut HashMap<ServiceKey, StagedServiceRuntime>,
        event_tx: Option<&tokio::sync::mpsc::Sender<BootEvent>>,
        service_readiness_timeout: std::time::Duration,
        service_readiness_deadline: Option<tokio::time::Instant>,
    ) -> Result<()> {
        let (combined_env, injected_database) =
            Self::effective_service_env(config, dot_env_vars, service_config, trusted_launch_path);
        if let Some(dependency) = injected_database {
            info!("Auto-injected DATABASE_URL for {name} from Postgres dependency {dependency}");
        }

        let has_controller = {
            let services = self.services.lock().await;
            services.get(key).is_some_and(|service| {
                matches!(&service.runtime_state, ServiceRuntime::Controller(_))
            })
        };
        anyhow::ensure!(
            !has_controller,
            "service `{name}` changed after prepublication transition planning"
        );

        let staged = staged_service_runtimes
            .remove(key)
            .with_context(|| format!("service `{name}` has no staged runtime resources"))?;
        let port = staged.port;
        let mut port_guard = staged.port_guard;
        let listener_runtime = staged.listener_runtime;
        let readiness = staged.readiness;
        let mut generated_files = staged.generated_files;
        let resolved_env = self
            .resolve_env_with_candidate_bindings(
                &combined_env,
                config,
                instance_id,
                name,
                &listener_runtime.bindings,
                generated_files.as_ref(),
            )
            .await;
        let resolved_env = match resolved_env {
            Ok(resolved) => resolved,
            Err(error) => {
                if let Some(generated_files) = &generated_files {
                    if let Err(cleanup_error) = self
                        .cleanup_generated_files_or_defer(key, generated_files)
                        .await
                    {
                        return Err(error.context(format!(
                            "generated-file cleanup was deferred after environment resolution failed: {cleanup_error:#}"
                        )));
                    }
                }
                return Err(error);
            }
        };

        info!(
            "Starting service {name} with primary port {:?} and {} named listeners",
            port,
            listener_runtime.bindings.listeners().len()
        );

        if let Some(tx) = event_tx {
            let _ = tx
                .send(BootEvent::StepStarted {
                    id: name.to_owned(),
                    description: format!("Starting service {name}"),
                })
                .await;
        }

        let mut handled = false;
        for factory in &self.factories {
            if !factory.can_handle(service_config) {
                continue;
            }
            if let Err(error) = self
                .validate_service_projections_before_controller(key, generated_files.as_ref())
                .await
            {
                if let Some(generated_files) = &generated_files
                    && let Err(cleanup_error) = self
                        .cleanup_generated_files_or_defer(key, generated_files)
                        .await
                {
                    return Err(error.context(format!(
                        "generated-file cleanup was deferred after final controller-boundary validation failed: {cleanup_error:#}"
                    )));
                }
                return Err(error);
            }
            info!("Using factory for service {}", name);
            let ctx = ServiceContext {
                key: key.clone(),
                project_root: path.to_path_buf(),
                bindings: listener_runtime.bindings.clone(),
                env: resolved_env.clone(),
            };

            let controller = factory.create(name.to_owned(), service_config, &ctx);
            let controller_generation = self.services.next_generation();

            // Hook up logs immediately so we catch build logs
            let manager = self.clone();
            let controller_logs = {
                let c = controller.lock().await;
                let state = c.read_state().await;
                let pid = c.owned_process_id().or_else(|| {
                    (state.status == ServiceState::Running)
                        .then_some(state.pid)
                        .flatten()
                });
                let snapshot = PersistedServiceState {
                    service_key: Some(key.clone()),
                    name: name.to_owned(),
                    config: config.clone(),
                    path: path.to_path_buf(),
                    pid,
                    process_identity: pid.and_then(|_| c.process_identity()),
                    container_id: c.get_metadata("container_id"),
                    port: state.port,
                    status: state.status,
                    health_status: HealthStatus::Starting,
                    health_source: HealthSource::None,
                };
                self.services.record_recovery_snapshot(
                    key.clone(),
                    controller_generation,
                    snapshot,
                );
                c.logs().await
            };
            // Insert into map immediately so status is visible
            {
                self.publisher
                    .listener_runtimes()
                    .lock()
                    .await
                    .insert(key.clone(), listener_runtime);
                let mut services = self.services.lock().await;
                services.insert(
                    key.clone(),
                    Service {
                        instance_id,
                        controller_generation,
                        projection_generation: 1,
                        config: config.clone(),
                        service_config: service_config.clone(),
                        resolved_env: resolved_env.clone(),
                        runtime_state: ServiceRuntime::Controller(controller.clone()),
                        sticky_port: port,
                        pending_port_guard: port_guard.take(),
                        generated_files: generated_files.take(),
                        path: path.to_path_buf(),
                        health_status: HealthStatus::Starting,
                        health_source: HealthSource::None,
                        warnings: Vec::new(),
                    },
                );
            }
            let log_key = key.clone();
            tokio::spawn(async move {
                let mut logs = controller_logs;
                while let Some(entry) = logs.next().await {
                    manager
                        .broadcast_log(log_key.clone(), controller_generation, entry)
                        .await;
                }
            });

            self.broadcast_service_update(key).await;

            let prepare_result = {
                let mut c = controller.lock().await;
                c.prepare().await.context("Failed to prepare service")
            };
            if let Err(prepare_error) = prepare_result {
                let cleanup = self.stop_service_instance_locked(key).await;
                return match cleanup {
                    Ok(()) => Err(prepare_error),
                    Err(cleanup_error) => Err(prepare_error.context(format!(
                        "failed to stop service `{name}` after preparation failed: {cleanup_error:#}"
                    ))),
                };
                // Broadcast update after prepare (state might be Building)
            }
            self.broadcast_service_update(key).await;

            let generated_files = self
                .services
                .lock()
                .await
                .get(key)
                .expect("service was published with its controller")
                .generated_files
                .clone();
            let start_authorization = async {
                self.availability_authorizes_start(instance_id).await?;
                anyhow::ensure!(
                    self.path_matches_instance(path, instance_id).await,
                    "project identity changed while preparing service `{name}` for instance {instance_id}"
                );
                if let Some(generated_files) = &generated_files {
                    anyhow::ensure!(
                        generated_files.projections_match().await,
                        "generated-file projection changed during preparation before process start for service `{name}`"
                    );
                }
                Ok::<(), anyhow::Error>(())
            }
            .await;
            if let Err(superseded) = start_authorization {
                let cleanup = self.stop_service_instance_locked(key).await;
                if let Err(cleanup_error) = cleanup {
                    return Err(superseded.context(format!(
                        "failed to stop service `{name}` after its prepared start was no longer authorized: {cleanup_error:#}"
                    )));
                }
                return Err(superseded);
            }

            // Keep every socket reserved through potentially long
            // preparation work. Release them only when the controller
            // is about to bind, while retaining allocator ownership
            // until the service stops.
            {
                let mut services = self.services.lock().await;
                if let Some(guard) = services
                    .get_mut(key)
                    .expect("service was published with its controller")
                    .pending_port_guard
                    .as_mut()
                {
                    guard.release_listener();
                }
            }
            for guard in &mut self
                .publisher
                .listener_runtimes()
                .lock()
                .await
                .get_mut(key)
                .expect("listener runtime was published with its controller")
                .guards
            {
                guard.release_listener();
            }

            let start_result = {
                let mut c = controller.lock().await;
                // Listener release and controller acquisition can wait
                // after preparation authorization. Recheck project
                // identity and Pause as well as generated projections
                // with the controller held, directly at start.
                let final_authorization = async {
                    anyhow::ensure!(
                        self.path_matches_instance(path, instance_id).await,
                        "project identity changed at process start for service `{name}`"
                    );
                    self.availability_authorizes_start(instance_id).await
                }
                .await;
                if let Err(error) = final_authorization {
                    drop(c);
                    let cleanup = self.stop_service_instance_locked(key).await;
                    return match cleanup {
                        Ok(()) => Err(error),
                        Err(cleanup_error) => Err(error.context(format!(
                            "failed to stop service `{name}` after final start authorization failed: {cleanup_error:#}"
                        ))),
                    };
                }
                if let Some(generated_files) = &generated_files {
                    if !generated_files.projections_match().await {
                        drop(c);
                        let error = anyhow::anyhow!(
                            "generated-file projection changed after listener release before process start for service `{name}`"
                        );
                        let cleanup = self.stop_service_instance_locked(key).await;
                        return match cleanup {
                            Ok(()) => Err(error),
                            Err(cleanup_error) => Err(error.context(format!(
                                "failed to stop service `{name}` after final projection validation failed: {cleanup_error:#}"
                            ))),
                        };
                    }
                }
                c.start().await.context("Failed to start service")
            };
            if let Err(start_error) = start_result {
                if let Err(persistence_error) = self
                    .persist_state_for_instance_checked(Some(instance_id))
                    .await
                {
                    let rollback_result = self.stop_service_instance_runtime_locked(key).await;
                    let retry_persistence_result = self
                        .persist_state_for_instance_checked(Some(instance_id))
                        .await;
                    self.broadcast_service_update(key).await;

                    let recovery = match (rollback_result, retry_persistence_result) {
                        (Ok(()), Ok(())) => format!(
                            "failed to persist retained ownership after service `{name}` start failure: {persistence_error:#}; the retained controller was stopped and the cleaned state was persisted"
                        ),
                        (Ok(()), Err(retry_persistence_error)) => format!(
                            "failed to persist retained ownership after service `{name}` start failure: {persistence_error:#}; the retained controller was stopped, but persisting the cleaned state also failed: {retry_persistence_error:#}"
                        ),
                        (Err(rollback_error), Ok(())) => format!(
                            "failed to persist retained ownership after service `{name}` start failure: {persistence_error:#}; rollback stop failed: {rollback_error:#}; the still-retained ownership was persisted on retry"
                        ),
                        (Err(rollback_error), Err(retry_persistence_error)) => format!(
                            "failed to persist retained ownership after service `{name}` start failure: {persistence_error:#}; rollback stop failed: {rollback_error:#}; persisting the still-retained ownership also failed: {retry_persistence_error:#}"
                        ),
                    };
                    return Err(start_error.context(recovery));
                }
                return Err(start_error);
            }

            let state = controller.lock().await.read_state().await;

            // Keep the allocator-selected endpoint authoritative for
            // readiness and sticky reuse.
            {
                let mut services = self.services.lock().await;
                if let Some(service) = services.get_mut(key) {
                    service.sticky_port = port;
                }
            }

            // A successful spawn is a crash-recovery boundary. Publish
            // its controller-owned process identity before readiness
            // can block or a later service can start. If publication
            // fails, synchronously stop this controller so locald never
            // leaves behind a child that the next daemon cannot own.
            if let Err(persistence_error) = self
                .persist_state_for_instance_checked(Some(instance_id))
                .await
            {
                let rollback_result = self.stop_service_instance_runtime_locked(key).await;
                self.persist_state().await;
                self.broadcast_service_update(key).await;

                if let Err(rollback_error) = rollback_result {
                    anyhow::bail!(
                        "failed to persist ownership for started service `{name}`: {persistence_error:#}; rollback stop also failed: {rollback_error:#}"
                    );
                }
                return Err(persistence_error).with_context(|| {
                    format!(
                        "failed to persist ownership for started service `{name}`; the service was stopped"
                    )
                });
            }

            self.broadcast_service_update(key).await;

            self.health_monitor.spawn_check(
                key.clone(),
                name.to_owned(),
                controller_generation,
                readiness.clone(),
                port,
                state.pid,
                None,
                Some(path.to_path_buf()),
            );

            handled = true;
            break;
        }

        if !handled {
            if let Some(generated_files) = &generated_files {
                if let Err(cleanup_error) = self
                    .cleanup_generated_files_or_defer(key, generated_files)
                    .await
                {
                    anyhow::bail!(
                        "No factory found for service {name}; generated-file cleanup was deferred: {cleanup_error:#}"
                    );
                }
            }
            anyhow::bail!("No factory found for service {name}");
        }

        // Wait for health before starting next service (which might depend on this one)
        info!("Waiting for service {} to be ready...", name);
        let readiness_timeout = service_readiness_deadline
            .map_or(service_readiness_timeout, |deadline| {
                deadline.saturating_duration_since(tokio::time::Instant::now())
            });
        if let Err(e) = self
            .wait_for_health_with_timeout(name, instance_id, readiness_timeout)
            .await
        {
            error!("Dependency failed: {}", e);
            return Err(e);
        }

        if let Some(tx) = event_tx {
            let _ = tx
                .send(BootEvent::StepFinished {
                    id: name.to_owned(),
                    result: Ok(()),
                })
                .await;
        }
        Ok(())
    }
}
