#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::super::*;
use super::support::*;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use locald_core::config::{ExecServiceConfig, LocaldConfig, ServiceConfig};
use locald_core::registry::Registry;
use locald_core::service::RuntimeState;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::Mutex;
use tower::ServiceExt;

#[tokio::test]
async fn standalone_cli_attach_converges_immediately() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("standalone-cli-attach-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "standalone-cli-attach").await;
    write_availability_worker_config(
        &project_path,
        "standalone-cli-attach",
        "standalone-cli-attach.localhost",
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
        .project_attach_from_ipc(
            project_path,
            AttachmentSource::CLI {
                pid: std::process::id(),
            },
            true,
        )
        .await
        .expect("standalone CLI attach converges its demand");

    assert!(
        manager
            .get_service_controller("standalone-cli-attach:web")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn fieldless_cli_attach_converges_after_an_unpaired_owner_exits() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("fieldless-cli-attach-project");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "fieldless-cli-attach").await;
    write_availability_worker_config(
        &project_path,
        "fieldless-cli-attach",
        "fieldless-cli-attach.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let prior_owner = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "prior-window".to_owned(),
        pid: None,
    };

    manager
        .project_attach(project_path.clone(), prior_owner.clone())
        .await
        .expect("start project under prior owner");
    manager
        .stop("fieldless-cli-attach:web")
        .await
        .expect("stop service under prior owner");
    manager
        .project_detach(project_path.clone(), Some(prior_owner))
        .await
        .expect("release prior owner");
    assert!(
        manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(instance_id, "fieldless-cli-attach:web"))
    );

    manager
        .project_attach_from_ipc(project_path, AttachmentSource::CLI { pid: u32::MAX }, false)
        .await
        .expect("publish field-less CLI attachment");
    assert!(
        manager
            .get_service_controller("fieldless-cli-attach:web")
            .await
            .is_none(),
        "field-less attachment initially reserves startup for a paired Start"
    );
    assert!(
        !manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(instance_id, "fieldless-cli-attach:web")),
        "new field-less owner resumes automatic service management at publication"
    );

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if manager
                .get_service_controller("fieldless-cli-attach:web")
                .await
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an exited unpaired owner triggers standalone convergence");
}

#[tokio::test]
async fn retried_paired_start_reuses_one_manual_cli_owner_and_demand() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("retried-cli-start-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "retried-cli-start").await;
    write_availability_worker_config(
        &project_path,
        "retried-cli-start",
        "retried-cli-start.localhost",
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
        .expect("publish paired Manual CLI start");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load first paired-start availability");
    let first = availability
        .snapshot()
        .await
        .expect("read first paired-start availability");

    manager
        .start_with_manual_cli_session(project_path.clone(), None, false, Some(session))
        .await
        .expect("retry the same paired Manual CLI start");
    let retried = availability
        .snapshot()
        .await
        .expect("read retried paired-start availability");
    assert_eq!(retried.activity_generation(), first.activity_generation());
    assert_eq!(retried.demands().len(), 2);
    let session_demand =
        manual_cli_session_demand(&session).expect("construct retried Manual CLI session demand");
    let process_demand = availability_demand_for_attachment_source(&session.attachment_source())
        .expect("construct retried process demand")
        .expect("Manual CLI session has a process demand");
    assert!(
        retried
            .demands()
            .iter()
            .any(|lease| lease.key() == &session_demand)
    );
    assert!(
        retried
            .demands()
            .iter()
            .any(|lease| lease.key() == &process_demand)
    );
    let attachments = manager
        .attachments
        .lock()
        .await
        .snapshot()
        .project(&project_path)
        .attachments;
    assert_eq!(
        attachments
            .iter()
            .filter(|attachment| attachment.source == session.attachment_source())
            .count(),
        1
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up retried paired-start project");
}

#[tokio::test]
async fn generic_cli_detach_preserves_an_independently_owned_manual_demand() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("generic-cli-detach-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "generic-cli-detach").await;
    write_availability_worker_config(
        &project_path,
        "generic-cli-detach",
        "generic-cli-detach.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let source = AttachmentSource::CLI {
        pid: std::process::id(),
    };

    manager
        .start(project_path.clone(), None, false)
        .await
        .expect("legacy Start acquires an independent Manual demand");
    manager
        .project_attach(project_path.clone(), source.clone())
        .await
        .expect("attach generic compatibility CLI owner");
    manager
        .project_detach(project_path, Some(source))
        .await
        .expect("detach generic compatibility owner");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load generic CLI availability");
    let detached = availability
        .snapshot()
        .await
        .expect("read availability after generic CLI detach");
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
async fn editor_attach_and_detach_project_exact_availability_owner() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("editor-owner-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "editor-owner").await;
    write_availability_worker_config(
        &project_path,
        "editor-owner",
        "editor-owner.localhost",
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
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load editor availability");
    assert!(
        availability
            .snapshot()
            .await
            .expect("read editor demand")
            .demands()
            .iter()
            .any(|demand| demand.key().kind() == locald_core::DemandKind::VsCodeWindow)
    );

    manager
        .project_detach(project_path.clone(), Some(source))
        .await
        .expect("detach exact editor owner");
    let detached = availability
        .snapshot()
        .await
        .expect("read detached availability");
    assert!(detached.demands().is_empty());
    assert!(detached.shutdown_cooldown_until().is_some());
}

#[tokio::test]
async fn semantic_editor_ensure_resumes_pause_and_waits_for_readiness() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("semantic-editor-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "semantic-editor",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    manager.set_http_port(Some(80)).await;
    manager.set_https_port(Some(443)).await;
    write_availability_worker_config(
        &project_path,
        "semantic-editor",
        "semantic-editor.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let editor = EditorSession::new("window-a".to_owned(), std::process::id())
        .expect("construct editor session");
    let config_path = project_path.join("locald.toml");

    let first = manager
        .editor_ensure_project(config_path.clone(), &editor)
        .await
        .expect("activate editor project");
    assert_eq!(first.state, EnsureProjectState::Ready);
    assert!(first.urls.is_empty(), "portless workers have no routed URL");
    assert_eq!(first.services.len(), 1);
    assert_eq!(first.services[0].status, ServiceState::Running);
    assert_eq!(first.services[0].health_status, HealthStatus::Healthy);
    assert!(manager.project_runtime_is_ready(instance_id).await);
    let status = manager
        .project_status(&project_path)
        .await
        .expect("inspect editor project");
    assert!(matches!(
        status.attachments.as_slice(),
        [Attachment {
            source:
                AttachmentSource::Editor {
                    name,
                    id,
                    pid: None,
                },
            ..
        }] if name == "vscode" && id == "<private>"
    ));
    let rendered_attachments =
        serde_json::to_string(&status.attachments).expect("serialize editor attachments");
    assert!(!rendered_attachments.contains("window-a"));

    clock.advance(std::time::Duration::from_secs(30));
    assert!(
        manager
            .editor_renew_project(&config_path, &editor)
            .await
            .expect("renew editor heartbeat through a config-file locator")
    );
    let renewed_attachment = manager
        .attachments
        .lock()
        .await
        .snapshot()
        .project(&project_path)
        .attachments
        .into_iter()
        .find(|attachment| attachment.source == editor.attachment_source())
        .expect("semantic editor compatibility owner remains published");
    assert_eq!(renewed_attachment.created_at, clock.time());
    assert!(matches!(
        renewed_attachment.source,
        AttachmentSource::Editor { pid: None, .. }
    ));

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("pause editor project");
    assert!(
        manager
            .editor_renew_project(&config_path, &editor)
            .await
            .expect("passively renew paused editor")
    );
    let paused = manager
        .availability
        .load(instance_id)
        .await
        .expect("load paused editor availability")
        .snapshot()
        .await
        .expect("read paused editor availability");
    assert!(paused.is_paused());
    assert!(!manager.project_runtime_exists(instance_id).await);

    let resumed = manager
        .editor_ensure_project(config_path.clone(), &editor)
        .await
        .expect("semantic refocus resumes editor project");
    assert_eq!(resumed.state, EnsureProjectState::Ready);
    assert!(manager.project_runtime_is_ready(instance_id).await);
    let resumed_availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load resumed editor availability")
        .snapshot()
        .await
        .expect("read resumed editor availability");
    assert!(!resumed_availability.is_paused());
    assert_eq!(resumed_availability.demands().len(), 1);

    manager
        .editor_release_project(config_path, &editor)
        .await
        .expect("release editor project");
    let released = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load released editor availability")
        .snapshot()
        .await
        .expect("read released editor availability");
    assert!(released.demands().is_empty());
    assert!(released.shutdown_cooldown_until().is_some());
}

#[tokio::test]
async fn semantic_editor_ensure_waits_for_https_proxy_startup() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("editor-proxy-startup-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "editor-proxy-startup").await;
    manager.set_http_port(Some(80)).await;
    write_availability_worker_config(
        &project_path,
        "editor-proxy-startup",
        "editor-proxy-startup.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let editor = EditorSession::new("window-proxy-startup".to_owned(), std::process::id())
        .expect("construct editor session");
    let mut ensure = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.editor_ensure_project(project_path, &editor).await }
    });

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut ensure)
            .await
            .is_err(),
        "editor ensure waits while HTTPS is not advertised"
    );
    manager.set_https_port(Some(443)).await;
    let result = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, ensure)
        .await
        .expect("editor ensure finishes after HTTPS is advertised")
        .expect("editor ensure task joins")
        .expect("editor ensure succeeds");
    assert_eq!(result.state, EnsureProjectState::Ready);
}

#[tokio::test]
async fn passive_editor_renewal_does_not_recreate_an_expired_owner() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("expired-editor-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "expired-editor",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    manager.set_http_port(Some(80)).await;
    manager.set_https_port(Some(443)).await;
    write_availability_worker_config(
        &project_path,
        "expired-editor",
        "expired-editor.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let editor = EditorSession::new("window-expired".to_owned(), std::process::id())
        .expect("construct editor session");
    manager
        .editor_ensure_project(project_path.clone(), &editor)
        .await
        .expect("activate editor project");

    clock.advance(locald_core::VSCODE_DEMAND_TTL);
    manager
        .reconcile_legacy_attachment_project(project_path.clone())
        .await
        .expect("reconcile editor compatibility evidence at lease expiry");
    assert!(
        !manager
            .editor_renew_project(&project_path, &editor)
            .await
            .expect("reject expired editor heartbeat")
    );
    let expired = manager
        .availability
        .load(instance_id)
        .await
        .expect("load expired editor availability")
        .snapshot()
        .await
        .expect("read expired editor availability");
    assert!(expired.demands().is_empty());
    assert_eq!(
        expired.shutdown_cooldown_until(),
        Some(clock.time() + locald_core::SHUTDOWN_COOLDOWN)
    );
}

#[tokio::test]
async fn releasing_one_editor_owner_preserves_another() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("multiple-editor-project");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "multiple-editor").await;
    manager.set_http_port(Some(80)).await;
    manager.set_https_port(Some(443)).await;
    write_availability_worker_config(
        &project_path,
        "multiple-editor",
        "multiple-editor.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let first = EditorSession::new("window-a".to_owned(), std::process::id())
        .expect("construct first editor session");
    let second = EditorSession::new("window-b".to_owned(), std::process::id())
        .expect("construct second editor session");
    manager
        .editor_ensure_project(project_path.clone(), &first)
        .await
        .expect("activate first editor");
    manager
        .editor_ensure_project(project_path.clone(), &second)
        .await
        .expect("activate second editor");

    manager
        .editor_release_project(project_path, &first)
        .await
        .expect("release first editor");
    let remaining = manager
        .availability
        .load(instance_id)
        .await
        .expect("load multiple editor availability")
        .snapshot()
        .await
        .expect("read remaining editor availability");
    assert_eq!(remaining.demands().len(), 1);
    assert!(remaining.shutdown_cooldown_until().is_none());
    assert!(manager.project_runtime_is_ready(instance_id).await);
}

#[tokio::test]
async fn startup_revalidates_an_expired_live_owner_without_crossing_pause() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("startup-owner-revalidation-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "startup-owner-revalidation").await;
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
        .expect("load startup owner availability");
    availability
        .apply_batch(
            &AvailabilityBatch::new(expired_at)
                .with_operation(AvailabilityBatchOperation::EnsureDemand(demand.clone())),
        )
        .await
        .expect("seed expired process demand");
    availability
        .pause_project()
        .await
        .expect("pause startup owner generation");
    let before = availability
        .snapshot()
        .await
        .expect("read paused expired demand");
    assert!(before.is_paused());
    assert!(before.live_demands_at(SystemTime::now()).next().is_none());
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.replace_project(
            &project_path,
            vec![Attachment {
                project_path: project_path.clone(),
                source,
                created_at: expired_at,
            }],
            true,
        );
        attachments.set_instance_owner(&project_path, instance_id);
    }

    manager
        .revalidate_previous_attachment_owners(instance_id)
        .await
        .expect("revalidate this project's live owner before its first sweep");
    manager.converge_all_project_availability().await;

    let after = availability
        .snapshot()
        .await
        .expect("read revalidated paused demand");
    assert_eq!(after.activity_generation(), before.activity_generation());
    assert!(after.is_paused());
    assert!(!after.desired_up_at(SystemTime::now()));
    let lease = after
        .demands()
        .iter()
        .find(|lease| lease.key() == &demand)
        .expect("revalidated demand remains present");
    assert!(
        lease
            .expires_at()
            .is_some_and(|expiry| expiry > SystemTime::now())
    );
}

#[tokio::test]
async fn due_retry_dispatch_preserves_unrelated_live_owner_for_revalidation() {
    let dir = tempdir().expect("create retry and compatibility-owner directory");
    let retry_path = dir.path().join("due-retry-project");
    let owner_path = dir.path().join("live-owner-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, retry_instance, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &retry_path,
        "due-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    std::fs::create_dir_all(&owner_path).expect("create live-owner project");
    let owner_instance = {
        let mut registry = manager.publication.registry().lock().await;
        let instance_id = registry
            .register_project(
                Registry::discover(
                    std::fs::canonicalize(&owner_path).expect("canonical live-owner project"),
                )
                .await
                .expect("discover live-owner project"),
                Some("live-owner".to_owned()),
            )
            .expect("register live-owner project");
        registry.save().await.expect("save live-owner catalog");
        instance_id
    };
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), clock.time())
        .await
        .expect("seed completed migration authority");

    let mut retry_availability = AvailabilityStore::load_with_clock(
        &availability_data_dir,
        retry_instance,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await
    .expect("load due-retry availability");
    retry_availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("demand retry project");
    retry_availability
        .record_convergence_error("seed due retry".to_owned())
        .await
        .expect("seed due retry failure");
    manager.availability.record_retry_failure(retry_instance);

    let source = AttachmentSource::CLI {
        pid: std::process::id(),
    };
    let demand = availability_demand_for_attachment_source(&source)
        .expect("map live process owner")
        .expect("CLI owner has a demand");
    let expired_at = clock
        .time()
        .checked_sub(locald_core::LEGACY_PROCESS_DEMAND_TTL + Duration::from_secs(1))
        .expect("construct expired owner lease time");
    let mut owner_availability = AvailabilityStore::load_with_clock(
        &availability_data_dir,
        owner_instance,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await
    .expect("load live-owner availability");
    owner_availability
        .apply_batch(
            &AvailabilityBatch::new(expired_at)
                .with_operation(AvailabilityBatchOperation::EnsureDemand(demand.clone())),
        )
        .await
        .expect("seed expired live-owner demand");
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.replace_project(
            &owner_path,
            vec![Attachment {
                project_path: owner_path.clone(),
                source,
                created_at: expired_at,
            }],
            false,
        );
        attachments.set_instance_owner(&owner_path, owner_instance);
    }

    clock.advance(Duration::from_secs(30));
    manager.converge_due_project_availability_retries().await;

    let before_revalidation = owner_availability
        .snapshot()
        .await
        .expect("read untouched live-owner demand");
    assert!(
        before_revalidation
            .demands()
            .iter()
            .any(|lease| lease.key() == &demand),
        "dispatching an unrelated due retry does not sweep the live owner's expired lease"
    );
    manager
        .reconcile_legacy_attachment_owners()
        .await
        .expect("revalidate live compatibility owner");
    let renewed = owner_availability
        .snapshot()
        .await
        .expect("read renewed live-owner demand");
    assert!(
        renewed
            .demands()
            .iter()
            .find(|lease| lease.key() == &demand)
            .and_then(locald_core::DemandLease::expires_at)
            .is_some_and(|expiry| expiry > clock.time()),
        "the reaper renews the live owner before the later global lifecycle sweep"
    );
}

#[tokio::test]
async fn due_retry_dispatch_revalidates_its_own_live_owner_before_convergence() {
    let dir = tempdir().expect("create due-retry owner directory");
    let project_path = dir.path().join("due-retry-live-owner-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "due-retry-live-owner",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), clock.time())
        .await
        .expect("seed completed migration authority");

    let source = AttachmentSource::CLI {
        pid: std::process::id(),
    };
    let process_demand = availability_demand_for_attachment_source(&source)
        .expect("map live process owner")
        .expect("CLI owner has a demand");
    let expired_at = clock
        .time()
        .checked_sub(locald_core::LEGACY_PROCESS_DEMAND_TTL + Duration::from_secs(1))
        .expect("construct expired owner lease time");
    let mut availability = AvailabilityStore::load_with_clock(
        &availability_data_dir,
        instance_id,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await
    .expect("load due-retry owner availability");
    availability
        .apply_batch(&AvailabilityBatch::new(expired_at).with_operation(
            AvailabilityBatchOperation::EnsureDemand(process_demand.clone()),
        ))
        .await
        .expect("seed expired live-owner demand");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("retain independent desired-up demand");
    availability
        .record_convergence_error("seed due retry".to_owned())
        .await
        .expect("seed due retry failure");
    manager.availability.record_retry_failure(instance_id);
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

    clock.advance(Duration::from_secs(30));
    let dispatch = manager.converge_due_project_availability_retries().await;

    let renewed = availability
        .snapshot()
        .await
        .expect("read due-retry owner availability");
    assert!(
        renewed
            .demands()
            .iter()
            .find(|lease| lease.key() == &process_demand)
            .and_then(locald_core::DemandLease::expires_at)
            .is_some_and(|expiry| expiry > clock.time()),
        "the due project's live owner is renewed before retry convergence can sweep it"
    );
    drop(dispatch);
}

#[tokio::test]
async fn failed_owner_revalidation_does_not_defer_an_unrelated_due_retry() {
    let dir = tempdir().expect("create isolated owner-revalidation directory");
    let broken_path = dir.path().join("broken-owner-retry-project");
    let healthy_path = dir.path().join("healthy-retry-project");
    std::fs::create_dir_all(&broken_path).expect("create broken retry project");
    std::fs::create_dir_all(&healthy_path).expect("create healthy retry project");
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let broken_instance = catalog
        .register_project(
            Registry::discover(
                std::fs::canonicalize(&broken_path).expect("canonical broken retry project"),
            )
            .await
            .expect("discover broken retry project"),
            Some("broken-owner-retry".to_owned()),
        )
        .expect("register broken retry project");
    let healthy_instance = catalog
        .register_project(
            Registry::discover(
                std::fs::canonicalize(&healthy_path).expect("canonical healthy retry project"),
            )
            .await
            .expect("discover healthy retry project"),
            Some("healthy-retry".to_owned()),
        )
        .expect("register healthy retry project");
    catalog.save().await.expect("save retry catalog");
    let availability_data_dir = dir.path().join("availability-data");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let mut manager = ProcessManager::new_with_availability_data_dir_and_clock(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir.clone(),
        SharedAvailabilityClock::new(clock.clone()),
    )
    .expect("create isolated owner-revalidation manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), clock.time())
        .await
        .expect("seed completed migration authority");

    for instance_id in [broken_instance, healthy_instance] {
        let mut availability = AvailabilityStore::load_with_clock(
            &availability_data_dir,
            instance_id,
            SharedAvailabilityClock::new(clock.clone()),
        )
        .await
        .expect("load isolated retry availability");
        availability
            .ensure_demand(DemandKey::manual_cli())
            .await
            .expect("seed isolated retry demand");
        availability
            .record_convergence_error("seed isolated retry failure".to_owned())
            .await
            .expect("seed isolated retry failure");
        manager.availability.record_retry_failure(instance_id);
    }

    let source = AttachmentSource::CLI {
        pid: std::process::id(),
    };
    {
        let mut attachments = manager.attachments.lock().await;
        attachments.replace_project(
            &broken_path,
            vec![Attachment {
                project_path: broken_path.clone(),
                source,
                created_at: clock.time(),
            }],
            false,
        );
        attachments.set_instance_owner(&broken_path, broken_instance);
    }
    std::fs::write(
        availability_path(&availability_data_dir, broken_instance),
        "{invalid",
    )
    .expect("make one due retry's availability unreadable");
    std::fs::remove_dir_all(&healthy_path).expect("make healthy retry fail promptly");
    clock.advance(Duration::from_secs(30));

    let dispatch = manager.converge_due_project_availability_retries().await;

    let retries = manager
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned");
    assert_eq!(retries[&healthy_instance].failure_count, 2);
    assert_eq!(retries[&broken_instance].failure_count, 1);
    assert_eq!(retries[&broken_instance].next_attempt_at, None);
    drop(retries);
    drop(dispatch);
    assert_eq!(
        manager.availability.retry_deadline(broken_instance),
        Some(clock.time() + AVAILABILITY_BUSY_RETRY_DELAY),
        "only the failed owner revalidation is deferred after maintenance"
    );
}

#[tokio::test]
async fn queued_retry_deadline_stays_withheld_through_global_sweep() {
    let dir = tempdir().expect("create queued retry dispatch directory");
    let first_path = dir.path().join("first-retry-project");
    let second_path = dir.path().join("second-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, first_instance, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &first_path,
        "first-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    std::fs::create_dir_all(&second_path).expect("create second retry project");
    let second_instance = {
        let mut registry = manager.publication.registry().lock().await;
        let instance_id = registry
            .register_project(
                Registry::discover(
                    std::fs::canonicalize(&second_path).expect("canonical second retry project"),
                )
                .await
                .expect("discover second retry project"),
                Some("second-retry".to_owned()),
            )
            .expect("register second retry project");
        registry.save().await.expect("save retry catalog");
        instance_id
    };
    for instance_id in [first_instance, second_instance] {
        let mut availability = AvailabilityStore::load_with_clock(
            &availability_data_dir,
            instance_id,
            SharedAvailabilityClock::new(clock.clone()),
        )
        .await
        .expect("load queued retry availability");
        availability
            .ensure_demand(DemandKey::manual_cli())
            .await
            .expect("demand queued retry project");
        availability
            .record_convergence_error("seed queued retry".to_owned())
            .await
            .expect("seed queued retry failure");
        manager.availability.record_retry_failure(instance_id);
    }
    std::fs::remove_dir_all(&first_path).expect("remove first retry project");
    std::fs::remove_dir_all(&second_path).expect("remove second retry project");
    clock.advance(Duration::from_secs(30));

    let dispatch = manager.converge_due_project_availability_retries().await;
    let withheld = manager
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned")
        .values()
        .filter(|retry| retry.next_attempt_at.is_none())
        .count();
    assert_eq!(
        withheld, 1,
        "the queued retry advertises no deadline while the dispatch guard crosses reaping"
    );

    manager
        .converge_all_project_availability_after_retry_dispatch(dispatch)
        .await;
    let retries = manager
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned");
    assert!(
        retries
            .values()
            .all(|retry| retry.next_attempt_at.is_some()),
        "completing the global sweep publishes every next retry deadline"
    );
    assert!(retries.values().any(|retry| {
        retry.next_attempt_at == Some(clock.time() + AVAILABILITY_BUSY_RETRY_DELAY)
    }));
}

#[test]
fn deferred_pidless_editor_keeps_its_original_expiry_until_instance_claim() {
    let project_path = PathBuf::from("/projects/deferred-editor");
    let original = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
    let migration_at = original + std::time::Duration::from_secs(5 * 60);
    let claim_at = original + std::time::Duration::from_secs(29 * 60);
    let source = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "legacy-window".to_owned(),
        pid: None,
    };
    let attachment = Attachment {
        project_path: project_path.clone(),
        source,
        created_at: original,
    };
    let mut deferred = AttachmentStoreSnapshot::default();
    deferred.replace_project(&project_path, vec![attachment], false);

    let migration_evidence =
        deferred.compatibility_evidence_at(&project_path, migration_at, |_| false);
    let migration_plan = plan_project_lifecycle_migration(false, &migration_evidence, migration_at)
        .expect("plan deferred migration");
    assert_eq!(
        migration_plan.compatibility_attachments[0].created_at,
        original
    );
    deferred.replace_project(
        &project_path,
        migration_plan.compatibility_attachments,
        false,
    );

    let after_original_expiry = original + std::time::Duration::from_secs(30 * 60 + 1);
    assert!(
        !deferred
            .compatibility_evidence_at(&project_path, after_original_expiry, |_| false)
            .attachments[0]
            .alive,
        "unclaimed evidence must not receive a fresh legacy retention window"
    );

    let claim_evidence = deferred.compatibility_evidence_at(&project_path, claim_at, |_| false);
    let claim_plan = plan_project_lifecycle_migration(false, &claim_evidence, claim_at)
        .expect("plan deferred claim");
    let instance_id = "00000000-0000-4000-8000-000000000123"
        .parse()
        .expect("parse project instance ID");
    ProcessManager::claim_compatibility_projection(
        &mut deferred,
        &project_path,
        instance_id,
        claim_plan.compatibility_attachments,
        false,
        claim_at,
    );
    assert_eq!(deferred.instance_owner(&project_path), Some(instance_id));
    assert_eq!(
        deferred.project(&project_path).attachments[0].created_at,
        claim_at
    );
    assert!(
        deferred
            .compatibility_evidence_at(&project_path, after_original_expiry, |_| false)
            .attachments[0]
            .alive,
        "claim starts the v2 editor lease from the claim epoch"
    );
    assert!(
        !deferred
            .compatibility_evidence_at(
                &project_path,
                claim_at + locald_core::VSCODE_DEMAND_TTL,
                |_| false,
            )
            .attachments[0]
            .alive
    );
}

#[tokio::test]
async fn deferred_v1_evidence_materializes_into_initial_availability_authority() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("deferred-v1-project");
    let normalized_project_path = locald_core::normalize_project_locator(&project_path)
        .expect("normalize deferred project locator");
    let paths = locald_core::CatalogPaths::for_data_dir(dir.path());
    let registry = serde_json::json!({
        "projects": {
            project_path.to_string_lossy().as_ref(): {
                "path": project_path,
                "name": "deferred-v1",
                "pinned": false,
                "last_seen": SystemTime::now()
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize deferred v1 registry"),
    )
    .await
    .expect("write deferred v1 registry");
    let cli_source = AttachmentSource::CLI {
        pid: std::process::id(),
    };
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
        ],
        true,
    );
    legacy_attachments
        .save()
        .await
        .expect("persist deferred v1 attachments");

    let catalog = Registry::load_from_paths_for_lifecycle_recovery(paths.clone(), true)
        .await
        .expect("build deferred v1 catalog candidate");
    assert!(catalog.instances.is_empty());
    assert!(
        catalog
            .unresolved_legacy
            .contains_key(&normalized_project_path)
    );
    let availability_data_dir = dir.path().join("availability-data");
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(paths.legacy_runtime_state.clone())),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(legacy_attachments)),
        None,
        availability_data_dir.clone(),
    )
    .expect("create deferred v1 migration manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    manager
        .recover_and_migrate_lifecycle_state()
        .await
        .expect("retain unresolved v1 lifecycle evidence");
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .is_empty()
    );
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .unresolved_legacy
            .get(&normalized_project_path)
            .is_some_and(|record| record.pinned)
    );
    assert!(manager.attachments.lock().await.is_stopped(&project_path));
    {
        let mut attachments = manager.attachments.lock().await;
        let base = attachments.snapshot();
        let mut target = base.clone();
        let mut deferred = target.project(&project_path).attachments;
        assert!(
            deferred
                .iter()
                .any(|attachment| attachment.source == cli_source)
        );
        assert!(
            deferred
                .iter()
                .any(|attachment| matches!(attachment.source, AttachmentSource::Runtime))
        );
        assert!(
            !deferred
                .iter()
                .any(|attachment| matches!(attachment.source, AttachmentSource::Pin))
        );
        for attachment in &mut deferred {
            if matches!(attachment.source, AttachmentSource::Runtime) {
                attachment.created_at = SystemTime::UNIX_EPOCH;
            }
        }
        target.replace_project(&project_path, deferred, true);
        attachments
            .replace_snapshot(target)
            .await
            .expect("age deferred Runtime compatibility evidence");
    }

    std::fs::create_dir_all(&project_path).expect("materialize deferred project");
    write_availability_worker_config(
        &project_path,
        "deferred-v1",
        "deferred-v1.localhost",
        &["web"],
    );
    let catalog_base = manager.publication.registry().lock().await.clone();
    let mut catalog_target = catalog_base.clone();
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover materialized deferred project");
    let probe_instance = catalog_target
        .register_project(discovery, Some("deferred-v1".to_owned()))
        .expect("probe deferred registration target");
    let probe_target = CataloguedLifecycleTarget {
        instance_id: probe_instance,
        path: project_path.clone(),
        catalog_base,
        catalog_target,
    };
    let probe_evidence = ProcessManager::compatibility_evidence_for_target(
        &manager.attachments.lock().await.snapshot(),
        &probe_target,
        SystemTime::now(),
    );
    assert!(probe_evidence.manually_stopped);
    assert_eq!(probe_evidence.attachments.len(), 2);
    assert!(
        probe_evidence
            .attachments
            .iter()
            .any(|item| item.attachment.source == cli_source && item.alive)
    );
    assert!(probe_evidence.attachments.iter().any(|item| {
        matches!(item.attachment.source, AttachmentSource::Runtime) && !item.alive
    }));
    let (instance_id, pending) = manager
        .start_runtime(
            project_path.clone(),
            None,
            false,
            ConfigPhysicalIdentity::NonGit,
        )
        .await
        .expect("materialize deferred project authority");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load materialized deferred availability");
    let materialized = availability
        .snapshot()
        .await
        .expect("read materialized deferred availability");
    let cli_demand = availability_demand_for_attachment_source(&cli_source)
        .expect("map deferred CLI owner")
        .expect("deferred CLI owner has a demand");
    assert!(materialized.always_on());
    assert!(materialized.is_paused(), "{materialized:#?}");
    assert_eq!(materialized.trusted_launch_path(), None);
    assert!(
        materialized
            .demands()
            .iter()
            .any(|lease| lease.key() == &cli_demand)
    );
    assert!(
        !materialized
            .demands()
            .iter()
            .any(|lease| lease.key() == &DemandKey::manual_cli())
    );
    let attachments = manager.attachments.lock().await.snapshot();
    assert_eq!(attachments.instance_owner(&project_path), Some(instance_id));
    assert!(attachments.project(&project_path).manually_stopped);
    assert!(
        attachments
            .project(&project_path)
            .attachments
            .iter()
            .any(|attachment| attachment.source == cli_source)
    );
    assert!(
        !attachments
            .project(&project_path)
            .attachments
            .iter()
            .any(|attachment| matches!(attachment.source, AttachmentSource::Runtime))
    );
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .get(&instance_id)
            .is_some_and(|record| record.pinned)
    );
    drop(pending);

    manager
        .project_force_start(project_path.clone())
        .await
        .expect("resume materialized deferred project");
    let resumed = availability
        .snapshot()
        .await
        .expect("read resumed deferred availability");
    assert!(resumed.always_on());
    assert!(!resumed.is_paused());
    assert!(resumed.desired_up_at(SystemTime::now()));
    assert!(
        resumed
            .demands()
            .iter()
            .any(|lease| lease.key() == &DemandKey::manual_cli())
    );
    assert!(
        resumed
            .demands()
            .iter()
            .any(|lease| lease.key() == &cli_demand)
    );
    let attachments = manager.attachments.lock().await.snapshot();
    assert!(!attachments.project(&project_path).manually_stopped);
    assert_eq!(attachments.instance_owner(&project_path), Some(instance_id));
}

#[tokio::test]
async fn stop_all_suppresses_managed_services_without_pausing_availability() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("stop-all-policy-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "stop-all-policy").await;
    write_availability_worker_config(
        &project_path,
        "stop-all-policy",
        "stop-all-policy.localhost",
        &["web"],
    );
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(Arc::new(AtomicBool::new(true)), stop_count.clone()),
    );
    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("start managed service before stop-all");

    manager
        .stop_all()
        .await
        .expect("stop every managed service");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load stop-all availability");
    let snapshot = availability.snapshot().await.expect("read stop-all result");
    assert!(snapshot.desired_up_at(manager.availability.now()));
    assert!(!snapshot.is_paused());
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&ServiceKey::new(instance_id, "web"))
    );
    assert!(!manager.attachments.lock().await.is_stopped(&project_path));
}

#[tokio::test]
async fn remove_project_retires_authoritative_availability() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("retire-availability-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "retire-availability").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load removable availability");
    availability
        .set_always_on(true)
        .await
        .expect("persist removable availability");

    manager
        .remove_project(&project_path)
        .await
        .expect("remove project transactionally");

    assert!(
        !tokio::fs::try_exists(availability_path(&availability_data_dir, instance_id,))
            .await
            .expect("inspect retired availability")
    );
    assert!(
        !manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .contains_key(&instance_id)
    );
}

#[tokio::test]
async fn status_projects_semantic_availability_without_private_owner_identity() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("semantic-status-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "semantic-status",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "semantic-status",
        "semantic-status.localhost",
        &["web"],
    );
    let private_owner = "private-conversation-identity";
    let demand = DemandKey::agent_conversation(private_owner).expect("construct agent demand");

    let idle_status = manager
        .project_status(&project_path)
        .await
        .expect("inspect project without availability state");
    let idle_list_entry = manager
        .project_list(Some(ProjectFilter::All))
        .await
        .expect("list project without availability state")
        .into_iter()
        .find(|entry| entry.project_path == idle_status.project_path)
        .expect("idle project remains listed");
    let idle_status_availability = idle_status
        .availability
        .expect("single-project status explains missing availability state");
    let idle_list_availability = idle_list_entry
        .availability
        .expect("project list explains missing availability state");
    assert_eq!(idle_list_availability, idle_status_availability);
    assert!(
        idle_list_availability
            .reasons
            .iter()
            .any(|reason| reason.code == "no_availability_state")
    );

    manager
        .project_ensure_availability(&project_path, demand.clone())
        .await
        .expect("ensure semantic-status project");
    let ready = manager
        .project_status(&project_path)
        .await
        .expect("inspect ready project");
    let ready_availability = ready.availability.as_ref().expect("availability status");
    assert_eq!(ready_availability.state, ProjectLifecycleState::Ready);
    assert!(ready_availability.desired);
    assert!(!ready_availability.always_on);
    assert!(!ready_availability.paused);
    assert_eq!(ready_availability.demands.len(), 1);
    assert_eq!(
        ready_availability.demands[0].kind,
        DemandKind::AgentConversation
    );
    assert_eq!(
        ready_availability.demands[0].safe_label,
        "Agent conversation"
    );
    assert_eq!(
        ready_availability.next_transition_at,
        Some(clock.time() + locald_core::AGENT_DEMAND_TTL)
    );
    assert!(
        !serde_json::to_string(&ready_availability)
            .expect("serialize availability status")
            .contains(private_owner)
    );
    assert_eq!(
        manager
            .project_list(Some(ProjectFilter::Active))
            .await
            .expect("list active projects")
            .into_iter()
            .map(|entry| entry.project_path)
            .collect::<Vec<_>>(),
        vec![std::fs::canonicalize(&project_path).expect("canonical project path")]
    );

    manager
        .stop("semantic-status:web")
        .await
        .expect("stop one service without changing project availability");
    let degraded = manager
        .project_status(&project_path)
        .await
        .expect("inspect service-level override");
    assert_eq!(
        degraded.service_details[0].service_type,
        locald_core::ipc::ServiceType::Worker
    );
    // Portless workers never have routed URLs. Routable services preserve
    // their semantic domains while stopped so the proxy can explain state.
    assert_eq!(degraded.service_details[0].url, None);
    let degraded_availability = degraded.availability.expect("degraded availability status");
    assert_eq!(degraded_availability.state, ProjectLifecycleState::Degraded);
    assert!(degraded_availability.desired);
    assert!(
        degraded_availability
            .reasons
            .iter()
            .any(|reason| reason.code == "service_override")
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("pause project");
    assert!(
        manager
            .project_renew_availability(&project_path, &demand)
            .await
            .expect("passively renew paused owner")
    );
    let paused = manager
        .project_status(&project_path)
        .await
        .expect("inspect paused project");
    let paused_availability = paused.availability.expect("paused availability status");
    assert_eq!(paused_availability.state, ProjectLifecycleState::Paused);
    assert!(!paused_availability.desired);
    assert!(paused_availability.paused);
    assert!(
        paused_availability.demands.is_empty(),
        "a pre-pause lease remains durable but is not an effective owner"
    );
    assert_eq!(paused_availability.next_transition_at, None);
    assert!(!paused.is_running);
    assert_eq!(paused.service_details[0].url, None);

    let editor_demand =
        DemandKey::vs_code_window("active-window").expect("construct editor demand");
    manager
        .project_ensure_availability(&project_path, editor_demand.clone())
        .await
        .expect("resume project through a new editor generation");
    let resumed = manager
        .project_status(&project_path)
        .await
        .expect("inspect editor-resumed project")
        .availability
        .expect("editor-resumed availability status");
    assert_eq!(resumed.state, ProjectLifecycleState::Ready);
    assert!(resumed.desired);
    assert!(!resumed.paused);
    assert_eq!(resumed.demands.len(), 1);
    assert_eq!(resumed.demands[0].kind, DemandKind::VsCodeWindow);
    assert_eq!(
        resumed.next_transition_at,
        Some(clock.time() + locald_core::VSCODE_DEMAND_TTL),
        "the effective editor owner, not the older suppressed owner, controls the next transition"
    );
    assert!(resumed.reasons.iter().any(|reason| {
        reason.code == "demand_agent_conversation"
            && reason.message == "Agent conversation demand remains live behind the last pause."
    }));
    assert!(resumed.reasons.iter().any(|reason| {
        reason.code == "demand_vs_code_window"
            && reason.message == "VS Code window demand is active."
    }));

    let mut availability = AvailabilityStore::load_with_clock(
        &availability_data_dir,
        instance_id,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await
    .expect("reload semantic-status availability");
    assert!(
        availability
            .release_demand(&editor_demand)
            .await
            .expect("release editor demand")
    );
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("enter cooldown after the effective owner releases"),
        Some(ConvergenceDecision::PreserveRuntimeUntil {
            deadline: clock.time() + locald_core::SHUTDOWN_COOLDOWN,
        })
    );

    manager
        .project_set_always_on(&project_path, true)
        .await
        .expect("resume project with Always On");
    let always_on = manager
        .project_status(&project_path)
        .await
        .expect("inspect Always On project");
    let always_on_availability = always_on
        .availability
        .expect("Always On availability status");
    assert_eq!(always_on_availability.state, ProjectLifecycleState::Ready);
    assert!(always_on_availability.desired);
    assert!(always_on_availability.always_on);
    assert!(!always_on_availability.paused);
    assert!(
        always_on_availability.demands.is_empty(),
        "Always On is the effective policy; the older lease remains suppressed"
    );
    assert_eq!(always_on_availability.next_transition_at, None);
    assert!(
        always_on_availability.reasons.iter().any(|reason| {
            reason.code == "demand_agent_conversation"
                && reason.message == "Agent conversation demand remains live behind the last pause."
        }),
        "resuming through Always On must not describe an older suppressed owner as active"
    );
    assert!(manager.project_runtime_is_ready(instance_id).await);

    manager
        .project_set_always_on(&project_path, false)
        .await
        .expect("disable Always On");
    clock.advance(locald_core::SHUTDOWN_COOLDOWN);
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("finish shutdown after Always On is disabled"),
        Some(ConvergenceDecision::EnsureDown)
    );
    let stopped = manager
        .project_status(&project_path)
        .await
        .expect("inspect stopped project with an older live demand")
        .availability
        .expect("stopped availability status");
    assert_eq!(stopped.state, ProjectLifecycleState::Stopped);
    assert!(!stopped.desired);
    assert!(!stopped.paused);
    assert!(
        stopped.demands.is_empty(),
        "suppressed leases are retained internally, not projected as active owners"
    );
    assert!(
        stopped
            .reasons
            .iter()
            .any(|reason| reason.code == "no_live_demand")
    );
    assert!(stopped.reasons.iter().any(|reason| {
        reason.code == "demand_agent_conversation"
            && reason.message == "Agent conversation demand remains live behind the last pause."
    }));
}

#[tokio::test]
async fn status_next_transition_ignores_live_demands_behind_the_last_pause() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("mixed-generation-status-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, _instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "mixed-generation-status",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "mixed-generation-status",
        "mixed-generation-status.localhost",
        &["web"],
    );

    let older_agent = DemandKey::agent_conversation("older-owner").expect("construct agent demand");
    manager
        .project_ensure_availability(&project_path, older_agent.clone())
        .await
        .expect("start project through the older owner");
    manager
        .project_pause_availability(&project_path)
        .await
        .expect("pause the older generation");
    assert!(
        manager
            .project_renew_availability(&project_path, &older_agent)
            .await
            .expect("passively renew the suppressed owner")
    );

    let active_editor =
        DemandKey::vs_code_window("active-window").expect("construct editor demand");
    manager
        .project_ensure_availability(&project_path, active_editor)
        .await
        .expect("resume through a new editor generation");

    let status = manager
        .project_status(&project_path)
        .await
        .expect("inspect mixed-generation project")
        .availability
        .expect("mixed-generation availability");
    assert_eq!(
        status.next_transition_at,
        Some(clock.time() + locald_core::VSCODE_DEMAND_TTL)
    );
    assert_eq!(status.demands.len(), 1);
    assert_eq!(status.demands[0].kind, DemandKind::VsCodeWindow);
    assert!(status.reasons.iter().any(|reason| {
        reason.code == "demand_agent_conversation"
            && reason.message == "Agent conversation demand remains live behind the last pause."
    }));
    assert!(status.reasons.iter().any(|reason| {
        reason.code == "demand_vs_code_window"
            && reason.message == "VS Code window demand is active."
    }));
}

#[tokio::test]
async fn fake_clock_restart_restores_a_still_live_persisted_demand() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("live-demand-restore-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "live-demand-restore",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "live-demand-restore",
        "live-demand-restore.localhost",
        &["web"],
    );
    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("persist live manual demand");
    manager
        .services
        .state_manager()
        .save(&ServerState::default())
        .await
        .expect("persist empty runtime evidence for restart");
    drop(manager);

    clock.advance(locald_core::MANUAL_DEMAND_TTL - Duration::from_secs(1));
    let mut reopened = reopen_availability_manager_with_clock(
        dir.path(),
        availability_data_dir,
        SharedAvailabilityClock::new(clock),
    )
    .await;
    reopened.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let restore_plan = reopened
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile empty restart evidence");
    reopened.restore_policy_owned_projects(restore_plan).await;

    assert!(reopened.project_runtime_is_ready(instance_id).await);
    reopened
        .project_pause_availability(&project_path)
        .await
        .expect("clean up restored demand runtime");
}

#[tokio::test]
async fn fake_clock_restart_never_restores_expired_demand_or_cooldown() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("expired-demand-restore-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "expired-demand-restore",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &project_path,
        "expired-demand-restore",
        "expired-demand-restore.localhost",
        &["web"],
    );
    manager
        .availability
        .load(instance_id)
        .await
        .expect("load expiring availability")
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("persist expiring manual demand");
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "expired-demand-restore:web".to_owned(),
                config: test_config_with_domain(
                    "expired-demand-restore",
                    "expired-demand-restore.localhost",
                ),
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
        .expect("persist stale running evidence");
    drop(manager);

    clock.advance(locald_core::MANUAL_DEMAND_TTL);
    let reopened = reopen_availability_manager_with_clock(
        dir.path(),
        availability_data_dir,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let restore_plan = reopened
        .reconcile_stale_runtime_state()
        .await
        .expect("retire stale runtime evidence");
    reopened.restore_policy_owned_projects(restore_plan).await;

    assert!(!reopened.project_runtime_exists(instance_id).await);
    let snapshot = reopened
        .availability
        .load(instance_id)
        .await
        .expect("reload expired availability")
        .snapshot()
        .await
        .expect("read expired availability");
    assert!(snapshot.demands().is_empty());
    assert_eq!(
        snapshot.shutdown_cooldown_until(),
        Some(clock.time() + locald_core::SHUTDOWN_COOLDOWN)
    );

    clock.advance(locald_core::SHUTDOWN_COOLDOWN);
    assert_eq!(
        reopened
            .converge_project_availability(&project_path)
            .await
            .expect("converge elapsed restart cooldown"),
        Some(ConvergenceDecision::EnsureDown)
    );
    assert!(!reopened.project_runtime_exists(instance_id).await);
}

#[tokio::test]
async fn fake_clock_restart_restores_always_on_but_preserves_its_pause() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("always-on-pause-restore-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "always-on-pause-restore",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &project_path,
        "always-on-pause-restore",
        "always-on-pause-restore.localhost",
        &["web"],
    );
    manager
        .availability
        .load(instance_id)
        .await
        .expect("load Always On availability")
        .set_always_on(true)
        .await
        .expect("persist Always On policy");
    manager
        .services
        .state_manager()
        .save(&ServerState::default())
        .await
        .expect("persist empty Always On runtime evidence");
    drop(manager);

    let mut reopened = reopen_availability_manager_with_clock(
        dir.path(),
        availability_data_dir.clone(),
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    reopened.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let restore_plan = reopened
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile Always On restart evidence");
    reopened.restore_policy_owned_projects(restore_plan).await;
    assert!(reopened.project_runtime_is_ready(instance_id).await);

    reopened
        .project_pause_availability(&project_path)
        .await
        .expect("pause restored Always On project");
    assert!(!reopened.project_runtime_exists(instance_id).await);
    drop(reopened);

    let mut paused_reopen = reopen_availability_manager_with_clock(
        dir.path(),
        availability_data_dir,
        SharedAvailabilityClock::new(clock),
    )
    .await;
    paused_reopen.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let restore_plan = paused_reopen
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile paused Always On restart evidence");
    paused_reopen
        .restore_policy_owned_projects(restore_plan)
        .await;
    assert!(!paused_reopen.project_runtime_exists(instance_id).await);
    let paused = paused_reopen
        .availability
        .load(instance_id)
        .await
        .expect("reload paused Always On availability")
        .snapshot()
        .await
        .expect("read paused Always On availability");
    assert!(paused.always_on());
    assert!(paused.is_paused());

    paused_reopen
        .project_set_always_on(&project_path, true)
        .await
        .expect("semantic Always On activity resumes project");
    assert!(paused_reopen.project_runtime_is_ready(instance_id).await);
    paused_reopen
        .project_pause_availability(&project_path)
        .await
        .expect("clean up resumed Always On runtime");
}

#[tokio::test]
async fn availability_convergence_cooldown_preserves_stopped_runtime() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("cooldown-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "cooldown").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load project availability");
    let manual = DemandKey::manual_cli();
    availability
        .ensure_demand(manual.clone())
        .await
        .expect("acquire manual demand");
    availability
        .release_demand(&manual)
        .await
        .expect("release manual demand");

    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("converge cooldown project"),
        Some(ConvergenceDecision::PreserveRuntimeUntil {
            deadline: availability
                .snapshot()
                .await
                .expect("reload cooldown")
                .shutdown_cooldown_until()
                .expect("cooldown deadline"),
        })
    );
    assert!(manager.services.lock().await.is_empty());
    assert!(
        manager
            .watch_cleanup
            .has_watcher(&ProcessManager::canonicalize_path(&project_path))
            .await
    );
}

#[tokio::test]
async fn availability_convergence_pause_stops_and_preserves_always_on() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("paused-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "paused").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load project availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable Always On");
    insert_test_service(
        &mut *manager.services.lock().await,
        "paused:web".to_owned(),
        availability_test_service(instance_id, "paused", &project_path, false),
    );

    assert!(
        manager
            .project_pause_availability(&project_path)
            .await
            .expect("pause project")
    );
    assert!(manager.get_service_controller("paused:web").await.is_none());
    let snapshot = availability.snapshot().await.expect("reload paused policy");
    assert!(snapshot.always_on());
    assert!(snapshot.is_paused());
    assert_eq!(snapshot.last_convergence_error(), None);
}

#[tokio::test]
async fn availability_convergence_failure_preserves_intent_until_retry() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("retry-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "retry").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load project availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable Always On");
    let canonical = std::fs::canonicalize(&project_path).expect("canonical retry path");
    insert_test_service(
        &mut *manager.services.lock().await,
        "retry:web".to_owned(),
        availability_test_service(instance_id, "retry", &project_path, true),
    );

    let error = manager
        .project_pause_availability(&project_path)
        .await
        .expect_err("injected stop failure must surface");
    assert!(format!("{error:#}").contains("injected stop failure"));
    let failed = availability
        .snapshot()
        .await
        .expect("reload failed convergence");
    assert!(failed.is_paused());
    assert!(failed.always_on());
    assert!(
        failed
            .last_convergence_error()
            .is_some_and(|message| message.contains("injected stop failure"))
    );
    let failed_status = manager
        .project_status(&project_path)
        .await
        .expect("read failed desired-down status")
        .availability
        .expect("failed desired-down availability status");
    assert!(failed_status.reasons.iter().any(|reason| {
        reason.code == "convergence_failed"
            && reason.message
                == "The last convergence attempt toward stopped failed; locald will retry automatically."
    }));

    let replacement = Arc::new(Mutex::new(MockController::new(
        "retry:web",
        RuntimeState {
            pid: Some(43),
            port: Some(3000),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    manager
        .services
        .lock()
        .await
        .get_mut(&test_service_key(instance_id, "retry:web"))
        .expect("retry service remains registered")
        .runtime_state = ServiceRuntime::Controller(replacement);

    assert_eq!(
        manager
            .converge_project_availability(&canonical)
            .await
            .expect("retry convergence"),
        Some(ConvergenceDecision::EnsureDown)
    );
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("reload successful retry")
            .last_convergence_error(),
        None
    );
    assert!(manager.get_service_controller("retry:web").await.is_none());
}

#[tokio::test]
async fn failed_desired_up_convergence_uses_bounded_backoff_and_explicit_activity_resets_it() {
    let dir = tempdir().expect("create bounded retry directory");
    let project_path = dir.path().join("bounded-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "bounded-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let failure_consumed = Arc::new(AtomicBool::new(false));
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(failure_consumed.clone(), Arc::new(AtomicUsize::new(0))),
    );
    write_availability_worker_config(
        &project_path,
        "bounded-retry",
        "bounded-retry.localhost",
        &["first", "second"],
    );

    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect_err("first explicit convergence fails");
    let retry_state = || {
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .copied()
    };
    assert_eq!(
        retry_state(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(clock.time() + Duration::from_secs(30)),
        })
    );

    manager.converge_all_project_availability().await;
    assert_eq!(
        retry_state()
            .expect("retry remains scheduled")
            .failure_count,
        1
    );
    assert!(
        manager
            .project_renew_availability(&project_path, &DemandKey::manual_cli())
            .await
            .expect("passive owner renewal remains successful")
    );
    assert_eq!(
        retry_state()
            .expect("passive renewal preserves retry")
            .failure_count,
        1
    );

    for (expected_failure_count, delay) in [
        (2, Duration::from_mins(1)),
        (3, Duration::from_mins(2)),
        (4, Duration::from_mins(4)),
        (5, Duration::from_mins(5)),
        (6, Duration::from_mins(5)),
    ] {
        let deadline = retry_state()
            .expect("retry state")
            .next_attempt_at
            .expect("retry deadline");
        clock.advance(
            deadline
                .duration_since(clock.time())
                .expect("retry deadline follows the fake clock"),
        );
        failure_consumed.store(false, Ordering::SeqCst);
        manager.converge_all_project_availability().await;
        assert_eq!(
            retry_state(),
            Some(AvailabilityRetryState {
                failure_count: expected_failure_count,
                next_attempt_at: Some(clock.time() + delay),
            })
        );
        manager.converge_all_project_availability().await;
        assert_eq!(
            retry_state()
                .expect("same-timestamp sweep stays behind the new deadline")
                .failure_count,
            expected_failure_count
        );
    }

    failure_consumed.store(false, Ordering::SeqCst);
    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect_err("explicit Resume-style Ensure bypasses and fails immediately");
    assert_eq!(
        retry_state(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(clock.time() + Duration::from_secs(30)),
        }),
        "an explicit failure begins a fresh backoff sequence"
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("desired-down convergence remains immediate");
    assert_eq!(retry_state(), None);
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load paused bounded retry availability");
    let paused = availability
        .snapshot()
        .await
        .expect("read paused bounded retry availability");
    assert!(paused.is_paused());
    assert_eq!(paused.last_convergence_error(), None);

    failure_consumed.store(true, Ordering::SeqCst);
    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("explicit Resume-style Ensure succeeds immediately");
    assert_eq!(retry_state(), None);
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read successful reset")
            .last_convergence_error(),
        None
    );
}

#[tokio::test]
async fn status_prefers_final_demand_expiry_when_it_precedes_a_retry() {
    let dir = tempdir().expect("create retry transition directory");
    let project_path = dir.path().join("retry-transition-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "retry-transition",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load retry transition availability");
    availability
        .ensure_demand(
            DemandKey::vs_code_window("expiring-window").expect("construct editor demand"),
        )
        .await
        .expect("seed finite demand");
    availability
        .record_convergence_error("seed convergence failure".to_owned())
        .await
        .expect("seed convergence failure");

    manager.availability.record_retry_failure(instance_id);
    let early_retry = manager
        .project_availability_status(instance_id, CatalogPresence::Active, &[])
        .await
        .expect("read early retry status")
        .expect("early retry availability status");
    assert_eq!(
        early_retry.next_transition_at,
        Some(clock.time() + Duration::from_secs(30)),
        "a retry remains the next event while it precedes demand expiry"
    );

    manager.availability.record_retry_failure(instance_id);
    manager.availability.record_retry_failure(instance_id);
    manager.availability.record_retry_failure(instance_id);
    let expiry_first = manager
        .project_availability_status(instance_id, CatalogPresence::Active, &[])
        .await
        .expect("read expiry-first status")
        .expect("expiry-first availability status");
    assert_eq!(
        expiry_first.next_transition_at,
        Some(clock.time() + locald_core::VSCODE_DEMAND_TTL),
        "the final demand expiry supersedes a retry that can no longer occur"
    );
}

#[tokio::test]
async fn availability_status_uses_the_runtime_identity_from_its_service_snapshot() {
    let dir = tempdir().expect("create coherent status snapshot directory");
    let project_path = dir.path().join("coherent-status-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "coherent-status",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load coherent status availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable coherent status Always On");

    let mut prior_service =
        availability_test_service(instance_id, "coherent-status", &project_path, false);
    prior_service.controller_generation = 1;
    prior_service.health_status = HealthStatus::Healthy;
    manager
        .services
        .lock()
        .await
        .insert_display("coherent-status:web".to_owned(), prior_service);
    let prior_snapshot = manager
        .list_with_instance_owner_snapshot(Some(instance_id))
        .await;
    let prior_identity = prior_snapshot.runtime_identities[&instance_id].clone();
    let prior_statuses = prior_snapshot
        .entries
        .into_iter()
        .map(|(_, status)| status)
        .collect::<Vec<_>>();

    let mut replacement =
        availability_test_service(instance_id, "coherent-status", &project_path, false);
    replacement.controller_generation = 2;
    replacement.health_status = HealthStatus::Starting;
    manager
        .services
        .lock()
        .await
        .insert_display("coherent-status:web".to_owned(), replacement);
    let replacement_identity = manager.availability_runtime_identity(instance_id).await;
    manager
        .finish_availability_action_locked(
            &mut availability,
            instance_id,
            ConvergenceDecision::EnsureUp,
            AvailabilityActionFinalization {
                result: Err(anyhow::anyhow!("replacement readiness timeout")),
                attempted_runtime_identity: Some(replacement_identity),
                clear_on_success: true,
            },
            None,
        )
        .await
        .expect_err("record replacement readiness timeout");

    let status = manager
        .project_availability_status_with_runtime_identity(
            instance_id,
            CatalogPresence::Active,
            &prior_statuses,
            &prior_identity,
        )
        .await
        .expect("assemble coherent availability status")
        .expect("coherent availability status exists");
    assert_eq!(status.state, ProjectLifecycleState::Failed);
    assert_eq!(
        status.last_error.as_deref(),
        Some("replacement readiness timeout"),
        "a ready prior snapshot cannot borrow a newer replacement identity"
    );
}

#[tokio::test]
async fn maintenance_delay_tracks_the_earliest_retry_deadline() {
    let dir = tempdir().expect("create maintenance deadline directory");
    let project_path = dir.path().join("maintenance-deadline-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "maintenance-deadline",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;

    assert_eq!(
        manager.availability.maintenance_delay(),
        AVAILABILITY_MAINTENANCE_INTERVAL
    );
    manager.availability.record_retry_failure(instance_id);
    clock.advance(Duration::from_secs(11));
    assert_eq!(
        manager.availability.maintenance_delay(),
        Duration::from_secs(19),
        "maintenance wakes at the published retry deadline rather than the next fixed sweep"
    );
}

#[tokio::test]
async fn retry_deadline_changes_broadcast_service_list_refreshes() {
    let dir = tempdir().expect("create retry broadcast directory");
    let project_path = dir.path().join("retry-broadcast-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "retry-broadcast",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut events = manager.event_sender.subscribe();

    manager.availability.record_retry_failure(instance_id);
    assert_eq!(
        events.recv().await.expect("retry scheduling event"),
        Event::ServiceListChanged
    );

    clock.advance(Duration::from_secs(30));
    manager.availability.defer_overdue_retry(instance_id);
    assert_eq!(
        events.recv().await.expect("retry deferral event"),
        Event::ServiceListChanged
    );

    clock.advance(AVAILABILITY_BUSY_RETRY_DELAY);
    let claim = match manager.availability.automatic_retry_attempt(instance_id) {
        AvailabilityRetryAttempt::Claimed(claim) => claim,
        other => panic!("expected automatic retry claim, got {other:?}"),
    };
    assert_eq!(
        events.recv().await.expect("retry claim event"),
        Event::ServiceListChanged
    );
    drop(claim);
    assert_eq!(
        events.recv().await.expect("retry restoration event"),
        Event::ServiceListChanged
    );

    manager.availability.clear_retry(instance_id);
    assert_eq!(
        events.recv().await.expect("retry clearing event"),
        Event::ServiceListChanged
    );
}

#[tokio::test]
async fn busy_runtime_coordinator_defers_an_overdue_retry_without_advancing_it() {
    let dir = tempdir().expect("create busy retry directory");
    let project_path = dir.path().join("busy-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "busy-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load busy retry availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed busy retry demand");
    availability
        .record_convergence_error("seed busy retry failure".to_owned())
        .await
        .expect("seed busy retry failure");
    manager.availability.record_retry_failure(instance_id);
    clock.advance(Duration::from_secs(30));

    let coordinator = manager.availability.coordinator(instance_id).await;
    let runtime_guard = coordinator.runtime.lock().await;
    let dispatch = manager.converge_due_project_availability_retries().await;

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
            next_attempt_at: None,
        }),
        "an all-busy retry remains deadline-free through the maintenance pass"
    );
    clock.advance(Duration::from_mins(2));
    manager
        .converge_all_project_availability_after_retry_dispatch(dispatch)
        .await;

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
            next_attempt_at: Some(clock.time() + AVAILABILITY_BUSY_RETRY_DELAY),
        }),
        "the busy coordinator publishes a truthful follow-up after maintenance"
    );
    assert_eq!(
        manager.availability.maintenance_delay(),
        AVAILABILITY_BUSY_RETRY_DELAY
    );
    drop(runtime_guard);
}

#[tokio::test]
async fn due_retry_does_not_skip_unrelated_stop_convergence() {
    let dir = tempdir().expect("create retry and stop convergence directory");
    let retry_path = dir.path().join("retry-project");
    let stop_path = dir.path().join("stop-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, retry_instance, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &retry_path,
        "retry-project",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    std::fs::create_dir_all(&stop_path).expect("create stop project");
    let stop_discovery =
        Registry::discover(std::fs::canonicalize(&stop_path).expect("canonical stop project"))
            .await
            .expect("discover stop project");
    let stop_instance = manager
        .publication
        .registry()
        .lock()
        .await
        .register_project(stop_discovery, Some("stop-project".to_owned()))
        .expect("register stop project");

    let mut retry_availability = AvailabilityStore::load_with_clock(
        &availability_data_dir,
        retry_instance,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await
    .expect("load retry availability");
    retry_availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("demand retry project");
    retry_availability
        .record_convergence_error("seed due retry".to_owned())
        .await
        .expect("seed due retry failure");

    let mut stop_availability = AvailabilityStore::load_with_clock(
        &availability_data_dir,
        stop_instance,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await
    .expect("load stop availability");
    stop_availability
        .set_always_on(true)
        .await
        .expect("seed stop project lifecycle state");
    stop_availability
        .set_always_on(false)
        .await
        .expect("make stop project desired down");

    manager.services.lock().await.insert_display(
        "stop-project:web".to_owned(),
        availability_test_service(stop_instance, "stop-project", &stop_path, false),
    );
    manager.availability.record_retry_failure(retry_instance);
    clock.advance(locald_core::SHUTDOWN_COOLDOWN.max(Duration::from_secs(30)));
    std::fs::remove_dir_all(&retry_path).expect("make the due retry fail promptly");

    manager.converge_all_project_availability().await;

    assert!(
        manager
            .availability
            .retry_deadline(retry_instance)
            .is_none_or(|deadline| deadline > clock.time()),
        "the due retry is consumed or advanced beyond its expired deadline"
    );
    assert!(
        !manager.project_runtime_exists(stop_instance).await,
        "the same maintenance sweep also performs unrelated desired-down convergence"
    );
}

#[tokio::test]
async fn queued_retry_does_not_reenter_after_an_ordinary_slow_start() {
    let dir = tempdir().expect("create queued retry sweep directory");
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    for index in 0..3 {
        let path = dir.path().join(format!("project-{index}"));
        std::fs::create_dir_all(&path).expect("create queued retry project");
        write_availability_worker_config(
            &path,
            &format!("project-{index}"),
            &format!("project-{index}.localhost"),
            &["web"],
        );
        let discovery = Registry::discover(
            std::fs::canonicalize(&path).expect("canonical queued retry project"),
        )
        .await
        .expect("discover queued retry project");
        catalog
            .register_project(discovery, None)
            .expect("register queued retry project");
    }
    catalog.save().await.expect("save queued retry catalog");
    let ordered_instances = catalog
        .instances
        .iter()
        .map(|(instance_id, record)| {
            (
                *instance_id,
                record
                    .current_path
                    .clone()
                    .expect("queued retry fixture is active"),
            )
        })
        .collect::<Vec<_>>();
    let (active_retry, active_path) = ordered_instances[0].clone();
    let slow_start = ordered_instances[1].0;
    let queued_retry = ordered_instances[2].0;
    let availability_data_dir = dir.path().join("availability-data");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);

    for (instance_id, _) in &ordered_instances {
        let mut availability = AvailabilityStore::load_with_clock(
            &availability_data_dir,
            *instance_id,
            SharedAvailabilityClock::new(clock.clone()),
        )
        .await
        .expect("load queued retry availability");
        availability
            .set_always_on(true)
            .await
            .expect("make queued retry fixture desired up");
        if *instance_id != slow_start {
            availability
                .record_convergence_error("seed shared-deadline retry".to_owned())
                .await
                .expect("seed shared-deadline retry failure");
        }
    }

    let mut manager = ProcessManager::new_with_availability_data_dir_and_clock(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .expect("create queued retry manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    let creates = Arc::new(AtomicUsize::new(0));
    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    manager.factories.insert(
        0,
        MockServiceFactory::first_prepare_delay(
            creates.clone(),
            prepare_entered.clone(),
            release_prepare.clone(),
        ),
    );
    manager.availability.record_retry_failure(active_retry);
    manager.availability.record_retry_failure(queued_retry);
    clock.advance(Duration::from_secs(30));
    std::fs::remove_dir_all(active_path).expect("make active retry fail promptly");
    let manager = Arc::new(manager);

    let sweep = tokio::spawn({
        let manager = manager.clone();
        async move { manager.converge_all_project_availability().await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("ordinary slow start reaches preparation");
    clock.advance(Duration::from_secs(2));
    release_prepare.notify_one();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, sweep)
        .await
        .expect("queued retry sweep finishes")
        .expect("queued retry sweep joins");

    assert_eq!(
        creates.load(Ordering::SeqCst),
        1,
        "the ordinary slow start is the only service created in this sweep"
    );
    assert!(
        manager.project_runtime_is_ready(slow_start).await,
        "the unrelated ordinary start still converges"
    );
    let queued_state = manager
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned")[&queued_retry];
    assert_eq!(queued_state.failure_count, 1);
    assert_eq!(
        queued_state.next_attempt_at,
        Some(clock.time() + AVAILABILITY_BUSY_RETRY_DELAY),
        "the queued retry publishes its follow-up only after the slow global sweep finishes"
    );
}

#[tokio::test]
async fn busy_first_retry_does_not_starve_a_later_due_project() {
    let dir = tempdir().expect("create busy-first convergence directory");
    let first_path = dir.path().join("first-project");
    let second_path = dir.path().join("second-project");
    std::fs::create_dir_all(&first_path).expect("create first project");
    std::fs::create_dir_all(&second_path).expect("create second project");

    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    for (path, name) in [(&first_path, "busy-first"), (&second_path, "ready-later")] {
        write_availability_worker_config(path, name, &format!("{name}.localhost"), &["web"]);
        let discovery =
            Registry::discover(std::fs::canonicalize(path).expect("canonical busy-first project"))
                .await
                .expect("discover busy-first project");
        catalog
            .register_project(discovery, None)
            .expect("register busy-first project");
    }
    catalog.save().await.expect("save busy-first catalog");
    let ordered_instances = catalog.instances.keys().copied().collect::<Vec<_>>();
    let busy_instance = ordered_instances[0];
    let later_instance = ordered_instances[1];
    let availability_data_dir = dir.path().join("availability-data");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);

    for instance_id in ordered_instances.iter().copied() {
        let mut availability = AvailabilityStore::load_with_clock(
            &availability_data_dir,
            instance_id,
            SharedAvailabilityClock::new(clock.clone()),
        )
        .await
        .expect("load busy-first availability");
        availability
            .ensure_demand(DemandKey::manual_cli())
            .await
            .expect("demand busy-first project");
        availability
            .record_convergence_error("seed shared-deadline failure".to_owned())
            .await
            .expect("seed shared-deadline failure");
    }

    let mut manager = ProcessManager::new_with_availability_data_dir_and_clock(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .expect("create busy-first convergence manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    manager.factories.insert(
        0,
        MockServiceFactory::first_prepare_delay(
            Arc::new(AtomicUsize::new(0)),
            prepare_entered.clone(),
            release_prepare.clone(),
        ),
    );
    for instance_id in ordered_instances.iter().copied() {
        manager.availability.record_retry_failure(instance_id);
    }
    clock.advance(Duration::from_secs(30));
    let manager = Arc::new(manager);

    let busy_coordinator = manager.availability.coordinator(busy_instance).await;
    let busy_guard = busy_coordinator.runtime.lock().await;
    let sweep = tokio::spawn({
        let manager = manager.clone();
        async move { manager.converge_all_project_availability().await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("the later retry enters its unbounded preparation");

    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&busy_instance)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: None,
        }),
        "the earlier busy retry remains deadline-free while the later active attempt prepares"
    );
    clock.advance(Duration::from_mins(2));

    release_prepare.notify_one();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, sweep)
        .await
        .expect("the later retry completes after preparation release")
        .expect("busy-first background sweep joins");

    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&busy_instance)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(clock.time() + AVAILABILITY_BUSY_RETRY_DELAY),
        }),
        "the busy first retry receives a truthful deadline after the active attempt finishes"
    );
    assert!(
        manager.project_runtime_is_ready(later_instance).await,
        "the later due project converges during the same sweep"
    );
    assert_eq!(
        manager.availability.retry_deadline(later_instance),
        None,
        "successful later convergence clears its retry"
    );
    drop(busy_guard);
}

#[tokio::test]
async fn unreadable_availability_defers_an_overdue_retry_without_spinning() {
    let dir = tempdir().expect("create unreadable retry directory");
    let project_path = dir.path().join("unreadable-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "unreadable-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load unreadable retry availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed unreadable retry demand");
    availability
        .record_convergence_error("seed unreadable retry failure".to_owned())
        .await
        .expect("seed unreadable retry failure");
    manager.availability.record_retry_failure(instance_id);
    clock.advance(Duration::from_secs(30));
    drop(availability);
    std::fs::write(
        availability_path(&availability_data_dir, instance_id),
        "{invalid",
    )
    .expect("make availability unreadable");

    manager.converge_all_project_availability().await;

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
            next_attempt_at: Some(clock.time() + AVAILABILITY_BUSY_RETRY_DELAY),
        }),
        "a pre-claim read error preserves the sequence and schedules a nonzero retry"
    );
    assert_eq!(
        manager.availability.maintenance_delay(),
        AVAILABILITY_BUSY_RETRY_DELAY
    );
}

#[tokio::test]
async fn status_during_blocked_explicit_retry_does_not_advance_the_reset_backoff() {
    let dir = tempdir().expect("create blocked explicit retry directory");
    let project_path = dir.path().join("blocked-explicit-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "blocked-explicit-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &project_path,
        "blocked-explicit-retry",
        "blocked-explicit-retry.localhost",
        &["web"],
    );
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load blocked explicit retry availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed blocked explicit retry demand");
    let demand_expiry = availability
        .snapshot()
        .await
        .expect("read blocked explicit retry demand")
        .demands()[0]
        .expires_at()
        .expect("manual demand expires");
    availability
        .record_convergence_error("seed retry failure".to_owned())
        .await
        .expect("seed blocked explicit retry error");
    manager.availability.record_retry_failure(instance_id);
    manager.availability.record_retry_failure(instance_id);

    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    manager.factories.insert(
        0,
        MockServiceFactory::blocking_fail_prepare(
            prepare_entered.clone(),
            release_prepare.clone(),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let retry = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move {
            manager
                .project_ensure_availability(&project_path, DemandKey::manual_cli())
                .await
        }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("explicit retry reaches blocked prepare");
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none(),
        "explicit activity resets the prior schedule before attempting convergence"
    );

    let in_flight_status = manager
        .project_availability_status(instance_id, CatalogPresence::Active, &[])
        .await
        .expect("poll status during blocked explicit retry")
        .expect("blocked explicit retry availability status");
    assert_eq!(
        in_flight_status.last_error.as_deref(),
        Some("seed retry failure")
    );
    assert_eq!(
        in_flight_status.next_transition_at,
        Some(demand_expiry),
        "an in-flight retry still projects the finite demand's lifecycle deadline"
    );
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none(),
        "status remains read-only while the explicit attempt is in flight"
    );

    release_prepare.notify_one();
    retry
        .await
        .expect("blocked explicit retry task joins")
        .expect_err("blocked explicit retry fails after release");
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")[&instance_id],
        AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(clock.time() + Duration::from_secs(30)),
        },
        "the failed explicit attempt begins a fresh retry sequence"
    );
    let failed_status = manager
        .project_availability_status(instance_id, CatalogPresence::Active, &[])
        .await
        .expect("poll status after explicit retry failure")
        .expect("failed explicit retry availability status");
    assert_eq!(
        failed_status.next_transition_at,
        Some(clock.time() + Duration::from_secs(30)),
        "the failed explicit attempt projects its newly scheduled retry"
    );
}

#[tokio::test]
async fn post_action_error_restores_the_explicit_retry_reset_claim() {
    let dir = tempdir().expect("create explicit retry restoration directory");
    let project_path = dir.path().join("explicit-retry-restoration-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "explicit-retry-restoration",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load explicit retry restoration availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed explicit retry restoration demand");
    availability
        .record_convergence_error("seed explicit retry restoration failure".to_owned())
        .await
        .expect("seed explicit retry restoration failure");
    manager.availability.record_retry_failure(instance_id);
    manager.availability.record_retry_failure(instance_id);
    let prior_recovery_identity = manager.availability_runtime_identity(instance_id).await;
    manager
        .availability
        .set_runtime_recovery_identity(instance_id, Some(prior_recovery_identity.clone()));
    let prior_retry = manager
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned")[&instance_id];
    let snapshot = availability
        .snapshot()
        .await
        .expect("read explicit retry restoration availability");

    let claim = match manager.availability.retry_attempt(
        instance_id,
        ConvergenceDecision::EnsureUp,
        &snapshot,
        AvailabilityRetryMode::Explicit,
    ) {
        AvailabilityRetryAttempt::Claimed(claim) => claim,
        other => panic!("expected explicit retry reset claim, got {other:?}"),
    };
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none(),
        "the explicit retry remains immediately runnable while its reset claim is live"
    );
    assert!(
        !manager
            .availability
            .runtime_recovery_matches(instance_id, &prior_recovery_identity),
        "the in-flight explicit attempt owns a fresh runtime-recovery boundary"
    );

    drop(claim);

    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .copied(),
        Some(prior_retry),
        "an error before action finalization restores the prior automatic retry"
    );
    assert!(
        manager
            .availability
            .runtime_recovery_matches(instance_id, &prior_recovery_identity)
    );

    manager.availability.clear_retry(instance_id);
    let fallback_claim = match manager.availability.retry_attempt(
        instance_id,
        ConvergenceDecision::EnsureUp,
        &snapshot,
        AvailabilityRetryMode::ConfigurationChange,
    ) {
        AvailabilityRetryAttempt::Claimed(claim) => claim,
        other => panic!("expected configuration retry reset claim, got {other:?}"),
    };
    drop(fallback_claim);
    assert_eq!(
        manager.availability.retry_deadline(instance_id),
        Some(clock.time() + Duration::from_secs(30)),
        "a post-action error recreates scheduling even when bookkeeping was absent"
    );
}

#[tokio::test]
async fn claimed_retry_failure_replaces_a_stale_runtime_recovery_identity() {
    let dir = tempdir().expect("create claimed retry recovery directory");
    let project_path = dir.path().join("claimed-retry-recovery-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "claimed-retry-recovery",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    manager.services.lock().await.insert_display(
        "claimed-retry-recovery:web",
        availability_test_service(instance_id, "claimed-retry-recovery", &project_path, false),
    );
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load claimed retry recovery availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed claimed retry recovery demand");
    availability
        .record_convergence_error("timed-out runtime".to_owned())
        .await
        .expect("seed claimed retry recovery failure");
    manager.availability.record_retry_failure(instance_id);
    let stale_recovery_identity = manager.availability_runtime_identity(instance_id).await;
    manager
        .availability
        .set_runtime_recovery_identity(instance_id, Some(stale_recovery_identity.clone()));
    clock.advance(Duration::from_secs(30));
    let snapshot = availability
        .snapshot()
        .await
        .expect("read claimed retry recovery availability");
    let mut claim = match manager.availability.retry_attempt(
        instance_id,
        ConvergenceDecision::EnsureUp,
        &snapshot,
        AvailabilityRetryMode::Automatic,
    ) {
        AvailabilityRetryAttempt::Claimed(claim) => claim,
        other => panic!("expected automatic retry claim, got {other:?}"),
    };

    manager
        .finish_availability_action_locked(
            &mut availability,
            instance_id,
            ConvergenceDecision::EnsureUp,
            AvailabilityActionFinalization {
                result: Err(anyhow::anyhow!("replacement configuration is invalid")),
                attempted_runtime_identity: None,
                clear_on_success: true,
            },
            Some(&mut claim),
        )
        .await
        .expect_err("the claimed retry records its fresh failure");
    drop(claim);

    assert!(
        !manager
            .availability
            .runtime_recovery_matches(instance_id, &stale_recovery_identity),
        "the prior late-readiness identity cannot mask the current pre-runtime failure"
    );
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read replacement convergence failure")
            .last_convergence_error(),
        Some("replacement configuration is invalid")
    );
    assert_eq!(
        manager.availability.retry_deadline(instance_id),
        Some(clock.time() + Duration::from_mins(1))
    );
}

#[tokio::test]
async fn prepublication_failure_preserves_or_recreates_retry_bookkeeping() {
    let dir = tempdir().expect("create prepublication retry directory");
    let project_path = dir.path().join("prepublication-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "prepublication-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let publication_path = availability_path(&availability_data_dir, instance_id);

    manager.availability.record_retry_failure(instance_id);
    manager.availability.clear_retry(instance_id);
    let explicit_error = manager
        .finish_failed_availability_action(
            instance_id,
            ConvergenceDecision::EnsureUp,
            anyhow::anyhow!("injected explicit convergence failure"),
            Err(AvailabilityError::Io {
                operation: "publish test availability",
                path: publication_path.clone(),
                source: std::io::Error::other("injected prepublication failure"),
            }),
            None,
        )
        .expect_err("surface explicit prepublication failure");
    assert!(format!("{explicit_error:#}").contains("failed to record availability"));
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
        "an explicit attempt recreates its retry schedule when failure publication never begins"
    );

    clock.advance(Duration::from_secs(30));
    let mut claim = match manager.availability.automatic_retry_attempt(instance_id) {
        AvailabilityRetryAttempt::Claimed(claim) => claim,
        other => panic!("expected automatic retry claim, got {other:?}"),
    };
    let automatic_error = manager
        .finish_failed_availability_action(
            instance_id,
            ConvergenceDecision::EnsureUp,
            anyhow::anyhow!("injected automatic convergence failure"),
            Err(AvailabilityError::Io {
                operation: "publish test availability",
                path: publication_path.clone(),
                source: std::io::Error::other("injected automatic prepublication failure"),
            }),
            Some(&mut claim),
        )
        .expect_err("surface automatic prepublication failure");
    drop(claim);
    assert!(format!("{automatic_error:#}").contains("failed to record availability"));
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
        "an automatic attempt restores its claimed retry schedule when publication fails"
    );

    manager.availability.clear_retry(instance_id);
    let clear_error = manager
        .finish_successful_availability_action(
            instance_id,
            ConvergenceDecision::EnsureUp,
            Err(AvailabilityError::Io {
                operation: "clear test availability error",
                path: publication_path,
                source: std::io::Error::other("injected clear prepublication failure"),
            }),
            None,
        )
        .expect_err("surface clear prepublication failure");
    assert!(format!("{clear_error:#}").contains("failed to clear availability"));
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
        "a successful explicit attempt retains cleanup convergence when clearing the old error fails"
    );
}

#[tokio::test]
async fn automatic_retry_claims_the_deadline_until_the_attempt_finishes() {
    let dir = tempdir().expect("create blocked automatic retry directory");
    let project_path = dir.path().join("blocked-automatic-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "blocked-automatic-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &project_path,
        "blocked-automatic-retry",
        "blocked-automatic-retry.localhost",
        &["web"],
    );
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load blocked automatic retry availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed blocked automatic retry demand");
    let demand_expiry = availability
        .snapshot()
        .await
        .expect("read blocked automatic retry demand")
        .demands()[0]
        .expires_at()
        .expect("manual demand expires");
    availability
        .record_convergence_error("seed automatic retry failure".to_owned())
        .await
        .expect("seed blocked automatic retry error");
    manager.availability.record_retry_failure(instance_id);
    manager.availability.record_retry_failure(instance_id);
    let deadline = clock.time() + Duration::from_mins(1);
    clock.advance(Duration::from_mins(1));

    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    let create_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::blocking_fail_prepare(
            prepare_entered.clone(),
            release_prepare.clone(),
            create_count.clone(),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let retry = tokio::spawn({
        let manager = manager.clone();
        async move { manager.converge_all_project_availability().await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("automatic retry reaches blocked prepare at its deadline");
    assert_eq!(deadline, clock.time());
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
            next_attempt_at: None,
        }),
        "the automatic attempt retains its sequence position without projecting a deadline"
    );
    let in_flight_status = manager
        .project_availability_status(instance_id, CatalogPresence::Active, &[])
        .await
        .expect("poll status during blocked automatic retry")
        .expect("blocked automatic retry availability status");
    assert_eq!(in_flight_status.next_transition_at, Some(demand_expiry));

    manager.converge_all_project_availability().await;
    assert_eq!(
        create_count.load(Ordering::SeqCst),
        1,
        "the instance coordinator excludes a duplicate automatic attempt"
    );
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
            next_attempt_at: None,
        })
    );

    release_prepare.notify_one();
    retry.await.expect("blocked automatic retry task joins");
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 3,
            next_attempt_at: Some(clock.time() + Duration::from_mins(2)),
        }),
        "the failed automatic attempt advances from the retained failure count"
    );
    let failed_status = manager
        .project_availability_status(instance_id, CatalogPresence::Active, &[])
        .await
        .expect("poll status after automatic retry failure")
        .expect("failed automatic retry availability status");
    assert_eq!(
        failed_status.next_transition_at,
        Some(clock.time() + Duration::from_mins(2))
    );
}

#[tokio::test]
async fn cancelled_automatic_retry_restores_a_bounded_deadline_and_retries_later() {
    let dir = tempdir().expect("create cancelled automatic retry directory");
    let project_path = dir.path().join("cancelled-automatic-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "cancelled-automatic-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &project_path,
        "cancelled-automatic-retry",
        "cancelled-automatic-retry.localhost",
        &["web"],
    );
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load cancelled automatic retry availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed cancelled automatic retry demand");
    let demand_expiry = availability
        .snapshot()
        .await
        .expect("read cancelled automatic retry demand")
        .demands()[0]
        .expires_at()
        .expect("manual demand expires");
    availability
        .record_convergence_error("seed cancelled automatic retry failure".to_owned())
        .await
        .expect("seed cancelled automatic retry error");
    manager.availability.record_retry_failure(instance_id);
    manager.availability.record_retry_failure(instance_id);
    clock.advance(Duration::from_mins(1));

    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    manager.factories.insert(
        0,
        MockServiceFactory::blocking_fail_prepare(
            prepare_entered.clone(),
            release_prepare.clone(),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let retry = tokio::spawn({
        let manager = manager.clone();
        async move { manager.converge_all_project_availability().await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("automatic retry reaches blocked prepare before cancellation");
    let in_flight_status = manager
        .project_availability_status(instance_id, CatalogPresence::Active, &[])
        .await
        .expect("poll status before automatic retry cancellation")
        .expect("cancelled automatic retry availability status");
    assert_eq!(in_flight_status.next_transition_at, Some(demand_expiry));

    clock.advance(Duration::from_mins(5));

    retry.abort();
    assert!(
        retry
            .await
            .expect_err("aborted automatic retry task is cancelled")
            .is_cancelled()
    );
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
        "dropping the in-flight claim restores a bounded retry deadline"
    );
    let restored_status = manager
        .project_availability_status(instance_id, CatalogPresence::Active, &[])
        .await
        .expect("poll status after automatic retry cancellation")
        .expect("restored automatic retry availability status");
    assert_eq!(
        restored_status.next_transition_at,
        Some(clock.time() + Duration::from_mins(1))
    );

    clock.advance(Duration::from_mins(1));
    release_prepare.notify_one();
    tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        manager.converge_all_project_availability(),
    )
    .await
    .expect("restored automatic retry runs at its next deadline");
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 3,
            next_attempt_at: Some(clock.time() + Duration::from_mins(2)),
        }),
        "the later failed attempt advances from the retained sequence position"
    );
}

#[tokio::test]
async fn detach_preserves_a_surviving_owner_retry_and_stops_the_final_owner_immediately() {
    let dir = tempdir().expect("create two-owner detach retry directory");
    let project_path = dir.path().join("two-owner-detach-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "two-owner-detach-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &project_path,
        "two-owner-detach-retry",
        "two-owner-detach-retry.localhost",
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
    let second_owner = AttachmentSource::Editor {
        name: "Code".to_owned(),
        id: "window-b".to_owned(),
        pid: None,
    };
    manager
        .project_attach(project_path.clone(), first_owner.clone())
        .await
        .expect("attach first owner");
    manager
        .project_attach(project_path.clone(), second_owner.clone())
        .await
        .expect("attach second owner");
    assert!(
        manager
            .get_service_controller("two-owner-detach-retry:web")
            .await
            .is_some()
    );

    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load two-owner detach retry availability");
    availability
        .record_convergence_error("seed two-owner retry failure".to_owned())
        .await
        .expect("seed two-owner retry error");
    manager.availability.record_retry_failure(instance_id);
    manager.availability.record_retry_failure(instance_id);
    let scheduled = AvailabilityRetryState {
        failure_count: 2,
        next_attempt_at: Some(clock.time() + Duration::from_mins(1)),
    };

    manager
        .project_detach(project_path.clone(), Some(first_owner))
        .await
        .expect("detach intermediate owner");
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .copied(),
        Some(scheduled),
        "intermediate detach preserves the failed desired-up retry schedule"
    );
    let surviving = availability
        .snapshot()
        .await
        .expect("read surviving-owner availability");
    assert!(surviving.desired_up_at(clock.time()));
    assert_eq!(
        surviving.last_convergence_error(),
        Some("seed two-owner retry failure")
    );
    assert!(
        manager
            .get_service_controller("two-owner-detach-retry:web")
            .await
            .is_some(),
        "intermediate detach does not immediately reconverge the running instance"
    );

    let final_owner_expiry = surviving.demands()[0]
        .expires_at()
        .expect("editor owner has a finite lease");
    clock.advance(
        (final_owner_expiry + locald_core::SHUTDOWN_COOLDOWN + Duration::from_secs(1))
            .duration_since(clock.time())
            .expect("final owner expiry follows the fake clock"),
    );

    manager
        .project_detach(project_path.clone(), Some(second_owner))
        .await
        .expect("detach final owner");
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none(),
        "final-owner EnsureDown clears the retry schedule"
    );
    assert!(
        manager
            .get_service_controller("two-owner-detach-retry:web")
            .await
            .is_none(),
        "final-owner detach stops the project immediately"
    );
    let stopped = availability
        .snapshot()
        .await
        .expect("read final-owner availability");
    assert!(!stopped.desired_up_at(clock.time()));
    assert_eq!(stopped.last_convergence_error(), None);
}

#[tokio::test]
async fn restart_hydrates_failed_retry_but_restores_healthy_desired_up_immediately() {
    let failed_dir = tempdir().expect("create failed restart directory");
    let failed_path = failed_dir.path().join("failed-restart-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        failed_dir.path(),
        &failed_path,
        "failed-restart",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &failed_path,
        "failed-restart",
        "failed-restart.localhost",
        &["web"],
    );
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load failed restart availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("persist failed restart demand");
    availability
        .record_convergence_error("injected durable failure".to_owned())
        .await
        .expect("persist failed restart error");
    drop(manager);

    let mut reopened = reopen_availability_manager_with_clock(
        failed_dir.path(),
        availability_data_dir,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    reopened.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    reopened
        .restore_policy_owned_projects(RuntimeRestorePlan)
        .await;
    assert!(!reopened.project_runtime_exists(instance_id).await);
    let retry = reopened
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned")[&instance_id];
    assert_eq!(retry.failure_count, 1);
    assert_eq!(
        retry.next_attempt_at,
        Some(clock.time() + Duration::from_secs(30))
    );
    let failed_status = reopened
        .project_status(&failed_path)
        .await
        .expect("project failed restart status")
        .availability
        .expect("failed restart availability status");
    assert_eq!(failed_status.state, ProjectLifecycleState::Failed);
    assert_eq!(failed_status.next_transition_at, retry.next_attempt_at);
    assert!(failed_status.reasons.iter().any(|reason| {
        reason.code == "convergence_failed"
            && reason.message.contains("locald will retry automatically")
            && reason.message.contains("Resume retries immediately")
    }));

    clock.advance(Duration::from_secs(29));
    reopened.converge_all_project_availability().await;
    assert!(!reopened.project_runtime_exists(instance_id).await);
    clock.advance(Duration::from_secs(1));
    reopened.converge_all_project_availability().await;
    assert!(reopened.project_runtime_is_ready(instance_id).await);
    assert!(
        reopened
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none()
    );
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read successful restart convergence")
            .last_convergence_error(),
        None
    );

    let healthy_dir = tempdir().expect("create healthy restart directory");
    let healthy_path = healthy_dir.path().join("healthy-restart-project");
    let healthy_clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (healthy, healthy_id, healthy_data_dir) = availability_manager_with_clock(
        healthy_dir.path(),
        &healthy_path,
        "healthy-restart",
        SharedAvailabilityClock::new(healthy_clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &healthy_path,
        "healthy-restart",
        "healthy-restart.localhost",
        &["web"],
    );
    healthy
        .availability
        .load(healthy_id)
        .await
        .expect("load healthy restart availability")
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("persist healthy restart demand");
    drop(healthy);
    let mut healthy_reopened = reopen_availability_manager_with_clock(
        healthy_dir.path(),
        healthy_data_dir,
        SharedAvailabilityClock::new(healthy_clock),
    )
    .await;
    healthy_reopened.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    healthy_reopened
        .restore_policy_owned_projects(RuntimeRestorePlan)
        .await;
    assert!(healthy_reopened.project_runtime_is_ready(healthy_id).await);
}

#[tokio::test]
async fn missing_project_failure_and_retirement_manage_only_the_exact_retry_state() {
    let dir = tempdir().expect("create missing retry directory");
    let project_path = dir.path().join("missing-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "missing-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load missing retry availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("persist missing retry demand");
    std::fs::remove_dir_all(&project_path).expect("remove missing retry project");
    manager
        .publication
        .registry()
        .lock()
        .await
        .instances
        .get_mut(&instance_id)
        .expect("missing retry catalog record")
        .presence = CatalogPresence::Missing;

    manager
        .converge_managed_instance(instance_id, None, false, false)
        .await
        .expect_err("missing desired-up project records convergence failure");
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")[&instance_id],
        AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(clock.time() + Duration::from_secs(30)),
        }
    );
    let missing_status = manager
        .project_availability_status(instance_id, CatalogPresence::Missing, &[])
        .await
        .expect("project missing retry status")
        .expect("missing retry availability status");
    assert_eq!(missing_status.state, ProjectLifecycleState::Missing);
    assert_eq!(
        missing_status.next_transition_at,
        Some(clock.time() + Duration::from_secs(30))
    );
    assert!(missing_status.last_error.is_some());

    let unrelated = alternate_test_instance_id();
    manager.availability.record_retry_failure(unrelated);
    manager.retire_log_buffers_for_instance(instance_id);
    {
        let retries = manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned");
        assert!(!retries.contains_key(&instance_id));
        assert!(retries.contains_key(&unrelated));
    }

    let status_after_retirement = manager
        .project_availability_status(instance_id, CatalogPresence::Missing, &[])
        .await
        .expect("project status after exact retry retirement")
        .expect("retired retry availability record remains inspectable");
    assert_ne!(
        status_after_retirement.next_transition_at,
        Some(clock.time() + Duration::from_secs(30)),
        "the demand transition may remain, but the retired retry deadline does not"
    );
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none(),
        "status does not resurrect an exact-instance retry after retirement"
    );

    availability
        .clear_convergence_error()
        .await
        .expect("clear stale availability error");
    manager.availability.record_retry_failure(instance_id);
    let newer_retry = manager
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned")[&instance_id];
    let stale_status = manager
        .project_availability_status(instance_id, CatalogPresence::Missing, &[])
        .await
        .expect("project status against stale lifecycle data")
        .expect("stale lifecycle availability status");
    assert_ne!(
        stale_status.next_transition_at, newer_retry.next_attempt_at,
        "a retry without matching durable failure is not projected"
    );
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")[&instance_id],
        newer_retry,
        "status does not clear coordinator-owned retry state from a stale lifecycle snapshot"
    );
}

#[tokio::test]
async fn disabling_always_on_preserves_backoff_when_live_demand_remains() {
    let dir = tempdir().expect("create Always On backoff directory");
    let project_path = dir.path().join("always-on-backoff-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "always-on-backoff",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    write_availability_worker_config(
        &project_path,
        "always-on-backoff",
        "always-on-backoff.localhost",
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
        .project_set_always_on(&project_path, true)
        .await
        .expect("enable Always On");
    let mut availability = AvailabilityStore::load_with_clock(
        &availability_data_dir,
        instance_id,
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await
    .expect("load Always On backoff availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("retain an independent live demand");
    availability
        .record_convergence_error("seed Always On failure".to_owned())
        .await
        .expect("seed Always On convergence failure");
    manager.availability.record_retry_failure(instance_id);
    manager.availability.record_retry_failure(instance_id);
    let retry_before = manager
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned")[&instance_id];

    manager
        .project_set_always_on(&project_path, false)
        .await
        .expect("disable Always On while another demand remains");

    let snapshot = availability
        .snapshot()
        .await
        .expect("read availability after disabling Always On");
    assert!(!snapshot.always_on());
    assert!(snapshot.desired_up_at(clock.time()));
    assert_eq!(
        snapshot.last_convergence_error(),
        Some("seed Always On failure")
    );
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")[&instance_id],
        retry_before,
        "disabling one policy source preserves the existing failed-start backoff"
    );
}

#[tokio::test]
async fn availability_convergence_renewed_always_on_crosses_pause() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("resume-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "resume").await;
    write_availability_worker_config(&project_path, "resume", "resume.localhost", &["web"]);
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
    manager
        .project_set_always_on(&project_path, true)
        .await
        .expect("enable Always On");
    let first_controller = manager
        .get_service_controller("resume:web")
        .await
        .expect("initial Always On runtime");
    assert!(
        manager
            .project_pause_availability(&project_path)
            .await
            .expect("pause project")
    );
    assert!(manager.get_service_controller("resume:web").await.is_none());
    let generation = availability
        .snapshot()
        .await
        .expect("load paused generation")
        .activity_generation();

    manager
        .project_set_always_on(&project_path, true)
        .await
        .expect("renew Always On");
    let snapshot = availability
        .snapshot()
        .await
        .expect("reload resumed policy");
    assert_eq!(snapshot.activity_generation(), generation + 1);
    assert!(!snapshot.is_paused());
    assert!(snapshot.always_on());
    let resumed_controller = manager
        .get_service_controller("resume:web")
        .await
        .expect("resumed Always On runtime");
    assert!(!Arc::ptr_eq(&first_controller, &resumed_controller));

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up resumed runtime");
}

#[tokio::test]
async fn named_service_stop_survives_automatic_project_convergence() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("service-stop-project");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "service-stop").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "service-stop",
        "service-stop.localhost",
        &["web", "worker"],
    );

    manager
        .start(project_path.clone(), None, false)
        .await
        .expect("start demanded two-service project");
    let sibling = manager
        .get_service_controller("service-stop:worker")
        .await
        .expect("running sibling service");

    manager
        .stop("service-stop:web")
        .await
        .expect("stop only the selected service");
    assert!(
        manager
            .get_service_controller("service-stop:web")
            .await
            .is_none()
    );

    manager.converge_all_project_availability().await;
    assert!(
        manager
            .get_service_controller("service-stop:web")
            .await
            .is_none(),
        "automatic convergence must respect the one-off service stop"
    );
    assert!(Arc::ptr_eq(
        &sibling,
        &manager
            .get_service_controller("service-stop:worker")
            .await
            .expect("sibling remains running")
    ));
    let mut service_events = manager.event_sender.subscribe();

    let reloaded_config_source = r#"
[project]
name = "service-stop"
domain = "service-stop-reloaded.localhost"

[services.web]
type = "worker"
command = "updated-but-still-stopped"

[services.worker]
type = "worker"
command = "unused-by-test-factory"

[services.worker.env]
PATH = "/usr/bin:/bin"
"#;
    let reloaded_config: LocaldConfig =
        toml::from_str(reloaded_config_source).expect("parse reloaded stopped-service config");
    std::fs::write(project_path.join("locald.toml"), reloaded_config_source)
        .expect("write reloaded stopped-service config");

    manager
        .reload_catalogued_instance(instance_id, project_path.clone())
        .await
        .expect("passive config reload preserves service stop intent");
    assert!(
        manager
            .get_service_controller("service-stop:web")
            .await
            .is_none(),
        "watcher reload must not reactivate an explicitly stopped service"
    );
    assert!(
        manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(instance_id, "service-stop:web"))
    );
    {
        let services = manager.services.lock().await;
        let stopped = get_test_service(&services, "service-stop:web")
            .expect("stopped service projection remains available");
        assert!(matches!(&stopped.runtime_state, ServiceRuntime::None));
        assert_eq!(stopped.config, reloaded_config);
        assert_eq!(stopped.service_config, reloaded_config.services["web"]);
    }
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("service-stop-reloaded.localhost")
            .is_some()
    );
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("service-stop.localhost")
            .is_none()
    );
    let event = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, service_events.recv())
        .await
        .expect("stopped projection update is broadcast")
        .expect("stopped projection event channel remains open");
    let Event::ServiceUpdate(status) = event else {
        panic!("stopped projection publishes a service update");
    };
    assert_eq!(status.name, "service-stop:web");
    assert_eq!(status.status, ServiceState::Stopped);
    assert_eq!(
        status.domain.as_deref(),
        Some("service-stop-reloaded.localhost")
    );
    assert!(Arc::ptr_eq(
        &sibling,
        &manager
            .get_service_controller("service-stop:worker")
            .await
            .expect("sibling remains running after watcher reload")
    ));

    manager
        .start_service("service-stop:worker")
        .await
        .expect("selective sibling start ignores missing context for stopped web service");
    let error = manager
        .start_service("service-stop:web")
        .await
        .expect_err("resuming the stopped host service still requires launch context");
    assert!(format!("{error:#}").contains("missing_launch_context"));

    manager
        .start_from_ipc(
            project_path.clone(),
            None,
            false,
            None,
            Some(std::process::id()),
            Some("/usr/bin:/bin".to_owned()),
        )
        .await
        .expect("explicit CLI start supplies context and clears service stop suppression");
    assert!(
        manager
            .get_service_controller("service-stop:web")
            .await
            .is_some()
    );
    assert!(
        !manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(instance_id, "service-stop:web"))
    );

    let stop_entered = Arc::new(tokio::sync::Notify::new());
    let release_stop = Arc::new(tokio::sync::Notify::new());
    {
        let mut services = manager.services.lock().await;
        let service = get_test_service_mut(&mut services, "service-stop:web")
            .expect("replace running web controller");
        service.runtime_state = ServiceRuntime::Controller(Arc::new(Mutex::new(
            MockController::new(
                "service-stop:web".to_owned(),
                RuntimeState {
                    pid: Some(42),
                    port: None,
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
        )));
        service.health_status = HealthStatus::Healthy;
    }

    let stop_task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.stop("service-stop:web").await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, stop_entered.notified())
        .await
        .expect("service stop enters its controller");
    let start_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.start(project_path, None, false).await }
    });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !start_task.is_finished(),
        "later explicit start waits for the in-flight service stop"
    );

    release_stop.notify_one();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, stop_task)
        .await
        .expect("service stop completes")
        .expect("service stop task joins")
        .expect("service stop succeeds");
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, start_task)
        .await
        .expect("explicit start completes")
        .expect("explicit start task joins")
        .expect("later explicit start succeeds");
    assert!(
        manager
            .get_service_controller("service-stop:web")
            .await
            .is_some()
    );
    assert!(
        !manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(instance_id, "service-stop:web"))
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up service-stop project");
}

#[tokio::test]
async fn service_start_route_semantically_resumes_a_paused_project() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("paused-service-start-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "paused-service-start").await;
    write_availability_worker_config(
        &project_path,
        "paused-service-start",
        "paused-service-start.localhost",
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
        .start(project_path.clone(), None, false)
        .await
        .expect("start demanded project");
    manager
        .project_pause_availability(&project_path)
        .await
        .expect("pause project before service-start action");
    assert!(
        manager
            .get_service_controller("paused-service-start:web")
            .await
            .is_none()
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load paused availability");
    let paused_generation = availability
        .snapshot()
        .await
        .expect("read paused availability")
        .activity_generation();

    let response = crate::api::router(manager.clone())
        .oneshot(
            Request::post("/services/paused-service-start:web/start")
                .body(Body::empty())
                .expect("build paused service-start request"),
        )
        .await
        .expect("paused service-start response");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        manager
            .get_service_controller("paused-service-start:web")
            .await
            .is_some()
    );

    let resumed = availability
        .snapshot()
        .await
        .expect("read resumed availability");
    assert!(!resumed.is_paused());
    assert_eq!(resumed.activity_generation(), paused_generation + 1);
    assert!(
        resumed
            .demands()
            .iter()
            .any(|demand| { demand.key().kind() == locald_core::DemandKind::StoppedPageResume })
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up resumed service-start project");
}

#[tokio::test]
async fn later_project_pause_supersedes_service_start_at_config_publication() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("pause-service-start-race-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "pause-service-start-race").await;
    write_availability_worker_config(
        &project_path,
        "pause-service-start-race",
        "pause-service-start-race.localhost",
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
        .start(project_path.clone(), None, false)
        .await
        .expect("start project before pause-vs-service-start race");
    manager
        .stop("pause-service-start-race:web")
        .await
        .expect("stop service before pause-vs-service-start race");

    let reached = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    manager.set_pause_hook(
        HookPoint::ConfigPublication,
        ConfigPublicationHook {
            reached: reached.clone(),
            resume: resume.clone(),
        },
    );
    let start_task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.start_service("pause-service-start-race:web").await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, reached.notified())
        .await
        .expect("service start reaches config publication boundary");

    let pause_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.project_pause_availability(&project_path).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
                .await
                .expect("load availability while waiting for pause publication");
            if availability
                .snapshot()
                .await
                .expect("read availability while waiting for pause publication")
                .is_paused()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("later pause publishes while service start is held");

    resume.notify_one();
    let start_error = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, start_task)
        .await
        .expect("superseded service start returns")
        .expect("service start task joins")
        .expect_err("later pause supersedes service start");
    assert!(start_error.is::<AvailabilityStartSuperseded>());
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, pause_task)
        .await
        .expect("pause convergence completes")
        .expect("pause task joins")
        .expect("pause succeeds");
    assert!(
        manager
            .get_service_controller("pause-service-start-race:web")
            .await
            .is_none()
    );
    assert!(
        manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&test_service_key(
                instance_id,
                "pause-service-start-race:web"
            ))
    );
}

#[tokio::test]
async fn explicit_availability_actions_resume_a_named_service_stop() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("availability-service-stop-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "availability-service-stop").await;
    write_availability_worker_config(
        &project_path,
        "availability-service-stop",
        "availability-service-stop.localhost",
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
        .start(project_path.clone(), None, false)
        .await
        .expect("start demanded project");

    manager
        .stop("availability-service-stop:web")
        .await
        .expect("stop service before explicit ensure");
    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("explicit ensure resumes service management");
    assert!(
        manager
            .get_service_controller("availability-service-stop:web")
            .await
            .is_some()
    );

    manager
        .stop("availability-service-stop:web")
        .await
        .expect("stop service before Always On activation");
    manager
        .project_set_always_on(&project_path, true)
        .await
        .expect("Always On activation resumes service management");
    assert!(
        manager
            .get_service_controller("availability-service-stop:web")
            .await
            .is_some()
    );

    manager
        .project_set_always_on(&project_path, false)
        .await
        .expect("disable direct Always On policy");
    manager
        .stop("availability-service-stop:web")
        .await
        .expect("stop service before compatibility pin");
    manager
        .registry_pin(&project_path)
        .await
        .expect("compatibility pin resumes service management");
    assert!(
        manager
            .get_service_controller("availability-service-stop:web")
            .await
            .is_some()
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up explicit availability project");
}

#[tokio::test]
async fn availability_convergence_pause_is_not_blocked_by_unrelated_startup() {
    let dir = tempdir().expect("create temporary directory");
    let first_path = dir.path().join("pause-now-project");
    let second_path = dir.path().join("slow-start-project");
    let (mut manager, first_id, availability_data_dir) =
        availability_manager(dir.path(), &first_path, "pause-now").await;
    std::fs::create_dir_all(&second_path).expect("create slow-start project");
    write_unready_availability_worker_config(
        &second_path,
        "slow-start",
        "slow-start.localhost",
        &["web"],
    );
    let second_discovery =
        Registry::discover(std::fs::canonicalize(&second_path).expect("canonical slow-start path"))
            .await
            .expect("discover slow-start project");
    let second_id = {
        let mut registry = manager.publication.registry().lock().await;
        let second_id = registry
            .register_project(second_discovery, Some("slow-start".to_owned()))
            .expect("register slow-start project");
        registry
            .save()
            .await
            .expect("persist slow-start catalog fixture");
        second_id
    };

    let mut first_availability = AvailabilityStore::load(&availability_data_dir, first_id)
        .await
        .expect("load first availability");
    first_availability
        .set_always_on(true)
        .await
        .expect("enable first Always On");
    let mut second_availability = AvailabilityStore::load(&availability_data_dir, second_id)
        .await
        .expect("load second availability");
    insert_test_service(
        &mut *manager.services.lock().await,
        "pause-now:web".to_owned(),
        availability_test_service(first_id, "pause-now", &first_path, false),
    );

    let start_entered = Arc::new(tokio::sync::Notify::new());
    manager.factories.insert(
        0,
        MockServiceFactory::unready_start(
            start_entered.clone(),
            None,
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let slow_start = tokio::spawn({
        let manager = manager.clone();
        let second_path = second_path.clone();
        async move { manager.project_set_always_on(&second_path, true).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, start_entered.notified())
        .await
        .expect("unrelated startup reaches readiness wait");

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        manager.project_pause_availability(&first_path),
    )
    .await
    .expect("pause is independent of unrelated readiness")
    .expect("pause first project");
    assert!(
        manager
            .get_service_controller("pause-now:web")
            .await
            .is_none()
    );

    second_availability
        .pause_project()
        .await
        .expect("cancel slow startup");
    tokio::time::timeout(std::time::Duration::from_secs(2), slow_start)
        .await
        .expect("slow startup observes pause")
        .expect("join slow startup")
        .expect("converge slow startup after pause");
}

#[tokio::test]
async fn availability_convergence_project_stop_batches_before_global_persistence() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("batched-stop-project");
    let other_path = dir.path().join("unrelated-project");
    let (manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "batched-stop").await;
    std::fs::create_dir_all(&other_path).expect("create unrelated project");

    let mut web = availability_test_service(instance_id, "batched-stop", &project_path, false);
    let mut api = availability_test_service(instance_id, "batched-stop", &project_path, false);
    api.service_config = ServiceConfig::Legacy(ExecServiceConfig {
        command: Some("api".to_owned()),
        ..Default::default()
    });
    let unrelated = availability_test_service(
        alternate_test_instance_id(),
        "unrelated",
        &other_path,
        false,
    );
    web.projection_generation = 1;
    api.projection_generation = 1;
    {
        let mut services = manager.services.lock().await;
        insert_test_service(&mut services, "batched-stop:web", web);
        insert_test_service(&mut services, "batched-stop:api", api);
        insert_test_service(&mut services, "unrelated:web", unrelated);
    }

    let persistence_guard = manager.services.lock_persistence().await;
    let pause_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.project_pause_availability(&project_path).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let both_stopped = {
                let services = manager.services.lock().await;
                ["batched-stop:web", "batched-stop:api"]
                    .into_iter()
                    .all(|name| {
                        get_test_service(&services, name).is_some_and(|service| {
                            matches!(service.runtime_state, ServiceRuntime::None)
                        })
                    })
            };
            if both_stopped {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "all selected controllers stop before global persistence acquires state_persistence_lock",
    );
    assert!(!pause_task.is_finished());

    drop(persistence_guard);
    pause_task
        .await
        .expect("join batched pause")
        .expect("finish batched pause");
    let services = manager.services.lock().await;
    assert!(
        get_test_service(&services, "unrelated:web").is_some_and(|service| {
            matches!(service.runtime_state, ServiceRuntime::Controller(_))
        }),
        "unrelated project service remains running after batched stop"
    );
}

#[tokio::test]
async fn availability_convergence_move_stops_stale_path_by_instance() {
    let dir = tempdir().expect("create temporary directory");
    let old_path = dir.path().join("old-location");
    let new_path = dir.path().join("new-location");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &old_path, "moved").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load moved availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable moved Always On");
    insert_test_service(
        &mut *manager.services.lock().await,
        "moved:web".to_owned(),
        availability_test_service(instance_id, "moved", &old_path, false),
    );

    std::fs::rename(&old_path, &new_path).expect("move project directory");
    let canonical_new = std::fs::canonicalize(&new_path).expect("canonical moved path");
    {
        let mut registry = manager.publication.registry().lock().await;
        let record = registry
            .instances
            .get_mut(&instance_id)
            .expect("moved instance record");
        record.current_path = Some(canonical_new.clone());
        record.last_known_path = canonical_new.clone();
        record.presence = CatalogPresence::Active;
        registry
            .legacy_paths
            .retain(|_, candidate| *candidate != instance_id);
        registry.legacy_paths.insert(canonical_new, instance_id);
    }

    manager
        .project_pause_availability(&new_path)
        .await
        .expect("pause moved project");
    assert!(manager.get_service_controller("moved:web").await.is_none());
    assert!(
        availability
            .snapshot()
            .await
            .expect("reload moved availability")
            .is_paused()
    );
}

#[tokio::test]
async fn availability_convergence_remove_moved_instance_stops_stale_path_runtime() {
    let dir = tempdir().expect("create temporary directory");
    let old_path = dir.path().join("remove-old-location");
    let new_path = dir.path().join("remove-new-location");
    let (manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &old_path, "remove-moved").await;
    insert_test_service(
        &mut *manager.services.lock().await,
        "remove-moved:web".to_owned(),
        availability_test_service(instance_id, "remove-moved", &old_path, false),
    );
    manager.watch_config(old_path.clone()).await;
    let canonical_old = ProcessManager::canonicalize_path(&old_path);
    assert!(manager.watch_cleanup.has_watcher(&canonical_old).await);

    std::fs::rename(&old_path, &new_path).expect("move removable project directory");
    let canonical_new = std::fs::canonicalize(&new_path).expect("canonical removable moved path");
    {
        let mut registry = manager.publication.registry().lock().await;
        let record = registry
            .instances
            .get_mut(&instance_id)
            .expect("removable moved instance record");
        record.current_path = Some(canonical_new.clone());
        record.last_known_path = canonical_new.clone();
        registry.legacy_paths.insert(canonical_new, instance_id);
        registry
            .save()
            .await
            .expect("persist removable moved catalog fixture");
    }

    manager
        .remove_project(&new_path)
        .await
        .expect("remove moved project");

    assert!(
        manager
            .get_service_controller("remove-moved:web")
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
            .contains_key(&instance_id)
    );
    assert!(!manager.watch_cleanup.has_watcher(&canonical_old).await);
    assert!(
        manager
            .watch_cleanup
            .is_path_forgotten(&canonical_old)
            .await
    );
}

#[tokio::test]
async fn availability_convergence_stale_start_cannot_reregister_removed_instance() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("stale-start-project");
    let (manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "stale-start").await;

    manager
        .remove_project(&project_path)
        .await
        .expect("remove project before stale start");
    let error = manager
        .start_catalogued_instance(
            instance_id,
            project_path,
            CataloguedStartRequest {
                event_tx: None,
                verbose: false,
                manual_cli_session: None,
                legacy_cli_peer_pid: None,
                trusted_launch_path: None,
            },
        )
        .await
        .expect_err("captured start cannot restore removed identity");

    assert!(format!("{error:#}").contains("no active path"));
    assert!(
        !manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .contains_key(&instance_id)
    );
}

#[tokio::test]
async fn availability_convergence_missing_instance_cannot_stop_reused_path() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("reused-location");
    let (manager, missing_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "missing").await;
    let replacement_id = alternate_test_instance_id();
    let mut availability = AvailabilityStore::load(&availability_data_dir, missing_id)
        .await
        .expect("load missing availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed missing demand");
    availability
        .pause_project()
        .await
        .expect("pause missing instance");

    {
        let mut registry = manager.publication.registry().lock().await;
        let original = registry
            .instances
            .get(&missing_id)
            .expect("missing instance record")
            .clone();
        let missing = registry
            .instances
            .get_mut(&missing_id)
            .expect("mutable missing instance record");
        missing.current_path = None;
        missing.presence = CatalogPresence::Missing;

        let mut replacement = original;
        replacement.id = replacement_id;
        replacement.current_path = Some(replacement.last_known_path.clone());
        replacement.presence = CatalogPresence::Active;
        registry.instances.insert(replacement_id, replacement);
        registry
            .legacy_paths
            .insert(project_path.clone(), replacement_id);
    }
    insert_test_service(
        &mut *manager.services.lock().await,
        "replacement:web".to_owned(),
        availability_test_service(replacement_id, "replacement", &project_path, false),
    );
    write_availability_worker_config(
        &project_path,
        "replacement",
        "replacement.localhost",
        &["web"],
    );

    let error = manager
        .apply_config_for_instance(project_path.clone(), None, false, Some(missing_id), false)
        .await
        .expect_err("stale convergence cannot apply config to replacement identity");
    assert!(format!("{error:#}").contains("project identity changed"));

    manager.converge_all_project_availability().await;

    assert!(
        manager
            .get_service_controller("replacement:web")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn availability_convergence_retries_partial_start_before_clearing_error() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("partial-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "partial-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let failure_consumed = Arc::new(AtomicBool::new(false));
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(failure_consumed.clone(), Arc::new(AtomicUsize::new(0))),
    );
    write_availability_worker_config(
        &project_path,
        "partial-retry",
        "partial-retry.localhost",
        &["first", "second"],
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load partial retry availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable retry Always On");

    let error = manager
        .converge_project_availability(&project_path)
        .await
        .expect_err("first partial start fails");
    assert!(format!("{error:#}").contains("injected prepare failure"));
    assert!(failure_consumed.load(Ordering::SeqCst));
    assert!(
        availability
            .snapshot()
            .await
            .expect("reload partial failure")
            .last_convergence_error()
            .is_some()
    );
    clock.advance(Duration::from_secs(30));
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("retry partial start"),
        Some(ConvergenceDecision::EnsureUp)
    );
    assert!(manager.project_runtime_is_ready(instance_id).await);
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("reload successful retry")
            .last_convergence_error(),
        None
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up retry runtimes");
}

#[tokio::test]
async fn availability_convergence_restarts_unhealthy_runtime_before_clearing_error() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("unhealthy-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "unhealthy-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(Arc::new(AtomicBool::new(true)), stop_count.clone()),
    );
    write_availability_worker_config(
        &project_path,
        "unhealthy-retry",
        "unhealthy-retry.localhost",
        &["web"],
    );
    let (config, _) = ConfigLoader::load_project_config(&project_path)
        .await
        .expect("load unhealthy retry config");
    let service_config = config.services["web"].clone();
    let old_controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new(
            "unhealthy-retry:web".to_owned(),
            RuntimeState {
                pid: Some(42),
                port: None,
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .derive_owned_pid_from_identity()
        .with_process_identity(Some(test_process_identity(
            1_234,
            42,
            "/test/unhealthy-retry-worker",
        )))
        .with_running_on_start(true)
        .with_clear_on_stop(true, false)
        .with_stop_count(stop_count.clone()),
    ));
    let mut service = test_service(
        config,
        service_config,
        ServiceRuntime::Controller(old_controller.clone()),
        std::fs::canonicalize(&project_path).expect("canonical unhealthy retry path"),
    );
    service.instance_id = instance_id;
    service.health_status = HealthStatus::Unhealthy;
    manager
        .services
        .lock()
        .await
        .insert_display("unhealthy-retry:web".to_owned(), service);

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load unhealthy retry availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable unhealthy retry Always On");
    availability
        .record_convergence_error("injected unhealthy runtime".to_owned())
        .await
        .expect("record unhealthy convergence error");

    assert!(!manager.project_runtime_is_ready(instance_id).await);
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("hydrate unhealthy runtime retry"),
        Some(ConvergenceDecision::EnsureUp)
    );
    let retained = manager
        .get_service_controller("unhealthy-retry:web")
        .await
        .expect("unhealthy controller is retained before retry deadline");
    assert!(Arc::ptr_eq(&old_controller, &retained));
    clock.advance(Duration::from_secs(30));
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("repair unhealthy runtime"),
        Some(ConvergenceDecision::EnsureUp)
    );

    let replacement = manager
        .get_service_controller("unhealthy-retry:web")
        .await
        .expect("replacement controller is running");
    assert!(!Arc::ptr_eq(&old_controller, &replacement));
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(manager.project_runtime_is_ready(instance_id).await);
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("reload repaired availability")
            .last_convergence_error(),
        None
    );

    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("keep the repaired runtime stable"),
        Some(ConvergenceDecision::EnsureUp)
    );
    let stable = manager
        .get_service_controller("unhealthy-retry:web")
        .await
        .expect("repaired controller remains running");
    assert!(Arc::ptr_eq(&replacement, &stable));
    assert_eq!(
        stop_count.load(Ordering::SeqCst),
        1,
        "a later convergence sweep must preserve the repaired runtime"
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up repaired runtime");
}

#[tokio::test]
async fn availability_convergence_restore_retires_paused_runtime_snapshot() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("restore-paused-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "restore-paused").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load restore availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed restore demand");
    availability
        .pause_project()
        .await
        .expect("pause restore project");
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "restore-paused:web".to_owned(),
                config: test_config_with_domain("restore-paused", "restore-paused.localhost"),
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
        .expect("persist stale runtime snapshot");

    let restore_plan = manager
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile paused runtime evidence");
    manager.restore_policy_owned_projects(restore_plan).await;

    let restored_evidence = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload retired runtime snapshot");
    assert!(restored_evidence.services.is_empty());
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn shutdown_retains_failed_controllers_and_listener_ownership_until_retry() {
    let dir = tempdir().expect("create shutdown retry directory");
    let project_path = dir.path().join("shutdown-retry-project");
    let (manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "shutdown-retry").await;
    let mut failed = Vec::new();
    for name in ["web", "worker"] {
        let display = format!("shutdown-retry:{name}");
        let attempts = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
            MockController::new(
                display.clone(),
                RuntimeState {
                    pid: Some(42),
                    port: None,
                    status: ServiceState::Running,
                    health_status: HealthStatus::Healthy,
                },
            )
            .with_stop_count(attempts.clone())
            .with_running_on_start(true)
            .with_clear_on_stop(true, false)
            .with_stop(StepBehavior::Block {
                entered: entered.clone(),
                release: Some(release.clone()),
                once_only: true,
                then_fail: Some("injected first stop failure".to_owned()),
                fail_once_only: true,
            }),
        ));
        let mut service =
            availability_test_service(instance_id, "shutdown-retry", &project_path, false);
        service.runtime_state = ServiceRuntime::Controller(controller.clone());
        let key = ServiceKey::new(instance_id, name);
        manager.services.lock().await.insert(key.clone(), service);
        manager.publisher.listener_runtimes().lock().await.insert(
            key,
            ServiceListenerRuntime {
                bindings: ServiceRuntimeBindings::default(),
                guards: Vec::new(),
            },
        );
        failed.push((display, controller, attempts, entered, release));
    }
    let completed = availability_test_service(instance_id, "shutdown-retry", &project_path, false);
    manager
        .services
        .lock()
        .await
        .insert_display("shutdown-retry:completed", completed);

    let shutdown = tokio::spawn({
        let manager = manager.clone();
        async move { manager.shutdown().await }
    });
    for (display, controller, _, entered, _) in &failed {
        tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, entered.notified())
            .await
            .expect("shutdown enters every controller concurrently");
        let retained = manager
            .get_service_controller(display)
            .await
            .expect("pending stop retains ownership");
        assert!(Arc::ptr_eq(controller, &retained));
    }
    for (_, _, _, _, release) in &failed {
        release.notify_one();
    }
    let error = shutdown
        .await
        .expect("join failed shutdown")
        .expect_err("all cleanup failures must be reported");
    let message = format!("{error:#}");
    assert!(manager.is_shutting_down());
    for (display, controller, attempts, _, _) in &failed {
        assert!(message.contains(display));
        let retained = manager
            .get_service_controller(display)
            .await
            .expect("failed stop retains ownership");
        assert!(Arc::ptr_eq(controller, &retained));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
    assert_eq!(manager.publisher.listener_runtimes().lock().await.len(), 2);
    assert!(
        manager
            .get_service_controller("shutdown-retry:completed")
            .await
            .is_none()
    );

    manager.shutdown().await.expect("retry finishes cleanup");
    for (display, _, attempts, _, _) in &failed {
        assert!(manager.get_service_controller(display).await.is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
    assert!(
        manager
            .publisher
            .listener_runtimes()
            .lock()
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn shutdown_drains_inflight_availability_stop_before_teardown() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("shutdown-convergence-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "shutdown-convergence").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load shutdown-convergence availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable Always On before pause");

    let stop_attempts = Arc::new(AtomicUsize::new(0));
    let first_stop_entered = Arc::new(tokio::sync::Notify::new());
    let release_first_stop = Arc::new(tokio::sync::Notify::new());
    let mut service =
        availability_test_service(instance_id, "shutdown-convergence", &project_path, false);
    service.runtime_state = ServiceRuntime::Controller(Arc::new(Mutex::new(
        MockController::new(
            "shutdown-convergence:web".to_owned(),
            RuntimeState {
                pid: Some(44),
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .with_stop_count(stop_attempts.clone())
        .with_running_on_start(true)
        .with_clear_on_stop(true, false)
        .with_stop(StepBehavior::Block {
            entered: first_stop_entered.clone(),
            release: Some(release_first_stop.clone()),
            once_only: true,
            then_fail: Some("injected first stop failure".to_owned()),
            fail_once_only: true,
        }),
    )));
    manager
        .services
        .lock()
        .await
        .insert_display("shutdown-convergence:web".to_owned(), service);
    manager.persist_state().await;

    let pause_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.project_pause_availability(&project_path).await }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        first_stop_entered.notified(),
    )
    .await
    .expect("availability stop enters its controller");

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
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!shutdown_task.is_finished());
    assert!(
        manager
            .get_service_controller("shutdown-convergence:web")
            .await
            .is_some()
    );

    release_first_stop.notify_one();
    let pause_error = pause_task
        .await
        .expect("join availability pause")
        .expect_err("injected availability stop failure surfaces");
    assert!(format!("{pause_error:#}").contains("injected first stop failure"));
    shutdown_task
        .await
        .expect("join shutdown")
        .expect("finish shutdown after convergence drains");

    assert_eq!(stop_attempts.load(Ordering::SeqCst), 2);
    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload convergence state after shutdown");
    assert_eq!(persisted.services.len(), 1);
    assert_eq!(persisted.services[0].status, ServiceState::Running);
}

#[tokio::test]
async fn availability_transition_admission_is_manager_scoped_and_not_inherited() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("admission-scope-project");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "admission-scope").await;
    let other_dir = tempdir().expect("create other temporary directory");
    let other_path = other_dir.path().join("other-admission-scope-project");
    let (other, _other_instance_id, _other_availability_data_dir) =
        availability_manager(other_dir.path(), &other_path, "other-admission-scope").await;

    let shutdown_task = manager
        .run_admitted_availability_transition(|| async {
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
            .expect("shutdown queues behind the admitted transition");
            assert!(!shutdown_task.is_finished());

            other.shutting_down.store(true, AtomicOrdering::Release);
            manager
                .ensure_accepting_lifecycle_requests()
                .expect("the admitted manager continues");

            let other_error = other
                .ensure_accepting_lifecycle_requests()
                .expect_err("admission does not authorize another manager");
            assert!(other_error.downcast_ref::<DaemonShuttingDown>().is_some());

            let nested_error = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                manager.project_set_always_on(&project_path, true),
            )
            .await
            .expect("nested admission rejects without waiting for the shutdown writer")
            .expect_err("a nested availability transition is rejected");
            assert!(
                nested_error
                    .downcast_ref::<ReentrantAvailabilityTransition>()
                    .is_some()
            );

            let child_error = tokio::spawn({
                let manager = manager.clone();
                async move { manager.ensure_accepting_lifecycle_requests() }
            })
            .await
            .expect("join unadmitted child")
            .expect_err("spawned tasks do not inherit availability admission");
            assert!(child_error.downcast_ref::<DaemonShuttingDown>().is_some());
            Ok(shutdown_task)
        })
        .await
        .expect("exercise scoped availability admission");
    tokio::time::timeout(std::time::Duration::from_secs(1), shutdown_task)
        .await
        .expect("shutdown proceeds after the admitted scope exits")
        .expect("join shutdown")
        .expect("finish shutdown");
}

#[tokio::test]
async fn shutdown_gate_rejects_a_pause_queued_before_availability_publication() {
    assert_shutdown_rejects_queued_availability_transition(QueuedAvailabilityTransition::Pause)
        .await;
}

#[tokio::test]
async fn shutdown_gate_rejects_an_ensure_queued_before_availability_publication() {
    assert_shutdown_rejects_queued_availability_transition(QueuedAvailabilityTransition::Ensure)
        .await;
}

#[tokio::test]
async fn shutdown_gate_rejects_always_on_queued_before_availability_publication() {
    assert_shutdown_rejects_queued_availability_transition(QueuedAvailabilityTransition::AlwaysOn)
        .await;
}

#[tokio::test]
async fn retained_start_failure_is_stopped_before_a_retry_starts_a_replacement() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("retained-start-retry-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "retained-start-retry").await;
    let create_count = Arc::new(AtomicUsize::new(0));
    let start_count = Arc::new(AtomicUsize::new(0));
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retained_start_retry(
            create_count.clone(),
            start_count.clone(),
            stop_count.clone(),
            None,
        ),
    );
    write_availability_worker_config(
        &project_path,
        "retained-start-retry",
        "retained-start-retry.localhost",
        &["web"],
    );

    let first_error = manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect_err("first controller retains incomplete ownership");
    assert!(format!("{first_error:#}").contains("injected retained start failure"));
    assert_eq!(create_count.load(Ordering::SeqCst), 1);
    assert_eq!(start_count.load(Ordering::SeqCst), 1);
    assert_eq!(stop_count.load(Ordering::SeqCst), 0);

    manager
        .apply_config(project_path, None, false)
        .await
        .expect("retry stops the incomplete controller and starts a replacement");

    assert_eq!(create_count.load(Ordering::SeqCst), 2);
    assert_eq!(start_count.load(Ordering::SeqCst), 2);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    let replacement = manager
        .get_service_controller("retained-start-retry:web")
        .await
        .expect("replacement controller is installed");
    let replacement = replacement.lock().await;
    assert!(replacement.owned_process_id().is_some());
    assert!(replacement.process_identity().is_some());
    assert_eq!(replacement.read_state().await.status, ServiceState::Running);
}

#[tokio::test]
async fn stale_runtime_reconciliation_does_not_restore_without_availability_policy() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("legacy-restore-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "legacy-restore").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "legacy-restore",
        "legacy-restore.localhost",
        &["web"],
    );
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "legacy-restore:web".to_owned(),
                config: test_config_with_domain("legacy-restore", "legacy-restore.localhost"),
                path: project_path,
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
        .expect("persist legacy Running evidence");

    let restore_plan = manager
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile legacy runtime evidence");
    manager.restore_policy_owned_projects(restore_plan).await;

    assert!(
        manager
            .get_service_controller("legacy-restore:web")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn fresh_daemon_restores_an_availability_managed_always_on_project() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("always-on-restore-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "always-on-restore").await;
    write_availability_worker_config_without_path(
        &project_path,
        "always-on-restore",
        "always-on-restore.localhost",
        &["web"],
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load Always On restore policy");
    let trusted_path = "/Users/example/.proto/shims:/usr/bin";
    availability
        .replace_trusted_launch_path(trusted_path.to_owned())
        .await
        .expect("persist trusted launch context");
    availability
        .set_always_on(true)
        .await
        .expect("persist Always On restore policy");
    manager
        .services
        .state_manager()
        .save(&ServerState::default())
        .await
        .expect("persist empty runtime snapshot");
    drop(manager);

    let catalog = Registry::load_from_paths(locald_core::CatalogPaths::for_data_dir(dir.path()))
        .await
        .expect("reload Always On catalog");
    let mut fresh = ProcessManager::new_with_availability_data_dir(
        dir.path().join("fresh-notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir,
    )
    .expect("create fresh Always On manager");
    fresh.set_host_syncer(MockHostSetWriter::noop());
    fresh.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let restore_plan = fresh
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile empty runtime snapshot");
    fresh.restore_policy_owned_projects(restore_plan).await;

    assert!(
        fresh
            .get_service_controller("always-on-restore:web")
            .await
            .is_some()
    );
    assert_eq!(
        fresh
            .services
            .lock()
            .await
            .get_display("always-on-restore:web")
            .expect("restored Always On service")
            .resolved_env
            .get("PATH")
            .map(String::as_str),
        Some(trusted_path)
    );
    let snapshot = availability
        .snapshot()
        .await
        .expect("reload Always On policy after restore");
    assert!(snapshot.always_on());
    assert!(!snapshot.is_paused());
    assert_eq!(snapshot.last_convergence_error(), None);
}

#[tokio::test]
async fn always_on_restore_without_launch_context_fails_with_stable_guidance() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("missing-launch-context-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "missing-launch-context").await;
    write_availability_worker_config_without_path(
        &project_path,
        "missing-launch-context",
        "missing-launch-context.localhost",
        &["web"],
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load missing-context availability");
    availability
        .set_always_on(true)
        .await
        .expect("persist Always On policy");
    manager
        .services
        .state_manager()
        .save(&ServerState::default())
        .await
        .expect("persist empty runtime snapshot");
    drop(manager);

    let catalog = Registry::load_from_paths(locald_core::CatalogPaths::for_data_dir(dir.path()))
        .await
        .expect("reload missing-context catalog");
    let mut fresh = ProcessManager::new_with_availability_data_dir(
        dir.path().join("fresh-notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir,
    )
    .expect("create fresh missing-context manager");
    fresh.set_host_syncer(MockHostSetWriter::noop());
    fresh.factories.insert(
        0,
        MockServiceFactory::counting_start(Arc::new(AtomicUsize::new(0))),
    );

    let restore_plan = fresh
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile empty runtime snapshot");
    fresh.restore_policy_owned_projects(restore_plan).await;

    assert!(
        fresh
            .get_service_controller("missing-launch-context:web")
            .await
            .is_none()
    );
    let snapshot = availability
        .snapshot()
        .await
        .expect("read missing launch-context failure");
    let error = snapshot
        .last_convergence_error()
        .expect("record missing launch-context convergence error");
    assert!(error.contains("missing_launch_context"));
    assert!(error.contains("run `locald up` once"));
    assert!(snapshot.always_on());
}

#[tokio::test]
async fn removed_project_is_not_restored_from_stale_running_evidence() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("removed-restore-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "removed-restore").await;
    let domain: DomainName = "removed-restore.localhost"
        .parse()
        .expect("valid removed project domain");
    {
        let mut registry = manager.publication.registry().lock().await;
        let mut candidate = registry.clone();
        candidate
            .replace_domain_claims(
                instance_id,
                [DomainClaim::service(
                    domain.clone(),
                    instance_id,
                    "removed-restore:web".to_owned(),
                )],
            )
            .expect("claim removed project domain");
        registry
            .commit_candidate(candidate)
            .await
            .expect("persist removed project domain");
        manager
            .publication
            .domain_index()
            .store(registry.domain_index().clone());
    }
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load removed project availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable removed project Always On");
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "removed-restore:web".to_owned(),
                config: test_config_with_domain("removed-restore", "removed-restore.localhost"),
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
        .expect("persist stale Running evidence");

    let _restore_plan = manager
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile handle-free stale evidence");
    manager
        .remove_project(&project_path)
        .await
        .expect("remove project after reconciliation");

    let catalog = Registry::load_from_paths(locald_core::CatalogPaths::for_data_dir(dir.path()))
        .await
        .expect("reload catalog after removal");
    let mut fresh = ProcessManager::new_with_availability_data_dir(
        dir.path().join("fresh-notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir,
    )
    .expect("create fresh process manager");
    fresh.set_host_syncer(MockHostSetWriter::noop());
    let restore_plan = fresh
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile fresh manager state");
    fresh.restore_policy_owned_projects(restore_plan).await;

    assert!(
        fresh
            .publication
            .registry()
            .lock()
            .await
            .instances
            .is_empty()
    );
    assert!(fresh.services.lock().await.is_empty());
    assert!(
        fresh
            .domain_index()
            .snapshot()
            .resolve(domain.as_str())
            .is_none()
    );
    assert!(
        fresh
            .services
            .state_manager()
            .load()
            .await
            .expect("reload fresh runtime state")
            .services
            .is_empty()
    );
}

#[tokio::test]
async fn test_project_attach_reaps_stale_editor_before_first_attach() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::with_path(
        dir.path().join("catalog.json"),
    )));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));

    let mut manager = ProcessManager::new(
        notify_path,
        state_manager,
        registry,
        attachments.clone(),
        None,
    )
    .expect("Failed to create ProcessManager");
    manager.set_host_syncer(MockHostSetWriter::noop());

    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).unwrap();
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "attached"

[services.web]
type = "worker"
command = "sleep 30"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .unwrap();

    {
        let mut store = attachments.lock().await;
        store
            .attach(Attachment {
                project_path: project_path.clone(),
                source: AttachmentSource::Editor {
                    name: "vscode".to_string(),
                    id: "stale".to_string(),
                    pid: None,
                },
                created_at: SystemTime::now() - std::time::Duration::from_secs(31 * 60),
            })
            .expect("attach stale editor");
    }

    manager
        .project_attach(
            project_path.clone(),
            AttachmentSource::Editor {
                name: "vscode".to_string(),
                id: "fresh".to_string(),
                pid: Some(std::process::id()),
            },
        )
        .await
        .unwrap();

    let services = manager.services.lock().await;
    assert!(services.get_display("attached:web").is_some());
    drop(services);

    let store = attachments.lock().await;
    let remaining = store.attachments_for(&project_path);
    assert_eq!(remaining.len(), 1);
    assert!(matches!(
        remaining[0].source,
        AttachmentSource::Editor { ref id, .. } if id == "fresh"
    ));
    drop(store);

    manager.stop_project(&project_path).await.unwrap();
}

#[tokio::test]
async fn desired_project_without_services_reports_failed_after_convergence() {
    let directory = tempdir().expect("create empty project fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create empty project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "empty-project"
domain = "empty-project.localhost"
"#,
    )
    .expect("write empty project config");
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
    .expect("create empty project manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("register empty project config");

    let error = manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect_err("an empty project cannot become ready");
    assert!(
        error.to_string().contains("did not become ready"),
        "unexpected empty-project ensure error: {error:#}"
    );

    let status = manager
        .project_status(&project_path)
        .await
        .expect("read failed empty-project status");
    let availability = status
        .availability
        .expect("empty project has availability state");
    assert!(availability.desired);
    assert_eq!(availability.state, ProjectLifecycleState::Failed);
    assert!(availability.last_error.is_some());
    assert!(status.service_details.is_empty());
}

#[tokio::test]
async fn agent_inspect_binds_registered_project_without_creating_availability() {
    let dir = tempdir().expect("create agent inspect directory");
    let project_path = dir.path().join("agent-inspect");
    std::fs::create_dir(&project_path).expect("create agent inspect project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "agent-inspect"

[services.web]
command = "unused-by-inspect"
"#,
    )
    .expect("write agent inspect config");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "agent-inspect").await;
    manager.set_https_port(Some(8443)).await;
    let domain_index = {
        let mut registry = manager.publication.registry().lock().await;
        registry
            .replace_domain_claims(
                instance_id,
                [DomainClaim::service(
                    "agent-inspect.localhost"
                        .parse()
                        .expect("parse agent inspect domain"),
                    instance_id,
                    "agent-inspect:web".to_owned(),
                )],
            )
            .expect("publish agent inspect domain");
        registry.save().await.expect("persist agent inspect domain");
        registry.domain_index().clone()
    };
    manager.publication.domain_index().store(domain_index);
    let context = test_agent_context(&project_path, "inspect conversation");

    let status = manager
        .agent_inspect_project(&context)
        .await
        .expect("inspect registered project");

    assert_eq!(status.registration, AgentProjectRegistration::Registered);
    assert_eq!(status.project_name.as_deref(), Some("agent-inspect"));
    assert_eq!(status.services.len(), 1);
    assert_eq!(status.services[0].name, "web");
    assert_eq!(status.services[0].status, ServiceState::Stopped);
    assert_eq!(status.services[0].health_status, HealthStatus::Unknown);
    assert_eq!(
        status.services[0].url.as_deref(),
        Some("https://agent-inspect.localhost:8443")
    );
    assert_eq!(status.urls, vec!["https://agent-inspect.localhost:8443"]);
    assert_eq!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .agent_binding(&context.conversation),
        Some(instance_id)
    );
    assert!(
        !availability_path(&availability_data_dir, instance_id).exists(),
        "observational inspect does not create availability state"
    );
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn background_convergence_queues_shared_retries_without_holding_later_coordinators() {
    let dir = tempdir().expect("create background convergence directory");
    let first_path = dir.path().join("first-project");
    let second_path = dir.path().join("second-project");
    std::fs::create_dir_all(&first_path).expect("create first project");
    std::fs::create_dir_all(&second_path).expect("create second project");

    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    for path in [&first_path, &second_path] {
        let discovery =
            Registry::discover(std::fs::canonicalize(path).expect("canonical background project"))
                .await
                .expect("discover background project");
        catalog
            .register_project(discovery, None)
            .expect("register background project");
    }
    catalog.save().await.expect("save background catalog");
    let ordered_instances = catalog
        .instances
        .iter()
        .map(|(instance_id, record)| {
            (
                *instance_id,
                record
                    .current_path
                    .clone()
                    .expect("background project remains present"),
            )
        })
        .collect::<Vec<_>>();
    let (slow_instance, slow_path) = &ordered_instances[0];
    let (later_instance, later_path) = &ordered_instances[1];

    for (path, name) in [
        (slow_path, "background-slow"),
        (later_path, "background-later"),
    ] {
        let health_check = if name == "background-slow" {
            "false"
        } else {
            "true"
        };
        std::fs::write(
            path.join("locald.toml"),
            format!(
                r#"
[project]
name = "{name}"
domain = "{name}.localhost"

[services.web]
command = "unused-by-test-factory"
health_check = "{health_check}"

[services.web.env]
PATH = "/usr/bin:/bin"
"#
            ),
        )
        .expect("write background project config");
    }

    let availability_data_dir = dir.path().join("availability-data");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    for instance_id in [*slow_instance, *later_instance] {
        let mut availability = AvailabilityStore::load_with_clock(
            &availability_data_dir,
            instance_id,
            SharedAvailabilityClock::new(clock.clone()),
        )
        .await
        .expect("load background availability");
        availability
            .ensure_demand(DemandKey::manual_cli())
            .await
            .expect("demand background project");
        availability
            .record_convergence_error("seed shared-deadline failure".to_owned())
            .await
            .expect("seed shared-deadline failure");
    }

    let mut manager = ProcessManager::new_with_availability_data_dir_and_clock(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir.clone(),
        SharedAvailabilityClock::new(clock.clone()),
    )
    .expect("create background convergence manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    let creates = Arc::new(AtomicUsize::new(0));
    let readiness_observed = Arc::new(tokio::sync::Notify::new());
    manager.set_readiness_wait_hook(readiness_observed.clone());
    manager.factories.insert(
        0,
        MockServiceFactory::retrying_readiness(creates.clone(), Arc::new(AtomicUsize::new(0))),
    );
    for instance_id in [*slow_instance, *later_instance] {
        manager.availability.record_retry_failure(instance_id);
    }
    clock.advance(Duration::from_secs(30));
    for (instance_id, path) in &ordered_instances {
        assert!(
            manager
                .availability_is_managed(*instance_id)
                .await
                .expect("classify background availability")
        );
        assert!(
            manager.path_matches_instance(path, *instance_id).await,
            "background catalog identity resolves before convergence"
        );
    }
    let sweep = tokio::spawn({
        let manager = manager.clone();
        async move { manager.converge_all_project_availability().await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, readiness_observed.notified())
        .await
        .expect("the slow background project enters its readiness wait");
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(slow_instance)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: None,
        }),
        "the first due retry owns the active attempt"
    );
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(later_instance)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: None,
        }),
        "the later retry publishes no attempt time while queued behind unbounded preparation"
    );
    let later_coordinator = manager.availability.coordinator(*later_instance).await;
    let later_foreground_guard = later_coordinator
        .runtime
        .clone()
        .try_lock_owned()
        .expect("a queued background retry keeps its coordinator available");
    let first_timeout = manager
        .readiness_wait_timeout()
        .expect("the first service receives a readiness budget");
    assert!(
        first_timeout <= BACKGROUND_SERVICE_READINESS_TIMEOUT
            && first_timeout > Duration::from_secs(29),
        "the first service receives the attempt budget remaining after setup: {first_timeout:?}"
    );
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("background-slow:web")
            .expect("test service")
            .health_status,
        HealthStatus::Starting
    );
    tokio::time::pause();

    tokio::time::advance(
        BACKGROUND_SERVICE_READINESS_TIMEOUT
            .checked_sub(Duration::from_millis(1))
            .expect("background readiness exceeds one millisecond"),
    )
    .await;
    assert!(!sweep.is_finished());
    assert_eq!(
        creates.load(Ordering::SeqCst),
        1,
        "only the active retry enters the shared runtime projection"
    );

    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::time::resume();
    drop(later_foreground_guard);
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, sweep)
        .await
        .expect("the sweep completes after the slow project's bounded deadline")
        .expect("background convergence task joins");

    assert_eq!(creates.load(Ordering::SeqCst), 1);
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(later_instance)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(clock.time() + AVAILABILITY_BUSY_RETRY_DELAY),
        }),
        "completing the active attempt pulls the queued retry forward"
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("background-slow:web")
            .expect("test service")
            .health_status,
        HealthStatus::Starting,
        "the slow owned runtime remains eligible to finish"
    );
    let slow_port = {
        let services = manager.services.lock().await;
        let service = &services
            .get_display("background-slow:web")
            .expect("test service");
        assert!(
            service.pending_port_guard.is_some(),
            "the unbound cold build retains its allocator reservation"
        );
        service
            .sticky_port
            .expect("the cold build retains its assigned endpoint")
    };
    assert!(
        manager
            .port_allocator
            .try_allocate_specific(slow_port)
            .is_none(),
        "the retained cold build's unbound port cannot be reallocated"
    );
    let slow_snapshot = AvailabilityStore::load(&availability_data_dir, *slow_instance)
        .await
        .expect("reload slow availability")
        .snapshot()
        .await
        .expect("read slow convergence result");
    assert!(
        slow_snapshot
            .last_convergence_error()
            .is_some_and(|message| message.contains("timed out after"))
    );
    let later_snapshot = AvailabilityStore::load(&availability_data_dir, *later_instance)
        .await
        .expect("reload queued availability")
        .snapshot()
        .await
        .expect("read queued convergence result");
    assert_eq!(
        later_snapshot.last_convergence_error(),
        Some("seed shared-deadline failure")
    );

    clock.advance(AVAILABILITY_BUSY_RETRY_DELAY);
    manager.converge_all_project_availability().await;
    assert_eq!(creates.load(Ordering::SeqCst), 2);
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("background-later:web")
            .expect("test service")
            .health_status,
        HealthStatus::Healthy,
        "the queued project converges at its revised deadline"
    );
    assert!(
        manager
            .services
            .lock()
            .await
            .get_display("background-later:web")
            .expect("test service")
            .pending_port_guard
            .is_none(),
        "a ready service releases its allocator reservation"
    );
    let later_snapshot = AvailabilityStore::load(&availability_data_dir, *later_instance)
        .await
        .expect("reload completed queued availability")
        .snapshot()
        .await
        .expect("read completed queued convergence result");
    assert_eq!(later_snapshot.last_convergence_error(), None);

    let slow_coordinator = manager.availability.coordinator(*slow_instance).await;
    let slow_foreground_guard = slow_coordinator.runtime.lock().await;
    let mut later_availability = AvailabilityStore::load(&availability_data_dir, *later_instance)
        .await
        .expect("reload later availability before pause");
    later_availability
        .pause_project()
        .await
        .expect("pause later project behind busy coordinator");

    let busy_sweep = tokio::spawn({
        let manager = manager.clone();
        async move { manager.converge_all_project_availability().await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, busy_sweep)
        .await
        .expect("background sweep skips the foreground-owned coordinator")
        .expect("busy-coordinator sweep joins");
    assert!(
        manager
            .get_service_controller("background-later:web")
            .await
            .is_none(),
        "the sweep visits later projects while a prior coordinator is busy"
    );
    drop(slow_foreground_guard);

    let mut slow_availability = AvailabilityStore::load(&availability_data_dir, *slow_instance)
        .await
        .expect("reload slow availability before cleanup");
    slow_availability
        .pause_project()
        .await
        .expect("pause retained cold build");
    manager
        .converge_managed_instance(*slow_instance, None, false, false)
        .await
        .expect("stop retained cold build");
    assert!(
        manager
            .port_allocator
            .try_allocate_specific(slow_port)
            .is_some(),
        "stopping the retained runtime releases its allocator reservation"
    );
}

#[tokio::test]
async fn ordinary_background_restoration_keeps_per_service_readiness_budgets() {
    let dir = tempdir().expect("create ordinary restoration budget directory");
    let project_path = dir.path().join("ordinary-restoration-budget-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "ordinary-restoration-budget",
        SharedAvailabilityClock::new(clock),
    )
    .await;
    tokio::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "ordinary-restoration-budget"
domain = "ordinary-restoration-budget.localhost"

[services.db]
type = "worker"
command = "unused-by-test-factory"

[services.db.env]
PATH = "/usr/bin:/bin"

[services.web]
type = "worker"
command = "unused-by-test-factory"
depends_on = ["db"]
health_check = "false"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .await
    .expect("write ordinary restoration budget config");
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load ordinary restoration availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable ordinary restoration Always On");

    let creates = Arc::new(AtomicUsize::new(0));
    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    manager.set_readiness_wait_hook(Arc::new(tokio::sync::Notify::new()));
    manager.factories.insert(
        0,
        MockServiceFactory::first_prepare_delay(
            creates.clone(),
            prepare_entered.clone(),
            release_prepare.clone(),
        ),
    );

    let sweep = tokio::spawn({
        let manager = manager.clone();
        async move { manager.converge_all_project_availability().await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("ordinary restoration enters first preparation");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(20)).await;
    release_prepare.notify_one();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        while creates.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ordinary restoration starts its dependent service");
    let timeout = manager
        .readiness_wait_timeout()
        .expect("ordinary restoration enters readiness polling");
    assert!(
        timeout > Duration::from_secs(29),
        "ordinary restoration gives each service a fresh readiness budget: {timeout:?}"
    );
    sweep.abort();
    assert!(
        sweep
            .await
            .expect_err("ordinary restoration sweep is cancelled")
            .is_cancelled()
    );
    tokio::time::resume();
}

#[tokio::test]
async fn background_convergence_shares_one_readiness_budget_across_services() {
    let dir = tempdir().expect("create shared readiness budget directory");
    let project_path = dir.path().join("shared-readiness-budget-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "shared-readiness-budget",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    tokio::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "shared-readiness-budget"
domain = "shared-readiness-budget.localhost"

[services.db]
type = "worker"
command = "unused-by-test-factory"

[services.db.env]
PATH = "/usr/bin:/bin"

[services.web]
type = "worker"
command = "unused-by-test-factory"
depends_on = ["db"]
health_check = "false"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .await
    .expect("write shared readiness budget config");
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load shared readiness budget availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable shared readiness budget Always On");
    availability
        .record_convergence_error("seed shared readiness budget failure".to_owned())
        .await
        .expect("seed shared readiness budget failure");

    let creates = Arc::new(AtomicUsize::new(0));
    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    manager.set_readiness_wait_hook(Arc::new(tokio::sync::Notify::new()));
    manager.factories.insert(
        0,
        MockServiceFactory::first_prepare_delay(
            creates.clone(),
            prepare_entered.clone(),
            release_prepare.clone(),
        ),
    );
    manager.availability.record_retry_failure(instance_id);
    clock.advance(Duration::from_secs(30));

    let sweep = tokio::spawn({
        let manager = manager.clone();
        async move { manager.converge_all_project_availability().await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("the first service enters preparation");

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(20)).await;
    release_prepare.notify_one();
    tokio::time::resume();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        while creates.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the dependent enters readiness within the shared budget");
    assert_eq!(
        creates.load(Ordering::SeqCst),
        2,
        "the dependent endpoint starts after the worker finishes preparation"
    );
    let remaining_timeout = manager
        .readiness_wait_timeout()
        .expect("the service sequence enters readiness after preparation");
    assert!(
        remaining_timeout <= Duration::from_secs(10),
        "the service sequence receives only the attempt budget that remains: {remaining_timeout:?}"
    );
    assert!(
        remaining_timeout > Duration::ZERO,
        "the first service leaves some readiness budget for its dependent"
    );

    tokio::time::pause();
    tokio::time::advance(remaining_timeout + Duration::from_millis(1)).await;
    tokio::time::resume();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, sweep)
        .await
        .expect("the background attempt completes at its shared deadline")
        .expect("shared readiness budget task joins");

    assert!(
        AvailabilityStore::load(&availability_data_dir, instance_id)
            .await
            .expect("reload shared readiness budget availability")
            .snapshot()
            .await
            .expect("read shared readiness budget failure")
            .last_convergence_error()
            .is_some_and(|message| message.contains("timed out after")),
        "the second unready service fails within the single background attempt budget"
    );
}

#[tokio::test]
async fn paused_multi_service_ensure_is_projected_and_later_semantic_activity_resumes() {
    let dir = tempdir().expect("create superseded EnsureProject directory");
    let project_path = dir.path().join("superseded-ensure-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "superseded-ensure").await;
    manager.set_http_port(Some(80)).await;
    manager.set_https_port(Some(443)).await;
    write_availability_worker_config(
        &project_path,
        "superseded-ensure",
        "superseded-ensure.localhost",
        &["web", "worker"],
    );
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

    let ensure = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move {
            manager
                .ensure_project(project_path, DemandKey::manual_cli())
                .await
        }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("multi-service ensure reaches its first service preparation");

    let (started_key, started_service, controller_generation) = {
        let services = manager.services.lock().await;
        let (key, service) = services
            .iter()
            .next()
            .expect("prepared service is published before its build blocks");
        (
            key.clone(),
            ProcessManager::service_display_name(key, service),
            service.controller_generation,
        )
    };
    manager
        .broadcast_log(
            started_key,
            controller_generation,
            LogEntry {
                timestamp: 1,
                service: started_service.clone(),
                instance_id: None,
                service_name: None,
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: "build output retained across supersession".to_owned(),
            },
        )
        .await;

    let pause = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.project_pause_availability(&project_path).await }
    });
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load superseded ensure availability");
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            if availability
                .snapshot()
                .await
                .expect("observe pause publication")
                .is_paused()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pause becomes authoritative while prepare is blocked");
    release_prepare.notify_one();

    let error = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, ensure)
        .await
        .expect("superseded ensure returns")
        .expect("superseded ensure task joins")
        .expect_err("pause prevents the in-flight ensure from reaching Ready");
    assert!(error.is::<AvailabilityStartSuperseded>());

    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, pause)
        .await
        .expect("pause convergence completes")
        .expect("pause task joins")
        .expect("pause succeeds");
    assert_eq!(start_count.load(Ordering::SeqCst), 0);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    for service in ["web", "worker"] {
        assert!(
            manager
                .get_service_controller(&format!("superseded-ensure:{service}"))
                .await
                .is_none(),
            "paused supersession leaves every required service stopped"
        );
    }
    assert!(
        manager
            .get_recent_logs_for_instance(Some(instance_id))
            .iter()
            .any(|entry| entry.message == "build output retained across supersession"),
        "service logs remain available after the superseded controller is stopped"
    );

    manager.factories.remove(0);
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let resumed = manager
        .ensure_project(project_path.clone(), DemandKey::manual_cli())
        .await
        .expect("later semantic activity starts a new generation and resumes");
    assert_eq!(resumed.state, EnsureProjectState::Ready);
    assert_eq!(resumed.services.len(), 2);
    assert!(
        !availability
            .snapshot()
            .await
            .expect("read resumed availability")
            .is_paused()
    );
    let projected = manager
        .ensure_project_superseded_result(&project_path, &error)
        .await
        .expect("project superseding lifecycle state")
        .expect("availability supersession is recognized");
    assert_eq!(projected.project_name.as_deref(), Some("superseded-ensure"));
    assert_eq!(
        projected.state,
        ProjectLifecycleState::Paused,
        "the first ensure reports the lifecycle snapshot that superseded it"
    );
    assert!(
        projected
            .reasons
            .iter()
            .any(|reason| reason.code == "paused"),
        "a later semantic resume cannot replace the first ensure's supersession reason"
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up resumed project");
}

#[tokio::test]
async fn readiness_timeout_preserves_demand_and_retry_clears_the_convergence_error() {
    let dir = tempdir().expect("create retry readiness directory");
    let project_path = dir.path().join("retry-readiness-project");
    let readiness_marker = dir.path().join("retry-readiness-ready");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "retry-readiness",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    tokio::fs::write(
        project_path.join("locald.toml"),
        format!(
            r#"
[project]
name = "retry-readiness"
domain = "retry-readiness.localhost"

[services.db]
command = "ignored by readiness fixture"
health_check = "test -f {readiness_marker}"

[services.db.env]
PATH = "/usr/bin:/bin"

[services.web]
command = "ignored by readiness fixture"
depends_on = ["db"]
health_check = "test -f {readiness_marker}"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
            readiness_marker = readiness_marker.display()
        ),
    )
    .await
    .expect("write retry readiness config");
    let creates = Arc::new(AtomicUsize::new(0));
    let stops = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retrying_readiness(creates.clone(), stops.clone()),
    );

    let first_ensure = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move {
            manager
                .project_ensure_availability(&project_path, DemandKey::manual_cli())
                .await
        }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            if creates.load(Ordering::SeqCst) == 1
                && manager
                    .services
                    .lock()
                    .await
                    .get_display("retry-readiness:db")
                    .is_some_and(|service| service.health_status == HealthStatus::Starting)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first ensure reaches its readiness wait");
    assert!(
        !first_ensure.is_finished(),
        "first ensure remains blocked on readiness after creating its controller"
    );
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("retry-readiness:web")
            .await
            .is_none(),
        "dependent service cannot start before its dependency is ready"
    );
    tokio::task::yield_now().await;

    tokio::time::pause();
    tokio::time::advance(SERVICE_READINESS_TIMEOUT).await;
    let error = first_ensure
        .await
        .expect("first ensure task joins")
        .expect_err("first controller never satisfies its readiness probe");
    assert!(
        format!("{error:#}").contains("timed out after 300s"),
        "unexpected readiness failure: {error:#}"
    );

    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load readiness availability after timeout");
    let failed = availability
        .snapshot()
        .await
        .expect("read failed readiness state");
    assert!(
        availability
            .desired_up()
            .await
            .expect("failed readiness remains desired up")
    );
    assert!(!failed.demands().is_empty());
    assert!(
        failed
            .last_convergence_error()
            .is_some_and(|message| message.contains("timed out after 300s"))
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("retry-readiness:db")
            .expect("test service")
            .health_status,
        HealthStatus::Starting
    );

    assert!(
        manager
            .services
            .lock()
            .await
            .get_display("retry-readiness:db")
            .expect("test service")
            .sticky_port
            .is_some(),
        "timed-out endpoint retains its assigned port"
    );
    tokio::fs::write(&readiness_marker, b"ready")
        .await
        .expect("make the original owned runtime ready");
    clock.advance(Duration::from_secs(30));
    let retry = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.converge_project_availability(&project_path).await }
    });
    tokio::time::resume();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, retry)
        .await
        .expect("readiness retry completes after the configured probe becomes true")
        .expect("retry readiness task joins")
        .expect("automatic retry waits for the original runtime and becomes ready")
        .expect("project remains availability-managed");
    assert_eq!(
        creates.load(Ordering::SeqCst),
        2,
        "retry preserves the first controller and only creates its dependent"
    );
    assert_eq!(
        stops.load(Ordering::SeqCst),
        0,
        "retry does not erase progress by stopping the original controller"
    );
    assert!(manager.project_runtime_is_ready(instance_id).await);
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read successful readiness retry")
            .last_convergence_error(),
        None
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up retry readiness runtime");
}

#[tokio::test]
async fn successful_explicit_runtime_operations_clear_stale_convergence_failure() {
    let dir = tempdir().expect("create explicit recovery directory");
    let project_path = dir.path().join("explicit-recovery-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "explicit-recovery").await;
    write_availability_worker_config(
        &project_path,
        "explicit-recovery",
        "explicit-recovery.localhost",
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
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("start explicit recovery fixture");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load explicit recovery availability");

    availability
        .record_convergence_error("stale service restart failure".to_owned())
        .await
        .expect("seed service restart failure");
    manager.availability.record_retry_failure(instance_id);
    manager
        .restart("explicit-recovery:web")
        .await
        .expect("restart service successfully");
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read service restart recovery")
            .last_convergence_error(),
        None
    );
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none()
    );

    availability
        .record_convergence_error("stale service start failure".to_owned())
        .await
        .expect("seed service start failure");
    manager.availability.record_retry_failure(instance_id);
    manager
        .stop("explicit-recovery:web")
        .await
        .expect("stop service before explicit start");
    manager
        .start_service("explicit-recovery:web")
        .await
        .expect("start service successfully");
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read service start recovery")
            .last_convergence_error(),
        None
    );
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none()
    );

    availability
        .record_convergence_error("stale service reset failure".to_owned())
        .await
        .expect("seed service reset failure");
    manager.availability.record_retry_failure(instance_id);
    manager
        .reset("explicit-recovery:web")
        .await
        .expect("reset service successfully");
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read service reset recovery")
            .last_convergence_error(),
        None
    );
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none()
    );

    availability
        .record_convergence_error("stale project restart failure".to_owned())
        .await
        .expect("seed project restart failure");
    manager.availability.record_retry_failure(instance_id);
    manager
        .restart_project(&project_path)
        .await
        .expect("restart project successfully");
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read project restart recovery")
            .last_convergence_error(),
        None
    );
    assert!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&instance_id)
            .is_none()
    );
    assert_eq!(
        manager
            .project_status(&project_path)
            .await
            .expect("read explicit recovery status")
            .availability
            .expect("explicit recovery availability")
            .state,
        ProjectLifecycleState::Ready
    );
}
