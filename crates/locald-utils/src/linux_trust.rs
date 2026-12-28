//! Bounded, fail-closed Linux system trust store and per-user browser NSS management.
//!
//! Replaces `ca_injector` with deterministic distribution store detection,
//! descriptor-anchored atomic anchor installation (avoiding `/tmp` `EXDEV` and
//! symlink races), read-only compiled-bundle fallback for declarative distros
//! (such as NixOS and Alpine), and privilege-dropped per-user NSS management.

use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const REFRESH_TIMEOUT: Duration = Duration::from_mins(1);
const NSS_TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const MAX_CERT_BYTES: u64 = 1024 * 1024;
const MAX_BUNDLE_BYTES: u64 = 16 * 1024 * 1024;
const CA_COMMON_NAME: &str = "locald Development CA";

const TRUSTED_SYSTEM_BIN_DIRS: &[&str] = &[
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
    "/usr/local/sbin",
    "/usr/local/bin",
];

const TRUSTED_CERTUTIL_PATHS: &[&str] = &["/usr/bin/certutil", "/usr/local/bin/certutil"];

/// Canonical system CA anchor paths managed by `locald` across supported Linux distributions.
pub const CANONICAL_ANCHOR_PATHS: &[&str] = &[
    "/usr/local/share/ca-certificates/locald-rootCA.crt",
    "/etc/pki/ca-trust/source/anchors/locald-rootCA.pem",
    "/etc/ca-certificates/trust-source/anchors/locald-rootCA.crt",
    "/usr/share/pki/trust/anchors/locald-rootCA.pem",
];

/// Legacy paths written by `ca_injector` or older fallback code.
///
/// Entries at these paths are removed only after verifying the file is a regular
/// file containing an X.509 certificate whose subject Common Name is
/// `"locald Development CA"`.
const LEGACY_CA_INJECTOR_PATHS: &[&str] = &[
    "/usr/share/ca-certificates/locald-rootCA.crt",
    "/usr/share/ca-certificates/rootCA.crt",
    "/usr/share/ca-certificates/locald.crt",
    "/usr/local/share/ca-certificates/rootCA.crt",
    "/usr/local/share/ca-certificates/locald.crt",
    "/etc/pki/ca-trust/source/anchors/rootCA.crt",
    "/etc/ca-certificates/trust-source/anchors/rootCA.crt",
    "/usr/share/pki/trust/anchors/rootCA.crt",
];

const FALLBACK_COMPILED_BUNDLES: &[&str] =
    &["/etc/ssl/certs/ca-certificates.crt", "/etc/ssl/cert.pem"];

static ANCHOR_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Validated non-root Linux user identity owning locald Root CA and browser NSS state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxOwner {
    /// Numeric user ID from `/etc/passwd` (never `0`).
    pub uid: u32,
    /// Numeric primary group ID from `/etc/passwd` (never `0`).
    pub gid: u32,
    /// Account username from `/etc/passwd`.
    pub name: String,
    /// Absolute home directory from `/etc/passwd`.
    pub home: PathBuf,
}

impl LinuxOwner {
    /// Path to this user's locald certificates directory (`<home>/.locald/certs`).
    #[must_use]
    pub fn certs_dir(&self) -> PathBuf {
        self.home.join(".locald").join("certs")
    }
}

/// Resolve the invoking non-root user from `SUDO_UID`, `SUDO_GID`, and `SUDO_USER`,
/// cross-checking all three against `/etc/passwd`.
///
/// # Errors
///
/// Returns an error if any `SUDO_*` variable is missing or invalid, if the
/// resolved identity is `root` (`uid == 0`, `gid == 0`, or `name == "root"`),
/// or if `/etc/passwd` records do not agree across name and UID lookups.
#[allow(clippy::similar_names)]
pub fn resolve_sudo_owner() -> Result<LinuxOwner> {
    let sudo_uid = std::env::var("SUDO_UID").ok();
    let sudo_gid = std::env::var("SUDO_GID").ok();
    let sudo_user = std::env::var("SUDO_USER").ok();
    resolve_sudo_owner_from_values(
        sudo_uid.as_deref(),
        sudo_gid.as_deref(),
        sudo_user.as_deref(),
    )
}

#[allow(clippy::similar_names)]
fn resolve_sudo_owner_from_values(
    sudo_uid: Option<&str>,
    sudo_gid: Option<&str>,
    sudo_user: Option<&str>,
) -> Result<LinuxOwner> {
    let (Some(uid_str), Some(gid_str), Some(user_name)) = (sudo_uid, sudo_gid, sudo_user) else {
        bail!(
            "Could not identify the invoking non-root user (SUDO_UID, SUDO_GID, and SUDO_USER are required). Run this command with `sudo` from your non-root user account."
        );
    };

    let uid: u32 = uid_str
        .parse()
        .with_context(|| format!("Invalid SUDO_UID value: {uid_str:?}"))?;
    let gid: u32 = gid_str
        .parse()
        .with_context(|| format!("Invalid SUDO_GID value: {gid_str:?}"))?;

    if uid == 0 || gid == 0 || user_name.is_empty() || user_name == "root" {
        bail!(
            "locald standard-mode setup must be invoked via `sudo` from a non-root user account (got user={user_name:?}, uid={uid}, gid={gid})"
        );
    }

    let by_name = nix::unistd::User::from_name(user_name)
        .with_context(|| format!("Failed to look up user {user_name:?} in /etc/passwd"))?
        .with_context(|| format!("SUDO_USER {user_name:?} does not exist in /etc/passwd"))?;
    let by_uid = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .with_context(|| format!("Failed to look up uid {uid} in /etc/passwd"))?
        .with_context(|| format!("SUDO_UID {uid} does not exist in /etc/passwd"))?;

    if by_name.uid.as_raw() != uid
        || by_name.gid.as_raw() != gid
        || by_uid.name != user_name
        || by_uid.gid.as_raw() != gid
    {
        bail!(
            "Inconsistent sudo identity: SUDO_USER={user_name:?} SUDO_UID={uid} SUDO_GID={gid} does not match /etc/passwd (by_name: uid={} gid={}, by_uid: name={:?} gid={})",
            by_name.uid.as_raw(),
            by_name.gid.as_raw(),
            by_uid.name,
            by_uid.gid.as_raw()
        );
    }

    if !by_name.dir.is_absolute() {
        bail!(
            "User {user_name:?} has a non-absolute home directory in /etc/passwd: {}",
            by_name.dir.display()
        );
    }

    Ok(LinuxOwner {
        uid,
        gid,
        name: by_name.name,
        home: by_name.dir,
    })
}

/// Resolve the locald owner for diagnostic checks (`locald doctor`):
/// - When running as `root` (e.g. postflight inside `sudo locald admin setup`),
///   requires a validated `SUDO_*` identity.
/// - When running as a regular user, resolves the current effective UID from `/etc/passwd`.
///
/// # Errors
///
/// Returns an error if running as root without a valid `SUDO_*` identity or if
/// the effective user cannot be resolved from `/etc/passwd`.
pub fn resolve_current_or_sudo_owner() -> Result<LinuxOwner> {
    if nix::unistd::geteuid().is_root() {
        return resolve_sudo_owner();
    }

    let uid = nix::unistd::geteuid();
    let user = nix::unistd::User::from_uid(uid)
        .with_context(|| format!("Failed to look up uid {} in /etc/passwd", uid.as_raw()))?
        .with_context(|| format!("Current uid {} does not exist in /etc/passwd", uid.as_raw()))?;

    if !user.dir.is_absolute() {
        bail!(
            "User {:?} has a non-absolute home directory in /etc/passwd: {}",
            user.name,
            user.dir.display()
        );
    }

    Ok(LinuxOwner {
        uid: user.uid.as_raw(),
        gid: user.gid.as_raw(),
        name: user.name,
        home: user.dir,
    })
}

/// A supported mutable Linux distribution system trust store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxTrustStore {
    /// Human-readable distribution family name (e.g. `"Debian/Ubuntu"`).
    pub family: &'static str,
    /// Directory containing local trust anchors.
    pub anchor_dir: PathBuf,
    /// Canonical anchor file path managed by locald.
    pub anchor_path: PathBuf,
    /// Executable name of the distro refresh command (resolved from trusted paths).
    pub refresh_program: &'static str,
    /// Arguments passed to the distro refresh command.
    pub refresh_args: &'static [&'static str],
    /// Compiled system CA bundle updated by the refresh command.
    pub compiled_bundle: PathBuf,
    /// Package install hint for `certutil` on this distro family.
    pub nss_package_hint: &'static str,
}

/// Readiness of the locald Root CA in the Linux system trust store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxTrustReadiness {
    /// Exact DER match in anchor + compiled bundle (mutable store), or in a
    /// standard compiled system CA bundle (declarative/read-only distro).
    Ready,
    /// A known mutable store exists, but the locald anchor file is absent.
    MissingAnchor,
    /// The anchor file exists, but holds a different certificate.
    MismatchedAnchor,
    /// The anchor file matches, but the compiled system bundle does not yet
    /// include the certificate.
    BundleNotUpdated,
    /// No known mutable anchor directory exists and no standard compiled
    /// system bundle contains the certificate.
    UnsupportedStore,
}

/// Readiness of the locald Root CA in existing per-user browser NSS databases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NssTrustStatus {
    /// No user-owned browser NSS databases exist on this machine.
    NoDatabases,
    /// All existing user-owned NSS databases trust the exact Root CA.
    Ready {
        /// Number of verified NSS databases.
        database_count: usize,
    },
    /// Existing NSS databases were found, but `certutil` is not installed.
    CertutilMissing {
        /// Number of discovered NSS databases that could not be inspected.
        database_count: usize,
    },
    /// One or more existing NSS databases do not trust the current Root CA.
    MissingOrMismatched {
        /// Total discovered NSS databases.
        total_databases: usize,
        /// Paths of NSS database directories missing or mismatching the CA.
        untrusted_databases: Vec<PathBuf>,
    },
}

/// Result of a best-effort per-user browser NSS synchronization pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NssSyncOutcome {
    /// No user-owned browser NSS databases exist on this machine.
    NoDatabases,
    /// Existing NSS databases were found, but `certutil` is not installed.
    CertutilMissing {
        /// Number of discovered NSS databases.
        database_count: usize,
    },
    /// Synchronization ran against discovered NSS databases.
    Synced {
        /// Number of NSS databases updated successfully.
        synced: usize,
        /// Per-database non-fatal error messages.
        failed: Vec<(PathBuf, String)>,
    },
}

#[derive(Debug)]
struct CommandOutput {
    success: bool,
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

trait CommandRunner {
    fn run(&self, command: &mut Command, timeout: Duration, label: &str) -> Result<CommandOutput>;
}

struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    #[allow(clippy::disallowed_methods)]
    fn run(&self, command: &mut Command, timeout: Duration, label: &str) -> Result<CommandOutput> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let barrier = crate::process_spawn::ProcessSpawnBarrier::global();
        let permit = barrier.enter_spawn();
        let child = command.spawn();
        drop(permit);
        let mut child = child.with_context(|| format!("could not spawn {label}"))?;

        let pipes = (|| -> Result<_> {
            let stdout_pipe = child
                .stdout
                .take()
                .with_context(|| format!("missing {label} stdout"))?;
            let stderr_pipe = child
                .stderr
                .take()
                .with_context(|| format!("missing {label} stderr"))?;
            for descriptor in [
                &stdout_pipe as &dyn std::os::fd::AsFd,
                &stderr_pipe as &dyn std::os::fd::AsFd,
            ] {
                let flags = nix::fcntl::fcntl(descriptor.as_fd(), nix::fcntl::FcntlArg::F_GETFL)?;
                nix::fcntl::fcntl(
                    descriptor.as_fd(),
                    nix::fcntl::FcntlArg::F_SETFL(
                        nix::fcntl::OFlag::from_bits_truncate(flags)
                            | nix::fcntl::OFlag::O_NONBLOCK,
                    ),
                )?;
            }
            Ok((stdout_pipe, stderr_pipe))
        })();

        let (mut stdout_pipe, mut stderr_pipe) = match pipes {
            Ok(pipes) => pipes,
            Err(cause) => {
                cleanup_owned_child(&mut child).with_context(|| {
                    format!("{label} pipe setup failed ({cause:#}); owned-child cleanup failed")
                })?;
                return Err(cause);
            }
        };

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Err(error) = drain(&mut stdout_pipe, &mut stdout, label)
                .and_then(|()| drain(&mut stderr_pipe, &mut stderr, label))
            {
                break Err(error);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Err(error) => {
                    break Err(
                        anyhow::Error::new(error).context(format!("could not wait for {label}"))
                    );
                }
                Ok(None) if Instant::now() >= deadline => {
                    break Err(anyhow::anyhow!(
                        "{label} timed out after {} seconds",
                        timeout.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            }
        };

        if let Err(cause) = &status {
            cleanup_owned_child(&mut child).with_context(|| {
                format!(
                    "{label} failed ({cause:#}); cleanup failed for owned PID {}",
                    child.id()
                )
            })?;
        }

        let status = status?;
        drain(&mut stdout_pipe, &mut stdout, label)?;
        drain(&mut stderr_pipe, &mut stderr, label)?;

        Ok(CommandOutput {
            success: status.success(),
            code: status.code(),
            stdout,
            stderr,
        })
    }
}

#[allow(clippy::disallowed_methods)]
fn cleanup_owned_child(child: &mut std::process::Child) -> Result<()> {
    // Always terminate the entire owned process group (PGID == child.id() via
    // `process_group(0)`) so descendant hooks spawned by tools such as
    // `update-ca-certificates` cannot outlive a timed-out or failed refresh.
    let pgid_error = match i32::try_from(child.id()) {
        Ok(pgid) if pgid > 0 => {
            match nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid),
                nix::sys::signal::Signal::SIGKILL,
            ) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => None,
                Err(error) => Some(anyhow::Error::new(error)),
            }
        }
        _ => None,
    };

    if !matches!(child.try_wait(), Ok(Some(_)))
        && let Err(error) = child.kill()
        && !matches!(child.try_wait(), Ok(Some(_)))
    {
        return Err(error).context("could not terminate owned child; no blocking wait attempted");
    }

    if let Some(error) = pgid_error {
        // Still attempt bounded reaping of the direct child before reporting
        // the process-group signal error.
        let _reap = reap_owned_child(child);
        return Err(error).context("could not terminate owned child process group");
    }

    reap_owned_child(child)
}

#[allow(clippy::disallowed_methods)]
fn reap_owned_child(child: &mut std::process::Child) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child
            .try_wait()
            .context("could not reap terminated owned child")?
        {
            Some(_) => return Ok(()),
            None if Instant::now() >= deadline => {
                bail!("owned child did not become reapable within the one-second cleanup deadline")
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn drain(pipe: &mut impl std::io::Read, output: &mut Vec<u8>, label: &str) -> Result<()> {
    let mut buffer = [0; 8192];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                if count > OUTPUT_LIMIT.saturating_sub(output.len()) {
                    bail!("{label} exceeded its output limit");
                }
                output.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
}

fn canonical_stores() -> Vec<LinuxTrustStore> {
    vec![
        LinuxTrustStore {
            family: "Debian/Ubuntu",
            anchor_dir: PathBuf::from("/usr/local/share/ca-certificates"),
            anchor_path: PathBuf::from("/usr/local/share/ca-certificates/locald-rootCA.crt"),
            refresh_program: "update-ca-certificates",
            refresh_args: &[],
            compiled_bundle: PathBuf::from("/etc/ssl/certs/ca-certificates.crt"),
            nss_package_hint: "sudo apt install libnss3-tools",
        },
        LinuxTrustStore {
            family: "Fedora/RHEL",
            anchor_dir: PathBuf::from("/etc/pki/ca-trust/source/anchors"),
            anchor_path: PathBuf::from("/etc/pki/ca-trust/source/anchors/locald-rootCA.pem"),
            refresh_program: "update-ca-trust",
            refresh_args: &["extract"],
            compiled_bundle: PathBuf::from("/etc/pki/tls/certs/ca-bundle.crt"),
            nss_package_hint: "sudo dnf install nss-tools",
        },
        LinuxTrustStore {
            family: "Arch/Manjaro",
            anchor_dir: PathBuf::from("/etc/ca-certificates/trust-source/anchors"),
            anchor_path: PathBuf::from(
                "/etc/ca-certificates/trust-source/anchors/locald-rootCA.crt",
            ),
            refresh_program: "trust",
            refresh_args: &["extract-compat"],
            compiled_bundle: PathBuf::from("/etc/ca-certificates/extracted/tls-ca-bundle.pem"),
            nss_package_hint: "sudo pacman -S nss",
        },
        LinuxTrustStore {
            family: "openSUSE/SLES",
            anchor_dir: PathBuf::from("/usr/share/pki/trust/anchors"),
            anchor_path: PathBuf::from("/usr/share/pki/trust/anchors/locald-rootCA.pem"),
            refresh_program: "update-ca-certificates",
            refresh_args: &[],
            compiled_bundle: PathBuf::from("/var/lib/ca-certificates/ca-bundle.pem"),
            nss_package_hint: "sudo zypper install mozilla-nss-tools",
        },
    ]
}

fn resolve_trusted_tool(program: &str, search_dirs: &[&str]) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.is_absolute() {
        return is_executable_file(path).then(|| path.to_path_buf());
    }

    for dir in search_dirs {
        let candidate = Path::new(dir).join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.mode() & 0o111 != 0))
}

/// Detect the active mutable Linux distribution trust store in deterministic order.
///
/// Returns `None` on declarative or read-only distributions (such as NixOS or
/// minimal Alpine hosts) where none of the canonical mutable anchor directories exist.
#[must_use]
pub fn detect_store() -> Option<LinuxTrustStore> {
    detect_store_in(&canonical_stores(), TRUSTED_SYSTEM_BIN_DIRS)
}

fn detect_store_in(stores: &[LinuxTrustStore], bin_dirs: &[&str]) -> Option<LinuxTrustStore> {
    // First prefer a store whose anchor directory AND refresh tool both exist.
    for store in stores {
        if std::fs::metadata(&store.anchor_dir).is_ok_and(|meta| meta.is_dir())
            && resolve_trusted_tool(store.refresh_program, bin_dirs).is_some()
        {
            return Some(store.clone());
        }
    }
    // Otherwise fall back to the first store whose anchor directory exists so
    // setup can surface an actionable error about the missing refresh tool.
    stores
        .iter()
        .find(|store| std::fs::metadata(&store.anchor_dir).is_ok_and(|meta| meta.is_dir()))
        .cloned()
}

/// Return a distribution-appropriate command hint for installing `certutil`.
#[must_use]
pub fn nss_install_hint() -> &'static str {
    detect_store().map_or(
        "install libnss3-tools (Debian/Ubuntu), nss-tools (Fedora/RHEL), or nss (Arch)",
        |store| store.nss_package_hint,
    )
}

fn read_and_validate_ca_cert(cert_path: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let pem_bytes = crate::cert::read_regular_file_no_follow(cert_path, MAX_CERT_BYTES)?;
    let parsed_pem = pem::parse(&pem_bytes)
        .with_context(|| format!("Failed to parse PEM certificate {}", cert_path.display()))?;
    if parsed_pem.tag() != "CERTIFICATE" {
        bail!(
            "Expected CERTIFICATE PEM block in {}, found {}",
            cert_path.display(),
            parsed_pem.tag()
        );
    }
    let (_, x509) =
        x509_parser::parse_x509_certificate(parsed_pem.contents()).map_err(|error| {
            anyhow::anyhow!("Invalid X.509 certificate {}: {error}", cert_path.display())
        })?;
    if !x509.tbs_certificate.is_ca() {
        bail!(
            "Certificate {} is not a CA certificate",
            cert_path.display()
        );
    }
    let der = parsed_pem.into_contents();
    Ok((pem_bytes, der))
}

fn read_bounded_bundle(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to open CA bundle {}", path.display()));
        }
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("Failed to inspect CA bundle {}", path.display()))?;
    if !metadata.is_file() {
        bail!("CA bundle path is not a regular file: {}", path.display());
    }
    if metadata.len() > MAX_BUNDLE_BYTES {
        bail!(
            "CA bundle {} exceeds safety limit of {MAX_BUNDLE_BYTES} bytes",
            path.display()
        );
    }
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_BUNDLE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Failed to read CA bundle {}", path.display()))?;
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        bail!(
            "CA bundle {} exceeds safety limit of {MAX_BUNDLE_BYTES} bytes",
            path.display()
        );
    }
    Ok(Some(bytes))
}

fn bundle_contains_der(bundle_path: &Path, expected_der: &[u8]) -> Result<bool> {
    let Some(bytes) = read_bounded_bundle(bundle_path)? else {
        return Ok(false);
    };
    let blocks = pem::parse_many(&bytes).with_context(|| {
        format!(
            "Failed to parse PEM blocks in CA bundle {}",
            bundle_path.display()
        )
    })?;
    Ok(blocks
        .iter()
        .any(|block| block.tag() == "CERTIFICATE" && block.contents() == expected_der))
}

fn fallback_bundle_paths(ssl_cert_file: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(value) = ssl_cert_file {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            paths.push(path);
        }
    }
    for path in FALLBACK_COMPILED_BUNDLES {
        let path = PathBuf::from(path);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Inspect Linux system trust readiness for `cert_path` without modifying host state.
///
/// # Errors
///
/// Returns an error if `cert_path` cannot be safely read/parsed as a CA certificate,
/// if an existing anchor path is unsafe (for example, a symlink), or if reading a
/// compiled system bundle fails unexpectedly.
pub fn probe_system_trust(cert_path: &Path) -> Result<LinuxTrustReadiness> {
    let ssl_cert_file = std::env::var_os("SSL_CERT_FILE");
    let fallback_bundles = fallback_bundle_paths(ssl_cert_file.as_deref());
    probe_system_trust_in(
        cert_path,
        &canonical_stores(),
        TRUSTED_SYSTEM_BIN_DIRS,
        &fallback_bundles,
    )
}

fn probe_system_trust_in(
    cert_path: &Path,
    stores: &[LinuxTrustStore],
    bin_dirs: &[&str],
    fallback_bundles: &[PathBuf],
) -> Result<LinuxTrustReadiness> {
    let (_, expected_der) = read_and_validate_ca_cert(cert_path)?;

    if let Some(store) = detect_store_in(stores, bin_dirs) {
        match std::fs::symlink_metadata(&store.anchor_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LinuxTrustReadiness::MissingAnchor);
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to inspect anchor {}", store.anchor_path.display())
                });
            }
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                bail!(
                    "System CA anchor path is not a regular file: {}",
                    store.anchor_path.display()
                );
            }
            Ok(_) => {}
        }

        let anchor_bytes =
            crate::cert::read_regular_file_no_follow(&store.anchor_path, MAX_CERT_BYTES)?;
        let anchor_matches = pem::parse(&anchor_bytes)
            .is_ok_and(|block| block.tag() == "CERTIFICATE" && block.contents() == expected_der);
        if !anchor_matches {
            return Ok(LinuxTrustReadiness::MismatchedAnchor);
        }

        if bundle_contains_der(&store.compiled_bundle, &expected_der)? {
            return Ok(LinuxTrustReadiness::Ready);
        }
        return Ok(LinuxTrustReadiness::BundleNotUpdated);
    }

    // Declarative / read-only distro fallback (e.g. NixOS, Alpine):
    // verify exact DER membership directly in a standard compiled CA bundle.
    for bundle in fallback_bundles {
        if bundle_contains_der(bundle, &expected_der)? {
            return Ok(LinuxTrustReadiness::Ready);
        }
    }

    Ok(LinuxTrustReadiness::UnsupportedStore)
}

#[allow(clippy::disallowed_methods)]
fn atomic_install_anchor(
    anchor_dir: &Path,
    anchor_path: &Path,
    pem_bytes: &[u8],
    owner: Option<(u32, u32)>,
) -> Result<()> {
    let anchor_name = anchor_path
        .file_name()
        .with_context(|| format!("Anchor path has no file name: {}", anchor_path.display()))?;
    let canonical_dir = std::fs::canonicalize(anchor_dir).with_context(|| {
        format!(
            "Failed to canonicalize trust anchor directory {}",
            anchor_dir.display()
        )
    })?;
    let dir_fd = nix::fcntl::open(
        &canonical_dir,
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .with_context(|| {
        format!(
            "Failed to open trust anchor directory {}",
            canonical_dir.display()
        )
    })?;

    match nix::sys::stat::fstatat(
        &dir_fd,
        anchor_name,
        nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(stat)
            if !nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode)
                .contains(nix::sys::stat::SFlag::S_IFREG) =>
        {
            bail!(
                "System CA anchor path is not a regular file: {}",
                anchor_path.display()
            );
        }
        Ok(_) | Err(nix::errno::Errno::ENOENT) => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!("Failed to inspect trust anchor {}", anchor_path.display())
            });
        }
    }

    let sequence = ANCHOR_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(
        ".{}.tmp.{}.{}",
        anchor_name.to_string_lossy(),
        std::process::id(),
        sequence
    );
    let temp_fd = nix::fcntl::openat(
        &dir_fd,
        temp_name.as_str(),
        nix::fcntl::OFlag::O_WRONLY
            | nix::fcntl::OFlag::O_CREAT
            | nix::fcntl::OFlag::O_EXCL
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .with_context(|| {
        format!(
            "Failed to create temporary trust anchor in {}",
            canonical_dir.display()
        )
    })?;

    let mut file = File::from(temp_fd);
    let publish = (|| -> Result<()> {
        file.write_all(pem_bytes)?;
        if let Some((uid, gid)) = owner {
            nix::unistd::fchown(
                &file,
                Some(nix::unistd::Uid::from_raw(uid)),
                Some(nix::unistd::Gid::from_raw(gid)),
            )?;
        }
        nix::sys::stat::fchmod(&file, nix::sys::stat::Mode::from_bits_truncate(0o644))?;
        file.sync_all()?;
        nix::fcntl::renameat(&dir_fd, temp_name.as_str(), &dir_fd, anchor_name)
            .with_context(|| format!("Failed to publish {}", anchor_path.display()))?;
        nix::unistd::fsync(&dir_fd)
            .with_context(|| format!("Failed to sync {}", canonical_dir.display()))?;
        Ok(())
    })();

    if publish.is_err() {
        let _unlink = nix::unistd::unlinkat(
            &dir_fd,
            temp_name.as_str(),
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        );
    }

    publish
}

fn is_locald_ca_cert_file(path: &Path) -> bool {
    let Ok(bytes) = crate::cert::read_regular_file_no_follow(path, MAX_CERT_BYTES) else {
        return false;
    };
    let Ok(parsed_pem) = pem::parse(&bytes) else {
        return false;
    };
    if parsed_pem.tag() != "CERTIFICATE" {
        return false;
    }
    let Ok((_, x509)) = x509_parser::parse_x509_certificate(parsed_pem.contents()) else {
        return false;
    };
    x509.subject()
        .iter_common_name()
        .next()
        .and_then(|name| name.as_str().ok())
        == Some(CA_COMMON_NAME)
}

fn unlink_regular_file_if_present(path: &Path, ignore_rofs: bool) -> Result<bool> {
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let Some(name) = path.file_name() else {
        return Ok(false);
    };
    let canonical_parent = match std::fs::canonicalize(parent) {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to canonicalize parent directory {}",
                    parent.display()
                )
            });
        }
    };
    let dir_fd = match nix::fcntl::open(
        &canonical_parent,
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(nix::errno::Errno::ENOENT) => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to open {}", canonical_parent.display()));
        }
    };

    match nix::sys::stat::fstatat(&dir_fd, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(nix::errno::Errno::ENOENT) => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to inspect {}", path.display()));
        }
        Ok(stat) => {
            if !nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode)
                .contains(nix::sys::stat::SFlag::S_IFREG)
            {
                bail!("Refusing to remove non-regular file {}", path.display());
            }
        }
    }

    match nix::unistd::unlinkat(&dir_fd, name, nix::unistd::UnlinkatFlags::NoRemoveDir) {
        Ok(()) => {
            let _sync = nix::unistd::fsync(&dir_fd);
            Ok(true)
        }
        Err(nix::errno::Errno::ENOENT) => Ok(false),
        Err(nix::errno::Errno::EROFS) if ignore_rofs => Ok(false),
        Err(error) => Err(error).with_context(|| format!("Failed to remove {}", path.display())),
    }
}

fn cleanup_legacy_ca_injector_anchors(
    legacy_paths: &[&Path],
    active_anchor: Option<&Path>,
) -> Result<bool> {
    let mut removed_any = false;
    for path in legacy_paths {
        if active_anchor == Some(*path) {
            continue;
        }
        if is_locald_ca_cert_file(path) && unlink_regular_file_if_present(path, true)? {
            removed_any = true;
        }
    }
    Ok(removed_any)
}

#[allow(clippy::disallowed_methods)]
fn run_store_refresh(
    store: &LinuxTrustStore,
    bin_dirs: &[&str],
    runner: &impl CommandRunner,
) -> Result<()> {
    let program_path =
        resolve_trusted_tool(store.refresh_program, bin_dirs).with_context(|| {
            format!(
                "Could not find {} in trusted system paths for {} trust store",
                store.refresh_program, store.family
            )
        })?;
    let mut command = Command::new(&program_path);
    command.args(store.refresh_args);
    command.env_remove("LD_LIBRARY_PATH");
    let output = runner.run(&mut command, REFRESH_TIMEOUT, store.refresh_program)?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!(
            "{} failed (exit {:?}): {detail}",
            store.refresh_program,
            output.code
        );
    }
    Ok(())
}

/// Install `cert_path` into the Linux system trust store and verify that the
/// compiled system bundle accepts the exact certificate.
///
/// On declarative distributions (such as NixOS or read-only Alpine hosts) where
/// no mutable anchor directory exists, succeeds when the compiled system bundle
/// already contains the exact certificate and fails closed with actionable
/// configuration guidance otherwise.
///
/// # Errors
///
/// Returns an error if `cert_path` is invalid, no supported store is available
/// and the certificate is not trusted in any compiled bundle, anchor installation
/// fails, the distro refresh command fails or times out, or post-install
/// verification does not reach [`LinuxTrustReadiness::Ready`].
pub fn install_system_trust(cert_path: &Path) -> Result<()> {
    let ssl_cert_file = std::env::var_os("SSL_CERT_FILE");
    let fallback_bundles = fallback_bundle_paths(ssl_cert_file.as_deref());
    let legacy_paths: Vec<&Path> = LEGACY_CA_INJECTOR_PATHS.iter().map(Path::new).collect();
    let anchor_owner = nix::unistd::geteuid().is_root().then_some((0, 0));
    install_system_trust_with(
        cert_path,
        &canonical_stores(),
        TRUSTED_SYSTEM_BIN_DIRS,
        &fallback_bundles,
        &legacy_paths,
        anchor_owner,
        &SystemCommandRunner,
    )
}

fn install_system_trust_with(
    cert_path: &Path,
    stores: &[LinuxTrustStore],
    bin_dirs: &[&str],
    fallback_bundles: &[PathBuf],
    legacy_paths: &[&Path],
    anchor_owner: Option<(u32, u32)>,
    runner: &impl CommandRunner,
) -> Result<()> {
    let (pem_bytes, _) = read_and_validate_ca_cert(cert_path)?;

    let Some(store) = detect_store_in(stores, bin_dirs) else {
        if probe_system_trust_in(cert_path, stores, bin_dirs, fallback_bundles)?
            == LinuxTrustReadiness::Ready
        {
            return Ok(());
        }
        bail!(
            "No supported mutable Linux trust store was detected, and {} is not trusted in the system CA bundle. Add {} to your distribution's system trust configuration (for example, `security.pki.certificateFiles` on NixOS) and re-run `sudo locald admin setup`.",
            cert_path.display(),
            cert_path.display()
        );
    };

    atomic_install_anchor(
        &store.anchor_dir,
        &store.anchor_path,
        &pem_bytes,
        anchor_owner,
    )?;
    let _ = cleanup_legacy_ca_injector_anchors(legacy_paths, Some(&store.anchor_path))?;
    run_store_refresh(&store, bin_dirs, runner)?;

    match probe_system_trust_in(cert_path, stores, bin_dirs, fallback_bundles)? {
        LinuxTrustReadiness::Ready => Ok(()),
        state => bail!(
            "Installed {} into {} trust store ({}), but post-install verification reported {state:?}",
            cert_path.display(),
            store.family,
            store.anchor_path.display()
        ),
    }
}

/// Remove locald's system trust-store anchor(s) and refresh any modified Linux
/// trust store. Idempotent when no anchor files are present.
///
/// # Errors
///
/// Returns an error if an anchor path is unsafe or cannot be removed, or if the
/// distro trust-store refresh command fails.
pub fn uninstall_system_trust() -> Result<()> {
    let legacy_paths: Vec<&Path> = LEGACY_CA_INJECTOR_PATHS.iter().map(Path::new).collect();
    uninstall_system_trust_with(
        &canonical_stores(),
        TRUSTED_SYSTEM_BIN_DIRS,
        &legacy_paths,
        &SystemCommandRunner,
    )
}

fn uninstall_system_trust_with(
    stores: &[LinuxTrustStore],
    bin_dirs: &[&str],
    legacy_paths: &[&Path],
    runner: &impl CommandRunner,
) -> Result<()> {
    let removed_legacy = cleanup_legacy_ca_injector_anchors(legacy_paths, None)?;
    let mut refreshed_any = false;

    for store in stores {
        if !std::fs::metadata(&store.anchor_dir).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let removed_canonical = unlink_regular_file_if_present(&store.anchor_path, false)?;
        if removed_canonical || (removed_legacy && !refreshed_any) {
            run_store_refresh(store, bin_dirs, runner)?;
            refreshed_any = true;
        }
    }

    Ok(())
}

/// Discover existing user-owned browser NSS database directories containing `cert9.db`.
///
/// Never creates directories. Skips symlinks and directories not owned by `owner.uid`.
#[must_use]
pub fn discover_user_nss_dirs(owner: &LinuxOwner) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let home = &owner.home;

    // Direct Chromium / Snap / Flatpak shared NSS DBs
    candidates.push(home.join(".pki").join("nssdb"));
    candidates.push(
        home.join("snap")
            .join("chromium")
            .join("current")
            .join(".pki")
            .join("nssdb"),
    );
    candidates.push(
        home.join("snap")
            .join("brave")
            .join("current")
            .join(".pki")
            .join("nssdb"),
    );
    candidates.push(
        home.join(".var")
            .join("app")
            .join("org.chromium.Chromium")
            .join(".pki")
            .join("nssdb"),
    );

    // Firefox profile parent directories (native, Snap, Flatpak)
    let firefox_parents = [
        home.join(".mozilla").join("firefox"),
        home.join("snap")
            .join("firefox")
            .join("common")
            .join(".mozilla")
            .join("firefox"),
        home.join(".var")
            .join("app")
            .join("org.mozilla.firefox")
            .join(".mozilla")
            .join("firefox"),
    ];

    for parent in firefox_parents {
        if let Ok(entries) = std::fs::read_dir(&parent) {
            for entry in entries.flatten() {
                candidates.push(entry.path());
            }
        }
    }

    let mut seen_inodes = BTreeSet::new();
    let mut discovered = Vec::new();

    for dir in candidates {
        let Ok(dir_meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() || dir_meta.uid() != owner.uid {
            continue;
        }
        let cert_db = dir.join("cert9.db");
        let Ok(db_meta) = std::fs::symlink_metadata(&cert_db) else {
            continue;
        };
        if db_meta.file_type().is_symlink() || !db_meta.is_file() || db_meta.uid() != owner.uid {
            continue;
        }
        if seen_inodes.insert((dir_meta.dev(), dir_meta.ino())) {
            discovered.push(dir);
        }
    }

    discovered
}

#[allow(clippy::disallowed_methods)]
fn build_certutil_command(certutil_path: &Path, owner: &LinuxOwner) -> Command {
    let mut cmd = Command::new(certutil_path);
    cmd.env("HOME", &owner.home);
    cmd.env_remove("LD_LIBRARY_PATH");
    if nix::unistd::geteuid().is_root() {
        // `CommandExt::uid` also calls `setgroups(0, NULL)` in the child process,
        // dropping all supplementary root groups automatically.
        cmd.uid(owner.uid);
        cmd.gid(owner.gid);
    }
    cmd
}

fn find_certutil(certutil_paths: &[&str]) -> Option<PathBuf> {
    certutil_paths
        .iter()
        .map(Path::new)
        .find(|path| is_executable_file(path))
        .map(Path::to_path_buf)
}

fn nss_list_shows_ssl_ca_trust(list_output: &[u8]) -> bool {
    let text = String::from_utf8_lossy(list_output);
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(CA_COMMON_NAME) else {
            continue;
        };
        let attrs = rest.trim();
        let Some(ssl_col) = attrs.split(',').next() else {
            continue;
        };
        if ssl_col.contains('C') {
            return true;
        }
    }
    false
}

/// Inspect existing user-owned browser NSS databases for exact `cert_path` trust.
///
/// # Errors
///
/// Returns an error if `cert_path` cannot be safely read or parsed, or if a
/// `certutil` invocation fails unexpectedly (e.g. spawn or timeout failure).
pub fn probe_user_nss(cert_path: &Path, owner: &LinuxOwner) -> Result<NssTrustStatus> {
    probe_user_nss_with(
        cert_path,
        owner,
        TRUSTED_CERTUTIL_PATHS,
        &SystemCommandRunner,
    )
}

fn probe_user_nss_with(
    cert_path: &Path,
    owner: &LinuxOwner,
    certutil_paths: &[&str],
    runner: &impl CommandRunner,
) -> Result<NssTrustStatus> {
    let dbs = discover_user_nss_dirs(owner);
    if dbs.is_empty() {
        return Ok(NssTrustStatus::NoDatabases);
    }

    let Some(certutil_path) = find_certutil(certutil_paths) else {
        return Ok(NssTrustStatus::CertutilMissing {
            database_count: dbs.len(),
        });
    };

    let (_, expected_der) = read_and_validate_ca_cert(cert_path)?;
    let mut untrusted = Vec::new();

    for db in &dbs {
        let db_arg = format!("sql:{}", db.display());

        let mut export_cmd = build_certutil_command(&certutil_path, owner);
        export_cmd.args(["-L", "-d", &db_arg, "-n", CA_COMMON_NAME, "-a"]);
        let export_out = runner.run(&mut export_cmd, NSS_TIMEOUT, "certutil")?;

        let cert_matches = export_out.success
            && pem::parse(&export_out.stdout).is_ok_and(|block| {
                block.tag() == "CERTIFICATE" && block.contents() == expected_der
            });
        if !cert_matches {
            untrusted.push(db.clone());
            continue;
        }

        let mut list_cmd = build_certutil_command(&certutil_path, owner);
        list_cmd.args(["-L", "-d", &db_arg]);
        let list_out = runner.run(&mut list_cmd, NSS_TIMEOUT, "certutil")?;
        if !list_out.success || !nss_list_shows_ssl_ca_trust(&list_out.stdout) {
            untrusted.push(db.clone());
        }
    }

    if untrusted.is_empty() {
        Ok(NssTrustStatus::Ready {
            database_count: dbs.len(),
        })
    } else {
        Ok(NssTrustStatus::MissingOrMismatched {
            total_databases: dbs.len(),
            untrusted_databases: untrusted,
        })
    }
}

/// Synchronize `cert_path` into existing user-owned browser NSS databases.
///
/// Drops privileges to `(owner.uid, owner.gid)` when running as root so setup
/// never creates root-owned files in the user's home directory.
///
/// # Errors
///
/// Returns an error only if `cert_path` itself is unreadable or invalid.
/// Missing `certutil` or per-database `certutil` errors are reported inside
/// [`NssSyncOutcome`] so core system setup stays non-blocking.
pub fn sync_user_nss(cert_path: &Path, owner: &LinuxOwner) -> Result<NssSyncOutcome> {
    sync_user_nss_with(
        cert_path,
        owner,
        TRUSTED_CERTUTIL_PATHS,
        &SystemCommandRunner,
    )
}

fn sync_user_nss_with(
    cert_path: &Path,
    owner: &LinuxOwner,
    certutil_paths: &[&str],
    runner: &impl CommandRunner,
) -> Result<NssSyncOutcome> {
    let _ = read_and_validate_ca_cert(cert_path)?;
    let dbs = discover_user_nss_dirs(owner);
    if dbs.is_empty() {
        return Ok(NssSyncOutcome::NoDatabases);
    }

    let Some(certutil_path) = find_certutil(certutil_paths) else {
        return Ok(NssSyncOutcome::CertutilMissing {
            database_count: dbs.len(),
        });
    };

    let mut synced = 0;
    let mut failed = Vec::new();

    for db in dbs {
        let db_arg = format!("sql:{}", db.display());

        // Remove any existing locald entry first so re-runs replace stale material cleanly.
        let mut del_cmd = build_certutil_command(&certutil_path, owner);
        del_cmd.args(["-D", "-d", &db_arg, "-n", CA_COMMON_NAME]);
        let _del = runner.run(&mut del_cmd, NSS_TIMEOUT, "certutil");

        let mut add_cmd = build_certutil_command(&certutil_path, owner);
        add_cmd.args(["-A", "-d", &db_arg, "-n", CA_COMMON_NAME, "-t", "C,,", "-i"]);
        add_cmd.arg(cert_path);

        match runner.run(&mut add_cmd, NSS_TIMEOUT, "certutil") {
            Ok(out) if out.success => synced += 1,
            Ok(out) => {
                let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
                failed.push((
                    db,
                    format!("certutil -A exited with {:?}: {detail}", out.code),
                ));
            }
            Err(error) => {
                failed.push((db, format!("{error:#}")));
            }
        }
    }

    Ok(NssSyncOutcome::Synced { synced, failed })
}

/// Best-effort removal of the locald CA entry from existing user-owned browser
/// NSS databases during teardown.
pub fn uninstall_user_nss(owner: &LinuxOwner) {
    uninstall_user_nss_with(owner, TRUSTED_CERTUTIL_PATHS, &SystemCommandRunner);
}

fn uninstall_user_nss_with(
    owner: &LinuxOwner,
    certutil_paths: &[&str],
    runner: &impl CommandRunner,
) {
    let dbs = discover_user_nss_dirs(owner);
    if dbs.is_empty() {
        return;
    }

    let Some(certutil_path) = find_certutil(certutil_paths) else {
        return;
    };

    for db in dbs {
        let db_arg = format!("sql:{}", db.display());
        let mut del_cmd = build_certutil_command(&certutil_path, owner);
        del_cmd.args(["-D", "-d", &db_arg, "-n", CA_COMMON_NAME]);
        let _del = runner.run(&mut del_cmd, NSS_TIMEOUT, "certutil");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::sync::Mutex;

    fn unique_temp_dir() -> PathBuf {
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let dir = base.join(format!("locald-linux-trust-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn make_fake_executable(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write fake executable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake executable");
        path
    }

    fn generate_test_ca(dir: &Path) -> PathBuf {
        let res = crate::cert::repair_root_ca_in_dir(
            dir,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect("generate test root CA");
        res.paths.cert_path
    }

    fn generate_non_locald_ca_pem(cn: &str) -> String {
        let mut params = rcgen::CertificateParams::default();
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, cn);
        params.distinguished_name = dn;
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        let key = rcgen::KeyPair::generate().expect("generate key");
        params.self_signed(&key).expect("self sign").pem()
    }

    struct MockRunner {
        calls: Mutex<Vec<Vec<String>>>,
        handler: Box<dyn Fn(&[String]) -> Result<CommandOutput> + Send + Sync>,
    }

    impl MockRunner {
        fn new(
            handler: impl Fn(&[String]) -> Result<CommandOutput> + Send + Sync + 'static,
        ) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                handler: Box::new(handler),
            }
        }

        fn recorded_calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().expect("lock calls").clone()
        }
    }

    impl CommandRunner for MockRunner {
        fn run(
            &self,
            command: &mut Command,
            _timeout: Duration,
            _label: &str,
        ) -> Result<CommandOutput> {
            let mut argv = vec![command.get_program().to_string_lossy().into_owned()];
            for arg in command.get_args() {
                argv.push(arg.to_string_lossy().into_owned());
            }
            self.calls.lock().expect("lock calls").push(argv.clone());
            (self.handler)(&argv)
        }
    }

    fn ok_output(stdout: impl Into<Vec<u8>>) -> CommandOutput {
        CommandOutput {
            success: true,
            code: Some(0),
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    fn err_output(code: i32, stderr: impl Into<Vec<u8>>) -> CommandOutput {
        CommandOutput {
            success: false,
            code: Some(code),
            stdout: Vec::new(),
            stderr: stderr.into(),
        }
    }

    fn make_synthetic_store(
        root: &Path,
        family: &'static str,
        refresh: &'static str,
    ) -> LinuxTrustStore {
        let anchor_dir = root.join(format!("anchors-{family}"));
        std::fs::create_dir_all(&anchor_dir).expect("create anchor dir");
        LinuxTrustStore {
            family,
            anchor_path: anchor_dir.join("locald-rootCA.crt"),
            anchor_dir,
            refresh_program: refresh,
            refresh_args: &[],
            compiled_bundle: root.join(format!("bundle-{family}.crt")),
            nss_package_hint: "sudo apt install libnss3-tools",
        }
    }

    #[test]
    fn resolve_sudo_owner_rejects_missing_or_root_identity() {
        assert!(resolve_sudo_owner_from_values(None, Some("1000"), Some("maya")).is_err());
        assert!(resolve_sudo_owner_from_values(Some("0"), Some("0"), Some("root")).is_err());
        assert!(resolve_sudo_owner_from_values(Some("1000"), Some("0"), Some("maya")).is_err());
        assert!(
            resolve_sudo_owner_from_values(Some("notanumber"), Some("1000"), Some("maya")).is_err()
        );
    }

    #[test]
    fn resolve_current_or_sudo_owner_resolves_current_non_root_user() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let owner = resolve_current_or_sudo_owner().expect("resolve current user");
        assert_eq!(owner.uid, nix::unistd::geteuid().as_raw());
        assert!(owner.home.is_absolute());

        // Cross-check resolve_sudo_owner_from_values against real current /etc/passwd record.
        let uid_s = owner.uid.to_string();
        let gid_s = owner.gid.to_string();
        let roundtrip =
            resolve_sudo_owner_from_values(Some(&uid_s), Some(&gid_s), Some(&owner.name))
                .expect("matching /etc/passwd record succeeds");
        assert_eq!(roundtrip, owner);

        // Mismatched GID fails closed.
        let wrong_gid = owner.gid.saturating_add(1).to_string();
        assert!(
            resolve_sudo_owner_from_values(Some(&uid_s), Some(&wrong_gid), Some(&owner.name))
                .is_err()
        );
    }

    #[test]
    fn detect_store_prefers_store_with_available_refresh_tool() {
        let root = unique_temp_dir();
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin_str = bin_dir.to_str().unwrap();

        let debian = make_synthetic_store(&root, "debian", "update-ca-certificates");
        let fedora = make_synthetic_store(&root, "fedora", "update-ca-trust");
        make_fake_executable(&bin_dir, "update-ca-trust");

        let detected = detect_store_in(&[debian, fedora.clone()], &[bin_str]);
        assert_eq!(detected, Some(fedora));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_reports_full_mutable_store_readiness_matrix() {
        let root = unique_temp_dir();
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin_str = bin_dir.to_str().unwrap();
        make_fake_executable(&bin_dir, "update-ca-certificates");

        let certs_dir = root.join("certs");
        let cert_path = generate_test_ca(&certs_dir);
        let cert_pem = std::fs::read(&cert_path).unwrap();
        let other_cert_pem = generate_non_locald_ca_pem("Other CA");

        let store = make_synthetic_store(&root, "debian", "update-ca-certificates");
        let stores = vec![store.clone()];

        // 1. MissingAnchor
        assert_eq!(
            probe_system_trust_in(&cert_path, &stores, &[bin_str], &[]).unwrap(),
            LinuxTrustReadiness::MissingAnchor
        );

        // 2. MismatchedAnchor
        std::fs::write(&store.anchor_path, &other_cert_pem).unwrap();
        assert_eq!(
            probe_system_trust_in(&cert_path, &stores, &[bin_str], &[]).unwrap(),
            LinuxTrustReadiness::MismatchedAnchor
        );

        // 3. BundleNotUpdated (anchor matches, bundle lacks cert)
        std::fs::write(&store.anchor_path, &cert_pem).unwrap();
        std::fs::write(&store.compiled_bundle, &other_cert_pem).unwrap();
        assert_eq!(
            probe_system_trust_in(&cert_path, &stores, &[bin_str], &[]).unwrap(),
            LinuxTrustReadiness::BundleNotUpdated
        );

        // 4. Ready (anchor matches AND compiled bundle contains exact DER)
        let mut combined = other_cert_pem.into_bytes();
        combined.push(b'\n');
        combined.extend_from_slice(&cert_pem);
        std::fs::write(&store.compiled_bundle, &combined).unwrap();
        assert_eq!(
            probe_system_trust_in(&cert_path, &stores, &[bin_str], &[]).unwrap(),
            LinuxTrustReadiness::Ready
        );

        // 5. Symlinked anchor fails closed with Err
        std::fs::remove_file(&store.anchor_path).unwrap();
        symlink(&cert_path, &store.anchor_path).unwrap();
        assert!(probe_system_trust_in(&cert_path, &stores, &[bin_str], &[]).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_and_install_support_declarative_read_only_bundle_fallback() {
        let root = unique_temp_dir();
        let certs_dir = root.join("certs");
        let cert_path = generate_test_ca(&certs_dir);
        let cert_pem = std::fs::read(&cert_path).unwrap();
        let ro_bundle = root.join("nixos-ca-bundle.crt");

        let runner = MockRunner::new(|_| Ok(ok_output([])));

        // Without cert in compiled bundle -> UnsupportedStore, install fails closed.
        std::fs::write(&ro_bundle, generate_non_locald_ca_pem("System Root")).unwrap();
        assert_eq!(
            probe_system_trust_in(&cert_path, &[], &[], std::slice::from_ref(&ro_bundle)).unwrap(),
            LinuxTrustReadiness::UnsupportedStore
        );
        let err = install_system_trust_with(
            &cert_path,
            &[],
            &[],
            std::slice::from_ref(&ro_bundle),
            &[],
            None,
            &runner,
        )
        .expect_err("missing declarative trust must fail closed");
        assert!(err.to_string().contains(&cert_path.display().to_string()));
        assert!(err.to_string().contains("security.pki.certificateFiles"));

        // Once declarative config includes our cert in the compiled bundle -> Ready & install succeeds.
        std::fs::write(&ro_bundle, &cert_pem).unwrap();
        assert_eq!(
            probe_system_trust_in(&cert_path, &[], &[], std::slice::from_ref(&ro_bundle)).unwrap(),
            LinuxTrustReadiness::Ready
        );
        install_system_trust_with(
            &cert_path,
            &[],
            &[],
            std::slice::from_ref(&ro_bundle),
            &[],
            None,
            &runner,
        )
        .expect("declarative distro with trusted bundle succeeds");
        assert!(runner.recorded_calls().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn install_and_uninstall_atomic_anchor_and_legacy_cleanup() {
        let root = unique_temp_dir();
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin_str = bin_dir.to_str().unwrap();
        make_fake_executable(&bin_dir, "update-ca-certificates");

        let certs_dir = root.join("certs");
        let cert_path = generate_test_ca(&certs_dir);
        let cert_pem = std::fs::read(&cert_path).unwrap();

        let store = make_synthetic_store(&root, "debian", "update-ca-certificates");
        let stores = vec![store.clone()];

        // Seed a legacy ca_injector duplicate (with locald CN) AND an unrelated cert.
        let legacy_dir = root.join("legacy-share");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_locald = legacy_dir.join("locald-rootCA.crt");
        let legacy_unrelated = legacy_dir.join("unrelated.crt");
        std::fs::write(&legacy_locald, &cert_pem).unwrap();
        std::fs::write(&legacy_unrelated, generate_non_locald_ca_pem("Corp Root")).unwrap();

        let anchor_path_for_mock = store.anchor_path.clone();
        let bundle_path_for_mock = store.compiled_bundle.clone();
        let runner = MockRunner::new(move |_| {
            if anchor_path_for_mock.exists() {
                let bytes = std::fs::read(&anchor_path_for_mock).unwrap();
                std::fs::write(&bundle_path_for_mock, bytes).unwrap();
            } else {
                std::fs::write(&bundle_path_for_mock, b"").unwrap();
            }
            Ok(ok_output([]))
        });

        let legacy_refs = [legacy_locald.as_path(), legacy_unrelated.as_path()];
        install_system_trust_with(
            &cert_path,
            &stores,
            &[bin_str],
            &[],
            &legacy_refs,
            None,
            &runner,
        )
        .expect("install_system_trust_with succeeds");

        assert!(store.anchor_path.exists());
        assert_eq!(
            std::fs::metadata(&store.anchor_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o644
        );
        assert!(!legacy_locald.exists(), "legacy locald duplicate removed");
        assert!(
            legacy_unrelated.exists(),
            "unrelated cert must never be removed"
        );
        assert_eq!(runner.recorded_calls().len(), 1);

        // Uninstall removes anchor and runs refresh once.
        uninstall_system_trust_with(&stores, &[bin_str], &legacy_refs, &runner)
            .expect("uninstall succeeds");
        assert!(!store.anchor_path.exists());
        assert_eq!(runner.recorded_calls().len(), 2);

        // Second uninstall is idempotent and does not invoke refresh.
        uninstall_system_trust_with(&stores, &[bin_str], &legacy_refs, &runner)
            .expect("idempotent second uninstall succeeds");
        assert_eq!(runner.recorded_calls().len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nss_discovery_probe_sync_and_uninstall() {
        let root = unique_temp_dir();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let certs_dir = root.join("certs");
        let cert_path = generate_test_ca(&certs_dir);
        let cert_pem = std::fs::read(&cert_path).unwrap();

        let owner = LinuxOwner {
            uid: nix::unistd::getuid().as_raw(),
            gid: nix::unistd::getgid().as_raw(),
            name: "testuser".to_string(),
            home: home.clone(),
        };

        // 1. No NSS DBs exist yet.
        assert!(discover_user_nss_dirs(&owner).is_empty());
        let noop_runner = MockRunner::new(|_| Ok(ok_output([])));
        assert_eq!(
            probe_user_nss_with(&cert_path, &owner, &[], &noop_runner).unwrap(),
            NssTrustStatus::NoDatabases
        );
        assert_eq!(
            sync_user_nss_with(&cert_path, &owner, &[], &noop_runner).unwrap(),
            NssSyncOutcome::NoDatabases
        );

        // 2. Create Chromium NSS DB + Firefox profile + symlinked fake profile (must be skipped).
        let chromium_db = home.join(".pki").join("nssdb");
        std::fs::create_dir_all(&chromium_db).unwrap();
        std::fs::write(chromium_db.join("cert9.db"), b"sqlite").unwrap();

        let ff_profile = home.join(".mozilla").join("firefox").join("abc.default");
        std::fs::create_dir_all(&ff_profile).unwrap();
        std::fs::write(ff_profile.join("cert9.db"), b"sqlite").unwrap();

        let symlink_profile = home.join(".mozilla").join("firefox").join("evil.symlink");
        symlink(&ff_profile, &symlink_profile).unwrap();

        let discovered = discover_user_nss_dirs(&owner);
        assert_eq!(discovered.len(), 2);
        assert!(discovered.contains(&chromium_db));
        assert!(discovered.contains(&ff_profile));

        // 3. Missing certutil returns CertutilMissing without failing.
        assert_eq!(
            probe_user_nss_with(&cert_path, &owner, &[], &noop_runner).unwrap(),
            NssTrustStatus::CertutilMissing { database_count: 2 }
        );
        assert_eq!(
            sync_user_nss_with(&cert_path, &owner, &[], &noop_runner).unwrap(),
            NssSyncOutcome::CertutilMissing { database_count: 2 }
        );

        // 4. With certutil present, verify sql: prefix, probe, sync, and uninstall.
        let fake_certutil = make_fake_executable(&root, "certutil");
        let fake_certutil_str = fake_certutil.to_str().unwrap();

        let missing_runner = MockRunner::new(|_| Ok(err_output(255, "cert not found")));
        let status =
            probe_user_nss_with(&cert_path, &owner, &[fake_certutil_str], &missing_runner).unwrap();
        assert!(matches!(
            status,
            NssTrustStatus::MissingOrMismatched {
                total_databases: 2,
                ..
            }
        ));
        assert!(
            missing_runner
                .recorded_calls()
                .iter()
                .all(|argv| argv.iter().any(|arg| arg.starts_with("sql:")))
        );

        let cert_pem_clone = cert_pem.clone();
        let ready_runner = MockRunner::new(move |argv| {
            if argv.iter().any(|arg| arg == "-a") {
                Ok(ok_output(cert_pem_clone.clone()))
            } else {
                Ok(ok_output(
                    b"locald Development CA                                        C,,\n",
                ))
            }
        });
        assert_eq!(
            probe_user_nss_with(&cert_path, &owner, &[fake_certutil_str], &ready_runner).unwrap(),
            NssTrustStatus::Ready { database_count: 2 }
        );

        let sync_runner = MockRunner::new(|_| Ok(ok_output([])));
        let outcome =
            sync_user_nss_with(&cert_path, &owner, &[fake_certutil_str], &sync_runner).unwrap();
        assert_eq!(
            outcome,
            NssSyncOutcome::Synced {
                synced: 2,
                failed: vec![]
            }
        );
        // Each DB gets -D then -A with sql:<dir>
        assert_eq!(sync_runner.recorded_calls().len(), 4);
        assert!(sync_runner.recorded_calls().iter().any(|argv| {
            argv.iter().any(|a| a == "-A")
                && argv.iter().any(|a| a == "C,,")
                && argv.iter().any(|a| a.starts_with("sql:"))
        }));

        let uninstall_runner = MockRunner::new(|_| Ok(ok_output([])));
        uninstall_user_nss_with(&owner, &[fake_certutil_str], &uninstall_runner);
        assert_eq!(uninstall_runner.recorded_calls().len(), 2);
        assert!(uninstall_runner.recorded_calls().iter().all(
            |argv| argv.iter().any(|a| a == "-D") && argv.iter().any(|a| a.starts_with("sql:"))
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn timeout_terminates_entire_process_group_including_descendants() {
        let root = unique_temp_dir();
        let pid_file = root.join("descendant.pid");
        let script = format!(
            "sleep 30 >/dev/null 2>&1 &\necho $! > {}\nwait\n",
            pid_file.display()
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);

        let runner = SystemCommandRunner;
        let err = runner
            .run(&mut cmd, Duration::from_millis(250), "test-refresh")
            .expect_err("command exceeding timeout must fail");
        assert!(err.to_string().contains("timed out"));

        let pid_text = std::fs::read_to_string(&pid_file)
            .expect("shell should have recorded descendant PID before timeout");
        let descendant_pid: i32 = pid_text.trim().parse().expect("valid descendant PID");

        // Poll briefly for the kernel to finish tearing down the SIGKILLed descendant.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut gone = false;
        while Instant::now() < deadline {
            match nix::sys::signal::kill(nix::unistd::Pid::from_raw(descendant_pid), None) {
                Err(nix::errno::Errno::ESRCH) => {
                    gone = true;
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(
            gone,
            "descendant PID {descendant_pid} survived process-group timeout cleanup"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
