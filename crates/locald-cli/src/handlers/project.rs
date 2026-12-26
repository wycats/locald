use std::io::IsTerminal;

use anyhow::Context;
use crossterm::style::Stylize;
use locald_core::project::{EditorSession, ProjectFilter};
use locald_core::{DemandKey, IpcRequest, IpcResponse, LocaldConfig};
use serde::Serialize;

use super::output::{
    print_ensure_result, print_project_list, print_project_status, project_readiness_error,
    project_superseded_error, section_label,
};
use crate::cli::{
    AddServiceType, EditorCommands, ProjectCommands, RegistryCommands, ServiceCommands,
};
use crate::error::{CliError, CliResult, DaemonError};
use crate::{
    client, global_config, hints, history, selfupgrade, service, style, try_cmd, update_check,
    utils,
};

const MANUAL_FOLLOW_RENEWAL_INTERVAL: std::time::Duration = std::time::Duration::from_hours(1);

#[derive(Debug, Serialize)]
pub(super) struct JsonServiceAction {
    pub(super) service: String,
    pub(super) status: String,
}

#[derive(Debug, Serialize)]
pub(super) struct JsonServiceActions {
    pub(super) services: Vec<JsonServiceAction>,
}

#[derive(Serialize)]
struct JsonProjectAction {
    status: String,
}

pub(super) fn handle_add(
    command: &[String],
    name: Option<&String>,
    port: Option<u16>,
) -> CliResult<()> {
    utils::ensure_daemon_running()?;
    // Check if the first argument is "postgres" to route to postgres handler
    if !command.is_empty() && command[0].to_lowercase() == "postgres" {
        // Extract postgres name from remaining args (default to "db")
        let pg_name = command.get(1).map(String::as_str).unwrap_or("db");
        service::add_postgres(pg_name, None)?;
    } else {
        let cmd_str = if command.len() == 1 && command[0] == "last" {
            history::get_last().context("No history found")?
        } else {
            command.join(" ")
        };
        service::add_exec(cmd_str, name.cloned(), port)?;
    }
    Ok(())
}

pub(super) fn handle_service(command: &ServiceCommands) -> CliResult<()> {
    match command {
        ServiceCommands::Add { service_type } => match service_type {
            AddServiceType::Exec {
                command,
                name,
                port,
            } => {
                utils::ensure_daemon_running()?;
                service::add_exec(command.join(" "), name.clone(), *port)?;
            }
            AddServiceType::Postgres { name, version } => {
                utils::ensure_daemon_running()?;
                service::add_postgres(name, version.clone())?;
            }
            #[cfg(feature = "experimental-containers")]
            AddServiceType::Container {
                image,
                name,
                container_port,
                command,
            } => {
                utils::ensure_daemon_running()?;
                service::add_container(
                    image.clone(),
                    name.clone(),
                    *container_port,
                    command.clone(),
                )?;
            }
            AddServiceType::Site {
                path,
                name,
                port,
                build,
            } => {
                utils::ensure_daemon_running()?;
                service::add_site(path, name.clone(), *port, build.clone())?;
            }
        },
        ServiceCommands::Reset { name } => {
            utils::ensure_daemon_running()?;
            let project_path = resolve_service_project_path(name)?;
            client::send_ok(
                &IpcRequest::Reset {
                    name: name.clone(),
                    project_path,
                },
                Some(&format!("Failed to reset {name}")),
            )?;
            println!("{} Reset service {}", style::CHECK, name.as_str().bold());
        }
        ServiceCommands::Stop { name } => {
            utils::ensure_daemon_running()?;
            let project_path = resolve_service_project_path(name)?;
            client::send_ok(
                &IpcRequest::Stop {
                    name: name.clone(),
                    project_path,
                },
                Some(&format!("Failed to stop {name}")),
            )?;
            println!("{} Stopped service {}", style::CHECK, name.as_str().bold());
        }
        ServiceCommands::Restart { name } => {
            utils::ensure_daemon_running()?;
            let project_path = resolve_service_project_path(name)?;
            client::send_ok(
                &IpcRequest::Restart {
                    name: name.clone(),
                    project_path,
                },
                Some(&format!("Failed to restart {name}")),
            )?;
            println!(
                "{} Restarted service {}",
                style::CHECK,
                name.as_str().bold()
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UpFailureClass {
    Project,
    Machine,
    NoProject,
}

#[derive(Debug, Serialize)]
struct UpJsonError {
    outcome: &'static str,
    class: UpFailureClass,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<String>,
}

pub(super) fn classify_up_error(error: &CliError) -> (UpFailureClass, Option<&'static str>) {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("sudo locald admin setup")
        || lower.contains("privileged")
        || lower.contains("helper")
        || lower.contains("installation is not ready")
        || lower.contains("root ca")
        || lower.contains("trust store")
        || matches!(
            error,
            CliError::Daemon(
                DaemonError::NotRunning { .. } | DaemonError::ConnectionRefused { .. }
            )
        )
    {
        (UpFailureClass::Machine, Some("sudo locald admin setup"))
    } else {
        (UpFailureClass::Project, Some("locald logs"))
    }
}

pub(super) fn handle_up(
    path: Option<&std::path::Path>,
    verbose: bool,
    follow: bool,
    json: bool,
) -> CliResult<()> {
    let interactive_tty = !json && std::io::stdout().is_terminal();
    let config = global_config::load();
    let update_rx = if interactive_tty && config.updates.auto_check {
        let (tx, rx) = std::sync::mpsc::channel();
        update_check::spawn_update_check(move |result| {
            let _ = tx.send(result);
        });
        Some(rx)
    } else {
        None
    };

    let report_update = |update_rx: &Option<std::sync::mpsc::Receiver<Option<String>>>| {
        if let Some(rx) = update_rx {
            // Wait up to 500ms for update check to complete. This is long enough
            // to catch fast responses while not noticeably delaying startup.
            if let Ok(Some(new_version)) = rx.recv_timeout(std::time::Duration::from_millis(500)) {
                eprintln!(
                    "{} Update available: {} → {}. Run `locald selfupgrade`",
                    style::INFO,
                    selfupgrade::CURRENT_VERSION,
                    new_version
                );
            }
        }
    };

    let current_version = env!("LOCALD_BUILD_VERSION");

    // Check if already running and check version
    let should_restart = match client::send_request(&IpcRequest::GetVersion) {
        Ok(IpcResponse::Version(running_version)) => {
            if running_version == current_version {
                false
            } else {
                if !json {
                    eprintln!(
                        "Version mismatch (running: {running_version}, current: {current_version}). Restarting..."
                    );
                }
                true
            }
        }
        Ok(_) | Err(_) => false,
    };

    if should_restart {
        utils::stop_daemon()?;
        utils::wait_for_daemon_shutdown(std::time::Duration::from_secs(2));
    }

    // Check if running (again, in case we just shut it down or it wasn't running)
    let running = matches!(
        client::send_request(&IpcRequest::Ping),
        Ok(IpcResponse::Pong)
    );

    if interactive_tty {
        cliclack::intro("locald up")?;
        if !running {
            let s = cliclack::spinner();
            s.start("Starting locald server...");
            utils::ensure_daemon_running()?;
            s.stop("locald server started");
        }
    } else if !running {
        if let Err(err) = utils::ensure_daemon_running() {
            if json {
                let (class, next) = classify_up_error(&err);
                let payload = UpJsonError {
                    outcome: "error",
                    class,
                    message: err.to_string(),
                    next: next.map(str::to_owned),
                };
                println!("{}", serde_json::to_string_pretty(&payload)?);
                std::process::exit(1);
            }
            return Err(err);
        }
    }

    // Resolve path and check for config
    let current_dir = std::env::current_dir()?;
    let target_path = resolve_ambient_project_target(path, &current_dir);

    let config_exists =
        target_path.join("locald.toml").is_file() || target_path.join("Procfile").is_file();

    // If no path was explicitly provided and no config exists, we are done.
    if path.is_none() && !config_exists {
        if json {
            let payload = UpJsonError {
                outcome: "no_project",
                class: UpFailureClass::NoProject,
                message: "No locald.toml or Procfile found in current directory or its parents."
                    .to_owned(),
                next: Some("locald init".to_owned()),
            };
            println!("{}", serde_json::to_string_pretty(&payload)?);
            std::process::exit(1);
        }
        println!("{} Daemon is running.", style::CHECK);
        println!(
            "No locald.toml or Procfile found in current directory. Run `locald init` to create one."
        );
        report_update(&update_rx);
        return Ok(());
    }

    let (_, ensure_request) = prepare_up_ensure(&target_path, verbose && !json)?;

    let mut attempts = 0;
    let ensured = loop {
        let response = if verbose && !json {
            client::stream_project_ensure(&ensure_request)
        } else {
            client::send_request(&ensure_request)
        };
        match response {
            Ok(IpcResponse::ProjectEnsured(result)) => {
                break result;
            }
            Ok(IpcResponse::ProjectEnsureSuperseded(result)) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                    std::process::exit(1);
                }
                return Err(project_superseded_error(&result));
            }
            Ok(IpcResponse::Error(error)) => {
                let cli_err = project_readiness_error(error.to_string());
                if json {
                    let (class, next) = classify_up_error(&cli_err);
                    let payload = UpJsonError {
                        outcome: "error",
                        class,
                        message: error.to_string(),
                        next: next.map(str::to_owned),
                    };
                    println!("{}", serde_json::to_string_pretty(&payload)?);
                    std::process::exit(1);
                }
                return Err(cli_err);
            }
            Ok(response) => {
                return Err(client::unexpected_response(response));
            }
            Err(error) => {
                if daemon_startup_is_pending(&error) {
                    if attempts > 50 {
                        if json {
                            let (class, next) = classify_up_error(&error);
                            let payload = UpJsonError {
                                outcome: "error",
                                class,
                                message: error.to_string(),
                                next: next.map(str::to_owned),
                            };
                            println!("{}", serde_json::to_string_pretty(&payload)?);
                            std::process::exit(1);
                        }
                        return Err(error);
                    }
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(100));
                } else {
                    if json {
                        let (class, next) = classify_up_error(&error);
                        let payload = UpJsonError {
                            outcome: "error",
                            class,
                            message: error.to_string(),
                            next: next.map(str::to_owned),
                        };
                        println!("{}", serde_json::to_string_pretty(&payload)?);
                        std::process::exit(1);
                    }
                    return Err(error);
                }
            }
        }
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&ensured)?);
        return Ok(());
    }

    print_ensure_result(&ensured, verbose)?;
    report_update(&update_rx);

    if !follow {
        return Ok(());
    }

    let project_path = ensured.project_path;
    let renewal_path = project_path.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(MANUAL_FOLLOW_RENEWAL_INTERVAL);
            let response = client::send_request(&IpcRequest::RenewProjectDemand {
                project_path: renewal_path.clone(),
                demand: DemandKey::manual_cli(),
            });
            if !manual_follow_renewal_should_continue(&response) {
                break;
            }
        }
    });

    println!(
        "{} Following project logs (Ctrl+C stops following; the project remains available)...",
        style::INFO
    );
    client::stream_logs(None, Some(project_path), true)?;
    Ok(())
}

pub(super) fn handle_stop(name: Option<&str>, json: bool) -> CliResult<()> {
    let Some(name) = name else {
        let current_dir = std::env::current_dir()?;
        let draft = try_cmd::current_draft()?;
        let project_root = if draft.is_some() {
            current_dir
        } else {
            resolve_project_stop_target(&current_dir)?
        };
        let json_actions = if json {
            Some(if let Some(draft) = &draft {
                JsonServiceActions {
                    services: draft
                        .service_details
                        .iter()
                        .map(|service| JsonServiceAction {
                            service: service.name.clone(),
                            status: "stopped".to_owned(),
                        })
                        .collect(),
                }
            } else {
                project_stop_json_actions(&project_root)?
            })
        } else {
            None
        };
        let project_path = resolve_project_locator(&project_root)?;
        utils::ensure_daemon_running()?;
        client::send_ok(
            &IpcRequest::PauseProject {
                project_path: project_path.clone(),
            },
            Some("Failed to pause project"),
        )?;
        if let Some(json_actions) = json_actions {
            println!("{}", serde_json::to_string_pretty(&json_actions)?);
        } else {
            println!("{} Paused project {}", style::CHECK, project_path.display());
        }
        return Ok(());
    };

    let project_path = resolve_service_project_path(name)?;
    utils::ensure_daemon_running()?;
    client::send_ok(
        &IpcRequest::Stop {
            name: name.to_owned(),
            project_path,
        },
        Some(&format!("Failed to stop {name}")),
    )?;
    if json {
        let output = serde_json::to_string_pretty(&JsonServiceActions {
            services: vec![JsonServiceAction {
                service: name.to_owned(),
                status: "stopped".to_string(),
            }],
        })?;
        println!("{output}");
    } else {
        println!("{} Stopped service {}", style::CHECK, name.bold());
    }
    Ok(())
}

pub(super) fn handle_set_always_on(path: Option<&std::path::Path>, enabled: bool) -> CliResult<()> {
    utils::ensure_daemon_running()?;
    let current_dir = std::env::current_dir()?;
    let locator = resolve_ambient_project_target(path, &current_dir);
    let project_path = resolve_project_locator(&locator)?;
    let (action, past) = if enabled {
        ("enable", "enabled")
    } else {
        ("disable", "disabled")
    };
    client::send_ok(
        &IpcRequest::SetAlwaysOn {
            project_path,
            enabled,
        },
        Some(&format!("Failed to {action} Always On")),
    )?;
    println!("{} Always On {past}.", style::CHECK);
    Ok(())
}

pub(super) fn handle_restart(name: Option<&str>, json: bool) -> CliResult<()> {
    let Some(name) = name else {
        let current_dir = std::env::current_dir()?;
        let locator = resolve_ambient_project_target(None, &current_dir);
        let project_path = resolve_project_locator(&locator)?;
        utils::ensure_daemon_running()?;
        client::send_ok(
            &IpcRequest::ProjectRestart {
                project_path: project_path.clone(),
            },
            Some("Failed to restart project"),
        )?;
        if json {
            let response = JsonProjectAction {
                status: "restarted".to_owned(),
            };
            println!("{}", serde_json::to_string_pretty(&response)?);
        } else {
            println!(
                "{} Restarted project {}",
                style::CHECK,
                project_path.display()
            );
        }
        return Ok(());
    };

    let project_path = resolve_service_project_path(name)?;
    client::send_ok(
        &IpcRequest::Restart {
            name: name.to_owned(),
            project_path,
        },
        Some(&format!("Failed to restart {name}")),
    )?;
    if json {
        let response = JsonServiceActions {
            services: vec![JsonServiceAction {
                service: name.to_owned(),
                status: "restarted".to_string(),
            }],
        };
        println!("{}", serde_json::to_string_pretty(&response)?);
    } else {
        println!("{} Restarted service {}", style::CHECK, name.bold());
    }
    Ok(())
}

pub(super) fn handle_status(
    path: Option<&std::path::Path>,
    all: bool,
    no_start: bool,
    json: bool,
) -> CliResult<()> {
    if !no_start {
        utils::ensure_daemon_running()?;
    }
    if !json && std::io::stderr().is_terminal() {
        warn_if_daemon_identity_mismatch();
    }
    if all {
        let entries = client::send_expect(
            &IpcRequest::ProjectList { filter: None },
            Some("Failed to fetch project status"),
            |response| match response {
                IpcResponse::ProjectList(entries) => Ok(entries),
                other => Err(client::unexpected_response(other)),
            },
        )?;
        if json {
            println!("{}", serde_json::to_string_pretty(&entries)?);
        } else {
            print_project_list(&entries);
        }
        return Ok(());
    }

    let current_dir = std::env::current_dir()?;
    let locator = resolve_ambient_project_target(path, &current_dir);
    let project_path = resolve_project_locator(&locator)?;
    let info = client::send_expect(
        &IpcRequest::ProjectStatus { project_path },
        Some("Failed to fetch project status"),
        |response| match response {
            IpcResponse::ProjectStatus(info) => Ok(info),
            other => Err(client::unexpected_response(other)),
        },
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        print_project_status(&info);
    }
    Ok(())
}

pub(super) fn handle_logs(
    service: Option<&str>,
    follow: bool,
    lines: Option<usize>,
    no_start: bool,
    json: bool,
) -> CliResult<()> {
    if !no_start {
        utils::ensure_daemon_running()?;
    }
    let current_dir = std::env::current_dir()?;
    let (service_name, project_path) = if let Some(draft) = try_cmd::current_draft()? {
        (
            service.map(|name| {
                if name.contains(':') {
                    name.to_owned()
                } else {
                    format!("{}:{name}", draft.project_name.unwrap_or_default())
                }
            }),
            Some(current_dir.canonicalize()?),
        )
    } else {
        resolve_logs_context(service, &current_dir)?
    };

    client::stream_logs_with_options(service_name, project_path, follow, lines, json)?;
    Ok(())
}

pub(super) fn handle_project(command: &ProjectCommands) -> CliResult<()> {
    match command {
        ProjectCommands::Editor { command } => {
            utils::ensure_daemon_running()?;
            match command {
                EditorCommands::Ensure {
                    path,
                    window_id,
                    host_pid,
                    json,
                } => {
                    let project_path = resolve_project_locator(path)?;
                    let editor = EditorSession::new(window_id.clone(), *host_pid)
                        .map_err(|error| CliError::message(format!("{error:#}")))?;
                    match client::send_request(&IpcRequest::EditorEnsureProject {
                        project_path,
                        editor,
                        respect_pause: false,
                    }) {
                        Ok(IpcResponse::ProjectEnsured(result)) => {
                            if *json {
                                println!("{}", serde_json::to_string_pretty(&result)?);
                            } else {
                                print_ensure_result(&result, false)?;
                            }
                        }
                        Ok(IpcResponse::ProjectEnsureSuperseded(result)) => {
                            return Err(project_superseded_error(&result));
                        }
                        Ok(IpcResponse::Error(error)) => {
                            return Err(project_readiness_error(error.to_string()));
                        }
                        Ok(response) => return Err(client::unexpected_response(response)),
                        Err(error) => return Err(error),
                    }
                }
                EditorCommands::Renew {
                    path,
                    window_id,
                    host_pid,
                    json,
                } => {
                    handle_editor_action(
                        path,
                        window_id,
                        *host_pid,
                        *json,
                        |project_path, editor| IpcRequest::EditorRenewProject {
                            project_path,
                            editor,
                        },
                        "renewed",
                    )?;
                }
                EditorCommands::Release {
                    path,
                    window_id,
                    host_pid,
                    json,
                } => {
                    handle_editor_action(
                        path,
                        window_id,
                        *host_pid,
                        *json,
                        |project_path, editor| IpcRequest::EditorReleaseProject {
                            project_path,
                            editor,
                        },
                        "released",
                    )?;
                }
            }
        }
        ProjectCommands::Restart { path, json } => {
            utils::ensure_daemon_running()?;
            let project_path = resolve_project_locator(path)?;
            client::send_ok(&IpcRequest::ProjectRestart { project_path }, None)?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&JsonProjectAction {
                        status: "restarted".to_owned(),
                    })?
                );
            }
        }
        ProjectCommands::Status { path, json } => {
            utils::ensure_daemon_running()?;
            let abs_path = resolve_project_locator(path)?;
            let info = client::send_expect(
                &IpcRequest::ProjectStatus {
                    project_path: abs_path,
                },
                Some("Failed to fetch project status"),
                |response| match response {
                    IpcResponse::ProjectStatus(info) => Ok(info),
                    other => Err(client::unexpected_response(other)),
                },
            )?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("Path: {}", info.project_path.display());
                if let Some(name) = info.project_name {
                    println!("Name: {name}");
                }
                println!("Running: {}", if info.is_running { "yes" } else { "no" });

                if info.services.is_empty() {
                    println!("Services: none");
                } else {
                    println!("Services:");
                    for service in info.services {
                        println!("  - {service}");
                    }
                }
            }
        }
        ProjectCommands::List { json, filter } => {
            utils::ensure_daemon_running()?;
            let filter = match filter.as_deref() {
                None => None,
                Some("active") => Some(ProjectFilter::Active),
                Some("always-on") => Some(ProjectFilter::AlwaysOn),
                Some("recent") => Some(ProjectFilter::Recent),
                Some("all") => Some(ProjectFilter::All),
                Some(other) => {
                    return Err(CliError::message(format!("Unknown filter: {other}")));
                }
            };

            let entries = client::send_expect(
                &IpcRequest::ProjectList { filter },
                Some("Failed to list projects"),
                |response| match response {
                    IpcResponse::ProjectList(entries) => Ok(entries),
                    other => Err(client::unexpected_response(other)),
                },
            )?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("No projects found.");
            } else {
                println!("{:<10} {:<6} {:<40} NAME", "SECTION", "RUN", "PATH");
                for entry in entries {
                    let run = if entry.is_running { "yes" } else { "no" };
                    let section = section_label(entry.section);
                    let name = entry.project_name.unwrap_or_default();
                    println!(
                        "{:<10} {:<6} {:<40} {}",
                        section,
                        run,
                        entry.project_path.display(),
                        name
                    );
                }
            }
        }
    }
    Ok(())
}

fn handle_editor_action(
    path: &std::path::Path,
    window_id: &str,
    host_pid: u32,
    json: bool,
    build_request: impl FnOnce(std::path::PathBuf, EditorSession) -> IpcRequest,
    status: &str,
) -> CliResult<()> {
    let project_path = resolve_project_locator(path)?;
    let editor = EditorSession::new(window_id.to_owned(), host_pid)
        .map_err(|error| CliError::message(format!("{error:#}")))?;
    client::send_ok(&build_request(project_path, editor), None)
        .map_err(|err| CliError::expected(err.to_string()))?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&JsonProjectAction {
                status: status.to_owned(),
            })?
        );
    }
    Ok(())
}

pub(super) fn handle_registry(command: &RegistryCommands) -> CliResult<()> {
    utils::ensure_daemon_running()?;
    match command {
        RegistryCommands::List => {
            let projects = client::send_expect(
                &IpcRequest::RegistryList,
                Some("Failed to list registered projects"),
                |response| match response {
                    IpcResponse::RegistryList(projects) => Ok(projects),
                    other => Err(client::unexpected_response(other)),
                },
            )?;
            if projects.is_empty() {
                println!("No projects registered.");
            } else {
                println!("{:<30} {:<10} {:<10}", "PATH", "NAME", "PINNED");
                for project in projects {
                    println!(
                        "{:<30} {:<10} {:<10}",
                        project.path.display(),
                        project.name.unwrap_or_default(),
                        if project.pinned { "Yes" } else { "No" }
                    );
                }
            }
        }
        RegistryCommands::Clean => {
            let count = client::send_expect(
                &IpcRequest::RegistryClean,
                Some("Failed to clean registry"),
                |response| match response {
                    IpcResponse::RegistryCleaned(count) => Ok(count),
                    other => Err(client::unexpected_response(other)),
                },
            )?;
            println!(
                "{} Forgot {} missing projects; project data was preserved.",
                style::CHECK,
                count
            );
        }
        RegistryCommands::Forget { instance_id } => {
            client::send_ok(
                &IpcRequest::RegistryForget {
                    instance_id: *instance_id,
                },
                Some(&format!("Failed to forget project instance {instance_id}")),
            )?;
            println!(
                "{} Forgot project instance {}; project data was preserved.",
                style::CHECK,
                instance_id
            );
        }
    }
    Ok(())
}

pub(super) fn project_stop_json_actions(
    project_root: &std::path::Path,
) -> CliResult<JsonServiceActions> {
    let config_path = project_root.join("locald.toml");
    let procfile_path = project_root.join("Procfile");
    let config: LocaldConfig = if config_path.is_file() {
        let config_content =
            std::fs::read_to_string(&config_path).context("Failed to read locald.toml")?;
        toml::from_str(&config_content).context("Failed to parse locald.toml")?
    } else if procfile_path.is_file() {
        let procfile_content =
            std::fs::read_to_string(&procfile_path).context("Failed to read Procfile")?;
        locald_server::config_loader::ConfigLoader::parse_procfile(&procfile_content, project_root)
    } else {
        let config_content =
            std::fs::read_to_string(&config_path).context("Failed to read locald.toml")?;
        toml::from_str(&config_content).context("Failed to parse locald.toml")?
    };
    let services = config
        .services
        .iter()
        .map(|(service_name, service)| JsonServiceAction {
            service: format!("{}:{}", config.project.name, service_name),
            status: if service.is_published() {
                "route_paused"
            } else {
                "stopped"
            }
            .to_owned(),
        })
        .collect();
    Ok(JsonServiceActions { services })
}

pub fn resolve_project_locator(path: &std::path::Path) -> CliResult<std::path::PathBuf> {
    locald_core::normalize_project_locator(path).map_err(|source| {
        CliError::message(format!(
            "Failed to resolve project path `{}`: {source}",
            path.display()
        ))
    })
}

pub(super) fn prepare_up_ensure(
    project_locator: &std::path::Path,
    verbose: bool,
) -> CliResult<(std::path::PathBuf, IpcRequest)> {
    let project_path = resolve_project_locator(project_locator)?;
    let request = IpcRequest::EnsureProject {
        project_path: project_path.clone(),
        demand: DemandKey::manual_cli(),
        verbose,
        launch_path: Some(utils::trusted_launch_path()?),
    };
    Ok((project_path, request))
}

pub fn nearest_project_root(path: &std::path::Path) -> Option<std::path::PathBuf> {
    path.ancestors()
        .find(|ancestor| {
            ancestor.join("locald.toml").is_file() || ancestor.join("Procfile").is_file()
        })
        .map(std::path::Path::to_path_buf)
}

pub fn resolve_ambient_project_target(
    explicit_path: Option<&std::path::Path>,
    current_dir: &std::path::Path,
) -> std::path::PathBuf {
    explicit_path.map_or_else(
        || nearest_project_root(current_dir).unwrap_or_else(|| current_dir.to_path_buf()),
        std::path::Path::to_path_buf,
    )
}

pub(super) fn resolve_project_stop_target(
    current_dir: &std::path::Path,
) -> CliResult<std::path::PathBuf> {
    nearest_project_root(current_dir).ok_or_else(|| {
        CliError::message(
            "No locald.toml or Procfile found in current directory or its parents. Please specify a service name.",
        )
    })
}

fn resolve_service_project_path(name: &str) -> CliResult<Option<std::path::PathBuf>> {
    if name.contains(':') {
        return Ok(None);
    }
    let current_dir = std::env::current_dir()?;
    nearest_project_root(&current_dir)
        .map(|root| resolve_project_locator(&root))
        .transpose()
}

pub(super) fn resolve_logs_context(
    service: Option<&str>,
    current_dir: &std::path::Path,
) -> CliResult<(Option<String>, Option<std::path::PathBuf>)> {
    let project_root = nearest_project_root(current_dir);
    let service_name = service.map(str::to_owned);
    let project_path = if service.is_some_and(|name| name.contains(':')) {
        None
    } else {
        project_root
            .map(|root| resolve_project_locator(&root))
            .transpose()?
    };
    Ok((service_name, project_path))
}

pub(super) const fn daemon_startup_is_pending(error: &CliError) -> bool {
    matches!(
        error,
        CliError::Daemon(DaemonError::NotRunning { .. } | DaemonError::ConnectionRefused { .. })
    )
}

pub(super) const fn manual_follow_renewal_should_continue(
    response: &CliResult<IpcResponse>,
) -> bool {
    match response {
        Ok(IpcResponse::Ok) => true,
        Err(error) => daemon_startup_is_pending(error),
        _ => false,
    }
}

fn warn_if_daemon_identity_mismatch() {
    let Ok(cli_executable) = std::env::current_exe() else {
        return;
    };

    let Ok(IpcResponse::DaemonIdentity(identity)) =
        client::send_request(&IpcRequest::GetDaemonIdentity)
    else {
        return;
    };

    if let Some(warning) = hints::daemon_identity_mismatch_warning(
        env!("LOCALD_BUILD_VERSION"),
        &cli_executable,
        &identity,
    ) {
        eprintln!("{warning}");
    }
}
