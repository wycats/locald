use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt as CapOpenOptionsExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use locald_core::service::ServiceKey;
use sha2::{Digest, Sha256};

use super::os_fs::{
    create_private_directory, open_exact_project_parent, open_readonly_nofollow,
    projection_contents_match_bounded, projection_file_identity, projection_filesystem_identity,
    projection_provenance_matches, rename_projection_noreplace, set_projection_provenance,
};
use super::projection::{
    cleanup_orphaned_projection_quarantine, cleanup_owned_projection_path,
    cleanup_quarantined_projection_path_with_rename,
};
use super::service_root_path;
use super::types::{
    MAX_GENERATED_SOURCE_BYTES, MAX_GENERATED_SOURCE_BYTES_U64, PreparedGeneratedFileSet,
    ProjectionFilesystemIdentity, ProjectionOwnership, WRITE_PROBE_JOURNAL, WriteProbeCheckpoint,
    WriteProbeJournal, ensure_retained_projection, error_retains_projection,
};

pub(super) async fn ensure_prepared_projection_filesystems(
    data_dir: &Path,
    key: &ServiceKey,
    prepared: &PreparedGeneratedFileSet,
) -> Result<()> {
    if !prepared
        .sources
        .values()
        .any(|source| source.projection.is_some())
    {
        return Ok(());
    }

    let mut private_parent = service_root_path(data_dir, key);
    let private_parent = loop {
        match tokio::fs::symlink_metadata(&private_parent).await {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.is_dir() && !metadata.file_type().is_symlink(),
                    "generated-file private data ancestor `{}` is not a regular directory",
                    private_parent.display()
                );
                break private_parent;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                anyhow::ensure!(
                    private_parent.pop(),
                    "generated-file private data path has no existing ancestor"
                );
            }
            Err(error) => return Err(error.into()),
        }
    };
    let private_filesystem_identity = tokio::task::spawn_blocking(move || {
        let private_parent = Dir::open_ambient_dir(&private_parent, ambient_authority())?;
        projection_filesystem_identity(&private_parent)
    })
    .await
    .context("generated-file private filesystem identity task failed")??;
    validate_prepared_projection_filesystems(&private_filesystem_identity, prepared)?;
    // Probe quarantine can retain an entry supplied by a concurrent project
    // writer. Keep it outside generation garbage collection, including restart
    // cleanup of manifest-less staging directories.
    let probe_root = data_dir.join("projection-write-probes");
    let mut directories_to_sync = Vec::new();
    for path in probe_root.ancestors() {
        directories_to_sync.push(path.to_path_buf());
        if tokio::fs::try_exists(path).await? {
            break;
        }
    }
    create_private_directory(&probe_root, true).await?;
    tokio::task::spawn_blocking(move || {
        for path in directories_to_sync {
            std::fs::File::open(path)?.sync_all()?;
        }
        Ok::<_, std::io::Error>(())
    })
    .await
    .context("write-probe root durability task failed")??;
    verify_prepared_projection_writes(prepared, &probe_root).await
}

pub(super) fn validate_prepared_projection_filesystems(
    private_identity: &ProjectionFilesystemIdentity,
    prepared: &PreparedGeneratedFileSet,
) -> Result<()> {
    for projection in prepared
        .sources
        .values()
        .filter_map(|source| source.projection.as_ref())
    {
        ensure_projection_same_mount(private_identity, &projection.parent_filesystem_identity)?;
    }
    Ok(())
}

pub(super) fn ensure_projection_same_mount(
    private_identity: &ProjectionFilesystemIdentity,
    projection_parent_identity: &ProjectionFilesystemIdentity,
) -> Result<()> {
    anyhow::ensure!(
        private_identity == projection_parent_identity,
        "generated-file project_path requires locald's private data directory and the project to be on the same filesystem mount"
    );
    Ok(())
}

async fn verify_prepared_projection_writes(
    prepared: &PreparedGeneratedFileSet,
    probe_root: &Path,
) -> Result<()> {
    let projections = prepared
        .sources
        .values()
        .filter_map(|source| source.projection.clone())
        .collect::<Vec<_>>();
    let probe_root = probe_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        for projection in projections {
            let private_path = probe_root.join(format!(".write-probe-{}", uuid::Uuid::new_v4()));
            create_private_probe_directory(&private_path)?;
            let parent = open_exact_project_parent(
                &projection.canonical_project_root,
                &projection.project_root_identity,
                &projection.parent_relative_path,
                &projection.parent_identity,
            )?;
            let parent_path = projection
                .canonical_project_root
                .join(&projection.parent_relative_path);
            let result = verify_projection_parent_write(&parent, &private_path, &parent_path)
                .with_context(|| {
                    format!(
                        "generated-file project_path parent `{}` cannot create projection entries",
                        parent_path.display()
                    )
                });
            match std::fs::remove_dir(&private_path) {
                Ok(()) => {}
                Err(error) if result.is_ok() => return Err(error.into()),
                Err(_) => {}
            }
            result?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("generated-file project_path write preflight task failed")?
}

pub(super) fn verify_projection_parent_write(
    parent: &Dir,
    private_path: &Path,
    parent_path: &Path,
) -> Result<()> {
    verify_projection_parent_write_with_operations(
        parent,
        private_path,
        parent_path,
        set_projection_provenance,
        rename_projection_noreplace,
    )
}

pub(super) fn verify_projection_parent_write_with_operations<F, G>(
    parent: &Dir,
    private_path: &Path,
    parent_path: &Path,
    bind_provenance: F,
    rename: G,
) -> Result<()>
where
    F: FnOnce(&cap_std::fs::File, &str) -> Result<()>,
    G: FnMut(&Dir, &Path, &Dir, &Path) -> std::io::Result<()>,
{
    verify_projection_parent_write_with_checkpoints(
        parent,
        private_path,
        parent_path,
        bind_provenance,
        |from_root, from, to_root, to| from_root.hard_link(from, to_root, to),
        rename,
        |_, _| Ok(()),
    )
}

pub(super) fn create_private_probe_directory(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

fn write_probe_journal(root: &Dir, journal: &WriteProbeJournal, initial: bool) -> Result<()> {
    use std::io::Write as _;
    let name = if initial {
        WRITE_PROBE_JOURNAL
    } else {
        "ownership.next.json"
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    let mut file = root.open_with(name, &options)?;
    file.write_all(&serde_json::to_vec(journal)?)?;
    file.sync_all()?;
    if !initial {
        root.rename(name, root, WRITE_PROBE_JOURNAL)?;
    }
    root.open(".")?.sync_all()?;
    Ok(())
}

pub(super) fn verify_projection_parent_write_with_checkpoints<F, H, G, C>(
    parent: &Dir,
    private_path: &Path,
    parent_path: &Path,
    bind_provenance: F,
    hard_link: H,
    mut rename: G,
    mut checkpoint: C,
) -> Result<()>
where
    F: FnOnce(&cap_std::fs::File, &str) -> Result<()>,
    H: FnOnce(&Dir, &Path, &Dir, &Path) -> std::io::Result<()>,
    G: FnMut(&Dir, &Path, &Dir, &Path) -> std::io::Result<()>,
    C: FnMut(WriteProbeCheckpoint, &WriteProbeJournal) -> Result<()>,
{
    let private_root = Dir::open_ambient_dir(private_path, ambient_authority())?;
    ensure_projection_same_mount(
        &projection_filesystem_identity(&private_root)?,
        &projection_filesystem_identity(parent)?,
    )?;
    let name = PathBuf::from(format!(
        ".locald-projection-write-probe-{}",
        uuid::Uuid::new_v4()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    let seed = Path::new("seed");
    let probe = private_root.open_with(seed, &options)?;
    let identity = projection_file_identity(&probe.metadata()?);
    let projection_id = uuid::Uuid::new_v4().to_string();
    let binding = (|| {
        bind_provenance(&probe, &projection_id)?;
        anyhow::ensure!(
            projection_provenance_matches(&probe, &projection_id)?,
            "generated-file project_path provenance probe did not round-trip"
        );
        Ok::<_, anyhow::Error>(())
    })();
    if let Err(error) = binding {
        let metadata = private_root.symlink_metadata(seed)?;
        anyhow::ensure!(
            metadata.is_file()
                && projection_file_identity(&metadata) == identity
                && metadata.len() == 0,
            "private projection write probe changed before exposure; retaining the entry at `{}` for inspection",
            private_path.join(seed).display()
        );
        private_root.remove_file(seed)?;
        return Err(error);
    }
    // Qualify no-replace rename privately before the hard-link operation can
    // expose a name. Keep the canonical seed name stable in the durable journal.
    if let Err(error) = rename(&private_root, seed, &private_root, Path::new("seed-ready")) {
        let metadata = private_root.symlink_metadata(seed)?;
        anyhow::ensure!(
            metadata.is_file()
                && projection_file_identity(&metadata) == identity
                && metadata.len() == 0
                && projection_provenance_matches(&probe, &projection_id)?,
            "private projection write probe changed before exposure; retaining the entry at `{}` for inspection",
            private_path.join(seed).display()
        );
        private_root.remove_file(seed)?;
        return Err(error)
            .context("generated-file project_path requires atomic no-replace quarantine support");
    }
    rename_projection_noreplace(&private_root, Path::new("seed-ready"), &private_root, seed)?;
    let mut selected_seed = open_readonly_nofollow(&private_root, seed)?;
    anyhow::ensure!(
        projection_file_identity(&selected_seed.metadata()?) == identity
            && projection_provenance_matches(&selected_seed, &projection_id)?
            && projection_contents_match_bounded(
                &mut selected_seed,
                0,
                &Sha256::digest([]).into()
            )?,
        "private projection write probe changed before exposure; retaining `{}`",
        private_path.join(seed).display()
    );
    probe.sync_all()?;
    let quarantine_path = private_path.join("quarantine");
    create_private_probe_directory(&quarantine_path)?;
    let quarantine_root = Dir::open_ambient_dir(&quarantine_path, ambient_authority())?;
    let quarantine_name = PathBuf::from("quarantined-probe");
    let parent_identity = projection_file_identity(&parent.dir_metadata()?);
    let ownership = ProjectionOwnership {
        name: "write-probe".to_owned(),
        projection_id,
        canonical_project_root: parent_path.to_path_buf(),
        project_root_identity: parent_identity.clone(),
        parent_relative_path: PathBuf::new(),
        parent_identity,
        file_name: name.clone(),
        quarantine_root: quarantine_path,
        quarantine_root_identity: projection_file_identity(&quarantine_root.dir_metadata()?),
        relative_path: name.clone(),
        target_quarantine_path: quarantine_name.clone(),
        digest: Sha256::digest([]).into(),
        size: 0,
        identity,
    };
    let mut journal = WriteProbeJournal {
        version: 1,
        attempt_identity: projection_file_identity(&private_root.dir_metadata()?),
        ownership,
        complete: false,
    };
    // The seed pins the owned inode across daemon crashes. Publish only after
    // its provenance and complete recovery authority are durably recorded.
    write_probe_journal(&private_root, &journal, true)?;
    if let Some(root) = private_path.parent() {
        std::fs::File::open(root)?.sync_all()?;
    }
    checkpoint(WriteProbeCheckpoint::Journaled, &journal)?;
    if let Err(error) = hard_link(&private_root, seed, parent, &name) {
        // Failure before publication leaves the public namespace unchanged.
        finish_write_probe(&private_root, &mut journal)?;
        return Err(error)
            .context("generated-file project_path requires hard-link publication support");
    }
    parent.open(".")?.sync_all()?;
    checkpoint(WriteProbeCheckpoint::Exposed, &journal)?;
    if let Err(error) = rename(parent, &name, &quarantine_root, &quarantine_name) {
        // The durable journal retains the exact public entry for startup recovery.
        return Err(error).with_context(|| {
            format!(
                "generated-file project_path requires atomic no-replace quarantine support; write probe recovery is retained at `{}` for public entry `{}`",
                private_path.display(),
                parent_path.join(&name).display()
            )
        });
    }
    parent.open(".")?.sync_all()?;
    quarantine_root.open(".")?.sync_all()?;
    checkpoint(WriteProbeCheckpoint::Quarantined, &journal)?;
    cleanup_quarantined_projection_path_with_rename(
        parent,
        &quarantine_root,
        &journal.ownership,
        &name,
        &quarantine_name,
        &mut rename,
    )?;
    checkpoint(WriteProbeCheckpoint::Deleted, &journal)?;
    journal.complete = true;
    write_probe_journal(&private_root, &journal, false)?;
    checkpoint(WriteProbeCheckpoint::Completed, &journal)?;
    finish_write_probe(&private_root, &mut journal)?;
    drop(probe);
    Ok(())
}

fn finish_write_probe(attempt: &Dir, journal: &mut WriteProbeJournal) -> Result<()> {
    if !journal.complete {
        journal.complete = true;
        write_probe_journal(attempt, journal, false)?;
    }
    // A durable completion fence precedes releasing the seed inode. Recovery of
    // a completed attempt only handles private metadata, never a reused public name.
    let mut seed = journal.ownership.clone();
    seed.quarantine_root = journal
        .ownership
        .quarantine_root
        .parent()
        .context("probe attempt root")?
        .to_path_buf();
    seed.quarantine_root_identity = journal.attempt_identity.clone();
    seed.target_quarantine_path = PathBuf::from("seed");
    cleanup_orphaned_projection_quarantine(&seed)?;
    match attempt.symlink_metadata("quarantine") {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_dir()
                    && projection_file_identity(&metadata)
                        == journal.ownership.quarantine_root_identity,
                "retaining write probe because its quarantine identity changed at `{}`",
                journal.ownership.quarantine_root.display()
            );
            attempt.remove_dir("quarantine")?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    anyhow::ensure!(
        attempt
            .entries()?
            .all(|entry| entry.is_ok_and(|entry| entry.file_name() == WRITE_PROBE_JOURNAL)),
        "write-probe attempt retains unrecognized private entries; inspect its journal directory"
    );
    attempt.remove_file(WRITE_PROBE_JOURNAL)?;
    attempt.open(".")?.sync_all()?;
    Ok(())
}

fn read_write_probe_journal(root: &Dir, name: &str) -> Result<WriteProbeJournal> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    open_readonly_nofollow(root, Path::new(name))?
        .take(MAX_GENERATED_SOURCE_BYTES_U64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= MAX_GENERATED_SOURCE_BYTES,
        "write-probe journal exceeds the recovery limit"
    );
    serde_json::from_slice(&bytes)
        .with_context(|| format!("malformed write-probe ownership journal `{name}`"))
}

pub(super) fn recover_write_probe(path: &Path) -> Result<()> {
    let root = Dir::open_ambient_dir(path, ambient_authority())?;
    if root.entries()?.next().is_none() {
        std::fs::remove_dir(path)?;
        return Ok(());
    }
    let mut journal = read_write_probe_journal(&root, WRITE_PROBE_JOURNAL)?;
    let ownership = &journal.ownership;
    anyhow::ensure!(
        journal.version == 1
            && journal.attempt_identity == projection_file_identity(&root.dir_metadata()?)
            && ownership.quarantine_root == path.join("quarantine")
            && ownership.parent_relative_path.as_os_str().is_empty()
            && ownership.file_name.components().count() == 1
            && matches!(
                ownership.file_name.components().next(),
                Some(Component::Normal(_))
            )
            && ownership.relative_path == ownership.file_name
            && ownership.target_quarantine_path == Path::new("quarantined-probe")
            && ownership.canonical_project_root.is_absolute()
            && ownership.size == 0
            && ownership.digest == <[u8; 32]>::from(Sha256::digest([])),
        "write-probe journal has invalid or changed recovery authority"
    );
    match root.symlink_metadata("ownership.next.json") {
        Ok(_) => {
            let completed = read_write_probe_journal(&root, "ownership.next.json")?;
            let mut expected = journal.clone();
            expected.complete = true;
            anyhow::ensure!(
                completed == expected,
                "retaining mismatched write-probe completion record at `{}`",
                path.join("ownership.next.json").display()
            );
            root.rename("ownership.next.json", &root, WRITE_PROBE_JOURNAL)?;
            root.open(".")?.sync_all()?;
            journal = completed;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let ownership = &journal.ownership;
    if !journal.complete {
        // Unlike a retired service, an incomplete probe keeps its exact parent
        // obligation until it can be inspected; changed roots are actionable.
        open_exact_project_parent(
            &ownership.canonical_project_root,
            &ownership.project_root_identity,
            &ownership.parent_relative_path,
            &ownership.parent_identity,
        )?;
        // Verify the seed without deleting it, pinning the inode throughout any
        // public/quarantine lookup and cleanup after a daemon crash.
        let seed = open_readonly_nofollow(&root, Path::new("seed"))?;
        ensure_retained_projection(
            projection_file_identity(&seed.metadata()?) == ownership.identity
                && projection_provenance_matches(&seed, &ownership.projection_id)?,
            || "write-probe seed ownership changed; retaining recovery state".to_owned(),
        )?;
        // In-place public edits also edit this hard-linked seed. The shared
        // quarantine validator classifies their contents as retained user data.
        cleanup_owned_projection_path(ownership)?;
    }
    finish_write_probe(&root, &mut journal)?;
    std::fs::remove_dir(path).with_context(|| {
        format!(
            "write-probe attempt retains unrecognized entries at `{}`",
            path.display()
        )
    })?;
    Ok(())
}

pub(super) async fn recover_write_probes(data_dir: &Path) -> Result<Vec<String>> {
    let root = data_dir.join("projection-write-probes");
    tokio::task::spawn_blocking(move || {
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut errors = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".write-probe-")
            {
                continue;
            }
            let path = entry.path();
            let result = if entry.file_type()?.is_dir() {
                recover_write_probe(&path)
            } else {
                anyhow::bail!("write-probe attempt is not a directory at `{}`", path.display())
            };
            if let Err(error) = result {
                let message = format!(
                    "write-probe recovery retained at `{}`: {error:#}",
                    path.display()
                );
                if error_retains_projection(&error) {
                    tracing::warn!(error = %message, "Retaining write-probe recovery for inspection");
                } else {
                    errors.push(message);
                }
            }
        }
        Ok::<_, anyhow::Error>(errors)
    })
    .await
    .context("write-probe startup recovery task failed")?
}
