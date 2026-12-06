//! Menu bar agent management utilities (macOS).

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// Installed macOS menu bar agent application bundle directory name.
pub const AGENT_BUNDLE_NAME: &str = "locald-agent.app";

/// Legacy standalone menu bar agent binary name prior to `.app` bundle packaging.
pub const AGENT_LEGACY_BINARY_NAME: &str = "locald-agent";

/// Relative executable path inside [`AGENT_BUNDLE_NAME`].
pub const AGENT_EXECUTABLE_REL_PATH: &str = "Contents/MacOS/locald-agent";

/// Relative Info.plist path inside [`AGENT_BUNDLE_NAME`].
pub const AGENT_INFO_PLIST_REL_PATH: &str = "Contents/Info.plist";

/// File type and verified payload for an entry inside a packaged `locald-agent.app` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleEntryKind {
    /// Directory inside the bundle with its expected Unix permission bits (`0o7777`).
    Directory {
        /// Expected Unix permission bits.
        mode: u32,
    },
    /// Regular file inside the bundle with its expected Unix permission bits and exact bytes.
    File {
        /// Expected Unix permission bits.
        mode: u32,
        /// Exact expected file contents.
        bytes: Vec<u8>,
    },
}

/// Validated entry inside a packaged `locald-agent.app` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleEntry {
    /// Normalized path relative to the `locald-agent.app` bundle root.
    pub path: PathBuf,
    /// Directory or regular-file payload and permissions.
    pub kind: BundleEntryKind,
}

/// Parse and validate an uncompressed `.tar` archive representing `locald-agent.app`.
///
/// Entries must be normalized relative paths under the bundle root (for example
/// `Contents/Info.plist` and `Contents/MacOS/locald-agent`), contain only regular files
/// and directories with safe owner-controlled permissions (no special bits or
/// group/world write bits), and include the required Info.plist and executable.
///
/// # Errors
///
/// Returns an error if the tar stream is malformed, contains unsafe paths or
/// unsupported entry types (such as symlinks or hardlinks), has duplicate entries,
/// has unsafe permissions, or lacks the required bundle files.
pub fn parse_bundle_tar(tar_bytes: &[u8]) -> Result<Vec<BundleEntry>> {
    let mut archive = tar::Archive::new(std::io::Cursor::new(tar_bytes));
    let mut seen_explicit = BTreeSet::new();
    let mut entries = BTreeMap::new();

    for raw_entry in archive
        .entries()
        .context("Failed to read agent bundle archive")?
    {
        let mut entry = raw_entry.context("Failed to inspect agent bundle archive entry")?;
        let entry_type = entry.header().entry_type();
        let raw_path = entry
            .path()
            .context("Failed to decode agent bundle entry path")?
            .into_owned();

        let rel_path = normalize_relative_bundle_path(&raw_path)?;
        if rel_path.as_os_str().is_empty() {
            anyhow::ensure!(
                entry_type == tar::EntryType::Directory,
                "agent bundle root entry must be a directory"
            );
            continue;
        }

        anyhow::ensure!(
            seen_explicit.insert(rel_path.clone()),
            "duplicate entry in agent bundle archive: {}",
            rel_path.display()
        );

        let mode = entry
            .header()
            .mode()
            .context("Failed to read mode from agent bundle archive entry")?
            & 0o7777;
        anyhow::ensure!(
            mode & 0o7022 == 0,
            "unsafe mode {mode:04o} on agent bundle entry {}",
            rel_path.display()
        );

        let kind = match entry_type {
            tar::EntryType::Directory => {
                anyhow::ensure!(
                    mode & 0o700 == 0o700,
                    "directory entry {} must grant owner rwx permissions (found {mode:04o})",
                    rel_path.display()
                );
                BundleEntryKind::Directory { mode }
            }
            tar::EntryType::Regular => {
                let mut bytes = Vec::new();
                entry
                    .read_to_end(&mut bytes)
                    .with_context(|| format!("Failed to read {}", rel_path.display()))?;
                BundleEntryKind::File { mode, bytes }
            }
            other => {
                anyhow::bail!(
                    "unsupported entry type {other:?} in agent bundle archive at {}",
                    rel_path.display()
                );
            }
        };

        if let Some(existing) = entries.get(&rel_path) {
            anyhow::ensure!(
                matches!(
                    (existing, &kind),
                    (
                        BundleEntryKind::Directory { .. },
                        BundleEntryKind::Directory { .. }
                    )
                ),
                "conflicting entry types at {}",
                rel_path.display()
            );
        }
        entries.insert(rel_path, kind);
    }

    // Ensure every ancestor directory exists and no path sits underneath a regular file.
    let explicit_paths: Vec<PathBuf> = entries.keys().cloned().collect();
    for path in explicit_paths {
        let mut cursor = PathBuf::new();
        let components: Vec<_> = path.components().collect();
        for component in components.iter().take(components.len().saturating_sub(1)) {
            cursor.push(component.as_os_str());
            match entries.get(&cursor) {
                Some(BundleEntryKind::Directory { .. }) => {}
                Some(BundleEntryKind::File { .. }) => {
                    anyhow::bail!(
                        "agent bundle entry {} has regular-file ancestor {}",
                        path.display(),
                        cursor.display()
                    );
                }
                None => {
                    entries.insert(cursor.clone(), BundleEntryKind::Directory { mode: 0o755 });
                }
            }
        }
    }

    match entries.get(Path::new(AGENT_INFO_PLIST_REL_PATH)) {
        Some(BundleEntryKind::File { .. }) => {}
        _ => anyhow::bail!(
            "agent bundle archive is missing regular file {AGENT_INFO_PLIST_REL_PATH}"
        ),
    }
    match entries.get(Path::new(AGENT_EXECUTABLE_REL_PATH)) {
        Some(BundleEntryKind::File { mode, .. }) if mode & 0o111 != 0 => {}
        Some(BundleEntryKind::File { mode, .. }) => anyhow::bail!(
            "agent bundle executable {AGENT_EXECUTABLE_REL_PATH} is not executable (mode {mode:04o})"
        ),
        _ => {
            anyhow::bail!("agent bundle archive is missing executable {AGENT_EXECUTABLE_REL_PATH}")
        }
    }

    Ok(entries
        .into_iter()
        .map(|(path, kind)| BundleEntry { path, kind })
        .collect())
}

/// Pack a validated `locald-agent.app` directory into a deterministic uncompressed `.tar`.
///
/// # Errors
///
/// Returns an error if `bundle_dir` is missing, contains symlinks or unsupported
/// file types, or produces an invalid bundle archive.
#[allow(clippy::disallowed_methods)]
pub fn pack_bundle_tar(bundle_dir: &Path) -> Result<Vec<u8>> {
    let root_meta = std::fs::symlink_metadata(bundle_dir)
        .with_context(|| format!("could not inspect {}", bundle_dir.display()))?;
    anyhow::ensure!(
        !root_meta.file_type().is_symlink() && root_meta.is_dir(),
        "agent bundle source {} is not a real directory",
        bundle_dir.display()
    );

    let mut collected = BTreeMap::new();
    collect_directory_tree_for_pack(bundle_dir, Path::new(""), &mut collected)?;

    let mut builder = tar::Builder::new(Vec::new());
    for (rel_path, kind) in collected {
        let mut header = tar::Header::new_gnu();
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header
            .set_username("")
            .context("Failed to clear tar username")?;
        header
            .set_groupname("")
            .context("Failed to clear tar groupname")?;

        match kind {
            BundleEntryKind::Directory { mode } => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(mode);
                header.set_size(0);
                builder
                    .append_data(&mut header, &rel_path, std::io::empty())
                    .with_context(|| format!("Failed to write directory {}", rel_path.display()))?;
            }
            BundleEntryKind::File { mode, bytes } => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(mode);
                header.set_size(bytes.len() as u64);
                builder
                    .append_data(&mut header, &rel_path, bytes.as_slice())
                    .with_context(|| format!("Failed to write file {}", rel_path.display()))?;
            }
        }
    }

    let tar_bytes = builder
        .into_inner()
        .context("Failed to finalize agent bundle tar")?;
    parse_bundle_tar(&tar_bytes)?;
    Ok(tar_bytes)
}

/// Verify an installed `locald-agent.app` directory matches the expected tar archive.
///
/// Validates root ownership/permissions, rejects symlinks or special files anywhere
/// inside the bundle, and requires the installed tree's relative paths, modes, and
/// file contents to match the archive with no missing or extra entries.
///
/// # Errors
///
/// Returns an error describing the mismatch if the bundle is missing, invalid, or
/// differs from the archive.
#[allow(clippy::disallowed_methods)]
pub fn verify_bundle_integrity(
    bundle_dir: &Path,
    tar_bytes: &[u8],
    expected_owner: Option<(u32, u32)>,
) -> Result<()> {
    let expected_entries = parse_bundle_tar(tar_bytes)?;
    let expected: BTreeMap<PathBuf, BundleEntryKind> = expected_entries
        .into_iter()
        .map(|entry| (entry.path, entry.kind))
        .collect();

    let root_meta = std::fs::symlink_metadata(bundle_dir)
        .with_context(|| format!("could not inspect {}", bundle_dir.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        anyhow::bail!("{} is not a real directory", bundle_dir.display());
    }
    validate_metadata_unix(&root_meta, bundle_dir, 0o755, expected_owner)?;

    let mut actual = BTreeMap::new();
    collect_directory_tree_for_verify(bundle_dir, Path::new(""), expected_owner, &mut actual)?;

    for (path, expected_kind) in &expected {
        let Some(actual_kind) = actual.get(path) else {
            anyhow::bail!(
                "{} is missing expected bundle entry {}",
                bundle_dir.display(),
                path.display()
            );
        };
        if actual_kind != expected_kind {
            match (expected_kind, actual_kind) {
                (
                    BundleEntryKind::Directory { mode: exp_mode },
                    BundleEntryKind::Directory { mode: act_mode },
                ) => anyhow::bail!(
                    "{}/{} has mode {act_mode:04o}, expected {exp_mode:04o}",
                    bundle_dir.display(),
                    path.display()
                ),
                (
                    BundleEntryKind::File {
                        mode: exp_mode,
                        bytes: exp_bytes,
                    },
                    BundleEntryKind::File {
                        mode: act_mode,
                        bytes: act_bytes,
                    },
                ) => {
                    if act_mode != exp_mode {
                        anyhow::bail!(
                            "{}/{} has mode {act_mode:04o}, expected {exp_mode:04o}",
                            bundle_dir.display(),
                            path.display()
                        );
                    }
                    if act_bytes != exp_bytes {
                        anyhow::bail!(
                            "{}/{} does not match the embedded bundle",
                            bundle_dir.display(),
                            path.display()
                        );
                    }
                }
                _ => anyhow::bail!(
                    "{}/{} has unexpected entry type",
                    bundle_dir.display(),
                    path.display()
                ),
            }
        }
    }

    for extra_path in actual.keys() {
        if !expected.contains_key(extra_path) {
            anyhow::bail!(
                "{} contains unexpected entry {}",
                bundle_dir.display(),
                extra_path.display()
            );
        }
    }

    Ok(())
}

fn normalize_relative_bundle_path(path: &Path) -> Result<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("unsafe path in agent bundle archive: {}", path.display());
            }
        }
    }
    Ok(normalized)
}

#[allow(clippy::disallowed_methods)]
fn collect_directory_tree_for_pack(
    abs_dir: &Path,
    rel_dir: &Path,
    out: &mut BTreeMap<PathBuf, BundleEntryKind>,
) -> Result<()> {
    for entry in std::fs::read_dir(abs_dir)
        .with_context(|| format!("could not read directory {}", abs_dir.display()))?
    {
        let entry =
            entry.with_context(|| format!("could not read entry in {}", abs_dir.display()))?;
        let name = entry.file_name();
        let abs_path = entry.path();
        let rel_path = rel_dir.join(&name);
        let meta = std::fs::symlink_metadata(&abs_path)
            .with_context(|| format!("could not inspect {}", abs_path.display()))?;

        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "symlinks are not permitted in agent bundle: {}",
                abs_path.display()
            );
        }
        if meta.is_dir() {
            out.insert(rel_path.clone(), BundleEntryKind::Directory { mode: 0o755 });
            collect_directory_tree_for_pack(&abs_path, &rel_path, out)?;
        } else if meta.is_file() {
            let mode = normalized_file_mode(&meta);
            let bytes = std::fs::read(&abs_path)
                .with_context(|| format!("could not read {}", abs_path.display()))?;
            out.insert(rel_path, BundleEntryKind::File { mode, bytes });
        } else {
            anyhow::bail!(
                "unsupported file type in agent bundle: {}",
                abs_path.display()
            );
        }
    }
    Ok(())
}

#[allow(clippy::disallowed_methods)]
fn collect_directory_tree_for_verify(
    abs_dir: &Path,
    rel_dir: &Path,
    expected_owner: Option<(u32, u32)>,
    out: &mut BTreeMap<PathBuf, BundleEntryKind>,
) -> Result<()> {
    for entry in std::fs::read_dir(abs_dir)
        .with_context(|| format!("could not read directory {}", abs_dir.display()))?
    {
        let entry =
            entry.with_context(|| format!("could not read entry in {}", abs_dir.display()))?;
        let name = entry.file_name();
        let abs_path = entry.path();
        let rel_path = rel_dir.join(&name);
        let meta = std::fs::symlink_metadata(&abs_path)
            .with_context(|| format!("could not inspect {}", abs_path.display()))?;

        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "{} is a symlink, expected regular bundle entry",
                abs_path.display()
            );
        }
        if meta.is_dir() {
            let mode = metadata_mode_and_check_owner(&meta, &abs_path, expected_owner)?;
            out.insert(rel_path.clone(), BundleEntryKind::Directory { mode });
            collect_directory_tree_for_verify(&abs_path, &rel_path, expected_owner, out)?;
        } else if meta.is_file() {
            let mode = metadata_mode_and_check_owner(&meta, &abs_path, expected_owner)?;
            let bytes = std::fs::read(&abs_path)
                .with_context(|| format!("could not read {}", abs_path.display()))?;
            out.insert(rel_path, BundleEntryKind::File { mode, bytes });
        } else {
            anyhow::bail!("{} is not a regular file or directory", abs_path.display());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn normalized_file_mode(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    if meta.permissions().mode() & 0o111 != 0 {
        0o755
    } else {
        0o644
    }
}

#[cfg(not(unix))]
const fn normalized_file_mode(_meta: &std::fs::Metadata) -> u32 {
    0o644
}

#[cfg(unix)]
fn metadata_mode_and_check_owner(
    meta: &std::fs::Metadata,
    path: &Path,
    expected_owner: Option<(u32, u32)>,
) -> Result<u32> {
    use std::os::unix::fs::MetadataExt;

    if let Some((uid, gid)) = expected_owner
        && (meta.uid() != uid || meta.gid() != gid)
    {
        anyhow::bail!(
            "{} is owned by {}:{}, expected {uid}:{gid}",
            path.display(),
            meta.uid(),
            meta.gid()
        );
    }
    Ok(meta.mode() & 0o7777)
}

#[cfg(not(unix))]
const fn metadata_mode_and_check_owner(
    _meta: &std::fs::Metadata,
    _path: &Path,
    _expected_owner: Option<(u32, u32)>,
) -> Result<u32> {
    Ok(0o755)
}

#[cfg(unix)]
fn validate_metadata_unix(
    meta: &std::fs::Metadata,
    path: &Path,
    expected_mode: u32,
    expected_owner: Option<(u32, u32)>,
) -> Result<()> {
    let actual_mode = metadata_mode_and_check_owner(meta, path, expected_owner)?;
    if actual_mode != expected_mode {
        anyhow::bail!(
            "{} has mode {actual_mode:04o}, expected {expected_mode:04o}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
const fn validate_metadata_unix(
    _meta: &std::fs::Metadata,
    _path: &Path,
    _expected_mode: u32,
    _expected_owner: Option<(u32, u32)>,
) -> Result<()> {
    Ok(())
}

/// Install the agent binary to the specified path.
///
/// Writes the embedded bytes and sets executable permissions (0o755).
/// When running as root under `sudo`, chowns the file and parent directory
/// to the invoking user so that later non-root auto-updates can overwrite it.
///
/// # Errors
///
/// Returns an error if writing the file or setting permissions fails.
#[cfg(unix)]
#[allow(clippy::disallowed_methods)]
pub fn install(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("Failed to create agent directory")?;
    }

    std::fs::write(path, bytes).context("Failed to write agent binary")?;

    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).context("Failed to chmod agent binary")?;

    // When running under sudo, chown the agent binary and parent dir to the
    // invoking user so non-root auto-updates (e.g. `locald tray start`) can
    // overwrite the file later.
    if nix::unistd::geteuid().is_root()
        && let Ok(sudo_uid) = std::env::var("SUDO_UID")
        && let Ok(sudo_gid) = std::env::var("SUDO_GID")
        && let Ok(uid) = sudo_uid.parse::<u32>()
        && let Ok(gid) = sudo_gid.parse::<u32>()
    {
        let uid = nix::unistd::Uid::from_raw(uid);
        let gid = nix::unistd::Gid::from_raw(gid);
        if let Err(e) = nix::unistd::chown(path, Some(uid), Some(gid)) {
            tracing::warn!("Failed to chown agent binary: {e}");
        }
        if let Some(parent) = path.parent()
            && let Err(e) = nix::unistd::chown(parent, Some(uid), Some(gid))
        {
            tracing::warn!("Failed to chown agent directory: {e}");
        }
    }

    Ok(())
}

/// Verify the on-disk agent binary matches the expected bytes.
///
/// Returns `Ok(true)` if the binary exists and matches, `Ok(false)` if it
/// doesn't exist or differs, or an error if the file can't be read.
///
/// # Errors
///
/// Returns an error if the file exists but cannot be read.
#[allow(clippy::disallowed_methods)]
pub fn verify_integrity(agent_path: &Path, expected_bytes: &[u8]) -> Result<bool> {
    if !agent_path.exists() {
        return Ok(false);
    }

    let file_bytes = std::fs::read(agent_path).context("Failed to read agent binary")?;
    Ok(file_bytes == expected_bytes)
}

/// Returns the expected menu bar agent bundle directory inside the locald data directory.
///
/// On macOS: `~/Library/Application Support/locald/locald-agent.app`
///
/// # Errors
///
/// Returns an error if the home directory cannot be determined.
pub fn agent_bundle_path() -> Result<PathBuf> {
    let data_dir = crate::cert::locald_data_dir()?;
    Ok(data_dir.join(AGENT_BUNDLE_NAME))
}

/// Returns the expected menu bar agent executable path inside [`agent_bundle_path`].
///
/// On macOS: `~/Library/Application Support/locald/locald-agent.app/Contents/MacOS/locald-agent`
///
/// # Errors
///
/// Returns an error if the home directory cannot be determined.
pub fn agent_executable_path() -> Result<PathBuf> {
    Ok(agent_bundle_path()?.join(AGENT_EXECUTABLE_REL_PATH))
}

/// Returns the expected agent executable path inside the locald data directory.
///
/// On macOS: `~/Library/Application Support/locald/locald-agent.app/Contents/MacOS/locald-agent`
///
/// # Errors
///
/// Returns an error if the home directory cannot be determined.
pub fn agent_path() -> Result<PathBuf> {
    agent_executable_path()
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn write_sample_bundle(root: &Path, plist: &[u8], agent: &[u8]) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let bundle = root.join(AGENT_BUNDLE_NAME);
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(bundle.join("Contents/Resources")).unwrap();
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(
            bundle.join("Contents"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(
            bundle.join("Contents/MacOS"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(
            bundle.join("Contents/Resources"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let plist_path = bundle.join(AGENT_INFO_PLIST_REL_PATH);
        std::fs::write(&plist_path, plist).unwrap();
        std::fs::set_permissions(&plist_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let agent_path = bundle.join(AGENT_EXECUTABLE_REL_PATH);
        std::fs::write(&agent_path, agent).unwrap();
        std::fs::set_permissions(&agent_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        bundle
    }

    #[test]
    fn pack_and_parse_bundle_tar_is_deterministic_and_round_trips() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let bundle_a = write_sample_bundle(dir_a.path(), b"<plist/>", b"binary");
        let bundle_b = write_sample_bundle(dir_b.path(), b"<plist/>", b"binary");

        let tar_a = pack_bundle_tar(&bundle_a).unwrap();
        let tar_b = pack_bundle_tar(&bundle_b).unwrap();
        assert_eq!(tar_a, tar_b);

        let entries = parse_bundle_tar(&tar_a).unwrap();
        assert!(entries.iter().any(|entry| {
            entry.path == Path::new(AGENT_INFO_PLIST_REL_PATH)
                && matches!(
                    &entry.kind,
                    BundleEntryKind::File { mode: 0o644, bytes } if bytes == b"<plist/>"
                )
        }));
        assert!(entries.iter().any(|entry| {
            entry.path == Path::new(AGENT_EXECUTABLE_REL_PATH)
                && matches!(
                    &entry.kind,
                    BundleEntryKind::File { mode: 0o755, bytes } if bytes == b"binary"
                )
        }));

        verify_bundle_integrity(&bundle_a, &tar_a, None).unwrap();
    }

    #[test]
    fn parse_bundle_tar_rejects_traversal_symlinks_missing_files_and_unsafe_modes() {
        let append_entry = |builder: &mut tar::Builder<Vec<u8>>,
                            path: &str,
                            kind: tar::EntryType,
                            mode: u32,
                            data: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(mode);
            header.set_size(data.len() as u64);
            builder.append_data(&mut header, path, data).unwrap();
        };

        // Traversal (constructed in raw header bytes because `tar::Builder` rejects `..`)
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(3);
        header.as_mut_bytes()[..7].copy_from_slice(b"../evil");
        header.set_cksum();
        let mut raw_tar = header.as_bytes().to_vec();
        let mut data_block = [0u8; 512];
        data_block[..3].copy_from_slice(b"bad");
        raw_tar.extend_from_slice(&data_block);
        raw_tar.extend_from_slice(&[0u8; 1024]);
        assert!(parse_bundle_tar(&raw_tar).is_err());

        // Symlink
        let mut b = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_mode(0o777);
        header.set_link_name("/etc/passwd").unwrap();
        header.set_size(0);
        b.append_data(&mut header, "Contents/bad", std::io::empty())
            .unwrap();
        assert!(parse_bundle_tar(&b.into_inner().unwrap()).is_err());

        // Missing Info.plist
        let mut b = tar::Builder::new(Vec::new());
        append_entry(
            &mut b,
            AGENT_EXECUTABLE_REL_PATH,
            tar::EntryType::Regular,
            0o755,
            b"bin",
        );
        assert!(parse_bundle_tar(&b.into_inner().unwrap()).is_err());

        // Non-executable agent
        let mut b = tar::Builder::new(Vec::new());
        append_entry(
            &mut b,
            AGENT_INFO_PLIST_REL_PATH,
            tar::EntryType::Regular,
            0o644,
            b"<plist/>",
        );
        append_entry(
            &mut b,
            AGENT_EXECUTABLE_REL_PATH,
            tar::EntryType::Regular,
            0o644,
            b"bin",
        );
        assert!(parse_bundle_tar(&b.into_inner().unwrap()).is_err());

        // World-writable mode
        let mut b = tar::Builder::new(Vec::new());
        append_entry(
            &mut b,
            AGENT_INFO_PLIST_REL_PATH,
            tar::EntryType::Regular,
            0o666,
            b"<plist/>",
        );
        append_entry(
            &mut b,
            AGENT_EXECUTABLE_REL_PATH,
            tar::EntryType::Regular,
            0o755,
            b"bin",
        );
        assert!(parse_bundle_tar(&b.into_inner().unwrap()).is_err());
    }

    #[test]
    fn verify_bundle_integrity_rejects_tampering_extra_files_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bundle = write_sample_bundle(dir.path(), b"<plist/>", b"binary");
        let tar_bytes = pack_bundle_tar(&bundle).unwrap();
        let owner = (
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        );
        verify_bundle_integrity(&bundle, &tar_bytes, Some(owner)).unwrap();

        // Wrong owner fails
        assert!(
            verify_bundle_integrity(&bundle, &tar_bytes, Some((owner.0 + 1, owner.1))).is_err()
        );

        // Modified bytes fails
        std::fs::write(bundle.join(AGENT_INFO_PLIST_REL_PATH), b"<tampered/>").unwrap();
        assert!(verify_bundle_integrity(&bundle, &tar_bytes, Some(owner)).is_err());
        std::fs::write(bundle.join(AGENT_INFO_PLIST_REL_PATH), b"<plist/>").unwrap();

        // Wrong mode fails
        std::fs::set_permissions(
            bundle.join(AGENT_EXECUTABLE_REL_PATH),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(verify_bundle_integrity(&bundle, &tar_bytes, Some(owner)).is_err());
        std::fs::set_permissions(
            bundle.join(AGENT_EXECUTABLE_REL_PATH),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        // Extra unexpected file fails
        std::fs::write(bundle.join("Contents/extra"), b"unexpected").unwrap();
        assert!(verify_bundle_integrity(&bundle, &tar_bytes, Some(owner)).is_err());
        std::fs::remove_file(bundle.join("Contents/extra")).unwrap();

        // Symlink inside bundle fails
        std::os::unix::fs::symlink("/tmp", bundle.join("Contents/link")).unwrap();
        assert!(verify_bundle_integrity(&bundle, &tar_bytes, Some(owner)).is_err());
        std::fs::remove_file(bundle.join("Contents/link")).unwrap();

        // Missing file fails
        std::fs::remove_file(bundle.join(AGENT_INFO_PLIST_REL_PATH)).unwrap();
        assert!(verify_bundle_integrity(&bundle, &tar_bytes, Some(owner)).is_err());
    }

    #[test]
    fn verify_integrity_returns_false_for_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent-agent");
        assert!(!verify_integrity(&path, b"anything").unwrap());
    }

    #[test]
    fn verify_integrity_returns_true_for_matching_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locald-agent");
        std::fs::write(&path, b"hello agent").unwrap();
        assert!(verify_integrity(&path, b"hello agent").unwrap());
    }

    #[test]
    fn verify_integrity_returns_false_for_mismatched_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locald-agent");
        std::fs::write(&path, b"old version").unwrap();
        assert!(!verify_integrity(&path, b"new version").unwrap());
    }

    #[test]
    fn install_creates_dir_and_sets_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("locald-agent");
        install(&path, b"binary content").unwrap();

        assert!(path.exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"binary content");

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }
}
