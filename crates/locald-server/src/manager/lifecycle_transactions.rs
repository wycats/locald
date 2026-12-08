use super::availability_runtime::{AvailabilityManagementState, AvailabilityRetryMode};
use super::config_apply::ConfigPhysicalIdentity;
use super::publication_store::{
    CatalogPublicationOutcome, PublicationGuard, catalog_publication_outcome,
};
use super::{ProcessManager, SERVICE_READINESS_TIMEOUT};
use crate::catalog_publication::{catalog_schema_version, ensure_v5_recovery_backup};
use crate::lifecycle_migration::{
    availability_demand_for_attachment_source, manual_cli_session_demand,
    plan_project_lifecycle_migration,
};
use crate::lifecycle_transaction::{
    AttachmentTransactionImages, CatalogTransactionImages, LegacyV1File, LifecycleTransaction,
    LifecycleTransactionKind, LifecycleTransactionPhase, validate_attachment_authority,
};
use anyhow::{Context, Result};
use locald_core::attachments::{
    Attachment, AttachmentCompatibilityEvidence, AttachmentSource, AttachmentStore,
    AttachmentStoreSnapshot, EditorSession, ManualCliSession, ProjectSection,
};
use locald_core::ipc::{BootEvent, EnsureProjectResult};
use locald_core::registry::Registry;
use locald_core::{
    AvailabilityBatch, AvailabilityBatchOperation, AvailabilityError, ConvergenceDecision,
    DemandKey, ProjectAvailability, ProjectDiscovery, ProjectInstanceId, availability_path,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::{Mutex, MutexGuard};
use tracing::warn;

/// Owns the legacy attachment compatibility store and its serialization lock.
#[derive(Clone, Debug)]
pub(super) struct LifecycleAttachments {
    store: Arc<Mutex<AttachmentStore>>,
    transition_lock: Arc<Mutex<()>>,
}

impl LifecycleAttachments {
    pub(super) fn new(store: Arc<Mutex<AttachmentStore>>) -> Self {
        Self {
            store,
            transition_lock: Arc::new(Mutex::new(())),
        }
    }

    pub(super) async fn lock(&self) -> MutexGuard<'_, AttachmentStore> {
        self.store.lock().await
    }

    pub(super) async fn snapshot(&self) -> AttachmentStoreSnapshot {
        self.store.lock().await.snapshot()
    }

    pub(super) async fn lock_transition(&self) -> MutexGuard<'_, ()> {
        self.transition_lock.lock().await
    }
}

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

    pub(super) fn catalogued_instance_id(&self) -> Option<ProjectInstanceId> {
        match self {
            Self::Catalogued(target) => Some(target.instance_id),
            Self::UnregisteredPhysical { .. } | Self::UnresolvedLegacy | Self::Ambiguous => None,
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

pub(super) struct CataloguedStartRequest {
    pub(super) event_tx: Option<tokio::sync::mpsc::Sender<BootEvent>>,
    pub(super) verbose: bool,
    pub(super) manual_cli_session: Option<ManualCliSession>,
    pub(super) legacy_cli_peer_pid: Option<u32>,
    pub(super) trusted_launch_path: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AttachmentDemandActivity {
    Compatibility,
    SemanticEnsure,
}

impl ProcessManager {
    /// Stop an unresolved legacy project before retiring its last durable
    /// compatibility owner.
    ///
    /// The attachment projection is the retry authority for a project that
    /// does not yet have a catalog identity. Keep it published until both the
    /// runtime stop and its state snapshot are durable. If either operation
    /// fails, the next reconciliation sweep observes the same owner evidence
    /// and retries the stop. A daemon exit after the stop but before lifecycle
    /// publication is likewise harmless: the retry performs an idempotent stop
    /// before retiring the stale owner.
    pub(super) async fn stop_unresolved_project_and_publish_attachment_transaction(
        &self,
        project_path: &Path,
        expected_resolution: LifecycleTargetIdentity,
        transaction: &LifecycleTransaction,
    ) -> Result<()> {
        let (project_path, transition_lock) = self.transition_lock_for_path(project_path).await;
        let _transition_guard = transition_lock.lock().await;
        let _runtime_projection_guard = self.runtime_projection_lock.read().await;
        let publication_guard = self.publication.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;

        let resolution = self.resolve_lifecycle_target(&project_path).await?;
        anyhow::ensure!(
            resolution.identity() == expected_resolution
                && matches!(resolution, LifecycleTargetResolution::UnresolvedLegacy),
            "project identity changed while unresolved owner cleanup was waiting for runtime ownership; retry the cleanup"
        );

        self.stop_project_locked(&project_path).await?;
        self.persist_state_checked().await?;

        // The caller must release the publication lock before waiting for the
        // path/runtime stop boundary. An unrelated project may publish new
        // catalog and compatibility images in that interval, so reapply only
        // this project's intended compatibility projection to the complete
        // authoritative state after publication is reacquired. This keeps a
        // normal cross-project race from creating a journal whose stale base
        // can never be replayed.
        anyhow::ensure!(
            transaction.kind() == LifecycleTransactionKind::LifecycleMutation
                && transaction.availability().is_empty(),
            "unresolved owner cleanup requires an attachment-only lifecycle mutation"
        );
        let intended_project = transaction.attachments().target().project(&project_path);
        let mut intended_only = transaction.attachments().base().clone();
        intended_only.replace_project(
            &project_path,
            intended_project.attachments.clone(),
            intended_project.manually_stopped,
        );
        if let Some(instance_id) = intended_project.instance_owner {
            intended_only.set_instance_owner(&project_path, instance_id);
        } else {
            intended_only.clear_instance_owner(&project_path);
        }
        anyhow::ensure!(
            intended_only == *transaction.attachments().target(),
            "unresolved owner cleanup may mutate only its exact project compatibility projection"
        );

        let catalog = self.publication.registry().lock().await.clone();
        let attachment_base = self.attachments.snapshot().await;
        let mut attachment_target = attachment_base.clone();
        attachment_target.replace_project(
            &project_path,
            intended_project.attachments,
            intended_project.manually_stopped,
        );
        if let Some(instance_id) = intended_project.instance_owner {
            attachment_target.set_instance_owner(&project_path, instance_id);
        } else {
            attachment_target.clear_instance_owner(&project_path);
        }
        let rebased = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            transaction.effective_at(),
            Some(CatalogTransactionImages::new(catalog.clone(), catalog)?),
            Vec::new(),
            AttachmentTransactionImages::new(attachment_base, attachment_target),
        )?;
        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &rebased)
            .await
    }

    /// A durable locator is enough to display a pending instance. Discovery is
    /// owned by its verification worker, never by a dashboard poll.
    pub(super) async fn pending_catalog_projection_for_path(
        &self,
        path: &Path,
    ) -> Option<LifecycleTargetResolution> {
        let catalog = self.publication.registry().lock().await.clone();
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
            return Some(LifecycleTargetResolution::Ambiguous);
        };
        Some(LifecycleTargetResolution::Catalogued(Box::new(
            CataloguedLifecycleTarget {
                instance_id: *instance,
                path: path.to_path_buf(),
                catalog_target: catalog.clone(),
                catalog_base: catalog,
            },
        )))
    }

    pub(super) async fn project_read_projection(
        &self,
        path: &Path,
    ) -> (PathBuf, LifecycleTargetResolution) {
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
    ) -> LifecycleTargetResolution {
        if let Some(pending) = self.pending_catalog_projection_for_path(project_path).await {
            return pending;
        }
        match self.resolve_lifecycle_target(project_path).await {
            Ok(resolution) => resolution,
            Err(error) => {
                let path = Self::canonicalize_path(project_path);
                warn!(
                    "Failed to refresh project identity for read-only projection at {}: {error}",
                    path.display()
                );
                self.catalog_projection_for_path(path).await
            }
        }
    }

    pub(super) async fn catalog_projection_for_path(
        &self,
        path: PathBuf,
    ) -> LifecycleTargetResolution {
        let catalog_base = self.publication.registry().lock().await.clone();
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
            1 => LifecycleTargetResolution::Catalogued(Box::new(CataloguedLifecycleTarget {
                instance_id: candidates
                    .into_iter()
                    .next()
                    .expect("one projection candidate exists"),
                path,
                catalog_target: catalog_base.clone(),
                catalog_base,
            })),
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

    pub(super) fn catalog_maps_legacy_path_to_instance(
        catalog: &Registry,
        project_path: &Path,
        instance_id: ProjectInstanceId,
    ) -> bool {
        let project_path = Self::canonicalize_path(project_path);
        catalog.legacy_paths.get(&project_path) == Some(&instance_id)
    }

    pub(super) fn attachment_path_is_owned_by_target(
        snapshot: &AttachmentStoreSnapshot,
        target: &CataloguedLifecycleTarget,
        project_path: &Path,
    ) -> bool {
        snapshot.instance_owner(project_path) == Some(target.instance_id)
    }

    pub(super) fn attachment_path_can_initialize_target(
        snapshot: &AttachmentStoreSnapshot,
        target: &CataloguedLifecycleTarget,
        project_path: &Path,
    ) -> bool {
        Self::attachment_path_is_owned_by_target(snapshot, target, project_path)
            || (snapshot.instance_owner(project_path).is_none()
                && (Self::catalog_maps_legacy_path_to_instance(
                    &target.catalog_base,
                    project_path,
                    target.instance_id,
                ) || Self::catalog_maps_legacy_path_to_instance(
                    &target.catalog_target,
                    project_path,
                    target.instance_id,
                )))
    }

    pub(super) fn compatibility_evidence_for_target(
        snapshot: &AttachmentStoreSnapshot,
        target: &CataloguedLifecycleTarget,
        effective_at: SystemTime,
    ) -> AttachmentCompatibilityEvidence {
        let mut combined = AttachmentCompatibilityEvidence {
            project_path: Self::canonicalize_path(&target.path),
            attachments: Vec::new(),
            manually_stopped: false,
        };
        for path in Self::catalogued_lifecycle_paths(target) {
            if !Self::attachment_path_can_initialize_target(snapshot, target, &path) {
                continue;
            }
            let evidence =
                snapshot.compatibility_evidence_at(&path, effective_at, Self::legacy_pid_alive);
            combined.attachments.extend(evidence.attachments);
            combined.manually_stopped |= evidence.manually_stopped;
        }
        combined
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

    pub(super) fn retain_explicit_attachment_owners_for_initial_migration(
        evidence: &mut AttachmentCompatibilityEvidence,
        availability_batch: &AvailabilityBatch,
    ) -> Result<()> {
        let ensured_demands = availability_batch
            .operations()
            .iter()
            .filter_map(|operation| match operation {
                AvailabilityBatchOperation::EnsureDemand(demand) => Some(demand),
                AvailabilityBatchOperation::Initialize
                | AvailabilityBatchOperation::RenewDemand(_)
                | AvailabilityBatchOperation::RevalidateDemand(_)
                | AvailabilityBatchOperation::ImportDemand { .. }
                | AvailabilityBatchOperation::ReleaseDemand(_)
                | AvailabilityBatchOperation::SetAlwaysOn(_)
                | AvailabilityBatchOperation::PauseProject
                | AvailabilityBatchOperation::SetTrustedLaunchPath(_)
                | AvailabilityBatchOperation::Retire => None,
            })
            .collect::<BTreeSet<_>>();
        for item in &mut evidence.attachments {
            if let Some(demand) =
                availability_demand_for_attachment_source(&item.attachment.source)?
                && ensured_demands.contains(&demand)
            {
                // This owner was admitted by the lifecycle request being
                // journaled, rather than merely discovered in legacy state.
                // Publish the owner and its demand together; the normal reaper
                // handles a process that exits at this boundary.
                item.alive = true;
            }
        }
        Ok(())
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
                AttachmentSource::Editor { .. }
                | AttachmentSource::CLI { .. }
                | AttachmentSource::ManualCLI(_) => {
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
        mut target: CataloguedLifecycleTarget,
        availability_batch: &AvailabilityBatch,
        attachment_base: AttachmentStoreSnapshot,
        mut attachment_target: AttachmentStoreSnapshot,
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
            let mut evidence = Self::compatibility_evidence_for_target(
                &attachment_target,
                &target,
                availability_batch.effective_at(),
            );
            Self::retain_explicit_attachment_owners_for_initial_migration(
                &mut evidence,
                availability_batch,
            )?;
            let plan = plan_project_lifecycle_migration(
                inherited_always_on,
                &evidence,
                availability_batch.effective_at(),
            )?;

            for path in Self::catalogued_lifecycle_paths(&target) {
                if Self::attachment_path_can_initialize_target(&attachment_target, &target, &path)
                    || path == Self::canonicalize_path(&target.path)
                {
                    attachment_target.replace_project(&path, Vec::new(), false);
                }
            }
            Self::claim_compatibility_projection(
                &mut attachment_target,
                &target.path,
                target.instance_id,
                plan.compatibility_attachments,
                plan.compatibility_manually_stopped,
                availability_batch.effective_at(),
            );

            let mut combined = plan.availability_batch;
            let mut final_always_on = plan.always_on;
            for operation in availability_batch.operations() {
                if let AvailabilityBatchOperation::SetAlwaysOn(enabled) = operation {
                    final_always_on = *enabled;
                }
                combined.push(operation.clone());
            }
            if let Some(record) = target.catalog_target.instances.get_mut(&target.instance_id) {
                record.pinned = final_always_on;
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
            AttachmentTransactionImages::new(attachment_base, attachment_target),
        )?)
    }

    pub(super) fn attachment_demands_for_target(
        snapshot: &AttachmentStoreSnapshot,
        target: &CataloguedLifecycleTarget,
        project_paths: &BTreeSet<PathBuf>,
        include_deferred: bool,
    ) -> Result<BTreeSet<DemandKey>> {
        project_paths
            .iter()
            .filter(|project_path| {
                if include_deferred {
                    Self::attachment_path_can_initialize_target(snapshot, target, project_path)
                } else {
                    Self::attachment_path_is_owned_by_target(snapshot, target, project_path)
                }
            })
            .flat_map(|project_path| snapshot.project(project_path).attachments)
            .map(|attachment| attachment.source)
            .filter_map(
                |attachment| match availability_demand_for_attachment_source(&attachment) {
                    Ok(Some(demand)) => Some(Ok(demand)),
                    Ok(None) => None,
                    Err(error) => Some(Err(error)),
                },
            )
            .collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }

    pub(super) fn removed_manual_cli_demands(
        base: &AttachmentStoreSnapshot,
        target: &AttachmentStoreSnapshot,
        project_paths: &BTreeSet<PathBuf>,
    ) -> Result<BTreeSet<DemandKey>> {
        project_paths
            .iter()
            .flat_map(|path| {
                let retained = target.project(path).attachments;
                base.project(path)
                    .attachments
                    .into_iter()
                    .filter(move |attachment| !retained.contains(attachment))
            })
            .filter_map(|attachment| match &attachment.source {
                AttachmentSource::ManualCLI(session) => Some(manual_cli_session_demand(session)),
                AttachmentSource::Editor { .. }
                | AttachmentSource::CLI { .. }
                | AttachmentSource::Runtime
                | AttachmentSource::Pin => None,
            })
            .collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }

    pub(super) fn live_owner_renewal_operations(
        demands: &BTreeSet<DemandKey>,
    ) -> Vec<AvailabilityBatchOperation> {
        demands
            .iter()
            .cloned()
            .map(AvailabilityBatchOperation::RevalidateDemand)
            .collect()
    }

    pub async fn project_attach(
        &self,
        project_path: PathBuf,
        source: AttachmentSource,
    ) -> Result<()> {
        Box::pin(self.project_attach_with_convergence(
            project_path,
            source,
            true,
            AttachmentDemandActivity::Compatibility,
        ))
        .await
        .map(drop)
    }

    pub(crate) async fn project_attach_from_ipc(
        &self,
        project_path: PathBuf,
        source: AttachmentSource,
        standalone: bool,
    ) -> Result<()> {
        let converge_after_publication =
            standalone || !matches!(&source, AttachmentSource::CLI { .. });
        Box::pin(self.project_attach_with_convergence(
            project_path,
            source,
            converge_after_publication,
            AttachmentDemandActivity::Compatibility,
        ))
        .await
        .map(drop)
    }

    pub(crate) async fn editor_ensure_project(
        &self,
        project_path: PathBuf,
        editor: &EditorSession,
    ) -> Result<EnsureProjectResult> {
        let project_path = Self::normalize_ensure_project_root(project_path).await?;
        self.wait_for_https_proxy_listener().await?;
        Box::pin(self.project_attach_with_convergence(
            project_path,
            editor.attachment_source(),
            true,
            AttachmentDemandActivity::SemanticEnsure,
        ))
        .await?
        .context("semantic editor ensure completed without a readiness result")
    }

    pub(crate) async fn editor_renew_project(
        &self,
        project_path: &Path,
        editor: &EditorSession,
    ) -> Result<bool> {
        let project_path = Self::normalize_ensure_project_root(project_path.to_path_buf()).await?;
        let source = editor.attachment_source();
        let demand = availability_demand_for_attachment_source(&source)?
            .context("VS Code editor session did not produce an availability demand")?;
        self.run_admitted_availability_transition(|| async {
            self.ensure_accepting_lifecycle_requests()?;
            let transition_guard = self.attachments.lock_transition().await;
            self.ensure_accepting_lifecycle_requests()?;
            let initial_target = self
                .resolve_lifecycle_target(&project_path)
                .await?
                .into_catalogued()
                .context("VS Code editor project is not registered in the identity catalog")?;
            let expected_instance = initial_target.instance_id;
            let publication_guard = self.publication.lock().await;
            self.ensure_lifecycle_publication_available()?;
            let target = self
                .resolve_lifecycle_target(&project_path)
                .await?
                .into_catalogued()
                .context("VS Code editor project is not registered in the identity catalog")?;
            anyhow::ensure!(
                target.instance_id == expected_instance,
                "project identity changed during editor heartbeat publication"
            );

            let effective_at = self.availability.now();
            let mut availability = self.availability.load(expected_instance).await?;
            let renews_live_owner = availability
                .snapshot()
                .await?
                .live_demands_at(effective_at)
                .any(|lease| lease.key() == &demand);
            let attachment_base = self.attachments.snapshot().await;
            let mut attachment_target = attachment_base.clone();
            if renews_live_owner {
                let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
                let mut refreshed = false;
                for path in lifecycle_paths {
                    if Self::attachment_path_is_owned_by_target(&attachment_base, &target, &path) {
                        refreshed |=
                            attachment_target.refresh_attachment(&path, &source, effective_at);
                    }
                }
                anyhow::ensure!(
                    refreshed,
                    "live VS Code window demand has no matching compatibility owner"
                );
            }
            let batch = AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::RenewDemand(demand));
            let transaction = self
                .prepare_project_lifecycle_transaction(
                    target,
                    &batch,
                    attachment_base,
                    attachment_target,
                )
                .await?;
            self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
                .await?;
            drop(publication_guard);
            drop(transition_guard);
            self.converge_managed_instance_automatic(expected_instance, None, false, false)
                .await?;
            Ok(renews_live_owner)
        })
        .await
    }

    pub(crate) async fn editor_release_project(
        &self,
        project_path: PathBuf,
        editor: &EditorSession,
    ) -> Result<()> {
        let project_path = Self::normalize_ensure_project_root(project_path).await?;
        Box::pin(self.project_detach(project_path, Some(editor.attachment_source()))).await
    }

    #[allow(clippy::significant_drop_tightening)]
    pub(super) async fn project_attach_with_convergence(
        &self,
        project_path: PathBuf,
        source: AttachmentSource,
        converge_after_publication: bool,
        activity: AttachmentDemandActivity,
    ) -> Result<Option<EnsureProjectResult>> {
        anyhow::ensure!(
            !matches!(&source, AttachmentSource::Runtime),
            "Runtime attachment evidence is accepted only from persisted legacy state"
        );
        anyhow::ensure!(
            !matches!(&source, AttachmentSource::ManualCLI(_)),
            "Manual CLI owners are published atomically by their paired Start request"
        );
        if matches!(&source, AttachmentSource::Pin) {
            self.registry_set_always_on(&project_path, true).await?;
            return Ok(None);
        }
        self.ensure_accepting_lifecycle_requests()?;
        let demand = availability_demand_for_attachment_source(&source)?
            .context("only editor and CLI sources may create a live project attachment")?;
        let canonical = Self::canonicalize_path(&project_path);
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        let pending_initial = match initial_resolution {
            LifecycleTargetResolution::Catalogued(_) => None,
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => {
                // First registration keeps complete config validation ahead of
                // identity publication. The new availability owner is published
                // immediately after that validated transition.
                let (_, pending) = self
                    .start_runtime(
                        canonical.clone(),
                        None,
                        false,
                        ConfigPhysicalIdentity::Git(instance_id),
                    )
                    .await?;
                Some(pending)
            }
            LifecycleTargetResolution::UnresolvedLegacy => {
                let (_, pending) = self
                    .start_runtime(
                        canonical.clone(),
                        None,
                        false,
                        ConfigPhysicalIdentity::NonGit,
                    )
                    .await?;
                Some(pending)
            }
            LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                "project attach cannot resolve `{}` because it matches multiple catalogued project instances",
                canonical.display()
            ),
        };

        let transition_guard = self.attachments.lock_transition().await;
        self.ensure_accepting_lifecycle_requests()?;
        let expected_instance = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_catalogued()
            .context("validated project registration did not produce a catalog instance")?
            .instance_id;
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let target = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_catalogued()
            .context("validated project registration did not produce a catalog instance")?;
        anyhow::ensure!(
            target.instance_id == expected_instance,
            "project identity changed during attachment publication"
        );
        let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
        let instance_id = target.instance_id;
        let effective_at = self.availability.now();
        let include_deferred = !self.availability.record_exists(instance_id).await?;
        let (attachment_base, attachment_target, renews_existing_owner) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let mut candidate = attachments.clone();
            for path in &lifecycle_paths {
                if Self::attachment_path_is_owned_by_target(&base, &target, path)
                    || (include_deferred
                        && Self::attachment_path_can_initialize_target(&base, &target, path))
                {
                    candidate.reap_stale_attachments_for_with(
                        path,
                        effective_at,
                        Self::legacy_pid_alive,
                    );
                } else if path == &canonical {
                    candidate.forget_project(path);
                }
            }
            let reaped = candidate.snapshot();
            let renews_existing_owner = Self::attachment_demands_for_target(
                &reaped,
                &target,
                &lifecycle_paths,
                include_deferred,
            )?
            .contains(&demand);
            let clears_compatibility_pause =
                !renews_existing_owner || activity == AttachmentDemandActivity::SemanticEnsure;
            for path in &lifecycle_paths {
                if Self::attachment_path_is_owned_by_target(&reaped, &target, path)
                    || (include_deferred
                        && Self::attachment_path_can_initialize_target(&reaped, &target, path))
                {
                    candidate.detach(path, &source);
                    if clears_compatibility_pause {
                        candidate.clear_stopped(path);
                    }
                }
            }
            candidate.attach(Attachment {
                project_path: canonical.clone(),
                source: source.clone(),
                created_at: effective_at,
            })?;
            candidate.set_instance_owner(&canonical, instance_id);
            if clears_compatibility_pause {
                candidate.clear_stopped(&canonical);
            }
            (base, candidate.snapshot(), renews_existing_owner)
        };
        let before_demands = Self::attachment_demands_for_target(
            &attachment_base,
            &target,
            &lifecycle_paths,
            include_deferred,
        )?;
        let after_demands = Self::attachment_demands_for_target(
            &attachment_target,
            &target,
            &lifecycle_paths,
            include_deferred,
        )?;
        let removed_manual_cli_demands = Self::removed_manual_cli_demands(
            &attachment_base,
            &attachment_target,
            &lifecycle_paths,
        )?;
        let mut batch = AvailabilityBatch::new(effective_at);
        for removed in before_demands.difference(&after_demands) {
            batch.push(AvailabilityBatchOperation::ReleaseDemand(removed.clone()));
        }
        for demand in removed_manual_cli_demands {
            // Opportunistic stale-owner reaping must retire both halves of a
            // paired Manual CLI session before the new attachment is
            // published. The process demand appears in the generic delta;
            // the session-owned Manual demand is provenance-specific.
            batch.push(AvailabilityBatchOperation::ReleaseDemand(demand));
        }
        if renews_existing_owner && activity == AttachmentDemandActivity::Compatibility {
            // Legacy ProjectAttach is also used automatically after VS Code
            // rediscovers a daemon. Keep an established owner passive so that
            // recovery cannot cross a user pause. a.3.5 splits semantic editor
            // activation/refocus from heartbeat and recovery renewal.
            let renewal = BTreeSet::from([demand]);
            for operation in Self::live_owner_renewal_operations(&renewal) {
                batch.push(operation);
            }
        } else {
            batch.push(AvailabilityBatchOperation::EnsureDemand(demand));
        }
        let transaction = self
            .prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?;
        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;
        drop(pending_initial);
        drop(publication_guard);
        drop(transition_guard);
        if !converge_after_publication {
            if !renews_existing_owner {
                // A new semantic owner resumes normal project management even
                // when an older field-less CLI reserves startup for its
                // immediately following Start request. Clear one-off service
                // stops at this attach boundary so a later explicit stop still
                // wins while the bounded compatibility fallback is waiting.
                let coordinator = self.availability.coordinator(instance_id).await;
                let _runtime_guard = coordinator.runtime.lock().await;
                self.availability
                    .clear_service_stop_suppressions(instance_id)
                    .await;
            }
            // Older CLIs publish this process owner immediately before opening
            // their streamed Start request. Keep this adapter to publication so
            // startup and its boot events remain owned by that next request. If
            // the process exits without sending Start, preserve the legacy
            // standalone command by converging after its owner is gone.
            if let AttachmentSource::CLI { pid } = source {
                self.converge_legacy_cli_after_process_exit(instance_id, pid);
            }
            return Ok(None);
        }
        if activity == AttachmentDemandActivity::SemanticEnsure {
            let coordinator = self.availability.coordinator(instance_id).await;
            let _runtime_guard = coordinator.runtime.lock().await;
            self.availability
                .clear_service_stop_suppressions(instance_id)
                .await;
            let outcome = self
                .converge_managed_instance_outcome_locked(
                    instance_id,
                    None,
                    false,
                    true,
                    SERVICE_READINESS_TIMEOUT,
                    AvailabilityRetryMode::Explicit,
                )
                .await?;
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
                .context("failed to synchronize editor project domain claims")?;
            let result = self.ensure_project_result(instance_id).await?;
            let _publication_guard = self.publication.lock().await;
            self.availability_authorizes_start_locked(instance_id)
                .await?;
            return Ok(Some(result));
        }
        if renews_existing_owner {
            self.converge_managed_instance_automatic(instance_id, None, false, false)
                .await?;
        } else {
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
        }
        Ok(None)
    }

    #[allow(clippy::significant_drop_tightening)]
    pub async fn project_detach(
        &self,
        project_path: PathBuf,
        source: Option<AttachmentSource>,
    ) -> Result<()> {
        anyhow::ensure!(
            !matches!(&source, Some(AttachmentSource::Runtime)),
            "Runtime attachment evidence is retained for the availability migration"
        );
        if matches!(&source, Some(AttachmentSource::Pin)) {
            return self.registry_set_always_on(&project_path, false).await;
        }
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(&project_path);
        let transition_guard = self.attachments.lock_transition().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        let expected_resolution = initial_resolution.identity();
        let initial_target =
            initial_resolution.into_mutation_target(&canonical, "project detach")?;
        let expected_instance = initial_target.as_ref().map(|target| target.instance_id);
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let resolution = self.resolve_lifecycle_target(&canonical).await?;
        anyhow::ensure!(
            resolution.identity() == expected_resolution,
            "project identity changed during attachment release"
        );
        let target = resolution.into_mutation_target(&canonical, "project detach")?;
        let lifecycle_paths = target.as_ref().map_or_else(
            || BTreeSet::from([canonical.clone()]),
            Self::catalogued_lifecycle_paths,
        );
        let effective_at = self.availability.now();
        let include_deferred = match expected_instance {
            Some(instance_id) => !self.availability.record_exists(instance_id).await?,
            None => false,
        };
        let (attachment_base, attachment_target, stop_unresolved_legacy) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let mut candidate = attachments.clone();
            let mut stop_unresolved_legacy = false;
            for path in &lifecycle_paths {
                let attributable = target.as_ref().is_none_or(|target| {
                    Self::attachment_path_is_owned_by_target(&base, target, path)
                        || (include_deferred
                            && Self::attachment_path_can_initialize_target(&base, target, path))
                });
                if !attributable {
                    continue;
                }
                let removed_last_live_owner = if let Some(source) = &source {
                    candidate.detach(path, source)
                } else {
                    candidate.detach_all_non_pin(path)
                };
                stop_unresolved_legacy |=
                    target.is_none() && removed_last_live_owner && !candidate.is_stopped(path);
                let projection = candidate.snapshot().project(path);
                if projection.attachments.is_empty() && !projection.manually_stopped {
                    candidate.clear_instance_owner(path);
                }
            }
            (base, candidate.snapshot(), stop_unresolved_legacy)
        };
        let removed_manual_cli_demands = Self::removed_manual_cli_demands(
            &attachment_base,
            &attachment_target,
            &lifecycle_paths,
        )?;
        let (before_demands, after_demands) = if let Some(target) = &target {
            (
                Self::attachment_demands_for_target(
                    &attachment_base,
                    target,
                    &lifecycle_paths,
                    include_deferred,
                )?,
                Self::attachment_demands_for_target(
                    &attachment_target,
                    target,
                    &lifecycle_paths,
                    include_deferred,
                )?,
            )
        } else {
            (BTreeSet::new(), BTreeSet::new())
        };
        let mut batch = AvailabilityBatch::new(effective_at);
        for removed in before_demands.difference(&after_demands) {
            batch.push(AvailabilityBatchOperation::ReleaseDemand(removed.clone()));
        }
        if expected_instance.is_some() {
            for demand in removed_manual_cli_demands {
                // Exact and bulk detach release only the Manual sessions
                // removed by this attachment transaction. Singleton Manual
                // policy from ForceStart or Runtime migration is independent.
                batch.push(AvailabilityBatchOperation::ReleaseDemand(demand));
            }
        }
        let transaction = if let Some(target) = target {
            self.prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?
        } else {
            let catalog = self.publication.registry().lock().await.clone();
            LifecycleTransaction::new(
                LifecycleTransactionKind::LifecycleMutation,
                effective_at,
                Some(CatalogTransactionImages::new(catalog.clone(), catalog)?),
                Vec::new(),
                AttachmentTransactionImages::new(attachment_base, attachment_target),
            )?
        };
        if stop_unresolved_legacy {
            drop(publication_guard);
            self.stop_unresolved_project_and_publish_attachment_transaction(
                &canonical,
                expected_resolution,
                &transaction,
            )
            .await?;
            drop(transition_guard);
            return Ok(());
        }

        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;
        drop(publication_guard);
        drop(transition_guard);
        if let Some(instance_id) = expected_instance {
            self.converge_managed_instance_automatic(instance_id, None, false, false)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn reconcile_legacy_attachment_project(
        &self,
        project_path: PathBuf,
    ) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(&project_path);
        let transition_guard = self.attachments.lock_transition().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        if matches!(
            initial_resolution,
            LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous
        ) {
            return Ok(());
        }
        let expected_resolution = initial_resolution.identity();
        let expected_instance = initial_resolution.catalogued_instance_id();
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let resolution = self.resolve_lifecycle_target(&canonical).await?;
        if matches!(
            resolution,
            LifecycleTargetResolution::UnregisteredPhysical { .. }
                | LifecycleTargetResolution::Ambiguous
        ) {
            return Ok(());
        }
        anyhow::ensure!(
            resolution.identity() == expected_resolution,
            "project identity changed during compatibility attachment reconciliation"
        );
        let target = resolution.into_catalogued();
        let lifecycle_paths = target.as_ref().map_or_else(
            || BTreeSet::from([canonical.clone()]),
            Self::catalogued_lifecycle_paths,
        );
        let effective_at = self.availability.now();
        let include_deferred = match expected_instance {
            Some(instance_id) => !self.availability.record_exists(instance_id).await?,
            None => false,
        };
        let (attachment_base, attachment_target, renewed_demands, stop_unresolved_legacy) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let evidence = lifecycle_paths
                .iter()
                .filter(|path| {
                    target.as_ref().is_none_or(|target| {
                        Self::attachment_path_is_owned_by_target(&base, target, path)
                            || (include_deferred
                                && Self::attachment_path_can_initialize_target(&base, target, path))
                    })
                })
                .map(|path| {
                    base.compatibility_evidence_at(path, effective_at, Self::legacy_pid_alive)
                })
                .collect::<Vec<_>>();
            let mut candidate = base.clone();
            let mut renewed_demands = BTreeSet::new();
            let mut stop_unresolved_legacy = false;
            for evidence in evidence {
                let projected_owner_before_reap = evidence
                    .attachments
                    .iter()
                    .any(|item| !matches!(item.attachment.source, AttachmentSource::Runtime));
                for item in evidence.attachments {
                    if !item.alive {
                        candidate.remove_exact_attachment(&evidence.project_path, &item.attachment);
                        continue;
                    }
                    if matches!(
                        item.attachment.source,
                        AttachmentSource::CLI { .. }
                            | AttachmentSource::ManualCLI(_)
                            | AttachmentSource::Editor { pid: Some(_), .. }
                    ) && let Some(demand) =
                        availability_demand_for_attachment_source(&item.attachment.source)?
                    {
                        renewed_demands.insert(demand);
                        if let AttachmentSource::ManualCLI(session) = &item.attachment.source {
                            renewed_demands.insert(manual_cli_session_demand(session)?);
                        }
                    }
                }
                let projection = candidate.project(&evidence.project_path);
                let projected_owner_after_reap = projection
                    .attachments
                    .iter()
                    .any(|attachment| !matches!(attachment.source, AttachmentSource::Runtime));
                stop_unresolved_legacy |= target.is_none()
                    && projected_owner_before_reap
                    && !projected_owner_after_reap
                    && !projection.manually_stopped;
                if projection.attachments.is_empty() && !projection.manually_stopped {
                    candidate.clear_instance_owner(&evidence.project_path);
                }
            }
            (base, candidate, renewed_demands, stop_unresolved_legacy)
        };
        let (before_demands, after_demands) = if let Some(target) = &target {
            (
                Self::attachment_demands_for_target(
                    &attachment_base,
                    target,
                    &lifecycle_paths,
                    include_deferred,
                )?,
                Self::attachment_demands_for_target(
                    &attachment_target,
                    target,
                    &lifecycle_paths,
                    include_deferred,
                )?,
            )
        } else {
            (BTreeSet::new(), BTreeSet::new())
        };
        let removed_manual_cli_demands = Self::removed_manual_cli_demands(
            &attachment_base,
            &attachment_target,
            &lifecycle_paths,
        )?;
        let mut batch = AvailabilityBatch::new(effective_at);
        for removed in before_demands.difference(&after_demands) {
            batch.push(AvailabilityBatchOperation::ReleaseDemand(removed.clone()));
        }
        if expected_instance.is_some() {
            for demand in removed_manual_cli_demands {
                batch.push(AvailabilityBatchOperation::ReleaseDemand(demand));
            }
        }
        let live_demands = renewed_demands
            .intersection(&after_demands)
            .cloned()
            .collect::<BTreeSet<_>>();
        if expected_instance.is_some() {
            for operation in Self::live_owner_renewal_operations(&live_demands) {
                batch.push(operation);
            }
        }
        if batch.is_empty() && attachment_base == attachment_target {
            return Ok(());
        }
        let transaction = if let Some(target) = target {
            self.prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?
        } else {
            let catalog = self.publication.registry().lock().await.clone();
            LifecycleTransaction::new(
                LifecycleTransactionKind::LifecycleMutation,
                effective_at,
                Some(CatalogTransactionImages::new(catalog.clone(), catalog)?),
                Vec::new(),
                AttachmentTransactionImages::new(attachment_base, attachment_target),
            )?
        };
        if stop_unresolved_legacy {
            drop(publication_guard);
            self.stop_unresolved_project_and_publish_attachment_transaction(
                &canonical,
                expected_resolution,
                &transaction,
            )
            .await?;
            drop(transition_guard);
            return Ok(());
        }

        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;
        drop(publication_guard);
        drop(transition_guard);
        Ok(())
    }

    pub async fn project_force_start(&self, project_path: PathBuf) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(&project_path);
        let pending_initial = match self.resolve_lifecycle_target(&canonical).await? {
            LifecycleTargetResolution::Catalogued(target) => {
                self.retry_previous_runtime_for_instance(target.instance_id)
                    .await?;
                self.ensure_project_verified(target.instance_id).await?;
                None
            }
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => {
                let (_, pending) = self
                    .start_runtime(
                        canonical.clone(),
                        None,
                        false,
                        ConfigPhysicalIdentity::Git(instance_id),
                    )
                    .await?;
                Some(pending)
            }
            LifecycleTargetResolution::UnresolvedLegacy => {
                let (_, pending) = self
                    .start_runtime(
                        canonical.clone(),
                        None,
                        false,
                        ConfigPhysicalIdentity::NonGit,
                    )
                    .await?;
                Some(pending)
            }
            LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                "project start cannot resolve `{}` because it matches multiple catalogued project instances",
                canonical.display()
            ),
        };
        let transition_guard = self.attachments.lock_transition().await;
        self.ensure_accepting_lifecycle_requests()?;
        let expected_instance = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_catalogued()
            .context("validated project registration did not produce a catalog instance")?
            .instance_id;
        let coordinator = self.availability.coordinator(expected_instance).await;
        let availability_guard = coordinator.runtime.lock().await;
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let target = self
            .resolve_lifecycle_target(&canonical)
            .await?
            .into_catalogued()
            .context("validated project registration did not produce a catalog instance")?;
        anyhow::ensure!(
            target.instance_id == expected_instance,
            "project identity changed during forced start"
        );
        let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
        let instance_id = target.instance_id;
        let effective_at = self.availability.now();
        let include_deferred = !self.availability.record_exists(instance_id).await?;
        let (attachment_base, attachment_target) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let mut candidate = attachments.clone();
            for path in &lifecycle_paths {
                if Self::attachment_path_is_owned_by_target(&base, &target, path)
                    || (include_deferred
                        && Self::attachment_path_can_initialize_target(&base, &target, path))
                {
                    candidate.clear_stopped(path);
                } else if path == &canonical {
                    candidate.forget_project(path);
                }
            }
            (base, candidate.snapshot())
        };
        let batch = AvailabilityBatch::new(effective_at).with_operation(
            AvailabilityBatchOperation::EnsureDemand(DemandKey::manual_cli()),
        );
        let transaction = self
            .prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?;
        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;
        self.availability
            .clear_service_stop_suppressions(instance_id)
            .await;
        drop(pending_initial);
        drop(publication_guard);
        drop(availability_guard);
        drop(transition_guard);
        self.converge_managed_instance(instance_id, None, false, false)
            .await?;
        Ok(())
    }

    pub async fn project_force_stop(&self, project_path: PathBuf) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let canonical = Self::canonicalize_path(&project_path);
        let transition_guard = self.attachments.lock_transition().await;
        self.ensure_accepting_lifecycle_requests()?;
        let initial_resolution = self.resolve_lifecycle_target(&canonical).await?;
        let expected_resolution = initial_resolution.identity();
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let resolution = self.resolve_lifecycle_target(&canonical).await?;
        anyhow::ensure!(
            resolution.identity() == expected_resolution,
            "project identity changed during forced stop"
        );
        let target = resolution
            .into_mutation_target(&canonical, "project stop")?
            .context("project stop requires a catalogued project instance")?;
        let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
        let instance_id = target.instance_id;
        let effective_at = self.availability.now();
        let include_deferred = !self.availability.record_exists(instance_id).await?;
        let (attachment_base, attachment_target) = {
            let attachments = self.attachments.lock().await;
            let base = attachments.snapshot();
            let mut candidate = attachments.clone();
            for path in &lifecycle_paths {
                if Self::attachment_path_is_owned_by_target(&base, &target, path)
                    || (include_deferred
                        && Self::attachment_path_can_initialize_target(&base, &target, path))
                {
                    candidate.clear_stopped(path);
                } else if path == &canonical {
                    candidate.forget_project(path);
                }
            }
            candidate.mark_stopped(&canonical);
            candidate.set_instance_owner(&canonical, instance_id);
            (base, candidate.snapshot())
        };
        let batch = AvailabilityBatch::new(effective_at)
            .with_operation(AvailabilityBatchOperation::PauseProject);
        let transaction = self
            .prepare_project_lifecycle_transaction(
                target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?;
        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;
        drop(publication_guard);
        drop(transition_guard);
        self.converge_managed_instance(instance_id, None, false, false)
            .await?;
        Ok(())
    }

    /// Recover a published lifecycle intent before admitting IPC, then import
    /// the legacy compatibility stores exactly once.
    pub(crate) async fn recover_and_migrate_lifecycle_state(&self) -> Result<()> {
        self.mark_catalog_projects_unverified().await;
        self.publication.set_lifecycle_recovery_required(true);
        let result = Box::pin(self.recover_and_migrate_lifecycle_state_locked()).await;
        if result.is_ok() {
            // A replayed transaction may add instances to the authoritative
            // catalog. They need the same gate as instances in its base image.
            self.mark_catalog_projects_unverified().await;
        }
        self.publication
            .set_lifecycle_recovery_required(result.is_err());
        result
    }

    pub(super) async fn recover_and_migrate_lifecycle_state_locked(&self) -> Result<()> {
        let lock_timing = locald_utils::startup::Timing::begin("lifecycle.recovery_locks");
        let _transition_guard = self.attachments.lock_transition().await;
        let publication_guard = self.publication.lock().await;
        lock_timing.complete();
        let preflight = locald_utils::startup::measure_async(
            "lifecycle.journal_preflight",
            self.publication.lifecycle_journal().preflight(),
        )
        .await?;
        let (transaction, marker) = preflight.into_parts();
        if let Some(transaction) = transaction {
            self.replay_pending_lifecycle_transaction_locked(&publication_guard, transaction)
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
            let catalog = self.publication.registry().lock().await.clone();
            let attachments = self.attachments.snapshot().await;
            validate_attachment_authority(&attachments, &catalog, "authoritative")?;
            // Completed migration establishes durable shared authority. Each
            // project's policy and checkout are verified independently before
            // activation; neither an unreadable locator nor a policy file is
            // permission to mutate the catalog or block unrelated projects.
            self.sync_hosts()
                .await
                .context("failed to reconcile domain claims after lifecycle recovery")?;
            return Ok(());
        }

        self.perform_initial_v1_lifecycle_migration_locked(&publication_guard)
            .await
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
        if let Some(images) = transaction
            .catalog()
            .filter(|images| images.source_requires_v5_backup())
        {
            ensure_v5_recovery_backup(&catalog_path, &[images.base(), images.target()])
                .await
                .context(
                    "failed to preserve version-5 catalog evidence before lifecycle recovery",
                )?;
        }
        Box::pin(locald_utils::startup::measure_async(
            "lifecycle.transaction_replay",
            self.apply_lifecycle_transaction_locked(publication_guard, &transaction),
        ))
        .await
    }

    async fn perform_initial_v1_lifecycle_migration_locked(
        &self,
        publication_guard: &PublicationGuard<'_>,
    ) -> Result<()> {
        let effective_at = self.availability.now();
        let (catalog_base, catalog_path) = {
            let registry = self.publication.registry().lock().await;
            (registry.clone(), registry.storage_path().to_path_buf())
        };
        let durable_catalog_version = catalog_schema_version(&catalog_path)
            .await
            .context("failed to inspect the catalog schema before lifecycle migration")?;
        let catalog_source_version = match durable_catalog_version {
            Some(version)
                if (2..=u64::from(locald_core::catalog::CATALOG_VERSION)).contains(&version) =>
            {
                u32::try_from(version)
                    .context("supported catalog source version does not fit in u32")?
            }
            Some(version) => anyhow::bail!(
                "durable project catalog uses unsupported schema version {version} during initial lifecycle migration"
            ),
            None => locald_core::catalog::CATALOG_VERSION,
        };
        if catalog_source_version == locald_core::catalog::CATALOG_VERSION - 1 {
            ensure_v5_recovery_backup(&catalog_path, &[&catalog_base])
                .await
                .context(
                    "failed to preserve version-5 catalog evidence before initial lifecycle migration",
                )?;
        }
        let (attachment_base, attachment_path, evidence) = {
            let attachments = self.attachments.lock().await;
            (
                attachments.snapshot(),
                attachments.storage_path().to_path_buf(),
                attachments.compatibility_evidence_at(effective_at, Self::legacy_pid_alive),
            )
        };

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
            Some(CatalogTransactionImages::new_from_catalog_source(
                catalog_base,
                catalog_target,
                catalog_source_version,
            )?),
            prepared_availability,
            AttachmentTransactionImages::new(attachment_base, attachment_target),
        )?;
        self.create_and_apply_lifecycle_transaction_locked(publication_guard, &transaction)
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
            .apply_lifecycle_transaction_with_catalog_outcome_locked(publication, transaction)
            .await;
        let (completion, published_domain_index) = outcome.into_parts();
        if completion.is_ok() {
            self.publication.set_lifecycle_recovery_required(false);
        }
        catalog_publication_outcome(completion, published_domain_index)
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
        let mut published_domain_index = None;
        let completion: Result<()> = async {
        let id = transaction.id();
        let mut phase = transaction.phase();
        self.verify_completed_lifecycle_transaction_phases(transaction)
            .await?;

        if phase == LifecycleTransactionPhase::Prepared {
            if let Some(images) = transaction.catalog() {
                let outcome = self
                    .publish_catalog_transition_kind_locked(
                        publication,
                        images.base().clone(),
                        images.target().clone(),
                        false,
                        images.catalog_source_version(),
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
            let images = transaction.attachments();
            let mut attachments = self.attachments.lock().await;
            let current = attachments.snapshot();
            anyhow::ensure!(
                current == *images.base() || current == *images.target(),
                "lifecycle transaction {id} attachment base no longer matches authoritative state"
            );
            attachments
                .replace_snapshot(images.target().clone())
                .await?;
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
        if phase.requires_compatibility_target() {
            let current = self.attachments.snapshot().await;
            anyhow::ensure!(
                current == *transaction.attachments().target(),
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

    pub(super) fn compatibility_attachments_for_display(
        snapshot: &AttachmentStoreSnapshot,
        project_path: &Path,
        displayed_instance: Option<ProjectInstanceId>,
    ) -> Vec<Attachment> {
        let projection = snapshot.project(project_path);
        let visible = match (projection.instance_owner, displayed_instance) {
            (Some(owner), Some(instance_id)) => owner == instance_id,
            (None, None) => true,
            _ => false,
        };
        if visible {
            projection
                .attachments
                .into_iter()
                .map(|mut attachment| {
                    match attachment.source {
                        AttachmentSource::ManualCLI(session) => {
                            // The retry-stable session UUID is daemon-owned lifecycle
                            // provenance. Compatibility status keeps the safe owner
                            // category and process label without publishing that ID.
                            attachment.source = AttachmentSource::CLI { pid: session.pid() };
                        }
                        AttachmentSource::Editor { name, .. } => {
                            // Window IDs and extension-host PIDs are private
                            // adapter provenance. Availability status already
                            // carries the safe owner category and lease.
                            attachment.source = AttachmentSource::Editor {
                                name,
                                id: "<private>".to_owned(),
                                pid: None,
                            };
                        }
                        AttachmentSource::CLI { .. }
                        | AttachmentSource::Runtime
                        | AttachmentSource::Pin => {}
                    }
                    attachment
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    pub(super) fn compatibility_section_for_display(attachments: &[Attachment]) -> ProjectSection {
        if attachments.iter().any(|attachment| {
            !matches!(
                attachment.source,
                AttachmentSource::Pin | AttachmentSource::Runtime
            )
        }) {
            ProjectSection::Active
        } else if attachments
            .iter()
            .any(|attachment| matches!(attachment.source, AttachmentSource::Pin))
        {
            ProjectSection::AlwaysOn
        } else {
            ProjectSection::Recent
        }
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

    pub(super) fn converge_legacy_cli_after_process_exit(
        &self,
        instance_id: ProjectInstanceId,
        pid: u32,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            // Historical `project attach --source cli` is a one-shot command,
            // while historical `up` keeps the same process alive and follows
            // immediately with Start. A bounded exit watch preserves the
            // otherwise wire-identical standalone command without retaining a
            // task for the lifetime of a log-following owner.
            for _ in 0..40 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if manager.is_shutting_down() {
                    return;
                }
                if Self::legacy_pid_alive(pid) {
                    continue;
                }
                if let Err(error) = manager
                    .converge_managed_instance_automatic(instance_id, None, false, false)
                    .await
                    && !manager.is_shutting_down()
                {
                    warn!(
                        "Failed to converge field-less CLI attachment for project instance {instance_id} after process {pid} exited: {error:#}"
                    );
                }
                return;
            }
        });
    }

    pub(crate) async fn reconcile_legacy_attachment_owners(&self) -> Result<()> {
        if self.is_shutting_down() {
            return Ok(());
        }
        let effective_at = self.availability.now();
        let project_paths = {
            let snapshot = self.attachments.snapshot().await;
            // Do not canonicalize every saved locator merely to enumerate
            // maintenance work. Pending and unowned legacy records are retained
            // until their own verification or an explicit lifecycle action.
            let instances = snapshot
                .instance_owners
                .values()
                .copied()
                .filter(|instance| !self.project_verification_pending(*instance))
                .collect::<BTreeSet<_>>();
            instances
                .into_iter()
                .flat_map(|instance| {
                    snapshot
                        .owned_compatibility_evidence_at(
                            instance,
                            effective_at,
                            Self::legacy_pid_alive,
                        )
                        .into_iter()
                        .map(|evidence| evidence.project_path)
                })
                .collect::<Vec<_>>()
        };

        let mut failures = Vec::new();
        for path in project_paths {
            if let Err(error) = self.reconcile_legacy_attachment_project(path.clone()).await {
                failures.push(format!("`{}`: {error:#}", path.display()));
            }
        }
        if !failures.is_empty() {
            anyhow::bail!(
                "failed to reconcile {} legacy attachment project(s): {}",
                failures.len(),
                failures.join("; ")
            );
        }
        Ok(())
    }

    pub(super) async fn reconcile_legacy_attachment_owners_for_instances(
        &self,
        instance_ids: &HashSet<ProjectInstanceId>,
    ) -> HashSet<ProjectInstanceId> {
        if self.is_shutting_down() || instance_ids.is_empty() {
            return HashSet::new();
        }
        let project_paths = {
            let attachments = self.attachments.lock().await;
            let snapshot = attachments.snapshot();
            snapshot
                .instance_owners
                .iter()
                .filter(|(_, instance_id)| {
                    instance_ids.contains(instance_id)
                        && !self.project_verification_pending(**instance_id)
                })
                .map(|(project_path, instance_id)| (*instance_id, project_path.clone()))
                .collect::<Vec<_>>()
        };

        let mut failed_instances = HashSet::new();
        for (instance_id, path) in project_paths {
            if let Err(error) = self.reconcile_legacy_attachment_project(path.clone()).await {
                failed_instances.insert(instance_id);
                warn!(
                    "Failed to revalidate due-retry project attachment `{}`: {error:#}",
                    path.display()
                );
            }
        }
        failed_instances
    }

    pub async fn reap_and_stop_orphans(&self) {
        if let Err(error) = self.reconcile_legacy_attachment_owners().await {
            warn!("Failed to reconcile legacy project attachments: {error:#}");
        }
    }

    pub(super) async fn start_catalogued_instance(
        &self,
        instance_id: ProjectInstanceId,
        requested_path: PathBuf,
        request: CataloguedStartRequest,
    ) -> Result<()> {
        let CataloguedStartRequest {
            event_tx,
            verbose,
            manual_cli_session,
            legacy_cli_peer_pid,
            trusted_launch_path,
        } = request;
        let transition_guard = self.attachments.lock_transition().await;
        self.ensure_accepting_lifecycle_requests()?;
        let coordinator = self.availability.coordinator(instance_id).await;
        let availability_guard = coordinator.runtime.lock().await;
        let publication_guard = self.publication.lock().await;
        self.ensure_lifecycle_publication_available()?;
        let requested_path = Self::canonicalize_path(&requested_path);
        let target = match self.resolve_lifecycle_target(&requested_path).await? {
            LifecycleTargetResolution::Catalogued(target) if target.instance_id == instance_id => {
                target
            }
            LifecycleTargetResolution::Catalogued(target) => anyhow::bail!(
                "project identity changed during start: expected {instance_id}, discovered {}",
                target.instance_id
            ),
            LifecycleTargetResolution::UnregisteredPhysical {
                instance_id: discovered,
            } => anyhow::bail!(
                "project identity changed during start: expected {instance_id}, discovered unregistered physical instance {discovered}"
            ),
            LifecycleTargetResolution::UnresolvedLegacy | LifecycleTargetResolution::Ambiguous => {
                let active_path = self
                    .active_path_for_instance(instance_id)
                    .await
                    .context("catalogued project instance has no active path")?;
                match self.resolve_lifecycle_target(&active_path).await? {
                    LifecycleTargetResolution::Catalogued(target)
                        if target.instance_id == instance_id =>
                    {
                        target
                    }
                    LifecycleTargetResolution::Catalogued(target) => anyhow::bail!(
                        "catalogued project instance {instance_id} resolves to {} at its active path",
                        target.instance_id
                    ),
                    LifecycleTargetResolution::UnregisteredPhysical {
                        instance_id: discovered,
                    } => anyhow::bail!(
                        "catalogued project instance {instance_id} was replaced by unregistered physical instance {discovered} at its active path"
                    ),
                    LifecycleTargetResolution::UnresolvedLegacy
                    | LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                        "catalogued project instance {instance_id} cannot be resolved at its active path"
                    ),
                }
            }
        };
        let lifecycle_paths = Self::catalogued_lifecycle_paths(&target);
        let effective_at = self.availability.now();
        let include_deferred = !self.availability.record_exists(instance_id).await?;
        let attachment_base = self.attachments.snapshot().await;
        let mut attachment_target = attachment_base.clone();
        for path in &lifecycle_paths {
            if !(Self::attachment_path_is_owned_by_target(&attachment_base, &target, path)
                || include_deferred
                    && Self::attachment_path_can_initialize_target(&attachment_base, &target, path))
            {
                if path == &requested_path {
                    attachment_target.replace_project(path, Vec::new(), false);
                }
                continue;
            }
            let mut compatibility = attachment_target.project(path);
            if let Some(session) = manual_cli_session {
                let source = session.attachment_source();
                compatibility
                    .attachments
                    .retain(|attachment| attachment.source != source);
            }
            attachment_target.replace_project(path, compatibility.attachments, false);
        }
        let legacy_cli_demand = if manual_cli_session.is_none() {
            legacy_cli_peer_pid
                .and_then(|peer_pid| {
                    lifecycle_paths
                        .iter()
                        .filter(|path| {
                            Self::attachment_path_is_owned_by_target(
                                &attachment_base,
                                &target,
                                path,
                            ) || include_deferred
                                && Self::attachment_path_can_initialize_target(
                                    &attachment_base,
                                    &target,
                                    path,
                                )
                        })
                        .flat_map(|path| attachment_base.project(path).attachments)
                        .find_map(|attachment| match attachment.source {
                            AttachmentSource::CLI { pid } if pid == peer_pid => {
                                Some(AttachmentSource::CLI { pid })
                            }
                            AttachmentSource::Editor { .. }
                            | AttachmentSource::CLI { .. }
                            | AttachmentSource::ManualCLI(_)
                            | AttachmentSource::Runtime
                            | AttachmentSource::Pin => None,
                        })
                })
                .map(|source| availability_demand_for_attachment_source(&source))
                .transpose()?
                .flatten()
        } else {
            None
        };
        let mut batch = AvailabilityBatch::new(effective_at);
        if let Some(path) = trusted_launch_path {
            batch.push(AvailabilityBatchOperation::SetTrustedLaunchPath(Some(path)));
        }
        if let Some(session) = manual_cli_session {
            let source = session.attachment_source();
            let mut compatibility = attachment_target.project(&requested_path).attachments;
            compatibility.retain(|attachment| attachment.source != source);
            compatibility.push(Attachment {
                project_path: requested_path.clone(),
                source: source.clone(),
                created_at: effective_at,
            });
            attachment_target.replace_project(&requested_path, compatibility, false);
            attachment_target.set_instance_owner(&requested_path, instance_id);
            batch.push(AvailabilityBatchOperation::EnsureDemand(
                manual_cli_session_demand(&session)?,
            ));
            batch.push(AvailabilityBatchOperation::EnsureDemand(
                availability_demand_for_attachment_source(&source)?
                    .context("Manual CLI session must have a process-bound demand")?,
            ));
        } else if let Some(demand) = legacy_cli_demand {
            // A pre-session CLI already published its process attachment on a
            // preceding connection. Kernel peer provenance lets this streamed
            // Start renew that exact owner instead of creating an ownerless
            // four-hour Manual demand that its legacy Detach cannot release.
            batch.push(AvailabilityBatchOperation::EnsureDemand(demand));
        } else {
            batch.push(AvailabilityBatchOperation::EnsureDemand(
                DemandKey::manual_cli(),
            ));
        }
        let transaction = self
            .prepare_project_lifecycle_transaction(
                *target,
                &batch,
                attachment_base,
                attachment_target,
            )
            .await?;
        self.create_and_apply_lifecycle_transaction_locked(&publication_guard, &transaction)
            .await?;
        self.availability
            .clear_service_stop_suppressions(instance_id)
            .await;
        drop(publication_guard);
        drop(availability_guard);
        drop(transition_guard);

        if let Some(path) = self.active_path_for_instance(instance_id).await {
            self.watch_config(path).await;
        }
        self.converge_managed_instance(instance_id, event_tx, verbose, true)
            .await?;
        Ok(())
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

    fn attachment_source_strategy() -> impl Strategy<Value = AttachmentSource> {
        prop_oneof![
            Just(AttachmentSource::Pin),
            Just(AttachmentSource::Runtime),
            (1u32..=10_000).prop_map(|pid| AttachmentSource::CLI { pid }),
            (
                "[a-z]{1,6}",
                "[a-z0-9]{1,6}",
                proptest::option::of(1u32..=10_000)
            )
                .prop_map(|(name, id, pid)| AttachmentSource::Editor { name, id, pid }),
        ]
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
            prop_assert_eq!(
                resolution.catalogued_instance_id(),
                (variant == 0).then_some(instance_id)
            );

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
        fn prop_compatibility_display_section_and_target_path_ownership(
            sources in proptest::collection::vec(attachment_source_strategy(), 0..=8),
            owner_matches in any::<bool>(),
            has_owner in any::<bool>(),
            id_seed in 1u128..=32,
        ) {
            let path = PathBuf::from(format!("/tmp/compat-section-{id_seed}"));
            let attachments: Vec<Attachment> = sources
                .iter()
                .enumerate()
                .map(|(idx, source)| Attachment {
                    project_path: path.clone(),
                    source: source.clone(),
                    created_at: UNIX_EPOCH + Duration::from_secs(idx as u64 + 1),
                })
                .collect();

            let has_active_session = sources.iter().any(|s| {
                matches!(
                    s,
                    AttachmentSource::Editor { .. }
                        | AttachmentSource::CLI { .. }
                        | AttachmentSource::ManualCLI(_)
                )
            });
            let has_pin = sources.iter().any(|s| matches!(s, AttachmentSource::Pin));
            let expected_section = if has_active_session {
                ProjectSection::Active
            } else if has_pin {
                ProjectSection::AlwaysOn
            } else {
                ProjectSection::Recent
            };
            prop_assert_eq!(
                ProcessManager::compatibility_section_for_display(&attachments),
                expected_section
            );

            let instance_id = test_instance_id(id_seed);
            let other_id = test_instance_id(id_seed + 100);
            let target = CataloguedLifecycleTarget {
                instance_id,
                path: path.clone(),
                catalog_base: Registry::with_path(path.join("catalog.json")),
                catalog_target: Registry::with_path(path.join("catalog.json")),
            };
            let mut snapshot = AttachmentStoreSnapshot::default();
            if has_owner {
                snapshot.set_instance_owner(
                    &path,
                    if owner_matches { instance_id } else { other_id },
                );
            }
            prop_assert_eq!(
                ProcessManager::attachment_path_is_owned_by_target(&snapshot, &target, &path),
                has_owner && owner_matches
            );
            let paths = ProcessManager::catalogued_lifecycle_paths(&target);
            prop_assert!(paths.contains(&ProcessManager::canonicalize_path(&path)));
        }
    }
}
