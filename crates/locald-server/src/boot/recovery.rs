use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::catalog_publication;
use crate::lifecycle_transaction::{
    self, LifecycleRecoveryPreflight, load_attachment_store_for_lifecycle_recovery,
};
use crate::manager::{ProcessManager, RuntimeRestorePlan};

#[derive(Debug)]
pub(super) struct StartupCatalogAuthority {
    pub(super) allow_legacy_bootstrap: bool,
    pub(super) recovery_catalog: Option<locald_core::ProjectCatalog>,
}

pub(super) fn select_startup_catalog_authority(
    catalog_path: &Path,
    catalog_exists: bool,
    publication: Option<&catalog_publication::CatalogPublicationTransaction>,
    lifecycle: &LifecycleRecoveryPreflight,
) -> Result<StartupCatalogAuthority> {
    if let (Some(publication), Some(lifecycle_txn)) = (publication, lifecycle.transaction()) {
        anyhow::ensure!(
            lifecycle_txn.phase() == lifecycle_transaction::LifecycleTransactionPhase::Prepared,
            "catalog publication generation {} coexists with lifecycle transaction {} after its prepared phase",
            publication.target_generation(),
            lifecycle_txn.id()
        );
        let images = lifecycle_txn.catalog().with_context(|| {
            format!(
                "catalog publication generation {} coexists with lifecycle transaction {} without catalog images",
                publication.target_generation(),
                lifecycle_txn.id()
            )
        })?;
        let mut lifecycle_base = images.base().clone();
        let mut lifecycle_target = images.target().clone();
        lifecycle_base.set_storage_path(catalog_path.to_path_buf());
        lifecycle_target.set_storage_path(catalog_path.to_path_buf());
        anyhow::ensure!(
            lifecycle_base == *publication.catalog_base()
                && lifecycle_target == *publication.catalog_target(),
            "catalog publication generation {} does not match lifecycle transaction {} catalog images",
            publication.target_generation(),
            lifecycle_txn.id()
        );
    }

    let recovery_catalog = if catalog_exists {
        None
    } else if let Some(publication) = publication {
        Some(
            publication
                .catalog_for_missing_storage()
                .context("Failed to recover the missing catalog from publication authority")?,
        )
    } else {
        lifecycle.prepared_legacy_catalog_base(catalog_path)
    };

    Ok(StartupCatalogAuthority {
        allow_legacy_bootstrap: !lifecycle.has_v2_authority() && publication.is_none(),
        recovery_catalog,
    })
}

pub(super) async fn recover_catalog_and_manager(
    sandbox: bool,
    log_tx: tokio::sync::broadcast::Sender<locald_core::ipc::LogEntry>,
    progress: &locald_utils::daemon::Handle,
) -> Result<(ProcessManager, PathBuf)> {
    progress.stage("loading project catalog");
    Box::pin(locald_utils::startup::measure_async(
        "startup.catalog",
        async {
            // The notify socket must be sandbox-aware (tests and parallel sandboxes), otherwise
            // multiple daemon instances will contend for the same fixed path.
            let notify_path = locald_utils::ipc::socket_path()
                .map(|p| p.with_file_name("locald-notify.sock"))
                .unwrap_or_else(|_| PathBuf::from("/tmp/locald-notify.sock"));

            let state_manager = std::sync::Arc::new(locald_utils::startup::measure(
                "catalog.state_manager",
                || crate::state::StateManager::new().context("Failed to initialize state manager"),
            )?);

            let catalog_path = locald_core::registry::Registry::path();
            let catalog_publication_journal =
                catalog_publication::CatalogPublicationJournal::for_catalog_path(&catalog_path)
                    .context("Failed to locate catalog publication recovery authority")?;
            progress.stage("loading catalog publication journal");
            let catalog_publication_preflight =
                locald_utils::startup::measure_async("catalog.publication_journal", async {
                    catalog_publication_journal
                        .load(&catalog_path)
                        .await
                        .context("Failed to preflight catalog publication recovery authority")
                })
                .await?;
            progress.stage("loading lifecycle journal");
            let lifecycle_preflight =
                locald_utils::startup::measure_async("catalog.lifecycle_journal", async {
                    lifecycle_transaction::LifecycleJournal::at(&locald_core::storage::data_dir())
                        .preflight()
                        .await
                        .context("Failed to preflight lifecycle recovery authority")
                })
                .await?;
            progress.stage("loading project registry");
            let registry = locald_utils::startup::measure_async("catalog.registry", async {
                let catalog_exists =
                    crate::path_entry_exists(&catalog_path)
                        .await
                        .with_context(|| {
                            format!(
                                "Failed to inspect project identity catalog `{}`",
                                catalog_path.display()
                            )
                        })?;
                let startup_authority = select_startup_catalog_authority(
                    &catalog_path,
                    catalog_exists,
                    catalog_publication_preflight.as_ref(),
                    &lifecycle_preflight,
                )?;
                let registry = match startup_authority.recovery_catalog {
                    Some(catalog) => catalog,
                    None => locald_core::registry::Registry::load_for_lifecycle_recovery(
                        startup_authority.allow_legacy_bootstrap,
                    )
                    .await
                    .context("Failed to initialize project identity catalog")?,
                };
                Ok::<_, anyhow::Error>(std::sync::Arc::new(tokio::sync::Mutex::new(registry)))
            })
            .await?;

            let legacy_attachments = if lifecycle_preflight.needs_legacy_attachments() {
                progress.stage("loading legacy lifecycle state");
                let store = locald_utils::startup::measure_async("catalog.attachments", async {
                    let mut attachment_store = locald_core::attachments::AttachmentStore::new(
                        locald_core::attachments::AttachmentStore::path(),
                    );
                    load_attachment_store_for_lifecycle_recovery(
                        &mut attachment_store,
                        &lifecycle_preflight,
                    )
                    .await
                    .context("Failed to initialize lifecycle compatibility state")?;
                    Ok::<_, anyhow::Error>(attachment_store)
                })
                .await?;
                Some(store)
            } else {
                None
            };

            progress.stage("constructing service manager");
            let mut manager = locald_utils::startup::measure("catalog.manager", || {
                ProcessManager::new(notify_path.clone(), state_manager, registry, Some(log_tx))
            })?;
            if sandbox {
                manager.use_sandbox_host_set_writer();
            }
            progress.stage("recovering catalog and host publication");
            locald_utils::startup::measure_async("catalog.publication_recovery", async {
                manager
                    .recover_catalog_publication_state()
                    .await
                    .context("Failed to recover catalog, domain, and hosts publication")
            })
            .await?;
            progress.stage("recovering lifecycle policy");
            Box::pin(locald_utils::startup::measure_async(
                "catalog.lifecycle_migration",
                async {
                    Box::pin(
                        manager.recover_and_migrate_lifecycle_state_with_legacy_attachments(
                            legacy_attachments,
                        ),
                    )
                    .await
                    .context("Failed to recover or migrate lifecycle authority")
                },
            ))
            .await?;
            progress.stage("loading published endpoint availability");
            locald_utils::startup::measure_async("catalog.availability", async {
                manager
                    .hydrate_publisher_availability_state()
                    .await
                    .context("Failed to hydrate published endpoint availability policy")
            })
            .await?;
            Ok::<_, anyhow::Error>((manager, notify_path))
        },
    ))
    .await
}

pub(super) async fn recover_previous_runtime(
    manager: &ProcessManager,
    progress: &locald_utils::daemon::Handle,
) -> Result<RuntimeRestorePlan> {
    // Classify previous ownership before activation. Each project's preparation
    // confirms its own old processes stopped before permitting a replacement.
    progress.stage("reading previous runtime ownership");
    Box::pin(locald_utils::startup::measure_async(
        "startup.runtime_recovery",
        async {
            crate::generated_files::recover_startup_write_probes(&locald_core::storage::data_dir())
                .await
                .context("Failed to recover shared generated-file write probes")?;
            let restore_plan = manager
                .prepare_previous_runtime_recovery()
                .await
                .context("Failed to classify daemon runtime state")?;
            Ok::<_, anyhow::Error>(restore_plan)
        },
    ))
    .await
}
