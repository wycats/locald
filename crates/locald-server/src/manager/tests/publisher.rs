#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::super::*;
use super::support::*;
use crate::manager::publication_store::CompleteHostSetSyncFailure;
use locald_core::DomainError;
use locald_core::config::{ExecServiceConfig, LocaldConfig, ServiceConfig};
use locald_core::registry::Registry;
use locald_core::service::RuntimeState;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::{Mutex, Notify};

#[test]
fn publisher_begin_operations_join_exact_request_and_reject_competitor() {
    let operations = PublisherBeginOperations::new();
    let key = publisher_begin_test_key();
    let request = publisher_begin_test_request(1);
    let PublisherBeginAdmission::Owner {
        id,
        receiver: owner,
    } = operations
        .admit(&key, request.clone())
        .expect("admit owner")
    else {
        panic!("first Begin must own preparation");
    };
    let PublisherBeginAdmission::Joined(joined) =
        operations.admit(&key, request).expect("join exact Begin")
    else {
        panic!("same request must join");
    };
    let competitor = match operations.admit(&key, publisher_begin_test_request(2)) {
        Ok(_) => panic!("competing principal must fail promptly"),
        Err(error) => error,
    };
    assert_eq!(
        competitor.code(),
        publisher_protocol::StableErrorCode::AcquisitionInProgress
    );

    let completion: PublisherBeginCompletion = Err(publisher_protocol::ProtocolError::new(
        publisher_protocol::StableErrorCode::PreparationTimedOut,
        "test timeout",
        None,
    ));
    drop(owner);
    operations.finish(&key, id, completion.clone());
    assert_eq!(joined.borrow().clone(), Some(completion));
}

#[test]
fn publisher_begin_operations_bound_unvalidated_instances_and_global_capacity() {
    let operations = PublisherBeginOperations::with_max_operations(2);
    let first = publisher_begin_test_key();
    let second = ServiceKey::new(first.instance(), "other-published-service");
    let PublisherBeginAdmission::Owner { id: first_id, .. } = operations
        .admit(&first, publisher_begin_test_request(1))
        .expect("admit first provisional service")
    else {
        panic!("first service owns provisional project slot");
    };
    let same_instance = match operations.admit(&second, publisher_begin_test_request(2)) {
        Ok(_) => panic!("another unvalidated name cannot allocate project state"),
        Err(error) => error,
    };
    assert_eq!(
        same_instance.code(),
        publisher_protocol::StableErrorCode::AcquisitionInProgress
    );

    assert!(operations.mark_validated(&first, first_id));
    let PublisherBeginAdmission::Owner { id: second_id, .. } = operations
        .admit(&second, publisher_begin_test_request(2))
        .expect("validated service releases the provisional project slot")
    else {
        panic!("second exact service owns its operation");
    };
    let third = ServiceKey::new(
        "00000000-0000-4000-8000-000000000157"
            .parse()
            .expect("valid capacity test instance"),
        "workbench",
    );
    let capacity = match operations.admit(&third, publisher_begin_test_request(3)) {
        Ok(_) => panic!("global coordinator capacity must be bounded"),
        Err(error) => error,
    };
    assert_eq!(
        capacity.code(),
        publisher_protocol::StableErrorCode::Internal
    );
    assert_eq!(
        capacity.retry(),
        publisher_protocol::RetryClass::AfterExternalChange
    );

    let completion = Err(publisher_protocol::ProtocolError::new(
        publisher_protocol::StableErrorCode::OperationCanceled,
        "test cleanup",
        None,
    ));
    operations.finish(&first, first_id, completion.clone());
    operations.finish(&second, second_id, completion);
}

#[test]
fn publisher_begin_completion_is_fenced_from_a_successor() {
    let operations = PublisherBeginOperations::new();
    let key = publisher_begin_test_key();
    let PublisherBeginAdmission::Owner { id: stale_id, .. } = operations
        .admit(&key, publisher_begin_test_request(1))
        .expect("admit first owner")
    else {
        panic!("first Begin must own preparation");
    };
    operations.finish(
        &key,
        stale_id,
        Err(publisher_protocol::ProtocolError::new(
            publisher_protocol::StableErrorCode::PreparationTimedOut,
            "first operation timed out",
            None,
        )),
    );
    let PublisherBeginAdmission::Owner {
        id: successor_id,
        receiver: successor,
    } = operations
        .admit(&key, publisher_begin_test_request(1))
        .expect("admit successor")
    else {
        panic!("successor must own fresh preparation");
    };

    operations.finish(
        &key,
        stale_id,
        Err(publisher_protocol::ProtocolError::new(
            publisher_protocol::StableErrorCode::AttemptStale,
            "late stale completion",
            None,
        )),
    );
    assert!(successor.borrow().is_none());
    operations.finish(
        &key,
        successor_id,
        Err(publisher_protocol::ProtocolError::new(
            publisher_protocol::StableErrorCode::OperationCanceled,
            "successor completion",
            None,
        )),
    );
    assert_eq!(
        successor
            .borrow()
            .as_ref()
            .expect("successor completion")
            .as_ref()
            .expect_err("test completion is an error")
            .code(),
        publisher_protocol::StableErrorCode::OperationCanceled
    );
}

#[test]
fn publisher_config_admission_maps_only_cross_instance_domain_conflicts() {
    let existing_instance = publisher_begin_test_key().instance();
    let requested_instance: ProjectInstanceId = "00000000-0000-4000-8000-000000000156"
        .parse()
        .expect("valid conflicting project instance");
    let conflict = DomainError::Conflict {
        domain: DomainPattern::Exact(
            "shared.localhost"
                .parse()
                .expect("valid shared domain name"),
        ),
        existing: Box::new(DomainTarget::Service {
            project_instance_id: existing_instance,
            service_name: Some("existing".to_owned()),
            primary: true,
        }),
        requested: Box::new(DomainTarget::Service {
            project_instance_id: requested_instance,
            service_name: Some("workbench".to_owned()),
            primary: true,
        }),
    };
    let error = anyhow::Error::new(conflict.clone())
        .context("failed to build the candidate domain projection");
    let mapped = ProcessManager::publisher_config_admission_error(&error);
    assert_eq!(
        mapped.code(),
        publisher_protocol::StableErrorCode::DomainConflict
    );
    assert_eq!(
        mapped.retry(),
        publisher_protocol::RetryClass::AfterExternalChange
    );

    let DomainError::Conflict {
        domain,
        existing,
        mut requested,
    } = conflict
    else {
        unreachable!("constructed a domain conflict")
    };
    let DomainTarget::Service {
        project_instance_id,
        ..
    } = requested.as_mut()
    else {
        unreachable!("constructed a service target")
    };
    *project_instance_id = existing_instance;
    let same_instance = anyhow::Error::new(DomainError::Conflict {
        domain,
        existing,
        requested,
    });
    assert_eq!(
        ProcessManager::publisher_config_admission_error(&same_instance).code(),
        publisher_protocol::StableErrorCode::Internal
    );
    assert_eq!(
        ProcessManager::publisher_config_admission_error(&same_instance).retry(),
        publisher_protocol::RetryClass::AfterExternalChange
    );
}

#[test]
fn publisher_config_admission_untyped_fallback_is_retryable_internal() {
    let error = anyhow::anyhow!("unexpected cold-admission invariant")
        .context("publisher config application failed");
    let mapped = ProcessManager::publisher_config_admission_error(&error);
    assert_eq!(mapped.code(), publisher_protocol::StableErrorCode::Internal);
    assert_eq!(
        mapped.retry(),
        publisher_protocol::RetryClass::AfterExternalChange
    );
    assert!(mapped.action().is_some());
}

#[test]
fn publisher_config_admission_preserves_hosts_sync_failure_through_rollback_context() {
    let error = anyhow::anyhow!("privileged helper rejected the complete host set")
        .context(CompleteHostSetSyncFailure)
        .context("failed to apply the candidate complete hosts projection")
        .context("rollback also required recovery");
    let mapped = ProcessManager::publisher_config_admission_error(&error);
    assert_eq!(
        mapped.code(),
        publisher_protocol::StableErrorCode::HostsSyncFailed
    );
    assert_eq!(
        mapped.retry(),
        publisher_protocol::RetryClass::AfterExternalChange
    );
}

#[tokio::test]
async fn blocked_hosts_convergence_does_not_own_publisher_transition_boundary() {
    let (_directory, mut manager, catalog_base, catalog_target, _previous_hosts, _candidate_hosts) =
        catalog_publication_fixture().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    manager.set_host_syncer(MockHostSetWriter::blocking(
        entered.clone(),
        release.clone(),
    ));
    // Initial registration nests catalog publication inside a healthy
    // lifecycle journal transaction; that healthy outer marker must not
    // turn a blocked hosts writer into lease-operation starvation.
    manager
        .publication
        .set_lifecycle_recovery_required_for_test(true);

    let publishing_manager = manager.clone();
    let publication = tokio::spawn(async move {
        let publication_guard = publishing_manager.publication.lock().await;
        publishing_manager
            .publish_catalog_transition_locked(&publication_guard, catalog_base, catalog_target)
            .await
            .into_result()
    });
    entered.notified().await;

    assert!(manager.publication.is_catalog_publication_in_flight());
    assert!(manager.publisher.transition_lock().try_lock().is_ok());
    assert!(manager.ensure_publisher_mutation_available().is_ok());

    release.notify_one();
    publication
        .await
        .expect("catalog publication task")
        .expect("catalog publication completes");
    manager
        .publication
        .set_lifecycle_recovery_required_for_test(false);
    assert!(!manager.publication.is_catalog_publication_in_flight());
}

#[tokio::test]
async fn catalog_v5_migration_backs_up_and_publishes_v6_transactionally() {
    let (directory, mut manager, catalog_base, _catalog_target, previous_hosts, _candidate_hosts) =
        catalog_publication_fixture().await;
    let raw_v5 = encode_v5_catalog(&catalog_base);
    tokio::fs::write(catalog_base.storage_path(), &raw_v5)
        .await
        .expect("install v5 migration source");
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

    manager
        .migrate_catalog_schema_if_needed()
        .await
        .expect("migrate v5 catalog");

    assert_eq!(
        catalog_schema_version(catalog_base.storage_path())
            .await
            .expect("inspect migrated schema"),
        Some(u64::from(locald_core::catalog::CATALOG_VERSION))
    );
    assert_eq!(
        tokio::fs::read(directory.path().join("catalog-v5.json"))
            .await
            .expect("read exact v5 backup"),
        raw_v5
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
            .expect("load cleared migration journal")
            .is_none()
    );
}

#[tokio::test]
async fn catalog_commit_serializes_publisher_renew_until_declaration_retirement() {
    let directory = tempdir().expect("create publisher serialization fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create publisher serialization project");
    let config_path = project_path.join("locald.toml");
    std::fs::write(
        &config_path,
        r#"
[project]
name = "publisher-serialization"
domain = "publisher-serialization.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]

[services.retained]
type = "published"
domains = ["retained"]
"#,
    )
    .expect("write publisher serialization config");
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::with_path(
            directory.path().join("catalog.json"),
        ))),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create publisher serialization manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("admit publisher serialization config");
    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve publisher serialization instance");
    let authority = manager.publisher_authority();
    let principal =
        PublisherPrincipal::new(501, 45, crate::publication::PublisherProcessBirth::Test(4));
    let PublisherAcquisitionPreparation::Required(permit) = authority
        .reserve_acquisition(
            ServiceKey::new(instance_id, ServiceName::new("workbench")),
            principal.clone(),
            None,
        )
        .await
        .expect("reserve serialized publication")
    else {
        panic!("fresh serialized publication requires preparation");
    };
    let prepared = authority
        .complete_acquisition_preparation(permit)
        .await
        .expect("complete serialized publication preparation");
    let acquired = manager
        .acquire_published_endpoint(
            prepared.acquisition_attempt_handle(),
            &principal,
            prepared.origin(),
            RetainedListenerCapability::new(
                crate::publication::ListenerIdentity::Test(4),
                Arc::new(()),
            ),
        )
        .await
        .expect("acquire serialized publication");

    std::fs::write(
        &config_path,
        r#"
[project]
name = "publisher-serialization"
domain = "publisher-serialization.localhost"

[services.retained]
type = "published"
domains = ["retained"]
"#,
    )
    .expect("remove the live published declaration");
    let reached = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    manager.set_pause_hook(
        HookPoint::CatalogVerification,
        ConfigPublicationHook {
            reached: reached.clone(),
            resume: resume.clone(),
        },
    );
    let apply = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.apply_config(project_path, None, false).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, reached.notified())
        .await
        .expect("removal commits catalog before authority reconciliation");

    let renew = tokio::spawn({
        let manager = manager.clone();
        let principal = principal.clone();
        let lease = acquired.lease_handle().clone();
        async move { manager.renew_published_endpoint(&lease, &principal).await }
    });
    tokio::task::yield_now().await;
    assert!(
        !renew.is_finished(),
        "publisher renewal waits on the catalog/authority publication boundary"
    );
    resume.notify_one();
    apply
        .await
        .expect("join declaration removal")
        .expect("publish declaration removal");
    let error = renew
        .await
        .expect("join fenced publisher renewal")
        .expect_err("removed declaration retires the old lease");
    assert_eq!(error.code(), publisher_protocol::StableErrorCode::LeaseLost);
}

#[tokio::test]
async fn failed_candidate_hosts_restore_previous_set_without_publishing_catalog() {
    let (_directory, mut manager, catalog_base, catalog_target, previous_hosts, candidate_hosts) =
        catalog_publication_fixture().await;
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::scripted(
        calls.clone(),
        Arc::new(StdMutex::new(VecDeque::from([true, false]))),
    ));

    let publication_guard = manager.publication.lock().await;
    let error = manager
        .publish_catalog_transition_locked(&publication_guard, catalog_base.clone(), catalog_target)
        .await
        .into_result()
        .expect_err("candidate hosts must fail");
    assert!(error.to_string().contains("candidate complete hosts"));
    assert_eq!(*manager.publication.registry().lock().await, catalog_base);
    assert_eq!(
        calls
            .lock()
            .expect("scripted host sync call mutex poisoned")
            .as_slice(),
        &[candidate_hosts.as_strings(), previous_hosts.as_strings()]
    );
    assert!(
        manager
            .publication
            .catalog_publication_journal()
            .load(catalog_base.storage_path())
            .await
            .expect("load cleared aborted journal")
            .is_none()
    );
    assert!(
        !manager
            .publication
            .is_catalog_publication_recovery_required()
    );
}

#[tokio::test]
async fn publisher_resolution_returns_unregistered_git_identity_without_catalog_mutation() {
    let directory = tempdir().expect("create publisher resolution directory");
    let project_path = directory.path().join("git-project");
    std::fs::create_dir(&project_path).expect("create Git project");
    git(&project_path, &["init", "-b", "main"]);
    std::fs::write(
        project_path.join("locald.toml"),
        "[project]\nname = \"git\"\n",
    )
    .expect("write Git project config");
    let manager = unregistered_availability_manager(directory.path());
    let catalog_before = manager.publication.registry().lock().await.clone();

    let resolved = manager
        .resolve_published_endpoint_project_instance(&project_path)
        .await
        .expect("bootstrap and resolve unregistered physical Git identity");
    let expected = Registry::discover(project_path.clone())
        .await
        .expect("inspect bootstrapped stable Git identity")
        .git_project_instance_id()
        .expect("Git discovery has a project instance identity");
    let repeated = manager
        .resolve_published_endpoint_project_instance(&project_path)
        .await
        .expect("repeat stable unregistered Git identity resolution");
    let catalog_after = manager.publication.registry().lock().await.clone();

    assert_eq!(resolved, expected);
    assert_eq!(repeated, expected);
    assert_eq!(catalog_after, catalog_before);
    assert!(!directory.path().join("catalog.json").exists());
}

#[tokio::test]
async fn publisher_resolution_requires_catalog_identity_for_non_git_projects() {
    let directory = tempdir().expect("create publisher resolution directory");
    let project_path = directory.path().join("non-git-project");
    std::fs::create_dir(&project_path).expect("create non-Git project");
    std::fs::write(
        project_path.join("locald.toml"),
        "[project]\nname = \"non-git\"\n",
    )
    .expect("write non-Git project config");
    let manager = unregistered_availability_manager(directory.path());

    let error = manager
        .resolve_published_endpoint_project_instance(&project_path)
        .await
        .expect_err("unregistered non-Git identity must not be synthesized");

    assert!(format!("{error:#}").contains("run `locald up` once"));
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .is_empty()
    );
}

#[tokio::test]
async fn publisher_resolution_accepts_registered_non_git_identity() {
    let directory = tempdir().expect("create publisher resolution directory");
    let project_path = directory.path().join("registered-non-git-project");
    let (manager, expected, _) =
        availability_manager(directory.path(), &project_path, "registered-non-git").await;

    let resolved = manager
        .resolve_published_endpoint_project_instance(&project_path)
        .await
        .expect("resolve registered non-Git identity");

    assert_eq!(resolved, expected);
}

#[tokio::test]
async fn publisher_resolution_rejects_relative_project_locators() {
    let directory = tempdir().expect("create publisher resolution directory");
    let manager = unregistered_availability_manager(directory.path());

    let error = manager
        .resolve_published_endpoint_project_instance(Path::new("relative/project"))
        .await
        .expect_err("relative publisher locator must fail");

    assert!(format!("{error:#}").contains("must be an absolute path"));
}

#[cfg(unix)]
#[tokio::test]
async fn publisher_resolution_rejects_non_utf8_project_locators() {
    use std::os::unix::ffi::OsStringExt as _;

    let directory = tempdir().expect("create publisher resolution directory");
    let manager = unregistered_availability_manager(directory.path());
    let locator = PathBuf::from(std::ffi::OsString::from_vec(
        b"/tmp/locald-publisher-\xff".to_vec(),
    ));

    let error = manager
        .resolve_published_endpoint_project_instance(&locator)
        .await
        .expect_err("non-UTF-8 publisher locator must fail");

    assert!(format!("{error:#}").contains("must be valid UTF-8"));
}

#[tokio::test]
async fn cli_detach_releases_the_manual_demand_created_by_legacy_start() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("cli-detach-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "cli-detach").await;
    write_availability_worker_config(
        &project_path,
        "cli-detach",
        "cli-detach.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let session = ManualCliSession::new(std::process::id());
    let source = session.attachment_source();

    manager
        .start_with_manual_cli_session(project_path.clone(), None, false, Some(session))
        .await
        .expect("paired Start publishes the Manual CLI session");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load CLI availability");
    let attached = availability
        .snapshot()
        .await
        .expect("read attached CLI demands");
    let session_demand =
        manual_cli_session_demand(&session).expect("manual CLI session demand should be valid");
    assert!(
        attached
            .demands()
            .iter()
            .any(|demand| demand.key() == &session_demand)
    );
    assert!(
        attached.demands().iter().any(|demand| {
            demand.key().kind() == locald_core::DemandKind::LegacyProcessAttachment
        })
    );

    manager
        .project_detach(project_path, Some(source))
        .await
        .expect("Ctrl-C compatibility detach releases the CLI session");

    let detached = availability
        .snapshot()
        .await
        .expect("read detached CLI demands");
    assert!(detached.demands().is_empty());
    assert!(detached.shutdown_cooldown_until().is_some());
}

#[tokio::test]
async fn dead_manual_cli_session_reaper_releases_both_owned_demands() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("dead-cli-session-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "dead-cli-session").await;
    write_availability_worker_config(
        &project_path,
        "dead-cli-session",
        "dead-cli-session.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let session = ManualCliSession::new(u32::MAX);
    manager
        .start_with_manual_cli_session(project_path.clone(), None, false, Some(session))
        .await
        .expect("publish eventually stale Manual CLI session");
    let evidence = manager
        .attachments
        .lock()
        .await
        .snapshot()
        .compatibility_evidence_at(
            &ProcessManager::canonicalize_path(&project_path),
            SystemTime::now(),
            ProcessManager::legacy_pid_alive,
        );
    assert_eq!(evidence.attachments.len(), 1);
    assert!(!evidence.attachments[0].alive);

    manager
        .reconcile_legacy_attachment_project(project_path.clone())
        .await
        .expect("reap dead Manual CLI session");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load reaped Manual CLI availability");
    let reaped = availability
        .snapshot()
        .await
        .expect("read reaped Manual CLI availability");
    assert!(
        reaped.demands().is_empty(),
        "dead session left availability demands: {:#?}",
        reaped.demands()
    );
    assert!(reaped.shutdown_cooldown_until().is_some());
    assert!(
        manager
            .attachments
            .lock()
            .await
            .snapshot()
            .project(&project_path)
            .attachments
            .is_empty()
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up reaped Manual CLI project");
}

#[tokio::test]
async fn new_attachment_reaping_a_dead_manual_cli_session_releases_both_owned_demands() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("reattached-dead-cli-session-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "reattached-dead-cli-session").await;
    write_availability_worker_config(
        &project_path,
        "reattached-dead-cli-session",
        "reattached-dead-cli-session.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let stale_session = ManualCliSession::new(u32::MAX);
    manager
        .start_with_manual_cli_session(project_path.clone(), None, false, Some(stale_session))
        .await
        .expect("publish eventually stale Manual CLI session");
    let editor = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "replacement-window".to_owned(),
        pid: Some(std::process::id()),
    };

    manager
        .project_attach(project_path.clone(), editor.clone())
        .await
        .expect("new editor attachment reaps the stale Manual CLI session");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load reattached availability");
    let reattached = availability
        .snapshot()
        .await
        .expect("read reattached availability");
    let stale_manual =
        manual_cli_session_demand(&stale_session).expect("construct stale Manual CLI demand");
    let stale_process =
        availability_demand_for_attachment_source(&stale_session.attachment_source())
            .expect("construct stale process demand")
            .expect("Manual CLI session has a process demand");
    assert!(
        reattached
            .demands()
            .iter()
            .all(|lease| lease.key() != &stale_manual && lease.key() != &stale_process)
    );
    assert!(
        reattached
            .demands()
            .iter()
            .any(|lease| { lease.key().kind() == locald_core::DemandKind::VsCodeWindow })
    );

    manager
        .project_detach(project_path, Some(editor))
        .await
        .expect("detach replacement editor");
    let detached = availability
        .snapshot()
        .await
        .expect("read fully detached availability");
    assert!(
        detached.demands().is_empty(),
        "replacement detach left orphan demands: {:#?}",
        detached.demands()
    );
    assert!(detached.shutdown_cooldown_until().is_some());
}

#[tokio::test]
async fn bulk_detach_releases_a_removed_manual_cli_session() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("bulk-cli-detach-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "bulk-cli-detach").await;
    write_availability_worker_config(
        &project_path,
        "bulk-cli-detach",
        "bulk-cli-detach.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let session = ManualCliSession::new(std::process::id());
    manager
        .start_with_manual_cli_session(project_path.clone(), None, false, Some(session))
        .await
        .expect("paired Start publishes the Manual CLI session");
    manager
        .project_detach(project_path, None)
        .await
        .expect("bulk detach releases every compatibility owner");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load bulk-detach availability");
    let detached = availability
        .snapshot()
        .await
        .expect("read bulk-detached availability");
    assert!(detached.demands().is_empty());
    assert!(detached.shutdown_cooldown_until().is_some());
}

#[tokio::test]
async fn owner_reconciliation_publishes_without_entering_runtime_prepare() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("publication-only-owner-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "publication-only-owner").await;
    write_availability_worker_config(
        &project_path,
        "publication-only-owner",
        "publication-only-owner.localhost",
        &["web"],
    );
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
        .expect("map live process owner")
        .expect("CLI owner has a demand");
    let expired_at = SystemTime::now()
        .checked_sub(locald_core::LEGACY_PROCESS_DEMAND_TTL + std::time::Duration::from_secs(1))
        .expect("construct expired lease time");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load publication-only availability");
    availability
        .apply_batch(
            &AvailabilityBatch::new(expired_at)
                .with_operation(AvailabilityBatchOperation::EnsureDemand(demand.clone())),
        )
        .await
        .expect("seed expired process demand");
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.replace_project(
            &project_path,
            vec![Attachment {
                project_path: project_path.clone(),
                source,
                created_at: expired_at,
            }],
            false,
        );
        attachments.set_instance_owner(&project_path, instance_id);
    }
    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    manager.factories.insert(
        0,
        MockServiceFactory::blocking_prepare(
            prepare_entered.clone(),
            release_prepare.clone(),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        manager.reconcile_legacy_attachment_owners(),
    )
    .await
    .expect("owner publication returns before runtime prepare")
    .expect("owner publication succeeds");
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            prepare_entered.notified()
        )
        .await
        .is_err()
    );
    let renewed = availability
        .snapshot()
        .await
        .expect("read publication-only renewal");
    assert!(
        renewed
            .demands()
            .iter()
            .find(|lease| lease.key() == &demand)
            .and_then(locald_core::DemandLease::expires_at)
            .is_some_and(|expiry| expiry > SystemTime::now())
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
    .expect("explicit convergence enters runtime prepare");
    release_prepare.notify_one();
    convergence
        .await
        .expect("convergence task joins")
        .expect("convergence completes after prepare release");
}

#[tokio::test]
async fn cold_v1_migration_backs_up_and_publishes_one_restart_stable_authority() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("cold-v1-project");
    std::fs::create_dir_all(&project_path).expect("create cold v1 project");
    let paths = locald_core::CatalogPaths::for_data_dir(dir.path());
    let registry = serde_json::json!({
        "projects": {
            project_path.to_string_lossy().as_ref(): {
                "path": project_path,
                "name": "cold-v1",
                "pinned": true,
                "last_seen": SystemTime::now()
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize cold v1 registry"),
    )
    .await
    .expect("write cold v1 registry");
    let cli_source = AttachmentSource::CLI {
        pid: std::process::id(),
    };
    let editor_source = AttachmentSource::Editor {
        name: "vscode".to_owned(),
        id: "cold-v1-window".to_owned(),
        pid: None,
    };
    let migration_started_at = SystemTime::now();
    let mut legacy_attachments = AttachmentStore::new(paths.legacy_attachments.clone());
    legacy_attachments.replace_project(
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
                source: cli_source.clone(),
                created_at: SystemTime::now(),
            },
            Attachment {
                project_path: project_path.clone(),
                source: editor_source.clone(),
                created_at: migration_started_at - std::time::Duration::from_secs(5 * 60),
            },
        ],
        true,
    );
    legacy_attachments
        .save()
        .await
        .expect("persist cold v1 attachments");
    let state_manager = Arc::new(StateManager::with_path(paths.legacy_runtime_state.clone()));
    state_manager
        .save(&ServerState::default())
        .await
        .expect("persist cold v1 runtime state");
    let registry_bytes =
        std::fs::read(&paths.legacy_registry).expect("read cold v1 registry source");
    let attachment_bytes =
        std::fs::read(&paths.legacy_attachments).expect("read cold v1 attachment source");
    let runtime_bytes =
        std::fs::read(&paths.legacy_runtime_state).expect("read cold v1 runtime source");

    let catalog = Registry::load_from_paths_for_lifecycle_recovery(paths.clone(), true)
        .await
        .expect("build cold v1 catalog candidate");
    assert!(!paths.catalog.exists());
    let instance_id = *catalog
        .instances
        .keys()
        .next()
        .expect("cold v1 candidate has one instance");
    let availability_data_dir = dir.path().join("availability-data");
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        state_manager,
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(legacy_attachments)),
        None,
        availability_data_dir.clone(),
    )
    .expect("create cold v1 migration manager");
    manager.set_host_syncer(MockHostSetWriter::noop());

    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("migrate cold v1 authority");

    assert!(paths.catalog.exists());
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .migration_marker()
            .await
            .expect("load cold v1 migration marker")
            .is_some()
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect cleared cold v1 journal")
            .is_none()
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load cold v1 availability");
    let snapshot = availability
        .snapshot()
        .await
        .expect("read cold v1 availability");
    assert!(snapshot.always_on());
    assert!(snapshot.is_paused());
    assert_eq!(snapshot.trusted_launch_path(), None);
    for expected in [
        DemandKey::manual_cli(),
        availability_demand_for_attachment_source(&cli_source)
            .expect("map cold v1 CLI")
            .expect("cold v1 CLI has demand"),
        availability_demand_for_attachment_source(&editor_source)
            .expect("map cold v1 editor")
            .expect("cold v1 editor has demand"),
    ] {
        assert!(
            snapshot
                .demands()
                .iter()
                .any(|lease| lease.key() == &expected),
            "missing migrated demand {expected:?}"
        );
    }
    let migrated_editor = manager
        .attachments
        .lock()
        .await
        .attachments_for(&project_path)
        .into_iter()
        .find(|attachment| attachment.source == editor_source)
        .cloned()
        .expect("retain migrated pidless editor compatibility owner");
    assert!(migrated_editor.created_at >= migration_started_at);
    let backup_dir = availability_data_dir.join("v1-backups");
    assert!(!backup_dir.join("catalog.json").exists());
    assert_eq!(
        std::fs::read(backup_dir.join("registry.json")).expect("read cold v1 registry backup"),
        registry_bytes
    );
    assert_eq!(
        std::fs::read(backup_dir.join("attachments.json")).expect("read cold v1 attachment backup"),
        attachment_bytes
    );
    assert_eq!(
        std::fs::read(backup_dir.join("state.json")).expect("read cold v1 runtime backup"),
        runtime_bytes
    );
    let catalog_after = std::fs::read(&paths.catalog).expect("read migrated catalog");
    let availability_after = std::fs::read(availability_path(&availability_data_dir, instance_id))
        .expect("read migrated availability");
    let attachments_after =
        std::fs::read(&paths.legacy_attachments).expect("read migrated compatibility state");

    let catalog = Registry::load_from_paths_for_lifecycle_recovery(paths.clone(), false)
        .await
        .expect("reload exact migrated catalog");
    let mut attachments = AttachmentStore::new(paths.legacy_attachments.clone());
    attachments
        .load_exact()
        .await
        .expect("reload exact migrated compatibility state");
    let mut fresh = ProcessManager::new_with_availability_data_dir(
        dir.path().join("fresh-notify.sock"),
        Arc::new(StateManager::with_path(paths.legacy_runtime_state.clone())),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(attachments)),
        None,
        availability_data_dir.clone(),
    )
    .expect("create fresh migrated manager");
    fresh.set_host_syncer(MockHostSetWriter::noop());
    fresh
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("reopen migrated authority idempotently");

    assert_eq!(
        std::fs::read(&paths.catalog).expect("reread migrated catalog"),
        catalog_after
    );
    assert_eq!(
        std::fs::read(availability_path(&availability_data_dir, instance_id))
            .expect("reread migrated availability"),
        availability_after
    );
    assert_eq!(
        std::fs::read(&paths.legacy_attachments).expect("reread migrated compatibility state"),
        attachments_after
    );
}

#[tokio::test]
async fn catalog_published_replay_requires_the_catalog_target() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("catalog-phase-replay");
    let (manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "catalog-phase").await;
    let catalog_base = manager.publication.registry().lock().await.clone();
    let mut catalog_target = catalog_base.clone();
    catalog_target
        .instances
        .get_mut(&instance_id)
        .expect("catalogued replay instance")
        .pinned = true;
    let attachments = manager.attachments.lock().await.snapshot();
    let transaction = LifecycleTransaction::new(
        LifecycleTransactionKind::LifecycleMutation,
        SystemTime::now(),
        Some(
            CatalogTransactionImages::new(catalog_base.clone(), catalog_target)
                .expect("prepare catalog replay images"),
        ),
        Vec::new(),
        AttachmentTransactionImages::new(attachments.clone(), attachments),
    )
    .expect("prepare catalog replay transaction");
    let replay = journal_transaction_at_phase(
        &manager,
        &transaction,
        LifecycleTransactionPhase::CatalogPublished,
    )
    .await;

    let publication_guard = manager.publication.lock().await;
    let error = manager
        .apply_lifecycle_transaction_locked(&publication_guard, &replay)
        .await
        .expect_err("rolled-back catalog must block replay");

    assert!(format!("{error:#}").contains("catalog target is not authoritative"));
    assert_eq!(*manager.publication.registry().lock().await, catalog_base);
    assert_eq!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("reload blocked catalog journal")
            .expect("blocked catalog journal remains")
            .phase(),
        LifecycleTransactionPhase::CatalogPublished
    );
}

#[tokio::test]
async fn availability_published_replay_requires_every_availability_target() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("availability-phase-replay");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "availability-phase").await;
    let catalog = manager.publication.registry().lock().await.clone();
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load replay availability");
    let prepared = availability
        .prepare_batch(
            &AvailabilityBatch::new(SystemTime::now())
                .with_operation(AvailabilityBatchOperation::Initialize),
        )
        .await
        .expect("prepare availability replay target");
    let attachments = manager.attachments.lock().await.snapshot();
    let transaction = LifecycleTransaction::new(
        LifecycleTransactionKind::LifecycleMutation,
        prepared.batch().effective_at(),
        Some(
            CatalogTransactionImages::new(catalog.clone(), catalog)
                .expect("prepare stable catalog images"),
        ),
        vec![prepared],
        AttachmentTransactionImages::new(attachments.clone(), attachments),
    )
    .expect("prepare availability replay transaction");
    let replay = journal_transaction_at_phase(
        &manager,
        &transaction,
        LifecycleTransactionPhase::AvailabilityPublished,
    )
    .await;

    let publication_guard = manager.publication.lock().await;
    let error = manager
        .apply_lifecycle_transaction_locked(&publication_guard, &replay)
        .await
        .expect_err("rolled-back availability must block replay");

    assert!(format!("{error:#}").contains("availability for"));
    assert!(!availability_path(&availability_data_dir, instance_id).exists());
    assert_eq!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("reload blocked availability journal")
            .expect("blocked availability journal remains")
            .phase(),
        LifecycleTransactionPhase::AvailabilityPublished
    );
}

#[tokio::test]
async fn published_but_not_durable_failure_advances_automatic_retry_bookkeeping() {
    let dir = tempdir().expect("create partial-durability retry directory");
    let project_path = dir.path().join("partial-durability-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "partial-durability-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let publication_path = availability_path(&availability_data_dir, instance_id);
    let explicit_error = manager
        .finish_failed_availability_action(
            instance_id,
            ConvergenceDecision::EnsureUp,
            anyhow::anyhow!("injected explicit convergence failure"),
            Err(AvailabilityError::PublishedNotDurable {
                path: publication_path.clone(),
                reason: "injected explicit parent sync failure".to_owned(),
            }),
            None,
        )
        .expect_err("surface incomplete durability after explicit retry bookkeeping");
    assert!(format!("{explicit_error:#}").contains("published with incomplete durability"));
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(clock.time() + Duration::from_secs(30)),
        }),
        "a published explicit failure begins the retry sequence immediately"
    );

    clock.advance(Duration::from_secs(30));
    let mut claim = match manager.availability.automatic_retry_attempt(instance_id) {
        AvailabilityRetryAttempt::Claimed(claim) => claim,
        other => panic!("expected automatic retry claim, got {other:?}"),
    };

    let publication_error = AvailabilityError::PublishedNotDurable {
        path: publication_path,
        reason: "injected automatic parent sync failure".to_owned(),
    };
    let error = manager
        .finish_failed_availability_action(
            instance_id,
            ConvergenceDecision::EnsureUp,
            anyhow::anyhow!("injected convergence failure"),
            Err(publication_error),
            Some(&mut claim),
        )
        .expect_err("surface incomplete durability after retry bookkeeping");
    drop(claim);

    assert!(format!("{error:#}").contains("published with incomplete durability"));
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 2,
            next_attempt_at: Some(clock.time() + Duration::from_mins(1)),
        }),
        "a published failure advances the claimed retry instead of restoring its old deadline"
    );
}

#[tokio::test]
async fn last_owner_release_cancels_inflight_readiness_and_enters_cooldown() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("release-readiness-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "release-readiness").await;
    write_unready_availability_worker_config(
        &project_path,
        "release-readiness",
        "release-readiness.localhost",
        &["web"],
    );
    let source = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "window-a".to_owned(),
        pid: None,
    };
    let demand = availability_demand_for_attachment_source(&source)
        .expect("derive editor demand")
        .expect("editor has an availability demand");
    {
        let mut attachments = manager.attachments.lock().await;
        attachments
            .attach(Attachment {
                project_path: project_path.clone(),
                source: source.clone(),
                created_at: SystemTime::now(),
            })
            .expect("seed editor attachment");
        attachments.set_instance_owner(&project_path, instance_id);
        attachments.save().await.expect("persist editor attachment");
    }
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load release-readiness availability");
    availability
        .ensure_demand(demand)
        .await
        .expect("seed editor demand");

    let readiness_entered = Arc::new(tokio::sync::Notify::new());
    manager.set_readiness_wait_hook(readiness_entered.clone());
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::unready_start(
            Arc::new(tokio::sync::Notify::new()),
            None,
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
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, readiness_entered.notified())
        .await
        .expect("startup reaches its readiness wait");

    let detach = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        let source = source.clone();
        async move { manager.project_detach(project_path, Some(source)).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            if availability
                .snapshot()
                .await
                .expect("observe released availability")
                .demands()
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("last owner release publishes while readiness is pending");

    let (convergence_result, detach_result) =
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(convergence, detach)
        })
        .await
        .expect("owner release cancels the stale readiness wait");
    assert!(matches!(
        convergence_result
            .expect("startup convergence task joins")
            .expect("released startup converges to current availability"),
        ConvergenceDecision::PreserveRuntimeUntil { .. }
    ));
    detach_result
        .expect("detach task joins")
        .expect("detach converges the released owner");

    let snapshot = availability
        .snapshot()
        .await
        .expect("read release cooldown");
    assert!(snapshot.demands().is_empty());
    assert!(snapshot.shutdown_cooldown_until().is_some());
    assert_eq!(
        stop_count.load(Ordering::SeqCst),
        0,
        "the existing runtime remains available only for the normal cooldown"
    );
    assert!(
        manager
            .get_service_controller("release-readiness:web")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn legacy_force_stop_publishes_pause_during_in_flight_start() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("force-stop-race-project");
    let (mut manager, _instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "force-stop-race").await;
    write_unready_availability_worker_config(
        &project_path,
        "force-stop-race",
        "force-stop-race.localhost",
        &["web"],
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::unready_start(entered.clone(), None, stop_count.clone()),
    );

    let start = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.start(project_path, None, false).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, entered.notified())
        .await
        .expect("startup reaches blocking readiness");

    let stop = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.project_force_stop(project_path).await }
    });
    let instance_id = manager
        .availability_instance_for_path(&project_path)
        .await
        .expect("resolve force-stop project")
        .0;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load force-stop availability");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if availability
                .snapshot()
                .await
                .expect("observe force-stop availability")
                .is_paused()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("legacy force stop publishes pause promptly");

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let (start_result, stop_result) = tokio::join!(start, stop);
        start_result
            .expect("start task joins")
            .expect("superseded start converges to stop");
        stop_result
            .expect("stop task joins")
            .expect("legacy force stop converges");
    })
    .await
    .expect("force stop cancels startup promptly");

    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(manager.attachments.lock().await.is_stopped(&project_path));
    assert!(
        manager
            .get_service_controller("force-stop-race:web")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn direct_always_on_disable_publishes_during_prepare() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("direct-unpin-prepare-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "direct-unpin-prepare").await;
    write_availability_worker_config(
        &project_path,
        "direct-unpin-prepare",
        "direct-unpin-prepare.localhost",
        &["web"],
    );
    {
        let mut registry = manager.publication.registry().lock().await;
        assert!(registry.pin_project(&project_path));
        registry.save().await.expect("persist seeded catalog pin");
    }
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load direct unpin availability");
    availability
        .set_always_on(true)
        .await
        .expect("seed direct Always On policy");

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
    .expect("direct Always On startup reaches blocking prepare");

    let disable = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.project_set_always_on(&project_path, false).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if !availability
                .snapshot()
                .await
                .expect("observe direct Always On policy")
                .always_on()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("direct Always On disable publishes while prepare is blocked");
    assert!(!disable.is_finished());
    release_prepare.notify_one();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        convergence
            .await
            .expect("startup convergence task joins")
            .expect("superseded startup convergence succeeds");
        disable
            .await
            .expect("direct disable task joins")
            .expect("direct Always On disable converges");
    })
    .await
    .expect("direct disable and superseded startup finish promptly");
    assert_eq!(start_count.load(Ordering::SeqCst), 0);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("direct-unpin-prepare:web")
            .await
            .is_none()
    );
    assert!(
        !manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .get(&instance_id)
            .expect("directly unpinned project remains catalogued")
            .pinned
    );
}

#[tokio::test]
async fn registry_unpin_publishes_always_on_disable_during_prepare() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("registry-unpin-prepare-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "registry-unpin-prepare").await;
    write_availability_worker_config(
        &project_path,
        "registry-unpin-prepare",
        "registry-unpin-prepare.localhost",
        &["web"],
    );
    {
        let mut registry = manager.publication.registry().lock().await;
        assert!(registry.pin_project(&project_path));
        registry.save().await.expect("persist seeded registry pin");
    }
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load registry unpin availability");
    availability
        .set_always_on(true)
        .await
        .expect("seed registry Always On policy");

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
    .expect("registry-pinned startup reaches blocking prepare");

    let unpin = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.registry_unpin(&project_path).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if !availability
                .snapshot()
                .await
                .expect("observe registry Always On policy")
                .always_on()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("registry unpin publishes while prepare is blocked");
    assert!(!unpin.is_finished());
    release_prepare.notify_one();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        convergence
            .await
            .expect("registry startup convergence task joins")
            .expect("registry superseded startup convergence succeeds");
        unpin
            .await
            .expect("registry unpin task joins")
            .expect("registry unpin converges");
    })
    .await
    .expect("registry unpin and superseded startup finish promptly");
    assert_eq!(start_count.load(Ordering::SeqCst), 0);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("registry-unpin-prepare:web")
            .await
            .is_none()
    );
    assert!(
        !manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .get(&instance_id)
            .expect("registry-unpinned project remains catalogued")
            .pinned
    );
}

#[tokio::test]
async fn released_demand_during_prepare_prevents_service_spawn() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("released-prepare-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "released-prepare").await;
    write_availability_worker_config(
        &project_path,
        "released-prepare",
        "released-prepare.localhost",
        &["web"],
    );

    let demand = DemandKey::manual_cli();
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load project availability");
    availability
        .ensure_demand(demand.clone())
        .await
        .expect("acquire demand before startup");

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

    let start = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.start(project_path, None, false).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("startup reaches the prepared pre-spawn boundary");

    availability
        .release_demand(&demand)
        .await
        .expect("release demand while prepare is blocked");
    release_prepare.notify_one();

    tokio::time::timeout(std::time::Duration::from_secs(2), start)
        .await
        .expect("superseded startup returns promptly")
        .expect("startup task joins")
        .expect("startup converges to the released demand");

    assert_eq!(start_count.load(Ordering::SeqCst), 0);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("released-prepare:web")
            .await
            .is_none()
    );
    assert!(
        !availability
            .desired_up()
            .await
            .expect("reload released availability")
    );
    let snapshot = availability
        .snapshot()
        .await
        .expect("reload released cooldown");
    assert!(snapshot.shutdown_cooldown_until().is_some());
}

#[tokio::test]
async fn legacy_detach_publishes_last_owner_release_during_prepare() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("detach-prepare-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "detach-prepare").await;
    write_availability_worker_config(
        &project_path,
        "detach-prepare",
        "detach-prepare.localhost",
        &["web"],
    );
    let source = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "window-a".to_owned(),
        pid: None,
    };
    let demand = availability_demand_for_attachment_source(&source)
        .expect("derive editor demand")
        .expect("editor has an availability demand");
    {
        let mut attachments = manager.attachments.lock().await;
        attachments
            .attach(Attachment {
                project_path: project_path.clone(),
                source: source.clone(),
                created_at: SystemTime::now(),
            })
            .expect("seed editor attachment");
        attachments.set_instance_owner(&project_path, instance_id);
        attachments.save().await.expect("persist editor attachment");
    }
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load detach availability");
    availability
        .ensure_demand(demand)
        .await
        .expect("seed editor demand");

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
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("convergence reaches blocking prepare");

    let detach = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        let source = source.clone();
        async move { manager.project_detach(project_path, Some(source)).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            let detached = manager
                .attachments
                .lock()
                .await
                .attachments_for(&project_path)
                .is_empty();
            let released = availability
                .snapshot()
                .await
                .expect("observe detached availability")
                .demands()
                .is_empty();
            if detached && released {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detach publishes attachment and demand release promptly");
    release_prepare.notify_one();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        convergence
            .await
            .expect("convergence task joins")
            .expect("released owner supersedes startup");
        detach
            .await
            .expect("detach task joins")
            .expect("detach converges released owner");
    })
    .await
    .expect("detach and convergence finish promptly");

    assert_eq!(start_count.load(Ordering::SeqCst), 0);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        availability
            .snapshot()
            .await
            .expect("load detach cooldown")
            .shutdown_cooldown_until()
            .is_some()
    );
}

#[tokio::test]
async fn cancelling_an_admitted_transition_releases_shutdown() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("cancelled-admission-project");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "cancelled-admission").await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let transition_task = tokio::spawn({
        let manager = manager.clone();
        let entered = entered.clone();
        let release = release.clone();
        async move {
            manager
                .run_admitted_availability_transition(|| async {
                    entered.notify_one();
                    release.notified().await;
                    Ok(())
                })
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
        .await
        .expect("transition enters its admitted scope");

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
    .expect("shutdown publishes its lifecycle gate");
    assert!(!shutdown_task.is_finished());

    transition_task.abort();
    assert!(
        transition_task
            .await
            .expect_err("join cancelled transition")
            .is_cancelled()
    );
    tokio::time::timeout(std::time::Duration::from_secs(1), shutdown_task)
        .await
        .expect("cancelled admission releases the shutdown writer")
        .expect("join shutdown")
        .expect("finish shutdown after cancellation");
}

#[tokio::test]
async fn registry_clean_synchronizes_released_domain_claims() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("missing-project");
    std::fs::create_dir(&project_path).expect("create project");
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover project");
    let instance_id = catalog
        .register_project(discovery, Some("missing".to_owned()))
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "missing.localhost".parse().expect("valid domain"),
                instance_id,
                "missing:web".to_owned(),
            )],
        )
        .expect("record claim");
    catalog.save().await.expect("persist catalog");
    std::fs::remove_dir(&project_path).expect("remove project");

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
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));
    let unrelated_instance = alternate_test_instance_id();
    for (buffered_instance, message) in [
        (instance_id, "retired history"),
        (unrelated_instance, "preserved history"),
    ] {
        manager.logs.push_buffered_log_for_test(
            ServiceKey::new(buffered_instance, "workbench"),
            LogEntry {
                timestamp: 1,
                service: "workbench".to_owned(),
                instance_id: Some(buffered_instance),
                service_name: Some("workbench".to_owned()),
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: message.to_owned(),
            },
        );
    }
    let mut events = manager.event_sender.subscribe();

    assert_eq!(manager.registry_clean().await.expect("clean registry"), 1);
    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[expected_hosts(&[])]
    );
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("missing.localhost")
            .is_none()
    );
    assert!(
        manager
            .get_recent_logs_for_instance(Some(instance_id))
            .is_empty()
    );
    assert_eq!(
        manager
            .get_recent_logs_for_instance(Some(unrelated_instance))
            .iter()
            .map(|entry| entry.message.as_str())
            .collect::<Vec<_>>(),
        vec!["preserved history"]
    );
    let retired_instances = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            Event::LogInstanceRetired(instance_id) => Some(instance_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(retired_instances, vec![instance_id]);
}

#[tokio::test]
async fn removed_service_releases_claim_after_successful_stop() {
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
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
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
                "reload.localhost".parse().expect("valid domain"),
                instance_id,
                "reload:web".to_owned(),
            )],
        )
        .expect("record existing claim");
    catalog.save().await.expect("persist existing catalog");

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
    let mut service = test_service(
        test_config_with_domain("reload", "reload.localhost"),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(Arc::new(Mutex::new(MockController::new(
            "reload:web",
            RuntimeState {
                pid: Some(42),
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )))),
        canonical_path,
    );
    service.instance_id = instance_id;
    manager
        .services
        .lock()
        .await
        .insert_display("reload:web".to_owned(), service);
    let host_sync_calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(host_sync_calls.clone()));

    manager
        .apply_config(project_path, None, false)
        .await
        .expect("publish removal after stop");

    assert!(
        manager
            .services
            .lock()
            .await
            .get_display("reload:web")
            .is_none()
    );
    assert!(
        registry
            .lock()
            .await
            .domain_index()
            .resolve("reload.localhost")
            .is_none()
    );
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("reload.localhost")
            .is_none()
    );
    assert_eq!(
        host_sync_calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[expected_hosts(&[])]
    );
}

#[tokio::test]
async fn removing_project_synchronizes_released_domain_claims() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("removed-project");
    std::fs::create_dir(&project_path).expect("create project");
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover project");
    let instance_id = catalog
        .register_project(discovery, Some("removed".to_owned()))
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "removed.localhost".parse().expect("valid domain"),
                instance_id,
                "removed:web".to_owned(),
            )],
        )
        .expect("record claim");
    catalog.save().await.expect("persist catalog");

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
    let calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));
    let mut events = manager.event_sender.subscribe();
    manager.logs.push_buffered_log_for_test(
        ServiceKey::new(instance_id, "web"),
        LogEntry {
            timestamp: 1,
            service: "removed:web".to_owned(),
            instance_id: Some(instance_id),
            service_name: Some("web".to_owned()),
            service_domain: None,
            stream: locald_core::ipc::LogStream::Stdout,
            message: "retired history".to_owned(),
        },
    );

    manager
        .remove_project(&project_path)
        .await
        .expect("remove project");

    assert_eq!(
        calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[expected_hosts(&[])]
    );
    assert!(registry.lock().await.get_project(&project_path).is_none());
    let emitted = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        emitted.contains(&Event::LogInstanceRetired(instance_id)),
        "successful removal emits exact-instance log retirement: {emitted:?}"
    );
    assert!(
        manager
            .get_recent_logs_for_instance(Some(instance_id))
            .is_empty()
    );
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("removed.localhost")
            .is_none()
    );
}

#[tokio::test]
async fn published_service_is_catalogued_without_a_runtime_controller() {
    let directory = tempdir().expect("create published service fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create published project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "published-app"
domain = "published-app.localhost"

[services.workbench]
type = "published"
domains = ["workbench", "alias", "*.preview"]
health_check = { type = "http", path = "/ready", interval = 2, timeout = 3 }
"#,
    )
    .expect("write published project config");
    let registry = Arc::new(Mutex::new(Registry::with_path(
        directory.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        registry,
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create published service manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;

    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("admit published service declaration");
    manager
        .validate_published_origins_for_https_listener(Some(4443))
        .await
        .expect("the admitted sandbox origin matches its listener");
    let mismatch = manager
        .validate_published_origins_for_https_listener(Some(5443))
        .await
        .expect_err("a changed sandbox listener requires explicit re-admission");
    assert!(mismatch.to_string().contains("do not match"));
    let missing_listener = manager
        .validate_published_origins_for_https_listener(None)
        .await
        .expect_err("a durable published origin requires HTTPS");
    assert!(
        missing_listener
            .to_string()
            .contains("working HTTPS listener")
    );

    assert!(manager.services.lock().await.is_empty());
    assert!(
        manager
            .publisher
            .listener_runtimes()
            .lock()
            .await
            .is_empty()
    );
    let services = manager.list().await;
    assert_eq!(services.len(), 1);
    let status = &services[0];
    assert_eq!(
        status.service_type,
        locald_core::ipc::ServiceType::Published
    );
    assert_eq!(status.status, ServiceState::ExternallyManaged);
    assert_eq!(status.pid, None);
    assert_eq!(status.port, None);
    assert_eq!(
        status.url.as_deref(),
        Some("https://workbench.published-app.localhost:4443")
    );
    assert_eq!(
        status
            .publication
            .as_ref()
            .map(|publication| publication.state),
        Some(PublicationState::WaitingForPublisher)
    );

    let inspected = manager
        .inspect("published-app:workbench")
        .await
        .expect("inspect published service");
    assert_eq!(inspected["service_type"], "published");
    assert_eq!(inspected["status"], "externally_managed");
    assert!(inspected["pid"].is_null());
    assert!(inspected["port"].is_null());

    let error = manager
        .restart("published-app:workbench")
        .await
        .expect_err("published service has no locald-owned runtime to restart");
    assert!(error.to_string().contains("externally managed"));

    let mut managed_config =
        test_config_with_domain("published-app", "managed-published-app.localhost");
    let managed_service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    managed_config
        .services
        .insert("workbench".to_owned(), managed_service_config.clone());
    manager.services.lock().await.insert(
        ServiceKey::new(test_instance_id(), "workbench"),
        test_service(
            managed_config,
            managed_service_config,
            ServiceRuntime::None,
            directory.path().join("managed-project"),
        ),
    );
    let ambiguity = manager
        .restart("published-app:workbench")
        .await
        .expect_err("global selector must not cross managed and published namespaces");
    assert!(ambiguity.to_string().contains("ambiguous"));

    for domain in [
        "workbench.published-app.localhost",
        "alias.published-app.localhost",
        "tenant.preview.published-app.localhost",
    ] {
        let resolution = manager
            .resolve_service_by_domain(domain)
            .await
            .expect("resolve published domain claim");
        let locald_core::resolver::DomainResolution::PublishedUnavailable { publication, .. } =
            resolution
        else {
            panic!("published domain must preserve unavailable identity: {domain}");
        };
        assert_eq!(publication.state, PublicationState::WaitingForPublisher);
        assert_eq!(
            publication.origin,
            "https://workbench.published-app.localhost:4443"
        );
    }
}

#[tokio::test]
async fn publisher_begin_admits_a_new_declaration_for_an_existing_catalog_instance() {
    let directory = tempdir().expect("create catalogued publisher fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create catalogued publisher project");
    let config_path = project_path.join("locald.toml");
    std::fs::write(
        &config_path,
        r#"
[project]
name = "catalogued-publisher"
domain = "catalogued-publisher.localhost"

[services.existing]
type = "published"
domains = ["existing"]
"#,
    )
    .expect("write initial catalogued configuration");
    let registry = Arc::new(Mutex::new(Registry::with_path(
        directory.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create catalogued publisher manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("catalogue the initial declaration");
    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve catalogued instance");

    std::fs::write(
        &config_path,
        r#"
[project]
name = "catalogued-publisher"
domain = "catalogued-publisher.localhost"

[services.existing]
type = "published"
domains = ["existing"]

[services.workbench]
type = "published"
domains = ["workbench"]
health_check = { type = "http", path = "/api/health" }

[services.managed]
type = "worker"
command = "unused-by-publisher-admission-test"
"#,
    )
    .expect("add a published declaration after catalog registration");

    let prepared = manager
        .begin_published_endpoint_acquisition(
            publisher_protocol::BeginAcquisitionArguments {
                expected_project_instance_id: publisher_protocol::ProjectInstanceId::parse(
                    &instance_id.to_string(),
                )
                .expect("wire project instance"),
                project_locator: publisher_protocol::AbsolutePath::try_from(project_path.clone())
                    .expect("wire project locator"),
                service_name: publisher_protocol::ServiceName::parse("workbench")
                    .expect("wire service name"),
                replace_terminal_attempt_handle: None,
            },
            PublisherPrincipal::new(501, 44, crate::publication::PublisherProcessBirth::Test(3)),
        )
        .await
        .expect("publisher begin admits the current catalogued declaration");

    assert_eq!(
        prepared.origin().as_str(),
        "https://workbench.catalogued-publisher.localhost:4443"
    );
    assert!(
        registry
            .lock()
            .await
            .published_declarations_for_instance(instance_id)
            .is_some_and(|declarations| {
                declarations.contains_key(&ServiceName::new("workbench"))
            }),
        "the current declaration is durably catalogued before Begin returns"
    );

    for (service_name, expected_code) in [
        (
            "managed",
            publisher_protocol::StableErrorCode::ServiceNotPublished,
        ),
        (
            "missing",
            publisher_protocol::StableErrorCode::ServiceNotFound,
        ),
    ] {
        let error = manager
            .begin_published_endpoint_acquisition(
                publisher_protocol::BeginAcquisitionArguments {
                    expected_project_instance_id: publisher_protocol::ProjectInstanceId::parse(
                        &instance_id.to_string(),
                    )
                    .expect("wire project instance"),
                    project_locator: publisher_protocol::AbsolutePath::try_from(
                        project_path.clone(),
                    )
                    .expect("wire project locator"),
                    service_name: publisher_protocol::ServiceName::parse(service_name)
                        .expect("wire service name"),
                    replace_terminal_attempt_handle: None,
                },
                PublisherPrincipal::new(
                    501,
                    44,
                    crate::publication::PublisherProcessBirth::Test(3),
                ),
            )
            .await
            .expect_err("invalid candidate service must retain its exact protocol code");
        assert_eq!(error.code(), expected_code);
    }
}

#[tokio::test]
async fn timed_out_candidate_releases_convergence_without_publishing_stale_state() {
    let directory = tempdir().expect("create timed-out publisher fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create timed-out publisher project");
    let config_path = project_path.join("locald.toml");
    std::fs::write(
        &config_path,
        r#"
[project]
name = "timed-out-publisher"
domain = "timed-out-publisher.localhost"

[services.existing]
type = "published"
domains = ["existing"]
"#,
    )
    .expect("write initial timed-out publisher configuration");
    let registry = Arc::new(Mutex::new(Registry::with_path(
        directory.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create timed-out publisher manager");
    let host_calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(host_calls.clone()));
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("catalogue initial timed-out publisher declaration");
    host_calls.lock().expect("host calls").clear();
    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve timed-out publisher instance");

    std::fs::write(
        &config_path,
        r#"
[project]
name = "timed-out-publisher"
domain = "timed-out-publisher.localhost"

[services.existing]
type = "published"
domains = ["existing"]

[services.workbench]
type = "published"
domains = ["stale"]
"#,
    )
    .expect("write stale candidate configuration");
    let convergence_reached = Arc::new(Notify::new());
    manager.set_pause_hook(
        HookPoint::PublisherCandidateConvergence,
        ConfigPublicationHook {
            reached: convergence_reached.clone(),
            resume: Arc::new(Notify::new()),
        },
    );
    let principal =
        PublisherPrincipal::new(501, 45, crate::publication::PublisherProcessBirth::Test(4));
    let begin_arguments = || publisher_protocol::BeginAcquisitionArguments {
        expected_project_instance_id: publisher_protocol::ProjectInstanceId::parse(
            &instance_id.to_string(),
        )
        .expect("wire project instance"),
        project_locator: publisher_protocol::AbsolutePath::try_from(project_path.clone())
            .expect("wire project locator"),
        service_name: publisher_protocol::ServiceName::parse("workbench")
            .expect("wire service name"),
        replace_terminal_attempt_handle: None,
    };
    let first = tokio::spawn({
        let manager = manager.clone();
        let principal = principal.clone();
        let arguments = begin_arguments();
        async move {
            manager
                .begin_published_endpoint_acquisition(arguments, principal)
                .await
        }
    });
    tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        convergence_reached.notified(),
    )
    .await
    .expect("first candidate reaches the safe convergence stall");

    let key = ServiceKey::new(instance_id, ServiceName::new("workbench"));
    assert!(
        manager
            .publisher
            .authority()
            .timeout_candidate_preparation_for_test(&key)
            .await
            .expect("expire the exact stalled candidate")
    );
    let timeout = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, first)
        .await
        .expect("timed-out Begin returns promptly")
        .expect("join timed-out Begin")
        .expect_err("the first candidate times out");
    assert_eq!(
        timeout.code(),
        publisher_protocol::StableErrorCode::PreparationTimedOut
    );

    let (_, transition_lock) = manager.transition_lock_for_path(&project_path).await;
    let transition_guard =
        tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, transition_lock.lock())
            .await
            .expect("canceled cold work releases the project transition");
    assert!(
        registry
            .lock()
            .await
            .published_declarations_for_instance(instance_id)
            .is_none_or(|declarations| {
                !declarations.contains_key(&ServiceName::new("workbench"))
            }),
        "the timed-out candidate cannot publish its stale catalog declaration"
    );
    assert!(
        host_calls.lock().expect("host calls").is_empty(),
        "the timed-out candidate cannot write the complete host set"
    );
    drop(transition_guard);

    std::fs::write(
        &config_path,
        r#"
[project]
name = "timed-out-publisher"
domain = "timed-out-publisher.localhost"

[services.existing]
type = "published"
domains = ["existing"]

[services.workbench]
type = "published"
domains = ["fresh"]
"#,
    )
    .expect("write successor candidate configuration");
    let prepared = tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        manager.begin_published_endpoint_acquisition(begin_arguments(), principal),
    )
    .await
    .expect("successor Begin proceeds after canceled convergence")
    .expect("successor candidate is admitted");
    assert_eq!(
        prepared.origin().as_str(),
        "https://fresh.timed-out-publisher.localhost:4443"
    );
    let catalog = registry.lock().await;
    let declaration = catalog
        .published_declarations_for_instance(instance_id)
        .and_then(|declarations| declarations.get(&ServiceName::new("workbench")))
        .expect("successor declaration is catalogued");
    assert_eq!(
        declaration.origin.as_str(),
        "https://fresh.timed-out-publisher.localhost:4443"
    );
    let expected_hosts = host_set_for_catalog(&catalog)
        .expect("derive successor complete host set")
        .as_strings();
    drop(catalog);
    let host_calls = host_calls.lock().expect("host calls");
    assert!(!host_calls.is_empty());
    assert!(host_calls.iter().all(|hosts| hosts == &expected_hosts));
    assert!(
        host_calls
            .iter()
            .flatten()
            .all(|host| host != "stale.timed-out-publisher.localhost")
    );
}

#[tokio::test]
async fn expired_queued_publisher_workers_vacate_before_prevalidation_work() {
    let directory = tempdir().expect("create queued publisher fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create queued publisher project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "queued-publisher"
domain = "queued-publisher.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .expect("write queued publisher configuration");
    let registry = Arc::new(Mutex::new(Registry::with_path(
        directory.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        registry,
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create queued publisher manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("catalogue queued publisher declaration");
    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve queued publisher instance");
    let key = ServiceKey::new(instance_id, ServiceName::new("workbench"));
    let begin_arguments = || publisher_protocol::BeginAcquisitionArguments {
        expected_project_instance_id: publisher_protocol::ProjectInstanceId::parse(
            &instance_id.to_string(),
        )
        .expect("wire project instance"),
        project_locator: publisher_protocol::AbsolutePath::try_from(project_path.clone())
            .expect("wire project locator"),
        service_name: publisher_protocol::ServiceName::parse("workbench")
            .expect("wire service name"),
        replace_terminal_attempt_handle: None,
    };
    let principal =
        PublisherPrincipal::new(501, 46, crate::publication::PublisherProcessBirth::Test(5));
    let (_, transition_lock) = manager.transition_lock_for_path(&project_path).await;
    let transition_guard = transition_lock.lock().await;

    for _ in 0..3 {
        let queued = tokio::spawn({
            let manager = manager.clone();
            let principal = principal.clone();
            let arguments = begin_arguments();
            async move {
                manager
                    .begin_published_endpoint_acquisition(arguments, principal)
                    .await
            }
        });
        let deadline = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
            loop {
                if let Some(deadline) = manager.publisher.begin_operations().deadline(&key) {
                    break deadline;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("queued Begin publishes its admission deadline");
        manager
            .publisher
            .authority()
            .timeout_candidate_preparation_deadline_for_test(&deadline);
        let error = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, queued)
            .await
            .expect("expired queued Begin returns")
            .expect("join expired queued Begin")
            .expect_err("queued Begin cannot outlive its deadline");
        assert_eq!(
            error.code(),
            publisher_protocol::StableErrorCode::PreparationTimedOut
        );
    }
    assert_eq!(
        manager.test_counter(TestCounter::PublisherPrevalidationWork),
        0,
        "expired lock waiters must not reach config or plugin loading"
    );

    let successor = tokio::spawn({
        let manager = manager.clone();
        let arguments = begin_arguments();
        async move {
            manager
                .begin_published_endpoint_acquisition(arguments, principal)
                .await
        }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            if manager
                .publisher
                .begin_operations()
                .deadline(&key)
                .is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("successor queues behind the held transition");
    drop(transition_guard);
    let prepared = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, successor)
        .await
        .expect("successor proceeds after the transition is released")
        .expect("join queued successor")
        .expect("queued successor acquires a fresh attempt");
    assert_eq!(
        prepared.origin().as_str(),
        "https://workbench.queued-publisher.localhost:4443"
    );
    assert_eq!(
        manager.test_counter(TestCounter::PublisherPrevalidationWork),
        1,
        "only the live successor may perform config and plugin work"
    );
}

#[tokio::test]
async fn published_domain_route_rejects_stale_authority_origin_or_health_policy() {
    let directory = tempdir().expect("create published route-origin fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create published route-origin project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "published-route-origin"
domain = "published-route-origin.localhost"

[services.workbench]
type = "published"
domains = ["new"]
"#,
    )
    .expect("write published route-origin config");
    let registry = Arc::new(Mutex::new(Registry::with_path(
        directory.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create published route-origin manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path, None, false)
        .await
        .expect("admit published route-origin declaration");
    let declaration = registry
        .lock()
        .await
        .published_declarations()
        .flat_map(|(_, declarations)| declarations.values())
        .next()
        .expect("published declaration")
        .clone();
    let route = || {
        let (_, cancellation) = tokio::sync::watch::channel(false);
        locald_core::resolver::PublishedRoute {
            port: 41_555,
            binding_revision: 1,
            traffic_scope_revision: 2,
            semantic_origin: declaration.origin.to_string(),
            cancellation,
            capability_guard: Arc::new(()),
        }
    };

    let (state, selected) = ProcessManager::validated_published_projection(
        &declaration,
        true,
        Some((
            PublicationState::Ready,
            declaration.origin.clone(),
            declaration.health_policy.clone(),
            Some(route()),
        )),
    );
    assert_eq!(state, PublicationState::Ready);
    assert!(selected.is_some());

    let stale_origin = SemanticOrigin::parse("https://old.published-route-origin.localhost:4443")
        .expect("valid stale origin");
    let (state, selected) = ProcessManager::validated_published_projection(
        &declaration,
        true,
        Some((
            PublicationState::Ready,
            stale_origin,
            declaration.health_policy.clone(),
            Some(route()),
        )),
    );
    assert_eq!(state, PublicationState::WaitingForPublisher);
    assert!(selected.is_none());

    let stale_health_policy =
        PublishedHttpHealthPolicy::new("/ready", 2, 5).expect("valid stale health policy");
    let (state, selected) = ProcessManager::validated_published_projection(
        &declaration,
        true,
        Some((
            PublicationState::Ready,
            declaration.origin.clone(),
            stale_health_policy,
            Some(route()),
        )),
    );
    assert_eq!(state, PublicationState::WaitingForPublisher);
    assert!(selected.is_none());
}

#[tokio::test]
async fn exact_published_status_does_not_reopen_availability_storage() {
    let directory = tempdir().expect("create exact published-status fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create exact published-status project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "exact-published-status"
domain = "exact-published-status.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .expect("write exact published-status config");
    let registry = Arc::new(Mutex::new(Registry::with_path(
        directory.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create exact published-status manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path, None, false)
        .await
        .expect("admit exact published-status declaration");
    let (record, declaration) = {
        let catalog = registry.lock().await;
        let declaration = catalog
            .published_declarations()
            .flat_map(|(_, declarations)| declarations.values())
            .next()
            .expect("published declaration")
            .clone();
        let record = catalog.instances[&declaration.project_instance_id].clone();
        (record, declaration)
    };
    let availability_file = availability_path(
        manager.availability.data_dir(),
        declaration.project_instance_id,
    );
    if availability_file.exists() {
        if availability_file.is_dir() {
            std::fs::remove_dir_all(&availability_file)
                .expect("remove existing availability directory fixture");
        } else {
            std::fs::remove_file(&availability_file).expect("remove existing availability fixture");
        }
    }
    std::fs::create_dir_all(
        availability_file
            .parent()
            .expect("availability file has a parent directory"),
    )
    .expect("create availability fixture parent");
    std::fs::create_dir(&availability_file)
        .expect("make availability path unreadable as a state file");

    let status = manager
        .published_service_status_with_state(&record, &declaration, Some(PublicationState::Ready))
        .await;
    assert_eq!(
        status.publication.map(|publication| publication.state),
        Some(PublicationState::Ready)
    );
}

#[tokio::test]
async fn published_projection_changes_invalidate_the_authoritative_service_list() {
    let directory = tempdir().expect("create published projection fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create published projection project");
    let config_path = project_path.join("locald.toml");
    std::fs::write(
        &config_path,
        r#"
[project]
name = "published-events"
domain = "published-events.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .expect("write initial published projection");
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::with_path(
            directory.path().join("catalog.json"),
        ))),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create published projection manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("admit initial published projection");

    let mut events = manager.event_sender.subscribe();
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("reapply unchanged published projection");
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    std::fs::write(
        &config_path,
        r#"
[project]
name = "published-events"
domain = "published-events.localhost"
"#,
    )
    .expect("remove published declaration");
    manager
        .apply_config(project_path, None, false)
        .await
        .expect("publish removal of the declared service");

    assert_eq!(
        tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, events.recv())
            .await
            .expect("service-list invalidation arrives within the test boundary")
            .expect("receive service-list invalidation"),
        Event::ServiceListChanged
    );
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    assert!(manager.list().await.is_empty());
}

#[tokio::test]
async fn published_only_pause_and_resume_invalidate_service_projection() {
    let directory = tempdir().expect("create published lifecycle fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create published lifecycle project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "published-lifecycle"
domain = "published-lifecycle.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .expect("write published lifecycle config");
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::with_path(
            directory.path().join("catalog.json"),
        ))),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create published lifecycle manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("admit published lifecycle declaration");
    let demand = DemandKey::manual_cli();
    manager
        .project_ensure_availability(&project_path, demand.clone())
        .await
        .expect("establish initial published availability");

    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve published lifecycle instance");
    insert_buffered_test_log(&manager, instance_id, "workbench", "pause history");
    let authority = manager.publisher_authority();
    let principal =
        PublisherPrincipal::new(501, 42, crate::publication::PublisherProcessBirth::Test(1));
    let preparation = authority
        .reserve_acquisition(
            ServiceKey::new(instance_id, ServiceName::new("workbench")),
            principal.clone(),
            None,
        )
        .await
        .expect("reserve published lifecycle acquisition");
    let PublisherAcquisitionPreparation::Required(permit) = preparation else {
        panic!("fresh publication requires preparation");
    };
    let prepared = authority
        .complete_acquisition_preparation(permit)
        .await
        .expect("complete published lifecycle preparation");
    let acquired = manager
        .acquire_published_endpoint(
            prepared.acquisition_attempt_handle(),
            &principal,
            prepared.origin(),
            RetainedListenerCapability::new(
                crate::publication::ListenerIdentity::Test(1),
                Arc::new(()),
            ),
        )
        .await
        .expect("acquire published lifecycle lease");
    assert_eq!(
        acquired.publication_state(),
        publisher_protocol::PublicationState::CheckingEndpoint
    );

    let mut events = manager.event_sender.subscribe();
    assert!(
        manager
            .project_pause_availability(&project_path)
            .await
            .expect("pause published route")
    );
    assert_eq!(
        tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, events.recv())
            .await
            .expect("pause invalidation arrives within the test boundary")
            .expect("receive pause invalidation"),
        Event::ServiceListChanged
    );
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let paused = manager
        .list()
        .await
        .into_iter()
        .find(|status| status.name == "published-lifecycle:workbench")
        .expect("paused published status remains visible");
    assert_eq!(
        paused
            .publication
            .as_ref()
            .map(|publication| publication.state),
        Some(PublicationState::RoutePaused)
    );
    let renewed_while_paused = manager
        .renew_published_endpoint(acquired.lease_handle(), &principal)
        .await
        .expect("passive publisher renewal remains authorized while paused");
    assert_eq!(
        renewed_while_paused.publication_state(),
        publisher_protocol::PublicationState::RoutePaused
    );
    // An idempotent lifecycle retry must repair endpoint authority if a
    // prior durable pause committed immediately before a wake barrier.
    authority
        .set_project_paused(instance_id, false)
        .await
        .expect("inject stale endpoint pause projection");
    assert!(
        !manager
            .publish_publisher_pause_transition(instance_id, true, true)
            .await
            .expect("idempotent pause repairs endpoint authority")
    );
    assert_eq!(
        manager
            .renew_published_endpoint(acquired.lease_handle(), &principal)
            .await
            .expect("repaired pause remains passively renewable")
            .publication_state(),
        publisher_protocol::PublicationState::RoutePaused
    );
    let wait_error = authority
        .wait_ready(
            acquired.lease_handle(),
            &principal,
            acquired.binding_revision(),
        )
        .await
        .expect_err("a paused route cannot become ready");
    assert_eq!(
        wait_error.code(),
        publisher_protocol::StableErrorCode::ProjectPaused
    );

    assert!(
        !manager
            .project_pause_availability(&project_path)
            .await
            .expect("repeating pause is a no-op")
    );
    assert!(
        manager
            .project_renew_availability(&project_path, &demand)
            .await
            .expect("passively renew the suppressed demand")
    );
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    manager
        .project_ensure_availability(&project_path, demand.clone())
        .await
        .expect("semantic activity resumes the published route");
    assert_eq!(
        tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, events.recv())
            .await
            .expect("resume invalidation arrives within the test boundary")
            .expect("receive resume invalidation"),
        Event::ServiceListChanged
    );
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let resumed = manager
        .list()
        .await
        .into_iter()
        .find(|status| status.name == "published-lifecycle:workbench")
        .expect("resumed published status remains visible");
    assert_eq!(
        resumed
            .publication
            .as_ref()
            .map(|publication| publication.state),
        Some(PublicationState::CheckingEndpoint)
    );
    let renewed_after_resume = manager
        .renew_published_endpoint(acquired.lease_handle(), &principal)
        .await
        .expect("publisher lease remains live after resume");
    assert_eq!(
        renewed_after_resume.publication_state(),
        publisher_protocol::PublicationState::CheckingEndpoint
    );
    assert_eq!(
        manager.get_recent_logs_for_instance(Some(instance_id))[0].message,
        "pause history"
    );

    manager
        .project_ensure_availability(&project_path, demand)
        .await
        .expect("a live semantic demand renews without a projection change");
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    assert!(
        manager
            .project_pause_availability(&project_path)
            .await
            .expect("pause the published route before enabling Always On")
    );
    assert_eq!(
        tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, events.recv())
            .await
            .expect("second pause invalidation arrives within the test boundary")
            .expect("receive second pause invalidation"),
        Event::ServiceListChanged
    );
    manager
        .project_set_always_on(&project_path, true)
        .await
        .expect("Always On resumes a paused published route transactionally");
    assert_eq!(
        tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, events.recv())
            .await
            .expect("Always On invalidation arrives within the test boundary")
            .expect("receive Always On invalidation"),
        Event::ServiceListChanged
    );
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn publisher_authority_hydrates_persisted_pause_before_first_acquisition() {
    let directory = tempdir().expect("create publisher pause restart fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create publisher pause project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "publisher-pause-restart"
domain = "publisher-pause-restart.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .expect("write publisher pause config");
    let state_path = directory.path().join("state.json");
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(state_path.clone())),
        Arc::new(Mutex::new(Registry::with_path(
            directory.path().join("catalog.json"),
        ))),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create publisher pause manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("admit publisher pause declaration");
    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("establish publisher pause availability");
    manager
        .project_pause_availability(&project_path)
        .await
        .expect("persist publisher pause");
    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve publisher pause instance");
    let catalog = manager.publication.registry().lock().await.clone();
    drop(manager);

    let mut restarted = ProcessManager::new(
        directory.path().join("restart-notify.sock"),
        Arc::new(StateManager::with_path(state_path)),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("restart-attachments.json"),
        ))),
        None,
    )
    .expect("create restarted publisher pause manager");
    restarted.use_sandbox_host_set_writer();
    restarted.mark_catalog_projects_unverified().await;
    restarted
        .hydrate_publisher_availability_state()
        .await
        .expect("close pending publisher gates without reading project policies");

    // An unreadable policy must not hide the project or make it appear
    // Missing/Paused, nor admit traffic before its own verification.
    let policy_path = availability_path(restarted.availability.data_dir(), instance_id);
    let retained_policy_path = policy_path.with_extension("retained");
    std::fs::rename(&policy_path, &retained_policy_path).unwrap();
    let pending = restarted.project_status(&project_path).await.unwrap();
    let pending_availability = pending.availability.unwrap();
    assert_eq!(pending_availability.state, ProjectLifecycleState::Starting);
    assert!(!pending_availability.paused);
    assert_eq!(
        pending_availability.reasons[0].code,
        "project_verification_pending"
    );
    assert_eq!(restarted.project_list(None).await.unwrap().len(), 1);
    assert_eq!(restarted.registry_list().await.unwrap().len(), 1);
    assert!(matches!(
        restarted
            .resolve_service_by_domain("workbench.publisher-pause-restart.localhost")
            .await,
        Some(locald_core::resolver::DomainResolution::OwnershipOnly)
    ));
    restarted
        .ensure_project_verified(instance_id)
        .await
        .expect_err("missing policy leaves this instance unverified");
    let failed = restarted
        .project_status(&project_path)
        .await
        .unwrap()
        .availability
        .unwrap();
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("availability policy is missing"))
    );
    assert_eq!(failed.state, ProjectLifecycleState::Starting);
    assert!(!failed.paused);
    std::fs::rename(&retained_policy_path, &policy_path).unwrap();

    restarted
        .ensure_project_verified(instance_id)
        .await
        .expect("verify this instance before publisher admission");

    let authority = restarted.publisher_authority();
    let principal =
        PublisherPrincipal::new(501, 43, crate::publication::PublisherProcessBirth::Test(2));
    let preparation = authority
        .reserve_acquisition(
            ServiceKey::new(instance_id, ServiceName::new("workbench")),
            principal.clone(),
            None,
        )
        .await
        .expect("reserve acquisition after restart");
    let PublisherAcquisitionPreparation::Required(permit) = preparation else {
        panic!("fresh restart acquisition requires preparation");
    };
    let prepared = authority
        .complete_acquisition_preparation(permit)
        .await
        .expect("complete restart acquisition preparation");
    let acquired = restarted
        .acquire_published_endpoint(
            prepared.acquisition_attempt_handle(),
            &principal,
            prepared.origin(),
            RetainedListenerCapability::new(
                crate::publication::ListenerIdentity::Test(2),
                Arc::new(()),
            ),
        )
        .await
        .expect("acquire paused publication after restart");
    assert_eq!(
        acquired.publication_state(),
        publisher_protocol::PublicationState::RoutePaused
    );
    let wait_error = authority
        .wait_ready(
            acquired.lease_handle(),
            &principal,
            acquired.binding_revision(),
        )
        .await
        .expect_err("hydrated pause blocks readiness");
    assert_eq!(
        wait_error.code(),
        publisher_protocol::StableErrorCode::ProjectPaused
    );
}

#[tokio::test]
async fn published_origin_interpolation_resolves_during_mixed_project_apply() {
    let directory = tempdir().expect("create published interpolation fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create mixed project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "app"
domain = "app.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]

[services.worker]
type = "worker"
command = "unused-by-test-factory"

[services.worker.env]
PATH = "/usr/bin:/bin"
WORKBENCH_ORIGIN = "${services.workbench.origin}"
"#,
    )
    .expect("write mixed interpolation config");
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::with_path(
            directory.path().join("catalog.json"),
        ))),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create published interpolation manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    let captured_env = Arc::new(StdMutex::new(None));
    manager.factories.insert(
        0,
        MockServiceFactory::capturing_context(
            captured_env.clone(),
            Arc::new(StdMutex::new(None)),
            Arc::new(AtomicUsize::new(0)),
            false,
        ),
    );

    manager
        .apply_config(project_path, None, false)
        .await
        .expect("apply mixed project with a published origin reference");

    let env = captured_env
        .lock()
        .expect("read captured environment")
        .clone()
        .expect("worker factory received an environment");
    assert_eq!(
        env.get("WORKBENCH_ORIGIN").map(String::as_str),
        Some("https://workbench.app.localhost:4443")
    );
    let services = manager.services.lock().await;
    assert_eq!(services.len(), 1);
    assert_eq!(
        services
            .keys()
            .next()
            .expect("managed worker exists")
            .name()
            .as_str(),
        "worker"
    );
}

#[tokio::test]
async fn stop_all_preserves_a_published_only_route() {
    let directory = tempdir().expect("create published-only stop-all fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create published-only project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "published-only"
domain = "published-only.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .expect("write published-only config");
    let registry = Arc::new(Mutex::new(Registry::with_path(
        directory.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        registry.clone(),
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create published-only manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("admit published-only declaration");
    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("generic ensure succeeds while a published service waits for its publisher");
    let instance_id = registry
        .lock()
        .await
        .instances
        .keys()
        .copied()
        .next()
        .expect("published-only instance is catalogued");

    manager
        .stop_all()
        .await
        .expect("stop-all has no managed runtime to stop");

    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load published-only availability");
    let snapshot = availability
        .snapshot()
        .await
        .expect("read published-only availability");
    assert!(snapshot.desired_up_at(manager.availability.now()));
    assert!(!snapshot.is_paused());
    assert!(manager.services.lock().await.is_empty());
    let project_status = manager
        .project_status(&project_path)
        .await
        .expect("read published-only project status");
    assert_eq!(
        project_status
            .availability
            .as_ref()
            .map(|availability| availability.state),
        Some(ProjectLifecycleState::Ready)
    );
    let status = manager
        .list()
        .await
        .into_iter()
        .find(|status| status.name == "published-only:workbench")
        .expect("published-only status remains visible");
    assert_eq!(
        status
            .publication
            .as_ref()
            .map(|publication| publication.state),
        Some(PublicationState::WaitingForPublisher)
    );
}

#[tokio::test]
async fn stop_all_stops_managed_runtime_without_pausing_a_mixed_published_route() {
    let directory = tempdir().expect("create mixed stop-all fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create mixed project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "mixed-app"
domain = "mixed-app.localhost"

[services.web]
type = "worker"
command = "unused-by-test-factory"

[services.web.env]
PATH = "/usr/bin:/bin"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .expect("write mixed managed and published config");
    let registry = Arc::new(Mutex::new(Registry::with_path(
        directory.path().join("catalog.json"),
    )));
    let mut manager = ProcessManager::new(
        directory.path().join("notify.sock"),
        Arc::new(StateManager::with_path(directory.path().join("state.json"))),
        registry,
        Arc::new(Mutex::new(AttachmentStore::new(
            directory.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create mixed stop-all manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(Arc::new(AtomicBool::new(true)), stop_count.clone()),
    );
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("admit mixed managed and published config");
    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("start the mixed project's managed runtime");
    let managed_key = manager
        .services
        .lock()
        .await
        .keys()
        .next()
        .cloned()
        .expect("mixed project has one managed service");

    manager
        .stop_all()
        .await
        .expect("stop every managed service without pausing routes");

    let mut availability = manager
        .availability
        .load(managed_key.instance())
        .await
        .expect("load mixed-project availability");
    let snapshot = availability
        .snapshot()
        .await
        .expect("read mixed-project availability");
    assert!(snapshot.desired_up_at(manager.availability.now()));
    assert!(!snapshot.is_paused());
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&managed_key)
    );
    let statuses = manager.list().await;
    let managed = statuses
        .iter()
        .find(|status| status.name == "mixed-app:web")
        .expect("managed status remains visible");
    assert_eq!(managed.status, ServiceState::Stopped);
    let published = statuses
        .iter()
        .find(|status| status.name == "mixed-app:workbench")
        .expect("published status remains visible");
    assert_eq!(
        published
            .publication
            .as_ref()
            .map(|publication| publication.state),
        Some(PublicationState::WaitingForPublisher)
    );
}

#[tokio::test]
async fn readiness_releases_the_service_registry_while_reading_controller_state() {
    let dir = tempdir().expect("create readiness directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new(
            "blocking-status",
            RuntimeState {
                pid: None,
                port: Some(41_236),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .with_read_state_gate(entered.clone(), release.clone()),
    ));
    let mut service = test_service(
        LocaldConfig::default(),
        ServiceConfig::Typed(TypedServiceConfig::Site(
            locald_core::config::SiteServiceConfig::default(),
        )),
        ServiceRuntime::Controller(controller),
        dir.path().to_path_buf(),
    );
    service.sticky_port = Some(41_236);
    service.health_status = HealthStatus::Starting;
    manager
        .services
        .lock()
        .await
        .insert_display("readiness:site".to_owned(), service);

    let readiness = tokio::spawn({
        let manager = manager.clone();
        async move { manager.wait_for_health("readiness:site", instance_id).await }
    });
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("readiness begins reading controller state");
    let mut services = tokio::time::timeout(Duration::from_secs(1), manager.services.lock())
        .await
        .expect("controller state read does not hold the service registry");
    services
        .get_display_mut("readiness:site")
        .expect("readiness service remains present")
        .health_status = HealthStatus::Healthy;
    drop(services);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("ready status projection reads the current controller");
    release.notify_one();

    readiness
        .await
        .expect("readiness task joins")
        .expect("current controller becomes ready");
}

#[tokio::test]
async fn notify_releases_the_service_registry_while_reading_controller_state() {
    let dir = tempdir().expect("create notify readiness directory");
    let manager = readiness_test_manager(dir.path());
    let pid = std::process::id();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new(
            "blocking-status",
            RuntimeState {
                pid: Some(pid),
                port: Some(41_239),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .with_read_state_gate(entered.clone(), release.clone()),
    ));
    let mut service = test_service(
        LocaldConfig::default(),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(controller),
        dir.path().to_path_buf(),
    );
    service.sticky_port = Some(41_239);
    service.health_status = HealthStatus::Starting;
    manager
        .services
        .lock()
        .await
        .insert_display("readiness:web".to_owned(), service);

    let notify = tokio::spawn({
        let manager = manager.clone();
        async move { manager.handle_notify(pid).await }
    });
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("notify begins reading controller state");
    let services = tokio::time::timeout(Duration::from_secs(1), manager.services.lock())
        .await
        .expect("controller state read does not hold the service registry");
    drop(services);
    release.notify_one();
    notify.await.expect("notify task joins");

    let services = manager.services.lock().await;
    assert_eq!(
        services
            .get_display("readiness:web")
            .expect("test service")
            .health_status,
        HealthStatus::Starting
    );
    assert_eq!(
        services
            .get_display("readiness:web")
            .expect("test service")
            .health_source,
        HealthSource::None
    );
}

#[tokio::test]
async fn project_restart_starts_managed_services_in_dependency_order_and_preserves_published() {
    let dir = tempdir().expect("create project restart directory");
    let project_path = dir.path().join("project-restart");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "project-restart").await;
    manager.set_https_port(Some(8443)).await;
    tokio::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "project-restart"
domain = "project-restart.localhost"

[services.api]
type = "worker"
command = "ignored by lifecycle fixture"
depends_on = ["db"]

[services.api.env]
PATH = "/usr/bin:/bin"

[services.db]
type = "worker"
command = "ignored by lifecycle fixture"

[services.db.env]
PATH = "/usr/bin:/bin"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .await
    .expect("write project restart config");
    let events = Arc::new(StdMutex::new(Vec::new()));
    manager.factories.insert(
        0,
        MockServiceFactory::lifecycle_recording(events.clone(), Arc::new(AtomicUsize::new(0))),
    );

    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("start project restart fixture");
    let (revision_before, declaration_before) = {
        let catalog = manager.publication.registry().lock().await;
        (
            catalog
                .configuration_revision(instance_id)
                .expect("admitted project configuration revision"),
            catalog
                .published_declaration(instance_id, "workbench")
                .expect("admitted published declaration")
                .clone(),
        )
    };
    insert_buffered_test_log(&manager, instance_id, "api", "restart history");
    events
        .lock()
        .expect("clear initial lifecycle events")
        .clear();

    manager
        .restart_project(&project_path)
        .await
        .expect("restart managed project services");

    let events = events
        .lock()
        .expect("read restart lifecycle events")
        .clone();
    let first_start = events
        .iter()
        .position(|event| event.starts_with("start:"))
        .expect("restart records managed starts");
    assert_eq!(first_start, 2, "both managed services stop before restart");
    assert!(
        events[..first_start]
            .iter()
            .all(|event| event.starts_with("stop:")),
        "restart stop phase must finish before startup: {events:?}"
    );
    assert_eq!(
        &events[first_start..],
        ["start:project-restart:db", "start:project-restart:api"]
    );

    assert!(
        manager
            .availability
            .load(instance_id)
            .await
            .expect("load restarted project availability")
            .desired_up()
            .await
            .expect("read restarted project desired state")
    );
    let catalog = manager.publication.registry().lock().await;
    assert_eq!(
        catalog.configuration_revision(instance_id),
        Some(revision_before)
    );
    assert_eq!(
        catalog.published_declaration(instance_id, "workbench"),
        Some(&declaration_before)
    );
    drop(catalog);

    let status = manager
        .project_status(&project_path)
        .await
        .expect("read project status after restart");
    assert!(status.service_details.iter().any(|service| {
        service.name == "project-restart:workbench"
            && service.service_type == locald_core::ipc::ServiceType::Published
            && service.publication.as_ref().is_some_and(|publication| {
                publication.state == locald_core::ipc::PublicationState::WaitingForPublisher
            })
    }));
    assert_eq!(
        manager.get_recent_logs_for_instance(Some(instance_id))[0].message,
        "restart history"
    );
}
