use std::io::IsTerminal;

use locald_core::IpcRequest;

use crate::cli::AdminCommands;
use crate::error::{CliError, CliResult};
use crate::{client, style};

pub(super) fn handle_admin(command: &AdminCommands) -> CliResult<()> {
    match command {
        AdminCommands::Setup => handle_setup(),
        AdminCommands::Teardown => handle_teardown(),
        AdminCommands::SyncHosts => handle_sync_hosts(),
    }
}

#[cfg(unix)]
pub(super) fn exec_current_exe_as_root(
    args: &[std::ffi::OsString],
    prefer_polkit: bool,
    error_context: &str,
) -> CliError {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let exe_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            return CliError::message(format!(
                "Failed to resolve current executable path: {error}"
            ));
        }
    };

    // On Linux, prefer pkexec when polkit is available (GUI auth dialog).
    #[cfg(target_os = "linux")]
    if prefer_polkit && locald_utils::shim::is_polkit_available() {
        eprintln!(
            "{} Using polkit for privilege escalation (GUI auth dialog)...",
            style::INFO
        );
        let err = Command::new("pkexec").arg(&exe_path).args(args).exec();
        eprintln!(
            "{} pkexec failed ({err}), falling back to sudo...",
            style::WARN
        );
    }
    #[cfg(not(target_os = "linux"))]
    let _ = prefer_polkit;

    // Fall back to sudo (works on both Linux and macOS).
    let err = Command::new("sudo")
        .arg("--")
        .arg(&exe_path)
        .args(args)
        .exec();
    CliError::message(format!("{error_context}: {err}"))
}

#[cfg(unix)]
fn ensure_root_or_reexec(subcommand_label: &str, prefer_polkit: bool) -> CliResult<()> {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }

    if !std::io::stdin().is_terminal() {
        return Err(CliError::message(format!(
            "This command requires root privileges. Re-run with `sudo locald {subcommand_label}`."
        )));
    }

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    Err(exec_current_exe_as_root(
        &args,
        prefer_polkit,
        &format!("Failed to exec sudo for {subcommand_label}"),
    ))
}

fn handle_setup() -> CliResult<()> {
    // `admin setup` requires root for privileged operations.
    // On Linux: shim install, cgroup setup, port binding.
    // On macOS: CA trust, privileged helper install.
    #[cfg(unix)]
    ensure_root_or_reexec("admin setup", true)?;

    #[cfg(target_os = "linux")]
    {
        run_linux_setup()?;
    }

    #[cfg(target_os = "macos")]
    {
        crate::macos_setup::run_setup()?;
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        return Err(CliError::message(
            "Admin setup is not supported on this platform.",
        ));
    }

    // Note: We don't setcap on locald anymore, because the shim handles it.
    // But if the user runs locald directly without shim, it won't have caps.
    // That's fine, the shim is the intended way for privileged ops.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_linux_setup() -> CliResult<()> {
    use anyhow::Context;

    const SHIM_BYTES: &[u8] = include_bytes!(env!("LOCALD_EMBEDDED_SHIM_PATH"));

    cliclack::intro("locald admin setup")?;

    let exe_path = std::env::current_exe()?;
    let exe_dir = exe_path.parent().context("Failed to get exe directory")?;
    let shim_path = exe_dir.join("locald-shim");

    {
        let s = cliclack::spinner();
        s.start("Installing privileged helper...");
        locald_utils::shim::install(&shim_path, SHIM_BYTES)?;
        s.stop("Privileged helper installed");
    }

    // Install polkit policy for GUI privilege escalation (optional).
    // This enables `pkexec locald admin setup` to show a graphical auth dialog.
    // Note: We delegate to the shim binary so the write runs in a known-privileged context.
    {
        let s = cliclack::spinner();
        s.start("Installing polkit policy (optional)...");

        if locald_utils::shim::is_polkit_available() {
            let output = std::process::Command::new(&shim_path)
                .arg("admin")
                .arg("install-polkit")
                .output()
                .context("Failed to run locald-shim admin install-polkit")?;

            if output.status.success() {
                s.stop("Polkit policy installed");
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                s.stop(format!("Polkit policy not installed: {}", stderr.trim()));
            }
        } else {
            s.stop("Polkit not available (skipped)");
        }
    }

    // Best-effort: configure HTTPS Root CA + system trust during admin setup.
    // This avoids requiring a separate step on fresh machines.
    let mut trust_installed = false;
    {
        let s = cliclack::spinner();
        s.start("Configuring HTTPS trust (optional)...");
        match crate::trust::install_root_ca_into_trust_store() {
            Ok(()) => {
                trust_installed = true;
                s.stop("HTTPS trust configured");
            }
            Err(_e) => {
                s.stop("HTTPS trust not configured");
            }
        }
    }

    if !trust_installed {
        println!(
            "{} HTTPS trust was not installed (optional). If your browser warns, re-run `locald admin setup`.",
            style::WARN
        );
    }

    {
        let s = cliclack::spinner();
        s.start("Configuring cgroup root...");
        let output = std::process::Command::new(&shim_path)
            .arg("admin")
            .arg("cgroup")
            .arg("setup")
            .output()
            .context("Failed to run locald-shim admin cgroup setup")?;

        if !output.status.success() {
            s.error("Cgroup setup failed");

            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.trim().is_empty() {
                eprintln!("{stderr}");
            }

            let mut remediation = String::new();
            let stderr_lc = stderr.to_lowercase();
            if stderr_lc.contains("permission denied") && stderr_lc.contains("/sys/fs/cgroup") {
                remediation.push_str("\n\nThis looks like a containerized environment where cgroup v2 is mounted read-only. `locald admin setup` must be run on the host OS.");
            }

            return Err(CliError::message(format!(
                "locald-shim admin cgroup setup failed with status: {}{remediation}",
                output.status
            )));
        }
        s.stop("Cgroup root configured");
    }

    {
        use locald_utils::privileged::{AcquireConfig, Severity, Status};

        let s = cliclack::spinner();
        s.start("Verifying host readiness...");

        let expected_version = option_env!("LOCALD_EXPECTED_SHIM_VERSION");
        let report = locald_utils::privileged::collect_report(AcquireConfig {
            verbose: false,
            expected_shim_version: expected_version,
            expected_shim_bytes: Some(SHIM_BYTES),
        })?;

        if report.has_critical_failures() {
            s.error("Host is not ready");
            println!(
                "{} Admin setup completed, but the host is still not ready.",
                style::CROSS
            );

            for p in report
                .problems
                .iter()
                .filter(|p| p.severity == Severity::Critical && p.status == Status::Fail)
            {
                println!("- {}", p.summary);
                if !p.remediation.is_empty() {
                    println!("  Fix:");
                    for cmd in &p.remediation {
                        println!("    - {}", cmd);
                    }
                }
            }

            println!("Run `locald doctor --verbose` for details.");
            return Err(CliError::message("Host not ready"));
        }

        s.stop("Host readiness verified");
    }

    cliclack::outro("Setup complete")?;
    println!(
        "Next: try a web command with `locald try`, or run `locald up` in a configured project."
    );
    Ok(())
}

fn handle_teardown() -> CliResult<()> {
    #[cfg(unix)]
    ensure_root_or_reexec("admin teardown", false)?;

    #[cfg(target_os = "macos")]
    {
        run_macos_teardown()?;
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err(CliError::message(
            "Admin teardown is only supported on macOS. On Linux, use your package manager.",
        ))
    }
}

#[cfg(target_os = "macos")]
fn run_macos_teardown() -> CliResult<()> {
    cliclack::intro("locald admin teardown (macOS)")?;

    {
        let s = cliclack::spinner();
        s.start("Removing menu bar agent...");

        let teardown = match crate::macos_setup::begin_teardown_transaction() {
            Ok(teardown) => teardown,
            Err(error) => {
                s.error(format!("locald runtime quiescence failed: {error}"));
                return Err(CliError::message(format!(
                    "Failed to quiesce locald before teardown: {error}"
                )));
            }
        };
        if let Err(error) = teardown.remove_agent_binary() {
            s.error(format!("Menu bar agent binary removal failed: {error}"));
            return Err(CliError::message(format!(
                "Failed to remove menu bar agent binary: {error}"
            )));
        }
        s.stop("Menu bar agent removed (if installed)");
        println!(
            "{} LaunchAgent com.locald.agent removed (if present).",
            style::CHECK
        );

        // Remove privileged helper while daemon restart is
        // still fenced by the teardown transaction.
        let s = cliclack::spinner();
        s.start("Removing privileged helper...");
        match crate::macos_helper::remove() {
            Ok(()) => s.stop("Privileged helper removed"),
            Err(error) => {
                s.error(format!("Privileged helper removal failed: {error}"));
                return Err(CliError::message(format!(
                    "Failed to remove privileged helper: {error}"
                )));
            }
        }

        // This record is the authoritative
        // installed-vs-absent discovery signal. Remove it
        // only after every other teardown step succeeds,
        // while the daemon restart fence is still held.
        let s = cliclack::spinner();
        s.start("Removing publisher installation record...");
        match teardown.remove_publisher_record() {
            Ok(()) => s.stop("Publisher installation record removed"),
            Err(error) => {
                s.error(format!(
                    "Publisher installation record removal failed: {error}"
                ));
                return Err(CliError::message(format!(
                    "Failed to remove publisher installation record: {error}"
                )));
            }
        }
    }

    cliclack::outro("Teardown complete")?;
    Ok(())
}

fn handle_sync_hosts() -> CliResult<()> {
    #[cfg(target_os = "macos")]
    {
        require_root_for_hosts_sync(nix::unistd::geteuid().is_root())?;
        let sudo_uid = std::env::var("SUDO_UID").ok();
        let daemon_uid = invoking_user_uid(sudo_uid.as_deref())?;
        let response = client::send_request_from_uid(&IpcRequest::SyncHosts, daemon_uid)?;
        client::expect_ok_response(response, CliError::message)?;
        println!("Hosts file updated.");
    }

    #[cfg(not(target_os = "macos"))]
    {
        client::send_ok(&IpcRequest::SyncHosts, None)?;
        println!("Hosts file updated.");
    }

    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn require_root_for_hosts_sync(is_root: bool) -> CliResult<()> {
    if is_root {
        Ok(())
    } else {
        Err(CliError::message(
            "This command requires root privileges. Run `sudo locald admin sync-hosts`.",
        ))
    }
}

#[cfg(target_os = "macos")]
pub(super) fn invoking_user_uid(sudo_uid: Option<&str>) -> CliResult<u32> {
    let uid = sudo_uid
        .ok_or_else(|| {
            CliError::message(
                "Could not identify the invoking user. Run the requested `sudo locald admin ...` command from your user session.",
            )
        })?
        .parse::<u32>()
        .map_err(|_| CliError::message("SUDO_UID is not a valid user ID."))?;
    if uid == 0 {
        return Err(CliError::message(
            "Privileged locald administration requires a non-root invoking user.",
        ));
    }
    Ok(uid)
}
