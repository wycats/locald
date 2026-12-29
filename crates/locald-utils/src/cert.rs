use anyhow::{Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType, IsCa, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::crypto::ring::sign;
use rustls::pki_types::PrivateKeyDer;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::{
    fs::File,
    io::{Read, Seek, Write},
    os::fd::{AsFd, OwnedFd},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    sync::atomic::{AtomicU64, Ordering},
};
use tracing::{debug, error, info};

type ServerNameAuthorizer = dyn Fn(&str) -> Option<String> + Send + Sync;

#[cfg(unix)]
static ROOT_CA_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);
#[cfg(unix)]
const ROOT_CA_MAX_BYTES: u64 = 1024 * 1024;

/// Paths to the locald Root CA certificate and key files.
#[derive(Debug, Clone)]
pub struct RootCaPaths {
    /// Path to the Root CA certificate (PEM).
    pub cert_path: PathBuf,
    /// Path to the Root CA private key (PEM).
    pub key_path: PathBuf,
}

/// Result of ensuring the Root CA exists on disk.
#[derive(Debug, Clone)]
pub struct EnsureRootCaResult {
    /// Paths to the Root CA certificate and key.
    pub paths: RootCaPaths,
    /// Whether the Root CA was created by this call.
    pub created: bool,
}

fn root_ca_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "locald Development CA");
    dn.push(DnType::OrganizationName, "locald");
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
}

fn generate_root_ca_pem() -> Result<(String, String)> {
    let params = root_ca_params();
    let key_pair = KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;
    Ok((cert.pem(), key_pair.serialize_pem()))
}

/// Ensure a Root CA exists in the given directory, creating it if needed.
///
/// Returns the CA paths and whether the CA was created during this call.
///
/// # Errors
///
/// Returns an error if the certs directory cannot be created, if the CA
/// is partially configured, or if writing the CA files fails.
#[allow(clippy::disallowed_methods)]
pub fn ensure_root_ca_in_dir(certs_dir: &Path) -> Result<EnsureRootCaResult> {
    std::fs::create_dir_all(certs_dir).context("Failed to create locald certs directory")?;

    let ca_cert_path = certs_dir.join("rootCA.pem");
    let ca_key_path = certs_dir.join("rootCA-key.pem");

    let cert_exists = ca_cert_path.exists();
    let key_exists = ca_key_path.exists();

    if cert_exists != key_exists {
        anyhow::bail!(
            "Root CA is partially configured (rootCA.pem/rootCA-key.pem mismatch). Run `locald admin setup` to repair HTTPS setup."
        );
    }

    if cert_exists {
        return Ok(EnsureRootCaResult {
            paths: RootCaPaths {
                cert_path: ca_cert_path,
                key_path: ca_key_path,
            },
            created: false,
        });
    }

    let (cert_pem, key_pem) = generate_root_ca_pem()?;
    std::fs::write(&ca_cert_path, cert_pem)
        .with_context(|| format!("Failed to write {}", ca_cert_path.display()))?;
    std::fs::write(&ca_key_path, key_pem)
        .with_context(|| format!("Failed to write {}", ca_key_path.display()))?;

    Ok(EnsureRootCaResult {
        paths: RootCaPaths {
            cert_path: ca_cert_path,
            key_path: ca_key_path,
        },
        created: true,
    })
}

/// Ensure a Unix Root CA pair is valid and owned by the configured user.
///
/// Existing valid material is retained while directory and file permissions are
/// repaired. Partial, malformed, or mismatched material is never overwritten.
///
/// # Errors
///
/// Returns an error when the directory or pair is unsafe or invalid, or when
/// ownership, permissions, or durable publication cannot be established.
#[cfg(unix)]
#[allow(clippy::disallowed_methods, clippy::similar_names)]
pub fn repair_root_ca_in_dir(
    certs_dir: &Path,
    owner_uid: u32,
    owner_gid: u32,
) -> Result<EnsureRootCaResult> {
    let directory = open_or_create_real_directory(certs_dir, owner_uid, owner_gid)?;
    repair_root_ca_in_open_dir(&directory, certs_dir, owner_uid, owner_gid)
}

/// Ensure a Unix Root CA pair is valid under a canonicalized anchor directory.
///
/// Supports OSTree/Atomic Linux systems (where `/home` is a symlink to
/// `var/home`) by canonicalizing `anchor_dir` once and enforcing strict
/// `O_NOFOLLOW` on every component of `relative_certs_dir` and the CA files.
///
/// # Errors
///
/// Returns an error when `anchor_dir` cannot be canonicalized, `relative_certs_dir`
/// is not a normal relative path, any locald-owned directory or leaf file is a
/// symlink or invalid, or ownership/permissions cannot be established.
#[cfg(unix)]
#[allow(clippy::disallowed_methods, clippy::similar_names)]
pub fn repair_root_ca_in_dir_under(
    anchor_dir: &Path,
    relative_certs_dir: &Path,
    owner_uid: u32,
    owner_gid: u32,
) -> Result<EnsureRootCaResult> {
    let (directory, certs_dir) =
        open_or_create_real_directory_under(anchor_dir, relative_certs_dir, owner_uid, owner_gid)?;
    repair_root_ca_in_open_dir(&directory, &certs_dir, owner_uid, owner_gid)
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods, clippy::similar_names)]
fn repair_root_ca_in_open_dir(
    directory: &OwnedFd,
    certs_dir: &Path,
    owner_uid: u32,
    owner_gid: u32,
) -> Result<EnsureRootCaResult> {
    // Setup normally runs as root. Holding the directory under the effective
    // setup identity prevents the configured user from replacing entries while
    // root repairs them. Every file operation below is also anchored to this
    // descriptor and uses O_NOFOLLOW.
    set_fd_owner_and_mode(
        directory,
        nix::unistd::geteuid().as_raw(),
        nix::unistd::getegid().as_raw(),
        0o700,
        certs_dir,
    )?;

    let ca_cert_path = certs_dir.join("rootCA.pem");
    let ca_key_path = certs_dir.join("rootCA-key.pem");

    let repair = (|| -> Result<bool> {
        let mut cert = open_regular_file_if_present(directory, "rootCA.pem")?;
        let mut key = open_regular_file_if_present(directory, "rootCA-key.pem")?;

        if let Some(file) = cert.as_ref() {
            set_fd_owner_and_mode(file, owner_uid, owner_gid, 0o644, &ca_cert_path)?;
        }
        if let Some(file) = key.as_ref() {
            set_fd_owner_and_mode(file, owner_uid, owner_gid, 0o600, &ca_key_path)?;
        }

        if cert.is_some() != key.is_some() {
            anyhow::bail!(
                "Root CA is partially configured; preserving {} and {} for explicit recovery",
                ca_cert_path.display(),
                ca_key_path.display()
            );
        }

        if let (Some(cert), Some(key)) = (cert.as_mut(), key.as_mut()) {
            validate_root_ca_pair_files(cert, key)?;
            Ok(false)
        } else {
            let (cert_pem, key_pem) = generate_root_ca_pem()?;
            publish_new_root_ca_pair(
                directory,
                cert_pem.as_bytes(),
                key_pem.as_bytes(),
                owner_uid,
                owner_gid,
            )?;
            Ok(true)
        }
    })();

    let finalize = set_fd_owner_and_mode(directory, owner_uid, owner_gid, 0o700, certs_dir);
    let created = match (repair, finalize) {
        (Ok(created), Ok(())) => created,
        (Err(error), Ok(())) | (Ok(_), Err(error)) => return Err(error),
        (Err(repair), Err(finalize)) => {
            return Err(repair.context(format!(
                "also failed to restore Root CA directory ownership: {finalize:#}"
            )));
        }
    };

    Ok(EnsureRootCaResult {
        paths: RootCaPaths {
            cert_path: ca_cert_path,
            key_path: ca_key_path,
        },
        created,
    })
}

/// Validate an existing Unix Root CA pair without changing it.
///
/// # Errors
///
/// Returns an error when either file is missing, unsafe, malformed, or the
/// certificate and private key do not match.
#[cfg(unix)]
pub fn validate_root_ca_material_in_dir(certs_dir: &Path) -> Result<RootCaPaths> {
    let ca_cert_path = certs_dir.join("rootCA.pem");
    let ca_key_path = certs_dir.join("rootCA-key.pem");
    let cert_metadata = regular_file_metadata_if_present(&ca_cert_path)?;
    let key_metadata = regular_file_metadata_if_present(&ca_key_path)?;
    if cert_metadata.is_none() || key_metadata.is_none() {
        anyhow::bail!("Root CA certificate and private key are both required");
    }
    validate_root_ca_pair(&ca_cert_path, &ca_key_path)?;
    Ok(RootCaPaths {
        cert_path: ca_cert_path,
        key_path: ca_key_path,
    })
}

/// Validate exact Unix ownership and permissions for existing Root CA state.
///
/// # Errors
///
/// Returns an error unless the directory is `0700`, the private key is `0600`,
/// the certificate is `0644`, and all three belong to the configured user.
#[cfg(unix)]
#[allow(clippy::similar_names)]
pub fn validate_root_ca_permissions_in_dir(
    certs_dir: &Path,
    owner_uid: u32,
    owner_gid: u32,
) -> Result<()> {
    validate_owner_and_mode(
        certs_dir,
        owner_uid,
        owner_gid,
        0o700,
        ExpectedPathKind::Directory,
    )?;
    validate_owner_and_mode(
        &certs_dir.join("rootCA-key.pem"),
        owner_uid,
        owner_gid,
        0o600,
        ExpectedPathKind::RegularFile,
    )?;
    validate_owner_and_mode(
        &certs_dir.join("rootCA.pem"),
        owner_uid,
        owner_gid,
        0o644,
        ExpectedPathKind::RegularFile,
    )
}

#[cfg(unix)]
#[allow(clippy::similar_names)]
fn open_or_create_real_directory(path: &Path, owner_uid: u32, owner_gid: u32) -> Result<OwnedFd> {
    if !path.is_absolute() {
        anyhow::bail!("Root CA directory must be absolute: {}", path.display());
    }

    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let mut directory = nix::fcntl::open("/", flags, nix::sys::stat::Mode::empty())
        .context("Failed to open the filesystem root safely")?;
    let mut current = PathBuf::from("/");

    let mut components = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(name) => components.push(name),
            _ => {
                anyhow::bail!(
                    "Root CA directory has an unsupported component: {}",
                    path.display()
                );
            }
        }
    }

    let last_index = components.len().saturating_sub(1);
    for (index, name) in components.into_iter().enumerate() {
        current.push(name);
        let next = match nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
        {
            Ok(next) => next,
            Err(nix::errno::Errno::ENOENT) => {
                nix::sys::stat::mkdirat(
                    &directory,
                    name,
                    nix::sys::stat::Mode::from_bits_truncate(0o700),
                )
                .with_context(|| format!("Failed to create {} safely", current.display()))?;
                nix::unistd::fsync(&directory)
                    .with_context(|| format!("Failed to sync {}", current.display()))?;
                let created =
                    nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
                        .with_context(|| format!("Failed to open {} safely", current.display()))?;
                set_fd_owner_and_mode(&created, owner_uid, owner_gid, 0o700, &current)?;
                created
            }
            #[cfg(target_os = "linux")]
            Err(nix::errno::Errno::ELOOP) if index < last_index => {
                // On OSTree / Atomic Linux desktops (e.g., Fedora Silverblue,
                // Bazzite), `/home` is a root-owned OS symlink to `var/home`.
                // Permit traversing an ancestor symlink only when both the
                // parent directory and the symlink itself are root-owned; the
                // leaf directory and any user-owned symlink always fail closed.
                let parent_stat = nix::sys::stat::fstat(&directory).with_context(|| {
                    format!("Failed to inspect parent of {}", current.display())
                })?;
                let entry_stat = nix::sys::stat::fstatat(
                    &directory,
                    name,
                    nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
                )
                .with_context(|| format!("Failed to inspect {}", current.display()))?;
                if parent_stat.st_uid == 0 && entry_stat.st_uid == 0 {
                    nix::fcntl::openat(
                        &directory,
                        name,
                        nix::fcntl::OFlag::O_RDONLY
                            | nix::fcntl::OFlag::O_DIRECTORY
                            | nix::fcntl::OFlag::O_CLOEXEC,
                        nix::sys::stat::Mode::empty(),
                    )
                    .with_context(|| {
                        format!(
                            "Root CA directory is not a real directory: {}",
                            current.display()
                        )
                    })?
                } else {
                    anyhow::bail!(
                        "Root CA directory is not a real directory: {}",
                        current.display()
                    )
                }
            }
            Err(nix::errno::Errno::ELOOP | nix::errno::Errno::ENOTDIR) => {
                let _ = (index, last_index);
                anyhow::bail!(
                    "Root CA directory is not a real directory: {}",
                    current.display()
                )
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to open {} safely", current.display()));
            }
        };
        directory = next;
    }

    Ok(directory)
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods, clippy::similar_names)]
fn open_or_create_real_directory_under(
    anchor_dir: &Path,
    relative_dir: &Path,
    owner_uid: u32,
    owner_gid: u32,
) -> Result<(OwnedFd, PathBuf)> {
    if !anchor_dir.is_absolute() {
        anyhow::bail!(
            "Root CA anchor directory must be absolute: {}",
            anchor_dir.display()
        );
    }

    let mut components = Vec::new();
    for component in relative_dir.components() {
        match component {
            std::path::Component::Normal(name) => components.push(name),
            _ => {
                anyhow::bail!(
                    "Root CA relative path must contain only normal components: {}",
                    relative_dir.display()
                );
            }
        }
    }
    if components.is_empty() {
        anyhow::bail!(
            "Root CA relative path must not be empty: {}",
            relative_dir.display()
        );
    }

    let canonical_anchor = std::fs::canonicalize(anchor_dir).with_context(|| {
        format!(
            "Failed to canonicalize Root CA anchor directory {}",
            anchor_dir.display()
        )
    })?;
    let mut directory = nix::fcntl::open(
        &canonical_anchor,
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .with_context(|| {
        format!(
            "Failed to open Root CA anchor directory {}",
            canonical_anchor.display()
        )
    })?;

    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let mut current = canonical_anchor;
    for name in components {
        current.push(name);
        let next = match nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
        {
            Ok(next) => next,
            Err(nix::errno::Errno::ENOENT) => {
                nix::sys::stat::mkdirat(
                    &directory,
                    name,
                    nix::sys::stat::Mode::from_bits_truncate(0o700),
                )
                .with_context(|| format!("Failed to create {} safely", current.display()))?;
                nix::unistd::fsync(&directory)
                    .with_context(|| format!("Failed to sync {}", current.display()))?;
                let created =
                    nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
                        .with_context(|| format!("Failed to open {} safely", current.display()))?;
                set_fd_owner_and_mode(&created, owner_uid, owner_gid, 0o700, &current)?;
                created
            }
            Err(nix::errno::Errno::ELOOP | nix::errno::Errno::ENOTDIR) => {
                anyhow::bail!(
                    "Root CA directory is not a real directory: {}",
                    current.display()
                )
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to open {} safely", current.display()));
            }
        };
        directory = next;
    }

    Ok((directory, current))
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods)]
fn regular_file_metadata_if_present(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            anyhow::bail!("Root CA path is not a regular file: {}", path.display())
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("Failed to inspect Root CA path {}", path.display()))
        }
    }
}

#[cfg(unix)]
fn validate_root_ca_pair(cert_path: &Path, key_path: &Path) -> Result<()> {
    let mut cert = open_regular_file_no_follow(cert_path, ROOT_CA_MAX_BYTES)?;
    let mut key = open_regular_file_no_follow(key_path, ROOT_CA_MAX_BYTES)?;
    validate_root_ca_pair_files(&mut cert, &mut key)
}

#[cfg(unix)]
fn validate_root_ca_pair_files(cert: &mut File, key: &mut File) -> Result<()> {
    cert.rewind()?;
    key.rewind()?;
    let mut cert_pem = String::new();
    let mut key_pem = String::new();
    cert.read_to_string(&mut cert_pem)?;
    key.read_to_string(&mut key_pem)?;
    let key_pair = KeyPair::from_pem(&key_pem).context("Root CA private key is malformed")?;
    let cert = pem::parse(cert_pem.as_bytes()).context("Root CA certificate is malformed")?;
    let (_, parsed) = x509_parser::parse_x509_certificate(cert.contents())
        .map_err(|error| anyhow::anyhow!("Root CA certificate is malformed: {error}"))?;
    if !parsed.tbs_certificate.is_ca()
        || parsed.subject() != parsed.issuer()
        || !parsed.validity().is_valid()
        || parsed
            .subject()
            .iter_common_name()
            .next()
            .and_then(|name| name.as_str().ok())
            != Some("locald Development CA")
    {
        anyhow::bail!("Root CA certificate does not match locald's CA profile");
    }
    let certificate_key = parsed.tbs_certificate.subject_pki.subject_public_key.data;
    if certificate_key.as_ref() != key_pair.public_key_raw() {
        anyhow::bail!(
            "Root CA certificate and private key do not match; preserving both files for explicit recovery"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::similar_names)]
fn publish_new_root_ca_pair(
    directory: &OwnedFd,
    cert_bytes: &[u8],
    key_bytes: &[u8],
    owner_uid: u32,
    owner_gid: u32,
) -> Result<()> {
    let cert_temp = write_root_ca_temp(
        directory,
        "rootCA.pem",
        cert_bytes,
        0o644,
        owner_uid,
        owner_gid,
    )?;
    let key_temp = match write_root_ca_temp(
        directory,
        "rootCA-key.pem",
        key_bytes,
        0o600,
        owner_uid,
        owner_gid,
    ) {
        Ok(path) => path,
        Err(error) => {
            remove_root_ca_temp(directory, &cert_temp);
            return Err(error);
        }
    };

    let mut key_published = false;
    let mut cert_published = false;
    let result = (|| -> Result<()> {
        nix::fcntl::renameat(directory, key_temp.as_str(), directory, "rootCA-key.pem")
            .context("Failed to publish rootCA-key.pem")?;
        key_published = true;
        nix::unistd::fsync(directory)?;
        nix::fcntl::renameat(directory, cert_temp.as_str(), directory, "rootCA.pem")
            .context("Failed to publish rootCA.pem")?;
        cert_published = true;
        nix::unistd::fsync(directory)?;
        Ok(())
    })();

    if let Err(error) = result {
        remove_root_ca_temp(directory, &cert_temp);
        remove_root_ca_temp(directory, &key_temp);
        let rollback = rollback_published_root_ca_pair(directory, key_published, cert_published);
        return match rollback {
            Ok(()) => Err(error),
            Err(rollback) => Err(error.context(format!(
                "also failed to roll back partially published Root CA material: {rollback:#}"
            ))),
        };
    }
    Ok(())
}

#[cfg(unix)]
fn rollback_published_root_ca_pair(
    directory: &OwnedFd,
    key_published: bool,
    cert_published: bool,
) -> Result<()> {
    if cert_published {
        nix::unistd::unlinkat(
            directory,
            "rootCA.pem",
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        )
        .context("Failed to roll back rootCA.pem")?;
    }
    if key_published {
        nix::unistd::unlinkat(
            directory,
            "rootCA-key.pem",
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        )
        .context("Failed to roll back rootCA-key.pem")?;
    }
    nix::unistd::fsync(directory).context("Failed to sync Root CA rollback")?;
    Ok(())
}

#[cfg(unix)]
fn remove_root_ca_temp(directory: &OwnedFd, name: &str) {
    if let Err(error) =
        nix::unistd::unlinkat(directory, name, nix::unistd::UnlinkatFlags::NoRemoveDir)
        && error != nix::errno::Errno::ENOENT
    {
        debug!(%error, %name, "failed to remove Root CA temporary file");
    }
}

#[cfg(unix)]
fn unix_mode(mode: u32) -> Result<nix::libc::mode_t> {
    if mode > 0o7777 {
        anyhow::bail!("Root CA mode is out of range: {mode:#o}");
    }
    Ok(mode as nix::libc::mode_t)
}

#[cfg(unix)]
#[allow(clippy::similar_names)]
fn write_root_ca_temp(
    directory: &OwnedFd,
    destination: &str,
    bytes: &[u8],
    mode: u32,
    owner_uid: u32,
    owner_gid: u32,
) -> Result<String> {
    let mode = unix_mode(mode)?;
    let sequence = ROOT_CA_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = format!(".{}.tmp.{}.{}", destination, std::process::id(), sequence);
    let fd = nix::fcntl::openat(
        directory,
        temporary.as_str(),
        nix::fcntl::OFlag::O_WRONLY
            | nix::fcntl::OFlag::O_CREAT
            | nix::fcntl::OFlag::O_EXCL
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .with_context(|| format!("Failed to create {temporary}"))?;
    let mut file = File::from(fd);
    file.write_all(bytes)?;
    nix::unistd::fchown(
        &file,
        Some(nix::unistd::Uid::from_raw(owner_uid)),
        Some(nix::unistd::Gid::from_raw(owner_gid)),
    )?;
    nix::sys::stat::fchmod(&file, nix::sys::stat::Mode::from_bits_truncate(mode))?;
    file.sync_all()?;
    Ok(temporary)
}

#[cfg(unix)]
fn open_regular_file_if_present(directory: &OwnedFd, name: &str) -> Result<Option<File>> {
    let fd = match nix::fcntl::openat(
        directory,
        name,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_NONBLOCK
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(nix::errno::Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Failed to open {name} safely")),
    };
    let metadata = nix::sys::stat::fstat(&fd)?;
    let kind = nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode);
    if !kind.contains(nix::sys::stat::SFlag::S_IFREG) {
        anyhow::bail!("Root CA path is not a regular file: {name}");
    }
    if metadata.st_size < 0 || metadata.st_size as u64 > ROOT_CA_MAX_BYTES {
        anyhow::bail!("Root CA file {name} exceeds the maximum size of {ROOT_CA_MAX_BYTES} bytes");
    }
    Ok(Some(File::from(fd)))
}

#[cfg(unix)]
fn set_fd_owner_and_mode(
    file: &impl AsFd,
    uid: u32,
    gid: u32,
    mode: u32,
    display: &Path,
) -> Result<()> {
    let mode = unix_mode(mode)?;
    nix::unistd::fchown(
        file,
        Some(nix::unistd::Uid::from_raw(uid)),
        Some(nix::unistd::Gid::from_raw(gid)),
    )?;
    nix::sys::stat::fchmod(file, nix::sys::stat::Mode::from_bits_truncate(mode))?;
    let metadata = nix::sys::stat::fstat(file)?;
    if metadata.st_uid != uid || metadata.st_gid != gid || metadata.st_mode & 0o7777 != mode {
        anyhow::bail!("Failed to establish owner/mode on {}", display.display());
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum ExpectedPathKind {
    Directory,
    RegularFile,
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods)]
fn validate_owner_and_mode(
    path: &Path,
    uid: u32,
    gid: u32,
    mode: u32,
    expected_kind: ExpectedPathKind,
) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("Failed to inspect {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        anyhow::bail!("Path must not be a symlink: {}", path.display());
    }
    let kind_matches = match expected_kind {
        ExpectedPathKind::Directory => metadata.is_dir(),
        ExpectedPathKind::RegularFile => metadata.is_file(),
    };
    if !kind_matches {
        let expected = match expected_kind {
            ExpectedPathKind::Directory => "directory",
            ExpectedPathKind::RegularFile => "regular file",
        };
        anyhow::bail!("Expected {} to be a {expected}", path.display());
    }
    let actual_mode = metadata.mode() & 0o7777;
    if metadata.uid() != uid || metadata.gid() != gid || actual_mode != mode {
        anyhow::bail!(
            "Expected {} to be owned by {uid}:{gid} with mode {mode:04o}; found {}:{} with mode {actual_mode:04o}",
            path.display(),
            metadata.uid(),
            metadata.gid()
        );
    }
    Ok(())
}

/// Ensure a Root CA exists in the default locald certs directory.
///
/// Returns the CA paths and whether the CA was created during this call.
///
/// # Errors
///
/// Returns an error if the user's home directory cannot be determined or if
/// CA creation fails.
pub fn ensure_root_ca() -> Result<EnsureRootCaResult> {
    let certs_dir = get_certs_dir()?;
    ensure_root_ca_in_dir(&certs_dir)
}

/// Manages TLS certificates for locald.
///
/// Generates and caches locald-CA-signed certificates only for server names
/// accepted by the required authorization policy.
pub struct CertManager {
    issuer: CertifiedIssuer<'static, KeyPair>,
    ca_cert_der: rustls::pki_types::CertificateDer<'static>,
    cache: Mutex<HashMap<String, Arc<CertifiedKey>>>,
    authorize_server_name: Arc<ServerNameAuthorizer>,
}

impl fmt::Debug for CertManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CertManager")
            .field("issuer", &"CertifiedIssuer(...)")
            .field("ca_cert_der", &"CertificateDer(...)")
            .field("cache", &self.cache)
            .field("authorize_server_name", &"ServerNameAuthorizer(...)")
            .finish()
    }
}

impl CertManager {
    /// Creates a new `CertManager`.
    ///
    /// Loads the root CA key and certificate from the locald certificates directory.
    /// The authorizer returns the finite exact or wildcard certificate identity,
    /// or `None` to reject the TLS handshake. It is invoked before every cache
    /// lookup.
    ///
    /// # Errors
    ///
    /// Returns an error if the root CA files are missing or cannot be read/parsed.
    pub async fn new<F>(authorize_server_name: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        let certs_dir = get_certs_dir()?;
        Self::new_in_dir(&certs_dir, authorize_server_name).await
    }

    /// Creates a manager using a root CA in the specified certificate directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the root CA cannot be created, read, or parsed.
    pub async fn new_in_dir<F>(certs_dir: &Path, authorize_server_name: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        let ensure = tokio::task::spawn_blocking({
            let certs_dir = certs_dir.to_path_buf();
            move || ensure_root_ca_in_dir(&certs_dir)
        })
        .await
        .context("Root CA ensure task panicked")??;

        if ensure.created {
            info!(
                "Generated locald Root CA at {} (run `locald admin setup` to install into system trust store)",
                ensure.paths.cert_path.display()
            );
        }

        // Read both the CA key and cert
        let ca_key_pem = tokio::fs::read_to_string(&ensure.paths.key_path)
            .await
            .context("Failed to read rootCA-key.pem")?;
        let ca_cert_pem = tokio::fs::read_to_string(&ensure.paths.cert_path)
            .await
            .context("Failed to read rootCA.pem")?;

        // Offload CPU-intensive key parsing and issuer creation
        let issuer = tokio::task::spawn_blocking(move || {
            let ca_key =
                KeyPair::from_pem(&ca_key_pem).context("Failed to parse rootCA-key.pem")?;

            // Reconstruct CA params to match the stored CA
            let ca_params = root_ca_params();

            CertifiedIssuer::self_signed(ca_params, ca_key)
                .context("Failed to create CertifiedIssuer")
        })
        .await??;

        // Parse the CA cert DER for inclusion in TLS cert chains.
        // Note: pem::parse() returns only the first PEM block. This is correct
        // for locald's single-block CA cert files.
        let ca_cert_der = tokio::task::spawn_blocking(move || {
            let pem_parsed = pem::parse(ca_cert_pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("Failed to parse CA cert PEM: {e}"))?;
            Ok::<_, anyhow::Error>(rustls::pki_types::CertificateDer::from(
                pem_parsed.into_contents(),
            ))
        })
        .await??;

        Ok(Self {
            issuer,
            ca_cert_der,
            cache: Mutex::new(HashMap::new()),
            authorize_server_name: Arc::new(authorize_server_name),
        })
    }

    fn generate_cert(&self, domain: &str) -> Result<Arc<CertifiedKey>> {
        info!("Generating certificate for {}", domain);
        let mut params = CertificateParams::new(vec![domain.to_string()])?;
        params.subject_alt_names = vec![SanType::DnsName(domain.to_string().try_into()?)];

        // Generate a new key pair for this certificate
        let key_pair = KeyPair::generate()?;

        // Sign the certificate with our CA
        let cert = params.signed_by(&key_pair, &self.issuer)?;

        let cert_der = cert.der();
        let private_key_der = key_pair.serialize_der();

        let private_key = PrivateKeyDer::Pkcs8(private_key_der.into());
        // Include the CA cert in the chain so browsers can verify the full trust path.
        let cert_chain = vec![cert_der.clone(), self.ca_cert_der.clone()];

        let signing_key = sign::any_supported_type(&private_key)
            .map_err(|_| anyhow::anyhow!("Failed to create signing key"))?;

        Ok(Arc::new(CertifiedKey::new(cert_chain, signing_key)))
    }

    fn resolve_server_name(&self, requested_server_name: &str) -> Option<Arc<CertifiedKey>> {
        let Some(server_name) = (self.authorize_server_name)(requested_server_name) else {
            debug!("Rejecting certificate request for unowned SNI {requested_server_name}");
            return None;
        };

        // Authorization must happen before every cache lookup so removing a
        // claim immediately prevents reuse of a previously generated leaf.
        {
            match self.cache.lock() {
                Ok(cache) => {
                    if let Some(cert) = cache.get(&server_name) {
                        return Some(cert.clone());
                    }
                }
                Err(e) => {
                    error!("CertManager cache lock poisoned: {}", e);
                    return None;
                }
            }
        }

        // Generate new cert
        // Use block_in_place to avoid stalling the async reactor during heavy CPU ops
        let cert_res = tokio::task::block_in_place(|| self.generate_cert(&server_name));

        match cert_res {
            Ok(cert) => match self.cache.lock() {
                Ok(mut cache) => {
                    cache.insert(server_name, cert.clone());
                    Some(cert)
                }
                Err(e) => {
                    error!("CertManager cache lock poisoned: {}", e);
                    None
                }
            },
            Err(e) => {
                error!(
                    "Failed to generate certificate for {}: {}",
                    requested_server_name, e
                );
                None
            }
        }
    }
}

impl ResolvesServerCert for CertManager {
    fn resolve(&self, client_hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        self.resolve_server_name(client_hello.server_name()?)
    }
}

/// Returns the directory where locald certificates are stored.
///
/// On macOS: `~/Library/Application Support/locald/certs/`
/// On Linux: `~/.locald/certs/`
///
/// # Errors
///
/// Returns an error if the user's home directory cannot be determined.
pub fn get_certs_dir() -> Result<PathBuf> {
    // When invoked via sudo, prefer the invoking user's home directory rather than /root.
    // This keeps the CA location consistent between the privileged setup path and the unprivileged
    // daemon/server path.
    #[cfg(target_os = "linux")]
    {
        if let Ok(sudo_user) = std::env::var("SUDO_USER")
            && let Ok(Some(user)) = nix::unistd::User::from_name(&sudo_user)
        {
            return Ok(user.dir.join(".locald").join("certs"));
        }
    }

    Ok(locald_data_dir()?.join("certs"))
}

/// Check whether the locald Root CA is trusted by the system.
///
/// On macOS, evaluates the certificate with the system certificate verifier.
/// Returns `true` if the CA file exists and is trusted, `false` otherwise.
#[cfg(target_os = "macos")]
#[allow(clippy::disallowed_methods)]
pub fn is_ca_trusted() -> bool {
    let Ok(certs_dir) = get_certs_dir() else {
        return false;
    };
    is_ca_path_trusted(&certs_dir.join("rootCA.pem"))
}

/// Verify that the installed Root CA pair is trusted by macOS for HTTPS.
#[cfg(target_os = "macos")]
#[allow(clippy::disallowed_methods)]
pub fn is_ca_path_trusted(ca_path: &Path) -> bool {
    crate::macos_trust::verify_https(ca_path).is_ok()
}

#[cfg(target_os = "macos")]
#[allow(clippy::disallowed_methods)]
pub(crate) fn ssl_trust_probe_pems(
    ca_path: &Path,
    ca_key_path: &Path,
) -> Result<(String, Vec<u8>)> {
    let (ca_pem, ca_key_pem) = crate::startup::measure("trust.read_ca_material", || {
        let ca_pem = read_regular_file_no_follow(ca_path, ROOT_CA_MAX_BYTES)?;
        let key = String::from_utf8(read_regular_file_no_follow(ca_key_path, ROOT_CA_MAX_BYTES)?)
            .context("rootCA-key.pem is not UTF-8 PEM data")?;
        Ok::<_, anyhow::Error>((ca_pem, key))
    })?;
    let ca_key = crate::startup::measure("trust.parse_ca_key", || {
        KeyPair::from_pem(&ca_key_pem).context("Failed to parse rootCA-key.pem")
    })?;
    crate::startup::measure("trust.generate_probe_leaf", || {
        let issuer = CertifiedIssuer::self_signed(root_ca_params(), ca_key)
            .context("Failed to construct Root CA issuer")?;
        let leaf_key = KeyPair::generate()?;
        let leaf =
            CertificateParams::new(vec!["localhost".to_owned()])?.signed_by(&leaf_key, &issuer)?;
        Ok((leaf.pem(), ca_pem))
    })
}

#[cfg(unix)]
pub(crate) fn read_regular_file_no_follow(path: &Path, maximum_bytes: u64) -> Result<Vec<u8>> {
    let mut file = open_regular_file_no_follow(path, maximum_bytes)?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(maximum_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > maximum_bytes {
        anyhow::bail!(
            "File exceeds the {maximum_bytes}-byte safety limit: {}",
            path.display()
        );
    }
    Ok(bytes)
}

#[cfg(unix)]
fn open_regular_file_no_follow(path: &Path, maximum_bytes: u64) -> Result<File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_CLOEXEC | nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("Failed to open {} safely", path.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        anyhow::bail!("Path is not a regular file: {}", path.display());
    }
    if metadata.len() > maximum_bytes {
        anyhow::bail!(
            "File exceeds the {maximum_bytes}-byte safety limit: {}",
            path.display()
        );
    }
    Ok(file)
}

/// Returns the platform-appropriate data directory for locald.
///
/// On macOS: `~/Library/Application Support/locald/`
/// On Linux/other: `~/.locald/`
///
/// When running under `sudo`, resolves the invoking user's home directory
/// rather than root's, so that extracted binaries and certificates end up
/// in the correct user's data directory.
///
/// # Errors
///
/// Returns an error if the home directory cannot be determined.
pub fn locald_data_dir() -> Result<PathBuf> {
    // Under sudo, resolve the real user's home.
    #[cfg(unix)]
    if nix::unistd::geteuid().is_root()
        && let Ok(sudo_user) = std::env::var("SUDO_USER")
        && let Ok(Some(user)) = nix::unistd::User::from_name(&sudo_user)
    {
        let home = user.dir;
        #[cfg(target_os = "macos")]
        {
            return Ok(home
                .join("Library")
                .join("Application Support")
                .join("locald"));
        }
        #[cfg(not(target_os = "macos"))]
        {
            return Ok(home.join(".locald"));
        }
    }

    let home = dirs::home_dir().context("Could not find home directory")?;

    #[cfg(target_os = "macos")]
    {
        Ok(home
            .join("Library")
            .join("Application Support")
            .join("locald"))
    }

    #[cfg(not(target_os = "macos"))]
    {
        Ok(home.join(".locald"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    #[cfg(target_os = "linux")]
    use temp_env::with_vars;
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    #[cfg(target_os = "linux")]
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn unique_temp_dir() -> PathBuf {
        let configured = std::env::temp_dir();
        let base = configured.canonicalize().unwrap_or(configured);
        base.join(format!("locald-utils-cert-test-{}", uuid::Uuid::new_v4()))
    }

    async fn tls_handshake_results(manager: Arc<CertManager>, server_name: &str) -> (bool, bool) {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(manager.ca_cert_der.clone())
            .expect("trust test root CA");
        let client_config = Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let server_config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_cert_resolver(manager),
        );
        let server_name = rustls::pki_types::ServerName::try_from(server_name.to_owned())
            .expect("valid test server name");
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let acceptor = TlsAcceptor::from(server_config);
        let connector = TlsConnector::from(client_config);

        let (server_result, client_result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                acceptor.accept(server_io),
                connector.connect(server_name, client_io)
            )
        })
        .await
        .expect("TLS handshake completes");

        (server_result.is_ok(), client_result.is_ok())
    }

    #[test]
    fn ensure_root_ca_creates_both_files() {
        let dir = unique_temp_dir();
        let ensure = ensure_root_ca_in_dir(&dir).expect("ensure_root_ca_in_dir should succeed");
        assert!(ensure.created);
        assert!(ensure.paths.cert_path.exists());
        assert!(ensure.paths.key_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_root_ca_errors_on_partial_state() {
        let dir = unique_temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("rootCA.pem"), "dummy").unwrap();

        let err = ensure_root_ca_in_dir(&dir).unwrap_err();
        assert!(err.to_string().contains("partially configured"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_retains_valid_material_and_repairs_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_temp_dir();
        let first = repair_root_ca_in_dir(
            &dir,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect("create macOS Root CA");
        let cert_before = std::fs::read(&first.paths.cert_path).expect("read certificate");
        let key_before = std::fs::read(&first.paths.key_path).expect("read private key");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("loosen directory");
        std::fs::set_permissions(
            &first.paths.key_path,
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("loosen private key");

        let repaired = repair_root_ca_in_dir(
            &dir,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect("repair macOS Root CA");

        assert!(!repaired.created);
        assert_eq!(
            std::fs::read(&repaired.paths.cert_path).unwrap(),
            cert_before
        );
        assert_eq!(std::fs::read(&repaired.paths.key_path).unwrap(), key_before);
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&repaired.paths.key_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&repaired.paths.cert_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o644
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn unix_publication_rolls_back_a_key_when_certificate_publish_fails() {
        let dir = unique_temp_dir();
        std::fs::create_dir_all(dir.join("rootCA.pem"))
            .expect("create conflicting certificate destination");
        let directory = nix::fcntl::open(
            &dir,
            nix::fcntl::OFlag::O_RDONLY
                | nix::fcntl::OFlag::O_DIRECTORY
                | nix::fcntl::OFlag::O_NOFOLLOW
                | nix::fcntl::OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )
        .expect("open Root CA directory");

        publish_new_root_ca_pair(
            &directory,
            b"certificate",
            b"private-key",
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("certificate publication must fail");

        assert!(dir.join("rootCA.pem").is_dir());
        assert!(!dir.join("rootCA-key.pem").exists());
        assert!(
            std::fs::read_dir(&dir)
                .expect("read Root CA directory")
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp."))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_preserves_partial_material() {
        let dir = unique_temp_dir();
        std::fs::create_dir_all(&dir).expect("create Root CA directory");
        let evidence = b"partial-certificate-evidence";
        std::fs::write(dir.join("rootCA.pem"), evidence).expect("write partial evidence");

        let error = repair_root_ca_in_dir(
            &dir,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("partial Root CA must fail closed");

        assert!(error.to_string().contains("partially configured"));
        assert_eq!(std::fs::read(dir.join("rootCA.pem")).unwrap(), evidence);
        assert!(!dir.join("rootCA-key.pem").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_secures_partial_private_key_before_returning_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_temp_dir();
        std::fs::create_dir_all(&dir).expect("create Root CA directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let key = dir.join("rootCA-key.pem");
        let evidence = b"partial-private-key-evidence";
        std::fs::write(&key, evidence).expect("write partial private-key evidence");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();

        let error = repair_root_ca_in_dir(
            &dir,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("partial Root CA must fail closed");

        assert!(error.to_string().contains("partially configured"));
        assert_eq!(std::fs::read(&key).unwrap(), evidence);
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&key).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_rejects_a_symlinked_directory_before_creation() {
        use std::os::unix::fs::symlink;

        let root = unique_temp_dir();
        let target = root.join("target");
        let certs = root.join("certs");
        std::fs::create_dir_all(&target).unwrap();
        symlink(&target, &certs).unwrap();

        let error = repair_root_ca_in_dir(
            &certs,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("symlinked Root CA directory must fail closed");

        assert!(error.to_string().contains("not a real directory"));
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_rejects_a_symlinked_ancestor_before_creation() {
        use std::os::unix::fs::symlink;

        let root = unique_temp_dir();
        let target = root.join("target");
        let redirect = root.join("redirect");
        let certs = redirect.join("certs");
        std::fs::create_dir_all(&target).unwrap();
        symlink(&target, &redirect).unwrap();

        let error = repair_root_ca_in_dir(
            &certs,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("symlinked Root CA ancestor must fail closed");

        assert!(error.to_string().contains("not a real directory"));
        assert!(!target.join("certs").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_never_follows_a_symlinked_ca_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = unique_temp_dir();
        let certs = root.join("certs");
        std::fs::create_dir_all(&certs).unwrap();
        let target = root.join("target-key");
        std::fs::write(&target, b"unrelated").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(certs.join("rootCA.pem"), b"certificate").unwrap();
        symlink(&target, certs.join("rootCA-key.pem")).unwrap();

        repair_root_ca_in_dir(
            &certs,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("symlinked Root CA file must fail closed");

        assert_eq!(std::fs::read(&target).unwrap(), b"unrelated");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o644
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_rejects_a_fifo_without_blocking() {
        let certs = unique_temp_dir();
        std::fs::create_dir_all(&certs).unwrap();
        nix::unistd::mkfifo(
            &certs.join("rootCA-key.pem"),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        std::fs::write(certs.join("rootCA.pem"), b"certificate").unwrap();

        let error = repair_root_ca_in_dir(
            &certs,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("FIFO Root CA entry must fail closed without waiting for a writer");

        assert!(error.to_string().contains("not a regular file"));
        let _ = std::fs::remove_dir_all(&certs);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_rejects_oversized_regular_files_before_reading() {
        let certs = unique_temp_dir();
        std::fs::create_dir_all(&certs).unwrap();
        std::fs::File::create(certs.join("rootCA.pem"))
            .unwrap()
            .set_len(ROOT_CA_MAX_BYTES + 1)
            .unwrap();
        std::fs::write(certs.join("rootCA-key.pem"), b"private key").unwrap();

        let error = repair_root_ca_in_dir(
            &certs,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("oversized Root CA entries must fail before parsing");

        assert!(error.to_string().contains("exceeds the maximum size"));
        let _ = std::fs::remove_dir_all(&certs);
    }

    #[test]
    #[cfg(unix)]
    fn unix_root_ca_pair_validation_rejects_a_fifo_without_blocking() {
        let certs = unique_temp_dir();
        std::fs::create_dir_all(&certs).unwrap();
        nix::unistd::mkfifo(
            &certs.join("rootCA.pem"),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        std::fs::write(certs.join("rootCA-key.pem"), b"private key").unwrap();

        let error = validate_root_ca_pair(&certs.join("rootCA.pem"), &certs.join("rootCA-key.pem"))
            .expect_err("FIFO Root CA entry must fail closed without waiting for a writer");

        assert!(error.to_string().contains("not a regular file"));
        let _ = std::fs::remove_dir_all(&certs);
    }

    #[test]
    #[cfg(unix)]
    fn unix_permission_validation_requires_regular_ca_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_temp_dir();
        std::fs::create_dir_all(dir.join("rootCA.pem")).unwrap();
        std::fs::write(dir.join("rootCA-key.pem"), b"key").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(
            dir.join("rootCA.pem"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        std::fs::set_permissions(
            dir.join("rootCA-key.pem"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        let error = validate_root_ca_permissions_in_dir(
            &dir,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("a directory cannot satisfy the Root CA certificate check");

        assert!(error.to_string().contains("regular file"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn unix_permission_validation_requires_a_real_ca_directory() {
        use std::os::unix::fs::PermissionsExt;

        let path = unique_temp_dir();
        std::fs::write(&path, b"not a directory").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();

        let error = validate_root_ca_permissions_in_dir(
            &path,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("a regular file cannot satisfy the Root CA directory check");

        assert!(error.to_string().contains("directory"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "requires a trusted locald CA installed by admin setup"]
    fn macos_trust_evaluation_uses_an_ssl_leaf_signed_by_the_installed_ca() {
        let certs_dir = get_certs_dir().expect("resolve installed Root CA directory");
        assert!(is_ca_path_trusted(&certs_dir.join("rootCA.pem")));

        let isolated = unique_temp_dir();
        std::fs::create_dir_all(&isolated).unwrap();
        let copied_certificate = isolated.join("copied-root.pem");
        std::fs::copy(certs_dir.join("rootCA.pem"), &copied_certificate).unwrap();
        assert!(!is_ca_path_trusted(&copied_certificate));
        assert!(!isolated.join("rootCA-key.pem").exists());

        let untrusted = isolated.join("untrusted-root.pem");
        let (untrusted_certificate, _) = generate_root_ca_pem().unwrap();
        std::fs::write(&untrusted, untrusted_certificate).unwrap();
        assert!(!is_ca_path_trusted(&untrusted));
        let _ = std::fs::remove_dir_all(&isolated);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_preserves_mismatched_material() {
        let dir = unique_temp_dir();
        std::fs::create_dir_all(&dir).expect("create Root CA directory");
        let (cert_pem, _) = generate_root_ca_pem().expect("generate certificate pair");
        let (_, other_key_pem) = generate_root_ca_pem().expect("generate other certificate pair");
        std::fs::write(dir.join("rootCA.pem"), &cert_pem).expect("write certificate");
        std::fs::write(dir.join("rootCA-key.pem"), &other_key_pem).expect("write mismatched key");

        let error = repair_root_ca_in_dir(
            &dir,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("mismatched Root CA must fail closed");

        assert!(error.to_string().contains("do not match"));
        assert_eq!(
            std::fs::read_to_string(dir.join("rootCA.pem")).unwrap(),
            cert_pem
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("rootCA-key.pem")).unwrap(),
            other_key_pem
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tls_handshake_requires_current_authorization_before_cache_reuse() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = unique_temp_dir();
        let authorized = Arc::new(Mutex::new(BTreeSet::from(["owned.localhost".to_owned()])));
        let policy = authorized.clone();
        let manager = Arc::new(
            CertManager::new_in_dir(&dir, move |requested| {
                let canonical = requested
                    .strip_suffix('.')
                    .unwrap_or(requested)
                    .to_ascii_lowercase();
                let is_authorized = policy.lock().ok()?.contains(&canonical);
                is_authorized.then_some(canonical)
            })
            .await
            .expect("create certificate manager"),
        );

        assert!(manager.resolve_server_name("OWNED.LOCALHOST.").is_some());
        assert_eq!(
            manager
                .cache
                .lock()
                .expect("certificate cache lock")
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["owned.localhost".to_owned()]
        );
        assert_eq!(
            tls_handshake_results(manager.clone(), "owned.localhost").await,
            (true, true)
        );

        authorized.lock().expect("authorization set lock").clear();
        assert!(manager.resolve_server_name("owned.localhost").is_none());
        assert_eq!(
            tls_handshake_results(manager.clone(), "owned.localhost").await,
            (false, false)
        );
        assert_eq!(
            tls_handshake_results(manager.clone(), "telemetry.vercel.com").await,
            (false, false)
        );
        assert_eq!(
            manager
                .cache
                .lock()
                .expect("certificate cache lock")
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["owned.localhost".to_owned()]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wildcard_authorization_reuses_one_bounded_certificate() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = unique_temp_dir();
        let manager = Arc::new(
            CertManager::new_in_dir(&dir, |requested| {
                let requested = requested
                    .strip_suffix('.')
                    .unwrap_or(requested)
                    .to_ascii_lowercase();
                matches!(
                    requested.as_str(),
                    "first.frame.app.localhost" | "second.frame.app.localhost"
                )
                .then(|| "*.frame.app.localhost".to_owned())
            })
            .await
            .expect("create wildcard certificate manager"),
        );

        assert_eq!(
            tls_handshake_results(manager.clone(), "first.frame.app.localhost").await,
            (true, true)
        );
        assert_eq!(
            tls_handshake_results(manager.clone(), "second.frame.app.localhost").await,
            (true, true)
        );
        assert_eq!(
            manager
                .cache
                .lock()
                .expect("certificate cache lock")
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["*.frame.app.localhost".to_owned()]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn unix_repair_under_canonicalizes_symlinked_anchor_but_rejects_symlinked_subdirs() {
        use std::os::unix::fs::symlink;

        let root = unique_temp_dir();
        let var_home = root.join("var").join("home").join("maya");
        std::fs::create_dir_all(&var_home).unwrap();
        let home_link = root.join("home");
        symlink(root.join("var").join("home"), &home_link).unwrap();
        let symlinked_anchor = home_link.join("maya");

        // OSTree-style `/home -> var/home` anchor succeeds and enforces exact modes.
        let created = repair_root_ca_in_dir_under(
            &symlinked_anchor,
            Path::new(".locald/certs"),
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect("canonicalized symlinked anchor should succeed");
        assert!(created.created);
        validate_root_ca_material_in_dir(&var_home.join(".locald/certs"))
            .expect("generated Root CA material is valid");
        validate_root_ca_permissions_in_dir(
            &var_home.join(".locald/certs"),
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect("generated Root CA permissions are exact");

        // A symlink inside locald-owned `.locald/certs` under the anchor still fails closed.
        let evil_home = root.join("var").join("home").join("evil");
        let evil_target = root.join("elsewhere");
        std::fs::create_dir_all(&evil_home).unwrap();
        std::fs::create_dir_all(&evil_target).unwrap();
        symlink(&evil_target, evil_home.join(".locald")).unwrap();

        let err = repair_root_ca_in_dir_under(
            &home_link.join("evil"),
            Path::new(".locald/certs"),
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
        .expect_err("symlinked .locald under anchor must fail closed");
        assert!(err.to_string().contains("not a real directory"));
        assert!(!evil_target.join("certs").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn get_certs_dir_respects_sudo_user() {
        let _guard = ENV_LOCK.lock().unwrap();

        let uid = nix::unistd::getuid();
        let user = nix::unistd::User::from_uid(uid).unwrap().unwrap();

        with_vars([("SUDO_USER", Some(user.name.clone()))], || {
            let dir = get_certs_dir().unwrap();
            assert_eq!(dir, user.dir.join(".locald").join("certs"));
        });
    }
}
