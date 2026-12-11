use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use locald_core::ProjectInstanceId;

use super::projection::cleanup_projections_for_startup;
use super::types::{
    GeneratedFileSet, LoadedProjectionManifest, PROJECTION_MANIFEST_NAME,
    PROJECTION_MANIFEST_VERSION, ProjectionManifest, StartupGeneratedFileCleanup,
};
use super::write_probe::recover_write_probes;

/// Resolve shared write-probe journals before allowing any new projection.
pub(crate) async fn recover_startup_write_probes(data_dir: &Path) -> Result<()> {
    let errors = recover_write_probes(data_dir).await?;
    finish_cleanup_errors("generated-file write-probe recovery", &errors)
}

/// Recover generated files only after this instance's previous processes are
/// confirmed stopped. Retained ownership is returned to the manager for retry.
pub(crate) async fn cleanup_previous_instance(
    data_dir: &Path,
    instance_id: ProjectInstanceId,
) -> Result<Vec<StartupGeneratedFileCleanup>> {
    let instance_root = data_dir.join("instances").join(instance_id.to_string());
    let metadata = match tokio::fs::symlink_metadata(&instance_root).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "generated-file instance root `{}` is not an owned directory",
        instance_root.display()
    );
    let root = instance_root.join("generated");
    remove_generated_root(&root, Some(instance_id))
        .await
        .with_context(|| {
            format!(
                "failed to recover generated files for project instance {instance_id} at `{}`",
                root.display()
            )
        })
}

/// Remove every generated runtime file for one project instance.
#[cfg(test)]
pub(super) async fn cleanup_instance(
    data_dir: &Path,
    instance_id: ProjectInstanceId,
) -> Result<()> {
    let root = data_dir
        .join("instances")
        .join(instance_id.to_string())
        .join("generated");
    remove_generated_root(&root, Some(instance_id))
        .await
        .with_context(|| {
            format!(
                "failed to remove generated files for project instance {instance_id} at `{}`",
                root.display()
            )
        })
        .map(|_| ())
}

/// Remove ephemeral generated runtime files for every recorded instance root.
#[cfg(test)]
pub(crate) async fn cleanup_all_instances(
    data_dir: &Path,
) -> Result<Vec<StartupGeneratedFileCleanup>> {
    let mut errors = recover_write_probes(data_dir).await?;
    let instances_root = data_dir.join("instances");
    let mut entries = match tokio::fs::read_dir(&instances_root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            finish_cleanup_errors("generated-file write-probe recovery", &errors)?;
            return Ok(Vec::new());
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect generated-file instance roots at `{}`",
                    instances_root.display()
                )
            });
        }
    };

    let mut retained = Vec::new();
    while let Some(entry) = entries.next_entry().await.with_context(|| {
        format!(
            "failed to enumerate generated-file instance roots at `{}`",
            instances_root.display()
        )
    })? {
        let file_type = entry.file_type().await.with_context(|| {
            format!(
                "failed to inspect generated-file instance root `{}`",
                entry.path().display()
            )
        })?;
        if !file_type.is_dir() {
            continue;
        }
        let instance_name = entry.file_name();
        let instance_id = instance_name
            .to_str()
            .and_then(|name| name.parse::<ProjectInstanceId>().ok());
        let generated_root = entry.path().join("generated");
        match remove_generated_root(&generated_root, instance_id)
            .await
            .with_context(|| {
                format!(
                    "failed to remove stale generated files at `{}`",
                    generated_root.display()
                )
            }) {
            Ok(mut generated_files) => retained.append(&mut generated_files),
            Err(error) => errors.push(format!("{error:#}")),
        }
    }

    finish_cleanup_errors("generated-file instance recovery", &errors)?;
    Ok(retained)
}

async fn remove_generated_root(
    root: &Path,
    instance_id: Option<ProjectInstanceId>,
) -> Result<Vec<StartupGeneratedFileCleanup>> {
    let metadata = match tokio::fs::symlink_metadata(root).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        tokio::fs::remove_file(root).await?;
        Ok(Vec::new())
    } else {
        let mut errors = Vec::new();
        let mut retained = Vec::new();
        for loaded in load_projection_manifests(root).await? {
            match cleanup_projections_for_startup(&loaded.manifest.projections).await {
                Ok(true) => {
                    if let Err(error) = cleanup_generation_dir(&loaded.generation_dir).await {
                        errors.push(format!(
                            "generation {}: {error:#}",
                            loaded.manifest.generation
                        ));
                    }
                }
                Ok(false) => {
                    retained.push(StartupGeneratedFileCleanup {
                        instance_id,
                        service_resource_ids: BTreeSet::from([loaded.service_resource_id]),
                        generated_files: GeneratedFileSet {
                            generation_dir: loaded.generation_dir,
                            paths: BTreeMap::new(),
                            source_fingerprints: BTreeMap::new(),
                            projections: loaded.manifest.projections,
                        },
                    });
                }
                Err(error) => {
                    errors.push(format!(
                        "generation {}: {error:#}",
                        loaded.manifest.generation
                    ));
                }
            }
        }
        if !errors.is_empty() {
            finish_cleanup_errors("generated-file manifest recovery", &errors)?;
        }
        if retained.is_empty() {
            tokio::fs::remove_dir_all(root).await?;
            Ok(Vec::new())
        } else {
            remove_unretained_generations(root, &retained).await?;
            Ok(retained)
        }
    }
}

async fn remove_unretained_generations(
    root: &Path,
    retained: &[StartupGeneratedFileCleanup],
) -> Result<()> {
    let retained_paths: BTreeSet<_> = retained
        .iter()
        .flat_map(|entry| {
            // Quarantine is a sibling of its generation and remains part of
            // that generation's recovery authority until cleanup succeeds.
            std::iter::once(entry.generated_files.generation_dir.as_path()).chain(
                entry
                    .generated_files
                    .projections
                    .iter()
                    .map(|projection| projection.quarantine_root.as_path()),
            )
        })
        .collect();
    let mut services = tokio::fs::read_dir(root).await?;
    while let Some(service) = services.next_entry().await? {
        let service_path = service.path();
        if retained_paths
            .iter()
            .any(|generation| generation.parent() == Some(service_path.as_path()))
        {
            let mut generations = tokio::fs::read_dir(&service_path).await?;
            while let Some(generation) = generations.next_entry().await? {
                if !retained_paths.contains(generation.path().as_path()) {
                    remove_stale_generated_entry(&generation).await?;
                }
            }
        } else {
            remove_stale_generated_entry(&service).await?;
        }
    }
    Ok(())
}

async fn remove_stale_generated_entry(entry: &tokio::fs::DirEntry) -> Result<()> {
    // DirEntry::file_type does not follow symlinks: cleanup owns only the
    // private entry, never a symlink's destination outside the generated root.
    if entry.file_type().await?.is_dir() {
        tokio::fs::remove_dir_all(entry.path()).await?;
    } else {
        tokio::fs::remove_file(entry.path()).await?;
    }
    Ok(())
}

#[allow(clippy::disallowed_methods)] // This entire directory walk runs inside spawn_blocking.
async fn load_projection_manifests(root: &Path) -> Result<Vec<LoadedProjectionManifest>> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut manifests = Vec::new();
        for service in std::fs::read_dir(&root)? {
            let service = service?;
            let service_type = service.file_type()?;
            if !service_type.is_dir() || service_type.is_symlink() {
                continue;
            }
            for generation in std::fs::read_dir(service.path())? {
                let generation = generation?;
                let generation_type = generation.file_type()?;
                if !generation_type.is_dir() || generation_type.is_symlink() {
                    continue;
                }
                let manifest_path = generation.path().join(PROJECTION_MANIFEST_NAME);
                let bytes = match std::fs::read(&manifest_path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                let manifest: ProjectionManifest =
                    serde_json::from_slice(&bytes).with_context(|| {
                        format!(
                            "failed to parse generated-file projection ownership manifest `{}`",
                            manifest_path.display()
                        )
                    })?;
                anyhow::ensure!(
                    manifest.version == PROJECTION_MANIFEST_VERSION,
                    "unsupported generated-file projection ownership manifest version {} at `{}`",
                    manifest.version,
                    manifest_path.display()
                );
                let generation_file_name = generation.file_name();
                let directory_name = generation_file_name.to_string_lossy();
                anyhow::ensure!(
                    directory_name == manifest.generation
                        || directory_name == format!(".staging-{}", manifest.generation),
                    "generated-file projection ownership manifest generation does not match `{}`",
                    generation.path().display()
                );
                manifests.push(LoadedProjectionManifest {
                    service_resource_id: service.file_name(),
                    generation_dir: generation.path(),
                    manifest,
                });
            }
        }
        Ok::<_, anyhow::Error>(manifests)
    })
    .await
    .context("generated-file projection recovery scan task failed")?
}

pub(super) async fn cleanup_generation_dir(generation_dir: &Path) -> Result<()> {
    match tokio::fs::remove_dir_all(generation_dir).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to remove generated-file generation `{}`",
                    generation_dir.display()
                )
            });
        }
    }
    if let Some(service_root) = generation_dir.parent() {
        let _ = tokio::fs::remove_dir(service_root).await;
    }
    Ok(())
}

pub(super) fn finish_cleanup_errors(scope: &str, errors: &[String]) -> Result<()> {
    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{scope} encountered {} error(s): {}",
            errors.len(),
            errors.join("; ")
        )
    }
}
