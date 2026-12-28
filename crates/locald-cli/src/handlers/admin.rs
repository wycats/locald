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
fn resolve_sudo_binary() -> std::path::PathBuf {
    for candidate in [
        "/usr/bin/sudo",
        "/run/wrappers/bin/sudo",
        "/usr/local/bin/sudo",
        "/bin/sudo",
    ] {
        let path = std::path::Path::new(candidate);
        if path.is_file() {
            return path.to_path_buf();
        }
    }
    std::path::PathBuf::from("sudo")
}

#[cfg(unix)]
pub(super) fn exec_current_exe_as_root(
    args: &[std::ffi::OsString],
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

    let err = Command::new(resolve_sudo_binary())
        .arg("--")
        .arg(&exe_path)
        .args(args)
        .exec();
    CliError::message(format!("{error_context}: {err}"))
}

#[cfg(unix)]
fn ensure_root_or_reexec(subcommand_label: &str, explicit_args: Option<&[&str]>) -> CliResult<()> {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }

    if !std::io::stdin().is_terminal() {
        return Err(CliError::message(format!(
            "This command requires root privileges. Re-run with `sudo locald {subcommand_label}`."
        )));
    }

    let args: Vec<std::ffi::OsString> = explicit_args.map_or_else(
        || std::env::args_os().skip(1).collect(),
        |explicit| explicit.iter().map(std::ffi::OsString::from).collect(),
    );
    Err(exec_current_exe_as_root(
        &args,
        &format!("Failed to exec sudo for {subcommand_label}"),
    ))
}

#[cfg(target_os = "linux")]
pub fn run_admin_setup() -> CliResult<()> {
    ensure_root_or_reexec("admin setup", Some(&["admin", "setup"]))?;
    run_linux_setup()
}

fn handle_setup() -> CliResult<()> {
    // `admin setup` requires root for privileged operations.
    // On Linux: shim install, CA trust, port binding (and cgroups under experimental-containers).
    // On macOS: CA trust, privileged helper install.
    #[cfg(unix)]
    ensure_root_or_reexec("admin setup", None)?;

    #[cfg(target_os = "linux")]
    {
        run_linux_setup()?;
    }

    #[cfg(target_os = "macos")]
    {
        crate::macos::run_setup()?;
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
    use locald_utils::linux_trust::{self, NssSyncOutcome};

    const SHIM_BYTES: &[u8] = include_bytes!(env!("LOCALD_EMBEDDED_SHIM_PATH"));

    cliclack::intro("locald admin setup")?;

    let owner = linux_trust::resolve_sudo_owner()?;
    let exe_path = std::env::current_exe()?;
    let exe_dir = exe_path.parent().context("Failed to get exe directory")?;
    let shim_path = exe_dir.join("locald-shim");

    {
        let s = cliclack::spinner();
        s.start("Installing privileged helper...");
        locald_utils::shim::install(&shim_path, SHIM_BYTES)?;
        s.stop("Privileged helper installed");
    }

    // Fail-closed Root CA repair and system trust installation.
    let ca = {
        let s = cliclack::spinner();
        s.start("Repairing Root CA and configuring system HTTPS trust...");
        let result = (|| -> anyhow::Result<locald_utils::cert::EnsureRootCaResult> {
            let ca = locald_utils::cert::repair_root_ca_in_dir_under(
                &owner.home,
                std::path::Path::new(".locald/certs"),
                owner.uid,
                owner.gid,
            )?;
            linux_trust::install_system_trust(&ca.paths.cert_path)?;
            Ok(ca)
        })();

        match result {
            Ok(ca) => {
                s.stop("HTTPS Root CA and system trust configured");
                ca
            }
            Err(error) => {
                s.error("HTTPS trust setup failed");
                return Err(CliError::from(error));
            }
        }
    };

    // Best-effort per-user browser NSS trust synchronization (privilege-dropped).
    match linux_trust::sync_user_nss(&ca.paths.cert_path, &owner) {
        Ok(NssSyncOutcome::NoDatabases) => {}
        Ok(NssSyncOutcome::CertutilMissing { database_count }) => {
            println!(
                "{} Found {database_count} browser NSS database(s), but `certutil` is not installed. If Chromium or Firefox warns about HTTPS, install certutil ({}) and re-run `sudo locald admin setup`.",
                style::WARN,
                linux_trust::nss_install_hint()
            );
        }
        Ok(NssSyncOutcome::Synced { failed, .. }) if !failed.is_empty() => {
            for (db, reason) in failed {
                println!(
                    "{} Failed to sync browser NSS database {} ({reason}).",
                    style::WARN,
                    db.display()
                );
            }
        }
        Ok(NssSyncOutcome::Synced { .. }) => {}
        Err(error) => {
            println!("{} Skipped browser NSS trust sync: {error}", style::WARN);
        }
    }

    #[cfg(any(feature = "experimental-containers", feature = "experimental-cnb"))]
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
    ensure_root_or_reexec("admin teardown", None)?;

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

        let teardown = match crate::macos::begin_teardown_transaction() {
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
        match crate::macos::helper::remove() {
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
