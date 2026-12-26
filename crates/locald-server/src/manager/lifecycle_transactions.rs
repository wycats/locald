use super::ProcessManager;
use super::availability_runtime::{AvailabilityManagementState, AvailabilityRuntime};
use super::catalog_publication_store::{
    CatalogPublicationOutcome, PublicationGuard, catalog_publication_outcome,
};
use crate::lifecycle_transaction::{
    CatalogTransactionImages, LifecycleTransaction, LifecycleTransactionKind,
    LifecycleTransactionPhase,
};
use anyhow::{Context, Result};
use locald_core::ipc::EnsureProjectResult;
use locald_core::project::EditorSession;
use locald_core::registry::Registry;
use locald_core::{
    AvailabilityBatch, AvailabilityBatchOperation, AvailabilityError, CatalogPresence,
    ProjectAvailability, ProjectDiscovery, ProjectInstanceId, ProjectInstanceRecord,
};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tracing::warn;

#[derive(Debug)]
pub(super) struct CataloguedLifecycleTarget {
    pub(super) instance_id: ProjectInstanceId,
    pub(super) path: PathBuf,
    pub(super) catalog_base: Registry,
    pub(super) catalog_target: Registry,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LifecycleTargetIdentity {
    Catalogued(ProjectInstanceId),
    UnregisteredPhysical(ProjectInstanceId),
    UnresolvedLegacy,
    Ambiguous,
}

#[derive(Debug)]
pub(super) enum LifecycleTargetResolution {
    Catalogued(Box<CataloguedLifecycleTarget>),
    UnregisteredPhysical { instance_id: ProjectInstanceId },
    UnresolvedLegacy,
    Ambiguous,
}

impl LifecycleTargetResolution {
    pub(super) fn identity(&self) -> LifecycleTargetIdentity {
        match self {
            Self::Catalogued(target) => LifecycleTargetIdentity::Catalogued(target.instance_id),
            Self::UnregisteredPhysical { instance_id } => {
                LifecycleTargetIdentity::UnregisteredPhysical(*instance_id)
            }
            Self::UnresolvedLegacy => LifecycleTargetIdentity::UnresolvedLegacy,
            Self::Ambiguous => LifecycleTargetIdentity::Ambiguous,
        }
    }

    pub(super) fn into_catalogued(self) -> Option<CataloguedLifecycleTarget> {
        match self {
            Self::Catalogued(target) => Some(*target),
            Self::UnregisteredPhysical { .. } | Self::UnresolvedLegacy | Self::Ambiguous => None,
        }
    }

    pub(super) fn into_mutation_target(
        self,
        project_path: &Path,
        operation: &str,
    ) -> Result<Option<CataloguedLifecycleTarget>> {
        match self {
            Self::Catalogued(target) => Ok(Some(*target)),
            Self::UnresolvedLegacy => Ok(None),
            Self::UnregisteredPhysical { instance_id } => anyhow::bail!(
                "{operation} requires the physical project at `{}` to be registered as {instance_id}; run `locald up` from that worktree first",
                project_path.display()
            ),
            Self::Ambiguous => anyhow::bail!(
                "{operation} cannot resolve `{}` because it matches multiple catalogued project instances",
                project_path.display()
            ),
        }
    }
}

/// Lightweight read-only snapshot of one resolved catalog instance.
///
/// Read paths (`project_list`, `project_status`, `registry_list`,
/// `availability_instance_for_path`) use this instead of cloning the full
/// `ProjectCatalog` twice into `CataloguedLifecycleTarget`.
#[derive(Debug)]
pub(super) struct ProjectReadRecord {
    pub(super) instance_id: ProjectInstanceId,
    pub(super) path: PathBuf,
    pub(super) display_name: Option<String>,
    pub(super) presence: CatalogPresence,
    pub(super) pinned: bool,
    pub(super) last_seen: SystemTime,
}

impl ProjectReadRecord {
    pub(super) fn from_catalog_record(
        instance_id: ProjectInstanceId,
        path: PathBuf,
        record: &ProjectInstanceRecord,
        presence: CatalogPresence,
    ) -> Self {
        Self {
            instance_id,
            path,
            display_name: record.display_name.clone(),
            presence,
            pinned: record.pinned,
            last_seen: record.last_seen,
        }
    }
}

#[derive(Debug)]
pub(super) enum ProjectReadProjection {
    Catalogued(ProjectReadRecord),
    UnregisteredPhysical,
    UnresolvedLegacy,
    Ambiguous,
}

impl ProcessManager {
    /// A durable locator is enough to display a pending instance. Discovery is
    /// owned by its verification worker, never by a dashboard poll.
    pub(super) async fn pending_catalog_projection_for_path(
        &self,
        path: &Path,
    ) -> Option<ProjectReadProjection> {
        let catalog = self.publication.registry().lock().await;
        let candidates = catalog
            .instances
            .iter()
            .filter_map(|(instance, record)| {
                (record.current_path.as_deref() == Some(path) || record.last_known_path == path)
                    .then_some(*instance)
            })
            .collect::<Vec<_>>();
        if !candidates
            .iter()
            .any(|instance| self.project_verification_pending(*instance))
        {
            return None;
        }
        let [instance] = candidates.as_slice() else {
            return Some(ProjectReadProjection::Ambiguous);
        };
        let record = catalog.instances.get(instance)?;
        Some(ProjectReadProjection::Catalogued(
            ProjectReadRecord::from_catalog_record(
                *instance,
                path.to_path_buf(),
                record,
                record.presence,
            ),
        ))
    }

    pub(super) async fn project_read_projection(
        &self,
        path: &Path,
    ) -> (PathBuf, ProjectReadProjection) {
        if let Some(pending) = self.pending_catalog_projection_for_path(path).await {
            return (path.to_path_buf(), pending);
        }
        let canonical = Self::canonicalize_path(path);
        let resolution = self.resolve_lifecycle_projection(&canonical).await;
        (canonical, resolution)
    }

    /// Resolve live identity when possible while retaining the durable catalog
    /// projection when a saved locator cannot currently be inspected.
    /// Lifecycle mutations continue to use `resolve_lifecycle_target` directly
    /// so discovery failures remain fail-closed.
    pub(super) async fn resolve_lifecycle_projection(
        &self,
        project_path: &Path,
    ) -> ProjectReadProjection {
        if let Some(pending) = self.pending_catalog_projection_for_path(project_path).await {
            return pending;
        }
        let path = Self::canonicalize_path(project_path);
        let discovery = match Registry::discover(path.clone()).await {
            Ok(discovery) => Some(discovery),
            Err(error) if path.exists() => {
                warn!(
                    "Failed to refresh project identity for read-only projection at {}: {error}",
                    path.display()
                );
                return self.catalog_projection_for_path(path).await;
            }
            Err(_) => None,
        };
        if let Some(discovery) = discovery {
            let needs_full_reconcile = {
                let registry = self.publication.registry().lock().await;
                match &discovery {
                    ProjectDiscovery::Git { resolved, .. } => {
                        let instance_id = resolved.identity.project_instance_id;
                        match registry.instances.get(&instance_id) {
                            Some(record)
                                if record.current_path.as_deref()
                                    == Some(resolved.project_root.as_path())
                                    || record.current_path.is_none() =>
                            {
                                return ProjectReadProjection::Catalogued(
                                    ProjectReadRecord::from_catalog_record(
                                        instance_id,
                                        path,
                                        record,
                                        CatalogPresence::Active,
                                    ),
                                );
                            }
                            Some(_) => true,
                            None => {
                                return ProjectReadProjection::UnregisteredPhysical;
                            }
                        }
                    }
                    ProjectDiscovery::NonGit { project_root } => {
                        if let Some(instance_id) = registry.find_non_git_instance(project_root)
                            && let Some(record) = registry.instances.get(&instance_id)
                        {
                            return ProjectReadProjection::Catalogued(
                                ProjectReadRecord::from_catalog_record(
                                    instance_id,
                                    path,
                                    record,
                                    CatalogPresence::Active,
                                ),
                            );
                        }
                        return ProjectReadProjection::UnresolvedLegacy;
                    }
                }
            };
            if needs_full_reconcile {
                return match self.resolve_lifecycle_target(&path).await {
                    Ok(LifecycleTargetResolution::Catalogued(target)) => {
                        if let Some(record) =
                            target.catalog_target.instances.get(&target.instance_id)
                        {
                            ProjectReadProjection::Catalogued(
                                ProjectReadRecord::from_catalog_record(
                                    target.instance_id,
                                    target.path,
                                    record,
                                    record.presence,
                                ),
                            )
                        } else {
                            ProjectReadProjection::UnresolvedLegacy
                        }
                    }
                    Ok(LifecycleTargetResolution::UnregisteredPhysical { .. }) => {
                        ProjectReadProjection::UnregisteredPhysical
                    }
                    Ok(LifecycleTargetResolution::UnresolvedLegacy) => {
                        ProjectReadProjection::UnresolvedLegacy
                    }
                    Ok(LifecycleTargetResolution::Ambiguous) => ProjectReadProjection::Ambiguous,
                    Err(error) => {
                        warn!(
                            "Failed to refresh project identity for read-only projection at {}: {error}",
                            path.display()
                        );
                        self.catalog_projection_for_path(path).await
                    }
                };
            }
        }
        self.catalog_projection_for_path(path).await
    }

    pub(super) async fn catalog_projection_for_path(&self, path: PathBuf) -> ProjectReadProjection {
        let catalog = self.publication.registry().lock().await;
        let mut candidates = catalog
            .instances
            .iter()
            .filter_map(|(id, record)| {
                (record.current_path.as_deref() == Some(path.as_path())
                    || Self::canonicalize_path(&record.last_known_path) == path)
                    .then_some(*id)
            })
            .collect::<BTreeSet<_>>();
        if let Some(instance_id) = catalog.legacy_paths.get(&path) {
            candidates.insert(*instance_id);
        }
        match candidates.len() {
            0 => ProjectReadProjection::UnresolvedLegacy,
            1 => {
                let instance_id = candidates
                    .into_iter()
                    .next()
                    .expect("one projection candidate exists");
                let Some(record) = catalog.instances.get(&instance_id) else {
                    return ProjectReadProjection::UnresolvedLegacy;
                };
                ProjectReadProjection::Catalogued(ProjectReadRecord::from_catalog_record(
                    instance_id,
                    path,
                    record,
                    record.presence,
                ))
            }
            _ => ProjectReadProjection::Ambiguous,
        }
    }

    /// Resolve a lifecycle target for decreasing/forgetting operations
    /// (`unpin`, `remove_project`) without mutating `.git/locald` markers on
    /// an unregistered replacement checkout.
    ///
    /// When `project_path` currently holds an unregistered physical Git repo
    /// (for example after running `git init` in an older non-Git project, or
    /// replacing a directory with another repo), this falls back to a unique
    /// existing catalog record for that path so the user can unpin or forget
    /// the stale identity without registering or adopting the replacement.
    pub(super) async fn resolve_decreasing_lifecycle_target(
        &self,
        project_path: &Path,
    ) -> Result<LifecycleTargetResolution> {
        let path = Self::canonicalize_path(project_path);
        let inspect_path = path.clone();
        let read_only_git = tokio::task::spawn_blocking(move || {
            match locald_core::identity::classify_project_locator(&inspect_path, None) {
                Ok(locald_core::LocatorVerification::Mismatch) => {
                    match locald_core::identity::inspect_git_project_identity(&inspect_path) {
                        Ok(identity) => Some(identity.map(|id| id.project_instance_id)),
                        Err(_) => Some(None),
                    }
                }
                Ok(
                    locald_core::LocatorVerification::Verified
                    | locald_core::LocatorVerification::Missing,
                )
                | Err(_) => None,
            }
        })
        .await
        .context("failed to join read-only project identity inspection task")?;

        if let Some(inspected_git_instance) = read_only_git {
            let catalog_base = self.publication.registry().lock().await.clone();
            if inspected_git_instance
                .is_some_and(|instance_id| catalog_base.instances.contains_key(&instance_id))
            {
                return self.resolve_lifecycle_target(project_path).await;
            }
            return Ok(Self::resolve_catalog_path_fallback(catalog_base, path));
        }

        self.resolve_lifecycle_target(project_path).await
    }

    fn resolve_catalog_path_fallback(
        catalog_base: Registry,
        path: PathBuf,
    ) -> LifecycleTargetResolution {
        let mut candidates = catalog_base
            .instances
            .iter()
            .filter_map(|(id, record)| {
                (record.current_path.as_deref() == Some(path.as_path())
                    || Self::canonicalize_path(&record.last_known_path) == path)
                    .then_some(*id)
            })
            .collect::<BTreeSet<_>>();
        if let Some(instance_id) = catalog_base.legacy_paths.get(&path) {
            candidates.insert(*instance_id);
        }
        match candidates.len() {
            0 => LifecycleTargetResolution::UnresolvedLegacy,
            1 => {
                let instance_id = candidates
                    .into_iter()
                    .next()
                    .expect("one lifecycle candidate exists");
                let catalog_target = catalog_base.clone();
                LifecycleTargetResolution::Catalogued(Box::new(CataloguedLifecycleTarget {
                    instance_id,
                    path,
                    catalog_base,
                    catalog_target,
                }))
            }
            _ => LifecycleTargetResolution::Ambiguous,
        }
    }

    pub(super) async fn resolve_lifecycle_target(
        &self,
        project_path: &Path,
    ) -> Result<LifecycleTargetResolution> {
        let path = Self::canonicalize_path(project_path);
        let discovery = match Registry::discover(path.clone()).await {
            Ok(discovery) => Some(discovery),
            Err(error) if path.exists() => return Err(error.into()),
            Err(_) => None,
        };
        let registry = self.publication.registry().lock().await;
        let catalog_base = registry.clone();
        let mut catalog_target = catalog_base.clone();
        let instance_id = if let Some(discovery) = discovery {
            let stable_physical_identity = matches!(&discovery, ProjectDiscovery::Git { .. });
            let instance_id = catalog_target.register_project(discovery, None)?;
            if !catalog_base.instances.contains_key(&instance_id) {
                return Ok(if stable_physical_identity {
                    LifecycleTargetResolution::UnregisteredPhysical { instance_id }
                } else {
                    LifecycleTargetResolution::UnresolvedLegacy
                });
            }
            instance_id
        } else {
            return Ok(Self::resolve_catalog_path_fallback(catalog_base, path));
        };
        Ok(LifecycleTargetResolution::Catalogued(Box::new(
            CataloguedLifecycleTarget {
                instance_id,
                path,
                catalog_base,
                catalog_target,
            },
        )))
    }

    pub(super) fn catalogued_lifecycle_paths(
        target: &CataloguedLifecycleTarget,
    ) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::from([Self::canonicalize_path(&target.path)]);
        for catalog in [&target.catalog_base, &target.catalog_target] {
            if let Some(record) = catalog.instances.get(&target.instance_id) {
                paths.insert(Self::canonicalize_path(&record.last_known_path));
                paths.extend(
                    record
                        .current_path
                        .iter()
                        .map(|path| Self::canonicalize_path(path)),
                );
            }
            paths.extend(
                catalog
                    .legacy_paths
                    .iter()
                    .filter(|(_, instance_id)| **instance_id == target.instance_id)
                    .map(|(path, _)| Self::canonicalize_path(path)),
            );
        }
        paths
    }

    pub(super) fn catalog_paths(catalog: &Registry) -> HashSet<PathBuf> {
        catalog
            .instances
            .values()
            .flat_map(|record| {
                std::iter::once(record.last_known_path.clone())
                    .chain(record.current_path.iter().cloned())
            })
            .chain(catalog.legacy_paths.keys().cloned())
            .chain(catalog.unresolved_legacy.keys().cloned())
            .map(|path| Self::canonicalize_path(&path))
            .collect()
    }

    pub(super) async fn prepare_project_lifecycle_transaction(
        &self,
        target: CataloguedLifecycleTarget,
        availability_batch: &AvailabilityBatch,
    ) -> Result<LifecycleTransaction> {
        let retires = availability_batch
            .operations()
            .iter()
            .any(|operation| matches!(operation, AvailabilityBatchOperation::Retire));
        let availability_state = if retires {
            None
        } else {
            Some(
                self.availability_management_state(target.instance_id)
                    .await?,
            )
        };
        let effective_batch = if retires
            || matches!(
                availability_state,
                Some(AvailabilityManagementState::Managed)
            ) {
            availability_batch.clone()
        } else {
            debug_assert!(matches!(
                availability_state,
                Some(
                    AvailabilityManagementState::PendingInitial
                        | AvailabilityManagementState::LegacyUnmanaged
                )
            ));
            let inherited_always_on = target
                .catalog_base
                .instances
                .get(&target.instance_id)
                .is_some_and(|record| record.pinned)
                || target
                    .catalog_target
                    .instances
                    .get(&target.instance_id)
                    .is_some_and(|record| record.pinned);
            let mut combined = AvailabilityBatch::new(availability_batch.effective_at())
                .with_operation(AvailabilityBatchOperation::Initialize);
            if inherited_always_on {
                combined.push(AvailabilityBatchOperation::SetAlwaysOn(true));
            }
            for operation in availability_batch.operations() {
                combined.push(operation.clone());
            }
            combined
        };
        let mut availability = self.availability.load(target.instance_id).await?;
        let prepared = availability.prepare_batch(&effective_batch).await?;
        Ok(LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_batch.effective_at(),
            Some(CatalogTransactionImages::new(
                target.catalog_base,
                target.catalog_target,
            )?),
            vec![prepared],
        )?)
    }

    pub(crate) async fn editor_ensure_project(
        &self,
        project_path: PathBuf,
        editor: &EditorSession,
    ) -> Result<EnsureProjectResult> {
        let demand = editor.demand_key()?;
        self.ensure_project(project_path, demand).await
    }

    pub(crate) async fn editor_ensure_project_respecting_pause(
        &self,
        project_path: PathBuf,
        editor: &EditorSession,
    ) -> Result<EnsureProjectResult> {
        let demand = editor.demand_key()?;
        self.ensure_project_respecting_pause(project_path, demand)
            .await
    }

    pub(crate) async fn editor_renew_project(
        &self,
        project_path: &Path,
        editor: &EditorSession,
    ) -> Result<bool> {
        let project_path = Self::normalize_ensure_project_root(project_path.to_path_buf()).await?;
        let demand = editor.demand_key()?;
        self.project_renew_availability(&project_path, &demand)
            .await
    }

    pub(crate) async fn editor_release_project(
        &self,
        project_path: PathBuf,
        editor: &EditorSession,
    ) -> Result<()> {
        let project_path = Self::normalize_ensure_project_root(project_path).await?;
        let demand = editor.demand_key()?;
        self.project_release_availability(&project_path, &demand)
            .await
    }

    /// Recover any published lifecycle intent before admitting IPC.
    pub(crate) async fn recover_and_migrate_lifecycle_state(&self) -> Result<()> {
        self.mark_catalog_projects_unverified().await;
        self.publication
            .with_lifecycle_recovery_fence(|| async {
                Box::pin(self.recover_and_migrate_lifecycle_state_locked()).await?;
                // A replayed transaction may add instances to the authoritative
                // catalog. They need the same gate as instances in its base image.
                self.mark_catalog_projects_unverified().await;
                Ok(())
            })
            .await
    }

    pub(super) async fn recover_and_migrate_lifecycle_state_locked(&self) -> Result<()> {
        let lock_timing = locald_utils::startup::Timing::begin("lifecycle.recovery_locks");
        let publication_guard = self.publication.lock().await;
        lock_timing.complete();
        let preflight = locald_utils::startup::measure_async(
            "lifecycle.journal_preflight",
            self.publication.preflight_lifecycle_journal(),
        )
        .await?;
        if let Some(transaction) = preflight.into_transaction() {
            self.replay_pending_lifecycle_transaction_locked(&publication_guard, transaction)
                .await?;
        }
        self.sync_hosts()
            .await
            .context("failed to reconcile domain claims after lifecycle recovery")
    }

    async fn replay_pending_lifecycle_transaction_locked(
        &self,
        publication_guard: &PublicationGuard<'_>,
        mut transaction: LifecycleTransaction,
    ) -> Result<()> {
        let catalog_path = self
            .publication
            .registry()
            .lock()
            .await
            .storage_path()
            .to_path_buf();
        transaction.normalize_catalog_storage_path(&catalog_path);
        Box::pin(locald_utils::startup::measure_async(
            "lifecycle.transaction_replay",
            self.apply_lifecycle_transaction_locked(publication_guard, &transaction),
        ))
        .await
    }

    /// Return `true` when `target.catalog_target` differs from
    /// `target.catalog_base` only by `last_seen` on `target.instance_id`.
    ///
    /// Steady-state availability transitions (`ensure_project`, `start`,
    /// `project_set_always_on`) do not need a journaled catalog + hosts
    /// transaction merely to bump `last_seen`.
    pub(super) fn catalog_unchanged_except_last_seen(target: &CataloguedLifecycleTarget) -> bool {
        if target.catalog_base == target.catalog_target {
            return true;
        }
        let Some(base_last_seen) = target
            .catalog_base
            .instances
            .get(&target.instance_id)
            .map(|record| record.last_seen)
        else {
            return false;
        };
        let mut normalized = target.catalog_target.clone();
        if let Some(record) = normalized.instances.get_mut(&target.instance_id) {
            record.last_seen = base_last_seen;
        }
        normalized == target.catalog_base
    }

    /// Single lifecycle commit entry point for project availability + catalog
    /// mutations under an already-held `PublicationGuard`.
    ///
    /// Decides internally whether the change can publish directly to the
    /// instance's availability store or requires a replayable cross-store
    /// catalog + availability transaction, and propagates any pause transition
    /// to external publisher authority.
    pub(super) async fn commit_project_lifecycle_change_locked(
        &self,
        publication_guard: &PublicationGuard<'_>,
        target: CataloguedLifecycleTarget,
        batch: &AvailabilityBatch,
        fallback_paused_on_durability_error: impl FnOnce(bool) -> bool,
    ) -> Result<Option<anyhow::Error>> {
        let instance_id = target.instance_id;
        let availability_managed = matches!(
            self.availability_management_state(instance_id).await?,
            AvailabilityManagementState::Managed
        );
        if Self::catalog_unchanged_except_last_seen(&target) && availability_managed {
            let mut availability = self.availability.load(instance_id).await?;
            let was_paused = availability.snapshot().await?.is_paused();
            let (applied, durability_error) =
                AvailabilityRuntime::capture_availability_publication(
                    availability.apply_batch(batch).await,
                )?;
            let is_paused = applied.as_ref().map_or_else(
                || fallback_paused_on_durability_error(was_paused),
                |result| {
                    result
                        .target()
                        .availability()
                        .is_some_and(ProjectAvailability::is_paused)
                },
            );
            self.publish_publisher_pause_transition(instance_id, was_paused, is_paused)
                .await?;
            Ok(durability_error)
        } else {
            let transaction = self
                .prepare_project_lifecycle_transaction(target, batch)
                .await?;
            self.create_and_apply_lifecycle_transaction_locked(publication_guard, &transaction)
                .await?;
            Ok(None)
        }
    }

    pub(super) async fn create_and_apply_lifecycle_transaction_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        self.create_and_apply_lifecycle_transaction_with_catalog_outcome_locked(
            publication,
            transaction,
        )
        .await
        .into_result()
    }

    pub(super) async fn create_and_apply_lifecycle_transaction_with_catalog_outcome_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
    ) -> CatalogPublicationOutcome {
        let handle = match publication.begin_lifecycle_transaction(transaction).await {
            Ok(handle) => handle,
            Err(error) => return catalog_publication_outcome(Err(error), None),
        };
        self.apply_lifecycle_transaction_handle_locked(publication, handle, transaction)
            .await
    }

    pub(super) async fn apply_lifecycle_transaction_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        self.apply_lifecycle_transaction_with_catalog_outcome_locked(publication, transaction)
            .await
            .into_result()
    }

    pub(super) async fn apply_lifecycle_transaction_with_catalog_outcome_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
    ) -> CatalogPublicationOutcome {
        let handle = publication.resume_lifecycle_transaction(transaction);
        self.apply_lifecycle_transaction_handle_locked(publication, handle, transaction)
            .await
    }

    async fn apply_lifecycle_transaction_handle_locked(
        &self,
        publication: &PublicationGuard<'_>,
        mut handle: super::catalog_publication_store::LifecycleJournalHandle<'_>,
        transaction: &LifecycleTransaction,
    ) -> CatalogPublicationOutcome {
        let mut published_domain_index = None;
        let completion: Result<()> = async {
            let id = transaction.id();
            self.verify_completed_lifecycle_transaction_phases(transaction)
                .await?;

            if handle.phase() == LifecycleTransactionPhase::Prepared {
                if let Some(images) = transaction.catalog() {
                    let outcome = self
                        .publish_catalog_transition_locked(
                            publication,
                            images.base().clone(),
                            images.target().clone(),
                        )
                        .await;
                    let (catalog_result, published) = outcome.into_parts();
                    published_domain_index = published;
                    catalog_result.with_context(|| {
                        format!(
                            "failed to publish lifecycle transaction {id} catalog and domain state"
                        )
                    })?;
                }
                handle.mark_catalog_published().await?;
            }

            if handle.phase() == LifecycleTransactionPhase::CatalogPublished {
                for prepared in transaction.availability() {
                    let was_paused = prepared
                        .expected()
                        .availability()
                        .is_some_and(ProjectAvailability::is_paused);
                    let is_paused = prepared
                        .target()
                        .availability()
                        .is_some_and(ProjectAvailability::is_paused);
                    let mut availability = self
                        .availability
                        .load(prepared.project_instance_id())
                        .await?;
                    let publication = availability.apply_prepared_batch(prepared).await;
                    let authoritative = publication.is_ok()
                        || matches!(
                            &publication,
                            Err(AvailabilityError::PublishedNotDurable { .. })
                        );
                    if authoritative {
                        self.publish_publisher_pause_transition(
                            prepared.project_instance_id(),
                            was_paused,
                            is_paused,
                        )
                        .await?;
                    }
                    publication?;
                }
                handle.mark_availability_published().await?;
            }

            handle.finish().await?;
            Ok(())
        }
        .await;
        catalog_publication_outcome(completion, published_domain_index)
    }

    pub(super) async fn verify_completed_lifecycle_transaction_phases(
        &self,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        let phase = transaction.phase();

        if phase.requires_catalog_target()
            && let Some(images) = transaction.catalog()
        {
            let current = self.publication.registry().lock().await.clone();
            anyhow::ensure!(
                current == *images.target(),
                "lifecycle transaction {} is at phase {phase:?}, but its catalog target is not authoritative",
                transaction.id()
            );
        }
        if phase.requires_availability_targets() {
            for prepared in transaction.availability() {
                let mut availability = self
                    .availability
                    .load(prepared.project_instance_id())
                    .await?;
                let observed = availability
                    .prepare_batch(&AvailabilityBatch::new(transaction.effective_at()))
                    .await?;
                anyhow::ensure!(
                    observed.expected() == prepared.target(),
                    "lifecycle transaction {} is at phase {phase:?}, but availability for {} is not at its target",
                    transaction.id(),
                    prepared.project_instance_id()
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn test_instance_id(n: u128) -> ProjectInstanceId {
        format!("00000000-0000-0000-0000-{n:012x}")
            .parse()
            .expect("valid test ProjectInstanceId")
    }

    proptest! {
        #[test]
        fn prop_lifecycle_target_resolution_identity_and_mutation_contract(
            variant in 0u8..4,
            id_seed in 1u128..=64,
            op in "[a-z_]{3,12}",
        ) {
            let instance_id = test_instance_id(id_seed);
            let path = PathBuf::from(format!("/tmp/lifecycle-target-{id_seed}"));
            let resolution = match variant {
                0 => LifecycleTargetResolution::Catalogued(Box::new(CataloguedLifecycleTarget {
                    instance_id,
                    path: path.clone(),
                    catalog_base: Registry::with_path(path.join("catalog.json")),
                    catalog_target: Registry::with_path(path.join("catalog.json")),
                })),
                1 => LifecycleTargetResolution::UnregisteredPhysical { instance_id },
                2 => LifecycleTargetResolution::UnresolvedLegacy,
                _ => LifecycleTargetResolution::Ambiguous,
            };

            let expected_identity = match variant {
                0 => LifecycleTargetIdentity::Catalogued(instance_id),
                1 => LifecycleTargetIdentity::UnregisteredPhysical(instance_id),
                2 => LifecycleTargetIdentity::UnresolvedLegacy,
                _ => LifecycleTargetIdentity::Ambiguous,
            };
            prop_assert_eq!(resolution.identity(), expected_identity);

            match resolution.into_mutation_target(&path, &op) {
                Ok(Some(target)) => {
                    prop_assert_eq!(variant, 0);
                    prop_assert_eq!(target.instance_id, instance_id);
                    prop_assert_eq!(target.path, path);
                }
                Ok(None) => prop_assert_eq!(variant, 2),
                Err(error) => {
                    prop_assert!(variant == 1 || variant == 3);
                    prop_assert!(error.to_string().contains(&op));
                }
            }
        }

        #[test]
        fn prop_catalogued_lifecycle_paths_includes_target_path(id_seed in 1u128..=32) {
            let path = PathBuf::from(format!("/tmp/compat-section-{id_seed}"));
            let instance_id = test_instance_id(id_seed);
            let target = CataloguedLifecycleTarget {
                instance_id,
                path: path.clone(),
                catalog_base: Registry::with_path(path.join("catalog.json")),
                catalog_target: Registry::with_path(path.join("catalog.json")),
            };
            let paths = ProcessManager::catalogued_lifecycle_paths(&target);
            prop_assert!(paths.contains(&ProcessManager::canonicalize_path(&path)));
        }
    }
}
