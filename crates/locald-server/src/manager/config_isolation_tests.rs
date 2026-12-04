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
    prepared.replace_configuration_projection(waiting, claims, []).unwrap();

    let mut current = original.clone();
    let independent = current.register_project(ProjectDiscovery::NonGit {
        project_root: directory.path().join("independent"),
    }, Some("independent".into())).unwrap();
    let independent_config = test_config_with_domain("independent", "independent.localhost");
    let independent_claims = ProcessManager::build_domain_claims(independent, &independent_config, None).unwrap();
    current.replace_configuration_projection(independent, independent_claims, []).unwrap();
    let independent_before = current.instances[&independent].clone();

    let rebased = ProcessManager::rebase_prepared_config_catalog(
        &original, &prepared, &current, discovery, waiting, &config, None, None, None, false,
    ).expect("rebase independent publication");
    assert_eq!(rebased.instances[&independent], independent_before);
    assert_eq!(rebased.configuration_revision(waiting), prepared.configuration_revision(waiting));
    assert_eq!(rebased.instances[&waiting].project_id, prepared.instances[&waiting].project_id);
    assert_eq!(rebased.instances.len(), 2);
    assert_eq!(rebased.domain_index().domains_for_instance(independent), current.domain_index().domains_for_instance(independent));
}

#[test]
fn prepared_catalog_rebase_rejects_changed_project_generation() {
    let directory = tempdir().expect("fixture directory");
    let mut original = Registry::with_path(directory.path().join("catalog.json"));
    let discovery = ProjectDiscovery::NonGit { project_root: directory.path().join("project") };
    let config = test_config_with_domain("project", "project.localhost");
    let instance = original.register_project(discovery.clone(), Some("project".into())).unwrap();
    let claims = ProcessManager::build_domain_claims(instance, &config, None).unwrap();
    let mut prepared = original.clone();
    prepared.replace_configuration_projection(instance, claims.clone(), []).unwrap();
    let mut current = original.clone();
    current.replace_configuration_projection(instance, claims, []).unwrap();

    let error = ProcessManager::rebase_prepared_config_catalog(
        &original, &prepared, &current, discovery, instance, &config, None, None, None, false,
    ).expect_err("stale project preparation must be rejected");
    assert!(error.to_string().contains("project configuration changed"));
}

#[tokio::test]
async fn independent_persistence_completes_while_required_ownership_read_waits() {
    let directory = tempdir().expect("fixture directory");
    let manager = unregistered_availability_manager(directory.path());
    let waiting = uuid::Uuid::new_v4().to_string().parse::<ProjectInstanceId>().unwrap();
    let independent = uuid::Uuid::new_v4().to_string().parse::<ProjectInstanceId>().unwrap();
    let waiting_key = ServiceKey::new(waiting, "web");
    let independent_key = ServiceKey::new(independent, "web");
    let identity = test_process_identity(1234, 32001, "/fixture/owned-process");
    let mut waiting_controller = TestController::new("waiting:web", RuntimeState {
        pid: Some(32001), port: Some(32002), status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    });
    waiting_controller.owned_process_id = Some(32001);
    waiting_controller.process_identity = Some(identity.clone());
    let waiting_controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(waiting_controller));
    let independent_controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(TestController::new("independent:web", RuntimeState {
        pid: Some(32003), port: Some(32004), status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    })));
    for (instance, key, name, controller) in [
        (waiting, waiting_key.clone(), "waiting", waiting_controller.clone()),
        (independent, independent_key.clone(), "independent", independent_controller),
    ] {
        let mut service = test_service(
            test_config_with_domain(name, &format!("{name}.localhost")),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::Controller(controller), directory.path().join(name),
        );
        service.instance_id = instance;
        manager.services.lock().await.insert(key, service);
    }
    manager.persist_state_checked().await.expect("record known ownership");
    let held_controller = waiting_controller.lock().await;
    let required_waiting = manager.persist_state_for_instance_checked(Some(waiting));
    tokio::pin!(required_waiting);
    assert!(futures_util::poll!(&mut required_waiting).is_pending(),
        "the waiting project's required ownership read is in flight");
    tokio::time::timeout(Duration::from_secs(1), manager.persist_state_for_instance_checked(Some(independent)))
        .await.expect("independent publication must not wait for busy controller")
        .expect("persist independent project");
    let state = manager.state_manager.load().await.unwrap();
    let retained = state.services.iter().find(|service| service.service_key.as_ref() == Some(&waiting_key)).unwrap();
    assert_eq!(retained.pid, Some(32001));
    assert_eq!(retained.process_identity.as_ref(), Some(&identity));
    assert!(state.services.iter().any(|service| service.service_key.as_ref() == Some(&independent_key)));
    drop(held_controller);
    required_waiting.await.expect("waiting ownership read finishes after release");
}

#[tokio::test]
async fn busy_controller_cannot_reuse_another_generations_ownership() {
    let directory = tempdir().expect("fixture directory");
    let manager = unregistered_availability_manager(directory.path());
    let instance = uuid::Uuid::new_v4().to_string().parse::<ProjectInstanceId>().unwrap();
    let key = ServiceKey::new(instance, "web");
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(TestController::new("project:web", RuntimeState {
        pid: Some(32001), port: None, status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    })));
    let mut service = test_service(test_config_with_domain("project", "project.localhost"),
        ServiceConfig::Legacy(ExecServiceConfig::default()), ServiceRuntime::Controller(controller.clone()),
        directory.path().join("project"));
    service.instance_id = instance;
    manager.services.lock().await.insert(key.clone(), service);
    manager.persist_state_checked().await.unwrap();
    let held_controller = controller.lock().await;
    let required = manager.persist_state_for_instance_checked(Some(instance));
    tokio::pin!(required);
    assert!(futures_util::poll!(&mut required).is_pending());
    manager.services.lock().await.get_mut(&key).unwrap().controller_generation += 1;
    let error = manager.persist_state_checked().await.expect_err("must not invent ownership for unseen generation");
    assert!(error.to_string().contains("no ownership snapshot"));
    let state = manager.state_manager.load().await.unwrap();
    assert_eq!(state.services[0].pid, Some(32001), "failed observation must preserve the durable evidence");
    drop(held_controller);
    let error = required.await.expect_err("late required snapshot cannot cross controller generation");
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
    write_availability_worker_config(&independent_path, "independent", "independent.localhost", &["web"]);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut manager = unregistered_availability_manager(directory.path());
    manager.factories.insert(0, Arc::new(FirstPrepareDelayFactory {
        creates: Arc::new(AtomicUsize::new(0)), entered: entered.clone(), release: release.clone(),
    }));
    let manager = Arc::new(manager);
    let waiting = tokio::spawn({
        let manager = manager.clone();
        async move { manager.apply_config(waiting_path, None, false).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, entered.notified())
        .await.expect("waiting project entered preparation");
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, manager.apply_config(independent_path, None, false))
        .await.expect("independent project must finish before releasing waiting preparation")
        .expect("independent project becomes ready");
    assert!(!waiting.is_finished(), "the held project has not been released");
    let persisted = manager.state_manager.load().await.unwrap();
    assert!(persisted.services.iter().any(|service| service.name == "independent:web"
        && service.status == ServiceState::Running && service.process_identity.is_some()));
    assert!(persisted.services.iter().any(|service| service.name == "waiting:web"
        && service.pid.is_none()), "retain the preparing controller's observed state");
    release.notify_one();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, waiting).await.unwrap().unwrap().unwrap();
    assert_eq!(manager.registry.lock().await.instances.len(), 2);
    manager.shutdown().await.unwrap();
}
