//! Per-operation publisher wire arguments and validated results.

use super::policy::{
    AttemptState, PublicationState, ResultValidationError, deserialize_omitted_option,
    validate_attempt_timing, validate_lease_timing, validate_live_publication_state,
};
use crate::{
    AbsolutePath, AcquisitionAttemptHandle, BindingRevision, LeaseHandle, ProjectInstanceId,
    RebindAttemptHandle, SemanticOrigin, ServiceName,
};
use serde::{Deserialize, Deserializer, Serialize};

/// Arguments for `begin_acquisition`.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginAcquisitionArguments {
    /// Daemon-observed ambient instance carried as an identity fence.
    pub expected_project_instance_id: ProjectInstanceId,
    /// Absolute routing hint independently resolved by the daemon.
    pub project_locator: AbsolutePath,
    /// Exact declared published service name.
    pub service_name: ServiceName,
    /// Explicit compare-and-swap replacement of a terminal attempt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_omitted_option"
    )]
    pub replace_terminal_attempt_handle: Option<AcquisitionAttemptHandle>,
}

/// Result of `begin_acquisition`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BeginAcquisitionResult {
    /// Current server-issued attempt.
    acquisition_attempt_handle: AcquisitionAttemptHandle,
    /// Independently resolved project-instance identity.
    expected_project_instance_id: ProjectInstanceId,
    /// Exact primary semantic origin the caller must install.
    origin: SemanticOrigin,
    /// Remaining attempt lifetime.
    attempt_expires_in_ms: u64,
    /// Current attempt execution state.
    attempt_state: AttemptState,
}

impl BeginAcquisitionResult {
    /// Construct a result with a live version-1 acquisition attempt lifetime.
    ///
    /// # Errors
    ///
    /// Returns [`ResultValidationError`] when the remaining attempt lifetime is
    /// outside the version-1 bound.
    pub fn new(
        acquisition_attempt_handle: AcquisitionAttemptHandle,
        expected_project_instance_id: ProjectInstanceId,
        origin: SemanticOrigin,
        attempt_expires_in_ms: u64,
        attempt_state: AttemptState,
    ) -> Result<Self, ResultValidationError> {
        validate_attempt_timing(attempt_expires_in_ms)?;
        Ok(Self {
            acquisition_attempt_handle,
            expected_project_instance_id,
            origin,
            attempt_expires_in_ms,
            attempt_state,
        })
    }

    /// Current server-issued attempt.
    #[must_use]
    pub const fn acquisition_attempt_handle(&self) -> &AcquisitionAttemptHandle {
        &self.acquisition_attempt_handle
    }

    /// Independently resolved project-instance identity.
    #[must_use]
    pub const fn expected_project_instance_id(&self) -> ProjectInstanceId {
        self.expected_project_instance_id
    }

    /// Exact primary semantic origin the caller must install.
    #[must_use]
    pub const fn origin(&self) -> &SemanticOrigin {
        &self.origin
    }

    /// Remaining attempt lifetime.
    #[must_use]
    pub const fn attempt_expires_in_ms(&self) -> u64 {
        self.attempt_expires_in_ms
    }

    /// Current attempt execution state.
    #[must_use]
    pub const fn attempt_state(&self) -> AttemptState {
        self.attempt_state
    }
}

impl<'de> Deserialize<'de> for BeginAcquisitionResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            acquisition_attempt_handle: AcquisitionAttemptHandle,
            expected_project_instance_id: ProjectInstanceId,
            origin: SemanticOrigin,
            attempt_expires_in_ms: u64,
            attempt_state: AttemptState,
        }

        let raw = Raw::deserialize(deserializer)?;
        Self::new(
            raw.acquisition_attempt_handle,
            raw.expected_project_instance_id,
            raw.origin,
            raw.attempt_expires_in_ms,
            raw.attempt_state,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Arguments for `acquire`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcquireArguments {
    /// Current server-issued acquisition attempt.
    pub acquisition_attempt_handle: AcquisitionAttemptHandle,
    /// Caller assertion that the exact origin was installed.
    pub acknowledged_origin: SemanticOrigin,
}

/// Result of `acquire`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AcquireResult {
    /// Opaque authority for the installed lease.
    lease_handle: LeaseHandle,
    /// Publisher-private current binding revision.
    binding_revision: BindingRevision,
    /// Exact current semantic origin.
    origin: SemanticOrigin,
    /// Relative target for conservative renewal scheduling.
    renew_after_ms: u64,
    /// True remaining lease lifetime at serialization.
    expires_in_ms: u64,
    /// Privacy-safe current publication state.
    publication_state: PublicationState,
}

impl AcquireResult {
    /// Construct a successful lease acquisition with valid relative timing.
    ///
    /// # Errors
    ///
    /// Returns [`ResultValidationError`] unless this is binding revision `1`
    /// with a live publication state and valid version-1 lease timing.
    pub fn new(
        lease_handle: LeaseHandle,
        binding_revision: BindingRevision,
        origin: SemanticOrigin,
        renew_after_ms: u64,
        expires_in_ms: u64,
        publication_state: PublicationState,
    ) -> Result<Self, ResultValidationError> {
        if binding_revision.get() != 1 {
            return Err(ResultValidationError::InitialBindingRevision {
                actual: binding_revision.get(),
            });
        }
        validate_live_publication_state(publication_state)?;
        validate_lease_timing(renew_after_ms, expires_in_ms)?;
        Ok(Self {
            lease_handle,
            binding_revision,
            origin,
            renew_after_ms,
            expires_in_ms,
            publication_state,
        })
    }

    /// Opaque authority for the installed lease.
    #[must_use]
    pub const fn lease_handle(&self) -> &LeaseHandle {
        &self.lease_handle
    }

    /// Publisher-private current binding revision.
    #[must_use]
    pub const fn binding_revision(&self) -> BindingRevision {
        self.binding_revision
    }

    /// Exact current semantic origin.
    #[must_use]
    pub const fn origin(&self) -> &SemanticOrigin {
        &self.origin
    }

    /// Relative target for conservative renewal scheduling.
    #[must_use]
    pub const fn renew_after_ms(&self) -> u64 {
        self.renew_after_ms
    }

    /// True remaining lease lifetime at serialization.
    #[must_use]
    pub const fn expires_in_ms(&self) -> u64 {
        self.expires_in_ms
    }

    /// Privacy-safe current publication state.
    #[must_use]
    pub const fn publication_state(&self) -> PublicationState {
        self.publication_state
    }
}

impl<'de> Deserialize<'de> for AcquireResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            lease_handle: LeaseHandle,
            binding_revision: BindingRevision,
            origin: SemanticOrigin,
            renew_after_ms: u64,
            expires_in_ms: u64,
            publication_state: PublicationState,
        }

        let raw = Raw::deserialize(deserializer)?;
        Self::new(
            raw.lease_handle,
            raw.binding_revision,
            raw.origin,
            raw.renew_after_ms,
            raw.expires_in_ms,
            raw.publication_state,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Arguments for `renew`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewArguments {
    /// Exact current lease authority.
    pub lease_handle: LeaseHandle,
}

/// Result of `renew`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RenewResult {
    /// Current binding revision, unchanged by renewal.
    binding_revision: BindingRevision,
    /// Relative target for conservative renewal scheduling.
    renew_after_ms: u64,
    /// True remaining lease lifetime at serialization.
    expires_in_ms: u64,
    /// Privacy-safe current publication state.
    publication_state: PublicationState,
}

impl RenewResult {
    /// Construct a successful lease renewal with valid relative timing.
    ///
    /// # Errors
    ///
    /// Returns [`ResultValidationError`] unless the result has a live
    /// publication state and valid version-1 lease timing.
    pub fn new(
        binding_revision: BindingRevision,
        renew_after_ms: u64,
        expires_in_ms: u64,
        publication_state: PublicationState,
    ) -> Result<Self, ResultValidationError> {
        validate_live_publication_state(publication_state)?;
        validate_lease_timing(renew_after_ms, expires_in_ms)?;
        Ok(Self {
            binding_revision,
            renew_after_ms,
            expires_in_ms,
            publication_state,
        })
    }

    /// Current binding revision, unchanged by renewal.
    #[must_use]
    pub const fn binding_revision(&self) -> BindingRevision {
        self.binding_revision
    }

    /// Relative target for conservative renewal scheduling.
    #[must_use]
    pub const fn renew_after_ms(&self) -> u64 {
        self.renew_after_ms
    }

    /// True remaining lease lifetime at serialization.
    #[must_use]
    pub const fn expires_in_ms(&self) -> u64 {
        self.expires_in_ms
    }

    /// Privacy-safe current publication state.
    #[must_use]
    pub const fn publication_state(&self) -> PublicationState {
        self.publication_state
    }
}

impl<'de> Deserialize<'de> for RenewResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            binding_revision: BindingRevision,
            renew_after_ms: u64,
            expires_in_ms: u64,
            publication_state: PublicationState,
        }

        let raw = Raw::deserialize(deserializer)?;
        Self::new(
            raw.binding_revision,
            raw.renew_after_ms,
            raw.expires_in_ms,
            raw.publication_state,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Arguments for `begin_rebind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginRebindArguments {
    /// Exact current lease authority.
    pub lease_handle: LeaseHandle,
    /// Compare-and-swap binding revision fence.
    pub expected_binding_revision: BindingRevision,
    /// Explicit compare-and-swap replacement of a terminal attempt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_omitted_option"
    )]
    pub replace_terminal_attempt_handle: Option<RebindAttemptHandle>,
}

/// Result of `begin_rebind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BeginRebindResult {
    /// Current server-issued rebind attempt.
    rebind_attempt_handle: RebindAttemptHandle,
    /// Exact current semantic origin the candidate must install.
    origin: SemanticOrigin,
    /// Remaining attempt lifetime.
    attempt_expires_in_ms: u64,
    /// Current attempt execution state.
    attempt_state: AttemptState,
}

impl BeginRebindResult {
    /// Construct a result with a live version-1 rebind attempt lifetime.
    ///
    /// # Errors
    ///
    /// Returns [`ResultValidationError`] when the remaining attempt lifetime is
    /// outside the version-1 bound.
    pub fn new(
        rebind_attempt_handle: RebindAttemptHandle,
        origin: SemanticOrigin,
        attempt_expires_in_ms: u64,
        attempt_state: AttemptState,
    ) -> Result<Self, ResultValidationError> {
        validate_attempt_timing(attempt_expires_in_ms)?;
        Ok(Self {
            rebind_attempt_handle,
            origin,
            attempt_expires_in_ms,
            attempt_state,
        })
    }

    /// Current server-issued rebind attempt.
    #[must_use]
    pub const fn rebind_attempt_handle(&self) -> &RebindAttemptHandle {
        &self.rebind_attempt_handle
    }

    /// Exact current semantic origin the candidate must install.
    #[must_use]
    pub const fn origin(&self) -> &SemanticOrigin {
        &self.origin
    }

    /// Remaining attempt lifetime.
    #[must_use]
    pub const fn attempt_expires_in_ms(&self) -> u64 {
        self.attempt_expires_in_ms
    }

    /// Current attempt execution state.
    #[must_use]
    pub const fn attempt_state(&self) -> AttemptState {
        self.attempt_state
    }
}

impl<'de> Deserialize<'de> for BeginRebindResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            rebind_attempt_handle: RebindAttemptHandle,
            origin: SemanticOrigin,
            attempt_expires_in_ms: u64,
            attempt_state: AttemptState,
        }

        let raw = Raw::deserialize(deserializer)?;
        Self::new(
            raw.rebind_attempt_handle,
            raw.origin,
            raw.attempt_expires_in_ms,
            raw.attempt_state,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Arguments for `rebind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RebindArguments {
    /// Current server-issued rebind attempt.
    pub rebind_attempt_handle: RebindAttemptHandle,
    /// Caller assertion that the exact origin was installed.
    pub acknowledged_origin: SemanticOrigin,
}

/// Result of `rebind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RebindResult {
    /// Opaque authority for the unchanged lease.
    lease_handle: LeaseHandle,
    /// Newly installed binding revision.
    binding_revision: BindingRevision,
    /// Exact current semantic origin.
    origin: SemanticOrigin,
    /// Relative target for conservative renewal scheduling.
    renew_after_ms: u64,
    /// True remaining lease lifetime at serialization.
    expires_in_ms: u64,
    /// Privacy-safe current publication state.
    publication_state: PublicationState,
}

impl RebindResult {
    /// Construct a successful lease rebind with valid relative timing.
    ///
    /// # Errors
    ///
    /// Returns [`ResultValidationError`] unless the result has a live
    /// publication state and valid version-1 lease timing.
    pub fn new(
        lease_handle: LeaseHandle,
        binding_revision: BindingRevision,
        origin: SemanticOrigin,
        renew_after_ms: u64,
        expires_in_ms: u64,
        publication_state: PublicationState,
    ) -> Result<Self, ResultValidationError> {
        validate_live_publication_state(publication_state)?;
        validate_lease_timing(renew_after_ms, expires_in_ms)?;
        Ok(Self {
            lease_handle,
            binding_revision,
            origin,
            renew_after_ms,
            expires_in_ms,
            publication_state,
        })
    }

    /// Opaque authority for the unchanged lease.
    #[must_use]
    pub const fn lease_handle(&self) -> &LeaseHandle {
        &self.lease_handle
    }

    /// Newly installed binding revision.
    #[must_use]
    pub const fn binding_revision(&self) -> BindingRevision {
        self.binding_revision
    }

    /// Exact current semantic origin.
    #[must_use]
    pub const fn origin(&self) -> &SemanticOrigin {
        &self.origin
    }

    /// Relative target for conservative renewal scheduling.
    #[must_use]
    pub const fn renew_after_ms(&self) -> u64 {
        self.renew_after_ms
    }

    /// True remaining lease lifetime at serialization.
    #[must_use]
    pub const fn expires_in_ms(&self) -> u64 {
        self.expires_in_ms
    }

    /// Privacy-safe current publication state.
    #[must_use]
    pub const fn publication_state(&self) -> PublicationState {
        self.publication_state
    }
}

impl<'de> Deserialize<'de> for RebindResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            lease_handle: LeaseHandle,
            binding_revision: BindingRevision,
            origin: SemanticOrigin,
            renew_after_ms: u64,
            expires_in_ms: u64,
            publication_state: PublicationState,
        }

        let raw = Raw::deserialize(deserializer)?;
        Self::new(
            raw.lease_handle,
            raw.binding_revision,
            raw.origin,
            raw.renew_after_ms,
            raw.expires_in_ms,
            raw.publication_state,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Arguments for `wait_ready`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitReadyArguments {
    /// Exact current lease authority.
    pub lease_handle: LeaseHandle,
    /// Exact binding revision whose route authorization is awaited.
    pub expected_binding_revision: BindingRevision,
}

/// Successful result of `wait_ready`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitReadyResult {
    /// Exact ready binding revision.
    pub binding_revision: BindingRevision,
    /// Exact current semantic origin.
    pub origin: SemanticOrigin,
    /// A successful wait can only serialize `ready`.
    pub publication_state: ReadyState,
}

/// The only publication state accepted in a successful readiness result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadyState {
    /// The exact binding has current route authorization.
    Ready,
}

/// Arguments for `release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseArguments {
    /// Exact current lease authority.
    pub lease_handle: LeaseHandle,
}

/// Successful result of `release`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReleaseResult {
    /// Always true for a successful release.
    released: bool,
}

impl ReleaseResult {
    /// Construct the only valid success value.
    #[must_use]
    pub const fn released() -> Self {
        Self { released: true }
    }

    /// Return the fixed successful value.
    #[must_use]
    pub const fn is_released(self) -> bool {
        self.released
    }
}

impl<'de> Deserialize<'de> for ReleaseResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            released: bool,
        }
        let raw = Raw::deserialize(deserializer)?;
        if !raw.released {
            return Err(serde::de::Error::custom(
                "a successful release result must set released to true",
            ));
        }
        Ok(Self::released())
    }
}
