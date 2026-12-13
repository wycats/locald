use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::store::{AvailabilityError, ConvergenceDecision, deadline};
use super::{
    AGENT_DEMAND_TTL, MANUAL_DEMAND_TTL, OWNER_DIGEST_DOMAIN, SHUTDOWN_COOLDOWN, VSCODE_DEMAND_TTL,
};

/// The semantic category of a renewable availability demand.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DemandKind {
    ManualCli,
    VsCodeWindow,
    AgentConversation,
    StoppedPageResume,
}

/// Privacy-safe lifecycle state exposed by normal project status surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectLifecycleState {
    Verifying,
    Starting,
    Ready,
    Degraded,
    Failed,
    CoolingDown,
    Paused,
    Stopped,
    Missing,
}

impl std::fmt::Display for ProjectLifecycleState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::Verifying => "Verifying",
            Self::Starting => "Starting",
            Self::Ready => "Ready",
            Self::Degraded => "Degraded",
            Self::Failed => "Failed",
            Self::CoolingDown => "Cooling Down",
            Self::Paused => "Paused",
            Self::Stopped => "Stopped",
            Self::Missing => "Missing",
        };
        formatter.write_str(label)
    }
}

/// One stable, human-readable explanation for a project's lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AvailabilityReason {
    pub code: String,
    pub message: String,
}

/// One live demand without its private owner or generation metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AvailabilityDemandStatus {
    pub kind: DemandKind,
    pub safe_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<SystemTime>,
}

/// Authoritative desired availability combined with observed runtime state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectAvailabilityStatus {
    pub desired: bool,
    pub state: ProjectLifecycleState,
    pub always_on: bool,
    pub paused: bool,
    #[serde(default)]
    pub reasons: Vec<AvailabilityReason>,
    #[serde(default)]
    pub demands: Vec<AvailabilityDemandStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_transition_at: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl DemandKind {
    /// A privacy-safe label suitable for normal status projections.
    #[must_use]
    pub const fn safe_label(self) -> &'static str {
        match self {
            Self::ManualCli => "Manual CLI",
            Self::VsCodeWindow => "VS Code window",
            Self::AgentConversation => "Agent conversation",
            Self::StoppedPageResume => "Explicit resume",
        }
    }

    const fn lease_duration(self) -> Duration {
        match self {
            Self::ManualCli | Self::StoppedPageResume => MANUAL_DEMAND_TTL,
            Self::VsCodeWindow => VSCODE_DEMAND_TTL,
            Self::AgentConversation => AGENT_DEMAND_TTL,
        }
    }

    const fn accepts_owner_state(self, has_owner: bool) -> bool {
        match self {
            Self::ManualCli => true,
            Self::VsCodeWindow | Self::AgentConversation => has_owner,
            Self::StoppedPageResume => !has_owner,
        }
    }

    const fn persistence_tag(self) -> &'static [u8] {
        match self {
            Self::ManualCli => b"manual_cli",
            Self::VsCodeWindow => b"vs_code_window",
            Self::AgentConversation => b"agent_conversation",
            Self::StoppedPageResume => b"stopped_page_resume",
        }
    }
}

/// A validation failure while constructing a demand key from private host data.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum DemandKeyError {
    #[error("{kind:?} demand identity must not be empty")]
    EmptyPrivateIdentity { kind: DemandKind },
}

/// A stable, privacy-preserving demand-owner digest.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
struct OpaqueDemandOwner(String);

impl OpaqueDemandOwner {
    fn digest(kind: DemandKind, private_identity: &str) -> Result<Self, DemandKeyError> {
        if private_identity.trim().is_empty() {
            return Err(DemandKeyError::EmptyPrivateIdentity { kind });
        }

        let mut hasher = Sha256::new();
        hasher.update(OWNER_DIGEST_DOMAIN);
        hasher.update(kind.persistence_tag());
        hasher.update([0]);
        hasher.update(private_identity.as_bytes());
        Ok(Self(format!("{:x}", hasher.finalize())))
    }

    fn is_valid(&self) -> bool {
        self.0.len() == 64
            && self
                .0
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

/// The stable key for one independent availability demand.
///
/// Private editor, conversation, and compatibility identities are hashed
/// before they enter durable state. Normal status surfaces expose only
/// [`DemandKind`] and [`DemandKind::safe_label`].
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct DemandKey {
    kind: DemandKind,
    owner: Option<OpaqueDemandOwner>,
}

impl DemandKey {
    /// The singleton manual CLI demand used by `locald up`.
    #[must_use]
    pub const fn manual_cli() -> Self {
        Self {
            kind: DemandKind::ManualCli,
            owner: None,
        }
    }

    /// A Manual CLI demand owned by one retry-stable log-following session.
    pub fn manual_cli_session(private_identity: &str) -> Result<Self, DemandKeyError> {
        Self::owned(DemandKind::ManualCli, private_identity)
    }

    /// A demand owned by one trusted VS Code window identity.
    pub fn vs_code_window(private_identity: &str) -> Result<Self, DemandKeyError> {
        Self::owned(DemandKind::VsCodeWindow, private_identity)
    }

    /// A demand owned by one private agent-conversation identity.
    pub fn agent_conversation(private_identity: &str) -> Result<Self, DemandKeyError> {
        Self::owned(DemandKind::AgentConversation, private_identity)
    }

    /// A demand owned by one already-opaque agent conversation key.
    ///
    /// The demand store applies its own domain-separated digest so the catalog
    /// binding key cannot be correlated with the persisted availability owner.
    pub fn agent_conversation_key(
        conversation: &crate::AgentConversationKey,
    ) -> Result<Self, DemandKeyError> {
        Self::agent_conversation(conversation.as_opaque_str())
    }

    /// The singleton demand created by an explicit dashboard or stopped-page Resume action.
    #[must_use]
    pub const fn explicit_resume() -> Self {
        Self {
            kind: DemandKind::StoppedPageResume,
            owner: None,
        }
    }

    /// The persisted compatibility name for an explicit Resume demand.
    #[must_use]
    pub const fn stopped_page_resume() -> Self {
        Self::explicit_resume()
    }

    /// Return the privacy-safe demand category.
    #[must_use]
    pub const fn kind(&self) -> DemandKind {
        self.kind
    }

    /// Whether this demand carries a private owner identity digest.
    ///
    /// Generic IPC boundaries use this to reject caller-supplied ownership;
    /// trusted host adapters derive owner-bearing demands from authenticated
    /// editor, process, or conversation context instead.
    #[must_use]
    pub const fn has_owner(&self) -> bool {
        self.owner.is_some()
    }

    /// Return the privacy-safe label for normal status projections.
    #[must_use]
    pub const fn safe_label(&self) -> &'static str {
        self.kind.safe_label()
    }

    fn owned(kind: DemandKind, private_identity: &str) -> Result<Self, DemandKeyError> {
        Ok(Self {
            kind,
            owner: Some(OpaqueDemandOwner::digest(kind, private_identity)?),
        })
    }

    /// Validate a deserialized demand before using it as lifecycle authority.
    pub fn validate(&self) -> Result<(), String> {
        if !self.kind.accepts_owner_state(self.owner.is_some()) {
            return Err(format!(
                "{:?} demand has an invalid owner representation",
                self.kind
            ));
        }
        if self.owner.as_ref().is_some_and(|owner| !owner.is_valid()) {
            return Err(format!(
                "{:?} demand owner is not a canonical SHA-256 digest",
                self.kind
            ));
        }
        Ok(())
    }
}

/// One independently renewable reason for keeping a project instance up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DemandLease {
    key: DemandKey,
    generation: u64,
    acquired_at: SystemTime,
    renewed_at: SystemTime,
    pub(super) expires_at: Option<SystemTime>,
}

impl DemandLease {
    #[must_use]
    pub const fn key(&self) -> &DemandKey {
        &self.key
    }

    #[must_use]
    pub const fn kind(&self) -> DemandKind {
        self.key.kind()
    }

    #[must_use]
    pub const fn safe_label(&self) -> &'static str {
        self.key.safe_label()
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub const fn acquired_at(&self) -> SystemTime {
        self.acquired_at
    }

    #[must_use]
    pub const fn renewed_at(&self) -> SystemTime {
        self.renewed_at
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<SystemTime> {
        self.expires_at
    }

    /// Whether this demand is live at the supplied wall-clock time.
    #[must_use]
    pub fn is_live_at(&self, now: SystemTime) -> bool {
        self.expires_at.is_none_or(|expires_at| expires_at > now)
    }

    pub(super) fn new(key: DemandKey, generation: u64, now: SystemTime) -> Result<Self, String> {
        let expires_at = Some(deadline(now, key.kind().lease_duration())?);
        Ok(Self {
            key,
            generation,
            acquired_at: now,
            renewed_at: now,
            expires_at,
        })
    }

    fn renew(&mut self, now: SystemTime) -> Result<(), String> {
        let effective_now = now.max(self.renewed_at);
        self.renewed_at = effective_now;
        self.expires_at = Some(deadline(effective_now, self.kind().lease_duration())?);
        Ok(())
    }

    pub(super) fn validate(&self, activity_generation: u64) -> Result<(), String> {
        self.key.validate()?;
        if self.generation == 0 || self.generation > activity_generation {
            return Err(format!(
                "{:?} demand generation {} is outside 1..={activity_generation}",
                self.kind(),
                self.generation
            ));
        }
        if self.renewed_at < self.acquired_at {
            return Err(format!(
                "{:?} demand renewal predates acquisition",
                self.kind()
            ));
        }
        let expected_expiry = Some(deadline(self.renewed_at, self.kind().lease_duration())?);
        if self.expires_at != expected_expiry {
            return Err(format!(
                "{:?} demand expiry does not match its canonical lease duration",
                self.kind()
            ));
        }
        Ok(())
    }
}

/// Durable desired-availability inputs for one project instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectAvailability {
    pub(super) activity_generation: u64,
    pub(super) always_on: bool,
    pub(super) pause_through_generation: Option<u64>,
    pub(super) demands: Vec<DemandLease>,
    pub(super) shutdown_cooldown_until: Option<SystemTime>,
    pub(super) trusted_launch_path: Option<String>,
    pub(super) last_convergence_error: Option<String>,
}

impl ProjectAvailability {
    #[must_use]
    pub const fn activity_generation(&self) -> u64 {
        self.activity_generation
    }

    #[must_use]
    pub const fn always_on(&self) -> bool {
        self.always_on
    }

    #[must_use]
    pub const fn pause_through_generation(&self) -> Option<u64> {
        self.pause_through_generation
    }

    #[must_use]
    pub fn demands(&self) -> &[DemandLease] {
        &self.demands
    }

    #[must_use]
    pub const fn shutdown_cooldown_until(&self) -> Option<SystemTime> {
        self.shutdown_cooldown_until
    }

    #[must_use]
    pub fn trusted_launch_path(&self) -> Option<&str> {
        self.trusted_launch_path.as_deref()
    }

    #[must_use]
    pub fn last_convergence_error(&self) -> Option<&str> {
        self.last_convergence_error.as_deref()
    }

    /// Whether the current activity generation is covered by a manual pause.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.pause_through_generation
            .is_some_and(|generation| generation >= self.activity_generation)
    }

    /// Iterate over the demands that remain live at `now`.
    pub fn live_demands_at(&self, now: SystemTime) -> impl Iterator<Item = &DemandLease> {
        self.demands
            .iter()
            .filter(move |demand| demand.is_live_at(now))
    }

    /// Iterate over live demands that are newer than the last pause barrier.
    ///
    /// A passive renewal may extend a suppressed lease, but only explicit
    /// semantic activity can move that owner into a later generation.
    pub fn effective_demands_at(&self, now: SystemTime) -> impl Iterator<Item = &DemandLease> {
        let pause_through_generation = self.pause_through_generation;
        self.live_demands_at(now).filter(move |demand| {
            pause_through_generation.is_none_or(|pause| demand.generation() > pause)
        })
    }

    /// Derive desired availability without inspecting runtime process state.
    #[must_use]
    pub fn desired_up_at(&self, now: SystemTime) -> bool {
        !self.is_paused() && (self.always_on || self.effective_demands_at(now).next().is_some())
    }

    /// Whether an already-running instance may remain alive until cooldown ends.
    ///
    /// This is a convergence deferral, not desired availability. In
    /// particular, a cooldown never authorizes starting or restoring a stopped
    /// instance after daemon restart.
    #[must_use]
    pub fn shutdown_deferred_at(&self, now: SystemTime) -> bool {
        !self.is_paused()
            && !self.desired_up_at(now)
            && self
                .shutdown_cooldown_until
                .is_some_and(|deadline| deadline > now)
    }

    pub(super) fn convergence_decision_at(&self, now: SystemTime) -> ConvergenceDecision {
        if self.desired_up_at(now) {
            return ConvergenceDecision::EnsureUp;
        }
        if !self.is_paused()
            && let Some(deadline) = self.shutdown_cooldown_until
            && deadline > now
        {
            return ConvergenceDecision::PreserveRuntimeUntil { deadline };
        }
        ConvergenceDecision::EnsureDown
    }

    pub(super) fn ensure_demand(
        &mut self,
        key: DemandKey,
        now: SystemTime,
    ) -> Result<EnsureDemandResult, AvailabilityError> {
        let existing = self.demands.iter().position(|demand| demand.key == key);
        let existing_is_live = existing.is_some_and(|index| self.demands[index].is_live_at(now));
        let existing_is_effective = existing_is_live
            && existing.is_some_and(|index| {
                self.pause_through_generation
                    .is_none_or(|pause| self.demands[index].generation > pause)
            });

        if existing_is_effective {
            let index = existing.ok_or_else(|| AvailabilityError::Invariant {
                reason: "live demand index disappeared during renewal".to_owned(),
            })?;
            self.demands[index]
                .renew(now)
                .map_err(|reason| AvailabilityError::Invariant { reason })?;
            self.shutdown_cooldown_until = None;
            return Ok(EnsureDemandResult {
                effect: EnsureDemandEffect::Renewed,
                lease: self.demands[index].clone(),
            });
        }

        let crossed_pause_barrier = self.is_paused() || existing_is_live;
        let generation = self.activity_generation.checked_add(1).ok_or(
            AvailabilityError::GenerationExhausted {
                current: self.activity_generation,
            },
        )?;
        self.activity_generation = generation;
        self.demands.retain(|demand| demand.key != key);
        let lease = DemandLease::new(key, generation, now)
            .map_err(|reason| AvailabilityError::Invariant { reason })?;
        self.demands.push(lease.clone());
        self.demands.sort_by(|left, right| left.key.cmp(&right.key));
        self.shutdown_cooldown_until = None;

        Ok(EnsureDemandResult {
            effect: if crossed_pause_barrier {
                EnsureDemandEffect::Resumed
            } else {
                EnsureDemandEffect::Acquired
            },
            lease,
        })
    }

    pub(super) fn renew_demand(
        &mut self,
        key: &DemandKey,
        now: SystemTime,
    ) -> Result<RenewDemandResult, AvailabilityError> {
        let Some(index) = self.demands.iter().position(|demand| &demand.key == key) else {
            return Ok(RenewDemandResult::Missing);
        };
        if !self.demands[index].is_live_at(now) {
            let availability_loss_at = self
                .demands
                .iter()
                .filter(|demand| {
                    self.demand_generation_is_effective(demand.generation)
                        && !demand.is_live_at(now)
                })
                .filter_map(DemandLease::expires_at)
                .max();
            self.demands.remove(index);
            self.arm_shutdown_cooldown_if_idle(now, availability_loss_at)?;
            return Ok(RenewDemandResult::Expired);
        }
        self.demands[index]
            .renew(now)
            .map_err(|reason| AvailabilityError::Invariant { reason })?;
        if self.demand_generation_is_effective(self.demands[index].generation) {
            self.shutdown_cooldown_until = None;
        }
        Ok(RenewDemandResult::Renewed(self.demands[index].clone()))
    }

    pub(super) fn release_demand(
        &mut self,
        key: &DemandKey,
        now: SystemTime,
    ) -> Result<bool, AvailabilityError> {
        let removed_effective = self.demands.iter().find(|demand| {
            &demand.key == key && self.demand_generation_is_effective(demand.generation)
        });
        let availability_loss_at = removed_effective.and_then(|demand| {
            if demand.is_live_at(now) {
                Some(now)
            } else {
                self.demands
                    .iter()
                    .filter(|candidate| {
                        self.demand_generation_is_effective(candidate.generation)
                            && !candidate.is_live_at(now)
                    })
                    .filter_map(DemandLease::expires_at)
                    .max()
            }
        });
        let previous_len = self.demands.len();
        self.demands.retain(|demand| &demand.key != key);
        let released = self.demands.len() != previous_len;
        self.arm_shutdown_cooldown_if_idle(
            now,
            if released { availability_loss_at } else { None },
        )?;
        Ok(released)
    }

    pub(super) fn expire_demands(&mut self, now: SystemTime) -> Result<usize, AvailabilityError> {
        let availability_loss_at = self
            .demands
            .iter()
            .filter(|demand| {
                !demand.is_live_at(now) && self.demand_generation_is_effective(demand.generation)
            })
            .filter_map(DemandLease::expires_at)
            .max();
        let previous_len = self.demands.len();
        self.demands.retain(|demand| demand.is_live_at(now));
        let expired = previous_len - self.demands.len();
        self.arm_shutdown_cooldown_if_idle(now, availability_loss_at)?;
        Ok(expired)
    }

    pub(super) fn set_always_on(
        &mut self,
        enabled: bool,
        now: SystemTime,
    ) -> Result<bool, AvailabilityError> {
        if enabled {
            let activation_required = !self.always_on || self.is_paused();
            let cooldown_cleared = self.shutdown_cooldown_until.take().is_some();
            if activation_required {
                self.activity_generation = self.activity_generation.checked_add(1).ok_or(
                    AvailabilityError::GenerationExhausted {
                        current: self.activity_generation,
                    },
                )?;
            }
            let changed = !self.always_on || activation_required || cooldown_cleared;
            self.always_on = true;
            return Ok(changed);
        }

        if !self.always_on {
            return Ok(false);
        }
        self.always_on = false;
        self.arm_shutdown_cooldown_if_idle(now, Some(now))?;
        Ok(true)
    }

    pub(super) fn pause_project(&mut self) -> bool {
        let pause_through_generation = Some(self.activity_generation);
        let changed = self.pause_through_generation != pause_through_generation
            || self.shutdown_cooldown_until.is_some();
        self.pause_through_generation = pause_through_generation;
        self.shutdown_cooldown_until = None;
        changed
    }

    pub(super) fn set_trusted_launch_path(&mut self, path: Option<String>) -> bool {
        if self.trusted_launch_path == path {
            return false;
        }
        self.trusted_launch_path = path;
        true
    }

    pub(super) fn set_last_convergence_error(&mut self, error: Option<String>) -> bool {
        if self.last_convergence_error == error {
            return false;
        }
        self.last_convergence_error = error;
        true
    }

    fn demand_generation_is_effective(&self, generation: u64) -> bool {
        self.pause_through_generation
            .is_none_or(|pause| generation > pause)
    }

    fn arm_shutdown_cooldown_if_idle(
        &mut self,
        now: SystemTime,
        availability_loss_at: Option<SystemTime>,
    ) -> Result<(), AvailabilityError> {
        let Some(availability_loss_at) = availability_loss_at else {
            return Ok(());
        };
        if self.shutdown_cooldown_until.is_some()
            || self.always_on
            || self.is_paused()
            || self.effective_demands_at(now).next().is_some()
        {
            return Ok(());
        }

        self.shutdown_cooldown_until = Some(
            deadline(availability_loss_at, SHUTDOWN_COOLDOWN)
                .map_err(|reason| AvailabilityError::Invariant { reason })?,
        );
        Ok(())
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if self
            .pause_through_generation
            .is_some_and(|pause| pause > self.activity_generation)
        {
            return Err(format!(
                "pause generation exceeds activity generation {}",
                self.activity_generation
            ));
        }
        if self
            .trusted_launch_path
            .as_ref()
            .is_some_and(|path| path.contains('\0'))
        {
            return Err("trusted launch PATH contains a NUL byte".to_owned());
        }
        if self
            .last_convergence_error
            .as_ref()
            .is_some_and(|error| error.trim().is_empty())
        {
            return Err("last convergence error must not be empty".to_owned());
        }

        let mut keys = BTreeSet::new();
        for demand in &self.demands {
            demand.validate(self.activity_generation)?;
            if !keys.insert(&demand.key) {
                return Err(format!("duplicate {:?} demand", demand.kind()));
            }
        }
        Ok(())
    }
}

/// The effect of an explicit semantic ensure operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnsureDemandEffect {
    /// A new owner or a renewed owner after expiry started a generation.
    Acquired,
    /// A still-live owner renewed its lease in the current generation.
    Renewed,
    /// Explicit activity advanced beyond the current pause barrier.
    Resumed,
}

/// The result of explicitly ensuring one demand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureDemandResult {
    pub effect: EnsureDemandEffect,
    pub lease: DemandLease,
}

/// The result of passively renewing an existing demand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenewDemandResult {
    Renewed(DemandLease),
    Missing,
    Expired,
}
