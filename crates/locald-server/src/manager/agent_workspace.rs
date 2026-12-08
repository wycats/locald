use super::ProcessManager;
use super::availability_runtime::AvailabilityRuntimeIdentity;
use crate::agent_context::resolve_agent_workspace;
use anyhow::{Context, Result};
use locald_core::registry::Registry;
use locald_core::state::{HealthStatus, ServiceState};
use locald_core::{
    AgentConversationKey, AgentProjectRegistration, AgentProjectStatus, AgentServiceStatus,
    AgentWorkspaceContext, AgentWorktreeStatus, CatalogError, CatalogPresence, DemandKey,
    ProjectAvailabilityStatus, ProjectDiscovery, ProjectInstanceId, ProjectInstanceOrigin,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

impl ProcessManager {
    /// Inspect the project selected by private ambient agent context.
    ///
    /// The operation may persist the first conversation-to-instance binding
    /// for an already registered project. It never creates availability
    /// demand, registers a new project, or starts services.
    pub(crate) async fn agent_inspect_project(
        &self,
        context: &AgentWorkspaceContext,
    ) -> Result<AgentProjectStatus> {
        let workspace = resolve_agent_workspace(context).await?;
        let discovery = Registry::discover(workspace.clone()).await?;
        let registered_instance = {
            let registry = self.publication.registry().lock().await;
            Self::validate_agent_binding_target(&registry, &context.conversation, &discovery)?;
            Self::registered_instance_for_discovery(&registry, &discovery)
        };

        if let Some(instance_id) = registered_instance {
            if self
                .reconcile_and_bind_agent_conversation(
                    &context.conversation,
                    &discovery,
                    instance_id,
                )
                .await?
            {
                self.agent_project_status_for_instance(instance_id).await
            } else {
                self.agent_unregistered_project_status(discovery).await
            }
        } else {
            self.agent_unregistered_project_status(discovery).await
        }
    }

    /// Ensure the project selected by private ambient agent context.
    ///
    /// Conversation ownership is derived server-side after authenticating the
    /// locald MCP adapter. The binding is durable before the availability
    /// demand is published.
    pub(crate) async fn agent_ensure_project(
        &self,
        context: &AgentWorkspaceContext,
        trusted_launch_path: Option<String>,
    ) -> Result<AgentProjectStatus> {
        let workspace = resolve_agent_workspace(context).await?;
        let discovery = Registry::discover(workspace.clone()).await?;
        {
            let registry = self.publication.registry().lock().await;
            Self::validate_agent_binding_target(&registry, &context.conversation, &discovery)?;
        }
        let demand = DemandKey::agent_conversation_key(&context.conversation)
            .map_err(|error| anyhow::anyhow!("invalid agent demand identity: {error}"))?;
        self.ensure_project_with_trusted_launch_path(
            workspace,
            demand,
            trusted_launch_path,
            None,
            false,
            Some(context.conversation.clone()),
        )
        .await?;
        let instance_id = {
            let registry = self.publication.registry().lock().await;
            registry
                .agent_binding(&context.conversation)
                .context("agent ensure completed without a durable conversation binding")?
        };
        self.agent_project_status_for_instance(instance_id).await
    }

    pub(super) fn registered_instance_for_discovery(
        registry: &Registry,
        discovery: &ProjectDiscovery,
    ) -> Option<ProjectInstanceId> {
        match discovery.git_project_instance_id() {
            Some(instance_id) => registry
                .instances
                .contains_key(&instance_id)
                .then_some(instance_id),
            None => Self::non_git_instance_for_path(registry, discovery.project_root()),
        }
    }

    pub(super) fn non_git_instance_for_path(
        registry: &Registry,
        path: &Path,
    ) -> Option<ProjectInstanceId> {
        registry
            .instances
            .iter()
            .filter(|(_, record)| matches!(record.origin, ProjectInstanceOrigin::NonGit))
            .filter(|(_, record)| {
                record.current_path.as_deref() == Some(path) || record.last_known_path == path
            })
            .max_by_key(|(id, record)| {
                (
                    record.current_path.as_deref() == Some(path),
                    record.last_seen,
                    **id,
                )
            })
            .map(|(id, _)| *id)
    }

    pub(super) fn validate_agent_binding_target(
        registry: &Registry,
        conversation: &AgentConversationKey,
        discovery: &ProjectDiscovery,
    ) -> Result<()> {
        let Some(bound_instance) = registry.agent_binding(conversation) else {
            return Ok(());
        };
        let discovered_instance = discovery
            .git_project_instance_id()
            .or_else(|| Self::non_git_instance_for_path(registry, discovery.project_root()));
        let same_target = discovered_instance == Some(bound_instance)
            || (discovered_instance.is_none()
                && registry
                    .instances
                    .get(&bound_instance)
                    .is_some_and(|record| {
                        matches!(record.origin, ProjectInstanceOrigin::NonGit)
                            && (record.current_path.as_deref() == Some(discovery.project_root())
                                || record.last_known_path == discovery.project_root())
                    }));
        if same_target {
            return Ok(());
        }
        let bound_path = registry
            .instances
            .get(&bound_instance)
            .map(|record| {
                record
                    .current_path
                    .as_deref()
                    .unwrap_or(&record.last_known_path)
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| "its original locald worktree".to_owned());
        anyhow::bail!(
            "this agent conversation is already bound to `{bound_path}`; ambient context now resolves to `{}` and cannot silently retarget the conversation",
            discovery.project_root().display()
        )
    }

    pub(super) async fn bind_agent_conversation(
        &self,
        conversation: &AgentConversationKey,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let registry = self.publication.registry().lock().await;
        match registry.agent_binding(conversation) {
            Some(bound) if bound == instance_id => return Ok(()),
            Some(_) => {
                return Err(CatalogError::AgentBindingConflict).context(
                    "agent conversation binding changed during ambient project resolution",
                );
            }
            None => {}
        }
        let catalog_base = registry.clone();
        let mut candidate = catalog_base.clone();
        candidate.bind_agent_conversation(conversation.clone(), instance_id)?;
        drop(registry);
        self.publish_catalog_transition_locked(&publication_guard, catalog_base, candidate)
            .await
            .into_result()
            .context("failed to persist the ambient agent conversation binding")
    }

    pub(super) async fn reconcile_and_bind_agent_conversation(
        &self,
        conversation: &AgentConversationKey,
        discovery: &ProjectDiscovery,
        instance_id: ProjectInstanceId,
    ) -> Result<bool> {
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let registry = self.publication.registry().lock().await;
        let catalog_base = registry.clone();
        let mut candidate = catalog_base.clone();
        if !candidate.instances.contains_key(&instance_id) {
            return Ok(false);
        }
        if Self::agent_discovery_requires_reconciliation(&candidate, instance_id, discovery) {
            let reconciled = candidate
                .register_project(discovery.clone(), None)
                .context("failed to reconcile ambient project metadata")?;
            anyhow::ensure!(
                reconciled == instance_id,
                "ambient project identity changed while reconciling its catalog metadata"
            );
        }
        candidate.bind_agent_conversation(conversation.clone(), instance_id)?;
        if candidate == *registry {
            return Ok(true);
        }
        drop(registry);
        self.publish_catalog_transition_locked(&publication_guard, catalog_base, candidate)
            .await
            .into_result()
            .context("failed to persist ambient project metadata and conversation binding")?;
        Ok(true)
    }

    pub(super) fn agent_discovery_requires_reconciliation(
        registry: &Registry,
        instance_id: ProjectInstanceId,
        discovery: &ProjectDiscovery,
    ) -> bool {
        let Some(instance) = registry.instances.get(&instance_id) else {
            return true;
        };
        if instance.current_path.as_deref() != Some(discovery.project_root())
            || instance.presence != CatalogPresence::Active
        {
            return true;
        }
        match discovery {
            ProjectDiscovery::Git {
                resolved,
                branch,
                head,
            } => {
                let Some(repository) = registry.repositories.get(&resolved.identity.repository_id)
                else {
                    return true;
                };
                let Some(worktree) = registry.worktrees.get(&resolved.identity.worktree_id) else {
                    return true;
                };
                repository.current_git_dir.as_deref() != Some(&resolved.common_git_dir)
                    || repository.presence != CatalogPresence::Active
                    || worktree.current_path.as_deref() != Some(&resolved.worktree_root)
                    || worktree.presence != CatalogPresence::Active
                    || worktree.branch != *branch
                    || worktree.head != *head
            }
            ProjectDiscovery::NonGit { .. } => false,
        }
    }

    pub(super) async fn agent_unregistered_project_status(
        &self,
        discovery: ProjectDiscovery,
    ) -> Result<AgentProjectStatus> {
        let project_path = discovery.project_root().to_path_buf();
        let (config, _) = self
            .load_managed_config(&project_path)
            .await
            .with_context(|| {
                format!(
                    "failed to load ambient locald project `{}`",
                    project_path.display()
                )
            })?;
        let worktree = match &discovery {
            ProjectDiscovery::Git {
                resolved,
                branch,
                head,
            } => Some(AgentWorktreeStatus {
                linked: discovery.is_linked_worktree(),
                label: resolved
                    .worktree_root
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
                domain_slug: None,
                branch: branch.clone(),
                head: head.clone(),
            }),
            ProjectDiscovery::NonGit { .. } => None,
        };
        let mut services = config
            .services
            .iter()
            .map(|(name, service)| {
                let published = service.is_published();
                AgentServiceStatus {
                    name: name.clone(),
                    service_type: locald_core::ipc::ServiceType::from(service),
                    status: if published {
                        ServiceState::ExternallyManaged
                    } else {
                        ServiceState::Stopped
                    },
                    health_status: HealthStatus::Unknown,
                    url: None,
                    publication: None,
                }
            })
            .collect::<Vec<_>>();
        services.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(AgentProjectStatus {
            registration: AgentProjectRegistration::Unregistered,
            project_path,
            project_name: Some(config.project.name),
            worktree,
            availability: None,
            services,
            urls: Vec::new(),
        })
    }

    pub(super) async fn agent_project_status_for_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<AgentProjectStatus> {
        let (project_path, mut project_name, presence, worktree) = {
            let registry = self.publication.registry().lock().await;
            let record = registry
                .instances
                .get(&instance_id)
                .context("ambient agent project is no longer catalogued")?;
            let project_path = record
                .current_path
                .clone()
                .unwrap_or_else(|| record.last_known_path.clone());
            let worktree = match record.origin {
                ProjectInstanceOrigin::Git { worktree_id } => {
                    let worktree = registry.worktrees.get(&worktree_id).with_context(
                        || "ambient agent project references missing worktree metadata",
                    )?;
                    Some(AgentWorktreeStatus {
                        linked: record.domain_slug.is_some(),
                        label: worktree.display_name.clone().or_else(|| {
                            worktree
                                .current_path
                                .as_deref()
                                .unwrap_or(&worktree.last_known_path)
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                        }),
                        domain_slug: record.domain_slug.clone(),
                        branch: worktree.branch.clone(),
                        head: worktree.head.clone(),
                    })
                }
                ProjectInstanceOrigin::NonGit => None,
            };
            (
                project_path,
                record.display_name.clone(),
                record.presence,
                worktree,
            )
        };

        let configured_services = if presence == CatalogPresence::Active {
            let (config, _) = self
                .load_managed_config(&project_path)
                .await
                .with_context(|| {
                    format!(
                        "failed to load catalogued ambient locald project `{}`",
                        project_path.display()
                    )
                })?;
            if project_name.is_none() {
                project_name = Some(config.project.name);
            }
            Some(config.services)
        } else {
            None
        };
        let service_snapshot = self
            .list_with_instance_owner_snapshot(Some(instance_id))
            .await;
        let runtime_identity = service_snapshot
            .runtime_identities
            .get(&instance_id)
            .cloned()
            .unwrap_or_else(|| AvailabilityRuntimeIdentity {
                configuration_revision: None,
                attempt_generation: 0,
                service_runtimes: BTreeMap::new(),
            });
        let mut runtime_statuses = service_snapshot
            .entries
            .into_iter()
            .map(|(_, status)| status)
            .collect::<Vec<_>>();
        runtime_statuses.sort_by(|left, right| {
            left.service_name
                .as_deref()
                .unwrap_or(&left.name)
                .cmp(right.service_name.as_deref().unwrap_or(&right.name))
        });
        let availability = self
            .project_availability_status_with_runtime_identity(
                instance_id,
                presence,
                &runtime_statuses,
                &runtime_identity,
            )
            .await?
            .or_else(|| {
                Some(Self::inactive_project_availability(
                    presence,
                    "no_availability_state",
                    "No availability demand or policy has been recorded; call `ensure_available` to start the project."
                        .to_owned(),
                ))
            })
            .map(Self::agent_safe_availability);
        let advertised_https_port = self.proxy_ports.lock().await.1;
        let mut urls = BTreeSet::new();
        let mut services = runtime_statuses
            .into_iter()
            .map(|status| {
                let name = status.service_name.unwrap_or(status.name);
                let url = if matches!(
                    status.service_type,
                    locald_core::ipc::ServiceType::Postgres | locald_core::ipc::ServiceType::Worker
                ) {
                    None
                } else if status.domain.is_some() {
                    status.url
                } else {
                    None
                };
                if let Some(url) = &url {
                    urls.insert(url.clone());
                }
                (
                    name.clone(),
                    AgentServiceStatus {
                        name,
                        service_type: status.service_type,
                        status: status.status,
                        health_status: status.health_status,
                        url,
                        publication: status.publication,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        if let Some(configured_services) = configured_services {
            for (name, service) in configured_services {
                services.entry(name.clone()).or_insert_with(|| {
                    let service_type = locald_core::ipc::ServiceType::from(&service);
                    let url = if matches!(
                        service_type,
                        locald_core::ipc::ServiceType::Postgres
                            | locald_core::ipc::ServiceType::Worker
                    ) {
                        None
                    } else {
                        let runtime_name = project_name
                            .as_deref()
                            .map(|project_name| format!("{project_name}:{name}"));
                        runtime_name
                            .as_deref()
                            .and_then(|runtime_name| {
                                self.domain_for_service(instance_id, runtime_name)
                            })
                            .and_then(|domain| {
                                advertised_https_port
                                    .map(|port| Self::agent_https_url(&domain, port))
                            })
                    };
                    if let Some(url) = &url {
                        urls.insert(url.clone());
                    }
                    AgentServiceStatus {
                        name,
                        service_type,
                        status: if service_type == locald_core::ipc::ServiceType::Published {
                            ServiceState::ExternallyManaged
                        } else {
                            ServiceState::Stopped
                        },
                        health_status: HealthStatus::Unknown,
                        url,
                        publication: None,
                    }
                });
            }
        }
        Ok(AgentProjectStatus {
            registration: AgentProjectRegistration::Registered,
            project_path,
            project_name,
            worktree,
            availability,
            services: services.into_values().collect(),
            urls: urls.into_iter().collect(),
        })
    }

    pub(super) fn agent_safe_availability(
        mut availability: ProjectAvailabilityStatus,
    ) -> ProjectAvailabilityStatus {
        if availability.last_error.is_some() {
            availability.last_error = Some(
                "The last project convergence attempt failed; inspect the project logs for details."
                    .to_owned(),
            );
        }
        availability
    }

    pub(super) fn agent_https_url(domain: &str, advertised_https_port: u16) -> String {
        match advertised_https_port {
            443 => format!("https://{domain}"),
            port => format!("https://{domain}:{port}"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use locald_core::{AvailabilityReason, ProjectLifecycleState};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn prop_agent_https_url_formats_standard_and_custom_ports(
            label in "[a-z][a-z0-9-]{0,12}",
            port in 1u16..=65535,
        ) {
            let domain = format!("{label}.localhost");
            let url = ProcessManager::agent_https_url(&domain, port);
            if port == 443 {
                prop_assert_eq!(url, format!("https://{domain}"));
            } else {
                prop_assert_eq!(url, format!("https://{domain}:{port}"));
            }
        }

        #[test]
        fn prop_agent_safe_availability_redacts_only_last_error(
            desired in any::<bool>(),
            always_on in any::<bool>(),
            paused in any::<bool>(),
            secret_err in proptest::option::of("[a-zA-Z0-9 /:_.-]{1,40}"),
        ) {
            let input = ProjectAvailabilityStatus {
                desired,
                state: ProjectLifecycleState::Stopped,
                always_on,
                paused,
                reasons: vec![AvailabilityReason {
                    code: "test".to_owned(),
                    message: "ok".to_owned(),
                }],
                demands: Vec::new(),
                next_transition_at: None,
                last_error: secret_err.clone(),
            };
            let output = ProcessManager::agent_safe_availability(input);
            prop_assert_eq!(output.desired, desired);
            prop_assert_eq!(output.always_on, always_on);
            prop_assert_eq!(output.paused, paused);
            match secret_err {
                Some(_) => prop_assert_eq!(
                    output.last_error.as_deref(),
                    Some("The last project convergence attempt failed; inspect the project logs for details.")
                ),
                None => prop_assert_eq!(output.last_error, None),
            }
        }
    }
}
