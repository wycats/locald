use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result};
use locald_helper_protocol::{
    AUTHORITY_MAX_BYTES, AUTHORITY_PATH, HELPER_PATH, HELPER_PLIST_PATH, HelperAuthority,
    code_signing, load_authority,
};
use locald_publisher_protocol::{INSTALLATION_RECORD_MAX_BYTES, InstallationRecord};
use locald_utils::privileged::{
    CgroupStrategyKind, CleanupMode, DoctorReport, EvidenceItem, FixAdvice, FixKey, Problem,
    Severity, Status, StrategyReport,
};

use super::fs::open_existing_directory;
use super::helper;
use super::paths::{InstallationPaths, SetupOwner, console_user_uid};
use super::setup::{AGENT_BUNDLE_BYTES, HELPER_BYTES, render_launch_agent_plist};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReportCaller {
    User,
    SetupRoot,
}

/// Collect the canonical structured macOS installation-readiness report.
pub fn collect_report(verbose: bool) -> Result<DoctorReport> {
    if locald_core::storage::is_sandbox_active() || crate::global_config::load().server.is_sandbox()
    {
        return Ok(sandbox_report());
    }
    collect_report_with_options(ReportCaller::User, verbose, true)
}

/// Collect the macOS CLI preflight report.
///
/// When `daemon_running` is true, the daemon has already passed full
/// installation preflight (including Root CA trust) via `run_with_preflight`,
/// so CLI preflight skips only the `/usr/bin/security`-spawning
/// `macos.ca.trust` probe while still enforcing all local companion-binary,
/// `LaunchAgent`, CA-material, and XPC helper-authorization checks.
pub(crate) fn collect_preflight_report(daemon_running: bool) -> Result<DoctorReport> {
    if locald_core::storage::is_sandbox_active() || crate::global_config::load().server.is_sandbox()
    {
        return Ok(sandbox_report());
    }
    collect_report_with_options(ReportCaller::User, false, !daemon_running)
}

pub(super) fn collect_report_for(caller: ReportCaller, verbose: bool) -> Result<DoctorReport> {
    collect_report_with_options(caller, verbose, true)
}

fn collect_report_with_options(
    caller: ReportCaller,
    _verbose: bool,
    probe_ca_trust: bool,
) -> Result<DoctorReport> {
    let current_executable = std::env::current_exe()
        .context("could not resolve current locald executable")?
        .canonicalize()
        .context("could not canonicalize current locald executable")?;

    let authority_result = (caller == ReportCaller::SetupRoot)
        .then(|| load_authority(Path::new(AUTHORITY_PATH)).map_err(anyhow::Error::from));
    let owner_result = match caller {
        ReportCaller::User => console_owner(),
        ReportCaller::SetupRoot => authority_result.as_ref().map_or_else(
            || {
                Err(anyhow::anyhow!(
                    "helper authority was not loaded for setup postflight"
                ))
            },
            |result| {
                result.as_ref().map_or_else(
                    |error| Err(anyhow::anyhow!("helper authority unavailable: {error}")),
                    setup_owner_from_authority,
                )
            },
        ),
    };
    let paths = owner_result
        .as_ref()
        .map(|owner| InstallationPaths::for_owner(owner, current_executable.clone()));
    let mut problems = Vec::new();

    push_check(
        &mut problems,
        "macos.console_user",
        "Console-user identity is coherent",
        validate_report_caller(
            caller,
            authority_result
                .as_ref()
                .and_then(|result| result.as_ref().ok()),
            owner_result.as_ref().ok(),
        ),
    );

    match paths.as_ref() {
        Ok(paths) => {
            push_check(
                &mut problems,
                "macos.publisher.installation",
                "Publisher installation record is valid and securely installed",
                owner_result.as_ref().map_or_else(
                    |error| Err(anyhow::anyhow!("setup owner unavailable: {error}")),
                    |owner| {
                        validate_publisher_installation_record(&paths.publisher_installation, owner)
                    },
                ),
            );
            push_check(
                &mut problems,
                "macos.ca.material",
                "Root CA certificate and key are valid and matched",
                locald_utils::cert::validate_root_ca_material_in_dir(&paths.certs).map(|_| ()),
            );
            push_check(
                &mut problems,
                "macos.ca.permissions",
                "Root CA ownership and permissions are exact",
                owner_result.as_ref().map_or_else(
                    |error| Err(anyhow::anyhow!("setup owner unavailable: {error}")),
                    |owner| {
                        locald_utils::cert::validate_root_ca_permissions_in_dir(
                            &paths.certs,
                            owner.uid,
                            owner.gid,
                        )
                    },
                ),
            );
            if probe_ca_trust {
                push_check(
                    &mut problems,
                    "macos.ca.trust",
                    "Root CA is trusted by the macOS system trust store",
                    owner_result.as_ref().map_or_else(
                        |error| Err(anyhow::anyhow!("setup owner unavailable: {error}")),
                        |owner| match locald_utils::macos_trust::probe(
                            &paths.certs.join("rootCA.pem"),
                            Some((owner.uid, owner.gid)),
                        )? {
                            locald_utils::macos_trust::TrustReadiness::Ready => Ok(()),
                            state => Err(anyhow::anyhow!(
                                "Root CA system trust is not ready: {state:?}"
                            )),
                        },
                    ),
                );
            } else {
                problems.push(skipped_ca_trust_problem());
            }
            push_check(
                &mut problems,
                "macos.agent.binary",
                "Embedded menu bar agent is installed with exact integrity",
                locald_utils::agent::verify_bundle_integrity(
                    &paths.agent_bundle,
                    AGENT_BUNDLE_BYTES,
                    owner_result
                        .as_ref()
                        .ok()
                        .map(|owner| (owner.uid, owner.gid)),
                ),
            );
            push_check(
                &mut problems,
                "macos.agent.launch_agent",
                "LaunchAgent targets the installed agent and current locald executable",
                validate_launch_agent(
                    &paths.launch_agent,
                    paths,
                    owner_result
                        .as_ref()
                        .ok()
                        .map(|owner| (owner.uid, owner.gid)),
                ),
            );
        }
        Err(error) => {
            for (id, summary) in [
                (
                    "macos.publisher.installation",
                    "Publisher installation record is valid and securely installed",
                ),
                (
                    "macos.ca.material",
                    "Root CA certificate and key are valid and matched",
                ),
                (
                    "macos.ca.permissions",
                    "Root CA ownership and permissions are exact",
                ),
                (
                    "macos.ca.trust",
                    "Root CA is trusted by the macOS system trust store",
                ),
                (
                    "macos.agent.binary",
                    "Embedded menu bar agent is installed with exact integrity",
                ),
                (
                    "macos.agent.launch_agent",
                    "LaunchAgent targets the installed agent and current locald executable",
                ),
            ] {
                push_check(
                    &mut problems,
                    id,
                    summary,
                    Err(anyhow::anyhow!(error.to_string())),
                );
            }
        }
    }

    let helper_binary = validate_file(Path::new(HELPER_PATH), HELPER_BYTES, Some((0, 0)), 0o755);
    let helper_plist = validate_helper_plist(Path::new(HELPER_PLIST_PATH));
    let helper_authority = validate_helper_authority(
        caller,
        authority_result
            .as_ref()
            .map(|result| result.as_ref().map_err(std::string::ToString::to_string)),
        &current_executable,
    );
    let helper_static_ready =
        helper_binary.is_ok() && helper_plist.is_ok() && helper_authority.is_ok();

    push_check(
        &mut problems,
        "macos.helper.binary",
        "Privileged helper binary has exact integrity",
        helper_binary,
    );
    push_check(
        &mut problems,
        "macos.helper.plist",
        "Privileged helper LaunchDaemon is installed securely",
        helper_plist,
    );
    push_check(
        &mut problems,
        "macos.helper.authority",
        "Helper authority is installed with secure metadata",
        helper_authority,
    );
    push_check(
        &mut problems,
        "macos.helper.probe",
        "Privileged helper is reachable and authorizes this locald executable",
        if helper_static_ready {
            helper::probe()
        } else {
            Err(anyhow::anyhow!(
                "helper probe skipped until binary, plist, and authority checks pass"
            ))
        },
    );

    Ok(report_from_problems(problems))
}

fn setup_owner_from_authority(authority: &HelperAuthority) -> Result<SetupOwner> {
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(authority.console_user_uid))?
        .with_context(|| {
            format!(
                "configured helper user {} no longer exists",
                authority.console_user_uid
            )
        })?;
    Ok(SetupOwner {
        uid: user.uid.as_raw(),
        gid: user.gid.as_raw(),
        home: user.dir,
    })
}

fn console_owner() -> Result<SetupOwner> {
    let console_uid = console_user_uid()?;
    if console_uid == 0 {
        anyhow::bail!("/dev/console is not owned by a non-root user");
    }
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(console_uid))?
        .with_context(|| format!("console owner UID {console_uid} does not name an account"))?;
    Ok(SetupOwner {
        uid: user.uid.as_raw(),
        gid: user.gid.as_raw(),
        home: user.dir,
    })
}

fn validate_helper_authority(
    caller: ReportCaller,
    authority: Option<std::result::Result<&HelperAuthority, String>>,
    current_executable: &Path,
) -> Result<()> {
    validate_authority_metadata(Path::new(AUTHORITY_PATH))?;
    if caller == ReportCaller::User {
        // The root-only authority contents are reloaded, validated, and used to
        // authenticate every helper request. The probe below therefore verifies
        // the live file without making it readable by the configured user.
        return Ok(());
    }
    let authority = authority
        .context("helper authority was not loaded for setup postflight")?
        .map_err(anyhow::Error::msg)?;
    if authority.executable_path != current_executable {
        anyhow::bail!(
            "helper authority targets {}, current executable is {}",
            authority.executable_path.display(),
            current_executable.display()
        );
    }
    if authority.executable_version != env!("LOCALD_BUILD_VERSION") {
        anyhow::bail!(
            "helper authority version {} does not match current version {}",
            authority.executable_version,
            env!("LOCALD_BUILD_VERSION")
        );
    }
    code_signing::path_satisfies_requirement(current_executable, &authority.designated_requirement)
        .context("current executable does not satisfy helper authority")
}

pub(super) fn validate_authority_metadata(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("could not inspect {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        anyhow::bail!("helper authority is not a regular file");
    }
    let mode = metadata.mode() & 0o7777;
    if metadata.uid() != 0 || metadata.gid() != 0 {
        anyhow::bail!(
            "helper authority must be owned by root:wheel (found {}:{})",
            metadata.uid(),
            metadata.gid()
        );
    }
    if mode != 0o600 {
        anyhow::bail!("helper authority must have mode 0600 (found {mode:04o})");
    }
    if metadata.len() > AUTHORITY_MAX_BYTES {
        anyhow::bail!("helper authority exceeds {AUTHORITY_MAX_BYTES} bytes");
    }
    Ok(())
}

fn validate_report_caller(
    caller: ReportCaller,
    authority: Option<&HelperAuthority>,
    owner: Option<&SetupOwner>,
) -> Result<()> {
    let owner = owner.context("configured helper user is unavailable")?;
    let console_uid = console_user_uid()?;
    let configured_uid = authority.map_or(owner.uid, |authority| authority.console_user_uid);
    if console_uid != configured_uid || owner.uid != configured_uid {
        anyhow::bail!(
            "configured UID {}, console UID {}, and account UID {} do not agree",
            configured_uid,
            console_uid,
            owner.uid
        );
    }
    let caller_uid = nix::unistd::getuid().as_raw();
    match caller {
        ReportCaller::User if caller_uid != owner.uid => {
            anyhow::bail!(
                "locald is running as UID {caller_uid}, expected UID {}",
                owner.uid
            )
        }
        ReportCaller::SetupRoot if caller_uid != 0 => {
            anyhow::bail!("setup postflight must run as root")
        }
        ReportCaller::User | ReportCaller::SetupRoot => Ok(()),
    }
}

pub(super) fn validate_file(
    path: &Path,
    expected: &[u8],
    owner: Option<(u32, u32)>,
    mode: u32,
) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("could not inspect {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        anyhow::bail!("{} is not a regular file", path.display());
    }
    let actual_mode = metadata.mode() & 0o7777;
    if actual_mode != mode {
        anyhow::bail!(
            "{} has mode {actual_mode:04o}, expected {mode:04o}",
            path.display()
        );
    }
    if let Some((uid, gid)) = owner
        && (metadata.uid() != uid || metadata.gid() != gid)
    {
        anyhow::bail!(
            "{} is owned by {}:{}, expected {uid}:{gid}",
            path.display(),
            metadata.uid(),
            metadata.gid()
        );
    }
    if std::fs::read(path)? != expected {
        anyhow::bail!("{} does not match the embedded component", path.display());
    }
    Ok(())
}

pub(super) fn validate_publisher_installation_record(
    path: &Path,
    owner: &SetupOwner,
) -> Result<()> {
    let parent = path
        .parent()
        .context("publisher installation record has no parent directory")?;
    let directory = open_existing_directory(parent)?.with_context(|| {
        format!(
            "publisher installation record directory is missing at {}",
            parent.display()
        )
    })?;
    let directory_metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    let directory_mode = directory_metadata.st_mode & 0o7777;
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(directory_metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR,
        "publisher installation record directory at {} is not a real directory",
        parent.display()
    );
    anyhow::ensure!(
        directory_metadata.st_uid == owner.uid && directory_metadata.st_gid == owner.gid,
        "publisher installation record directory at {} is owned by {}:{}, expected {}:{}",
        parent.display(),
        directory_metadata.st_uid,
        directory_metadata.st_gid,
        owner.uid,
        owner.gid
    );
    anyhow::ensure!(
        directory_mode == 0o700,
        "publisher installation record directory at {} has mode {directory_mode:04o}, expected 0700",
        parent.display()
    );

    let name = path
        .file_name()
        .context("publisher installation record has no file name")?;
    let descriptor = match nix::fcntl::openat(
        &directory,
        name,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC
            | nix::fcntl::OFlag::O_NONBLOCK,
        nix::sys::stat::Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(nix::errno::Errno::ENOENT) => {
            anyhow::bail!(
                "publisher installation record is missing at {}",
                path.display()
            )
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not open {} safely", path.display()));
        }
    };
    let metadata = nix::sys::stat::fstat(&descriptor)
        .with_context(|| format!("could not inspect {}", path.display()))?;
    let mode = metadata.st_mode & 0o7777;
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFREG,
        "publisher installation record at {} is not a regular non-symlink file",
        path.display()
    );
    anyhow::ensure!(
        metadata.st_uid == owner.uid && metadata.st_gid == owner.gid,
        "publisher installation record at {} is owned by {}:{}, expected {}:{}",
        path.display(),
        metadata.st_uid,
        metadata.st_gid,
        owner.uid,
        owner.gid
    );
    anyhow::ensure!(
        mode == 0o600,
        "publisher installation record at {} has mode {mode:04o}, expected 0600",
        path.display()
    );
    anyhow::ensure!(
        metadata.st_size >= 0 && metadata.st_size as usize <= INSTALLATION_RECORD_MAX_BYTES,
        "publisher installation record exceeds {INSTALLATION_RECORD_MAX_BYTES} bytes"
    );

    let mut bytes = Vec::new();
    File::from(descriptor)
        .take((INSTALLATION_RECORD_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {}", path.display()))?;
    anyhow::ensure!(
        bytes.len() <= INSTALLATION_RECORD_MAX_BYTES,
        "publisher installation record exceeds {INSTALLATION_RECORD_MAX_BYTES} bytes"
    );
    let record = serde_json::from_slice::<InstallationRecord>(&bytes)
        .context("publisher installation record is malformed or incompatible")?;
    record
        .validate()
        .context("publisher installation record is incompatible")
}

pub(super) fn validate_launch_agent(
    path: &Path,
    paths: &InstallationPaths,
    owner: Option<(u32, u32)>,
) -> Result<()> {
    let expected = render_launch_agent_plist(&paths.agent_executable, &paths.daemon);
    validate_file(path, expected.as_bytes(), owner, 0o644)
        .context("LaunchAgent plist does not target the installed components")
}

pub(super) fn validate_helper_plist(path: &Path) -> Result<()> {
    let expected = helper::render_launch_daemon_plist();
    validate_file(path, expected.as_bytes(), Some((0, 0)), 0o644)
        .context("helper plist does not publish the exact expected service")
}

pub(super) fn skipped_ca_trust_problem() -> Problem {
    Problem {
        id: "macos.ca.trust".to_string(),
        severity: Severity::Critical,
        status: Status::Skip,
        summary: "Root CA is trusted by the macOS system trust store".to_string(),
        details: Some(
            "Skipped during steady-state CLI preflight while daemon is running; run `locald doctor` for a full trust-store probe."
                .to_string(),
        ),
        remediation: vec![],
        evidence: vec![],
        fix: None,
    }
}

pub(super) fn push_check(problems: &mut Vec<Problem>, id: &str, summary: &str, result: Result<()>) {
    match result {
        Ok(()) => problems.push(Problem {
            id: id.to_string(),
            severity: Severity::Critical,
            status: Status::Pass,
            summary: summary.to_string(),
            details: None,
            remediation: vec![],
            evidence: vec![],
            fix: None,
        }),
        Err(error) => {
            let details = format!("{error:#}");
            problems.push(Problem {
                id: id.to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: summary.to_string(),
                details: Some(details.clone()),
                remediation: vec!["sudo locald admin setup".to_string()],
                evidence: vec![EvidenceItem {
                    key: "error".to_string(),
                    value: details,
                }],
                fix: Some(FixKey::RunAdminSetup),
            });
        }
    }
}

pub(super) fn report_from_problems(problems: Vec<Problem>) -> DoctorReport {
    let fixes = problems
        .iter()
        .any(|problem| problem.status == Status::Fail)
        .then(|| FixAdvice {
            key: FixKey::RunAdminSetup,
            summary: "Repair the complete privileged macOS installation".to_string(),
            commands: vec!["sudo locald admin setup".to_string()],
        })
        .into_iter()
        .collect();
    DoctorReport {
        strategy: StrategyReport {
            cgroup_root: CgroupStrategyKind::Direct,
            why: "macOS privileged helper and trusted HTTPS".to_string(),
        },
        mode: CleanupMode::Enabled,
        problems,
        fixes,
    }
}

pub(super) fn sandbox_report() -> DoctorReport {
    let problems = [
        ("macos.console_user", "Console-user identity"),
        (
            "macos.publisher.installation",
            "Publisher installation record",
        ),
        ("macos.ca.material", "Root CA material"),
        ("macos.ca.permissions", "Root CA permissions"),
        ("macos.ca.trust", "System Root CA trust"),
        ("macos.agent.binary", "Menu bar agent integrity"),
        ("macos.agent.launch_agent", "LaunchAgent target"),
        ("macos.helper.binary", "Privileged helper integrity"),
        ("macos.helper.plist", "Privileged helper LaunchDaemon"),
        ("macos.helper.authority", "Privileged helper authority"),
        ("macos.helper.probe", "Privileged helper probe"),
    ]
    .into_iter()
    .map(|(id, summary)| Problem {
        id: id.to_string(),
        severity: Severity::Info,
        status: Status::Skip,
        summary: format!("{summary} is not required in explicit sandbox mode"),
        details: None,
        remediation: vec![],
        evidence: vec![],
        fix: None,
    })
    .collect();
    report_from_problems(problems)
}
