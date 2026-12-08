#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::super::*;
use super::support::*;
use locald_core::config::{ExecServiceConfig, LocaldConfig, ProjectConfig, ServiceConfig};
use locald_core::registry::Registry;
use locald_core::service::RuntimeState;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::Mutex;

#[tokio::test]
async fn pending_initial_availability_defers_reload_and_start_authorization() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("pending-initial-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "pending-initial").await;
    write_availability_worker_config(
        &project_path,
        "pending-initial",
        "pending-initial.localhost",
        &["web"],
    );
    manager
        .availability
        .pending_initial()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(instance_id);

    assert_eq!(
        manager
            .availability_management_state(instance_id)
            .await
            .expect("classify pending initial availability"),
        AvailabilityManagementState::PendingInitial
    );
    let error = manager
        .availability_authorizes_start(instance_id)
        .await
        .expect_err("pending initial availability cannot authorize start");
    assert!(format!("{error:#}").contains("awaiting its initial availability publication"));
    manager
        .reload_catalogued_instance(instance_id, project_path.clone())
        .await
        .expect("pending watcher reload is deferred");
    assert!(manager.services.lock().await.is_empty());

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load pending initial availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("publish initial availability");
    assert_eq!(
        manager
            .availability_management_state(instance_id)
            .await
            .expect("classify published initial availability"),
        AvailabilityManagementState::Managed
    );
    manager
        .availability_authorizes_start(instance_id)
        .await
        .expect("published demand authorizes start even before pending guard drops");
}

#[tokio::test]
async fn unmanaged_background_reload_cannot_register_a_physical_replacement() {
    let dir = tempdir().expect("create temporary directory");
    let fixture = unregistered_replacement_fixture(dir.path()).await;
    let historical_availability_path =
        availability_path(&fixture.availability_data_dir, fixture.historical_instance);
    std::fs::remove_file(historical_availability_path)
        .expect("make historical instance use the unmanaged reload path");
    let catalog_before = fixture.manager.publication.registry().lock().await.clone();
    let historical_controller = fixture
        .manager
        .get_service_controller("historical:web")
        .await
        .expect("historical controller exists");

    let error = fixture
        .manager
        .reload_catalogued_instance(fixture.historical_instance, fixture.worktree.clone())
        .await
        .expect_err("background reload must retain the established instance identity");

    assert!(format!("{error:#}").contains("project identity changed"));
    assert_eq!(
        *fixture.manager.publication.registry().lock().await,
        catalog_before
    );
    assert!(
        !fixture
            .manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .contains_key(&fixture.replacement_instance)
    );
    let current_controller = fixture
        .manager
        .get_service_controller("historical:web")
        .await
        .expect("historical controller remains installed");
    assert!(Arc::ptr_eq(&historical_controller, &current_controller));
}

#[tokio::test]
async fn watched_configuration_change_bypasses_a_stale_retry_deadline() {
    let dir = tempdir().expect("create watched retry directory");
    let project_path = dir.path().join("watched-retry-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "watched-retry",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "watched-retry",
        "watched-retry.localhost",
        &["first", "second"],
    );

    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect_err("initial convergence records a retryable failure");
    assert_eq!(
        manager
            .availability
            .retry_deadline(instance_id)
            .expect("initial retry deadline"),
        clock.time() + Duration::from_secs(30)
    );

    write_availability_worker_config(
        &project_path,
        "watched-retry",
        "watched-retry.localhost",
        &["first", "second", "third"],
    );
    manager
        .reload_catalogued_instance(instance_id, project_path.clone())
        .await
        .expect("watched configuration change retries immediately");

    assert!(manager.project_runtime_is_ready(instance_id).await);
    assert_eq!(manager.availability.retry_deadline(instance_id), None);
    assert_eq!(
        AvailabilityStore::load(&availability_data_dir, instance_id)
            .await
            .expect("load watched retry availability")
            .snapshot()
            .await
            .expect("read watched retry availability")
            .last_convergence_error(),
        None
    );
}

#[tokio::test]
async fn later_ready_prior_runtime_does_not_hide_failed_configuration_projection() {
    let dir = tempdir().expect("create failed configuration directory");
    let project_path = dir.path().join("failed-configuration-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "failed-configuration",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load failed configuration availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable failed configuration Always On");

    let mut service =
        availability_test_service(instance_id, "failed-configuration", &project_path, false);
    service.sticky_port = Some(3000);
    service.health_status = HealthStatus::Starting;
    let controller = match &service.runtime_state {
        ServiceRuntime::Controller(controller) => controller.clone(),
        ServiceRuntime::None => panic!("failed configuration fixture has a controller"),
    };
    let requirement =
        ReadinessRequirement::for_service(&service.service_config, service.sticky_port)
            .expect("derive failed configuration readiness requirement");
    manager
        .services
        .lock()
        .await
        .insert_display("failed-configuration:web".to_owned(), service);

    manager
        .finish_availability_action_locked(
            &mut availability,
            instance_id,
            ConvergenceDecision::EnsureUp,
            AvailabilityActionFinalization {
                result: Err(anyhow::anyhow!("edited configuration is invalid")),
                attempted_runtime_identity: None,
                clear_on_success: true,
            },
            None,
        )
        .await
        .expect_err("record failed configuration convergence");

    assert!(
        manager
            .publish_successful_readiness_probe("web", instance_id, &controller, &requirement,)
            .await,
        "the prior runtime becomes healthy after the edited configuration fails"
    );

    let status = manager
        .project_status(&project_path)
        .await
        .expect("read failed configuration status")
        .availability
        .expect("failed configuration availability status");
    assert_eq!(status.state, ProjectLifecycleState::Failed);
    assert_eq!(
        status.last_error.as_deref(),
        Some("edited configuration is invalid")
    );
    assert_eq!(
        status.next_transition_at,
        Some(clock.time() + Duration::from_secs(30))
    );
    assert!(
        status
            .reasons
            .iter()
            .any(|reason| reason.code == "convergence_failed")
    );
}

#[tokio::test]
async fn moved_instance_config_reload_restarts_stale_path_runtime_by_identity() {
    let dir = tempdir().expect("create temporary directory");
    let old_path = dir.path().join("reload-old-location");
    let new_path = dir.path().join("reload-new-location");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &old_path, "move-reload").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    insert_test_service(
        &mut *manager.services.lock().await,
        "move-reload:web".to_owned(),
        availability_test_service(instance_id, "move-reload", &old_path, false),
    );

    std::fs::rename(&old_path, &new_path).expect("move reload project directory");
    write_availability_worker_config(&new_path, "move-reload", "move-reload.localhost", &["web"]);
    let canonical_new = std::fs::canonicalize(&new_path).expect("canonical moved reload path");
    {
        let mut registry = manager.publication.registry().lock().await;
        let record = registry
            .instances
            .get_mut(&instance_id)
            .expect("moved reload instance record");
        record.current_path = Some(canonical_new.clone());
        record.last_known_path = canonical_new.clone();
        record.presence = CatalogPresence::Active;
        registry
            .legacy_paths
            .insert(canonical_new.clone(), instance_id);
        registry
            .save()
            .await
            .expect("persist moved reload catalog fixture");
    }

    manager
        .apply_config_for_instance(canonical_new.clone(), None, false, Some(instance_id), false)
        .await
        .expect("reload moved project with a restart-required change");

    let services = manager.services.lock().await;
    let service = get_test_service(&services, "move-reload:web").expect("restarted moved service");
    assert_eq!(service.instance_id, instance_id);
    assert_eq!(service.path, canonical_new);
    assert!(matches!(
        service.runtime_state,
        ServiceRuntime::Controller(_)
    ));
}

#[tokio::test]
async fn availability_convergence_remove_moved_instance_preserves_reused_path_watcher() {
    let dir = tempdir().expect("create temporary directory");
    let reused_path = dir.path().join("shared-location");
    let moved_path = dir.path().join("moved-location");
    let (mut manager, moved_id, _availability_data_dir) =
        availability_manager(dir.path(), &reused_path, "moved-owner").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    insert_test_service(
        &mut *manager.services.lock().await,
        "moved-owner:web".to_owned(),
        availability_test_service(moved_id, "moved-owner", &reused_path, false),
    );

    std::fs::rename(&reused_path, &moved_path).expect("move first project");
    let canonical_moved = std::fs::canonicalize(&moved_path).expect("canonical moved path");
    std::fs::create_dir_all(&reused_path).expect("recreate reused path");
    write_availability_worker_config(
        &reused_path,
        "replacement",
        "replacement.localhost",
        &["web"],
    );
    let replacement_discovery = Registry::discover(
        std::fs::canonicalize(&reused_path).expect("canonical replacement path"),
    )
    .await
    .expect("discover replacement project");
    let replacement_id = {
        let mut registry = manager.publication.registry().lock().await;
        let moved = registry
            .instances
            .get_mut(&moved_id)
            .expect("moved owner record");
        moved.current_path = Some(canonical_moved.clone());
        moved.last_known_path = canonical_moved.clone();
        moved.presence = CatalogPresence::Active;
        registry
            .legacy_paths
            .retain(|_, candidate| *candidate != moved_id);
        registry
            .legacy_paths
            .insert(canonical_moved.clone(), moved_id);
        let replacement_id = registry
            .register_project(replacement_discovery, Some("replacement".to_owned()))
            .expect("register replacement project");
        registry
            .save()
            .await
            .expect("persist reused-path catalog fixture");
        replacement_id
    };
    assert_ne!(replacement_id, moved_id);
    manager.watch_config(reused_path.clone()).await;
    let canonical_reused = ProcessManager::canonicalize_path(&reused_path);
    assert!(manager.watch_cleanup.has_watcher(&canonical_reused).await);

    manager
        .remove_project(&moved_path)
        .await
        .expect("remove moved owner");
    assert!(manager.watch_cleanup.has_watcher(&canonical_reused).await);
    assert!(
        !manager
            .watch_cleanup
            .is_path_forgotten(&canonical_reused)
            .await
    );

    manager
        .reload_config(reused_path.clone())
        .await
        .expect("reload replacement project");
    assert!(
        manager
            .get_service_controller("replacement:web")
            .await
            .is_some()
    );
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .contains_key(&replacement_id)
    );
}

#[tokio::test]
async fn availability_convergence_removed_watcher_cannot_resurrect_project() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("forgotten-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "forgotten").await;
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "forgotten"
domain = "forgotten.localhost"

[services.web]
type = "worker"
command = "ignored"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write forgotten project config");
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load forgotten availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable forgotten Always On");
    manager
        .converge_project_availability(&project_path)
        .await
        .expect("start forgotten project");
    let canonical = ProcessManager::canonicalize_path(&project_path);
    assert!(manager.watch_cleanup.has_watcher(&canonical).await);

    manager
        .remove_project(&project_path)
        .await
        .expect("remove forgotten project");
    assert!(!manager.watch_cleanup.has_watcher(&canonical).await);

    manager
        .reload_config(project_path.clone())
        .await
        .expect("ignore queued reload after removal");
    assert!(manager.services.lock().await.is_empty());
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
            .domain_index()
            .snapshot()
            .resolve("forgotten.localhost")
            .is_none()
    );

    manager
        .start(project_path.clone(), None, false)
        .await
        .expect("explicit start re-registers forgotten path");
    let (replacement_id, _) = manager
        .availability_instance_for_path(&project_path)
        .await
        .expect("resolve replacement instance");
    assert_ne!(replacement_id, instance_id);
    assert!(manager.watch_cleanup.has_watcher(&canonical).await);
    assert!(
        manager
            .get_service_controller("forgotten:web")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn availability_convergence_reload_defers_until_cooldown_resume() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("cooldown-reload-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "cooldown-reload").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "cooldown-reload",
        "first.localhost",
        &["web"],
    );
    manager
        .project_set_always_on(&project_path, true)
        .await
        .expect("start cooldown reload project");
    let controller = manager
        .get_service_controller("cooldown-reload:web")
        .await
        .expect("initial cooldown runtime");
    manager
        .project_set_always_on(&project_path, false)
        .await
        .expect("enter cooldown");

    write_availability_worker_config(
        &project_path,
        "cooldown-reload",
        "second.localhost",
        &["web"],
    );
    manager
        .reload_config(project_path.clone())
        .await
        .expect("record running cooldown reload");

    assert!(Arc::ptr_eq(
        &controller,
        &manager
            .get_service_controller("cooldown-reload:web")
            .await
            .expect("cooldown keeps the original runtime")
    ));
    assert!(
        manager
            .resolve_service_by_domain("first.localhost")
            .await
            .is_some()
    );

    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("resume and apply pending reload");

    let reloaded = manager
        .get_service_controller("cooldown-reload:web")
        .await
        .expect("reloaded cooldown runtime");
    assert!(Arc::ptr_eq(&controller, &reloaded));
    assert!(
        manager
            .resolve_service_by_domain("first.localhost")
            .await
            .is_none()
    );
    assert!(
        manager
            .resolve_service_by_domain("second.localhost")
            .await
            .is_some()
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up cooldown runtime");
}

#[tokio::test]
async fn availability_convergence_reload_rechecks_authority_before_stopping_runtime() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("reload-authority-project");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "reload-authority").await;
    write_availability_worker_config(
        &project_path,
        "reload-authority",
        "reload-authority.localhost",
        &["web"],
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load reload authority state");
    availability
        .set_always_on(true)
        .await
        .expect("enable reload authority Always On");

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new(
            "blocking-status",
            RuntimeState {
                pid: Some(77),
                port: None,
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .with_read_state_gate(entered.clone(), release.clone()),
    ));
    let mut service =
        availability_test_service(instance_id, "reload-authority", &project_path, false);
    service.runtime_state = ServiceRuntime::Controller(controller.clone());
    manager
        .services
        .lock()
        .await
        .insert_display("reload-authority:web".to_owned(), service);

    let reload_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.reload_config(project_path).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
        .await
        .expect("reload observes existing runtime");
    availability
        .set_always_on(false)
        .await
        .expect("disable Always On before destructive reload boundary");
    release.notify_one();
    reload_task
        .await
        .expect("join reload task")
        .expect("defer reload during cooldown");

    let retained = manager
        .get_service_controller("reload-authority:web")
        .await
        .expect("retain original controller");
    assert!(Arc::ptr_eq(&retained, &controller));
    assert!(manager.watch_cleanup.has_pending_reload(instance_id).await);
}

#[tokio::test]
async fn availability_convergence_cooldown_reload_never_starts_stopped_runtime() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("stopped-cooldown-reload-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "stopped-cooldown-reload").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "stopped-cooldown-reload",
        "stopped-new.localhost",
        &["web"],
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load stopped cooldown availability");
    let manual = DemandKey::manual_cli();
    availability
        .ensure_demand(manual.clone())
        .await
        .expect("seed stopped cooldown demand");
    availability
        .release_demand(&manual)
        .await
        .expect("enter stopped cooldown");
    let stopped_controller: Arc<Mutex<dyn ServiceController>> =
        Arc::new(Mutex::new(MockController::new(
            "stopped-cooldown-reload:web",
            RuntimeState {
                pid: None,
                port: None,
                status: ServiceState::Stopped,
                health_status: HealthStatus::Unknown,
            },
        )));
    let mut service = test_service(
        test_config_with_domain("stopped-cooldown-reload", "stopped-old.localhost"),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(stopped_controller.clone()),
        std::fs::canonicalize(&project_path).expect("canonical stopped cooldown path"),
    );
    service.instance_id = instance_id;
    manager
        .services
        .lock()
        .await
        .insert_display("stopped-cooldown-reload:web".to_owned(), service);

    manager
        .reload_config(project_path.clone())
        .await
        .expect("defer stopped cooldown reload");

    let retained = manager
        .get_service_controller("stopped-cooldown-reload:web")
        .await
        .expect("retain stopped controller projection");
    assert!(Arc::ptr_eq(&stopped_controller, &retained));
    assert!(
        manager
            .resolve_service_by_domain("stopped-new.localhost")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn shutdown_gate_rejects_a_start_already_queued_on_runtime_projection() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("shutdown-gate-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "shutdown-gate").await;
    write_availability_worker_config(
        &project_path,
        "shutdown-gate",
        "shutdown-gate.localhost",
        &["web"],
    );
    let creates = Arc::new(AtomicUsize::new(0));
    manager
        .factories
        .insert(0, MockServiceFactory::counting_start(creates.clone()));

    let runtime_guard = manager.runtime_projection_lock.write().await;
    let (_, transition_lock) = manager.transition_lock_for_path(&project_path).await;
    let start_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.start(project_path, None, false).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            if transition_lock.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("start queues behind the runtime projection");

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
    .expect("shutdown publishes its start gate");
    drop(runtime_guard);

    let error = start_task
        .await
        .expect("join queued start")
        .expect_err("queued start is rejected after shutdown begins");
    assert!(error.downcast_ref::<DaemonShuttingDown>().is_some());
    shutdown_task
        .await
        .expect("join shutdown")
        .expect("finish shutdown");
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn shutdown_gate_rejects_a_stop_already_queued_on_runtime_projection() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("shutdown-stop-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "shutdown-stop").await;
    write_availability_worker_config(
        &project_path,
        "shutdown-stop",
        "shutdown-stop.localhost",
        &["web"],
    );
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(Arc::new(AtomicBool::new(true)), stop_count.clone()),
    );
    manager
        .start(project_path.clone(), None, false)
        .await
        .expect("start shutdown-stop project");
    let persisted_before = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load running state before shutdown");
    assert_eq!(persisted_before.services.len(), 1);
    assert_eq!(persisted_before.services[0].status, ServiceState::Running);

    let runtime_guard = manager.runtime_projection_lock.write().await;
    let (_, transition_lock) = manager.transition_lock_for_path(&project_path).await;
    let stop_task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.stop("shutdown-stop:web").await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if transition_lock.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stop queues behind the runtime projection");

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
    drop(runtime_guard);

    let error = stop_task
        .await
        .expect("join queued stop")
        .expect_err("queued stop is rejected after shutdown begins");
    assert!(error.downcast_ref::<DaemonShuttingDown>().is_some());
    shutdown_task
        .await
        .expect("join shutdown")
        .expect("finish shutdown");

    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    let persisted_after = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload state after shutdown");
    assert_eq!(persisted_after.services.len(), 1);
    assert_eq!(persisted_after.services[0].status, ServiceState::Running);
}

#[tokio::test]
async fn explicit_cli_start_persists_replaces_and_reuses_trusted_path_on_reload() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("trusted-path-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "trusted-path").await;
    write_availability_worker_config_without_path(
        &project_path,
        "trusted-path",
        "trusted-path.localhost",
        &["web"],
    );
    let creates = Arc::new(AtomicUsize::new(0));
    manager
        .factories
        .insert(0, MockServiceFactory::counting_start(creates.clone()));

    let first_path = "/Users/example/.proto/shims:/usr/bin".to_owned();
    manager
        .start_from_ipc(
            project_path.clone(),
            None,
            false,
            None,
            Some(std::process::id()),
            Some(first_path.clone()),
        )
        .await
        .expect("start with trusted CLI PATH");
    manager.watch_cleanup.clear_watchers().await;

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load trusted launch context");
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read trusted launch context")
            .trusted_launch_path(),
        Some(first_path.as_str())
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("trusted-path:web")
            .and_then(|service| service.resolved_env.get("PATH"))
            .map(String::as_str),
        Some(first_path.as_str())
    );

    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "trusted-path"
domain = "trusted-path.localhost"

[services.web]
type = "worker"
command = "changed-by-reload"

[services.web.env]
TOKEN = "reloaded"
"#,
    )
    .expect("change worker config");
    manager
        .reload_config(project_path.clone())
        .await
        .expect("reload with persisted launch context");
    {
        let services = manager.services.lock().await;
        let reloaded = services
            .get_display("trusted-path:web")
            .expect("reloaded trusted-path service");
        assert_eq!(
            reloaded.resolved_env.get("PATH").map(String::as_str),
            Some(first_path.as_str())
        );
        assert_eq!(
            reloaded.resolved_env.get("TOKEN").map(String::as_str),
            Some("reloaded")
        );
    }

    let replacement_path = "/Users/example/.cargo/bin:/usr/bin".to_owned();
    manager
        .start_from_ipc(
            project_path,
            None,
            false,
            None,
            Some(std::process::id()),
            Some(replacement_path.clone()),
        )
        .await
        .expect("replace trusted CLI PATH");
    assert_eq!(creates.load(Ordering::SeqCst), 3);
    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("read replaced launch context")
            .trusted_launch_path(),
        Some(replacement_path.as_str())
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("trusted-path:web")
            .and_then(|service| service.resolved_env.get("PATH"))
            .map(String::as_str),
        Some(replacement_path.as_str())
    );
}

#[test]
fn explicit_project_domains_remain_strict_and_service_labels_are_generated() {
    let invalid_project_domain = config_with_services(
        ProjectConfig {
            name: "project".to_owned(),
            domain: Some("My_Project.localhost".to_owned()),
            ..Default::default()
        },
        &["web"],
    );
    assert!(
        ProcessManager::build_domain_claims(test_instance_id(), &invalid_project_domain, None,)
            .expect_err("explicit project domains are not rewritten")
            .to_string()
            .contains("invalid exact base domain")
    );

    let generated_service_domain = config_with_services(
        ProjectConfig {
            name: "project".to_owned(),
            domain: None,
            ..Default::default()
        },
        &["web", "api_v2"],
    );
    assert_eq!(
        claim_domains(&generated_service_domain).get("project:api_v2"),
        Some(&"api-v2.project.localhost".to_owned())
    );
}

#[test]
fn colliding_generated_service_labels_are_rejected_atomically() {
    let config = config_with_services(
        ProjectConfig {
            name: "project".to_owned(),
            domain: None,
            ..Default::default()
        },
        &["web", "my_api", "my-api"],
    );
    let claims = ProcessManager::build_domain_claims(test_instance_id(), &config, None)
        .expect("generated labels are individually valid");

    let error = locald_core::DomainIndex::default()
        .replacing_instance(test_instance_id(), claims)
        .expect_err("colliding generated labels must fail as one claim set");

    assert!(error.to_string().contains("my-api.project.localhost"));
}

#[tokio::test]
async fn registry_clean_preserves_watcher_for_reused_worktree_path() {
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
        "[project]\nname = \"reused\"\ndomain = \"reused.localhost\"\n",
    )
    .expect("write config fixture");
    git(&repository, &["add", "README.md", "locald.toml"]);
    git(&repository, &["commit", "-m", "initial"]);

    let reused_path = dir.path().join("reused-worktree");
    let reused_arg = reused_path.to_str().expect("UTF-8 worktree path");
    git(&repository, &["worktree", "add", "-b", "first", reused_arg]);
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let first_id = catalog
        .register_project(
            Registry::discover(
                std::fs::canonicalize(&reused_path).expect("canonical first worktree"),
            )
            .await
            .expect("discover first worktree"),
            Some("first".to_owned()),
        )
        .expect("register first worktree");
    git(&repository, &["worktree", "remove", reused_arg]);
    git(&repository, &["worktree", "prune"]);
    git(
        &repository,
        &["worktree", "add", "-b", "second", reused_arg],
    );
    let second_id = catalog
        .register_project(
            Registry::discover(
                std::fs::canonicalize(&reused_path).expect("canonical second worktree"),
            )
            .await
            .expect("discover second worktree"),
            Some("second".to_owned()),
        )
        .expect("register second worktree");
    assert_ne!(first_id, second_id);
    catalog.save().await.expect("persist reused catalog");

    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager.watch_config(reused_path.clone()).await;
    let canonical_reused = ProcessManager::canonicalize_path(&reused_path);

    assert_eq!(
        manager.registry_clean().await.expect("clean old worktree"),
        1
    );
    assert!(manager.watch_cleanup.has_watcher(&canonical_reused).await);
    assert!(
        !manager
            .watch_cleanup
            .is_path_forgotten(&canonical_reused)
            .await
    );
    let registry = manager.publication.registry().lock().await;
    assert!(!registry.instances.contains_key(&first_id));
    assert!(registry.instances.contains_key(&second_id));
}

#[tokio::test]
async fn registry_clean_then_explicit_start_reactivates_replacement_watcher() {
    let dir = tempdir().expect("create temporary directory");
    let repository = dir.path().join("clean-start-repository");
    std::fs::create_dir(&repository).expect("create clean/start repository");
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
name = "clean-start"
domain = "clean-start.localhost"

[services.web]
type = "worker"
command = "unused-by-test-factory"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write clean/start config");
    git(&repository, &["add", "README.md", "locald.toml"]);
    git(&repository, &["commit", "-m", "initial"]);

    let reused_path = dir.path().join("clean-start-worktree");
    let reused_arg = reused_path.to_str().expect("UTF-8 reused path");
    git(&repository, &["worktree", "add", "-b", "first", reused_arg]);
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let removed_id = catalog
        .register_project(
            Registry::discover(
                std::fs::canonicalize(&reused_path).expect("canonical first clean worktree"),
            )
            .await
            .expect("discover first clean worktree"),
            Some("clean-start".to_owned()),
        )
        .expect("register first clean worktree");
    catalog.save().await.expect("persist clean/start catalog");
    git(&repository, &["worktree", "remove", reused_arg]);
    git(&repository, &["worktree", "prune"]);
    git(
        &repository,
        &["worktree", "add", "-b", "second", reused_arg],
    );

    let mut manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(catalog)),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
    )
    .expect("create clean/start process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let canonical_reused = ProcessManager::canonicalize_path(&reused_path);
    let (_, transition_lock) = manager.transition_lock_for_path(&reused_path).await;
    let runtime_guard = manager.runtime_projection_lock.write().await;
    let clean_task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.registry_clean().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if transition_lock.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("clean acquires the project transition before start");

    let start_task = tokio::spawn({
        let manager = manager.clone();
        let reused_path = reused_path.clone();
        async move { manager.start(reused_path, None, false).await }
    });
    tokio::task::yield_now().await;
    assert!(!start_task.is_finished());
    drop(runtime_guard);

    assert_eq!(
        clean_task
            .await
            .expect("join clean task")
            .expect("clean stale worktree"),
        1
    );
    start_task
        .await
        .expect("join explicit start")
        .expect("start replacement worktree");

    let (replacement_id, _) = manager
        .availability_instance_for_path(&reused_path)
        .await
        .expect("resolve registered replacement");
    assert_ne!(replacement_id, removed_id);
    assert!(manager.watch_cleanup.has_watcher(&canonical_reused).await);
    assert!(
        !manager
            .watch_cleanup
            .is_path_forgotten(&canonical_reused)
            .await
    );
    assert!(
        manager
            .get_service_controller("clean-start:web")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn metadata_only_reload_reuses_runtime_and_updates_exact_projections() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("reload-project");
    std::fs::create_dir(&project_path).expect("create project directory");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::with_path(
        dir.path().join("catalog.json"),
    )));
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
    let host_sync_calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(host_sync_calls.clone()));
    let write_config = |domain: &str| {
        std::fs::write(
            project_path.join("locald.toml"),
            format!(
                r#"
[project]
name = "reload"
domain = "{domain}"

[services.web]
type = "worker"
command = "sleep 30"
open_path = "/{domain}.html"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
            ),
        )
        .expect("write project config");
    };

    write_config("first.localhost");
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("start first domain");
    let first_controller = manager
        .get_service_controller("reload:web")
        .await
        .expect("first controller");

    write_config("second.localhost");
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("reload second domain");
    let second_controller = manager
        .get_service_controller("reload:web")
        .await
        .expect("second controller");

    assert!(Arc::ptr_eq(&first_controller, &second_controller));
    let reloaded_config = manager
        .services
        .lock()
        .await
        .values()
        .next()
        .expect("reloaded service")
        .service_config
        .clone();
    assert_eq!(
        reloaded_config
            .open_url("https://second.localhost")
            .as_deref(),
        Some("https://second.localhost/second.localhost.html")
    );
    assert!(
        manager
            .resolve_service_by_domain("first.localhost")
            .await
            .is_none()
    );
    assert_eq!(
        manager.list().await[0].domain.as_deref(),
        Some("second.localhost")
    );
    assert_eq!(
        manager
            .inspect("reload:web")
            .await
            .expect("inspect reloaded service")["domain"],
        "second.localhost"
    );
    assert!(
        registry
            .lock()
            .await
            .domain_index()
            .resolve("second.localhost")
            .is_some()
    );
    assert_eq!(
        host_sync_calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[
            expected_hosts(&["first.localhost"]),
            expected_hosts(&["second.localhost"]),
        ]
    );

    manager
        .stop_project(&project_path)
        .await
        .expect("stop reloaded project");
}

#[tokio::test]
async fn invalid_reload_preserves_previous_domain_and_runtime() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("reload-project");
    std::fs::create_dir(&project_path).expect("create project directory");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::with_path(
        dir.path().join("catalog.json"),
    )));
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
    let host_sync_calls = Arc::new(StdMutex::new(Vec::new()));
    manager.set_host_syncer(MockHostSetWriter::recording(host_sync_calls.clone()));

    std::fs::write(
        project_path.join("locald.toml"),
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
    .expect("write initial config");
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("start initial config");
    let catalog_before =
        std::fs::read(dir.path().join("catalog.json")).expect("read initial catalog");
    let first_controller = manager
        .get_service_controller("reload:web")
        .await
        .expect("initial controller");

    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "reload"
domain = "second.localhost"

[services.web]
type = "worker"
command = "sleep 30"

[services.web.env]
BROKEN_URL = "${services.missing.url}"
"#,
    )
    .expect("write invalid reload");
    let error = manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect_err("invalid reload must fail before publication");

    assert!(format!("{error:#}").contains("unknown service `missing`"));
    assert!(Arc::ptr_eq(
        &first_controller,
        &manager
            .get_service_controller("reload:web")
            .await
            .expect("initial controller remains")
    ));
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
    assert!(
        registry
            .lock()
            .await
            .domain_index()
            .resolve("first.localhost")
            .is_some()
    );
    assert_eq!(
        std::fs::read(dir.path().join("catalog.json")).expect("read catalog after rejected reload"),
        catalog_before
    );
    assert_eq!(
        host_sync_calls
            .lock()
            .expect("recording host sync mutex poisoned")
            .as_slice(),
        &[expected_hosts(&["first.localhost"])]
    );

    manager
        .stop_project(&project_path)
        .await
        .expect("stop initial project");
}

#[test]
fn generated_source_paths_participate_in_config_reload_filtering() {
    let root = tempdir().expect("create watcher path directory");
    let project_path =
        std::fs::canonicalize(root.path()).expect("canonicalize watcher path directory");
    let source = project_path.join("chat/nested/microfrontends.jsonc");
    let unrelated = project_path.join("chat/README.md");
    let projection = project_path.join("chat/.microfrontends.locald.json");
    let generated_sources = HashSet::from([source.clone()]);
    let generated_projections = HashSet::from([projection.clone()]);

    assert!(config_reload_event_is_relevant(
        std::slice::from_ref(&source),
        &generated_sources,
    ));
    assert!(config_reload_event_is_relevant(
        &[project_path.join("chat")],
        &generated_sources,
    ));
    assert!(config_reload_event_is_relevant(
        &[project_path.join("chat/nested")],
        &generated_sources,
    ));
    assert!(!config_reload_event_is_relevant(
        &[unrelated],
        &generated_sources,
    ));
    assert!(
        projection_reconciliation_event_is_relevant(
            std::slice::from_ref(&projection),
            &generated_projections,
        ),
        "a derived project projection triggers integrity reconciliation"
    );
    assert!(
        !config_reload_event_is_relevant(std::slice::from_ref(&projection), &generated_sources,),
        "projection events do not feed back into ordinary config reloads"
    );
    assert!(config_reload_event_is_relevant(
        &[project_path.join("locald.toml")],
        &HashSet::new(),
    ));

    let nested = project_path.join("chat/nested");
    std::fs::create_dir_all(&nested).expect("create generated-source ancestors");
    assert_eq!(
        generated_source_watch_candidates(&project_path, &source),
        vec![nested.clone(), project_path.join("chat")]
    );
    std::fs::remove_dir(&nested).expect("remove deepest generated-source ancestor");
    assert_eq!(
        generated_source_watch_candidates(&project_path, &source),
        vec![project_path.join("chat")],
        "a failed or vanished deepest watch can fall back to its parent"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let config = project_path.join("config");
        let shared = project_path.join("shared");
        let shared_nested = shared.join("nested");
        std::fs::create_dir(&config).expect("create symlink parent");
        std::fs::create_dir_all(&shared_nested).expect("create symlink target");
        std::fs::write(shared_nested.join("runtime.json"), "{}")
            .expect("write symlinked generated source");
        symlink("../shared", config.join("link")).expect("link generated-source ancestor");

        let configured_source = config.join("link/nested/runtime.json");
        assert_eq!(
            generated_source_watch_candidates(&project_path, &configured_source),
            vec![config.clone()],
            "the lexical parent remains watched so replacing the symlink is observable"
        );

        let canonical_source =
            std::fs::canonicalize(&configured_source).expect("canonicalize symlinked source");
        assert_eq!(
            generated_source_watch_candidates(&project_path, &canonical_source),
            vec![shared_nested, shared],
            "the current in-project symlink target remains watched independently"
        );
    }

    assert_eq!(
        collect_invalidated_generated_watch_paths(&[project_path.join("chat")], &generated_sources),
        HashSet::from([project_path.join("chat")]),
        "removing a watched source ancestor invalidates its inode-backed watch"
    );
    assert!(
        collect_invalidated_generated_watch_paths(
            &[project_path.join("unrelated")],
            &generated_sources
        )
        .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn generated_projection_watch_paths_normalize_missing_suffixes_within_project() {
    use std::os::unix::fs::symlink;

    let root = tempdir().expect("create projection watch path fixture");
    let project_path = root.path().join("project");
    std::fs::create_dir_all(project_path.join("real"))
        .expect("create existing projection ancestor");
    let project_path = std::fs::canonicalize(project_path).expect("canonical project");
    symlink("real", project_path.join("alias")).expect("link in-project ancestor");
    let paths =
        generated_projection_watch_paths(&project_path, "alias/missing/nested/runtime.locald.json");
    assert_eq!(
        paths,
        HashSet::from([
            project_path.join("alias/missing/nested/runtime.locald.json"),
            project_path.join("real/missing/nested/runtime.locald.json"),
        ]),
        "canonical ancestor spelling survives multiple absent path components"
    );
    assert_eq!(
        generated_source_watch_candidates(
            &project_path,
            &project_path.join("real/missing/nested/runtime.locald.json"),
        ),
        vec![project_path.join("real")],
        "the existing canonical directory can be watched before materialization"
    );

    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).expect("create outside directory");
    symlink(&outside, project_path.join("escape")).expect("link outside ancestor");
    assert_eq!(
        generated_projection_watch_paths(&project_path, "escape/missing/runtime.json"),
        HashSet::from([project_path.join("escape/missing/runtime.json")]),
        "pending lexical repairs remain observable without watching outside the project"
    );
}

#[test]
fn generated_projection_watch_paths_preserve_case_sensitive_distinct_paths() {
    let root = tempdir().expect("create case-sensitive projection watch fixture");
    let project_path = std::fs::canonicalize(root.path()).expect("canonical project");
    std::fs::create_dir(project_path.join("Chat")).expect("create mixed-case directory");
    if project_path.join("chat").exists() {
        return;
    }
    std::fs::create_dir(project_path.join("chat")).expect("create distinct directory");
    let upper = generated_projection_watch_paths(&project_path, "Chat/runtime.json");
    let lower = generated_projection_watch_paths(&project_path, "chat/runtime.json");
    assert_eq!(
        upper,
        HashSet::from([project_path.join("Chat/runtime.json")])
    );
    assert_eq!(
        lower,
        HashSet::from([project_path.join("chat/runtime.json")])
    );
    assert!(upper.is_disjoint(&lower));
}

#[test]
fn generated_source_recheck_coalesces_when_the_reload_queue_is_full() {
    let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel(1);

    assert!(enqueue_config_reload(&reload_tx).expect("queue first reload"));
    assert!(
        !enqueue_config_reload(&reload_tx).expect("coalesce full reload queue"),
        "a full queue already carries the level-triggered reload request"
    );
    assert!(
        reload_rx.try_recv().is_ok(),
        "the previously queued reload remains available to the debouncer"
    );

    drop(reload_rx);
    assert!(matches!(
        enqueue_config_reload(&reload_tx),
        Err(tokio::sync::mpsc::error::TrySendError::Closed(()))
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn generated_source_watches_keep_the_parent_of_a_symlinked_ancestor() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().expect("create symlinked-source watcher directory");
    let project_path = dir.path().join("project");
    let config_directory = project_path.join("config");
    let shared_directory = project_path.join("shared");
    let shared_nested = shared_directory.join("nested");
    std::fs::create_dir_all(&config_directory).expect("create lexical source parent");
    std::fs::create_dir_all(&shared_nested).expect("create source target directory");
    std::fs::write(shared_nested.join("runtime.json"), "{}")
        .expect("write symlinked generated source");
    symlink("../shared", config_directory.join("link")).expect("link generated-source ancestor");
    let project_path = std::fs::canonicalize(project_path).expect("canonicalize project");

    let manager = readiness_test_manager(dir.path());
    manager.watch_config(project_path.clone()).await;
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "symlinked-generated-source-watcher"

[services.worker]
type = "worker"
command = "unused"

[services.worker.generated.runtime]
source = "config/link/nested/runtime.json"
"#,
    )
    .expect("parse symlinked generated-source config");

    manager
        .update_generated_source_watches(test_instance_id(), &project_path, &config)
        .await;

    manager
        .watch_cleanup
        .with_watcher_for_test(&project_path, |watcher| {
            assert_eq!(
                watcher.generated_directories,
                HashSet::from([
                    project_path.join("config"),
                    std::fs::canonicalize(shared_nested).expect("canonical source target"),
                ]),
                "locald watches both the mutable lexical link parent and its current target"
            );
        })
        .await
        .expect("project watcher exists");
}

#[tokio::test]
async fn generated_source_watches_follow_newly_created_ancestor_directories() {
    let dir = tempdir().expect("create generated-source watcher directory");
    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).expect("create project directory");
    let project_path = std::fs::canonicalize(project_path).expect("canonicalize project");
    let manager = readiness_test_manager(dir.path());
    manager.watch_config(project_path.clone()).await;

    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "generated-source-watcher"

[services.worker]
type = "worker"
command = "unused"

[services.worker.generated.runtime]
source = "config/nested/runtime.json"
"#,
    )
    .expect("parse generated-source watcher config");
    let source = project_path.join("config/nested/runtime.json");
    manager
        .update_generated_source_watches(test_instance_id(), &project_path, &config)
        .await;
    manager
        .watch_cleanup
        .with_watcher_for_test(&project_path, |watcher| {
            assert!(
                watcher
                    .generated_sources
                    .lock()
                    .expect("read generated sources")
                    .contains(&source)
            );
            assert!(
                watcher.generated_directories.is_empty(),
                "the project-root watcher covers a wholly missing source hierarchy"
            );
        })
        .await
        .expect("project watcher exists");

    let config_directory = project_path.join("config");
    std::fs::create_dir(&config_directory).expect("create first source ancestor");
    manager
        .update_generated_source_watches(test_instance_id(), &project_path, &config)
        .await;
    manager
        .watch_cleanup
        .with_watcher_for_test(&project_path, |watcher| {
            assert_eq!(
                watcher.generated_directories,
                HashSet::from([config_directory.clone()])
            );
        })
        .await
        .expect("project watcher exists");

    let nested_directory = config_directory.join("nested");
    std::fs::create_dir(&nested_directory).expect("create final source ancestor");
    manager
        .update_generated_source_watches(test_instance_id(), &project_path, &config)
        .await;
    manager
        .watch_cleanup
        .with_watcher_for_test(&project_path, |watcher| {
            assert_eq!(
                watcher.generated_directories,
                HashSet::from([nested_directory.clone()])
            );
            watcher
                .invalidated_generated_watch_paths
                .lock()
                .expect("record replaced generated directory")
                .insert(nested_directory.clone());
        })
        .await
        .expect("project watcher exists");
    manager
        .update_generated_source_watches(test_instance_id(), &project_path, &config)
        .await;
    manager
        .watch_cleanup
        .with_watcher_for_test(&project_path, |watcher| {
            assert_eq!(
                watcher.generated_directories,
                HashSet::from([nested_directory]),
                "an invalidated path is unregistered and watched again"
            );
            assert!(
                watcher
                    .invalidated_generated_watch_paths
                    .lock()
                    .expect("read invalidated generated watches")
                    .is_empty()
            );
        })
        .await
        .expect("project watcher exists");

    manager
        .update_generated_source_watches(
            test_instance_id(),
            &project_path,
            &LocaldConfig::default(),
        )
        .await;
    manager
        .watch_cleanup
        .with_watcher_for_test(&project_path, |watcher| {
            assert!(watcher.generated_directories.is_empty());
            assert!(
                watcher
                    .generated_sources
                    .lock()
                    .expect("read generated sources")
                    .is_empty()
            );
        })
        .await
        .expect("project watcher exists");
}

#[tokio::test]
async fn explicit_start_recovers_restored_projection_before_preflight_without_sweeping_other_instances()
 {
    let dir = tempdir().expect("create explicit projection recovery root");
    let project_path = dir.path().join("project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "explicit-recovery").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load availability");
    availability
        .set_always_on(true)
        .await
        .expect("set desired-up policy");
    std::fs::write(project_path.join("source.json"), "{}").expect("write source");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "explicit-recovery"
[services.worker]
type = "worker"
command = "unused"
[services.worker.env]
PATH = "/usr/bin:/bin"
[services.worker.generated.runtime]
source = "source.json"
project_path = "runtime.locald.json"
"#,
    )
    .expect("write config");
    let creates = Arc::new(AtomicUsize::new(0));
    manager
        .factories
        .insert(0, MockServiceFactory::counting_start(creates.clone()));
    manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect("initial start");
    let canonical_project = ProcessManager::canonicalize_path(&project_path);
    manager
        .watch_cleanup
        .remove_watcher_for_test(&canonical_project)
        .await;
    let target = project_path.join("runtime.locald.json");
    let owned = std::fs::read(&target).expect("read owned projection");
    std::fs::write(&target, b"user modification").expect("modify projection");
    let key = ServiceKey::new(instance_id, "worker");
    manager
        .stop("explicit-recovery:worker")
        .await
        .expect("stop retains modified projection");
    assert!(
        manager.services.lock().await[&key]
            .generated_files
            .is_none()
    );
    manager
        .start_instance_service(instance_id, "worker")
        .await
        .expect_err("unrestored target remains protected");
    assert_eq!(
        std::fs::read(&target).expect("preserved modified file"),
        b"user modification"
    );
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    // Restoration occurs with no watcher installed; the explicit start
    // must recover synchronously instead of depending on a debounced event.
    manager
        .watch_cleanup
        .remove_watcher_for_test(&canonical_project)
        .await;
    std::fs::write(&target, &owned).expect("restore recorded bytes");

    let other_root = dir.path().join("other-project");
    std::fs::create_dir(&other_root).expect("create unrelated project");
    std::fs::write(other_root.join("source.json"), "{}").expect("write unrelated source");
    let other_key = ServiceKey::new(test_instance_id(), "worker");
    assert_ne!(other_key.instance(), instance_id);
    let other_config = manager.services.lock().await[&key].service_config.clone();
    let other_generated = crate::generated_files::materialize(
        manager.availability.data_dir(),
        &other_root,
        &other_key,
        &other_config,
        &ServiceRuntimeBindings::new(None, BTreeMap::new()),
    )
    .await
    .expect("materialize unrelated projection")
    .expect("unrelated generated set");
    let other_target = other_root.join("runtime.locald.json");
    let other_owned = std::fs::read(&other_target).expect("read unrelated owned bytes");
    std::fs::write(&other_target, b"other modification").expect("modify unrelated projection");
    manager
        .cleanup_generated_files_or_defer(&other_key, &other_generated)
        .await
        .expect_err("retain unrelated cleanup");
    std::fs::write(&other_target, &other_owned).expect("restore unrelated bytes");

    tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        manager.start_instance_service(instance_id, "worker"),
    )
    .await
    .expect("explicit recovery completes")
    .expect("restored projection permits synchronous start");
    assert_eq!(creates.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read(&target).expect("new active projection"),
        owned
    );
    assert_eq!(
        std::fs::read(&other_target).expect("unrelated projection remains untouched"),
        other_owned
    );
    {
        let pending = manager.watch_cleanup.deferred_cleanups_snapshot().await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].instance_id, Some(other_key.instance()));
    }
    assert!(
        !manager.services.lock().await[&key]
            .warnings
            .iter()
            .any(|warning| warning == GENERATED_FILE_CLEANUP_WARNING)
    );
    manager
        .retry_deferred_generated_file_cleanups_for_instance(other_key.instance())
        .await;
    manager
        .stop("explicit-recovery:worker")
        .await
        .expect("stop fixture service");
}

#[tokio::test]
async fn generated_cleanup_failure_does_not_prevent_stop_and_retries() {
    let dir = tempdir().expect("create generated-file lifecycle directory");
    let project_path = dir.path().join("generated-file-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "generated-file-project").await;
    std::fs::create_dir(project_path.join("config"))
        .expect("create generated-file source directory");
    std::fs::write(
        project_path.join("config/runtime.jsonc"),
        r#"{
            // locald replaces this with the reserved listener
            "listener": 3001,
        }"#,
    )
    .expect("write generated-file source");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "generated-file-project"
domain = "generated-file-project.localhost"

[services."api.worker"]
type = "worker"
command = "unused-by-test-factory"
listeners = ["events"]

[services."api.worker".generated.runtime]
source = "config/runtime.jsonc"
project_path = "config/runtime.locald.json"

[services."api.worker".generated.runtime.replace]
"/listener" = "${services.api.worker.listeners.events.port}"

[services."api.worker".env]
PATH = "/usr/bin:/bin"
RUNTIME_CONFIG = "${services.api.worker.generated.runtime.path}"
"#,
    )
    .expect("write generated-file project config");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load generated-file availability");
    availability
        .set_always_on(true)
        .await
        .expect("seed generated-file policy");

    let captured_env = Arc::new(StdMutex::new(None));
    let captured_bindings = Arc::new(StdMutex::new(None));
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::capturing_context(
            captured_env.clone(),
            captured_bindings.clone(),
            stop_count.clone(),
            false,
        ),
    );

    manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect("converge generated-file project");

    let canonical_project =
        std::fs::canonicalize(&project_path).expect("canonical generated-file project");
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(
                watcher
                    .generated_sources
                    .lock()
                    .expect("read generated source watches")
                    .contains(&canonical_project.join("config/runtime.jsonc"))
            );
            assert!(
                watcher
                    .generated_projections
                    .lock()
                    .expect("read generated projection watches")
                    .contains(&canonical_project.join("config/runtime.locald.json"))
            );
            assert!(
                watcher
                    .generated_directories
                    .contains(&canonical_project.join("config"))
            );
        })
        .await
        .expect("project watcher exists");

    let env = captured_env
        .lock()
        .expect("read captured environment")
        .clone()
        .expect("factory received environment");
    let bindings = captured_bindings
        .lock()
        .expect("read captured bindings")
        .clone()
        .expect("factory received bindings");
    let generated_path = PathBuf::from(&env["RUNTIME_CONFIG"]);
    assert!(
        generated_path.starts_with(
            availability_data_dir
                .join("instances")
                .join(instance_id.to_string())
                .join("generated")
        )
    );
    let generated: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&generated_path).expect("read generated runtime file"),
    )
    .expect("generated output is JSON");
    assert_eq!(
        generated.pointer("/listener"),
        Some(&serde_json::Value::from(
            bindings.listener_port("events").expect("events listener")
        ))
    );
    let project_projection = project_path.join("config/runtime.locald.json");
    assert_eq!(
        std::fs::read_to_string(&project_projection).expect("read generated project projection"),
        std::fs::read_to_string(&generated_path).expect("read private generated file")
    );

    let key = ServiceKey::new(instance_id, "api.worker");
    let projection_before_stop = manager
        .services
        .lock()
        .await
        .get(&key)
        .expect("generated-file service remains loaded")
        .projection_generation;
    let mut events = manager.event_sender.subscribe();
    let generation_dir = generated_path
        .parent()
        .expect("generated file belongs to a generation directory")
        .to_path_buf();
    tokio::fs::remove_dir_all(&generation_dir)
        .await
        .expect("remove generated directory");
    tokio::fs::write(&generation_dir, "blocks remove_dir_all")
        .await
        .expect("replace generation directory with a regular file");

    manager
        .stop("generated-file-project:api.worker")
        .await
        .expect("cleanup failure does not prevent the selected service from stopping");
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(!generated_path.exists());
    assert!(
        !project_projection.exists(),
        "normal stop removes the still-owned project projection even when private-directory cleanup is deferred"
    );
    {
        let services = manager.services.lock().await;
        let service = services.get(&key).expect("stopped service remains loaded");
        assert!(matches!(&service.runtime_state, ServiceRuntime::None));
        assert_eq!(service.health_status, HealthStatus::Unknown);
        assert!(service.projection_generation > projection_before_stop);
        assert!(
            service.generated_files.is_none(),
            "cleanup ownership transfers out of the stopped projection"
        );
        assert_eq!(
            service.warnings,
            vec![GENERATED_FILE_CLEANUP_WARNING],
            "stopped status reports retained cleanup ownership"
        );
    }
    assert_eq!(
        manager.watch_cleanup.deferred_cleanups_len().await,
        1,
        "failed cleanup remains independently owned for retry"
    );
    assert!(
        manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .contains(&key),
        "cleanup failure must not bypass selected-service stop intent"
    );
    manager.converge_all_project_availability().await;
    assert_eq!(
        stop_count.load(Ordering::SeqCst),
        1,
        "availability convergence respects the finalized service stop"
    );
    assert_eq!(
        manager.watch_cleanup.deferred_cleanups_len().await,
        1,
        "failed background retry remains queued"
    );

    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load stopped generated-file projection");
    let persisted_service = persisted
        .services
        .iter()
        .find(|service| service.name == "generated-file-project:api.worker")
        .expect("stopped generated-file service is persisted");
    assert_eq!(persisted_service.status, ServiceState::Stopped);
    assert_eq!(persisted_service.health_status, HealthStatus::Unknown);
    let event = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, events.recv())
        .await
        .expect("stopped generated-file projection is broadcast")
        .expect("generated-file service event channel remains open");
    let status = match event {
        Event::ServiceUpdate(status) => Some(status),
        _ => None,
    }
    .expect("generated-file stop broadcasts a service update");
    assert_eq!(status.name, "generated-file-project:api.worker");
    assert_eq!(status.status, ServiceState::Stopped);
    assert_eq!(status.health_status, HealthStatus::Unknown);
    assert_eq!(
        status.warnings,
        vec![GENERATED_FILE_CLEANUP_WARNING],
        "the stopped-service event reports deferred generated-file cleanup"
    );

    manager
        .watch_cleanup
        .remove_watcher_for_test(&canonical_project)
        .await;
    tokio::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "generated-file-project"
domain = "generated-file-project.localhost"

[services.keeper]
type = "worker"
command = "unused-by-test-factory"

[services.keeper.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .await
    .expect("remove the stopped service from configuration");
    manager
        .reload_catalogued_instance(instance_id, project_path.clone())
        .await
        .expect("publish service removal while cleanup remains blocked");
    assert!(
        !manager.services.lock().await.contains_key(&key),
        "service removal drops the projection without dropping cleanup ownership"
    );
    assert_eq!(manager.watch_cleanup.deferred_cleanups_len().await, 1);

    tokio::fs::remove_file(&generation_dir)
        .await
        .expect("remove cleanup blocker");
    manager.converge_all_project_availability().await;
    assert!(
        manager.watch_cleanup.deferred_cleanups_is_empty().await,
        "background convergence retries cleanup after the service record is gone"
    );
    assert_eq!(
        stop_count.load(Ordering::SeqCst),
        1,
        "cleanup retry does not stop an already stopped controller"
    );
}

#[tokio::test]
async fn generated_file_is_removed_when_service_preparation_fails() {
    let dir = tempdir().expect("create generated-file failure directory");
    let project_path = dir.path().join("generated-file-failure");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "generated-file-failure").await;
    std::fs::create_dir(project_path.join("config"))
        .expect("create nested generated-file source directory");
    std::fs::write(
        project_path.join("config/runtime.json"),
        r#"{"listener":3001}"#,
    )
    .expect("write generated-file source");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "generated-file-failure"

[services.worker]
type = "worker"
command = "unused-by-test-factory"
listeners = ["events"]

[services.worker.generated.runtime]
source = "config/runtime.json"
project_path = "config/runtime.locald.json"

[services.worker.generated.runtime.replace]
"/listener" = "${services.worker.listeners.events.port}"

[services.worker.env]
PATH = "/usr/bin:/bin"
RUNTIME_CONFIG = "${services.worker.generated.runtime.path}"
"#,
    )
    .expect("write generated-file project config");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load generated-file availability");
    availability
        .set_always_on(true)
        .await
        .expect("seed generated-file policy");

    let captured_env = Arc::new(StdMutex::new(None));
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::capturing_context(
            captured_env.clone(),
            Arc::new(StdMutex::new(None)),
            stop_count.clone(),
            true,
        ),
    );

    let error = manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect_err("preparation failure must fail convergence");
    assert!(format!("{error:#}").contains("Failed to prepare service"));
    let generated_path = PathBuf::from(
        &captured_env
            .lock()
            .expect("read captured environment")
            .as_ref()
            .expect("factory received environment")["RUNTIME_CONFIG"],
    );
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        !generated_path.exists(),
        "preparation rollback must remove the unpublished runtime file"
    );
    assert!(
        !project_path.join("config/runtime.locald.json").exists(),
        "preparation rollback must remove the project projection"
    );
    let canonical_project =
        std::fs::canonicalize(&project_path).expect("canonical generated-file project");
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(
                watcher
                    .generated_sources
                    .lock()
                    .expect("read generated source watches")
                    .contains(&canonical_project.join("config/runtime.json"))
            );
            assert!(
                watcher
                    .generated_directories
                    .contains(&canonical_project.join("config"))
            );
        })
        .await
        .expect("project watcher survives failed preparation");
}

#[tokio::test]
async fn foreign_projection_target_is_rejected_before_any_service_process_starts() {
    let dir = tempdir().expect("create projection preflight directory");
    let project_path = dir.path().join("projection-preflight");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "projection-preflight").await;
    std::fs::create_dir(project_path.join("config")).expect("create config directory");
    std::fs::write(project_path.join("config/first.json"), r#"{"port":1}"#)
        .expect("write first source");
    std::fs::write(project_path.join("config/second.json"), r#"{"port":2}"#)
        .expect("write second source");
    let foreign = project_path.join("config/second.locald.json");
    std::fs::write(&foreign, "foreign").expect("write foreign collision");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "projection-preflight"

[services.first]
type = "worker"
command = "unused-by-test-factory"

[services.first.generated.runtime]
source = "config/first.json"
project_path = "config/first.locald.json"

[services.first.env]
PATH = "/usr/bin:/bin"

[services.second]
type = "worker"
command = "unused-by-test-factory"

[services.second.generated.runtime]
source = "config/second.json"
project_path = "config/second.locald.json"

[services.second.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write projection preflight config");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load projection preflight availability");
    availability
        .set_always_on(true)
        .await
        .expect("seed projection preflight policy");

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

    let error = manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect_err("foreign projection target rejects admission");
    assert!(
        format!("{error:#}").contains("never adopts or overwrites"),
        "unexpected error: {error:#}"
    );
    assert!(
        captured_env.lock().expect("read captured env").is_none(),
        "no controller is created before all projection targets pass preflight"
    );
    assert!(!project_path.join("config/first.locald.json").exists());
    assert_eq!(
        std::fs::read_to_string(&foreign).expect("read foreign target"),
        "foreign"
    );
}

#[tokio::test]
async fn staged_projection_failure_rolls_back_every_unstarted_service_projection() {
    let dir = tempdir().expect("create staged projection directory");
    let project_path = dir.path().join("project");
    std::fs::create_dir_all(project_path.join("config")).expect("create config directory");
    std::fs::write(project_path.join("config/first.json"), r#"{"value":1}"#)
        .expect("write first source");
    std::fs::write(project_path.join("config/second.json"), r#"{"value":2}"#)
        .expect("write second source");
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "staged-projection"

[services.first]
type = "worker"
command = "unused"

[services.first.generated.runtime]
source = "config/first.json"
project_path = "config/first.locald.json"

[services.second]
type = "worker"
command = "unused"

[services.second.generated.runtime]
source = "config/second.json"
project_path = "config/second.locald.json"
"#,
    )
    .expect("parse staged projection config");
    let manager = readiness_test_manager(dir.path());
    let first_key = ServiceKey::new(test_instance_id(), "first");
    let second_key = ServiceKey::new(test_instance_id(), "second");
    let first_prepared =
        crate::generated_files::prepare(&project_path, &first_key, &config.services["first"], None)
            .await
            .expect("prepare first")
            .expect("first generated set");
    let second_prepared = crate::generated_files::prepare(
        &project_path,
        &second_key,
        &config.services["second"],
        None,
    )
    .await
    .expect("prepare second")
    .expect("second generated set");
    let mut plugin_guards = Vec::new();
    let first = manager
        .stage_service_runtime(
            &project_path,
            &first_key,
            "staged-projection:first",
            &config.services["first"],
            &mut plugin_guards,
            Some(first_prepared),
        )
        .await
        .expect("publish first staged projection");
    let mut staged = HashMap::from([(first_key, first)]);
    let foreign = project_path.join("config/second.locald.json");
    std::fs::write(&foreign, "foreign").expect("race foreign second target");
    manager
        .stage_service_runtime(
            &project_path,
            &second_key,
            "staged-projection:second",
            &config.services["second"],
            &mut plugin_guards,
            Some(second_prepared),
        )
        .await
        .expect_err("second projection collision rejects staging");
    manager
        .cleanup_staged_service_runtimes(&staged)
        .await
        .expect("roll back first staged projection");
    staged.clear();
    assert!(!project_path.join("config/first.locald.json").exists());
    assert_eq!(
        std::fs::read_to_string(foreign).expect("read foreign target"),
        "foreign"
    );
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn staged_cleanup_visits_and_defers_every_failed_generated_set() {
    let dir = tempdir().expect("create staged aggregate-cleanup directory");
    let project_path = dir.path().join("project");
    std::fs::create_dir_all(project_path.join("config")).expect("create config directory");
    std::fs::write(project_path.join("config/first.json"), r#"{"value":1}"#)
        .expect("write first source");
    std::fs::write(project_path.join("config/second.json"), r#"{"value":2}"#)
        .expect("write second source");
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "staged-aggregate-cleanup"

[services.first]
type = "worker"
command = "unused"
[services.first.generated.runtime]
source = "config/first.json"
project_path = "config/first.locald.json"

[services.second]
type = "worker"
command = "unused"
[services.second.generated.runtime]
source = "config/second.json"
project_path = "config/second.locald.json"
"#,
    )
    .expect("parse aggregate cleanup config");
    let manager = readiness_test_manager(dir.path());
    let first_key = ServiceKey::new(test_instance_id(), "first");
    let second_key = ServiceKey::new(test_instance_id(), "second");
    let mut staged = HashMap::new();
    let mut plugin_guards = Vec::new();
    for (key, name) in [(&first_key, "first"), (&second_key, "second")] {
        let prepared =
            crate::generated_files::prepare(&project_path, key, &config.services[name], None)
                .await
                .expect("prepare staged generated set")
                .expect("prepared set");
        let runtime = manager
            .stage_service_runtime(
                &project_path,
                key,
                &format!("staged-aggregate-cleanup:{name}"),
                &config.services[name],
                &mut plugin_guards,
                Some(prepared),
            )
            .await
            .expect("stage generated set");
        staged.insert(key.clone(), runtime);
    }

    let first_target = project_path.join("config/first.locald.json");
    let second_target = project_path.join("config/second.locald.json");
    let originals = [
        std::fs::read(&first_target).expect("read first projection"),
        std::fs::read(&second_target).expect("read second projection"),
    ];
    std::fs::write(&first_target, b"modified first").expect("modify first projection");
    std::fs::write(&second_target, b"modified second").expect("modify second projection");

    let error = manager
        .cleanup_staged_service_runtimes(&staged)
        .await
        .expect_err("both staged cleanups fail");
    assert!(format!("{error:#}").contains("2 error(s)"));
    assert_eq!(
        manager.watch_cleanup.deferred_cleanups_len().await,
        2,
        "every failed staged set remains retry-owned"
    );
    assert!(first_target.exists());
    assert!(second_target.exists());

    std::fs::write(&first_target, &originals[0]).expect("restore first projection");
    std::fs::write(&second_target, &originals[1]).expect("restore second projection");
    manager.retry_deferred_generated_file_cleanups().await;
    assert!(manager.watch_cleanup.deferred_cleanups_is_empty().await);
    assert!(!first_target.exists());
    assert!(!second_target.exists());
}

#[tokio::test]
async fn staged_projection_revalidation_rejects_a_change_before_any_controller() {
    let dir = tempdir().expect("create staged revalidation directory");
    let project_path = dir.path().join("project");
    std::fs::create_dir_all(project_path.join("config")).expect("create config directory");
    std::fs::write(project_path.join("config/first.json"), r#"{"value":1}"#)
        .expect("write first source");
    std::fs::write(project_path.join("config/second.json"), r#"{"value":2}"#)
        .expect("write second source");
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "staged-revalidation"

[services.first]
type = "worker"
command = "unused"
[services.first.generated.runtime]
source = "config/first.json"
project_path = "config/first.locald.json"

[services.second]
type = "worker"
command = "unused"
[services.second.generated.runtime]
source = "config/second.json"
project_path = "config/second.locald.json"
"#,
    )
    .expect("parse staged revalidation config");
    let manager = readiness_test_manager(dir.path());
    let mut staged = HashMap::new();
    let mut plugin_guards = Vec::new();
    for name in ["first", "second"] {
        let key = ServiceKey::new(test_instance_id(), name);
        let prepared =
            crate::generated_files::prepare(&project_path, &key, &config.services[name], None)
                .await
                .expect("prepare staged generated set")
                .expect("prepared set");
        let runtime = manager
            .stage_service_runtime(
                &project_path,
                &key,
                &format!("staged-revalidation:{name}"),
                &config.services[name],
                &mut plugin_guards,
                Some(prepared),
            )
            .await
            .expect("stage generated set");
        staged.insert(key, runtime);
    }

    let first_target = project_path.join("config/first.locald.json");
    let original = std::fs::read(&first_target).expect("read first projection");
    std::fs::write(&first_target, b"changed after aggregate staging")
        .expect("race staged projection");
    let error = manager
        .validate_staged_service_projections(&staged)
        .await
        .expect_err("aggregate boundary rejects the changed projection");
    assert!(
        error
            .to_string()
            .contains("changed before controller creation")
    );
    assert!(
        manager.services.lock().await.is_empty(),
        "validation runs before any staged controller is published"
    );

    manager
        .cleanup_staged_service_runtimes(&staged)
        .await
        .expect_err("changed projection retains cleanup ownership");
    std::fs::write(&first_target, original).expect("restore first projection");
    manager.retry_deferred_generated_file_cleanups().await;
    assert!(manager.watch_cleanup.deferred_cleanups_is_empty().await);
    assert!(!first_target.exists());
    assert!(!project_path.join("config/second.locald.json").exists());
}

#[tokio::test]
async fn preparation_boundary_rejects_missing_and_foreign_projections_before_start() {
    for replace_with_foreign in [false, true] {
        let dir = tempdir().expect("create preparation projection directory");
        let project_path = dir.path().join("project");
        let (mut manager, instance_id, availability_data_dir) =
            availability_manager(dir.path(), &project_path, "projection-prepare").await;
        std::fs::create_dir(project_path.join("config")).expect("create config directory");
        std::fs::write(project_path.join("source.json"), r#"{"value":1}"#).expect("write source");
        std::fs::write(
            project_path.join("locald.toml"),
            r#"
[project]
name = "projection-prepare"
domain = "projection-prepare.localhost"
[services.web]
type = "worker"
command = "unused-by-test-factory"
[services.web.env]
PATH = "/usr/bin:/bin"
[services.web.generated.runtime]
source = "source.json"
project_path = "config/runtime.locald.json"
"#,
        )
        .expect("write projection preparation config");
        let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
            .await
            .expect("load availability");
        availability
            .set_always_on(true)
            .await
            .expect("seed desired-up policy");
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let start_count = Arc::new(AtomicUsize::new(0));
        let stop_count = Arc::new(AtomicUsize::new(0));
        manager.factories.insert(
            0,
            MockServiceFactory::blocking_prepare(
                entered.clone(),
                release.clone(),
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
        tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, entered.notified())
            .await
            .expect("service enters preparation after initial projection validation");
        let target = project_path.join("config/runtime.locald.json");
        std::fs::remove_file(&target).expect("remove projection during preparation");
        if replace_with_foreign {
            std::fs::write(&target, b"foreign data").expect("replace with foreign projection");
        }
        release.notify_one();
        let error = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, convergence)
            .await
            .expect("prepared convergence finishes")
            .expect("join convergence")
            .expect_err("changed projection prevents process start");
        assert!(
            format!("{error:#}").contains("changed during preparation before process start"),
            "{error:#}"
        );
        assert_eq!(start_count.load(Ordering::SeqCst), 0);
        assert_eq!(stop_count.load(Ordering::SeqCst), 1);
        if replace_with_foreign {
            assert_eq!(
                std::fs::read(&target).expect("foreign replacement retained"),
                b"foreign data"
            );
            std::fs::remove_file(&target).expect("remove test-owned foreign replacement");
            manager.retry_deferred_generated_file_cleanups().await;
        } else {
            assert!(!target.exists());
        }
    }
}

#[tokio::test]
async fn final_start_boundary_rejects_projection_changes_after_listener_and_controller_waits() {
    for block_controller in [false, true] {
        for replace_with_foreign in [false, true] {
            let dir = tempdir().expect("create final-start projection fixture");
            let project_path = dir.path().join("project");
            let (mut manager, instance_id, availability_data_dir) =
                availability_manager(dir.path(), &project_path, "projection-final-start").await;
            std::fs::create_dir(project_path.join("config")).expect("create projection parent");
            std::fs::write(project_path.join("source.json"), "{}").expect("write source");
            std::fs::write(
                project_path.join("locald.toml"),
                r#"
[project]
name = "projection-final-start"
[services.worker]
type = "worker"
command = "unused"
listeners = ["chat"]
[services.worker.env]
PATH = "/usr/bin:/bin"
[services.worker.generated.runtime]
source = "source.json"
project_path = "config/runtime.locald.json"
"#,
            )
            .expect("write config");
            let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
                .await
                .expect("load availability");
            availability.set_always_on(true).await.expect("desired up");
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let start_count = Arc::new(AtomicUsize::new(0));
            let stop_count = Arc::new(AtomicUsize::new(0));
            manager.factories.insert(
                0,
                MockServiceFactory::blocking_prepare(
                    entered.clone(),
                    release.clone(),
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
            tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, entered.notified())
                .await
                .expect("enter preparation");
            watch_config_with_manual_events(&manager, &project_path).await;
            let key = ServiceKey::new(instance_id, "worker");
            // This worker fixture needs no primary port. Add a reservation
            // so its release is an observable ordering witness immediately
            // before the independently held named-listener lock.
            let primary_guard = manager
                .port_allocator
                .allocate()
                .expect("allocate witness socket");
            let primary_port = primary_guard.port();
            let controller = {
                let mut services = manager.services.lock().await;
                let service = services.get_mut(&key).expect("prepared service");
                service.pending_port_guard = Some(primary_guard);
                let ServiceRuntime::Controller(controller) = &service.runtime_state else {
                    panic!("published controller");
                };
                controller.clone()
            };
            let mut named_guards = Some(manager.publisher.listener_runtimes().lock().await);
            let named_port = named_guards.as_ref().expect("held listener map")[&key]
                .bindings
                .listener_port("chat")
                .expect("named port");
            release.notify_one();
            tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
                loop {
                    if std::net::TcpListener::bind(("127.0.0.1", primary_port)).is_ok() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("initial authorization completes and releases primary reservation");
            let controller_guard = if block_controller {
                let guard = controller.lock().await;
                drop(named_guards.take());
                tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
                    loop {
                        if std::net::TcpListener::bind(("127.0.0.1", named_port)).is_ok() {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("named listeners release before waiting for held controller");
                Some(guard)
            } else {
                None
            };
            let target = project_path.join("config/runtime.locald.json");
            std::fs::remove_file(&target).expect("remove projection beyond initial authorization");
            if replace_with_foreign {
                std::fs::write(&target, b"foreign final-start data").expect("insert foreign entry");
            }
            drop(named_guards);
            drop(controller_guard);
            let error = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, convergence)
                .await
                .expect("final validation and rollback complete without lock deadlock")
                .expect("join convergence")
                .expect_err("final validation rejects altered projection");
            assert!(
                format!("{error:#}")
                    .contains("changed after listener release before process start"),
                "{error:#}"
            );
            assert_eq!(start_count.load(Ordering::SeqCst), 0);
            assert_eq!(stop_count.load(Ordering::SeqCst), 1);
            if replace_with_foreign {
                assert_eq!(
                    std::fs::read(&target).expect("foreign entry retained"),
                    b"foreign final-start data"
                );
                std::fs::remove_file(&target).expect("remove fixture-owned foreign entry");
                manager
                    .retry_deferred_generated_file_cleanups_for_instance(instance_id)
                    .await;
            } else {
                assert!(!target.exists());
            }
            assert!(manager.watch_cleanup.deferred_cleanups_is_empty().await);
        }
    }
}

#[tokio::test]
async fn controller_boundary_revalidation_rejects_a_late_projection_change() {
    let dir = tempdir().expect("create controller-boundary directory");
    let project_path = dir.path().join("project");
    std::fs::create_dir_all(project_path.join("config")).expect("create config directory");
    std::fs::write(project_path.join("source.json"), r#"{"value":1}"#).expect("write source");
    let config: ServiceConfig = toml::from_str(
        r#"
type = "worker"
command = "unused"
[generated.runtime]
source = "source.json"
project_path = "config/runtime.locald.json"
"#,
    )
    .expect("parse controller-boundary config");
    let manager = readiness_test_manager(dir.path());
    let key = ServiceKey::new(test_instance_id(), "worker");
    let prepared = crate::generated_files::prepare(&project_path, &key, &config, None)
        .await
        .expect("prepare generated set")
        .expect("prepared set");
    let mut plugin_guards = Vec::new();
    let staged = manager
        .stage_service_runtime(
            &project_path,
            &key,
            "controller-boundary:worker",
            &config,
            &mut plugin_guards,
            Some(prepared),
        )
        .await
        .expect("stage generated set");
    manager
        .validate_service_projections_before_controller(&key, staged.generated_files.as_ref())
        .await
        .expect("unchanged staged projection is initially valid");

    let target = project_path.join("config/runtime.locald.json");
    let original = std::fs::read(&target).expect("read original projection");
    std::fs::write(&target, b"changed after an earlier service became healthy")
        .expect("race late projection change");
    let error = manager
        .validate_service_projections_before_controller(&key, staged.generated_files.as_ref())
        .await
        .expect_err("final controller boundary rejects the late change");
    assert!(
        error
            .to_string()
            .contains("immediately before controller creation")
    );
    assert!(manager.services.lock().await.is_empty());

    std::fs::write(&target, original).expect("restore projection");
    staged
        .generated_files
        .expect("generated set")
        .cleanup()
        .await
        .expect("clean restored projection");
}

#[tokio::test]
async fn startup_retained_orphan_projection_is_registered_for_live_retry() {
    let dir = tempdir().expect("create startup retained cleanup directory");
    let project_path = dir.path().join("project");
    std::fs::create_dir_all(project_path.join("config")).expect("create config directory");
    std::fs::write(project_path.join("source.json"), r#"{"value":1}"#)
        .expect("write generated source");
    let config: ServiceConfig = toml::from_str(
        r#"
type = "worker"
command = "unused"
[generated.runtime]
source = "source.json"
project_path = "config/runtime.locald.json"
"#,
    )
    .expect("parse startup retained config");
    let manager = unregistered_availability_manager(dir.path());
    let key = ServiceKey::new(test_instance_id(), "worker");
    let _generated = crate::generated_files::materialize(
        manager.availability.data_dir(),
        &project_path,
        &key,
        &config,
        &ServiceRuntimeBindings::new(None, BTreeMap::new()),
    )
    .await
    .expect("materialize startup retained set")
    .expect("generated set");
    let target = project_path.join("config/runtime.locald.json");
    let original = std::fs::read(&target).expect("read original projection");
    std::fs::write(&target, b"modified across daemon restart").expect("modify startup projection");

    manager
        .reconcile_stale_runtime_state()
        .await
        .expect("startup isolates retained projection");
    {
        let deferred = manager.watch_cleanup.deferred_cleanups_snapshot().await;
        assert_eq!(deferred.len(), 1);
        assert!(
            deferred[0].keys.is_empty(),
            "the crash fixture has no published service record"
        );
        assert_eq!(deferred[0].instance_id, Some(key.instance()));
    }

    std::fs::write(&target, original).expect("restore startup projection");
    assert!(
        manager
            .generated_projection_change_requires_reconciliation(key.instance())
            .await,
        "the projection event queues reconciliation after consuming restored ownership"
    );
    assert!(
        manager.watch_cleanup.deferred_cleanups_is_empty().await,
        "the running daemon consumes startup-retained ownership after restoration"
    );
    assert!(!target.exists());
    crate::generated_files::prepare_for_materialization(
        manager.availability.data_dir(),
        &project_path,
        &key,
        &config,
        None,
    )
    .await
    .expect("direct service-start preparation accepts the recovered target")
    .expect("generated-file preparation remains configured");
}

#[tokio::test]
async fn invalid_generated_reload_preserves_the_active_service_and_generation() {
    let dir = tempdir().expect("create generated-file reload directory");
    let project_path = dir.path().join("generated-file-reload");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "generated-file-reload").await;
    std::fs::create_dir(project_path.join("config"))
        .expect("create generated-file source directory");
    let source_path = project_path.join("config/runtime.json");
    std::fs::write(&source_path, r#"{"listener":3001}"#).expect("write generated-file source");
    let config_path = project_path.join("locald.toml");
    let valid_config = r#"
[project]
name = "generated-file-reload"
domain = "generated-file-reload.localhost"

[services.worker]
type = "worker"
command = "unused-by-test-factory"
listeners = ["events"]

[services.worker.generated.runtime]
source = "config/runtime.json"

[services.worker.generated.runtime.replace]
"/listener" = "${services.worker.listeners.events.port}"

[services.worker.env]
PATH = "/usr/bin:/bin"
RUNTIME_CONFIG = "${services.worker.generated.runtime.path}"
"#;
    std::fs::write(&config_path, valid_config).expect("write generated-file config");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load generated-file availability");
    availability
        .set_always_on(true)
        .await
        .expect("seed generated-file policy");

    let captured_env = Arc::new(StdMutex::new(None));
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::capturing_context(
            captured_env.clone(),
            Arc::new(StdMutex::new(None)),
            stop_count.clone(),
            false,
        ),
    );
    manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect("start generated-file service");

    let key = ServiceKey::new(instance_id, "worker");
    let (active_controller, active_generation) = {
        let services = manager.services.lock().await;
        let service = services.get(&key).expect("active generated-file service");
        let controller = match &service.runtime_state {
            ServiceRuntime::Controller(controller) => controller.clone(),
            ServiceRuntime::None => panic!("generated-file service must have a controller"),
        };
        (
            controller,
            service
                .generated_files
                .as_ref()
                .expect("active generated-file generation")
                .path("runtime")
                .expect("active runtime path")
                .to_path_buf(),
        )
    };
    let active_contents =
        std::fs::read(&active_generation).expect("read active generated-file generation");
    let active_domain_index = manager.publication.domain_index().snapshot();
    let active_catalog = manager.publication.registry().lock().await.clone();

    std::fs::write(&source_path, r#"{"listener":"#).expect("write malformed generated-file source");
    let malformed_error = manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect_err("malformed generated source must reject reload");
    assert!(
        format!("{malformed_error:#}").contains("failed to parse generated file"),
        "{malformed_error:#}"
    );

    std::fs::write(&source_path, r#"{"listener":3001}"#)
        .expect("restore valid generated-file source");
    std::fs::write(
        &config_path,
        valid_config
            .replace(
                "domain = \"generated-file-reload.localhost\"",
                "domain = \"candidate.localhost\"",
            )
            .replace("\"/listener\"", "\"/missing\""),
    )
    .expect("write missing-target generated-file config");
    let target_error = manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect_err("missing generated replacement target must reject reload");
    assert!(
        format!("{target_error:#}").contains("does not identify an existing value"),
        "{target_error:#}"
    );

    assert_eq!(
        stop_count.load(Ordering::SeqCst),
        0,
        "invalid generated input must not stop the healthy controller"
    );
    let current_controller = {
        let services = manager.services.lock().await;
        let service = services
            .get(&key)
            .expect("preserved generated-file service");
        match &service.runtime_state {
            ServiceRuntime::Controller(controller) => controller.clone(),
            ServiceRuntime::None => panic!("generated-file controller must remain active"),
        }
    };
    assert!(Arc::ptr_eq(&active_controller, &current_controller));
    assert_eq!(
        std::fs::read(&active_generation).expect("read preserved generation"),
        active_contents
    );
    assert!(Arc::ptr_eq(
        &active_domain_index,
        &manager.publication.domain_index().snapshot()
    ));
    assert_eq!(*manager.publication.registry().lock().await, active_catalog);
}

#[tokio::test]
async fn case_varied_projection_paths_watch_canonical_parents_and_reconcile_events() {
    let dir = tempdir().expect("create case-varied projection watcher root");
    let name = "case-varied-projection";
    let project_path = dir.path().join(name);
    std::fs::create_dir_all(project_path.join("Chat"))
        .expect("create mixed-case projection directory");
    let canonical_parent =
        std::fs::canonicalize(project_path.join("Chat")).expect("canonical parent");
    if std::fs::canonicalize(project_path.join("chat")).ok() != Some(canonical_parent.clone()) {
        return;
    }
    // The fixture config spells this existing directory `chat`; both the
    // active and pending declarations must follow its actual `Chat` spelling.
    let (manager, config, key, project_path, _) = projected_reuse_fixture(dir.path(), name).await;
    let canonical_project = ProcessManager::canonicalize_path(&project_path);
    let canonical_active = canonical_parent.join("runtime.locald.json");
    assert!(manager.loaded_generated_sources_match(key.instance()).await);
    watch_config_with_manual_events(&manager, &project_path).await;
    let mut candidate = config.clone();
    let ServiceConfig::Typed(TypedServiceConfig::Worker(worker)) =
        candidate.services.get_mut("worker").expect("worker")
    else {
        panic!("worker config");
    };
    worker
        .common
        .generated
        .get_mut("runtime")
        .expect("generated declaration")
        .project_path = Some("CHAT/pending/runtime.locald.json".to_owned());
    manager
        .update_generated_source_watches(key.instance(), &project_path, &candidate)
        .await;
    let canonical_pending = canonical_parent.join("pending/runtime.locald.json");
    assert!(!canonical_pending.exists());
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(watcher.generated_directories.contains(&canonical_parent));
            assert_eq!(
                watcher.pending_generated_projections,
                HashSet::from([
                    canonical_project.join("CHAT/pending/runtime.locald.json"),
                    canonical_pending.clone(),
                ]),
                "pending candidates retain canonical spelling before their parent or leaf exists"
            );
            let projections = watcher
                .generated_projections
                .lock()
                .expect("projection paths");
            assert!(projections.contains(&canonical_pending));
            assert!(projections.contains(&canonical_active));
            assert!(projections.contains(&canonical_project.join("chat/runtime.locald.json")));
        })
        .await
        .expect("watcher");
    let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel(10);
    manager
        .watch_cleanup
        .replace_reload_tx_for_test(&canonical_project, reload_tx)
        .await;
    let repaired_parent = canonical_parent.join("pending");
    std::fs::create_dir(&repaired_parent).expect("repair candidate parent");
    manager
        .reconcile_generated_projection_event(&project_path, std::slice::from_ref(&repaired_parent))
        .await;
    reload_rx
        .try_recv()
        .expect("canonical parent repair queues pending retry with healthy active projection");

    manager
        .refresh_generated_source_watches(key.instance(), &project_path, &config, false)
        .await;
    for replacement in [None, Some(b"foreign replacement".as_slice())] {
        if let Some(bytes) = replacement {
            std::fs::write(&canonical_active, bytes).expect("replace active projection");
        } else {
            std::fs::remove_file(&canonical_active).expect("remove active projection");
        }
        manager
            .watch_cleanup
            .with_watcher_for_test(&canonical_project, |watcher| {
                assert!(watcher.pending_generated_projections.is_empty());
                assert!(watcher.generated_directories.contains(&canonical_parent));
                assert!(projection_reconciliation_event_is_relevant(
                    std::slice::from_ref(&canonical_active),
                    &watcher
                        .generated_projections
                        .lock()
                        .expect("projection paths"),
                ));
            })
            .await
            .expect("watcher");
        assert!(
            manager
                .generated_projection_change_requires_reconciliation(key.instance())
                .await,
            "canonical removal and replacement events reach active integrity reconciliation"
        );
    }
    assert_eq!(
        std::fs::read(&canonical_active).expect("read replacement"),
        b"foreign replacement"
    );
}

#[tokio::test]
async fn deferred_projection_watches_survive_in_flight_and_cancelled_cleanup() {
    let dir = tempdir().expect("create in-flight deferred watch fixture");
    let (manager, _, key, project_path, target) =
        projected_reuse_fixture(dir.path(), "in-flight-watch").await;
    let generated = manager.services.lock().await[&key]
        .generated_files
        .clone()
        .expect("owned generation");
    let owned_bytes = std::fs::read(&target).expect("read owned bytes");
    std::fs::write(&target, b"retain this modification").expect("modify projection");
    manager
        .cleanup_generated_files_or_defer(&key, &generated)
        .await
        .expect_err("retain modified ownership");
    std::fs::write(&target, &owned_bytes).expect("restore owned bytes");
    watch_config_with_manual_events(&manager, &project_path).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let retry = tokio::spawn({
        let manager = manager.clone();
        let entered = entered.clone();
        let release = release.clone();
        async move {
            manager
                .retry_deferred_generated_file_cleanups_matching_with(
                    |_| true,
                    |generated| {
                        let entered = entered.clone();
                        let release = release.clone();
                        async move {
                            entered.notify_one();
                            release.notified().await;
                            generated.cleanup().await
                        }
                    },
                )
                .await
        }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, entered.notified())
        .await
        .expect("retry selects ownership and enters filesystem boundary");
    manager
        .refresh_generated_source_watches(
            key.instance(),
            &project_path,
            &LocaldConfig::default(),
            false,
        )
        .await;
    let canonical_project = ProcessManager::canonicalize_path(&project_path);
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(
                watcher
                    .generated_directories
                    .contains(&canonical_project.join("chat"))
            );
            assert!(
                watcher
                    .generated_projections
                    .lock()
                    .expect("projection paths")
                    .contains(&canonical_project.join("chat/runtime.locald.json"))
            );
        })
        .await
        .expect("watcher");
    assert_eq!(manager.watch_cleanup.deferred_cleanups_len().await, 1);
    retry.abort();
    assert!(
        retry
            .await
            .expect_err("cancel boundary-blocked retry")
            .is_cancelled()
    );
    assert_eq!(manager.watch_cleanup.deferred_cleanups_len().await, 1);
    assert_eq!(
        std::fs::read(&target).expect("ownership survives cancellation"),
        owned_bytes
    );
    assert!(
        manager
            .retry_deferred_generated_file_cleanups_for_instance(key.instance())
            .await
    );
    manager
        .refresh_generated_source_watches(
            key.instance(),
            &project_path,
            &LocaldConfig::default(),
            false,
        )
        .await;
    assert!(!target.exists());
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(watcher.generated_directories.is_empty());
            assert!(
                watcher
                    .generated_projections
                    .lock()
                    .expect("projection paths")
                    .is_empty()
            );
        })
        .await
        .expect("watcher");
}

#[tokio::test]
async fn replaced_config_keeps_deferred_projection_watches_until_recovery() {
    let dir = tempdir().expect("create deferred watch fixture");
    let project_path = dir.path().join("project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "deferred-watch").await;
    std::fs::create_dir(project_path.join("old")).expect("create old projection parent");
    std::fs::create_dir(project_path.join("new")).expect("create successor projection parent");
    std::fs::write(project_path.join("source.json"), "{}").expect("write source");
    let mut config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "deferred-watch"
[services.worker]
type = "worker"
command = "unused"
[services.worker.env]
PATH = "/usr/bin:/bin"
[services.worker.generated.runtime]
source = "source.json"
project_path = "old/runtime.locald.json"
"#,
    )
    .expect("parse old config");
    std::fs::write(
        project_path.join("locald.toml"),
        toml::to_string(&config).expect("serialize config"),
    )
    .expect("write old config");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load availability");
    availability.set_always_on(true).await.expect("desired up");
    manager.factories.insert(
        0,
        MockServiceFactory::counting_start(Arc::new(AtomicUsize::new(0))),
    );
    manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect("start old configuration");
    watch_config_with_manual_events(&manager, &project_path).await;
    let old_target = project_path.join("old/runtime.locald.json");
    let old_bytes = std::fs::read(&old_target).expect("read original bytes");
    std::fs::write(&old_target, b"user modification").expect("modify old projection");
    let ServiceConfig::Typed(TypedServiceConfig::Worker(worker)) =
        config.services.get_mut("worker").expect("worker")
    else {
        panic!("worker config");
    };
    worker
        .common
        .generated
        .get_mut("runtime")
        .expect("runtime")
        .project_path = Some("new/runtime.locald.json".to_owned());
    std::fs::write(
        project_path.join("locald.toml"),
        toml::to_string(&config).expect("serialize successor"),
    )
    .expect("write successor config");
    manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect("start successor with old cleanup retained");
    let canonical_project = ProcessManager::canonicalize_path(&project_path);
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(
                watcher
                    .generated_directories
                    .contains(&canonical_project.join("old"))
            );
            assert!(
                watcher
                    .generated_directories
                    .contains(&canonical_project.join("new"))
            );
            assert!(
                watcher
                    .generated_projections
                    .lock()
                    .expect("projection paths")
                    .contains(&canonical_project.join("old/runtime.locald.json"))
            );
            assert!(watcher.pending_generated_projections.is_empty());
        })
        .await
        .expect("watcher");
    assert_eq!(
        std::fs::read(&old_target).expect("preserved old file"),
        b"user modification"
    );

    let other_root = dir.path().join("other");
    std::fs::create_dir_all(other_root.join("new")).expect("create unrelated root");
    std::fs::write(other_root.join("source.json"), "{}").expect("write unrelated source");
    let other_key = ServiceKey::new(test_instance_id(), "worker");
    assert_ne!(other_key.instance(), instance_id);
    let other_generated = crate::generated_files::materialize(
        &availability_data_dir,
        &other_root,
        &other_key,
        &config.services["worker"],
        &ServiceRuntimeBindings::new(None, BTreeMap::new()),
    )
    .await
    .expect("materialize unrelated projection")
    .expect("unrelated set");
    let other_target = other_root.join("new/runtime.locald.json");
    let other_bytes = std::fs::read(&other_target).expect("read unrelated bytes");
    std::fs::write(&other_target, b"other modification").expect("modify unrelated projection");
    manager
        .cleanup_generated_files_or_defer(&other_key, &other_generated)
        .await
        .expect_err("defer unrelated cleanup");
    std::fs::write(&other_target, &other_bytes).expect("restore unrelated bytes");

    let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel(10);
    manager
        .watch_cleanup
        .replace_reload_tx_for_test(&canonical_project, reload_tx)
        .await;
    std::fs::write(&old_target, &old_bytes).expect("restore old ownership bytes");
    manager
        .reconcile_generated_projection_event(&project_path, std::slice::from_ref(&old_target))
        .await;
    reload_rx
        .try_recv()
        .expect("old-path repair queues reconciliation");
    assert!(!old_target.exists());
    assert_eq!(
        std::fs::read(&other_target).expect("unrelated file remains"),
        other_bytes
    );
    {
        let deferred = manager.watch_cleanup.deferred_cleanups_snapshot().await;
        assert_eq!(deferred.len(), 1);
        assert_eq!(deferred[0].instance_id, Some(other_key.instance()));
    }
    manager
        .refresh_generated_source_watches(instance_id, &project_path, &config, false)
        .await;
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(
                !watcher
                    .generated_directories
                    .contains(&canonical_project.join("old"))
            );
            assert!(
                watcher
                    .generated_directories
                    .contains(&canonical_project.join("new"))
            );
            assert!(
                !watcher
                    .generated_projections
                    .lock()
                    .expect("projection paths")
                    .contains(&canonical_project.join("old/runtime.locald.json"))
            );
        })
        .await
        .expect("watcher");
}

#[tokio::test]
async fn rejected_projection_candidate_preserves_active_watches_and_requeues_parent_repairs() {
    let dir = tempdir().expect("create rejected-candidate watcher root");
    let (manager, config, key, project_path, active_target) =
        projected_reuse_fixture(dir.path(), "rejected-candidate").await;
    let canonical_project = ProcessManager::canonicalize_path(&project_path);
    watch_config_with_manual_events(&manager, &project_path).await;
    manager
        .refresh_generated_source_watches(key.instance(), &project_path, &config, false)
        .await;
    let mut candidate = config.clone();
    let ServiceConfig::Typed(TypedServiceConfig::Worker(worker)) =
        candidate.services.get_mut("worker").expect("worker")
    else {
        panic!("worker config");
    };
    worker
        .common
        .generated
        .get_mut("runtime")
        .expect("generated declaration")
        .project_path = Some("new-parent/runtime.locald.json".to_owned());
    manager
        .update_generated_source_watches(key.instance(), &project_path, &candidate)
        .await;
    projected_reuse_plan(&manager, &candidate, &key, &project_path)
        .await
        .expect_err("missing candidate parent rejects preparation without stopping active runtime");
    assert!(manager.loaded_generated_sources_match(key.instance()).await);
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            let projections = watcher
                .generated_projections
                .lock()
                .expect("projection paths");
            assert!(projection_reconciliation_event_is_relevant(
                std::slice::from_ref(&active_target),
                &projections
            ));
            assert!(
                watcher
                    .generated_directories
                    .contains(&canonical_project.join("chat"))
            );
        })
        .await
        .expect("watcher");
    // Drive the same post-debounce handler directly, with an observable
    // reload channel, so the regression depends on ordering rather than
    // operating-system notification timing.
    let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel(10);
    manager
        .watch_cleanup
        .replace_reload_tx_for_test(&canonical_project, reload_tx)
        .await;
    let parent = project_path.join("new-parent");
    std::fs::create_dir(&parent).expect("repair missing candidate parent");
    manager
        .reconcile_generated_projection_event(&project_path, std::slice::from_ref(&parent))
        .await;
    reload_rx
        .try_recv()
        .expect("candidate parent repair queues reload despite healthy active projection");
    projected_reuse_plan(&manager, &candidate, &key, &project_path)
        .await
        .expect("repaired candidate can now prepare");
    std::fs::remove_file(&active_target)
        .expect("remove active projection after rejected transition");
    assert!(
        manager
            .generated_projection_change_requires_reconciliation(key.instance())
            .await
    );

    // A committed replacement no longer retains the old generation's
    // watches or any candidate-only retry trigger.
    manager
        .services
        .lock()
        .await
        .get_mut(&key)
        .expect("active service")
        .generated_files = None;
    manager
        .refresh_generated_source_watches(key.instance(), &project_path, &candidate, false)
        .await;
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(watcher.pending_generated_projections.is_empty());
            assert!(
                !watcher
                    .generated_projections
                    .lock()
                    .expect("projection paths")
                    .contains(&canonical_project.join("chat/runtime.locald.json"))
            );
        })
        .await
        .expect("watcher");
}

#[tokio::test]
async fn rejected_initial_projection_requeues_parent_repair_and_clears_on_commit() {
    let dir = tempdir().expect("create initial projection watcher root");
    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).expect("create project");
    std::fs::write(project_path.join("source.json"), "{}").expect("write source");
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "initial-projection"
[services.worker]
type = "worker"
command = "unused"
[services.worker.env]
PATH = "/usr/bin:/bin"
[services.worker.generated.runtime]
source = "source.json"
project_path = "missing/runtime.locald.json"
"#,
    )
    .expect("parse config");
    std::fs::write(
        project_path.join("locald.toml"),
        toml::to_string(&config).expect("serialize config"),
    )
    .expect("write config");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "initial-projection").await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load availability");
    availability
        .set_always_on(true)
        .await
        .expect("set desired-up policy");
    let creates = Arc::new(AtomicUsize::new(0));
    manager
        .factories
        .insert(0, MockServiceFactory::counting_start(creates.clone()));
    watch_config_with_manual_events(&manager, &project_path).await;
    manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect_err("missing initial parent rejects preparation");
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    assert!(manager.loaded_generated_sources_match(instance_id).await);
    let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel(10);
    manager
        .watch_cleanup
        .replace_reload_tx_for_test(&ProcessManager::canonicalize_path(&project_path), reload_tx)
        .await;
    let parent = project_path.join("missing");
    std::fs::create_dir(&parent).expect("repair initial parent");
    manager
        .reconcile_generated_projection_event(&project_path, std::slice::from_ref(&parent))
        .await;
    reload_rx
        .try_recv()
        .expect("parent repair queues initial candidate retry");
    manager
        .reload_config(project_path.clone())
        .await
        .expect("queued reload starts the repaired candidate");
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    assert!(parent.join("runtime.locald.json").exists());
    manager
        .reconcile_generated_projection_event(&project_path, &[parent.join("runtime.locald.json")])
        .await;
    assert!(
        reload_rx.try_recv().is_err(),
        "committed self-publication event does not queue another candidate retry"
    );
    manager
        .stop_service_instance_locked(&ServiceKey::new(instance_id, "worker"))
        .await
        .expect("stop fixture service");
}

#[tokio::test]
async fn missing_active_projection_forces_controller_restart() {
    let dir = tempdir().expect("create missing-projection reuse root");
    let (manager, config, key, project_path, target) =
        projected_reuse_fixture(dir.path(), "missing-projection").await;
    std::fs::remove_file(&target).expect("remove active projection");
    let plan = projected_reuse_plan(&manager, &config, &key, &project_path)
        .await
        .expect("missing projection is safely reprovisioned");
    assert_eq!(plan.restart_service_names, [key.clone()]);
    assert!(!plan.reusable_service_envs.contains_key(&key));
    assert!(matches!(
        manager.services.lock().await[&key].runtime_state,
        ServiceRuntime::Controller(_)
    ));
}

#[tokio::test]
async fn replaced_active_projection_fails_reuse_closed_and_retains_foreign() {
    let dir = tempdir().expect("create replaced-projection reuse root");
    let (manager, config, key, project_path, target) =
        projected_reuse_fixture(dir.path(), "replaced-projection").await;
    let owned = target.with_extension("owned-backup");
    std::fs::rename(&target, &owned).expect("move owned projection");
    std::fs::write(&target, b"foreign replacement").expect("write foreign projection");
    let error = projected_reuse_plan(&manager, &config, &key, &project_path)
        .await
        .expect_err("foreign replacement rejects reuse");
    assert!(format!("{error:#}").contains("never adopts or overwrites"));
    assert_eq!(
        std::fs::read(&target).expect("read foreign"),
        b"foreign replacement"
    );
    assert!(owned.exists());
    assert!(matches!(
        manager.services.lock().await[&key].runtime_state,
        ServiceRuntime::Controller(_)
    ));
}

#[tokio::test]
async fn modified_active_projection_fails_reuse_closed_and_retains_content() {
    let dir = tempdir().expect("create modified-projection reuse root");
    let (manager, config, key, project_path, target) =
        projected_reuse_fixture(dir.path(), "modified-projection").await;
    std::fs::write(&target, b"modified in place").expect("modify projection");
    let error = projected_reuse_plan(&manager, &config, &key, &project_path)
        .await
        .expect_err("modified projection rejects reuse");
    assert!(format!("{error:#}").contains("never adopts or overwrites"));
    assert_eq!(
        std::fs::read(&target).expect("read modified"),
        b"modified in place"
    );
    assert!(matches!(
        manager.services.lock().await[&key].runtime_state,
        ServiceRuntime::Controller(_)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn swapped_projection_ancestor_fails_reuse_closed_and_preserves_outside() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().expect("create swapped-ancestor reuse root");
    let (manager, config, key, project_path, _target) =
        projected_reuse_fixture(dir.path(), "swapped-ancestor").await;
    let saved = dir.path().join("saved-chat");
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).expect("create outside");
    std::fs::write(outside.join("runtime.locald.json"), b"outside foreign")
        .expect("write outside foreign");
    std::fs::rename(project_path.join("chat"), &saved).expect("move admitted parent");
    symlink(&outside, project_path.join("chat")).expect("install outside symlink");
    let error = projected_reuse_plan(&manager, &config, &key, &project_path)
        .await
        .expect_err("ancestor swap rejects reuse");
    assert!(format!("{error:#}").contains("no longer reachable"));
    assert_eq!(
        std::fs::read(outside.join("runtime.locald.json")).expect("read outside"),
        b"outside foreign"
    );
    assert!(saved.join("runtime.locald.json").exists());
    assert!(matches!(
        manager.services.lock().await[&key].runtime_state,
        ServiceRuntime::Controller(_)
    ));
}

#[tokio::test]
async fn prepublication_plan_prepares_generated_sources_from_the_candidate_path() {
    let dir = tempdir().expect("create moved generated-file project");
    let old_path = dir.path().join("before-move");
    let candidate_path = dir.path().join("after-move");
    std::fs::create_dir(&old_path).expect("create original project path");
    std::fs::write(
        old_path.join("runtime.json"),
        r#"{"listener":3001,"version":1}"#,
    )
    .expect("write generated-file source");
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "moved-generated"

[services.worker]
type = "worker"
command = "unused"
listeners = ["events"]

[services.worker.generated.runtime]
source = "runtime.json"

[services.worker.generated.runtime.replace]
"/listener" = "${services.worker.listeners.events.port}"
"#,
    )
    .expect("parse moved generated-file config");
    let key = test_service_key(test_instance_id(), "worker");
    let bindings = ServiceRuntimeBindings::new(
        None,
        BTreeMap::from([(ListenerName::new("events"), 41_237)]),
    );
    let generated_files = crate::generated_files::materialize(
        &dir.path().join("data"),
        &old_path,
        &key,
        &config.services["worker"],
        &bindings,
    )
    .await
    .expect("materialize original generated-file generation")
    .expect("generated-file declarations");

    let manager = readiness_test_manager(dir.path());
    let mut controller = MockController::new(
        "moved-generated:worker",
        RuntimeState {
            pid: Some(42),
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    );
    controller.owned_process_id = Some(42);
    controller.process_identity = Some(test_process_identity(
        1_237,
        42,
        "/test/moved-generated-worker",
    ));
    let mut service = test_service(
        config.clone(),
        config.services["worker"].clone(),
        ServiceRuntime::Controller(Arc::new(Mutex::new(controller))),
        old_path.clone(),
    );
    service.generated_files = Some(generated_files);
    manager.services.lock().await.insert(key.clone(), service);

    std::fs::rename(&old_path, &candidate_path).expect("move the project directory");
    let plan = manager
        .prepublication_stop_plan(
            test_instance_id(),
            &config,
            manager.publication.domain_index().snapshot(),
            &HashMap::new(),
            None,
            PrepublicationStopOptions {
                sorted_services: &["worker".to_owned()],
                desired_service_names: &HashSet::from([key.clone()]),
                readiness_probe_budget: SERVICE_READINESS_TIMEOUT,
                project_path: &candidate_path,
            },
        )
        .await
        .expect("prepare generated sources from the moved candidate path");

    assert!(plan.restart_service_names.is_empty());
    assert!(plan.prepared_generated_files.is_empty());
    assert!(plan.reusable_service_envs.contains_key(&key));

    let candidate_source = candidate_path.join("runtime.json");
    std::fs::write(&candidate_source, r#"{"listener":3001,"version":2}"#)
        .expect("change source after the project move");
    let mut restart_plan = manager
        .prepublication_stop_plan(
            test_instance_id(),
            &config,
            manager.publication.domain_index().snapshot(),
            &HashMap::new(),
            None,
            PrepublicationStopOptions {
                sorted_services: &["worker".to_owned()],
                desired_service_names: &HashSet::from([key.clone()]),
                readiness_probe_budget: SERVICE_READINESS_TIMEOUT,
                project_path: &candidate_path,
            },
        )
        .await
        .expect("prepare the changed source before restart");
    assert_eq!(restart_plan.restart_service_names, [key.clone()]);
    let prepared = restart_plan
        .prepared_generated_files
        .remove(&key)
        .expect("restart plan carries the prepared source snapshot");

    std::fs::write(&candidate_source, r#"{"listener":"#)
        .expect("invalidate the live source after transition planning");
    let staged = crate::generated_files::materialize_prepared(
        &dir.path().join("post-plan-data"),
        &key,
        &bindings,
        &prepared,
    )
    .await
    .expect("materialize the exact prepared snapshot");
    let staged_value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(staged.path("runtime").expect("staged runtime path"))
            .expect("read staged runtime"),
    )
    .expect("parse staged runtime");
    assert_eq!(
        staged_value.pointer("/version"),
        Some(&serde_json::Value::from(2))
    );
    assert!(
        !staged
            .sources_match(&candidate_path, &config.services["worker"])
            .await,
        "the post-plan edit remains visible to the final reload check"
    );
}

#[tokio::test]
async fn metrics_projection_carries_the_exact_instance_identity() {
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
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new(
            "blocking-metrics",
            RuntimeState {
                pid: Some(42),
                port: Some(4242),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .with_metrics_gate(
            entered.clone(),
            release.clone(),
            locald_core::ipc::ServiceMetrics {
                name: "app:web".to_owned(),
                instance_id: None,
                service_name: None,
                cpu_percent: 1.0,
                memory_bytes: 1,
                timestamp: 1,
            },
        ),
    ));
    insert_test_service(
        &mut *manager.services.lock().await,
        "app:web",
        test_service(
            config_with_services(
                ProjectConfig {
                    name: "app".to_owned(),
                    ..Default::default()
                },
                &["web"],
            ),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::Controller(controller),
            dir.path().join("app"),
        ),
    );
    let mut events = manager.event_sender.subscribe();

    let metrics_task = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager.collect_metrics().await;
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
        .await
        .expect("metrics collection starts");
    release.notify_one();
    metrics_task.await.expect("metrics task");

    let event = events.try_recv().expect("metrics event");
    let Event::Metrics(metrics) = event else {
        panic!("expected metrics event");
    };
    assert_eq!(metrics.name, "app:web");
    assert_eq!(metrics.instance_id, Some(test_instance_id()));
    assert_eq!(metrics.service_name.as_deref(), Some("web"));
}

#[tokio::test]
async fn projection_change_suppresses_inflight_manager_status_event() {
    let dir = tempdir().expect("create temporary directory");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));
    let manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        state_manager,
        registry,
        attachments,
        None,
    )
    .expect("create process manager");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new(
            "blocking-status",
            RuntimeState {
                pid: Some(42),
                port: Some(4242),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .with_read_state_gate(entered.clone(), release.clone()),
    ));
    insert_test_service(
        &mut *manager.services.lock().await,
        "app:web".to_owned(),
        test_service(
            config_with_services(
                ProjectConfig {
                    name: "app".to_owned(),
                    ..Default::default()
                },
                &["web"],
            ),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::Controller(controller),
            dir.path().join("app"),
        ),
    );
    let mut events = manager.event_sender.subscribe();

    let status_task = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager
                .broadcast_service_update(&test_service_key(test_instance_id(), "app:web"))
                .await;
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
        .await
        .expect("status construction starts");
    {
        let mut services = manager.services.lock().await;
        let service = services.get_display_mut("app:web").expect("loaded service");
        service.warnings.push("new projection".to_owned());
        ProcessManager::advance_service_projection(service);
    }
    release.notify_one();
    status_task.await.expect("status task");

    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}
