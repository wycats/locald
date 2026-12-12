//! Durable desired-availability state for one project instance.
//!
//! Availability is daemon-owned intent. It is keyed by stable
//! [`crate::ProjectInstanceId`] rather than a path and is persisted separately from
//! both project configuration and process snapshots.

mod batch;
mod model;
mod store;

#[cfg(test)]
mod tests;

use std::time::{Duration, SystemTime};

pub use self::batch::{
    AvailabilityBatch, AvailabilityBatchApplyResult, AvailabilityBatchDisposition,
    AvailabilityBatchOperation, AvailabilityStateImage, PreparedAvailabilityBatch,
};
pub use self::model::{
    AvailabilityDemandStatus, AvailabilityReason, DemandKey, DemandKeyError, DemandKind,
    DemandLease, EnsureDemandEffect, EnsureDemandResult, ProjectAvailability,
    ProjectAvailabilityStatus, ProjectLifecycleState, RenewDemandResult,
};
pub use self::store::{
    AvailabilityError, AvailabilityStore, ConvergenceDecision, availability_path,
};

/// The current on-disk availability schema.
pub const AVAILABILITY_VERSION: u32 = 1;

/// How long an explicit CLI demand remains live without renewal.
pub const MANUAL_DEMAND_TTL: Duration = Duration::from_hours(4);

/// The expected cadence for VS Code demand renewal.
pub const VSCODE_RENEWAL_INTERVAL: Duration = Duration::from_secs(30);

/// How long a VS Code demand remains live without renewal.
pub const VSCODE_DEMAND_TTL: Duration = Duration::from_mins(2);

/// The active portion of an agent-conversation demand.
pub const AGENT_ACTIVE_TTL: Duration = Duration::from_mins(15);

/// The review grace retained after an agent's active lease.
pub const AGENT_REVIEW_GRACE: Duration = Duration::from_mins(30);

/// How long an agent-conversation demand remains live without renewal.
pub const AGENT_DEMAND_TTL: Duration = Duration::from_mins(45);

/// The default delay before stopping after the final live demand disappears.
pub const SHUTDOWN_COOLDOWN: Duration = Duration::from_mins(2);

const AVAILABILITY_FILE_NAME: &str = "availability.json";
const OWNER_DIGEST_DOMAIN: &[u8] = b"locald-demand-owner-v1\0";

/// A source of wall-clock time for restart-stable lease deadlines.
pub trait Clock: Send + Sync {
    fn now(&self) -> SystemTime;
}

/// The production availability clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[allow(clippy::disallowed_methods)]
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}
