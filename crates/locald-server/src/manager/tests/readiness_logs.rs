#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::super::*;
use super::support::*;
use locald_core::config::{ExecServiceConfig, LocaldConfig, ProjectConfig, ServiceConfig};
use locald_core::registry::Registry;
use locald_core::service::RuntimeState;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::{Mutex, Notify};

#[tokio::test]
async fn repeated_attempt_generation_attributes_late_readiness_to_a_reused_runtime() {
    let dir = tempdir().expect("create repeated attempt directory");
    let project_path = dir.path().join("repeated-attempt-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "repeated-attempt",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load repeated attempt availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable repeated attempt Always On");

    let mut service =
        availability_test_service(instance_id, "repeated-attempt", &project_path, false);
    service.controller_generation = 1;
    service.sticky_port = Some(3000);
    service.health_status = HealthStatus::Starting;
    let controller = match &service.runtime_state {
        ServiceRuntime::Controller(controller) => controller.clone(),
        ServiceRuntime::None => panic!("repeated attempt fixture has a controller"),
    };
    let requirement =
        ReadinessRequirement::for_service(&service.service_config, service.sticky_port)
            .expect("derive repeated attempt readiness requirement");
    manager
        .services
        .lock()
        .await
        .insert_display("repeated-attempt:web".to_owned(), service);

    manager
        .availability
        .advance_runtime_attempt_generation(instance_id);
    let first_identity = manager.availability_runtime_identity(instance_id).await;
    manager
        .finish_availability_action_locked(
            &mut availability,
            instance_id,
            ConvergenceDecision::EnsureUp,
            AvailabilityActionFinalization {
                result: Err(anyhow::anyhow!("first readiness timeout")),
                attempted_runtime_identity: Some(first_identity.clone()),
                clear_on_success: true,
            },
            None,
        )
        .await
        .expect_err("record first readiness timeout");

    let failed = availability
        .snapshot()
        .await
        .expect("read first failed attempt");
    let mut explicit_retry_claim = match manager.availability.retry_attempt(
        instance_id,
        ConvergenceDecision::EnsureUp,
        &failed,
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
        "the explicit attempt keeps its prior retry state detached while in flight"
    );
    manager
        .availability
        .advance_runtime_attempt_generation(instance_id);
    let second_identity = manager.availability_runtime_identity(instance_id).await;
    assert_eq!(
        second_identity.service_runtimes, first_identity.service_runtimes,
        "the repeated attempt reuses the same controller projection"
    );
    assert_ne!(
        second_identity.attempt_generation, first_identity.attempt_generation,
        "a valid repeated runtime attempt receives an independent identity"
    );
    manager
        .finish_availability_action_locked(
            &mut availability,
            instance_id,
            ConvergenceDecision::EnsureUp,
            AvailabilityActionFinalization {
                result: Err(anyhow::anyhow!("second readiness timeout")),
                attempted_runtime_identity: Some(second_identity),
                clear_on_success: true,
            },
            Some(&mut explicit_retry_claim),
        )
        .await
        .expect_err("record second readiness timeout");

    assert!(
        manager
            .publish_successful_readiness_probe("web", instance_id, &controller, &requirement)
            .await,
        "the reused runtime becomes ready after the second timeout"
    );
    let status = manager
        .project_status(&project_path)
        .await
        .expect("read repeated attempt status")
        .availability
        .expect("repeated attempt availability status");
    assert_eq!(status.state, ProjectLifecycleState::Ready);
    assert_eq!(status.last_error, None);
}

#[tokio::test]
async fn started_service_ownership_is_durable_while_readiness_is_blocked() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("durable-start-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "durable-start").await;
    write_unready_availability_worker_config(
        &project_path,
        "durable-start",
        "durable-start.localhost",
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
        .expect("service starts and enters its readiness wait");

    let expected_identity = test_process_identity(1_234, 41, "/test/unready-worker");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let persisted = manager
                .services
                .state_manager()
                .load()
                .await
                .expect("load runtime state during readiness");
            if persisted.services.iter().any(|service| {
                service.name == "durable-start:web"
                    && service.status == ServiceState::Running
                    && service.pid == Some(41)
                    && service.process_identity.as_ref() == Some(&expected_identity)
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("spawn ownership becomes durable before readiness completes");
    assert!(
        !start.is_finished(),
        "startup remains blocked on readiness after ownership publication"
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("pause cancels the blocked startup");
    start
        .await
        .expect("join cancelled startup")
        .expect("blocked startup converges to pause");
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_cancels_an_admitted_ensure_readiness_wait() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("shutdown-admitted-ensure-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "shutdown-admitted-ensure").await;
    write_unready_availability_worker_config(
        &project_path,
        "shutdown-admitted-ensure",
        "shutdown-admitted-ensure.localhost",
        &["web"],
    );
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

    let ensure_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move {
            manager
                .project_ensure_availability(&project_path, DemandKey::manual_cli())
                .await
        }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, readiness_entered.notified())
        .await
        .expect("admitted ensure reaches its readiness wait");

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

    let (ensure_result, shutdown_result) =
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(ensure_task, shutdown_task)
        })
        .await
        .expect("shutdown cancels the readiness wait before teardown");
    let ensure_error = ensure_result
        .expect("join admitted ensure")
        .expect_err("admitted ensure is cancelled by shutdown");
    assert!(ensure_error.downcast_ref::<DaemonShuttingDown>().is_some());
    shutdown_result
        .expect("join shutdown")
        .expect("finish shutdown after cancelling admitted ensure");

    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("shutdown-admitted-ensure:web")
            .await
            .is_none()
    );
    let snapshot = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("reload admitted ensure availability")
        .snapshot()
        .await
        .expect("read admitted ensure availability");
    assert!(!snapshot.is_paused());
    assert!(
        snapshot
            .demands()
            .iter()
            .any(|lease| lease.kind() == DemandKind::ManualCli),
        "shutdown stops runtime without rewriting the requested availability"
    );
}

#[tokio::test]
async fn runtime_persistence_ignores_status_pids_without_a_cleanup_handle() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("process-identity-project");
    let (manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "process-identity").await;
    let identity = test_process_identity(1_234, 42, "/bin/controller-owned");
    let controller = Arc::new(Mutex::new(
        MockController::new(
            "process-identity:web".to_owned(),
            RuntimeState {
                pid: Some(42),
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )
        .with_process_identity(Some(identity.clone())),
    ));
    let runtime_controller: Arc<Mutex<dyn ServiceController>> = controller.clone();
    let mut service =
        availability_test_service(instance_id, "process-identity", &project_path, false);
    service.runtime_state = ServiceRuntime::Controller(runtime_controller);
    manager
        .services
        .lock()
        .await
        .insert_display("process-identity:web".to_owned(), service);

    manager.persist_state().await;
    let running = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load running controller identity");
    assert_eq!(running.services[0].pid, Some(42));
    assert_eq!(running.services[0].process_identity, Some(identity));

    controller.lock().await.state.status = ServiceState::Stopped;
    manager.persist_state().await;
    let stopped = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load stopped controller identity");
    assert_eq!(stopped.services[0].pid, None);
    assert_eq!(stopped.services[0].process_identity, None);
}

#[tokio::test]
async fn semantic_origin_waits_for_the_advertised_https_listener() {
    let dir = tempdir().expect("create manager directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    install_test_claim_for_instance(&manager, instance_id, "frame.app.localhost", "app:frame");

    let resolving = {
        let manager = manager.clone();
        tokio::spawn(async move {
            manager
                .get_service_field("app:frame", "origin", instance_id)
                .await
        })
    };
    tokio::task::yield_now().await;
    assert!(!resolving.is_finished());

    manager.set_https_port(Some(8443)).await;
    assert_eq!(
        resolving
            .await
            .expect("origin task completes")
            .expect("origin resolves after listener advertisement"),
        "https://frame.app.localhost:8443"
    );
}

#[test]
fn effective_service_env_applies_overrides_before_reference_validation() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
type = "worker"
command = "run-web"

[services.web.env]
API_URL = "https://api.example"
"#,
    )
    .expect("parse test config");
    let dot_env_vars =
        HashMap::from([("API_URL".to_owned(), "${services.missing.url}".to_owned())]);

    let (effective_env, injected_database) = ProcessManager::effective_service_env(
        &config,
        &dot_env_vars,
        &config.services["web"],
        None,
    );

    assert_eq!(
        effective_env.get("API_URL").map(String::as_str),
        Some("https://api.example")
    );
    assert!(injected_database.is_none());
    ConfigLoader::validate_env_references(&effective_env, &config, "web")
        .expect("shadowed project value is not active config");
}

#[test]
fn test_log_buffer_capacity() {
    let mut buffer = LogBuffer::new(3);
    let entry = LogEntry {
        service: "test".to_string(),
        instance_id: None,
        service_name: None,
        service_domain: None,
        message: "msg".to_string(),
        stream: locald_core::ipc::LogStream::Stdout,
        timestamp: 0,
    };

    buffer.push(entry.clone());
    buffer.push(entry.clone());
    buffer.push(entry.clone());
    assert_eq!(buffer.get_all().len(), 3);

    buffer.push(entry.clone());
    assert_eq!(buffer.get_all().len(), 3);
}

#[test]
fn test_log_buffer_fifo() {
    let mut buffer = LogBuffer::new(2);
    let entry1 = LogEntry {
        service: "test".to_string(),
        instance_id: None,
        service_name: None,
        service_domain: None,
        message: "1".to_string(),
        stream: locald_core::ipc::LogStream::Stdout,
        timestamp: 1,
    };
    let entry2 = LogEntry {
        service: "test".to_string(),
        instance_id: None,
        service_name: None,
        service_domain: None,
        message: "2".to_string(),
        stream: locald_core::ipc::LogStream::Stdout,
        timestamp: 2,
    };
    let entry3 = LogEntry {
        service: "test".to_string(),
        instance_id: None,
        service_name: None,
        service_domain: None,
        message: "3".to_string(),
        stream: locald_core::ipc::LogStream::Stdout,
        timestamp: 3,
    };

    buffer.push(entry1.clone());
    buffer.push(entry2.clone());

    let logs = buffer.get_all();
    assert_eq!(logs[0].message, "1");
    assert_eq!(logs[1].message, "2");

    buffer.push(entry3.clone());

    let logs = buffer.get_all();
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0].message, "2");
    assert_eq!(logs[1].message, "3");
}

#[tokio::test]
async fn project_retirement_fences_validated_log_publication_before_purge() {
    let directory = tempdir().expect("create retirement race directory");
    let project_path = directory.path().join("retirement-race");
    let (manager, instance_id, _) =
        availability_manager(directory.path(), &project_path, "retirement-race").await;
    let key = ServiceKey::new(instance_id, "web");
    manager.services.lock().await.insert(
        key.clone(),
        availability_test_service(instance_id, "retirement-race", &project_path, false),
    );
    let reached = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    manager.set_pause_hook(
        HookPoint::BroadcastLogValidation,
        ConfigPublicationHook {
            reached: reached.clone(),
            resume: resume.clone(),
        },
    );
    let entry = LogEntry {
        timestamp: 1,
        service: String::new(),
        instance_id: None,
        service_name: None,
        service_domain: None,
        stream: locald_core::ipc::LogStream::Stdout,
        message: "validated before retirement".to_owned(),
    };

    let log_manager = manager.clone();
    let log_key = key.clone();
    let log_entry = entry.clone();
    let log_task = tokio::spawn(async move {
        log_manager.broadcast_log(log_key, 1, log_entry).await;
    });
    reached.notified().await;

    let removal_manager = manager.clone();
    let removal_path = project_path.clone();
    let mut removal =
        tokio::spawn(async move { removal_manager.remove_project(&removal_path).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut removal)
            .await
            .is_err(),
        "retirement must wait for the validated log publication fence"
    );

    resume.notify_one();
    log_task.await.expect("validated log task completes");
    removal
        .await
        .expect("retirement task completes")
        .expect("retirement succeeds");

    assert!(
        manager
            .get_recent_logs_for_instance(Some(instance_id))
            .is_empty(),
        "successful retirement purges the log published before its fence"
    );
    manager.broadcast_log(key, 1, entry).await;
    assert!(
        manager
            .get_recent_logs_for_instance(Some(instance_id))
            .is_empty(),
        "a retired service cannot recreate its purged buffer"
    );
}

#[test]
fn clearing_retired_instance_logs_preserves_other_instances() {
    let dir = tempdir().expect("create temporary directory");
    let manager = readiness_test_manager(dir.path());
    let first_instance = test_instance_id();
    let second_instance = alternate_test_instance_id();
    let push_log = |instance_id, message: &str| {
        manager.logs.push_buffered_log_for_test(
            ServiceKey::new(instance_id, "workbench"),
            LogEntry {
                timestamp: 1,
                service: "app:workbench".to_owned(),
                instance_id: Some(instance_id),
                service_name: Some("workbench".to_owned()),
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: message.to_owned(),
            },
        );
    };
    push_log(first_instance, "retired");
    push_log(second_instance, "preserved");

    manager.retire_log_buffers_for_instance(first_instance);

    assert!(
        manager
            .get_recent_logs_for_instance(Some(first_instance))
            .is_empty()
    );
    assert_eq!(
        manager.get_recent_logs_for_instance(Some(second_instance))[0].message,
        "preserved"
    );
}

#[tokio::test]
async fn invalid_stopped_dependency_generation_preserves_its_healthy_dependent() {
    let dir = tempdir().expect("create generated dependency directory");
    let project_path = dir.path().join("generated-dependency");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "generated-dependency").await;
    let config_path = project_path.join("locald.toml");
    std::fs::write(
        &config_path,
        r#"
[project]
name = "generated-dependency"
domain = "generated-dependency.localhost"

[services.runtime]
type = "worker"
command = "unused-by-test-factory"

[services.runtime.env]
PATH = "/usr/bin:/bin"

[services.web]
type = "worker"
command = "unused-by-test-factory"
depends_on = ["runtime"]

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write generated dependency config");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load generated dependency availability");
    availability
        .set_always_on(true)
        .await
        .expect("seed generated dependency policy");

    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::capturing_context(
            Arc::new(StdMutex::new(None)),
            Arc::new(StdMutex::new(None)),
            stop_count.clone(),
            false,
        ),
    );
    manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect("start generated dependency and dependent");

    manager
        .stop_service_instance_locked(&ServiceKey::new(instance_id, "runtime"))
        .await
        .expect("stop only the generated dependency");
    let stops_before_reload = stop_count.load(Ordering::SeqCst);
    let web_key = ServiceKey::new(instance_id, "web");
    let active_web_controller = {
        let services = manager.services.lock().await;
        match &services
            .get(&web_key)
            .expect("healthy dependent remains loaded")
            .runtime_state
        {
            ServiceRuntime::Controller(controller) => controller.clone(),
            ServiceRuntime::None => panic!("healthy dependent must remain active"),
        }
    };
    let active_domain_index = manager.publication.domain_index().snapshot();
    let active_catalog = manager.publication.registry().lock().await.clone();

    let canonical_project =
        std::fs::canonicalize(&project_path).expect("canonical generated dependency project");
    let old_watcher = manager
        .watch_cleanup
        .remove_watcher_for_test(&canonical_project)
        .await
        .expect("remove the initial project watcher");
    drop(old_watcher);
    std::fs::create_dir(project_path.join("config"))
        .expect("create generated dependency source directory");
    let source_path = project_path.join("config/runtime.json");
    std::fs::write(&source_path, r#"{"version":"#).expect("write invalid generated source");
    std::fs::write(
        &config_path,
        r#"
[project]
name = "generated-dependency"
domain = "generated-dependency.localhost"

[services.runtime]
type = "worker"
command = "unused-by-test-factory"

[services.runtime.generated.runtime]
source = "config/runtime.json"

[services.runtime.env]
PATH = "/usr/bin:/bin"
RUNTIME_CONFIG = "${services.runtime.generated.runtime.path}"

[services.web]
type = "worker"
command = "unused-by-test-factory"
depends_on = ["runtime"]

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("add generated dependency configuration");
    manager.watch_config(canonical_project.clone()).await;
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(
                watcher
                    .generated_sources
                    .lock()
                    .expect("read generated sources before convergence")
                    .is_empty(),
                "the generated source is new to this convergence"
            );
        })
        .await
        .expect("replacement project watcher exists");
    let error = manager
        .converge_managed_instance(instance_id, None, false, true)
        .await
        .expect_err("invalid stopped dependency must reject convergence before stopping");
    assert!(
        format!("{error:#}").contains("failed to prepare generated files for service `runtime`"),
        "{error:#}"
    );
    assert_eq!(
        stop_count.load(Ordering::SeqCst),
        stops_before_reload,
        "invalid stopped dependency input must not stop its healthy dependent"
    );
    let services = manager.services.lock().await;
    let current_web_controller = match &services
        .get(&web_key)
        .expect("healthy dependent remains loaded")
        .runtime_state
    {
        ServiceRuntime::Controller(controller) => controller.clone(),
        ServiceRuntime::None => panic!("healthy dependent must remain active"),
    };
    assert!(Arc::ptr_eq(&active_web_controller, &current_web_controller));
    assert!(matches!(
        services
            .get(&ServiceKey::new(instance_id, "runtime"))
            .expect("stopped dependency projection remains")
            .runtime_state,
        ServiceRuntime::None
    ));
    drop(services);
    assert!(Arc::ptr_eq(
        &active_domain_index,
        &manager.publication.domain_index().snapshot()
    ));
    assert_eq!(*manager.publication.registry().lock().await, active_catalog);
    manager
        .watch_cleanup
        .with_watcher_for_test(&canonical_project, |watcher| {
            assert!(
                watcher
                    .generated_sources
                    .lock()
                    .expect("read generated sources after failed convergence")
                    .contains(&canonical_project.join("config/runtime.json"))
            );
            assert!(
                watcher
                    .generated_directories
                    .contains(&canonical_project.join("config"))
            );
        })
        .await
        .expect("project watcher survives failed generated preparation");
}

#[tokio::test(start_paused = true)]
async fn portful_controller_liveness_does_not_bypass_the_exact_readiness_deadline() {
    let dir = tempdir().expect("create readiness directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    let assigned_port = 41_237;
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "readiness:web",
        RuntimeState {
            pid: Some(42),
            port: Some(assigned_port),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let mut service = test_service(
        test_config_with_domain("readiness", "readiness.localhost"),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(controller),
        dir.path().to_path_buf(),
    );
    service.sticky_port = Some(assigned_port);
    service.health_status = HealthStatus::Starting;
    manager
        .services
        .lock()
        .await
        .insert_display("readiness:web".to_owned(), service);

    let readiness = tokio::spawn({
        let manager = manager.clone();
        async move { manager.wait_for_health("readiness:web", instance_id).await }
    });
    tokio::task::yield_now().await;
    {
        let mut services = manager.services.lock().await;
        let service = services
            .get_display_mut("readiness:web")
            .expect("readiness service remains present");
        service.health_status = HealthStatus::Unhealthy;
        service.health_source = HealthSource::Tcp;
    }
    tokio::time::advance(
        SERVICE_READINESS_TIMEOUT
            .checked_sub(Duration::from_millis(1))
            .expect("readiness timeout exceeds one millisecond"),
    )
    .await;
    assert!(
        !readiness.is_finished(),
        "a failed probe does not end readiness before the overall deadline"
    );

    tokio::time::advance(Duration::from_millis(1)).await;
    let error = readiness
        .await
        .expect("readiness task joins")
        .expect_err("assigned TCP port never became ready");
    let message = format!("{error:#}");
    assert!(message.contains("timed out after 300s"));
    assert!(message.contains("TCP probe on the assigned endpoint"));
    assert!(message.contains("last runtime was running"));
    assert!(!message.contains("41237"));
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("readiness:web")
            .expect("test service")
            .health_status,
        HealthStatus::Unhealthy
    );
    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load persisted readiness failure");
    assert_eq!(persisted.services.len(), 1);
    assert_eq!(persisted.services[0].health_status, HealthStatus::Unhealthy);
}

#[tokio::test(start_paused = true)]
async fn exact_deadline_rechecks_controller_readiness() {
    let dir = tempdir().expect("create worker readiness directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    let controller = Arc::new(Mutex::new(MockController::new(
        "readiness:worker",
        RuntimeState {
            pid: Some(42),
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Unknown,
        },
    )));
    let runtime_controller: Arc<Mutex<dyn ServiceController>> = controller.clone();
    let mut service = test_service(
        LocaldConfig::default(),
        ServiceConfig::Typed(TypedServiceConfig::Worker(
            locald_core::config::WorkerServiceConfig::default(),
        )),
        ServiceRuntime::Controller(runtime_controller),
        dir.path().to_path_buf(),
    );
    service.health_status = HealthStatus::Starting;
    manager
        .services
        .lock()
        .await
        .insert_display("readiness:worker".to_owned(), service);

    let readiness = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager
                .wait_for_health("readiness:worker", instance_id)
                .await
        }
    });
    tokio::task::yield_now().await;
    tokio::time::advance(
        SERVICE_READINESS_TIMEOUT
            .checked_sub(Duration::from_millis(250))
            .expect("readiness timeout exceeds the final interval"),
    )
    .await;
    assert!(
        !readiness.is_finished(),
        "unowned process remains pending before the deadline"
    );
    controller.lock().await.owned_process_id = Some(42);

    tokio::time::advance(Duration::from_millis(250)).await;
    readiness
        .await
        .expect("readiness task joins")
        .expect("final controller observation satisfies readiness");
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("readiness:worker")
            .expect("test service")
            .health_status,
        HealthStatus::Healthy
    );
}

#[tokio::test]
async fn site_controller_failure_is_an_immediate_readiness_failure() {
    let dir = tempdir().expect("create site readiness directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "readiness:site",
        RuntimeState {
            pid: None,
            port: Some(41_238),
            status: ServiceState::Running,
            health_status: HealthStatus::Unhealthy,
        },
    )));
    let mut service = test_service(
        LocaldConfig::default(),
        ServiceConfig::Typed(TypedServiceConfig::Site(
            locald_core::config::SiteServiceConfig::default(),
        )),
        ServiceRuntime::Controller(controller),
        dir.path().to_path_buf(),
    );
    service.sticky_port = Some(41_238);
    service.health_status = HealthStatus::Starting;
    manager
        .services
        .lock()
        .await
        .insert_display("readiness:site".to_owned(), service);

    let error = manager
        .wait_for_health("readiness:site", instance_id)
        .await
        .expect_err("failed site build must not become ready");
    assert!(format!("{error:#}").contains("controller reported unhealthy"));
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("readiness:site")
            .expect("test service")
            .health_status,
        HealthStatus::Unhealthy
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("readiness:site")
            .expect("test service")
            .health_source,
        HealthSource::Tcp,
        "terminal combined readiness records its endpoint contract"
    );
}

#[tokio::test]
async fn notify_cannot_bypass_authoritative_readiness() {
    let dir = tempdir().expect("create notify readiness directory");
    let manager = readiness_test_manager(dir.path());
    let pid = std::process::id();
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "readiness:web",
        RuntimeState {
            pid: Some(pid),
            port: Some(41_239),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let explicit = ServiceConfig::Legacy(ExecServiceConfig {
        common: locald_core::config::CommonServiceConfig {
            health_check: Some(locald_core::config::HealthCheckConfig::Command(
                "true".to_owned(),
            )),
            ..locald_core::config::CommonServiceConfig::default()
        },
        ..ExecServiceConfig::default()
    });
    let mut service = test_service(
        LocaldConfig::default(),
        explicit,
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

    manager.handle_notify(pid).await;
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("readiness:web")
            .expect("test service")
            .health_status,
        HealthStatus::Starting,
        "notify cannot override an explicit readiness check"
    );

    manager
        .services
        .lock()
        .await
        .get_display_mut("readiness:web")
        .expect("notify readiness service")
        .service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    manager.handle_notify(pid).await;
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
    drop(services);

    manager
        .services
        .lock()
        .await
        .get_display_mut("readiness:web")
        .expect("notify readiness service remains present")
        .health_status = HealthStatus::Unhealthy;
    manager.handle_notify(pid).await;
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("readiness:web")
            .expect("test service")
            .health_status,
        HealthStatus::Unhealthy,
        "notify cannot revive terminal readiness"
    );
}

#[tokio::test]
async fn agent_inspect_does_not_treat_a_non_git_replacement_as_the_stale_git_instance() {
    let dir = tempdir().expect("create Git-to-non-Git replacement directory");
    let project_path = dir.path().join("agent-origin-replacement");
    std::fs::create_dir(&project_path).expect("create original Git project");
    git(&project_path, &["init"]);
    std::fs::write(
        project_path.join("locald.toml"),
        "[project]\nname = \"agent-origin-replacement\"\n",
    )
    .expect("write original config");
    let (manager, historical_instance, _) =
        availability_manager(dir.path(), &project_path, "agent-origin-replacement").await;

    std::fs::remove_dir_all(project_path.join(".git")).expect("remove Git identity");
    let unbound = test_agent_context(&project_path, "non-Git replacement conversation");
    let status = manager
        .agent_inspect_project(&unbound)
        .await
        .expect("inspect non-Git replacement");
    assert_eq!(status.registration, AgentProjectRegistration::Unregistered);
    assert_eq!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .agent_binding(&unbound.conversation),
        None
    );

    let bound = test_agent_context(&project_path, "historical Git conversation");
    {
        let mut registry = manager.publication.registry().lock().await;
        let mut candidate = registry.clone();
        candidate
            .bind_agent_conversation(bound.conversation.clone(), historical_instance)
            .expect("bind historical Git conversation");
        registry
            .commit_candidate(candidate)
            .await
            .expect("publish historical Git binding");
    }
    let error = manager
        .agent_inspect_project(&bound)
        .await
        .expect_err("non-Git replacement cannot inherit a Git conversation binding");
    assert!(format!("{error:#}").contains("cannot silently retarget"));
}

#[tokio::test]
async fn agent_inspect_binding_commit_does_not_recreate_a_forgotten_project() {
    let dir = tempdir().expect("create inspect-forget race directory");
    let project_path = dir.path().join("agent-inspect-forget-race");
    std::fs::create_dir(&project_path).expect("create inspect-forget project");
    git(&project_path, &["init"]);
    std::fs::write(
        project_path.join("locald.toml"),
        "[project]\nname = \"agent-inspect-forget-race\"\n",
    )
    .expect("write inspect-forget config");
    let (manager, instance_id, _) =
        availability_manager(dir.path(), &project_path, "agent-inspect-forget-race").await;
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("capture inspect discovery before forget");
    let context = test_agent_context(&project_path, "inspect-forget conversation");

    {
        let mut registry = manager.publication.registry().lock().await;
        let mut candidate = registry.clone();
        assert!(
            candidate
                .unregister_project(&project_path)
                .expect("forget inspected project")
        );
        registry
            .commit_candidate(candidate)
            .await
            .expect("publish project forget");
    }

    assert!(
        !manager
            .reconcile_and_bind_agent_conversation(&context.conversation, &discovery, instance_id,)
            .await
            .expect("recheck captured inspect target"),
        "inspection reports the forgotten project as unregistered"
    );
    let registry = manager.publication.registry().lock().await;
    assert!(!registry.instances.contains_key(&instance_id));
    assert_eq!(registry.agent_binding(&context.conversation), None);
}

#[tokio::test]
async fn agent_ensure_registers_binds_renews_and_returns_only_semantic_state() {
    let dir = tempdir().expect("create agent ensure directory");
    let project_path = dir.path().join("agent-ensure");
    std::fs::create_dir(&project_path).expect("create agent ensure project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "agent-ensure"
domain = "agent-ensure.localhost"

[services.web]
command = "unused-by-test-factory"
health_check = "true"
"#,
    )
    .expect("write agent ensure config");
    let mut manager = unregistered_availability_manager(dir.path());
    manager.factories.insert(
        0,
        MockServiceFactory::retrying_readiness(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    manager.set_https_port(Some(8443)).await;
    let first = test_agent_context(&project_path, "first private conversation");

    let before = manager
        .agent_inspect_project(&first)
        .await
        .expect("inspect unregistered project");
    assert_eq!(before.registration, AgentProjectRegistration::Unregistered);
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .is_empty()
    );

    let status = manager
        .agent_ensure_project(&first, Some("/agent/bin:/usr/bin".to_owned()))
        .await
        .expect("ensure ambient agent project");
    assert_eq!(status.registration, AgentProjectRegistration::Registered);
    assert_eq!(status.urls, vec!["https://agent-ensure.localhost:8443"]);
    assert_eq!(status.services.len(), 1);
    assert_eq!(status.services[0].name, "web");
    assert_eq!(status.services[0].status, ServiceState::Running);
    assert_eq!(status.services[0].health_status, HealthStatus::Healthy);
    assert_eq!(
        status.services[0].url.as_deref(),
        Some("https://agent-ensure.localhost:8443")
    );

    let instance_id = manager
        .publication
        .registry()
        .lock()
        .await
        .agent_binding(&first.conversation)
        .expect("conversation is durably bound");
    let snapshot = manager
        .availability
        .load(instance_id)
        .await
        .expect("load agent availability")
        .snapshot()
        .await
        .expect("read agent availability");
    assert_eq!(snapshot.trusted_launch_path(), Some("/agent/bin:/usr/bin"));
    assert_eq!(
        snapshot
            .demands()
            .iter()
            .filter(|lease| lease.kind() == DemandKind::AgentConversation)
            .count(),
        1
    );

    let reopened = reopen_availability_manager_with_clock(
        dir.path(),
        dir.path().join("availability-data"),
        SharedAvailabilityClock::system(),
    )
    .await;
    let reopened_status = reopened
        .agent_inspect_project(&first)
        .await
        .expect("inspect the same conversation after daemon restart");
    assert_eq!(
        reopened_status.registration,
        AgentProjectRegistration::Registered
    );
    assert_eq!(
        reopened
            .publication
            .registry()
            .lock()
            .await
            .agent_binding(&first.conversation),
        Some(instance_id),
        "conversation binding survives a fresh daemon catalog load"
    );
    drop(reopened);

    manager
        .availability
        .load(instance_id)
        .await
        .expect("load availability for safe error projection")
        .record_convergence_error(
            "service failed on port 54321 with PID 123 and private instance details".to_owned(),
        )
        .await
        .expect("record private convergence diagnostic");
    let failed_status = manager
        .agent_inspect_project(&first)
        .await
        .expect("inspect privacy-safe convergence failure");
    let projected_error = failed_status
        .availability
        .and_then(|availability| availability.last_error)
        .expect("project convergence error");
    assert_eq!(
        projected_error,
        "The last project convergence attempt failed; inspect the project logs for details."
    );
    assert!(!projected_error.contains("54321"));
    assert!(!projected_error.contains("PID 123"));

    manager
        .agent_ensure_project(&first, Some("/untrusted/replacement".to_owned()))
        .await
        .expect("renew the same agent owner");
    let second = test_agent_context(&project_path, "second private conversation");
    manager
        .agent_ensure_project(&second, Some("/another/seed".to_owned()))
        .await
        .expect("ensure an independent agent owner");
    let snapshot = manager
        .availability
        .load(instance_id)
        .await
        .expect("reload agent availability")
        .snapshot()
        .await
        .expect("read renewed agent availability");
    assert_eq!(
        snapshot.trusted_launch_path(),
        Some("/agent/bin:/usr/bin"),
        "agent context seeds PATH once and never replaces known-good launch context"
    );
    assert_eq!(
        snapshot
            .demands()
            .iter()
            .filter(|lease| lease.kind() == DemandKind::AgentConversation)
            .count(),
        2,
        "separate conversations retain independent demand owners"
    );

    let encoded = serde_json::to_value(&status).expect("serialize agent status");
    fn assert_safe_keys(value: &serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                for (key, child) in object {
                    assert!(
                        ![
                            "pid",
                            "port",
                            "instance_id",
                            "project_instance_id",
                            "demand_id",
                            "activity_generation"
                        ]
                        .contains(&key.as_str()),
                        "agent projection exposes forbidden key `{key}`"
                    );
                    assert_safe_keys(child);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    assert_safe_keys(item);
                }
            }
            _ => {}
        }
    }
    assert_safe_keys(&encoded);
    let encoded = encoded.to_string();
    assert!(!encoded.contains("first private conversation"));
    assert!(encoded.contains("https://agent-ensure.localhost:8443"));

    let other_path = dir.path().join("other-agent-project");
    std::fs::create_dir(&other_path).expect("create conflicting project");
    std::fs::write(
        other_path.join("locald.toml"),
        "[project]\nname = \"other-agent-project\"\n",
    )
    .expect("write conflicting config");
    let conflicting = test_agent_context(&other_path, "first private conversation");
    let error = manager
        .agent_inspect_project(&conflicting)
        .await
        .expect_err("conversation cannot silently retarget");
    assert!(format!("{error:#}").contains("cannot silently retarget"));
}

#[tokio::test]
async fn ensure_project_surfaces_the_exact_readiness_timeout() {
    let dir = tempdir().expect("create timed EnsureProject directory");
    let project_path = dir.path().join("timed-ensure-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "timed-ensure").await;
    manager.set_http_port(Some(80)).await;
    manager.set_https_port(Some(443)).await;
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "timed-ensure"
domain = "timed-ensure.localhost"

[services.web]
command = "unused-by-test-factory"
health_check = "false"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write timed EnsureProject config");
    let creates = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retrying_readiness(creates.clone(), Arc::new(AtomicUsize::new(0))),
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
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            if creates.load(Ordering::SeqCst) == 1
                && manager
                    .services
                    .lock()
                    .await
                    .get_display("timed-ensure:web")
                    .is_some_and(|service| service.health_status == HealthStatus::Starting)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("EnsureProject reaches readiness polling");
    tokio::time::pause();
    let former_deadline = Duration::from_secs(30);
    tokio::time::advance(former_deadline).await;
    assert!(
        !ensure.is_finished(),
        "a normal cold build may continue beyond the former 30-second deadline"
    );
    tokio::time::advance(
        SERVICE_READINESS_TIMEOUT
            .checked_sub(former_deadline)
            .expect("service readiness exceeds the former deadline"),
    )
    .await;
    let error = ensure
        .await
        .expect("join timed EnsureProject")
        .expect_err("unbound assigned endpoint times out");
    assert!(
        format!("{error:#}").contains("timed out after 300s"),
        "unexpected readiness failure: {error:#}"
    );
    assert!(
        manager
            .ensure_project_superseded_result(&project_path, &error)
            .await
            .expect("classify readiness failure")
            .is_none(),
        "a genuine readiness failure remains distinct from lifecycle supersession"
    );

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load timed EnsureProject availability");
    assert!(
        availability
            .desired_up()
            .await
            .expect("timed EnsureProject remains desired up")
    );
    assert!(
        availability
            .snapshot()
            .await
            .expect("read timed EnsureProject failure")
            .last_convergence_error()
            .is_some_and(|message| message.contains("timed out after 300s"))
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("timed-ensure:web")
            .expect("test service")
            .health_status,
        HealthStatus::Starting,
        "a live owned runtime remains eligible to finish after the caller's deadline"
    );
}

#[tokio::test]
async fn invalid_readiness_contract_fails_before_controller_creation() {
    let dir = tempdir().expect("create invalid readiness directory");
    let project_path = dir.path().join("invalid-readiness-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "invalid-readiness").await;
    tokio::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "invalid-readiness"
domain = "invalid-readiness.localhost"

[services.web]
command = "ignored by readiness fixture"
health_check = { type = "command" }

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .await
    .expect("write invalid readiness config");
    let creates = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retrying_readiness(creates.clone(), Arc::new(AtomicUsize::new(0))),
    );

    let error = manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect_err("incomplete command readiness must fail");
    let message = format!("{error:#}");
    assert!(
        message.contains("requires `command`"),
        "unexpected invalid readiness error: {message}"
    );
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    assert!(
        manager
            .get_service_controller("invalid-readiness:web")
            .await
            .is_none(),
        "invalid readiness cannot create or start a controller"
    );

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load invalid readiness availability");
    assert!(
        availability
            .desired_up()
            .await
            .expect("invalid readiness preserves desired availability")
    );
    assert!(
        availability
            .snapshot()
            .await
            .expect("read invalid readiness convergence error")
            .last_convergence_error()
            .is_some_and(|message| message.contains("requires `command`"))
    );
}

#[tokio::test]
async fn prepublication_plan_covers_dot_env_changes_and_dependents() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("reload-project");
    let registry = Arc::new(Mutex::new(Registry::default()));
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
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
    let previous_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "reload"
domain = "first.localhost"

[services.db]
type = "worker"
command = "old-db"

[services.db.env]
TOKEN = "stable"

[services.web]
type = "worker"
command = "web"
depends_on = ["db"]

[services.web.env]
TOKEN = "stable"

[services.api]
type = "worker"
command = "api"
"#,
    )
    .expect("parse previous config");
    let next_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "reload"
domain = "second.localhost"

[services.db]
type = "worker"
command = "new-db"

[services.db.env]
TOKEN = "stable"

[services.web]
type = "worker"
command = "web"
depends_on = ["db"]

[services.web.env]
TOKEN = "stable"

[services.api]
type = "worker"
command = "api"
"#,
    )
    .expect("parse next config");
    let running_state = RuntimeState {
        pid: Some(42),
        port: None,
        status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    };
    {
        let mut services = manager.services.lock().await;
        for (name, token) in [("db", "stable"), ("web", "stable"), ("api", "old")] {
            let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
                MockController::new(format!("reload:{name}"), running_state.clone()),
            ));
            let mut service = test_service(
                previous_config.clone(),
                previous_config.services[name].clone(),
                ServiceRuntime::Controller(controller),
                project_path.clone(),
            );
            service
                .resolved_env
                .insert("TOKEN".to_owned(), token.to_owned());
            services.insert_display(format!("reload:{name}"), service);
        }
    }
    let desired_service_names = next_config
        .services
        .keys()
        .map(|name| test_service_key(test_instance_id(), name))
        .collect::<HashSet<_>>();
    let dot_env_vars = HashMap::from([("TOKEN".to_owned(), "new".to_owned())]);

    let plan = manager
        .prepublication_stop_plan(
            test_instance_id(),
            &next_config,
            manager.publication.domain_index().snapshot(),
            &dot_env_vars,
            None,
            PrepublicationStopOptions {
                sorted_services: &["db".to_owned(), "web".to_owned(), "api".to_owned()],
                desired_service_names: &desired_service_names,
                readiness_probe_budget: SERVICE_READINESS_TIMEOUT,
                project_path: &project_path,
            },
        )
        .await
        .expect("build prepublication plan");

    assert!(plan.removed_service_names.is_empty());
    assert_eq!(
        plan.restart_service_names,
        ["api", "web", "db"].map(|name| test_service_key(test_instance_id(), name))
    );
    assert!(plan.reusable_service_envs.is_empty());
}

#[tokio::test]
async fn prepublication_plan_uses_candidate_semantic_origin() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("origin-reload-project");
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
    manager.set_https_port(Some(443)).await;
    let previous_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "reload"
domain = "first.localhost"

[services.web]
type = "site"
path = "public"

[services.web.env]
PUBLIC_ORIGIN = "${services.web.origin}"
"#,
    )
    .expect("parse previous config");
    let next_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "reload"
domain = "second.localhost"

[services.web]
type = "site"
path = "public"

[services.web.env]
PUBLIC_ORIGIN = "${services.web.origin}"
"#,
    )
    .expect("parse next config");
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind healthy service port");
    let service_port = listener.local_addr().expect("read service port").port();
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "reload:web",
        RuntimeState {
            pid: Some(42),
            port: Some(service_port),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let mut service = test_service(
        previous_config,
        next_config.services["web"].clone(),
        ServiceRuntime::Controller(controller),
        project_path.clone(),
    );
    service.resolved_env.insert(
        "PUBLIC_ORIGIN".to_owned(),
        "https://first.localhost".to_owned(),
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
            Arc::clone(&candidate_domain_index),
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
        .expect("build semantic-origin transition plan");

    assert_eq!(
        plan.restart_service_names,
        [test_service_key(test_instance_id(), "web")]
    );
    assert!(plan.reusable_service_envs.is_empty());

    manager
        .services
        .lock()
        .await
        .get_display_mut("reload:web")
        .expect("loaded web service")
        .resolved_env
        .insert(
            "PUBLIC_ORIGIN".to_owned(),
            "https://second.localhost".to_owned(),
        );
    let reuse_plan = manager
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
        .expect("build reusable semantic-origin transition plan");

    assert!(reuse_plan.restart_service_names.is_empty());
    assert_eq!(
        reuse_plan
            .reusable_service_envs
            .get(&test_service_key(test_instance_id(), "web"))
            .and_then(|env| env.get("PUBLIC_ORIGIN"))
            .map(String::as_str),
        Some("https://second.localhost")
    );
}

#[tokio::test]
async fn verbose_boot_logs_are_filtered_by_project_instance() {
    let dir = tempdir().expect("create temporary directory");
    let manager = readiness_test_manager(dir.path());
    let target_instance = test_instance_id();
    let foreign_instance = alternate_test_instance_id();
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);
    let _forwarder = manager.forward_boot_logs_for_instance(target_instance, event_tx);

    manager
        .instance_log_sender()
        .send(InstanceLogEntry {
            instance_id: foreign_instance,
            entry: LogEntry {
                timestamp: 1,
                service: "app:web".to_owned(),
                instance_id: Some(foreign_instance),
                service_name: Some("web".to_owned()),
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: "foreign".to_owned(),
            },
        })
        .expect("foreign log has a subscriber");
    manager
        .instance_log_sender()
        .send(InstanceLogEntry {
            instance_id: target_instance,
            entry: LogEntry {
                timestamp: 2,
                service: "app:web".to_owned(),
                instance_id: Some(target_instance),
                service_name: Some("web".to_owned()),
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stderr,
                message: "target".to_owned(),
            },
        })
        .expect("target log has a subscriber");

    let event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("target log is forwarded")
        .expect("boot event channel remains open");
    assert!(matches!(
        event,
        BootEvent::Log {
            id,
            line,
            stream: locald_core::ipc::LogStream::Stderr,
        } if id == "app:web" && line == "target"
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(25), event_rx.recv())
            .await
            .is_err(),
        "the foreign instance log is never forwarded"
    );
}

#[tokio::test]
async fn service_env_rejects_a_foreign_instance_dependency() {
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
    let first_instance = test_instance_id();
    let second_instance = alternate_test_instance_id();
    let mut config = config_with_services(
        ProjectConfig {
            name: "app".to_owned(),
            ..Default::default()
        },
        &["web", "db"],
    );
    let ServiceConfig::Legacy(web_config) = config
        .services
        .get_mut("web")
        .expect("web service configuration")
    else {
        panic!("web is a legacy exec service");
    };
    web_config
        .common
        .env
        .insert("DEPENDENCY_URL".to_owned(), "${services.db.url}".to_owned());
    let web_service_config = config.services["web"].clone();
    let db_service_config = config.services["db"].clone();
    let mut web_service = test_service(
        config.clone(),
        web_service_config,
        ServiceRuntime::None,
        dir.path().join("first"),
    );
    web_service.instance_id = first_instance;
    let db_controller: Arc<Mutex<dyn ServiceController>> =
        Arc::new(Mutex::new(MockController::new(
            "app:db",
            RuntimeState {
                pid: Some(42),
                port: Some(5432),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )));
    let mut db_service = test_service(
        config,
        db_service_config,
        ServiceRuntime::Controller(db_controller),
        dir.path().join("second"),
    );
    db_service.instance_id = second_instance;
    {
        let mut services = manager.services.lock().await;
        services.insert_display("app:web", web_service);
        services.insert_display("app:db", db_service);
    }

    let error = manager
        .get_service_env("app:web")
        .await
        .expect_err("foreign dependency must not enter the command environment");
    assert!(error.to_string().contains("belongs to project instance"));
    assert!(error.to_string().contains(&first_instance.to_string()));
    assert!(error.to_string().contains(&second_instance.to_string()));
}

#[tokio::test]
async fn stopped_controller_drops_inflight_metrics() {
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

    let metrics_task = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager.collect_metrics().await;
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
        .await
        .expect("metrics collection starts");
    manager
        .services
        .lock()
        .await
        .get_display_mut("app:web")
        .expect("loaded service")
        .runtime_state = ServiceRuntime::None;
    release.notify_one();
    metrics_task.await.expect("metrics task");

    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}
