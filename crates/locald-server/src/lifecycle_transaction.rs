//! Durable, replayable lifecycle transactions.
//!
//! The manager owns lifecycle locking and recovery. This module only persists
//! exact before/after images and the phase that recovery must resume from.

#![allow(clippy::redundant_pub_crate)] // Explicitly mark the crate-internal journal surface.

use locald_core::catalog::CATALOG_VERSION;
use locald_core::storage::atomic::{self, AtomicWriteError};
use locald_core::{PreparedAvailabilityBatch, ProjectCatalog};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use thiserror::Error;
use tokio::fs;
use uuid::Uuid;

pub(crate) const LIFECYCLE_TRANSACTION_VERSION: u32 = 1;

const JOURNAL_FILE: &str = "lifecycle-transaction.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LifecycleTransactionKind {
    LifecycleMutation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LifecycleTransactionPhase {
    Prepared,
    CatalogPublished,
    AvailabilityPublished,
    Complete,
}

impl LifecycleTransactionPhase {
    #[must_use]
    pub(crate) const fn next(self) -> Option<Self> {
        match self {
            Self::Prepared => Some(Self::CatalogPublished),
            Self::CatalogPublished => Some(Self::AvailabilityPublished),
            Self::AvailabilityPublished => Some(Self::Complete),
            Self::Complete => None,
        }
    }

    #[must_use]
    pub(crate) const fn requires_catalog_target(self) -> bool {
        !matches!(self, Self::Prepared)
    }

    #[must_use]
    pub(crate) const fn requires_availability_targets(self) -> bool {
        matches!(self, Self::AvailabilityPublished | Self::Complete)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogTransactionImages {
    catalog_source_version: u32,
    storage_path: PathBuf,
    base: ProjectCatalog,
    target: ProjectCatalog,
}

impl CatalogTransactionImages {
    pub(crate) fn new(
        base: ProjectCatalog,
        target: ProjectCatalog,
    ) -> Result<Self, LifecycleJournalError> {
        if base.storage_path() != target.storage_path() {
            return Err(LifecycleJournalError::InvalidPlan {
                reason: format!(
                    "catalog base path `{}` does not match target path `{}`",
                    base.storage_path().display(),
                    target.storage_path().display()
                ),
            });
        }
        let storage_path = base.storage_path().to_path_buf();
        Ok(Self {
            catalog_source_version: CATALOG_VERSION,
            storage_path,
            base,
            target,
        })
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) fn storage_path(&self) -> &Path {
        &self.storage_path
    }

    #[must_use]
    pub(crate) const fn base(&self) -> &ProjectCatalog {
        &self.base
    }

    #[must_use]
    pub(crate) const fn target(&self) -> &ProjectCatalog {
        &self.target
    }

    pub(crate) fn normalize_storage_path(&mut self, storage_path: &Path) {
        self.storage_path = storage_path.to_path_buf();
        self.base.set_storage_path(storage_path.to_path_buf());
        self.target.set_storage_path(storage_path.to_path_buf());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LifecycleTransaction {
    version: u32,
    id: Uuid,
    effective_at: SystemTime,
    kind: LifecycleTransactionKind,
    phase: LifecycleTransactionPhase,
    catalog: Option<CatalogTransactionImages>,
    availability: Vec<PreparedAvailabilityBatch>,
}

impl LifecycleTransaction {
    pub(crate) fn new(
        kind: LifecycleTransactionKind,
        effective_at: SystemTime,
        catalog: Option<CatalogTransactionImages>,
        availability: Vec<PreparedAvailabilityBatch>,
    ) -> Result<Self, LifecycleJournalError> {
        let transaction = Self {
            version: LIFECYCLE_TRANSACTION_VERSION,
            id: Uuid::new_v4(),
            effective_at,
            kind,
            phase: LifecycleTransactionPhase::Prepared,
            catalog,
            availability,
        };
        transaction.validate()?;
        Ok(transaction)
    }

    #[must_use]
    pub(crate) const fn id(&self) -> Uuid {
        self.id
    }

    #[must_use]
    pub(crate) const fn effective_at(&self) -> SystemTime {
        self.effective_at
    }

    #[must_use]
    pub(crate) const fn phase(&self) -> LifecycleTransactionPhase {
        self.phase
    }

    #[must_use]
    pub(crate) const fn catalog(&self) -> Option<&CatalogTransactionImages> {
        self.catalog.as_ref()
    }

    #[must_use]
    pub(crate) fn availability(&self) -> &[PreparedAvailabilityBatch] {
        &self.availability
    }

    pub(crate) fn normalize_catalog_storage_path(&mut self, storage_path: &Path) {
        if let Some(catalog) = &mut self.catalog {
            catalog.normalize_storage_path(storage_path);
        }
    }

    fn normalize_deserialized_paths(&mut self) {
        if let Some(catalog) = &mut self.catalog {
            let storage_path = catalog.storage_path.clone();
            catalog.normalize_storage_path(&storage_path);
            let _ = catalog.base.normalize_platform_domains();
            let _ = catalog.target.normalize_platform_domains();
        }
    }

    fn validate(&self) -> Result<(), LifecycleJournalError> {
        if self.version != LIFECYCLE_TRANSACTION_VERSION {
            return Err(LifecycleJournalError::InvalidPlan {
                reason: format!("unexpected transaction version {}", self.version),
            });
        }
        if self.id.is_nil() {
            return Err(LifecycleJournalError::InvalidPlan {
                reason: "transaction ID must not be nil".to_owned(),
            });
        }
        if let Some(catalog) = &self.catalog {
            if catalog.catalog_source_version != CATALOG_VERSION {
                return Err(LifecycleJournalError::InvalidPlan {
                    reason: format!(
                        "catalog source version {} cannot be replayed by schema version {CATALOG_VERSION}",
                        catalog.catalog_source_version
                    ),
                });
            }
            if catalog.base.storage_path() != catalog.storage_path
                || catalog.target.storage_path() != catalog.storage_path
            {
                return Err(LifecycleJournalError::InvalidPlan {
                    reason: "catalog images are not aligned to their recorded storage path"
                        .to_owned(),
                });
            }
            catalog
                .base
                .validate()
                .map_err(|error| LifecycleJournalError::InvalidPlan {
                    reason: format!("invalid catalog base: {error}"),
                })?;
            catalog
                .target
                .validate()
                .map_err(|error| LifecycleJournalError::InvalidPlan {
                    reason: format!("invalid catalog target: {error}"),
                })?;
        }
        let mut availability_instances = BTreeSet::new();
        for batch in &self.availability {
            if !availability_instances.insert(batch.project_instance_id()) {
                return Err(LifecycleJournalError::InvalidPlan {
                    reason: format!(
                        "more than one availability batch targets {}",
                        batch.project_instance_id()
                    ),
                });
            }
            batch
                .validate()
                .map_err(|error| LifecycleJournalError::InvalidPlan {
                    reason: format!(
                        "invalid prepared availability batch for {}: {error}",
                        batch.project_instance_id()
                    ),
                })?;
            if batch.batch().effective_at() != self.effective_at {
                return Err(LifecycleJournalError::InvalidPlan {
                    reason: format!(
                        "availability batch for {} does not use the transaction effective time",
                        batch.project_instance_id()
                    ),
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalCreateDisposition {
    Created,
    AlreadyCreated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalAdvanceDisposition {
    Advanced,
    AlreadyAdvanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalClearDisposition {
    Cleared,
    AlreadyClear,
}

#[derive(Debug, Error)]
pub(crate) enum LifecycleJournalError {
    #[error("failed to {operation} `{path}`: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{entity} `{path}` uses unsupported version {found}; expected {expected}")]
    UnsupportedVersion {
        entity: &'static str,
        path: PathBuf,
        found: u64,
        expected: u32,
    },
    #[error("invalid {entity} `{path}`: {reason}")]
    InvalidData {
        entity: &'static str,
        path: PathBuf,
        reason: String,
    },
    #[error("invalid lifecycle transaction plan: {reason}")]
    InvalidPlan { reason: String },
    #[error("lifecycle journal `{path}` already contains transaction {existing}")]
    ActiveTransaction { path: PathBuf, existing: Uuid },
    #[error("lifecycle journal `{path}` does not exist")]
    MissingTransaction { path: PathBuf },
    #[error("lifecycle journal owns transaction {actual}, not requested transaction {requested}")]
    TransactionMismatch { requested: Uuid, actual: Uuid },
    #[error("transaction {transaction_id} is at phase {actual:?}, not expected phase {expected:?}")]
    PhaseMismatch {
        transaction_id: Uuid,
        expected: LifecycleTransactionPhase,
        actual: LifecycleTransactionPhase,
    },
    #[error("invalid lifecycle phase transition from {from:?} to {to:?}")]
    InvalidPhaseTransition {
        from: LifecycleTransactionPhase,
        to: LifecycleTransactionPhase,
    },
    #[error("transaction {transaction_id} cannot be cleared at phase {phase:?}")]
    IncompleteTransaction {
        transaction_id: Uuid,
        phase: LifecycleTransactionPhase,
    },
    #[error("{operation} published `{path}`, but its parent-directory sync failed: {reason}")]
    PublishedNotDurable {
        operation: &'static str,
        path: PathBuf,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct LifecycleJournal {
    journal_path: PathBuf,
}

#[derive(Debug)]
pub(crate) struct LifecycleRecoveryPreflight {
    transaction: Option<LifecycleTransaction>,
}

impl LifecycleRecoveryPreflight {
    #[must_use]
    pub(crate) const fn transaction(&self) -> Option<&LifecycleTransaction> {
        self.transaction.as_ref()
    }

    #[must_use]
    pub(crate) const fn has_v2_authority(&self) -> bool {
        match &self.transaction {
            Some(transaction) => transaction.phase().requires_catalog_target(),
            None => false,
        }
    }

    pub(crate) fn into_transaction(self) -> Option<LifecycleTransaction> {
        self.transaction
    }
}

impl LifecycleJournal {
    #[must_use]
    pub(crate) fn at(data_dir: &Path) -> Self {
        Self {
            journal_path: data_dir.join(JOURNAL_FILE),
        }
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) fn journal_path(&self) -> &Path {
        &self.journal_path
    }

    pub(crate) async fn load(&self) -> Result<Option<LifecycleTransaction>, LifecycleJournalError> {
        let value = read_versioned_value(
            &self.journal_path,
            LIFECYCLE_TRANSACTION_VERSION,
            "lifecycle transaction",
        )
        .await?;
        let Some(mut value) = value else {
            return Ok(None);
        };
        normalize_embedded_catalog_source_version(&mut value).map_err(|reason| {
            LifecycleJournalError::InvalidData {
                entity: "lifecycle transaction",
                path: self.journal_path.clone(),
                reason,
            }
        })?;
        let mut transaction: LifecycleTransaction =
            serde_json::from_value(value).map_err(|source| LifecycleJournalError::InvalidData {
                entity: "lifecycle transaction",
                path: self.journal_path.clone(),
                reason: source.to_string(),
            })?;
        transaction.normalize_deserialized_paths();
        transaction
            .validate()
            .map_err(|error| LifecycleJournalError::InvalidData {
                entity: "lifecycle transaction",
                path: self.journal_path.clone(),
                reason: error.to_string(),
            })?;
        Ok(Some(transaction))
    }

    pub(crate) async fn preflight(
        &self,
    ) -> Result<LifecycleRecoveryPreflight, LifecycleJournalError> {
        let transaction = self.load().await?;
        Ok(LifecycleRecoveryPreflight { transaction })
    }

    pub(crate) async fn create(
        &self,
        transaction: &LifecycleTransaction,
    ) -> Result<JournalCreateDisposition, LifecycleJournalError> {
        transaction.validate()?;
        if transaction.phase != LifecycleTransactionPhase::Prepared {
            return Err(LifecycleJournalError::InvalidPlan {
                reason: "a new lifecycle transaction must be in the prepared phase".to_owned(),
            });
        }
        if let Some(existing) = self.load().await? {
            if same_serialized_payload(&existing, transaction, &self.journal_path)? {
                self.write_transaction(&existing).await?;
                return Ok(JournalCreateDisposition::AlreadyCreated);
            }
            return Err(LifecycleJournalError::ActiveTransaction {
                path: self.journal_path.clone(),
                existing: existing.id,
            });
        }
        self.write_transaction(transaction).await?;
        Ok(JournalCreateDisposition::Created)
    }

    pub(crate) async fn advance(
        &self,
        transaction_id: Uuid,
        expected: LifecycleTransactionPhase,
        next: LifecycleTransactionPhase,
    ) -> Result<JournalAdvanceDisposition, LifecycleJournalError> {
        if expected.next() != Some(next) {
            return Err(LifecycleJournalError::InvalidPhaseTransition {
                from: expected,
                to: next,
            });
        }
        let mut transaction =
            self.load()
                .await?
                .ok_or_else(|| LifecycleJournalError::MissingTransaction {
                    path: self.journal_path.clone(),
                })?;
        if transaction.id != transaction_id {
            return Err(LifecycleJournalError::TransactionMismatch {
                requested: transaction_id,
                actual: transaction.id,
            });
        }
        if transaction.phase == next {
            self.write_transaction(&transaction).await?;
            return Ok(JournalAdvanceDisposition::AlreadyAdvanced);
        }
        if transaction.phase != expected {
            return Err(LifecycleJournalError::PhaseMismatch {
                transaction_id,
                expected,
                actual: transaction.phase,
            });
        }
        transaction.phase = next;
        self.write_transaction(&transaction).await?;
        Ok(JournalAdvanceDisposition::Advanced)
    }

    pub(crate) async fn clear(
        &self,
        transaction_id: Uuid,
    ) -> Result<JournalClearDisposition, LifecycleJournalError> {
        let Some(transaction) = self.load().await? else {
            atomic::ensure_parent_durably(&self.journal_path)
                .await
                .map_err(|error| {
                    map_atomic_error(
                        error,
                        "lifecycle journal path",
                        "clear lifecycle transaction journal",
                    )
                })?;
            sync_parent(&self.journal_path, "confirm cleared lifecycle transaction").await?;
            return Ok(JournalClearDisposition::AlreadyClear);
        };
        if transaction.id != transaction_id {
            return Err(LifecycleJournalError::TransactionMismatch {
                requested: transaction_id,
                actual: transaction.id,
            });
        }
        if transaction.phase != LifecycleTransactionPhase::Complete {
            return Err(LifecycleJournalError::IncompleteTransaction {
                transaction_id,
                phase: transaction.phase,
            });
        }
        fs::remove_file(&self.journal_path)
            .await
            .map_err(|source| LifecycleJournalError::Io {
                operation: "remove completed lifecycle transaction",
                path: self.journal_path.clone(),
                source,
            })?;
        sync_parent(&self.journal_path, "clear lifecycle transaction").await?;
        Ok(JournalClearDisposition::Cleared)
    }

    async fn write_transaction(
        &self,
        transaction: &LifecycleTransaction,
    ) -> Result<(), LifecycleJournalError> {
        self.write_value(
            &self.journal_path,
            transaction,
            "publish lifecycle transaction",
        )
        .await
    }

    async fn write_value<T: Serialize + Sync>(
        &self,
        path: &Path,
        value: &T,
        operation: &'static str,
    ) -> Result<(), LifecycleJournalError> {
        let mut content = serde_json::to_vec_pretty(value).map_err(|source| {
            LifecycleJournalError::InvalidData {
                entity: "lifecycle journal value",
                path: path.to_path_buf(),
                reason: source.to_string(),
            }
        })?;
        content.push(b'\n');
        write_atomic_bytes(path, &content, operation).await
    }
}

fn same_serialized_payload<T: Serialize>(
    left: &T,
    right: &T,
    path: &Path,
) -> Result<bool, LifecycleJournalError> {
    let left = serde_json::to_value(left).map_err(|source| LifecycleJournalError::InvalidData {
        entity: "lifecycle transaction",
        path: path.to_path_buf(),
        reason: source.to_string(),
    })?;
    let right =
        serde_json::to_value(right).map_err(|source| LifecycleJournalError::InvalidData {
            entity: "lifecycle transaction",
            path: path.to_path_buf(),
            reason: source.to_string(),
        })?;
    Ok(left == right)
}

fn map_atomic_error(
    error: AtomicWriteError,
    entity: &'static str,
    operation: &'static str,
) -> LifecycleJournalError {
    match error {
        AtomicWriteError::InvalidPath { path, reason } => LifecycleJournalError::InvalidData {
            entity,
            path,
            reason,
        },
        AtomicWriteError::Io {
            operation: io_op,
            path,
            source,
        } => LifecycleJournalError::Io {
            operation: io_op,
            path,
            source,
        },
        AtomicWriteError::PublishedNotDurable { path, reason } => {
            LifecycleJournalError::PublishedNotDurable {
                operation,
                path,
                reason,
            }
        }
    }
}

async fn read_optional_bytes(
    path: &Path,
    operation: &'static str,
) -> Result<Option<Vec<u8>>, LifecycleJournalError> {
    atomic::read_optional_bytes(path, operation)
        .await
        .map_err(|error| map_atomic_error(error, "lifecycle journal path", operation))
}

async fn read_versioned_value(
    path: &Path,
    expected: u32,
    entity: &'static str,
) -> Result<Option<serde_json::Value>, LifecycleJournalError> {
    let content = match read_optional_bytes(path, "read lifecycle journal state").await? {
        Some(content) => content,
        None => return Ok(None),
    };
    let value: serde_json::Value =
        serde_json::from_slice(&content).map_err(|source| LifecycleJournalError::InvalidData {
            entity,
            path: path.to_path_buf(),
            reason: source.to_string(),
        })?;
    let found = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| LifecycleJournalError::InvalidData {
            entity,
            path: path.to_path_buf(),
            reason: "missing unsigned integer `version`".to_owned(),
        })?;
    if found != u64::from(expected) {
        return Err(LifecycleJournalError::UnsupportedVersion {
            entity,
            path: path.to_path_buf(),
            found,
            expected,
        });
    }
    Ok(Some(value))
}

fn normalize_embedded_catalog_source_version(value: &mut serde_json::Value) -> Result<(), String> {
    let Some(catalog) = value
        .get_mut("catalog")
        .filter(|catalog| !catalog.is_null())
    else {
        return Ok(());
    };
    let catalog = catalog
        .as_object_mut()
        .ok_or_else(|| "embedded catalog transaction must be an object".to_owned())?;
    let raw_version = |image_name: &str| -> Result<u64, String> {
        catalog
            .get(image_name)
            .and_then(|image| image.get("version"))
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                format!("embedded catalog {image_name} is missing unsigned integer `version`")
            })
    };
    let base_version = raw_version("base")?;
    let target_version = raw_version("target")?;
    let expected = u64::from(CATALOG_VERSION);
    if base_version != expected || target_version != expected {
        return Err(format!(
            "embedded catalog schema versions ({base_version}, {target_version}) do not match current schema version {CATALOG_VERSION}"
        ));
    }
    let source_version = match catalog.get("catalog_source_version") {
        Some(value) => value.as_u64().ok_or_else(|| {
            "embedded catalog `catalog_source_version` must be an unsigned integer".to_owned()
        })?,
        None => {
            catalog.insert(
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

async fn write_atomic_bytes(
    path: &Path,
    content: &[u8],
    operation: &'static str,
) -> Result<(), LifecycleJournalError> {
    atomic::replace_file(path, "lifecycle-journal", content)
        .await
        .map_err(|error| map_atomic_error(error, "lifecycle journal path", operation))
}

async fn sync_parent(path: &Path, operation: &'static str) -> Result<(), LifecycleJournalError> {
    atomic::sync_parent(path)
        .await
        .map_err(|error| match error {
            AtomicWriteError::InvalidPath { path, reason } => LifecycleJournalError::InvalidData {
                entity: "lifecycle journal path",
                path,
                reason,
            },
            AtomicWriteError::Io { source, .. } => LifecycleJournalError::PublishedNotDurable {
                operation,
                path: path.to_path_buf(),
                reason: source.to_string(),
            },
            AtomicWriteError::PublishedNotDurable { path, reason } => {
                LifecycleJournalError::PublishedNotDurable {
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
        CatalogTransactionImages, JournalAdvanceDisposition, JournalClearDisposition,
        JournalCreateDisposition, LifecycleJournal, LifecycleJournalError, LifecycleTransaction,
        LifecycleTransactionKind, LifecycleTransactionPhase,
    };
    use locald_core::catalog::CATALOG_VERSION;
    use locald_core::{
        AvailabilityBatch, AvailabilityBatchOperation, AvailabilityStore,
        PreparedAvailabilityBatch, ProjectCatalog, ProjectInstanceId,
    };
    use std::str::FromStr;
    use std::time::{Duration, UNIX_EPOCH};
    use tempfile::TempDir;

    struct Fixture {
        directory: TempDir,
        journal: LifecycleJournal,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("create lifecycle journal fixture");
            let journal = LifecycleJournal::at(directory.path());
            Self { directory, journal }
        }

        fn transaction(&self) -> LifecycleTransaction {
            let catalog_path = self.directory.path().join("catalog.json");
            let catalog = ProjectCatalog::with_path(catalog_path);
            let catalog = CatalogTransactionImages::new(catalog.clone(), catalog)
                .expect("prepare catalog images");
            LifecycleTransaction::new(
                LifecycleTransactionKind::LifecycleMutation,
                UNIX_EPOCH + Duration::from_secs(42),
                Some(catalog),
                Vec::new(),
            )
            .expect("prepare lifecycle transaction")
        }

        async fn prepared_availability(
            &self,
            effective_at: std::time::SystemTime,
        ) -> PreparedAvailabilityBatch {
            let instance_id = ProjectInstanceId::from_str("00000000-0000-0000-0000-000000000123")
                .expect("parse fixture project instance ID");
            let mut availability = AvailabilityStore::load(self.directory.path(), instance_id)
                .await
                .expect("load fixture availability");
            availability
                .prepare_batch(
                    &AvailabilityBatch::new(effective_at)
                        .with_operation(AvailabilityBatchOperation::Initialize),
                )
                .await
                .expect("prepare fixture availability")
        }
    }

    #[test]
    fn lifecycle_phase_target_requirements_match_completed_publications() {
        let cases = [
            (LifecycleTransactionPhase::Prepared, false, false),
            (LifecycleTransactionPhase::CatalogPublished, true, false),
            (LifecycleTransactionPhase::AvailabilityPublished, true, true),
            (LifecycleTransactionPhase::Complete, true, true),
        ];

        for (phase, catalog, availability) in cases {
            assert_eq!(phase.requires_catalog_target(), catalog);
            assert_eq!(phase.requires_availability_targets(), availability);
        }
    }

    #[tokio::test]
    async fn create_reload_and_advance_are_replay_idempotent() {
        let fixture = Fixture::new();
        let transaction = fixture.transaction();

        assert_eq!(
            fixture
                .journal
                .create(&transaction)
                .await
                .expect("create transaction"),
            JournalCreateDisposition::Created
        );
        assert_eq!(
            fixture
                .journal
                .create(&transaction)
                .await
                .expect("replay transaction creation"),
            JournalCreateDisposition::AlreadyCreated
        );

        let loaded = fixture
            .journal
            .load()
            .await
            .expect("load transaction")
            .expect("transaction exists");
        assert_eq!(loaded.id(), transaction.id());
        assert_eq!(loaded.phase(), LifecycleTransactionPhase::Prepared);
        assert_eq!(
            loaded.catalog().expect("catalog images").storage_path(),
            fixture.directory.path().join("catalog.json")
        );

        assert_eq!(
            fixture
                .journal
                .advance(
                    transaction.id(),
                    LifecycleTransactionPhase::Prepared,
                    LifecycleTransactionPhase::CatalogPublished,
                )
                .await
                .expect("advance transaction"),
            JournalAdvanceDisposition::Advanced
        );
        assert_eq!(
            fixture
                .journal
                .advance(
                    transaction.id(),
                    LifecycleTransactionPhase::Prepared,
                    LifecycleTransactionPhase::CatalogPublished,
                )
                .await
                .expect("replay phase advancement"),
            JournalAdvanceDisposition::AlreadyAdvanced
        );
    }

    #[tokio::test]
    async fn a_different_pending_transaction_is_rejected() {
        let fixture = Fixture::new();
        let first = fixture.transaction();
        let second = fixture.transaction();
        fixture
            .journal
            .create(&first)
            .await
            .expect("create first transaction");

        let error = fixture
            .journal
            .create(&second)
            .await
            .expect_err("different transaction must not replace the journal");
        assert!(matches!(
            error,
            LifecycleJournalError::ActiveTransaction { existing, .. }
                if existing == first.id()
        ));
    }

    #[tokio::test]
    async fn duplicate_availability_owner_is_rejected_before_journaling() {
        let fixture = Fixture::new();
        let effective_at = UNIX_EPOCH + Duration::from_secs(42);
        let prepared = fixture.prepared_availability(effective_at).await;
        let error = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_at,
            None,
            vec![prepared.clone(), prepared],
        )
        .expect_err("one transaction cannot publish one availability owner twice");
        assert!(matches!(error, LifecycleJournalError::InvalidPlan { .. }));
    }

    #[tokio::test]
    async fn inconsistent_prepared_availability_is_rejected_before_phase_application() {
        let fixture = Fixture::new();
        let effective_at = UNIX_EPOCH + Duration::from_secs(42);
        let prepared = fixture.prepared_availability(effective_at).await;
        let transaction = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_at,
            None,
            vec![prepared],
        )
        .expect("prepare valid transaction");
        let mut value = serde_json::to_value(transaction).expect("serialize transaction");
        let prepared = value["availability"]
            .as_array_mut()
            .and_then(|availability| availability.first_mut())
            .expect("serialized prepared availability");
        let expected = prepared["expected"].clone();
        prepared["target"] = expected;
        let malformed: LifecycleTransaction =
            serde_json::from_value(value).expect("deserialize malformed transaction shape");

        assert!(matches!(
            malformed
                .validate()
                .expect_err("inconsistent prepared target must be rejected"),
            LifecycleJournalError::InvalidPlan { .. }
        ));
    }

    #[tokio::test]
    async fn malformed_and_unsupported_journals_block_loading() {
        let malformed = Fixture::new();
        tokio::fs::write(malformed.journal.journal_path(), b"{")
            .await
            .expect("write malformed journal");
        assert!(matches!(
            malformed
                .journal
                .load()
                .await
                .expect_err("malformed journal must block"),
            LifecycleJournalError::InvalidData { .. }
        ));

        let unsupported = Fixture::new();
        tokio::fs::write(unsupported.journal.journal_path(), br#"{"version": 999}"#)
            .await
            .expect("write unsupported journal");
        assert!(matches!(
            unsupported
                .journal
                .load()
                .await
                .expect_err("unsupported journal must block"),
            LifecycleJournalError::UnsupportedVersion { found: 999, .. }
        ));
    }

    #[tokio::test]
    async fn pre_upgrade_lifecycle_journal_images_backfill_platform_domains_and_strip_retired_aliases()
     {
        let fixture = Fixture::new();
        let transaction = fixture.transaction();
        let mut value =
            serde_json::to_value(&transaction).expect("serialize lifecycle transaction");
        for image_name in ["base", "target"] {
            let claims = value["catalog"][image_name]["domain_index"]["claims"]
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
        tokio::fs::write(
            fixture.journal.journal_path(),
            serde_json::to_vec_pretty(&value).expect("encode pre-upgrade lifecycle journal"),
        )
        .await
        .expect("write pre-upgrade lifecycle journal");

        let loaded = fixture
            .journal
            .load()
            .await
            .expect("pre-upgrade lifecycle journal should normalize cleanly")
            .expect("lifecycle journal exists");
        let catalog = loaded.catalog().expect("embedded catalog images");
        assert!(
            catalog
                .base()
                .domain_index()
                .resolve("docs.locald.localhost")
                .is_some()
        );
        assert!(
            catalog
                .target()
                .domain_index()
                .resolve("docs.local")
                .is_none()
        );
        assert_eq!(loaded, transaction);
    }

    #[tokio::test]
    async fn predecessor_catalog_images_fail_without_rewriting_the_journal() {
        let fixture = Fixture::new();
        let transaction = fixture.transaction();
        for version in 2..CATALOG_VERSION {
            let mut value =
                serde_json::to_value(&transaction).expect("serialize lifecycle journal");
            let catalog = value["catalog"]
                .as_object_mut()
                .expect("embedded catalog transaction");
            catalog.remove("catalog_source_version");
            for image_name in ["base", "target"] {
                let image = catalog
                    .get_mut(image_name)
                    .and_then(serde_json::Value::as_object_mut)
                    .expect("embedded catalog image");
                image.insert("version".to_owned(), serde_json::Value::from(version));
            }
            let bytes =
                serde_json::to_vec_pretty(&value).expect("encode unsupported predecessor journal");
            tokio::fs::write(fixture.journal.journal_path(), &bytes)
                .await
                .expect("write unsupported predecessor lifecycle journal");

            let error = fixture
                .journal
                .load()
                .await
                .expect_err("predecessor images must fail closed");
            let after = tokio::fs::read(fixture.journal.journal_path())
                .await
                .expect("read preserved unsupported journal");
            assert_eq!(after, bytes);
            assert!(matches!(
                error,
                LifecycleJournalError::InvalidData { reason, .. }
                    if reason.contains(&version.to_string())
            ));
        }
    }

    #[tokio::test]
    async fn current_embedded_catalog_without_agent_bindings_is_rejected() {
        let fixture = Fixture::new();
        let transaction = fixture.transaction();
        let mut value = serde_json::to_value(&transaction).expect("serialize lifecycle journal");
        let catalog_target = value
            .get_mut("catalog")
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|catalog| catalog.get_mut("target"))
            .and_then(serde_json::Value::as_object_mut)
            .expect("embedded catalog target");
        catalog_target.remove("agent_bindings");
        let bytes = serde_json::to_vec_pretty(&value).expect("encode malformed lifecycle journal");
        tokio::fs::write(fixture.journal.journal_path(), &bytes)
            .await
            .expect("write malformed lifecycle journal");

        let before = tokio::fs::read(fixture.journal.journal_path())
            .await
            .expect("read malformed lifecycle journal before load");
        let error = fixture
            .journal
            .load()
            .await
            .expect_err("current catalog image without bindings must fail closed");
        let after = tokio::fs::read(fixture.journal.journal_path())
            .await
            .expect("read malformed lifecycle journal after load");
        assert_eq!(before, after);
        assert!(matches!(
            error,
            LifecycleJournalError::InvalidData { reason, .. } if reason.contains("agent_bindings")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_journal_authority_entries_block_without_replacement() {
        let journal_fixture = Fixture::new();
        std::os::unix::fs::symlink(
            journal_fixture.directory.path().join("missing-journal"),
            journal_fixture.journal.journal_path(),
        )
        .expect("create dangling transaction journal");
        assert!(matches!(
            journal_fixture
                .journal
                .preflight()
                .await
                .expect_err("dangling transaction journal must block preflight"),
            LifecycleJournalError::Io { .. }
        ));
        assert!(
            tokio::fs::symlink_metadata(journal_fixture.journal.journal_path())
                .await
                .expect("inspect preserved transaction journal")
                .file_type()
                .is_symlink()
        );
    }

    #[tokio::test]
    async fn only_complete_transactions_can_be_cleared() {
        let fixture = Fixture::new();
        let transaction = fixture.transaction();
        fixture
            .journal
            .create(&transaction)
            .await
            .expect("create transaction");
        assert!(matches!(
            fixture
                .journal
                .clear(transaction.id())
                .await
                .expect_err("prepared transaction must remain replayable"),
            LifecycleJournalError::IncompleteTransaction { .. }
        ));

        let phases = [
            (
                LifecycleTransactionPhase::Prepared,
                LifecycleTransactionPhase::CatalogPublished,
            ),
            (
                LifecycleTransactionPhase::CatalogPublished,
                LifecycleTransactionPhase::AvailabilityPublished,
            ),
            (
                LifecycleTransactionPhase::AvailabilityPublished,
                LifecycleTransactionPhase::Complete,
            ),
        ];
        for (expected, next) in phases {
            fixture
                .journal
                .advance(transaction.id(), expected, next)
                .await
                .expect("advance transaction toward completion");
        }

        assert_eq!(
            fixture
                .journal
                .clear(transaction.id())
                .await
                .expect("clear completed transaction"),
            JournalClearDisposition::Cleared
        );
        assert_eq!(
            fixture
                .journal
                .clear(transaction.id())
                .await
                .expect("replay completed clear"),
            JournalClearDisposition::AlreadyClear
        );
        assert!(
            fixture
                .journal
                .load()
                .await
                .expect("confirm clear")
                .is_none()
        );
    }
}
