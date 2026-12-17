use super::availability_runtime::AvailabilityRuntimeIdentity;
use super::publisher_runtime::PublisherRuntime;
use super::{ProcessManager, RuntimeSnapshot, Service, ServiceRuntime};
use crate::config_loader::ConfigLoader;
use anyhow::{Context, Result};
use locald_core::config::{LocaldConfig, ServiceConfig, TypedServiceConfig};
use locald_core::ipc::{Event, PublicationState, PublicationStatus, ServiceStatus};
use locald_core::registry::Registry;
use locald_core::service::{ServiceKey, ServiceName};
use locald_core::state::{HealthSource, HealthStatus, ServiceState};
use locald_core::{
    CatalogPresence, DomainClaim, DomainIndex, DomainName, DomainPattern, DomainTarget,
    ProjectAvailabilityStatus, ProjectInstanceId, PublishedHttpHealthPolicy,
    PublishedServiceAdmission, PublishedServiceDeclaration, SemanticOrigin,
    sanitize_project_name_for_dns, sanitize_service_name_for_dns,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::warn;

pub(super) fn format_https_domain_url(domain: &str, advertised_https_port: u16) -> String {
    format_routed_domain_url(domain, (None, Some(advertised_https_port)))
}

pub(super) fn format_routed_domain_url(
    domain: &str,
    proxy_ports: (Option<u16>, Option<u16>),
) -> String {
    let (proxy_http, proxy_https) = proxy_ports;
    if let Some(port) = proxy_https {
        if port == 443 {
            format!("https://{domain}")
        } else {
            format!("https://{domain}:{port}")
        }
    } else if let Some(port) = proxy_http {
        if port == 80 {
            format!("http://{domain}")
        } else {
            format!("http://{domain}:{port}")
        }
    } else {
        format!("https://{domain}")
    }
}

pub(super) fn domain_target_remains_compatible(
    index: &DomainIndex,
    domain: &DomainName,
    expected: &DomainTarget,
) -> bool {
    let current = index.resolve(domain.as_str());
    match (expected, current) {
        (
            DomainTarget::Service {
                project_instance_id: expected_instance,
                service_name: None,
                ..
            },
            Some(DomainTarget::Service {
                project_instance_id: current_instance,
                ..
            }),
        ) => expected_instance == current_instance,
        (
            DomainTarget::Service {
                project_instance_id: expected_instance,
                service_name: Some(expected_service),
                ..
            },
            Some(DomainTarget::Service {
                project_instance_id: current_instance,
                service_name: Some(current_service),
                ..
            }),
        ) => expected_instance == current_instance && expected_service == current_service,
        _ => current == Some(expected),
    }
}

pub(super) struct ServiceStatusListSnapshot {
    pub(super) entries: Vec<(ProjectInstanceId, ServiceStatus)>,
    pub(super) runtime_identities: HashMap<ProjectInstanceId, AvailabilityRuntimeIdentity>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ServiceProjectionToken {
    instance_id: ProjectInstanceId,
    controller_generation: u64,
    projection_generation: u64,
    has_controller: bool,
}

impl ServiceProjectionToken {
    pub(super) fn matches(self, service: &Service) -> bool {
        self.instance_id == service.instance_id
            && self.controller_generation == service.controller_generation
            && self.projection_generation == service.projection_generation
            && self.has_controller == matches!(service.runtime_state, ServiceRuntime::Controller(_))
    }
}

/// Inputs collected under the `services` lock to project a [`ServiceStatus`]
/// asynchronously after releasing the lock.
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct ServiceStatusSnapshot {
    pub(crate) instance_id: ProjectInstanceId,
    pub(crate) configured_name: String,
    pub(crate) name: String,
    pub(crate) domain: Option<String>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) proxy_ports: (Option<u16>, Option<u16>),
    pub(crate) health_status: HealthStatus,
    pub(crate) health_source: HealthSource,
    pub(crate) runtime: RuntimeSnapshot,
    pub(crate) service_config: Option<ServiceConfig>,
    pub(crate) workspace: Option<String>,
    pub(crate) constellation: Option<String>,
    pub(crate) warnings: Vec<String>,
}

impl ServiceStatusSnapshot {
    pub(crate) fn from_service(
        key: &ServiceKey,
        service: &Service,
        display_name: String,
        domain: Option<String>,
        proxy_ports: (Option<u16>, Option<u16>),
        read_only_controller: bool,
    ) -> Self {
        let runtime = match &service.runtime_state {
            ServiceRuntime::Controller(c) if read_only_controller => {
                RuntimeSnapshot::ControllerReadOnly(c.clone())
            }
            ServiceRuntime::Controller(c) => RuntimeSnapshot::Controller(c.clone()),
            ServiceRuntime::None => RuntimeSnapshot::Static {
                is_running: false,
                pid: None,
                port: None,
            },
        };
        Self {
            instance_id: service.instance_id,
            configured_name: key.name().as_str().to_owned(),
            name: display_name,
            domain,
            path: Some(service.path.clone()),
            proxy_ports,
            health_status: service.health_status,
            health_source: service.health_source,
            runtime,
            service_config: Some(service.service_config.clone()),
            workspace: service.config.project.workspace.clone(),
            constellation: service.config.project.constellation.clone(),
            warnings: service.warnings.clone(),
        }
    }
}

impl ProcessManager {
    pub(crate) async fn build_service_status(input: ServiceStatusSnapshot) -> ServiceStatus {
        use locald_core::ipc::ServiceType;

        let ServiceStatusSnapshot {
            instance_id,
            configured_name,
            name,
            domain,
            path,
            proxy_ports,
            mut health_status,
            health_source,
            runtime: snapshot,
            service_config,
            workspace,
            constellation,
            mut warnings,
        } = input;
        let service_config = service_config.as_ref();

        let (status, pid, port) = match snapshot {
            RuntimeSnapshot::Static {
                is_running,
                pid,
                port,
            } => (
                if is_running {
                    locald_core::state::ServiceState::Running
                } else {
                    locald_core::state::ServiceState::Stopped
                },
                pid,
                port,
            ),
            RuntimeSnapshot::Controller(c) => {
                let state = c.lock().await.read_state().await;
                (state.status, state.pid, state.port)
            }
            RuntimeSnapshot::ControllerReadOnly(c) => {
                let state = c.try_lock().ok().and_then(|controller| {
                    futures_util::FutureExt::now_or_never(controller.read_state())
                });
                match state {
                    Some(state) => (state.status, state.pid, state.port),
                    None => {
                        health_status = HealthStatus::Starting;
                        warnings.push(
                            "Service status is waiting for the current operation to finish."
                                .to_owned(),
                        );
                        (ServiceState::Building, None, None)
                    }
                }
            }
        };

        // Determine service type from config
        let service_type = service_config.map_or_else(ServiceType::default, ServiceType::from);

        // Owned routed domains remain meaningful while a service is stopped:
        // the proxy still serves locald's stopped/paused surface there. Raw
        // localhost URLs remain live-runtime diagnostics.
        let url = if matches!(service_type, ServiceType::Postgres | ServiceType::Worker) {
            None
        } else if let Some(domain) = domain.as_ref() {
            Some(format_routed_domain_url(domain, proxy_ports))
        } else if status == locald_core::state::ServiceState::Running {
            port.map(|port| format!("http://localhost:{port}"))
        } else {
            None
        };

        // Compute the connection URL (raw connection string)
        let connection_url = if status == locald_core::state::ServiceState::Running {
            match service_config {
                Some(ServiceConfig::Typed(TypedServiceConfig::Postgres(_))) => {
                    port.map(|p| format!("postgres://postgres@localhost:{p}/postgres"))
                }
                _ => port.map(|p| format!("http://localhost:{p}")),
            }
        } else {
            None
        };

        let open_url = url
            .as_deref()
            .and_then(|origin| service_config.and_then(|config| config.open_url(origin)));
        ServiceStatus {
            open_url,
            name: name.clone(),
            instance_id: Some(instance_id),
            service_name: Some(configured_name),
            service_type,
            pid,
            port,
            status,
            url,
            connection_url,
            health_status,
            health_source,
            path,
            domain,
            workspace,
            constellation,
            warnings,
            publication: None,
        }
    }

    pub(super) async fn published_service_status(
        &self,
        record: &locald_core::catalog::ProjectInstanceRecord,
        declaration: &PublishedServiceDeclaration,
    ) -> ServiceStatus {
        self.published_service_status_with_state(record, declaration, None)
            .await
    }

    pub(super) async fn published_service_status_with_state(
        &self,
        record: &locald_core::catalog::ProjectInstanceRecord,
        declaration: &PublishedServiceDeclaration,
        exact_state: Option<PublicationState>,
    ) -> ServiceStatus {
        use locald_core::ipc::ServiceType;

        let (publication_state, explanation, next_step) = if self
            .project_verification_pending(record.id)
        {
            let error = self.project_verification_error(record.id);
            (
                PublicationState::WaitingForPublisher,
                error.as_ref().map_or_else(
                    || "locald is checking this project's checkout, availability setting, and previous processes before allowing traffic.".to_owned(),
                    |error| format!("locald could not finish this project's startup checks: {error}"),
                ),
                Some(if error.is_some() {
                    "Inspect this project's status for the failed check. Other projects remain available."
                } else {
                    "Wait for this project's startup checks to finish. Other projects remain available."
                }.to_owned()),
            )
        } else if record.presence == CatalogPresence::Missing {
            PublisherRuntime::published_state_guidance(PublicationState::InstanceMissing)
        } else if let Some(exact_state) = exact_state {
            // Domain routing obtained this state atomically with its optional
            // request-scoped route. Reopening durable availability here would
            // add per-request filesystem I/O and could only make the exact
            // authority result stale.
            PublisherRuntime::published_state_guidance(exact_state)
        } else {
            let paused = match self.availability.load(record.id).await {
                Ok(mut availability) => availability
                    .snapshot()
                    .await
                    .map(|availability| availability.is_paused()),
                Err(error) => Err(error),
            };
            match paused {
                Ok(true) => {
                    PublisherRuntime::published_state_guidance(PublicationState::RoutePaused)
                }
                Ok(false) => {
                    let key = ServiceKey::new(
                        record.id,
                        ServiceName::new(declaration.service_name.as_str()),
                    );
                    let projection = self.publisher.authority().projection(&key).await;
                    match projection {
                        Ok(Some((state, _))) => PublisherRuntime::published_state_guidance(state),
                        Ok(None) => PublisherRuntime::published_state_guidance(
                            PublicationState::WaitingForPublisher,
                        ),
                        Err(error) => {
                            warn!(
                                "failed to read publication authority for service {} in instance {}: {error}",
                                declaration.service_name, declaration.project_instance_id
                            );
                            (
                                    PublicationState::WaitingForPublisher,
                                    "The stable service identity is declared, but locald could not verify its publisher authority."
                                        .to_owned(),
                                    Some(
                                        "Inspect locald status, then retry from the owning workflow."
                                            .to_owned(),
                                    ),
                                )
                        }
                    }
                }
                Err(error) => {
                    warn!(
                        "failed to read availability while projecting published service {} in instance {}: {error}",
                        declaration.service_name, declaration.project_instance_id
                    );
                    (
                            PublicationState::WaitingForPublisher,
                            "The stable service identity is declared, but locald could not verify its lifecycle state."
                                .to_owned(),
                            Some(
                                "Inspect project status, then start the service with its owning workflow."
                                    .to_owned(),
                            ),
                        )
                }
            }
        };
        let origin = declaration.origin.to_string();
        let domain = declaration
            .origin
            .domain()
            .ok()
            .map(|domain| domain.to_string());
        let project_name = record.display_name.as_deref();
        let configured_name = declaration.service_name.as_str().to_owned();
        let name = project_name.map_or_else(
            || configured_name.clone(),
            |project_name| format!("{project_name}:{configured_name}"),
        );

        ServiceStatus {
            name,
            instance_id: Some(record.id),
            service_name: Some(configured_name),
            service_type: ServiceType::Published,
            open_url: None,
            pid: None,
            port: None,
            status: ServiceState::ExternallyManaged,
            url: Some(origin.clone()),
            connection_url: None,
            domain,
            health_status: match publication_state {
                PublicationState::CheckingEndpoint | PublicationState::RoutePaused => {
                    HealthStatus::Starting
                }
                PublicationState::EndpointUnhealthy => HealthStatus::Unhealthy,
                PublicationState::Ready => HealthStatus::Healthy,
                PublicationState::WaitingForPublisher | PublicationState::InstanceMissing => {
                    HealthStatus::Unknown
                }
            },
            health_source: HealthSource::Http,
            path: record
                .current_path
                .clone()
                .or_else(|| Some(record.last_known_path.clone())),
            workspace: None,
            constellation: None,
            warnings: Vec::new(),
            publication: Some(PublicationStatus {
                state: publication_state,
                origin,
                explanation,
                next_step,
            }),
        }
    }

    pub(crate) async fn validate_published_origins_for_https_listener(
        &self,
        advertised_https_port: Option<u16>,
    ) -> Result<()> {
        let registry = self.publication.registry().lock().await;
        match advertised_https_port {
            Some(port) => registry
                .validate_published_origins_for_https_port(port)
                .context(
                    "durable published-service origins do not match this daemon's HTTPS listener",
                ),
            None => {
                anyhow::ensure!(
                    registry.published_declarations().next().is_none(),
                    "durable published-service origins require a working HTTPS listener; repair sandbox CA material and explicitly re-admit each published project configuration"
                );
                Ok(())
            }
        }
    }

    pub(super) fn build_domain_claims(
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        domain_slug: Option<&str>,
    ) -> Result<Vec<DomainClaim>> {
        let base_domain = config.project.domain.clone().unwrap_or_else(|| {
            format!(
                "{}.localhost",
                sanitize_project_name_for_dns(&config.project.name)
            )
        });
        let mut base_domain = base_domain.parse::<DomainName>().with_context(|| {
            format!(
                "project `{}` has an invalid exact base domain `{base_domain}`",
                config.project.name
            )
        })?;
        if let Some(domain_slug) = domain_slug {
            // Worktree instances occupy a dedicated, readable DNS level:
            // <service>.<slug>.on.<project-domain>. This keeps mutable service
            // sets from ever colliding with persistent worktree slugs.
            base_domain = base_domain
                .with_prefix("on")
                .and_then(|worktree_namespace| worktree_namespace.with_prefix(domain_slug))
                .with_context(|| {
                    format!(
                        "project `{}` has an invalid persistent worktree slug `{domain_slug}`",
                        config.project.name
                    )
                })?;
        }
        let mut service_names = config.services.keys().cloned().collect::<Vec<_>>();
        service_names.sort();

        let mut claims = Vec::with_capacity(service_names.len());
        for service_name in service_names {
            let service_config = &config.services[&service_name];
            let runtime_name = format!("{}:{service_name}", config.project.name);
            match service_config.domains() {
                None => {
                    let domain = if service_name == "web" {
                        base_domain.clone()
                    } else {
                        let label = sanitize_service_name_for_dns(&service_name);
                        base_domain.with_prefix(&label).with_context(|| {
                            format!("service `{service_name}` has an invalid domain")
                        })?
                    };
                    claims.push(DomainClaim::service(domain, instance_id, runtime_name));
                }
                Some(configured_domains) => {
                    let mut has_primary = false;
                    for configured_domain in configured_domains {
                        let pattern =
                            Self::relative_service_domain(&base_domain, configured_domain)
                                .with_context(|| {
                                    format!(
                                        "service `{service_name}` has invalid relative domain claim `{configured_domain}`"
                                    )
                                })?;
                        let primary = pattern.is_exact() && !has_primary;
                        has_primary |= primary;
                        claims.push(DomainClaim::service_pattern(
                            pattern,
                            instance_id,
                            runtime_name.clone(),
                            primary,
                        ));
                    }
                }
            }
        }
        Ok(claims)
    }

    pub(super) fn build_published_service_admissions(
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        claims: &[DomainClaim],
        advertised_https_port: u16,
    ) -> Result<Vec<PublishedServiceAdmission>> {
        PublisherRuntime::build_published_service_admissions(
            instance_id,
            config,
            claims,
            advertised_https_port,
        )
    }

    pub(super) fn admitted_published_service_projection(
        registry: &Registry,
        instance_id: ProjectInstanceId,
    ) -> Vec<PublishedServiceAdmission> {
        PublisherRuntime::admitted_published_service_projection(registry, instance_id)
    }

    pub(super) fn relative_service_domain(
        instance_root: &DomainName,
        configured: &str,
    ) -> Result<DomainPattern> {
        if configured == "@" {
            return Ok(DomainPattern::exact(instance_root.clone()));
        }
        if configured == "*" {
            anyhow::ensure!(
                instance_root.as_str().ends_with(".localhost"),
                "bare `*` wildcard service domains require a project `<name>.localhost` namespace and cannot claim `*.localhost`"
            );
            return Ok(DomainPattern::wildcard(instance_root.clone()));
        }
        if let Some(relative_suffix) = configured.strip_prefix("*.") {
            anyhow::ensure!(
                !relative_suffix.contains('*'),
                "only one leftmost `*.` wildcard label is supported"
            );
            anyhow::ensure!(
                instance_root.as_str() == "localhost"
                    || instance_root.as_str().ends_with(".localhost"),
                "wildcard service domains require a `.localhost` project namespace because custom suffixes do not have wildcard DNS resolution"
            );
            let suffix = format!("{relative_suffix}.{instance_root}")
                .parse::<DomainName>()
                .context("invalid wildcard suffix")?;
            return Ok(DomainPattern::wildcard(suffix));
        }
        anyhow::ensure!(
            !configured.contains('*'),
            "only a leftmost `*.` wildcard label is supported"
        );
        let domain = format!("{configured}.{instance_root}")
            .parse::<DomainName>()
            .context("invalid exact relative domain")?;
        Ok(DomainPattern::exact(domain))
    }

    pub(super) fn domain_for_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Option<String> {
        self.publication
            .domain_index()
            .snapshot()
            .domain_for_service(instance_id, name)
            .map(ToString::to_string)
    }

    #[allow(clippy::significant_drop_tightening)]
    pub(super) async fn get_service_status(
        &self,
        key: &ServiceKey,
    ) -> Option<(ServiceStatus, ServiceProjectionToken)> {
        let proxy_ports = { *self.proxy_ports.lock().await };
        let (snapshot, projection) = {
            let services = self.services.lock().await;
            let service = services.get(key)?;
            let display_name = Self::service_display_name(key, service);
            let domain = self.domain_for_service(service.instance_id, &display_name);
            let projection = ServiceProjectionToken {
                instance_id: service.instance_id,
                controller_generation: service.controller_generation,
                projection_generation: service.projection_generation,
                has_controller: matches!(service.runtime_state, ServiceRuntime::Controller(_)),
            };
            (
                ServiceStatusSnapshot::from_service(
                    key,
                    service,
                    display_name,
                    domain,
                    proxy_ports,
                    false,
                ),
                projection,
            )
        };

        Some((Self::build_service_status(snapshot).await, projection))
    }

    pub(super) async fn broadcast_service_update(&self, key: &ServiceKey) {
        if let Some((status, projection)) = self.get_service_status(key).await {
            let services = self.services.lock().await;
            if services
                .get(key)
                .is_some_and(|service| projection.matches(service))
            {
                let _ = self
                    .event_sender
                    .send(Event::ServiceUpdate(Box::new(status)));
            }
        }
    }

    pub async fn list(&self) -> Vec<ServiceStatus> {
        self.list_with_instance_owners(None)
            .await
            .into_iter()
            .map(|(_, status)| status)
            .collect()
    }

    pub(super) async fn list_with_instance_owners(
        &self,
        instance_filter: Option<ProjectInstanceId>,
    ) -> Vec<(ProjectInstanceId, ServiceStatus)> {
        self.list_with_instance_owner_snapshot(instance_filter)
            .await
            .entries
    }

    pub(super) async fn list_with_instance_owner_snapshot(
        &self,
        instance_filter: Option<ProjectInstanceId>,
    ) -> ServiceStatusListSnapshot {
        let proxy_ports = { *self.proxy_ports.lock().await };
        let mut snapshots = Vec::new();
        let mut managed_keys = HashSet::new();
        let attempt_generations = self.availability.snapshot_attempt_generations();
        let mut runtime_identities = HashMap::new();

        {
            let services = self.services.lock().await;

            for (key, service) in services.iter() {
                if instance_filter.is_some_and(|instance_id| service.instance_id != instance_id) {
                    continue;
                }
                managed_keys.insert(key.clone());
                runtime_identities
                    .entry(service.instance_id)
                    .or_insert_with(|| AvailabilityRuntimeIdentity {
                        configuration_revision: None,
                        attempt_generation: attempt_generations
                            .get(&service.instance_id)
                            .copied()
                            .unwrap_or_default(),
                        service_runtimes: BTreeMap::new(),
                    })
                    .service_runtimes
                    .insert(
                        key.clone(),
                        (
                            service.controller_generation,
                            matches!(&service.runtime_state, ServiceRuntime::Controller(_)),
                        ),
                    );
                let display_name = Self::service_display_name(key, service);
                let domain = self.domain_for_service(service.instance_id, &display_name);
                snapshots.push(ServiceStatusSnapshot::from_service(
                    key,
                    service,
                    display_name,
                    domain,
                    proxy_ports,
                    true,
                ));
            }
        }

        let published =
            {
                let registry = self.publication.registry().lock().await;
                for instance_id in registry.instances.keys().copied().filter(|instance_id| {
                    instance_filter.is_none_or(|filter| filter == *instance_id)
                }) {
                    runtime_identities
                        .entry(instance_id)
                        .or_insert_with(|| AvailabilityRuntimeIdentity {
                            configuration_revision: None,
                            attempt_generation: attempt_generations
                                .get(&instance_id)
                                .copied()
                                .unwrap_or_default(),
                            service_runtimes: BTreeMap::new(),
                        })
                        .configuration_revision = registry.configuration_revision(instance_id);
                }
                let mut published = Vec::new();
                for (instance_id, declarations) in registry.published_declarations() {
                    if instance_filter.is_some_and(|filter| filter != instance_id) {
                        continue;
                    }
                    let Some(record) = registry.instances.get(&instance_id).cloned() else {
                        continue;
                    };
                    for declaration in declarations.values() {
                        let key = ServiceKey::new(instance_id, declaration.service_name.clone());
                        if !managed_keys.contains(&key) {
                            published.push((record.clone(), declaration.clone()));
                        }
                    }
                }
                published
            };

        let mut results = Vec::new();
        for snapshot in snapshots {
            let instance_id = snapshot.instance_id;
            results.push((instance_id, Self::build_service_status(snapshot).await));
        }
        for (record, declaration) in published {
            let instance_id = record.id;
            results.push((
                instance_id,
                self.published_service_status(&record, &declaration).await,
            ));
        }
        results.sort_by(|(left_instance, left), (right_instance, right)| {
            left_instance
                .cmp(right_instance)
                .then_with(|| left.name.cmp(&right.name))
        });
        ServiceStatusListSnapshot {
            entries: results,
            runtime_identities,
        }
    }

    pub async fn resolve_service_by_domain(
        &self,
        domain: &str,
    ) -> Option<locald_core::resolver::DomainResolution> {
        let (claimed_instance_id, service_name) = {
            let index = self.publication.domain_index().snapshot();
            match index.resolve(domain) {
                Some(DomainTarget::Service {
                    project_instance_id,
                    service_name: Some(service_name),
                    ..
                }) => (*project_instance_id, service_name.clone()),
                Some(DomainTarget::Service {
                    service_name: None, ..
                }) => return Some(locald_core::resolver::DomainResolution::OwnershipOnly),
                Some(DomainTarget::Platform { .. }) | None => return None,
            }
        };
        if self.project_verification_pending(claimed_instance_id) {
            // Keep the domain claimed. Falling through would expose a platform
            // surface or route using a previous, unverified runtime.
            return Some(locald_core::resolver::DomainResolution::OwnershipOnly);
        }
        let published = {
            let catalog = self.publication.registry().lock().await;
            let record = catalog.instances.get(&claimed_instance_id);
            let declaration = catalog
                .published_declarations_for_instance(claimed_instance_id)
                .and_then(|declarations| {
                    declarations.values().find(|declaration| {
                        declaration.service_name.as_str() == service_name
                            || record
                                .and_then(|record| record.display_name.as_deref())
                                .is_some_and(|project_name| {
                                    service_name
                                        == format!(
                                            "{project_name}:{}",
                                            declaration.service_name.as_str()
                                        )
                                })
                    })
                });
            record.cloned().zip(declaration.cloned())
        };
        if let Some((record, declaration)) = published {
            let key = ServiceKey::new(
                declaration.project_instance_id,
                declaration.service_name.clone(),
            );
            let canonical_host = declaration.origin.domain().ok();
            let requested_is_primary = canonical_host
                .as_ref()
                .is_some_and(|canonical| canonical.as_str().eq_ignore_ascii_case(domain));
            let exact = self
                .publisher
                .authority()
                .projection_and_route(&key, requested_is_primary)
                .await;
            let (exact_state, route) = Self::validated_published_projection(
                &declaration,
                requested_is_primary,
                exact.ok().flatten(),
            );
            let status = self
                .published_service_status_with_state(&record, &declaration, Some(exact_state))
                .await;
            if let Some(publication) = status.publication {
                if publication.state == PublicationState::Ready
                    && let Some(route) = route
                {
                    return Some(locald_core::resolver::DomainResolution::PublishedReady {
                        name: status.name,
                        publication,
                        route,
                    });
                }
                return Some(
                    locald_core::resolver::DomainResolution::PublishedUnavailable {
                        name: status.name,
                        publication,
                    },
                );
            }
        }
        let runtime = {
            let services = self.services.lock().await;
            Self::service_key_for_instance(&services, claimed_instance_id, &service_name).and_then(
                |key| {
                    services.get(&key).map(|service| {
                        (service.runtime_state.clone(), service.controller_generation)
                    })
                },
            )
        };
        match runtime {
            None => Some(locald_core::resolver::DomainResolution::OwnershipOnly),
            Some((ServiceRuntime::None, runtime_generation)) => {
                Some(locald_core::resolver::DomainResolution::Service {
                    name: service_name,
                    port: None,
                    status: locald_core::state::ServiceState::Stopped,
                    runtime_generation,
                })
            }
            Some((ServiceRuntime::Controller(controller), runtime_generation)) => {
                let runtime = controller.lock().await.read_state().await;
                let port = (runtime.status == locald_core::state::ServiceState::Running)
                    .then_some(runtime.port)
                    .flatten();
                Some(locald_core::resolver::DomainResolution::Service {
                    name: service_name,
                    port,
                    status: runtime.status,
                    runtime_generation,
                })
            }
        }
    }

    pub(super) fn validated_published_projection(
        declaration: &PublishedServiceDeclaration,
        requested_is_primary: bool,
        exact: Option<(
            PublicationState,
            SemanticOrigin,
            PublishedHttpHealthPolicy,
            Option<locald_core::resolver::PublishedRoute>,
        )>,
    ) -> (
        PublicationState,
        Option<locald_core::resolver::PublishedRoute>,
    ) {
        match exact {
            Some((state, authority_origin, authority_health_policy, route))
                if authority_origin == declaration.origin
                    && authority_health_policy == declaration.health_policy
                    && (state != PublicationState::Ready
                        || route.is_some()
                        || !requested_is_primary) =>
            {
                (state, route)
            }
            Some(_) | None => (PublicationState::WaitingForPublisher, None),
        }
    }

    pub async fn project_availability_by_domain(
        &self,
        domain: &str,
    ) -> Option<ProjectAvailabilityStatus> {
        let (instance_id, presence) = {
            let index = self.publication.domain_index().snapshot();
            let instance_id = match index.resolve(domain) {
                Some(DomainTarget::Service {
                    project_instance_id,
                    ..
                }) => *project_instance_id,
                Some(DomainTarget::Platform { .. }) | None => return None,
            };
            let presence = self
                .publication
                .registry()
                .lock()
                .await
                .instances
                .get(&instance_id)
                .map_or(CatalogPresence::Missing, |record| record.presence);
            (instance_id, presence)
        };
        if self.project_verification_pending(instance_id) {
            return Some(self.pending_project_verification_status(instance_id));
        }
        let service_snapshot = self
            .list_with_instance_owner_snapshot(Some(instance_id))
            .await;
        let service_details = service_snapshot
            .entries
            .into_iter()
            .map(|(_, status)| status)
            .collect::<Vec<_>>();
        let runtime_identity = service_snapshot
            .runtime_identities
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
            .await
        {
            Ok(Some(status)) => Some(status),
            Ok(None) => Some(Self::inactive_project_availability(
                presence,
                "no_availability_state",
                "No availability demand or policy has been recorded; resume the project to start it."
                    .to_owned(),
            )),
            Err(error) => {
                warn!(
                    "failed to construct availability status for domain `{domain}` and instance {instance_id}: {error:#}"
                );
                None
            }
        }
    }

    pub(super) async fn resolve_unique_service_key(
        &self,
        name: &str,
    ) -> Result<Option<ServiceKey>> {
        let services = self.services.lock().await;
        Self::unique_service_key(&services, name)
    }

    pub(super) async fn resolve_instance_service_key(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Option<ServiceKey> {
        let services = self.services.lock().await;
        Self::service_key_for_instance(&services, instance_id, name)
    }

    pub(super) async fn resolve_selected_service_key(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<Option<ServiceKey>> {
        let managed = match instance_id {
            Some(instance_id) => Ok(self.resolve_instance_service_key(instance_id, name).await),
            None => self.resolve_unique_service_key(name).await,
        }?;
        if let Some(managed_key) = &managed
            && let Some(published_key) = self
                .resolve_selected_published_service_key(instance_id, name)
                .await?
        {
            return Err(super::AmbiguousSelectorError(format!(
                "service selector `{name}` is ambiguous between managed instance {} and externally published instance {}; select the intended project instance explicitly",
                managed_key.instance(),
                published_key.instance()
            ))
            .into());
        }
        Ok(managed)
    }

    pub(super) async fn resolve_selected_published_service_key(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<Option<ServiceKey>> {
        let registry = self.publication.registry().lock().await;
        let mut matches = Vec::new();
        for (candidate_instance, declarations) in registry.published_declarations() {
            if instance_id.is_some_and(|expected| expected != candidate_instance) {
                continue;
            }
            let display_name = registry
                .instances
                .get(&candidate_instance)
                .and_then(|record| record.display_name.as_deref());
            for service_name in declarations.keys() {
                let full_name =
                    display_name.map(|project_name| format!("{project_name}:{service_name}"));
                if service_name.as_str() == name || full_name.as_deref() == Some(name) {
                    matches.push(ServiceKey::new(candidate_instance, service_name.clone()));
                }
            }
        }
        let first = matches.pop();
        if let Some(other) = matches.pop() {
            let first = first
                .as_ref()
                .expect("second published match requires first");
            return Err(super::AmbiguousSelectorError(format!(
                "published service `{name}` is ambiguous across project instances {} and {}",
                first.instance(),
                other.instance()
            ))
            .into());
        }
        Ok(first)
    }

    pub(super) async fn selected_published_service_status(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<Option<ServiceStatus>> {
        let Some(key) = self
            .resolve_selected_published_service_key(instance_id, name)
            .await?
        else {
            return Ok(None);
        };
        let projection = {
            let registry = self.publication.registry().lock().await;
            registry
                .instances
                .get(&key.instance())
                .cloned()
                .zip(registry.published_declaration_by_key(&key).cloned())
        };
        let Some((record, declaration)) = projection else {
            return Ok(None);
        };
        Ok(Some(
            self.published_service_status(&record, &declaration).await,
        ))
    }

    pub(super) async fn reject_published_service_operation(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
        operation: &str,
    ) -> Result<()> {
        if self
            .resolve_selected_published_service_key(instance_id, name)
            .await?
            .is_some()
        {
            return Err(super::ExternallyManagedServiceError(format!(
                "service `{name}` is externally managed; locald cannot {operation} its process, binding, route, or data. Use the service's owning workflow instead; no lifecycle state was changed"
            ))
            .into());
        }
        Ok(())
    }

    pub(crate) async fn reject_published_service_logs(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<()> {
        if self
            .resolve_selected_published_service_key(instance_id, name)
            .await?
            .is_some()
        {
            return Err(super::ExternallyManagedServiceError(format!(
                "service `{name}` is externally managed; locald does not own its process logs. Inspect logs through the service's owning workflow"
            ))
            .into());
        }
        Ok(())
    }

    pub(super) async fn get_service_path_by_key(&self, key: &ServiceKey) -> Option<PathBuf> {
        let services = self.services.lock().await;
        services.get(key).map(|service| service.path.clone())
    }

    pub(crate) async fn resolve_project_instance_for_selector(
        &self,
        project_path: Option<&Path>,
    ) -> Result<Option<ProjectInstanceId>> {
        let Some(project_path) = project_path else {
            return Ok(None);
        };
        let canonical = Self::canonicalize_path(project_path);
        let (_, projection) = self.project_read_projection(&canonical).await;
        match projection {
            super::lifecycle_transactions::ProjectReadProjection::Catalogued(record) => {
                Ok(Some(record.instance_id))
            }
            super::lifecycle_transactions::ProjectReadProjection::Ambiguous => {
                Err(super::AmbiguousSelectorError(format!(
                    "project path `{}` matches multiple project instances",
                    canonical.display()
                ))
                .into())
            }
            super::lifecycle_transactions::ProjectReadProjection::UnresolvedLegacy
            | super::lifecycle_transactions::ProjectReadProjection::UnregisteredPhysical => {
                Ok(None)
            }
        }
    }

    pub async fn get_service_env(&self, name: &str) -> Result<HashMap<String, String>> {
        self.get_service_env_for_project(None, name).await
    }

    pub async fn get_service_env_for_project(
        &self,
        project_path: Option<&Path>,
        name: &str,
    ) -> Result<HashMap<String, String>> {
        let instance_id = self
            .resolve_project_instance_for_selector(project_path)
            .await?;
        let key = self.resolve_selected_service_key(instance_id, name).await?;
        let key = match key {
            Some(key) => key,
            None => {
                self.reject_published_service_operation(
                    instance_id,
                    name,
                    "provide a runtime environment for",
                )
                .await?;
                return Err(anyhow::Error::new(super::ServiceNotFoundError)
                    .context(format!("Service {name} not found")));
            }
        };
        let Some(_locator_guard) = self.lock_service_runtime_transition(&key).await else {
            return Err(anyhow::Error::new(super::ServiceNotFoundError)
                .context(format!("Service {name} not found")));
        };

        let (instance_id, config, service_config, path, port_result, sticky_port) = {
            let services = self.services.lock().await;
            let service = services.get(&key).ok_or_else(|| {
                anyhow::Error::new(super::ServiceNotFoundError)
                    .context(format!("Service {name} not found"))
            })?;

            let port_result = match &service.runtime_state {
                ServiceRuntime::Controller(c) => Err(c.clone()),
                ServiceRuntime::None => Ok(None),
            };

            (
                service.instance_id,
                service.config.clone(),
                service.service_config.clone(),
                service.path.clone(),
                port_result,
                service.sticky_port,
            )
        };

        let port = match port_result {
            Ok(p) => p,
            Err(c) => c.lock().await.read_state().await.port,
        };

        // Load .env if exists
        let env_path = path.join(".env");
        let mut dot_env_vars = HashMap::new();
        if env_path.exists() {
            if let Ok(iter) = dotenvy::from_path_iter(&env_path) {
                for (k, v) in iter.flatten() {
                    dot_env_vars.insert(k, v);
                }
            }
        }

        let trusted_launch_path = self.trusted_launch_path_if_present(instance_id).await?;
        let (mut combined_env, _) = Self::effective_service_env(
            &config,
            &dot_env_vars,
            &service_config,
            trusted_launch_path.as_deref(),
        );
        Self::ensure_host_launch_context(
            &config.project.name,
            Self::configured_service_name(name, &config),
            &service_config,
            &combined_env,
        )?;

        if let Some(p) = port.or(sticky_port) {
            combined_env.insert("PORT".to_string(), p.to_string());
        }

        let manager = self.clone();
        let lookup = move |service_name: String, field: String| {
            let manager = manager.clone();
            async move {
                manager
                    .get_service_field(&service_name, &field, instance_id)
                    .await
            }
        };

        let resolved_env = ConfigLoader::resolve_env(&combined_env, &config, lookup).await?;
        Ok(resolved_env)
    }

    /// Inspects the runtime details of a service.
    ///
    /// Returns a JSON value containing:
    /// - Configuration
    /// - PID / Container ID
    /// - Port assignments
    /// - Health status
    ///
    /// # Errors
    ///
    /// Returns an error if the service is not found.
    #[allow(clippy::significant_drop_tightening)]
    pub async fn inspect(&self, name: &str) -> Result<serde_json::Value> {
        self.inspect_selected_service(None, name).await
    }

    pub(crate) async fn inspect_instance_service(
        &self,
        instance_id: ProjectInstanceId,
        name: &str,
    ) -> Result<serde_json::Value> {
        self.inspect_selected_service(Some(instance_id), name).await
    }

    #[allow(clippy::significant_drop_tightening)]
    pub(super) async fn inspect_selected_service(
        &self,
        instance_id: Option<ProjectInstanceId>,
        name: &str,
    ) -> Result<serde_json::Value> {
        let key = self.resolve_selected_service_key(instance_id, name).await?;
        let Some(key) = key else {
            if let Some(status) = self
                .selected_published_service_status(instance_id, name)
                .await?
            {
                return Ok(serde_json::json!({
                    "name": status.name,
                    "instance_id": status.instance_id,
                    "service_type": status.service_type,
                    "pid": null,
                    "container_id": null,
                    "port": null,
                    "path": status.path,
                    "status": status.status,
                    "health_status": status.health_status,
                    "health_source": status.health_source,
                    "domain": status.domain,
                    "url": status.url,
                    "warnings": status.warnings,
                    "publication": status.publication,
                    "config": { "type": "published" },
                }));
            }
            anyhow::bail!("Service not found");
        };
        let proxy_ports = { *self.proxy_ports.lock().await };
        let (service_config, path, health_status, health_source, runtime_info, domain, warnings) = {
            let services = self.services.lock().await;
            let service = services
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("Service not found"))?;

            let short_name = Self::configured_service_name(name, &service.config);
            let config = service.config.services.get(short_name).cloned();

            let runtime_info = match &service.runtime_state {
                ServiceRuntime::Controller(c) => Err(c.clone()),
                ServiceRuntime::None => Ok((None::<u32>, None::<String>, None::<u16>, false)),
            };

            (
                config,
                service.path.clone(),
                service.health_status,
                service.health_source,
                runtime_info,
                self.domain_for_service(service.instance_id, name),
                service.warnings.clone(),
            )
        };

        let (pid, container_id, port, status) = match runtime_info {
            Ok((pid, container_id, port, is_running)) => (
                pid,
                container_id,
                port,
                if is_running {
                    locald_core::state::ServiceState::Running
                } else {
                    locald_core::state::ServiceState::Stopped
                },
            ),
            Err(c) => {
                let state = c.lock().await.read_state().await;
                (state.pid, None, state.port, state.status)
            }
        };

        let url = if status == locald_core::state::ServiceState::Running && port.is_some() {
            domain.as_ref().map_or_else(
                || port.map(|p| format!("http://localhost:{p}")),
                |d| Some(format_routed_domain_url(d, proxy_ports)),
            )
        } else {
            None
        };

        let mut info = serde_json::json!({
            "name": name,
            "instance_id": key.instance(),
            "pid": pid,
            "container_id": container_id,
            "port": port,
            "path": path,
            "health_status": health_status,
            "health_source": health_source,
            "domain": domain,
            "url": url,
            "warnings": warnings,
        });

        if let Some(obj) = info.as_object_mut() {
            obj.insert("config".to_string(), serde_json::to_value(&service_config)?);
        }

        Ok(info)
    }

    #[cfg(test)]
    pub(super) async fn collect_metrics(&self) {
        let services = {
            let services = self.services.lock().await;
            services
                .iter()
                .map(|(name, service)| {
                    (
                        name.clone(),
                        service.instance_id,
                        service.controller_generation,
                        service.runtime_state.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };

        for (name, instance_id, controller_generation, runtime) in services {
            if let ServiceRuntime::Controller(c) = runtime {
                let metrics = {
                    let c = c.lock().await;
                    c.metrics().await
                };

                if let Ok(Some(mut m)) = metrics {
                    let services = self.services.lock().await;
                    let current_display_name = services.get(&name).and_then(|service| {
                        (service.instance_id == instance_id
                            && service.controller_generation == controller_generation
                            && matches!(service.runtime_state, ServiceRuntime::Controller(_)))
                        .then(|| Self::service_display_name(&name, service))
                    });
                    if let Some(display_name) = current_display_name {
                        m.name = display_name;
                        m.instance_id = Some(instance_id);
                        m.service_name = Some(name.name().as_str().to_owned());
                        let _ = self.event_sender.send(Event::Metrics(m));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use locald_core::config::{ExecServiceConfig, ProjectConfig};
    use proptest::prelude::*;

    fn test_instance_id(seed: u128) -> ProjectInstanceId {
        format!("00000000-0000-0000-0000-{:012x}", seed.max(1))
            .parse()
            .expect("valid test ProjectInstanceId")
    }

    proptest! {
        #[test]
        fn prop_domain_target_compatibility_and_relative_domain_normalization(
            id_a in 1u128..=16,
            id_b in 1u128..=16,
            svc_a in "[a-z][a-z0-9]{0,6}",
            svc_b in "[a-z][a-z0-9]{0,6}",
            subdomain in "[a-z][a-z0-9]{0,6}",
            wildcard in any::<bool>(),
        ) {
            let inst_a = test_instance_id(id_a);
            let inst_b = test_instance_id(id_b);
            let pattern = if wildcard {
                format!("*.{subdomain}")
            } else {
                subdomain.clone()
            };
            let root_domain: DomainName = "demo.localhost".parse().expect("valid root domain");
            let parsed = ProcessManager::relative_service_domain(&root_domain, &pattern)
                .expect("valid relative service domain");
            if wildcard {
                prop_assert!(matches!(parsed, DomainPattern::Wildcard(_)));
            } else {
                prop_assert!(matches!(parsed, DomainPattern::Exact(_)));
            }

            let exact: DomainName = format!("{svc_a}.demo.localhost")
                .parse()
                .expect("valid exact domain");
            let index = DomainIndex::default()
                .replacing_instance(
                    inst_a,
                    [DomainClaim::service(exact.clone(), inst_a, svc_a.clone())],
                )
                .expect("valid domain index");

            let any_service_expected = DomainTarget::Service {
                project_instance_id: inst_b,
                service_name: None,
                primary: true,
            };
            prop_assert_eq!(
                domain_target_remains_compatible(&index, &exact, &any_service_expected),
                inst_a == inst_b
            );

            let specific_expected = DomainTarget::Service {
                project_instance_id: inst_b,
                service_name: Some(svc_b.clone()),
                primary: true,
            };
            prop_assert_eq!(
                domain_target_remains_compatible(&index, &exact, &specific_expected),
                inst_a == inst_b && svc_a == svc_b
            );
        }

        #[test]
        fn prop_service_projection_token_and_domain_claims_invariants(
            id_a in 1u128..=16,
            id_b in 1u128..=16,
            ctrl_gen_a in 0u64..=10,
            ctrl_gen_b in 0u64..=10,
            proj_gen_a in 0u64..=10,
            proj_gen_b in 0u64..=10,
            project_name in "[a-z][a-z0-9]{0,6}",
            service_name in "[a-z][a-z0-9]{0,6}",
        ) {
            let inst_a = test_instance_id(id_a);
            let inst_b = test_instance_id(id_b);
            let service_cfg = ServiceConfig::Typed(TypedServiceConfig::Exec(ExecServiceConfig {
                command: Some("true".to_owned()),
                workdir: None,
                build: None,
                common: Default::default(),
            }));
            let mut config = LocaldConfig {
                project: ProjectConfig {
                    name: project_name,
                    ..ProjectConfig::default()
                },
                ..LocaldConfig::default()
            };
            config.services.insert(service_name, service_cfg.clone());

            let claims = ProcessManager::build_domain_claims(inst_a, &config, None)
                .expect("build_domain_claims succeeds");
            prop_assert!(!claims.is_empty());

            let service = Service {
                instance_id: inst_a,
                controller_generation: ctrl_gen_a,
                projection_generation: proj_gen_a,
                config,
                service_config: service_cfg,
                resolved_env: HashMap::new(),
                runtime_state: ServiceRuntime::None,
                sticky_port: None,
                pending_port_guard: None,
                generated_files: None,
                path: PathBuf::from("/tmp/project"),
                health_status: HealthStatus::Unknown,
                health_source: HealthSource::None,
                warnings: Vec::new(),
            };
            let token = ServiceProjectionToken {
                instance_id: inst_b,
                controller_generation: ctrl_gen_b,
                projection_generation: proj_gen_b,
                has_controller: false,
            };
            prop_assert_eq!(
                token.matches(&service),
                inst_a == inst_b && ctrl_gen_a == ctrl_gen_b && proj_gen_a == proj_gen_b
            );
            let with_controller = ServiceProjectionToken {
                instance_id: inst_a,
                controller_generation: ctrl_gen_a,
                projection_generation: proj_gen_a,
                has_controller: true,
            };
            prop_assert!(!with_controller.matches(&service));
        }
    }
}
