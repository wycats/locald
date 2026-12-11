use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt as CapOpenOptionsExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::os_fs::{
    is_matching_regular_file, open_exact_project_parent, open_project_parent_nofollow,
    open_readonly_nofollow, project_path_supported, projection_contents_match_bounded,
    projection_file_identity, projection_file_identity_from_std, projection_filesystem_identity,
    projection_provenance_matches, rename_projection_noreplace, selected_projection_entry_name,
    set_projection_provenance, sync_directory,
};
use super::recovery::finish_cleanup_errors;
use super::template::{normalized_relative_path, source_format};
use super::types::{
    GeneratedFileSet, PROJECTION_MANIFEST_NAME, PlannedProjection, PreparedGeneratedFileSet,
    PreparedProjection, ProjectionFileIdentity, ProjectionManifest, ProjectionOwnership,
    RenderedGeneration, ensure_retained_projection, error_proves_stale_projection_parent,
    error_retains_projection, retain_inaccessible_projection, retained_projection_error,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnershipVerificationMode {
    IdentityAndProvenance,
    IdentityProvenanceAndDigest,
}

#[derive(Debug)]
enum OwnershipVerificationOutcome {
    /// Entry matched; carries the open descriptor so callers that re-verify the
    /// visible path keep the original inode pinned against immediate inode reuse.
    Matched(cap_std::fs::File),
    Missing,
    NotRegularFile,
    IdentityMismatch,
    ChangedWhileOpening,
    ProvenanceMismatch,
    ContentMismatch,
}

struct RetainedVerificationContext<'a> {
    subject: &'a str,
    display_path: &'a Path,
    location: &'a str,
}

/// Inspect, open without following symlinks, and verify that an entry still
/// matches the recorded ownership identity, provenance xattr, and (optionally)
/// bounded content digest.
fn verify_owned_entry(
    dir: &Dir,
    entry_path: &Path,
    projection: &ProjectionOwnership,
    mode: OwnershipVerificationMode,
    retained: Option<&RetainedVerificationContext<'_>>,
) -> Result<OwnershipVerificationOutcome> {
    let metadata = match dir.symlink_metadata(entry_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OwnershipVerificationOutcome::Missing);
        }
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Ok(OwnershipVerificationOutcome::NotRegularFile);
    }
    if projection_file_identity(&metadata) != projection.identity {
        return Ok(OwnershipVerificationOutcome::IdentityMismatch);
    }

    let map_inaccessible = |error: anyhow::Error, detail: &str| {
        if let Some(ctx) = retained {
            retain_inaccessible_projection(error, || {
                format!(
                    "retaining {} `{}` because {detail} {}",
                    ctx.subject,
                    ctx.display_path.display(),
                    ctx.location
                )
            })
        } else {
            error
        }
    };

    let mut file = open_readonly_nofollow(dir, entry_path)
        .map_err(|error| map_inaccessible(error.into(), "it is unreadable"))?;
    let opened_metadata = file
        .metadata()
        .map_err(|error| map_inaccessible(error.into(), "it became unreadable"))?;
    if !is_matching_regular_file(&opened_metadata, &projection.identity) {
        return Ok(OwnershipVerificationOutcome::ChangedWhileOpening);
    }

    let provenance_ok = projection_provenance_matches(&file, &projection.projection_id)
        .map_err(|error| map_inaccessible(error, "its provenance is unreadable"))?;
    if !provenance_ok {
        return Ok(OwnershipVerificationOutcome::ProvenanceMismatch);
    }

    if mode == OwnershipVerificationMode::IdentityProvenanceAndDigest {
        let contents_ok =
            projection_contents_match_bounded(&mut file, projection.size, &projection.digest)
                .map_err(|error| map_inaccessible(error, "its content is unreadable"))?;
        if !contents_ok {
            return Ok(OwnershipVerificationOutcome::ContentMismatch);
        }
    }

    Ok(OwnershipVerificationOutcome::Matched(file))
}

/// Verify an entry under cleanup/retention policy: `Missing` resolves to
/// `Ok(false)` (already gone), `Matched` resolves to `Ok(true)` (dropping the
/// open descriptor), and any mismatch produces a `RetainedProjectionError`.
fn verify_retained_owned_entry(
    dir: &Dir,
    entry_path: &Path,
    projection: &ProjectionOwnership,
    mode: OwnershipVerificationMode,
    ctx: &RetainedVerificationContext<'_>,
) -> Result<bool> {
    let outcome = verify_owned_entry(dir, entry_path, projection, mode, Some(ctx))?;
    let reason = match outcome {
        OwnershipVerificationOutcome::Matched(_) => return Ok(true),
        OwnershipVerificationOutcome::Missing => return Ok(false),
        OwnershipVerificationOutcome::NotRegularFile => "it is not a regular file",
        OwnershipVerificationOutcome::IdentityMismatch => "its file identity changed",
        OwnershipVerificationOutcome::ChangedWhileOpening => "its entry changed while opening",
        OwnershipVerificationOutcome::ProvenanceMismatch => "its provenance changed",
        OwnershipVerificationOutcome::ContentMismatch => "its content changed",
    };
    Err(retained_projection_error(format!(
        "retaining {} `{}` because {reason} {}",
        ctx.subject,
        ctx.display_path.display(),
        ctx.location
    )))
}

pub(super) async fn prepare_projection_target(
    project_root: &Path,
    configured: &str,
    allowed_existing: Option<&GeneratedFileSet>,
    source_identity: &ProjectionFileIdentity,
) -> Result<PreparedProjection> {
    anyhow::ensure!(
        project_path_supported(),
        "generated-file project_path is supported only on macOS and Linux"
    );
    let relative_path = normalized_relative_path(configured);
    anyhow::ensure!(
        !relative_path.as_os_str().is_empty() && !Path::new(configured).is_absolute(),
        "generated-file project_path must be a non-empty project-relative path"
    );
    anyhow::ensure!(
        !Path::new(configured).components().any(|component| matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )),
        "generated-file project_path may not traverse outside the project"
    );
    source_format(configured)
        .context("generated-file project_path has an unsupported extension")?;

    let canonical_project_root =
        tokio::fs::canonicalize(project_root)
            .await
            .with_context(|| {
                format!(
                    "failed to resolve generated-file project root `{}`",
                    project_root.display()
                )
            })?;
    let root_metadata = tokio::fs::symlink_metadata(&canonical_project_root).await?;
    anyhow::ensure!(
        root_metadata.is_dir() && !root_metadata.file_type().is_symlink(),
        "generated-file project root `{}` is not a regular directory",
        canonical_project_root.display()
    );
    let project_root_identity = projection_file_identity_from_std(&root_metadata);

    let parent_relative_path = relative_path
        .parent()
        .context("generated-file project_path has no parent directory")?
        .to_path_buf();
    let file_name = PathBuf::from(
        relative_path
            .file_name()
            .context("generated-file project_path has no file name")?,
    );
    let root_for_task = canonical_project_root.clone();
    let root_identity_for_task = project_root_identity.clone();
    let parent_for_task = parent_relative_path.clone();
    let file_name_for_task = file_name.clone();
    let (parent_identity, parent_filesystem_identity, target_metadata, selected_entry_name) =
        tokio::task::spawn_blocking(move || {
            let parent = open_project_parent_nofollow(
                &root_for_task,
                &root_identity_for_task,
                &parent_for_task,
            )?;
            let parent_identity = projection_file_identity(&parent.dir_metadata()?);
            let parent_filesystem_identity = projection_filesystem_identity(&parent)?;
            let metadata = match parent.symlink_metadata(&file_name_for_task) {
                Ok(metadata) => Some(metadata),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            let selected_entry_name = metadata
                .as_ref()
                .map(|metadata| {
                    selected_projection_entry_name(&parent, &file_name_for_task, metadata)
                })
                .transpose()?;
            Ok::<_, anyhow::Error>((
                parent_identity,
                parent_filesystem_identity,
                metadata,
                selected_entry_name,
            ))
        })
        .await
        .context("generated-file project_path parent capability task failed")??;
    anyhow::ensure!(
        !target_metadata
            .as_ref()
            .is_some_and(|metadata| projection_file_identity(metadata) == *source_identity),
        "generated-file source resolves to its project_path target; use an independent source file"
    );
    let target_is_owned = match (allowed_existing, target_metadata.as_ref()) {
        (Some(owned), Some(metadata)) => {
            owned
                .owns_projection(
                    &canonical_project_root,
                    &parent_identity,
                    selected_entry_name
                        .as_deref()
                        .context("generated-file project_path selected entry is missing")?,
                    metadata,
                )
                .await
        }
        _ => false,
    };
    let target = canonical_project_root.join(&relative_path);
    match target_metadata {
        Some(_) if target_is_owned => {}
        Some(metadata) => anyhow::bail!(
            "generated-file project_path target `{}` already exists as {}; locald never adopts or overwrites project files",
            target.display(),
            if metadata.file_type().is_symlink() {
                "a symlink"
            } else if metadata.is_file() {
                "a file"
            } else {
                "a non-regular entry"
            }
        ),
        None => {}
    }

    Ok(PreparedProjection {
        canonical_project_root,
        project_root_identity,
        relative_path,
        parent_relative_path,
        parent_identity,
        parent_filesystem_identity,
        file_name,
    })
}

#[cfg(test)]
pub(super) fn plan_projection_files(
    staging_dir: &Path,
    generation: &str,
    prepared: &PreparedGeneratedFileSet,
    rendered: &RenderedGeneration,
) -> Result<Vec<PlannedProjection>> {
    plan_projection_files_with_validator(
        staging_dir,
        generation,
        prepared,
        rendered,
        &ensure_projection_same_filesystem,
    )
}

pub(super) fn plan_projection_files_with_validator<F>(
    staging_dir: &Path,
    generation: &str,
    prepared: &PreparedGeneratedFileSet,
    rendered: &RenderedGeneration,
    projection_validator: &F,
) -> Result<Vec<PlannedProjection>>
where
    F: Fn(&ProjectionFileIdentity, &ProjectionFileIdentity) -> Result<()>,
{
    let mut projections = Vec::new();
    for (name, source) in &prepared.sources {
        let Some(projection) = &source.projection else {
            continue;
        };
        let contents = rendered
            .projected_contents
            .get(name)
            .context("rendered projection content is missing")?;
        let projection_id = uuid::Uuid::new_v4().to_string();
        let canonical_relative_path = rendered
            .relative_paths
            .get(name)
            .context("rendered canonical projection path is missing")?;
        let canonical_metadata =
            std::fs::symlink_metadata(staging_dir.join(canonical_relative_path))
                .context("failed to inspect rendered canonical projection")?;
        anyhow::ensure!(
            canonical_metadata.is_file() && !canonical_metadata.file_type().is_symlink(),
            "rendered canonical projection is not a regular file"
        );
        let identity = projection_file_identity_from_std(&canonical_metadata);
        projection_validator(&identity, &projection.parent_identity)?;
        projections.push(PlannedProjection {
            name: name.clone(),
            projection_id: projection_id.clone(),
            prepared: projection.clone(),
            target_quarantine_path: PathBuf::from(format!(
                "{generation}-{projection_id}.target-quarantine"
            )),
            digest: Sha256::digest(contents).into(),
            size: contents.len() as u64,
            identity,
        });
    }
    Ok(projections)
}

pub(super) fn ensure_projection_same_filesystem(
    canonical_identity: &ProjectionFileIdentity,
    projection_parent_identity: &ProjectionFileIdentity,
) -> Result<()> {
    #[cfg(unix)]
    {
        anyhow::ensure!(
            canonical_identity.device == projection_parent_identity.device,
            "generated-file project_path requires locald's private data directory and the project to be on the same filesystem"
        );
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (canonical_identity, projection_parent_identity);
        anyhow::bail!("generated-file project_path is supported only on macOS and Linux")
    }
}

pub(super) async fn prepare_projection_files(
    staging_dir: &Path,
    projections: &[ProjectionOwnership],
    rendered: &RenderedGeneration,
) -> Result<()> {
    for projection in projections {
        let canonical_relative_path = rendered
            .relative_paths
            .get(&projection.name)
            .context("rendered canonical projection path is missing")?
            .clone();
        let contents = rendered
            .projected_contents
            .get(&projection.name)
            .context("rendered projection content is missing")?
            .clone();
        let projection = projection.clone();
        let staging_dir = staging_dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            publish_projection_direct(
                &staging_dir,
                &canonical_relative_path,
                &projection,
                &contents,
            )
        })
        .await
        .context("generated-file projection link task failed")??;
    }
    Ok(())
}

pub(super) fn publish_projection_direct(
    staging_dir: &Path,
    canonical_relative_path: &Path,
    projection: &ProjectionOwnership,
    contents: &[u8],
) -> Result<()> {
    publish_projection_direct_with_hook(
        staging_dir,
        canonical_relative_path,
        projection,
        contents,
        |_| Ok(()),
    )
}

pub(super) fn publish_projection_direct_with_hook<F>(
    staging_dir: &Path,
    canonical_relative_path: &Path,
    projection: &ProjectionOwnership,
    contents: &[u8],
    before_link: F,
) -> Result<()>
where
    F: FnOnce(&Dir) -> Result<()>,
{
    publish_projection_direct_with_hooks(
        staging_dir,
        canonical_relative_path,
        projection,
        contents,
        before_link,
        |_| Ok(()),
    )
}

pub(super) fn publish_projection_direct_with_hooks<F, G>(
    staging_dir: &Path,
    canonical_relative_path: &Path,
    projection: &ProjectionOwnership,
    contents: &[u8],
    before_link: F,
    after_detach: G,
) -> Result<()>
where
    F: FnOnce(&Dir) -> Result<()>,
    G: FnOnce(&Dir) -> Result<()>,
{
    use std::io::Write as _;

    let canonical_root = Dir::open_ambient_dir(staging_dir, ambient_authority())?;
    let parent = open_exact_project_parent(
        &projection.canonical_project_root,
        &projection.project_root_identity,
        &projection.parent_relative_path,
        &projection.parent_identity,
    )?;
    let canonical_metadata = canonical_root.symlink_metadata(canonical_relative_path)?;
    anyhow::ensure!(
        is_matching_regular_file(&canonical_metadata, &projection.identity),
        "private canonical generated file identity changed before projection"
    );
    let canonical_file = open_readonly_nofollow(&canonical_root, canonical_relative_path)?;
    anyhow::ensure!(
        projection_file_identity(&canonical_file.metadata()?) == projection.identity,
        "private canonical generated file identity changed at provenance binding"
    );
    set_projection_provenance(&canonical_file, &projection.projection_id)?;
    canonical_file.sync_all()?;
    before_link(&parent)?;
    let canonical_metadata = canonical_root.symlink_metadata(canonical_relative_path)?;
    anyhow::ensure!(
        is_matching_regular_file(&canonical_metadata, &projection.identity),
        "private canonical generated file identity changed at projection selection"
    );
    canonical_root
        .hard_link(canonical_relative_path, &parent, &projection.file_name)
        .with_context(|| {
            format!(
                "refusing to overwrite generated-file project_path `{}`",
                projection.project_target_path().display()
            )
        })?;
    parent.open(".")?.sync_all()?;

    // The hard link selected an inode whose identity was durable before the
    // project entry appeared. Detach the private canonical path onto a fresh
    // private inode before service startup, so project edits cannot mutate the
    // canonical runtime file through the shared seed inode.
    let canonical_name = canonical_relative_path
        .file_name()
        .context("canonical generated path has no file name")?
        .to_string_lossy();
    let detached_path = canonical_relative_path.with_file_name(format!(
        ".{canonical_name}.locald-detach-{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut detached = canonical_root.open_with(&detached_path, &options)?;
    detached.write_all(contents)?;
    detached.sync_all()?;
    canonical_root.rename(&detached_path, &canonical_root, canonical_relative_path)?;
    canonical_root.open(".")?.sync_all()?;

    // Detachment is the last publication mutation. Verify the exact visible
    // path only now so an ancestor swap or in-place rewrite during detachment
    // cannot leave a service starting against a detached or modified project
    // entry. Roll back through the pinned parent capability; the quarantine
    // protocol removes only the recorded identity and digest and retains any
    // changed entry for recovery.
    let publication_validation =
        after_detach(&parent).and_then(|()| validate_visible_projection_at_publication(projection));
    if let Err(error) = publication_validation {
        let quarantine_root =
            Dir::open_ambient_dir(&projection.quarantine_root, ambient_authority())?;
        let rollback = cleanup_projection_in_open_parent(
            &parent,
            &quarantine_root,
            projection,
            |_| Ok(()),
            |_| Ok(()),
        );
        return match rollback {
            Ok(()) => Err(error.context(
                "generated-file project_path changed at the final publication boundary; the pinned entry was rolled back",
            )),
            Err(rollback_error) => Err(error.context(format!(
                "generated-file project_path changed at the final publication boundary; pinned-entry rollback retained durable ownership state: {rollback_error:#}"
            ))),
        };
    }
    Ok(())
}

fn validate_visible_projection_at_publication(projection: &ProjectionOwnership) -> Result<()> {
    let parent = open_exact_project_parent(
        &projection.canonical_project_root,
        &projection.project_root_identity,
        &projection.parent_relative_path,
        &projection.parent_identity,
    )?;
    // Keep the verified descriptor open through the post-digest path re-check so
    // the original inode stays pinned and cannot be recycled by a replacement.
    let _pinned_file = match verify_owned_entry(
        &parent,
        &projection.file_name,
        projection,
        OwnershipVerificationMode::IdentityProvenanceAndDigest,
        None,
    )? {
        OwnershipVerificationOutcome::Matched(file) => file,
        OwnershipVerificationOutcome::Missing => {
            anyhow::bail!(
                "generated-file project_path entry disappeared at the final publication boundary"
            );
        }
        OwnershipVerificationOutcome::NotRegularFile
        | OwnershipVerificationOutcome::IdentityMismatch
        | OwnershipVerificationOutcome::ChangedWhileOpening => {
            anyhow::bail!(
                "generated-file project_path entry identity changed at the final publication boundary"
            );
        }
        OwnershipVerificationOutcome::ProvenanceMismatch => {
            anyhow::bail!(
                "generated-file project_path provenance changed at the final publication boundary"
            );
        }
        OwnershipVerificationOutcome::ContentMismatch => {
            anyhow::bail!(
                "generated-file project_path content changed at the final publication boundary"
            );
        }
    };

    // Re-open through the current project path after reading so a concurrent
    // ancestor or final-entry replacement cannot be hidden by the open file
    // capability used for digest verification.
    let current_parent = open_exact_project_parent(
        &projection.canonical_project_root,
        &projection.project_root_identity,
        &projection.parent_relative_path,
        &projection.parent_identity,
    )?;
    let current_metadata = current_parent.symlink_metadata(&projection.file_name)?;
    anyhow::ensure!(
        is_matching_regular_file(&current_metadata, &projection.identity),
        "generated-file project_path entry identity changed after final digest verification"
    );
    Ok(())
}

pub(super) async fn write_projection_manifest(
    staging_dir: &Path,
    manifest: &ProjectionManifest,
) -> Result<()> {
    write_projection_manifest_with_hook(staging_dir, manifest, || Ok(())).await
}

pub(super) async fn write_projection_manifest_with_hook<F>(
    staging_dir: &Path,
    manifest: &ProjectionManifest,
    before_publish: F,
) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    let path = staging_dir.join(PROJECTION_MANIFEST_NAME);
    let temporary_path = staging_dir.join(format!(
        ".{PROJECTION_MANIFEST_NAME}.{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let mut bytes = serde_json::to_vec_pretty(manifest)?;
    bytes.push(b'\n');
    let result = async {
        match tokio::fs::symlink_metadata(&path).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => anyhow::bail!(
                "generated-file projection ownership manifest already exists at `{}`",
                path.display()
            ),
            Err(error) => return Err(error.into()),
        }
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary_path).await?;
        file.write_all(&bytes).await?;
        file.sync_all().await?;
        drop(file);
        before_publish()?;
        tokio::fs::rename(&temporary_path, &path).await?;
        sync_directory(staging_dir).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary_path).await;
    }
    result
}

pub(super) async fn cleanup_projections(projections: &[ProjectionOwnership]) -> Result<()> {
    let mut errors = Vec::new();
    for projection in projections {
        if let Err(error) = cleanup_projection(projection).await {
            errors.push(format!("{error:#}"));
        }
    }
    if errors.is_empty() {
        remove_projection_quarantine_roots(projections, &mut errors).await;
    }
    finish_cleanup_errors("generated-file projection cleanup", &errors)
}

async fn cleanup_projection(projection: &ProjectionOwnership) -> Result<()> {
    let projection = projection.clone();
    tokio::task::spawn_blocking(move || cleanup_owned_projection_path(&projection))
        .await
        .context("generated-file projection cleanup task failed")?
}

async fn remove_projection_quarantine_roots(
    projections: &[ProjectionOwnership],
    errors: &mut Vec<String>,
) {
    let quarantine_roots = projections
        .iter()
        .map(|projection| projection.quarantine_root.clone())
        .collect::<BTreeSet<_>>();
    for quarantine_root in quarantine_roots {
        match tokio::fs::remove_dir(&quarantine_root).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => errors.push(format!(
                "failed to remove private projection quarantine `{}`: {error}",
                quarantine_root.display()
            )),
        }
    }
}

pub(super) async fn cleanup_projections_for_startup(
    projections: &[ProjectionOwnership],
) -> Result<bool> {
    let mut errors = Vec::new();
    let mut retained = false;
    for projection in projections {
        match cleanup_projection(projection).await {
            Ok(()) => {}
            Err(error) if error_retains_projection(&error) => {
                retained = true;
                tracing::warn!(
                    project_path = %projection.project_target_path().display(),
                    error = %format!("{error:#}"),
                    "Retaining modified generated-file projection for recovery while continuing startup"
                );
            }
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    if !retained && errors.is_empty() {
        remove_projection_quarantine_roots(projections, &mut errors).await;
    }
    finish_cleanup_errors("generated-file projection cleanup", &errors)?;
    Ok(!retained)
}

pub(super) fn cleanup_owned_projection_path(projection: &ProjectionOwnership) -> Result<()> {
    cleanup_owned_projection_path_with_hook(projection, |_| Ok(()))
}

pub(super) fn cleanup_owned_projection_path_with_hook<F>(
    projection: &ProjectionOwnership,
    after_quarantine: F,
) -> Result<()>
where
    F: FnOnce(&Dir) -> Result<()>,
{
    cleanup_owned_projection_path_with_hooks(projection, |_| Ok(()), after_quarantine)
}

pub(super) fn cleanup_owned_projection_path_with_hooks<F, G>(
    projection: &ProjectionOwnership,
    before_quarantine: F,
    after_quarantine: G,
) -> Result<()>
where
    F: FnOnce(&Dir) -> Result<()>,
    G: FnOnce(&Dir) -> Result<()>,
{
    let parent = match open_exact_project_parent(
        &projection.canonical_project_root,
        &projection.project_root_identity,
        &projection.parent_relative_path,
        &projection.parent_identity,
    ) {
        Ok(parent) => parent,
        Err(error) if error_proves_stale_projection_parent(&error) => {
            tracing::warn!(
                project_path = %projection.project_target_path().display(),
                error = %format!("{error:#}"),
                "Retiring stale generated-file projection ownership because the recorded project parent is no longer reachable"
            );
            return cleanup_orphaned_projection_quarantine(projection);
        }
        Err(error) => {
            return Err(retain_inaccessible_projection(error, || {
                format!(
                    "retaining generated-file projection because its project parent is inaccessible at `{}`",
                    projection.project_parent_path().display()
                )
            }));
        }
    };
    let quarantine_root = match Dir::open_ambient_dir(
        &projection.quarantine_root,
        ambient_authority(),
    ) {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match parent.symlink_metadata(&projection.file_name) {
                Err(path_error) if path_error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Ok(_) => Err(retained_projection_error(format!(
                    "retaining generated-file projection `{}` because its private quarantine root is missing",
                    projection.project_target_path().display()
                ))),
                Err(path_error) => Err(path_error.into()),
            };
        }
        Err(error) => return Err(error.into()),
    };
    cleanup_projection_in_open_parent(
        &parent,
        &quarantine_root,
        projection,
        before_quarantine,
        after_quarantine,
    )
}

pub(super) fn cleanup_orphaned_projection_quarantine(
    projection: &ProjectionOwnership,
) -> Result<()> {
    let quarantine_root =
        match Dir::open_ambient_dir(&projection.quarantine_root, ambient_authority()) {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
    ensure_retained_projection(
        projection_file_identity(&quarantine_root.dir_metadata()?)
            == projection.quarantine_root_identity,
        || {
            format!(
                "retaining orphaned generated-file projection because its private quarantine root identity changed at `{}`",
                projection.quarantine_root.display()
            )
        },
    )?;
    let quarantine_path = projection.target_quarantine_path.as_path();
    let display_path = projection.quarantine_entry_path();
    let ctx = RetainedVerificationContext {
        subject: "orphaned generated-file projection",
        display_path: &display_path,
        location: "in quarantine",
    };
    if !verify_retained_owned_entry(
        &quarantine_root,
        quarantine_path,
        projection,
        OwnershipVerificationMode::IdentityProvenanceAndDigest,
        &ctx,
    )? {
        return Ok(());
    }
    quarantine_root.remove_file(quarantine_path)?;
    quarantine_root.open(".")?.sync_all()?;
    Ok(())
}

fn cleanup_projection_in_open_parent<F, G>(
    parent: &Dir,
    quarantine_root: &Dir,
    projection: &ProjectionOwnership,
    before_quarantine: F,
    after_quarantine: G,
) -> Result<()>
where
    F: FnOnce(&Dir) -> Result<()>,
    G: FnOnce(&Dir) -> Result<()>,
{
    ensure_retained_projection(
        projection_file_identity(&quarantine_root.dir_metadata()?)
            == projection.quarantine_root_identity,
        || {
            format!(
                "retaining generated-file projection because its private quarantine root identity changed at `{}`",
                projection.quarantine_root.display()
            )
        },
    )?;
    let quarantine_path = projection.target_quarantine_path.as_path();

    // A prior crash may have happened after the atomic move but before deletion.
    cleanup_quarantined_projection_path(
        parent,
        quarantine_root,
        projection,
        &projection.file_name,
        quarantine_path,
    )?;
    let display_path = projection.project_target_path();
    let ctx = RetainedVerificationContext {
        subject: "generated-file projection",
        display_path: &display_path,
        location: "before quarantine",
    };
    if !verify_retained_owned_entry(
        parent,
        &projection.file_name,
        projection,
        OwnershipVerificationMode::IdentityAndProvenance,
        &ctx,
    )? {
        return Ok(());
    }
    before_quarantine(parent)?;
    match rename_projection_noreplace(
        parent,
        &projection.file_name,
        quarantine_root,
        quarantine_path,
    ) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to quarantine generated-file projection `{}`",
                    display_path.display()
                )
            });
        }
    }
    parent.open(".")?.sync_all()?;
    quarantine_root.open(".")?.sync_all()?;
    after_quarantine(parent)?;
    cleanup_quarantined_projection_path(
        parent,
        quarantine_root,
        projection,
        &projection.file_name,
        quarantine_path,
    )
}

pub(super) fn cleanup_quarantined_projection_path(
    project_root: &Dir,
    quarantine_root: &Dir,
    projection: &ProjectionOwnership,
    original_path: &Path,
    quarantine_path: &Path,
) -> Result<()> {
    cleanup_quarantined_projection_path_with_rename(
        project_root,
        quarantine_root,
        projection,
        original_path,
        quarantine_path,
        rename_projection_noreplace,
    )
}

pub(super) fn cleanup_quarantined_projection_path_with_rename<F>(
    project_root: &Dir,
    quarantine_root: &Dir,
    projection: &ProjectionOwnership,
    original_path: &Path,
    quarantine_path: &Path,
    mut rename: F,
) -> Result<()>
where
    F: FnMut(&Dir, &Path, &Dir, &Path) -> std::io::Result<()>,
{
    let display_path = projection.quarantine_root.join(quarantine_path);
    let ctx = RetainedVerificationContext {
        subject: "generated-file projection",
        display_path: &display_path,
        location: "in quarantine",
    };
    let validation = verify_retained_owned_entry(
        quarantine_root,
        quarantine_path,
        projection,
        OwnershipVerificationMode::IdentityProvenanceAndDigest,
        &ctx,
    );

    let exists = match validation {
        Ok(exists) => exists,
        Err(error) => {
            match rename(
                quarantine_root,
                quarantine_path,
                project_root,
                original_path,
            ) {
                Ok(()) => return Err(error),
                Err(restore_error) if restore_error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let recovered_path =
                        PathBuf::from(format!(".locald-recovered-{}", uuid::Uuid::new_v4()));
                    match rename(
                        quarantine_root,
                        quarantine_path,
                        project_root,
                        &recovered_path,
                    ) {
                        Ok(()) => {
                            project_root.open(".")?.sync_all()?;
                            quarantine_root.open(".")?.sync_all()?;
                            return Err(error.context(format!(
                                "the quarantined entry changed during cleanup and the original path was occupied; it was returned to the project namespace at `{}`",
                                projection
                                    .project_parent_path()
                                    .join(&recovered_path)
                                    .display()
                            )));
                        }
                        Err(recovery_error) => {
                            return Err(error.context(format!(
                                "the quarantined entry was retained at `{}` because restoration to `{}` failed: {restore_error}; recovery into the project namespace also failed: {recovery_error}",
                                display_path.display(),
                                projection.canonical_project_root.join(original_path).display()
                            )));
                        }
                    }
                }
                Err(restore_error) => {
                    return Err(error.context(format!(
                        "the quarantined entry was retained at `{}` because restoration to `{}` failed: {restore_error}",
                        display_path.display(),
                        projection.canonical_project_root.join(original_path).display()
                    )));
                }
            }
        }
    };

    if !exists {
        return Ok(());
    }
    quarantine_root.remove_file(quarantine_path)?;
    quarantine_root.open(".")?.sync_all()?;
    Ok(())
}

pub(super) fn projection_path_matches_ownership(projection: &ProjectionOwnership) -> Result<bool> {
    projection_path_matches_ownership_with_hook(projection, |_| Ok(()))
}

pub(super) fn projection_path_matches_ownership_with_hook<F>(
    projection: &ProjectionOwnership,
    after_digest: F,
) -> Result<bool>
where
    F: FnOnce(&Dir) -> Result<()>,
{
    let parent = match open_exact_project_parent(
        &projection.canonical_project_root,
        &projection.project_root_identity,
        &projection.parent_relative_path,
        &projection.parent_identity,
    ) {
        Ok(parent) => parent,
        Err(error) if error_proves_stale_projection_parent(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    // Keep the verified descriptor open across `after_digest` and the final path
    // re-check so a concurrent unlink+create cannot recycle the original inode.
    let OwnershipVerificationOutcome::Matched(_pinned_file) = verify_owned_entry(
        &parent,
        &projection.file_name,
        projection,
        OwnershipVerificationMode::IdentityProvenanceAndDigest,
        None,
    )?
    else {
        return Ok(false);
    };
    after_digest(&parent)?;

    let current_parent = match open_exact_project_parent(
        &projection.canonical_project_root,
        &projection.project_root_identity,
        &projection.parent_relative_path,
        &projection.parent_identity,
    ) {
        Ok(parent) => parent,
        Err(error) if error_proves_stale_projection_parent(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    let current_metadata = match current_parent.symlink_metadata(&projection.file_name) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    Ok(is_matching_regular_file(
        &current_metadata,
        &projection.identity,
    ))
}
