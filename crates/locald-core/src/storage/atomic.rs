//! Durable atomic file persistence primitives shared across locald state stores.
//!
//! Every store that persists crash-recoverable state (`ProjectCatalog`,
//! `AvailabilityStore`, `AttachmentStore`, `LifecycleJournal`, and
//! `CatalogPublicationJournal`) needs the same crash-durability guarantees:
//!
//! 1. **Fail-closed existence & optional reads:** a broken symlink must never
//!    look absent (`symlink_metadata` check on `NotFound`).
//! 2. **First-publish ancestor durability:** when no authoritative file exists
//!    yet at the destination path, a retry after an earlier failed parent sync
//!    cannot tell which newly created directories still need syncing, so every
//!    non-root owning ancestor is synced before publishing the first file.
//! 3. **Atomic publication with explicit durability failure:** bytes are
//!    written to a sibling `.tmp` file with `create_new(true)` and `sync_all`ed
//!    before `rename` or `hard_link`. If the post-publication parent directory
//!    sync fails, callers receive [`AtomicWriteError::PublishedNotDurable`] so
//!    they know the new file is already visible on disk while durability still
//!    needs repair.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};

use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// Errors returned by durable atomic file operations.
#[derive(Debug, thiserror::Error)]
pub enum AtomicWriteError {
    /// The target path has no parent directory or no existing filesystem ancestor.
    #[error("invalid storage path `{path}`: {reason}")]
    InvalidPath {
        /// Target file or directory path.
        path: PathBuf,
        /// Explanation of why the path is invalid.
        reason: String,
    },

    /// A filesystem operation failed before the destination entry was published.
    #[error("failed to {operation} at `{path}`: {source}")]
    Io {
        /// Human-readable operation description.
        operation: &'static str,
        /// File or directory path involved in the operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: io::Error,
    },

    /// The destination entry was published on disk, but the follow-up parent
    /// directory sync failed.
    #[error("published `{path}`, but durability sync failed: {reason}")]
    PublishedNotDurable {
        /// Published file path whose parent directory sync failed.
        path: PathBuf,
        /// Explanation of the sync failure (and any temporary cleanup failure).
        reason: String,
    },
}

/// Return whether any directory entry (including a broken symlink) exists at `path`.
///
/// Uses `symlink_metadata` so dangling symlinks report `Ok(true)` instead of
/// appearing absent.
pub async fn path_entry_exists(path: &Path) -> io::Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(source),
    }
}

/// Read an optional file, failing closed if a broken symlink occupies `path`.
pub async fn read_optional_bytes(
    path: &Path,
    operation: &'static str,
) -> Result<Option<Vec<u8>>, AtomicWriteError> {
    match tokio::fs::read(path).await {
        Ok(content) => Ok(Some(content)),
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            match tokio::fs::symlink_metadata(path).await {
                Err(metadata_error) if metadata_error.kind() == io::ErrorKind::NotFound => Ok(None),
                Ok(_) => Err(AtomicWriteError::Io {
                    operation,
                    path: path.to_path_buf(),
                    source,
                }),
                Err(metadata_error) => Err(AtomicWriteError::Io {
                    operation,
                    path: path.to_path_buf(),
                    source: io::Error::new(
                        metadata_error.kind(),
                        format!(
                            "{source}; failed to inspect the unreadable directory entry: {metadata_error}"
                        ),
                    ),
                }),
            }
        }
        Err(source) => Err(AtomicWriteError::Io {
            operation,
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Open `directory_path` and `sync_all` it.
pub async fn sync_directory(directory_path: &Path) -> Result<(), AtomicWriteError> {
    let directory = tokio::fs::File::open(directory_path)
        .await
        .map_err(|source| AtomicWriteError::Io {
            operation: "open directory for sync",
            path: directory_path.to_path_buf(),
            source,
        })?;
    directory
        .sync_all()
        .await
        .map_err(|source| AtomicWriteError::Io {
            operation: "sync directory",
            path: directory_path.to_path_buf(),
            source,
        })
}

/// Sync the parent directory of `path`.
pub async fn sync_parent(path: &Path) -> Result<(), AtomicWriteError> {
    let parent = require_parent(path)?;
    sync_directory(parent).await
}

/// Ensure the parent directory hierarchy for `path` exists, syncing every
/// non-root owning ancestor when no authoritative entry exists at `path` yet.
pub async fn ensure_parent_durably(path: &Path) -> Result<PathBuf, AtomicWriteError> {
    let parent = require_parent(path)?;
    let destination_unpublished =
        !path_entry_exists(path)
            .await
            .map_err(|source| AtomicWriteError::Io {
                operation: "inspect destination before publication",
                path: path.to_path_buf(),
                source,
            })?;

    let mut cursor = parent;
    loop {
        match tokio::fs::symlink_metadata(cursor).await {
            Ok(_) => break,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                cursor = cursor
                    .parent()
                    .ok_or_else(|| AtomicWriteError::InvalidPath {
                        path: parent.to_path_buf(),
                        reason: "target directory has no existing ancestor".to_owned(),
                    })?;
            }
            Err(source) => {
                return Err(AtomicWriteError::Io {
                    operation: "inspect parent directory",
                    path: cursor.to_path_buf(),
                    source,
                });
            }
        }
    }

    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|source| AtomicWriteError::Io {
            operation: "create parent directory",
            path: parent.to_path_buf(),
            source,
        })?;

    // When no authoritative file exists yet, this may be a retry after an
    // earlier attempt created the hierarchy and then failed one of these
    // syncs. The retry cannot distinguish those directories from older ones,
    // so repair every owning ancestor before publishing the first file.
    if destination_unpublished {
        for owning_parent in hierarchy_owners(parent) {
            sync_directory(&owning_parent).await?;
        }
    }

    Ok(parent.to_path_buf())
}

/// Write `content` to a freshly created sibling temporary file and `sync_all` it.
pub async fn write_temporary_file(
    path: &Path,
    default_file_name: &str,
    content: &[u8],
) -> Result<PathBuf, AtomicWriteError> {
    let parent = ensure_parent_durably(path).await?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(default_file_name);
    let temporary = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .await
        .map_err(|source| AtomicWriteError::Io {
            operation: "create temporary file",
            path: temporary.clone(),
            source,
        })?;
    let write_result = async {
        output.write_all(content).await?;
        output.sync_all().await
    }
    .await;
    drop(output);
    if let Err(source) = write_result {
        let cleanup = tokio::fs::remove_file(&temporary).await;
        let reason = cleanup.err().map_or_else(
            || source.to_string(),
            |cleanup_error| format!("{source}; temporary cleanup also failed: {cleanup_error}"),
        );
        return Err(AtomicWriteError::Io {
            operation: "write and sync temporary file",
            path: temporary,
            source: io::Error::new(source.kind(), reason),
        });
    }

    Ok(temporary)
}

/// Atomically write and replace `path`, syncing both the file and its parent directory.
pub async fn replace_file(
    path: &Path,
    default_file_name: &str,
    content: &[u8],
) -> Result<(), AtomicWriteError> {
    replace_file_with_parent_sync(path, default_file_name, content, |path| async move {
        sync_parent(&path).await
    })
    .await
}

/// Atomically replace `path` with a custom post-rename parent-sync hook.
pub async fn replace_file_with_parent_sync<Sync, SyncFuture, SyncError>(
    path: &Path,
    default_file_name: &str,
    content: &[u8],
    parent_sync: Sync,
) -> Result<(), AtomicWriteError>
where
    Sync: FnOnce(PathBuf) -> SyncFuture,
    SyncFuture: Future<Output = Result<(), SyncError>>,
    SyncError: std::fmt::Display,
{
    let temporary = write_temporary_file(path, default_file_name, content).await?;
    if let Err(source) = tokio::fs::rename(&temporary, path).await {
        let cleanup = tokio::fs::remove_file(&temporary).await;
        let reason = cleanup.err().map_or_else(
            || source.to_string(),
            |cleanup_error| format!("{source}; temporary cleanup also failed: {cleanup_error}"),
        );
        return Err(AtomicWriteError::Io {
            operation: "atomically replace file",
            path: path.to_path_buf(),
            source: io::Error::new(source.kind(), reason),
        });
    }

    parent_sync(path.to_path_buf())
        .await
        .map_err(|error| AtomicWriteError::PublishedNotDurable {
            path: path.to_path_buf(),
            reason: error.to_string(),
        })
}

/// Atomically publish a new file at `path` via `hard_link` without overwriting an
/// existing entry. Returns `Ok(true)` if created, `Ok(false)` if `path` already existed.
pub async fn publish_new_file(
    path: &Path,
    default_file_name: &str,
    content: &[u8],
) -> Result<bool, AtomicWriteError> {
    publish_new_file_with_parent_sync(path, default_file_name, content, |path| async move {
        sync_parent(&path).await
    })
    .await
}

/// Atomically publish a new file via `hard_link` with a custom parent-sync hook.
pub async fn publish_new_file_with_parent_sync<Sync, SyncFuture, SyncError>(
    path: &Path,
    default_file_name: &str,
    content: &[u8],
    parent_sync: Sync,
) -> Result<bool, AtomicWriteError>
where
    Sync: FnOnce(PathBuf) -> SyncFuture,
    SyncFuture: Future<Output = Result<(), SyncError>>,
    SyncError: std::fmt::Display,
{
    let temporary = write_temporary_file(path, default_file_name, content).await?;
    match tokio::fs::hard_link(&temporary, path).await {
        Ok(()) => {
            let sync_result = parent_sync(path.to_path_buf()).await;
            let cleanup_result =
                tokio::fs::remove_file(&temporary)
                    .await
                    .map_err(|source| AtomicWriteError::Io {
                        operation: "remove temporary file",
                        path: temporary.clone(),
                        source,
                    });
            if let Err(error) = sync_result {
                let reason = match cleanup_result {
                    Ok(()) => error.to_string(),
                    Err(cleanup_error) => {
                        format!("{error}; temporary file cleanup also failed: {cleanup_error}")
                    }
                };
                return Err(AtomicWriteError::PublishedNotDurable {
                    path: path.to_path_buf(),
                    reason,
                });
            }
            cleanup_result?;
            Ok(true)
        }
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {
            tokio::fs::remove_file(&temporary)
                .await
                .map_err(|cleanup_source| AtomicWriteError::Io {
                    operation: "remove temporary file",
                    path: temporary,
                    source: cleanup_source,
                })?;
            Ok(false)
        }
        Err(source) => {
            let _ = tokio::fs::remove_file(&temporary).await;
            Err(AtomicWriteError::Io {
                operation: "publish new file",
                path: path.to_path_buf(),
                source,
            })
        }
    }
}

/// Return every non-root ancestor directory that owns a segment of `parent`.
pub(crate) fn hierarchy_owners(parent: &Path) -> Vec<PathBuf> {
    parent
        .ancestors()
        .skip(1)
        .take_while(|ancestor| ancestor.parent().is_some())
        .map(Path::to_path_buf)
        .collect()
}

fn require_parent(path: &Path) -> Result<&Path, AtomicWriteError> {
    path.parent().ok_or_else(|| AtomicWriteError::InvalidPath {
        path: path.to_path_buf(),
        reason: "path has no parent directory".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn hierarchy_owners_repairs_every_non_root_ancestor() {
        assert_eq!(
            hierarchy_owners(Path::new("/existing/missing/nested/state")),
            vec![
                PathBuf::from("/existing/missing/nested"),
                PathBuf::from("/existing/missing"),
                PathBuf::from("/existing"),
            ]
        );
    }

    #[tokio::test]
    async fn replace_file_creates_missing_hierarchy_and_surfaces_parent_sync_failure() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("nested/dir/state.json");

        replace_file(&path, "state.json", b"hello\n")
            .await
            .expect("first publish");
        assert_eq!(
            tokio::fs::read(&path).await.expect("read published"),
            b"hello\n"
        );

        let err = replace_file_with_parent_sync(&path, "state.json", b"updated\n", |_| async {
            Err::<(), _>("injected sync failure")
        })
        .await
        .expect_err("parent sync failure must surface PublishedNotDurable");
        assert!(matches!(err, AtomicWriteError::PublishedNotDurable { .. }));
        assert_eq!(
            tokio::fs::read(&path).await.expect("file updated on disk"),
            b"updated\n"
        );
    }

    #[tokio::test]
    async fn publish_new_file_is_create_once() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("new/state.json");

        assert!(
            publish_new_file(&path, "state.json", b"first\n")
                .await
                .expect("first publish")
        );
        assert!(
            !publish_new_file(&path, "state.json", b"second\n")
                .await
                .expect("second publish returns false")
        );
        assert_eq!(
            tokio::fs::read(&path).await.expect("first content kept"),
            b"first\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_optional_bytes_and_path_entry_exists_fail_closed_on_broken_symlink() {
        let dir = tempdir().expect("tempdir");
        let absent = dir.path().join("absent.json");
        assert!(!path_entry_exists(&absent).await.expect("absent check"));
        assert!(
            read_optional_bytes(&absent, "read test")
                .await
                .expect("absent optional read")
                .is_none()
        );

        let broken = dir.path().join("broken.json");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &broken)
            .expect("create broken symlink");
        assert!(
            path_entry_exists(&broken)
                .await
                .expect("broken symlink exists")
        );
        let err = read_optional_bytes(&broken, "read test")
            .await
            .expect_err("broken symlink must fail closed");
        assert!(matches!(err, AtomicWriteError::Io { .. }));
    }
}
