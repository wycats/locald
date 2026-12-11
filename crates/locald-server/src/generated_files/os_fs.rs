use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
#[cfg(unix)]
use cap_std::fs::{MetadataExt as CapMetadataExt, OpenOptionsExt as CapOpenOptionsExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use sha2::{Digest, Sha256};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::ffi::CString;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::{AsRawFd, FromRawFd};

use super::template::canonical_caseless;
use super::types::{
    ProjectionFileIdentity, ProjectionFilesystemIdentity, io_error_proves_stale_projection_parent,
    stale_projection_parent_error,
};

#[cfg(target_os = "macos")]
const PROJECTION_PROVENANCE_XATTR: &[u8] = b"com.locald.projection-id\0";
#[cfg(target_os = "linux")]
const PROJECTION_PROVENANCE_XATTR: &[u8] = b"user.locald.projection-id\0";

pub(super) const fn project_path_supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

pub(super) fn projection_file_identity(metadata: &cap_std::fs::Metadata) -> ProjectionFileIdentity {
    ProjectionFileIdentity {
        #[cfg(unix)]
        device: CapMetadataExt::dev(metadata),
        #[cfg(unix)]
        inode: CapMetadataExt::ino(metadata),
        #[cfg(not(unix))]
        unsupported: true,
    }
}

pub(super) fn projection_file_identity_from_std(
    metadata: &std::fs::Metadata,
) -> ProjectionFileIdentity {
    ProjectionFileIdentity {
        #[cfg(unix)]
        device: {
            use std::os::unix::fs::MetadataExt;
            metadata.dev()
        },
        #[cfg(unix)]
        inode: {
            use std::os::unix::fs::MetadataExt;
            metadata.ino()
        },
        #[cfg(not(unix))]
        unsupported: true,
    }
}

pub(super) fn is_matching_regular_file(
    metadata: &cap_std::fs::Metadata,
    expected_identity: &ProjectionFileIdentity,
) -> bool {
    metadata.is_file()
        && !metadata.file_type().is_symlink()
        && projection_file_identity(metadata) == *expected_identity
}

pub(super) fn open_readonly_nofollow(dir: &Dir, path: &Path) -> std::io::Result<cap_std::fs::File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    dir.open_with(path, &options)
}

pub(super) fn projection_contents_match_bounded(
    file: &mut cap_std::fs::File,
    expected_size: u64,
    expected_digest: &[u8; 32],
) -> Result<bool> {
    use std::io::Read as _;

    let mut hasher = Sha256::new();
    let mut remaining = expected_size;
    let mut buffer = [0_u8; 8192];
    while remaining > 0 {
        let limit = usize::try_from(remaining.min(buffer.len() as u64))
            .expect("bounded digest chunk fits usize");
        let read = file.read(&mut buffer[..limit])?;
        if read == 0 {
            return Ok(false);
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    let mut extra = [0_u8; 1];
    if file.read(&mut extra)? != 0 {
        return Ok(false);
    }
    Ok(<[u8; 32]>::from(hasher.finalize()) == *expected_digest)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(unsafe_code)] // File-descriptor xattrs bind provenance to the selected inode.
pub(super) fn set_projection_provenance(
    file: &cap_std::fs::File,
    projection_id: &str,
) -> Result<()> {
    let name = PROJECTION_PROVENANCE_XATTR.as_ptr().cast();
    let value = projection_id.as_bytes();
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            name,
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            name,
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
            .context("failed to bind generated-file projection provenance to its selected inode")
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(unsafe_code)] // File-descriptor xattrs verify the already-open selected inode.
pub(super) fn projection_provenance_matches(
    file: &cap_std::fs::File,
    projection_id: &str,
) -> Result<bool> {
    let mut value = [0_u8; 64];
    let name = PROJECTION_PROVENANCE_XATTR.as_ptr().cast();
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            name,
            value.as_mut_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            name,
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        #[cfg(target_os = "macos")]
        if error.raw_os_error() == Some(libc::ENOATTR) {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        if error.raw_os_error() == Some(libc::ENODATA) {
            return Ok(false);
        }
        if error.raw_os_error() == Some(libc::ERANGE) {
            return Ok(false);
        }
        return Err(error).context("failed to read generated-file projection provenance");
    }
    let size = usize::try_from(result).context("projection provenance length is invalid")?;
    Ok(value.get(..size) == Some(projection_id.as_bytes()))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn set_projection_provenance(
    _file: &cap_std::fs::File,
    _projection_id: &str,
) -> Result<()> {
    anyhow::bail!("generated-file projection provenance is supported only on macOS and Linux")
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn projection_provenance_matches(
    _file: &cap_std::fs::File,
    _projection_id: &str,
) -> Result<bool> {
    Ok(false)
}

pub(super) fn open_exact_project_parent(
    canonical_project_root: &Path,
    expected_project_root_identity: &ProjectionFileIdentity,
    parent_relative_path: &Path,
    expected_parent_identity: &ProjectionFileIdentity,
) -> Result<Dir> {
    let current = open_project_parent_nofollow(
        canonical_project_root,
        expected_project_root_identity,
        parent_relative_path,
    )?;
    if projection_file_identity(&current.dir_metadata()?) != *expected_parent_identity {
        return Err(stale_projection_parent_error(format!(
            "generated-file project_path parent identity changed at `{}`",
            canonical_project_root.join(parent_relative_path).display()
        )));
    }
    Ok(current)
}

pub(super) fn open_project_parent_nofollow(
    canonical_project_root: &Path,
    expected_project_root_identity: &ProjectionFileIdentity,
    parent_relative_path: &Path,
) -> Result<Dir> {
    let root =
        Dir::open_ambient_dir(canonical_project_root, ambient_authority()).map_err(|error| {
            if io_error_proves_stale_projection_parent(&error) {
                stale_projection_parent_error(format!(
                    "generated-file project root is no longer reachable at `{}`: {error}",
                    canonical_project_root.display()
                ))
            } else {
                error.into()
            }
        })?;
    if projection_file_identity(&root.dir_metadata()?) != *expected_project_root_identity {
        return Err(stale_projection_parent_error(format!(
            "generated-file project root identity changed at `{}`",
            canonical_project_root.display()
        )));
    }
    let mut current = root;
    for component in parent_relative_path.components() {
        let Component::Normal(component) = component else {
            anyhow::bail!("generated-file projection parent contains an unsafe component");
        };
        current = open_directory_component_nofollow(&current, component).map_err(|error| {
            if io_error_proves_stale_projection_parent(&error) {
                stale_projection_parent_error(format!(
                    "generated-file project_path parent is no longer reachable at `{}`: {error}",
                    canonical_project_root.join(parent_relative_path).display()
                ))
            } else {
                anyhow::Error::from(error).context(format!(
                    "failed to open generated-file project_path parent `{}` without following symlinks",
                    canonical_project_root.join(parent_relative_path).display()
                ))
            }
        })?;
    }
    Ok(current)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(unsafe_code)] // Converts the owned descriptor returned by openat into a capability.
fn open_directory_component_nofollow(
    parent: &Dir,
    component: &std::ffi::OsStr,
) -> std::io::Result<Dir> {
    use std::os::unix::ffi::OsStrExt as _;

    let component = CString::new(component.as_bytes())
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    // SAFETY: the component C string lives for the call; openat returns a new
    // owned descriptor or -1, and O_NOFOLLOW rejects a final symlink.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            component.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh owned descriptor returned by successful openat.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    Ok(Dir::from_std_file(file))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn open_directory_component_nofollow(
    _parent: &Dir,
    _component: &std::ffi::OsStr,
) -> std::io::Result<Dir> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "generated-file project_path is supported only on macOS and Linux",
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(unsafe_code)] // The platform no-replace rename is the atomic ownership boundary.
pub(super) fn rename_projection_noreplace(
    from_root: &Dir,
    from: &Path,
    to_root: &Dir,
    to: &Path,
) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;

    let from = CString::new(from.as_os_str().as_bytes())
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    let to = CString::new(to.as_os_str().as_bytes())
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    let from_fd = from_root.as_raw_fd();
    let to_fd = to_root.as_raw_fd();
    #[cfg(target_os = "macos")]
    // SAFETY: both C strings live for the call and both directory descriptors
    // are open capabilities for the recorded source and destination roots.
    let result = unsafe {
        libc::renameatx_np(
            from_fd,
            from.as_ptr(),
            to_fd,
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_fd,
            from.as_ptr(),
            to_fd,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        ) as libc::c_int
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn rename_projection_noreplace(
    _from_root: &Dir,
    _from: &Path,
    _to_root: &Dir,
    _to: &Path,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "generated-file project_path cleanup is supported only on macOS and Linux",
    ))
}

#[allow(unsafe_code)] // statx binds the comparison to the selected directory mount.
pub(super) fn projection_filesystem_identity(dir: &Dir) -> Result<ProjectionFilesystemIdentity> {
    let metadata = dir.dir_metadata()?;
    #[cfg(target_os = "linux")]
    let mount_id = {
        let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
        // SAFETY: `dir` owns a valid descriptor, the empty path is NUL-terminated,
        // and `stat` points to writable storage for the duration of the call.
        let result = unsafe {
            libc::statx(
                dir.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                libc::STATX_MNT_ID,
                stat.as_mut_ptr(),
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to inspect generated-file filesystem mount identity");
        }
        // SAFETY: a successful `statx` initialized the output structure.
        let stat = unsafe { stat.assume_init() };
        anyhow::ensure!(
            stat.stx_mask & libc::STATX_MNT_ID != 0,
            "generated-file filesystem mount identity is unavailable"
        );
        stat.stx_mnt_id
    };
    Ok(ProjectionFilesystemIdentity {
        #[cfg(unix)]
        device: CapMetadataExt::dev(&metadata),
        #[cfg(not(unix))]
        device: 0,
        #[cfg(target_os = "linux")]
        mount_id,
    })
}

pub(super) fn selected_projection_entry_name(
    parent: &Dir,
    requested_name: &Path,
    target_metadata: &cap_std::fs::Metadata,
) -> Result<PathBuf> {
    let target_identity = projection_file_identity(target_metadata);
    let mut case_match = None;
    for entry in parent.entries()? {
        let entry = entry?;
        let entry_name = entry.file_name();
        if !entry.file_type()?.is_file() {
            continue;
        }
        let entry_metadata = entry.metadata()?;
        if projection_file_identity(&entry_metadata) != target_identity {
            continue;
        }
        if Path::new(&entry_name) == requested_name {
            return Ok(PathBuf::from(entry_name));
        }
        if entry_name
            .to_str()
            .zip(requested_name.to_str())
            .is_some_and(|(actual, requested)| {
                canonical_caseless(actual) == canonical_caseless(requested)
            })
        {
            anyhow::ensure!(
                case_match.is_none(),
                "generated-file project_path selected multiple case-equivalent directory entries"
            );
            case_match = Some(PathBuf::from(entry_name));
        }
    }
    case_match.context(
        "generated-file project_path changed while locald was selecting its directory entry",
    )
}

pub(super) fn open_source_under_project_capability(
    canonical_root: &Path,
    configured: &Path,
    expected_root_identity: &ProjectionFileIdentity,
) -> std::io::Result<std::fs::File> {
    let root = Dir::open_ambient_dir(canonical_root, ambient_authority())?;
    let opened_root = root.dir_metadata()?;
    if projection_file_identity(&opened_root) != *expected_root_identity {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "generated-file project root changed while opening the source",
        ));
    }
    open_source_from_root_capability(&root, configured)
}

pub(super) fn open_source_from_root_capability(
    root: &Dir,
    configured: &Path,
) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK);
    root.open_with(configured, &options)
        .map(cap_std::fs::File::into_std)
}

pub(super) async fn create_private_directory(path: &Path, recursive: bool) -> Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path).await.with_context(|| {
        format!(
            "failed to create generated-file directory `{}`",
            path.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .await
            .with_context(|| {
                format!(
                    "failed to make generated-file directory private `{}`",
                    path.display()
                )
            })?;
    }

    Ok(())
}

pub(super) async fn sync_directory(path: &Path) -> Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        std::fs::File::open(&path)
            .and_then(|directory| directory.sync_all())
            .with_context(|| format!("failed to sync directory `{}`", path.display()))
    })
    .await
    .context("generated-file directory sync task failed")?
}
