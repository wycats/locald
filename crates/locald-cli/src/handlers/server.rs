use anyhow::Context;
use locald_core::{IpcRequest, IpcResponse};

use crate::cli::{AiCommands, DebugCommands, ServerCommands};
use crate::error::{CliError, CliResult, DaemonError};
use crate::{client, debug, hints, init, selfupgrade, style, utils};

#[cfg(feature = "experimental-plugins")]
use crate::distribution;

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_init(
    from_distribution: Option<&str>,
    name: Option<&str>,
    target: Option<&std::path::Path>,
    no_scaffold: bool,
    offline: bool,
    yes: bool,
    verbose: bool,
) -> CliResult<()> {
    #[cfg(feature = "experimental-plugins")]
    if let Some(source) = from_distribution {
        distribution::init_from_distribution(
            source,
            name,
            target,
            no_scaffold,
            offline,
            yes,
            verbose,
        )?;
        return Ok(());
    }
    #[cfg(not(feature = "experimental-plugins"))]
    {
        let _ = (name, target, no_scaffold, offline, yes, verbose);
        if from_distribution.is_some() {
            return Err(CliError::message(
                "--from-distribution requires the experimental-plugins feature",
            ));
        }
    }
    init::run()?;
    Ok(())
}

pub(super) fn handle_ping() -> CliResult<()> {
    let response = client::probe(&IpcRequest::Ping)?;
    println!("Received: {response:?}");
    Ok(())
}

pub(super) fn handle_server(command: &ServerCommands) -> CliResult<()> {
    match command {
        ServerCommands::Start => {
            // Run the server logic directly.
            // The server will use the shim (via shim_client) to bind privileged ports if needed.
            let version = env!("LOCALD_BUILD_VERSION").to_string();
            locald_server::run_with_preflight(true, version, || {
                utils::check_installation().map_err(anyhow::Error::new)
            })?;
        }
        ServerCommands::Shutdown => {
            utils::stop_daemon()?;
            println!("locald stopped.");
        }
        ServerCommands::Restart => {
            match utils::stop_daemon() {
                Ok(()) => println!("Shutting down locald..."),
                Err(e) => {
                    if !matches!(
                        e,
                        CliError::Daemon(
                            DaemonError::NotRunning { .. } | DaemonError::ConnectionRefused { .. }
                        )
                    ) {
                        return Err(e);
                    }
                }
            }

            utils::wait_for_daemon_shutdown(std::time::Duration::from_secs(5));

            println!("Starting locald server...");
            utils::ensure_daemon_running()?;
            println!("{} locald restarted successfully.", style::CHECK);
        }
    }
    Ok(())
}

pub(super) fn handle_selfupgrade(check: bool, version: Option<&str>) -> CliResult<()> {
    if check {
        match selfupgrade::check()? {
            Some(latest) => {
                println!(
                    "Update available: v{} (current: v{})",
                    latest,
                    selfupgrade::CURRENT_VERSION
                );
            }
            None => {
                println!("You are up to date (v{}).", selfupgrade::CURRENT_VERSION);
            }
        }
    } else {
        selfupgrade::upgrade(version)?;
    }
    Ok(())
}

pub(super) fn handle_ai(command: &AiCommands) -> CliResult<()> {
    utils::ensure_daemon_running()?;
    match command {
        AiCommands::Schema => {
            let schema =
                client::send_expect(&IpcRequest::AiSchema, None, |response| match response {
                    IpcResponse::AiSchema(schema) => Ok(schema),
                    other => Err(client::unexpected_response(other)),
                })?;
            println!("{schema}");
        }
        AiCommands::Context => {
            let context =
                client::send_expect(&IpcRequest::AiContext, None, |response| match response {
                    IpcResponse::AiContext(context) => Ok(context),
                    other => Err(client::unexpected_response(other)),
                })?;
            println!("{context}");
        }
    }
    Ok(())
}

pub(super) fn handle_debug(command: &DebugCommands) -> CliResult<()> {
    match command {
        DebugCommands::Port { port } => {
            debug::check_port(*port)?;
        }
        DebugCommands::Identity { json } => {
            handle_debug_identity(*json)?;
        }
    }
    Ok(())
}

fn handle_debug_identity(json: bool) -> CliResult<()> {
    let cli_executable = std::env::current_exe()?;
    let cli_version = env!("LOCALD_BUILD_VERSION");
    let lifecycle = locald_utils::daemon::observe(
        &locald_core::storage::data_dir(),
        nix::unistd::geteuid().as_raw(),
    )?;
    if let locald_utils::daemon::Observation::Present(ref status) = lifecycle
        && !status.ready
    {
        if json {
            println!(
                "{}",
                serde_json::json!({"cli": {"version": cli_version, "executable": cli_executable}, "daemon": null, "lifecycle": status})
            );
        } else {
            println!(
                "Daemon process {}: {} ({} ms)",
                status.pid, status.stage, status.stage_elapsed_ms
            );
            if let Some(log) = &status.log {
                println!("Startup log: {}", log.display());
            }
        }
        return Ok(());
    }
    match client::probe(&IpcRequest::GetDaemonIdentity) {
        Ok(IpcResponse::DaemonIdentity(identity)) => {
            if json {
                let output = serde_json::json!({
                    "cli": {
                        "version": cli_version,
                        "executable": cli_executable,
                    },
                    "daemon": identity,
                    "version_match": identity.version == cli_version,
                    "executable_match": hints::paths_refer_to_same_file(
                        &identity.executable,
                        &cli_executable,
                    ),
                });
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                println!("CLI:    {} ({})", cli_version, cli_executable.display());
                println!(
                    "Daemon: {} ({}, pid {})",
                    identity.version,
                    identity.executable.display(),
                    identity.pid
                );
                if identity.version == cli_version {
                    println!("Version: match");
                } else {
                    println!("Version: mismatch");
                }
                if hints::paths_refer_to_same_file(&identity.executable, &cli_executable) {
                    println!("Executable: match");
                } else {
                    println!("Executable: mismatch");
                }
            }
            Ok(())
        }
        Ok(response) => Err(client::unexpected_response(response)),
        Err(error) => {
            if let locald_utils::daemon::Observation::Unresponsive(detail) = lifecycle {
                return Err(CliError::message(format!(
                    "locald owns a daemon process ({detail}); identity request failed: {error}"
                )));
            }
            Err(error)
        }
    }
}

pub(super) fn handle_dashboard() -> CliResult<()> {
    utils::ensure_daemon_running()?;
    let url = "http://locald.localhost";
    println!("Opening dashboard at {}", url);

    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();

    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();

    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", url])
        .spawn();

    Ok(())
}

pub(super) fn handle_serve(path: &std::path::Path, port: u16, bind: &str) -> CliResult<()> {
    let abs_path = std::fs::canonicalize(path).context("Failed to resolve path")?;
    if !abs_path.exists() {
        return Err(CliError::message(format!(
            "Path does not exist: {}",
            abs_path.display()
        )));
    }
    if !abs_path.is_dir() {
        return Err(CliError::message(format!(
            "Path is not a directory: {}",
            abs_path.display()
        )));
    }

    // Run the static server.
    // We use a blocking call here because the CLI command is long-running.
    let (tx, _) = tokio::sync::broadcast::channel(100);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(locald_server::static_server::run_static_server(
            port, bind, abs_path, tx,
        ))?;
    Ok(())
}
