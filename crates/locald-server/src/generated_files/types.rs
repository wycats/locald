use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use locald_core::ProjectInstanceId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(super) const MAX_GENERATED_SOURCE_BYTES: usize = 1024 * 1024;
pub(super) const MAX_GENERATED_SOURCE_BYTES_U64: u64 = 1024 * 1024;
pub(super) const PROJECTION_MANIFEST_NAME: &str = ".projection-ownership.json";
pub(super) const PROJECTION_MANIFEST_VERSION: u32 = 3;
pub(super) const WRITE_PROBE_JOURNAL: &str = "ownership.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SourceFingerprint(pub(super) [u8; 32]);

#[derive(Debug)]
pub(super) struct LoadedSource {
    pub(super) bytes: Vec<u8>,
    pub(super) identity: ProjectionFileIdentity,
    pub(super) fingerprint: SourceFingerprint,
    pub(super) format: GeneratedFileFormat,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum GeneratedFileFormat {
    Json,
    Jsonc,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PreparedGeneratedSource {
    pub(super) value: Value,
    pub(super) replacements: BTreeMap<String, Value>,
    pub(super) fingerprint: SourceFingerprint,
    pub(super) projection: Option<PreparedProjection>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PreparedProjection {
    pub(super) canonical_project_root: PathBuf,
    pub(super) project_root_identity: ProjectionFileIdentity,
    pub(super) relative_path: PathBuf,
    pub(super) parent_relative_path: PathBuf,
    pub(super) parent_identity: ProjectionFileIdentity,
    pub(super) parent_filesystem_identity: ProjectionFilesystemIdentity,
    pub(super) file_name: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProjectionFilesystemIdentity {
    pub(super) device: u64,
    #[cfg(target_os = "linux")]
    pub(super) mount_id: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProjectionFileIdentity {
    #[cfg(unix)]
    pub(super) device: u64,
    #[cfg(unix)]
    pub(super) inode: u64,
    #[cfg(not(unix))]
    pub(super) unsupported: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProjectionOwnership {
    pub(super) name: String,
    pub(super) projection_id: String,
    pub(super) canonical_project_root: PathBuf,
    pub(super) project_root_identity: ProjectionFileIdentity,
    pub(super) parent_relative_path: PathBuf,
    pub(super) parent_identity: ProjectionFileIdentity,
    pub(super) file_name: PathBuf,
    pub(super) quarantine_root: PathBuf,
    pub(super) quarantine_root_identity: ProjectionFileIdentity,
    pub(super) relative_path: PathBuf,
    pub(super) target_quarantine_path: PathBuf,
    pub(super) digest: [u8; 32],
    pub(super) size: u64,
    pub(super) identity: ProjectionFileIdentity,
}

impl ProjectionOwnership {
    pub(super) fn project_target_path(&self) -> PathBuf {
        self.canonical_project_root.join(&self.relative_path)
    }

    pub(super) fn project_parent_path(&self) -> PathBuf {
        self.canonical_project_root.join(&self.parent_relative_path)
    }

    pub(super) fn quarantine_entry_path(&self) -> PathBuf {
        self.quarantine_root.join(&self.target_quarantine_path)
    }
}

pub(super) struct PlannedProjection {
    pub(super) name: String,
    pub(super) projection_id: String,
    pub(super) prepared: PreparedProjection,
    pub(super) target_quarantine_path: PathBuf,
    pub(super) digest: [u8; 32],
    pub(super) size: u64,
    pub(super) identity: ProjectionFileIdentity,
}

impl PlannedProjection {
    pub(super) fn with_quarantine(
        self,
        quarantine_root: &Path,
        quarantine_root_identity: &ProjectionFileIdentity,
    ) -> ProjectionOwnership {
        ProjectionOwnership {
            name: self.name,
            projection_id: self.projection_id,
            canonical_project_root: self.prepared.canonical_project_root,
            project_root_identity: self.prepared.project_root_identity,
            parent_relative_path: self.prepared.parent_relative_path,
            parent_identity: self.prepared.parent_identity,
            file_name: self.prepared.file_name,
            quarantine_root: quarantine_root.to_path_buf(),
            quarantine_root_identity: quarantine_root_identity.clone(),
            relative_path: self.prepared.relative_path,
            target_quarantine_path: self.target_quarantine_path,
            digest: self.digest,
            size: self.size,
            identity: self.identity,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProjectionManifest {
    pub(super) version: u32,
    pub(super) generation: String,
    pub(super) projections: Vec<ProjectionOwnership>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WriteProbeJournal {
    pub(super) version: u32,
    pub(super) attempt_identity: ProjectionFileIdentity,
    pub(super) ownership: ProjectionOwnership,
    pub(super) complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WriteProbeCheckpoint {
    Journaled,
    Exposed,
    Quarantined,
    Deleted,
    Completed,
}

pub(super) struct RenderedGeneration {
    pub(super) relative_paths: BTreeMap<String, PathBuf>,
    pub(super) source_fingerprints: BTreeMap<String, SourceFingerprint>,
    pub(super) projected_contents: BTreeMap<String, Vec<u8>>,
}

/// An immutable, validated snapshot of one service's generated-file sources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedGeneratedFileSet {
    pub(super) sources: BTreeMap<String, PreparedGeneratedSource>,
}

/// One complete generation of runtime files owned by a service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GeneratedFileSet {
    pub(super) generation_dir: PathBuf,
    pub(super) paths: BTreeMap<String, PathBuf>,
    pub(super) source_fingerprints: BTreeMap<String, SourceFingerprint>,
    pub(super) projections: Vec<ProjectionOwnership>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StartupGeneratedFileCleanup {
    pub(crate) instance_id: Option<ProjectInstanceId>,
    pub(crate) service_resource_ids: BTreeSet<OsString>,
    pub(crate) generated_files: GeneratedFileSet,
}

pub(super) struct LoadedProjectionManifest {
    pub(super) service_resource_id: OsString,
    pub(super) generation_dir: PathBuf,
    pub(super) manifest: ProjectionManifest,
}

#[derive(Debug)]
pub(super) struct RetainedProjectionError(pub(super) String);

impl std::fmt::Display for RetainedProjectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RetainedProjectionError {}

#[derive(Debug)]
pub(super) struct StaleProjectionParentError(pub(super) String);

impl std::fmt::Display for StaleProjectionParentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for StaleProjectionParentError {}

#[derive(Debug)]
pub(super) struct RetainedGeneratedFileSetError {
    pub(super) source: anyhow::Error,
    pub(super) generated_files: GeneratedFileSet,
}

impl std::fmt::Display for RetainedGeneratedFileSetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.source, formatter)
    }
}

impl std::error::Error for RetainedGeneratedFileSetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub(super) fn retained_projection_error(message: impl Into<String>) -> anyhow::Error {
    RetainedProjectionError(message.into()).into()
}

pub(super) fn ensure_retained_projection(
    condition: bool,
    message: impl FnOnce() -> String,
) -> anyhow::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(retained_projection_error(message()))
    }
}

pub(super) fn retain_inaccessible_projection(
    error: anyhow::Error,
    message: impl FnOnce() -> String,
) -> anyhow::Error {
    let permission_denied = error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
    });
    if permission_denied {
        retained_projection_error(format!("{}: {error}", message()))
    } else {
        error
    }
}

pub(super) fn error_retains_projection(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<RetainedProjectionError>().is_some())
}

pub(super) fn error_proves_stale_projection_parent(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<StaleProjectionParentError>().is_some())
}

pub(super) fn io_error_proves_stale_projection_parent(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
        || error.kind() == std::io::ErrorKind::NotADirectory
        || error.raw_os_error() == Some(libc::ELOOP)
}

pub(super) fn stale_projection_parent_error(message: impl Into<String>) -> anyhow::Error {
    StaleProjectionParentError(message.into()).into()
}

pub(crate) fn retained_generated_file_set(error: &anyhow::Error) -> Option<GeneratedFileSet> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<RetainedGeneratedFileSetError>()
            .map(|retained| retained.generated_files.clone())
    })
}
