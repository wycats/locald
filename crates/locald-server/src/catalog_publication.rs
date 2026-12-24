//! Durable catalog, domain, and hosts publication transactions.
//!
//! The process manager owns serialization and side effects. This module owns
//! only the exact before/after images and the durable phase that startup must
//! resume before any daemon listener becomes observable.

#![allow(clippy::redundant_pub_crate)]

use locald_core::ProjectCatalog;
use locald_core::catalog::CATALOG_VERSION;
use locald_core::storage::atomic::{self, AtomicWriteError};
use locald_hosts::HostSet;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::fs;
use uuid::Uuid;

pub(crate) const CATALOG_PUBLICATION_VERSION: u32 = 1;
const JOURNAL_FILE: &str = "catalog-publication.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CatalogPublicationPhase {
    Prepared,
    HostsApplied,
    StateCommitted,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogPublicationTransaction {
    version: u32,
    // The loader injects this from equal raw embedded image versions for
    // predecessor-authored version-1 journals that predate the field.
    catalog_source_version: u32,
    #[serde(default)]
    schema_migration: bool,
    target_generation: Uuid,
    phase: CatalogPublicationPhase,
    catalog_path: PathBuf,
    catalog_base: ProjectCatalog,
    catalog_target: ProjectCatalog,
    previous_hosts: Vec<String>,
    candidate_hosts: Vec<String>,
}

impl CatalogPublicationTransaction {
    pub(crate) fn new(
        catalog_base: ProjectCatalog,
        catalog_target: ProjectCatalog,
        previous_hosts: &HostSet,
        candidate_hosts: &HostSet,
    ) -> Result<Self, CatalogPublicationError> {
        if catalog_base.storage_path() != catalog_target.storage_path() {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: format!(
                    "catalog base path `{}` does not match target path `{}`",
                    catalog_base.storage_path().display(),
                    catalog_target.storage_path().display()
                ),
            });
        }
        let transaction = Self {
            version: CATALOG_PUBLICATION_VERSION,
            catalog_source_version: CATALOG_VERSION,
            schema_migration: false,
            target_generation: Uuid::new_v4(),
            phase: CatalogPublicationPhase::Prepared,
            catalog_path: catalog_base.storage_path().to_path_buf(),
            catalog_base,
            catalog_target,
            previous_hosts: previous_hosts.as_strings(),
            candidate_hosts: candidate_hosts.as_strings(),
        };
        transaction.validate()?;
        Ok(transaction)
    }

    #[must_use]
    pub(crate) const fn target_generation(&self) -> Uuid {
        self.target_generation
    }

    #[must_use]
    pub(crate) const fn phase(&self) -> CatalogPublicationPhase {
        self.phase
    }

    #[must_use]
    pub(crate) const fn catalog_base(&self) -> &ProjectCatalog {
        &self.catalog_base
    }

    #[must_use]
    pub(crate) const fn catalog_target(&self) -> &ProjectCatalog {
        &self.catalog_target
    }

    #[must_use]
    pub(crate) fn catalog_path(&self) -> &Path {
        &self.catalog_path
    }

    pub(crate) fn previous_hosts(&self) -> Result<HostSet, CatalogPublicationError> {
        canonical_host_set(&self.previous_hosts, "previous")
    }

    pub(crate) fn candidate_hosts(&self) -> Result<HostSet, CatalogPublicationError> {
        canonical_host_set(&self.candidate_hosts, "candidate")
    }

    pub(crate) fn catalog_for_missing_storage(
        &self,
    ) -> Result<ProjectCatalog, CatalogPublicationError> {
        match self.phase {
            CatalogPublicationPhase::Prepared
            | CatalogPublicationPhase::HostsApplied
            | CatalogPublicationPhase::Aborted => Ok(self.catalog_base.clone()),
            CatalogPublicationPhase::StateCommitted => Err(CatalogPublicationError::InvalidPlan {
                reason: format!(
                    "catalog publication generation {} is state_committed, but `{}` is missing",
                    self.target_generation,
                    self.catalog_path.display()
                ),
            }),
        }
    }

    pub(crate) fn normalize_catalog_storage_path(&mut self, catalog_path: &Path) {
        self.catalog_path = catalog_path.to_path_buf();
        self.catalog_base
            .set_storage_path(catalog_path.to_path_buf());
        self.catalog_target
            .set_storage_path(catalog_path.to_path_buf());
    }

    fn normalize_platform_domains_for_upgrade(&mut self) -> Result<(), CatalogPublicationError> {
        // Verify recorded host sets were canonical before stripping retired
        // platform aliases so corrupted journals still fail closed.
        let _ = canonical_host_set(&self.previous_hosts, "previous")?;
        let _ = canonical_host_set(&self.candidate_hosts, "candidate")?;
        let removed_base = self.catalog_base.normalize_platform_domains();
        let removed_target = self.catalog_target.normalize_platform_domains();
        #[cfg(not(target_os = "macos"))]
        {
            for retired in &removed_base {
                let Some(position) = self
                    .previous_hosts
                    .iter()
                    .position(|host| host == retired.as_str())
                else {
                    return Err(CatalogPublicationError::InvalidPlan {
                        reason:
                            "previous host set does not match the base catalog domain projection"
                                .to_owned(),
                    });
                };
                self.previous_hosts.remove(position);
            }
            for retired in &removed_target {
                let Some(position) = self
                    .candidate_hosts
                    .iter()
                    .position(|host| host == retired.as_str())
                else {
                    return Err(CatalogPublicationError::InvalidPlan {
                        reason:
                            "candidate host set does not match the target catalog domain projection"
                                .to_owned(),
                    });
                };
                self.candidate_hosts.remove(position);
            }
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (&removed_base, &removed_target);
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), CatalogPublicationError> {
        if self.version != CATALOG_PUBLICATION_VERSION {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: format!(
                    "transaction version {} does not match {}",
                    self.version, CATALOG_PUBLICATION_VERSION
                ),
            });
        }
        if self.catalog_source_version != CATALOG_VERSION {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: format!(
                    "catalog source version {} cannot be replayed by schema version {CATALOG_VERSION}",
                    self.catalog_source_version
                ),
            });
        }
        if self.schema_migration {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: "legacy catalog schema migration journals are no longer supported"
                    .to_owned(),
            });
        }
        if self.target_generation.is_nil() {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: "target generation must not be nil".to_owned(),
            });
        }
        if self.catalog_base.storage_path() != self.catalog_path
            || self.catalog_target.storage_path() != self.catalog_path
        {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: "embedded catalog storage paths do not match the publication path"
                    .to_owned(),
            });
        }
        self.catalog_base
            .validate()
            .map_err(|error| CatalogPublicationError::InvalidPlan {
                reason: format!("invalid base catalog: {error}"),
            })?;
        self.catalog_target
            .validate()
            .map_err(|error| CatalogPublicationError::InvalidPlan {
                reason: format!("invalid target catalog: {error}"),
            })?;
        let previous_hosts = canonical_host_set(&self.previous_hosts, "previous")?;
        let candidate_hosts = canonical_host_set(&self.candidate_hosts, "candidate")?;
        if previous_hosts != host_set_for_catalog(&self.catalog_base)? {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: "previous host set does not match the base catalog domain projection"
                    .to_owned(),
            });
        }
        if candidate_hosts != host_set_for_catalog(&self.catalog_target)? {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: "candidate host set does not match the target catalog domain projection"
                    .to_owned(),
            });
        }
        Ok(())
    }

    fn advanced_to(&self, phase: CatalogPublicationPhase) -> Result<Self, CatalogPublicationError> {
        let allowed = valid_phase_transition(self.phase, phase);
        if !allowed {
            return Err(CatalogPublicationError::InvalidPhaseTransition {
                from: self.phase,
                to: phase,
            });
        }
        let mut advanced = self.clone();
        advanced.phase = phase;
        advanced.validate()?;
        Ok(advanced)
    }
}

const fn valid_phase_transition(
    from: CatalogPublicationPhase,
    to: CatalogPublicationPhase,
) -> bool {
    matches!(
        (from, to),
        (
            CatalogPublicationPhase::Prepared,
            CatalogPublicationPhase::HostsApplied | CatalogPublicationPhase::Aborted
        ) | (
            CatalogPublicationPhase::HostsApplied,
            CatalogPublicationPhase::StateCommitted | CatalogPublicationPhase::Aborted
        )
    )
}

pub(crate) fn host_set_for_catalog(
    catalog: &ProjectCatalog,
) -> Result<HostSet, CatalogPublicationError> {
    let domains = catalog
        .domain_index()
        .platform_hosts_domain_names()
        .into_iter()
        .map(|domain| domain.to_string());

    HostSet::try_from_strings(domains).map_err(|error| CatalogPublicationError::InvalidPlan {
        reason: format!("catalog domain projection produced an invalid host set: {error}"),
    })
}

fn canonical_host_set(
    domains: &[String],
    image: &'static str,
) -> Result<HostSet, CatalogPublicationError> {
    let host_set = HostSet::try_from_strings(domains).map_err(|error| {
        CatalogPublicationError::InvalidPlan {
            reason: format!("invalid {image} host set: {error}"),
        }
    })?;
    if host_set.as_strings() != domains {
        return Err(CatalogPublicationError::InvalidPlan {
            reason: format!("{image} host set is not canonical, sorted, and unique"),
        });
    }
    Ok(host_set)
}

#[derive(Debug, Error)]
pub(crate) enum CatalogPublicationError {
    #[error("failed to {operation} `{path}`: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "catalog publication journal `{path}` uses unsupported version {found}; expected {expected}"
    )]
    UnsupportedVersion {
        path: PathBuf,
        found: u64,
        expected: u32,
    },
    #[error("invalid catalog publication journal `{path}`: {reason}")]
    InvalidData { path: PathBuf, reason: String },
    #[error("invalid catalog publication plan: {reason}")]
    InvalidPlan { reason: String },
    #[error("catalog publication journal `{path}` already contains generation {existing}")]
    ActiveTransaction { path: PathBuf, existing: Uuid },
    #[error("catalog publication journal `{path}` does not exist")]
    MissingTransaction { path: PathBuf },
    #[error(
        "catalog publication journal owns generation {actual}, not requested generation {requested}"
    )]
    TransactionMismatch { requested: Uuid, actual: Uuid },
    #[error(
        "catalog publication generation {generation} is at phase {actual:?}, not expected phase {expected:?}"
    )]
    PhaseMismatch {
        generation: Uuid,
        expected: CatalogPublicationPhase,
        actual: CatalogPublicationPhase,
    },
    #[error("invalid catalog publication phase transition from {from:?} to {to:?}")]
    InvalidPhaseTransition {
        from: CatalogPublicationPhase,
        to: CatalogPublicationPhase,
    },
    #[error("catalog publication generation {generation} cannot be cleared at phase {phase:?}")]
    IncompleteTransaction {
        generation: Uuid,
        phase: CatalogPublicationPhase,
    },
    #[error("{operation} published `{path}`, but its parent-directory sync failed: {reason}")]
    PublishedNotDurable {
        operation: &'static str,
        path: PathBuf,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct CatalogPublicationJournal {
    journal_path: PathBuf,
}

impl CatalogPublicationJournal {
    pub(crate) fn for_catalog_path(catalog_path: &Path) -> Result<Self, CatalogPublicationError> {
        let parent = catalog_path
            .parent()
            .ok_or_else(|| CatalogPublicationError::InvalidPlan {
                reason: format!(
                    "catalog path `{}` has no parent directory",
                    catalog_path.display()
                ),
            })?;
        Ok(Self {
            journal_path: parent.join(JOURNAL_FILE),
        })
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) fn journal_path(&self) -> &Path {
        &self.journal_path
    }

    pub(crate) async fn load(
        &self,
        catalog_path: &Path,
    ) -> Result<Option<CatalogPublicationTransaction>, CatalogPublicationError> {
        let content = match read_optional_bytes(&self.journal_path).await? {
            Some(content) => content,
            None => return Ok(None),
        };
        let mut value: serde_json::Value = serde_json::from_slice(&content).map_err(|source| {
            CatalogPublicationError::InvalidData {
                path: self.journal_path.clone(),
                reason: source.to_string(),
            }
        })?;
        let found = value
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| CatalogPublicationError::InvalidData {
                path: self.journal_path.clone(),
                reason: "missing unsigned integer `version`".to_owned(),
            })?;
        if found != u64::from(CATALOG_PUBLICATION_VERSION) {
            return Err(CatalogPublicationError::UnsupportedVersion {
                path: self.journal_path.clone(),
                found,
                expected: CATALOG_PUBLICATION_VERSION,
            });
        }
        normalize_embedded_catalog_source_version(&mut value).map_err(|reason| {
            CatalogPublicationError::InvalidData {
                path: self.journal_path.clone(),
                reason,
            }
        })?;
        let mut transaction: CatalogPublicationTransaction = serde_json::from_value(value)
            .map_err(|source| CatalogPublicationError::InvalidData {
                path: self.journal_path.clone(),
                reason: source.to_string(),
            })?;
        if transaction.catalog_path != catalog_path {
            return Err(CatalogPublicationError::InvalidData {
                path: self.journal_path.clone(),
                reason: format!(
                    "journal catalog path `{}` does not match live path `{}`",
                    transaction.catalog_path.display(),
                    catalog_path.display()
                ),
            });
        }
        transaction.normalize_catalog_storage_path(catalog_path);
        transaction
            .normalize_platform_domains_for_upgrade()
            .map_err(|error| CatalogPublicationError::InvalidData {
                path: self.journal_path.clone(),
                reason: error.to_string(),
            })?;
        transaction
            .validate()
            .map_err(|error| CatalogPublicationError::InvalidData {
                path: self.journal_path.clone(),
                reason: error.to_string(),
            })?;
        Ok(Some(transaction))
    }

    pub(crate) async fn create(
        &self,
        transaction: &CatalogPublicationTransaction,
    ) -> Result<(), CatalogPublicationError> {
        transaction.validate()?;
        if transaction.phase() != CatalogPublicationPhase::Prepared {
            return Err(CatalogPublicationError::InvalidPlan {
                reason: "a new catalog publication must be in the prepared phase".to_owned(),
            });
        }
        if let Some(current) = self.load(&transaction.catalog_path).await? {
            if current == *transaction {
                write_transaction(
                    &self.journal_path,
                    &current,
                    "confirm prepared catalog publication journal",
                )
                .await?;
                return Ok(());
            }
            return Err(CatalogPublicationError::ActiveTransaction {
                path: self.journal_path.clone(),
                existing: current.target_generation(),
            });
        }
        write_transaction(
            &self.journal_path,
            transaction,
            "create catalog publication journal",
        )
        .await
    }

    pub(crate) async fn advance(
        &self,
        generation: Uuid,
        expected: CatalogPublicationPhase,
        next: CatalogPublicationPhase,
        catalog_path: &Path,
    ) -> Result<(), CatalogPublicationError> {
        if !valid_phase_transition(expected, next) {
            return Err(CatalogPublicationError::InvalidPhaseTransition {
                from: expected,
                to: next,
            });
        }
        let current = self.load(catalog_path).await?.ok_or_else(|| {
            CatalogPublicationError::MissingTransaction {
                path: self.journal_path.clone(),
            }
        })?;
        if current.target_generation() != generation {
            return Err(CatalogPublicationError::TransactionMismatch {
                requested: generation,
                actual: current.target_generation(),
            });
        }
        if current.phase() == next {
            write_transaction(
                &self.journal_path,
                &current,
                "confirm advanced catalog publication journal",
            )
            .await?;
            return Ok(());
        }
        if current.phase() != expected {
            return Err(CatalogPublicationError::PhaseMismatch {
                generation,
                expected,
                actual: current.phase(),
            });
        }
        let advanced = current.advanced_to(next)?;
        write_transaction(
            &self.journal_path,
            &advanced,
            "advance catalog publication journal",
        )
        .await
    }

    pub(crate) async fn clear(
        &self,
        generation: Uuid,
        catalog_path: &Path,
    ) -> Result<(), CatalogPublicationError> {
        let Some(current) = self.load(catalog_path).await? else {
            atomic::ensure_parent_durably(&self.journal_path)
                .await
                .map_err(|error| map_atomic_error(error, "clear catalog publication journal"))?;
            sync_parent(
                &self.journal_path,
                "confirm cleared catalog publication journal",
            )
            .await?;
            return Ok(());
        };
        if current.target_generation() != generation {
            return Err(CatalogPublicationError::TransactionMismatch {
                requested: generation,
                actual: current.target_generation(),
            });
        }
        if !matches!(
            current.phase(),
            CatalogPublicationPhase::StateCommitted | CatalogPublicationPhase::Aborted
        ) {
            return Err(CatalogPublicationError::IncompleteTransaction {
                generation,
                phase: current.phase(),
            });
        }
        fs::remove_file(&self.journal_path)
            .await
            .map_err(|source| CatalogPublicationError::Io {
                operation: "clear catalog publication journal",
                path: self.journal_path.clone(),
                source,
            })?;
        sync_parent(&self.journal_path, "clear catalog publication journal").await
    }
}

fn map_atomic_error(error: AtomicWriteError, operation: &'static str) -> CatalogPublicationError {
    match error {
        AtomicWriteError::InvalidPath { path, reason } => {
            CatalogPublicationError::InvalidData { path, reason }
        }
        AtomicWriteError::Io {
            operation: io_op,
            path,
            source,
        } => CatalogPublicationError::Io {
            operation: io_op,
            path,
            source,
        },
        AtomicWriteError::PublishedNotDurable { path, reason } => {
            CatalogPublicationError::PublishedNotDurable {
                operation,
                path,
                reason,
            }
        }
    }
}

async fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>, CatalogPublicationError> {
    atomic::read_optional_bytes(path, "read catalog publication journal")
        .await
        .map_err(|error| map_atomic_error(error, "read catalog publication journal"))
}

fn normalize_embedded_catalog_source_version(value: &mut serde_json::Value) -> Result<(), String> {
    let base_version = value
        .get("catalog_base")
        .and_then(|image| image.get("version"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "embedded catalog base is missing unsigned integer `version`".to_owned())?;
    let target_version = value
        .get("catalog_target")
        .and_then(|image| image.get("version"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            "embedded catalog target is missing unsigned integer `version`".to_owned()
        })?;
    let expected = u64::from(CATALOG_VERSION);
    if base_version != expected || target_version != expected {
        return Err(format!(
            "embedded catalog schema versions ({base_version}, {target_version}) do not match current schema version {CATALOG_VERSION}"
        ));
    }
    let source_version = match value.get("catalog_source_version") {
        Some(source) => source
            .as_u64()
            .ok_or_else(|| "`catalog_source_version` must be an unsigned integer".to_owned())?,
        None => {
            value
                .as_object_mut()
                .expect("catalog publication journal must be an object")
                .insert(
                    "catalog_source_version".to_owned(),
                    serde_json::Value::from(expected),
                );
            expected
        }
    };
    if source_version != expected {
        return Err(format!(
            "catalog source version {source_version} cannot be replayed by schema version {CATALOG_VERSION}"
        ));
    }
    Ok(())
}

async fn write_transaction(
    path: &Path,
    transaction: &CatalogPublicationTransaction,
    operation: &'static str,
) -> Result<(), CatalogPublicationError> {
    let mut content = serde_json::to_vec_pretty(transaction).map_err(|source| {
        CatalogPublicationError::InvalidData {
            path: path.to_path_buf(),
            reason: source.to_string(),
        }
    })?;
    content.push(b'\n');
    write_atomic_bytes(path, &content, operation).await
}

async fn write_atomic_bytes(
    path: &Path,
    content: &[u8],
    operation: &'static str,
) -> Result<(), CatalogPublicationError> {
    atomic::replace_file(path, JOURNAL_FILE, content)
        .await
        .map_err(|error| map_atomic_error(error, operation))
}

async fn sync_parent(path: &Path, operation: &'static str) -> Result<(), CatalogPublicationError> {
    atomic::sync_parent(path)
        .await
        .map_err(|error| match error {
            AtomicWriteError::InvalidPath { path, reason } => {
                CatalogPublicationError::InvalidData { path, reason }
            }
            AtomicWriteError::Io { source, .. } => CatalogPublicationError::PublishedNotDurable {
                operation,
                path: path.to_path_buf(),
                reason: source.to_string(),
            },
            AtomicWriteError::PublishedNotDurable { path, reason } => {
                CatalogPublicationError::PublishedNotDurable {
                    operation,
                    path,
                    reason,
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::{
        CATALOG_PUBLICATION_VERSION, CatalogPublicationError, CatalogPublicationJournal,
        CatalogPublicationPhase, CatalogPublicationTransaction, host_set_for_catalog,
    };
    use locald_core::ProjectCatalog;
    use locald_core::catalog::CATALOG_VERSION;
    use locald_hosts::HostSet;
    use serde_json::Value;
    use tempfile::TempDir;
    use uuid::Uuid;

    fn fixture() -> (
        TempDir,
        CatalogPublicationJournal,
        CatalogPublicationTransaction,
    ) {
        let temporary = tempfile::tempdir().expect("create temporary publication directory");
        let catalog_path = temporary.path().join("catalog.json");
        let catalog = ProjectCatalog::with_path(catalog_path.clone());
        let catalog_hosts =
            host_set_for_catalog(&catalog).expect("derive platform-specific catalog host set");
        let journal = CatalogPublicationJournal::for_catalog_path(&catalog_path)
            .expect("locate catalog publication journal");
        let transaction = CatalogPublicationTransaction::new(
            catalog.clone(),
            catalog,
            &catalog_hosts,
            &catalog_hosts,
        )
        .expect("build publication transaction");
        (temporary, journal, transaction)
    }

    #[tokio::test]
    async fn journal_round_trip_advances_and_clears() {
        let (_temporary, journal, transaction) = fixture();
        let generation = transaction.target_generation();
        let catalog_path = transaction.catalog_path().to_path_buf();

        journal.create(&transaction).await.expect("create journal");
        journal
            .create(&transaction)
            .await
            .expect("confirm prepared journal durably");
        let prepared = journal
            .load(&catalog_path)
            .await
            .expect("load journal")
            .expect("journal exists");
        assert_eq!(prepared, transaction);

        journal
            .advance(
                generation,
                CatalogPublicationPhase::Prepared,
                CatalogPublicationPhase::HostsApplied,
                &catalog_path,
            )
            .await
            .expect("advance hosts phase");
        journal
            .advance(
                generation,
                CatalogPublicationPhase::Prepared,
                CatalogPublicationPhase::HostsApplied,
                &catalog_path,
            )
            .await
            .expect("confirm hosts phase durably");
        journal
            .advance(
                generation,
                CatalogPublicationPhase::HostsApplied,
                CatalogPublicationPhase::StateCommitted,
                &catalog_path,
            )
            .await
            .expect("advance state phase");
        journal
            .clear(generation, &catalog_path)
            .await
            .expect("clear journal");
        journal
            .clear(generation, &catalog_path)
            .await
            .expect("confirm cleared journal durably");
        assert!(
            journal
                .load(&catalog_path)
                .await
                .expect("reload cleared journal")
                .is_none()
        );
    }

    #[tokio::test]
    async fn aborted_journal_is_the_only_other_clearable_terminal_phase() {
        let (_temporary, journal, transaction) = fixture();
        let generation = transaction.target_generation();
        let catalog_path = transaction.catalog_path().to_path_buf();
        journal.create(&transaction).await.expect("create journal");
        journal
            .advance(
                generation,
                CatalogPublicationPhase::Prepared,
                CatalogPublicationPhase::Aborted,
                &catalog_path,
            )
            .await
            .expect("record abort");
        journal
            .clear(generation, &catalog_path)
            .await
            .expect("clear abort");

        let (_temporary, journal, transaction) = fixture();
        let generation = transaction.target_generation();
        let catalog_path = transaction.catalog_path().to_path_buf();
        journal.create(&transaction).await.expect("create journal");
        journal
            .advance(
                generation,
                CatalogPublicationPhase::Prepared,
                CatalogPublicationPhase::HostsApplied,
                &catalog_path,
            )
            .await
            .expect("record applied hosts");
        journal
            .advance(
                generation,
                CatalogPublicationPhase::HostsApplied,
                CatalogPublicationPhase::Aborted,
                &catalog_path,
            )
            .await
            .expect("abort before catalog commit");
        journal
            .clear(generation, &catalog_path)
            .await
            .expect("clear hosts-applied abort");
    }

    #[tokio::test]
    async fn competing_generation_and_invalid_transition_are_rejected() {
        let (_temporary, journal, transaction) = fixture();
        let catalog_path = transaction.catalog_path().to_path_buf();
        journal.create(&transaction).await.expect("create journal");
        let error = journal
            .advance(
                Uuid::new_v4(),
                CatalogPublicationPhase::Prepared,
                CatalogPublicationPhase::HostsApplied,
                &catalog_path,
            )
            .await
            .expect_err("reject another generation");
        assert!(matches!(
            error,
            CatalogPublicationError::TransactionMismatch { .. }
        ));
        let error = journal
            .advance(
                transaction.target_generation(),
                CatalogPublicationPhase::Prepared,
                CatalogPublicationPhase::StateCommitted,
                &catalog_path,
            )
            .await
            .expect_err("reject skipped phase");
        assert!(matches!(
            error,
            CatalogPublicationError::InvalidPhaseTransition { .. }
        ));
    }

    #[test]
    fn transaction_rejects_host_sets_that_do_not_match_catalog_images() {
        let temporary = tempfile::tempdir().expect("create temporary publication directory");
        let catalog = ProjectCatalog::with_path(temporary.path().join("catalog.json"));
        let catalog_hosts =
            host_set_for_catalog(&catalog).expect("derive platform-specific catalog host set");
        let unrelated_hosts =
            HostSet::try_from_strings(["custom.example"]).expect("construct unrelated host set");
        let error = CatalogPublicationTransaction::new(
            catalog.clone(),
            catalog,
            &catalog_hosts,
            &unrelated_hosts,
        )
        .expect_err("reject host/catalog mismatch");
        assert!(
            error
                .to_string()
                .contains("candidate host set does not match")
        );
    }

    #[tokio::test]
    async fn pre_upgrade_journal_images_backfill_platform_domains_and_strip_retired_docs_local() {
        let (_temporary, journal, transaction) = fixture();
        let catalog_path = transaction.catalog_path().to_path_buf();
        let mut value = serde_json::to_value(&transaction).expect("serialize transaction");
        for image_name in ["catalog_base", "catalog_target"] {
            let claims = value[image_name]["domain_index"]["claims"]
                .as_object_mut()
                .expect("claims object");
            claims.remove("docs.locald.localhost");
            claims.remove("dev.docs.locald.localhost");
            claims.insert(
                "docs.local".to_owned(),
                serde_json::json!({ "kind": "platform", "surface": "docs" }),
            );
            claims.insert(
                "dev.docs.local".to_owned(),
                serde_json::json!({ "kind": "platform", "surface": "docs_dev" }),
            );
        }
        #[cfg(not(target_os = "macos"))]
        for hosts_key in ["previous_hosts", "candidate_hosts"] {
            let mut hosts: Vec<String> =
                serde_json::from_value(value[hosts_key].clone()).expect("host set list");
            hosts.push("dev.docs.local".to_owned());
            hosts.push("docs.local".to_owned());
            hosts.sort();
            hosts.dedup();
            value[hosts_key] = serde_json::to_value(hosts).expect("encode host set list");
        }
        tokio::fs::write(
            journal.journal_path(),
            serde_json::to_vec_pretty(&value).expect("encode pre-upgrade journal"),
        )
        .await
        .expect("write pre-upgrade journal");

        let loaded = journal
            .load(&catalog_path)
            .await
            .expect("pre-upgrade publication journal should normalize cleanly")
            .expect("journal exists");
        assert!(
            loaded
                .catalog_base()
                .domain_index()
                .resolve("docs.locald.localhost")
                .is_some()
        );
        assert!(
            loaded
                .catalog_target()
                .domain_index()
                .resolve("docs.local")
                .is_none()
        );
        assert_eq!(loaded, transaction);
    }

    #[tokio::test]
    async fn current_catalog_images_without_agent_bindings_are_preserved_and_rejected() {
        let (_temporary, journal, transaction) = fixture();
        let catalog_path = transaction.catalog_path().to_path_buf();
        let mut value = serde_json::to_value(&transaction).expect("serialize transaction");
        let catalog_base = value["catalog_base"]
            .as_object_mut()
            .expect("catalog base object");
        catalog_base.remove("agent_bindings");
        let bytes = serde_json::to_vec_pretty(&value).expect("encode malformed transaction");
        tokio::fs::write(journal.journal_path(), &bytes)
            .await
            .expect("write malformed journal");

        let before = tokio::fs::read(journal.journal_path())
            .await
            .expect("read malformed journal before load");
        let error = journal
            .load(&catalog_path)
            .await
            .expect_err("reject missing required binding map");
        let after = tokio::fs::read(journal.journal_path())
            .await
            .expect("read malformed journal after load");
        assert_eq!(before, after);
        assert!(error.to_string().contains("agent_bindings"));
    }

    #[tokio::test]
    async fn predecessor_catalog_images_are_preserved_and_rejected() {
        let (_temporary, journal, transaction) = fixture();
        let catalog_path = transaction.catalog_path().to_path_buf();
        for version in 2..CATALOG_VERSION {
            let mut value = serde_json::to_value(&transaction).expect("serialize transaction");
            let object = value
                .as_object_mut()
                .expect("catalog publication journal object");
            object.remove("catalog_source_version");
            object.remove("schema_migration");
            for image_name in ["catalog_base", "catalog_target"] {
                let image = object[image_name]
                    .as_object_mut()
                    .unwrap_or_else(|| panic!("{image_name} must be an object"));
                image.insert("version".to_owned(), Value::from(version));
            }
            let bytes =
                serde_json::to_vec_pretty(&value).expect("encode unsupported predecessor journal");
            tokio::fs::write(journal.journal_path(), &bytes)
                .await
                .expect("write unsupported predecessor journal");

            let error = journal
                .load(&catalog_path)
                .await
                .expect_err("predecessor images must fail closed");
            let after = tokio::fs::read(journal.journal_path())
                .await
                .expect("read preserved unsupported journal");
            assert_eq!(after, bytes);
            assert!(error.to_string().contains(&version.to_string()));
        }
    }

    #[tokio::test]
    async fn unsupported_version_and_wrong_live_path_fail_without_rewrite() {
        let (temporary, journal, transaction) = fixture();
        let catalog_path = transaction.catalog_path().to_path_buf();
        let mut value = serde_json::to_value(&transaction).expect("serialize transaction");
        value["version"] = Value::from(u64::from(CATALOG_PUBLICATION_VERSION) + 1);
        let bytes = serde_json::to_vec_pretty(&value).expect("encode future transaction");
        tokio::fs::write(journal.journal_path(), &bytes)
            .await
            .expect("write future journal");
        let error = journal
            .load(&catalog_path)
            .await
            .expect_err("reject future journal");
        assert!(matches!(
            error,
            CatalogPublicationError::UnsupportedVersion { .. }
        ));

        tokio::fs::write(
            journal.journal_path(),
            serde_json::to_vec_pretty(&transaction).expect("encode transaction"),
        )
        .await
        .expect("restore journal");
        let error = journal
            .load(&temporary.path().join("other-catalog.json"))
            .await
            .expect_err("reject wrong live catalog path");
        assert!(error.to_string().contains("does not match live path"));
    }

    #[test]
    fn nil_generation_and_state_committed_missing_catalog_are_invalid() {
        let (_temporary, _journal, mut transaction) = fixture();
        transaction.target_generation = Uuid::nil();
        assert!(transaction.validate().is_err());

        transaction.target_generation = Uuid::new_v4();
        transaction.phase = CatalogPublicationPhase::StateCommitted;
        let error = transaction
            .catalog_for_missing_storage()
            .expect_err("committed state requires durable catalog storage");
        assert!(error.to_string().contains("state_committed"));
    }
}
