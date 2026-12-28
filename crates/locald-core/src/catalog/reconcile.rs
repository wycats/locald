use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use uuid::Uuid;

use crate::identity::{
    IdentityError, LocatorVerification, ProjectId, ProjectIdentity, ProjectInstanceId,
    RepositoryId, ResolvedProjectIdentity, WorktreeId, classify_project_locator,
    inspect_git_project_identity, inspect_repository_id, resolve_git_project_identity,
};

use super::records::{
    CatalogPresence, ProjectDiscovery, ProjectEntry, ProjectInstanceOrigin, ProjectInstanceRecord,
    ProjectOrigin, ProjectRecord, RepositoryRecord, UnresolvedLegacyProject, WorktreeRecord,
};
use super::{CatalogError, ProjectCatalog};

impl ProjectCatalog {
    pub async fn discover(project_root: PathBuf) -> Result<ProjectDiscovery, CatalogError> {
        tokio::task::spawn_blocking(move || discover_project(&project_root))
            .await
            .map_err(|source| CatalogError::TaskJoin {
                operation: "discovery",
                reason: source.to_string(),
            })?
    }

    /// Reconcile a discovered project and return its stable project-instance ID.
    pub fn register_project(
        &mut self,
        discovery: ProjectDiscovery,
        display_name: Option<String>,
    ) -> Result<ProjectInstanceId, CatalogError> {
        let path = discovery.project_root().to_path_buf();
        let mut legacy_names = Vec::new();
        for legacy_path in self.matching_unresolved_paths(&path) {
            if let Some(record) = self.unresolved_legacy.get(&legacy_path) {
                legacy_names.push((
                    legacy_path,
                    record.display_name.clone(),
                    record.pinned,
                    record.last_seen,
                ));
            }
        }

        let inherited_name =
            display_name.or_else(|| legacy_names.iter().find_map(|(_, name, _, _)| name.clone()));
        let inherited_pin = legacy_names.iter().any(|(_, _, pinned, _)| *pinned);
        let last_seen = SystemTime::now();

        let mut candidate = self.clone();
        let instance_id =
            candidate.apply_discovery(discovery, inherited_name, inherited_pin, last_seen, None)?;
        for (legacy_path, _, _, _) in legacy_names {
            candidate.unresolved_legacy.remove(&legacy_path);
            candidate.legacy_paths.insert(legacy_path, instance_id);
        }
        candidate.validate()?;
        *self = candidate;
        Ok(instance_id)
    }

    /// Refresh an already catalogued project at its exact current locator.
    ///
    /// Discovery supplies physical identity evidence. This operation only
    /// checks its existing catalog relationships and refreshes metadata; it
    /// never inspects other locators or adopts unresolved legacy aliases.
    /// Moved or conflicting locators require ordinary explicit registration.
    ///
    /// # Errors
    ///
    /// Returns an invariant error when the supplied discovery does not match
    /// the current instance or its stored Git relationships and locators.
    pub fn refresh_project_at_known_locator(
        &mut self,
        instance_id: ProjectInstanceId,
        discovery: ProjectDiscovery,
        display_name: Option<String>,
    ) -> Result<ProjectInstanceId, CatalogError> {
        let mismatch = || {
            CatalogError::Invariant(format!(
                "project identity changed for instance {instance_id}: its known locator or identity relationships no longer match; explicitly rediscover the project"
            ))
        };
        let record = self.instances.get(&instance_id).ok_or_else(mismatch)?;
        if record.current_path.as_deref() != Some(discovery.project_root()) {
            return Err(mismatch());
        }
        let project_id = record.project_id;
        match &discovery {
            ProjectDiscovery::Git { resolved, .. } => {
                let identity = resolved.identity;
                if identity.project_instance_id != instance_id
                    || identity.project_id != project_id
                    || record.origin
                        != (ProjectInstanceOrigin::Git {
                            worktree_id: identity.worktree_id,
                        })
                    || self
                        .repositories
                        .get(&identity.repository_id)
                        .is_none_or(|repository| {
                            repository.current_git_dir.as_deref() != Some(&resolved.common_git_dir)
                        })
                    || self
                        .worktrees
                        .get(&identity.worktree_id)
                        .is_none_or(|worktree| {
                            worktree.repository_id != identity.repository_id
                                || worktree.current_path.as_deref() != Some(&resolved.worktree_root)
                        })
                    || self.projects.get(&project_id).is_none_or(|project| {
                        project.origin
                            != (ProjectOrigin::Git {
                                repository_id: identity.repository_id,
                                repository_relative_root: resolved
                                    .repository_relative_project_root
                                    .clone(),
                            })
                    })
                {
                    return Err(mismatch());
                }
            }
            ProjectDiscovery::NonGit { .. } => {
                if record.origin != ProjectInstanceOrigin::NonGit
                    || self
                        .projects
                        .get(&project_id)
                        .is_none_or(|project| project.origin != ProjectOrigin::NonGit)
                {
                    return Err(mismatch());
                }
            }
        }
        let mut candidate = self.clone();
        if let ProjectDiscovery::Git {
            resolved,
            branch,
            head,
        } = discovery
        {
            let worktree = candidate
                .worktrees
                .get_mut(&resolved.identity.worktree_id)
                .ok_or_else(mismatch)?;
            worktree.branch = branch;
            worktree.head = head;
        }
        let candidate_record = candidate
            .instances
            .get_mut(&instance_id)
            .ok_or_else(mismatch)?;
        candidate_record.last_seen = SystemTime::now();
        if let Some(name) = display_name {
            candidate_record.display_name = Some(name.clone());
            candidate
                .projects
                .get_mut(&project_id)
                .ok_or_else(mismatch)?
                .display_name = Some(name);
        }
        candidate.validate()?;
        *self = candidate;
        Ok(instance_id)
    }

    /// Restore a missing project at its verified, exact last-known locator.
    ///
    /// The caller supplies fresh discovery evidence. Only this instance and
    /// its existing Git repository/worktree locators can become active; no
    /// filesystem inspection or unresolved-alias adoption occurs here.
    ///
    /// # Errors
    ///
    /// Returns an invariant error if identity relationships changed, another
    /// identity occupies a required locator, or a missing shared locator does
    /// not have the same last-known path as the supplied discovery.
    pub fn restore_project_at_verified_locator(
        &mut self,
        instance_id: ProjectInstanceId,
        discovery: ProjectDiscovery,
    ) -> Result<ProjectInstanceId, CatalogError> {
        let mismatch = || {
            CatalogError::Invariant(format!(
                "project identity changed for instance {instance_id}: its verified last-known locator cannot be restored without explicit rediscovery"
            ))
        };
        let record = self.instances.get(&instance_id).ok_or_else(mismatch)?;
        let project_path = discovery.project_root();
        if record.current_path.is_some()
            || record.presence != CatalogPresence::Missing
            || record.last_known_path != project_path
            || self.instances.iter().any(|(other, other_record)| {
                *other != instance_id && other_record.current_path.as_deref() == Some(project_path)
            })
            || self
                .legacy_paths
                .get(project_path)
                .is_some_and(|owner| *owner != instance_id)
        {
            return Err(mismatch());
        }
        let shared_locator_matches = |current: Option<&Path>,
                                      last_known: &Path,
                                      presence: CatalogPresence,
                                      discovered: &Path| {
            current.map_or_else(
                || last_known == discovered && presence == CatalogPresence::Missing,
                |current| current == discovered && presence == CatalogPresence::Active,
            )
        };
        let mut candidate = self.clone();
        if let ProjectDiscovery::Git { resolved, .. } = &discovery {
            let identity = resolved.identity;
            if identity.project_instance_id != instance_id
                || self
                    .repositories
                    .get(&identity.repository_id)
                    .is_none_or(|repository| {
                        !shared_locator_matches(
                            repository.current_git_dir.as_deref(),
                            &repository.last_known_git_dir,
                            repository.presence,
                            &resolved.common_git_dir,
                        )
                    })
                || self.repositories.iter().any(|(other, repository)| {
                    *other != identity.repository_id
                        && repository.current_git_dir.as_deref() == Some(&resolved.common_git_dir)
                })
                || self
                    .worktrees
                    .get(&identity.worktree_id)
                    .is_none_or(|worktree| {
                        !shared_locator_matches(
                            worktree.current_path.as_deref(),
                            &worktree.last_known_path,
                            worktree.presence,
                            &resolved.worktree_root,
                        )
                    })
                || self.worktrees.iter().any(|(other, worktree)| {
                    *other != identity.worktree_id
                        && worktree.current_path.as_deref() == Some(&resolved.worktree_root)
                })
            {
                return Err(mismatch());
            }
            let repository = candidate
                .repositories
                .get_mut(&identity.repository_id)
                .ok_or_else(mismatch)?;
            repository.current_git_dir = Some(resolved.common_git_dir.clone());
            repository.presence = CatalogPresence::Active;
            let worktree = candidate
                .worktrees
                .get_mut(&identity.worktree_id)
                .ok_or_else(mismatch)?;
            worktree.current_path = Some(resolved.worktree_root.clone());
            worktree.presence = CatalogPresence::Active;
        }
        let candidate_record = candidate
            .instances
            .get_mut(&instance_id)
            .ok_or_else(mismatch)?;
        candidate_record.current_path = Some(project_path.to_path_buf());
        candidate_record.presence = CatalogPresence::Active;
        candidate
            .legacy_paths
            .insert(project_path.to_path_buf(), instance_id);
        candidate.refresh_project_at_known_locator(instance_id, discovery, None)?;
        *self = candidate;
        Ok(instance_id)
    }

    /// Reconcile and persist a project as one in-memory transaction.
    pub async fn register_project_and_save(
        &mut self,
        discovery: ProjectDiscovery,
        display_name: Option<String>,
    ) -> Result<ProjectInstanceId, CatalogError> {
        let mut working = self.clone();
        let (candidate, instance_id) = tokio::task::spawn_blocking(move || {
            let instance_id = working.register_project(discovery, display_name)?;
            Ok::<_, CatalogError>((working, instance_id))
        })
        .await
        .map_err(|source| CatalogError::TaskJoin {
            operation: "registration",
            reason: source.to_string(),
        })??;
        self.commit_candidate(candidate).await?;
        Ok(instance_id)
    }

    /// Allocate and persist the stable DNS label for a linked worktree.
    ///
    /// Mutable task, branch, and path labels are allocation hints only. Once
    /// assigned, a slug remains reserved until the project instance is
    /// explicitly forgotten.
    pub fn ensure_worktree_domain_slug(
        &mut self,
        instance_id: ProjectInstanceId,
        is_linked_worktree: bool,
        trusted_label: Option<&str>,
    ) -> Result<Option<String>, CatalogError> {
        let record = self.instances.get(&instance_id).ok_or_else(|| {
            CatalogError::Invariant(format!(
                "domain slug references missing project instance {instance_id}"
            ))
        })?;
        if let Some(slug) = &record.domain_slug {
            return Ok(Some(slug.clone()));
        }
        if !is_linked_worktree {
            return Ok(None);
        }

        let project_id = record.project_id;
        let ProjectInstanceOrigin::Git { worktree_id } = record.origin else {
            return Ok(None);
        };
        let worktree = self.worktrees.get(&worktree_id).ok_or_else(|| {
            CatalogError::Invariant(format!(
                "project instance {instance_id} references missing worktree {worktree_id}"
            ))
        })?;
        let branch_hint = worktree
            .branch
            .as_deref()
            .map(crate::worktree::branch_last_segment);
        let path_hint = worktree.display_name.as_deref();
        let fallback = format!("wt-{}", &instance_id.to_string()[..8]);
        let base = trusted_label
            .into_iter()
            .chain(branch_hint)
            .chain(path_hint)
            .find_map(crate::worktree::sanitize_slug_hint)
            .unwrap_or(fallback);
        let reserved = self
            .instances
            .values()
            .filter(|candidate| candidate.project_id == project_id)
            .filter_map(|candidate| candidate.domain_slug.as_deref())
            .collect::<BTreeSet<_>>();
        let slug = allocate_unique_domain_slug(&base, &reserved);

        let mutable_record = self.instances.get_mut(&instance_id).ok_or_else(|| {
            CatalogError::Invariant(format!(
                "domain slug allocation lost project instance {instance_id}"
            ))
        })?;
        mutable_record.domain_slug = Some(slug.clone());
        self.validate()?;
        Ok(Some(slug))
    }

    pub(super) fn apply_discovery(
        &mut self,
        discovery: ProjectDiscovery,
        display_name: Option<String>,
        pinned: bool,
        last_seen: SystemTime,
        legacy_path: Option<PathBuf>,
    ) -> Result<ProjectInstanceId, CatalogError> {
        let mut candidate = self.clone();
        let instance_id = match discovery {
            ProjectDiscovery::Git {
                resolved,
                branch,
                head,
            } => candidate.apply_git_discovery(
                *resolved,
                branch,
                head,
                display_name,
                pinned,
                last_seen,
            )?,
            ProjectDiscovery::NonGit { project_root } => {
                candidate.apply_non_git_discovery(project_root, display_name, pinned, last_seen)?
            }
        };

        if let Some(path) = legacy_path {
            candidate.legacy_paths.insert(path, instance_id);
        }
        candidate.validate()?;
        *self = candidate;
        Ok(instance_id)
    }

    fn apply_git_discovery(
        &mut self,
        resolved: ResolvedProjectIdentity,
        branch: Option<String>,
        head: Option<String>,
        display_name: Option<String>,
        pinned: bool,
        last_seen: SystemTime,
    ) -> Result<ProjectInstanceId, CatalogError> {
        let ProjectIdentity {
            repository_id,
            worktree_id,
            project_id,
            project_instance_id,
        } = resolved.identity;

        self.retire_repository_path_claims(&resolved.common_git_dir, repository_id);
        self.retire_worktree_path_claims(&resolved.worktree_root, worktree_id);
        self.retire_path_claims(&resolved.project_root, project_instance_id);

        let repository_conflict = match self.repositories.get(&repository_id) {
            Some(record) => repository_conflicting_locator(
                record.current_git_dir.as_deref(),
                &record.last_known_git_dir,
                &resolved.common_git_dir,
                repository_id,
            )?,
            None => None,
        };
        let worktree_conflict = match self.worktrees.get(&worktree_id) {
            Some(record) => git_conflicting_locator(
                record.current_path.as_deref(),
                &record.last_known_path,
                &resolved.worktree_root,
                |identity| identity.worktree_id == worktree_id,
            )?,
            None => None,
        };
        let instance_conflict = match self.instances.get(&project_instance_id) {
            Some(record) => git_conflicting_locator(
                record.current_path.as_deref(),
                &record.last_known_path,
                &resolved.project_root,
                |identity| identity.project_instance_id == project_instance_id,
            )?,
            None => None,
        };

        if let Some(record) = self.repositories.get_mut(&repository_id) {
            reconcile_locator(
                "repository",
                repository_id.to_string(),
                &mut record.current_git_dir,
                &mut record.last_known_git_dir,
                &resolved.common_git_dir,
                repository_conflict,
            )?;
            record.display_name = repository_display_name(&resolved.common_git_dir);
            record.presence = CatalogPresence::Active;
        } else {
            self.repositories.insert(
                repository_id,
                RepositoryRecord {
                    id: repository_id,
                    current_git_dir: Some(resolved.common_git_dir.clone()),
                    last_known_git_dir: resolved.common_git_dir.clone(),
                    display_name: repository_display_name(&resolved.common_git_dir),
                    presence: CatalogPresence::Active,
                },
            );
        }

        if let Some(record) = self.worktrees.get_mut(&worktree_id) {
            if record.repository_id != repository_id {
                return Err(CatalogError::Invariant(format!(
                    "worktree {worktree_id} changed repository identity"
                )));
            }
            reconcile_locator(
                "worktree",
                worktree_id.to_string(),
                &mut record.current_path,
                &mut record.last_known_path,
                &resolved.worktree_root,
                worktree_conflict,
            )?;
            record.branch = branch;
            record.head = head;
            record.display_name = path_display_name(&resolved.worktree_root);
            record.presence = CatalogPresence::Active;
        } else {
            self.worktrees.insert(
                worktree_id,
                WorktreeRecord {
                    id: worktree_id,
                    repository_id,
                    current_path: Some(resolved.worktree_root.clone()),
                    last_known_path: resolved.worktree_root.clone(),
                    branch,
                    head,
                    display_name: path_display_name(&resolved.worktree_root),
                    presence: CatalogPresence::Active,
                },
            );
        }

        let project_origin = ProjectOrigin::Git {
            repository_id,
            repository_relative_root: resolved.repository_relative_project_root.clone(),
        };
        if let Some(record) = self.projects.get_mut(&project_id) {
            if record.origin != project_origin {
                return Err(CatalogError::Invariant(format!(
                    "project {project_id} changed its Git origin"
                )));
            }
            if display_name.is_some() {
                record.display_name.clone_from(&display_name);
            }
        } else {
            self.projects.insert(
                project_id,
                ProjectRecord {
                    id: project_id,
                    origin: project_origin,
                    display_name: display_name.clone(),
                },
            );
        }

        let instance_origin = ProjectInstanceOrigin::Git { worktree_id };
        if let Some(record) = self.instances.get_mut(&project_instance_id) {
            if record.project_id != project_id || record.origin != instance_origin {
                return Err(CatalogError::Invariant(format!(
                    "project instance {project_instance_id} changed identity relationships"
                )));
            }
            reconcile_locator(
                "project instance",
                project_instance_id.to_string(),
                &mut record.current_path,
                &mut record.last_known_path,
                &resolved.project_root,
                instance_conflict,
            )?;
            record.presence = CatalogPresence::Active;
            if display_name.is_some() {
                record.display_name = display_name;
            }
            record.pinned |= pinned;
            record.last_seen = last_seen;
        } else {
            let configuration_revision = self
                .retired_configuration_revisions
                .remove(&project_instance_id)
                .unwrap_or(0);
            self.instances.insert(
                project_instance_id,
                ProjectInstanceRecord {
                    id: project_instance_id,
                    project_id,
                    origin: instance_origin,
                    current_path: Some(resolved.project_root.clone()),
                    last_known_path: resolved.project_root.clone(),
                    presence: CatalogPresence::Active,
                    display_name,
                    pinned,
                    last_seen,
                    domain_slug: None,
                    domain_claims: BTreeSet::new(),
                    configuration_revision,
                },
            );
        }
        self.legacy_paths
            .insert(resolved.project_root, project_instance_id);
        Ok(project_instance_id)
    }

    /// Find an already-catalogued non-Git instance for `project_root` using
    /// the same precedence as [`Self::register_project`], without mutating or
    /// cloning the catalog.
    #[must_use]
    pub fn find_non_git_instance(&self, project_root: &Path) -> Option<ProjectInstanceId> {
        let current_non_git = self.current_instance_at(project_root).filter(|id| {
            matches!(
                self.instances.get(id).map(|record| record.origin),
                Some(ProjectInstanceOrigin::NonGit)
            )
        });
        let aliased_non_git = self.legacy_paths.get(project_root).copied().filter(|id| {
            self.instances.get(id).is_some_and(|record| {
                matches!(record.origin, ProjectInstanceOrigin::NonGit)
                    && record.current_path.is_none()
                    && record.last_known_path == project_root
            })
        });
        current_non_git.or(aliased_non_git).or_else(|| {
            self.instances
                .iter()
                .filter(|(_, record)| {
                    matches!(record.origin, ProjectInstanceOrigin::NonGit)
                        && record.current_path.is_none()
                        && record.last_known_path == project_root
                })
                .max_by_key(|(id, record)| (record.last_seen, **id))
                .map(|(id, _)| *id)
        })
    }

    fn apply_non_git_discovery(
        &mut self,
        project_root: PathBuf,
        display_name: Option<String>,
        pinned: bool,
        last_seen: SystemTime,
    ) -> Result<ProjectInstanceId, CatalogError> {
        let existing_id = self.find_non_git_instance(&project_root);
        if let Some(existing_id) = existing_id {
            self.retire_path_claims(&project_root, existing_id);
            let record = self
                .instances
                .get_mut(&existing_id)
                .ok_or_else(|| CatalogError::Invariant("missing non-Git instance".to_owned()))?;
            if display_name.is_some() {
                record.display_name.clone_from(&display_name);
            }
            record.pinned |= pinned;
            record.last_seen = last_seen;
            record.current_path = Some(project_root.clone());
            record.presence = CatalogPresence::Active;
            self.legacy_paths.insert(project_root, existing_id);
            return Ok(existing_id);
        }

        let project_id = ProjectId::random();
        let instance_id = ProjectInstanceId::random();
        self.retire_path_claims(&project_root, instance_id);
        self.projects.insert(
            project_id,
            ProjectRecord {
                id: project_id,
                origin: ProjectOrigin::NonGit,
                display_name: display_name.clone(),
            },
        );
        self.instances.insert(
            instance_id,
            ProjectInstanceRecord {
                id: instance_id,
                project_id,
                origin: ProjectInstanceOrigin::NonGit,
                current_path: Some(project_root.clone()),
                last_known_path: project_root.clone(),
                presence: CatalogPresence::Active,
                display_name,
                pinned,
                last_seen,
                domain_slug: None,
                domain_claims: BTreeSet::new(),
                configuration_revision: 0,
            },
        );
        self.legacy_paths.insert(project_root, instance_id);
        Ok(instance_id)
    }

    fn retire_path_claims(&mut self, path: &Path, replacement: ProjectInstanceId) {
        for (id, record) in &mut self.instances {
            if *id != replacement && record.current_path.as_deref() == Some(path) {
                record.current_path = None;
                record.last_known_path = path.to_path_buf();
                record.presence = CatalogPresence::Missing;
            }
        }
        self.legacy_paths.insert(path.to_path_buf(), replacement);
        self.unresolved_legacy.remove(path);
    }

    fn retire_repository_path_claims(&mut self, path: &Path, replacement: RepositoryId) {
        for (id, record) in &mut self.repositories {
            if *id != replacement && record.current_git_dir.as_deref() == Some(path) {
                record.current_git_dir = None;
                record.last_known_git_dir = path.to_path_buf();
                record.presence = CatalogPresence::Missing;
            }
        }
    }

    fn retire_worktree_path_claims(&mut self, path: &Path, replacement: WorktreeId) {
        for (id, record) in &mut self.worktrees {
            if *id != replacement && record.current_path.as_deref() == Some(path) {
                record.current_path = None;
                record.last_known_path = path.to_path_buf();
                record.presence = CatalogPresence::Missing;
            }
        }
    }

    fn matching_unresolved_paths(&self, path: &Path) -> Vec<PathBuf> {
        let normalized =
            crate::normalize_project_locator(path).unwrap_or_else(|_| path.to_path_buf());
        self.unresolved_legacy
            .keys()
            .filter(|candidate| {
                *candidate == path
                    || candidate.as_path() == normalized.as_path()
                    || crate::normalize_project_locator(candidate)
                        .is_ok_and(|resolved| resolved == normalized)
            })
            .cloned()
            .collect()
    }

    fn current_instance_at(&self, path: &Path) -> Option<ProjectInstanceId> {
        self.instances
            .iter()
            .find_map(|(id, record)| (record.current_path.as_deref() == Some(path)).then_some(*id))
    }

    pub(super) fn instance_for_path(&self, path: &Path) -> Option<ProjectInstanceId> {
        let canonical =
            crate::normalize_project_locator(path).unwrap_or_else(|_| path.to_path_buf());
        self.current_instance_at(&canonical)
            .or_else(|| self.legacy_paths.get(&canonical).copied())
            .or_else(|| self.legacy_paths.get(path).copied())
            .or_else(|| {
                self.instances
                    .iter()
                    .filter(|(_, record)| {
                        record.last_known_path == canonical || record.last_known_path == path
                    })
                    .max_by_key(|(id, record)| (record.last_seen, **id))
                    .map(|(id, _)| *id)
            })
    }

    /// Resolve a current or historical path locator to its catalogued instance.
    #[must_use]
    pub fn project_instance_for_path(&self, path: &Path) -> Option<ProjectInstanceId> {
        self.instance_for_path(path)
    }

    fn entry_for_instance(&self, instance_id: ProjectInstanceId) -> Option<ProjectEntry> {
        self.instances.get(&instance_id).map(|record| ProjectEntry {
            path: record
                .current_path
                .clone()
                .unwrap_or_else(|| record.last_known_path.clone()),
            name: record.display_name.clone(),
            pinned: record.pinned,
            last_seen: record.last_seen,
        })
    }

    /// Return one compatibility entry for a path locator or historical alias.
    #[must_use]
    pub fn get_project(&self, path: &Path) -> Option<ProjectEntry> {
        if let Some(instance_id) = self.instance_for_path(path) {
            return self.entry_for_instance(instance_id);
        }
        let canonical =
            crate::normalize_project_locator(path).unwrap_or_else(|_| path.to_path_buf());
        self.unresolved_legacy
            .get(&canonical)
            .or_else(|| self.unresolved_legacy.get(path))
            .map(legacy_entry)
    }

    /// Return the path-based compatibility projection, sorted by path.
    #[must_use]
    pub fn project_entries(&self) -> Vec<ProjectEntry> {
        let mut by_path = BTreeMap::new();
        let mut latest_missing = BTreeMap::<PathBuf, (SystemTime, ProjectInstanceId)>::new();
        for (id, record) in self
            .instances
            .iter()
            .filter(|(_, record)| record.presence == CatalogPresence::Missing)
        {
            let entry = ProjectEntry {
                path: record.last_known_path.clone(),
                name: record.display_name.clone(),
                pinned: record.pinned,
                last_seen: record.last_seen,
            };
            let path = entry.path.clone();
            let should_replace = latest_missing
                .get(&path)
                .is_none_or(|previous| (record.last_seen, *id) > *previous);
            if should_replace {
                latest_missing.insert(path.clone(), (record.last_seen, *id));
                by_path.insert(path, entry);
            }
        }
        for record in self.unresolved_legacy.values() {
            by_path
                .entry(record.path.clone())
                .or_insert_with(|| legacy_entry(record));
        }
        for record in self
            .instances
            .values()
            .filter(|record| record.presence == CatalogPresence::Active)
        {
            let entry = ProjectEntry {
                path: record
                    .current_path
                    .clone()
                    .unwrap_or_else(|| record.last_known_path.clone()),
                name: record.display_name.clone(),
                pinned: record.pinned,
                last_seen: record.last_seen,
            };
            by_path.insert(entry.path.clone(), entry);
        }
        by_path.into_values().collect()
    }

    /// Return the compatibility projection indexed by its current display path.
    #[must_use]
    pub fn project_entries_by_path(&self) -> HashMap<PathBuf, ProjectEntry> {
        self.project_entries()
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect()
    }

    /// Enable the transitional legacy pin bit for a known path.
    pub fn pin_project(&mut self, path: &Path) -> bool {
        if let Some(instance_id) = self.instance_for_path(path)
            && let Some(record) = self.instances.get_mut(&instance_id)
        {
            record.pinned = true;
            return true;
        }
        let unresolved_paths = self.matching_unresolved_paths(path);
        let mut changed = false;
        for unresolved_path in unresolved_paths {
            if let Some(record) = self.unresolved_legacy.get_mut(&unresolved_path) {
                record.pinned = true;
                changed = true;
            }
        }
        changed
    }

    /// Disable the transitional legacy pin bit for a known path.
    pub fn unpin_project(&mut self, path: &Path) -> bool {
        if let Some(instance_id) = self.instance_for_path(path)
            && let Some(record) = self.instances.get_mut(&instance_id)
        {
            record.pinned = false;
            return true;
        }
        let unresolved_paths = self.matching_unresolved_paths(path);
        let mut changed = false;
        for unresolved_path in unresolved_paths {
            if let Some(record) = self.unresolved_legacy.get_mut(&unresolved_path) {
                record.pinned = false;
                changed = true;
            }
        }
        changed
    }

    /// Explicitly forget a project catalog record while leaving resources alone.
    pub fn unregister_project(&mut self, path: &Path) -> Result<bool, CatalogError> {
        let unresolved_paths = self.matching_unresolved_paths(path);
        if !unresolved_paths.is_empty() {
            for unresolved_path in unresolved_paths {
                self.unresolved_legacy.remove(&unresolved_path);
            }
            return Ok(true);
        }
        let Some(instance_id) = self.instance_for_path(path) else {
            return Ok(false);
        };
        self.remove_instance(instance_id)?;
        Ok(true)
    }

    /// Remove a specific catalogued project instance by ID, releasing its
    /// domain claims and historical path aliases while preserving project data.
    pub fn unregister_instance(
        &mut self,
        instance_id: ProjectInstanceId,
    ) -> Result<bool, CatalogError> {
        if !self.instances.contains_key(&instance_id) {
            return Ok(false);
        }
        self.remove_instance(instance_id)?;
        Ok(true)
    }

    /// Refresh filesystem presence and forget missing unpinned records.
    ///
    /// Project resources remain intact. A legacy locator that has reappeared is
    /// retained for identity discovery the next time the project is opened.
    pub fn prune_missing_projects(&mut self) -> Result<usize, CatalogError> {
        let retained_always_on = self
            .instances
            .iter()
            .filter_map(|(id, record)| record.pinned.then_some(*id))
            .collect::<BTreeSet<_>>();
        self.prune_missing_projects_retaining(&retained_always_on)
    }

    /// Refresh filesystem presence and forget missing records whose instance ID
    /// is not in `retained_always_on`.
    ///
    /// Callers with authoritative `AvailabilityStore` state pass the set of
    /// Always On instance IDs here instead of mirroring policy back into
    /// `ProjectInstanceRecord.pinned`.
    pub fn prune_missing_projects_retaining(
        &mut self,
        retained_always_on: &BTreeSet<ProjectInstanceId>,
    ) -> Result<usize, CatalogError> {
        self.reconcile_missing()?;
        let mut missing = Vec::new();
        for (id, record) in &self.instances {
            if record.presence != CatalogPresence::Missing
                || retained_always_on.contains(id)
                || self
                    .agent_bindings
                    .values()
                    .any(|bound_instance| bound_instance == id)
            {
                continue;
            }
            let removable = match record.origin {
                ProjectInstanceOrigin::Git { .. } => {
                    !git_locator_matches(&record.last_known_path, |identity| {
                        identity.project_instance_id == *id
                    })?
                }
                ProjectInstanceOrigin::NonGit => true,
            };
            if removable {
                missing.push(*id);
            }
        }
        let unresolved: Vec<_> = self
            .unresolved_legacy
            .iter()
            .filter_map(|(path, record)| {
                if record.pinned {
                    return None;
                }
                match try_exists(path) {
                    Ok(false) => Some(path.clone()),
                    Ok(true) | Err(_) => None,
                }
            })
            .collect();
        for instance_id in missing.iter().copied() {
            self.remove_instance(instance_id)?;
        }
        for path in &unresolved {
            self.unresolved_legacy.remove(path);
        }
        self.validate()?;
        Ok(missing.len() + unresolved.len())
    }

    pub(super) fn remove_instance(
        &mut self,
        instance_id: ProjectInstanceId,
    ) -> Result<(), CatalogError> {
        self.domain_index = self
            .domain_index
            .replacing_instance(instance_id, std::iter::empty())?;
        self.published_services.remove(&instance_id);
        let Some(instance) = self.instances.remove(&instance_id) else {
            return Ok(());
        };
        if instance.configuration_revision > 0
            && matches!(instance.origin, ProjectInstanceOrigin::Git { .. })
        {
            self.retired_configuration_revisions
                .entry(instance_id)
                .and_modify(|revision| {
                    *revision = (*revision).max(instance.configuration_revision);
                })
                .or_insert(instance.configuration_revision);
        }
        self.legacy_paths.retain(|_, id| *id != instance_id);
        self.agent_bindings.retain(|_, id| *id != instance_id);

        if !self
            .instances
            .values()
            .any(|record| record.project_id == instance.project_id)
        {
            self.projects.remove(&instance.project_id);
        }

        if let ProjectInstanceOrigin::Git { worktree_id } = instance.origin
            && !self.instances.values().any(|record| {
                matches!(
                    record.origin,
                    ProjectInstanceOrigin::Git { worktree_id: candidate } if candidate == worktree_id
                )
            })
        {
            self.worktrees.remove(&worktree_id);
        }

        let used_repositories: BTreeSet<_> = self
            .projects
            .values()
            .filter_map(|record| match &record.origin {
                ProjectOrigin::Git { repository_id, .. } => Some(*repository_id),
                ProjectOrigin::NonGit => None,
            })
            .chain(self.worktrees.values().map(|record| record.repository_id))
            .collect();
        self.repositories
            .retain(|id, _| used_repositories.contains(id));
        Ok(())
    }

    /// Mark one catalogued project instance as `Missing` when its checkout is
    /// confirmed absent from disk, releasing its `current_path` claim while
    /// preserving its `last_known_path`, identity, and domain ownership.
    pub fn mark_instance_missing(
        &mut self,
        instance_id: ProjectInstanceId,
    ) -> Result<bool, CatalogError> {
        let Some(record) = self.instances.get_mut(&instance_id) else {
            return Ok(false);
        };
        if record.presence == CatalogPresence::Missing && record.current_path.is_none() {
            return Ok(false);
        }
        if let Some(path) = record.current_path.take() {
            record.last_known_path = path;
        }
        record.presence = CatalogPresence::Missing;
        self.validate()?;
        Ok(true)
    }

    /// Reconcile catalog presence with the filesystem without deleting records.
    pub fn reconcile_missing(&mut self) -> Result<usize, CatalogError> {
        let mut changed = 0;

        // First release every current locator that no longer resolves to its
        // recorded identity. A second pass can then reclaim restored locators
        // without colliding with stale current-path claims.
        for (repository_id, record) in &mut self.repositories {
            if let Some(path) = record.current_git_dir.clone()
                && !reconciliation_repository_locator_matches(&path, *repository_id)?
            {
                record.current_git_dir = None;
                record.last_known_git_dir = path;
                record.presence = CatalogPresence::Missing;
                changed += 1;
            }
        }
        for (worktree_id, record) in &mut self.worktrees {
            if let Some(path) = record.current_path.clone()
                && !reconciliation_git_locator_matches(&path, |identity| {
                    identity.repository_id == record.repository_id
                        && identity.worktree_id == *worktree_id
                })?
            {
                record.current_path = None;
                record.last_known_path = path;
                record.presence = CatalogPresence::Missing;
                changed += 1;
            }
        }
        for (instance_id, record) in &mut self.instances {
            let matches = match record.origin {
                ProjectInstanceOrigin::Git { .. } => {
                    record.current_path.as_deref().map_or(Ok(false), |path| {
                        reconciliation_git_locator_matches(path, |identity| {
                            identity.project_instance_id == *instance_id
                        })
                    })?
                }
                ProjectInstanceOrigin::NonGit => record
                    .current_path
                    .as_deref()
                    .map_or(Ok(false), reconciliation_non_git_locator_matches)?,
            };
            if let Some(path) = record.current_path.clone()
                && !matches
            {
                record.current_path = None;
                record.last_known_path = path;
                record.presence = CatalogPresence::Missing;
                changed += 1;
            }
        }

        let mut current_repository_paths: BTreeSet<_> = self
            .repositories
            .values()
            .filter_map(|record| record.current_git_dir.clone())
            .collect();
        for (repository_id, record) in &mut self.repositories {
            if record.presence == CatalogPresence::Missing
                && !current_repository_paths.contains(&record.last_known_git_dir)
                && reconciliation_repository_locator_matches(
                    &record.last_known_git_dir,
                    *repository_id,
                )?
            {
                record.current_git_dir = Some(record.last_known_git_dir.clone());
                record.presence = CatalogPresence::Active;
                current_repository_paths.insert(record.last_known_git_dir.clone());
                changed += 1;
            }
        }

        let mut current_worktree_paths: BTreeSet<_> = self
            .worktrees
            .values()
            .filter_map(|record| record.current_path.clone())
            .collect();
        for (worktree_id, record) in &mut self.worktrees {
            if record.presence == CatalogPresence::Missing
                && !current_worktree_paths.contains(&record.last_known_path)
                && reconciliation_git_locator_matches(&record.last_known_path, |identity| {
                    identity.repository_id == record.repository_id
                        && identity.worktree_id == *worktree_id
                })?
            {
                record.current_path = Some(record.last_known_path.clone());
                record.presence = CatalogPresence::Active;
                current_worktree_paths.insert(record.last_known_path.clone());
                changed += 1;
            }
        }

        let mut current_instance_paths: BTreeSet<_> = self
            .instances
            .values()
            .filter_map(|record| record.current_path.clone())
            .collect();
        let mut missing_instances: Vec<_> = self
            .instances
            .iter()
            .filter_map(|(id, record)| (record.presence == CatalogPresence::Missing).then_some(*id))
            .collect();
        missing_instances.sort_by(|left, right| {
            let left_record = &self.instances[left];
            let right_record = &self.instances[right];
            let left_is_alias = self.legacy_paths.get(&left_record.last_known_path) == Some(left);
            let right_is_alias =
                self.legacy_paths.get(&right_record.last_known_path) == Some(right);
            right_is_alias
                .cmp(&left_is_alias)
                .then_with(|| right_record.last_seen.cmp(&left_record.last_seen))
                .then_with(|| right.cmp(left))
        });
        for instance_id in missing_instances {
            let missing_record = &self.instances[&instance_id];
            let path = missing_record.last_known_path.clone();
            if current_instance_paths.contains(&path) {
                continue;
            }
            let matches = match missing_record.origin {
                ProjectInstanceOrigin::Git { .. } => {
                    reconciliation_git_locator_matches(&path, |identity| {
                        identity.project_instance_id == instance_id
                    })?
                }
                ProjectInstanceOrigin::NonGit => reconciliation_non_git_locator_matches(&path)?,
            };
            if matches {
                let restored_record = self.instances.get_mut(&instance_id).ok_or_else(|| {
                    CatalogError::Invariant("missing project instance".to_owned())
                })?;
                restored_record.current_path = Some(path.clone());
                restored_record.presence = CatalogPresence::Active;
                self.legacy_paths.insert(path.clone(), instance_id);
                self.unresolved_legacy.remove(&path);
                current_instance_paths.insert(path);
                changed += 1;
            }
        }

        self.validate()?;
        Ok(changed)
    }
}

pub(super) fn data_dir() -> PathBuf {
    crate::storage::data_dir()
}

pub(super) fn allocate_unique_domain_slug(base: &str, reserved: &BTreeSet<&str>) -> String {
    if !reserved.contains(base) {
        return base.to_owned();
    }

    for ordinal in 2_u64.. {
        let suffix = format!("-{ordinal}");
        let available = 63_usize.saturating_sub(suffix.len());
        let prefix = base[..base.len().min(available)].trim_end_matches('-');
        let candidate = format!("{prefix}{suffix}");
        if !reserved.contains(candidate.as_str()) {
            return candidate;
        }
    }

    unreachable!("the worktree slug suffix space is unbounded")
}

fn discover_project(project_root: &Path) -> Result<ProjectDiscovery, CatalogError> {
    match resolve_git_project_identity(project_root) {
        Ok(resolved) => {
            let repository = git2::Repository::open(&resolved.worktree_root).map_err(|source| {
                CatalogError::InvalidData {
                    path: resolved.worktree_root.clone(),
                    reason: format!("failed to reopen Git metadata: {source}"),
                }
            })?;
            let (branch, head) = repository.head().map_or((None, None), |reference| {
                (
                    reference
                        .shorthand()
                        .filter(|_| reference.is_branch())
                        .map(str::to_owned),
                    reference.target().map(|oid| oid.to_string()),
                )
            });
            Ok(ProjectDiscovery::Git {
                resolved: Box::new(resolved),
                branch,
                head,
            })
        }
        Err(IdentityError::NotGit { .. }) => {
            let project_root =
                std::fs::canonicalize(project_root).map_err(|source| CatalogError::Io {
                    operation: "resolve non-Git project path",
                    path: project_root.to_path_buf(),
                    source,
                })?;
            Ok(ProjectDiscovery::NonGit { project_root })
        }
        Err(error) => Err(error.into()),
    }
}

fn reconcile_locator(
    kind: &'static str,
    identity: String,
    current: &mut Option<PathBuf>,
    last_known: &mut PathBuf,
    discovered: &Path,
    conflicting_locator: Option<PathBuf>,
) -> Result<(), CatalogError> {
    if let Some(existing) = conflicting_locator {
        return Err(CatalogError::LiveIdentityConflict {
            kind,
            identity,
            existing,
            discovered: discovered.to_path_buf(),
        });
    }
    if current.as_deref() == Some(discovered) {
        return Ok(());
    }
    if let Some(previous) = current.replace(discovered.to_path_buf()) {
        *last_known = previous;
    }
    Ok(())
}

fn repository_conflicting_locator(
    current: Option<&Path>,
    last_known: &Path,
    discovered: &Path,
    expected: RepositoryId,
) -> Result<Option<PathBuf>, CatalogError> {
    for existing in locator_candidates(current, last_known, discovered) {
        if try_exists(existing)?
            && inspect_repository_id(existing)?.is_some_and(|identity| identity == expected)
        {
            return Ok(Some(existing.to_path_buf()));
        }
    }
    Ok(None)
}

fn git_conflicting_locator(
    current: Option<&Path>,
    last_known: &Path,
    discovered: &Path,
    matches: impl Fn(ProjectIdentity) -> bool,
) -> Result<Option<PathBuf>, CatalogError> {
    let candidates = locator_candidates(current, last_known, discovered);
    for existing in candidates {
        if try_exists(existing)? && inspect_git_project_identity(existing)?.is_some_and(&matches) {
            return Ok(Some(existing.to_path_buf()));
        }
    }
    Ok(None)
}

fn locator_candidates<'a>(
    current: Option<&'a Path>,
    last_known: &'a Path,
    discovered: &Path,
) -> Vec<&'a Path> {
    let mut candidates = Vec::with_capacity(2);
    if let Some(current) = current.filter(|current| *current != discovered) {
        candidates.push(current);
    }
    if last_known != discovered && !candidates.contains(&last_known) {
        candidates.push(last_known);
    }
    candidates
}

fn try_exists(path: &Path) -> Result<bool, CatalogError> {
    path.try_exists().map_err(|source| CatalogError::Io {
        operation: "inspect catalog locator",
        path: path.to_path_buf(),
        source,
    })
}

pub(super) fn repository_locator_matches(
    path: &Path,
    expected: RepositoryId,
) -> Result<bool, CatalogError> {
    if !try_exists(path)? {
        return Ok(false);
    }
    Ok(inspect_repository_id(path)?.is_some_and(|identity| identity == expected))
}

pub(super) fn reconciliation_repository_locator_matches(
    path: &Path,
    expected: RepositoryId,
) -> Result<bool, CatalogError> {
    match repository_locator_matches(path, expected) {
        Err(CatalogError::Io { .. } | CatalogError::Identity(IdentityError::MarkerIo { .. })) => {
            Ok(false)
        }
        result => result,
    }
}

fn git_locator_matches(
    path: &Path,
    matches: impl FnOnce(ProjectIdentity) -> bool,
) -> Result<bool, CatalogError> {
    if !try_exists(path)? {
        return Ok(false);
    }
    Ok(inspect_git_project_identity(path)?.is_some_and(matches))
}

fn reconciliation_git_locator_matches(
    path: &Path,
    matches: impl FnOnce(ProjectIdentity) -> bool,
) -> Result<bool, CatalogError> {
    match git_locator_matches(path, matches) {
        Err(CatalogError::Io { .. }) => Ok(false),
        Err(CatalogError::Identity(error)) if unavailable_git_locator(&error) => Ok(false),
        result => result,
    }
}

fn reconciliation_non_git_locator_matches(path: &Path) -> Result<bool, CatalogError> {
    match classify_project_locator(path, None) {
        Ok(LocatorVerification::Verified) => Ok(true),
        Ok(LocatorVerification::Missing | LocatorVerification::Mismatch) => Ok(false),
        Err(error) if unavailable_git_locator(&error) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) const fn unavailable_git_locator(error: &IdentityError) -> bool {
    matches!(
        error,
        IdentityError::CanonicalizeProjectRoot { .. }
            | IdentityError::BrokenWorktree { .. }
            | IdentityError::UnrepairedWorktree { .. }
            | IdentityError::BareRepository { .. }
            | IdentityError::CanonicalizeGitDirectory { .. }
            | IdentityError::ProjectOutsideWorktree { .. }
            | IdentityError::MarkerIo { .. }
    )
}

pub(super) fn validate_presence(
    kind: &'static str,
    identity: &str,
    presence: CatalogPresence,
    current: Option<&Path>,
) -> Result<(), CatalogError> {
    if (presence == CatalogPresence::Active) != current.is_some() {
        return Err(CatalogError::Invariant(format!(
            "{kind} {identity} presence does not match its current locator"
        )));
    }
    Ok(())
}

pub(super) fn validate_uuid_version(
    kind: &'static str,
    identity: &str,
    value: Uuid,
    expected: usize,
) -> Result<(), CatalogError> {
    if value.get_version_num() != expected {
        return Err(CatalogError::Invariant(format!(
            "{kind} {identity} must use UUID version {expected}"
        )));
    }
    Ok(())
}

fn path_display_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

fn repository_display_name(common_git_dir: &Path) -> Option<String> {
    common_git_dir.parent().and_then(path_display_name)
}

fn legacy_entry(record: &UnresolvedLegacyProject) -> ProjectEntry {
    ProjectEntry {
        path: record.path.clone(),
        name: record.display_name.clone(),
        pinned: record.pinned,
        last_seen: record.last_seen.unwrap_or(UNIX_EPOCH),
    }
}
