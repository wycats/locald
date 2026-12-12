use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::ProjectInstanceId;

use super::model::{DemandKey, ProjectAvailability};
use super::store::AvailabilityError;

/// One ordered mutation in an availability transaction.
///
/// Batch operations are evaluated at the enclosing batch's fixed
/// [`AvailabilityBatch::effective_at`] time. A prepared batch stores the exact
/// resulting state, so journal replay publishes that state instead of
/// re-evaluating these operations against a later snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "operation",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AvailabilityBatchOperation {
    /// Materialize an empty authoritative record when none exists yet.
    Initialize,
    /// Explicitly acquire, renew, or resume one semantic demand.
    EnsureDemand(DemandKey),
    /// Passively renew a live demand without crossing a pause barrier.
    RenewDemand(DemandKey),
    /// Release one demand owner.
    ReleaseDemand(DemandKey),
    /// Enable or disable durable Always On policy.
    SetAlwaysOn(bool),
    /// Pause the project through the generation current at this point in the
    /// ordered batch.
    PauseProject,
    /// Replace or clear trusted launch context.
    SetTrustedLaunchPath(Option<String>),
    /// Remove the authoritative availability record.
    Retire,
}

/// An ordered availability transaction evaluated at one fixed wall-clock time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvailabilityBatch {
    effective_at: SystemTime,
    operations: Vec<AvailabilityBatchOperation>,
}

impl AvailabilityBatch {
    /// Begin a batch whose time-dependent operations all use `effective_at`.
    #[must_use]
    pub const fn new(effective_at: SystemTime) -> Self {
        Self {
            effective_at,
            operations: Vec::new(),
        }
    }

    /// Append one operation, preserving caller order.
    pub fn push(&mut self, operation: AvailabilityBatchOperation) {
        self.operations.push(operation);
    }

    /// Append one operation and return the batch for fluent construction.
    #[must_use]
    pub fn with_operation(mut self, operation: AvailabilityBatchOperation) -> Self {
        self.push(operation);
        self
    }

    #[must_use]
    pub const fn effective_at(&self) -> SystemTime {
        self.effective_at
    }

    #[must_use]
    pub fn operations(&self) -> &[AvailabilityBatchOperation] {
        &self.operations
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }
}

/// Exact authoritative state before or after a prepared availability batch.
///
/// Keeping absence distinct from a persisted default record gives
/// initialization and retirement deterministic, restart-stable semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "availability",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AvailabilityStateImage {
    /// No authoritative availability file exists.
    Retired,
    /// The authoritative file contains this validated state.
    Present(ProjectAvailability),
}

impl AvailabilityStateImage {
    #[must_use]
    pub const fn availability(&self) -> Option<&ProjectAvailability> {
        match self {
            Self::Retired => None,
            Self::Present(availability) => Some(availability),
        }
    }

    pub(super) fn cached_availability(&self) -> ProjectAvailability {
        match self {
            Self::Retired => ProjectAvailability::default(),
            Self::Present(availability) => availability.clone(),
        }
    }
}

/// A journal-ready availability transaction with an exact compare-and-publish
/// contract.
///
/// Persist this payload before applying it. On replay, the store publishes
/// `target` only when the authoritative state still equals `expected`; if it
/// already equals `target`, replay is a no-op. Operations are never re-run
/// during replay, so deadlines and activity generations cannot drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedAvailabilityBatch {
    pub(super) project_instance_id: ProjectInstanceId,
    pub(super) batch: AvailabilityBatch,
    pub(super) expected: AvailabilityStateImage,
    pub(super) target: AvailabilityStateImage,
}

impl PreparedAvailabilityBatch {
    #[must_use]
    pub const fn project_instance_id(&self) -> ProjectInstanceId {
        self.project_instance_id
    }

    #[must_use]
    pub const fn batch(&self) -> &AvailabilityBatch {
        &self.batch
    }

    #[must_use]
    pub const fn expected(&self) -> &AvailabilityStateImage {
        &self.expected
    }

    #[must_use]
    pub const fn target(&self) -> &AvailabilityStateImage {
        &self.target
    }

    /// Validate that this journaled target is the exact result of replaying
    /// its ordered operations against the captured base image.
    ///
    /// This is intentionally pure: transaction journals can reject malformed
    /// or truncated prepared state before publishing any other authority.
    pub fn validate(&self) -> Result<(), AvailabilityError> {
        let validation_path = PathBuf::from(format!(
            "<prepared-availability:{}>",
            self.project_instance_id
        ));
        let recomputed = prepare_availability_batch(
            self.project_instance_id,
            self.expected.clone(),
            &self.batch,
            &validation_path,
        )?;
        if recomputed.target != self.target {
            return Err(AvailabilityError::InvalidData {
                path: validation_path,
                reason: "prepared availability target does not match its ordered operations"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

/// Whether a prepared availability publication changed the authoritative
/// directory entry or observed that an earlier attempt already did so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvailabilityBatchDisposition {
    Published,
    AlreadyApplied,
}

/// Result of applying a direct or prepared availability batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailabilityBatchApplyResult {
    pub(super) disposition: AvailabilityBatchDisposition,
    pub(super) target: AvailabilityStateImage,
}

impl AvailabilityBatchApplyResult {
    #[must_use]
    pub const fn disposition(&self) -> AvailabilityBatchDisposition {
        self.disposition
    }

    #[must_use]
    pub const fn target(&self) -> &AvailabilityStateImage {
        &self.target
    }
}

pub(super) fn prepare_availability_batch(
    project_instance_id: ProjectInstanceId,
    expected: AvailabilityStateImage,
    batch: &AvailabilityBatch,
    path: &Path,
) -> Result<PreparedAvailabilityBatch, AvailabilityError> {
    validate_availability_image(&expected, path)?;
    let mut target = expected.clone();
    for operation in batch.operations() {
        validate_batch_operation(operation, path)?;
        apply_batch_operation(&mut target, operation, batch.effective_at())?;
        if let AvailabilityStateImage::Present(availability) = &target {
            availability
                .validate()
                .map_err(|reason| AvailabilityError::InvalidData {
                    path: path.to_path_buf(),
                    reason,
                })?;
        }
    }

    Ok(PreparedAvailabilityBatch {
        project_instance_id,
        batch: batch.clone(),
        expected,
        target,
    })
}

fn validate_batch_operation(
    operation: &AvailabilityBatchOperation,
    path: &Path,
) -> Result<(), AvailabilityError> {
    let demand = match operation {
        AvailabilityBatchOperation::EnsureDemand(key)
        | AvailabilityBatchOperation::RenewDemand(key)
        | AvailabilityBatchOperation::ReleaseDemand(key) => Some(key),
        AvailabilityBatchOperation::Initialize
        | AvailabilityBatchOperation::SetAlwaysOn(_)
        | AvailabilityBatchOperation::PauseProject
        | AvailabilityBatchOperation::SetTrustedLaunchPath(_)
        | AvailabilityBatchOperation::Retire => None,
    };
    if let Some(demand) = demand {
        demand
            .validate()
            .map_err(|reason| AvailabilityError::InvalidData {
                path: path.to_path_buf(),
                reason: format!("invalid demand operation: {reason}"),
            })?;
    }
    Ok(())
}

fn validate_availability_image(
    image: &AvailabilityStateImage,
    path: &Path,
) -> Result<(), AvailabilityError> {
    if let AvailabilityStateImage::Present(availability) = image {
        availability
            .validate()
            .map_err(|reason| AvailabilityError::InvalidData {
                path: path.to_path_buf(),
                reason,
            })?;
    }
    Ok(())
}

fn apply_batch_operation(
    image: &mut AvailabilityStateImage,
    operation: &AvailabilityBatchOperation,
    effective_at: SystemTime,
) -> Result<(), AvailabilityError> {
    match operation {
        AvailabilityBatchOperation::Initialize => {
            if matches!(image, AvailabilityStateImage::Retired) {
                *image = AvailabilityStateImage::Present(ProjectAvailability::default());
            }
        }
        AvailabilityBatchOperation::EnsureDemand(key) => {
            let availability = materialize_availability(image);
            let _result = availability.ensure_demand(key.clone(), effective_at)?;
        }
        AvailabilityBatchOperation::RenewDemand(key) => {
            if let AvailabilityStateImage::Present(availability) = image {
                let _result = availability.renew_demand(key, effective_at)?;
            }
        }
        AvailabilityBatchOperation::ReleaseDemand(key) => {
            if let AvailabilityStateImage::Present(availability) = image {
                let _released = availability.release_demand(key, effective_at)?;
            }
        }
        AvailabilityBatchOperation::SetAlwaysOn(enabled) => {
            if *enabled {
                let availability = materialize_availability(image);
                let _changed = availability.set_always_on(true, effective_at)?;
            } else if let AvailabilityStateImage::Present(availability) = image {
                let _changed = availability.set_always_on(false, effective_at)?;
            }
        }
        AvailabilityBatchOperation::PauseProject => {
            let availability = materialize_availability(image);
            let _changed = availability.pause_project();
        }
        AvailabilityBatchOperation::SetTrustedLaunchPath(path) => match path {
            Some(path) => {
                let availability = materialize_availability(image);
                let _changed = availability.set_trusted_launch_path(Some(path.clone()));
            }
            None => {
                if let AvailabilityStateImage::Present(availability) = image {
                    let _changed = availability.set_trusted_launch_path(None);
                }
            }
        },
        AvailabilityBatchOperation::Retire => {
            *image = AvailabilityStateImage::Retired;
        }
    }
    Ok(())
}

fn materialize_availability(image: &mut AvailabilityStateImage) -> &mut ProjectAvailability {
    if matches!(image, AvailabilityStateImage::Retired) {
        *image = AvailabilityStateImage::Present(ProjectAvailability::default());
    }
    let AvailabilityStateImage::Present(availability) = image else {
        unreachable!("retired availability was materialized above");
    };
    availability
}
