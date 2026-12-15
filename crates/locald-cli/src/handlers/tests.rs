use locald_core::ipc::EnsureProjectSuperseded;
use locald_core::{DemandKey, IpcRequest, IpcResponse, ProjectAvailabilityStatus};

use crate::error::{CliError, DaemonError};

#[cfg(target_os = "macos")]
use super::admin::{invoking_user_uid, require_root_for_hosts_sync};
use super::output::{
    LEGACY_AVAILABILITY_MESSAGE, availability_deadline_label, is_semantic_status_url,
    project_readiness_error, project_superseded_error,
};
use super::project::{
    daemon_startup_is_pending, manual_follow_renewal_should_continue, nearest_project_root,
    prepare_up_ensure, project_stop_json_actions, resolve_ambient_project_target,
    resolve_logs_context, resolve_project_locator, resolve_project_stop_target,
};
#[cfg(target_os = "macos")]
use super::tray::parse_launch_agent_daemon_path;

fn availability_status(desired: bool, last_error: Option<&str>) -> ProjectAvailabilityStatus {
    ProjectAvailabilityStatus {
        desired,
        state: if last_error.is_some() {
            locald_core::ProjectLifecycleState::Failed
        } else {
            locald_core::ProjectLifecycleState::Ready
        },
        always_on: false,
        paused: false,
        reasons: Vec::new(),
        demands: Vec::new(),
        next_transition_at: Some(std::time::UNIX_EPOCH),
        last_error: last_error.map(str::to_owned),
    }
}

#[test]
fn availability_deadline_label_distinguishes_retries_from_transitions() {
    assert_eq!(
        availability_deadline_label(&availability_status(true, Some("failed"))),
        "Next retry"
    );
    assert_eq!(
        availability_deadline_label(&availability_status(false, Some("failed"))),
        "Next transition"
    );
    assert_eq!(
        availability_deadline_label(&availability_status(true, None)),
        "Next transition"
    );

    let mut expiry_first = availability_status(true, Some("failed"));
    expiry_first.next_transition_at = Some(std::time::UNIX_EPOCH);
    expiry_first
        .demands
        .push(locald_core::AvailabilityDemandStatus {
            kind: locald_core::DemandKind::VsCodeWindow,
            safe_label: "VS Code window".to_owned(),
            expires_at: Some(std::time::UNIX_EPOCH),
        });
    assert_eq!(
        availability_deadline_label(&expiry_first),
        "Next transition"
    );
}

#[test]
fn semantic_status_urls_exclude_direct_loopback_service_ports() {
    assert!(!is_semantic_status_url("http://localhost:49152"));
    assert!(!is_semantic_status_url("http://127.0.0.1:49152"));
    assert!(!is_semantic_status_url("http://[::1]:49152"));
    assert!(is_semantic_status_url("https://app.localhost"));
    assert!(is_semantic_status_url("https://app.example.test:8443"));
}

#[test]
fn nearest_project_root_finds_the_closest_enclosing_config() {
    let directory = tempfile::tempdir().expect("create project-root directory");
    let outer = directory.path().join("outer");
    let inner = outer.join("packages/inner");
    let nested = inner.join("src/components");
    std::fs::create_dir_all(&nested).expect("create nested project directories");
    std::fs::write(outer.join("locald.toml"), "[project]\nname = \"outer\"\n")
        .expect("write outer project config");

    assert_eq!(nearest_project_root(&nested), Some(outer.clone()));

    std::fs::write(inner.join("locald.toml"), "[project]\nname = \"inner\"\n")
        .expect("write inner project config");
    assert_eq!(nearest_project_root(&nested), Some(inner));
    assert_eq!(nearest_project_root(directory.path()), None);

    let procfile_only = directory.path().join("procfile-only");
    let procfile_nested = procfile_only.join("src");
    std::fs::create_dir_all(&procfile_nested).expect("create procfile nested dir");
    std::fs::write(procfile_only.join("Procfile"), "web: npm start\n").expect("write Procfile");
    assert_eq!(nearest_project_root(&procfile_nested), Some(procfile_only));
}

#[test]
fn ambient_lifecycle_commands_target_the_nearest_project_root() {
    let directory = tempfile::tempdir().expect("create ambient lifecycle directory");
    let project_root = directory.path().join("project");
    let nested = project_root.join("packages/app/src");
    let explicit = directory.path().join("explicit");
    std::fs::create_dir_all(&nested).expect("create nested project directory");
    std::fs::write(
        project_root.join("locald.toml"),
        "[project]\nname = \"project\"\n",
    )
    .expect("write project config");

    assert_eq!(resolve_ambient_project_target(None, &nested), project_root);
    assert_eq!(
        resolve_ambient_project_target(Some(explicit.as_path()), &nested),
        explicit
    );
    assert_eq!(
        resolve_ambient_project_target(None, directory.path()),
        directory.path()
    );
}

#[test]
fn ambient_project_stop_targets_the_nearest_project_root() {
    let directory = tempfile::tempdir().expect("create ambient-stop directory");
    let project_root = directory.path().join("project");
    let nested = project_root.join("packages/app/src");
    std::fs::create_dir_all(&nested).expect("create nested project directory");
    std::fs::write(
        project_root.join("locald.toml"),
        "[project]\nname = \"project\"\n",
    )
    .expect("write project config");

    assert_eq!(
        resolve_project_stop_target(&nested).expect("resolve nested project"),
        project_root
    );
    assert!(resolve_project_stop_target(directory.path()).is_err());
}

#[test]
fn qualified_log_service_names_preserve_global_access() {
    let directory = tempfile::tempdir().expect("create log-scope project");
    let project_root = directory.path().join("example");
    let nested = project_root.join("packages/app");
    std::fs::create_dir_all(&nested).expect("create nested project directory");
    std::fs::write(
        project_root.join("locald.toml"),
        "[project]\nname = \"example\"\n",
    )
    .expect("write project config");
    let expected_project_path =
        resolve_project_locator(&project_root).expect("resolve expected project path");

    let (qualified_service, qualified_scope) =
        resolve_logs_context(Some("other:web"), &nested).expect("resolve qualified logs");
    assert_eq!(qualified_service.as_deref(), Some("other:web"));
    assert_eq!(qualified_scope, None);

    let (local_service, local_scope) =
        resolve_logs_context(Some("web"), &nested).expect("resolve project logs");
    assert_eq!(local_service.as_deref(), Some("web"));
    assert_eq!(
        local_scope.as_deref(),
        Some(expected_project_path.as_path())
    );

    let (all_services, ambient_scope) =
        resolve_logs_context(None, &nested).expect("resolve ambient project logs");
    assert_eq!(all_services, None);
    assert_eq!(
        ambient_scope.as_deref(),
        Some(expected_project_path.as_path())
    );
}

#[test]
fn daemon_startup_retry_recognizes_typed_socket_states() {
    assert!(daemon_startup_is_pending(&CliError::Daemon(
        DaemonError::NotRunning {
            socket_path: "/tmp/missing.sock".to_owned(),
        }
    )));
    assert!(daemon_startup_is_pending(&CliError::Daemon(
        DaemonError::ConnectionRefused {
            socket_path: "/tmp/refused.sock".to_owned(),
        }
    )));
    assert!(!daemon_startup_is_pending(&CliError::Daemon(
        DaemonError::PermissionDenied {
            socket_path: "/tmp/forbidden.sock".to_owned(),
        }
    )));
}

#[test]
fn manual_follow_renewal_survives_transient_daemon_unavailability() {
    assert!(manual_follow_renewal_should_continue(&Ok(IpcResponse::Ok)));
    assert!(manual_follow_renewal_should_continue(&Err(
        CliError::Daemon(DaemonError::NotRunning {
            socket_path: "/tmp/missing.sock".to_owned(),
        })
    )));
    assert!(manual_follow_renewal_should_continue(&Err(
        CliError::Daemon(DaemonError::ConnectionRefused {
            socket_path: "/tmp/refused.sock".to_owned(),
        })
    )));
    assert!(!manual_follow_renewal_should_continue(&Err(
        CliError::Daemon(DaemonError::PermissionDenied {
            socket_path: "/tmp/forbidden.sock".to_owned(),
        })
    )));
    assert!(!manual_follow_renewal_should_continue(&Ok(
        IpcResponse::Error(locald_core::IpcError::internal("demand rejected"))
    )));
}

#[test]
fn semantic_status_legacy_fallback_explains_the_upgrade_path() {
    assert!(LEGACY_AVAILABILITY_MESSAGE.contains("running daemon"));
    assert!(LEGACY_AVAILABILITY_MESSAGE.contains("semantic lifecycle status"));
    assert!(LEGACY_AVAILABILITY_MESSAGE.contains("sudo locald admin setup"));
    assert!(LEGACY_AVAILABILITY_MESSAGE.contains("reinstall and restart locald"));
}

#[test]
fn project_readiness_failure_is_rendered_once_by_the_error_handler() {
    let error = project_readiness_error("readiness timed out");
    assert_eq!(
        error.to_string(),
        "Failed to make project ready: readiness timed out"
    );
}

#[test]
fn project_supersession_is_an_expected_nonzero_failure_with_safe_reasons() {
    let error = project_superseded_error(&EnsureProjectSuperseded {
        project_path: "/projects/example".into(),
        project_name: Some("example".to_owned()),
        state: locald_core::ProjectLifecycleState::Paused,
        reasons: vec![locald_core::AvailabilityReason {
            code: "paused".to_owned(),
            message: "The project is paused through its current activity.".to_owned(),
        }],
    });

    assert!(error.is_expected());
    assert_eq!(
        error.to_string(),
        "example did not become Ready because its availability is now Paused.\n  - The project is paused through its current activity."
    );
}

#[test]
fn locald_up_resolves_a_missing_project_locator() {
    let directory = tempfile::tempdir().expect("create locator directory");
    let locator = directory.path().join("missing").join("..").join("project");
    let expected = std::fs::canonicalize(directory.path())
        .expect("canonicalize locator directory")
        .join("project");
    let (resolved, request) =
        prepare_up_ensure(&locator, false).expect("prepare missing project ensure");

    assert_eq!(resolved, expected);
    assert!(matches!(
        request,
        IpcRequest::EnsureProject {
            project_path,
            demand,
            verbose: false,
            launch_path: Some(_),
        } if project_path == expected && demand == DemandKey::manual_cli()
    ));
}

#[test]
fn locald_up_normalizes_symlinked_project_spelling() {
    let directory = tempfile::tempdir().expect("create locator directory");
    let real = directory.path().join("real");
    let alias = directory.path().join("alias");
    let project = real.join("project");
    std::fs::create_dir_all(&project).expect("create real project path");
    std::os::unix::fs::symlink(&real, &alias).expect("create locator symlink");
    let expected = std::fs::canonicalize(project).expect("canonicalize real project path");
    let (resolved, request) = prepare_up_ensure(&alias.join("project"), false)
        .expect("prepare project ensure through symlink spelling");

    assert_eq!(resolved, expected);
    assert!(matches!(
        request,
        IpcRequest::EnsureProject {
            project_path,
            demand,
            verbose: false,
            launch_path: Some(_),
        } if project_path == expected && demand == DemandKey::manual_cli()
    ));
}

#[test]
fn invalid_project_locator_error_names_the_requested_path() {
    let locator = std::path::Path::new("/invalid\0project");

    let error = resolve_project_locator(locator).expect_err("reject invalid locator");
    let source = locald_core::normalize_project_locator(locator)
        .expect_err("invalid locator has an I/O cause")
        .to_string();
    let message = error.to_string();
    assert!(message.contains("Failed to resolve project path"));
    assert!(message.contains(&locator.display().to_string()));
    assert_eq!(message.matches(&source).count(), 1);
}

#[test]
fn up_uses_an_ownerless_manual_demand_with_trusted_launch_context() {
    let project = std::path::Path::new("/projects/example");

    let (_, request) =
        prepare_up_ensure(project, true).expect("prepare manual availability ensure");
    assert!(matches!(
        request,
        IpcRequest::EnsureProject {
            demand,
            verbose: true,
            launch_path: Some(_),
            ..
        } if demand == DemandKey::manual_cli()
    ));
}

#[test]
fn project_stop_json_requires_a_valid_config_before_mutation() {
    let directory = tempfile::tempdir().expect("create stop JSON directory");
    let config_path = directory.path().join("locald.toml");
    std::fs::write(&config_path, "[project\nmalformed").expect("write malformed stop JSON config");

    let error = project_stop_json_actions(directory.path())
        .expect_err("malformed config must fail before project stop is sent");

    assert!(error.to_string().contains("Failed to parse locald.toml"));
}

#[test]
fn project_stop_json_distinguishes_managed_stop_from_published_route_pause() {
    let directory = tempfile::tempdir().expect("create stop JSON directory");
    let config_path = directory.path().join("locald.toml");
    std::fs::write(
        &config_path,
        r#"
[project]
name = "example"

[services.web]
command = "npm start"

[services.workbench]
type = "published"
"#,
    )
    .expect("write mixed service config");

    let mut actions = project_stop_json_actions(directory.path())
        .expect("describe project pause")
        .services;
    actions.sort_by(|left, right| left.service.cmp(&right.service));

    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].service, "example:web");
    assert_eq!(actions[0].status, "stopped");
    assert_eq!(actions[1].service, "example:workbench");
    assert_eq!(actions[1].status, "route_paused");
}

#[test]
fn project_stop_json_supports_procfile_only_projects() {
    let directory = tempfile::tempdir().expect("create Procfile stop JSON directory");
    let project_dir = directory.path().join("proc-app");
    std::fs::create_dir_all(&project_dir).expect("create project dir");
    std::fs::write(
        project_dir.join("Procfile"),
        "web: npm run dev\nworker: npm run worker\n",
    )
    .expect("write Procfile");

    let mut actions = project_stop_json_actions(&project_dir)
        .expect("describe Procfile project pause")
        .services;
    actions.sort_by(|left, right| left.service.cmp(&right.service));

    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].service, "proc-app:web");
    assert_eq!(actions[0].status, "stopped");
    assert_eq!(actions[1].service, "proc-app:worker");
    assert_eq!(actions[1].status, "stopped");
}

#[cfg(target_os = "macos")]
#[test]
fn launch_agent_plist_pins_daemon_path() {
    let plist = crate::macos::render_launch_agent_plist(
        std::path::Path::new("/Applications/locald agent/locald-agent"),
        std::path::Path::new("/Users/me/bin/locald"),
    );

    assert!(plist.contains("<key>EnvironmentVariables</key>"));
    assert!(plist.contains("<key>LOCALD_DAEMON_PATH</key>"));
    assert_eq!(
        parse_launch_agent_daemon_path(&plist),
        Some("/Users/me/bin/locald".to_string())
    );
}

#[cfg(target_os = "macos")]
#[test]
fn launch_agent_plist_escapes_xml_values() {
    let plist = crate::macos::render_launch_agent_plist(
        std::path::Path::new("/Applications/A&B/locald-agent"),
        std::path::Path::new("/Users/me/<debug>/locald"),
    );

    assert!(plist.contains("/Applications/A&amp;B/locald-agent"));
    assert!(plist.contains("/Users/me/&lt;debug&gt;/locald"));
    assert_eq!(
        parse_launch_agent_daemon_path(&plist),
        Some("/Users/me/<debug>/locald".to_string())
    );
}

#[cfg(target_os = "macos")]
#[test]
fn launch_agent_daemon_path_is_trimmed_when_parsed() {
    let plist = r#"
<plist version="1.0">
<dict>
    <key>LOCALD_DAEMON_PATH</key>
    <string>  /Users/me/bin/locald  </string>
</dict>
</plist>"#;

    assert_eq!(
        parse_launch_agent_daemon_path(plist),
        Some("/Users/me/bin/locald".to_string())
    );
}

#[cfg(target_os = "macos")]
#[test]
fn launch_agent_daemon_path_is_absent_when_key_missing() {
    assert_eq!(parse_launch_agent_daemon_path("<plist></plist>"), None);
}

#[cfg(target_os = "macos")]
#[test]
fn hosts_sync_requires_explicit_root() {
    let error = require_root_for_hosts_sync(false).expect_err("non-root sync must fail");

    assert!(error.to_string().contains("sudo locald admin sync-hosts"));
    require_root_for_hosts_sync(true).expect("root sync may continue");
}

#[cfg(target_os = "macos")]
#[test]
fn hosts_sync_identifies_the_non_root_invoking_user() {
    assert_eq!(invoking_user_uid(Some("501")).expect("valid uid"), 501);
    assert!(invoking_user_uid(None).is_err());
    assert!(invoking_user_uid(Some("root")).is_err());
    assert!(invoking_user_uid(Some("0")).is_err());
}

#[test]
fn classify_up_error_separates_machine_from_project_failures() {
    let helper_err = CliError::message(
        "locald's privileged installation is not ready. Run `sudo locald admin setup`.",
    );
    assert_eq!(
        super::project::classify_up_error(&helper_err),
        (
            super::project::UpFailureClass::Machine,
            Some("sudo locald admin setup")
        )
    );

    let app_err = CliError::message("service `web` exited with code 1 before becoming healthy");
    assert_eq!(
        super::project::classify_up_error(&app_err),
        (super::project::UpFailureClass::Project, Some("locald logs"))
    );
}
