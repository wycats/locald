//! Installation transaction for the authenticated macOS privileged helper.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use locald_helper_protocol::code_signing;
use locald_helper_protocol::{
    AUTHORITY_PATH, HELPER_PATH, HELPER_PLIST_PATH, HelperAuthority, MACH_SERVICE, load_authority,
};

use super::fs::{atomic_install_file_at, remove_file_if_present_anchored};
use super::launchctl;
use super::paths::{HELPER_SERVICE, console_user_uid};

const ROOT_UID: u32 = 0;
const WHEEL_GID: u32 = 0;

#[derive(Debug, Clone)]
struct InstallPaths {
    authority: PathBuf,
    helper: PathBuf,
    plist: PathBuf,
}

impl InstallPaths {
    fn system() -> Self {
        Self {
            authority: PathBuf::from(AUTHORITY_PATH),
            helper: PathBuf::from(HELPER_PATH),
            plist: PathBuf::from(HELPER_PLIST_PATH),
        }
    }

    #[cfg(test)]
    #[allow(clippy::expect_used)]
    fn under(root: &Path) -> Self {
        let root = root.canonicalize().expect("canonical install root");
        Self {
            authority: root.join("Library/Application Support/locald/helper-authority.json"),
            helper: root.join("Library/PrivilegedHelperTools/com.locald.helper"),
            plist: root.join("Library/LaunchDaemons/com.locald.helper.plist"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FileOwner {
    uid: u32,
    gid: u32,
}

impl FileOwner {
    const ROOT_WHEEL: Self = Self {
        uid: ROOT_UID,
        gid: WHEEL_GID,
    };
}

trait Launchctl {
    fn bootout(&self, service: &str) -> Result<()>;
    fn enable(&self, service: &str) -> Result<()>;
    fn bootstrap(&self, domain: &str, plist: &Path) -> Result<()>;
}

struct SystemLaunchctl;

impl Launchctl for SystemLaunchctl {
    fn bootout(&self, service: &str) -> Result<()> {
        launchctl::bootout_if_present(service, "helper")
    }

    fn bootstrap(&self, domain: &str, plist: &Path) -> Result<()> {
        launchctl::bootstrap(domain, plist, "helper")
    }

    fn enable(&self, service: &str) -> Result<()> {
        launchctl::enable(service, "helper")
    }
}

/// Build authority for the exact executable running explicit setup.
pub(super) fn authority_for_current_executable(configured_uid: u32) -> Result<HelperAuthority> {
    ensure_configured_console_user(configured_uid)?;
    let executable_path = std::env::current_exe()
        .context("could not resolve the locald executable used for setup")?
        .canonicalize()
        .context("could not canonicalize the locald executable used for setup")?;
    let designated_requirement = code_signing::designated_requirement_for_path(&executable_path)
        .context("could not derive the locald code requirement")?;
    HelperAuthority::new(
        configured_uid,
        designated_requirement,
        executable_path,
        env!("LOCALD_BUILD_VERSION").to_string(),
    )
    .context("could not construct helper authority")
}

fn ensure_configured_console_user(configured_uid: u32) -> Result<()> {
    let console_uid =
        console_user_uid().context("could not inspect /dev/console during helper setup")?;
    validate_configured_console_user(configured_uid, console_uid)
}

fn validate_configured_console_user(configured_uid: u32, console_uid: u32) -> Result<()> {
    if configured_uid != console_uid {
        anyhow::bail!(
            "setup user UID {configured_uid} does not own /dev/console (owner UID {console_uid}); run `sudo locald admin setup` from the intended user's active console session"
        );
    }
    Ok(())
}

/// Atomically install helper authority, executable, and `LaunchDaemon`, then restart it.
pub(super) fn install(helper_bytes: &[u8], authority: &HelperAuthority) -> Result<()> {
    let paths = InstallPaths::system();
    install_with(
        &paths,
        FileOwner::ROOT_WHEEL,
        helper_bytes,
        authority,
        &SystemLaunchctl,
    )?;
    load_authority(&paths.authority)
        .context("installed helper authority failed its security validation")?;
    Ok(())
}

/// Perform the authenticated, non-mutating setup postflight.
pub(super) fn probe() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not create helper probe runtime")?;
    runtime
        .block_on(locald_server::helper_client::probe_helper())
        .context("privileged helper postflight failed")
}

/// Remove helper authority together with the helper and `LaunchDaemon`.
pub(crate) fn remove() -> Result<()> {
    remove_with(&InstallPaths::system(), &SystemLaunchctl)
}

fn install_with(
    paths: &InstallPaths,
    owner: FileOwner,
    helper_bytes: &[u8],
    authority: &HelperAuthority,
    launchctl: &impl Launchctl,
) -> Result<()> {
    authority.validate().context("invalid helper authority")?;
    let mut authority_bytes =
        serde_json::to_vec_pretty(authority).context("could not serialize helper authority")?;
    authority_bytes.push(b'\n');
    let plist = render_launch_daemon_plist();

    let authority_dir = ensure_parent(&paths.authority, owner, true)
        .context("could not prepare the helper-authority directory")?;
    let helper_dir = ensure_parent(&paths.helper, owner, false)
        .context("could not prepare the privileged-helper directory")?;
    let plist_dir = ensure_parent(&paths.plist, owner, false)
        .context("could not prepare the LaunchDaemons directory")?;
    // Stop any previously registered helper before replacing files on disk.
    // If publication fails after this point, privileged binding remains
    // unavailable until setup is rerun instead of leaving an older in-memory
    // helper serving the Mach service.
    launchctl
        .bootout(HELPER_SERVICE)
        .context("could not stop the installed privileged helper")?;
    // Publish the fail-closed helper first. If setup is interrupted before the
    // authority follows, the new helper refuses to open its listener.
    atomic_install_file_at(
        &helper_dir,
        &paths.helper,
        helper_bytes,
        0o755,
        owner.uid,
        owner.gid,
    )
    .context("could not publish the privileged-helper binary")?;
    atomic_install_file_at(
        &authority_dir,
        &paths.authority,
        &authority_bytes,
        0o600,
        owner.uid,
        owner.gid,
    )
    .context("could not publish the helper authority")?;
    atomic_install_file_at(
        &plist_dir,
        &paths.plist,
        plist.as_bytes(),
        0o644,
        owner.uid,
        owner.gid,
    )
    .context("could not publish the helper LaunchDaemon plist")?;

    launchctl
        .enable(HELPER_SERVICE)
        .context("could not enable the privileged helper")?;
    launchctl
        .bootstrap("system", &paths.plist)
        .context("could not bootstrap the privileged helper")?;
    Ok(())
}

fn remove_with(paths: &InstallPaths, launchctl: &impl Launchctl) -> Result<()> {
    launchctl.bootout(HELPER_SERVICE)?;
    let mut failures = Vec::new();
    for path in [&paths.plist, &paths.helper, &paths.authority] {
        if let Err(error) = remove_file_if_present_anchored(path) {
            failures.push(format!("{}: {error}", path.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "could not remove privileged helper installation: {}",
            failures.join("; ")
        )
    }
}

fn ensure_parent(path: &Path, owner: FileOwner, repair_existing: bool) -> Result<OwnedFd> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("installation path has no parent: {}", path.display()))?;
    let created = match std::fs::symlink_metadata(parent) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
            true
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not inspect {}", parent.display()));
        }
    };
    let metadata = std::fs::symlink_metadata(parent)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!(
            "installation directory is not a real directory: {}",
            parent.display()
        );
    }
    let directory = nix::fcntl::open(
        parent,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_DIRECTORY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .with_context(|| format!("could not open installation directory {}", parent.display()))?;
    if created || repair_existing {
        nix::unistd::fchown(
            &directory,
            Some(nix::unistd::Uid::from_raw(owner.uid)),
            Some(nix::unistd::Gid::from_raw(owner.gid)),
        )
        .with_context(|| format!("could not set ownership on {}", parent.display()))?;
        nix::sys::stat::fchmod(&directory, nix::sys::stat::Mode::from_bits_truncate(0o755))
            .with_context(|| format!("could not set permissions on {}", parent.display()))?;
    }
    let metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not validate {}", parent.display()))?;
    let actual_mode = u32::from(metadata.st_mode) & 0o7777;
    if metadata.st_uid != owner.uid || metadata.st_gid != owner.gid || actual_mode & 0o022 != 0 {
        anyhow::bail!(
            "installation directory {} must be owned by {}:{} and not be group/other writable; found {}:{} with mode {actual_mode:04o}",
            parent.display(),
            owner.uid,
            owner.gid,
            metadata.st_uid,
            metadata.st_gid
        );
    }
    Ok(directory)
}

pub(super) fn render_launch_daemon_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{MACH_SERVICE}</string>
    <key>MachServices</key>
    <dict>
        <key>{MACH_SERVICE}</key>
        <true/>
    </dict>
    <key>ProgramArguments</key>
    <array>
        <string>{HELPER_PATH}</string>
    </array>
    <key>StandardOutPath</key>
    <string>/var/log/com.locald.helper.log</string>
    <key>StandardErrorPath</key>
    <string>/var/log/com.locald.helper.log</string>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    clippy::expect_used,
    clippy::let_underscore_must_use
)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingLaunchctl {
        calls: Mutex<Vec<String>>,
    }

    impl Launchctl for RecordingLaunchctl {
        fn bootout(&self, service: &str) -> Result<()> {
            self.calls
                .lock()
                .expect("launchctl calls")
                .push(format!("bootout {service}"));
            Ok(())
        }

        fn bootstrap(&self, domain: &str, plist: &Path) -> Result<()> {
            self.calls
                .lock()
                .expect("launchctl calls")
                .push(format!("bootstrap {domain} {}", plist.display()));
            Ok(())
        }

        fn enable(&self, service: &str) -> Result<()> {
            self.calls
                .lock()
                .expect("launchctl calls")
                .push(format!("enable {service}"));
            Ok(())
        }
    }

    struct FailingBootoutLaunchctl;

    impl Launchctl for FailingBootoutLaunchctl {
        fn bootout(&self, _service: &str) -> Result<()> {
            anyhow::bail!("injected bootout failure")
        }

        fn enable(&self, _service: &str) -> Result<()> {
            unreachable!("enable must not run after a bootout failure")
        }

        fn bootstrap(&self, _domain: &str, _plist: &Path) -> Result<()> {
            unreachable!("bootstrap must not run after a bootout failure")
        }
    }

    fn owner() -> FileOwner {
        FileOwner {
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
        }
    }

    fn authority(version: &str) -> HelperAuthority {
        HelperAuthority::new(
            501,
            "identifier locald".to_string(),
            PathBuf::from("/usr/local/bin/locald"),
            version.to_string(),
        )
        .expect("valid authority")
    }

    fn assert_metadata(path: &Path, expected_mode: u32, expected_owner: FileOwner) {
        let metadata = std::fs::metadata(path).expect("installed metadata");
        assert_eq!(metadata.mode() & 0o7777, expected_mode);
        assert_eq!(metadata.uid(), expected_owner.uid);
        assert_eq!(metadata.gid(), expected_owner.gid);
    }

    #[test]
    fn transaction_installs_exact_files_modes_and_launchctl_order() {
        let root = tempfile::tempdir().expect("temporary install root");
        let paths = InstallPaths::under(root.path());
        let launchctl = RecordingLaunchctl::default();
        let owner = owner();

        install_with(&paths, owner, b"helper-v1", &authority("0.1.0"), &launchctl)
            .expect("install helper");

        assert_eq!(
            std::fs::read(&paths.helper).expect("helper bytes"),
            b"helper-v1"
        );
        assert_metadata(&paths.helper, 0o755, owner);
        assert_metadata(&paths.plist, 0o644, owner);
        assert_metadata(&paths.authority, 0o600, owner);
        assert_eq!(
            locald_helper_protocol::parse_authority(
                &std::fs::read(&paths.authority).expect("authority bytes")
            )
            .expect("authority parse"),
            authority("0.1.0")
        );
        assert_eq!(
            *launchctl.calls.lock().expect("launchctl calls"),
            vec![
                "bootout system/com.locald.helper".to_string(),
                "enable system/com.locald.helper".to_string(),
                format!("bootstrap system {}", paths.plist.display()),
            ]
        );
    }

    #[test]
    fn rerun_atomically_replaces_stale_helper_and_authority() {
        let root = tempfile::tempdir().expect("temporary install root");
        let paths = InstallPaths::under(root.path());
        let launchctl = RecordingLaunchctl::default();
        let owner = owner();

        install_with(&paths, owner, b"helper-v1", &authority("0.1.0"), &launchctl)
            .expect("first install");
        install_with(&paths, owner, b"helper-v2", &authority("0.2.0"), &launchctl)
            .expect("repair install");

        assert_eq!(
            std::fs::read(&paths.helper).expect("helper bytes"),
            b"helper-v2"
        );
        let installed = locald_helper_protocol::parse_authority(
            &std::fs::read(&paths.authority).expect("authority bytes"),
        )
        .expect("authority parse");
        assert_eq!(installed.executable_version, "0.2.0");
        assert_metadata(&paths.helper, 0o755, owner);
        assert_metadata(&paths.authority, 0o600, owner);
        assert!(
            std::fs::read_dir(paths.helper.parent().expect("helper parent"))
                .expect("helper parent entries")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp."))
        );
    }

    #[test]
    fn bootout_failure_preserves_the_existing_installation() {
        let root = tempfile::tempdir().expect("temporary install root");
        let paths = InstallPaths::under(root.path());
        let owner = owner();

        ensure_parent(&paths.authority, owner, true).expect("authority parent");
        ensure_parent(&paths.helper, owner, false).expect("helper parent");
        ensure_parent(&paths.plist, owner, false).expect("plist parent");
        std::fs::write(&paths.helper, b"helper-v1").expect("existing helper");
        std::fs::write(&paths.authority, b"authority-v1").expect("existing authority");
        std::fs::write(&paths.plist, b"plist-v1").expect("existing plist");

        let error = install_with(
            &paths,
            owner,
            b"helper-v2",
            &authority("0.2.0"),
            &FailingBootoutLaunchctl,
        )
        .expect_err("bootout failure must stop publication");

        assert!(format!("{error:#}").contains("injected bootout failure"));
        assert_eq!(std::fs::read(&paths.helper).expect("helper"), b"helper-v1");
        assert_eq!(
            std::fs::read(&paths.authority).expect("authority"),
            b"authority-v1"
        );
        assert_eq!(std::fs::read(&paths.plist).expect("plist"), b"plist-v1");
    }

    #[test]
    fn teardown_removes_helper_authority_and_plist_idempotently() {
        let root = tempfile::tempdir().expect("temporary install root");
        let paths = InstallPaths::under(root.path());
        let launchctl = RecordingLaunchctl::default();
        install_with(&paths, owner(), b"helper", &authority("0.1.0"), &launchctl)
            .expect("install helper");

        remove_with(&paths, &launchctl).expect("remove helper");
        remove_with(&paths, &launchctl).expect("repeat helper removal");
        assert!(!paths.helper.exists());
        assert!(!paths.authority.exists());
        assert!(!paths.plist.exists());
    }

    #[test]
    fn invalid_authority_is_rejected_before_files_or_commands() {
        let root = tempfile::tempdir().expect("temporary install root");
        let paths = InstallPaths::under(root.path());
        let launchctl = RecordingLaunchctl::default();
        let owner = owner();
        let mut invalid = authority("0.1.0");
        invalid.console_user_uid = 0;

        assert!(install_with(&paths, owner, b"helper", &invalid, &launchctl).is_err());
        assert!(!paths.helper.exists());
        assert!(launchctl.calls.lock().expect("launchctl calls").is_empty());
    }

    #[test]
    fn configured_user_must_own_the_console_before_setup() {
        validate_configured_console_user(501, 501).expect("matching console owner");
        let error = validate_configured_console_user(501, 502)
            .expect_err("mismatched console owner must fail setup");
        assert!(error.to_string().contains("does not own /dev/console"));
        assert!(error.to_string().contains("active console session"));
    }

    #[test]
    fn symlinked_install_directory_is_rejected() {
        let root = tempfile::tempdir().expect("temporary install root");
        let elsewhere = tempfile::tempdir().expect("symlink target");
        let paths = InstallPaths::under(root.path());
        let authority_parent = paths.authority.parent().expect("authority parent");
        std::fs::create_dir_all(authority_parent.parent().expect("application support"))
            .expect("create application support");
        std::os::unix::fs::symlink(elsewhere.path(), authority_parent)
            .expect("create authority symlink");

        let error = install_with(
            &paths,
            owner(),
            b"helper",
            &authority("0.1.0"),
            &RecordingLaunchctl::default(),
        )
        .expect_err("symlinked authority directory must fail");
        assert!(format!("{error:#}").contains("not a real directory"));
    }

    #[test]
    fn existing_secure_system_parent_is_validated_without_rewriting_its_mode() {
        let root = tempfile::tempdir().expect("temporary install root");
        let paths = InstallPaths::under(root.path());
        let parent = paths.plist.parent().expect("LaunchDaemons parent");
        std::fs::create_dir_all(parent).expect("create protected parent fixture");
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .expect("set protected parent mode");

        ensure_parent(&paths.plist, owner(), false).expect("validate existing secure parent");

        assert_eq!(
            std::fs::metadata(parent).expect("parent metadata").mode() & 0o7777,
            0o700
        );
    }

    #[test]
    fn existing_locald_install_directory_is_repaired_idempotently() {
        let root = tempfile::tempdir().expect("temporary install root");
        let paths = InstallPaths::under(root.path());
        let parent = paths.authority.parent().expect("authority parent");
        std::fs::create_dir_all(parent).expect("create locald install directory");
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o777))
            .expect("drift locald install directory mode");

        ensure_parent(&paths.authority, owner(), true).expect("repair locald install directory");
        ensure_parent(&paths.authority, owner(), true).expect("repeat repair");

        assert_eq!(
            std::fs::metadata(parent).expect("parent metadata").mode() & 0o7777,
            0o755
        );
    }

    #[test]
    fn launch_daemon_has_only_the_helper_mach_service_and_executable() {
        let plist = render_launch_daemon_plist();
        assert!(plist.contains("<string>com.locald.helper</string>"));
        assert!(plist.contains(HELPER_PATH));
        assert!(!plist.contains("setup"));
        assert!(!plist.contains("trust"));
    }
}
