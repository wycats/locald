//! Self-upgrade functionality for locald.
//!
//! Downloads and installs updates from GitHub Releases.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

const REPO: &str = "wycats/locald";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const AGENT_EXIT_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const AGENT_KILL_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const AGENT_POLL_INTERVAL: Duration = Duration::from_millis(100);
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const ADMIN_SETUP_TIMEOUT: Duration = Duration::from_mins(2);
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const VERIFY_READY_TIMEOUT: Duration = Duration::from_mins(1);
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const VERIFY_READY_POLL_INTERVAL: Duration = Duration::from_millis(500);
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// GitHub Release metadata.
#[derive(Debug, Clone, serde::Deserialize)]
struct Release {
    tag_name: String,
}

trait ReleaseSource {
    fn fetch_latest_release(&self) -> Result<Release>;
    fn fetch_release_by_tag(&self, tag: &str) -> Result<Release>;
    fn download_file(&self, url: &str, path: &Path) -> Result<()>;
}

struct GithubReleaseSource;

impl ReleaseSource for GithubReleaseSource {
    fn fetch_latest_release(&self) -> Result<Release> {
        let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
        let client = reqwest::blocking::Client::new();
        let response = client
            .get(&url)
            .header("User-Agent", "locald-selfupgrade")
            .send()
            .context("Failed to fetch release info")?;

        if !response.status().is_success() {
            anyhow::bail!("Failed to fetch release: HTTP {}", response.status());
        }

        response.json().context("Failed to parse release info")
    }

    fn fetch_release_by_tag(&self, tag: &str) -> Result<Release> {
        let url = format!("https://api.github.com/repos/{REPO}/releases/tags/{tag}");
        let client = reqwest::blocking::Client::new();
        let response = client
            .get(&url)
            .header("User-Agent", "locald-selfupgrade")
            .send()
            .context("Failed to fetch release info")?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            anyhow::bail!("Version {tag} not found in releases");
        }

        if !response.status().is_success() {
            anyhow::bail!("Failed to fetch release {tag}: HTTP {}", response.status());
        }

        response.json().context("Failed to parse release info")
    }

    fn download_file(&self, url: &str, path: &Path) -> Result<()> {
        let client = reqwest::blocking::Client::new();
        let response = client
            .get(url)
            .header("User-Agent", "locald-selfupgrade")
            .send()
            .context("Failed to download file")?;

        if !response.status().is_success() {
            anyhow::bail!("Download failed: HTTP {}", response.status());
        }

        let bytes = response.bytes()?;
        std::fs::write(path, bytes)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
struct UpgradePreflight {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    uid: u32,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    home: PathBuf,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    was_running: bool,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    had_setup: bool,
}

trait UpgradePlatform {
    fn artifact_name(&self, arch: &str) -> Result<String>;
    fn verify_extracted_binary(&self, new_exe: &Path) -> Result<()>;
    fn preflight(&self, current_exe: &Path, work_dir: &Path) -> Result<UpgradePreflight>;
    fn quiesce_runtime(&self, preflight: &UpgradePreflight) -> Result<()>;
    fn activate_installed(
        &self,
        installed_exe: &Path,
        backup_exe: &Path,
        preflight: &UpgradePreflight,
    ) -> Result<()>;
    fn verify_ready(
        &self,
        installed_exe: &Path,
        expected_version: &str,
        preflight: &UpgradePreflight,
    ) -> Result<()>;
    fn rollback(
        &self,
        installed_exe: &Path,
        backup_exe: &Path,
        preflight: &UpgradePreflight,
    ) -> Result<()>;
    fn post_upgrade_note(&self);
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
struct LinuxUpgradePlatform;

impl UpgradePlatform for LinuxUpgradePlatform {
    fn artifact_name(&self, arch: &str) -> Result<String> {
        Ok(format!("locald-linux-{arch}"))
    }

    fn verify_extracted_binary(&self, new_exe: &Path) -> Result<()> {
        let meta = std::fs::symlink_metadata(new_exe).with_context(|| {
            format!(
                "Failed to inspect extracted binary at {}",
                new_exe.display()
            )
        })?;
        anyhow::ensure!(
            meta.file_type().is_file(),
            "Extracted 'locald' is not a regular file: {}",
            new_exe.display()
        );
        Ok(())
    }

    fn preflight(&self, _current_exe: &Path, _work_dir: &Path) -> Result<UpgradePreflight> {
        Ok(UpgradePreflight::default())
    }

    fn quiesce_runtime(&self, _preflight: &UpgradePreflight) -> Result<()> {
        if is_daemon_running()? {
            println!("Stopping daemon...");
            stop_daemon()?;
        }
        Ok(())
    }

    fn activate_installed(
        &self,
        _installed_exe: &Path,
        _backup_exe: &Path,
        _preflight: &UpgradePreflight,
    ) -> Result<()> {
        Ok(())
    }

    fn verify_ready(
        &self,
        _installed_exe: &Path,
        _expected_version: &str,
        _preflight: &UpgradePreflight,
    ) -> Result<()> {
        Ok(())
    }

    fn rollback(
        &self,
        installed_exe: &Path,
        backup_exe: &Path,
        _preflight: &UpgradePreflight,
    ) -> Result<()> {
        restore_backup_atomically(backup_exe, installed_exe)
    }

    fn post_upgrade_note(&self) {
        check_shim_version();
        println!("\nRun `locald up` to restart the daemon.");
    }
}

#[cfg(target_os = "macos")]
struct MacosUpgradePlatform;

#[cfg(target_os = "macos")]
impl UpgradePlatform for MacosUpgradePlatform {
    fn artifact_name(&self, arch: &str) -> Result<String> {
        Ok(format!("locald-macos-{arch}"))
    }

    fn verify_extracted_binary(&self, new_exe: &Path) -> Result<()> {
        let mut codesign = Command::new("/usr/bin/codesign");
        codesign
            .args(["--verify", "--deep", "--strict"])
            .arg(new_exe);
        let sign_output = run_command_output_with_timeout(
            &mut codesign,
            Duration::from_secs(30),
            "codesign --verify",
        )?;
        if !sign_output.status.success() {
            let stderr = String::from_utf8_lossy(&sign_output.stderr);
            anyhow::bail!(
                "Code signature verification failed for {}: {}",
                new_exe.display(),
                stderr.trim()
            );
        }

        let mut smoke = Command::new(new_exe);
        smoke.arg("--version");
        let version_output = run_command_output_with_timeout(
            &mut smoke,
            Duration::from_secs(15),
            "extracted binary --version smoke test",
        )?;
        if !version_output.status.success() {
            let stderr = String::from_utf8_lossy(&version_output.stderr);
            anyhow::bail!(
                "Extracted binary failed `--version` smoke test ({}): {}",
                version_output.status,
                stderr.trim()
            );
        }
        anyhow::ensure!(
            !String::from_utf8_lossy(&version_output.stdout)
                .trim()
                .is_empty(),
            "Extracted binary produced empty output for `--version`"
        );

        Ok(())
    }

    fn preflight(&self, _current_exe: &Path, _work_dir: &Path) -> Result<UpgradePreflight> {
        let uid = nix::unistd::geteuid().as_raw();
        let home = home::home_dir().context("Failed to determine user home directory")?;
        let was_running = is_daemon_running()?;
        let had_setup = crate::macos::paths::launch_agent_plist_path(&home).exists()
            || Path::new(locald_helper_protocol::HELPER_PATH).exists();

        println!("Checking administrator credentials before stopping running services...");
        let status = Command::new("/usr/bin/sudo")
            .arg("-v")
            .status()
            .context("Failed to invoke `/usr/bin/sudo -v`")?;
        anyhow::ensure!(
            status.success(),
            "Administrator authentication (`sudo -v`) failed ({status})"
        );

        Ok(UpgradePreflight {
            uid,
            home,
            was_running,
            had_setup,
        })
    }

    fn quiesce_runtime(&self, preflight: &UpgradePreflight) -> Result<()> {
        println!("Stopping locald agent and daemon...");
        quiesce_macos_runtime(preflight.uid, &preflight.home)
    }

    fn activate_installed(
        &self,
        installed_exe: &Path,
        _backup_exe: &Path,
        _preflight: &UpgradePreflight,
    ) -> Result<()> {
        println!("Updating macOS helper, agent bundle, and services...");
        let mut cmd = Command::new("/usr/bin/sudo");
        cmd.arg("--").arg(installed_exe).args(["admin", "setup"]);
        let status = run_command_with_timeout(
            &mut cmd,
            ADMIN_SETUP_TIMEOUT,
            "sudo locald admin setup",
            true,
        )?;
        anyhow::ensure!(
            status.success(),
            "`sudo {} admin setup` failed with status {status}",
            installed_exe.display()
        );
        Ok(())
    }

    fn verify_ready(
        &self,
        installed_exe: &Path,
        expected_version: &str,
        _preflight: &UpgradePreflight,
    ) -> Result<()> {
        println!("Verifying upgraded daemon and host health...");
        let deadline = Instant::now() + VERIFY_READY_TIMEOUT;
        loop {
            match check_macos_readiness(installed_exe, expected_version) {
                Ok(()) => return Ok(()),
                Err(reason) if Instant::now() >= deadline => {
                    anyhow::bail!(
                        "Upgraded daemon did not become healthy within {}s: {reason}",
                        VERIFY_READY_TIMEOUT.as_secs()
                    );
                }
                Err(_) => {}
            }
            std::thread::sleep(VERIFY_READY_POLL_INTERVAL);
        }
    }

    fn rollback(
        &self,
        installed_exe: &Path,
        backup_exe: &Path,
        preflight: &UpgradePreflight,
    ) -> Result<()> {
        quiesce_macos_runtime(preflight.uid, &preflight.home)
            .context("Failed to stop candidate runtime before rollback")?;
        restore_backup_atomically(backup_exe, installed_exe)
            .context("Failed to restore previous locald executable")?;

        if preflight.had_setup || preflight.was_running {
            let mut cmd = Command::new("/usr/bin/sudo");
            cmd.arg("--").arg(installed_exe).args(["admin", "setup"]);
            let status = run_command_with_timeout(
                &mut cmd,
                ADMIN_SETUP_TIMEOUT,
                "rollback sudo locald admin setup",
                true,
            )?;
            anyhow::ensure!(
                status.success(),
                "Rollback `sudo {} admin setup` failed with status {status}",
                installed_exe.display()
            );

            self.verify_ready(installed_exe, env!("LOCALD_BUILD_VERSION"), preflight)
                .context("Restored binary did not recover healthy daemon state")?;
        }

        Ok(())
    }

    fn post_upgrade_note(&self) {
        println!("\nlocald-agent.app, com.locald.helper, and the locald daemon are up to date.");
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn verify_daemon_identity_matches(
    identity: &locald_core::ipc::DaemonIdentity,
    installed_exe: &Path,
    expected_version: &str,
) -> Result<()> {
    anyhow::ensure!(
        paths_match_executable(&identity.executable, installed_exe),
        "daemon reported executable {} instead of {}",
        identity.executable.display(),
        installed_exe.display()
    );
    let reported_version = normalize_version(&identity.version);
    let target_version = normalize_version(expected_version);
    anyhow::ensure!(
        reported_version == target_version,
        "daemon reported version {} instead of {}",
        identity.version,
        target_version
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn check_macos_readiness(installed_exe: &Path, expected_version: &str) -> Result<()> {
    let response = crate::client::probe(&locald_core::IpcRequest::GetDaemonIdentity)
        .map_err(|err| anyhow::anyhow!("daemon IPC probe failed: {err}"))?;

    match response {
        locald_core::IpcResponse::DaemonIdentity(identity) => {
            verify_daemon_identity_matches(&identity, installed_exe, expected_version)?;
        }
        other => {
            anyhow::bail!("unexpected GetDaemonIdentity response: {other:?}");
        }
    }

    let mut doctor = Command::new(installed_exe);
    doctor.args(["doctor", "--json"]);
    let output =
        run_command_output_with_timeout(&mut doctor, Duration::from_secs(15), "locald doctor")?;

    if output.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "`locald doctor --json` exited with {} and produced no output: {}",
            output.status,
            stderr.trim()
        );
    }

    evaluate_doctor_json(&output.stdout)?;
    anyhow::ensure!(
        output.status.success(),
        "`locald doctor --json` exited with {}",
        output.status
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn quiesce_macos_runtime(uid: u32, home: &Path) -> Result<()> {
    let service = crate::macos::paths::launch_agent_service(uid);
    let mut bootout = Command::new("/bin/launchctl");
    bootout.args(["bootout", &service]);
    let output = run_command_output_with_timeout(
        &mut bootout,
        Duration::from_secs(15),
        "launchctl bootout",
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !crate::macos::launchctl::service_absent(output.status.code(), &stderr) {
            anyhow::bail!("launchctl bootout {service} failed: {}", stderr.trim());
        }
    }

    let bundle_agent = home
        .join("Library/Application Support/locald")
        .join(locald_utils::agent::AGENT_BUNDLE_NAME)
        .join(locald_utils::agent::AGENT_EXECUTABLE_REL_PATH);
    let legacy_agent = home
        .join("Library/Application Support/locald")
        .join(locald_utils::agent::AGENT_LEGACY_BINARY_NAME);
    let expected_paths = [bundle_agent.as_path(), legacy_agent.as_path()];

    ensure_agent_processes_exited(uid, &expected_paths)?;

    let data_dir = locald_core::storage::data_dir();
    if !locald_utils::daemon::stop(&data_dir, uid, DAEMON_STOP_TIMEOUT)?
        && crate::client::probe(&locald_core::IpcRequest::Ping).is_ok()
    {
        stop_daemon()?;
    }

    let deadline = Instant::now() + DAEMON_STOP_TIMEOUT;
    locald_utils::daemon::wait_for_release(&data_dir, uid, deadline)?;

    while crate::client::probe(&locald_core::IpcRequest::Ping).is_ok() {
        anyhow::ensure!(
            Instant::now() < deadline,
            "older locald daemon is still answering Ping after shutdown"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn ensure_agent_processes_exited(uid: u32, expected_paths: &[&Path]) -> Result<()> {
    let self_pid = std::process::id();
    let mut lingering = wait_for_agent_exit(uid, expected_paths, self_pid, AGENT_EXIT_TIMEOUT)?;
    if lingering.is_empty() {
        return Ok(());
    }

    signal_pids("-TERM", &lingering)?;
    lingering = wait_for_agent_exit(uid, expected_paths, self_pid, AGENT_EXIT_TIMEOUT)?;
    if lingering.is_empty() {
        return Ok(());
    }

    signal_pids("-KILL", &lingering)?;
    lingering = wait_for_agent_exit(uid, expected_paths, self_pid, AGENT_KILL_TIMEOUT)?;
    anyhow::ensure!(
        lingering.is_empty(),
        "locald-agent processes failed to exit after SIGKILL: {lingering:?}"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn wait_for_agent_exit(
    uid: u32,
    expected_paths: &[&Path],
    self_pid: u32,
    timeout: Duration,
) -> Result<Vec<u32>> {
    let deadline = Instant::now() + timeout;
    loop {
        let pids = find_matching_agent_pids(uid, expected_paths, self_pid)?;
        if pids.is_empty() || Instant::now() >= deadline {
            return Ok(pids);
        }
        std::thread::sleep(AGENT_POLL_INTERVAL);
    }
}

#[cfg(target_os = "macos")]
fn find_matching_agent_pids(uid: u32, expected_paths: &[&Path], self_pid: u32) -> Result<Vec<u32>> {
    let mut ps = Command::new("/bin/ps");
    ps.args(["-u", &uid.to_string(), "-o", "pid=,command="]);
    let output = run_command_output_with_timeout(&mut ps, Duration::from_secs(5), "ps")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "Failed to inspect user processes with `ps`: {}",
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_matching_agent_pids(&stdout, expected_paths, self_pid))
}

#[cfg(target_os = "macos")]
fn signal_pids(signal_flag: &str, pids: &[u32]) -> Result<()> {
    for pid in pids {
        let mut cmd = Command::new("/bin/kill");
        cmd.arg(signal_flag).arg(pid.to_string());
        let output = run_command_output_with_timeout(&mut cmd, Duration::from_secs(5), "kill")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.contains("No such process") {
                anyhow::bail!(
                    "Failed to send {signal_flag} to locald-agent PID {pid}: {}",
                    stderr.trim()
                );
            }
        }
    }
    Ok(())
}

/// Check for available updates.
pub fn check() -> Result<Option<String>> {
    let source = GithubReleaseSource;
    let release = source.fetch_latest_release()?;
    let latest = normalize_version(&release.tag_name);

    if is_newer(latest, CURRENT_VERSION)? {
        Ok(Some(latest.to_string()))
    } else {
        Ok(None)
    }
}

/// Perform self-upgrade.
pub fn upgrade(version: Option<&str>) -> Result<()> {
    let arch = detect_arch()?;
    let current_exe = std::env::current_exe().context("Failed to get current executable path")?;
    let source = GithubReleaseSource;

    #[cfg(target_os = "macos")]
    let platform = MacosUpgradePlatform;
    #[cfg(target_os = "linux")]
    let platform = LinuxUpgradePlatform;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    anyhow::bail!("Self-upgrade is only supported on Linux and macOS.");

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        upgrade_with(version, arch, &current_exe, &source, &platform)?;
        Ok(())
    }
}

fn upgrade_with(
    version: Option<&str>,
    arch: &str,
    current_exe: &Path,
    source: &dyn ReleaseSource,
    platform: &dyn UpgradePlatform,
) -> Result<String> {
    // 1. Determine target version
    let target_version = match version {
        Some(v) => {
            let normalized = normalize_version(v);
            let tag = format!("v{normalized}");
            let release = source.fetch_release_by_tag(&tag)?;
            normalize_version(&release.tag_name).to_string()
        }
        None => {
            let release = source.fetch_latest_release()?;
            normalize_version(&release.tag_name).to_string()
        }
    };

    println!("Upgrading to v{target_version}...");

    // 2. Determine platform artifact name
    let artifact_name = platform.artifact_name(arch)?;

    // 3. Download tarball and checksum
    let base_url = format!("https://github.com/{REPO}/releases/download/v{target_version}");
    let tarball_url = format!("{base_url}/{artifact_name}.tar.gz");
    let checksum_url = format!("{base_url}/{artifact_name}.tar.gz.sha256");

    let temp_dir = tempfile::tempdir().context("Failed to create temp directory")?;
    let tarball_path = temp_dir.path().join("locald.tar.gz");
    let checksum_path = temp_dir.path().join("locald.tar.gz.sha256");

    println!("Downloading...");
    source.download_file(&tarball_url, &tarball_path)?;
    source.download_file(&checksum_url, &checksum_path)?;

    // 4. Verify checksum
    println!("Verifying checksum...");
    verify_checksum(&tarball_path, &checksum_path)?;

    // 5. Extract
    println!("Extracting...");
    let extract_dir = temp_dir.path().join("extract");
    std::fs::create_dir_all(&extract_dir)?;
    extract_tarball(&tarball_path, &extract_dir)?;

    let new_exe = extract_dir.join("locald");
    let new_exe_meta = std::fs::symlink_metadata(&new_exe).with_context(|| {
        format!(
            "Downloaded archive does not contain expected 'locald' binary at {}",
            new_exe.display()
        )
    })?;
    anyhow::ensure!(
        new_exe_meta.file_type().is_file(),
        "Downloaded archive entry at {} is not a regular file",
        new_exe.display()
    );

    // 6. Verify extracted candidate before touching any live state
    platform.verify_extracted_binary(&new_exe)?;

    // 7. Preflight checks (including sudo auth on macOS) before interrupting running apps
    let preflight = platform.preflight(current_exe, temp_dir.path())?;

    // 8. Quiesce running runtime
    platform.quiesce_runtime(&preflight)?;

    // 9. Atomically replace current executable while retaining `.old` backup until verified
    println!("Installing to {}...", current_exe.display());
    let backup_exe = replace_binary_keeping_backup(&new_exe, current_exe)?;

    // 10. Activate and verify readiness; roll back on any failure
    let activation = platform
        .activate_installed(current_exe, &backup_exe, &preflight)
        .and_then(|()| platform.verify_ready(current_exe, &target_version, &preflight));

    if let Err(upgrade_err) = activation {
        eprintln!("Upgrade failed: {upgrade_err:#}");
        eprintln!("Rolling back to previous version...");
        if let Err(rollback_err) = platform.rollback(current_exe, &backup_exe, &preflight) {
            return Err(upgrade_err.context(format!(
                "Rollback also failed (backup preserved at {}): {rollback_err:#}",
                backup_exe.display()
            )));
        }
        let _ = std::fs::remove_file(&backup_exe);
        return Err(upgrade_err.context("Rolled back to previous locald version"));
    }

    let _ = std::fs::remove_file(&backup_exe);

    println!("\n✓ Successfully upgraded to v{target_version}");
    platform.post_upgrade_note();

    Ok(target_version)
}

fn verify_checksum(tarball: &Path, checksum_file: &Path) -> Result<()> {
    use sha2::{Digest, Sha256};

    let expected = std::fs::read_to_string(checksum_file)?;
    let expected = expected
        .split_whitespace()
        .next()
        .context("Invalid checksum file format")?;

    let data = std::fs::read(tarball)?;
    let mut hasher = Sha256::new();
    hasher.update(&data);
    let actual = format!("{:x}", hasher.finalize());

    if !actual.eq_ignore_ascii_case(expected) {
        anyhow::bail!("Checksum mismatch!\nExpected: {expected}\nActual:   {actual}");
    }

    Ok(())
}

fn extract_tarball(tarball: &Path, dest: &Path) -> Result<()> {
    use flate2::read::GzDecoder;
    use tar::{Archive, EntryType};

    let file = std::fs::File::open(tarball)?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);

    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        let path = entry.path()?.into_owned();

        if path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            anyhow::bail!(
                "Tarball contains an entry with an unsafe path component: {}",
                path.display()
            );
        }

        anyhow::ensure!(
            matches!(entry_type, EntryType::Regular | EntryType::Directory),
            "Tarball contains unsupported entry type ({entry_type:?}): {}",
            path.display()
        );

        entry.unpack_in(dest)?;
    }
    Ok(())
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .context("Executable path has no file name")?;
    let mut name = OsString::from(file_name);
    name.push(suffix);
    Ok(path.with_file_name(name))
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Failed to remove {}", path.display())),
    }
}

fn set_executable_mode(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn replace_binary_keeping_backup(src: &Path, dst: &Path) -> Result<PathBuf> {
    let backup = sibling_with_suffix(dst, ".old")?;
    let tmp = sibling_with_suffix(dst, ".new")?;

    remove_if_exists(&backup)?;
    remove_if_exists(&tmp)?;

    if dst.exists() {
        std::fs::copy(dst, &backup).context("Failed to backup current binary")?;
        set_executable_mode(&backup)?;
    }

    std::fs::copy(src, &tmp).context("Failed to write new binary to temporary location")?;
    if let Err(error) = set_executable_mode(&tmp).and_then(|()| {
        std::fs::rename(&tmp, dst).context("Failed to atomically replace current binary")
    }) {
        let _ = remove_if_exists(&tmp);
        return Err(error);
    }

    Ok(backup)
}

fn restore_backup_atomically(backup_exe: &Path, installed_exe: &Path) -> Result<()> {
    anyhow::ensure!(
        backup_exe.is_file(),
        "Backup executable is missing at {}",
        backup_exe.display()
    );
    let restore_tmp = sibling_with_suffix(installed_exe, ".restore")?;
    remove_if_exists(&restore_tmp)?;

    std::fs::copy(backup_exe, &restore_tmp).with_context(|| {
        format!(
            "Failed to copy backup {} to temporary restore path {}",
            backup_exe.display(),
            restore_tmp.display()
        )
    })?;
    if let Err(error) = set_executable_mode(&restore_tmp).and_then(|()| {
        std::fs::rename(&restore_tmp, installed_exe)
            .context("Failed to atomically restore backup executable")
    }) {
        let _ = remove_if_exists(&restore_tmp);
        return Err(error);
    }

    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    description: &str,
    inherit_stdio: bool,
) -> Result<ExitStatus> {
    if inherit_stdio {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn `{description}`"))?;
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("Failed to wait for `{description}`"))?
        {
            return Ok(status);
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(
                "Timed out after {}s waiting for `{description}`",
                timeout.as_secs()
            );
        }

        std::thread::sleep(COMMAND_POLL_INTERVAL);
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn run_command_output_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    description: &str,
) -> Result<Output> {
    use std::io::Read as _;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn `{description}`"))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("Failed to wait for `{description}`"))?
        {
            break status;
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            anyhow::bail!(
                "Timed out after {}s waiting for `{description}`",
                timeout.as_secs()
            );
        }

        std::thread::sleep(COMMAND_POLL_INTERVAL);
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_matching_agent_pids(ps_output: &str, expected_paths: &[&Path], self_pid: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in ps_output.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let Some((pid_str, command)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let command = command.trim_start();
        let matches = expected_paths.iter().any(|path| {
            let Some(path_str) = path.to_str() else {
                return false;
            };
            command == path_str
                || command
                    .strip_prefix(path_str)
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        });
        if matches {
            pids.push(pid);
        }
    }
    pids
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn evaluate_doctor_json(stdout: &[u8]) -> Result<()> {
    let report: locald_utils::privileged::DoctorReport =
        serde_json::from_slice(stdout).context("Failed to parse `locald doctor --json` output")?;

    if report.mode != locald_utils::privileged::CleanupMode::Enabled {
        anyhow::bail!(
            "`locald doctor --json` reported mode `{:?}` instead of `Enabled`",
            report.mode
        );
    }

    if report.has_critical_failures() {
        let failing: Vec<&str> = report
            .problems
            .iter()
            .filter(|problem| {
                problem.severity == locald_utils::privileged::Severity::Critical
                    && problem.status == locald_utils::privileged::Status::Fail
            })
            .map(|problem| problem.id.as_str())
            .collect();
        anyhow::bail!(
            "`locald doctor --json` reported critical failures: {}",
            failing.join(", ")
        );
    }

    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn paths_match_executable(reported: &Path, expected: &Path) -> bool {
    if reported == expected {
        return true;
    }
    match (
        std::fs::canonicalize(reported),
        std::fs::canonicalize(expected),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn is_daemon_running() -> Result<bool> {
    Ok(!matches!(
        locald_utils::daemon::observe(
            &locald_core::storage::data_dir(),
            nix::unistd::geteuid().as_raw()
        )?,
        locald_utils::daemon::Observation::Absent
    ) || crate::client::probe(&locald_core::IpcRequest::Ping).is_ok())
}

fn stop_daemon() -> Result<()> {
    crate::utils::stop_daemon()?;
    Ok(())
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn check_shim_version() {
    println!("\nNote: If the shim version has changed, run:");
    println!("  sudo locald admin setup");
}

fn detect_arch() -> Result<&'static str> {
    detect_arch_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn detect_arch_for(os: &str, arch: &str) -> Result<&'static str> {
    if !matches!(os, "linux" | "macos") {
        anyhow::bail!("Self-upgrade is only supported on Linux and macOS (found {os}).");
    }

    match arch {
        "x86_64" => Ok("x86_64"),
        "aarch64" => Ok("aarch64"),
        _ => anyhow::bail!("Unsupported architecture: {arch}"),
    }
}

fn normalize_version(version: &str) -> &str {
    version.trim_start_matches('v')
}

fn is_newer(latest: &str, current: &str) -> Result<bool> {
    let latest = semver::Version::parse(latest)
        .with_context(|| format!("Invalid latest version '{latest}'"))?;
    let current = semver::Version::parse(current)
        .with_context(|| format!("Invalid current version '{current}'"))?;
    Ok(latest > current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use locald_utils::privileged::{
        CgroupStrategyKind, CleanupMode, DoctorReport, Problem, Severity, Status, StrategyReport,
    };
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::Write as _;

    struct FakeReleaseSource {
        latest_tag: String,
        tags: HashMap<String, String>,
        files: HashMap<String, Vec<u8>>,
    }

    impl FakeReleaseSource {
        fn new(latest_tag: &str) -> Self {
            Self {
                latest_tag: latest_tag.to_string(),
                tags: HashMap::new(),
                files: HashMap::new(),
            }
        }
    }

    impl ReleaseSource for FakeReleaseSource {
        fn fetch_latest_release(&self) -> Result<Release> {
            Ok(Release {
                tag_name: self.latest_tag.clone(),
            })
        }

        fn fetch_release_by_tag(&self, tag: &str) -> Result<Release> {
            if let Some(found) = self.tags.get(tag) {
                Ok(Release {
                    tag_name: found.clone(),
                })
            } else {
                anyhow::bail!("Version {tag} not found in releases");
            }
        }

        fn download_file(&self, url: &str, path: &Path) -> Result<()> {
            let bytes = self
                .files
                .get(url)
                .with_context(|| format!("Unexpected download URL in test: {url}"))?;
            std::fs::write(path, bytes)?;
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeUpgradePlatform {
        calls: RefCell<Vec<&'static str>>,
        fail_verify: Option<String>,
        fail_preflight: Option<String>,
        fail_quiesce: Option<String>,
        fail_activate: Option<String>,
        fail_ready: Option<String>,
        fail_rollback: Option<String>,
        restore_on_rollback: bool,
        observed_backup_during_activate: RefCell<Option<Vec<u8>>>,
    }

    impl FakeUpgradePlatform {
        fn with_rollback_restoration() -> Self {
            Self {
                restore_on_rollback: true,
                ..Self::default()
            }
        }
    }

    impl UpgradePlatform for FakeUpgradePlatform {
        fn artifact_name(&self, arch: &str) -> Result<String> {
            Ok(format!("locald-macos-{arch}"))
        }

        fn verify_extracted_binary(&self, _new_exe: &Path) -> Result<()> {
            self.calls.borrow_mut().push("verify_extracted_binary");
            if let Some(msg) = &self.fail_verify {
                anyhow::bail!("{msg}");
            }
            Ok(())
        }

        fn preflight(&self, _current_exe: &Path, work_dir: &Path) -> Result<UpgradePreflight> {
            self.calls.borrow_mut().push("preflight");
            if let Some(msg) = &self.fail_preflight {
                anyhow::bail!("{msg}");
            }
            Ok(UpgradePreflight {
                uid: 501,
                home: work_dir.to_path_buf(),
                was_running: true,
                had_setup: true,
            })
        }

        fn quiesce_runtime(&self, _preflight: &UpgradePreflight) -> Result<()> {
            self.calls.borrow_mut().push("quiesce_runtime");
            if let Some(msg) = &self.fail_quiesce {
                anyhow::bail!("{msg}");
            }
            Ok(())
        }

        fn activate_installed(
            &self,
            _installed_exe: &Path,
            backup_exe: &Path,
            _preflight: &UpgradePreflight,
        ) -> Result<()> {
            self.calls.borrow_mut().push("activate_installed");
            *self.observed_backup_during_activate.borrow_mut() = std::fs::read(backup_exe).ok();
            if let Some(msg) = &self.fail_activate {
                anyhow::bail!("{msg}");
            }
            Ok(())
        }

        fn verify_ready(
            &self,
            _installed_exe: &Path,
            _expected_version: &str,
            _preflight: &UpgradePreflight,
        ) -> Result<()> {
            self.calls.borrow_mut().push("verify_ready");
            if let Some(msg) = &self.fail_ready {
                anyhow::bail!("{msg}");
            }
            Ok(())
        }

        fn rollback(
            &self,
            installed_exe: &Path,
            backup_exe: &Path,
            _preflight: &UpgradePreflight,
        ) -> Result<()> {
            self.calls.borrow_mut().push("rollback");
            if let Some(msg) = &self.fail_rollback {
                anyhow::bail!("{msg}");
            }
            if self.restore_on_rollback {
                restore_backup_atomically(backup_exe, installed_exe)?;
            }
            Ok(())
        }

        fn post_upgrade_note(&self) {
            self.calls.borrow_mut().push("post_upgrade_note");
        }
    }

    fn build_tar_gz(entries: &[(&str, tar::EntryType, u32, &[u8])]) -> Vec<u8> {
        let mut tar_builder = tar::Builder::new(Vec::new());
        for (path, entry_type, mode, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*entry_type);
            header.set_mode(*mode);
            header.set_size(data.len() as u64);
            tar_builder
                .append_data(&mut header, path, *data)
                .expect("append tar test entry");
        }
        let tar_bytes = tar_builder.into_inner().expect("finalize test tar");
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_bytes).expect("compress test tar");
        gz.finish().expect("finish gzip")
    }

    fn sha256_line(bytes: &[u8], filename: &str) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}  {filename}\n", hasher.finalize()).into_bytes()
    }

    fn release_fixture(
        version: &str,
        binary_bytes: &[u8],
    ) -> (FakeReleaseSource, PathBuf, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("create test tempdir");
        let current_exe = temp.path().join("locald");
        std::fs::write(&current_exe, b"old-locald-v1").expect("write initial locald binary");

        let tarball = build_tar_gz(&[("locald", tar::EntryType::Regular, 0o755, binary_bytes)]);
        let checksum = sha256_line(&tarball, "locald-macos-aarch64.tar.gz");

        let base = format!("https://github.com/{REPO}/releases/download/v{version}");
        let mut source = FakeReleaseSource::new(&format!("v{version}"));
        source
            .tags
            .insert(format!("v{version}"), format!("v{version}"));
        source
            .files
            .insert(format!("{base}/locald-macos-aarch64.tar.gz"), tarball);
        source.files.insert(
            format!("{base}/locald-macos-aarch64.tar.gz.sha256"),
            checksum,
        );

        (source, current_exe, temp)
    }

    #[test]
    fn test_normalize_version() {
        assert_eq!(normalize_version("v1.2.3"), "1.2.3");
        assert_eq!(normalize_version("1.2.3"), "1.2.3");
        assert_eq!(normalize_version("v0.1.0"), "0.1.0");
    }

    #[test]
    fn test_is_newer() {
        assert!(is_newer("1.0.0", "0.9.0").unwrap());
        assert!(is_newer("1.1.0", "1.0.0").unwrap());
        assert!(is_newer("1.0.1", "1.0.0").unwrap());
        assert!(is_newer("0.1.0-rc.2", "0.1.0-rc.1").unwrap());
        assert!(is_newer("0.1.0", "0.1.0-rc.2").unwrap());
        assert!(!is_newer("0.1.0-rc.1", "0.1.0").unwrap());
        assert!(!is_newer("1.0.0", "1.0.0").unwrap());
        assert!(!is_newer("0.9.0", "1.0.0").unwrap());
    }

    #[test]
    fn detect_arch_supports_linux_and_macos() {
        assert_eq!(detect_arch_for("linux", "x86_64").unwrap(), "x86_64");
        assert_eq!(detect_arch_for("linux", "aarch64").unwrap(), "aarch64");
        assert_eq!(detect_arch_for("macos", "x86_64").unwrap(), "x86_64");
        assert_eq!(detect_arch_for("macos", "aarch64").unwrap(), "aarch64");
        assert!(detect_arch_for("windows", "x86_64").is_err());
        assert!(detect_arch_for("macos", "riscv64").is_err());
    }

    #[test]
    fn upgrade_happy_path_executes_phases_in_order_and_removes_backup() {
        let (source, current_exe, _temp) = release_fixture("0.2.0", b"new-locald-v2");
        let platform = FakeUpgradePlatform::with_rollback_restoration();

        let installed_version =
            upgrade_with(None, "aarch64", &current_exe, &source, &platform).unwrap();
        assert_eq!(installed_version, "0.2.0");
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"new-locald-v2");
        assert_eq!(
            platform.observed_backup_during_activate.borrow().as_deref(),
            Some(b"old-locald-v1".as_slice())
        );
        assert!(
            !sibling_with_suffix(&current_exe, ".old").unwrap().exists(),
            ".old backup must be cleaned up after verify_ready succeeds"
        );
        assert_eq!(
            platform.calls.borrow().as_slice(),
            [
                "verify_extracted_binary",
                "preflight",
                "quiesce_runtime",
                "activate_installed",
                "verify_ready",
                "post_upgrade_note",
            ]
        );
    }

    #[test]
    fn upgrade_checksum_mismatch_stops_before_verification_and_leaves_binary_untouched() {
        let (mut source, current_exe, _temp) = release_fixture("0.2.0", b"new-locald-v2");
        let checksum_url = format!(
            "https://github.com/{REPO}/releases/download/v0.2.0/locald-macos-aarch64.tar.gz.sha256"
        );
        source.files.insert(
            checksum_url,
            b"0000000000000000000000000000000000000000000000000000000000000000  locald.tar.gz\n"
                .to_vec(),
        );
        let platform = FakeUpgradePlatform::with_rollback_restoration();

        let error = upgrade_with(None, "aarch64", &current_exe, &source, &platform)
            .expect_err("checksum mismatch must fail");
        assert!(format!("{error:#}").contains("Checksum mismatch"));
        assert!(platform.calls.borrow().is_empty());
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"old-locald-v1");
    }

    #[test]
    fn upgrade_tarball_traversal_is_rejected_before_platform_hooks() {
        let (mut source, current_exe, _temp) = release_fixture("0.2.0", b"new-locald-v2");
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o755);
        header.set_size(3);
        header.as_mut_bytes()[..7].copy_from_slice(b"../evil");
        header.set_cksum();
        let mut raw_tar = header.as_bytes().to_vec();
        let mut data_block = [0u8; 512];
        data_block[..3].copy_from_slice(b"bad");
        raw_tar.extend_from_slice(&data_block);
        raw_tar.extend_from_slice(&[0u8; 1024]);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&raw_tar).unwrap();
        let malicious_tarball = gz.finish().unwrap();

        let base = format!("https://github.com/{REPO}/releases/download/v0.2.0");
        let checksum = sha256_line(&malicious_tarball, "locald-macos-aarch64.tar.gz");
        source.files.insert(
            format!("{base}/locald-macos-aarch64.tar.gz"),
            malicious_tarball,
        );
        source.files.insert(
            format!("{base}/locald-macos-aarch64.tar.gz.sha256"),
            checksum,
        );
        let platform = FakeUpgradePlatform::with_rollback_restoration();

        let error = upgrade_with(None, "aarch64", &current_exe, &source, &platform)
            .expect_err("path traversal must be rejected");
        assert!(format!("{error:#}").contains("unsafe path component"));
        assert!(platform.calls.borrow().is_empty());
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"old-locald-v1");
    }

    #[test]
    fn upgrade_verify_extracted_binary_failure_never_runs_preflight_or_quiesce() {
        let (source, current_exe, _temp) = release_fixture("0.2.0", b"unsigned");
        let platform = FakeUpgradePlatform {
            fail_verify: Some("codesign failed".to_string()),
            ..FakeUpgradePlatform::with_rollback_restoration()
        };

        let error = upgrade_with(None, "aarch64", &current_exe, &source, &platform)
            .expect_err("failed binary verification must abort before preflight");
        assert!(format!("{error:#}").contains("codesign failed"));
        assert_eq!(
            platform.calls.borrow().as_slice(),
            ["verify_extracted_binary"]
        );
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"old-locald-v1");
    }

    #[test]
    fn upgrade_preflight_failure_never_quiesces_or_replaces_binary() {
        let (source, current_exe, _temp) = release_fixture("0.2.0", b"new-locald-v2");
        let platform = FakeUpgradePlatform {
            fail_preflight: Some("sudo -v denied".to_string()),
            ..FakeUpgradePlatform::with_rollback_restoration()
        };

        let error = upgrade_with(None, "aarch64", &current_exe, &source, &platform)
            .expect_err("preflight failure must stop before quiesce");
        assert!(format!("{error:#}").contains("sudo -v denied"));
        assert_eq!(
            platform.calls.borrow().as_slice(),
            ["verify_extracted_binary", "preflight"]
        );
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"old-locald-v1");
    }

    #[test]
    fn upgrade_activation_failure_triggers_rollback_and_restores_previous_binary() {
        let (source, current_exe, _temp) = release_fixture("0.2.0-rc.2", b"broken-v2");
        let platform = FakeUpgradePlatform {
            fail_activate: Some("admin setup exited 1".to_string()),
            ..FakeUpgradePlatform::with_rollback_restoration()
        };

        let error = upgrade_with(
            Some("0.2.0-rc.2"),
            "aarch64",
            &current_exe,
            &source,
            &platform,
        )
        .expect_err("activation failure must roll back");
        let text = format!("{error:#}");
        assert!(text.contains("admin setup exited 1"));
        assert!(text.contains("Rolled back"));
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"old-locald-v1");
        assert!(!sibling_with_suffix(&current_exe, ".old").unwrap().exists());
        assert_eq!(
            platform.calls.borrow().as_slice(),
            [
                "verify_extracted_binary",
                "preflight",
                "quiesce_runtime",
                "activate_installed",
                "rollback",
            ]
        );
    }

    #[test]
    fn upgrade_verify_ready_timeout_triggers_rollback_and_restores_previous_binary() {
        let (source, current_exe, _temp) = release_fixture("0.2.0", b"unhealthy-v2");
        let platform = FakeUpgradePlatform {
            fail_ready: Some("daemon readiness timed out".to_string()),
            ..FakeUpgradePlatform::with_rollback_restoration()
        };

        let error = upgrade_with(None, "aarch64", &current_exe, &source, &platform)
            .expect_err("readiness timeout must roll back");
        assert!(format!("{error:#}").contains("daemon readiness timed out"));
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"old-locald-v1");
        assert!(!sibling_with_suffix(&current_exe, ".old").unwrap().exists());
        assert_eq!(
            platform.calls.borrow().as_slice(),
            [
                "verify_extracted_binary",
                "preflight",
                "quiesce_runtime",
                "activate_installed",
                "verify_ready",
                "rollback",
            ]
        );
    }

    #[test]
    fn upgrade_rollback_failure_reports_both_errors_and_preserves_backup() {
        let (source, current_exe, _temp) = release_fixture("0.2.0", b"broken-v2");
        let platform = FakeUpgradePlatform {
            fail_activate: Some("admin setup failed".to_string()),
            fail_rollback: Some("restore setup also failed".to_string()),
            ..FakeUpgradePlatform::with_rollback_restoration()
        };

        let error = upgrade_with(None, "aarch64", &current_exe, &source, &platform)
            .expect_err("failed rollback must surface both errors");
        let text = format!("{error:#}");
        assert!(text.contains("admin setup failed"));
        assert!(text.contains("restore setup also failed"));
        assert_eq!(
            std::fs::read(sibling_with_suffix(&current_exe, ".old").unwrap()).unwrap(),
            b"old-locald-v1"
        );
    }

    #[test]
    fn parse_matching_agent_pids_matches_only_user_agent_paths() {
        let bundle_agent = Path::new(
            "/Users/wycats/Library/Application Support/locald/locald-agent.app/Contents/MacOS/locald-agent",
        );
        let legacy_agent =
            Path::new("/Users/wycats/Library/Application Support/locald/locald-agent");
        let ps = "\
  101 /Users/wycats/Library/Application Support/locald/locald-agent.app/Contents/MacOS/locald-agent
  202 /Users/wycats/Library/Application Support/locald/locald-agent --flag
  303 /Users/wycats/Library/Application Support/locald/locald-agent-helper
  404 /Users/other/Library/Application Support/locald/locald-agent
  505 /Users/wycats/.local/bin/locald server start
  606 /Users/wycats/Library/Application Support/locald/locald-agent.app/Contents/MacOS/locald-agent --relaunch
";
        let matched = parse_matching_agent_pids(ps, &[bundle_agent, legacy_agent], 606);
        assert_eq!(matched, vec![101, 202]);
    }

    #[test]
    fn daemon_identity_readiness_check_requires_matching_executable_and_version() {
        let exe = Path::new("/Users/wycats/.local/bin/locald");
        let matching = locald_core::ipc::DaemonIdentity {
            version: "0.2.0".to_string(),
            pid: 42,
            executable: exe.to_path_buf(),
        };
        verify_daemon_identity_matches(&matching, exe, "0.2.0")
            .expect("matching path and version must pass");
        verify_daemon_identity_matches(&matching, exe, "v0.2.0")
            .expect("leading v prefix must normalize cleanly");

        let prerelease = locald_core::ipc::DaemonIdentity {
            version: "0.2.0-nightly.dev".to_string(),
            pid: 42,
            executable: exe.to_path_buf(),
        };
        verify_daemon_identity_matches(&prerelease, exe, "0.2.0-nightly.dev")
            .expect("channel-suffixed rollback build version must match");
        verify_daemon_identity_matches(&prerelease, exe, "0.2.0")
            .expect_err("channel suffix mismatch must fail readiness");

        let stale_version = locald_core::ipc::DaemonIdentity {
            version: "0.1.1".to_string(),
            pid: 42,
            executable: exe.to_path_buf(),
        };
        let err = verify_daemon_identity_matches(&stale_version, exe, "0.2.0")
            .expect_err("stale daemon version must fail readiness");
        assert!(format!("{err:#}").contains("reported version 0.1.1 instead of 0.2.0"));

        let wrong_exe = locald_core::ipc::DaemonIdentity {
            version: "0.2.0".to_string(),
            pid: 42,
            executable: PathBuf::from("/usr/local/bin/locald"),
        };
        let err = verify_daemon_identity_matches(&wrong_exe, exe, "0.2.0")
            .expect_err("wrong executable path must fail readiness");
        assert!(format!("{err:#}").contains("reported executable"));
    }

    #[test]
    fn doctor_report_readiness_check_requires_enabled_and_zero_critical_failures() {
        let healthy = DoctorReport {
            strategy: StrategyReport {
                cgroup_root: CgroupStrategyKind::Direct,
                why: "macos".to_string(),
            },
            mode: CleanupMode::Enabled,
            problems: vec![Problem {
                id: "macos.helper.probe".to_string(),
                severity: Severity::Critical,
                status: Status::Pass,
                summary: "ok".to_string(),
                details: None,
                evidence: vec![],
                remediation: vec![],
                fix: None,
            }],
            fixes: vec![],
        };
        evaluate_doctor_json(&serde_json::to_vec(&healthy).unwrap()).unwrap();

        let degraded = DoctorReport {
            mode: CleanupMode::Degraded,
            ..healthy.clone()
        };
        assert!(evaluate_doctor_json(&serde_json::to_vec(&degraded).unwrap()).is_err());

        let failing = DoctorReport {
            problems: vec![Problem {
                id: "macos.agent.binary".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "mismatch".to_string(),
                details: None,
                evidence: vec![],
                remediation: vec![],
                fix: None,
            }],
            ..healthy
        };
        let err = evaluate_doctor_json(&serde_json::to_vec(&failing).unwrap()).unwrap_err();
        assert!(err.to_string().contains("macos.agent.binary"));
    }
}
