use crate::catalog_publication::{
    CatalogPublicationJournal, CatalogPublicationPhase, CatalogPublicationTransaction,
    host_set_for_catalog,
};
use crate::lifecycle_transaction::{
    LifecycleJournal, LifecycleRecoveryPreflight, LifecycleTransaction, LifecycleTransactionPhase,
};
use crate::publication::PublisherAuthority;
use anyhow::{Context, Result};
use locald_core::registry::Registry;
use locald_core::{CatalogError, DomainIndex, DomainName, ProjectInstanceId, SharedDomainIndex};
use locald_hosts::HostSet;
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use tokio::sync::{Mutex, MutexGuard};
use uuid::Uuid;

#[cfg(test)]
use super::test_hooks::{HookPoint, TestHooks};

#[async_trait::async_trait]
pub trait HostSetWriter: Send + Sync + 'static {
    async fn replace_complete(&self, hosts: HostSet) -> Result<()>;
}

#[derive(Debug, thiserror::Error)]
#[error("complete hosts synchronization failed")]
pub(super) struct CompleteHostSetSyncFailure;

impl fmt::Debug for dyn HostSetWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HostSetWriter")
    }
}

#[derive(Clone, Debug)]
pub(super) struct ConcurrencyGuard {
    lock: Arc<Mutex<()>>,
}

impl ConcurrencyGuard {
    pub(super) fn new() -> Self {
        Self {
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub(super) async fn run<F, Fut>(&self, f: F) -> Result<()>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        let _guard = self.lock.lock().await;
        f().await
    }
}

struct AtomicPublicationInFlightGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for AtomicPublicationInFlightGuard {
    fn drop(&mut self) {
        self.flag.store(false, AtomicOrdering::Release);
    }
}

pub(super) struct CatalogPublicationOutcome {
    completion: Result<()>,
    published_domain_index: Option<DomainIndex>,
}

impl CatalogPublicationOutcome {
    pub(super) fn into_result(self) -> Result<()> {
        self.completion
    }

    pub(super) fn into_parts(self) -> (Result<()>, Option<DomainIndex>) {
        (self.completion, self.published_domain_index)
    }
}

pub(super) fn catalog_publication_outcome(
    completion: Result<()>,
    published_domain_index: Option<DomainIndex>,
) -> CatalogPublicationOutcome {
    CatalogPublicationOutcome {
        completion,
        published_domain_index,
    }
}

async fn load_durable_catalog_image(path: &Path) -> Result<Option<Registry>> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(source).with_context(|| {
                format!("failed to inspect durable catalog `{}`", path.display())
            });
        }
    };
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "durable catalog `{}` is not a regular file",
        path.display()
    );
    let parent = path.parent().with_context(|| {
        format!(
            "durable catalog `{}` has no parent directory",
            path.display()
        )
    })?;
    let mut paths = locald_core::CatalogPaths::for_data_dir(parent);
    paths.catalog = path.to_path_buf();
    // Recovery compares logical catalog images. Decode supported predecessor
    // schemas through the same non-publishing migration path used at startup,
    // so an interrupted upgrade does not introduce a third durable image.
    let catalog = Registry::load_from_paths_for_lifecycle_recovery(paths, false)
        .await
        .with_context(|| format!("failed to load durable catalog `{}`", path.display()))?;
    Ok(Some(catalog))
}

#[derive(Clone, Copy)]
pub(super) struct PublicationContext<'a> {
    pub(super) publisher_authority: &'a PublisherAuthority,
    pub(super) publisher_transition_lock: &'a Mutex<()>,
    #[cfg(test)]
    pub(super) test_hooks: &'a TestHooks,
}

#[derive(Clone, Debug)]
pub(super) struct PublicationStore {
    registry: Arc<Mutex<Registry>>,
    domain_index: SharedDomainIndex,
    lifecycle_publication_lock: Arc<Mutex<()>>,
    lifecycle_recovery_required: Arc<AtomicBool>,
    catalog_publication_recovery_required: Arc<AtomicBool>,
    catalog_publication_in_flight: Arc<AtomicBool>,
    hosts_sync_guard: ConcurrencyGuard,
    host_set_writer: Arc<dyn HostSetWriter>,
    lifecycle_journal: LifecycleJournal,
    catalog_publication_journal: CatalogPublicationJournal,
}

pub(super) struct PublicationGuard<'a> {
    _lock: MutexGuard<'a, ()>,
    store: &'a PublicationStore,
}

/// Narrow handle that owns lifecycle journal phase advancement and recovery
/// fencing for a single active transaction under a [`PublicationGuard`].
pub(super) struct LifecycleJournalHandle<'a> {
    store: &'a PublicationStore,
    id: Uuid,
    phase: LifecycleTransactionPhase,
    clear_fence_on_complete: bool,
}

impl LifecycleJournalHandle<'_> {
    #[must_use]
    pub(super) const fn phase(&self) -> LifecycleTransactionPhase {
        self.phase
    }

    pub(super) async fn mark_catalog_published(&mut self) -> Result<()> {
        self.store
            .lifecycle_journal
            .advance(
                self.id,
                LifecycleTransactionPhase::Prepared,
                LifecycleTransactionPhase::CatalogPublished,
            )
            .await?;
        self.phase = LifecycleTransactionPhase::CatalogPublished;
        Ok(())
    }

    pub(super) async fn mark_availability_published(&mut self) -> Result<()> {
        self.store
            .lifecycle_journal
            .advance(
                self.id,
                LifecycleTransactionPhase::CatalogPublished,
                LifecycleTransactionPhase::AvailabilityPublished,
            )
            .await?;
        self.phase = LifecycleTransactionPhase::AvailabilityPublished;
        Ok(())
    }

    pub(super) async fn finish(mut self) -> Result<()> {
        if self.phase == LifecycleTransactionPhase::AvailabilityPublished {
            self.store
                .lifecycle_journal
                .advance(
                    self.id,
                    LifecycleTransactionPhase::AvailabilityPublished,
                    LifecycleTransactionPhase::Complete,
                )
                .await?;
            self.phase = LifecycleTransactionPhase::Complete;
        }
        if self.phase == LifecycleTransactionPhase::Complete {
            self.store.lifecycle_journal.clear(self.id).await?;
        }
        if self.clear_fence_on_complete {
            self.store
                .lifecycle_recovery_required
                .store(false, AtomicOrdering::Release);
        }
        Ok(())
    }
}

impl PublicationStore {
    pub(super) fn new(
        registry: Arc<Mutex<Registry>>,
        availability_data_dir: &Path,
    ) -> Result<(Self, PublisherAuthority)> {
        let (domain_index, publisher_authority, catalog_publication_journal) = {
            let registry_snapshot = registry
                .try_lock()
                .context("project identity catalog is busy during manager initialization")?;
            (
                SharedDomainIndex::new(registry_snapshot.domain_index().clone()),
                PublisherAuthority::new(&registry_snapshot)
                    .map_err(|error| anyhow::anyhow!(error.to_string()))
                    .context("failed to initialize published endpoint authority")?,
                CatalogPublicationJournal::for_catalog_path(registry_snapshot.storage_path())
                    .context("failed to initialize catalog publication journal")?,
            )
        };
        let store = Self {
            registry,
            domain_index,
            lifecycle_publication_lock: Arc::new(Mutex::new(())),
            lifecycle_recovery_required: Arc::new(AtomicBool::new(false)),
            catalog_publication_recovery_required: Arc::new(AtomicBool::new(false)),
            catalog_publication_in_flight: Arc::new(AtomicBool::new(false)),
            hosts_sync_guard: ConcurrencyGuard::new(),
            host_set_writer: crate::host_capabilities::standard_host_set_writer(),
            lifecycle_journal: LifecycleJournal::at(availability_data_dir),
            catalog_publication_journal,
        };
        Ok((store, publisher_authority))
    }

    pub(super) async fn lock(&self) -> PublicationGuard<'_> {
        PublicationGuard {
            _lock: self.lifecycle_publication_lock.lock().await,
            store: self,
        }
    }

    #[must_use]
    pub(super) fn registry(&self) -> &Arc<Mutex<Registry>> {
        &self.registry
    }

    #[must_use]
    pub(super) fn domain_index(&self) -> &SharedDomainIndex {
        &self.domain_index
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn lifecycle_journal(&self) -> &LifecycleJournal {
        &self.lifecycle_journal
    }

    pub(super) async fn preflight_lifecycle_journal(&self) -> Result<LifecycleRecoveryPreflight> {
        self.lifecycle_journal.preflight().await.map_err(Into::into)
    }

    /// Capture an owned snapshot of the current authoritative catalog for
    /// optimistic preparation outside the publication lock.
    pub(super) async fn snapshot_catalog(&self) -> Registry {
        self.registry.lock().await.clone()
    }

    /// Run a startup/recovery scope with `lifecycle_recovery_required` fenced
    /// to `true` for the duration of `op`, clearing it only when `op` succeeds.
    pub(super) async fn with_lifecycle_recovery_fence<F, Fut>(&self, op: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        self.lifecycle_recovery_required
            .store(true, AtomicOrdering::Release);
        let result = op().await;
        self.lifecycle_recovery_required
            .store(result.is_err(), AtomicOrdering::Release);
        result
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn catalog_publication_journal(&self) -> &CatalogPublicationJournal {
        &self.catalog_publication_journal
    }

    #[cfg(test)]
    pub(super) fn set_host_set_writer(&mut self, writer: Arc<dyn HostSetWriter>) {
        self.host_set_writer = writer;
    }

    pub(super) fn use_sandbox_host_set_writer(&mut self) {
        self.host_set_writer = crate::host_capabilities::sandbox_host_set_writer();
    }

    #[must_use]
    pub(super) fn hosts_domains(&self) -> Vec<String> {
        self.hosts_domain_names()
            .into_iter()
            .map(|domain| domain.to_string())
            .collect()
    }

    #[must_use]
    fn hosts_domain_names(&self) -> Vec<DomainName> {
        self.domain_index.snapshot().platform_hosts_domain_names()
    }

    pub(super) fn ensure_lifecycle_publication_available(&self) -> Result<()> {
        anyhow::ensure!(
            !self
                .lifecycle_recovery_required
                .load(AtomicOrdering::Acquire),
            "lifecycle state requires daemon restart so the active transaction can be recovered before more lifecycle changes"
        );
        anyhow::ensure!(
            !self
                .catalog_publication_recovery_required
                .load(AtomicOrdering::Acquire),
            "catalog and domain state require daemon restart so the active publication can be recovered before more lifecycle changes"
        );
        Ok(())
    }

    pub(super) fn ensure_publisher_lifecycle_available(&self) -> Result<()> {
        let healthy_publication_in_flight = self
            .catalog_publication_in_flight
            .load(AtomicOrdering::Acquire);
        let lifecycle_recovery_required = self
            .lifecycle_recovery_required
            .load(AtomicOrdering::Acquire);
        anyhow::ensure!(
            !lifecycle_recovery_required || healthy_publication_in_flight,
            "lifecycle state requires daemon restart before publisher operations"
        );
        let catalog_recovery_required = self
            .catalog_publication_recovery_required
            .load(AtomicOrdering::Acquire);
        anyhow::ensure!(
            !catalog_recovery_required || healthy_publication_in_flight,
            "catalog publication requires daemon restart before publisher operations"
        );
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn set_lifecycle_recovery_required(&self, required: bool) {
        self.lifecycle_recovery_required
            .store(required, AtomicOrdering::Release);
    }

    pub(super) async fn sync_hosts(&self) -> Result<()> {
        let store = self.clone();
        let writer = self.host_set_writer.clone();

        locald_utils::startup::measure_async(
            "hosts.sync",
            self.hosts_sync_guard.run(move || {
                let store = store.clone();
                let writer = writer.clone();
                async move {
                    let hosts = locald_utils::startup::measure("hosts.projection", || {
                        HostSet::try_from_strings(store.hosts_domains())
                            .context("authoritative domain index produced an invalid hosts set")
                    })?;
                    locald_utils::startup::measure_async(
                        "hosts.writer",
                        writer.replace_complete(hosts),
                    )
                    .await
                }
            }),
        )
        .await
    }

    pub(super) async fn recover_catalog_publication(
        &self,
        publisher_authority: &PublisherAuthority,
    ) -> Result<()> {
        self.catalog_publication_recovery_required
            .store(true, AtomicOrdering::Release);
        let guard = self.lock().await;
        let mut result = guard.recover_catalog_publication_locked().await;
        drop(guard);
        if result.is_ok() {
            let catalog = self.registry.lock().await.clone();
            result = publisher_authority
                .reconcile_catalog(&catalog)
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))
                .context("failed to recover published endpoint authority");
        }
        self.catalog_publication_recovery_required
            .store(result.is_err(), AtomicOrdering::Release);
        if result.is_err() {
            self.domain_index.store(DomainIndex::default());
        }
        result
    }

    #[cfg(test)]
    pub(super) fn is_lifecycle_recovery_required(&self) -> bool {
        self.lifecycle_recovery_required
            .load(AtomicOrdering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn set_lifecycle_recovery_required_for_test(&self, required: bool) {
        self.lifecycle_recovery_required
            .store(required, AtomicOrdering::Release);
    }

    #[cfg(test)]
    pub(super) fn is_catalog_publication_recovery_required(&self) -> bool {
        self.catalog_publication_recovery_required
            .load(AtomicOrdering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn is_catalog_publication_in_flight(&self) -> bool {
        self.catalog_publication_in_flight
            .load(AtomicOrdering::Acquire)
    }
}

impl PublicationGuard<'_> {
    /// Return `true` when the authoritative catalog still equals `expected`
    /// under this publication lock.
    pub(super) async fn catalog_matches(&self, expected: &Registry) -> bool {
        *self.store.registry.lock().await == *expected
    }

    /// Return the authoritative catalog snapshot under this publication lock
    /// after verifying that its instance membership matches `expected_instances`
    /// and every catalog path is covered by `covered_paths`.
    pub(super) async fn revalidate_catalog_coverage(
        &self,
        expected_instances: &[ProjectInstanceId],
        covered_paths: &BTreeSet<PathBuf>,
        catalog_paths: fn(&Registry) -> HashSet<PathBuf>,
    ) -> Result<Registry> {
        let current = self.store.registry.lock().await.clone();
        anyhow::ensure!(
            current
                .instances
                .keys()
                .copied()
                .eq(expected_instances.iter().copied()),
            "project catalog changed while cleanup was waiting for lifecycle ownership; retry cleanup"
        );
        anyhow::ensure!(
            catalog_paths(&current)
                .into_iter()
                .all(|path| covered_paths.contains(&path)),
            "project paths changed while cleanup was waiting for lifecycle ownership; retry cleanup"
        );
        Ok(current)
    }

    /// Create a durable lifecycle transaction journal entry and arm the
    /// recovery fence before returning a handle that owns phase advancement.
    pub(super) async fn begin_lifecycle_transaction<'a>(
        &'a self,
        transaction: &LifecycleTransaction,
    ) -> Result<LifecycleJournalHandle<'a>> {
        self.store
            .lifecycle_recovery_required
            .store(true, AtomicOrdering::Release);
        self.store.lifecycle_journal.create(transaction).await?;
        Ok(LifecycleJournalHandle {
            store: self.store,
            id: transaction.id(),
            phase: transaction.phase(),
            clear_fence_on_complete: true,
        })
    }

    /// Attach a phase-advancement handle to an already-journaled transaction
    /// during startup recovery replay (caller owns the outer recovery fence).
    pub(super) fn resume_lifecycle_transaction<'a>(
        &'a self,
        transaction: &LifecycleTransaction,
    ) -> LifecycleJournalHandle<'a> {
        LifecycleJournalHandle {
            store: self.store,
            id: transaction.id(),
            phase: transaction.phase(),
            clear_fence_on_complete: false,
        }
    }

    pub(super) async fn publish_catalog_transition(
        &self,
        catalog_base: Registry,
        catalog_target: Registry,
        ctx: PublicationContext<'_>,
    ) -> CatalogPublicationOutcome {
        let mut published_domain_index = None;
        let completion: Result<()> = async {
            self.store
                .catalog_publication_in_flight
                .compare_exchange(
                    false,
                    true,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                )
                .map_err(|_| anyhow::anyhow!("another catalog publication is already in flight"))?;
            let _in_flight_guard = AtomicPublicationInFlightGuard {
                flag: Arc::clone(&self.store.catalog_publication_in_flight),
            };
            let previous_hosts = host_set_for_catalog(&catalog_base)
                .context("failed to derive the previous complete hosts projection")?;
            let candidate_hosts = host_set_for_catalog(&catalog_target)
                .context("failed to derive the candidate complete hosts projection")?;
            let transaction = CatalogPublicationTransaction::new(
                catalog_base.clone(),
                catalog_target.clone(),
                &previous_hosts,
                &candidate_hosts,
            )?;
            let generation = transaction.target_generation();
            let catalog_path = transaction.catalog_path().to_path_buf();

            // The lifecycle publication mutex serializes catalog candidates. The
            // hosts guard additionally keeps explicit repair calls from observing
            // or publishing a mixed generation while this transaction is active.
            let _hosts_guard = self.store.hosts_sync_guard.lock.lock().await;
            let current = self.store.registry.lock().await.clone();
            anyhow::ensure!(
                current == catalog_base || current == catalog_target,
                "catalog publication generation {generation} no longer matches its exact base or target"
            );

            // An outer lifecycle journal can crash after this complete publication
            // clears but before it advances its own phase. Its replay is already at
            // the target, so only the complete HostSet and live projection need to
            // be reaffirmed.
            let durable_catalog = load_durable_catalog_image(&catalog_path).await;
            if current == catalog_target {
                match durable_catalog {
                    Ok(Some(durable)) if durable == catalog_target => {
                        self.store
                            .host_set_writer
                            .replace_complete(candidate_hosts)
                            .await
                            .context("failed to reaffirm the target complete hosts projection")?;
                        let _publisher_transition = ctx.publisher_transition_lock.lock().await;
                        self.store
                            .catalog_publication_in_flight
                            .store(false, AtomicOrdering::Release);
                        ctx.publisher_authority
                            .reconcile_catalog(&catalog_target)
                            .await
                            .map_err(|error| anyhow::anyhow!(error.to_string()))
                            .context("failed to reaffirm published endpoint authority")?;
                        self.store
                            .domain_index
                            .store(catalog_target.domain_index().clone());
                        published_domain_index = Some(catalog_target.domain_index().clone());
                        return Ok(());
                    }
                    Ok(None) if catalog_base == catalog_target => {
                        // Cold-v1 recovery still needs the normal journaled path to
                        // materialize its first durable catalog image.
                    }
                    Ok(None) => {
                        let failure = anyhow::anyhow!(
                            "catalog publication generation {generation} has its target only in memory; restart locald to recover the missing durable catalog"
                        );
                        return Err(self
                            .preserve_prepared_catalog_publication_failure(&transaction, failure)
                            .await);
                    }
                    Ok(Some(_)) => {
                        let failure = anyhow::anyhow!(
                            "catalog publication generation {generation} has its target only in memory because the durable catalog does not match its exact target"
                        );
                        return Err(self
                            .preserve_prepared_catalog_publication_failure(&transaction, failure)
                            .await);
                    }
                    Err(error) => {
                        let failure = error.context(format!(
                            "catalog publication generation {generation} cannot verify its durable target"
                        ));
                        return Err(self
                            .preserve_prepared_catalog_publication_failure(&transaction, failure)
                            .await);
                    }
                }
            } else {
                match durable_catalog {
                    Ok(None) => {
                        // A prepared outer lifecycle migration can own the first
                        // publication of a catalog that has no predecessor file.
                    }
                    Ok(Some(durable)) if durable == catalog_base => {}
                    Ok(Some(_)) => {
                        let failure = anyhow::anyhow!(
                            "catalog publication generation {generation} cannot begin because the durable catalog does not match its exact base"
                        );
                        return Err(self
                            .preserve_prepared_catalog_publication_failure(&transaction, failure)
                            .await);
                    }
                    Err(error) => {
                        let failure = error.context(format!(
                            "catalog publication generation {generation} cannot verify its durable base"
                        ));
                        return Err(self
                            .preserve_prepared_catalog_publication_failure(&transaction, failure)
                            .await);
                    }
                }
            }

            self.store
                .catalog_publication_recovery_required
                .store(true, AtomicOrdering::Release);
            self.store
                .catalog_publication_journal
                .create(&transaction)
                .await
                .context("failed to prepare catalog publication recovery authority")?;

            if let Err(candidate_error) = self
                .store
                .host_set_writer
                .replace_complete(candidate_hosts)
                .await
            {
                let failure = candidate_error
                    .context(CompleteHostSetSyncFailure)
                    .context("failed to apply the candidate complete hosts projection");
                return Err(self
                    .fail_catalog_publication_before_state_commit(&transaction, failure)
                    .await);
            }

            if let Err(error) = self
                .store
                .catalog_publication_journal
                .advance(
                    generation,
                    CatalogPublicationPhase::Prepared,
                    CatalogPublicationPhase::HostsApplied,
                    &catalog_path,
                )
                .await
            {
                let failure = anyhow::Error::new(error)
                    .context("failed to record the applied complete hosts projection");
                return Err(self
                    .fail_catalog_publication_before_state_commit(&transaction, failure)
                    .await);
            }

            if *self.store.registry.lock().await != catalog_base {
                let failure = anyhow::anyhow!(
                    "catalog publication generation {generation} base changed before state commit"
                );
                return Err(self
                    .fail_catalog_publication_before_state_commit(&transaction, failure)
                    .await);
            }

            // Active lease operations continue against the prior authority while
            // hosts convergence is blocked. Serialize only the catalog commit,
            // exact durable verification, and authority reconciliation boundary.
            let publisher_transition = ctx.publisher_transition_lock.lock().await;
            self.store
                .catalog_publication_in_flight
                .store(false, AtomicOrdering::Release);
            let publication = {
                let mut registry = self.store.registry.lock().await;
                let publication = registry.commit_candidate(catalog_target.clone()).await;
                if publication.is_ok()
                    || matches!(&publication, Err(CatalogError::PublishedNotDurable { .. }))
                {
                    self.store
                        .domain_index
                        .store(registry.domain_index().clone());
                }
                publication
            };
            match publication {
                Ok(()) | Err(CatalogError::PublishedNotDurable { .. }) => {}
                Err(error) => {
                    let failure = anyhow::Error::new(error)
                        .context("failed to publish the candidate catalog and domain projection");
                    return Err(self
                        .fail_catalog_publication_before_state_commit(&transaction, failure)
                        .await);
                }
            }

            #[cfg(test)]
            ctx.test_hooks.wait_at(HookPoint::CatalogVerification).await;

            if let Err(error) = self
                .require_exact_durable_catalog(&catalog_target, "committed target")
                .await
            {
                self.store.domain_index.store(DomainIndex::default());
                return Err(error.context(format!(
                    "catalog publication generation {generation} cannot confirm its committed target; project routing is disabled until restart"
                )));
            }

            ctx.publisher_authority
                .reconcile_catalog(&catalog_target)
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))
                .context("failed to publish the committed endpoint authority")?;

            // From this point onward the durable target has been verified. Keep
            // that explicit authority even if advancing or clearing the recovery
            // journal reports a later error.
            published_domain_index = Some(catalog_target.domain_index().clone());

            self.store
                .catalog_publication_journal
                .advance(
                    generation,
                    CatalogPublicationPhase::HostsApplied,
                    CatalogPublicationPhase::StateCommitted,
                    &catalog_path,
                )
                .await
                .context("failed to record the committed catalog and domain projection")?;
            self.store
                .catalog_publication_journal
                .clear(generation, &catalog_path)
                .await
                .context("failed to clear the committed catalog publication")?;
            self.store
                .catalog_publication_recovery_required
                .store(false, AtomicOrdering::Release);
            drop(publisher_transition);
            Ok(())
        }
        .await;
        CatalogPublicationOutcome {
            completion,
            published_domain_index,
        }
    }

    async fn preserve_prepared_catalog_publication_failure(
        &self,
        transaction: &CatalogPublicationTransaction,
        failure: anyhow::Error,
    ) -> anyhow::Error {
        self.store
            .catalog_publication_recovery_required
            .store(true, AtomicOrdering::Release);
        self.store.domain_index.store(DomainIndex::default());
        match self
            .store
            .catalog_publication_journal
            .create(transaction)
            .await
        {
            Ok(()) => failure,
            Err(journal_error) => anyhow::anyhow!(
                "{failure:#}; failed to preserve prepared catalog publication recovery authority: {journal_error}"
            ),
        }
    }

    async fn require_exact_durable_catalog(&self, expected: &Registry, role: &str) -> Result<()> {
        let path = expected.storage_path();
        let durable = load_durable_catalog_image(path)
            .await
            .with_context(|| format!("failed to verify the {role} durable catalog image"))?;
        let durable = durable.with_context(|| {
            format!("the {role} durable catalog `{}` is missing", path.display())
        })?;
        anyhow::ensure!(
            durable == *expected,
            "the {role} durable catalog `{}` does not match its exact journal image",
            path.display()
        );
        Ok(())
    }

    async fn restore_missing_or_require_exact_durable_catalog(
        &self,
        expected: &Registry,
        role: &str,
    ) -> Result<()> {
        let path = expected.storage_path();
        match load_durable_catalog_image(path)
            .await
            .with_context(|| format!("failed to inspect the {role} durable catalog image"))?
        {
            Some(durable) => {
                anyhow::ensure!(
                    durable == *expected,
                    "the {role} durable catalog `{}` does not match its exact journal image",
                    path.display()
                );
            }
            None => {
                let publication = {
                    let mut registry = self.store.registry.lock().await;
                    anyhow::ensure!(
                        *registry == *expected,
                        "the in-memory catalog changed before restoring the missing {role} image"
                    );
                    registry.commit_candidate(expected.clone()).await
                };
                match publication {
                    Ok(()) | Err(CatalogError::PublishedNotDurable { .. }) => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("failed to restore the missing {role} image")
                        });
                    }
                }
                self.require_exact_durable_catalog(expected, role).await?;
            }
        }
        Ok(())
    }

    async fn fail_catalog_publication_before_state_commit(
        &self,
        transaction: &CatalogPublicationTransaction,
        failure: anyhow::Error,
    ) -> anyhow::Error {
        match self
            .restore_previous_hosts_and_abort_catalog_publication(transaction)
            .await
        {
            Ok(()) => failure,
            Err(abort_error) => {
                // The durable journal remains startup authority, but the
                // running daemon must not keep serving either generation when
                // it cannot complete that authority's chosen rollback.
                self.store.domain_index.store(DomainIndex::default());
                let failure_summary = failure.to_string();
                failure.context(format!(
                    "{failure_summary}; failed to durably abort and restore the pre-catalog publication; project routing is disabled until restart: {abort_error:#}"
                ))
            }
        }
    }

    async fn restore_previous_hosts_and_abort_catalog_publication(
        &self,
        transaction: &CatalogPublicationTransaction,
    ) -> Result<()> {
        let generation = transaction.target_generation();
        let catalog_path = transaction.catalog_path();
        anyhow::ensure!(
            *self.store.registry.lock().await == *transaction.catalog_base(),
            "catalog publication generation {generation} cannot restore previous hosts because the catalog is no longer its exact base"
        );
        let current = match self
            .store
            .catalog_publication_journal
            .load(catalog_path)
            .await
        {
            Ok(Some(current)) => current,
            Ok(None) => anyhow::bail!("catalog publication disappeared while aborting"),
            Err(load_error) => {
                // Invalid evidence cannot direct a future roll-forward; keep
                // it byte-for-byte for diagnosis while restoring the visible
                // host projection to the still-authoritative catalog base.
                self.store
                    .host_set_writer
                    .replace_complete(transaction.previous_hosts()?)
                    .await
                    .context("failed to restore previous hosts after invalid abort authority")?;
                return Err(load_error)
                    .context("failed to load the catalog publication while aborting");
            }
        };
        anyhow::ensure!(
            current.target_generation() == generation,
            "catalog publication generation {generation} was replaced by {} while aborting",
            current.target_generation()
        );
        let expected = match current.phase() {
            CatalogPublicationPhase::Prepared => CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::HostsApplied => CatalogPublicationPhase::HostsApplied,
            // Rewriting the same terminal image re-establishes durability
            // before any host rollback side effect.
            CatalogPublicationPhase::Aborted => CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::StateCommitted => {
                anyhow::bail!(
                    "catalog publication generation {generation} reached state_committed before its pre-catalog failure could be aborted"
                );
            }
        };
        if let Err(first_error) = self
            .store
            .catalog_publication_journal
            .advance(
                generation,
                expected,
                CatalogPublicationPhase::Aborted,
                catalog_path,
            )
            .await
        {
            self.store
                .catalog_publication_journal
                .advance(
                    generation,
                    expected,
                    CatalogPublicationPhase::Aborted,
                    catalog_path,
                )
                .await
                .with_context(|| {
                    format!(
                        "failed twice to record the aborted catalog publication; first failure: {first_error}"
                    )
                })?;
        }
        self.store
            .host_set_writer
            .replace_complete(transaction.previous_hosts()?)
            .await
            .context("failed to restore the previous complete hosts projection")?;
        self.restore_missing_or_require_exact_durable_catalog(
            transaction.catalog_base(),
            "aborted base",
        )
        .await?;
        self.store
            .catalog_publication_journal
            .clear(generation, catalog_path)
            .await
            .context("failed to clear the aborted catalog publication")?;
        self.store
            .catalog_publication_recovery_required
            .store(false, AtomicOrdering::Release);
        Ok(())
    }

    async fn recover_catalog_publication_locked(&self) -> Result<()> {
        let _hosts_guard = self.store.hosts_sync_guard.lock.lock().await;
        let catalog_path = self
            .store
            .registry
            .lock()
            .await
            .storage_path()
            .to_path_buf();
        let Some(transaction) = self
            .store
            .catalog_publication_journal
            .load(&catalog_path)
            .await
            .context("failed to load catalog publication recovery authority")?
        else {
            return Ok(());
        };
        let generation = transaction.target_generation();
        let current = self.store.registry.lock().await.clone();

        match transaction.phase() {
            CatalogPublicationPhase::Prepared | CatalogPublicationPhase::Aborted => {
                anyhow::ensure!(
                    current == *transaction.catalog_base(),
                    "catalog publication generation {generation} must recover its previous hosts from the exact base catalog"
                );
                if transaction.phase() == CatalogPublicationPhase::Prepared {
                    self.store
                        .catalog_publication_journal
                        .advance(
                            generation,
                            CatalogPublicationPhase::Prepared,
                            CatalogPublicationPhase::Aborted,
                            &catalog_path,
                        )
                        .await
                        .context("failed to record recovered catalog publication rollback")?;
                }
                self.store
                    .host_set_writer
                    .replace_complete(transaction.previous_hosts()?)
                    .await
                    .context("failed to restore the previous complete hosts projection")?;
                self.restore_missing_or_require_exact_durable_catalog(
                    transaction.catalog_base(),
                    "recovered base",
                )
                .await?;
                self.store
                    .domain_index
                    .store(transaction.catalog_base().domain_index().clone());
                self.store
                    .catalog_publication_journal
                    .clear(generation, &catalog_path)
                    .await
                    .context("failed to clear recovered catalog publication rollback")?;
            }
            CatalogPublicationPhase::HostsApplied => {
                anyhow::ensure!(
                    current == *transaction.catalog_base()
                        || current == *transaction.catalog_target(),
                    "catalog publication generation {generation} no longer matches its exact base or target"
                );
                if current == *transaction.catalog_base() {
                    let publication = {
                        let mut registry = self.store.registry.lock().await;
                        let publication = registry
                            .commit_candidate(transaction.catalog_target().clone())
                            .await;
                        if publication.is_ok()
                            || matches!(&publication, Err(CatalogError::PublishedNotDurable { .. }))
                        {
                            self.store
                                .domain_index
                                .store(registry.domain_index().clone());
                        }
                        publication
                    };
                    match publication {
                        Ok(()) | Err(CatalogError::PublishedNotDurable { .. }) => {}
                        Err(error) => {
                            return Err(error).context(
                                "failed to roll the prepared catalog and domain projection forward",
                            );
                        }
                    }
                } else {
                    self.store
                        .domain_index
                        .store(transaction.catalog_target().domain_index().clone());
                }
                self.restore_missing_or_require_exact_durable_catalog(
                    transaction.catalog_target(),
                    "recovered target",
                )
                .await?;
                self.store
                    .catalog_publication_journal
                    .advance(
                        generation,
                        CatalogPublicationPhase::HostsApplied,
                        CatalogPublicationPhase::StateCommitted,
                        &catalog_path,
                    )
                    .await
                    .context("failed to record recovered catalog state commit")?;
                self.store
                    .host_set_writer
                    .replace_complete(transaction.candidate_hosts()?)
                    .await
                    .context("failed to reaffirm the candidate complete hosts projection")?;
                self.store
                    .catalog_publication_journal
                    .clear(generation, &catalog_path)
                    .await
                    .context("failed to clear recovered catalog publication")?;
            }
            CatalogPublicationPhase::StateCommitted => {
                anyhow::ensure!(
                    current == *transaction.catalog_target(),
                    "catalog publication generation {generation} is committed, but its exact target catalog is not authoritative"
                );
                self.require_exact_durable_catalog(
                    transaction.catalog_target(),
                    "committed recovery target",
                )
                .await?;
                self.store
                    .domain_index
                    .store(transaction.catalog_target().domain_index().clone());
                self.store
                    .host_set_writer
                    .replace_complete(transaction.candidate_hosts()?)
                    .await
                    .context("failed to reaffirm the committed complete hosts projection")?;
                self.store
                    .catalog_publication_journal
                    .clear(generation, &catalog_path)
                    .await
                    .context("failed to clear recovered committed catalog publication")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use locald_core::{DomainClaim, ProjectDiscovery};
    use proptest::prelude::*;
    use std::sync::Mutex as StdMutex;
    use tempfile::tempdir;

    #[derive(Clone, Debug)]
    struct ScriptedHostWriter {
        applied: Arc<StdMutex<HostSet>>,
        fail_next: Arc<AtomicBool>,
    }

    impl ScriptedHostWriter {
        fn new() -> Self {
            Self {
                applied: Arc::new(StdMutex::new(HostSet::default())),
                fail_next: Arc::new(AtomicBool::new(false)),
            }
        }

        fn snapshot(&self) -> HostSet {
            self.applied.lock().expect("scripted host set lock").clone()
        }
    }

    #[async_trait::async_trait]
    impl HostSetWriter for ScriptedHostWriter {
        async fn replace_complete(&self, hosts: HostSet) -> Result<()> {
            if self.fail_next.swap(false, AtomicOrdering::AcqRel) {
                anyhow::bail!("injected hosts sync failure");
            }
            *self.applied.lock().expect("scripted host set lock") = hosts;
            Ok(())
        }
    }

    #[derive(Clone, Debug)]
    enum PublicationOp {
        CommitSuccess { project_idx: usize },
        CommitHostFailure { project_idx: usize },
        RecoverAtPrepared { project_idx: usize },
        RecoverAtHostsApplied { project_idx: usize },
        RecoverAtAborted { project_idx: usize },
    }

    fn publication_op_strategy() -> impl Strategy<Value = PublicationOp> {
        prop_oneof![
            3 => (0usize..4).prop_map(|project_idx| PublicationOp::CommitSuccess { project_idx }),
            2 => (0usize..4).prop_map(|project_idx| PublicationOp::CommitHostFailure { project_idx }),
            1 => (0usize..4).prop_map(|project_idx| PublicationOp::RecoverAtPrepared { project_idx }),
            1 => (0usize..4).prop_map(|project_idx| PublicationOp::RecoverAtHostsApplied { project_idx }),
            1 => (0usize..4).prop_map(|project_idx| PublicationOp::RecoverAtAborted { project_idx }),
        ]
    }

    fn make_candidate_catalog(
        base: &Registry,
        project_root: &Path,
        project_idx: usize,
        generation_seq: usize,
    ) -> Registry {
        let mut candidate = base.clone();
        let dir = project_root.join(format!("proj-{project_idx}"));
        let domain = format!("p{project_idx}-g{generation_seq}.localhost");
        let name = format!("proj-{project_idx}");
        let id = match candidate.project_instance_for_path(&dir) {
            Some(id) => id,
            None => candidate
                .register_project(
                    ProjectDiscovery::NonGit { project_root: dir },
                    Some(name.clone()),
                )
                .expect("register project in candidate"),
        };
        candidate
            .replace_domain_claims(
                id,
                [DomainClaim::service(
                    domain.parse().expect("parse domain"),
                    id,
                    format!("{name}:web"),
                )],
            )
            .expect("record domain claim");
        candidate
    }

    proptest! {
        #[test]
        fn prop_publication_availability_gates_fail_closed(
            lifecycle_recovery_required in any::<bool>(),
            catalog_recovery_required in any::<bool>(),
            catalog_in_flight in any::<bool>(),
        ) {
            let dir = tempdir().expect("create gate prop dir");
            let registry = Registry::with_path(dir.path().join("catalog.json"));
            let registry = Arc::new(Mutex::new(registry));
            let (store, _) = PublicationStore::new(registry, dir.path())
                .expect("init publication store");

            store.set_lifecycle_recovery_required(lifecycle_recovery_required);
            store
                .catalog_publication_recovery_required
                .store(catalog_recovery_required, AtomicOrdering::Release);
            store
                .catalog_publication_in_flight
                .store(catalog_in_flight, AtomicOrdering::Release);

            let expected_lifecycle_ok = !lifecycle_recovery_required && !catalog_recovery_required;
            prop_assert_eq!(
                store.ensure_lifecycle_publication_available().is_ok(),
                expected_lifecycle_ok
            );

            let expected_publisher_ok = catalog_in_flight
                || (!lifecycle_recovery_required && !catalog_recovery_required);
            prop_assert_eq!(
                store.ensure_publisher_lifecycle_available().is_ok(),
                expected_publisher_ok
            );
        }
    }

    #[test]
    fn prop_catalog_publication_and_recovery_state_machine() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        proptest!(ProptestConfig::with_cases(32), |(ops in prop::collection::vec(publication_op_strategy(), 1..20))| {
            rt.block_on(async {
                let dir = tempdir().expect("create pub prop dir");
                let root = std::fs::canonicalize(dir.path()).expect("canonical pub dir");
                for i in 0..4 {
                    std::fs::create_dir_all(root.join(format!("proj-{i}"))).unwrap();
                }
                let catalog_path = root.join("catalog.json");
                let registry = Registry::with_path(catalog_path.clone());
                registry
                    .save()
                    .await
                    .expect("write initial clean durable catalog");
                let shared_registry = Arc::new(Mutex::new(registry));
                let (mut store, publisher_authority) =
                    PublicationStore::new(Arc::clone(&shared_registry), &root)
                        .expect("init publication store");
                let writer = ScriptedHostWriter::new();
                store.set_host_set_writer(Arc::new(writer.clone()));
                let publisher_transition_lock = Mutex::new(());
                let test_hooks = TestHooks::new();

                for (seq, op) in ops.into_iter().enumerate() {
                    let ctx = PublicationContext {
                        publisher_authority: &publisher_authority,
                        publisher_transition_lock: &publisher_transition_lock,
                        test_hooks: &test_hooks,
                    };
                    let base = shared_registry.lock().await.clone();
                    match op {
                        PublicationOp::CommitSuccess { project_idx } => {
                            let target = make_candidate_catalog(&base, &root, project_idx, seq);
                            let expected_hosts = host_set_for_catalog(&target).unwrap();
                            let guard = store.lock().await;
                            guard
                                .publish_catalog_transition(base, target.clone(), ctx)
                                .await
                                .into_result()
                                .expect("commit catalog transition");
                            drop(guard);
                            prop_assert_eq!(shared_registry.lock().await.clone(), target.clone());
                            let domain_snapshot = store.domain_index().snapshot();
                            prop_assert_eq!(domain_snapshot.as_ref(), target.domain_index());
                            prop_assert_eq!(writer.snapshot(), expected_hosts);
                            prop_assert!(!store.is_catalog_publication_recovery_required());
                        }
                        PublicationOp::CommitHostFailure { project_idx } => {
                            let target = make_candidate_catalog(&base, &root, project_idx, seq);
                            let previous_hosts = host_set_for_catalog(&base).unwrap();
                            writer.fail_next.store(true, AtomicOrdering::Release);
                            let guard = store.lock().await;
                            let err = guard
                                .publish_catalog_transition(base.clone(), target, ctx)
                                .await
                                .into_result()
                                .expect_err("host failure aborts transition");
                            drop(guard);
                            let err_msg = format!("{err:#}");
                            prop_assert!(
                                err.downcast_ref::<CompleteHostSetSyncFailure>().is_some()
                                    || err_msg.contains("complete hosts")
                            );
                            prop_assert_eq!(shared_registry.lock().await.clone(), base.clone());
                            let domain_snapshot = store.domain_index().snapshot();
                            prop_assert_eq!(domain_snapshot.as_ref(), base.domain_index());
                            prop_assert_eq!(writer.snapshot(), previous_hosts);
                            prop_assert!(!store.is_catalog_publication_recovery_required());
                        }
                        PublicationOp::RecoverAtPrepared { project_idx } => {
                            let target = make_candidate_catalog(&base, &root, project_idx, seq);
                            let prev_hosts = host_set_for_catalog(&base).unwrap();
                            let cand_hosts = host_set_for_catalog(&target).unwrap();
                            let txn = CatalogPublicationTransaction::new(
                                base.clone(),
                                target,
                                &prev_hosts,
                                &cand_hosts,
                            )
                            .unwrap();
                            store.catalog_publication_journal().create(&txn).await.unwrap();
                            store.recover_catalog_publication(&publisher_authority).await.unwrap();
                            prop_assert_eq!(shared_registry.lock().await.clone(), base.clone());
                            prop_assert_eq!(writer.snapshot(), prev_hosts);
                            prop_assert!(!store.is_catalog_publication_recovery_required());
                        }
                        PublicationOp::RecoverAtHostsApplied { project_idx } => {
                            let target = make_candidate_catalog(&base, &root, project_idx, seq);
                            let prev_hosts = host_set_for_catalog(&base).unwrap();
                            let cand_hosts = host_set_for_catalog(&target).unwrap();
                            let txn = CatalogPublicationTransaction::new(
                                base,
                                target.clone(),
                                &prev_hosts,
                                &cand_hosts,
                            )
                            .unwrap();
                            let generation = txn.target_generation();
                            store.catalog_publication_journal().create(&txn).await.unwrap();
                            store
                                .catalog_publication_journal()
                                .advance(
                                    generation,
                                    CatalogPublicationPhase::Prepared,
                                    CatalogPublicationPhase::HostsApplied,
                                    &catalog_path,
                                )
                                .await
                                .unwrap();
                            store.recover_catalog_publication(&publisher_authority).await.unwrap();
                            prop_assert_eq!(shared_registry.lock().await.clone(), target.clone());
                            let domain_snapshot = store.domain_index().snapshot();
                            prop_assert_eq!(domain_snapshot.as_ref(), target.domain_index());
                            prop_assert_eq!(writer.snapshot(), cand_hosts);
                            prop_assert!(!store.is_catalog_publication_recovery_required());
                        }
                        PublicationOp::RecoverAtAborted { project_idx } => {
                            let target = make_candidate_catalog(&base, &root, project_idx, seq);
                            let prev_hosts = host_set_for_catalog(&base).unwrap();
                            let cand_hosts = host_set_for_catalog(&target).unwrap();
                            let txn = CatalogPublicationTransaction::new(
                                base.clone(),
                                target,
                                &prev_hosts,
                                &cand_hosts,
                            )
                            .unwrap();
                            let generation = txn.target_generation();
                            store.catalog_publication_journal().create(&txn).await.unwrap();
                            store
                                .catalog_publication_journal()
                                .advance(
                                    generation,
                                    CatalogPublicationPhase::Prepared,
                                    CatalogPublicationPhase::Aborted,
                                    &catalog_path,
                                )
                                .await
                                .unwrap();
                            store.recover_catalog_publication(&publisher_authority).await.unwrap();
                            prop_assert_eq!(shared_registry.lock().await.clone(), base.clone());
                            prop_assert_eq!(writer.snapshot(), prev_hosts);
                            prop_assert!(!store.is_catalog_publication_recovery_required());
                        }
                    }
                    prop_assert!(
                        store
                            .catalog_publication_journal()
                            .load(&catalog_path)
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
                Ok(())
            })?;
        });
    }

    #[tokio::test]
    async fn snapshot_revalidation_and_recovery_fence_preserve_invariants() {
        let dir = tempfile::tempdir().unwrap();
        let catalog_path = dir.path().join("catalog.json");
        let base = Registry::with_path(catalog_path);
        let shared_registry = Arc::new(Mutex::new(base.clone()));
        let (store, _authority) = PublicationStore::new(shared_registry, dir.path()).unwrap();

        let snap = store.snapshot_catalog().await;
        let guard = store.lock().await;
        assert!(guard.catalog_matches(&snap).await);
        let revalidated = guard
            .revalidate_catalog_coverage(&[], &BTreeSet::new(), |_| HashSet::new())
            .await
            .unwrap();
        assert_eq!(revalidated, snap);
        drop(guard);

        // Failed recovery keeps the fence armed; succeeding clears it.
        let err = store
            .with_lifecycle_recovery_fence(|| async { anyhow::bail!("simulated failure") })
            .await;
        assert!(err.is_err());
        assert!(store.is_lifecycle_recovery_required());

        store
            .with_lifecycle_recovery_fence(|| async { Ok(()) })
            .await
            .unwrap();
        assert!(!store.is_lifecycle_recovery_required());
    }
}
