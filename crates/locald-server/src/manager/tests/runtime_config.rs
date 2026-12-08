#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::super::*;
use super::support::*;
use crate::manager::publication_store::ConcurrencyGuard;
use crate::service::exec::ExecController;
use crate::state::StateSaveFault;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use locald_core::config::{ExecServiceConfig, LocaldConfig, ProjectConfig, ServiceConfig};
use locald_core::registry::Registry;
use locald_core::service::RuntimeState;
use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::{Mutex, Notify};
use tower::ServiceExt;

#[tokio::test]
async fn existing_config_preserves_fail_closed_routing_after_post_commit_verification_error() {
    let directory = tempdir().expect("create existing-config verification fixture");
    let project_path = directory.path().join("project");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(directory.path(), &project_path, "existing-post-commit").await;
    write_availability_worker_config(
        &project_path,
        "existing-post-commit",
        "existing-post-commit.localhost",
        &["web"],
    );
    let catalog_path = manager
        .publication
        .registry()
        .lock()
        .await
        .storage_path()
        .to_path_buf();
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
    tokio::time::timeout(std::time::Duration::from_secs(2), reached.notified())
        .await
        .expect("existing config commits its catalog target before verification");
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .domain_index()
            .resolve("existing-post-commit.localhost")
            .is_some(),
        "the durable verification hook is reached after the ownership commit"
    );
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("existing-post-commit.localhost")
            .is_some(),
        "the committed target is live until exact durable verification fails"
    );
    tokio::fs::remove_file(&catalog_path)
        .await
        .expect("remove committed catalog before exact verification");
    resume.notify_one();
    let error = apply
        .await
        .expect("existing config task joins")
        .expect_err("missing committed catalog fails the existing config publication");

    assert!(format!("{error:#}").contains("cannot confirm its committed target"));
    assert!(
        manager
            .publication
            .is_catalog_publication_recovery_required()
    );
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .domain_index()
            .resolve("existing-post-commit.localhost")
            .is_some(),
        "the target remains the in-memory catalog authority"
    );
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        &DomainIndex::default(),
        "the existing-config caller must preserve fail-closed live routing"
    );
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn initial_registration_preserves_fail_closed_routing_after_post_commit_verification_error() {
    let directory = tempdir().expect("create initial-registration verification fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create initial-registration project");
    write_availability_worker_config(
        &project_path,
        "initial-post-commit",
        "initial-post-commit.localhost",
        &["web"],
    );
    let manager = unregistered_availability_manager(directory.path());
    let catalog_path = manager
        .publication
        .registry()
        .lock()
        .await
        .storage_path()
        .to_path_buf();
    let reached = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    manager.set_pause_hook(
        HookPoint::CatalogVerification,
        ConfigPublicationHook {
            reached: reached.clone(),
            resume: resume.clone(),
        },
    );

    let start = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.start(project_path, None, false).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), reached.notified())
        .await
        .expect("initial registration commits its catalog target before verification");
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .domain_index()
            .resolve("initial-post-commit.localhost")
            .is_some(),
        "the initial-registration hook is reached after the ownership commit"
    );
    tokio::fs::remove_file(&catalog_path)
        .await
        .expect("remove initial catalog before exact verification");
    resume.notify_one();
    let error = start
        .await
        .expect("initial registration task joins")
        .expect_err("missing committed catalog fails initial registration");

    assert!(format!("{error:#}").contains("cannot confirm its committed target"));
    assert!(
        manager
            .publication
            .is_catalog_publication_recovery_required()
    );
    assert!(manager.publication.is_lifecycle_recovery_required());
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .domain_index()
            .resolve("initial-post-commit.localhost")
            .is_some(),
        "the initial target remains the in-memory catalog authority"
    );
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        &DomainIndex::default(),
        "the initial-registration caller must preserve fail-closed live routing"
    );
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn aborted_recovery_preserves_authority_for_every_non_exact_base_entry() {
    for case in ["directory", "malformed", "wrong-image"] {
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
        .expect("prepare aborted recovery fixture");
        manager
            .publication
            .catalog_publication_journal()
            .create(&transaction)
            .await
            .expect("persist prepared recovery fixture");
        manager
            .publication
            .catalog_publication_journal()
            .advance(
                transaction.target_generation(),
                CatalogPublicationPhase::Prepared,
                CatalogPublicationPhase::Aborted,
                catalog_base.storage_path(),
            )
            .await
            .expect("persist aborted recovery fixture");
        let catalog_path = catalog_base.storage_path();
        match case {
            "directory" => {
                tokio::fs::remove_file(catalog_path)
                    .await
                    .expect("remove base catalog before directory replacement");
                tokio::fs::create_dir(catalog_path)
                    .await
                    .expect("replace base catalog with directory");
            }
            "malformed" => {
                tokio::fs::write(catalog_path, b"{malformed")
                    .await
                    .expect("replace base catalog with malformed bytes");
            }
            "wrong-image" => {
                tokio::fs::write(
                    catalog_path,
                    serde_json::to_vec_pretty(&catalog_target)
                        .expect("encode wrong durable base image"),
                )
                .await
                .expect("replace base catalog with wrong valid image");
            }
            _ => unreachable!(),
        }
        let calls = Arc::new(StdMutex::new(Vec::new()));
        manager.set_host_syncer(MockHostSetWriter::recording(calls.clone()));

        let error = match manager.recover_catalog_publication_state().await {
            Ok(()) => panic!("{case}: recovery must preserve invalid storage"),
            Err(error) => error,
        };

        assert!(
            format!("{error:#}").contains("durable"),
            "{case}: {error:#}"
        );
        assert_eq!(
            calls
                .lock()
                .expect("aborted recovery host calls mutex poisoned")
                .as_slice(),
            &[previous_hosts.as_strings()],
            "{case}: previous hosts are restored while exact authority remains"
        );
        let journal = manager
            .publication
            .catalog_publication_journal()
            .load(catalog_base.storage_path())
            .await
            .unwrap_or_else(|error| panic!("{case}: load aborted authority: {error}"))
            .unwrap_or_else(|| panic!("{case}: aborted recovery authority remains"));
        assert_eq!(journal.phase(), CatalogPublicationPhase::Aborted, "{case}");
        assert!(
            manager
                .publication
                .is_catalog_publication_recovery_required(),
            "{case}"
        );
        assert_eq!(
            manager.domain_index().snapshot().as_ref(),
            &DomainIndex::default(),
            "{case}: failed recovery disables live routing"
        );
    }
}

#[tokio::test]
async fn detaching_one_manual_cli_session_preserves_other_owners() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("multiple-cli-session-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "multiple-cli-session").await;
    write_availability_worker_config(
        &project_path,
        "multiple-cli-session",
        "multiple-cli-session.localhost",
        &["web"],
    );
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let first_session = ManualCliSession::new(std::process::id());
    let second_session = ManualCliSession::new(std::process::id().saturating_add(1));
    manager
        .start_with_manual_cli_session(project_path.clone(), None, false, Some(first_session))
        .await
        .expect("publish first Manual CLI session");
    manager
        .start_with_manual_cli_session(project_path.clone(), None, false, Some(second_session))
        .await
        .expect("publish second Manual CLI session");

    manager
        .project_detach(
            project_path.clone(),
            Some(first_session.attachment_source()),
        )
        .await
        .expect("detach only the first Manual CLI session");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load multiple-session availability");
    let detached = availability
        .snapshot()
        .await
        .expect("read availability after one session detaches");
    let first_demand = manual_cli_session_demand(&first_session)
        .expect("construct first Manual CLI session demand");
    let second_demand = manual_cli_session_demand(&second_session)
        .expect("construct second Manual CLI session demand");
    let first_process =
        availability_demand_for_attachment_source(&first_session.attachment_source())
            .expect("construct first process demand")
            .expect("first session has a process demand");
    let second_process =
        availability_demand_for_attachment_source(&second_session.attachment_source())
            .expect("construct second process demand")
            .expect("second session has a process demand");
    assert!(
        detached
            .demands()
            .iter()
            .all(|lease| lease.key() != &first_demand)
    );
    assert!(
        detached
            .demands()
            .iter()
            .all(|lease| lease.key() != &first_process)
    );
    assert!(
        detached
            .demands()
            .iter()
            .any(|lease| lease.key() == &second_demand)
    );
    assert!(
        detached
            .demands()
            .iter()
            .any(|lease| lease.key() == &second_process)
    );
    assert!(detached.desired_up_at(SystemTime::now()));
    assert!(
        manager
            .get_service_controller("multiple-cli-session:web")
            .await
            .is_some()
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up multiple-session project");
}

#[tokio::test]
async fn manual_cli_detach_preserves_independent_singleton_manual_policy() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("manual-policy-cli-session-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "manual-policy-cli-session").await;
    write_availability_worker_config(
        &project_path,
        "manual-policy-cli-session",
        "manual-policy-cli-session.localhost",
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
        .expect("publish independent singleton Manual demand");
    let session = ManualCliSession::new(std::process::id());
    manager
        .start_with_manual_cli_session(project_path.clone(), None, false, Some(session))
        .await
        .expect("publish paired Manual CLI session");

    manager
        .project_detach(project_path.clone(), Some(session.attachment_source()))
        .await
        .expect("detach paired Manual CLI session");

    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load singleton policy availability");
    let detached = availability
        .snapshot()
        .await
        .expect("read singleton policy availability");
    assert!(
        detached
            .demands()
            .iter()
            .any(|lease| lease.key() == &DemandKey::manual_cli())
    );
    let session_demand =
        manual_cli_session_demand(&session).expect("construct detached Manual CLI session demand");
    assert!(
        detached
            .demands()
            .iter()
            .all(|lease| lease.key() != &session_demand)
    );
    assert!(detached.desired_up_at(SystemTime::now()));

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up singleton policy project");
}

#[tokio::test]
async fn unregistered_replacement_cannot_observe_or_mutate_historical_instance() {
    let dir = tempdir().expect("create temporary directory");
    let fixture = unregistered_replacement_fixture(dir.path()).await;
    let manager = &fixture.manager;
    let canonical = std::fs::canonicalize(&fixture.worktree).expect("canonical replacement path");
    let catalog_path = dir.path().join("catalog.json");
    let attachments_path = dir.path().join("attachments.json");
    let state_path = dir.path().join("state.json");
    let historical_availability_path =
        availability_path(&fixture.availability_data_dir, fixture.historical_instance);
    let catalog_before = manager.publication.registry().lock().await.clone();
    let catalog_bytes_before = std::fs::read(&catalog_path).expect("read catalog baseline");
    let attachments_before = manager.attachments.lock().await.snapshot();
    let attachment_bytes_before =
        std::fs::read(&attachments_path).expect("read attachment baseline");
    let mut historical_availability =
        AvailabilityStore::load(&fixture.availability_data_dir, fixture.historical_instance)
            .await
            .expect("reload historical availability baseline");
    let availability_before = historical_availability
        .snapshot()
        .await
        .expect("snapshot historical availability baseline");
    let availability_bytes_before = std::fs::read(&historical_availability_path)
        .expect("read historical availability baseline");
    let state_bytes_before = std::fs::read(&state_path).expect("read runtime baseline");
    let domains_before = manager.publication.domain_index().snapshot();
    let historical_controller = manager
        .get_service_controller("historical:web")
        .await
        .expect("historical controller exists");
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect lifecycle journal baseline")
            .is_none()
    );

    let status = manager
        .project_status(&canonical)
        .await
        .expect("inspect unregistered replacement");
    assert!(status.project_name.is_none());
    assert!(status.attachments.is_empty());
    assert!(!status.is_running);
    assert!(status.services.is_empty());
    assert!(status.service_details.is_empty());
    let availability = status
        .availability
        .as_ref()
        .expect("unregistered status still explains lifecycle state");
    assert_eq!(availability.state, ProjectLifecycleState::Missing);
    assert!(!availability.desired);
    assert!(
        availability
            .reasons
            .iter()
            .any(|reason| reason.code == "unregistered")
    );

    let listed = manager
        .project_list(Some(ProjectFilter::All))
        .await
        .expect("list unregistered replacement");
    let replacement_entry = listed
        .iter()
        .find(|entry| entry.project_path == canonical)
        .expect("sanitized replacement entry remains visible");
    assert!(replacement_entry.project_name.is_none());
    assert!(replacement_entry.attachments.is_empty());
    assert!(!replacement_entry.is_running);
    assert_eq!(replacement_entry.section, ProjectSection::Recent);
    let listed_availability = replacement_entry
        .availability
        .as_ref()
        .expect("unregistered project list entry still explains lifecycle state");
    assert_eq!(listed_availability.state, ProjectLifecycleState::Missing);
    assert!(
        listed_availability
            .reasons
            .iter()
            .any(|reason| reason.code == "unregistered")
    );
    for filter in [ProjectFilter::Active, ProjectFilter::Pinned] {
        assert!(
            manager
                .project_list(Some(filter))
                .await
                .expect("filter unregistered replacement")
                .iter()
                .all(|entry| entry.project_path != canonical)
        );
    }

    let registered = manager
        .registry_list()
        .await
        .expect("list compatibility registry");
    let replacement_registry_entry = registered
        .iter()
        .find(|entry| entry.path == canonical)
        .expect("sanitized compatibility registry entry remains visible");
    assert!(replacement_registry_entry.name.is_none());
    assert!(!replacement_registry_entry.pinned);

    manager
        .reconcile_legacy_attachment_project(canonical.clone())
        .await
        .expect("background attachment reconciliation is observational");
    manager
        .reload_config(canonical.clone())
        .await
        .expect("background config reload is observational");

    let assert_unregistered = |error: anyhow::Error| {
        let message = format!("{error:#}");
        assert!(message.contains(&fixture.replacement_instance.to_string()));
        assert!(message.contains("locald up"));
    };
    assert_unregistered(
        manager
            .project_detach(canonical.clone(), None)
            .await
            .expect_err("detach must reject an unregistered replacement"),
    );
    assert_unregistered(
        manager
            .project_force_stop(canonical.clone())
            .await
            .expect_err("stop must reject an unregistered replacement"),
    );
    assert_unregistered(
        manager
            .registry_pin(&canonical)
            .await
            .expect_err("pin must reject an unregistered replacement"),
    );
    assert_unregistered(
        manager
            .registry_unpin(&canonical)
            .await
            .expect_err("unpin must reject an unregistered replacement"),
    );
    assert_unregistered(
        manager
            .remove_project(&canonical)
            .await
            .expect_err("remove must reject an unregistered replacement"),
    );

    assert_eq!(*manager.publication.registry().lock().await, catalog_before);
    assert_eq!(
        std::fs::read(&catalog_path).expect("read preserved catalog"),
        catalog_bytes_before
    );
    assert_eq!(
        manager.attachments.lock().await.snapshot(),
        attachments_before
    );
    assert_eq!(
        std::fs::read(&attachments_path).expect("read preserved attachments"),
        attachment_bytes_before
    );
    let mut historical_availability =
        AvailabilityStore::load(&fixture.availability_data_dir, fixture.historical_instance)
            .await
            .expect("reload preserved historical availability");
    assert_eq!(
        historical_availability
            .snapshot()
            .await
            .expect("snapshot preserved historical availability"),
        availability_before
    );
    assert_eq!(
        std::fs::read(&historical_availability_path)
            .expect("read preserved historical availability"),
        availability_bytes_before
    );
    assert_eq!(
        std::fs::read(&state_path).expect("read preserved runtime state"),
        state_bytes_before
    );
    assert_eq!(
        manager.publication.domain_index().snapshot(),
        domains_before
    );
    let current_controller = manager
        .get_service_controller("historical:web")
        .await
        .expect("historical controller remains installed");
    assert!(Arc::ptr_eq(&historical_controller, &current_controller));
    assert!(
        fixture
            .host_calls
            .lock()
            .expect("host sync calls mutex poisoned")
            .is_empty()
    );
    assert!(
        manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect preserved lifecycle journal")
            .is_none()
    );
    assert!(
        !manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .contains_key(&fixture.replacement_instance)
    );
}

#[tokio::test]
async fn missing_reused_path_still_retires_the_unique_historical_instance() {
    let dir = tempdir().expect("create temporary directory");
    let fixture = unregistered_replacement_fixture(dir.path()).await;
    let canonical_worktree =
        std::fs::canonicalize(&fixture.worktree).expect("canonical replacement worktree path");
    let worktree_arg = fixture
        .worktree
        .to_str()
        .expect("UTF-8 replacement worktree path");
    git(&fixture.repository, &["worktree", "remove", worktree_arg]);
    git(&fixture.repository, &["worktree", "prune"]);
    let historical_availability_path =
        availability_path(&fixture.availability_data_dir, fixture.historical_instance);
    assert!(historical_availability_path.exists());

    fixture
        .manager
        .remove_project(&canonical_worktree)
        .await
        .expect("remove the unique missing historical instance");

    let registry = fixture.manager.publication.registry().lock().await;
    assert!(
        !registry
            .instances
            .contains_key(&fixture.historical_instance)
    );
    assert!(
        !registry
            .instances
            .contains_key(&fixture.replacement_instance)
    );
    drop(registry);
    assert!(!historical_availability_path.exists());
    let attachments = fixture.manager.attachments.lock().await.snapshot();
    assert!(
        attachments
            .project(&canonical_worktree)
            .attachments
            .is_empty()
    );
    assert_eq!(attachments.instance_owner(&canonical_worktree), None);
    assert!(
        fixture
            .manager
            .get_service_controller("historical:web")
            .await
            .is_none()
    );
    assert!(
        fixture
            .manager
            .services
            .state_manager()
            .load()
            .await
            .expect("load retired runtime state")
            .services
            .is_empty()
    );
    assert!(
        fixture
            .manager
            .publication
            .domain_index()
            .snapshot()
            .domains_for_instance(fixture.historical_instance)
            .is_empty()
    );
    assert_eq!(
        fixture
            .host_calls
            .lock()
            .expect("host sync calls mutex poisoned")
            .last(),
        Some(&expected_hosts(&[]))
    );
    assert!(
        fixture
            .manager
            .publication
            .lifecycle_journal()
            .load()
            .await
            .expect("inspect completed lifecycle journal")
            .is_none()
    );
}

#[tokio::test]
async fn fake_clock_final_owner_expiry_preserves_then_stops_running_project() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("timed-shutdown-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "timed-shutdown",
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
        "timed-shutdown",
        "timed-shutdown.localhost",
        &["web"],
    );

    manager
        .project_ensure_availability(&project_path, DemandKey::manual_cli())
        .await
        .expect("start project through manual demand");
    assert!(manager.project_runtime_is_ready(instance_id).await);

    clock.advance(locald_core::MANUAL_DEMAND_TTL);
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("converge exact manual expiry"),
        Some(ConvergenceDecision::PreserveRuntimeUntil {
            deadline: clock.time() + locald_core::SHUTDOWN_COOLDOWN,
        })
    );
    assert!(manager.project_runtime_is_ready(instance_id).await);
    assert_eq!(stop_count.load(Ordering::SeqCst), 0);

    clock.advance(locald_core::SHUTDOWN_COOLDOWN);
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("converge exact cooldown expiry"),
        Some(ConvergenceDecision::EnsureDown)
    );
    assert!(!manager.project_runtime_exists(instance_id).await);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fake_clock_expiring_one_owner_preserves_runtime_until_the_last_owner_expires() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("timed-owners-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "timed-owners",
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
        "timed-owners",
        "timed-owners.localhost",
        &["web"],
    );

    manager
        .project_ensure_availability(
            &project_path,
            DemandKey::vs_code_window("owner-window").expect("construct editor demand"),
        )
        .await
        .expect("start through editor owner");
    manager
        .project_ensure_availability(
            &project_path,
            DemandKey::agent_conversation("owner-conversation").expect("construct agent demand"),
        )
        .await
        .expect("add agent owner");
    let owned = manager
        .project_status(&project_path)
        .await
        .expect("inspect multiple live owners")
        .availability
        .expect("multiple-owner availability");
    assert_eq!(
        owned.next_transition_at,
        Some(clock.time() + locald_core::AGENT_DEMAND_TTL),
        "only the final owner expiry changes lifecycle state"
    );

    clock.advance(locald_core::VSCODE_DEMAND_TTL);
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("expire only editor owner"),
        Some(ConvergenceDecision::EnsureUp)
    );
    assert!(manager.project_runtime_is_ready(instance_id).await);
    assert_eq!(stop_count.load(Ordering::SeqCst), 0);

    clock.advance(locald_core::AGENT_DEMAND_TTL - locald_core::VSCODE_DEMAND_TTL);
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("expire final agent owner"),
        Some(ConvergenceDecision::PreserveRuntimeUntil {
            deadline: clock.time() + locald_core::SHUTDOWN_COOLDOWN,
        })
    );
    assert!(manager.project_runtime_is_ready(instance_id).await);

    clock.advance(locald_core::SHUTDOWN_COOLDOWN);
    assert_eq!(
        manager
            .converge_project_availability(&project_path)
            .await
            .expect("stop after final-owner cooldown"),
        Some(ConvergenceDecision::EnsureDown)
    );
    assert!(!manager.project_runtime_exists(instance_id).await);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn lifecycle_only_sweep_defers_queued_start_but_applies_a_changed_stop() {
    let dir = tempdir().expect("create lifecycle-only convergence directory");
    let project_path = dir.path().join("lifecycle-only-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (manager, instance_id, _availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "lifecycle-only",
        SharedAvailabilityClock::new(clock.clone()),
    )
    .await;
    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("load lifecycle-only availability");
    availability
        .set_always_on(true)
        .await
        .expect("make lifecycle-only project desired up");
    availability
        .record_convergence_error("seed queued retry".to_owned())
        .await
        .expect("seed queued retry failure");
    drop(availability);
    manager.availability.record_retry_failure(instance_id);
    clock.advance(Duration::from_secs(30));

    manager
        .converge_background_availability_lifecycle_only(instance_id)
        .await;

    assert_eq!(
        manager.availability.retry_deadline(instance_id),
        Some(clock.time()),
        "a lifecycle-only pass leaves the due failed start for the next retry sweep"
    );
    assert!(
        !manager.project_runtime_exists(instance_id).await,
        "the lifecycle-only pass does not re-enter a queued EnsureUp attempt"
    );

    let mut availability = manager
        .availability
        .load(instance_id)
        .await
        .expect("reload lifecycle-only availability");
    availability
        .set_always_on(false)
        .await
        .expect("change lifecycle-only project to desired down");
    drop(availability);
    manager.services.lock().await.insert_display(
        "lifecycle-only:web".to_owned(),
        availability_test_service(instance_id, "lifecycle-only", &project_path, false),
    );
    clock.advance(locald_core::SHUTDOWN_COOLDOWN);

    manager
        .converge_background_availability_lifecycle_only(instance_id)
        .await;

    assert!(
        !manager.project_runtime_exists(instance_id).await,
        "a changed EnsureDown decision remains immediate in the lifecycle-only pass"
    );
    assert_eq!(
        manager.availability.retry_deadline(instance_id),
        None,
        "the changed down decision retires the queued start retry"
    );
}

#[tokio::test]
async fn startup_hydrates_all_failed_retries_before_restoring_any_runtime() {
    let dir = tempdir().expect("create startup hydration directory");
    let first_path = dir.path().join("first-startup-project");
    let second_path = dir.path().join("second-startup-project");
    std::fs::create_dir_all(&first_path).expect("create first startup project");
    std::fs::create_dir_all(&second_path).expect("create second startup project");
    write_availability_worker_config(
        &first_path,
        "first-startup",
        "first-startup.localhost",
        &["web"],
    );
    write_availability_worker_config(
        &second_path,
        "second-startup",
        "second-startup.localhost",
        &["web"],
    );

    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    for (path, name) in [
        (&first_path, "first-startup"),
        (&second_path, "second-startup"),
    ] {
        let discovery =
            Registry::discover(std::fs::canonicalize(path).expect("canonical startup project"))
                .await
                .expect("discover startup project");
        catalog
            .register_project(discovery, Some(name.to_owned()))
            .expect("register startup project");
    }
    catalog.save().await.expect("save startup catalog");
    let ordered_instances = catalog.instances.keys().copied().collect::<Vec<_>>();
    let failed_instance = ordered_instances[1];
    let availability_data_dir = dir.path().join("availability-data");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);

    for instance_id in ordered_instances.iter().copied() {
        let mut availability = AvailabilityStore::load_with_clock(
            &availability_data_dir,
            instance_id,
            SharedAvailabilityClock::new(clock.clone()),
        )
        .await
        .expect("load startup availability");
        availability
            .ensure_demand(DemandKey::manual_cli())
            .await
            .expect("persist startup demand");
        if instance_id == failed_instance {
            availability
                .record_convergence_error("durable later-project failure".to_owned())
                .await
                .expect("persist later-project failure");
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
    .expect("create startup hydration manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    manager.factories.insert(
        0,
        MockServiceFactory::first_prepare_delay(
            Arc::new(AtomicUsize::new(0)),
            entered.clone(),
            release.clone(),
        ),
    );
    let manager = Arc::new(manager);

    let convergence = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager
                .restore_policy_owned_projects(RuntimeRestorePlan)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("first runtime restoration reaches the blocking prepare");

    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")
            .get(&failed_instance)
            .copied(),
        Some(AvailabilityRetryState {
            failure_count: 1,
            next_attempt_at: Some(clock.time() + Duration::from_secs(30)),
        }),
        "the later durable failure is scheduled before the first runtime finishes restoring"
    );
    assert!(!manager.project_runtime_exists(failed_instance).await);

    release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(2), convergence)
        .await
        .expect("startup convergence finishes after release")
        .expect("startup convergence task succeeds");
}

#[tokio::test]
async fn removed_service_retires_its_stop_override_after_publication() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("removed-service-stop-project");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "removed-service-stop").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "removed-service-stop",
        "removed-service-stop.localhost",
        &["web", "worker"],
    );

    manager
        .start(project_path.clone(), None, false)
        .await
        .expect("start two-service project");
    manager
        .stop("removed-service-stop:web")
        .await
        .expect("stop service before removing it");
    manager
        .stop("removed-service-stop:worker")
        .await
        .expect("stop sibling independently");

    write_availability_worker_config(
        &project_path,
        "removed-service-stop",
        "removed-service-stop.localhost",
        &["worker"],
    );
    manager
        .reload_catalogued_instance(instance_id, project_path.clone())
        .await
        .expect("publish stopped service removal");
    {
        let suppressions = manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await;
        assert!(!suppressions.contains(&test_service_key(instance_id, "removed-service-stop:web")));
        assert!(suppressions.contains(&test_service_key(
            instance_id,
            "removed-service-stop:worker"
        )));
    }
    assert!(
        manager
            .services
            .lock()
            .await
            .get(&test_service_key(instance_id, "removed-service-stop:web"))
            .is_none()
    );

    write_availability_worker_config(
        &project_path,
        "removed-service-stop",
        "removed-service-stop.localhost",
        &["web", "worker"],
    );
    manager
        .reload_catalogued_instance(instance_id, project_path.clone())
        .await
        .expect("re-add service after its retired stop override");
    assert!(
        manager
            .get_service_controller("removed-service-stop:web")
            .await
            .is_some(),
        "a re-added service starts under the project's live demand"
    );
    assert!(
        manager
            .get_service_controller("removed-service-stop:worker")
            .await
            .is_none(),
        "an unrelated service stop remains in force"
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up removed-service-stop project");
}

#[tokio::test]
async fn service_start_route_resumes_only_the_selected_stopped_service() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("selective-service-start-project");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "selective-service-start").await;
    write_availability_worker_config(
        &project_path,
        "selective-service-start",
        "selective-service-start.localhost",
        &["web", "worker"],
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
        .expect("start demanded two-service project");
    manager
        .stop("selective-service-start:web")
        .await
        .expect("stop selected web service");
    manager
        .stop("selective-service-start:worker")
        .await
        .expect("stop independent worker service");

    let response = crate::api::router(manager.clone())
        .oneshot(
            Request::post("/services/selective-service-start:web/start")
                .body(Body::empty())
                .expect("build service-start request"),
        )
        .await
        .expect("service-start response");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        manager
            .get_service_controller("selective-service-start:web")
            .await
            .is_some()
    );
    assert!(
        manager
            .get_service_controller("selective-service-start:worker")
            .await
            .is_none(),
        "starting web must preserve worker's independent stop override"
    );
    let suppressions = manager
        .availability
        .service_stop_suppressions()
        .lock()
        .await;
    assert!(!suppressions.contains(&test_service_key(
        instance_id,
        "selective-service-start:web"
    )));
    assert!(suppressions.contains(&test_service_key(
        instance_id,
        "selective-service-start:worker"
    )));
    drop(suppressions);

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up selective service-start project");
}

#[tokio::test]
async fn service_start_route_resumes_required_dependencies_only() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("dependency-service-start-project");
    let (mut manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "dependency-service-start").await;
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "dependency-service-start"
domain = "dependency-service-start.localhost"

[services.db]
type = "worker"
command = "unused-by-test-factory"

[services.db.env]
PATH = "/usr/bin:/bin"

[services.web]
type = "worker"
command = "unused-by-test-factory"
depends_on = ["api"]

[services.web.env]
PATH = "/usr/bin:/bin"

[services.api]
type = "worker"
command = "unused-by-test-factory"
depends_on = ["db"]

[services.api.env]
PATH = "/usr/bin:/bin"

[services.worker]
type = "worker"
command = "unused-by-test-factory"

[services.worker.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write dependency service-start config");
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
        .expect("start dependency project");
    for service in ["web", "api", "db", "worker"] {
        manager
            .stop(&format!("dependency-service-start:{service}"))
            .await
            .expect("stop service before selective dependency start");
    }

    let response = crate::api::router(manager.clone())
        .oneshot(
            Request::post("/services/dependency-service-start:web/start")
                .body(Body::empty())
                .expect("build dependency service-start request"),
        )
        .await
        .expect("dependency service-start response");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        manager
            .get_service_controller("dependency-service-start:db")
            .await
            .is_some(),
        "a selected service must restore its dependency closure"
    );
    assert!(
        manager
            .get_service_controller("dependency-service-start:api")
            .await
            .is_some(),
        "dependency activation must include transitive prerequisites"
    );
    assert!(
        manager
            .get_service_controller("dependency-service-start:web")
            .await
            .is_some()
    );
    assert!(
        manager
            .get_service_controller("dependency-service-start:worker")
            .await
            .is_none(),
        "an unrelated stopped service remains suppressed"
    );
    let suppressions = manager
        .availability
        .service_stop_suppressions()
        .lock()
        .await;
    assert!(!suppressions.contains(&test_service_key(
        instance_id,
        "dependency-service-start:db"
    )));
    assert!(!suppressions.contains(&test_service_key(
        instance_id,
        "dependency-service-start:api"
    )));
    assert!(!suppressions.contains(&test_service_key(
        instance_id,
        "dependency-service-start:web"
    )));
    assert!(suppressions.contains(&test_service_key(
        instance_id,
        "dependency-service-start:worker"
    )));
    drop(suppressions);

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up dependency service-start project");
}

#[tokio::test]
async fn remove_clears_service_stop_before_stable_identity_reregistration() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("remove-service-stop-project");
    std::fs::create_dir(&project_path).expect("create Git project");
    git(&project_path, &["init", "-b", "main"]);
    write_availability_worker_config(
        &project_path,
        "remove-service-stop",
        "remove-service-stop.localhost",
        &["web"],
    );
    let availability_data_dir = dir.path().join("availability-data");
    let mut manager = ProcessManager::new_with_availability_data_dir(
        dir.path().join("notify.sock"),
        Arc::new(StateManager::with_path(dir.path().join("state.json"))),
        Arc::new(Mutex::new(Registry::with_path(
            dir.path().join("catalog.json"),
        ))),
        Arc::new(Mutex::new(AttachmentStore::new(
            dir.path().join("attachments.json"),
        ))),
        None,
        availability_data_dir,
    )
    .expect("create remove/re-register manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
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
        .expect("start stable-identity project");
    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve stable project instance");
    manager
        .stop("remove-service-stop:web")
        .await
        .expect("stop named service before removal");
    manager
        .remove_project(&project_path)
        .await
        .expect("remove project");
    assert!(
        !manager
            .availability
            .service_stop_suppressions()
            .lock()
            .await
            .iter()
            .any(|key| key.instance() == instance_id)
    );

    manager
        .project_attach(
            project_path.clone(),
            AttachmentSource::Editor {
                name: "Code".to_owned(),
                id: "window-after-remove".to_owned(),
                pid: None,
            },
        )
        .await
        .expect("re-register removed project through a new owner");
    let (reregistered, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve re-registered stable identity");
    assert_eq!(reregistered, instance_id);
    assert!(
        manager
            .get_service_controller("remove-service-stop:web")
            .await
            .is_some()
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up re-registered project");
}

#[tokio::test]
async fn journaled_stop_and_direct_policy_change_share_one_publication_boundary() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("publication-boundary-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "publication-boundary").await;
    manager.factories.insert(
        0,
        MockServiceFactory::counting_start(Arc::new(AtomicUsize::new(0))),
    );
    write_availability_worker_config(
        &project_path,
        "publication-boundary",
        "publication-boundary.localhost",
        &["web"],
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load publication-boundary availability");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed manual demand");

    let publication_guard = manager.publication.lock().await;
    let stop = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.project_force_stop(project_path).await }
    });
    let policy = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.project_set_always_on(&project_path, true).await }
    });
    tokio::task::yield_now().await;
    assert!(!stop.is_finished());
    assert!(!policy.is_finished());
    drop(publication_guard);

    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        stop.await
            .expect("stop task joins")
            .expect("journaled stop publishes");
        policy
            .await
            .expect("policy task joins")
            .expect("direct policy publication succeeds");
    })
    .await
    .expect("serialized lifecycle publications finish");

    let snapshot = availability
        .snapshot()
        .await
        .expect("read serialized availability");
    assert!(snapshot.always_on());
    assert_eq!(
        snapshot.desired_up_at(SystemTime::now()),
        !snapshot.is_paused(),
        "the serialized winner determines whether Always On resumes or remains paused"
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
async fn failed_spawn_ownership_publication_stops_the_started_service() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("failed-publication-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "failed-publication").await;
    write_availability_worker_config(
        &project_path,
        "failed-publication",
        "failed-publication.localhost",
        &["web"],
    );
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(Arc::new(AtomicBool::new(true)), stop_count.clone()),
    );
    std::fs::create_dir(dir.path().join("state.json"))
        .expect("make the runtime-state destination unwritable as a file");

    let error = manager
        .start(project_path, None, false)
        .await
        .expect_err("ownership publication failure must fail startup");
    assert!(format!("{error:#}").contains("failed to persist ownership"));
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("failed-publication:web")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn uncertain_spawn_ownership_publication_stops_child_and_persists_cleanup() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("uncertain-publication-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "uncertain-publication").await;
    write_unready_availability_worker_config(
        &project_path,
        "uncertain-publication",
        "uncertain-publication.localhost",
        &["web"],
    );
    let start_entered = Arc::new(tokio::sync::Notify::new());
    let release_start = Arc::new(tokio::sync::Notify::new());
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::unready_start(
            start_entered.clone(),
            Some(release_start.clone()),
            stop_count.clone(),
        ),
    );

    let start = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move { manager.start(project_path, None, false).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, start_entered.notified())
        .await
        .expect("service reaches the controlled spawn boundary");
    manager
        .services
        .state_manager()
        .inject_save_fault(StateSaveFault::ParentDirectorySync)
        .await;
    release_start.notify_one();

    let error = tokio::time::timeout(std::time::Duration::from_secs(1), start)
        .await
        .expect("failed ownership publication returns promptly")
        .expect("start task joins")
        .expect_err("uncertain ownership publication must fail startup");
    let message = format!("{error:#}");
    assert!(message.contains("failed to persist ownership"));
    assert!(message.contains("was published and its parent-directory sync failed"));
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("uncertain-publication:web")
            .await
            .is_none()
    );

    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load cleaned runtime state");
    let service = persisted
        .services
        .iter()
        .find(|service| service.name == "uncertain-publication:web")
        .expect("cleaned service remains in the runtime projection");
    assert_eq!(service.status, ServiceState::Stopped);
    assert!(service.pid.is_none());
    assert!(service.process_identity.is_none());
}

#[tokio::test]
async fn targeted_service_start_retains_an_unrelated_service_failure() {
    let dir = tempdir().expect("create targeted service recovery directory");
    let project_path = dir.path().join("targeted-service-recovery-project");
    let clock = FakeAvailabilityClock::new(TEST_AVAILABILITY_START_SECONDS);
    let (mut manager, instance_id, availability_data_dir) = availability_manager_with_clock(
        dir.path(),
        &project_path,
        "targeted-service-recovery",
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
        "targeted-service-recovery",
        "targeted-service-recovery.localhost",
        &["first", "second"],
    );
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load targeted service recovery availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable targeted service recovery Always On");
    manager
        .converge_project_availability(&project_path)
        .await
        .expect("start targeted service recovery fixture");
    manager
        .stop("targeted-service-recovery:second")
        .await
        .expect("stop the unrelated service before its failure is recorded");
    availability
        .record_convergence_error("second service is unhealthy".to_owned())
        .await
        .expect("seed unrelated service failure");
    manager.availability.record_retry_failure(instance_id);
    let retry_before_targeted_start = manager
        .availability
        .retries()
        .lock()
        .expect("retry state mutex poisoned")[&instance_id];

    manager
        .start_service("targeted-service-recovery:first")
        .await
        .expect("start the healthy service closure");

    assert_eq!(
        availability
            .snapshot()
            .await
            .expect("reload failure after targeted start")
            .last_convergence_error(),
        Some("second service is unhealthy"),
        "starting one healthy closure retains the unrelated service failure"
    );
    assert_eq!(
        manager
            .availability
            .retries()
            .lock()
            .expect("retry state mutex poisoned")[&instance_id],
        retry_before_targeted_start,
        "targeted service activity retains the unrelated retry schedule"
    );

    manager
        .project_pause_availability(&project_path)
        .await
        .expect("clean up targeted service recovery runtimes");
}

#[tokio::test]
async fn start_failure_persists_retained_unverified_process_evidence() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("retained-start-failure-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "retained-start-failure").await;
    let retained_pid = 42;
    manager
        .factories
        .insert(0, MockServiceFactory::retained_start_failure(retained_pid));
    write_availability_worker_config(
        &project_path,
        "retained-start-failure",
        "retained-start-failure.localhost",
        &["web"],
    );

    let error = manager
        .apply_config(project_path, None, false)
        .await
        .expect_err("injected retained start failure must surface");
    assert!(format!("{error:#}").contains("injected retained start failure"));

    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load retained start-failure evidence");
    let retained = persisted
        .services
        .iter()
        .find(|service| service.name == "retained-start-failure:web")
        .expect("persist retained start-failure service evidence");
    assert_eq!(retained.pid, Some(retained_pid));
    assert_eq!(retained.process_identity, None);
    assert_eq!(retained.status, ServiceState::Stopped);
}

#[tokio::test]
async fn retained_start_failure_rolls_back_when_its_first_persistence_attempt_fails() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir
        .path()
        .join("retained-start-persistence-failure-project");
    let state_path = dir.path().join("state.json");
    let (mut manager, _instance_id, _availability_data_dir) = availability_manager(
        dir.path(),
        &project_path,
        "retained-start-persistence-failure",
    )
    .await;
    let create_count = Arc::new(AtomicUsize::new(0));
    let start_count = Arc::new(AtomicUsize::new(0));
    let stop_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::retained_start_retry(
            create_count.clone(),
            start_count.clone(),
            stop_count.clone(),
            Some(state_path.clone()),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "retained-start-persistence-failure",
        "retained-start-persistence-failure.localhost",
        &["web"],
    );

    let error = manager
        .apply_config(project_path, None, false)
        .await
        .expect_err("retained start failure with failed persistence must surface");
    let error = format!("{error:#}");
    assert!(
        error.contains("injected retained start failure"),
        "unexpected start error: {error}"
    );
    assert!(
        error.contains("failed to persist retained ownership"),
        "missing first persistence error: {error}"
    );
    assert!(
        error.contains("the retained controller was stopped and the cleaned state was persisted"),
        "missing rollback outcome: {error}"
    );
    assert_eq!(create_count.load(Ordering::SeqCst), 1);
    assert_eq!(start_count.load(Ordering::SeqCst), 1);
    assert_eq!(stop_count.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .get_service_controller("retained-start-persistence-failure:web")
            .await
            .is_none(),
        "successful rollback must release the retained controller"
    );

    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load cleaned state after rollback");
    let cleaned = persisted
        .services
        .iter()
        .find(|service| service.name == "retained-start-persistence-failure:web")
        .expect("persist cleaned service state");
    assert_eq!(cleaned.pid, None);
    assert_eq!(cleaned.process_identity, None);
    assert_eq!(cleaned.container_id, None);
    assert_eq!(cleaned.status, ServiceState::Stopped);
    assert!(state_path.is_file());
}

#[tokio::test]
async fn pidless_start_failure_marker_survives_for_fresh_reconciliation() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("pidless-start-failure-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "pidless-start-failure").await;
    let retained_marker = "host-pidless-start-failure";
    manager.factories.insert(
        0,
        MockServiceFactory::retained_pidless_start_failure(retained_marker.to_owned()),
    );
    write_availability_worker_config(
        &project_path,
        "pidless-start-failure",
        "pidless-start-failure.localhost",
        &["web"],
    );

    let error = manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect_err("pidless retained start failure must surface");
    assert!(format!("{error:#}").contains("injected retained start failure"));
    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load pidless retained start-failure evidence");
    assert_eq!(persisted.services.len(), 1);
    assert_eq!(persisted.services[0].pid, None);
    assert_eq!(
        persisted.services[0].container_id.as_deref(),
        Some(retained_marker)
    );
    drop(manager);

    let (fresh_manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "pidless-start-failure").await;
    let reconcile_error = fresh_manager
        .reconcile_stale_runtime_state()
        .await
        .expect_err("fresh daemon must preserve a pidless retained marker");
    let reconcile_error = format!("{reconcile_error:#}");
    assert!(
        reconcile_error.contains(
            "service `pidless-start-failure:web` has container evidence without a confirmable PID"
        ),
        "unexpected reconciliation error: {reconcile_error}"
    );
    let preserved = fresh_manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload preserved pidless evidence");
    assert_eq!(preserved.services[0].pid, None);
    assert_eq!(
        preserved.services[0].container_id.as_deref(),
        Some(retained_marker)
    );
}

#[tokio::test]
async fn runtime_persistence_retains_a_stopped_leaders_live_group_ownership() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("leaderless-group-project");
    let (manager, instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "leaderless-group").await;
    let runtime = crate::runtime::process::ProcessRuntime::new(dir.path().join("notify.sock"));
    let service_config = ServiceConfig::Legacy(ExecServiceConfig {
        command: Some("trap '' HUP; set +m; sleep 30 & exec sleep 0.2".to_owned()),
        ..Default::default()
    });
    let controller = Arc::new(Mutex::new(ExecController::new(
        "leaderless-group:web".to_owned(),
        runtime.clone(),
        service_config.clone(),
        project_path.clone(),
        None,
        HashMap::new(),
    )));
    controller
        .lock()
        .await
        .start()
        .await
        .expect("start process-group leader");
    let spawn_pid = {
        let controller = controller.lock().await;
        controller
            .owned_process_id()
            .expect("capture process-group leader PID")
    };
    let mut cleanup = ProcessGroupCleanup::new(spawn_pid);
    let spawn_identity = {
        let controller = controller.lock().await;
        controller
            .process_identity()
            .expect("capture process-group identity")
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if controller.lock().await.read_state().await.status == ServiceState::Stopped {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "process-group leader did not exit before the deadline"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        runtime
            .owned_process_or_group_exists(spawn_pid, &spawn_identity)
            .expect("inspect leaderless process group"),
        "the leader exits while its descendant group remains live (PID {spawn_pid}, PGID {})",
        spawn_identity.process_group_id
    );

    let runtime_controller: Arc<Mutex<dyn ServiceController>> = controller;
    let mut service =
        availability_test_service(instance_id, "leaderless-group", &project_path, false);
    service.service_config = service_config;
    service.runtime_state = ServiceRuntime::Controller(runtime_controller);
    manager
        .services
        .lock()
        .await
        .insert_display("leaderless-group:web".to_owned(), service);

    manager
        .persist_state_checked()
        .await
        .expect("persist stopped leader ownership");
    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload stopped leader ownership");
    let persisted = persisted
        .services
        .iter()
        .find(|service| service.name == "leaderless-group:web")
        .expect("persist leaderless service");
    assert_eq!(persisted.status, ServiceState::Stopped);
    assert_eq!(persisted.pid, Some(spawn_pid));
    assert_eq!(persisted.process_identity.as_ref(), Some(&spawn_identity));

    let error = manager
        .stop("leaderless-group:web")
        .await
        .expect_err("leaderless process group must fail closed");
    assert!(format!("{error:#}").contains("ownership cannot be revalidated"));
    let retained = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload retained leaderless ownership");
    let retained = retained
        .services
        .iter()
        .find(|service| service.name == "leaderless-group:web")
        .expect("retain leaderless service evidence");
    assert_eq!(retained.pid, Some(spawn_pid));
    assert_eq!(retained.process_identity.as_ref(), Some(&spawn_identity));

    let group = cleanup.group();
    assert!(matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(-group), None),
        Ok(()) | Err(nix::errno::Errno::EPERM)
    ));
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(-group), Signal::SIGKILL) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
        Err(error) => panic!("terminate leaderless test process group: {error}"),
    }
    for _ in 0..100 {
        if matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(-group), None),
            Err(nix::errno::Errno::ESRCH)
        ) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    manager
        .stop("leaderless-group:web")
        .await
        .expect("clear ownership after the leaderless group is gone");
    cleanup.disarm();
    let stopped = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload state after confirmed cleanup");
    let stopped = stopped
        .services
        .iter()
        .find(|service| service.name == "leaderless-group:web")
        .expect("retain stopped service record");
    assert_eq!(stopped.pid, None);
    assert_eq!(stopped.process_identity, None);
}

#[test]
fn stale_runtime_cleanup_rejects_reserved_and_current_group_identifiers() {
    let runtime = crate::runtime::process::ProcessRuntime::new(PathBuf::from("notify.sock"));
    for operation in [
        runtime.capture_process_identity(1).map(|_| ()),
        runtime.unverified_stale_process_exists(1).map(|_| ()),
    ] {
        assert!(
            format!("{}", operation.expect_err("PID 1 must be rejected"))
                .contains("reserved process ID 1")
        );
    }

    let process_group = u32::try_from(nix::unistd::getpgrp().as_raw())
        .expect("current process-group ID is positive");
    if process_group != std::process::id() {
        for operation in [
            runtime.capture_process_identity(process_group).map(|_| ()),
            runtime
                .unverified_stale_process_exists(process_group)
                .map(|_| ()),
        ] {
            assert!(
                format!(
                    "{}",
                    operation.expect_err("the current process group must be rejected")
                )
                .contains("current locald process group")
            );
        }
    }
}

#[test]
fn stale_runtime_cleanup_rejects_a_mismatched_process_identity() {
    let runtime = crate::runtime::process::ProcessRuntime::new(PathBuf::from("notify.sock"));
    let mut child = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn identity test process");
    let pid = child.id();
    let mut identity = runtime
        .capture_process_identity(pid)
        .expect("inspect identity test process")
        .expect("identity test process is live");
    identity.birth = Some(different_process_birth(
        identity
            .birth
            .as_ref()
            .expect("captured identity has process birth authority"),
    ));

    let error = runtime
        .verify_stale_process(pid, &identity)
        .expect_err("mismatched process identity must fail closed");
    assert!(format!("{error:#}").contains("was reused"));
    assert!(
        child
            .try_wait()
            .expect("inspect identity test process")
            .is_none()
    );
    child.kill().expect("terminate identity test process");
    child.wait().expect("reap identity test process");
}

#[test]
fn stale_runtime_identity_survives_exec_with_the_same_process_birth() {
    let runtime = crate::runtime::process::ProcessRuntime::new(PathBuf::from("notify.sock"));
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 0.5; exec sleep 2")
        .spawn()
        .expect("spawn exec identity test process");
    let pid = child.id();
    let identity = runtime
        .capture_process_identity(pid)
        .expect("inspect shell identity")
        .expect("shell process is live");
    let initial_executable = identity
        .executable
        .clone()
        .expect("shell executable is observable");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    let observed_after_exec = loop {
        let observed = runtime
            .capture_process_identity(pid)
            .expect("inspect process across exec")
            .expect("exec process remains live");
        if observed.executable.as_ref() != Some(&initial_executable) {
            break observed;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "test process did not exec before the deadline"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    assert_eq!(observed_after_exec.birth, identity.birth);
    assert_eq!(
        observed_after_exec.process_group_id,
        identity.process_group_id
    );
    assert!(
        runtime
            .verify_stale_process(pid, &identity)
            .expect("verify process after exec")
            .is_some()
    );

    child.kill().expect("terminate exec identity test process");
    child.wait().expect("reap exec identity test process");
}

#[test]
fn stale_runtime_cleanup_preserves_a_verified_group_after_its_leader_exits() {
    let runtime = crate::runtime::process::ProcessRuntime::new(PathBuf::from("notify.sock"));
    let mut leader = Command::new("sh");
    leader
        .arg("-c")
        .arg("sleep 30 & exec sleep 0.2")
        .process_group(0);
    let mut leader = leader.spawn().expect("spawn stale process-group leader");
    let pid = leader.id();
    let identity = runtime
        .capture_process_identity(pid)
        .expect("inspect stale process-group leader")
        .expect("stale process-group leader is live");
    assert_eq!(
        identity.process_group_id,
        i32::try_from(pid).expect("test process ID fits i32")
    );
    leader.wait().expect("reap stale process-group leader");

    let error = runtime
        .verify_stale_process(pid, &identity)
        .expect_err("live orphaned group must preserve cleanup evidence");
    assert!(format!("{error:#}").contains("verified process group"));

    let group = i32::try_from(pid).expect("test process-group ID fits i32");
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(-group), Signal::SIGKILL) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
        Err(error) => panic!("terminate stale test process group: {error}"),
    }
}

#[tokio::test]
async fn service_stop_ignores_runtime_snapshot_that_has_not_materialized() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("legacy-service-stop-project");
    let (mut manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "legacy-service-stop").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    write_availability_worker_config(
        &project_path,
        "legacy-service-stop",
        "legacy-service-stop.localhost",
        &["web"],
    );
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "legacy-service-stop:web".to_owned(),
                config: test_config_with_domain(
                    "legacy-service-stop",
                    "legacy-service-stop.localhost",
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
        .expect("persist pending service restore");
    let restore_plan = manager
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile pending service restore");

    manager
        .stop("legacy-service-stop:web")
        .await
        .expect("a stale runtime snapshot is not a live service");
    assert!(manager.services.lock().await.is_empty());

    manager.restore_policy_owned_projects(restore_plan).await;
    assert!(
        manager
            .get_service_controller("legacy-service-stop:web")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn stale_runtime_reconciliation_does_not_retarget_ambiguous_reused_path() {
    let dir = tempdir().expect("create temporary directory");
    let old_path = dir.path().join("legacy-old-path");
    let moved_path = dir.path().join("legacy-moved-path");
    let (mut manager, moved_id, _availability_data_dir) =
        availability_manager(dir.path(), &old_path, "legacy-moved").await;
    manager.factories.insert(
        0,
        MockServiceFactory::retry_prepare(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    std::fs::rename(&old_path, &moved_path).expect("move legacy project");
    let canonical_moved = std::fs::canonicalize(&moved_path).expect("canonical moved legacy path");
    std::fs::create_dir_all(&old_path).expect("recreate legacy path");
    write_availability_worker_config(
        &old_path,
        "legacy-replacement",
        "legacy-replacement.localhost",
        &["web"],
    );
    let canonical_old = std::fs::canonicalize(&old_path).expect("canonical reused legacy path");
    let replacement_discovery = Registry::discover(canonical_old.clone())
        .await
        .expect("discover legacy replacement");
    let replacement_id = {
        let mut registry = manager.publication.registry().lock().await;
        let moved = registry
            .instances
            .get_mut(&moved_id)
            .expect("moved legacy instance");
        moved.current_path = Some(canonical_moved.clone());
        // Retain the old locator as historical evidence so the path-only
        // runtime record is explicitly ambiguous.
        moved.last_known_path = canonical_old.clone();
        moved.presence = CatalogPresence::Active;
        registry.legacy_paths.insert(canonical_moved, moved_id);
        let replacement_id = registry
            .register_project(replacement_discovery, Some("legacy-replacement".to_owned()))
            .expect("register legacy replacement");
        let moved = registry
            .instances
            .get_mut(&moved_id)
            .expect("missing legacy instance");
        moved.current_path = None;
        moved.last_known_path = canonical_old.clone();
        moved.presence = CatalogPresence::Missing;
        replacement_id
    };
    assert_ne!(replacement_id, moved_id);
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "legacy-moved:web".to_owned(),
                config: test_config_with_domain("legacy-moved", "legacy-moved.localhost"),
                path: canonical_old,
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
        .expect("persist ambiguous legacy Running evidence");

    let restore_plan = manager
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile ambiguous legacy runtime evidence");
    manager.restore_policy_owned_projects(restore_plan).await;

    assert!(manager.services.lock().await.is_empty());
    assert!(
        manager
            .get_service_controller("legacy-replacement:web")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn stale_runtime_reconciliation_preserves_unconfirmed_process_evidence() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("unconfirmed-cleanup-project");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "unconfirmed-cleanup").await;
    let current_pid = std::process::id();
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "unconfirmed-cleanup:web".to_owned(),
                config: test_config_with_domain(
                    "unconfirmed-cleanup",
                    "unconfirmed-cleanup.localhost",
                ),
                path: project_path,
                pid: Some(current_pid),
                process_identity: None,
                container_id: Some("host-unconfirmed".to_owned()),
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
                health_source: HealthSource::None,
            }],
        })
        .await
        .expect("persist unconfirmed process evidence");

    let error = manager
        .reconcile_stale_runtime_state()
        .await
        .expect_err("the current daemon process cannot be treated as stale");
    assert!(format!("{error:#}").contains("current locald process"));

    let preserved = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload preserved process evidence");
    assert_eq!(preserved.services.len(), 1);
    assert_eq!(preserved.services[0].pid, Some(current_pid));
    assert_eq!(
        preserved.services[0].container_id.as_deref(),
        Some("host-unconfirmed")
    );
}

#[tokio::test]
async fn stale_runtime_reconciliation_never_signals_a_live_unverified_pid() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("unverified-live-project");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "unverified-live").await;
    let mut child = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn unverified test process");
    let stale_pid = child.id();
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "unverified-live:web".to_owned(),
                config: test_config_with_domain("unverified-live", "unverified-live.localhost"),
                path: project_path,
                pid: Some(stale_pid),
                process_identity: None,
                container_id: Some("host-unverified-live".to_owned()),
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
                health_source: HealthSource::None,
            }],
        })
        .await
        .expect("persist unverified live process evidence");

    let error = manager
        .reconcile_stale_runtime_state()
        .await
        .expect_err("live unverified process requires manual recovery");
    assert!(format!("{error:#}").contains("no verified ownership identity"));
    assert!(
        child
            .try_wait()
            .expect("inspect unverified test process")
            .is_none()
    );
    child.kill().expect("terminate unverified test process");
    child.wait().expect("reap unverified test process");

    let preserved = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload unverified process evidence");
    assert_eq!(preserved.services[0].pid, Some(stale_pid));
    assert!(preserved.services[0].process_identity.is_none());
}

#[tokio::test]
async fn stale_runtime_reconciliation_clears_confirmed_process_evidence() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("confirmed-cleanup-project");
    let (manager, _instance_id, _availability_data_dir) =
        availability_manager(dir.path(), &project_path, "confirmed-cleanup").await;
    let mut child = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn stale test process");
    let stale_pid = child.id();
    let process_identity = manager
        .runtime
        .process
        .capture_process_identity(stale_pid)
        .expect("inspect stale test process")
        .expect("stale test process is live");
    let waiter = std::thread::spawn(move || child.wait().expect("reap stale test process"));
    manager
        .services
        .state_manager()
        .save(&ServerState {
            services: vec![PersistedServiceState {
                service_key: None,
                name: "confirmed-cleanup:web".to_owned(),
                config: test_config_with_domain("confirmed-cleanup", "confirmed-cleanup.localhost"),
                path: project_path,
                pid: Some(stale_pid),
                process_identity: Some(process_identity),
                container_id: Some("host-confirmed".to_owned()),
                port: Some(3000),
                status: ServiceState::Running,
                health_status: HealthStatus::Healthy,
                health_source: HealthSource::None,
            }],
        })
        .await
        .expect("persist confirmed process evidence");

    let _restore_plan = manager
        .reconcile_stale_runtime_state()
        .await
        .expect("reconcile confirmed stale process");
    waiter.join().expect("join stale process reaper");

    let reconciled = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("reload reconciled process evidence");
    assert_eq!(reconciled.services.len(), 1);
    assert_eq!(reconciled.services[0].pid, None);
    assert_eq!(reconciled.services[0].container_id, None);
}

#[test]
fn trusted_launch_path_is_a_host_only_lowest_precedence_default() {
    let worker: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
type = "worker"
command = "run-web"
"#,
    )
    .expect("parse worker config");
    let trusted = "/trusted/bin:/usr/bin";
    let (inherited, _) = ProcessManager::effective_service_env(
        &worker,
        &HashMap::new(),
        &worker.services["web"],
        Some(trusted),
    );
    assert_eq!(inherited.get("PATH").map(String::as_str), Some(trusted));

    let dot_env = HashMap::from([("PATH".to_owned(), "/project/dot-env".to_owned())]);
    let (project_override, _) = ProcessManager::effective_service_env(
        &worker,
        &dot_env,
        &worker.services["web"],
        Some(trusted),
    );
    assert_eq!(
        project_override.get("PATH").map(String::as_str),
        Some("/project/dot-env")
    );

    let configured: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
type = "worker"
command = "run-web"

[services.web.env]
PATH = "/project/service"
"#,
    )
    .expect("parse configured worker");
    let (service_override, _) = ProcessManager::effective_service_env(
        &configured,
        &dot_env,
        &configured.services["web"],
        Some(trusted),
    );
    assert_eq!(
        service_override.get("PATH").map(String::as_str),
        Some("/project/service")
    );

    let container: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.redis]
type = "container"
image = "redis:7"
"#,
    )
    .expect("parse container config");
    let (container_env, _) = ProcessManager::effective_service_env(
        &container,
        &HashMap::new(),
        &container.services["redis"],
        Some(trusted),
    );
    assert!(!container_env.contains_key("PATH"));
}

#[test]
fn configured_service_name_uses_the_exact_project_prefix() {
    let config = LocaldConfig {
        project: ProjectConfig {
            name: "team:app".to_owned(),
            domain: Some("app.localhost".to_owned()),
            ..Default::default()
        },
        ..Default::default()
    };

    assert_eq!(
        ProcessManager::configured_service_name("team:app:db", &config),
        "db"
    );
    assert_eq!(
        ProcessManager::configured_service_name("another:web", &config),
        "another:web"
    );
}

#[test]
fn instance_lookup_preserves_colons_in_configured_service_names() {
    let instance_id = test_instance_id();
    let config = LocaldConfig {
        project: ProjectConfig {
            name: "team:app".to_owned(),
            ..Default::default()
        },
        ..Default::default()
    };
    let blue_key = ServiceKey::new(instance_id, "blue");
    let worker_blue_key = ServiceKey::new(instance_id, "worker:blue");
    let services = HashMap::from([
        (
            blue_key.clone(),
            test_service(
                config.clone(),
                ServiceConfig::Legacy(ExecServiceConfig::default()),
                ServiceRuntime::None,
                PathBuf::from("/team-app"),
            ),
        ),
        (
            worker_blue_key.clone(),
            test_service(
                config,
                ServiceConfig::Legacy(ExecServiceConfig::default()),
                ServiceRuntime::None,
                PathBuf::from("/team-app"),
            ),
        ),
    ]);

    assert_eq!(
        ProcessManager::service_key_for_instance(&services, instance_id, "worker:blue"),
        Some(worker_blue_key.clone())
    );
    assert_eq!(
        ProcessManager::service_key_for_instance(&services, instance_id, "team:app:worker:blue"),
        Some(worker_blue_key.clone())
    );
    assert_eq!(
        ProcessManager::service_key_for_instance(&services, instance_id, "legacy:worker:blue"),
        Some(worker_blue_key)
    );
    assert_eq!(
        ProcessManager::service_key_for_instance(&services, instance_id, "legacy:blue"),
        Some(blue_key)
    );
}

#[test]
fn explicit_service_wildcards_require_native_localhost_resolution() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"
domain = "app.test"

[services.frame]
command = "frame"
domains = ["frame", "*.frame"]
"#,
    )
    .expect("parse custom-domain config");

    let error = ProcessManager::build_domain_claims(test_instance_id(), &config, None)
        .expect_err("custom suffix cannot publish an unresolved wildcard");
    assert!(format!("{error:#}").contains("require a `.localhost` project namespace"));
}

#[test]
fn test_postgres_reset_uses_xdg_path() {
    let key = ServiceKey::new(test_instance_id(), "test-postgres");
    let expected = crate::service::postgres::data_dir_for(&key);
    let actual = ProcessManager::postgres_data_dir(&key);

    assert_eq!(actual, expected);
    assert!(actual.ends_with(PathBuf::from("postgres").join(key.resource_id())));
}

#[tokio::test]
async fn test_url_generation_clean_ports() {
    let name = "test".to_string();
    let path = None;
    let health_status = locald_core::state::HealthStatus::Healthy;
    let health_source = locald_core::state::HealthSource::None;

    // Helper to create a running snapshot
    let running_snapshot = || RuntimeSnapshot::Static {
        is_running: true,
        pid: Some(123),
        port: Some(3000),
    };

    // Case 1: HTTP on port 80 -> No port in URL
    let status = ProcessManager::build_service_status(
        test_instance_id(),
        name.clone(),
        name.clone(),
        Some("app.test".to_string()),
        path.clone(),
        (Some(80), None), // HTTP=80, HTTPS=None
        health_status,
        health_source,
        running_snapshot(),
        None,
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status.url, Some("http://app.test".to_string()));

    // Case 2: HTTPS on port 443 -> No port in URL
    let status = ProcessManager::build_service_status(
        test_instance_id(),
        name.clone(),
        name.clone(),
        Some("app.test".to_string()),
        path.clone(),
        (Some(80), Some(443)), // HTTP=80, HTTPS=443
        health_status,
        health_source,
        running_snapshot(),
        None,
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status.url, Some("https://app.test".to_string()));

    // Case 3: HTTP on non-standard port -> Port in URL
    let status = ProcessManager::build_service_status(
        test_instance_id(),
        name.clone(),
        name.clone(),
        Some("app.test".to_string()),
        path.clone(),
        (Some(8080), None),
        health_status,
        health_source,
        running_snapshot(),
        None,
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status.url, Some("http://app.test:8080".to_string()));

    // Case 4: HTTPS on non-standard port -> Port in URL
    let status = ProcessManager::build_service_status(
        test_instance_id(),
        name.clone(),
        name.clone(),
        Some("app.test".to_string()),
        path.clone(),
        (None, Some(8443)),
        health_status,
        health_source,
        running_snapshot(),
        None,
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status.url, Some("https://app.test:8443".to_string()));

    // Case 5: Privileged ports (80/443). URLs should NOT contain port numbers.
    let status = ProcessManager::build_service_status(
        test_instance_id(),
        name.clone(),
        name.clone(),
        Some("myapp.localhost".to_string()),
        path.clone(),
        (Some(80), Some(443)),
        health_status,
        health_source,
        running_snapshot(),
        None,
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status.url, Some("https://myapp.localhost".to_string()));
    // Verify no high port leaks into URLs
    assert!(!status.url.as_deref().unwrap_or("").contains("8443"));
    assert!(!status.url.as_deref().unwrap_or("").contains("8080"));

    // Portless workers never advertise a routed domain, even when the
    // project owns one and the runtime snapshot contains stale port data.
    let worker_config = ServiceConfig::Typed(TypedServiceConfig::Worker(
        locald_core::config::WorkerServiceConfig::default(),
    ));
    let status = ProcessManager::build_service_status(
        test_instance_id(),
        "worker".to_owned(),
        "worker".to_owned(),
        Some("worker.app.test".to_owned()),
        path,
        (Some(80), Some(443)),
        health_status,
        health_source,
        running_snapshot(),
        Some(&worker_config),
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status.service_type, locald_core::ipc::ServiceType::Worker);
    assert_eq!(status.url, None);
}

#[tokio::test]
async fn event_subscription_has_an_atomic_snapshot_live_boundary() {
    let dir = tempdir().expect("create temporary directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    let key = test_service_key(instance_id, "alpha:api:worker");
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "alpha:api:worker",
        RuntimeState {
            pid: Some(42),
            port: Some(3000),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let mut service = test_service(
        test_config_with_domain("alpha", "alpha.localhost"),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(controller),
        dir.path().to_path_buf(),
    );
    service.instance_id = instance_id;
    manager.services.lock().await.insert(key.clone(), service);

    let log_entry = |timestamp, message: &str| LogEntry {
        timestamp,
        service: String::new(),
        instance_id: None,
        service_name: None,
        service_domain: None,
        stream: locald_core::ipc::LogStream::Stdout,
        message: message.to_owned(),
    };
    manager
        .broadcast_log(key.clone(), 1, log_entry(1, "recent"))
        .await;

    let (mut events, recent) = manager.subscribe_events_with_log_snapshot();
    manager.broadcast_log(key, 1, log_entry(2, "live")).await;

    assert_eq!(
        recent
            .iter()
            .map(|entry| entry.message.as_str())
            .collect::<Vec<_>>(),
        ["recent"]
    );
    let event = events.recv().await.expect("live event follows snapshot");
    assert!(matches!(event, Event::Log(entry) if entry.message == "live"));
}

#[tokio::test]
async fn test_stop_project_targets_matching_paths() {
    let dir = tempdir().unwrap();
    let notify_path = dir.path().join("notify.sock");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::with_path(
        dir.path().join("catalog.json"),
    )));
    let attachments = Arc::new(Mutex::new(AttachmentStore::new(
        dir.path().join("attachments.json"),
    )));

    let manager = ProcessManager::new(notify_path, state_manager, registry, attachments, None)
        .expect("Failed to create ProcessManager");

    let project_path = dir.path().join("project");
    let other_path = dir.path().join("other");

    let service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    let service = |instance_id, path: PathBuf| Service {
        instance_id,
        controller_generation: 1,
        projection_generation: 1,
        config: LocaldConfig::default(),
        service_config: service_config.clone(),
        resolved_env: HashMap::new(),
        runtime_state: ServiceRuntime::None,
        sticky_port: None,
        pending_port_guard: None,
        generated_files: None,
        path,
        health_status: HealthStatus::Healthy,
        health_source: HealthSource::None,
        warnings: Vec::new(),
    };

    {
        let mut services = manager.services.lock().await;
        services.insert_display(
            "project:web",
            service(test_instance_id(), project_path.clone()),
        );
        services.insert_display(
            "other:web",
            service(alternate_test_instance_id(), other_path),
        );
    }

    manager.stop_project(&project_path).await.unwrap();

    let services = manager.services.lock().await;
    assert_eq!(
        services[&test_service_key(test_instance_id(), "project:web")].health_status,
        HealthStatus::Unknown
    );
    assert_eq!(
        services[&test_service_key(alternate_test_instance_id(), "other:web")].health_status,
        HealthStatus::Healthy
    );
}

#[tokio::test]
async fn test_project_detach_normalizes_the_path_before_stopping_services() {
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
    .expect("create process manager");
    manager.set_host_syncer(MockHostSetWriter::noop());
    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).expect("create project directory");
    let canonical = std::fs::canonicalize(&project_path).expect("canonical project path");
    let noncanonical = project_path.join("..").join("project");
    let source = AttachmentSource::Editor {
        name: "vscode".to_owned(),
        id: "window".to_owned(),
        pid: Some(std::process::id()),
    };
    attachments
        .lock()
        .await
        .attach(Attachment {
            project_path: canonical.clone(),
            source: source.clone(),
            created_at: SystemTime::now(),
        })
        .expect("attach editor");

    insert_test_service(
        &mut *manager.services.lock().await,
        "project:web".to_owned(),
        Service {
            instance_id: test_instance_id(),
            controller_generation: 1,
            projection_generation: 1,
            config: LocaldConfig::default(),
            service_config: ServiceConfig::Legacy(ExecServiceConfig::default()),
            resolved_env: HashMap::new(),
            runtime_state: ServiceRuntime::None,
            sticky_port: None,
            pending_port_guard: None,
            generated_files: None,
            path: canonical,
            health_status: HealthStatus::Healthy,
            health_source: HealthSource::None,
            warnings: Vec::new(),
        },
    );

    manager
        .project_detach(noncanonical, Some(source))
        .await
        .expect("detach last owner");

    assert!(
        attachments
            .lock()
            .await
            .attachments_for(&project_path)
            .is_empty()
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("project:web")
            .expect("test service")
            .health_status,
        HealthStatus::Unknown
    );
}

#[tokio::test]
async fn unresolved_project_reaper_keeps_owner_evidence_until_stop_succeeds() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("unresolved-reaper-project");
    std::fs::create_dir(&project_path).expect("create unresolved project directory");
    let canonical =
        std::fs::canonicalize(&project_path).expect("canonical unresolved project path");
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
    .expect("create unresolved reaper manager");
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
    let stop_attempts = Arc::new(AtomicUsize::new(0));
    let first_stop_entered = Arc::new(tokio::sync::Notify::new());
    let release_first_stop = Arc::new(tokio::sync::Notify::new());
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new(
            "unresolved-reaper:web".to_owned(),
            RuntimeState {
                pid: Some(42),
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
    ));
    insert_test_service(
        &mut *manager.services.lock().await,
        "unresolved-reaper:web".to_owned(),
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

    let first_reap = tokio::spawn({
        let manager = manager.clone();
        let canonical = canonical.clone();
        async move { manager.reconcile_legacy_attachment_project(canonical).await }
    });
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, first_stop_entered.notified())
        .await
        .expect("first unresolved stop reaches its controller");

    assert!(
        !attachments
            .lock()
            .await
            .attachments_for(&project_path)
            .is_empty(),
        "a daemon exit while stop is in flight leaves retry evidence durable"
    );

    release_first_stop.notify_one();
    let first_error = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, first_reap)
        .await
        .expect("first unresolved reap completes")
        .expect("first unresolved reap task joins")
        .expect_err("first unresolved stop failure surfaces");
    assert!(format!("{first_error:#}").contains("injected first stop failure"));
    assert_eq!(stop_attempts.load(Ordering::SeqCst), 1);
    assert!(
        !attachments
            .lock()
            .await
            .attachments_for(&project_path)
            .is_empty(),
        "failed stop preserves the owner evidence for the next sweep"
    );

    manager
        .reconcile_legacy_attachment_project(canonical)
        .await
        .expect("later sweep retries and completes the unresolved stop");

    assert!(
        attachments
            .lock()
            .await
            .attachments_for(&project_path)
            .is_empty()
    );
    assert_eq!(stop_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        controller.lock().await.read_state().await.status,
        ServiceState::Stopped
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("unresolved-reaper:web")
            .expect("test service")
            .health_status,
        HealthStatus::Unknown
    );
}

#[tokio::test]
async fn removing_project_preserves_claim_and_controller_when_stop_fails() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("busy-project");
    std::fs::create_dir(&project_path).expect("create project");
    let mut catalog = Registry::with_path(dir.path().join("catalog.json"));
    let discovery = Registry::discover(project_path.clone())
        .await
        .expect("discover project");
    let instance_id = catalog
        .register_project(discovery, Some("busy".to_owned()))
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "busy.localhost".parse().expect("valid domain"),
                instance_id,
                "busy:web".to_owned(),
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
    let manager = ProcessManager::new(
        dir.path().join("notify.sock"),
        state_manager,
        registry.clone(),
        attachments,
        None,
    )
    .expect("create process manager");
    let controller = Arc::new(Mutex::new(MockController::failing_stop(
        "busy:web",
        RuntimeState {
            pid: Some(43),
            port: Some(3001),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    let mut service = test_service(
        test_config_with_domain("busy", "busy.localhost"),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(controller),
        canonical_path,
    );
    service.instance_id = instance_id;
    manager
        .services
        .lock()
        .await
        .insert_display("busy:web".to_owned(), service);
    manager.logs.push_buffered_log_for_test(
        ServiceKey::new(instance_id, "web"),
        LogEntry {
            timestamp: 1,
            service: "busy:web".to_owned(),
            instance_id: Some(instance_id),
            service_name: Some("web".to_owned()),
            service_domain: None,
            stream: locald_core::ipc::LogStream::Stderr,
            message: "preserved failure history".to_owned(),
        },
    );

    let error = manager
        .remove_project(&project_path)
        .await
        .expect_err("stop failure must block removal");

    assert!(format!("{error:#}").contains("injected stop failure"));
    assert!(registry.lock().await.instances.contains_key(&instance_id));
    assert!(
        manager
            .domain_index()
            .snapshot()
            .resolve("busy.localhost")
            .is_some()
    );
    assert!(manager.get_service_controller("busy:web").await.is_some());
    assert_eq!(
        manager.get_recent_logs_for_instance(Some(instance_id))[0].message,
        "preserved failure history"
    );
}

#[tokio::test]
async fn conflicting_project_claim_fails_before_service_mutation() {
    let dir = tempdir().expect("create temporary directory");
    let first_path = dir.path().join("first-project");
    let second_path = dir.path().join("second-project");
    std::fs::create_dir(&first_path).expect("create first project");
    std::fs::create_dir(&second_path).expect("create second project");
    let project_config = |name: &str, domain: &str, include_api: bool| {
        format!(
            r#"
[project]
name = "{name}"
domain = "{domain}"

[services.web]
type = "worker"
command = "sleep 30"

[services.web.env]
PATH = "/usr/bin:/bin"
{}
"#,
            if include_api {
                r#"
[services.api]
type = "worker"
command = "sleep 30"

[services.api.env]
PATH = "/usr/bin:/bin"
"#
            } else {
                ""
            }
        )
    };
    std::fs::write(
        first_path.join("locald.toml"),
        project_config("first", "first.localhost", false),
    )
    .expect("write first config");
    std::fs::write(
        second_path.join("locald.toml"),
        project_config("second", "second.localhost", true),
    )
    .expect("write second config");
    let state_manager = Arc::new(StateManager::with_path(dir.path().join("state.json")));
    let catalog_path = dir.path().join("catalog.json");
    let registry = Arc::new(Mutex::new(Registry::with_path(catalog_path.clone())));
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

    manager
        .apply_config(first_path.clone(), None, false)
        .await
        .expect("start first project");
    manager
        .apply_config(second_path.clone(), None, false)
        .await
        .expect("start second project");
    let first_controller = manager
        .get_service_controller("first:web")
        .await
        .expect("first controller");
    let second_web_controller = manager
        .get_service_controller("second:web")
        .await
        .expect("second web controller");
    let second_api_controller = manager
        .get_service_controller("second:api")
        .await
        .expect("second api controller");
    let catalog_before = std::fs::read(&catalog_path).expect("read existing catalog");
    let registry_before = registry.lock().await.clone();
    let domain_index_before = manager.domain_index().snapshot();
    let host_sync_calls_before = host_sync_calls
        .lock()
        .expect("recording host sync mutex poisoned")
        .clone();

    std::fs::write(
        second_path.join("locald.toml"),
        project_config("second", "first.localhost", true),
    )
    .expect("write conflicting second config");
    let error = manager
        .apply_config(second_path.clone(), None, false)
        .await
        .expect_err("conflicting project must fail");

    assert!(error.to_string().contains("first:web"));
    assert!(error.to_string().contains("second:web"));
    assert_eq!(
        std::fs::read(&catalog_path).expect("read catalog after rejected reload"),
        catalog_before
    );
    assert_eq!(*registry.lock().await, registry_before);
    assert_eq!(
        manager.domain_index().snapshot().as_ref(),
        domain_index_before.as_ref()
    );
    assert_eq!(
        *host_sync_calls
            .lock()
            .expect("recording host sync mutex poisoned"),
        host_sync_calls_before
    );
    assert!(Arc::ptr_eq(
        &first_controller,
        &manager
            .get_service_controller("first:web")
            .await
            .expect("first controller remains")
    ));
    assert!(Arc::ptr_eq(
        &second_web_controller,
        &manager
            .get_service_controller("second:web")
            .await
            .expect("second web controller remains")
    ));
    assert!(Arc::ptr_eq(
        &second_api_controller,
        &manager
            .get_service_controller("second:api")
            .await
            .expect("second api controller remains")
    ));
    for (domain, service) in [
        ("first.localhost", "first:web"),
        ("second.localhost", "second:web"),
        ("api.second.localhost", "second:api"),
    ] {
        assert!(matches!(
            manager
                .resolve_service_by_domain(domain)
                .await
                .expect("published route remains"),
            locald_core::resolver::DomainResolution::Service { ref name, .. }
                if name == service
        ));
        assert_eq!(
            crate::tls::owned_server_name(&manager.domain_index(), domain),
            Some(domain.to_owned())
        );
    }
    assert!(
        manager
            .resolve_service_by_domain("api.first.localhost")
            .await
            .is_none()
    );
    assert!(
        crate::tls::owned_server_name(&manager.domain_index(), "api.first.localhost").is_none()
    );

    manager
        .stop_project(&second_path)
        .await
        .expect("stop second project");
    for domain in ["second.localhost", "api.second.localhost"] {
        assert_eq!(
            crate::tls::owned_server_name(&manager.domain_index(), domain),
            Some(domain.to_owned()),
            "stopped project domains remain owned for the paused surface"
        );
    }
    manager
        .stop_project(&first_path)
        .await
        .expect("stop first project");
}

#[tokio::test]
async fn test_concurrency_guard() {
    let guard = ConcurrencyGuard::new();
    let run_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // We use a notify to control the execution flow of the "inner" task
    let notify = Arc::new(tokio::sync::Notify::new());

    let run_count_clone = run_count.clone();
    let notify_clone = notify.clone();

    // The task function
    let task = move || {
        let run_count = run_count_clone.clone();
        let notify = notify_clone.clone();
        async move {
            run_count.fetch_add(1, Ordering::SeqCst);
            // Wait for notification to proceed
            notify.notified().await;
            Ok(())
        }
    };

    // 1. Start the first run
    let guard_clone = guard.clone();
    let task_clone = task.clone();
    let handle = tokio::spawn(async move { guard_clone.run(task_clone).await });

    // Wait for it to start (spin wait is ugly but simple for this)
    while run_count.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(run_count.load(Ordering::SeqCst), 1);

    // 2. Trigger a second run (should be queued)
    let guard_clone2 = guard.clone();
    let task_clone2 = task.clone();
    let second_handle = tokio::spawn(async move { guard_clone2.run(task_clone2).await });

    // Give it a moment to queue
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    // Should still be 1 because first run is blocked on notify
    assert_eq!(run_count.load(Ordering::SeqCst), 1);

    // 3. Unblock the first run
    notify.notify_one();

    // Wait for second run to start
    while run_count.load(Ordering::SeqCst) == 1 {
        tokio::task::yield_now().await;
    }
    assert_eq!(run_count.load(Ordering::SeqCst), 2);

    // 4. Unblock the second run
    notify.notify_one();

    // Wait for handle to finish
    handle.await.unwrap().unwrap();
    second_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn expired_post_admission_waits_vacate_before_revalidation_and_final_transition() {
    let directory = tempdir().expect("create post-admission publisher fixture");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create post-admission publisher project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "post-admission-publisher"
domain = "post-admission-publisher.localhost"

[services.workbench]
type = "published"
domains = ["workbench"]
"#,
    )
    .expect("write post-admission publisher configuration");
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
    .expect("create post-admission publisher manager");
    manager.use_sandbox_host_set_writer();
    manager.set_https_port(Some(4443)).await;
    manager
        .apply_config(project_path.clone(), None, false)
        .await
        .expect("catalogue post-admission publisher declaration");
    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve post-admission publisher instance");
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
        PublisherPrincipal::new(501, 47, crate::publication::PublisherProcessBirth::Test(6));

    let revalidation_reached = Arc::new(Notify::new());
    manager.set_pause_hook(
        HookPoint::PublisherPostAdmissionRevalidation,
        ConfigPublicationHook {
            reached: revalidation_reached.clone(),
            resume: Arc::new(Notify::new()),
        },
    );
    let revalidation_waiter = tokio::spawn({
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
        revalidation_reached.notified(),
    )
    .await
    .expect("first Begin reaches post-admission identity revalidation");
    let deadline = manager
        .publisher
        .begin_operations()
        .deadline(&key)
        .expect("post-admission Begin retains its original deadline");
    manager
        .publisher
        .authority()
        .timeout_candidate_preparation_deadline_for_test(&deadline);
    let error = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, revalidation_waiter)
        .await
        .expect("expired revalidation returns without releasing its gate")
        .expect("join expired revalidation")
        .expect_err("expired revalidation cannot complete Begin");
    assert_eq!(
        error.code(),
        publisher_protocol::StableErrorCode::PreparationTimedOut
    );
    let _ = manager
        .publisher
        .authority()
        .timeout_candidate_preparation_for_test(&key)
        .await
        .expect("retire the post-admission candidate if still present");
    assert_eq!(
        manager.test_counter(TestCounter::PublisherPostAdmissionRevalidation),
        0,
        "expired work must not start the post-admission Git identity lookup"
    );

    let final_transition_reached = Arc::new(Notify::new());
    let final_transition_resume = Arc::new(Notify::new());
    manager.set_pause_hook(
        HookPoint::PublisherFinalTransition,
        ConfigPublicationHook {
            reached: final_transition_reached.clone(),
            resume: final_transition_resume.clone(),
        },
    );
    let final_transition_waiter = tokio::spawn({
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
        final_transition_reached.notified(),
    )
    .await
    .expect("second Begin reaches the final publisher transition boundary");
    let transition_guard = manager.publisher.transition_lock().lock().await;
    final_transition_resume.notify_one();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        loop {
            if manager.test_counter(TestCounter::PublisherFinalTransitionWait) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("second Begin queues on the held final transition lock");
    assert!(!final_transition_waiter.is_finished());
    let deadline = manager
        .publisher
        .begin_operations()
        .deadline(&key)
        .expect("final-transition Begin retains its original deadline");
    manager
        .publisher
        .authority()
        .timeout_candidate_preparation_deadline_for_test(&deadline);
    let error = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, final_transition_waiter)
        .await
        .expect("expired final transition returns while its lock remains held")
        .expect("join expired final transition")
        .expect_err("expired final transition cannot commit authority");
    assert_eq!(
        error.code(),
        publisher_protocol::StableErrorCode::PreparationTimedOut
    );
    let _ = manager
        .publisher
        .authority()
        .timeout_candidate_preparation_for_test(&key)
        .await
        .expect("retire the final-transition candidate if still present");
    drop(transition_guard);

    let prepared = tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        manager.begin_published_endpoint_acquisition(begin_arguments(), principal),
    )
    .await
    .expect("successor proceeds after both expired post-admission waits vacate")
    .expect("successor acquires a fresh attempt");
    assert_eq!(
        prepared.origin().as_str(),
        "https://workbench.post-admission-publisher.localhost:4443"
    );
    assert_eq!(
        manager.test_counter(TestCounter::PublisherPostAdmissionRevalidation),
        2,
        "only the final-transition attempt and successor perform revalidation"
    );
    assert_eq!(
        manager.test_counter(TestCounter::PublisherFinalTransitionWait),
        2,
        "the expired lock waiter vacates and the successor enters once"
    );
}

#[tokio::test]
async fn named_listener_allocation_is_instance_scoped_sticky_and_releasable() {
    fn reserve(port: u16) -> std::io::Result<(u16, Vec<std::net::TcpListener>)> {
        static NEXT_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(30000);
        Ok((
            if port == 0 {
                NEXT_PORT.fetch_add(1, Ordering::SeqCst)
            } else {
                port
            },
            Vec::new(),
        ))
    }

    let dir = tempdir().expect("create listener allocation directory");
    let mut manager = readiness_test_manager(dir.path());
    // This is an allocation-policy test. Real sockets cannot guarantee
    // reuse after stop releases them: another test/process may bind either
    // family in that interval. Keep real dual-family socket coverage in
    // port_allocator tests and the prepare-reservation integration test.
    manager.port_allocator = PortAllocator::with_reserver(reserve);
    let service_config: ServiceConfig = toml::from_str(
        r#"
command = "serve"
listeners = ["chat", "hmr"]
"#,
    )
    .expect("parse listener service");
    let first_key = ServiceKey::new(test_instance_id(), "web");
    let second_key = ServiceKey::new(
        "00000000-0000-4000-8000-000000000002"
            .parse::<ProjectInstanceId>()
            .expect("second instance ID"),
        "web",
    );
    let first_primary = manager
        .port_allocator
        .allocate()
        .expect("allocate first primary");
    let second_primary = manager
        .port_allocator
        .allocate()
        .expect("allocate second primary");

    let first = manager
        .allocate_listener_runtime(
            &first_key,
            &service_config,
            Some(first_primary.port()),
            "app:web",
        )
        .await
        .expect("allocate first listener runtime");
    let second = manager
        .allocate_listener_runtime(
            &second_key,
            &service_config,
            Some(second_primary.port()),
            "app:web",
        )
        .await
        .expect("allocate second listener runtime");

    let first_ports = first
        .bindings
        .listeners()
        .values()
        .copied()
        .collect::<HashSet<_>>();
    let second_ports = second
        .bindings
        .listeners()
        .values()
        .copied()
        .collect::<HashSet<_>>();
    assert_eq!(first_ports.len(), 2);
    assert_eq!(second_ports.len(), 2);
    assert!(first_ports.is_disjoint(&second_ports));
    assert!(!first_ports.contains(&first_primary.port()));
    assert!(!second_ports.contains(&second_primary.port()));

    let sticky_bindings = first.bindings.clone();
    manager
        .publisher
        .listener_runtimes()
        .lock()
        .await
        .insert(first_key.clone(), first);
    let mut stopped_service = test_service(
        test_config_with_domain("app", "app.localhost"),
        service_config.clone(),
        ServiceRuntime::None,
        dir.path().to_path_buf(),
    );
    stopped_service.instance_id = first_key.instance();
    manager
        .services
        .lock()
        .await
        .insert(first_key.clone(), stopped_service);
    manager
        .stop_service_instance_runtime_locked(&first_key)
        .await
        .expect("stop releases listener guards");
    {
        let listener_runtimes = manager.publisher.listener_runtimes().lock().await;
        let stopped = listener_runtimes
            .get(&first_key)
            .expect("stopped listener runtime remains sticky");
        assert!(stopped.guards.is_empty());
        assert_eq!(stopped.bindings, sticky_bindings);
    }

    let restarted = manager
        .allocate_listener_runtime(
            &first_key,
            &service_config,
            Some(first_primary.port()),
            "app:web",
        )
        .await
        .expect("reallocate sticky listeners");
    assert_eq!(restarted.bindings, sticky_bindings);
    drop(restarted);

    // A now-occupied sticky port must be replaced, while available sticky
    // ports retain their identity. Pending guards model contention exactly.
    let (occupied_name, occupied_port) = sticky_bindings.listeners().iter().next().unwrap();
    let _occupied = manager
        .port_allocator
        .try_allocate_specific(*occupied_port)
        .expect("reserve one stopped listener port");
    let relocated = manager
        .allocate_listener_runtime(
            &first_key,
            &service_config,
            Some(first_primary.port()),
            "app:web",
        )
        .await
        .expect("relocate occupied sticky listener");
    for (name, port) in sticky_bindings.listeners() {
        if name == occupied_name {
            assert_ne!(relocated.bindings.listeners()[name], *port);
        } else {
            assert_eq!(relocated.bindings.listeners()[name], *port);
        }
    }

    manager.remove_listener_runtime(&first_key).await;
    assert!(
        !manager
            .publisher
            .listener_runtimes()
            .lock()
            .await
            .contains_key(&first_key)
    );
}

#[tokio::test]
async fn named_listener_sockets_remain_reserved_through_prepare() {
    let dir = tempdir().expect("create listener preparation directory");
    let project_path = dir.path().join("listener-preparation-project");
    let (mut manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, "listener-preparation").await;
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "listener-preparation"
domain = "listener-preparation.localhost"

[services.web]
type = "worker"
command = "unused-by-test-factory"
listeners = ["chat"]

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write listener preparation config");
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load listener preparation availability");
    availability
        .set_always_on(true)
        .await
        .expect("seed listener preparation policy");

    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    let start_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::blocking_prepare(
            prepare_entered.clone(),
            release_prepare.clone(),
            start_count.clone(),
            Arc::new(AtomicUsize::new(0)),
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
        .expect("listener-owned service enters prepare");

    let key = ServiceKey::new(instance_id, "web");
    let listener_port = manager
        .publisher
        .listener_runtimes()
        .lock()
        .await
        .get(&key)
        .and_then(|runtime| runtime.bindings.listener_port("chat"))
        .expect("prepared service publishes its listener binding");
    let bind_error = std::net::TcpListener::bind(("127.0.0.1", listener_port))
        .expect_err("listener socket remains reserved during prepare");
    assert_eq!(bind_error.kind(), std::io::ErrorKind::AddrInUse);

    release_prepare.notify_one();
    convergence
        .await
        .expect("listener convergence task joins")
        .expect("listener convergence completes");
    assert_eq!(start_count.load(Ordering::SeqCst), 1);

    let rebound = std::net::TcpListener::bind(("127.0.0.1", listener_port))
        .expect("reservation listener is released immediately before start");
    drop(rebound);
}

#[tokio::test]
async fn candidate_runtime_bindings_resolve_before_service_publication() {
    let dir = tempdir().expect("create listener interpolation directory");
    let manager = readiness_test_manager(dir.path());
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "serve"
listeners = ["chat", "hmr"]

[services.web.env]
PRIMARY = "${services.web.port}"
CHAT = "${services.web.listeners.chat.port}"
COMBINED = "${services.web.port}:${services.web.listeners.hmr.port}"
"#,
    )
    .expect("parse listener interpolation config");
    let service_config = config.services.get("web").expect("web service");
    let primary = manager.port_allocator.allocate().expect("allocate primary");
    let runtime = manager
        .allocate_listener_runtime(
            &ServiceKey::new(test_instance_id(), "web"),
            service_config,
            Some(primary.port()),
            "app:web",
        )
        .await
        .expect("allocate listener runtime");

    let resolved = manager
        .resolve_env_with_candidate_bindings(
            service_config.env(),
            &config,
            test_instance_id(),
            "app:web",
            &runtime.bindings,
            None,
        )
        .await
        .expect("resolve candidate bindings");

    assert_eq!(resolved["PRIMARY"], primary.port().to_string());
    assert_eq!(
        resolved["CHAT"],
        runtime
            .bindings
            .listener_port("chat")
            .expect("chat listener")
            .to_string()
    );
    assert_eq!(
        resolved["COMBINED"],
        format!(
            "{}:{}",
            primary.port(),
            runtime.bindings.listener_port("hmr").expect("hmr listener")
        )
    );
    assert!(manager.services.lock().await.is_empty());
}

#[tokio::test]
async fn portless_worker_uses_owned_process_liveness() {
    let dir = tempdir().expect("create worker readiness directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    let mut controller = MockController::new(
        "readiness:worker",
        RuntimeState {
            pid: Some(42),
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Unknown,
        },
    );
    controller.owned_process_id = Some(42);
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(controller));
    let mut service = test_service(
        LocaldConfig::default(),
        ServiceConfig::Typed(TypedServiceConfig::Worker(
            locald_core::config::WorkerServiceConfig::default(),
        )),
        ServiceRuntime::Controller(controller),
        dir.path().to_path_buf(),
    );
    service.health_status = HealthStatus::Starting;
    manager
        .services
        .lock()
        .await
        .insert_display("readiness:worker".to_owned(), service);

    manager
        .wait_for_health("readiness:worker", instance_id)
        .await
        .expect("live worker becomes ready");
    let services = manager.services.lock().await;
    assert_eq!(
        services
            .get_display("readiness:worker")
            .expect("test service")
            .health_status,
        HealthStatus::Healthy
    );
    assert_eq!(
        services
            .get_display("readiness:worker")
            .expect("test service")
            .health_source,
        HealthSource::Explicit
    );
}

#[tokio::test(start_paused = true)]
async fn portless_worker_requires_owned_process_identity() {
    let dir = tempdir().expect("create worker readiness directory");
    let manager = readiness_test_manager(dir.path());
    let instance_id = test_instance_id();
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "readiness:worker",
        RuntimeState {
            pid: Some(42),
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Unknown,
        },
    )));
    let mut service = test_service(
        LocaldConfig::default(),
        ServiceConfig::Typed(TypedServiceConfig::Worker(
            locald_core::config::WorkerServiceConfig::default(),
        )),
        ServiceRuntime::Controller(controller),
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
    tokio::time::advance(SERVICE_READINESS_TIMEOUT).await;
    let error = readiness
        .await
        .expect("worker readiness task joins")
        .expect_err("unowned PID evidence cannot satisfy worker readiness");
    assert!(format!("{error:#}").contains("owned process liveness"));
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("readiness:worker")
            .expect("test service")
            .health_status,
        HealthStatus::Unhealthy
    );
    assert_eq!(
        manager
            .services
            .lock()
            .await
            .get_display("readiness:worker")
            .expect("test service")
            .health_source,
        HealthSource::Explicit,
        "terminal worker readiness records its owned-process contract"
    );
    let persisted = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load persisted worker readiness failure");
    assert_eq!(persisted.services[0].health_source, HealthSource::Explicit);
}

#[test]
fn ensure_project_normalizes_a_procfile_locator_to_its_project_root() {
    let dir = tempdir().expect("create Procfile locator directory");
    let project_path = dir.path().join("procfile-project");
    std::fs::create_dir(&project_path).expect("create Procfile-only project");
    let procfile_path = project_path.join("Procfile");
    std::fs::write(&procfile_path, "web: unused-by-test-factory\n")
        .expect("write project Procfile");

    let normalized = ProcessManager::normalize_ensure_project_root_blocking(&procfile_path)
        .expect("normalize supported Procfile locator");

    assert_eq!(
        normalized,
        std::fs::canonicalize(&project_path).expect("canonicalize Procfile project root")
    );
}

#[tokio::test]
async fn ensure_project_registers_then_returns_ready_semantic_urls() {
    let dir = tempdir().expect("create EnsureProject directory");
    let project_path = dir.path().join("ensure-project");
    std::fs::create_dir(&project_path).expect("create EnsureProject project");
    std::fs::write(
        project_path.join("locald.toml"),
        r#"
[project]
name = "ensure-project"
domain = "ensure-project.localhost"

[services.web]
command = "unused-by-test-factory"
health_check = "true"

[services.web.env]
PATH = "/usr/bin:/bin"
"#,
    )
    .expect("write EnsureProject config");
    let mut manager = unregistered_availability_manager(dir.path());
    let creates = Arc::new(AtomicUsize::new(1));
    manager.factories.insert(
        0,
        MockServiceFactory::retrying_readiness(creates.clone(), Arc::new(AtomicUsize::new(0))),
    );

    let unrelated_file = project_path.join("README.md");
    std::fs::write(&unrelated_file, "not a locald project locator")
        .expect("write unrelated file locator");
    let unrelated_file_error = manager
        .ensure_project(unrelated_file, DemandKey::manual_cli())
        .await
        .expect_err("unrelated file locator is rejected");
    assert!(
        format!("{unrelated_file_error:#}").contains("file other than `locald.toml` or `Procfile`")
    );
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .is_empty()
    );

    let malformed_demand: DemandKey = serde_json::from_value(serde_json::json!({
        "kind": "agent_conversation",
        "owner": "not-a-canonical-digest"
    }))
    .expect("deserialize malformed demand fixture");
    let malformed_error = manager
        .ensure_project(project_path.clone(), malformed_demand)
        .await
        .expect_err("malformed demand is rejected before registration");
    assert!(format!("{malformed_error:#}").contains("invalid EnsureProject demand"));
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .is_empty()
    );

    let legacy_error = manager
        .ensure_project(
            project_path.clone(),
            DemandKey::legacy_process_attachment("untrusted-pid")
                .expect("construct compatibility demand"),
        )
        .await
        .expect_err("semantic ensure rejects compatibility ownership");
    assert!(
        format!("{legacy_error:#}").contains("does not accept legacy process-attachment demands")
    );
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .is_empty()
    );

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(100);
    let mut ensure = tokio::spawn({
        let manager = manager.clone();
        let config_path = project_path.join("locald.toml");
        async move {
            manager
                .ensure_project_from_ipc_with_events(
                    config_path,
                    DemandKey::manual_cli(),
                    None,
                    event_tx,
                )
                .await
        }
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut ensure)
            .await
            .is_err(),
        "EnsureProject waits for the HTTPS proxy listener"
    );
    assert!(
        manager
            .publication
            .registry()
            .lock()
            .await
            .instances
            .is_empty()
    );
    manager.set_https_port(Some(8443)).await;

    let result = ensure
        .await
        .expect("join first project registration")
        .expect("ensure first project registration");
    assert_eq!(result.state, EnsureProjectState::Ready);
    assert_eq!(
        result.project_path,
        std::fs::canonicalize(&project_path).expect("canonical EnsureProject path")
    );
    assert_eq!(result.project_name.as_deref(), Some("ensure-project"));
    assert_eq!(result.urls, vec!["https://ensure-project.localhost:8443"]);
    assert_eq!(result.services.len(), 1);
    assert_eq!(result.services[0].name, "ensure-project:web");
    assert_eq!(result.services[0].status, ServiceState::Running);
    assert_eq!(result.services[0].health_status, HealthStatus::Healthy);
    assert_eq!(
        result.services[0].url.as_deref(),
        Some("https://ensure-project.localhost:8443")
    );
    assert!(
        event_rx.try_recv().is_ok(),
        "verbose EnsureProject streams boot progress before readiness"
    );
    assert_eq!(creates.load(Ordering::SeqCst), 2);

    let (instance_id, _) = manager
        .required_availability_instance_for_path(&project_path)
        .await
        .expect("resolve newly registered EnsureProject instance");
    manager
        .project_pause_availability(&project_path)
        .await
        .expect("pause ensured project");
    let stopped_domain_status = manager
        .project_availability_by_domain("ensure-project.localhost")
        .await
        .expect("resolve stopped-domain availability");
    assert_eq!(stopped_domain_status.state, ProjectLifecycleState::Paused);
    assert!(stopped_domain_status.paused);
    let platform_error = manager
        .ensure_project_for_domain("locald.localhost")
        .await
        .expect_err("platform domains cannot acquire project availability");
    assert!(
        format!("{platform_error:#}").contains("is not owned by a locald project"),
        "unexpected platform-domain error: {platform_error:#}"
    );
    let resumed_from_domain = manager
        .ensure_project_for_domain("ENSURE-PROJECT.LOCALHOST.")
        .await
        .expect("resume the exact project owner from its stopped domain");
    assert_eq!(resumed_from_domain.state, EnsureProjectState::Ready);
    assert_eq!(
        resumed_from_domain.urls,
        vec!["https://ensure-project.localhost:8443"]
    );
    let resumed_snapshot = manager
        .availability
        .load(instance_id)
        .await
        .expect("load domain-resumed availability")
        .snapshot()
        .await
        .expect("read domain-resumed availability");
    assert!(!resumed_snapshot.is_paused());
    assert!(
        resumed_snapshot
            .demands()
            .iter()
            .any(|lease| lease.kind() == DemandKind::StoppedPageResume),
        "domain Resume records the explicit stopped-page demand"
    );

    {
        let mut registry = manager.publication.registry().lock().await;
        let record = registry
            .instances
            .get_mut(&instance_id)
            .expect("registered EnsureProject instance");
        record.current_path = None;
        record.presence = CatalogPresence::Missing;
        registry
            .save()
            .await
            .expect("persist missing catalog state");
    }
    let reactivated = manager
        .ensure_project(project_path.clone(), DemandKey::manual_cli())
        .await
        .expect("EnsureProject republishes a reappeared catalog instance");
    assert_eq!(reactivated.state, EnsureProjectState::Ready);
    let registry = manager.publication.registry().lock().await;
    let reactivated_record = registry
        .instances
        .get(&instance_id)
        .expect("reactivated EnsureProject instance remains catalogued");
    assert_eq!(
        reactivated_record.current_path.as_deref(),
        Some(
            std::fs::canonicalize(&project_path)
                .expect("canonical reactivated project")
                .as_path()
        )
    );
    assert_eq!(reactivated_record.presence, CatalogPresence::Active);
    drop(registry);

    manager.set_https_port(Some(443)).await;
    let standard_result = manager
        .ensure_project_result(instance_id)
        .await
        .expect("project result uses standard-mode routed URL");
    assert_eq!(
        standard_result.urls,
        vec!["https://ensure-project.localhost"]
    );
    assert_eq!(
        standard_result.services[0].url.as_deref(),
        Some("https://ensure-project.localhost")
    );
    let snapshot = manager
        .availability
        .load(instance_id)
        .await
        .expect("load EnsureProject availability")
        .snapshot()
        .await
        .expect("read EnsureProject availability");
    assert!(
        snapshot
            .demands()
            .iter()
            .any(|lease| lease.kind() == DemandKind::ManualCli)
    );
}

#[tokio::test]
async fn concurrent_ensure_project_calls_share_one_runtime_transition() {
    let dir = tempdir().expect("create concurrent EnsureProject directory");
    let project_path = dir.path().join("concurrent-ensure-project");
    std::fs::create_dir(&project_path).expect("create concurrent EnsureProject project");
    write_availability_worker_config(
        &project_path,
        "concurrent-ensure",
        "concurrent-ensure.localhost",
        &["web"],
    );
    let mut manager = unregistered_availability_manager(dir.path());
    manager.set_http_port(Some(80)).await;
    manager.set_https_port(Some(443)).await;
    let publication_reached = Arc::new(tokio::sync::Notify::new());
    let resume_publication = Arc::new(tokio::sync::Notify::new());
    manager.set_pause_hook(
        HookPoint::ConfigPublication,
        ConfigPublicationHook {
            reached: publication_reached.clone(),
            resume: resume_publication.clone(),
        },
    );
    let prepare_entered = Arc::new(tokio::sync::Notify::new());
    let release_prepare = Arc::new(tokio::sync::Notify::new());
    let start_count = Arc::new(AtomicUsize::new(0));
    manager.factories.insert(
        0,
        MockServiceFactory::blocking_prepare(
            prepare_entered.clone(),
            release_prepare.clone(),
            start_count.clone(),
            Arc::new(AtomicUsize::new(0)),
        ),
    );

    let first = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move {
            manager
                .ensure_project(project_path, DemandKey::manual_cli())
                .await
        }
    });
    tokio::time::timeout(
        TEST_STARTUP_BOUNDARY_TIMEOUT,
        publication_reached.notified(),
    )
    .await
    .expect("first ensure reaches initial catalog publication");
    let second = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move {
            manager
                .ensure_project(project_path, DemandKey::manual_cli())
                .await
        }
    });
    tokio::task::yield_now().await;
    assert!(!second.is_finished());
    resume_publication.notify_one();
    tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, prepare_entered.notified())
        .await
        .expect("first ensure reaches service preparation");
    assert!(!second.is_finished());
    release_prepare.notify_one();

    let (first, second) = tokio::time::timeout(TEST_STARTUP_BOUNDARY_TIMEOUT, async {
        tokio::join!(first, second)
    })
    .await
    .expect("concurrent ensures finish after readiness");
    let first = first
        .expect("join first ensure")
        .expect("first ensure succeeds");
    let second = second
        .expect("join second ensure")
        .expect("second ensure succeeds");
    assert_eq!(first.state, EnsureProjectState::Ready);
    assert_eq!(second.state, EnsureProjectState::Ready);
    assert_eq!(start_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        manager.publication.registry().lock().await.instances.len(),
        1
    );
}

#[tokio::test]
async fn service_restart_removed_during_transition_returns_not_found() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).expect("create project directory");
    let canonical_path = ProcessManager::canonicalize_path(&project_path);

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

    insert_test_service(
        &mut *manager.services.lock().await,
        "project:web".to_owned(),
        test_service(
            LocaldConfig::default(),
            ServiceConfig::Legacy(ExecServiceConfig::default()),
            ServiceRuntime::None,
            canonical_path.clone(),
        ),
    );

    let (_, transition_lock) = manager.transition_lock_for_path(&canonical_path).await;
    let transition_guard = transition_lock.lock().await;
    let services_guard = manager.services.lock().await;

    let app = crate::api::router(manager.clone());
    let restart = tokio::spawn(async move {
        app.oneshot(
            Request::post("/services/project:web/restart")
                .body(Body::empty())
                .expect("build restart request"),
        )
        .await
        .expect("restart response")
    });
    tokio::task::yield_now().await;

    let services = manager.services.clone();
    let remove = tokio::spawn(async move {
        services
            .lock()
            .await
            .remove(&test_service_key(test_instance_id(), "project:web"))
    });
    tokio::task::yield_now().await;

    drop(services_guard);
    assert!(
        remove
            .await
            .expect("service removal task completes")
            .is_some()
    );
    drop(transition_guard);

    let response = restart.await.expect("restart task completes");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn prepublication_plan_reuses_building_site_without_process_identity() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("managed-reload-project");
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
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "managed-reload"

[services.db]
type = "postgres"

[services.docs]
type = "site"
path = "docs"

[services.broken]
type = "site"
path = "broken"

[services.ready]
type = "site"
path = "ready"
"#,
    )
    .expect("parse managed service config");
    let ready_listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ready site endpoint");
    let ready_port = ready_listener
        .local_addr()
        .expect("read ready site endpoint")
        .port();
    let broken_port = {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve broken site port");
        listener
            .local_addr()
            .expect("read broken site endpoint")
            .port()
    };
    {
        let mut services = manager.services.lock().await;
        for name in ["db", "docs", "broken", "ready"] {
            let (runtime_status, health_status) = match name {
                "docs" => (ServiceState::Building, HealthStatus::Starting),
                "broken" | "ready" => (ServiceState::Running, HealthStatus::Starting),
                _ => (ServiceState::Running, HealthStatus::Healthy),
            };
            let controller_health = if matches!(name, "broken" | "ready") {
                HealthStatus::Healthy
            } else {
                health_status
            };
            let controller: Arc<Mutex<dyn ServiceController>> =
                Arc::new(Mutex::new(MockController::new(
                    format!("managed-reload:{name}"),
                    RuntimeState {
                        pid: None,
                        port: None,
                        status: runtime_status,
                        health_status: controller_health,
                    },
                )));
            let mut service = test_service(
                config.clone(),
                config.services[name].clone(),
                ServiceRuntime::Controller(controller),
                project_path.clone(),
            );
            service.health_status = health_status;
            service.sticky_port = match name {
                "broken" => Some(broken_port),
                "ready" => Some(ready_port),
                _ => None,
            };
            services.insert_display(format!("managed-reload:{name}"), service);
        }
    }
    let desired_service_names = ["db", "docs", "broken", "ready"]
        .map(|name| test_service_key(test_instance_id(), name))
        .into_iter()
        .collect();

    let plan = manager
        .prepublication_stop_plan(
            test_instance_id(),
            &config,
            manager.publication.domain_index().snapshot(),
            &HashMap::new(),
            None,
            PrepublicationStopOptions {
                sorted_services: &[
                    "db".to_owned(),
                    "docs".to_owned(),
                    "broken".to_owned(),
                    "ready".to_owned(),
                ],
                desired_service_names: &desired_service_names,
                readiness_probe_budget: SERVICE_READINESS_TIMEOUT,
                project_path: &project_path,
            },
        )
        .await
        .expect("build managed-service reuse plan");

    assert!(plan.removed_service_names.is_empty());
    assert_eq!(
        plan.restart_service_names,
        [test_service_key(test_instance_id(), "broken")],
        "only a completed site without its ready listener must be replaced"
    );
    assert_eq!(plan.reusable_service_envs.len(), 3);
    assert!(
        plan.reusable_service_envs
            .contains_key(&test_service_key(test_instance_id(), "db"))
    );
    assert!(
        plan.reusable_service_envs
            .contains_key(&test_service_key(test_instance_id(), "docs"))
    );
    assert!(
        plan.reusable_service_envs
            .contains_key(&test_service_key(test_instance_id(), "ready")),
        "a site that completed after the prior readiness deadline remains reusable"
    );
    let services = manager.services.lock().await;
    let ready = &services
        .get_display("managed-reload:ready")
        .expect("test service");
    assert_eq!(
        ready.health_status,
        HealthStatus::Healthy,
        "the successful catch-up probe publishes readiness immediately"
    );
    assert_eq!(ready.health_source, HealthSource::Tcp);
    drop(ready_listener);
}

#[tokio::test]
async fn project_display_name_change_restarts_retained_controllers() {
    let dir = tempdir().expect("create temporary directory");
    let project_path = dir.path().join("renamed-project");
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
name = "before"

[services.db]
type = "postgres"
"#,
    )
    .expect("parse previous config");
    let next_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "after"

[services.db]
type = "postgres"
"#,
    )
    .expect("parse renamed config");
    let controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(MockController::new(
        "before:db",
        RuntimeState {
            pid: None,
            port: Some(5432),
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )));
    manager.services.lock().await.insert_display(
        "before:db",
        test_service(
            previous_config.clone(),
            previous_config.services["db"].clone(),
            ServiceRuntime::Controller(controller),
            project_path.clone(),
        ),
    );
    let key = test_service_key(test_instance_id(), "db");
    let desired_service_names = HashSet::from([key.clone()]);

    let plan = manager
        .prepublication_stop_plan(
            test_instance_id(),
            &next_config,
            manager.publication.domain_index().snapshot(),
            &HashMap::new(),
            None,
            PrepublicationStopOptions {
                sorted_services: &["db".to_owned()],
                desired_service_names: &desired_service_names,
                readiness_probe_budget: SERVICE_READINESS_TIMEOUT,
                project_path: &project_path,
            },
        )
        .await
        .expect("build renamed-project plan");

    assert_eq!(plan.restart_service_names, vec![key]);
    assert!(plan.reusable_service_envs.is_empty());
}

#[test]
fn plugin_allocated_guard_transfers_with_its_configured_port() {
    let allocator = PortAllocator::new();
    let mut target = allocator.allocate().expect("allocate target plugin port");
    let target_port = target.port();
    target.release_listener();
    let mut other = allocator.allocate().expect("allocate other plugin port");
    other.release_listener();
    let mut plugin_guards = vec![other, target];

    let retained = ProcessManager::take_reserved_port_guard(&mut plugin_guards, target_port)
        .expect("take the guard matching the configured service port");
    drop(plugin_guards);
    assert!(
        allocator.try_allocate_specific(target_port).is_none(),
        "the service-owned guard keeps its plugin-allocated port pending"
    );

    drop(retained);
    assert!(
        allocator.try_allocate_specific(target_port).is_some(),
        "releasing the service-owned guard makes the port allocatable"
    );
}

#[tokio::test]
async fn same_name_instances_keep_runtime_routing_instance_scoped() {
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
    let first_path = dir.path().join("first");
    let second_path = dir.path().join("second");
    let service_config = ServiceConfig::Legacy(ExecServiceConfig::default());
    let first_config = config_with_services(
        ProjectConfig {
            name: "app".to_owned(),
            domain: Some("first.app.localhost".to_owned()),
            ..Default::default()
        },
        &["web"],
    );
    let second_config = config_with_services(
        ProjectConfig {
            name: "app".to_owned(),
            domain: Some("second.app.localhost".to_owned()),
            ..Default::default()
        },
        &["web"],
    );
    let running_state = RuntimeState {
        pid: Some(42),
        port: Some(4242),
        status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    };
    let first_controller: Arc<Mutex<dyn ServiceController>> = Arc::new(Mutex::new(
        MockController::new("app:web", running_state.clone()),
    ));
    let mut first_service = test_service(
        first_config,
        service_config.clone(),
        ServiceRuntime::Controller(first_controller),
        first_path.clone(),
    );
    first_service.instance_id = first_instance;
    manager
        .services
        .lock()
        .await
        .insert_display("app:web".to_owned(), first_service);
    let mut instance_logs = manager.instance_log_sender().subscribe();

    let first_key = test_service_key(first_instance, "app:web");
    let second_key = test_service_key(second_instance, "app:web");
    let desired_names = HashSet::from([second_key.clone()]);
    let plan = manager
        .prepublication_stop_plan(
            second_instance,
            &second_config,
            manager.publication.domain_index().snapshot(),
            &HashMap::new(),
            None,
            PrepublicationStopOptions {
                sorted_services: &["web".to_owned()],
                desired_service_names: &desired_names,
                readiness_probe_budget: SERVICE_READINESS_TIMEOUT,
                project_path: &second_path,
            },
        )
        .await
        .expect("a same-name service in another instance is independent");
    assert!(plan.removed_service_names.is_empty());
    assert!(plan.restart_service_names.is_empty());

    manager
        .broadcast_log(
            first_key.clone(),
            1,
            LogEntry {
                timestamp: 0,
                service: "app:web".to_owned(),
                instance_id: None,
                service_name: None,
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: "first-instance history".to_owned(),
            },
        )
        .await;
    assert_eq!(manager.get_recent_logs().len(), 1);
    assert_eq!(
        manager.get_recent_logs_for_instance(Some(first_instance))[0].message,
        "first-instance history"
    );
    assert!(
        manager
            .get_recent_logs_for_instance(Some(second_instance))
            .is_empty()
    );
    install_test_claim_for_instance(&manager, first_instance, "first.app.localhost", "app:web");
    install_test_claim_for_instance(&manager, second_instance, "second.app.localhost", "app:web");
    let second_controller: Arc<Mutex<dyn ServiceController>> =
        Arc::new(Mutex::new(MockController::new("app:web", running_state)));
    let mut second_service = test_service(
        second_config,
        service_config,
        ServiceRuntime::Controller(second_controller),
        second_path,
    );
    second_service.instance_id = second_instance;
    manager
        .services
        .lock()
        .await
        .insert_display("app:web".to_owned(), second_service);
    assert_eq!(manager.get_recent_logs().len(), 1);
    manager
        .persist_state_checked()
        .await
        .expect("persist both instance-scoped runtime snapshots");
    let persisted_keys = manager
        .services
        .state_manager()
        .load()
        .await
        .expect("load instance-scoped runtime snapshots")
        .services
        .into_iter()
        .filter_map(|service| service.service_key)
        .collect::<HashSet<_>>();
    assert_eq!(
        persisted_keys,
        HashSet::from([first_key.clone(), second_key.clone()])
    );

    manager
        .stop_instance_service(first_instance, "app:web")
        .await
        .expect("stopping the first instance is isolated");

    assert!(matches!(
        manager
            .resolve_service_by_domain("first.app.localhost")
            .await,
        Some(locald_core::resolver::DomainResolution::Service {
            ref name,
            port: None,
            status: ServiceState::Stopped,
            ..
        }) if name == "app:web"
    ));
    assert!(matches!(
        manager
            .resolve_service_by_domain("second.app.localhost")
            .await,
        Some(locald_core::resolver::DomainResolution::Service {
            ref name,
            port: Some(4242),
            status: ServiceState::Running,
            ..
        }) if name == "app:web"
    ));

    let statuses = manager.list().await;
    assert_eq!(statuses.len(), 2);
    assert_eq!(
        statuses
            .iter()
            .filter_map(|status| status.instance_id)
            .collect::<HashSet<_>>(),
        HashSet::from([first_instance, second_instance])
    );
    assert!(
        statuses
            .iter()
            .all(|status| status.service_name.as_deref() == Some("web"))
    );
    let domains = statuses
        .iter()
        .filter_map(|status| status.domain.as_deref())
        .collect::<HashSet<_>>();
    assert_eq!(
        domains,
        HashSet::from(["first.app.localhost", "second.app.localhost"])
    );
    assert!(
        manager
            .inspect("app:web")
            .await
            .expect_err("legacy display lookup is ambiguous across worktrees")
            .to_string()
            .contains("ambiguous across project instances")
    );
    assert_eq!(
        manager
            .inspect_instance_service(first_instance, "app:web")
            .await
            .expect("inspect exact first instance")["instance_id"],
        first_instance.to_string()
    );
    assert_eq!(
        manager
            .inspect_instance_service(second_instance, "app:web")
            .await
            .expect("inspect exact second instance")["instance_id"],
        second_instance.to_string()
    );

    manager
        .broadcast_log(
            first_key,
            0,
            LogEntry {
                timestamp: 1,
                service: "app:web".to_owned(),
                instance_id: None,
                service_name: None,
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: "stale first-instance log".to_owned(),
            },
        )
        .await;
    assert_eq!(manager.get_recent_logs().len(), 1);
    manager
        .broadcast_log(
            second_key.clone(),
            0,
            LogEntry {
                timestamp: 2,
                service: "app:web".to_owned(),
                instance_id: None,
                service_name: None,
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: "stale second-instance controller log".to_owned(),
            },
        )
        .await;
    assert_eq!(manager.get_recent_logs().len(), 1);
    manager
        .broadcast_log(
            second_key.clone(),
            1,
            LogEntry {
                timestamp: 3,
                service: "app:web".to_owned(),
                instance_id: None,
                service_name: None,
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: "current second-instance log".to_owned(),
            },
        )
        .await;
    assert_eq!(manager.get_recent_logs().len(), 2);
    assert_eq!(
        manager.get_recent_logs_for_instance(Some(first_instance))[0].message,
        "first-instance history"
    );
    assert_eq!(
        manager.get_recent_logs_for_instance(Some(second_instance))[0].message,
        "current second-instance log"
    );
    let first_live_log = instance_logs
        .try_recv()
        .expect("first instance live log remains queued");
    let second_live_log = instance_logs
        .try_recv()
        .expect("second instance live log remains queued");
    assert_eq!(first_live_log.instance_id, first_instance);
    assert_eq!(first_live_log.entry.instance_id, Some(first_instance));
    assert_eq!(first_live_log.entry.service_name.as_deref(), Some("web"));
    assert_eq!(first_live_log.entry.message, "first-instance history");
    assert_eq!(second_live_log.instance_id, second_instance);
    assert_eq!(second_live_log.entry.instance_id, Some(second_instance));
    assert_eq!(second_live_log.entry.service_name.as_deref(), Some("web"));
    assert_eq!(second_live_log.entry.message, "current second-instance log");
    manager
        .services
        .lock()
        .await
        .get_mut(&second_key)
        .expect("loaded service")
        .runtime_state = ServiceRuntime::None;
    manager
        .broadcast_log(
            second_key,
            1,
            LogEntry {
                timestamp: 4,
                service: "app:web".to_owned(),
                instance_id: None,
                service_name: None,
                service_domain: None,
                stream: locald_core::ipc::LogStream::Stdout,
                message: "stopped controller log".to_owned(),
            },
        )
        .await;
    assert_eq!(manager.get_recent_logs().len(), 2);
}

#[tokio::test]
async fn project_list_does_not_wait_for_another_services_controller_operation() {
    let dir = tempdir().unwrap();
    let first_path = dir.path().join("first");
    let (manager, first_instance, _) = availability_manager(dir.path(), &first_path, "first").await;
    let first_path = first_path.canonicalize().unwrap();
    let other_path = dir.path().join("other");
    std::fs::create_dir(&other_path).unwrap();
    let other_path = other_path.canonicalize().unwrap();
    let discovery = Registry::discover(other_path.clone()).await.unwrap();
    let other_instance = manager
        .publication
        .registry()
        .lock()
        .await
        .register_project(discovery, Some("other".to_owned()))
        .unwrap();
    let first = availability_test_service(first_instance, "first", &first_path, false);
    let ServiceRuntime::Controller(controller) = &first.runtime_state else {
        panic!("test controller")
    };
    let controller = controller.clone();
    let other = availability_test_service(other_instance, "other", &other_path, false);
    manager
        .services
        .lock()
        .await
        .insert(ServiceKey::new(first_instance, "web"), first);
    manager
        .services
        .lock()
        .await
        .insert(ServiceKey::new(other_instance, "web"), other);
    let held_operation = controller.lock().await;
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        (manager.project_list(None).await, manager.list().await)
    })
    .await;
    drop(held_operation);
    let (projects, services) =
        result.expect("dashboard reads cannot queue behind a service operation");
    let projects = projects.unwrap();
    assert_eq!(projects.len(), 2);
    assert!(
        projects
            .iter()
            .find(|project| project.project_path == other_path)
            .unwrap()
            .is_running
    );
    let waiting = services
        .iter()
        .find(|service| service.instance_id == Some(first_instance))
        .unwrap();
    assert_eq!(waiting.status, ServiceState::Building);
    assert_eq!(waiting.health_status, HealthStatus::Starting);
    assert!(waiting.pid.is_none() && waiting.port.is_none());
    assert!(
        services
            .iter()
            .any(|service| service.instance_id == Some(other_instance)
                && service.status == ServiceState::Running)
    );
}
