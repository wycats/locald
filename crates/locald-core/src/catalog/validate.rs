use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::ServiceName;
use crate::domain::{DomainPattern, DomainTarget};
use crate::identity::{
    ProjectId, ProjectInstanceId, RepositoryId, WorktreeId, derive_project_id,
    derive_project_instance_id,
};

use super::reconcile::{validate_presence, validate_uuid_version};
use super::records::{ProjectInstanceOrigin, ProjectOrigin};
use super::{CATALOG_VERSION, CatalogError, ProjectCatalog};

impl ProjectCatalog {
    pub fn validate(&self) -> Result<(), CatalogError> {
        if self.version != CATALOG_VERSION {
            return Err(CatalogError::Invariant(format!(
                "in-memory schema version {} is not {CATALOG_VERSION}",
                self.version
            )));
        }
        self.domain_index.validate()?;
        for instance_id in self.agent_bindings.values() {
            if !self.instances.contains_key(instance_id) {
                return Err(CatalogError::Invariant(
                    "agent conversation binding references a missing project instance".to_owned(),
                ));
            }
        }
        for (instance_id, revision) in &self.retired_configuration_revisions {
            if *revision == 0 {
                return Err(CatalogError::Invariant(format!(
                    "retired configuration revision for {instance_id} must be nonzero"
                )));
            }
            if self.instances.contains_key(instance_id) {
                return Err(CatalogError::Invariant(format!(
                    "retired configuration revision for {instance_id} overlaps a live project instance"
                )));
            }
        }
        for (domain, target) in self
            .domain_index
            .claims()
            .iter()
            .chain(self.domain_index.wildcard_claims())
        {
            if let DomainTarget::Service {
                project_instance_id,
                ..
            } = target
                && !self.instances.contains_key(project_instance_id)
            {
                return Err(CatalogError::Invariant(format!(
                    "domain `{domain}` references missing project instance {project_instance_id}"
                )));
            }
        }
        let mut current_repository_paths = BTreeMap::<&Path, RepositoryId>::new();
        for (id, record) in &self.repositories {
            if id != &record.id {
                return Err(CatalogError::Invariant(format!(
                    "repository map key {id} does not match record {}",
                    record.id
                )));
            }
            validate_uuid_version("repository", &id.to_string(), id.as_uuid(), 4)?;
            validate_presence(
                "repository",
                &id.to_string(),
                record.presence,
                record.current_git_dir.as_deref(),
            )?;
            if let Some(path) = record.current_git_dir.as_deref()
                && let Some(previous) = current_repository_paths.insert(path, *id)
            {
                return Err(CatalogError::Invariant(format!(
                    "repositories {previous} and {id} both claim current Git directory `{}`",
                    path.display()
                )));
            }
        }
        let mut current_worktree_paths = BTreeMap::<&Path, WorktreeId>::new();
        for (id, record) in &self.worktrees {
            if id != &record.id || !self.repositories.contains_key(&record.repository_id) {
                return Err(CatalogError::Invariant(format!(
                    "worktree {id} has an invalid key or repository relationship"
                )));
            }
            validate_uuid_version("worktree", &id.to_string(), id.as_uuid(), 4)?;
            validate_presence(
                "worktree",
                &id.to_string(),
                record.presence,
                record.current_path.as_deref(),
            )?;
            if let Some(path) = record.current_path.as_deref()
                && let Some(previous) = current_worktree_paths.insert(path, *id)
            {
                return Err(CatalogError::Invariant(format!(
                    "worktrees {previous} and {id} both claim current path `{}`",
                    path.display()
                )));
            }
        }
        for (id, record) in &self.projects {
            if id != &record.id {
                return Err(CatalogError::Invariant(format!(
                    "project map key {id} does not match record {}",
                    record.id
                )));
            }
            match &record.origin {
                ProjectOrigin::Git {
                    repository_id,
                    repository_relative_root,
                } => {
                    if !self.repositories.contains_key(repository_id) {
                        return Err(CatalogError::Invariant(format!(
                            "project {id} references missing repository {repository_id}"
                        )));
                    }
                    let expected = derive_project_id(
                        *repository_id,
                        repository_relative_root,
                        repository_relative_root,
                    )?;
                    if *id != expected {
                        return Err(CatalogError::Invariant(format!(
                            "Git project {id} does not match its repository and relative root"
                        )));
                    }
                }
                ProjectOrigin::NonGit => {
                    validate_uuid_version("non-Git project", &id.to_string(), id.as_uuid(), 4)?;
                }
            }
        }

        let mut current_paths = BTreeMap::<&Path, ProjectInstanceId>::new();
        let mut reserved_domain_slugs = BTreeMap::<(ProjectId, &str), ProjectInstanceId>::new();
        for (id, record) in &self.instances {
            if id != &record.id || !self.projects.contains_key(&record.project_id) {
                return Err(CatalogError::Invariant(format!(
                    "project instance {id} has an invalid key or project relationship"
                )));
            }
            validate_presence(
                "project instance",
                &id.to_string(),
                record.presence,
                record.current_path.as_deref(),
            )?;
            match (&record.origin, &self.projects[&record.project_id].origin) {
                (
                    ProjectInstanceOrigin::Git { worktree_id },
                    ProjectOrigin::Git { repository_id, .. },
                ) => {
                    let worktree = self.worktrees.get(worktree_id).ok_or_else(|| {
                        CatalogError::Invariant(format!(
                            "project instance {id} references missing worktree {worktree_id}"
                        ))
                    })?;
                    if worktree.repository_id != *repository_id {
                        return Err(CatalogError::Invariant(format!(
                            "project instance {id} crosses repository identities"
                        )));
                    }
                    let expected = derive_project_instance_id(*worktree_id, record.project_id);
                    if *id != expected {
                        return Err(CatalogError::Invariant(format!(
                            "Git project instance {id} does not match its worktree and project"
                        )));
                    }
                }
                (ProjectInstanceOrigin::NonGit, ProjectOrigin::NonGit) => {
                    validate_uuid_version(
                        "non-Git project instance",
                        &id.to_string(),
                        id.as_uuid(),
                        4,
                    )?;
                }
                _ => {
                    return Err(CatalogError::Invariant(format!(
                        "project instance {id} mixes Git and non-Git identities"
                    )));
                }
            }
            if let Some(path) = record.current_path.as_deref()
                && let Some(previous) = current_paths.insert(path, *id)
            {
                return Err(CatalogError::Invariant(format!(
                    "instances {previous} and {id} both claim current path `{}`",
                    path.display()
                )));
            }
            if let Some(slug) = record.domain_slug.as_deref() {
                if crate::worktree::sanitize_slug_hint(slug).as_deref() != Some(slug) {
                    return Err(CatalogError::Invariant(format!(
                        "project instance {id} has invalid persistent domain slug `{slug}`"
                    )));
                }
                if let Some(previous) = reserved_domain_slugs.insert((record.project_id, slug), *id)
                {
                    return Err(CatalogError::Invariant(format!(
                        "project instances {previous} and {id} both reserve domain slug `{slug}`"
                    )));
                }
            }
            let indexed_domains = self.domain_index.domains_for_instance(*id);
            if record.domain_claims != indexed_domains {
                return Err(CatalogError::Invariant(format!(
                    "project instance {id} domain claims do not match the persistent domain index"
                )));
            }
        }
        self.validate_published_services()?;
        for (path, instance_id) in &self.legacy_paths {
            if !self.instances.contains_key(instance_id) {
                return Err(CatalogError::Invariant(format!(
                    "legacy path `{}` references missing instance {instance_id}",
                    path.display()
                )));
            }
            if let Some(current_instance_id) = current_paths.get(path.as_path())
                && current_instance_id != instance_id
            {
                return Err(CatalogError::Invariant(format!(
                    "legacy path `{}` references instance {instance_id} while active instance {current_instance_id} claims it",
                    path.display()
                )));
            }
            if self.unresolved_legacy.contains_key(path) {
                return Err(CatalogError::Invariant(format!(
                    "legacy path `{}` is both resolved and unresolved",
                    path.display()
                )));
            }
        }
        for (path, record) in &self.unresolved_legacy {
            if path != &record.path {
                return Err(CatalogError::Invariant(format!(
                    "unresolved legacy key `{}` does not match record `{}`",
                    path.display(),
                    record.path.display()
                )));
            }
            if current_paths.contains_key(path.as_path()) {
                return Err(CatalogError::Invariant(format!(
                    "unresolved legacy path `{}` is also claimed by an identified instance",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    fn validate_published_services(&self) -> Result<(), CatalogError> {
        let mut projected_claims =
            BTreeMap::<DomainPattern, (ProjectInstanceId, ServiceName)>::new();
        for (instance_id, declarations) in &self.published_services {
            let instance = self.instances.get(instance_id).ok_or_else(|| {
                CatalogError::Invariant(format!(
                    "published declarations reference missing project instance {instance_id}"
                ))
            })?;
            if declarations.is_empty() {
                return Err(CatalogError::Invariant(format!(
                    "project instance {instance_id} has an empty published declaration map"
                )));
            }
            for (service_name, declaration) in declarations {
                if service_name != &declaration.service_name
                    || declaration.project_instance_id != *instance_id
                {
                    return Err(CatalogError::Invariant(format!(
                        "published declaration key for `{service_name}` does not match its redundant service or project identity"
                    )));
                }
                if declaration.configuration_revision == 0
                    || declaration.configuration_revision != instance.configuration_revision
                {
                    return Err(CatalogError::Invariant(format!(
                        "published service `{service_name}` in instance {instance_id} has configuration revision {}, but the instance owns revision {}",
                        declaration.configuration_revision, instance.configuration_revision
                    )));
                }
                declaration.health_policy.validate()?;
                if declaration.domain_claims.is_empty()
                    || !declaration
                        .domain_claims
                        .iter()
                        .any(DomainPattern::is_exact)
                {
                    return Err(CatalogError::Invariant(format!(
                        "published service `{service_name}` in instance {instance_id} must own at least one exact domain claim"
                    )));
                }
                let origin_domain = declaration.origin.domain()?;
                let origin_pattern = DomainPattern::exact(origin_domain.clone());
                if !declaration.domain_claims.contains(&origin_pattern) {
                    return Err(CatalogError::Invariant(format!(
                        "published service `{service_name}` origin `{}` is not in its complete domain claim set",
                        declaration.origin
                    )));
                }

                let mut target_runtime_name = None::<String>;
                for pattern in &declaration.domain_claims {
                    if let Some((owner, owner_service)) = projected_claims
                        .insert(pattern.clone(), (*instance_id, service_name.clone()))
                    {
                        return Err(CatalogError::Invariant(format!(
                            "published services `{owner_service}` in instance {owner} and `{service_name}` in instance {instance_id} both project domain `{pattern}`"
                        )));
                    }
                    let target = match pattern {
                        DomainPattern::Exact(domain) => self.domain_index.claims().get(domain),
                        DomainPattern::Wildcard(suffix) => {
                            self.domain_index.wildcard_claims().get(suffix)
                        }
                    }
                    .ok_or_else(|| {
                        CatalogError::Invariant(format!(
                            "published service `{service_name}` projects domain `{pattern}` that is absent from the domain index"
                        ))
                    })?;
                    let DomainTarget::Service {
                        project_instance_id,
                        service_name: Some(runtime_name),
                        primary,
                    } = target
                    else {
                        return Err(CatalogError::Invariant(format!(
                            "published service `{service_name}` domain `{pattern}` does not target a concrete service"
                        )));
                    };
                    if project_instance_id != instance_id {
                        return Err(CatalogError::Invariant(format!(
                            "published service `{service_name}` domain `{pattern}` targets project instance {project_instance_id}, not {instance_id}"
                        )));
                    }
                    if let Some(expected) = &target_runtime_name {
                        if expected != runtime_name {
                            return Err(CatalogError::Invariant(format!(
                                "published service `{service_name}` domain claims target several runtime service names"
                            )));
                        }
                    } else {
                        target_runtime_name = Some(runtime_name.clone());
                    }
                    let is_origin = pattern == &origin_pattern;
                    if *primary != is_origin {
                        return Err(CatalogError::Invariant(format!(
                            "published service `{service_name}` domain `{pattern}` has primary={primary}, but its canonical origin is `{origin_domain}`"
                        )));
                    }
                }

                let runtime_name = target_runtime_name.ok_or_else(|| {
                    CatalogError::Invariant(format!(
                        "published service `{service_name}` has no concrete domain target"
                    ))
                })?;
                let indexed_claims = self
                    .domain_index
                    .claims()
                    .iter()
                    .filter_map(|(domain, target)| match target {
                        DomainTarget::Service {
                            project_instance_id,
                            service_name: Some(candidate),
                            ..
                        } if project_instance_id == instance_id && candidate == &runtime_name => {
                            Some(DomainPattern::exact(domain.clone()))
                        }
                        DomainTarget::Platform { .. } | DomainTarget::Service { .. } => None,
                    })
                    .chain(self.domain_index.wildcard_claims().iter().filter_map(
                        |(suffix, target)| match target {
                            DomainTarget::Service {
                                project_instance_id,
                                service_name: Some(candidate),
                                ..
                            } if project_instance_id == instance_id
                                && candidate == &runtime_name =>
                            {
                                Some(DomainPattern::wildcard(suffix.clone()))
                            }
                            DomainTarget::Platform { .. } | DomainTarget::Service { .. } => None,
                        },
                    ))
                    .collect::<BTreeSet<_>>();
                if indexed_claims != declaration.domain_claims {
                    return Err(CatalogError::Invariant(format!(
                        "published service `{service_name}` domain claims are not the complete domain-index projection for runtime service `{runtime_name}`"
                    )));
                }
            }
        }
        Ok(())
    }
}
