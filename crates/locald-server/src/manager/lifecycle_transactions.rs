use super::ProcessManager;
use super::availability_runtime::AvailabilityManagementState;
use super::catalog_publication_store::{
    CatalogPublicationOutcome, PublicationGuard, catalog_publication_outcome,
};
use crate::lifecycle_migration::{
    availability_demand_for_attachment_source, plan_project_lifecycle_migration,
};
use crate::lifecycle_transaction::{
    AttachmentTransactionImages, CatalogTransactionImages, LegacyV1File, LifecycleTransaction,
    LifecycleTransactionKind, LifecycleTransactionPhase,
    load_attachment_store_for_lifecycle_recovery,
};
use anyhow::{Context, Result};
use locald_core::attachments::{
    Attachment, AttachmentCompatibilityEvidence, AttachmentSource, AttachmentStore,
    AttachmentStoreSnapshot,
};
use locald_core::ipc::EnsureProjectResult;
use locald_core::project::EditorSession;
use locald_core::registry::Registry;
use locald_core::{
    AvailabilityBatch, AvailabilityBatchOperation, AvailabilityError, CatalogPresence,
    ProjectAvailability, ProjectDiscovery, ProjectInstanceId, ProjectInstanceRecord,
    availability_path,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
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
                0 => return Ok(LifecycleTargetResolution::UnresolvedLegacy),
                1 => candidates
                    .into_iter()
                    .next()
                    .expect("one lifecycle candidate exists"),
                _ => return Ok(LifecycleTargetResolution::Ambiguous),
            }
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

    pub(super) fn claim_compatibility_projection(
        snapshot: &mut AttachmentStoreSnapshot,
        project_path: &Path,
        instance_id: ProjectInstanceId,
        mut attachments: Vec<Attachment>,
        manually_stopped: bool,
        claimed_at: SystemTime,
    ) {
        let claims_owner = !attachments.is_empty() || manually_stopped;
        if claims_owner {
            for attachment in &mut attachments {
                if matches!(
                    attachment.source,
                    AttachmentSource::Editor { pid: None, .. }
                ) {
                    attachment.created_at = claimed_at;
                }
            }
        }
        snapshot.replace_project(project_path, attachments, manually_stopped);
        if claims_owner {
            snapshot.set_instance_owner(project_path, instance_id);
        }
    }

    pub(super) fn normalize_runtime_evidence_for_initial_migration(
        evidence: &mut AttachmentCompatibilityEvidence,
        effective_at: SystemTime,
    ) {
        for item in &mut evidence.attachments {
            if matches!(item.attachment.source, AttachmentSource::Runtime) {
                item.attachment.created_at = effective_at;
                item.alive = true;
            }
        }
    }

    pub(super) fn compatibility_projection_for_existing_availability(
        attachments: Vec<Attachment>,
        availability: &ProjectAvailability,
    ) -> Result<Vec<Attachment>> {
        let demand_keys = availability
            .demands()
            .iter()
            .map(|lease| lease.key().clone())
            .collect::<BTreeSet<_>>();
        attachments
            .into_iter()
            .filter_map(|attachment| match &attachment.source {
                AttachmentSource::Pin => availability.always_on().then_some(Ok(attachment)),
                AttachmentSource::Editor { .. } | AttachmentSource::CLI { .. } => {
                    match availability_demand_for_attachment_source(&attachment.source) {
                        Ok(Some(key)) if demand_keys.contains(&key) => Some(Ok(attachment)),
                        Ok(_) => None,
                        Err(error) => Some(Err(error)),
                    }
                }
                AttachmentSource::Runtime => None,
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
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
            None,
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

    /// Recover a published lifecycle intent before admitting IPC, then import
    /// the legacy compatibility stores exactly once.
    #[cfg(test)]
    pub(crate) async fn recover_and_migrate_lifecycle_state(&self) -> Result<()> {
        self.recover_and_migrate_lifecycle_state_with_legacy_attachments(None)
            .await
    }

    pub(crate) async fn recover_and_migrate_lifecycle_state_with_legacy_attachments(
        &self,
        legacy_attachments: Option<AttachmentStore>,
    ) -> Result<()> {
        self.mark_catalog_projects_unverified().await;
        self.publication.set_lifecycle_recovery_required(true);
        let result =
            Box::pin(self.recover_and_migrate_lifecycle_state_locked(legacy_attachments)).await;
        if result.is_ok() {
            // A replayed transaction may add instances to the authoritative
            // catalog. They need the same gate as instances in its base image.
            self.mark_catalog_projects_unverified().await;
        }
        self.publication
            .set_lifecycle_recovery_required(result.is_err());
        result
    }

    pub(super) async fn recover_and_migrate_lifecycle_state_locked(
        &self,
        mut legacy_attachments: Option<AttachmentStore>,
    ) -> Result<()> {
        let lock_timing = locald_utils::startup::Timing::begin("lifecycle.recovery_locks");
        let publication_guard = self.publication.lock().await;
        lock_timing.complete();
        let preflight = locald_utils::startup::measure_async(
            "lifecycle.journal_preflight",
            self.publication.lifecycle_journal().preflight(),
        )
        .await?;
        if legacy_attachments.is_none() && preflight.needs_legacy_attachments() {
            let legacy_path = {
                let registry = self.publication.registry().lock().await;
                registry
                    .storage_path()
                    .parent()
                    .map(|parent| parent.join("attachments.json"))
                    .unwrap_or_else(AttachmentStore::path)
            };
            let mut store = AttachmentStore::new(legacy_path);
            load_attachment_store_for_lifecycle_recovery(&mut store, &preflight)
                .await
                .context("Failed to initialize lifecycle compatibility state")?;
            legacy_attachments = Some(store);
        }
        let (transaction, marker) = preflight.into_parts();
        if let Some(transaction) = transaction {
            self.replay_pending_lifecycle_transaction_locked(
                &publication_guard,
                transaction,
                legacy_attachments.as_mut(),
            )
            .await?;
        }
        let migration_complete = marker.is_some()
            || self
                .publication
                .lifecycle_journal()
                .migration_marker()
                .await?
                .is_some();
        if migration_complete {
            // Completed migration establishes durable shared authority. Each
            // project's policy and checkout are verified independently before
            // activation; neither an unreadable locator nor a policy file is
            // permission to mutate the catalog or block unrelated projects.
            self.sync_hosts()
                .await
                .context("failed to reconcile domain claims after lifecycle recovery")?;
            return Ok(());
        }

        let attachment_store = legacy_attachments
            .as_mut()
            .context("legacy attachment store missing for initial v1 lifecycle migration")?;
        self.perform_initial_v1_lifecycle_migration_locked(&publication_guard, attachment_store)
            .await
    }

    async fn replay_pending_lifecycle_transaction_locked(
        &self,
        publication_guard: &PublicationGuard<'_>,
        mut transaction: LifecycleTransaction,
        legacy_attachments: Option<&mut AttachmentStore>,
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
            self.apply_lifecycle_transaction_with_legacy_attachments_locked(
                publication_guard,
                &transaction,
                legacy_attachments,
            ),
        ))
        .await
    }

    async fn perform_initial_v1_lifecycle_migration_locked(
        &self,
        publication_guard: &PublicationGuard<'_>,
        attachment_store: &mut AttachmentStore,
    ) -> Result<()> {
        let effective_at = self.availability.now();
        let (catalog_base, catalog_path) = {
            let registry = self.publication.registry().lock().await;
            (registry.clone(), registry.storage_path().to_path_buf())
        };
        let attachment_base = attachment_store.snapshot();
        let attachment_path = attachment_store.storage_path().to_path_buf();
        let evidence =
            attachment_store.compatibility_evidence_at(effective_at, Self::legacy_pid_alive);

        self.publication
            .lifecycle_journal()
            .backup_v1_file(LegacyV1File::Catalog, &catalog_path)
            .await?;
        let legacy_registry_path = catalog_path
            .parent()
            .map(|parent| parent.join("registry.json"))
            .unwrap_or_else(Registry::legacy_registry_path);
        self.publication
            .lifecycle_journal()
            .backup_v1_file(LegacyV1File::Registry, &legacy_registry_path)
            .await?;
        self.publication
            .lifecycle_journal()
            .backup_v1_file(LegacyV1File::Attachments, &attachment_path)
            .await?;
        self.publication
            .lifecycle_journal()
            .backup_v1_file(
                LegacyV1File::RuntimeState,
                self.services.state_manager().path(),
            )
            .await?;

        let mut evidence_by_instance =
            BTreeMap::<ProjectInstanceId, AttachmentCompatibilityEvidence>::new();
        let mut deferred_evidence = Vec::new();
        for item in evidence {
            let Some(instance_id) =
                Self::catalog_instance_for_legacy_path(&catalog_base, &item.project_path)
            else {
                deferred_evidence.push(item);
                continue;
            };
            let entry = evidence_by_instance.entry(instance_id).or_insert_with(|| {
                AttachmentCompatibilityEvidence {
                    project_path: item.project_path.clone(),
                    attachments: Vec::new(),
                    manually_stopped: false,
                }
            });
            entry.attachments.extend(item.attachments);
            entry.manually_stopped |= item.manually_stopped;
        }

        let mut prepared_availability = Vec::with_capacity(catalog_base.instances.len());
        let mut attachment_target = AttachmentStoreSnapshot::default();
        let mut catalog_target = catalog_base.clone();
        for (instance_id, record) in &catalog_base.instances {
            let project_path = record
                .current_path
                .clone()
                .unwrap_or_else(|| record.last_known_path.clone());
            let mut evidence = evidence_by_instance.remove(instance_id).unwrap_or_else(|| {
                AttachmentCompatibilityEvidence {
                    project_path: project_path.clone(),
                    attachments: Vec::new(),
                    manually_stopped: false,
                }
            });
            let availability_file = availability_path(self.availability.data_dir(), *instance_id);
            let availability_exists = crate::path_entry_exists(&availability_file)
                .await
                .with_context(|| {
                    format!(
                        "failed to inspect availability state `{}`",
                        availability_file.display()
                    )
                })?;
            if !availability_exists {
                Self::normalize_runtime_evidence_for_initial_migration(&mut evidence, effective_at);
            }
            let plan = plan_project_lifecycle_migration(record.pinned, &evidence, effective_at)?;
            let mut availability = self.availability.load(*instance_id).await?;
            let (always_on, compatibility_attachments, compatibility_manually_stopped) =
                if availability_exists {
                    let authoritative = availability.snapshot().await?;
                    prepared_availability.push(
                        availability
                            .prepare_batch(&AvailabilityBatch::new(effective_at))
                            .await?,
                    );
                    (
                        authoritative.always_on(),
                        Self::compatibility_projection_for_existing_availability(
                            plan.compatibility_attachments,
                            &authoritative,
                        )?,
                        authoritative.is_paused(),
                    )
                } else {
                    prepared_availability
                        .push(availability.prepare_batch(&plan.availability_batch).await?);
                    (
                        plan.always_on,
                        plan.compatibility_attachments,
                        plan.compatibility_manually_stopped,
                    )
                };
            if let Some(target_record) = catalog_target.instances.get_mut(instance_id) {
                target_record.pinned = always_on;
            }
            Self::claim_compatibility_projection(
                &mut attachment_target,
                &project_path,
                *instance_id,
                compatibility_attachments,
                compatibility_manually_stopped,
                effective_at,
            );
        }
        for mut evidence in deferred_evidence {
            let evidence_path = Self::canonicalize_path(&evidence.project_path);
            let unresolved_paths = catalog_base
                .unresolved_legacy
                .keys()
                .filter(|path| Self::canonicalize_path(path) == evidence_path)
                .cloned()
                .collect::<Vec<_>>();
            let catalog_pinned = unresolved_paths.iter().any(|path| {
                catalog_base
                    .unresolved_legacy
                    .get(path)
                    .is_some_and(|record| record.pinned)
            });
            Self::normalize_runtime_evidence_for_initial_migration(&mut evidence, effective_at);
            let plan = plan_project_lifecycle_migration(catalog_pinned, &evidence, effective_at)?;
            for path in unresolved_paths {
                if let Some(record) = catalog_target.unresolved_legacy.get_mut(&path) {
                    record.pinned = plan.always_on;
                }
            }
            let mut compatibility_attachments = plan
                .compatibility_attachments
                .into_iter()
                .filter(|attachment| !matches!(attachment.source, AttachmentSource::Pin))
                .collect::<Vec<_>>();
            if let Some(runtime) = evidence
                .attachments
                .iter()
                .filter(|item| matches!(item.attachment.source, AttachmentSource::Runtime))
                .max_by_key(|item| item.attachment.created_at)
            {
                let mut runtime = runtime.attachment.clone();
                runtime.project_path.clone_from(&evidence.project_path);
                compatibility_attachments.push(runtime);
            }
            attachment_target.replace_project(
                &evidence.project_path,
                compatibility_attachments,
                plan.compatibility_manually_stopped,
            );
        }

        let transaction = LifecycleTransaction::new(
            LifecycleTransactionKind::LegacyV1Migration,
            effective_at,
            Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
            prepared_availability,
            Some(AttachmentTransactionImages::new(
                attachment_base,
                attachment_target,
            )),
        )?;
        self.create_and_apply_lifecycle_transaction_with_legacy_attachments_locked(
            publication_guard,
            &transaction,
            Some(attachment_store),
        )
        .await?;
        self.sync_hosts()
            .await
            .context("failed to reconcile domain claims after lifecycle migration")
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

    async fn create_and_apply_lifecycle_transaction_with_legacy_attachments_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
        legacy_attachments: Option<&mut AttachmentStore>,
    ) -> Result<()> {
        if let Err(error) = self
            .publication
            .lifecycle_journal()
            .create(transaction)
            .await
        {
            self.publication.set_lifecycle_recovery_required(true);
            return Err(error.into());
        }
        self.publication.set_lifecycle_recovery_required(true);
        let completion = self
            .apply_lifecycle_transaction_with_legacy_attachments_locked(
                publication,
                transaction,
                legacy_attachments,
            )
            .await;
        if completion.is_ok() {
            self.publication.set_lifecycle_recovery_required(false);
        }
        completion
    }

    pub(super) async fn create_and_apply_lifecycle_transaction_with_catalog_outcome_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
    ) -> CatalogPublicationOutcome {
        if let Err(error) = self
            .publication
            .lifecycle_journal()
            .create(transaction)
            .await
        {
            self.publication.set_lifecycle_recovery_required(true);
            return catalog_publication_outcome(Err(error.into()), None);
        }
        self.publication.set_lifecycle_recovery_required(true);
        let outcome = self
            .apply_lifecycle_transaction_with_catalog_outcome_locked(publication, transaction, None)
            .await;
        let (completion, published_domain_index) = outcome.into_parts();
        if completion.is_ok() {
            self.publication.set_lifecycle_recovery_required(false);
        }
        catalog_publication_outcome(completion, published_domain_index)
    }

    #[cfg(test)]
    pub(super) async fn apply_lifecycle_transaction_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        self.apply_lifecycle_transaction_with_legacy_attachments_locked(
            publication,
            transaction,
            None,
        )
        .await
    }

    pub(super) async fn apply_lifecycle_transaction_with_legacy_attachments_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
        legacy_attachments: Option<&mut AttachmentStore>,
    ) -> Result<()> {
        self.apply_lifecycle_transaction_with_catalog_outcome_locked(
            publication,
            transaction,
            legacy_attachments,
        )
        .await
        .into_result()
    }

    pub(super) async fn apply_lifecycle_transaction_with_catalog_outcome_locked(
        &self,
        publication: &PublicationGuard<'_>,
        transaction: &LifecycleTransaction,
        mut legacy_attachments: Option<&mut AttachmentStore>,
    ) -> CatalogPublicationOutcome {
        let mut published_domain_index = None;
        let completion: Result<()> = async {
        let id = transaction.id();
        let mut phase = transaction.phase();
        self.verify_completed_lifecycle_transaction_phases(
            transaction,
            legacy_attachments.as_deref(),
        )
        .await?;

        if phase == LifecycleTransactionPhase::Prepared {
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
                    format!("failed to publish lifecycle transaction {id} catalog and domain state")
                })?;
            }
            self.publication.lifecycle_journal()
                .advance(
                    id,
                    LifecycleTransactionPhase::Prepared,
                    LifecycleTransactionPhase::CatalogPublished,
                )
                .await?;
            phase = LifecycleTransactionPhase::CatalogPublished;
        }

        if phase == LifecycleTransactionPhase::CatalogPublished {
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
                    .availability.load(prepared.project_instance_id())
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
            self.publication.lifecycle_journal()
                .advance(
                    id,
                    LifecycleTransactionPhase::CatalogPublished,
                    LifecycleTransactionPhase::AvailabilityPublished,
                )
                .await?;
            phase = LifecycleTransactionPhase::AvailabilityPublished;
        }

        if phase == LifecycleTransactionPhase::AvailabilityPublished {
            if let Some(images) = transaction.attachments() {
                let attachments = legacy_attachments.as_deref_mut().with_context(|| {
                    format!(
                        "lifecycle transaction {id} requires legacy attachment authority during replay"
                    )
                })?;
                let current = attachments.snapshot();
                anyhow::ensure!(
                    current == *images.base() || current == *images.target(),
                    "lifecycle transaction {id} attachment base no longer matches authoritative state"
                );
                attachments
                    .replace_snapshot(images.target().clone())
                    .await?;
            }
            self.publication.lifecycle_journal()
                .advance(
                    id,
                    LifecycleTransactionPhase::AvailabilityPublished,
                    LifecycleTransactionPhase::CompatibilityPublished,
                )
                .await?;
            phase = LifecycleTransactionPhase::CompatibilityPublished;
        }

        if phase == LifecycleTransactionPhase::CompatibilityPublished {
            if transaction.kind() == LifecycleTransactionKind::LegacyV1Migration {
                self.publication.lifecycle_journal()
                    .mark_migration_complete(id, transaction.effective_at())
                    .await?;
            }
            self.publication.lifecycle_journal()
                .advance(
                    id,
                    LifecycleTransactionPhase::CompatibilityPublished,
                    LifecycleTransactionPhase::Complete,
                )
                .await?;
            phase = LifecycleTransactionPhase::Complete;
        }

        if phase == LifecycleTransactionPhase::Complete {
            self.publication.lifecycle_journal().clear(id).await?;
        }
        Ok(())
        }
        .await;
        catalog_publication_outcome(completion, published_domain_index)
    }

    pub(super) async fn verify_completed_lifecycle_transaction_phases(
        &self,
        transaction: &LifecycleTransaction,
        legacy_attachments: Option<&AttachmentStore>,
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
        if phase.requires_compatibility_target()
            && let Some(images) = transaction.attachments()
        {
            let current = legacy_attachments
                .with_context(|| {
                    format!(
                        "lifecycle transaction {} requires legacy attachment authority to verify phase {phase:?}",
                        transaction.id()
                    )
                })?
                .snapshot();
            anyhow::ensure!(
                current == *images.target(),
                "lifecycle transaction {} is at phase {phase:?}, but its compatibility target is not authoritative",
                transaction.id()
            );
        }
        Ok(())
    }

    pub(super) fn catalog_instance_for_legacy_path(
        catalog: &Registry,
        path: &Path,
    ) -> Option<ProjectInstanceId> {
        let path = Self::canonicalize_path(path);
        let mut candidates = BTreeSet::new();
        for (instance_id, record) in &catalog.instances {
            if record.current_path.as_deref() == Some(path.as_path())
                || Self::canonicalize_path(&record.last_known_path) == path
            {
                candidates.insert(*instance_id);
            }
        }
        if let Some(instance_id) = catalog.legacy_paths.get(&path) {
            candidates.insert(*instance_id);
        }
        (candidates.len() == 1)
            .then(|| candidates.into_iter().next())
            .flatten()
    }

    pub(super) fn legacy_pid_alive(pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
            Ok(()) | Err(nix::errno::Errno::EPERM) => true,
            Err(_) => false,
        }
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
