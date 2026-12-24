//! Durable, identity-backed project catalog.
//!
//! `catalog.json` is the single durable store for repository, worktree, logical
//! project, project-instance, and domain-ownership records. Legacy `registry.json`,
//! `attachments.json`, and `state.json` files are treated as read-only import
//! evidence during initial catalog bootstrap.

mod legacy_import;
mod published;
mod reconcile;
mod records;
mod validate;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::ServiceName;
use crate::agent::AgentConversationKey;
use crate::domain::{DomainError, DomainIndex};
use crate::identity::{IdentityError, ProjectId, ProjectInstanceId, RepositoryId, WorktreeId};
use crate::storage::atomic::{self, AtomicWriteError};

use self::legacy_import::{collect_legacy_evidence, normalize_legacy_evidence};
use self::reconcile::{data_dir, unavailable_git_locator};

pub use self::published::{
    PublishedHttpHealthPolicy, PublishedServiceAdmission, PublishedServiceDeclaration,
    SemanticOrigin,
};
pub use self::records::{
    CatalogPresence, LegacyLocatorSource, ProjectDiscovery, ProjectEntry, ProjectInstanceOrigin,
    ProjectInstanceRecord, ProjectOrigin, ProjectRecord, RepositoryRecord, UnresolvedLegacyProject,
    WorktreeRecord,
};

/// The current identity, domain-ownership, and published-declaration schema.
pub const CATALOG_VERSION: u32 = 6;

/// Paths used to initialize a catalog and collect legacy locator evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogPaths {
    pub catalog: PathBuf,
    pub legacy_registry: PathBuf,
    pub legacy_attachments: PathBuf,
    pub legacy_runtime_state: PathBuf,
}

impl CatalogPaths {
    /// Build the standard file layout beneath a locald data directory.
    #[must_use]
    pub fn for_data_dir(data_dir: &Path) -> Self {
        Self {
            catalog: data_dir.join("catalog.json"),
            legacy_registry: data_dir.join("registry.json"),
            legacy_attachments: data_dir.join("attachments.json"),
            legacy_runtime_state: data_dir.join("state.json"),
        }
    }
}

/// A catalog load, validation, discovery, or persistence failure.
#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("failed to {operation} `{path}`: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("catalog `{path}` uses unsupported schema version {found}; expected {expected}")]
    UnsupportedVersion {
        path: PathBuf,
        found: u64,
        expected: u32,
    },

    #[error("invalid catalog or legacy state `{path}`: {reason}")]
    InvalidData { path: PathBuf, reason: String },

    #[error(transparent)]
    Identity(#[from] IdentityError),

    #[error(transparent)]
    Domain(#[from] DomainError),

    #[error("catalog {operation} task failed: {reason}")]
    TaskJoin {
        operation: &'static str,
        reason: String,
    },

    #[error(
        "{kind} identity `{identity}` is simultaneously live at `{existing}` and `{discovered}`; copied locald identity markers must be removed before either location can be managed"
    )]
    LiveIdentityConflict {
        kind: &'static str,
        identity: String,
        existing: PathBuf,
        discovered: PathBuf,
    },

    #[error("catalog invariant failed: {0}")]
    Invariant(String),

    #[error("catalog `{path}` was published and its parent-directory sync failed: {reason}")]
    PublishedNotDurable { path: PathBuf, reason: String },

    #[error("agent conversation is already bound to another project instance")]
    AgentBindingConflict,
}

/// Versioned durable identity catalog.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectCatalog {
    version: u32,
    pub repositories: BTreeMap<RepositoryId, RepositoryRecord>,
    pub worktrees: BTreeMap<WorktreeId, WorktreeRecord>,
    pub projects: BTreeMap<ProjectId, ProjectRecord>,
    pub instances: BTreeMap<ProjectInstanceId, ProjectInstanceRecord>,
    pub legacy_paths: BTreeMap<PathBuf, ProjectInstanceId>,
    pub unresolved_legacy: BTreeMap<PathBuf, UnresolvedLegacyProject>,
    pub domain_index: DomainIndex,
    agent_bindings: BTreeMap<AgentConversationKey, ProjectInstanceId>,
    /// Durable declarations grouped by instance and then by configured name.
    ///
    /// The nested representation preserves canonical JSON object keys without
    /// serializing a compound [`crate::ServiceKey`] as an opaque string.
    published_services:
        BTreeMap<ProjectInstanceId, BTreeMap<ServiceName, PublishedServiceDeclaration>>,
    /// Last admitted revision retained after an instance is explicitly
    /// forgotten, preventing deterministic Git identity reuse from creating
    /// the same declaration generation again.
    retired_configuration_revisions: BTreeMap<ProjectInstanceId, u64>,
    #[serde(skip, default = "ProjectCatalog::path")]
    storage_path: PathBuf,
}

impl Default for ProjectCatalog {
    fn default() -> Self {
        Self::empty_at(Self::path())
    }
}

impl ProjectCatalog {
    fn empty_at(storage_path: PathBuf) -> Self {
        Self {
            version: CATALOG_VERSION,
            repositories: BTreeMap::new(),
            worktrees: BTreeMap::new(),
            projects: BTreeMap::new(),
            instances: BTreeMap::new(),
            legacy_paths: BTreeMap::new(),
            unresolved_legacy: BTreeMap::new(),
            domain_index: DomainIndex::default(),
            agent_bindings: BTreeMap::new(),
            published_services: BTreeMap::new(),
            retired_configuration_revisions: BTreeMap::new(),
            storage_path,
        }
    }

    /// Create an empty catalog with an explicit persistence path.
    #[must_use]
    pub fn with_path(storage_path: PathBuf) -> Self {
        Self::empty_at(storage_path)
    }

    /// Get the standard identity catalog path.
    #[must_use]
    pub fn path() -> PathBuf {
        data_dir().join("catalog.json")
    }

    /// Return the persistence path owned by this in-memory catalog image.
    ///
    /// Lifecycle transaction journals intentionally omit this locator from
    /// their serialized catalog images. Recovery restores the live writer's
    /// path before comparing or publishing a prepared image.
    #[must_use]
    pub fn storage_path(&self) -> &Path {
        &self.storage_path
    }

    /// Rebind a deserialized catalog image to the live writer's persistence
    /// path before validation and publication.
    pub fn set_storage_path(&mut self, storage_path: PathBuf) {
        self.storage_path = storage_path;
    }

    /// Get the predecessor path-keyed registry path.
    #[must_use]
    pub fn legacy_registry_path() -> PathBuf {
        data_dir().join("registry.json")
    }

    /// Load the catalog, importing locator evidence if no catalog exists yet.
    ///
    /// Existing catalog state is authoritative. Supported v2 state is migrated
    /// atomically to v3; malformed or unsupported state is never replaced from
    /// legacy inputs.
    pub async fn load() -> Result<Self, CatalogError> {
        Self::load_from_paths(CatalogPaths::for_data_dir(&data_dir())).await
    }

    /// Load the exact durable catalog image before lifecycle-journal recovery.
    ///
    /// Existing state is intentionally not reconciled with the filesystem:
    /// doing so could publish a third image while a lifecycle transaction is
    /// waiting to replay its recorded base or target. Once recovery completes,
    /// the manager reconciles presence through the same journaled publication
    /// boundary as every other catalog mutation.
    pub async fn load_for_lifecycle_recovery(
        allow_legacy_bootstrap: bool,
    ) -> Result<Self, CatalogError> {
        Self::load_from_paths_for_lifecycle_recovery(
            CatalogPaths::for_data_dir(&data_dir()),
            allow_legacy_bootstrap,
        )
        .await
    }

    /// Explicit-path variant of [`Self::load_for_lifecycle_recovery`].
    pub async fn load_from_paths_for_lifecycle_recovery(
        paths: CatalogPaths,
        allow_legacy_bootstrap: bool,
    ) -> Result<Self, CatalogError> {
        if file_exists(&paths.catalog).await? {
            return Self::load_existing_for_lifecycle_recovery(&paths.catalog).await;
        }
        if allow_legacy_bootstrap {
            // Recovery needs the complete imported image in memory, but the
            // lifecycle migration journal owns its first durable publication
            // after the raw v1 inputs have been backed up.
            Self::build_legacy_candidate(paths).await
        } else {
            Err(CatalogError::InvalidData {
                path: paths.catalog,
                reason: "authoritative catalog is missing after lifecycle-v2 state was published"
                    .to_owned(),
            })
        }
    }

    /// Load from explicit catalog and legacy paths.
    pub async fn load_from_paths(paths: CatalogPaths) -> Result<Self, CatalogError> {
        if file_exists(&paths.catalog).await? {
            let mut catalog = Self::load_existing(&paths.catalog).await?;
            if catalog.reconcile_missing()? > 0 {
                catalog.save().await?;
            }
            return Ok(catalog);
        }

        let catalog_path = paths.catalog.clone();
        let candidate = Self::build_legacy_candidate(paths).await?;

        if publish_new_catalog(&candidate, &catalog_path).await? {
            Ok(candidate)
        } else {
            Self::load_existing(&catalog_path).await
        }
    }

    async fn build_legacy_candidate(paths: CatalogPaths) -> Result<Self, CatalogError> {
        let evidence = normalize_legacy_evidence(collect_legacy_evidence(&paths).await?)?;
        let mut candidate = Self::empty_at(paths.catalog);

        for (path, legacy) in evidence {
            match tokio::fs::canonicalize(&path).await {
                Ok(_) => match Self::discover(path.clone()).await {
                    Ok(discovery) => {
                        candidate.apply_discovery(
                            discovery,
                            legacy.display_name,
                            legacy.pinned,
                            legacy.last_seen.unwrap_or(UNIX_EPOCH),
                            Some(path),
                        )?;
                    }
                    Err(CatalogError::Io { .. }) => {
                        candidate.unresolved_legacy.insert(path, legacy);
                    }
                    Err(CatalogError::Identity(error)) if unavailable_git_locator(&error) => {
                        candidate.unresolved_legacy.insert(path, legacy);
                    }
                    Err(error) => return Err(error),
                },
                Err(_) => {
                    candidate.unresolved_legacy.insert(path, legacy);
                }
            }
        }

        candidate.validate()?;
        Ok(candidate)
    }

    async fn load_existing(path: &Path) -> Result<Self, CatalogError> {
        let content = tokio::fs::read(path)
            .await
            .map_err(|source| CatalogError::Io {
                operation: "read catalog",
                path: path.to_path_buf(),
                source,
            })?;
        Self::decode_for_lifecycle_recovery(&content, path)
    }

    async fn load_existing_for_lifecycle_recovery(path: &Path) -> Result<Self, CatalogError> {
        let content = tokio::fs::read(path)
            .await
            .map_err(|source| CatalogError::Io {
                operation: "read catalog for lifecycle recovery",
                path: path.to_path_buf(),
                source,
            })?;
        Self::decode_for_lifecycle_recovery(&content, path)
    }

    /// Decode one exact durable catalog image for journal recovery without
    /// publishing or reconciling it.
    fn decode_for_lifecycle_recovery(content: &[u8], path: &Path) -> Result<Self, CatalogError> {
        if content.iter().all(u8::is_ascii_whitespace) {
            return Err(CatalogError::InvalidData {
                path: path.to_path_buf(),
                reason: "existing catalog is empty".to_owned(),
            });
        }
        let value: Value =
            serde_json::from_slice(content).map_err(|source| CatalogError::InvalidData {
                path: path.to_path_buf(),
                reason: source.to_string(),
            })?;
        let version = value
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| CatalogError::InvalidData {
                path: path.to_path_buf(),
                reason: "missing unsigned `version`".to_owned(),
            })?;
        if version == u64::from(CATALOG_VERSION) {
            Self::deserialize_current(value, path)
        } else {
            Err(CatalogError::UnsupportedVersion {
                path: path.to_path_buf(),
                found: version,
                expected: CATALOG_VERSION,
            })
        }
    }

    /// Strip retired `.local` platform fallback claims and backfill newly added
    /// built-in platform fallbacks on a deserialized catalog image without
    /// altering user service claims. Returns the retired platform domain names
    /// that were removed.
    pub fn normalize_platform_domains(&mut self) -> Vec<crate::DomainName> {
        let removed = self.domain_index.strip_retired_platform_domains_returning();
        self.domain_index.ensure_platform_fallbacks();
        removed
    }

    fn deserialize_current(value: Value, path: &Path) -> Result<Self, CatalogError> {
        let mut catalog: Self =
            serde_json::from_value(value).map_err(|source| CatalogError::InvalidData {
                path: path.to_path_buf(),
                reason: source.to_string(),
            })?;
        catalog.storage_path = path.to_path_buf();
        let _ = catalog.normalize_platform_domains();
        catalog.validate()?;
        Ok(catalog)
    }

    /// Persist the catalog with file sync, atomic replacement, and directory sync.
    pub async fn save(&self) -> Result<(), CatalogError> {
        self.validate()?;
        replace_catalog(self, &self.storage_path).await
    }

    /// Publish a complete candidate and keep memory aligned with the atomic
    /// replacement commit point.
    pub async fn commit_candidate(&mut self, candidate: Self) -> Result<(), CatalogError> {
        self.commit_candidate_with_parent_sync(
            candidate,
            |path| async move { sync_parent(&path).await },
        )
        .await
    }

    async fn commit_candidate_with_parent_sync<Sync, SyncFuture>(
        &mut self,
        candidate: Self,
        parent_sync: Sync,
    ) -> Result<(), CatalogError>
    where
        Sync: FnOnce(PathBuf) -> SyncFuture,
        SyncFuture: std::future::Future<Output = Result<(), CatalogError>>,
    {
        candidate.validate()?;
        let result =
            replace_catalog_with_parent_sync(&candidate, &candidate.storage_path, parent_sync)
                .await;
        if result.is_ok() || matches!(&result, Err(CatalogError::PublishedNotDurable { .. })) {
            *self = candidate;
        }
        result
    }
}

fn map_atomic_error(error: AtomicWriteError) -> CatalogError {
    match error {
        AtomicWriteError::InvalidPath { path, reason } => {
            CatalogError::InvalidData { path, reason }
        }
        AtomicWriteError::Io {
            operation,
            path,
            source,
        } => CatalogError::Io {
            operation,
            path,
            source,
        },
        AtomicWriteError::PublishedNotDurable { path, reason } => {
            CatalogError::PublishedNotDurable { path, reason }
        }
    }
}

fn serialize_catalog(catalog: &ProjectCatalog, path: &Path) -> Result<Vec<u8>, CatalogError> {
    let mut content =
        serde_json::to_vec_pretty(catalog).map_err(|source| CatalogError::InvalidData {
            path: path.to_path_buf(),
            reason: source.to_string(),
        })?;
    content.push(b'\n');
    Ok(content)
}

async fn file_exists(path: &Path) -> Result<bool, CatalogError> {
    atomic::path_entry_exists(path)
        .await
        .map_err(|source| CatalogError::Io {
            operation: "inspect catalog path",
            path: path.to_path_buf(),
            source,
        })
}

async fn publish_new_catalog(catalog: &ProjectCatalog, path: &Path) -> Result<bool, CatalogError> {
    publish_new_catalog_with_parent_sync(
        catalog,
        path,
        |path| async move { sync_parent(&path).await },
    )
    .await
}

async fn publish_new_catalog_with_parent_sync<Sync, SyncFuture>(
    catalog: &ProjectCatalog,
    path: &Path,
    parent_sync: Sync,
) -> Result<bool, CatalogError>
where
    Sync: FnOnce(PathBuf) -> SyncFuture,
    SyncFuture: std::future::Future<Output = Result<(), CatalogError>>,
{
    let content = serialize_catalog(catalog, path)?;
    atomic::publish_new_file_with_parent_sync(path, "catalog.json", &content, parent_sync)
        .await
        .map_err(map_atomic_error)
}

async fn replace_catalog(catalog: &ProjectCatalog, path: &Path) -> Result<(), CatalogError> {
    replace_catalog_with_parent_sync(
        catalog,
        path,
        |path| async move { sync_parent(&path).await },
    )
    .await
}

async fn replace_catalog_with_parent_sync<Sync, SyncFuture>(
    catalog: &ProjectCatalog,
    path: &Path,
    parent_sync: Sync,
) -> Result<(), CatalogError>
where
    Sync: FnOnce(PathBuf) -> SyncFuture,
    SyncFuture: std::future::Future<Output = Result<(), CatalogError>>,
{
    let content = serialize_catalog(catalog, path)?;
    atomic::replace_file_with_parent_sync(path, "catalog.json", &content, parent_sync)
        .await
        .map_err(map_atomic_error)
}

async fn sync_parent(path: &Path) -> Result<(), CatalogError> {
    atomic::sync_parent(path).await.map_err(map_atomic_error)
}
