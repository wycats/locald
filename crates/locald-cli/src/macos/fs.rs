use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use locald_publisher_protocol::STANDARD_COMMAND_SOCKET;

use super::paths::SetupOwner;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

pub(super) fn ensure_directory(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<OwnedFd> {
    if !path.is_absolute() {
        anyhow::bail!(
            "installation directory must be absolute: {}",
            path.display()
        );
    }

    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let mut directory = nix::fcntl::open("/", flags, nix::sys::stat::Mode::empty())
        .context("could not open the filesystem root safely")?;
    let mut current = PathBuf::from("/");

    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            if matches!(component, std::path::Component::RootDir) {
                continue;
            }
            anyhow::bail!(
                "installation directory has an unsupported component: {}",
                path.display()
            );
        };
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
                .with_context(|| format!("could not create {} safely", current.display()))?;
                nix::unistd::fsync(&directory)
                    .with_context(|| format!("could not sync {}", current.display()))?;
                let created =
                    nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
                        .with_context(|| format!("could not open {} safely", current.display()))?;
                nix::sys::stat::fchmod(&created, nix::sys::stat::Mode::from_bits_truncate(0o700))
                    .with_context(|| format!("could not secure {}", current.display()))?;
                nix::unistd::fchown(
                    &created,
                    Some(nix::unistd::Uid::from_raw(uid)),
                    Some(nix::unistd::Gid::from_raw(gid)),
                )
                .with_context(|| format!("could not assign {}", current.display()))?;
                created
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not open {} safely", current.display()));
            }
        };
        directory = next;
    }

    let mode = u16::try_from(mode).context("installation directory mode is out of range")?;
    nix::sys::stat::fchmod(&directory, nix::sys::stat::Mode::from_bits_truncate(mode))?;
    nix::unistd::fchown(
        &directory,
        Some(nix::unistd::Uid::from_raw(uid)),
        Some(nix::unistd::Gid::from_raw(gid)),
    )?;
    Ok(directory)
}

pub(crate) fn atomic_install_file_at(
    directory: &OwnedFd,
    path: &Path,
    bytes: &[u8],
    mode: u32,
    uid: u32,
    gid: u32,
) -> Result<()> {
    let name = path
        .file_name()
        .context("installation path has no file name")?;
    match nix::sys::stat::fstatat(directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(metadata)
            if !nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
                .contains(nix::sys::stat::SFlag::S_IFREG) =>
        {
            anyhow::bail!(
                "installation path is not a regular file: {}",
                path.display()
            );
        }
        Ok(_) | Err(nix::errno::Errno::ENOENT) => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not inspect {} safely", path.display()));
        }
    }
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = format!(
        ".{}.tmp.{}.{}",
        name.to_string_lossy(),
        std::process::id(),
        sequence
    );
    let temporary_fd = nix::fcntl::openat(
        directory,
        temporary.as_str(),
        nix::fcntl::OFlag::O_WRONLY
            | nix::fcntl::OFlag::O_CREAT
            | nix::fcntl::OFlag::O_EXCL
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .with_context(|| format!("could not create temporary file for {}", path.display()))?;
    let mut file = File::from(temporary_fd);
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        nix::unistd::fchown(
            &file,
            Some(nix::unistd::Uid::from_raw(uid)),
            Some(nix::unistd::Gid::from_raw(gid)),
        )?;
        file.sync_all()?;
        nix::fcntl::renameat(directory, temporary.as_str(), directory, name)
            .with_context(|| format!("could not publish {}", path.display()))?;
        nix::unistd::fsync(directory)
            .with_context(|| format!("could not synchronize {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = nix::unistd::unlinkat(
            directory,
            temporary.as_str(),
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        );
    }
    result
}

pub(crate) fn open_existing_directory(path: &Path) -> Result<Option<OwnedFd>> {
    if !path.is_absolute() {
        anyhow::bail!(
            "installation directory must be absolute: {}",
            path.display()
        );
    }

    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let mut directory = nix::fcntl::open("/", flags, nix::sys::stat::Mode::empty())
        .context("could not open the filesystem root safely")?;
    let mut current = PathBuf::from("/");
    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            if matches!(component, std::path::Component::RootDir) {
                continue;
            }
            anyhow::bail!(
                "installation directory has an unsupported component: {}",
                path.display()
            );
        };
        current.push(name);
        directory = match nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
        {
            Ok(next) => next,
            Err(nix::errno::Errno::ENOENT) => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not open {} safely", current.display()));
            }
        };
    }
    Ok(Some(directory))
}

pub(crate) fn remove_file_if_present_anchored(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("installation path has no parent: {}", path.display()))?;
    let name = path
        .file_name()
        .with_context(|| format!("installation path has no file name: {}", path.display()))?;
    let Some(directory) = open_existing_directory(parent)? else {
        return Ok(());
    };
    match nix::unistd::unlinkat(&directory, name, nix::unistd::UnlinkatFlags::NoRemoveDir) {
        Ok(()) => {
            nix::unistd::fsync(&directory)
                .with_context(|| format!("could not synchronize removal of {}", path.display()))?;
            Ok(())
        }
        Err(nix::errno::Errno::ENOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn remove_publisher_record_for_owner(owner: &SetupOwner, path: &Path) -> Result<()> {
    remove_owner_regular_file(owner, path, "publisher installation record")
}

pub(super) fn remove_stale_publisher_socket_for_owner(
    owner: &SetupOwner,
    path: &Path,
) -> Result<()> {
    remove_stale_unix_socket_for_owner(
        owner,
        path,
        "publisher socket",
        SocketParentAuthority::OwnerControlled,
    )
}

pub(super) fn remove_stale_command_socket_for_owner(owner: &SetupOwner, path: &Path) -> Result<()> {
    let parent_authority = if path == Path::new(STANDARD_COMMAND_SOCKET) {
        SocketParentAuthority::MacOsTemporaryDirectory
    } else {
        // Hermetic tests use an owner-controlled command-socket directory.
        SocketParentAuthority::OwnerControlled
    };
    remove_stale_unix_socket_for_owner(owner, path, "command socket", parent_authority)
}

#[derive(Debug, Clone, Copy)]
enum SocketParentAuthority {
    OwnerControlled,
    MacOsTemporaryDirectory,
}

fn remove_stale_unix_socket_for_owner(
    owner: &SetupOwner,
    path: &Path,
    role: &str,
    parent_authority: SocketParentAuthority,
) -> Result<()> {
    let requested_parent = path
        .parent()
        .with_context(|| format!("{role} has no parent directory"))?;
    // `/tmp` is the system-owned `/private/tmp` symlink on macOS. Open the
    // stable real directory directly so descriptor-anchored inspection does
    // not follow an attacker-controlled path component.
    let parent = match parent_authority {
        SocketParentAuthority::OwnerControlled => requested_parent,
        SocketParentAuthority::MacOsTemporaryDirectory => Path::new("/private/tmp"),
    };
    let Some(directory) = open_existing_directory(parent)? else {
        return Ok(());
    };
    let name = path
        .file_name()
        .with_context(|| format!("{role} has no file name"))?;
    let metadata =
        match nix::sys::stat::fstatat(&directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not inspect {} safely", path.display()));
            }
        };
    let directory_metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    let directory_mode = directory_metadata.st_mode & 0o7777;
    let directory_is_safe = match parent_authority {
        SocketParentAuthority::OwnerControlled => {
            directory_metadata.st_uid == owner.uid && directory_mode & 0o022 == 0
        }
        SocketParentAuthority::MacOsTemporaryDirectory => {
            directory_metadata.st_uid == 0
                && directory_mode & libc::S_ISVTX as libc::mode_t != 0
                && directory_mode & 0o002 != 0
        }
    };
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(directory_metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR
            && directory_is_safe,
        "{role} directory at {} is not a safe teardown directory",
        parent.display()
    );
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFSOCK
            && metadata.st_uid == owner.uid,
        "{role} at {} is not an owner-controlled Unix socket",
        path.display()
    );

    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => anyhow::bail!("{role} at {} still has an active listener", path.display()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not prove {role} {} is stale", path.display()));
        }
    }

    let current =
        match nix::sys::stat::fstatat(&directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not recheck {} safely", path.display()));
            }
        };
    let same_file = current.st_dev == metadata.st_dev && current.st_ino == metadata.st_ino;
    let same_owner = current.st_uid == owner.uid;
    let remains_socket = nix::sys::stat::SFlag::from_bits_truncate(current.st_mode)
        == nix::sys::stat::SFlag::S_IFSOCK;
    anyhow::ensure!(
        same_file && same_owner && remains_socket,
        "{role} at {} changed while proving it stale",
        path.display()
    );
    nix::unistd::unlinkat(&directory, name, nix::unistd::UnlinkatFlags::NoRemoveDir)
        .with_context(|| format!("could not remove stale {role} {}", path.display()))?;
    nix::unistd::fsync(&directory).with_context(|| {
        format!(
            "could not synchronize stale {role} removal at {}",
            path.display()
        )
    })?;
    match nix::sys::stat::fstatat(&directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(nix::errno::Errno::ENOENT) => Ok(()),
        Ok(_) => anyhow::bail!("{role} at {} still exists after removal", path.display()),
        Err(error) => {
            Err(error).with_context(|| format!("could not verify removal of {}", path.display()))
        }
    }
}

pub(super) fn remove_owner_regular_file(owner: &SetupOwner, path: &Path, role: &str) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{role} has no parent"))?;
    let Some(directory) = open_existing_directory(parent)? else {
        return Ok(());
    };
    let directory_metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(directory_metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR
            && directory_metadata.st_uid == owner.uid,
        "{role} directory at {} is not owned by the setup user",
        parent.display()
    );
    remove_owner_regular_file_at(&directory, path, owner.uid, role)
}

pub(super) fn remove_owner_regular_file_at(
    directory: &OwnedFd,
    path: &Path,
    owner_uid: u32,
    role: &str,
) -> Result<()> {
    let name = path
        .file_name()
        .with_context(|| format!("{role} has no file name"))?;
    let metadata =
        match nix::sys::stat::fstatat(directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not inspect {} safely", path.display()));
            }
        };
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFREG
            && metadata.st_uid == owner_uid,
        "{role} at {} is not an owner-controlled regular file",
        path.display()
    );
    nix::unistd::unlinkat(directory, name, nix::unistd::UnlinkatFlags::NoRemoveDir)
        .with_context(|| format!("could not remove {} safely", path.display()))?;
    nix::unistd::fsync(directory)
        .with_context(|| format!("could not synchronize removal of {}", path.display()))
}

pub(super) fn remove_owner_directory_tree(
    owner: &SetupOwner,
    path: &Path,
    role: &str,
) -> Result<()> {
    use std::os::fd::AsFd;

    let parent = path
        .parent()
        .with_context(|| format!("{role} has no parent"))?;
    let Some(directory) = open_existing_directory(parent)? else {
        return Ok(());
    };
    let directory_metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(directory_metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR
            && directory_metadata.st_uid == owner.uid,
        "{role} directory at {} is not owned by the setup user",
        parent.display()
    );
    let name = path
        .file_name()
        .with_context(|| format!("{role} has no directory name"))?;
    remove_dir_tree_at(directory.as_fd(), name, owner.uid, role)
}

fn remove_dir_tree_at(
    parent: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
    owner_uid: u32,
    role: &str,
) -> Result<()> {
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt;

    let metadata =
        match nix::sys::stat::fstatat(parent, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "could not inspect {role} `{}` safely",
                        Path::new(name).display()
                    )
                });
            }
        };
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR
            && metadata.st_uid == owner_uid,
        "{role} `{}` is not an owner-controlled directory",
        Path::new(name).display()
    );

    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let fd = nix::fcntl::openat(parent, name, flags, nix::sys::stat::Mode::empty())
        .with_context(|| format!("could not open {role} `{}`", Path::new(name).display()))?;
    let opened = nix::sys::stat::fstat(&fd).with_context(|| {
        format!(
            "could not verify opened {role} `{}`",
            Path::new(name).display()
        )
    })?;
    anyhow::ensure!(
        opened.st_dev == metadata.st_dev
            && opened.st_ino == metadata.st_ino
            && opened.st_uid == owner_uid,
        "{role} `{}` changed while opening safely",
        Path::new(name).display()
    );

    let mut dir = nix::dir::Dir::from_fd(fd)
        .with_context(|| format!("could not read {role} `{}`", Path::new(name).display()))?;
    let mut children = Vec::new();
    for entry in dir.iter() {
        let entry = entry
            .with_context(|| format!("could not iterate {role} `{}`", Path::new(name).display()))?;
        let raw_name = entry.file_name().to_bytes();
        if raw_name == b"." || raw_name == b".." {
            continue;
        }
        children.push(std::ffi::OsStr::from_bytes(raw_name).to_os_string());
    }

    for child in children {
        let child_meta = nix::sys::stat::fstatat(
            dir.as_fd(),
            child.as_os_str(),
            nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .with_context(|| {
            format!(
                "could not inspect `{}` inside {role}",
                child.to_string_lossy()
            )
        })?;
        let kind = nix::sys::stat::SFlag::from_bits_truncate(child_meta.st_mode);
        if kind == nix::sys::stat::SFlag::S_IFDIR {
            remove_dir_tree_at(dir.as_fd(), child.as_os_str(), owner_uid, role)?;
        } else if kind == nix::sys::stat::SFlag::S_IFREG {
            anyhow::ensure!(
                child_meta.st_uid == owner_uid,
                "`{}` inside {role} is not owned by the setup user",
                child.to_string_lossy()
            );
            nix::unistd::unlinkat(
                dir.as_fd(),
                child.as_os_str(),
                nix::unistd::UnlinkatFlags::NoRemoveDir,
            )
            .with_context(|| {
                format!(
                    "could not remove `{}` inside {role}",
                    child.to_string_lossy()
                )
            })?;
        } else {
            anyhow::bail!(
                "`{}` inside {role} is not a regular file or directory",
                child.to_string_lossy()
            );
        }
    }

    nix::unistd::fsync(dir.as_fd()).with_context(|| {
        format!(
            "could not synchronize {role} `{}`",
            Path::new(name).display()
        )
    })?;
    drop(dir);

    nix::unistd::unlinkat(parent, name, nix::unistd::UnlinkatFlags::RemoveDir)
        .with_context(|| format!("could not remove {role} `{}`", Path::new(name).display()))?;
    nix::unistd::fsync(parent).with_context(|| format!("could not synchronize removal of {role}"))
}

fn renameat_swap(directory: &OwnedFd, from_name: &str, to_name: &std::ffi::OsStr) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let from = std::ffi::CString::new(from_name).context("staging bundle name contains NUL")?;
    let to =
        std::ffi::CString::new(to_name.as_bytes()).context("target bundle name contains NUL")?;
    // SAFETY: `directory` stays open and valid for the duration of `renameatx_np`,
    // and both `from` and `to` are valid NUL-terminated C strings.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::renameatx_np(
            directory.as_raw_fd(),
            from.as_ptr(),
            directory.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "could not atomically swap `{from_name}` and `{}`",
                Path::new(to_name).display()
            )
        });
    }
    Ok(())
}

fn open_or_descend_bundle_parent(
    staging_fd: std::os::fd::BorrowedFd<'_>,
    rel_path: &Path,
) -> Result<(OwnedFd, std::ffi::OsString)> {
    use std::os::fd::AsFd;

    let mut components: Vec<_> = rel_path.components().collect();
    let Some(std::path::Component::Normal(leaf)) = components.pop() else {
        anyhow::bail!(
            "bundle entry path missing leaf name: {}",
            rel_path.display()
        );
    };
    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let mut current = staging_fd
        .try_clone_to_owned()
        .context("could not duplicate staging bundle directory handle")?;
    for component in components {
        let std::path::Component::Normal(part) = component else {
            anyhow::bail!(
                "unsupported path component in bundle entry: {}",
                rel_path.display()
            );
        };
        current = nix::fcntl::openat(current.as_fd(), part, flags, nix::sys::stat::Mode::empty())
            .with_context(|| {
            format!(
                "could not open bundle parent directory for {}",
                rel_path.display()
            )
        })?;
    }
    Ok((current, leaf.to_os_string()))
}

pub(super) fn atomic_install_agent_bundle_at(
    directory: &OwnedFd,
    bundle_path: &Path,
    bundle_tar_bytes: &[u8],
    uid: u32,
    gid: u32,
) -> Result<()> {
    use locald_utils::agent::BundleEntryKind;
    use std::os::fd::AsFd;

    let entries = locald_utils::agent::parse_bundle_tar(bundle_tar_bytes)
        .context("invalid embedded menu bar agent bundle archive")?;
    let bundle_name = bundle_path
        .file_name()
        .context("agent bundle path has no directory name")?;

    let existing = match nix::sys::stat::fstatat(
        directory,
        bundle_name,
        nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(metadata) => {
            anyhow::ensure!(
                nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
                    == nix::sys::stat::SFlag::S_IFDIR,
                "installation path is not a directory: {}",
                bundle_path.display()
            );
            true
        }
        Err(nix::errno::Errno::ENOENT) => false,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not inspect {} safely", bundle_path.display()));
        }
    };

    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let staging = format!(
        ".{}.tmp.{}.{}",
        bundle_name.to_string_lossy(),
        std::process::id(),
        sequence
    );
    nix::sys::stat::mkdirat(
        directory,
        staging.as_str(),
        nix::sys::stat::Mode::from_bits_truncate(0o700),
    )
    .with_context(|| {
        format!(
            "could not create temporary bundle for {}",
            bundle_path.display()
        )
    })?;

    let mut swapped = false;
    let result = (|| -> Result<()> {
        let dir_flags = nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_DIRECTORY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC;
        let staging_fd = nix::fcntl::openat(
            directory,
            staging.as_str(),
            dir_flags,
            nix::sys::stat::Mode::empty(),
        )
        .with_context(|| {
            format!(
                "could not open staging bundle directory for {}",
                bundle_path.display()
            )
        })?;
        nix::sys::stat::fchmod(&staging_fd, nix::sys::stat::Mode::from_bits_truncate(0o755))?;
        nix::unistd::fchown(
            &staging_fd,
            Some(nix::unistd::Uid::from_raw(uid)),
            Some(nix::unistd::Gid::from_raw(gid)),
        )?;

        for entry in &entries {
            let (parent_fd, leaf) = open_or_descend_bundle_parent(staging_fd.as_fd(), &entry.path)?;
            match &entry.kind {
                BundleEntryKind::Directory { mode } => {
                    nix::sys::stat::mkdirat(
                        &parent_fd,
                        leaf.as_os_str(),
                        nix::sys::stat::Mode::from_bits_truncate(0o700),
                    )
                    .with_context(|| {
                        format!("could not create bundle directory {}", entry.path.display())
                    })?;
                    let child_fd = nix::fcntl::openat(
                        &parent_fd,
                        leaf.as_os_str(),
                        dir_flags,
                        nix::sys::stat::Mode::empty(),
                    )?;
                    let mode_bits =
                        u16::try_from(*mode).context("bundle directory mode is out of range")?;
                    nix::sys::stat::fchmod(
                        &child_fd,
                        nix::sys::stat::Mode::from_bits_truncate(mode_bits),
                    )?;
                    nix::unistd::fchown(
                        &child_fd,
                        Some(nix::unistd::Uid::from_raw(uid)),
                        Some(nix::unistd::Gid::from_raw(gid)),
                    )?;
                    nix::unistd::fsync(&parent_fd)?;
                }
                BundleEntryKind::File { mode, bytes } => {
                    let file_fd = nix::fcntl::openat(
                        &parent_fd,
                        leaf.as_os_str(),
                        nix::fcntl::OFlag::O_WRONLY
                            | nix::fcntl::OFlag::O_CREAT
                            | nix::fcntl::OFlag::O_EXCL
                            | nix::fcntl::OFlag::O_NOFOLLOW
                            | nix::fcntl::OFlag::O_CLOEXEC,
                        nix::sys::stat::Mode::from_bits_truncate(0o600),
                    )
                    .with_context(|| {
                        format!("could not create bundle file {}", entry.path.display())
                    })?;
                    let mut file = File::from(file_fd);
                    file.write_all(bytes)?;
                    file.set_permissions(std::fs::Permissions::from_mode(*mode))?;
                    nix::unistd::fchown(
                        &file,
                        Some(nix::unistd::Uid::from_raw(uid)),
                        Some(nix::unistd::Gid::from_raw(gid)),
                    )?;
                    file.sync_all()?;
                    nix::unistd::fsync(&parent_fd)?;
                }
            }
        }

        nix::unistd::fsync(&staging_fd)?;
        drop(staging_fd);

        if existing {
            renameat_swap(directory, staging.as_str(), bundle_name)?;
            swapped = true;
            nix::unistd::fsync(directory)
                .with_context(|| format!("could not synchronize {}", bundle_path.display()))?;
            remove_dir_tree_at(
                directory.as_fd(),
                std::ffi::OsStr::new(staging.as_str()),
                uid,
                "previous menu bar agent bundle",
            )?;
        } else {
            nix::fcntl::renameat(directory, staging.as_str(), directory, bundle_name)
                .with_context(|| format!("could not publish {}", bundle_path.display()))?;
            swapped = true;
            nix::unistd::fsync(directory)
                .with_context(|| format!("could not synchronize {}", bundle_path.display()))?;
        }
        Ok(())
    })();

    if result.is_err() && !swapped {
        let _ = remove_dir_tree_at(
            directory.as_fd(),
            std::ffi::OsStr::new(staging.as_str()),
            uid,
            "staging menu bar agent bundle",
        );
    }
    result
}

/// Atomically install `locald-agent.app` for the current user (cleaning up any
/// legacy bare `locald-agent` file).
pub(crate) fn install_agent_bundle_for_current_user(bundle_tar_bytes: &[u8]) -> Result<()> {
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let bundle_path = locald_utils::agent::agent_bundle_path()?;
    let parent = bundle_path
        .parent()
        .context("agent bundle path has no parent directory")?;
    let directory = ensure_directory(parent, uid, gid, 0o700)
        .context("could not repair the locald application-support directory")?;
    atomic_install_agent_bundle_at(&directory, &bundle_path, bundle_tar_bytes, uid, gid)
        .context("could not install the embedded menu bar agent bundle")?;
    let legacy_path = parent.join(locald_utils::agent::AGENT_LEGACY_BINARY_NAME);
    remove_owner_regular_file_at(&directory, &legacy_path, uid, "legacy menu bar agent")
        .context("could not remove the legacy standalone menu bar agent")
}
