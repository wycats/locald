#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::super::*;
use super::support::*;
use crate::catalog_publication::ensure_v5_backup;
use locald_core::config::{ExecServiceConfig, LocaldConfig, ProjectConfig, ServiceConfig};
use locald_core::registry::Registry;
use locald_core::service::RuntimeState;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};
use tempfile::tempdir;
use tokio::sync::Mutex;

#[test]
fn compatibility_status_keeps_manual_cli_session_identity_private() {
    let project_path = PathBuf::from("/tmp/manual-cli-status");
    let session = ManualCliSession::new(42);
    let session_id = session.id().to_string();
    let mut snapshot = AttachmentStoreSnapshot::default();
    snapshot.replace_project(
        &project_path,
        vec![Attachment {
            project_path: project_path.clone(),
            source: session.attachment_source(),
            created_at: SystemTime::UNIX_EPOCH,
        }],
        false,
    );

    let visible =
        ProcessManager::compatibility_attachments_for_display(&snapshot, &project_path, None);

    assert!(matches!(
        visible.first().map(|attachment| &attachment.source),
        Some(AttachmentSource::CLI { pid: 42 })
    ));
    assert!(
        !serde_json::to_string(&visible)
            .expect("serialize compatibility status")
            .contains(&session_id)
    );
}

#[tokio::test]
async fn catalog_publication_commits_hosts_catalog_and_live_index_as_one_transition() {
    let (_directory, mut manager, catalog_base, catalog_target, _previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    let publication_guard = manager.publication.lock().await;
    manager
        .publish_catalog_transition_locked(&publication_guard, catalog_base, catalog_target.clone())
        .await
        .into_result()
        .expect("publish catalog transaction");

    assert_eq!(*manager.publication.registry().lock().await, catalog_target);
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        catalog_target.domain_index()
    );
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[candidate_hosts.as_strings()]
    );
    assert!(
        manager
            .publication
            .catalog_publication_journal()
            .load(catalog_target.storage_path())
            .await
            .expect("load cleared catalog publication journal")
            .is_none()
    );
    assert!(
        !manager
            .publication
            .is_catalog_publication_recovery_required()
    );
}

#[tokio::test]
async fn initial_lifecycle_migration_preserves_raw_v5_before_catalog_publication() {
    let (directory, mut manager, catalog_base, _catalog_target, _previous_hosts, _candidate_hosts) =
        catalog_publication_fixture().await;
    let raw_v5 = encode_v5_catalog(&catalog_base);
    tokio::fs::write(catalog_base.storage_path(), &raw_v5)
        .await
        .expect("install v5 lifecycle migration source");
    manager.set_host_syncer(MockHostSetWriter::noop());
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .migration_marker()
            .await
            .expect("inspect absent lifecycle marker")
            .is_none()
    );

    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("complete initial lifecycle migration from v5");

    assert_eq!(
        tokio::fs::read(directory.path().join("catalog-v5.json"))
            .await
            .expect("read exact v5 lifecycle backup"),
        raw_v5
    );
    assert_eq!(
        catalog_schema_version(catalog_base.storage_path())
            .await
            .expect("inspect lifecycle-migrated catalog"),
        Some(u64::from(locald_core::catalog::CATALOG_VERSION))
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .migration_marker()
            .await
            .expect("load completed lifecycle marker")
            .is_some()
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect cleared lifecycle journal")
            .is_none()
    );
}

#[tokio::test]
async fn completed_lifecycle_migration_preserves_raw_v5_and_defers_presence_verification() {
    let (directory, mut manager, catalog_base, _catalog_target, _previous_hosts, _candidate_hosts) =
        catalog_publication_fixture().await;
    let instance_id = *catalog_base
        .instances
        .keys()
        .next()
        .expect("publication fixture instance");
    let project_path = catalog_base.instances[&instance_id].last_known_path.clone();
    let mut availability = AvailabilityStore::load(manager.availability.data_dir(), instance_id)
        .await
        .expect("load presence reconciliation availability");
    availability
        .apply_batch(
            &AvailabilityBatch::new(SystemTime::now())
                .with_operation(AvailabilityBatchOperation::Initialize),
        )
        .await
        .expect("initialize presence reconciliation availability");
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("publish completed lifecycle marker");
    let raw_v5 = encode_v5_catalog(&catalog_base);
    tokio::fs::write(catalog_base.storage_path(), &raw_v5)
        .await
        .expect("install v5 presence reconciliation source");
    std::fs::remove_dir(&project_path).expect("remove publication fixture project");
    manager.set_host_syncer(MockHostSetWriter::noop());

    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("recover shared lifecycle authority");
    manager
        .migrate_catalog_schema_if_needed()
        .await
        .expect("migrate schema without checking locators");
    assert!(manager.ensure_project_verified(instance_id).await.is_err());
    assert!(manager.project_verification_pending(instance_id));

    assert_eq!(
        tokio::fs::read(directory.path().join("catalog-v5.json"))
            .await
            .expect("read exact v5 presence backup"),
        raw_v5
    );
    assert_eq!(
        catalog_schema_version(catalog_base.storage_path())
            .await
            .expect("inspect presence-reconciled catalog"),
        Some(u64::from(locald_core::catalog::CATALOG_VERSION))
    );
    let in_memory = manager.publication.registry().lock().await.instances[&instance_id].clone();
    assert_eq!(in_memory, catalog_base.instances[&instance_id]);
    assert!(in_memory.current_path.is_some());
    let durable = Registry::load_from_paths_for_lifecycle_recovery(
        locald_core::CatalogPaths::for_data_dir(directory.path()),
        false,
    )
    .await
    .expect("reload presence-reconciled catalog");
    assert_eq!(
        durable.instances[&instance_id],
        catalog_base.instances[&instance_id]
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect cleared presence lifecycle journal")
            .is_none()
    );
    assert!(
        manager
            .publication
            .catalog_publication_journal()
            .load(catalog_base.storage_path())
            .await
            .expect("inspect cleared presence catalog journal")
            .is_none()
    );
}

#[tokio::test]
async fn initial_lifecycle_migration_still_accepts_a_v2_catalog_source() {
    let (directory, mut manager, catalog_base, _catalog_target, _previous_hosts, _candidate_hosts) =
        catalog_publication_fixture().await;
    let raw_v2 = encode_v2_catalog(&catalog_base);
    tokio::fs::write(catalog_base.storage_path(), &raw_v2)
        .await
        .expect("install v2 lifecycle migration source");
    manager.set_host_syncer(MockHostSetWriter::noop());

    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("complete initial lifecycle migration from v2");

    assert_eq!(
        catalog_schema_version(catalog_base.storage_path())
            .await
            .expect("inspect lifecycle-migrated v2 catalog"),
        Some(u64::from(locald_core::catalog::CATALOG_VERSION))
    );
    assert!(
        !directory.path().join("catalog-v5.json").exists(),
        "v2 migration must not fabricate a v5 backup"
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .migration_marker()
            .await
            .expect("load completed v2 lifecycle marker")
            .is_some()
    );
}

#[tokio::test]
async fn prepared_catalog_v5_migration_recovers_then_retries_from_exact_backup() {
    let (_directory, mut manager, catalog_base, _catalog_target, previous_hosts, _candidate_hosts) =
        catalog_publication_fixture().await;
    let raw_v5 = encode_v5_catalog(&catalog_base);
    tokio::fs::write(catalog_base.storage_path(), &raw_v5)
        .await
        .expect("install v5 migration source");
    ensure_v5_backup(catalog_base.storage_path())
        .await
        .expect("create v5 backup");
    let transaction =
        CatalogPublicationTransaction::new_v5_migration(catalog_base.clone(), &previous_hosts)
            .expect("prepare migration transaction");
    manager
        .publication
        .catalog_publication_journal()
        .create(&transaction)
        .await
        .expect("persist prepared migration");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    manager
        .recover_catalog_publication_state()
        .await
        .expect("recover prepared migration rollback");
    assert_eq!(
        catalog_schema_version(catalog_base.storage_path())
            .await
            .expect("inspect rolled-back schema"),
        Some(5)
    );
    manager
        .migrate_catalog_schema_if_needed()
        .await
        .expect("retry v5 migration");
    assert_eq!(
        catalog_schema_version(catalog_base.storage_path())
            .await
            .expect("inspect retried schema"),
        Some(u64::from(locald_core::catalog::CATALOG_VERSION))
    );
    assert_eq!(calls.lock().expect("host calls").len(), 2);
}

#[tokio::test]
async fn catalog_target_without_durable_storage_preserves_prepared_recovery_authority() {
    let (_directory, mut manager, catalog_base, catalog_target, _previous_hosts, _candidate_hosts) =
        catalog_publication_fixture().await;
    manager
        .publication
        .registry()
        .lock()
        .await
        .commit_candidate(catalog_target.clone())
        .await
        .expect("publish target fixture in memory and storage");
    tokio::fs::remove_file(catalog_target.storage_path())
        .await
        .expect("remove target storage fixture");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    let publication_guard = manager.publication.lock().await;
    let error = manager
        .publish_catalog_transition_locked(&publication_guard, catalog_base, catalog_target.clone())
        .await
        .into_result()
        .expect_err("an in-memory-only target must require startup recovery");

    assert!(error.to_string().contains("target only in memory"));
    assert!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .is_empty()
    );
    let journal = manager
        .publication
        .catalog_publication_journal()
        .load(catalog_target.storage_path())
        .await
        .expect("load preserved target-only journal")
        .expect("target-only journal remains");
    assert_eq!(journal.phase(), CatalogPublicationPhase::Prepared);
    assert!(
        manager
            .publication
            .is_catalog_publication_recovery_required()
    );
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        &DomainIndex::default(),
        "the config caller must preserve the publication helper's fail-closed routing state"
    );
}

#[tokio::test]
async fn catalog_target_replay_rejects_every_non_exact_durable_entry() {
    for case in ["directory", "malformed", "wrong-image"] {
        let (
            _directory,
            mut manager,
            catalog_base,
            catalog_target,
            _previous_hosts,
            _candidate_hosts,
        ) = catalog_publication_fixture().await;
        manager
            .publication
            .registry()
            .lock()
            .await
            .commit_candidate(catalog_target.clone())
            .await
            .expect("publish target fixture before replay");
        let catalog_path = catalog_target.storage_path();
        match case {
            "directory" => {
                tokio::fs::remove_file(catalog_path)
                    .await
                    .expect("remove target catalog before directory replacement");
                tokio::fs::create_dir(catalog_path)
                    .await
                    .expect("replace target catalog with directory");
            }
            "malformed" => {
                tokio::fs::write(catalog_path, b"{malformed")
                    .await
                    .expect("replace target catalog with malformed bytes");
            }
            "wrong-image" => {
                tokio::fs::write(
                    catalog_path,
                    serde_json::to_vec_pretty(&catalog_base)
                        .expect("encode wrong durable catalog image"),
                )
                .await
                .expect("replace target catalog with wrong valid image");
            }
            _ => unreachable!(),
        }
        let calls = Arc::new(StdMutex::new(Vec::new()));
        manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

        let publication_guard = manager.publication.lock().await;
        let error = match manager
            .publish_catalog_transition_locked(
                &publication_guard,
                catalog_base,
                catalog_target.clone(),
            )
            .await
            .into_result()
        {
            Ok(()) => panic!("{case}: replay must reject non-exact storage"),
            Err(error) => error,
        };

        assert!(
            format!("{error:#}").contains("durable"),
            "{case}: {error:#}"
        );
        assert!(
            calls
                .lock()
                .expect("target replay host calls mutex poisoned")
                .is_empty(),
            "{case}: host publication must not begin"
        );
        let journal = manager
            .publication
            .catalog_publication_journal()
            .load(catalog_target.storage_path())
            .await
            .unwrap_or_else(|error| panic!("{case}: load recovery authority: {error}"))
            .unwrap_or_else(|| panic!("{case}: prepared recovery authority remains"));
        assert_eq!(journal.phase(), CatalogPublicationPhase::Prepared, "{case}");
        assert!(
            manager
                .publication
                .is_catalog_publication_recovery_required(),
            "{case}"
        );
        assert_eq!(
            manager.domain_index().snapshot().as_ref(),
            &DomainIndex::default(),
            "{case}: unverifiable target storage disables live routing"
        );
    }
}

#[tokio::test]
async fn failed_hosts_phase_persistence_restores_previous_hosts_before_returning() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let journal_path = manager
        .publication
        .catalog_publication_journal()
        .journal_path()
        .to_path_buf();
    manager.set_host_syncer(MockHostSetWriter::with_hook(calls.clone(), {
        let journal_path = journal_path.clone();
        move |call_number, _| {
            let journal_path = journal_path.clone();
            Box::pin(async move {
                if call_number == 1 {
                    tokio::fs::write(&journal_path, b"{malformed")
                        .await
                        .context("inject malformed catalog publication journal")?;
                }
                Ok(())
            })
        }
    }));

    let publication_guard = manager.publication.lock().await;
    let error = manager
        .publish_catalog_transition_locked(&publication_guard, catalog_base.clone(), catalog_target)
        .await
        .into_result()
        .expect_err("malformed phase authority must fail publication");

    assert!(error.to_string().contains("applied complete hosts"));
    assert!(format!("{error:#}").contains("failed to load"));
    assert_eq!(*manager.publication.registry().lock().await, catalog_base);
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        catalog_base.domain_index()
    );
    assert_eq!(
        calls
            .lock()
            .expect("journal-corrupting host sync mutex poisoned")
            .as_slice(),
        &[candidate_hosts.as_strings(), previous_hosts.as_strings()]
    );
    assert_eq!(
        tokio::fs::read(&journal_path)
            .await
            .expect("read preserved malformed journal"),
        b"{malformed"
    );
    assert!(
        manager
            .publication
            .is_catalog_publication_recovery_required()
    );
}

#[tokio::test]
async fn failed_catalog_commit_preserves_aborted_authority_when_base_storage_is_invalid() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let observed_rollback_phases = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::with_hook(calls.clone(), {
        let observed_rollback_phases = observed_rollback_phases.clone();
        let journal = manager.publication.catalog_publication_journal().clone();
        let catalog_path = catalog_base.storage_path().to_path_buf();
        move |call_number, _| {
            let observed_rollback_phases = observed_rollback_phases.clone();
            let journal = journal.clone();
            let catalog_path = catalog_path.clone();
            Box::pin(async move {
                if call_number == 1 {
                    tokio::fs::remove_file(&catalog_path)
                        .await
                        .context("remove catalog before injected commit failure")?;
                    tokio::fs::create_dir(&catalog_path)
                        .await
                        .context("replace catalog with a directory before commit")?;
                }
                if call_number == 2 {
                    let phase = journal
                        .load(&catalog_path)
                        .await
                        .context("load journal while observing host rollback")?
                        .context("journal missing while observing host rollback")?
                        .phase();
                    observed_rollback_phases
                        .lock()
                        .expect("abort phase observation mutex poisoned")
                        .push(phase);
                }
                Ok(())
            })
        }
    }));

    let publication_guard = manager.publication.lock().await;
    let error = manager
        .publish_catalog_transition_locked(&publication_guard, catalog_base.clone(), catalog_target)
        .await
        .into_result()
        .expect_err("catalog replacement over a directory must fail");

    assert!(error.to_string().contains("candidate catalog"));
    assert!(format!("{error:#}").contains("not a regular file"));
    assert_eq!(*manager.publication.registry().lock().await, catalog_base);
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        &DomainIndex::default(),
        "unverifiable durable rollback disables live routing"
    );
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[candidate_hosts.as_strings(), previous_hosts.as_strings()]
    );
    assert_eq!(
        observed_rollback_phases
            .lock()
            .expect("abort phase observation mutex poisoned")
            .as_slice(),
        &[CatalogPublicationPhase::Aborted],
        "rollback becomes visible only after durable abort authority"
    );
    let journal = manager
        .publication
        .catalog_publication_journal()
        .load(catalog_base.storage_path())
        .await
        .expect("load preserved failed catalog publication")
        .expect("aborted recovery authority remains");
    assert_eq!(journal.phase(), CatalogPublicationPhase::Aborted);
    assert!(
        manager
            .publication
            .is_catalog_publication_recovery_required()
    );
}

#[tokio::test]
async fn failed_hosts_rollback_preserves_aborted_recovery_authority() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::scripted(
        calls.clone(),
        Arc::new(StdMutex::new(VecDeque::from([true, true]))),
    ));

    let publication_guard = manager.publication.lock().await;
    let error = manager
        .publish_catalog_transition_locked(&publication_guard, catalog_base.clone(), catalog_target)
        .await
        .into_result()
        .expect_err("candidate and rollback must fail");
    assert!(error.to_string().contains("failed to restore"));
    assert_eq!(*manager.publication.registry().lock().await, catalog_base);
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        &DomainIndex::default(),
        "failed rollback disables live routing until startup recovery"
    );
    assert_eq!(
        calls
            .lock()
            .expect("scripted host sync call mutex poisoned")
            .as_slice(),
        &[candidate_hosts.as_strings(), previous_hosts.as_strings()]
    );
    let journal = manager
        .publication
        .catalog_publication_journal()
        .load(catalog_base.storage_path())
        .await
        .expect("load preserved aborted journal")
        .expect("aborted journal remains");
    assert_eq!(journal.phase(), CatalogPublicationPhase::Aborted);
    assert!(
        manager
            .publication
            .is_catalog_publication_recovery_required()
    );
}

#[tokio::test]
async fn catalog_publication_recovery_rolls_hosts_applied_forward() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let transaction = CatalogPublicationTransaction::new(
        catalog_base.clone(),
        catalog_target.clone(),
        &previous_hosts,
        &candidate_hosts,
    )
    .expect("build recovery transaction");
    let generation = transaction.target_generation();
    manager
        .publication
        .catalog_publication_journal()
        .create(&transaction)
        .await
        .expect("prepare recovery journal");
    tokio::fs::remove_file(catalog_base.storage_path())
        .await
        .expect("remove base catalog to model first-publication recovery");
    manager
        .publication
        .catalog_publication_journal()
        .advance(
            generation,
            CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::HostsApplied,
            transaction.catalog_path(),
        )
        .await
        .expect("record hosts applied");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    manager
        .recover_catalog_publication_state()
        .await
        .expect("recover hosts-applied transaction");

    assert_eq!(*manager.publication.registry().lock().await, catalog_target);
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        catalog_target.domain_index()
    );
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[candidate_hosts.as_strings()]
    );
    assert!(
        manager
            .publication
            .catalog_publication_journal()
            .load(catalog_target.storage_path())
            .await
            .expect("load cleared recovered journal")
            .is_none()
    );
}

#[tokio::test]
async fn catalog_publication_recovery_finishes_hosts_applied_with_durable_target() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let transaction = CatalogPublicationTransaction::new(
        catalog_base,
        catalog_target.clone(),
        &previous_hosts,
        &candidate_hosts,
    )
    .expect("build post-rename recovery transaction");
    let generation = transaction.target_generation();
    manager
        .publication
        .catalog_publication_journal()
        .create(&transaction)
        .await
        .expect("prepare post-rename recovery journal");
    manager
        .publication
        .catalog_publication_journal()
        .advance(
            generation,
            CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::HostsApplied,
            transaction.catalog_path(),
        )
        .await
        .expect("record post-rename hosts phase");
    manager
        .publication
        .registry()
        .lock()
        .await
        .commit_candidate(catalog_target.clone())
        .await
        .expect("publish target before phase advancement");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    manager
        .recover_catalog_publication_state()
        .await
        .expect("finish post-rename hosts-applied recovery");

    assert_eq!(*manager.publication.registry().lock().await, catalog_target);
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        catalog_target.domain_index()
    );
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[candidate_hosts.as_strings()]
    );
    assert!(
        manager
            .publication
            .catalog_publication_journal()
            .load(catalog_target.storage_path())
            .await
            .expect("load cleared post-rename journal")
            .is_none()
    );
}

#[tokio::test]
async fn catalog_publication_recovery_rolls_prepared_back() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let transaction = CatalogPublicationTransaction::new(
        catalog_base.clone(),
        catalog_target,
        &previous_hosts,
        &candidate_hosts,
    )
    .expect("build recovery transaction");
    manager
        .publication
        .catalog_publication_journal()
        .create(&transaction)
        .await
        .expect("prepare recovery journal");
    tokio::fs::remove_file(catalog_base.storage_path())
        .await
        .expect("remove base catalog before prepared recovery");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    manager
        .recover_catalog_publication_state()
        .await
        .expect("recover prepared transaction");

    assert_eq!(*manager.publication.registry().lock().await, catalog_base);
    let restored: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(catalog_base.storage_path())
            .await
            .expect("read restored base catalog"),
    )
    .expect("decode restored base catalog");
    assert_eq!(
        restored,
        serde_json::to_value(&catalog_base).expect("encode expected base catalog")
    );
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[previous_hosts.as_strings()]
    );
    assert!(
        manager
            .publication
            .catalog_publication_journal()
            .load(catalog_base.storage_path())
            .await
            .expect("load cleared rollback journal")
            .is_none()
    );
}

#[tokio::test]
async fn catalog_publication_recovery_reaffirms_state_committed_hosts() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let transaction = CatalogPublicationTransaction::new(
        catalog_base,
        catalog_target.clone(),
        &previous_hosts,
        &candidate_hosts,
    )
    .expect("build state-committed recovery transaction");
    let generation = transaction.target_generation();
    manager
        .publication
        .catalog_publication_journal()
        .create(&transaction)
        .await
        .expect("prepare state-committed recovery journal");
    manager
        .publication
        .catalog_publication_journal()
        .advance(
            generation,
            CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::HostsApplied,
            transaction.catalog_path(),
        )
        .await
        .expect("record state-committed hosts");
    manager
        .publication
        .registry()
        .lock()
        .await
        .commit_candidate(catalog_target.clone())
        .await
        .expect("publish state-committed target fixture");
    manager
        .publication
        .catalog_publication_journal()
        .advance(
            generation,
            CatalogPublicationPhase::HostsApplied,
            CatalogPublicationPhase::StateCommitted,
            transaction.catalog_path(),
        )
        .await
        .expect("record state-committed phase");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    manager
        .recover_catalog_publication_state()
        .await
        .expect("recover state-committed transaction");

    assert_eq!(*manager.publication.registry().lock().await, catalog_target);
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        catalog_target.domain_index()
    );
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[candidate_hosts.as_strings()]
    );
}

#[tokio::test]
async fn catalog_publication_recovery_reaffirms_aborted_previous_hosts() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let transaction = CatalogPublicationTransaction::new(
        catalog_base.clone(),
        catalog_target,
        &previous_hosts,
        &candidate_hosts,
    )
    .expect("build aborted recovery transaction");
    let generation = transaction.target_generation();
    manager
        .publication
        .catalog_publication_journal()
        .create(&transaction)
        .await
        .expect("prepare aborted recovery journal");
    manager
        .publication
        .catalog_publication_journal()
        .advance(
            generation,
            CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::Aborted,
            transaction.catalog_path(),
        )
        .await
        .expect("record aborted recovery phase");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    manager
        .recover_catalog_publication_state()
        .await
        .expect("recover aborted transaction");

    assert_eq!(*manager.publication.registry().lock().await, catalog_base);
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[previous_hosts.as_strings()]
    );
}

#[tokio::test]
async fn catalog_publication_recovery_compares_supported_v3_catalogs_semantically() {
    for phase in [
        CatalogPublicationPhase::Prepared,
        CatalogPublicationPhase::Aborted,
        CatalogPublicationPhase::HostsApplied,
        CatalogPublicationPhase::StateCommitted,
    ] {
        let (
            _directory,
            mut manager,
            catalog_base,
            catalog_target,
            previous_hosts,
            candidate_hosts,
        ) = catalog_publication_fixture().await;
        let transaction = CatalogPublicationTransaction::new(
            catalog_base.clone(),
            catalog_target.clone(),
            &previous_hosts,
            &candidate_hosts,
        )
        .expect("build v3 recovery transaction");
        let generation = transaction.target_generation();
        manager
            .publication
            .catalog_publication_journal()
            .create(&transaction)
            .await
            .expect("prepare v3 recovery journal");

        match phase {
            CatalogPublicationPhase::Prepared => {}
            CatalogPublicationPhase::Aborted => {
                manager
                    .publication
                    .catalog_publication_journal()
                    .advance(
                        generation,
                        CatalogPublicationPhase::Prepared,
                        CatalogPublicationPhase::Aborted,
                        transaction.catalog_path(),
                    )
                    .await
                    .expect("record aborted v3 recovery phase");
            }
            CatalogPublicationPhase::HostsApplied | CatalogPublicationPhase::StateCommitted => {
                manager
                    .publication
                    .catalog_publication_journal()
                    .advance(
                        generation,
                        CatalogPublicationPhase::Prepared,
                        CatalogPublicationPhase::HostsApplied,
                        transaction.catalog_path(),
                    )
                    .await
                    .expect("record hosts-applied v3 recovery phase");
                manager
                    .publication
                    .registry()
                    .lock()
                    .await
                    .commit_candidate(catalog_target.clone())
                    .await
                    .expect("publish v3 recovery target fixture");
                if phase == CatalogPublicationPhase::StateCommitted {
                    manager
                        .publication
                        .catalog_publication_journal()
                        .advance(
                            generation,
                            CatalogPublicationPhase::HostsApplied,
                            CatalogPublicationPhase::StateCommitted,
                            transaction.catalog_path(),
                        )
                        .await
                        .expect("record state-committed v3 recovery phase");
                }
            }
        }

        downgrade_catalog_publication_journal_to_v3(&manager).await;
        let target_is_authoritative = matches!(
            phase,
            CatalogPublicationPhase::HostsApplied | CatalogPublicationPhase::StateCommitted
        );
        let expected = if target_is_authoritative {
            &catalog_target
        } else {
            &catalog_base
        };
        let durable_v3 = encode_v3_catalog(expected);
        tokio::fs::write(expected.storage_path(), &durable_v3)
            .await
            .expect("write durable v3 catalog fixture");
        let calls = Arc::new(StdMutex::new(Vec::new()));
        manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

        manager
            .recover_catalog_publication_state()
            .await
            .unwrap_or_else(|error| panic!("recover {phase:?} v3 publication: {error:#}"));

        assert_eq!(
            *manager.publication.registry().lock().await,
            *expected,
            "{phase:?}"
        );
        assert_eq!(
            manager.domain_index().snapshot().as_ref(),
            expected.domain_index(),
            "{phase:?}"
        );
        let expected_hosts = if target_is_authoritative {
            candidate_hosts.as_strings()
        } else {
            previous_hosts.as_strings()
        };
        assert_eq!(
            calls
                .lock()
                .expect("recording host sync mutex poisoned")
                .as_slice(),
            &[expected_hosts],
            "{phase:?}"
        );
        assert_eq!(
            tokio::fs::read(expected.storage_path())
                .await
                .expect("read recovered durable v3 catalog"),
            durable_v3,
            "recovery must not publish a third catalog image for {phase:?}"
        );
        assert!(
            manager
                .publication
                .catalog_publication_journal()
                .load(expected.storage_path())
                .await
                .expect("load cleared v3 recovery journal")
                .is_none(),
            "{phase:?}"
        );
        assert!(
            !manager
                .publication
                .is_catalog_publication_recovery_required(),
            "{phase:?}"
        );
    }
}

#[tokio::test]
async fn catalog_publication_recovery_rejects_an_unrelated_catalog_image() {
    let (_directory, manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let transaction = CatalogPublicationTransaction::new(
        catalog_base.clone(),
        catalog_target,
        &previous_hosts,
        &candidate_hosts,
    )
    .expect("build mismatched recovery transaction");
    manager
        .publication
        .catalog_publication_journal()
        .create(&transaction)
        .await
        .expect("prepare mismatched recovery journal");
    let mut unrelated = catalog_base;
    unrelated
        .instances
        .values_mut()
        .next()
        .expect("fixture instance")
        .display_name = Some("unrelated-catalog-image".to_owned());
    manager
        .publication
        .registry()
        .lock()
        .await
        .commit_candidate(unrelated.clone())
        .await
        .expect("publish unrelated catalog fixture");

    let error = manager
        .recover_catalog_publication_state()
        .await
        .expect_err("unrelated catalog must block recovery");
    assert!(error.to_string().contains("exact base catalog"));
    assert_eq!(*manager.publication.registry().lock().await, unrelated);
    assert!(
        manager
            .publication
            .catalog_publication_journal()
            .load(transaction.catalog_path())
            .await
            .expect("load preserved mismatched journal")
            .is_some()
    );
    assert!(
        manager
            .publication
            .is_catalog_publication_recovery_required()
    );
}

#[tokio::test]
async fn paired_lifecycle_and_catalog_journals_recover_inner_then_outer_across_crash_phases() {
    for (label, hosts_applied, publish_target, state_committed) in [
        ("prepared-base", false, false, false),
        ("hosts-applied-base", true, false, false),
        ("hosts-applied-target", true, true, false),
        ("state-committed-target", true, true, true),
    ] {
        let directory = tempdir().expect("create paired recovery directory");
        let catalog_path = directory.path().join("catalog.json");
        let catalog_base = Registry::with_path(catalog_path.clone());
        catalog_base
            .save()
            .await
            .expect("persist paired recovery base catalog");
        let mut catalog_target = catalog_base.clone();
        let project_path = directory.path().join("project");
        std::fs::create_dir(&project_path).expect("create paired recovery project");
        let instance_id = catalog_target
            .register_project(
                Registry::discover(project_path)
                    .await
                    .expect("discover paired recovery project"),
                Some(label.to_owned()),
            )
            .expect("register paired recovery project");
        catalog_target
            .replace_domain_claims(
                instance_id,
                [DomainClaim::service(
                    format!("{label}.example")
                        .parse()
                        .expect("parse paired recovery domain"),
                    instance_id,
                    format!("{label}:web"),
                )],
            )
            .expect("record paired recovery domain claim");

        let state_manager = Arc::new(StateManager::with_path(directory.path().join("state.json")));
        let attachments = Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        )));
        let mut manager = ProcessManager::new(
            directory.path().join("notify.sock"),
            state_manager,
            Arc::new(Mutex::new(catalog_base.clone())),
            attachments.clone(),
            None,
        )
        .expect("create paired recovery manager");
        let mut availability =
            AvailabilityStore::load(manager.availability.data_dir(), instance_id)
                .await
                .expect("load paired recovery availability");
        availability
            .apply_batch(
                &AvailabilityBatch::new(SystemTime::now())
                    .with_operation(AvailabilityBatchOperation::Initialize),
            )
            .await
            .expect("initialize paired recovery availability");
        let calls = Arc::new(StdMutex::new(Vec::new()));
        manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));
        manager
            .publication
            .lifecycle_journal()
            .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
            .await
            .expect("establish completed migration marker");

        let attachment_snapshot = attachments.lock().await.snapshot();
        let lifecycle = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            SystemTime::now(),
            Some(
                CatalogTransactionImages::new(catalog_base.clone(), catalog_target.clone())
                    .expect("build paired lifecycle catalog images"),
            ),
            Vec::new(),
            AttachmentTransactionImages::new(attachment_snapshot.clone(), attachment_snapshot),
        )
        .expect("build paired outer lifecycle transaction");
        manager
            .publication
            .lifecycle_journal()
            .create(&lifecycle)
            .await
            .expect("prepare paired outer lifecycle journal");

        let previous_hosts =
            host_set_for_catalog(&catalog_base).expect("derive paired previous hosts");
        let candidate_hosts =
            host_set_for_catalog(&catalog_target).expect("derive paired candidate hosts");
        let publication = CatalogPublicationTransaction::new(
            catalog_base.clone(),
            catalog_target.clone(),
            &previous_hosts,
            &candidate_hosts,
        )
        .expect("build paired inner publication transaction");
        let generation = publication.target_generation();
        manager
            .publication
            .catalog_publication_journal()
            .create(&publication)
            .await
            .expect("prepare paired inner publication journal");
        if hosts_applied {
            manager
                .publication
                .catalog_publication_journal()
                .advance(
                    generation,
                    CatalogPublicationPhase::Prepared,
                    CatalogPublicationPhase::HostsApplied,
                    &catalog_path,
                )
                .await
                .expect("record paired inner hosts phase");
        }
        if publish_target {
            manager
                .publication
                .registry()
                .lock()
                .await
                .commit_candidate(catalog_target.clone())
                .await
                .expect("publish paired target catalog");
        }
        if state_committed {
            manager
                .publication
                .catalog_publication_journal()
                .advance(
                    generation,
                    CatalogPublicationPhase::HostsApplied,
                    CatalogPublicationPhase::StateCommitted,
                    &catalog_path,
                )
                .await
                .expect("record paired state-committed phase");
        }

        manager
            .recover_catalog_publication_state()
            .await
            .unwrap_or_else(|error| panic!("{label}: recover inner publication: {error:#}"));
        manager
            .recover_and_migrate_lifecycle_state()
            .await
            .unwrap_or_else(|error| panic!("{label}: recover outer lifecycle: {error:#}"));

        assert_eq!(
            *manager.publication.registry().lock().await,
            catalog_target,
            "{label}"
        );
        assert_eq!(
            manager.domain_index().snapshot().as_ref(),
            catalog_target.domain_index(),
            "{label}"
        );
        let persisted_catalog: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(&catalog_path)
                .await
                .expect("read durable paired catalog"),
        )
        .expect("decode durable paired catalog");
        assert_eq!(
            persisted_catalog,
            serde_json::to_value(&catalog_target).expect("encode paired target catalog"),
            "{label}"
        );
        assert!(
            manager
                .publication
                .catalog_publication_journal()
                .load(&catalog_path)
                .await
                .expect("load paired inner journal")
                .is_none(),
            "{label}"
        );
        assert!(
            manager
                .publication
                .lifecycle_journal()
                .load()
                .await
                .expect("load paired outer journal")
                .is_none(),
            "{label}"
        );
        assert!(
            !manager
                .publication
                .is_catalog_publication_recovery_required(),
            "{label}"
        );
        assert!(
            !manager.publication.is_lifecycle_recovery_required(),
            "{label}"
        );
        let calls = calls.lock().expect("paired host sync mutex poisoned");
        if hosts_applied {
            assert!(!calls.is_empty(), "{label}");
            assert!(
                calls
                    .iter()
                    .all(|hosts| hosts == &candidate_hosts.as_strings()),
                "{label}: every recovery projection must reaffirm the candidate HostSet"
            );
        } else {
            assert!(
                calls.len() >= 2,
                "{label}: recovery must apply both the inner rollback and outer replay"
            );
            assert_eq!(calls[0], previous_hosts.as_strings(), "{label}");
            assert!(
                calls[1..]
                    .iter()
                    .all(|hosts| hosts == &candidate_hosts.as_strings()),
                "{label}: outer replay and later reconciliation must publish only the candidate HostSet after inner rollback"
            );
        }
    }
}

#[tokio::test]
async fn legacy_start_journals_manual_demand_and_clears_stop_mirror() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("legacy-start-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "legacy-start").await;
    write_availability_worker_config(
        &project_path,
        "legacy-start",
        "legacy-start.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.mark_stopped(&project_path);
        attachments.save().await.expect("persist stop mirror");
    }

    manager
        .start(project_path.clone(), None, false)
        .await
        .expect("legacy Start should ensure manual availability");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load started availability");
    let snapshot = availability
        .snapshot()
        .await
        .expect("read started availability");
    assert!(
        snapshot
            .demands()
            .iter()
            .any(|demand| demand.key().kind() == locald_core::DemandKind::ManualCli)
    );
    assert!(!snapshot.is_paused());
    assert!(!manager.attachments.lock().await.is_stopped(&project_path));
    assert!(
        manager
            .get_service_controller("legacy-start:web")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn legacy_cli_attach_defers_convergence_to_its_streamed_start() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("legacy-streamed-start-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "legacy-streamed-start").await;
    write_availability_worker_config(
        &project_path,
        "legacy-streamed-start",
        "legacy-streamed-start.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let peer_pid = std::process::id();
    let source = AttachmentSource::CLI { pid: peer_pid };
    let process_demand = availability_demand_for_attachment_source(&source)
        .expect("map legacy CLI owner")
        .expect("legacy CLI owner has a process demand");

    manager
        .project_attach_from_ipc(project_path.clone(), source.clone(), false)
        .await
        .expect("publish the pre-session CLI owner");
    assert!(
        manager
            .get_service_controller("legacy-streamed-start:web")
            .await
            .is_none(),
        "legacy attach must leave startup to the following streamed Start"
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load attached availability");
    let attached = availability
        .snapshot()
        .await
        .expect("read attached availability");
    assert!(
        attached
            .demands()
            .iter()
            .any(|demand| demand.key() == &process_demand)
    );
    assert!(
        attached
            .demands()
            .iter()
            .all(|demand| demand.key() != &DemandKey::manual_cli())
    );

    manager
        .project_force_stop(project_path.clone())
        .await
        .expect("pause the pre-session owner generation");
    let paused = availability.snapshot().await.expect("read paused owner");
    assert!(paused.is_paused());

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(100);
    manager
        .start_from_ipc(
            project_path.clone(),
            Some(event_tx),
            false,
            None,
            Some(peer_pid),
            Some("/usr/bin:/bin".to_owned()),
        )
        .await
        .expect("matching legacy Start resumes and converges the process owner");
    assert!(
        manager
            .get_service_controller("legacy-streamed-start:web")
            .await
            .is_some()
    );
    assert!(
        std::iter::from_fn(|| event_rx.try_recv().ok()).any(|event| matches!(
            event,
            BootEvent::StepStarted { id, .. } if id == "legacy-streamed-start:web"
        )),
        "service startup must be visible to the streamed Start"
    );
    let started = availability
        .snapshot()
        .await
        .expect("read matching legacy Start availability");
    assert!(!started.is_paused());
    assert_eq!(
        started.activity_generation(),
        paused.activity_generation() + 1,
        "matching streamed Start contributes one semantic activity generation"
    );
    assert!(
        started
            .demands()
            .iter()
            .any(|demand| demand.key() == &process_demand)
    );
    assert!(
        started
            .demands()
            .iter()
            .all(|demand| demand.key() != &DemandKey::manual_cli())
    );

    manager
        .project_detach(project_path, Some(source))
        .await
        .expect("legacy Ctrl-C releases the process owner");
    let detached = availability
        .snapshot()
        .await
        .expect("read detached legacy owner");
    assert!(detached.demands().is_empty());
    assert!(detached.shutdown_cooldown_until().is_some());
}

#[tokio::test]
async fn mismatched_legacy_start_peer_keeps_an_independent_manual_demand() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("mismatched-legacy-peer-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "mismatched-legacy-peer").await;
    write_availability_worker_config(
        &project_path,
        "mismatched-legacy-peer",
        "mismatched-legacy-peer.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let attached_pid = std::process::id();
    let different_peer_pid = attached_pid
        .checked_add(1)
        .unwrap_or_else(|| attached_pid.saturating_sub(1));
    let source = AttachmentSource::CLI { pid: attached_pid };

    manager
        .project_attach_from_ipc(project_path.clone(), source.clone(), false)
        .await
        .expect("publish unrelated legacy CLI owner");
    manager
        .start_from_ipc(
            project_path.clone(),
            None,
            false,
            None,
            Some(different_peer_pid),
            Some("/usr/bin:/bin".to_owned()),
        )
        .await
        .expect("mismatched legacy Start acquires independent Manual demand");
    manager
        .project_detach(project_path, Some(source))
        .await
        .expect("detach unrelated legacy CLI owner");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load mismatched-peer availability");
    let detached = availability
        .snapshot()
        .await
        .expect("read mismatched-peer availability");
    assert!(
        detached
            .demands()
            .iter()
            .any(|demand| demand.key() == &DemandKey::manual_cli())
    );
    assert!(
        detached.demands().iter().all(|demand| {
            demand.key().kind() != locald_core::DemandKind::LegacyProcessAttachment
        })
    );
}

#[tokio::test]
async fn compatibility_reattach_revalidates_existing_owner_without_crossing_pause() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("editor-reattach-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "editor-reattach").await;
    write_availability_worker_config(
        &project_path,
        "editor-reattach",
        "editor-reattach.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let source = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "window-a".to_owned(),
        pid: None,
    };

    manager
        .project_attach(project_path.clone(), source.clone())
        .await
        .expect("attach editor owner");
    manager
        .project_force_stop(project_path.clone())
        .await
        .expect("pause attached project");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load paused availability");
    let paused = availability
        .snapshot()
        .await
        .expect("read paused availability");
    assert_eq!(paused.activity_generation(), 1);
    assert!(paused.is_paused());

    manager
        .project_attach(project_path.clone(), source)
        .await
        .expect("rediscover existing editor owner");
    let revalidated = availability
        .snapshot()
        .await
        .expect("read revalidated availability");
    assert_eq!(revalidated.activity_generation(), 1);
    assert!(revalidated.is_paused());
    assert!(!revalidated.desired_up_at(SystemTime::now()));
    assert!(manager.attachments.lock().await.is_stopped(&project_path));
}

#[tokio::test]
async fn broken_legacy_owner_does_not_starve_later_owner_revalidation() {
    let dir = tempdir().expect("create temporary directory");
    let broken_path = dir.path().join("a-broken-owner-project");
    let healthy_path = dir.path().join("z-healthy-owner-project");
    std::fs::create_dir_all(&broken_path).expect("create broken owner project");
    std::fs::create_dir_all(&healthy_path).expect("create healthy owner project");
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let broken_instance = catalog
        .register_project(
            Registry::discover(broken_path.clone())
                .await
                .expect("discover broken owner project"),
            Some("broken-owner".to_owned()),
        )
        .expect("register broken owner project");
    let healthy_instance = catalog
        .register_project(
            Registry::discover(healthy_path.clone())
                .await
                .expect("discover healthy owner project"),
            Some("healthy-owner".to_owned()),
        )
        .expect("register healthy owner project");
    catalog.save().await.expect("save owner catalog");
    let availability_data_dir = dir.path().join("availability-data");
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir.clone(),
    )
    .expect("create owner reconciliation manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("seed completed migration authority");

    let source = AttachmentSource::CLI {
        pid: std::process::id(),
    };
    let demand = availability_demand_for_attachment_source(&source)
        .expect("map owner demand")
        .expect("CLI owner has a demand");
    let expired_at = SystemTime::now()
        .checked_sub(locald_core::LEGACY_PROCESS_DEMAND_TTL + std::time::Duration::from_secs(1))
        .expect("construct expired owner lease time");
    let mut healthy = AvailabilityStore::load(&availability_data_dir, healthy_instance)
        .await
        .expect("load healthy owner availability");
    healthy
        .apply_batch(
            &AvailabilityBatch::new(expired_at)
                .with_operation(AvailabilityBatchOperation::EnsureDemand(demand.clone())),
        )
        .await
        .expect("seed expired healthy owner demand");
    {
        let mut attachments = manager.attachments.lock().await;
        for (path, instance_id) in [
            (&broken_path, broken_instance),
            (&healthy_path, healthy_instance),
        ] {
            attachments.replace_project(
                path,
                vec![Attachment {
                    project_path: path.clone(),
                    source: source.clone(),
                    created_at: expired_at,
                }],
                false,
            );
            attachments.set_instance_owner(path, instance_id);
        }
    }

    let error = manager
        .reconcile_legacy_attachment_owners()
        .await
        .expect_err("broken owner remains a strict aggregate failure");
    assert!(format!("{error:#}").contains("a-broken-owner-project"));
    assert!(!availability_path(&availability_data_dir, broken_instance).exists());
    let renewed = healthy
        .snapshot()
        .await
        .expect("read renewed healthy owner");
    let lease = renewed
        .demands()
        .iter()
        .find(|lease| lease.key() == &demand)
        .expect("healthy owner remains present");
    assert!(
        lease
            .expires_at()
            .is_some_and(|expiry| expiry > SystemTime::now())
    );
}

#[tokio::test]
async fn prepared_cold_v1_journal_uses_exact_catalog_base_and_replays() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("prepared-cold-v1-project");
    std::fs::create_dir_all(&project_path).expect("create prepared cold v1 project");
    let paths = locald_core::CatalogPaths::for_data_dir(dir.path());
    let registry = serde_json::json!({
        "projects": {
            project_path.to_string_lossy().as_ref(): {
                "path": project_path,
                "name": "prepared-cold-v1",
                "pinned": false,
                "last_seen": SystemTime::now()
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize prepared cold v1 registry"),
    )
    .await
    .expect("write prepared cold v1 registry");
    let legacy_attachments = AttachmentStore::new(paths.legacy_attachments.clone());
    legacy_attachments
        .save()
        .await
        .expect("persist prepared cold v1 attachments");
    let catalog = Registry::load_from_paths_for_lifecycle_recovery(paths.clone(), true)
        .await
        .expect("build prepared cold v1 candidate");
    let instance_id = *catalog
        .instances
        .keys()
        .next()
        .expect("prepared cold v1 candidate has one instance");
    let prepared_catalog = catalog.clone();
    let availability_data_dir = dir.path().join("availability-data");
    let manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(paths.legacy_runtime_state.clone())),
        Arc::new(Mutex::new(catalog.clone())),
        Arc::new(Mutex::new(legacy_attachments)),
        None,
        availability_data_dir.clone(),
    )
    .expect("create prepared cold v1 manager");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load prepared cold v1 availability");
    let effective_at = SystemTime::now();
    let prepared = availability
        .prepare_batch(
            &AvailabilityBatch::new(effective_at)
                .with_operation(AvailabilityBatchOperation::Initialize),
        )
        .await
        .expect("prepare cold v1 availability target");
    let attachments = manager.attachments.lock().await.snapshot();
    let transaction = LifecycleTransaction::new(
        LifecycleTransactionKind::LegacyV1Migration,
        effective_at,
        Some(
            CatalogTransactionImages::new(catalog.clone(), catalog)
                .expect("prepare cold v1 catalog images"),
        ),
        vec![prepared],
        AttachmentTransactionImages::new(attachments.clone(), attachments),
    )
    .expect("prepare cold v1 replay transaction");
    manager
        .publication
        .lifecycle_journal()
        .backup_v1_file(LegacyV1File::Registry, &paths.legacy_registry)
        .await
        .expect("backup prepared cold v1 registry");
    manager
        .publication
        .lifecycle_journal()
        .backup_v1_file(LegacyV1File::Attachments, &paths.legacy_attachments)
        .await
        .expect("backup prepared cold v1 attachments");
    manager
        .publication
        .lifecycle_journal()
        .create(&transaction)
        .await
        .expect("persist Prepared cold v1 journal");
    assert!(!paths.catalog.exists());

    let preflight = manager
        .publication
        .lifecycle_journal()
        .preflight()
        .await
        .expect("preflight Prepared cold v1 journal");
    assert!(!preflight.has_v2_authority());
    let rebound_catalog_path = dir.path().join("rebound/catalog.json");
    let exact_catalog_base = preflight
        .prepared_legacy_catalog_base(&rebound_catalog_path)
        .expect("Prepared cold v1 journal exposes its exact catalog base");
    let mut rebound_prepared_catalog = prepared_catalog.clone();
    rebound_prepared_catalog.set_storage_path(rebound_catalog_path.clone());
    assert_eq!(exact_catalog_base, rebound_prepared_catalog);
    assert_eq!(exact_catalog_base.storage_path(), rebound_catalog_path);
    assert!(exact_catalog_base.instances.contains_key(&instance_id));

    // Re-running legacy discovery would generate new non-Git identities.
    // The startup preflight must instead seed replay from the exact base
    // already recorded in the Prepared journal.
    let rediscovered = Registry::load_from_paths_for_lifecycle_recovery(paths.clone(), true)
        .await
        .expect("rebuild a distinct cold v1 candidate for comparison");
    let rediscovered_instance = *rediscovered
        .instances
        .keys()
        .next()
        .expect("rediscovered cold v1 candidate has one instance");
    assert_ne!(rediscovered_instance, instance_id);
    assert!(!paths.catalog.exists());
    let mut attachments = AttachmentStore::new(paths.legacy_attachments.clone());
    attachments
        .load()
        .await
        .expect("reload legacy compatibility state before replay");
    let mut fresh = ProcessManager::new_with_availability_data_dir(
        dir.path().join("fresh-notify.sock"),
        Arc::new(StateManager::with_path(paths.legacy_runtime_state.clone())),
        Arc::new(Mutex::new(exact_catalog_base)),
        Arc::new(Mutex::new(attachments)),
        None,
        availability_data_dir.clone(),
    )
    .expect("create fresh prepared cold v1 manager");
    fresh.set_host_syncer(MockHostSetWriter::noop());
    fresh
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("replay Prepared cold v1 transaction");

    assert!(rebound_catalog_path.exists());
    assert!(!paths.catalog.exists());
    assert!(availability_path(&availability_data_dir, instance_id).exists());
    assert!(!availability_path(&availability_data_dir, rediscovered_instance).exists());
    assert_eq!(
        *fresh.publication.registry().lock().await,
        rebound_prepared_catalog
    );
    assert!(
        fresh
            .publication
            .lifecycle_journal()
            .migration_marker()
            .await
            .expect("load replayed cold v1 marker")
            .is_some()
    );
    assert!(
        fresh
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect cleared cold v1 journal")
            .is_none()
    );
}

#[tokio::test]
async fn migration_preserves_existing_availability_as_lifecycle_authority() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("existing-availability-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "existing-availability").await;

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load existing availability");
    availability
        .apply_batch(
            &AvailabilityBatch::new(SystemTime::now())
                .with_operation(AvailabilityBatchOperation::EnsureDemand(
                    DemandKey::manual_cli(),
                ))
                .with_operation(AvailabilityBatchOperation::SetTrustedLaunchPath(Some(
                    "/trusted/bin".to_owned(),
                )))
                .with_operation(AvailabilityBatchOperation::PauseProject),
        )
        .await
        .expect("seed authoritative availability");
    let authoritative = availability
        .snapshot()
        .await
        .expect("read authoritative availability");

    {
        let mut registry = manager.publication.registry().lock().await;
        registry
            .instances
            .get_mut(&instance_id)
            .expect("catalogued instance")
            .pinned = true;
        registry
            .save()
            .await
            .expect("persist conflicting catalog pin");
    }
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.replace_project(
            &project_path,
            vec![
                Attachment {
                    project_path: project_path.clone(),
                    source: AttachmentSource::Runtime,
                    created_at: SystemTime::UNIX_EPOCH,
                },
                Attachment {
                    project_path: project_path.clone(),
                    source: AttachmentSource::Pin,
                    created_at: SystemTime::now(),
                },
                Attachment {
                    project_path: project_path.clone(),
                    source: AttachmentSource::CLI {
                        pid: std::process::id(),
                    },
                    created_at: SystemTime::now(),
                },
            ],
            true,
        );
    }

    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("migrate around existing authority");

    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("reload preserved availability"),
        authoritative
    );
    assert!(
        !manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .get(&instance_id)
            .expect("catalogued instance after migration")
            .pinned
    );
    let attachments = manager.attachments.lock().await;
    assert!(attachments.attachments_for(&project_path).is_empty());
    assert!(attachments.is_stopped(&project_path));
    assert_eq!(
        attachments.snapshot().instance_owner(&project_path),
        Some(instance_id)
    );
}

#[tokio::test]
async fn completed_migration_rejects_uncatalogued_attachment_authority_before_reconciliation() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("invalid-attachment-authority");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "invalid-authority").await;
    let uncatalogued: ProjectInstanceId = "00000000-0000-4000-8000-000000000999"
        .parse()
        .expect("parse uncatalogued project instance");
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.replace_project(
            &project_path,
            vec![Attachment {
                project_path: project_path.clone(),
                source: AttachmentSource::Pin,
                created_at: SystemTime::now(),
            }],
            false,
        );
        attachments.set_instance_owner(&project_path, uncatalogued);
    }
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("publish completed migration marker");
    let catalog_before = manager.publication.registry().lock().await.clone();
    let attachments_before = manager.attachments.lock().await.snapshot();

    let error = manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect_err("uncatalogued attachment authority must block startup recovery");

    assert!(format!("{error:#}").contains("uncatalogued project instance"));
    assert_eq!(*manager.publication.registry().lock().await, catalog_before);
    assert_eq!(
        manager.attachments.lock().await.snapshot(),
        attachments_before
    );
}

#[tokio::test]
async fn completed_migration_isolates_malformed_availability_to_its_project() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("malformed-availability-authority");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "malformed-availability").await;
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("publish completed migration marker");
    let availability_file = availability_path(&availability_data_dir, instance_id);
    std::fs::create_dir_all(
        availability_file
            .parent()
            .expect("availability file has a parent directory"),
    )
    .expect("create availability parent directory");
    let malformed = b"{ malformed availability";
    std::fs::write(&availability_file, malformed).expect("write malformed availability");
    let catalog_before = manager.publication.registry().lock().await.clone();
    let attachments_before = manager.attachments.lock().await.snapshot();

    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("shared startup is independent of this policy");
    manager
        .ensure_project_verified(instance_id)
        .await
        .expect_err("malformed policy must still block this project");
    assert!(manager.project_verification_pending(instance_id));
    assert!(
        manager
            .availability_authorizes_start(instance_id)
            .await
            .is_err()
    );
    assert_eq!(*manager.publication.registry().lock().await, catalog_before);
    assert_eq!(
        manager.attachments.lock().await.snapshot(),
        attachments_before
    );
    assert_eq!(
        std::fs::read(availability_file).expect("read preserved malformed availability"),
        malformed
    );
}

#[tokio::test]
async fn complete_replay_requires_the_compatibility_target_before_clear() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("compatibility-phase-replay");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "compatibility-phase").await;
    let catalog = manager.publication.registry().lock().await.clone();
    let attachment_base = manager.attachments.lock().await.snapshot();
    let mut attachment_target = attachment_base.clone();
    attachment_target.replace_project(
        &project_path,
        vec![Attachment {
            project_path: project_path.clone(),
            source: AttachmentSource::Pin,
            created_at: SystemTime::now(),
        }],
        false,
    );
    let transaction = LifecycleTransaction::new(
        LifecycleTransactionKind::LifecycleMutation,
        SystemTime::now(),
        Some(
            CatalogTransactionImages::new(catalog.clone(), catalog)
                .expect("prepare stable catalog images"),
        ),
        Vec::new(),
        AttachmentTransactionImages::new(attachment_base.clone(), attachment_target),
    )
    .expect("prepare compatibility replay transaction");
    let replay =
        journal_transaction_at_phase(&manager, &transaction, LifecycleTransactionPhase::Complete)
            .await;

    let publication_guard = manager.publication.lock().await;
    let error = manager
        .apply_lifecycle_transaction_locked(&publication_guard, &replay)
        .await
        .expect_err("rolled-back compatibility state must block journal clear");

    assert!(format!("{error:#}").contains("compatibility target is not authoritative"));
    assert_eq!(manager.attachments.lock().await.snapshot(), attachment_base);
    assert_eq!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("reload blocked complete journal")
            .expect("blocked complete journal remains")
            .phase(),
        LifecycleTransactionPhase::Complete
    );
}

#[tokio::test]
async fn recreated_worktree_does_not_inherit_path_keyed_lifecycle_evidence() {
    let dir = tempdir().expect("create temporary directory");
    let repository = dir.path().join("repository");
    std::fs::create_dir(&repository).expect("create repository");
    git(&repository, &["init", "-b", "main"]);
    git(&repository, &["config", "user.name", "locald tests"]);
    git(
        &repository,
        &["config", "user.email", "locald@example.test"],
    );
    std::fs::write(repository.join("README.md"), "fixture\n").expect("write fixture");
    std::fs::write(
        repository.join("locald.toml"),
        r#"[project]
name = "replacement"
domain = "replacement.localhost"

[services.web]
type = "worker"
command = "unused-by-test-factory"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write project config");
    git(&repository, &["add", "README.md", "locald.toml"]);
    git(&repository, &["commit", "-m", "initial"]);

    let worktree = dir.path().join("worktree");
    let worktree_arg = worktree.to_str().expect("UTF-8 worktree path");
    git(
        &repository,
        &["worktree", "add", "-b", "first", worktree_arg],
    );
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let first_instance = catalog
        .register_project(
            Registry::discover(std::fs::canonicalize(&worktree).expect("canonical first worktree"))
                .await
                .expect("discover first worktree"),
            Some("first".to_owned()),
        )
        .expect("register first worktree");

    git(&repository, &["worktree", "remove", worktree_arg]);
    git(&repository, &["worktree", "prune"]);
    git(
        &repository,
        &["worktree", "add", "-b", "second", worktree_arg],
    );
    let canonical = std::fs::canonicalize(&worktree).expect("canonical replacement worktree");
    let replacement_instance = catalog
        .register_project(
            Registry::discover(canonical.clone())
                .await
                .expect("discover replacement worktree"),
            Some("replacement".to_owned()),
        )
        .expect("register replacement worktree");
    assert_ne!(first_instance, replacement_instance);
    catalog.save().await.expect("save replacement catalog");

    let mut attachment_store = AttachmentStore::new(dir.path().join("attachments.json"));
    attachment_store.replace_project(
        &canonical,
        vec![
            Attachment {
                project_path: canonical.clone(),
                source: AttachmentSource::Runtime,
                created_at: SystemTime::now(),
            },
            Attachment {
                project_path: canonical.clone(),
                source: AttachmentSource::Pin,
                created_at: SystemTime::now(),
            },
            Attachment {
                project_path: canonical.clone(),
                source: AttachmentSource::CLI {
                    pid: std::process::id(),
                },
                created_at: SystemTime::now(),
            },
        ],
        true,
    );
    attachment_store.set_instance_owner(&canonical, first_instance);

    let availability_data_dir = dir.path().join("availability-data");
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(attachment_store)),
        None,
        availability_data_dir.clone(),
    )
    .expect("create replacement manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let status = manager
        .project_status(&canonical)
        .await
        .expect("inspect replacement before semantic activity");
    assert_eq!(status.project_name.as_deref(), Some("replacement"));
    assert!(status.attachments.is_empty());
    assert!(!status.is_running);
    let listed = manager
        .project_list(None)
        .await
        .expect("list replacement before semantic activity");
    let replacement_entry = listed
        .iter()
        .find(|entry| entry.project_path == canonical)
        .expect("replacement project is listed");
    assert!(replacement_entry.attachments.is_empty());
    assert_eq!(replacement_entry.section, ProjectSection::Recent);
    assert!(!replacement_entry.is_running);

    manager
        .project_force_start(canonical.clone())
        .await
        .expect("start replacement instance");

    let mut replacement = AvailabilityStore::load(&availability_data_dir, replacement_instance)
        .await
        .expect("load replacement availability");
    let snapshot = replacement
        .snapshot()
        .await
        .expect("read replacement availability");
    assert!(!snapshot.always_on());
    assert!(!snapshot.is_paused());
    assert_eq!(snapshot.demands().len(), 1);
    assert_eq!(
        snapshot.demands()[0].key().kind(),
        locald_core::DemandKind::ManualCli
    );
    let attachments = manager.attachments.lock().await;
    assert!(attachments.attachments_for(&canonical).is_empty());
    assert!(!attachments.is_stopped(&canonical));
    assert_eq!(attachments.snapshot().instance_owner(&canonical), None);
}

#[tokio::test]
async fn initial_config_publication_rejects_a_recreated_worktree() {
    let dir = tempdir().expect("create temporary directory");
    let repository = dir.path().join("publication-race-repository");
    std::fs::create_dir(&repository).expect("create publication race repository");
    git(&repository, &["init", "-b", "main"]);
    git(&repository, &["config", "user.name", "locald tests"]);
    git(
        &repository,
        &["config", "user.email", "locald@example.test"],
    );
    std::fs::write(repository.join("README.md"), "fixture\n")
        .expect("write publication race fixture");
    write_availability_worker_config(
        &repository,
        "publication-race",
        "publication-race.localhost",
        &["web"],
    );
    git(&repository, &["add", "README.md", "locald.toml"]);
    git(&repository, &["commit", "-m", "initial"]);

    let worktree = dir.path().join("publication-race-worktree");
    let worktree_arg = worktree.to_str().expect("UTF-8 worktree path");
    git(
        &repository,
        &["worktree", "add", "-b", "first", worktree_arg],
    );
    let initial_discovery =
        Registry::discover(std::fs::canonicalize(&worktree).expect("canonical first worktree"))
            .await
            .expect("discover first worktree");
    let initial_instance = match initial_discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved.identity.project_instance_id,
        ProjectDiscovery::NonGit { .. } => panic!("linked worktree must have Git identity"),
    };

    let catalog = Registry::with_path(dir.path().join("catalog.json"));
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        dir.path().join("availability-data"),
    )
    .expect("create publication race manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    let domain_index_before = manager.domain_index().snapshot();
    let reached = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    manager.set_pause_hook(
        HookPoint::ConfigPublication,
        ConfigPublicationHook {
            reached: reached.clone(),
            resume: resume.clone(),
        },
    );

    let start = tokio::spawn({
        let manager = manager.clone();
        let worktree = worktree.clone();
        async move { manager.start(worktree, None, false).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), reached.notified())
        .await
        .expect("initial config reaches the publication boundary");

    git(&repository, &["worktree", "remove", worktree_arg]);
    git(&repository, &["worktree", "prune"]);
    git(
        &repository,
        &["worktree", "add", "-b", "second", worktree_arg],
    );
    let replacement_discovery = Registry::discover(
        std::fs::canonicalize(&worktree).expect("canonical replacement worktree"),
    )
    .await
    .expect("discover replacement worktree");
    let replacement_instance = match replacement_discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved.identity.project_instance_id,
        ProjectDiscovery::NonGit { .. } => panic!("replacement must have Git identity"),
    };
    assert_ne!(replacement_instance, initial_instance);
    resume.notify_one();

    let error = tokio::time::timeout(std::time::Duration::from_secs(2), start)
        .await
        .expect("initial config publication returns promptly")
        .expect("initial config task joins")
        .expect_err("recreated worktree must supersede initial config publication");
    assert!(format!("{error:#}").contains("identity changed while loading configuration"));
    let catalog = manager.publication.registry().lock().await;
    assert!(catalog.instances.is_empty());
    drop(catalog);
    assert!(manager.services.lock().await.is_empty());
    assert_eq!(manager.domain_index().snapshot(), domain_index_before);
}

#[tokio::test]
async fn initial_config_publication_journals_catalog_with_idle_availability() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("initial-registration-project");
    std::fs::create_dir_all(&project_path).expect("create initial project");
    write_availability_worker_config(
        &project_path,
        "initial-registration",
        "initial-registration.localhost",
        &["web"],
    );
    let availability_data_dir = dir.path().join("availability-data");
    let catalog_path = dir.path().join("catalog.json");
    let attachments_path = dir.path().join("attachments.json");
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::with_path(catalog_path.clone()))),
        Arc::new(Mutex::new(AttachmentStore::new(attachments_path.clone()))),
        None,
        availability_data_dir.clone(),
    )
    .expect("create initial registration manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("seed completed migration authority");

    let (instance_id, pending) = manager
        .start_runtime(
            project_path.clone(),
            None,
            false,
            ConfigPhysicalIdentity::NonGit,
        )
        .await
        .expect("publish initial config without its caller demand");

    assert!(catalog_path.exists());
    assert!(availability_path(&availability_data_dir, instance_id).exists());
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect completed initial journal")
            .is_none()
    );
    drop(pending);

    let catalog = Registry::load_from_paths_for_lifecycle_recovery(
        locald_core::CatalogPaths::for_data_dir(dir.path()),
        false,
    )
    .await
    .expect("reload exact initial catalog");
    let mut attachments = AttachmentStore::new(attachments_path);
    attachments
        .load_exact()
        .await
        .expect("reload exact initial compatibility state");
    let mut fresh = ProcessManager::new_with_availability_data_dir(
        dir.path().join("fresh-notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(attachments)),
        None,
        availability_data_dir.clone(),
    )
    .expect("create fresh initial registration manager");
    fresh.set_host_syncer(MockHostSetWriter::noop());
    fresh
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("recover crash boundary between registration and first demand");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load recovered idle availability");
    let snapshot = availability
        .snapshot()
        .await
        .expect("read recovered idle availability");
    assert!(snapshot.demands().is_empty());
    assert!(!snapshot.always_on());
    assert!(!snapshot.is_paused());
    assert_eq!(snapshot.trusted_launch_path(), None);
    assert!(!snapshot.desired_up_at(SystemTime::now()));
}

#[tokio::test]
async fn completed_migration_keeps_project_closed_when_its_availability_is_missing() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("missing-v2-availability-project");
    let (manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "missing-v2-availability").await;
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("publish completed migration marker");
    let catalog_before = manager.publication.registry().lock().await.clone();
    let attachments_before = manager.attachments.lock().await.snapshot();

    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("shared startup does not need this policy");
    let recovery_error = manager
        .ensure_project_verified(instance_id)
        .await
        .expect_err("missing policy cannot be reconstructed from mirrors");
    assert!(manager.project_verification_pending(instance_id));
    assert!(
        manager
            .availability_authorizes_start(instance_id)
            .await
            .is_err()
    );
    assert!(format!("{recovery_error:#}").contains("availability policy is missing"));
    assert!(format!("{recovery_error:#}").contains(&instance_id.to_string()));
    assert_eq!(*manager.publication.registry().lock().await, catalog_before);
    assert_eq!(
        manager.attachments.lock().await.snapshot(),
        attachments_before
    );
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn compatibility_mutation_cannot_reconstruct_missing_post_migration_authority() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("missing-compatibility-authority-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "missing-compatibility-authority").await;
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("publish completed migration marker");
    let catalog_before = manager.publication.registry().lock().await.clone();
    let attachments_before = manager.attachments.lock().await.snapshot();

    let error = manager
        .project_force_start(project_path)
        .await
        .expect_err("legacy start cannot synthesize missing v2 authority");
    let message = format!("{error:#}");
    assert!(message.contains("missing availability state after lifecycle-v2 migration"));
    assert!(message.contains(&instance_id.to_string()));
    assert_eq!(*manager.publication.registry().lock().await, catalog_before);
    assert_eq!(
        manager.attachments.lock().await.snapshot(),
        attachments_before
    );
    assert!(!availability_path(&availability_data_dir, instance_id).exists());
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect lifecycle journal after rejected mutation")
            .is_none()
    );
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn registry_list_preserves_saved_entries_when_git_discovery_fails() {
    let dir = tempdir().expect("create temporary directory");
    let repository = dir.path().join("registry-list-repository");
    std::fs::create_dir(&repository).expect("create registry-list repository");
    git(&repository, &["init", "-b", "main"]);
    git(&repository, &["config", "user.name", "locald tests"]);
    git(
        &repository,
        &["config", "user.email", "locald@example.test"],
    );
    std::fs::write(repository.join("README.md"), "fixture\n").expect("write registry-list fixture");
    git(&repository, &["add", "README.md"]);
    git(&repository, &["commit", "-m", "initial"]);

    let worktree = dir.path().join("registry-list-worktree");
    let worktree_arg = worktree
        .to_str()
        .expect("UTF-8 registry-list worktree path");
    git(
        &repository,
        &["worktree", "add", "-b", "registry-list", worktree_arg],
    );
    let worktree = std::fs::canonicalize(worktree).expect("canonical registry-list worktree");
    let healthy = dir.path().join("healthy-project");
    std::fs::create_dir(&healthy).expect("create healthy project");
    let healthy = std::fs::canonicalize(healthy).expect("canonical healthy project");

    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let broken_instance = catalog
        .register_project(
            Registry::discover(worktree.clone())
                .await
                .expect("discover registry-list worktree"),
            Some("saved-worktree".to_owned()),
        )
        .expect("register registry-list worktree");
    assert!(catalog.pin_project(&worktree));
    catalog
        .register_project(
            Registry::discover(healthy.clone())
                .await
                .expect("discover healthy project"),
            Some("healthy".to_owned()),
        )
        .expect("register healthy project");
    catalog.save().await.expect("persist registry-list catalog");
    let saved_entries = catalog.project_entries();
    let saved_worktree = saved_entries
        .iter()
        .find(|entry| entry.path == worktree)
        .expect("saved worktree entry")
        .clone();

    let registry = Arc::new(Mutex::new(catalog));
    let manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create registry-list manager");
    let catalog_before = registry.lock().await.clone();

    let git_locator =
        std::fs::read_to_string(worktree.join(".git")).expect("read linked-worktree Git locator");
    let git_admin = PathBuf::from(
        git_locator
            .trim()
            .strip_prefix("gitdir: ")
            .expect("linked-worktree locator prefix"),
    );
    std::fs::rename(&git_admin, git_admin.with_extension("unavailable"))
        .expect("make linked-worktree Git metadata unavailable");
    let discovery_error = Registry::discover(worktree.clone())
        .await
        .expect_err("broken linked worktree discovery fails");
    assert!(format!("{discovery_error:#}").contains("git worktree repair"));

    let listed = manager
        .registry_list()
        .await
        .expect("list retains saved entries when one discovery fails");
    assert!(listed.contains(&saved_worktree));
    let listed_healthy = listed
        .iter()
        .find(|entry| entry.path == healthy)
        .expect("healthy sibling remains visible");
    assert_eq!(listed_healthy.name.as_deref(), Some("healthy"));
    assert!(!listed_healthy.pinned);
    assert_eq!(*registry.lock().await, catalog_before);
    assert!(
        registry
            .lock()
            .await
            .instances
            .contains_key(&broken_instance)
    );

    let status = manager
        .project_status(&worktree)
        .await
        .expect("status retains saved identity when discovery fails");
    assert_eq!(status.project_path, worktree);
    assert_eq!(status.project_name.as_deref(), Some("saved-worktree"));
    assert!(!status.is_running);

    let projects = manager
        .project_list(Some(ProjectFilter::All))
        .await
        .expect("project list retains all saved entries when discovery fails");
    let listed_worktree = projects
        .iter()
        .find(|entry| entry.project_path == worktree)
        .expect("broken saved worktree remains in project list");
    assert_eq!(
        listed_worktree.project_name.as_deref(),
        Some("saved-worktree")
    );
    assert_eq!(listed_worktree.section, ProjectSection::AlwaysOn);
    assert!(
        projects.iter().any(|entry| entry.project_path == healthy),
        "healthy sibling remains in the project list"
    );

    let mutation_error = manager
        .registry_unpin(&worktree)
        .await
        .expect_err("lifecycle mutation remains fail-closed");
    assert!(format!("{mutation_error:#}").contains("git worktree repair"));
}

#[tokio::test]
async fn registry_pin_projects_always_on_without_pin_attachment() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("registry-pin-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "registry-pin").await;
    write_availability_worker_config(
        &project_path,
        "registry-pin",
        "registry-pin.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    manager
        .registry_pin(&project_path)
        .await
        .expect("pin project");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load pin availability");
    assert!(
        availability
            .snapshot()
            .await
            .expect("read pin policy")
            .always_on()
    );
    let attachments = manager.attachments.lock().await;
    assert!(
        !attachments
            .attachments_for(&project_path)
            .iter()
            .any(|attachment| matches!(&attachment.source, AttachmentSource::Pin))
    );
    drop(attachments);
    let entry = manager
        .project_list(None)
        .await
        .expect("list pinned project")
        .into_iter()
        .find(|entry| entry.project_path == ProcessManager::canonicalize_path(&project_path))
        .expect("pinned project entry");
    assert_eq!(entry.section, ProjectSection::AlwaysOn);
}

#[tokio::test]
async fn legacy_pin_attachment_maps_owner_only_pause_to_always_on_policy() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("legacy-pin-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "legacy-pin").await;
    write_availability_worker_config(
        &project_path,
        "legacy-pin",
        "legacy-pin.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("seed completed migration authority");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load legacy pin availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed demand before pause");
    availability
        .pause_project()
        .await
        .expect("seed paused policy");
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.replace_project(&project_path, Vec::new(), true);
        attachments.set_instance_owner(&project_path, instance_id);
    }

    manager
        .project_attach(project_path.clone(), AttachmentSource::Pin)
        .await
        .expect("legacy Pin attach enables Always On");

    let enabled = availability
        .snapshot()
        .await
        .expect("read enabled Always On policy");
    assert!(enabled.always_on());
    assert!(!enabled.is_paused());
    let compatibility = manager.attachments.lock().await.snapshot();
    assert!(!compatibility.project(&project_path).manually_stopped);
    assert_eq!(compatibility.instance_owner(&project_path), None);
    assert!(compatibility.project(&project_path).attachments.is_empty());

    manager
        .project_detach(project_path.clone(), Some(AttachmentSource::Pin))
        .await
        .expect("legacy Pin detach disables Always On");

    assert!(
        !availability
            .snapshot()
            .await
            .expect("read disabled Always On policy")
            .always_on()
    );
    assert!(
        !manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .get(&instance_id)
            .expect("catalogued legacy Pin project")
            .pinned
    );
}

#[tokio::test]
async fn managed_runtime_identity_recovers_late_readiness_without_catalog_revision_change() {
    let dir = tempdir().expect("create late readiness directory");
    let project_path = dir.path().join("late-readiness-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "late-readiness",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load late readiness availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable late readiness Always On");
    let attempted_configuration_revision = manager
        .publication
        .registry()
        .lock()
        .await
        .replace_configuration_projection(instance_id, [], [])
        .expect("admit the configuration whose runtime is still becoming ready");

    let mut prior_service =
        availability_test_service(instance_id, "late-readiness", &project_path, false);
    prior_service.controller_generation = 1;
    prior_service.sticky_port = Some(3000);
    prior_service.health_status = HealthStatus::Starting;
    manager
        .services
        .lock()
        .await
        .insert_display("late-readiness:web".to_owned(), prior_service);
    let runtime_identity_before_action = manager.availability_runtime_identity(instance_id).await;

    let mut service =
        availability_test_service(instance_id, "late-readiness", &project_path, false);
    service.controller_generation = 2;
    service.sticky_port = Some(3000);
    service.health_status = HealthStatus::Starting;
    let controller = match &service.runtime_state {
        ServiceRuntime::Controller(controller) => controller.clone(),
        ServiceRuntime::None => panic!("late readiness fixture has a controller"),
    };
    let requirement =
        ReadinessRequirement::for_service(&service.service_config, service.sticky_port)
            .expect("derive late readiness requirement");
    manager
        .services
        .lock()
        .await
        .insert_display("late-readiness:web".to_owned(), service);
    let attempted_runtime_identity = manager.availability_runtime_identity(instance_id).await;
    assert_eq!(
        attempted_runtime_identity.configuration_revision,
        Some(attempted_configuration_revision)
    );
    assert_eq!(
        attempted_runtime_identity.configuration_revision,
        runtime_identity_before_action.configuration_revision,
        "a managed-only change leaves the catalog configuration revision unchanged"
    );
    assert_ne!(
        attempted_runtime_identity, runtime_identity_before_action,
        "the managed service projection independently identifies the attempted runtime"
    );
    manager
        .finish_availability_action_locked(
            &mut availability,
            instance_id,
            ConvergenceDecision::EnsureUp,
            AvailabilityActionFinalization {
                result: Err(anyhow::anyhow!("seed late readiness failure")),
                attempted_runtime_identity: Some(attempted_runtime_identity),
                clear_on_success: true,
            },
            None,
        )
        .await
        .expect_err("seed late readiness convergence failure");

    assert!(
        manager
            .publish_successful_readiness_probe("web", instance_id, &controller, &requirement,)
            .await,
        "the late successful probe updates the owned runtime"
    );
    assert_eq!(
        manager.availability.retry_deadline(instance_id),
        Some(clock.time() + Duration::from_secs(30)),
        "late readiness leaves the authoritative retry schedule intact for cleanup convergence"
    );

    let status = manager
        .project_status(&project_path)
        .await
        .expect("read late readiness status")
        .availability
        .expect("late readiness availability status");
    assert_eq!(status.state, ProjectLifecycleState::Ready);
    assert_eq!(status.last_error, None);
    assert_eq!(status.next_transition_at, None);
    assert!(
        status
            .reasons
            .iter()
            .all(|reason| reason.code != "convergence_failed"),
        "a fully ready desired runtime no longer advertises the stale failure"
    );
    assert_eq!(
        AvailabilityStore::load(&availability_data_dir, instance_id)
            .await
            .expect("reload late readiness availability")
            .snapshot()
            .await
            .expect("read durable late readiness state")
            .last_convergence_error(),
        Some("seed late readiness failure"),
        "status becomes truthful before the immediate convergence pass clears durable history"
    );
}

#[tokio::test]
async fn legacy_start_resumes_a_paused_managed_project() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("start-paused-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "start-paused").await;
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "start-paused"
domain = "start-paused.localhost"

[services.web]
type = "worker"
command = "sleep 30"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write paused project config");
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load project availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("acquire manual demand");
    availability.pause_project().await.expect("pause project");
    let paused_generation = availability
        .snapshot()
        .await
        .expect("load paused availability")
        .activity_generation();

    manager
        .start(project_path.clone(), None, false)
        .await
        .expect("legacy Start resumes paused availability");

    let resumed = availability
        .snapshot()
        .await
        .expect("load resumed availability");
    assert_eq!(resumed.activity_generation(), paused_generation + 1);
    assert!(!resumed.is_paused());
    assert!(
        resumed
            .demands()
            .iter()
            .any(|demand| { demand.key().kind() == locald_core::DemandKind::ManualCli })
    );
    assert!(
        manager
            .get_service_controller("start-paused:web")
            .await
            .is_some()
    );
    assert!(
        manager
            .watch_cleanup
            .has_watcher(&ProcessManager::canonicalize_path(&project_path))
            .await
    );
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("start-paused.localhost")
            .is_some()
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up resumed project");
}

#[tokio::test]
async fn new_attachment_resumes_a_service_stop_while_owner_renewal_preserves_it() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("attachment-service-stop-project");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "attachment-service-stop").await;
    write_availability_worker_config(
        &project_path,
        "attachment-service-stop",
        "attachment-service-stop.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let first_owner = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "window-a".to_owned(),
        pid: None,
    };

    manager
        .project_attach(project_path.clone(), first_owner.clone())
        .await
        .expect("attach first owner");
    manager
        .stop("attachment-service-stop:web")
        .await
        .expect("stop service under first owner");
    manager
        .project_attach(project_path.clone(), first_owner.clone())
        .await
        .expect("renew existing owner");
    assert!(
        manager
            .get_service_controller("attachment-service-stop:web")
            .await
            .is_none(),
        "passive owner renewal preserves the one-off service stop"
    );
    assert!(
        manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(
                instance_id,
                "attachment-service-stop:web"
            ))
    );

    manager
        .project_detach(project_path.clone(), Some(first_owner))
        .await
        .expect("detach first owner");
    manager
        .project_attach(
            project_path.clone(),
            AttachmentSource::Editor {
                name: "Code".to_owned(),
                id: "window-b".to_owned(),
                pid: None,
            },
        )
        .await
        .expect("new owner resumes automatic service management");
    assert!(
        manager
            .get_service_controller("attachment-service-stop:web")
            .await
            .is_some()
    );
    assert!(
        !manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(
                instance_id,
                "attachment-service-stop:web"
            ))
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up attachment service-stop project");
}

#[tokio::test]
async fn availability_convergence_first_pause_cancels_in_flight_legacy_start() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("pause-race-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "pause-race").await;
    write_unready_availability_worker_config(
        &project_path,
        "pause-race",
        "pause-race.localhost",
        &["web"],
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::unready_start(entered.clone(), None, stop_count.clone()),
    );

    let start_manager = manager.clone();
    let start_path = project_path.clone();
    let start = tokio::spawn(async move { start_manager.start(start_path, None, false).await });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, entered.notified())
        .await
        .expect("startup reaches blocking controller");

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        manager.project_pause_availability(&project_path),
    )
    .await
    .expect("pause cancels startup promptly")
    .expect("pause convergence succeeds");
    tokio::time::timeout(std::time::Duration::from_secs(1), start)
        .await
        .expect("cancelled start returns promptly")
        .expect("start task joins")
        .expect("superseded start converges to pause");

    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("pause-race:web")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn legacy_attach_renews_its_owner_during_prepare() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("attach-renew-prepare-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "attach-renew-prepare").await;
    write_availability_worker_config(
        &project_path,
        "attach-renew-prepare",
        "attach-renew-prepare.localhost",
        &["web"],
    );
    let source = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "window-a".to_owned(),
        pid: None,
    };
    let demand = availability_demand_for_attachment_source(&source)
        .expect("derive editor demand")
        .expect("editor owns an availability demand");
    let original_attachment_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.replace_project(
            &project_path,
            vec![Attachment {
                project_path: project_path.clone(),
                source: source.clone(),
                created_at: original_attachment_time,
            }],
            false,
        );
        attachments.set_instance_owner(&project_path, instance_id);
        attachments
            .save()
            .await
            .expect("persist original editor owner");
    }
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load attach renewal availability");
    availability
        .ensure_demand(demand.clone())
        .await
        .expect("seed editor demand");
    let original_expiry = availability
        .snapshot()
        .await
        .expect("read original editor demand")
        .demands()
        .iter()
        .find(|lease| lease.key() == &demand)
        .and_then(locald_core::DemandLease::expires_at)
        .expect("editor demand has an expiry");
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    let start_count = Arc::new(AtomicUsize::new(0));
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::blocking_prepare(
            prepare_entered.clone(),
            release_prepare.clone(),
            start_count.clone(),
            stop_count.clone(),
        ),
    );
    let convergence = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager
                .converge_managed_instance(instance_id, None, false, true)
                .await
        }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        prepare_entered.notified(),
    )
    .await
    .expect("editor-owned startup reaches blocking prepare");

    let renewal = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        let source = source.clone();
        async move { manager.project_attach(project_path, source).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            let renewed_expiry = availability
                .snapshot()
                .await
                .expect("observe renewed editor demand")
                .demands()
                .iter()
                .find(|lease| lease.key() == &demand)
                .and_then(locald_core::DemandLease::expires_at);
            let renewed_attachment = manager
                .attachments
                .lock()
                .await
                .attachments_for(&project_path)
                .iter()
                .find(|attachment| attachment.source == source)
                .map(|attachment| attachment.created_at);
            if renewed_expiry.is_some_and(|expires_at| expires_at > original_expiry)
                && renewed_attachment
                    .is_some_and(|created_at| created_at > original_attachment_time)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("same-owner attachment renewal publishes while prepare is blocked");
    assert!(!renewal.is_finished());
    release_prepare.notify_one();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        convergence
            .await
            .expect("editor startup convergence task joins")
            .expect("renewed editor owner authorizes startup");
        renewal
            .await
            .expect("editor renewal task joins")
            .expect("editor renewal converges");
    })
    .await
    .expect("editor renewal and startup finish promptly");
    assert_eq!(start_count.load(Ordering::SeqCst), 1);
    assert_eq!(stop_count.load(Ordering::SeqCst), 0);
    assert!(
        manager
            .get_service_controller("attach-renew-prepare:web")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn shutdown_gate_rejects_an_attachment_write_queued_before_teardown() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("shutdown-attachment-project");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "shutdown-attachment").await;
    let transition_guard = manager.attachment_transition_lock.lock().await;
    let attach_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move {
            manager
                .project_attach(
                    project_path,
                    AttachmentSource::Editor {
                        name: "vscode".to_owned(),
                        id: "shutdown-window".to_owned(),
                        pid: Some(std::process::id()),
                    },
                )
                .await
        }
    });
    tokio::task::yield_now().await;

    let shutdown_task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.shutdown().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !manager.is_shutting_down() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown publishes its attachment gate");
    drop(transition_guard);

    let error = attach_task
        .await
        .expect("join queued attachment")
        .expect_err("queued attachment is rejected after shutdown begins");
    assert!(error.downcast_ref::<DaemonShuttingDown>().is_some());
    shutdown_task
        .await
        .expect("join shutdown")
        .expect("finish shutdown");
    assert!(manager.attachments.lock().await.all_projects().is_empty());
}

#[tokio::test]
async fn explicit_legacy_stop_retires_pending_restore_evidence() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("legacy-stop-project");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "legacy-stop").await;
    manager
        .state_manager
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "legacy-stop:web".to_owned(),
                config: test_config_with_domain("legacy-stop", "legacy-stop.localhost"),
                path: project_path.clone(),
                pid: None,
                process_identity: None,
                container_id: None,
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
                health_source: HealthSource::None,
            }],
        })
        .await
        .expect("persist legacy stop intent");
    let restore_plan = manager
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile legacy stop evidence");

    manager
        .stop_project(&project_path)
        .await
        .expect("explicitly stop legacy project");
    manager.restore_policy_owned_projects(restore_plan).await;

    assert!(
        manager
            .state_manager
            .load()
            .await
            .expect("reload stopped legacy state")
            .services
            .is_empty()
    );
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn stale_runtime_reconciliation_does_not_register_unseen_replacement_worktree() {
    let dir = tempdir().expect("create temporary directory");
    let repository = dir.path().join("legacy-repository");
    std::fs::create_dir(&repository).expect("create legacy repository");
    git(&repository, &["init", "-b", "main"]);
    git(&repository, &["config", "user.name", "locald tests"]);
    git(
        &repository,
        &["config", "user.email", "locald@example.test"],
    );
    std::fs::write(repository.join("README.md"), "fixture\n").expect("write fixture");
    std::fs::write(
        repository.join("locald.toml"),
        r#"[project]
name = "legacy-recreated"
domain = "legacy-recreated.localhost"

[services.web]
type = "worker"
command = "unused-by-test-factory"
"#,
    )
    .expect("write legacy config");
    git(&repository, &["add", "README.md", "locald.toml"]);
    git(&repository, &["commit", "-m", "initial"]);

    let worktree = dir.path().join("legacy-worktree");
    let worktree_arg = worktree.to_str().expect("UTF-8 legacy worktree path");
    git(
        &repository,
        &["worktree", "add", "-b", "first", worktree_arg],
    );
    let canonical_worktree =
        std::fs::canonicalize(&worktree).expect("canonical first legacy worktree");
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let stale_instance = catalog
        .register_project(
            Registry::discover(canonical_worktree.clone())
                .await
                .expect("discover first legacy worktree"),
            Some("legacy-recreated".to_owned()),
        )
        .expect("register first legacy worktree");
    catalog.save().await.expect("persist stale legacy catalog");

    git(&repository, &["worktree", "remove", worktree_arg]);
    git(&repository, &["worktree", "prune"]);
    git(
        &repository,
        &["worktree", "add", "-b", "second", worktree_arg],
    );
    let replacement_discovery = Registry::discover(
        std::fs::canonicalize(&worktree).expect("canonical replacement worktree"),
    )
    .await
    .expect("discover unseen replacement identity");
    let mut expected_catalog = catalog.clone();
    let replacement_instance = expected_catalog
        .register_project(replacement_discovery, Some("legacy-recreated".to_owned()))
        .expect("derive replacement identity");
    assert_ne!(replacement_instance, stale_instance);

    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    state_manager
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "legacy-recreated:web".to_owned(),
                config: test_config_with_domain("legacy-recreated", "legacy-recreated.localhost"),
                path: canonical_worktree,
                pid: None,
                process_identity: None,
                container_id: None,
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
                health_source: HealthSource::None,
            }],
        })
        .await
        .expect("persist unregistered replacement evidence");
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        state_manager,
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        dir.path().join("availability-data"),
    )
    .expect("create stale-catalog process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let restore_plan = manager
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile stale worktree evidence");
    manager.restore_policy_owned_projects(restore_plan).await;

    assert!(manager.services.lock().await.is_empty());
    let registry = manager.publication.registry().lock().await;
    assert!(registry.instances.contains_key(&stale_instance));
    assert!(!registry.instances.contains_key(&replacement_instance));
}

#[test]
fn domain_resume_target_check_includes_the_service_name() {
    let instance_id = test_instance_id();
    let domain: DomainName = "resume.localhost".parse().expect("valid test domain");
    let initial_target = DomainTarget::Service {
        project_instance_id: instance_id,
        service_name: Some("resume:web".to_owned()),
        primary: true,
    };
    let replacement = DomainIndex::default()
        .replacing_instance(
            instance_id,
            [DomainClaim::service(
                domain.clone(),
                instance_id,
                "resume:replacement".to_owned(),
            )],
        )
        .expect("install replacement target");

    assert!(
        !domain_target_remains_compatible(&replacement, &domain, &initial_target),
        "a service reassignment within the same project is a changed target"
    );
}

#[test]
fn domain_resume_target_check_allows_legacy_claim_concretization() {
    let instance_id = test_instance_id();
    let domain: DomainName = "resume.localhost".parse().expect("valid test domain");
    let initial_target = DomainTarget::Service {
        project_instance_id: instance_id,
        service_name: None,
        primary: true,
    };
    let replacement = DomainIndex::default()
        .replacing_instance(
            instance_id,
            [DomainClaim::service(
                domain.clone(),
                instance_id,
                "resume:web".to_owned(),
            )],
        )
        .expect("install concrete target");

    assert!(
        domain_target_remains_compatible(&replacement, &domain, &initial_target),
        "a legacy ownership-only claim may become a concrete service in the same project"
    );
}

#[tokio::test]
async fn semantic_origin_resolves_from_owned_domains_without_a_live_service() {
    let dir = tempdir().expect("create manager directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    let index = DomainIndex::default()
        .replacing_instance(
            instance_id,
            [
                DomainClaim::service(
                    "frame.app.localhost".parse().expect("exact frame domain"),
                    instance_id,
                    "app:frame".to_owned(),
                ),
                DomainClaim::service_pattern(
                    "*.frame.app.localhost"
                        .parse()
                        .expect("wildcard frame domain"),
                    instance_id,
                    "app:frame".to_owned(),
                    false,
                ),
            ],
        )
        .expect("install semantic domains");
    manager.publication.domain_index().store(index);

    manager.set_https_port(Some(443)).await;
    assert_eq!(
        manager
            .get_service_field("app:frame", "origin", instance_id)
            .await
            .expect("resolve standard origin"),
        "https://frame.app.localhost"
    );
    manager.set_https_port(Some(8443)).await;
    assert_eq!(
        manager
            .get_service_field("app:frame", "origin", instance_id)
            .await
            .expect("resolve sandbox origin"),
        "https://frame.app.localhost:8443"
    );
}

#[test]
fn test_get_service_domain_default() {
    let config = config_with_services(
        ProjectConfig {
            name: "myproject".to_string(),
            domain: None,
            ..Default::default()
        },
        &["web"],
    );

    assert_eq!(
        claim_domains(&config).get("myproject:web"),
        Some(&"myproject.localhost".to_owned())
    );
}

#[test]
fn test_get_service_domain_sanitizes_only_implicit_project_names() {
    let config = config_with_services(
        ProjectConfig {
            name: "My_App v2!".to_owned(),
            domain: None,
            ..Default::default()
        },
        &["web", "api"],
    );
    let claims = claim_domains(&config);

    assert_eq!(
        claims.get("My_App v2!:web"),
        Some(&"my-app-v2.localhost".to_owned())
    );
    assert_eq!(
        claims.get("My_App v2!:api"),
        Some(&"api.my-app-v2.localhost".to_owned())
    );

    let colliding = config_with_services(
        ProjectConfig {
            name: "My App v2".to_owned(),
            domain: None,
            ..Default::default()
        },
        &["web"],
    );
    assert_eq!(
        claim_domains(&colliding).get("My App v2:web"),
        Some(&"my-app-v2.localhost".to_owned())
    );
}

#[test]
fn persistent_worktree_slugs_qualify_exact_service_domains() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"
domain = "app.localhost"

[worktrees]
domain = "{{branch.last}}.{{project.domain}}"

[services.web]
command = "web"

[services.api]
command = "api"
"#,
    )
    .expect("parse compatibility config");

    let main_claims = ProcessManager::build_domain_claims(test_instance_id(), &config, None)
        .expect("primary checkout claims");
    let main_domains = main_claims
        .into_iter()
        .map(|claim| claim.domain.to_string())
        .collect::<HashSet<_>>();
    assert_eq!(
        main_domains,
        HashSet::from(["app.localhost".to_owned(), "api.app.localhost".to_owned(),])
    );

    let worktree_claims =
        ProcessManager::build_domain_claims(test_instance_id(), &config, Some("turn-trace"))
            .expect("linked worktree claims");
    let worktree_domains = worktree_claims
        .into_iter()
        .map(|claim| claim.domain.to_string())
        .collect::<HashSet<_>>();
    assert_eq!(
        worktree_domains,
        HashSet::from([
            "turn-trace.on.app.localhost".to_owned(),
            "api.turn-trace.on.app.localhost".to_owned(),
        ])
    );

    let error = ProcessManager::build_domain_claims(test_instance_id(), &config, Some("bad_slug"))
        .expect_err("invalid persisted slugs remain strict");
    assert!(
        error
            .to_string()
            .contains("invalid persistent worktree slug")
    );
}

#[test]
fn explicit_service_domains_are_relative_to_the_instance_namespace() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "v0"
domain = "v0.localhost"

[services.web]
command = "web"
domains = ["@"]

[services.frame]
command = "frame"
domains = ["frame", "*.frame", "frame-alias"]

[services.internal]
command = "internal"
domains = []
"#,
    )
    .expect("parse explicit service domains");

    let claims =
        ProcessManager::build_domain_claims(test_instance_id(), &config, Some("turn-trace"))
            .expect("build namespaced claims");
    let claims = claims
        .into_iter()
        .map(|claim| {
            let primary = matches!(claim.target, DomainTarget::Service { primary: true, .. });
            (claim.domain.to_string(), primary)
        })
        .collect::<BTreeMap<_, _>>();

    assert_eq!(
        claims,
        BTreeMap::from([
            ("frame-alias.turn-trace.on.v0.localhost".to_owned(), false,),
            ("frame.turn-trace.on.v0.localhost".to_owned(), true),
            ("turn-trace.on.v0.localhost".to_owned(), true),
            ("*.frame.turn-trace.on.v0.localhost".to_owned(), false),
        ])
    );
}

#[test]
fn explicit_service_domains_reject_non_leftmost_wildcards() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "web"
domains = ["frame.*"]
"#,
    )
    .expect("parse syntactic config");

    let error = ProcessManager::build_domain_claims(test_instance_id(), &config, None)
        .expect_err("invalid wildcard must fail before publication");
    assert!(format!("{error:#}").contains("leftmost `*.` wildcard"));
}

#[tokio::test]
async fn worktree_namespace_separates_slugs_from_divergent_service_sets() {
    let dir = tempdir().expect("create temporary directory");
    let repository = dir.path().join("repository");
    std::fs::create_dir(&repository).expect("create repository directory");
    git(&repository, &["init", "-b", "main"]);
    git(&repository, &["config", "user.name", "locald tests"]);
    git(
        &repository,
        &["config", "user.email", "locald@example.test"],
    );
    std::fs::write(
        repository.join("locald.toml"),
        r#"
[project]
name = "app"
domain = "app.localhost"

[services.web]
type = "worker"
command = "sleep 30"

[services.web.env]
PATH = "/usr/bin:/bin"

[services.api]
type = "worker"
command = "sleep 30"

[services.api.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write project config");
    git(&repository, &["add", "locald.toml"]);
    git(&repository, &["commit", "-m", "initial"]);
    let worktree = dir.path().join("turn-trace-worktree");
    git(
        &repository,
        &[
            "worktree",
            "add",
            "-b",
            "feature/api",
            worktree.to_str().expect("UTF-8 worktree path"),
        ],
    );
    std::fs::write(
        worktree.join("locald.toml"),
        r#"
[project]
name = "app"
domain = "app.localhost"

[services.web]
type = "worker"
command = "sleep 30"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write linked worktree config with a different service set");

    let catalog_path = dir.path().join("catalog.json");
    let registry = Arc::new(Mutex::new(Registry::with_path(catalog_path)));
    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());

    manager
        .apply_config(worktree.clone(), None, false)
        .await
        .expect("publish linked worktree before primary");
    manager
        .apply_config(repository.clone(), None, false)
        .await
        .expect("publish primary checkout");

    let linked_discovery = Registry::discover(worktree.clone())
        .await
        .expect("rediscover linked worktree");
    let ConfigPhysicalIdentity::Git(linked_id) =
        ConfigPhysicalIdentity::from_discovery(&linked_discovery)
    else {
        panic!("linked worktree has Git identity");
    };
    {
        let catalog = registry.lock().await;
        assert_eq!(
            catalog.instances[&linked_id].domain_slug.as_deref(),
            Some("api")
        );
        assert!(catalog.domain_index().resolve("app.localhost").is_some());
        assert!(
            catalog
                .domain_index()
                .resolve("api.app.localhost")
                .is_some()
        );
        assert!(
            catalog
                .domain_index()
                .resolve("api.on.app.localhost")
                .is_some()
        );
    }

    git(&worktree, &["checkout", "-b", "feature/renamed"]);
    manager
        .apply_config(worktree.clone(), None, false)
        .await
        .expect("republish after branch change");
    assert!(
        manager
            .resolve_service_by_domain("api.on.app.localhost")
            .await
            .is_some()
    );
    assert!(
        manager
            .resolve_service_by_domain("renamed.on.app.localhost")
            .await
            .is_none()
    );

    manager
        .stop_project(&repository)
        .await
        .expect("stop primary project");
    manager
        .stop_project(&worktree)
        .await
        .expect("stop linked project");
}

#[test]
fn test_get_service_domain_explicit() {
    let config = config_with_services(
        ProjectConfig {
            name: "myproject".to_string(),
            domain: Some("example.com".to_string()),
            ..Default::default()
        },
        &["api"],
    );

    assert_eq!(
        claim_domains(&config).get("myproject:api"),
        Some(&"api.example.com".to_owned())
    );
}

#[test]
fn test_get_service_domain_main_service() {
    let config = config_with_services(
        ProjectConfig {
            name: "shop".to_string(),
            domain: Some("shop.local".to_string()),
            ..Default::default()
        },
        &["web", "shop", "api"],
    );
    let claims = claim_domains(&config);

    assert_eq!(claims.get("shop:web"), Some(&"shop.local".to_owned()));
    assert_eq!(claims.get("shop:shop"), Some(&"shop.shop.local".to_owned()));
    assert_eq!(claims.get("shop:api"), Some(&"api.shop.local".to_owned()));
}

#[test]
fn legacy_postgres_data_blocks_namespaced_start_without_mutation() {
    let dir = tempdir().expect("create data root");
    let legacy = dir.path().join("postgres").join("app:db");
    let namespaced = dir.path().join("instances").join("db");
    std::fs::create_dir_all(&legacy).expect("create legacy data");
    std::fs::write(legacy.join("PG_VERSION"), "15").expect("write legacy marker");
    let key = ServiceKey::new(test_instance_id(), "db");

    let error = ProcessManager::ensure_postgres_resource_namespace_paths_ready(
        &key,
        "app:db",
        &namespaced,
        &legacy,
    )
    .expect_err("legacy data requires explicit adoption");

    assert!(error.to_string().contains("must be adopted"));
    assert_eq!(
        std::fs::read_to_string(legacy.join("PG_VERSION")).expect("legacy data remains"),
        "15"
    );
    assert!(!namespaced.exists());
}

#[test]
fn postgres_reset_includes_unambiguous_legacy_data() {
    let dir = tempdir().expect("create data root");
    let namespaced = dir.path().join("instances").join("db");
    let legacy = dir.path().join("postgres").join("app:db");
    std::fs::create_dir_all(&legacy).expect("create legacy data");
    let key = ServiceKey::new(test_instance_id(), "db");

    assert_eq!(
        ProcessManager::postgres_reset_data_dirs_for_paths(
            &key,
            "app:db",
            1,
            namespaced.clone(),
            legacy.clone(),
        )
        .expect("one exact service may retire its legacy data"),
        vec![namespaced, legacy]
    );
}

#[test]
fn postgres_reset_rejects_ambiguous_legacy_data() {
    let dir = tempdir().expect("create data root");
    let namespaced = dir.path().join("instances").join("db");
    let legacy = dir.path().join("postgres").join("app:db");
    std::fs::create_dir_all(&legacy).expect("create legacy data");
    let key = ServiceKey::new(test_instance_id(), "db");

    let error = ProcessManager::postgres_reset_data_dirs_for_paths(
        &key,
        "app:db",
        2,
        namespaced,
        legacy.clone(),
    )
    .expect_err("shared legacy ownership remains fail-closed");

    assert!(
        error
            .to_string()
            .contains("ambiguous across 2 project instances")
    );
    assert!(legacy.exists());
}

#[tokio::test]
async fn logs_carry_authoritative_domains_for_same_named_worktree_services() {
    let directory = tempdir().expect("create worktree log directory");
    let manager = readiness_test_manager(directory.path());
    let first_instance = test_instance_id();
    let second_instance = alternate_test_instance_id();
    let make_service = |instance_id| {
        let controller: Arc<Mutex<dyn ServiceController>> =
            Arc::new(Mutex::new(MockController::new(
                "app:workbench",
                RuntimeState {
                    pid: Some(42),
                    port: Some(3000),
                    status: ServiceState::Running,
                    health_status: HealthStatus::Healthy,
                },
            )));
        let mut service = test_service(
            test_config_with_domain("app", "app.localhost"),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::Controller(controller),
            directory.path().to_path_buf(),
        );
        service.instance_id = instance_id;
        service
    };
    let first_key = ServiceKey::new(first_instance, "workbench");
    let second_key = ServiceKey::new(second_instance, "workbench");
    {
        let mut services = manager.services.lock().await;
        services.insert(first_key.clone(), make_service(first_instance));
        services.insert(second_key.clone(), make_service(second_instance));
    }
    install_test_claim_for_instance(
        &manager,
        first_instance,
        "workbench.first.on.app.localhost",
        "app:workbench",
    );
    install_test_claim_for_instance(
        &manager,
        second_instance,
        "workbench.second.on.app.localhost",
        "app:workbench",
    );
    let entry = |timestamp, message: &str| LogEntry {
        timestamp,
        service: String::new(),
        instance_id: None,
        service_name: None,
        service_domain: None,
        stream: locald_core::ipc::LogStream::Stdout,
        message: message.to_owned(),
    };

    manager.broadcast_log(first_key, 1, entry(1, "first")).await;
    manager
        .broadcast_log(second_key, 1, entry(2, "second"))
        .await;

    let logs = manager.get_recent_logs();
    assert_eq!(logs[0].service, "app:workbench");
    assert_eq!(logs[1].service, "app:workbench");
    assert_eq!(logs[0].service_name.as_deref(), Some("workbench"));
    assert_eq!(logs[1].service_name.as_deref(), Some("workbench"));
    assert_eq!(logs[0].instance_id, Some(first_instance));
    assert_eq!(logs[1].instance_id, Some(second_instance));
    assert_eq!(
        logs[0].service_domain.as_deref(),
        Some("workbench.first.on.app.localhost")
    );
    assert_eq!(
        logs[1].service_domain.as_deref(),
        Some("workbench.second.on.app.localhost")
    );
}

#[tokio::test]
async fn logs_preserve_exact_instance_identity_when_service_domains_are_empty() {
    let directory = tempdir().expect("create domainless log directory");
    let manager = readiness_test_manager(directory.path());
    let instance_id = test_instance_id();
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.internal]
type = "worker"
command = "internal"
domains = []
"#,
    )
    .expect("parse domainless service config");
    assert!(
        ProcessManager::build_domain_claims(instance_id, &config, None)
            .expect("build domainless service claims")
            .is_empty(),
        "domains = [] must publish no canonical domain for fallback identity"
    );
    let service_config = config.services["internal"].clone();
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "app:internal",
        RuntimeState {
            pid: Some(42),
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let mut service = test_service(
        config,
        service_config,
        ServiceRuntime::Controller(controller),
        directory.path().to_path_buf(),
    );
    service.instance_id = instance_id;
    let key = ServiceKey::new(instance_id, "internal");
    manager.services.lock().await.insert(key.clone(), service);

    manager
        .broadcast_log(
            key,
            1,
            LogEntry {
                timestamp: 1,
                service: String::new(),
                instance_id: None,
                service_name: None,
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: "domainless".to_owned(),
            },
        )
        .await;

    let logs = manager.get_recent_logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].service, "app:internal");
    assert_eq!(logs[0].instance_id, Some(instance_id));
    assert_eq!(logs[0].service_name.as_deref(), Some("internal"));
    assert_eq!(logs[0].service_domain, None);
}

#[tokio::test]
async fn test_registry_clean_skips_persistence_when_catalog_is_unchanged() {
    let dir = tempdir().expect("create temporary directory");
    let catalog_path = dir.path().join("catalog.json");
    std::fs::create_dir(&catalog_path).expect("reserve catalog path as a directory");
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::with_path(catalog_path.clone())));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("create process manager");

    assert_eq!(
        manager
            .registry_clean()
            .await
            .expect("unchanged clean does not write the catalog"),
        0
    );
    assert!(catalog_path.is_dir());
}

#[tokio::test]
async fn test_registry_clean_persists_reconciliation_without_pruning() {
    let dir = tempdir().expect("create temporary directory");
    let catalog_path = dir.path().join("catalog.json");
    let project_path = dir.path().join("pinned-project");
    std::fs::create_dir(&project_path).expect("create pinned project");
    let mut catalog = Registry::with_path(catalog_path.clone());
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover pinned project");
    let instance_id = catalog
        .register_project(discovery, Some("pinned".to_owned()))
        .expect("register pinned project");
    assert!(catalog.pin_project(&project_path));
    catalog.save().await.expect("persist active pinned project");
    let registry = Arc::new(Mutex::new(catalog));
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        state_manager,
        registry,
        attachments,
        None,
    )
    .expect("create process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    std::fs::remove_dir(&project_path).expect("remove pinned project");

    assert_eq!(
        manager
            .registry_clean()
            .await
            .expect("persist reconciled presence"),
        0
    );
    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&catalog_path).expect("read reconciled catalog"))
            .expect("parse reconciled catalog");
    assert_eq!(
        persisted["instances"][instance_id.to_string()]["presence"],
        "missing"
    );
}

#[tokio::test]
async fn registry_clean_preserves_claim_and_controller_when_stop_fails() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("busy-missing-project");
    std::fs::create_dir(&project_path).expect("create project");
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover project");
    let instance_id = catalog
        .register_project(discovery, Some("busy-missing".to_owned()))
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "busy-missing.localhost".parse().expect("valid domain"),
                instance_id,
                "busy-missing:web".to_owned(),
            )],
        )
        .expect("record claim");
    catalog.save().await.expect("persist catalog");
    let canonical_path = std::fs::canonicalize(&project_path).expect("canonical project path");

    let registry = Arc::new(Mutex::new(catalog));
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        state_manager,
        registry.clone(),
        attachments,
        None,
    )
    .expect("create process manager");
    let controller = Arc::new(Mutex::new(MockController::failing_stop(
        "busy-missing:web",
        RuntimeState {
            pid: Some(42),
            port: Some(3000),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let mut service = test_service(
        test_config_with_domain("busy-missing", "busy-missing.localhost"),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(controller),
        canonical_path,
    );
    service.instance_id = instance_id;
    manager
        .services
        .lock()
        .await
        .insert_display("busy-missing:web".to_owned(), service);
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));
    std::fs::remove_dir(&project_path).expect("remove project");

    let error = manager
        .registry_clean()
        .await
        .expect_err("stop failure must block cleanup");

    assert!(format!("{error:#}").contains("injected stop failure"));
    assert!(registry.lock().await.instances.contains_key(&instance_id));
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("busy-missing.localhost")
            .is_some()
    );
    assert!(
        manager
            .get_service_controller("busy-missing:web")
            .await
            .is_some()
    );
    assert!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .is_empty()
    );
}

#[tokio::test]
async fn unresolved_owner_cleanup_rebases_unrelated_catalog_and_attachment_publication() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("unresolved-publication-race-project");
    std::fs::create_dir(&project_path).expect("create unresolved project directory");
    let canonical =
        std::fs::canonicalize(&project_path).expect("canonical unresolved project path");
    let unrelated_path = dir.path().join("unrelated-registration-project");
    std::fs::create_dir(&unrelated_path).expect("create unrelated project directory");
    git(&unrelated_path, &["init", "-b", "main"]);
    let unrelated_discovery = Registry::discover(unrelated_path.clone())
        .await
        .expect("discover unrelated project");
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::with_path(
            dir.path().join("catalog.json"),
        ))),
        attachments.clone(),
        None,
    )
    .expect("create unresolved publication-race manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    attachments
        .lock()
        .await
        .attach(Attachment {
            project_path: project_path.clone(),
            source: AttachmentSource::CLI { pid: u32::MAX },
            created_at: SystemTime::now(),
        })
        .expect("attach expired legacy CLI owner");
    let stop_entered = Arc::new(tokio::sync::Notify::new());
    let release_stop = Arc::new(tokio::sync::Notify::new());
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new(
            "unresolved-publication-race:web".to_owned(),
            RuntimeState {
                pid: Some(42),
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .with_clear_on_stop(true, false)
        .with_stop(StepBehavior::Block {
            entered: stop_entered.clone(),
            release: Some(release_stop.clone()),
            once_only: false,
            then_fail: None,
            fail_once_only: false,
        }),
    ));
    insert_test_service(
        &mut *manager.services.lock().await,
        "unresolved-publication-race:web".to_owned(),
        Service {
            instance_id: test_instance_id(),
            controller_generation: 1,
            projection_generation: 1,
            config: LocaldConfig::default(),
            service_config: ServiceConfig::Legacy(ExecServiceConfig::default()),
            resolved_env: HashMap::new(),
            runtime_state: ServiceRuntime::Controller(controller.clone()),
            sticky_port: None,
            pending_port_guard: None,
            generated_files: None,
            path: canonical.clone(),
            health_status: HealthStatus::Healthy,
            health_source: HealthSource::None,
            warnings: Vec::new(),
        },
    );

    // Model an unrelated first registration that already owns the global
    // runtime transition while this cleanup releases publication and waits
    // to stop its unresolved service.
    let runtime_projection_guard = manager.runtime_projection_lock.write().await;
    let (_, project_transition) = manager.transition_lock_for_path(&canonical).await;
    let reap = tokio::spawn({
        let manager = manager.clone();
        let canonical = canonical.clone();
        async move { manager.reconcile_legacy_attachment_project(canonical).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            if project_transition.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unresolved cleanup reaches the runtime publication boundary");

    let publication_guard = manager.publication.lock().await;
    let unrelated_instance = {
        let mut registry = manager.publication.registry().lock().await;
        let mut candidate = registry.clone();
        let instance_id = candidate
            .register_project(
                unrelated_discovery,
                Some("unrelated-registration".to_owned()),
            )
            .expect("register unrelated project candidate");
        registry
            .commit_candidate(candidate)
            .await
            .expect("publish unrelated catalog mutation");
        manager
            .publication
            .domain_index()
            .store(registry.domain_index().clone());
        instance_id
    };
    {
        let mut store = attachments.lock().await;
        let mut snapshot = store.snapshot();
        snapshot.replace_project(
            &unrelated_path,
            vec![Attachment {
                project_path: unrelated_path.clone(),
                source: AttachmentSource::Editor {
                    name: "Code".to_owned(),
                    id: "unrelated-window".to_owned(),
                    pid: Some(std::process::id()),
                },
                created_at: SystemTime::now(),
            }],
            false,
        );
        snapshot.set_instance_owner(&unrelated_path, unrelated_instance);
        store
            .replace_snapshot(snapshot)
            .await
            .expect("publish unrelated compatibility mutation");
    }
    drop(publication_guard);
    drop(runtime_projection_guard);
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, stop_entered.notified())
        .await
        .expect("rebased cleanup reaches the unresolved service stop");
    release_stop.notify_one();

    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, reap)
        .await
        .expect("unresolved cleanup completes after unrelated publication")
        .expect("unresolved cleanup task joins")
        .expect("unresolved cleanup rebases its complete lifecycle transaction");

    let snapshot = attachments.lock().await.snapshot();
    assert!(snapshot.project(&project_path).attachments.is_empty());
    let unrelated = snapshot.project(&unrelated_path);
    assert_eq!(unrelated.instance_owner, Some(unrelated_instance));
    assert_eq!(unrelated.attachments.len(), 1);
    assert_eq!(
        controller.lock().await.read_state().await.status,
        ServiceState::Stopped
    );
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .contains_key(&unrelated_instance)
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect lifecycle journal")
            .is_none()
    );
    assert!(!manager.publication.is_lifecycle_recovery_required());
}

#[tokio::test]
async fn first_registration_applies_hosts_before_catalog_and_before_later_failure() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("partial-registration-project");
    std::fs::create_dir(&project_path).expect("create registration project");
    git(&project_path, &["init", "-b", "main"]);
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "partial-registration"
domain = "partial-registration.localhost"

[services.web]
type = "worker"
command = "sleep 30"
"#,
    )
    .expect("write registration config");

    let availability_data_dir = dir.path().join("availability-data");
    let attachments_path = dir.path().join("attachments.json");
    std::fs::create_dir(&attachments_path)
        .expect("block compatibility publication after catalog commit");

    let registry = Arc::new(Mutex::new(Registry::with_path(
        dir.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(attachments_path))),
        None,
        availability_data_dir,
    )
    .expect("create partial registration manager");
    let host_sync_calls = Arc::new(StdMutex::new(Vec::new()));
    let catalog_owned_at_call = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::with_hook(host_sync_calls.clone(), {
        let registry = registry.clone();
        let domain = "partial-registration.localhost".to_owned();
        let catalog_owned_at_call = catalog_owned_at_call.clone();
        move |_, _| {
            let registry = registry.clone();
            let domain = domain.clone();
            let catalog_owned_at_call = catalog_owned_at_call.clone();
            Box::pin(async move {
                let catalog_owned = registry
                    .lock()
                    .await
                    .domain_index()
                    .resolve(&domain)
                    .is_some();
                catalog_owned_at_call
                    .lock()
                    .expect("catalog observation mutex poisoned")
                    .push(catalog_owned);
                Ok(())
            })
        }
    }));

    manager
        .start(project_path, None, false)
        .await
        .expect_err("blocked compatibility publication surfaces after catalog commit");

    let registry = registry.lock().await;
    assert_eq!(registry.instances.len(), 1);
    assert!(
        registry
            .domain_index()
            .resolve("partial-registration.localhost")
            .is_some()
    );
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("partial-registration.localhost")
            .is_some()
    );
    assert_eq!(
        host_sync_calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[expected_hosts(&["partial-registration.localhost"])]
    );
    assert_eq!(
        catalog_owned_at_call
            .lock()
            .expect("catalog observation mutex poisoned")
            .as_slice(),
        &[false],
        "candidate hosts are installed before catalog/domain ownership becomes authoritative"
    );
}

#[tokio::test]
async fn test_catalog_persistence_failure_prevents_service_mutation() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let catalog_path = dir.path().join("catalog.json");
    std::fs::create_dir(&catalog_path).expect("create blocking catalog directory");
    let registry = Arc::new(Mutex::new(Registry::with_path(catalog_path)));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let mut manager = ProcessManager::new(
        notify_path,
        state_manager,
        registry.clone(),
        attachments,
        None,
    )
    .expect("create process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());

    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).expect("create project directory");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "catalog-failure"

[services.worker]
type = "worker"
command = "sleep 30"
"#,
    )
    .expect("write project config");

    manager
        .start(project_path, None, false)
        .await
        .expect_err("catalog persistence must block startup");

    assert!(manager.services.lock().await.is_empty());
    assert!(registry.lock().await.instances.is_empty());
}

#[tokio::test]
async fn invalid_service_name_fails_before_catalog_and_domain_publication() {
    let dir = tempdir().expect("create invalid service-name directory");
    let project_path = dir.path().join("invalid-service-name-project");
    std::fs::create_dir(&project_path).expect("create project directory");
    let catalog_path = dir.path().join("catalog.json");
    let registry = Arc::new(Mutex::new(Registry::with_path(catalog_path.clone())));
    let manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create process manager");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "invalid-service-name"
domain = "invalid-service-name.localhost"

[services."api}worker"]
command = "sleep 30"
"#,
    )
    .expect("write invalid service-name config");

    let error = manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect_err("invalid service name must fail before publication");
    assert!(
        format!("{error:#}").contains("reserved as the closing delimiter"),
        "unexpected invalid service-name error: {error:#}"
    );
    let registry = registry.lock().await;
    assert!(registry.get_project(&project_path).is_none());
    assert!(
        registry
            .domain_index()
            .resolve("invalid-service-name.localhost")
            .is_none()
    );
    drop(registry);
    assert!(!catalog_path.exists());
    assert!(
        manager
            .get_service_controller("invalid-service-name:api}worker")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn retained_service_restart_stop_failure_preserves_previous_domain_claims() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("reload-project");
    std::fs::create_dir(&project_path).expect("create project directory");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "reload"
domain = "second.localhost"

[services.web]
type = "worker"
command = "sleep 31"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write replacement config");
    let canonical_path = std::fs::canonicalize(&project_path).expect("canonical project path");
    let previous_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "reload"
domain = "first.localhost"

[services.web]
type = "worker"
command = "sleep 30"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("parse previous config");
    let previous_service_config = previous_config.services["web"].clone();
    let catalog_path = dir.path().join("catalog.json");
    let mut catalog = Registry::with_path(catalog_path.clone());
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover project");
    let instance_id = catalog
        .register_project(discovery, Some("reload".to_owned()))
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "first.localhost".parse().expect("valid domain"),
                instance_id,
                "reload:web".to_owned(),
            )],
        )
        .expect("record existing claims");
    catalog.save().await.expect("persist existing catalog");
    let catalog_before = std::fs::read(&catalog_path).expect("read existing catalog");

    let registry = Arc::new(Mutex::new(catalog));
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        state_manager,
        registry.clone(),
        attachments,
        None,
    )
    .expect("create process manager");
    let running_state = RuntimeState {
        pid: Some(42),
        port: None,
        status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    };
    let stop_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first_stop_entered = Arc::new(tokio::sync::Notify::new());
    let release_first_stop = Arc::new(tokio::sync::Notify::new());
    let failing_controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new("reload:web".to_owned(), running_state)
            .with_stop_count(stop_attempts.clone())
            .with_stop(StepBehavior::Block {
                entered: first_stop_entered.clone(),
                release: Some(release_first_stop.clone()),
                once_only: true,
                then_fail: Some("injected stop failure".to_owned()),
                fail_once_only: false,
            }),
    ));
    let mut retained_service = test_service(
        previous_config.clone(),
        previous_service_config.clone(),
        ServiceRuntime::Controller(failing_controller.clone()),
        canonical_path,
    );
    retained_service.instance_id = instance_id;
    {
        let mut services = manager.services.lock().await;
        services.insert_display("reload:web".to_owned(), retained_service);
    }
    let host_sync_calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(host_sync_calls.clone()));

    let stop_manager = manager.clone();
    let stop_task = tokio::spawn(async move { stop_manager.stop("reload:web").await });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        first_stop_entered.notified(),
    )
    .await
    .expect("public stop reaches its controller");

    let apply_manager = manager.clone();
    let apply_task =
        tokio::spawn(async move { apply_manager.apply_config(project_path, None, false).await });
    tokio::task::yield_now().await;
    assert!(
        !apply_task.is_finished(),
        "reload waits for the in-flight project transition"
    );
    assert_eq!(
        std::fs::read(&catalog_path).expect("read catalog during blocked stop"),
        catalog_before
    );
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("first.localhost")
            .is_some()
    );
    assert!(
        host_sync_calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .is_empty()
    );

    release_first_stop.notify_one();
    let stop_error = tokio::time::timeout(std::time::Duration::from_secs(2), stop_task)
        .await
        .expect("public stop does not deadlock")
        .expect("public stop task joins")
        .expect_err("injected public stop failure");
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), apply_task)
        .await
        .expect("reload does not deadlock")
        .expect("reload task joins")
        .expect_err("restart stop failure must block domain publication");

    assert!(format!("{stop_error:#}").contains("injected stop failure"));
    assert!(format!("{error:#}").contains("injected stop failure"));
    assert_eq!(stop_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read(&catalog_path).expect("read catalog after failed reload"),
        catalog_before
    );
    for index in [
        registry.lock().await.domain_index().clone(),
        manager.domain_index().snapshot().as_ref().clone(),
    ] {
        assert!(index.resolve("first.localhost").is_some());
        assert!(index.resolve("second.localhost").is_none());
    }
    assert!(
        manager
            .resolve_service_by_domain("first.localhost")
            .await
            .is_some()
    );
    assert!(
        manager
            .resolve_service_by_domain("second.localhost")
            .await
            .is_none()
    );
    let services = manager.services.lock().await;
    let service = &services.get_display("reload:web").expect("test service");
    let ServiceRuntime::Controller(restored_controller) = &service.runtime_state else {
        panic!("failing controller must remain installed");
    };
    assert!(Arc::ptr_eq(restored_controller, &failing_controller));
    assert_eq!(service.config, previous_config);
    assert_eq!(service.service_config, previous_service_config);
    drop(services);
    assert!(
        host_sync_calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .is_empty()
    );
}

#[tokio::test]
async fn removed_service_stop_failure_preserves_all_domain_claims() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("reload-project");
    std::fs::create_dir(&project_path).expect("create project directory");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "reload"
domain = "reload.localhost"
"#,
    )
    .expect("write replacement config");
    let canonical_path = std::fs::canonicalize(&project_path).expect("canonical project path");
    let catalog_path = dir.path().join("catalog.json");
    let mut catalog = Registry::with_path(catalog_path.clone());
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover project");
    let instance_id = catalog
        .register_project(discovery, Some("reload".to_owned()))
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [
                DomainClaim::service(
                    "a.reload.localhost".parse().expect("valid domain"),
                    instance_id,
                    "reload:a".to_owned(),
                ),
                DomainClaim::service(
                    "z.reload.localhost".parse().expect("valid domain"),
                    instance_id,
                    "reload:z".to_owned(),
                ),
            ],
        )
        .expect("record existing claims");
    catalog.save().await.expect("persist existing catalog");
    let catalog_before = std::fs::read(&catalog_path).expect("read existing catalog");

    let registry = Arc::new(Mutex::new(catalog));
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        state_manager,
        registry.clone(),
        attachments,
        None,
    )
    .expect("create process manager");
    let running_state = RuntimeState {
        pid: Some(42),
        port: Some(3000),
        status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    };
    let successful_controller = Arc::new(Mutex::new(MockController::new(
        "reload:a",
        running_state.clone(),
    )));
    let failing_controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::failing_stop("reload:z", running_state),
    ));
    let service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    let previous_config = test_config_with_domain("reload", "reload.localhost");
    {
        let mut services = manager.services.lock().await;
        let mut service_a = test_service(
            previous_config.clone(),
            service_config.clone(),
            ServiceRuntime::Controller(successful_controller),
            canonical_path.clone(),
        );
        service_a.instance_id = instance_id;
        services.insert_display("reload:a".to_owned(), service_a);
        let mut service_z = test_service(
            previous_config,
            service_config,
            ServiceRuntime::Controller(failing_controller.clone()),
            canonical_path,
        );
        service_z.instance_id = instance_id;
        services.insert_display("reload:z".to_owned(), service_z);
    }
    let host_sync_calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(host_sync_calls.clone()));
    manager
        .availability
        .service_stop_suppressions()
        .lock()
        .await
        .insert(test_service_key(instance_id, "reload:a"));

    let error = manager
        .apply_config(project_path, None, false)
        .await
        .expect_err("a removed service stop failure must block publication");

    assert!(format!("{error:#}").contains("injected stop failure"));
    assert_eq!(
        std::fs::read(&catalog_path).expect("read catalog after failed reload"),
        catalog_before
    );
    for domain in ["a.reload.localhost", "z.reload.localhost"] {
        assert!(
            registry
                .lock()
                .await
                .domain_index()
                .resolve(domain)
                .is_some()
        );
        assert!(manager.domain_index().snapshot().resolve(domain).is_some());
    }
    let services = manager.services.lock().await;
    assert!(matches!(
        &services
            .get_display("reload:a")
            .expect("test service")
            .runtime_state,
        ServiceRuntime::None
    ));
    let ServiceRuntime::Controller(restored_controller) = &services
        .get_display("reload:z")
        .expect("test service")
        .runtime_state
    else {
        panic!("failing controller must remain installed");
    };
    assert!(Arc::ptr_eq(restored_controller, &failing_controller));
    drop(services);
    assert!(
        manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(instance_id, "reload:a")),
        "failed publication preserves existing service stop intent"
    );
    assert!(
        host_sync_calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .is_empty()
    );
}

#[tokio::test]
async fn removing_unresolved_legacy_project_retires_only_instances_without_surviving_services() {
    let dir = tempdir().expect("create unresolved removal directory");
    let project_path = dir.path().join("unresolved-project");
    let canonical = ProcessManager::canonicalize_path(&project_path);
    let surviving_path = dir.path().join("surviving-project");
    let retired_instance = test_instance_id();
    let shared_instance = alternate_test_instance_id();
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    catalog.unresolved_legacy.insert(
        canonical.clone(),
        locald_core::UnresolvedLegacyProject {
            path: canonical.clone(),
            display_name: Some("unresolved".to_owned()),
            pinned: false,
            last_seen: Some(UNIX_EPOCH),
            sources: BTreeSet::from([locald_core::catalog::LegacyLocatorSource::Registry]),
        },
    );
    catalog.save().await.expect("persist unresolved catalog");

    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create unresolved removal manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    let make_service = |instance_id, name: &str, path: PathBuf| {
        let controller: Arc<Mutex<dyn ServiceController>> =
            Arc::new(Mutex::new(MockController::new(
                format!("unresolved:{name}"),
                RuntimeState {
                    pid: Some(42),
                    port: None,
                    status: ServiceState::Running,
                    health_status: HealthStatus::Healthy,
                },
            )));
        let mut service = test_service(
            test_config_with_domain("unresolved", "unresolved.localhost"),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::Controller(controller),
            path,
        );
        service.instance_id = instance_id;
        service
    };
    let retired_key = ServiceKey::new(retired_instance, "web");
    let shared_removed_key = ServiceKey::new(shared_instance, "worker");
    let shared_survivor_key = ServiceKey::new(shared_instance, "survivor");
    {
        let mut services = manager.services.lock().await;
        services.insert(
            retired_key.clone(),
            make_service(retired_instance, "web", canonical.clone()),
        );
        services.insert(
            shared_removed_key.clone(),
            make_service(shared_instance, "worker", canonical.clone()),
        );
        services.insert(
            shared_survivor_key.clone(),
            make_service(shared_instance, "survivor", surviving_path),
        );
    }
    for (key, message) in [
        (retired_key, "retired"),
        (shared_removed_key, "shared removed"),
        (shared_survivor_key.clone(), "shared survivor"),
    ] {
        manager.logs.push_buffered_log_for_test(
            key.clone(),
            LogEntry {
                timestamp: 1,
                service: format!("unresolved:{}", key.name()),
                instance_id: Some(key.instance()),
                service_name: Some(key.name().to_string()),
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: message.to_owned(),
            },
        );
    }
    let mut events = manager.event_sender.subscribe();

    manager
        .remove_project(&canonical)
        .await
        .expect("remove unresolved legacy project");

    let services = manager.services.lock().await;
    assert_eq!(
        services.keys().cloned().collect::<HashSet<_>>(),
        HashSet::from([shared_survivor_key])
    );
    drop(services);
    assert!(
        manager
            .get_recent_logs_for_instance(Some(retired_instance))
            .is_empty()
    );
    assert_eq!(
        manager
            .get_recent_logs_for_instance(Some(shared_instance))
            .iter()
            .map(|entry| entry.message.as_str())
            .collect::<HashSet<_>>(),
        HashSet::from(["shared removed", "shared survivor"])
    );
    let retired_events = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            Event::LogInstanceRetired(instance_id) => Some(instance_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(retired_events, vec![retired_instance]);
}

#[tokio::test]
async fn attachment_persistence_failure_leaves_a_replayable_removal() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).expect("create project directory");

    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover project");
    catalog
        .register_project(discovery, Some("project".to_owned()))
        .expect("register project");
    let registry = Arc::new(Mutex::new(catalog));

    let attachment_path = dir.path().join("attachments.json");
    std::fs::create_dir(&attachment_path).expect("create blocking attachment directory");
    let mut attachment_store = AttachmentStore::new(attachment_path.clone());
    attachment_store
        .attach(Attachment {
            project_path: project_path.clone(),
            source: AttachmentSource::Pin,
            created_at: SystemTime::now(),
        })
        .expect("attach pin");
    let attachments = Arc::new(Mutex::new(attachment_store));

    let mut manager = ProcessManager::new(
        notify_path,
        state_manager,
        registry.clone(),
        attachments.clone(),
        None,
    )
    .expect("create process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), SystemTime::now())
        .await
        .expect("publish completed migration marker");

    manager
        .remove_project(&project_path)
        .await
        .expect_err("attachment persistence failure remains replayable");

    assert!(registry.lock().await.get_project(&project_path).is_none());
    let stored = attachments.lock().await;
    assert_eq!(stored.attachments_for(&project_path).len(), 1);
    assert!(matches!(
        stored.attachments_for(&project_path)[0].source,
        AttachmentSource::Pin
    ));
    drop(stored);
    let transaction = manager
        .publication
        .lifecycle_journal()
        .load()
        .await
        .expect("load replayable removal")
        .expect("removal journal remains");
    assert_eq!(
        transaction.phase(),
        LifecycleTransactionPhase::AvailabilityPublished
    );
    assert!(manager.publication.is_lifecycle_recovery_required());

    std::fs::remove_dir(&attachment_path).expect("remove attachment failure fixture");
    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("replay removal after attachment storage is repaired");

    assert!(
        attachments
            .lock()
            .await
            .attachments_for(&project_path)
            .is_empty()
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect cleared removal journal")
            .is_none()
    );
    assert!(!manager.publication.is_lifecycle_recovery_required());
}

#[tokio::test]
async fn test_catalog_persistence_failure_restores_attachments_on_remove() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).expect("create project directory");

    let catalog_path = dir.path().join("catalog.json");
    std::fs::create_dir(&catalog_path).expect("create blocking catalog directory");
    let mut catalog = Registry::with_path(catalog_path);
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover project");
    catalog
        .register_project(discovery, Some("project".to_owned()))
        .expect("register project");
    let registry = Arc::new(Mutex::new(catalog));

    let attachment_path = dir.path().join("attachments.json");
    let mut attachment_store = AttachmentStore::new(attachment_path.clone());
    attachment_store
        .attach(Attachment {
            project_path: project_path.clone(),
            source: AttachmentSource::Pin,
            created_at: SystemTime::now(),
        })
        .expect("attach pin");
    attachment_store.mark_stopped(&project_path);
    attachment_store
        .save()
        .await
        .expect("persist original attachments");
    let attachments = Arc::new(Mutex::new(attachment_store));

    let mut manager = ProcessManager::new(
        notify_path,
        state_manager,
        registry.clone(),
        attachments.clone(),
        None,
    )
    .expect("create process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());

    manager
        .remove_project(&project_path)
        .await
        .expect_err("catalog persistence must restore attachment state");

    assert!(registry.lock().await.get_project(&project_path).is_some());
    let stored = attachments.lock().await;
    assert_eq!(stored.attachments_for(&project_path).len(), 1);
    assert!(matches!(
        stored.attachments_for(&project_path)[0].source,
        AttachmentSource::Pin
    ));
    assert!(stored.is_stopped(&project_path));
    drop(stored);

    let mut reloaded = AttachmentStore::new(attachment_path);
    reloaded.load().await.expect("reload restored attachments");
    assert_eq!(reloaded.attachments_for(&project_path).len(), 1);
    assert!(matches!(
        reloaded.attachments_for(&project_path)[0].source,
        AttachmentSource::Pin
    ));
    assert!(reloaded.is_stopped(&project_path));
}

#[tokio::test]
async fn agent_inspect_does_not_retarget_a_recreated_git_worktree_by_path() {
    let dir = tempdir().expect("create recreated worktree directory");
    let project_path = dir.path().join("recreated-agent-project");
    std::fs::create_dir(&project_path).expect("create original Git project");
    git(&project_path, &["init"]);
    std::fs::write(
        project_path.join("locald.toml"),
        "[project]\nname = \"recreated-agent-project\"\n",
    )
    .expect("write original config");
    let (manager, historical_instance, _) =
        availability_manager(dir.path(), &project_path, "recreated-agent-project").await;

    std::fs::remove_dir_all(&project_path).expect("remove original Git project");
    std::fs::create_dir(&project_path).expect("recreate Git project at old path");
    git(&project_path, &["init"]);
    std::fs::write(
        project_path.join("locald.toml"),
        "[project]\nname = \"recreated-agent-project\"\n",
    )
    .expect("write replacement config");
    let context = test_agent_context(&project_path, "replacement conversation");

    let status = manager
        .agent_inspect_project(&context)
        .await
        .expect("inspect replacement worktree");

    assert_eq!(status.registration, AgentProjectRegistration::Unregistered);
    let registry = manager.publication.registry().lock().await;
    assert_eq!(
        registry.agent_binding(&context.conversation),
        None,
        "an unregistered physical replacement cannot inherit the old instance binding"
    );
    assert!(registry.instances.contains_key(&historical_instance));
}

#[tokio::test]
async fn agent_inspect_reconciles_a_moved_git_worktree_by_identity() {
    let dir = tempdir().expect("create moved worktree directory");
    let original = dir.path().join("original-agent-project");
    let moved = dir.path().join("moved-agent-project");
    std::fs::create_dir(&original).expect("create original Git project");
    git(&original, &["init"]);
    std::fs::write(
        original.join("locald.toml"),
        "[project]\nname = \"moved-agent-project\"\n",
    )
    .expect("write original config");
    let (manager, instance_id, _) =
        availability_manager(dir.path(), &original, "moved-agent-project").await;

    std::fs::rename(&original, &moved).expect("move whole Git project");
    let context = test_agent_context(&moved, "moved conversation");

    let status = manager
        .agent_inspect_project(&context)
        .await
        .expect("inspect moved worktree");

    assert_eq!(status.registration, AgentProjectRegistration::Registered);
    assert_eq!(
        status.project_path,
        std::fs::canonicalize(&moved).expect("canonical moved project")
    );
    let registry = manager.publication.registry().lock().await;
    assert_eq!(
        registry.instances[&instance_id].current_path.as_deref(),
        Some(status.project_path.as_path())
    );
    assert_eq!(
        registry.agent_binding(&context.conversation),
        Some(instance_id)
    );
}

#[tokio::test]
async fn ensure_project_requires_successful_domain_host_synchronization() {
    let dir = tempdir().expect("create host-sync EnsureProject directory");
    let project_path = dir.path().join("host-sync-ensure-project");
    std::fs::create_dir(&project_path).expect("create host-sync project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "host-sync-ensure"
domain = "host-sync-ensure.test"

[services.web]
command = "unused-by-test-factory"
health_check = "true"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write host-sync EnsureProject config");
    let mut manager = unregistered_availability_manager(dir.path());
    manager.set_host_syncer(MockHostSetWriter::scripted(
        Arc::new(StdMutex::new(Vec::new())),
        Arc::new(StdMutex::new(VecDeque::from([true, false]))),
    ));
    manager.set_https_port(Some(443)).await;
    manager.factories.insert(
        0,
        MockServiceFactory::retrying_readiness(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let error = manager
        .ensure_project(project_path.clone(), DemandKey::manual_cli())
        .await
        .expect_err("host synchronization failure blocks Ready");
    let message = format!("{error:#}");
    assert!(
        message.contains("failed to apply the candidate complete hosts projection"),
        "unexpected EnsureProject error: {message}"
    );
    assert!(
        message.contains("injected scripted host synchronization failure"),
        "unexpected EnsureProject error: {message}"
    );

    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .get_project(&project_path)
            .is_none(),
        "failed host publication leaves project registration unpublished"
    );
    let catalog_path = manager
        .publication
        .registry()
        .lock()
        .await
        .storage_path()
        .to_path_buf();
    assert!(
        manager
            .publication
            .catalog_publication_journal()
            .load(&catalog_path)
            .await
            .expect("inspect aborted catalog publication journal")
            .is_none(),
        "durably restored hosts leave no active catalog publication"
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect retryable lifecycle intent")
            .is_some(),
        "the outer lifecycle intent remains available for startup recovery"
    );
    assert!(
        manager.publication.is_lifecycle_recovery_required(),
        "no later lifecycle mutation is admitted before recovery"
    );
}

#[tokio::test]
async fn prepublication_plan_reuses_runtime_for_alias_only_domain_changes() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("alias-reload-project");
    let manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::default())),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create process manager");
    let previous_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "reload"

[services.web]
type = "site"
path = "public"
domains = ["web"]
"#,
    )
    .expect("parse previous config");
    let next_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "reload"

[services.web]
type = "site"
path = "public"
domains = ["web", "web-alias", "*.preview"]
"#,
    )
    .expect("parse next config");
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "reload:web",
        RuntimeState {
            pid: Some(42),
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let service = test_service(
        previous_config.clone(),
        previous_config.services["web"].clone(),
        ServiceRuntime::Controller(controller),
        project_path.clone(),
    );
    manager
        .services
        .lock()
        .await
        .insert_display("reload:web".to_owned(), service);
    let claims = ProcessManager::build_domain_claims(test_instance_id(), &next_config, None)
        .expect("build candidate claims");
    let candidate_domain_index = Arc::new(
        DomainIndex::default()
            .replacing_instance(test_instance_id(), claims)
            .expect("build candidate domain index"),
    );
    let desired_service_names = HashSet::from([test_service_key(test_instance_id(), "web")]);

    let plan = manager
        .prepublication_stop_plan(
            test_instance_id(),
            &next_config,
            candidate_domain_index,
            &HashMap::new(),
            None,
            PrepublicationStopOptions {
                sorted_services: &["web".to_owned()],
                desired_service_names: &desired_service_names,
                readiness_probe_budget: SERVICE_READINESS_TIMEOUT,
                project_path: &project_path,
            },
        )
        .await
        .expect("build alias-only transition plan");

    assert!(plan.restart_service_names.is_empty());
    assert!(
        plan.reusable_service_envs
            .contains_key(&test_service_key(test_instance_id(), "web"))
    );
}

#[tokio::test]
async fn exact_index_drives_status_inspection_routing_and_hosts() {
    let dir = tempdir().expect("create temporary directory");
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let mut manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("create process manager");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    insert_test_service(
        &mut *manager.services.lock().await,
        "app:web".to_owned(),
        test_service(
            test_config_with_domain("app", "stale.localhost"),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::None,
            dir.path().join("app"),
        ),
    );
    install_test_claim(&manager, "current.localhost", "app:web");

    let statuses = manager.list().await;
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].domain.as_deref(), Some("current.localhost"));
    let inspection = manager.inspect("app:web").await.expect("inspect service");
    assert_eq!(inspection["domain"], "current.localhost");
    let resolution = manager
        .resolve_service_by_domain("CURRENT.LOCALHOST.")
        .await
        .expect("resolve normalized claim");
    assert!(matches!(
        resolution,
        locald_core::resolver::DomainResolution::Service {
            ref name,
            status: ServiceState::Stopped,
            ..
        } if name == "app:web"
    ));

    assert_eq!(
        manager.hosts_domains(),
        expected_hosts(&["current.localhost"])
    );
    manager.sync_hosts().await.expect("synchronize hosts");
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[expected_hosts(&["current.localhost"])]
    );
}

#[tokio::test]
async fn test_resolve_service_by_domain_uses_the_exact_index_owner() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));

    let manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("Failed to create ProcessManager");

    let service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    let domain = "shared.localhost";

    let stopped = test_service(
        test_config_with_domain("stale", domain),
        service_config.clone(),
        ServiceRuntime::None,
        dir.path().join("stale"),
    );

    let running_state = RuntimeState {
        pid: Some(123),
        port: Some(3000),
        status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    };
    let running_controller = Arc::new(Mutex::new(MockController::new("active:web", running_state)));
    let running = test_service(
        test_config_with_domain("active", domain),
        service_config.clone(),
        ServiceRuntime::Controller(running_controller),
        dir.path().join("active"),
    );

    {
        let mut services = manager.services.lock().await;
        services.insert_display("stale:web".to_string(), stopped);
        services.insert_display("active:web".to_string(), running);
    }
    install_test_claim(&manager, domain, "active:web");

    let resolution = manager
        .resolve_service_by_domain(domain)
        .await
        .expect("Expected resolution");

    assert!(matches!(
        resolution,
        locald_core::resolver::DomainResolution::Service {
            ref name,
            port: Some(3000),
            status: ServiceState::Running,
            ..
        } if name == "active:web"
    ));
}

#[tokio::test]
async fn test_resolve_service_by_domain_uses_one_label_wildcard_owner() {
    let dir = tempdir().expect("create temporary directory");
    let manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::default())),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create process manager");
    let running_controller = Arc::new(Mutex::new(MockController::new(
        "app:frame",
        RuntimeState {
            pid: Some(123),
            port: Some(3_000),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    manager.services.lock().await.insert_display(
        "app:frame".to_owned(),
        test_service(
            test_config_with_domain("app", "app.localhost"),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::Controller(running_controller),
            dir.path().join("app"),
        ),
    );
    let index = DomainIndex::default()
        .replacing_instance(
            test_instance_id(),
            [
                DomainClaim::service(
                    "frame.app.localhost".parse().expect("valid frame origin"),
                    test_instance_id(),
                    "app:frame".to_owned(),
                ),
                DomainClaim::service_pattern(
                    "*.frame.app.localhost"
                        .parse()
                        .expect("valid wildcard claim"),
                    test_instance_id(),
                    "app:frame".to_owned(),
                    false,
                ),
            ],
        )
        .expect("install wildcard owner");
    manager.publication.domain_index().store(index);

    let resolution = manager
        .resolve_service_by_domain("preview.frame.app.localhost")
        .await
        .expect("resolve concrete wildcard-owned hostname");

    assert!(matches!(
        resolution,
        locald_core::resolver::DomainResolution::Service {
            ref name,
            port: Some(3_000),
            status: ServiceState::Running,
            ..
        } if name == "app:frame"
    ));
    assert!(
        manager
            .resolve_service_by_domain("deep.preview.frame.app.localhost")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn test_resolve_service_by_domain_uses_only_a_running_owner_port() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));

    let manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("Failed to create ProcessManager");

    let service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    let domain = "shared.localhost";

    let stopped_state = RuntimeState {
        pid: None,
        port: Some(3000),
        status: ServiceState::Stopped,
        health_status: HealthStatus::Unknown,
    };
    let stopped_controller = Arc::new(Mutex::new(MockController::new("stale:web", stopped_state)));
    let stopped = test_service(
        test_config_with_domain("stale", domain),
        service_config.clone(),
        ServiceRuntime::Controller(stopped_controller),
        dir.path().join("stale"),
    );

    let running_state = RuntimeState {
        pid: Some(123),
        port: Some(4000),
        status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    };
    let running_controller = Arc::new(Mutex::new(MockController::new("active:web", running_state)));
    let running = test_service(
        test_config_with_domain("active", domain),
        service_config.clone(),
        ServiceRuntime::Controller(running_controller),
        dir.path().join("active"),
    );

    {
        let mut services = manager.services.lock().await;
        services.insert_display("stale:web".to_string(), stopped);
        services.insert_display("active:web".to_string(), running);
    }
    install_test_claim(&manager, domain, "active:web");

    let resolution = manager
        .resolve_service_by_domain(domain)
        .await
        .expect("Expected resolution");

    assert!(matches!(
        resolution,
        locald_core::resolver::DomainResolution::Service {
            ref name,
            port: Some(4000),
            status: ServiceState::Running,
            ..
        } if name == "active:web"
    ));
}

#[tokio::test]
async fn test_resolve_service_by_domain_preserves_building_state() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));

    let manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("Failed to create ProcessManager");

    let service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    let domain = "shared.localhost";

    let stopped = test_service(
        test_config_with_domain("stale", domain),
        service_config.clone(),
        ServiceRuntime::None,
        dir.path().join("stale"),
    );

    let building_state = RuntimeState {
        pid: None,
        port: None,
        status: ServiceState::Building,
        health_status: HealthStatus::Starting,
    };
    let building_controller = Arc::new(Mutex::new(MockController::new(
        "builder:web",
        building_state,
    )));
    let building = test_service(
        test_config_with_domain("builder", domain),
        service_config.clone(),
        ServiceRuntime::Controller(building_controller),
        dir.path().join("builder"),
    );

    {
        let mut services = manager.services.lock().await;
        services.insert_display("stale:web".to_string(), stopped);
        services.insert_display("builder:web".to_string(), building);
    }
    install_test_claim(&manager, domain, "builder:web");

    let resolution = manager
        .resolve_service_by_domain(domain)
        .await
        .expect("Expected resolution");

    assert!(matches!(
        resolution,
        locald_core::resolver::DomainResolution::Service {
            ref name,
            port: None,
            status: ServiceState::Building,
            ..
        } if name == "builder:web"
    ));
}

#[tokio::test]
async fn test_resolve_service_by_domain_returns_stopped() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));

    let manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("Failed to create ProcessManager");

    let service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    let domain = "shared.localhost";

    let stopped = test_service(
        test_config_with_domain("stale", domain),
        service_config,
        ServiceRuntime::None,
        dir.path().join("stale"),
    );

    {
        let mut services = manager.services.lock().await;
        services.insert_display("stale:web".to_string(), stopped);
    }
    install_test_claim(&manager, domain, "stale:web");

    let resolution = manager
        .resolve_service_by_domain(domain)
        .await
        .expect("Expected resolution");

    assert!(matches!(
        resolution,
        locald_core::resolver::DomainResolution::Service {
            ref name,
            port: None,
            status: ServiceState::Stopped,
            ..
        } if name == "stale:web"
    ));
}

#[tokio::test]
async fn test_resolve_service_by_domain_preserves_legacy_ownership() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));

    let manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("create process manager");
    install_legacy_test_claim(&manager, "legacy.localhost");

    let resolution = manager
        .resolve_service_by_domain("LEGACY.LOCALHOST.")
        .await
        .expect("resolve persisted legacy ownership");

    assert!(matches!(
        resolution,
        locald_core::resolver::DomainResolution::OwnershipOnly
    ));
}

#[tokio::test]
async fn test_resolve_service_by_domain_requires_loaded_service_context() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));

    let manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("create process manager");
    install_test_claim(&manager, "restored.localhost", "restored:web");

    let resolution = manager
        .resolve_service_by_domain("restored.localhost")
        .await
        .expect("persisted claim remains owned");

    assert!(matches!(
        resolution,
        locald_core::resolver::DomainResolution::OwnershipOnly
    ));
}
