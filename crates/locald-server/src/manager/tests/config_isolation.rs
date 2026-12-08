#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::super::*;
use super::support::*;
use locald_core::config::{ExecServiceConfig, ServiceConfig};
use locald_core::registry::Registry;
use locald_core::service::RuntimeState;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::{Mutex, Notify};

#[test]
fn prepared_catalog_rebase_preserves_other_project_and_initial_non_git_identity() {
    let directory = tempdir().expect("fixture directory");
    let original = Registry::with_path(directory.path().join("catalog.json"));
    let discovery = ProjectDiscovery::NonGit {
        project_root: directory.path().join("waiting"),
    };
    let config = test_config_with_domain("waiting", "waiting.localhost");
    let mut prepared = original.clone();
    let waiting = prepared
        .register_project(discovery.clone(), Some("waiting".into()))
        .expect("prepare waiting project");
    let claims = ProcessManager::build_domain_claims(waiting, &config, None).unwrap();
    prepared
        .replace_configuration_projection(waiting, claims, [])
        .unwrap();

    let mut current = original.clone();
    let independent = current
        .register_project(
            ProjectDiscovery::NonGit {
                project_root: directory.path().join("independent"),
            },
            Some("independent".into()),
        )
        .unwrap();
    let independent_config = test_config_with_domain("independent", "independent.localhost");
    let independent_claims =
        ProcessManager::build_domain_claims(independent, &independent_config, None).unwrap();
    current
        .replace_configuration_projection(independent, independent_claims, [])
        .unwrap();
    let independent_before = current.instances[&independent].clone();

    let rebased = ProcessManager::rebase_prepared_config_catalog(
        &original, &prepared, &current, discovery, waiting, &config, None, None, None, false,
    )
    .expect("rebase independent publication");
    assert_eq!(rebased.instances[&independent], independent_before);
    assert_eq!(
        rebased.configuration_revision(waiting),
        prepared.configuration_revision(waiting)
    );
    assert_eq!(
        rebased.instances[&waiting].project_id,
        prepared.instances[&waiting].project_id
    );
    assert_eq!(rebased.instances.len(), 2);
    assert_eq!(
        rebased.domain_index().domains_for_instance(independent),
        current.domain_index().domains_for_instance(independent)
    );
}

#[test]
fn prepared_catalog_rebase_rejects_changed_project_generation() {
    let directory = tempdir().expect("fixture directory");
    let mut original = Registry::with_path(directory.path().join("catalog.json"));
    let discovery = ProjectDiscovery::NonGit {
        project_root: directory.path().join("project"),
    };
    let config = test_config_with_domain("project", "project.localhost");
    let instance = original
        .register_project(discovery.clone(), Some("project".into()))
        .unwrap();
    let claims = ProcessManager::build_domain_claims(instance, &config, None).unwrap();
    let mut prepared = original.clone();
    prepared
        .replace_configuration_projection(instance, claims.clone(), [])
        .unwrap();
    let mut current = original.clone();
    current
        .replace_configuration_projection(instance, claims, [])
        .unwrap();

    let error = ProcessManager::rebase_prepared_config_catalog(
        &original, &prepared, &current, discovery, instance, &config, None, None, None, false,
    )
    .expect_err("stale project preparation must be rejected");
    assert!(error.to_string().contains("project configuration changed"));
}

#[tokio::test]
async fn independent_persistence_completes_while_required_ownership_read_waits() {
    let directory = tempdir().expect("fixture directory");
    let manager = unregistered_availability_manager(directory.path());
    let waiting = uuid::Uuid::new_v4()
        .to_string()
        .parse::<ProjectInstanceId>()
        .unwrap();
    let independent = uuid::Uuid::new_v4()
        .to_string()
        .parse::<ProjectInstanceId>()
        .unwrap();
    let waiting_key = ServiceKey::new(waiting, "web");
    let independent_key = ServiceKey::new(independent, "web");
    let identity = test_process_identity(1234, 32001, "/fixture/owned-process");
    let mut waiting_controller = MockController::new(
        "waiting:web",
        RuntimeState {
            pid: Some(32001),
            port: Some(32002),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    );
    waiting_controller.owned_process_id = Some(32001);
    waiting_controller.process_identity = Some(identity.clone());
    let waiting_controller: Arc<Mutex<dyn ServiceController>> =
        Arc::new(Mutex::new(waiting_controller));
    let independent_controller: Arc<Mutex<dyn ServiceController>> =
        Arc::new(Mutex::new(MockController::new(
            "independent:web",
            RuntimeState {
                pid: Some(32003),
                port: Some(32004),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
            },
        )));
    for (instance, key, name, controller) in [
        (
            waiting,
            waiting_key.clone(),
            "waiting",
            waiting_controller.clone(),
        ),
        (
            independent,
            independent_key.clone(),
            "independent",
            independent_controller,
        ),
    ] {
        let mut service = test_service(
            test_config_with_domain(name, &format!("{name}.localhost")),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::Controller(controller),
            directory.path().join(name),
        );
        service.instance_id = instance;
        manager.services.lock().await.insert(key, service);
    }
    manager
        .persist_state_checked()
        .await
        .expect("record known ownership");
    let held_controller = waiting_controller.lock().await;
    let required_waiting = manager.persist_state_for_instance_checked(Some(waiting));
    tokio::pin!(required_waiting);
    assert!(
        futures_util::poll!(&mut required_waiting).is_pending(),
        "the waiting project's required ownership read is in flight"
    );
    tokio::time::timeout(
        Duration::from_secs(1),
        manager.persist_state_for_instance_checked(Some(independent)),
    )
    .await
    .expect("independent publication must not wait for busy controller")
    .expect("persist independent project");
    let state = manager.services.state_manager().load().await.unwrap();
    let retained = state
        .services
        .iter()
        .find(|service| service.service_key.as_ref() == Some(&waiting_key))
        .unwrap();
    assert_eq!(retained.pid, Some(32001));
    assert_eq!(retained.process_identity.as_ref(), Some(&identity));
    assert!(
        state
            .services
            .iter()
            .any(|service| service.service_key.as_ref() == Some(&independent_key))
    );
    drop(held_controller);
    required_waiting
        .await
        .expect("waiting ownership read finishes after release");
}

#[tokio::test]
async fn busy_controller_cannot_reuse_another_generations_ownership() {
    let directory = tempdir().expect("fixture directory");
    let manager = unregistered_availability_manager(directory.path());
    let instance = uuid::Uuid::new_v4()
        .to_string()
        .parse::<ProjectInstanceId>()
        .unwrap();
    let key = ServiceKey::new(instance, "web");
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "project:web",
        RuntimeState {
            pid: Some(32001),
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let mut service = test_service(
        test_config_with_domain("project", "project.localhost"),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(controller.clone()),
        directory.path().join("project"),
    );
    service.instance_id = instance;
    manager.services.lock().await.insert(key.clone(), service);
    manager.persist_state_checked().await.unwrap();
    let held_controller = controller.lock().await;
    let required = manager.persist_state_for_instance_checked(Some(instance));
    tokio::pin!(required);
    assert!(futures_util::poll!(&mut required).is_pending());
    manager
        .services
        .lock()
        .await
        .get_mut(&key)
        .unwrap()
        .controller_generation += 1;
    let error = manager
        .persist_state_checked()
        .await
        .expect_err("must not invent ownership for unseen generation");
    assert!(error.to_string().contains("no ownership snapshot"));
    let state = manager.services.state_manager().load().await.unwrap();
    assert_eq!(
        state.services[0].pid,
        Some(32001),
        "failed observation must preserve the durable evidence"
    );
    drop(held_controller);
    let error = required
        .await
        .expect_err("late required snapshot cannot cross controller generation");
    assert!(error.to_string().contains("changed controller"));
}

#[tokio::test]
async fn another_project_finishes_while_controller_preparation_is_held() {
    let directory = tempdir().expect("fixture directory");
    let waiting_path = directory.path().join("waiting");
    let independent_path = directory.path().join("independent");
    std::fs::create_dir(&waiting_path).unwrap();
    std::fs::create_dir(&independent_path).unwrap();
    write_availability_worker_config(&waiting_path, "waiting", "waiting.localhost", &["web"]);
    write_availability_worker_config(
        &independent_path,
        "independent",
        "independent.localhost",
        &["web"],
    );
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut manager = unregistered_availability_manager(directory.path());
    manager.factories.insert(
        0,
        MockServiceFactory::first_prepare_delay(
            Arc::new(AtomicUsize::new(0)),
            entered.clone(),
            release.clone(),
        ),
    );
    let manager = Arc::new(manager);
    let waiting = tokio::spawn({
        let manager = manager.clone();
        async move { manager.apply_config(waiting_path, None, false).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, entered.notified())
        .await
        .expect("waiting project entered preparation");
    tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        manager.apply_config(independent_path, None, false),
    )
    .await
    .expect("independent project must finish before releasing waiting preparation")
    .expect("independent project becomes ready");
    assert!(
        !waiting.is_finished(),
        "the held project has not been released"
    );
    let persisted = manager.services.state_manager().load().await.unwrap();
    assert!(
        persisted
            .services
            .iter()
            .any(|service| service.name == "independent:web"
                && service.status == ServiceState::Running
                && service.process_identity.is_some())
    );
    assert!(
        persisted
            .services
            .iter()
            .any(|service| service.name == "waiting:web" && service.pid.is_none()),
        "retain the preparing controller's observed state"
    );
    release.notify_one();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        manager.publication.registry().lock().await.instances.len(),
        2
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_verifies_more_than_inspection_limit_projects_with_missing_checkouts() {
    let directory = tempdir().expect("create large catalog fixture");
    let root = std::fs::canonicalize(directory.path()).expect("canonicalize fixture root");
    let clock = FakeAvailabilityClock::new(1_796_350_000);
    let mut manager = ProcessManager::new_with_availability_data_dir_and_clock(
        root.join("notify.sock"),
        Arc::new(StateManager::with_path(root.join("state.json"))),
        Arc::new(Mutex::new(Registry::with_path(root.join("catalog.json")))),
        Arc::new(Mutex::new(AttachmentStore::new(
            root.join("attachments.json"),
        ))),
        None,
        root.join("availability-data"),
        SharedAvailabilityClock::new(clock.clone()),
    )
    .expect("create initial large catalog manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    manager.factories.insert(
        0,
        MockServiceFactory::lifecycle_recording(
            Arc::new(StdMutex::new(Vec::new())),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    // Build 18 catalogued projects (well above INSPECTION_LIMIT = 8):
    // - 10 idle/paused Missing checkouts
    // - 2 AlwaysOn Missing checkouts (1 non-Git to return later, 1 Git to be replaced)
    // - 4 active AlwaysOn apps
    // - 2 active paused apps
    let mut missing_idle = Vec::new();
    let mut active_always_on = Vec::new();
    let mut active_paused = Vec::new();

    for index in 0..10 {
        let name = format!("missing-idle-{index:02}");
        let path = root.join(&name);
        std::fs::create_dir(&path).unwrap();
        write_availability_worker_config(&path, &name, &format!("{name}.localhost"), &["web"]);
        manager
            .apply_config(path.clone(), None, false)
            .await
            .unwrap();
        let (instance_id, _) = manager
            .required_availability_instance_for_path(&path)
            .await
            .unwrap();
        if index % 2 == 0 {
            manager.project_pause_availability(&path).await.unwrap();
        } else {
            let mut availability =
                AvailabilityStore::load(&root.join("availability-data"), instance_id)
                    .await
                    .unwrap();
            availability
                .apply_batch(
                    &AvailabilityBatch::new(clock.time())
                        .with_operation(AvailabilityBatchOperation::Initialize),
                )
                .await
                .unwrap();
        }
        missing_idle.push((instance_id, path, index % 2 == 0));
    }

    let missing_returning_path = root.join("missing-always-on-return");
    std::fs::create_dir(&missing_returning_path).unwrap();
    write_availability_worker_config(
        &missing_returning_path,
        "missing-always-on-return",
        "missing-always-on-return.localhost",
        &["web"],
    );
    manager
        .apply_config(missing_returning_path.clone(), None, false)
        .await
        .unwrap();
    manager
        .project_set_always_on(&missing_returning_path, true)
        .await
        .unwrap();
    let (missing_returning_id, _) = manager
        .required_availability_instance_for_path(&missing_returning_path)
        .await
        .unwrap();

    let missing_git_path = root.join("missing-always-on-git");
    std::fs::create_dir(&missing_git_path).unwrap();
    git(&missing_git_path, &["init", "--quiet"]);
    write_availability_worker_config(
        &missing_git_path,
        "missing-always-on-git",
        "missing-always-on-git.localhost",
        &["web"],
    );
    manager
        .apply_config(missing_git_path.clone(), None, false)
        .await
        .unwrap();
    manager
        .project_set_always_on(&missing_git_path, true)
        .await
        .unwrap();
    let (missing_git_id, _) = manager
        .required_availability_instance_for_path(&missing_git_path)
        .await
        .unwrap();

    for index in 0..4 {
        let name = format!("active-app-{index:02}");
        let path = root.join(&name);
        std::fs::create_dir(&path).unwrap();
        write_availability_worker_config(&path, &name, &format!("{name}.localhost"), &["web"]);
        manager
            .apply_config(path.clone(), None, false)
            .await
            .unwrap();
        manager.project_set_always_on(&path, true).await.unwrap();
        let (instance_id, _) = manager
            .required_availability_instance_for_path(&path)
            .await
            .unwrap();
        active_always_on.push((instance_id, path));
    }

    for index in 0..2 {
        let name = format!("active-paused-{index:02}");
        let path = root.join(&name);
        std::fs::create_dir(&path).unwrap();
        write_availability_worker_config(&path, &name, &format!("{name}.localhost"), &["web"]);
        manager
            .apply_config(path.clone(), None, false)
            .await
            .unwrap();
        manager.project_set_always_on(&path, true).await.unwrap();
        manager.project_pause_availability(&path).await.unwrap();
        let (instance_id, _) = manager
            .required_availability_instance_for_path(&path)
            .await
            .unwrap();
        active_paused.push((instance_id, path));
    }

    manager
        .publication
        .lifecycle_journal()
        .mark_migration_complete(uuid::Uuid::new_v4(), clock.time())
        .await
        .unwrap();
    manager.shutdown().await.unwrap();
    // Mock controllers persist synthetic PIDs (70..) without spawning real OS
    // processes; clear state.json to represent a clean shutdown so Linux
    // kernel threads at those PIDs are not misread as lingering children.
    manager
        .services
        .state_manager()
        .save(&locald_core::state::ServerState::default())
        .await
        .unwrap();

    // Mark the 12 historical checkouts Missing in the persisted catalog and
    // remove their directories, mirroring everyday agent-worktree churn.
    {
        let mut catalog = manager.publication.registry().lock().await;
        for (instance_id, path, _) in &missing_idle {
            let record = catalog.instances.get_mut(instance_id).unwrap();
            record.current_path = None;
            record.presence = CatalogPresence::Missing;
            std::fs::remove_dir_all(path).unwrap();
        }
        for (instance_id, path) in [
            (missing_returning_id, &missing_returning_path),
            (missing_git_id, &missing_git_path),
        ] {
            let record = catalog.instances.get_mut(&instance_id).unwrap();
            record.current_path = None;
            record.presence = CatalogPresence::Missing;
            std::fs::remove_dir_all(path).unwrap();
        }
        catalog.save().await.unwrap();
    }
    drop(manager);

    let mut reopened = reopen_availability_manager_with_clock(
        &root,
        root.join("availability-data"),
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    reopened.factories.insert(
        0,
        MockServiceFactory::lifecycle_recording(
            Arc::new(StdMutex::new(Vec::new())),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    reopened
        .recover_and_migrate_lifecycle_state()
        .await
        .unwrap();
    reopened
        .hydrate_publisher_availability_state()
        .await
        .unwrap();
    reopened.prepare_previous_runtime_recovery().await.unwrap();
    reopened
        .restore_policy_owned_projects(RuntimeRestorePlan)
        .await;

    // Every project (all 18 > INSPECTION_LIMIT) completes verification during
    // startup without hitting "checkout verification is busy".
    for (instance_id, path) in &active_always_on {
        assert!(
            !reopened.project_verification_pending(*instance_id),
            "active app {} stayed pending: {:?}",
            path.display(),
            reopened.project_verification_error(*instance_id)
        );
        assert!(
            reopened.project_runtime_is_ready(*instance_id).await,
            "active app {} should recover immediately at startup",
            path.display()
        );
    }
    for (instance_id, path) in &active_paused {
        assert!(!reopened.project_verification_pending(*instance_id));
        assert!(!reopened.project_runtime_exists(*instance_id).await);
        let status = reopened
            .project_status(path)
            .await
            .unwrap()
            .availability
            .unwrap();
        assert_eq!(status.state, ProjectLifecycleState::Paused);
        assert!(status.paused);
        assert!(status.always_on);
    }
    for (instance_id, path, was_paused) in &missing_idle {
        assert!(
            !reopened.project_verification_pending(*instance_id),
            "missing project {} should clear pending once confirmed absent: {:?}",
            path.display(),
            reopened.project_verification_error(*instance_id)
        );
        let status = reopened
            .project_status(path)
            .await
            .unwrap()
            .availability
            .unwrap();
        assert_eq!(status.state, ProjectLifecycleState::Missing);
        assert_eq!(status.paused, *was_paused);
        assert!(!status.always_on);
        assert!(
            !status
                .reasons
                .iter()
                .any(|reason| reason.code == "project_verification_pending")
        );
    }
    for (instance_id, path) in [
        (missing_returning_id, &missing_returning_path),
        (missing_git_id, &missing_git_path),
    ] {
        assert!(!reopened.project_verification_pending(instance_id));
        let status = reopened
            .project_status(path)
            .await
            .unwrap()
            .availability
            .unwrap();
        assert_eq!(status.state, ProjectLifecycleState::Missing);
        assert!(status.always_on);
        assert!(!status.paused);
    }

    // Idle and paused Missing checkouts must not spawn new inspections on
    // subsequent 30-second maintenance ticks.
    let idle_counts_before = missing_idle
        .iter()
        .map(|(instance_id, _, _)| {
            (
                *instance_id,
                reopened.project_inspection_count(*instance_id),
            )
        })
        .collect::<Vec<_>>();

    // Restore the non-Git AlwaysOn checkout at its exact last-known locator,
    // and place an unrelated replacement Git repo at the Git missing locator.
    std::fs::create_dir(&missing_returning_path).unwrap();
    write_availability_worker_config(
        &missing_returning_path,
        "missing-always-on-return",
        "missing-always-on-return.localhost",
        &["web"],
    );
    std::fs::create_dir(&missing_git_path).unwrap();
    git(&missing_git_path, &["init", "--quiet"]);
    write_availability_worker_config(
        &missing_git_path,
        "missing-always-on-git",
        "missing-always-on-git.localhost",
        &["web"],
    );

    // Background retry dispatch drains one due retry per sweep and schedules
    // the next overdue retry after `AVAILABILITY_BUSY_RETRY_DELAY`.
    clock.advance(Duration::from_secs(30));
    reopened.converge_all_project_availability().await;
    clock.advance(AVAILABILITY_BUSY_RETRY_DELAY);
    reopened.converge_all_project_availability().await;

    for (instance_id, before) in idle_counts_before {
        assert_eq!(
            reopened.project_inspection_count(instance_id),
            before,
            "idle/paused missing checkout {instance_id} should not re-inspect on maintenance ticks"
        );
    }
    assert_eq!(
        reopened.publication.registry().lock().await.instances[&missing_returning_id].presence,
        CatalogPresence::Active
    );
    assert!(
        reopened
            .project_runtime_is_ready(missing_returning_id)
            .await
    );

    // Replacement Git checkout at the missing Git locator must NOT be adopted.
    assert_eq!(
        reopened.publication.registry().lock().await.instances[&missing_git_id].presence,
        CatalogPresence::Missing
    );
    assert!(!reopened.project_runtime_exists(missing_git_id).await);
    assert!(!missing_git_path.join(".git/locald").exists());

    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn config_discovery_succeeds_while_checkout_verification_slots_are_saturated() {
    let directory = tempdir().expect("create separate slot pool fixture");
    let project_path = directory.path().join("fresh");
    std::fs::create_dir(&project_path).unwrap();
    write_availability_worker_config(&project_path, "fresh", "fresh.localhost", &["web"]);
    let mut manager = unregistered_availability_manager(directory.path());
    manager.factories.insert(
        0,
        MockServiceFactory::lifecycle_recording(
            Arc::new(StdMutex::new(Vec::new())),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    // Exhaust all checkout-verification slots to simulate concurrent/stuck inspectors.
    let mut held_permits = Vec::new();
    while let Ok(permit) = manager
        .project_verification
        .checkout_inspection_slots()
        .clone()
        .try_acquire_owned()
    {
        held_permits.push(permit);
    }
    assert_eq!(
        held_permits.len(),
        crate::manager::project_verification::INSPECTION_LIMIT
    );

    tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        manager.apply_config(project_path.clone(), None, false),
    )
    .await
    .expect("foreground configuration must not block behind checkout verification")
    .expect("foreground configuration succeeds while verification slots are full");

    drop(held_permits);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_clears_config_watchers_and_ignores_late_reloads() {
    let directory = tempdir().expect("create watcher shutdown fixture");
    let root = std::fs::canonicalize(directory.path()).expect("canonicalize watcher root");
    let path = root.join("watched-git");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "--quiet"]);
    write_availability_worker_config(&path, "watched-git", "watched-git.localhost", &["web"]);

    let mut manager = unregistered_availability_manager(&root);
    manager.factories.insert(
        0,
        MockServiceFactory::lifecycle_recording(
            Arc::new(StdMutex::new(Vec::new())),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    manager
        .apply_config(path.clone(), None, false)
        .await
        .unwrap();
    manager.watch_config(path.clone()).await;
    assert!(manager.watch_cleanup.has_watcher(&path).await);

    manager.shutdown().await.unwrap();
    assert!(manager.watch_cleanup.watchers_is_empty().await);

    std::fs::remove_dir_all(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "--quiet"]);
    write_availability_worker_config(&path, "watched-git", "watched-git.localhost", &["web"]);

    manager.reload_config(path.clone()).await.unwrap();
    manager
        .reconcile_generated_projection_event(&path, &[path.join("locald.toml")])
        .await;
    assert!(!path.join(".git/locald").exists());
}
