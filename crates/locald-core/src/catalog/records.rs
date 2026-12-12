use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{
    ProjectId, ProjectInstanceId, RepositoryId, ResolvedProjectIdentity, WorktreeId,
};

/// Coarse filesystem presence, distinct from service availability.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CatalogPresence {
    Active,
    Missing,
}

/// How a logical project received its identity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectOrigin {
    Git {
        repository_id: RepositoryId,
        repository_relative_root: PathBuf,
    },
    NonGit,
}

/// How a physical project instance received its identity.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectInstanceOrigin {
    Git { worktree_id: WorktreeId },
    NonGit,
}

/// Durable metadata for one physical Git clone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepositoryRecord {
    pub id: RepositoryId,
    pub current_git_dir: Option<PathBuf>,
    pub last_known_git_dir: PathBuf,
    pub display_name: Option<String>,
    pub presence: CatalogPresence,
}

/// Durable metadata for one physical Git worktree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorktreeRecord {
    pub id: WorktreeId,
    pub repository_id: RepositoryId,
    pub current_path: Option<PathBuf>,
    pub last_known_path: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub display_name: Option<String>,
    pub presence: CatalogPresence,
}

/// Durable metadata for one logical locald project.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectRecord {
    pub id: ProjectId,
    pub origin: ProjectOrigin,
    pub display_name: Option<String>,
}

/// Durable metadata for a logical project in one physical workspace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectInstanceRecord {
    pub id: ProjectInstanceId,
    pub project_id: ProjectId,
    pub origin: ProjectInstanceOrigin,
    pub current_path: Option<PathBuf>,
    pub last_known_path: PathBuf,
    pub presence: CatalogPresence,
    pub display_name: Option<String>,
    pub pinned: bool,
    pub last_seen: SystemTime,
    #[serde(default)]
    pub domain_slug: Option<String>,
    #[serde(default)]
    pub domain_claims: BTreeSet<String>,
    /// The last complete project configuration admitted for this instance.
    ///
    /// Zero means that no configuration generation has been admitted yet.
    pub configuration_revision: u64,
}

/// Legacy stores that supplied a path before it could be assigned an identity.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum LegacyLocatorSource {
    Registry,
    Attachment,
    ManualStop,
    RuntimeState,
}

/// Preserved evidence for a legacy path whose identity cannot currently be read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UnresolvedLegacyProject {
    pub path: PathBuf,
    pub display_name: Option<String>,
    pub pinned: bool,
    pub last_seen: Option<SystemTime>,
    pub sources: BTreeSet<LegacyLocatorSource>,
}

/// Path-oriented compatibility projection used by the existing IPC surface.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ProjectEntry {
    pub path: PathBuf,
    pub name: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default = "SystemTime::now")]
    pub last_seen: SystemTime,
}

/// A discovered project before it is reconciled with persistent catalog state.
#[derive(Debug, Clone)]
pub enum ProjectDiscovery {
    Git {
        resolved: Box<ResolvedProjectIdentity>,
        branch: Option<String>,
        head: Option<String>,
    },
    NonGit {
        project_root: PathBuf,
    },
}

impl ProjectDiscovery {
    /// Return the canonical project root associated with this discovery.
    #[must_use]
    pub fn project_root(&self) -> &Path {
        match self {
            Self::Git { resolved, .. } => &resolved.project_root,
            Self::NonGit { project_root } => project_root,
        }
    }

    /// Return the stable physical instance identity when Git supplies it.
    #[must_use]
    pub fn git_project_instance_id(&self) -> Option<ProjectInstanceId> {
        match self {
            Self::Git { resolved, .. } => Some(resolved.identity.project_instance_id),
            Self::NonGit { .. } => None,
        }
    }

    /// Whether this project lives in a linked Git worktree rather than the
    /// repository's primary checkout.
    #[must_use]
    pub fn is_linked_worktree(&self) -> bool {
        matches!(
            self,
            Self::Git { resolved, .. } if resolved.common_git_dir != resolved.worktree_git_dir
        )
    }
}
