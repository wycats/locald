mod os_fs;
mod projection;
mod recovery;
mod template;
mod types;
mod write_probe;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use locald_core::config::ServiceConfig;
use locald_core::service::{ServiceKey, ServiceRuntimeBindings};

use self::os_fs::{
    create_private_directory, projection_file_identity, projection_file_identity_from_std,
    sync_directory,
};
use self::projection::{
    cleanup_projections, ensure_projection_same_filesystem, plan_projection_files_with_validator,
    prepare_projection_files, prepare_projection_target, projection_path_matches_ownership,
    write_projection_manifest,
};
use self::recovery::cleanup_generation_dir;
use self::template::{load_source, parse_source, render_generation, validate_replacement_targets};
use self::types::{
    PROJECTION_MANIFEST_VERSION, PreparedGeneratedSource, ProjectionFileIdentity,
    ProjectionManifest, ProjectionOwnership, RetainedGeneratedFileSetError,
};
use self::write_probe::ensure_prepared_projection_filesystems;

#[cfg(test)]
pub(crate) use self::recovery::cleanup_all_instances;
pub(crate) use self::recovery::{cleanup_previous_instance, recover_startup_write_probes};
pub(crate) use self::template::{generated_name_from_path_field, validate_declarations};
pub(crate) use self::types::{
    GeneratedFileSet, PreparedGeneratedFileSet, StartupGeneratedFileCleanup,
    retained_generated_file_set,
};

impl GeneratedFileSet {
    /// Exact recorded ownership paths, independent of the current configuration.
    pub(crate) fn projection_paths(&self) -> Vec<(PathBuf, PathBuf)> {
        self.projections
            .iter()
            .map(|projection| {
                (
                    projection.canonical_project_root.clone(),
                    projection.relative_path.clone(),
                )
            })
            .collect()
    }

    pub(crate) fn path(&self, name: &str) -> Option<&Path> {
        self.paths.get(name).map(PathBuf::as_path)
    }

    pub(crate) async fn sources_match(
        &self,
        project_root: &Path,
        service_config: &ServiceConfig,
    ) -> bool {
        if self.source_fingerprints.len() != service_config.generated().len() {
            return false;
        }

        for (name, config) in service_config.generated() {
            let Ok(source) = load_source(project_root, config).await else {
                return false;
            };
            if self.source_fingerprints.get(name) != Some(&source.fingerprint) {
                return false;
            }
        }
        self.projections_match().await
    }

    pub(crate) async fn matches_prepared(&self, prepared: &PreparedGeneratedFileSet) -> bool {
        if self.source_fingerprints.len() != prepared.sources.len()
            || !prepared.sources.iter().all(|(name, source)| {
                self.source_fingerprints.get(name) == Some(&source.fingerprint)
            })
        {
            return false;
        }
        let prepared_projections = prepared
            .sources
            .values()
            .filter_map(|source| source.projection.as_ref())
            .collect::<Vec<_>>();
        if prepared_projections.len() != self.projections.len() {
            return false;
        }
        for prepared in prepared_projections {
            let Some(owned) = self.projections.iter().find(|owned| {
                owned.canonical_project_root == prepared.canonical_project_root
                    && owned.relative_path == prepared.relative_path
                    && owned.parent_identity == prepared.parent_identity
                    && owned.file_name == prepared.file_name
            }) else {
                return false;
            };
            let owned = owned.clone();
            if !tokio::task::spawn_blocking(move || projection_path_matches_ownership(&owned))
                .await
                .is_ok_and(|result| result.unwrap_or(false))
            {
                return false;
            }
        }
        true
    }

    pub(crate) async fn projections_match(&self) -> bool {
        for projection in &self.projections {
            let projection = projection.clone();
            if !tokio::task::spawn_blocking(move || projection_path_matches_ownership(&projection))
                .await
                .is_ok_and(|result| result.unwrap_or(false))
            {
                return false;
            }
        }
        true
    }

    pub(crate) async fn cleanup(&self) -> Result<()> {
        cleanup_projections(&self.projections).await?;
        cleanup_generation_dir(&self.generation_dir).await
    }

    async fn owns_projection(
        &self,
        canonical_project_root: &Path,
        parent_identity: &ProjectionFileIdentity,
        selected_entry_name: &Path,
        target_metadata: &cap_std::fs::Metadata,
    ) -> bool {
        if !target_metadata.is_file() || target_metadata.file_type().is_symlink() {
            return false;
        }
        let target_identity = projection_file_identity(target_metadata);
        let Some(ownership) = self.projections.iter().find(|ownership| {
            ownership.canonical_project_root == canonical_project_root
                && ownership.parent_identity == *parent_identity
                && ownership.file_name == selected_entry_name
                && ownership.identity == target_identity
        }) else {
            return false;
        };
        let ownership = ownership.clone();
        tokio::task::spawn_blocking(move || projection_path_matches_ownership(&ownership))
            .await
            .is_ok_and(|result| result.unwrap_or(false))
    }
}

/// Load, parse, and validate generated-file sources before a runtime transition begins.
pub(crate) async fn prepare(
    project_root: &Path,
    key: &ServiceKey,
    service_config: &ServiceConfig,
    allowed_existing: Option<&GeneratedFileSet>,
) -> Result<Option<PreparedGeneratedFileSet>> {
    if service_config.generated().is_empty() {
        return Ok(None);
    }

    let mut sources = BTreeMap::new();
    for (name, config) in service_config.generated() {
        let source = load_source(project_root, config).await.with_context(|| {
            format!(
                "failed to load generated file `{name}` for service `{}`",
                key.name()
            )
        })?;
        anyhow::ensure!(
            !allowed_existing.is_some_and(|existing| existing
                .projections
                .iter()
                .any(|projection| projection.identity == source.identity)),
            "generated-file `{name}` source resolves to a currently owned projection; use an independent source file so stopping the service preserves its input"
        );
        let value = parse_source(&source).with_context(|| {
            format!(
                "failed to parse generated file `{name}` source `{}`",
                config.source
            )
        })?;
        validate_replacement_targets(&value, &config.replace).with_context(|| {
            format!(
                "failed to validate replacements for generated file `{name}` on service `{}`",
                key.name()
            )
        })?;
        let projection = match &config.project_path {
            Some(project_path) => Some(
                prepare_projection_target(
                    project_root,
                    project_path,
                    allowed_existing,
                    &source.identity,
                )
                .await
                .with_context(|| {
                    format!(
                        "failed to prepare project_path `{project_path}` for generated file `{name}` on service `{}`",
                        key.name()
                    )
                })?,
            ),
            None => None,
        };
        sources.insert(
            name.clone(),
            PreparedGeneratedSource {
                value,
                replacements: config.replace.clone(),
                fingerprint: source.fingerprint,
                projection,
            },
        );
    }

    Ok(Some(PreparedGeneratedFileSet { sources }))
}

/// Prepare generated files and reject projection targets that cannot receive
/// hard links from this service's private generation before a runtime stops.
pub(crate) async fn prepare_for_materialization(
    data_dir: &Path,
    project_root: &Path,
    key: &ServiceKey,
    service_config: &ServiceConfig,
    allowed_existing: Option<&GeneratedFileSet>,
) -> Result<Option<PreparedGeneratedFileSet>> {
    let prepared = prepare(project_root, key, service_config, allowed_existing).await?;
    if let Some(prepared) = &prepared {
        ensure_prepared_projection_filesystems(data_dir, key, prepared).await?;
    }
    Ok(prepared)
}

/// Materialize one service's complete generated-file set.
pub(crate) async fn materialize(
    data_dir: &Path,
    project_root: &Path,
    key: &ServiceKey,
    service_config: &ServiceConfig,
    bindings: &ServiceRuntimeBindings,
) -> Result<Option<GeneratedFileSet>> {
    if service_config.generated().is_empty() {
        return Ok(None);
    }

    let service_root = prepare_service_root(data_dir, key).await?;
    let prepared = prepare_for_materialization(data_dir, project_root, key, service_config, None)
        .await?
        .context("non-empty generated-file declarations produced no prepared snapshot")?;
    publish_prepared(&service_root, key, bindings, &prepared)
        .await
        .map(Some)
}

/// Materialize a previously prepared snapshot after runtime bindings are allocated.
pub(crate) async fn materialize_prepared(
    data_dir: &Path,
    key: &ServiceKey,
    bindings: &ServiceRuntimeBindings,
    prepared: &PreparedGeneratedFileSet,
) -> Result<GeneratedFileSet> {
    let service_root = prepare_service_root(data_dir, key).await?;
    publish_prepared(&service_root, key, bindings, prepared).await
}

async fn prepare_service_root(data_dir: &Path, key: &ServiceKey) -> Result<PathBuf> {
    let service_root = service_root_path(data_dir, key);
    let generated_root = service_root
        .parent()
        .context("generated-file service root has no generated parent")?;
    create_private_directory(generated_root, true).await?;

    create_private_directory(&service_root, true).await?;
    Ok(service_root)
}

pub(super) fn service_root_path(data_dir: &Path, key: &ServiceKey) -> PathBuf {
    data_dir
        .join("instances")
        .join(key.instance().to_string())
        .join("generated")
        .join(key.resource_id())
}

async fn publish_prepared(
    service_root: &Path,
    key: &ServiceKey,
    bindings: &ServiceRuntimeBindings,
    prepared: &PreparedGeneratedFileSet,
) -> Result<GeneratedFileSet> {
    publish_prepared_with_projection_validator(
        service_root,
        key,
        bindings,
        prepared,
        ensure_projection_same_filesystem,
    )
    .await
}

async fn publish_prepared_with_projection_validator<F>(
    service_root: &Path,
    key: &ServiceKey,
    bindings: &ServiceRuntimeBindings,
    prepared: &PreparedGeneratedFileSet,
    projection_validator: F,
) -> Result<GeneratedFileSet>
where
    F: Fn(&ProjectionFileIdentity, &ProjectionFileIdentity) -> Result<()>,
{
    let generation = uuid::Uuid::new_v4().to_string();
    let staging_dir = service_root.join(format!(".staging-{generation}"));
    let generation_dir = service_root.join(&generation);
    create_private_directory(&staging_dir, false).await?;

    let render_result = render_generation(key, bindings, prepared, &staging_dir).await;
    let rendered = match render_result {
        Ok(rendered) => rendered,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            return Err(error);
        }
    };

    let planned = match plan_projection_files_with_validator(
        &staging_dir,
        &generation,
        prepared,
        &rendered,
        &projection_validator,
    ) {
        Ok(planned) => planned,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            let _ = sync_directory(service_root).await;
            return Err(error);
        }
    };
    let quarantine_root = service_root.join(format!(".projection-quarantine-{generation}"));
    let projections = if planned.is_empty() {
        Vec::new()
    } else {
        let setup = async {
            create_private_directory(&quarantine_root, true).await?;
            sync_directory(service_root).await?;
            let metadata = tokio::fs::symlink_metadata(&quarantine_root).await?;
            Ok::<_, anyhow::Error>(projection_file_identity_from_std(&metadata))
        }
        .await;
        let quarantine_root_identity = match setup {
            Ok(identity) => identity,
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&quarantine_root).await;
                let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                let _ = sync_directory(service_root).await;
                return Err(error);
            }
        };
        planned
            .into_iter()
            .map(|planned| planned.with_quarantine(&quarantine_root, &quarantine_root_identity))
            .collect()
    };
    if !projections.is_empty() {
        let manifest = ProjectionManifest {
            version: PROJECTION_MANIFEST_VERSION,
            generation: generation.clone(),
            projections: projections.clone(),
        };
        // This manifest is the write-ahead ownership record. Persist both it and
        // the staging-directory entry before creating any state in the project.
        let write_ahead = async {
            write_projection_manifest(&staging_dir, &manifest).await?;
            sync_directory(&staging_dir).await?;
            sync_directory(service_root).await
        }
        .await;
        if let Err(error) = write_ahead {
            let _ = tokio::fs::remove_dir_all(&quarantine_root).await;
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            let _ = sync_directory(service_root).await;
            return Err(error);
        }
        if let Err(error) = prepare_projection_files(&staging_dir, &projections, &rendered).await {
            return rollback_or_retain(
                error,
                "projection preparation rollback",
                &staging_dir,
                service_root,
                &projections,
            )
            .await;
        }
    }

    if let Err(error) = sync_directory(&staging_dir).await {
        return rollback_or_retain(
            error,
            "projection staging sync rollback",
            &staging_dir,
            service_root,
            &projections,
        )
        .await;
    }
    if let Err(error) = tokio::fs::rename(&staging_dir, &generation_dir).await {
        let error = anyhow::Error::new(error).context(format!(
            "failed to publish generated-file generation `{}`",
            generation_dir.display()
        ));
        return rollback_or_retain(
            error,
            "projection generation rename rollback",
            &staging_dir,
            service_root,
            &projections,
        )
        .await;
    }
    if let Err(error) = sync_directory(service_root).await {
        return rollback_or_retain(
            error,
            "projection generation publication rollback",
            &generation_dir,
            service_root,
            &projections,
        )
        .await;
    }

    let paths = rendered
        .relative_paths
        .into_iter()
        .map(|(name, relative)| (name, generation_dir.join(relative)))
        .collect();
    Ok(GeneratedFileSet {
        generation_dir,
        paths,
        source_fingerprints: rendered.source_fingerprints,
        projections,
    })
}

async fn rollback_or_retain<T>(
    error: anyhow::Error,
    scope: &str,
    generation_directory: &Path,
    service_root: &Path,
    projections: &[ProjectionOwnership],
) -> Result<T> {
    if let Err(rollback_error) = cleanup_projections(projections).await {
        let source = error.context(format!(
            "{scope} was incomplete; durable ownership state was retained for recovery: {rollback_error:#}"
        ));
        return Err(RetainedGeneratedFileSetError {
            source,
            generated_files: GeneratedFileSet {
                generation_dir: generation_directory.to_path_buf(),
                paths: BTreeMap::new(),
                source_fingerprints: BTreeMap::new(),
                projections: projections.to_vec(),
            },
        }
        .into());
    }
    if let Err(rollback_error) = tokio::fs::remove_dir_all(generation_directory).await {
        return Err(error.context(format!(
            "{scope} removed project projections but could not remove private generation state: {rollback_error}"
        )));
    }
    let _ = sync_directory(service_root).await;
    Err(error)
}
