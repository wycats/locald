use std::path::Path;

use anyhow::{Context, Result};
use locald_helper_protocol::HelperAuthority;
use locald_publisher_protocol::{INSTALLATION_RECORD_MAX_BYTES, InstallationRecord};

use super::fs::{
    atomic_install_agent_bundle_at, atomic_install_file_at, ensure_directory,
    remove_owner_regular_file_at,
};
use super::helper;
use super::launchctl;
use super::paths::{
    AGENT_LABEL, InstallationPaths, SetupOwner, console_user_uid, gui_domain, launch_agent_service,
};
use super::quiesce::{bootout_launch_agent, quiesce_runtime_transactionally, stop_user_daemon};
use super::report::{ReportCaller, collect_report_for};

pub(crate) const AGENT_BUNDLE_BYTES: &[u8] =
    include_bytes!(env!("LOCALD_EMBEDDED_AGENT_BUNDLE_PATH"));
pub(super) const HELPER_BYTES: &[u8] = include_bytes!(env!("LOCALD_EMBEDDED_HELPER_PATH"));

pub(super) trait RuntimeQuiescence {
    fn daemon_was_running(&self) -> bool;
}

impl RuntimeQuiescence for super::quiesce::DaemonQuiescence {
    fn daemon_was_running(&self) -> bool {
        self.daemon_was_running
    }
}

pub(super) trait SetupPlatform {
    fn install_system_trust(&self, certificate: &Path, owner: &SetupOwner) -> Result<()>;
    fn quiesce_runtime(
        &self,
        owner: &SetupOwner,
        launch_agent_plist: &Path,
    ) -> Result<Box<dyn RuntimeQuiescence>>;
    fn retire_native_host_entries(&self) -> Result<()>;
    fn start_launch_agent(&self, owner: &SetupOwner, plist: &Path) -> Result<()>;
    fn restart_user_daemon(&self, owner: &SetupOwner, daemon: &Path) -> Result<()>;
    fn install_helper(&self, bytes: &[u8], authority: &HelperAuthority) -> Result<()>;
    fn probe_helper(&self) -> Result<()>;
}

pub(super) struct SystemPlatform;

impl SetupPlatform for SystemPlatform {
    fn install_system_trust(&self, certificate: &Path, owner: &SetupOwner) -> Result<()> {
        locald_utils::macos_trust::ensure_system_trust(certificate, (owner.uid, owner.gid), || {
            eprintln!(
                "Repairing macOS system trust for locald HTTPS; authorization may be requested (120-second limit). Trust verification completes before setup changes the running services."
            );
        })
    }

    fn quiesce_runtime(
        &self,
        owner: &SetupOwner,
        launch_agent_plist: &Path,
    ) -> Result<Box<dyn RuntimeQuiescence>> {
        let runtime_quiescence = quiesce_runtime_transactionally(
            || bootout_launch_agent(owner),
            || stop_user_daemon(owner),
            || self.start_launch_agent(owner, launch_agent_plist),
        )?;
        Ok(Box::new(runtime_quiescence))
    }

    fn retire_native_host_entries(&self) -> Result<()> {
        retire_native_host_entries_at(Path::new("/etc/hosts"))
    }

    fn start_launch_agent(&self, owner: &SetupOwner, plist: &Path) -> Result<()> {
        let service = launch_agent_service(owner.uid);
        launchctl::enable(&service, "menu bar agent")?;
        let domain = gui_domain(owner.uid);
        launchctl::bootstrap(&domain, plist, "menu bar agent")
    }

    fn restart_user_daemon(&self, owner: &SetupOwner, daemon: &Path) -> Result<()> {
        restart_daemon_as_owner(owner, daemon)
    }

    fn install_helper(&self, bytes: &[u8], authority: &HelperAuthority) -> Result<()> {
        helper::install(bytes, authority)
    }

    fn probe_helper(&self) -> Result<()> {
        helper::probe()
    }
}

pub(super) fn retire_native_host_entries_at(path: &Path) -> Result<()> {
    let current = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let Some(retained) = retained_macos_host_set(&current)? else {
        return Ok(());
    };
    locald_hosts::replace_hosts_file_if_unchanged(path, &current, &retained)
        .with_context(|| format!("could not atomically synchronize {}", path.display()))
}

fn retained_macos_host_set(current: &str) -> Result<Option<locald_hosts::HostSet>> {
    let managed = locald_hosts::managed_host_set(current)
        .context("could not parse locald's managed hosts-file section")?;
    let mut removed = false;
    let mut retained = Vec::new();
    for domain in managed.iter() {
        // The hosts file alone cannot distinguish a historical platform alias
        // such as `docs.local` from an active service claim with the same
        // spelling. Setup therefore removes only names macOS resolves natively.
        // The daemon's next complete-set publication retires stale `.local`
        // platform aliases while preserving service-owned claims.
        if domain == "localhost" || domain.ends_with(".localhost") {
            removed = true;
        } else {
            retained.push(domain.to_owned());
        }
    }
    if !removed {
        return Ok(None);
    }
    locald_hosts::HostSet::try_from_strings(retained)
        .map(Some)
        .context("retained hosts-file domains became invalid")
}

/// Resolve and cross-check the non-root console user that owns this setup.
pub(super) fn resolve_setup_owner() -> Result<SetupOwner> {
    let uid = parse_sudo_id("SUDO_UID")?;
    let gid = parse_sudo_id("SUDO_GID")?;
    let name = std::env::var("SUDO_USER").context(
        "SUDO_USER is missing; run `sudo locald admin setup` from the active user's session",
    )?;
    if uid == 0 || gid == 0 || name == "root" {
        anyhow::bail!(
            "direct root setup has no non-root owner; run `sudo locald admin setup` from the active user's session"
        );
    }

    let by_name = nix::unistd::User::from_name(&name)
        .context("could not resolve SUDO_USER")?
        .with_context(|| format!("SUDO_USER {name:?} does not name an account"))?;
    let by_uid = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .context("could not resolve SUDO_UID")?
        .with_context(|| format!("SUDO_UID {uid} does not name an account"))?;
    let console_uid = console_user_uid()?;
    validate_setup_owner_identity(
        uid,
        gid,
        &name,
        by_name.uid.as_raw(),
        by_name.gid.as_raw(),
        &by_uid.name,
        by_uid.gid.as_raw(),
        console_uid,
    )?;
    Ok(SetupOwner {
        uid,
        gid,
        home: by_name.dir,
    })
}

#[allow(clippy::similar_names, clippy::too_many_arguments)]
pub(super) fn validate_setup_owner_identity(
    uid: u32,
    gid: u32,
    name: &str,
    name_uid: u32,
    name_gid: u32,
    uid_name: &str,
    uid_gid: u32,
    console_uid: u32,
) -> Result<()> {
    if name_uid != uid || name_gid != gid || uid_name != name || uid_gid != gid {
        anyhow::bail!(
            "SUDO_USER, SUDO_UID, and SUDO_GID do not describe the same account; run setup from a coherent sudo session"
        );
    }
    if console_uid != uid {
        anyhow::bail!(
            "setup owner UID {uid} does not own /dev/console (owner UID {console_uid}); run setup from the intended user's active console session"
        );
    }
    Ok(())
}

fn parse_sudo_id(name: &str) -> Result<u32> {
    std::env::var(name)
        .with_context(|| {
            format!(
                "{name} is missing; run `sudo locald admin setup` from the active user's session"
            )
        })?
        .parse()
        .with_context(|| format!("{name} is not a valid numeric ID"))
}

/// Run the complete idempotent macOS repair transaction.
pub fn run_setup() -> Result<()> {
    if !nix::unistd::geteuid().is_root() {
        use std::os::unix::process::CommandExt;
        let executable = std::env::current_exe().context("could not resolve locald executable")?;
        let error = std::process::Command::new("/usr/bin/sudo")
            .arg("--")
            .arg(executable)
            .args(["admin", "setup"])
            .exec();
        anyhow::bail!("failed to exec sudo for admin setup: {error}");
    }

    let owner = resolve_setup_owner()?;
    let daemon = std::env::current_exe()
        .context("could not resolve locald executable")?
        .canonicalize()
        .context("could not canonicalize locald executable")?;
    let paths = InstallationPaths::for_owner(&owner, daemon);
    let authority = helper::authority_for_current_executable(owner.uid)?;

    cliclack::intro("locald admin setup (macOS)")?;
    run_setup_with(
        &owner,
        &paths,
        AGENT_BUNDLE_BYTES,
        HELPER_BYTES,
        &authority,
        &SystemPlatform,
    )?;

    let report = collect_report_for(ReportCaller::SetupRoot, false)?;
    if report.has_critical_failures() {
        anyhow::bail!(
            "macOS setup completed its repair transaction, but readiness checks still fail; run `locald doctor --json` for details"
        );
    }
    cliclack::outro("Setup complete")?;
    println!(
        "Next: try a web command with `locald try`, or run `locald up` in a configured project."
    );
    Ok(())
}

pub(super) fn run_setup_with(
    owner: &SetupOwner,
    paths: &InstallationPaths,
    agent_bundle_bytes: &[u8],
    helper_bytes: &[u8],
    authority: &HelperAuthority,
    platform: &impl SetupPlatform,
) -> Result<()> {
    install_publisher_record(owner, &paths.publisher_installation)
        .context("could not publish the locald installation record")?;

    let ca = locald_utils::cert::repair_root_ca_in_dir(&paths.certs, owner.uid, owner.gid)
        .context("could not establish valid Root CA material")?;
    platform
        .install_system_trust(&ca.paths.cert_path, owner)
        .context("could not install Root CA into system trust")?;
    platform
        .retire_native_host_entries()
        .context("could not remove redundant .localhost hosts-file entries")?;

    let agent_directory = ensure_directory(
        paths
            .agent_bundle
            .parent()
            .context("agent bundle path has no parent")?,
        owner.uid,
        owner.gid,
        0o700,
    )
    .context("could not repair the locald application-support directory")?;
    atomic_install_agent_bundle_at(
        &agent_directory,
        &paths.agent_bundle,
        agent_bundle_bytes,
        owner.uid,
        owner.gid,
    )
    .context("could not install the embedded menu bar agent bundle")?;
    remove_owner_regular_file_at(
        &agent_directory,
        &paths.legacy_agent_binary,
        owner.uid,
        "legacy menu bar agent",
    )
    .context("could not remove the legacy standalone menu bar agent")?;
    let launch_agent_directory = ensure_directory(
        paths
            .launch_agent
            .parent()
            .context("LaunchAgent path has no parent")?,
        owner.uid,
        owner.gid,
        0o755,
    )
    .context("could not repair the user's LaunchAgents directory")?;
    let plist = render_launch_agent_plist(&paths.agent_executable, &paths.daemon);
    atomic_install_file_at(
        &launch_agent_directory,
        &paths.launch_agent,
        plist.as_bytes(),
        0o644,
        owner.uid,
        owner.gid,
    )
    .context("could not install the locald LaunchAgent plist")?;

    let runtime_quiescence = platform
        .quiesce_runtime(owner, &paths.launch_agent)
        .context("could not quiesce the installed locald runtime for repair")?;
    let daemon_was_running = runtime_quiescence.daemon_was_running();
    let helper_result = (|| {
        platform
            .install_helper(helper_bytes, authority)
            .map_err(|error| {
                anyhow::anyhow!("could not install the privileged helper transaction: {error:#}")
            })?;
        platform
            .probe_helper()
            .context("privileged helper postflight probe failed")
    })();
    drop(runtime_quiescence);
    let launch_agent_result = platform
        .start_launch_agent(owner, &paths.launch_agent)
        .context("could not start the locald menu bar agent");

    match (helper_result, launch_agent_result) {
        (Ok(()), Ok(())) => {
            if daemon_was_running {
                platform
                    .restart_user_daemon(owner, &paths.daemon)
                    .context("could not restart the locald daemon after setup")?;
            }
            Ok(())
        }
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(repair_error), Err(restart_error)) => Err(repair_error.context(format!(
            "the helper repair failed and the locald LaunchAgent could not be restored: {restart_error:#}"
        ))),
    }
}

fn restart_daemon_as_owner(owner: &SetupOwner, daemon: &Path) -> Result<()> {
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(owner.uid))
        .context("could not resolve setup owner account for daemon restart")?
        .with_context(|| format!("setup owner UID {} does not name an account", owner.uid))?;
    let output = std::process::Command::new("/bin/launchctl")
        .args([
            "asuser",
            &owner.uid.to_string(),
            "/usr/bin/sudo",
            "-u",
            &user.name,
            "-H",
            "--",
        ])
        .arg(daemon)
        .args(["server", "restart"])
        .env("HOME", &owner.home)
        .output()
        .context("failed to invoke locald server restart as console user")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            anyhow::bail!("locald server restart exited with status {}", output.status);
        }
        anyhow::bail!("locald server restart failed: {detail}");
    }
    Ok(())
}

pub(super) fn install_publisher_record(owner: &SetupOwner, path: &Path) -> Result<()> {
    let record = InstallationRecord::v1().context("publisher installation policy is invalid")?;
    let bytes = serde_json::to_vec(&record)
        .context("could not encode the publisher installation record")?;
    anyhow::ensure!(
        bytes.len() <= INSTALLATION_RECORD_MAX_BYTES,
        "publisher installation record exceeds its protocol size bound"
    );
    let directory = ensure_directory(
        path.parent()
            .context("publisher installation record has no parent")?,
        owner.uid,
        owner.gid,
        0o700,
    )
    .context("could not secure the publisher installation directory")?;
    atomic_install_file_at(&directory, path, &bytes, 0o600, owner.uid, owner.gid)
        .context("could not atomically install the publisher installation record")
}

pub fn render_launch_agent_plist(agent: &Path, daemon: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>LOCALD_DAEMON_PATH</key>
        <string>{}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
</dict>
</plist>"#,
        escape_xml(&agent.display().to_string()),
        escape_xml(&daemon.display().to_string())
    )
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
