use crate::error::{CliError, CliResult};
use crate::style;
use anyhow::Context;
use crossterm::style::Stylize;
use locald_core::IpcRequest;
#[cfg(target_os = "macos")]
use locald_core::IpcResponse;

pub fn trusted_launch_path() -> CliResult<String> {
    match std::env::var("PATH") {
        Ok(path) => Ok(path),
        Err(std::env::VarError::NotPresent) => Err(CliError::message(
            "PATH is not set; run locald from an interactive shell with a usable PATH",
        )),
        Err(std::env::VarError::NotUnicode(_)) => Err(CliError::message(
            "PATH is not valid UTF-8; locald cannot persist it as trusted launch context",
        )),
    }
}

#[allow(unsafe_code)]
pub fn setup_sandbox(name: &str, no_host_suspend: bool) -> CliResult<()> {
    let home = std::env::var("HOME").context("HOME not set")?;
    let sandbox_root = std::path::PathBuf::from(home)
        .join(".local/share/locald/sandboxes")
        .join(name);

    let data_dir = sandbox_root.join("data");
    let config_dir = sandbox_root.join("config");
    let state_dir = sandbox_root.join("state");
    let socket_path = sandbox_root.join("locald.sock");

    std::fs::create_dir_all(&data_dir).context("Failed to create sandbox data dir")?;
    std::fs::create_dir_all(&config_dir).context("Failed to create sandbox config dir")?;
    std::fs::create_dir_all(&state_dir).context("Failed to create sandbox state dir")?;

    // SAFETY: This is safe because we are single-threaded at this point (during setup).
    unsafe {
        std::env::set_var("XDG_DATA_HOME", &data_dir);
        std::env::set_var("XDG_CONFIG_HOME", &config_dir);
        std::env::set_var("XDG_STATE_HOME", &state_dir);
        std::env::set_var("LOCALD_SOCKET", &socket_path);
        std::env::set_var("LOCALD_SANDBOX_ACTIVE", "1");
        std::env::set_var("LOCALD_SANDBOX_NAME", name);
        if no_host_suspend {
            std::env::set_var("LOCALD_SANDBOX_NO_HOST_SUSPEND", "1");
        } else {
            // Never let an ambient parent marker strengthen an ordinary
            // sandbox's wake policy.
            std::env::remove_var("LOCALD_SANDBOX_NO_HOST_SUSPEND");
        }
    }

    eprintln!("{} Running in sandbox: {}", style::PACKAGE, name.bold());

    Ok(())
}

/// Launch the daemon under a supervisor that outlives this command.
/// `None` means a launch is already owned.
pub fn spawn_daemon() -> CliResult<Option<locald_utils::daemon::Launch>> {
    locald_utils::daemon::launch(&locald_core::storage::data_dir(), &std::env::current_exe()?)
        .map_err(CliError::from)
}

/// Stop a current daemon through lifecycle control; retain legacy IPC support.
/// A held lease with no control response is an error, never permission to kill
/// an unverified PID or launch its replacement.
pub fn stop_daemon() -> CliResult<()> {
    if locald_utils::daemon::stop(
        &locald_core::storage::data_dir(),
        nix::unistd::geteuid().as_raw(),
        std::time::Duration::from_secs(15),
    )? {
        return Ok(());
    }
    crate::client::probe(&IpcRequest::Shutdown)?;
    // Legacy IPC acknowledges before managed services have finished stopping.
    // Do not permit replacement until both ownership and the request socket end.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    locald_utils::daemon::wait_for_release(
        &locald_core::storage::data_dir(),
        nix::unistd::geteuid().as_raw(),
        deadline,
    )?;
    while crate::client::probe(&IpcRequest::Ping).is_ok() {
        if std::time::Instant::now() >= deadline {
            return Err(CliError::message(
                "older locald daemon has not finished shutting down",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Ok(())
}

/// Poll until the daemon stops answering `Ping`, bounded by `timeout`.
pub fn wait_for_daemon_shutdown(timeout: std::time::Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if crate::client::probe(&IpcRequest::Ping).is_err() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn write_daemon_starting(
    mut output: impl std::io::Write,
    sandbox_active: bool,
) -> std::io::Result<()> {
    if !sandbox_active {
        writeln!(output, "Starting locald server...")?;
    }
    Ok(())
}

pub fn ensure_daemon_running() -> CliResult<()> {
    let sandbox_active = locald_core::storage::is_sandbox_active();
    // Try to ping first
    match crate::client::probe(&IpcRequest::Ping) {
        Ok(_) => return Ok(()),
        Err(e) => {
            if !sandbox_active {
                if let Ok(path) = locald_utils::ipc::socket_path() {
                    eprintln!("Ping failed on {}: {}", path.display(), e);
                } else {
                    eprintln!("Ping failed: {}", e);
                }
            }
        }
    }

    let mut launch = spawn_daemon()?;
    if launch.is_some() {
        write_daemon_starting(std::io::stderr().lock(), sandbox_active)?;
    } else if !sandbox_active {
        eprintln!("locald already owns a daemon process; waiting for readiness...");
    }

    // Wait for it to be ready. Returning from here, in success or failure,
    // gives up nothing: the launch supervisor and then the daemon keep
    // answering lifecycle control, so `locald server shutdown` can stop this
    // exact attempt.
    for _ in 0..50 {
        if let Some(launch) = launch.as_mut() {
            daemon_still_starting(launch)?;
        }
        if crate::client::probe(&IpcRequest::Ping).is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    let observed = locald_utils::daemon::observe(
        &locald_core::storage::data_dir(),
        nix::unistd::geteuid().as_raw(),
    )?;
    let detail = match observed {
        locald_utils::daemon::Observation::Present(status) if status.supervisor.is_some() => {
            format!(
                "{} ({} ms), before the daemon took lifecycle control; log: {}",
                status.stage,
                status.stage_elapsed_ms,
                status
                    .log
                    .map_or_else(|| "foreground output".into(), |p| p.display().to_string())
            )
        }
        locald_utils::daemon::Observation::Present(status) => format!(
            "{} ({} ms); log: {}",
            status.stage,
            status.stage_elapsed_ms,
            status
                .log
                .map_or_else(|| "foreground output".into(), |p| p.display().to_string())
        ),
        locald_utils::daemon::Observation::Unresponsive(error) => {
            format!("process launch is owned but control is unavailable: {error}")
        }
        locald_utils::daemon::Observation::Absent => "process exited".to_owned(),
    };
    Err(CliError::message(format!(
        "locald is not ready: {detail}. No duplicate was launched; use locald server shutdown to stop this attempt."
    )))
}

/// Fail once the launch this command started can no longer become ready.
fn daemon_still_starting(launch: &mut locald_utils::daemon::Launch) -> CliResult<()> {
    use locald_utils::daemon::{LaunchOutcome, Observation};
    let ended = match launch.try_outcome()? {
        // Its supervisor still owns it, or lost track of it: readiness or
        // the lifetime lease will tell.
        None | Some(LaunchOutcome::SupervisorLost) => return Ok(()),
        // The daemon owns itself now. It is this launch for as long as its
        // lease is held; an early exit releases it.
        Some(LaunchOutcome::DaemonInControl) => {
            let observed = locald_utils::daemon::observe(
                &locald_core::storage::data_dir(),
                nix::unistd::geteuid().as_raw(),
            )?;
            if !matches!(observed, Observation::Absent) {
                return Ok(());
            }
            "locald exited during startup".to_owned()
        }
        Some(outcome) => outcome.to_string(),
    };
    Err(CliError::message(format!(
        "{ended}; inspect the retained launch log: {}",
        launch.log().display()
    )))
}

#[cfg(target_os = "linux")]
fn try_auto_fix_shim() -> bool {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return false;
    }

    // Auto-fixing the shim can trigger an interactive sudo password prompt.
    // Default to "no surprises"; require an explicit opt-in.
    if std::env::var("LOCALD_SHIM_AUTO_FIX").ok().as_deref() != Some("1") {
        return false;
    }

    eprintln!("{} Updating locald-shim...", style::WARN);

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };

    let status = std::process::Command::new("sudo")
        .arg(exe)
        .arg("admin")
        .arg("setup")
        .status();

    match status {
        Ok(s) if s.success() => {
            eprintln!("{} Shim updated successfully.", style::CHECK);
            true
        }
        _ => {
            eprintln!("{} Failed to update shim.", style::CROSS);
            false
        }
    }
}

// Re-export blocking container functions from locald-utils for use in early-startup code
#[cfg(target_os = "linux")]
pub use locald_utils::container::blocking::is_probably_container;

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
const fn is_probably_container() -> bool {
    false
}

/// Offer interactive first-run setup when no shim is installed.
/// Returns true if setup was completed successfully.
#[cfg(target_os = "linux")]
fn offer_first_run_setup() -> CliResult<bool> {
    use dialoguer::Confirm;
    use std::io::IsTerminal;

    // Only offer interactive setup if stdin is a TTY
    if !std::io::stdin().is_terminal() {
        eprintln!("{} locald-shim is not installed.", style::CROSS);
        eprintln!("This is a machine setup problem; project code is not involved.");
        if locald_utils::shim::is_polkit_available() {
            eprintln!("fix (needs an administrator): pkexec locald admin setup");
        } else {
            eprintln!("fix (needs an administrator): sudo locald admin setup");
        }
        return Err(CliError::expected(
            "locald privileged setup did not complete",
        ));
    }

    eprintln!();
    eprintln!("{}  Welcome to locald!", style::ROCKET);
    eprintln!();
    eprintln!("locald requires a one-time privileged setup to:");
    eprintln!(
        "  {} Install the process supervisor (locald-shim)",
        style::DOT
    );
    eprintln!("  {} Configure cgroups for process isolation", style::DOT);
    eprintln!("  {} Set up HTTPS certificates (optional)", style::DOT);
    eprintln!();

    // Check if polkit is available for privilege escalation.
    // This provides a GUI auth dialog instead of requiring terminal sudo.
    let use_pkexec = locald_utils::shim::is_polkit_available();

    let setup_prompt = if use_pkexec {
        "Run `pkexec locald admin setup` now? (GUI auth dialog)"
    } else {
        "Run `sudo locald admin setup` now?"
    };

    let run_setup = Confirm::new()
        .with_prompt(setup_prompt)
        .default(true)
        .interact()
        .unwrap_or(false);

    if !run_setup {
        return Ok(false);
    }

    let exe_path = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Failed to get executable path: {}", e);
            return Err(CliError::expected(
                "locald privileged setup did not complete",
            ));
        }
    };

    let status = if use_pkexec {
        // Use pkexec for GUI-based privilege escalation
        eprintln!(
            "{} Using polkit for privilege escalation (GUI auth dialog)...",
            style::INFO
        );
        let pkexec_result = std::process::Command::new("pkexec")
            .arg(&exe_path)
            .arg("admin")
            .arg("setup")
            .status();

        // If pkexec fails (e.g., user cancelled dialog), try sudo as fallback
        match &pkexec_result {
            Ok(s) if s.success() => pkexec_result,
            _ => {
                eprintln!(
                    "{} pkexec failed or was cancelled, falling back to sudo...",
                    style::WARN
                );
                std::process::Command::new("sudo")
                    .arg("--")
                    .arg(&exe_path)
                    .arg("admin")
                    .arg("setup")
                    .status()
            }
        }
    } else {
        std::process::Command::new("sudo")
            .arg("--")
            .arg(&exe_path)
            .arg("admin")
            .arg("setup")
            .status()
    };

    match status {
        Ok(s) if s.success() => {
            eprintln!();
            eprintln!(
                "{} Setup complete! Continuing with your command...",
                style::CHECK
            );
            eprintln!();
            Ok(true) // Continue with original command
        }
        Ok(s) => {
            eprintln!("Setup failed with exit code: {:?}", s.code());
            Err(CliError::expected(
                "locald privileged setup did not complete",
            ))
        }
        Err(e) => {
            eprintln!("Failed to run setup: {}", e);
            Err(CliError::expected(
                "locald privileged setup did not complete",
            ))
        }
    }
}

/// Show error that locald cannot run inside containers.
#[cfg(target_os = "linux")]
fn show_container_unsupported_error() -> CliError {
    eprintln!();
    eprintln!(
        "{} locald does not support running inside containers.",
        style::CROSS
    );
    eprintln!();
    eprintln!("Please run locald on the host OS.");
    eprintln!();
    eprintln!(
        "If you need the CLI inside a container, expose the host binary into the container using your tooling."
    );
    eprintln!();
    CliError::expected("locald must run on the host OS")
}

pub fn verify_shim() {
    #[cfg(target_os = "macos")]
    let result = {
        // When the daemon is already alive it has passed full preflight via
        // `run_with_preflight`. Skip only the `/usr/bin/security`-spawning
        // `macos.ca.trust` probe on steady-state CLI invocations while still
        // running all local companion-binary, LaunchAgent, CA-material, and
        // XPC helper checks so upgraded or mismatched binaries fail closed.
        let daemon_running = !locald_core::storage::is_sandbox_active()
            && !crate::global_config::load().server.is_sandbox()
            && matches!(
                crate::client::probe(&IpcRequest::Ping),
                Ok(IpcResponse::Pong)
            );
        check_macos_installation(daemon_running)
    };

    #[cfg(not(target_os = "macos"))]
    let result = check_installation();

    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
fn check_macos_installation(daemon_running: bool) -> CliResult<()> {
    // Skip setup verification in sandbox mode (used for testing)
    if locald_core::storage::is_sandbox_active() {
        return Ok(());
    }

    // Skip readiness check in sandbox mode.
    let config = crate::global_config::load();
    if config.server.is_sandbox() {
        return Ok(());
    }

    let report = match crate::macos::collect_preflight_report(daemon_running) {
        Ok(report) => report,
        Err(e) => {
            eprintln!(
                "{} Failed to inspect the locald installation: {}",
                style::CROSS,
                e
            );
            return Err(CliError::expected("locald installation is not ready"));
        }
    };
    if !report.has_critical_failures() {
        return Ok(());
    }

    let failed = report
        .problems
        .iter()
        .filter(|problem| {
            problem.status == locald_utils::privileged::Status::Fail
                && problem.severity == locald_utils::privileged::Severity::Critical
        })
        .map(|problem| problem.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!(
        "{} locald's privileged installation is not ready ({failed}). Run `sudo locald admin setup`.",
        style::CROSS
    );
    Err(CliError::expected("locald installation is not ready"))
}

/// The server uses the fallible check so startup errors unwind lifecycle
/// control and produce a returned-error timing before the CLI exits.
pub fn check_installation() -> CliResult<()> {
    #[cfg(target_os = "macos")]
    {
        check_macos_installation(false)
    }

    #[cfg(target_os = "linux")]
    {
        // Skip shim verification in sandbox mode (used for testing)
        if locald_core::storage::is_sandbox_active() {
            return Ok(());
        }

        // Skip shim verification when explicitly disabled (for testing)
        if std::env::var("LOCALD_SKIP_SHIM_CHECK").is_ok() {
            return Ok(());
        }

        // Only check if we are NOT already running under the shim
        if std::env::var("LOCALD_SHIM_ACTIVE").is_err() {
            if is_probably_container() {
                return Err(show_container_unsupported_error());
            }

            // Non-container path: check for setuid shim
            match locald_utils::shim::find_privileged() {
                Ok(Some(shim_path)) => {
                    // Shim exists, verify integrity
                    const SHIM_BYTES: &[u8] = include_bytes!(env!("LOCALD_EMBEDDED_SHIM_PATH"));
                    match locald_utils::shim::verify_integrity(&shim_path, SHIM_BYTES) {
                        Ok(true) => {
                            // Shim is up to date
                        }
                        Ok(false) => {
                            eprintln!("{} locald-shim is outdated or modified.", style::CROSS);

                            if try_auto_fix_shim() {
                                return Ok(());
                            }

                            eprintln!(
                                "Run: `{}`",
                                crate::hints::admin_setup_command_for_current_exe()
                            );
                            return Err(CliError::expected("locald installation is not ready"));
                        }
                        Err(e) => {
                            eprintln!("{} Failed to verify locald-shim: {}", style::CROSS, e);
                            return Err(CliError::expected("locald installation is not ready"));
                        }
                    }
                }
                Ok(None) => {
                    // No privileged shim found on non-container host.
                    // This is first run. Offer interactive setup if in a TTY.
                    if !offer_first_run_setup()? {
                        return Err(CliError::expected(
                            "privileged setup is required before locald can start",
                        ));
                    }
                }
                Err(e) => {
                    eprintln!("{} Failed to check for locald-shim: {}", style::CROSS, e);
                    return Err(CliError::expected("locald installation is not ready"));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    #[test]
    fn daemon_startup_message_is_machine_output_safe() {
        let mut standard_stderr = Vec::new();
        write_daemon_starting(&mut standard_stderr, false).expect("write standard startup message");
        assert_eq!(
            String::from_utf8(standard_stderr).expect("startup message is UTF-8"),
            "Starting locald server...\n"
        );

        let mut sandbox_stderr = Vec::new();
        write_daemon_starting(&mut sandbox_stderr, true).expect("write sandbox startup message");
        assert!(sandbox_stderr.is_empty());
    }

    // The following tests document the container detection behavior for locald.

    /// Documents the container detection heuristics.
    /// This test validates the logic without actually checking filesystem markers.
    #[test]
    #[cfg(target_os = "linux")]
    fn container_detection_heuristics_are_documented() {
        // The function checks these signals in order:
        // 1. $container env var (set by container runtimes)
        // 2. Runtime-specific env vars used by some container runtimes
        // 3. /run/.containerenv (common container marker file)
        // 4. /.dockerenv (common container marker file)

        // We can't easily test filesystem markers in unit tests, but we can
        // verify the function exists and is callable.
        // The actual integration testing happens via locald-e2e.
        let _ = is_probably_container();
    }

    /// Container detection remains for friendly errors, but locald is host-only.
    #[test]
    #[cfg(target_os = "linux")]
    fn container_detection_still_exists_for_guidance() {
        let _ = is_probably_container();
    }
}
