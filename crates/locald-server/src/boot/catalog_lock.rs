use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use anyhow::{Context, Result};
use nix::unistd::execve;
use tracing::{error, info};

pub(super) const INHERITED_CATALOG_WRITER_LOCK_FD: &str = "LOCALD_INTERNAL_CATALOG_WRITER_LOCK_FD";

#[derive(Debug)]
pub(super) struct CatalogWriterLock {
    pub(super) file: File,
}

impl CatalogWriterLock {
    pub(super) fn acquire(inherited_fd: Option<RawFd>) -> Result<Self> {
        let path = locald_core::storage::data_dir().join("catalog.writer.lock");
        inherited_fd.map_or_else(|| Self::acquire_at(&path), |fd| Self::adopt_at(&path, fd))
    }

    #[allow(unsafe_code)]
    pub(super) fn acquire_at(path: &Path) -> Result<Self> {
        let parent = path
            .parent()
            .context("catalog writer lock path has no parent directory")?;
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create catalog writer lock directory `{}`",
                parent.display()
            )
        })?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("failed to open catalog writer lock `{}`", path.display()))?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let source = std::io::Error::last_os_error();
            if source.kind() == std::io::ErrorKind::WouldBlock {
                anyhow::bail!(
                    "another locald daemon owns the project catalog writer lock `{}`",
                    path.display()
                );
            }
            return Err(source).with_context(|| {
                format!("failed to acquire catalog writer lock `{}`", path.display())
            });
        }
        Self::set_close_on_exec(file.as_raw_fd(), true).with_context(|| {
            format!(
                "failed to set close-on-exec for catalog writer lock `{}`",
                path.display()
            )
        })?;
        Ok(Self { file })
    }

    /// Adopt the open file description preserved by a restarting daemon.
    ///
    /// `flock` ownership follows the open file description, so reopening the
    /// path after `execve` would conflict with the daemon's own inherited lock.
    /// Validate and reuse that descriptor, then restore close-on-exec for all
    /// ordinary child processes launched by the new daemon image.
    #[allow(unsafe_code)]
    pub(super) fn adopt_at(path: &Path, fd: RawFd) -> Result<Self> {
        if fd < 0 {
            anyhow::bail!("inherited catalog writer lock descriptor must be non-negative");
        }

        let inherited = Self::descriptor_metadata(fd).with_context(|| {
            format!("failed to inspect inherited catalog writer lock descriptor {fd}")
        })?;
        let expected = Self::path_metadata(path).with_context(|| {
            format!(
                "failed to inspect catalog writer lock `{}` for inherited descriptor {fd}",
                path.display()
            )
        })?;
        if inherited.st_dev != expected.st_dev || inherited.st_ino != expected.st_ino {
            anyhow::bail!(
                "inherited catalog writer lock descriptor {fd} does not match `{}`",
                path.display()
            );
        }

        let result = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let source = std::io::Error::last_os_error();
            return Err(source).with_context(|| {
                format!(
                    "failed to adopt inherited catalog writer lock `{}` from descriptor {fd}",
                    path.display()
                )
            });
        }

        // SAFETY: The private restart contract transfers ownership of this
        // validated, open descriptor to the new process image exactly once.
        let file = unsafe { File::from_raw_fd(fd) };
        Self::set_close_on_exec(file.as_raw_fd(), true).with_context(|| {
            format!(
                "failed to restore close-on-exec for catalog writer lock `{}`",
                path.display()
            )
        })?;
        Ok(Self { file })
    }

    #[allow(unsafe_code)]
    fn descriptor_metadata(fd: RawFd) -> Result<libc::stat> {
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        let result = unsafe { libc::fstat(fd, metadata.as_mut_ptr()) };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: A successful `fstat` initialized the complete structure.
        Ok(unsafe { metadata.assume_init() })
    }

    #[allow(unsafe_code)]
    fn path_metadata(path: &Path) -> Result<libc::stat> {
        let path = CString::new(path.as_os_str().as_bytes())
            .context("catalog writer lock path contained an interior NUL")?;
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        let result = unsafe { libc::stat(path.as_ptr(), metadata.as_mut_ptr()) };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: A successful `stat` initialized the complete structure.
        Ok(unsafe { metadata.assume_init() })
    }

    #[allow(unsafe_code)]
    fn set_close_on_exec(fd: RawFd, enabled: bool) -> Result<()> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        let flags = if enabled {
            flags | libc::FD_CLOEXEC
        } else {
            flags & !libc::FD_CLOEXEC
        };
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    pub(super) fn prepare_for_exec(&self) -> Result<RawFd> {
        let fd = self.file.as_raw_fd();
        Self::set_close_on_exec(fd, false)
            .context("failed to preserve catalog writer lock across restart")?;
        Ok(fd)
    }

    pub(super) fn cancel_exec(&self) -> Result<()> {
        Self::set_close_on_exec(self.file.as_raw_fd(), true)
            .context("failed to restore catalog writer lock close-on-exec state")
    }
}

/// Consume the private descriptor marker before the daemon creates worker
/// threads. The descriptor itself remains open until it is adopted below.
#[allow(unsafe_code)]
pub(super) fn take_inherited_catalog_writer_lock_fd() -> Result<Option<RawFd>> {
    let Some(value) = std::env::var_os(INHERITED_CATALOG_WRITER_LOCK_FD) else {
        return Ok(None);
    };

    // SAFETY: `run_with_runtime` calls this at daemon entry, before logging
    // or the Tokio runtime creates any worker threads.
    unsafe { std::env::remove_var(INHERITED_CATALOG_WRITER_LOCK_FD) };

    let value = value
        .to_str()
        .context("inherited catalog writer lock descriptor is not valid UTF-8")?;
    let fd = value
        .parse::<RawFd>()
        .context("inherited catalog writer lock descriptor is not an integer")?;
    if fd < 0 {
        anyhow::bail!("inherited catalog writer lock descriptor must be non-negative");
    }
    Ok(Some(fd))
}

pub(super) fn restart_environment(
    inherited_fd: Option<RawFd>,
    launch_markers: &[(&str, String)],
) -> Result<Vec<CString>> {
    let marker_name = OsStr::new(INHERITED_CATALOG_WRITER_LOCK_FD);
    let mut environment = std::env::vars_os()
        .filter(|(name, _)| {
            name != marker_name
                && name != locald_utils::daemon::LEASE_FD_ENV
                && !launch_markers.iter().any(|(marker, _)| name == *marker)
        })
        .map(|(name, value)| {
            let mut entry = name.as_os_str().as_bytes().to_vec();
            entry.push(b'=');
            entry.extend_from_slice(value.as_os_str().as_bytes());
            CString::new(entry).context("environment variable contained an interior NUL")
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(inherited_fd) = inherited_fd {
        environment.push(
            CString::new(format!("{INHERITED_CATALOG_WRITER_LOCK_FD}={inherited_fd}"))
                .context("catalog writer lock environment marker contained an interior NUL")?,
        );
    }
    for (name, value) in launch_markers {
        environment.push(CString::new(format!("{name}={value}"))?);
    }
    Ok(environment)
}

pub(super) fn exec_restart(
    catalog_writer_lock: &CatalogWriterLock,
    control: &locald_utils::daemon::Control,
    progress: &locald_utils::daemon::Handle,
) -> Result<()> {
    info!("Restarting process...");
    let exe_path = std::env::current_exe()?;
    let exe = CString::new(exe_path.as_os_str().as_bytes())
        .context("Executable path contained an interior NUL")?;

    let mut argv = Vec::new();
    argv.push(exe.clone());
    for arg in std::env::args().skip(1) {
        argv.push(CString::new(arg).context("Argument contained an interior NUL")?);
    }

    let inherited_fd = catalog_writer_lock.file.as_raw_fd();
    let exec_guard = locald_utils::process_spawn::ProcessSpawnBarrier::global()
        .enter_descriptor_acquisition_before(
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )?;
    progress.restart_unless_stopping(|| {
        let transfer = locald_utils::startup::measure("restart.return_to_supervisor", || {
            control.exec_environment_with_catalog(catalog_writer_lock.file.as_fd())
        })?;
        // A supervised replacement must regain catalog access only after it
        // takes control. An older image that ignores the handoff cannot start
        // apps while its supervisor still has raw termination authority.
        let inherited_catalog = (!transfer.catalog_retained_by_supervisor).then_some(inherited_fd);
        let environment = match restart_environment(inherited_catalog, &transfer.markers) {
            Ok(environment) => environment,
            Err(error) => {
                if let Err(restore) = control.cancel_exec() {
                    return Err(error.context(format!(
                        "also failed to restore launch descriptors: {restore:#}"
                    )));
                }
                return Err(error);
            }
        };
        if inherited_catalog.is_some()
            && let Err(error) = catalog_writer_lock.prepare_for_exec()
        {
            if let Err(restore) = control.cancel_exec() {
                return Err(error.context(format!(
                    "also failed to restore launch descriptors: {restore:#}"
                )));
            }
            return Err(error);
        }
        let err = execve(&exe, &argv, &environment)
            .err()
            .context("execve unexpectedly returned Ok")?;
        if let Err(restore_error) = catalog_writer_lock.cancel_exec() {
            error!(
                "Failed to restore catalog writer lock descriptor after exec error: {restore_error}"
            );
        }
        if let Err(restore) = control.cancel_exec() {
            return Err(anyhow::Error::new(err).context(format!(
                "also failed to restore launch descriptors: {restore:#}"
            )));
        }
        error!("Failed to exec: {}", err);
        Err(err.into())
    })?;
    drop(exec_guard);
    Ok(())
}
