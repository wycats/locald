//! Publication policy, installation record, shared state enums, and timing/serde validation helpers.

use super::{
    ATTEMPT_TTL_MS, FRAME_TIMEOUT_MS, LEASE_TTL_MS, PREPARATION_TIMEOUT_MS, PROTOCOL_VERSION,
    RENEW_TARGET_MS, STANDARD_COMMAND_SOCKET, WAIT_TIMEOUT_MS,
};
use crate::{AbsolutePath, DaemonEpoch, ScalarError};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use thiserror::Error;

/// Authenticated ordinary-IPC discovery result for the publisher socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PublishedEndpointProtocolInfo {
    /// Wire version accepted on the dedicated socket.
    protocol_version: u32,
    /// Random daemon-lifetime epoch.
    daemon_epoch: DaemonEpoch,
    /// Exact daemon-selected publisher socket path.
    publisher_socket: AbsolutePath,
    /// First-use preparation bound.
    preparation_timeout_ms: u64,
    /// Acquisition and rebind attempt lifetime.
    attempt_ttl_ms: u64,
    /// Publisher lease lifetime.
    lease_ttl_ms: u64,
    /// Normal publisher renewal target.
    renew_target_ms: u64,
    /// Maximum duration of one readiness wait.
    wait_timeout_ms: u64,
    /// Maximum frame-delivery time.
    frame_timeout_ms: u64,
}

impl PublishedEndpointProtocolInfo {
    /// Construct the only valid version-1 policy around daemon-selected authority.
    #[must_use]
    pub const fn v1(daemon_epoch: DaemonEpoch, publisher_socket: AbsolutePath) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            daemon_epoch,
            publisher_socket,
            preparation_timeout_ms: PREPARATION_TIMEOUT_MS,
            attempt_ttl_ms: ATTEMPT_TTL_MS,
            lease_ttl_ms: LEASE_TTL_MS,
            renew_target_ms: RENEW_TARGET_MS,
            wait_timeout_ms: WAIT_TIMEOUT_MS,
            frame_timeout_ms: FRAME_TIMEOUT_MS,
        }
    }

    /// Exact protocol version.
    #[must_use]
    pub const fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    /// Current random daemon epoch.
    #[must_use]
    pub const fn daemon_epoch(&self) -> &DaemonEpoch {
        &self.daemon_epoch
    }

    /// Exact dedicated publisher socket selected by the daemon.
    #[must_use]
    pub const fn publisher_socket(&self) -> &AbsolutePath {
        &self.publisher_socket
    }

    /// First-use preparation timeout in milliseconds.
    #[must_use]
    pub const fn preparation_timeout_ms(&self) -> u64 {
        self.preparation_timeout_ms
    }

    /// Attempt TTL in milliseconds.
    #[must_use]
    pub const fn attempt_ttl_ms(&self) -> u64 {
        self.attempt_ttl_ms
    }

    /// Lease TTL in milliseconds.
    #[must_use]
    pub const fn lease_ttl_ms(&self) -> u64 {
        self.lease_ttl_ms
    }

    /// Normal renewal target in milliseconds.
    #[must_use]
    pub const fn renew_target_ms(&self) -> u64 {
        self.renew_target_ms
    }

    /// Readiness wait timeout in milliseconds.
    #[must_use]
    pub const fn wait_timeout_ms(&self) -> u64 {
        self.wait_timeout_ms
    }

    /// Request-frame timeout in milliseconds.
    #[must_use]
    pub const fn frame_timeout_ms(&self) -> u64 {
        self.frame_timeout_ms
    }

    /// Validate the complete fixed version-1 policy.
    ///
    /// # Errors
    ///
    /// Returns [`ScalarError`] when any advertised value differs from the
    /// fixed version-1 protocol policy.
    pub fn validate(&self) -> Result<(), ScalarError> {
        check_policy(
            "protocol_version",
            u64::from(PROTOCOL_VERSION),
            u64::from(self.protocol_version),
        )?;
        check_policy(
            "preparation_timeout_ms",
            PREPARATION_TIMEOUT_MS,
            self.preparation_timeout_ms,
        )?;
        check_policy("attempt_ttl_ms", ATTEMPT_TTL_MS, self.attempt_ttl_ms)?;
        check_policy("lease_ttl_ms", LEASE_TTL_MS, self.lease_ttl_ms)?;
        check_policy("renew_target_ms", RENEW_TARGET_MS, self.renew_target_ms)?;
        check_policy("wait_timeout_ms", WAIT_TIMEOUT_MS, self.wait_timeout_ms)?;
        check_policy("frame_timeout_ms", FRAME_TIMEOUT_MS, self.frame_timeout_ms)?;
        Ok(())
    }
}

const fn check_policy(field: &'static str, expected: u64, actual: u64) -> Result<(), ScalarError> {
    if expected == actual {
        Ok(())
    } else {
        Err(ScalarError::InvalidProtocolPolicy {
            field,
            expected,
            actual,
        })
    }
}

impl<'de> Deserialize<'de> for PublishedEndpointProtocolInfo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            protocol_version: u32,
            daemon_epoch: DaemonEpoch,
            publisher_socket: AbsolutePath,
            preparation_timeout_ms: u64,
            attempt_ttl_ms: u64,
            lease_ttl_ms: u64,
            renew_target_ms: u64,
            wait_timeout_ms: u64,
            frame_timeout_ms: u64,
        }

        let raw = Raw::deserialize(deserializer)?;
        let info = Self {
            protocol_version: raw.protocol_version,
            daemon_epoch: raw.daemon_epoch,
            publisher_socket: raw.publisher_socket,
            preparation_timeout_ms: raw.preparation_timeout_ms,
            attempt_ttl_ms: raw.attempt_ttl_ms,
            lease_ttl_ms: raw.lease_ttl_ms,
            renew_target_ms: raw.renew_target_ms,
            wait_timeout_ms: raw.wait_timeout_ms,
            frame_timeout_ms: raw.frame_timeout_ms,
        };
        info.validate().map_err(serde::de::Error::custom)?;
        Ok(info)
    }
}

/// Setup-owned installation discovery record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallationRecord {
    /// Record schema version. Version 1 is the only supported value.
    schema_version: u32,
    /// Publisher protocol version advertised by setup.
    publisher_protocol_version: u32,
    /// Ordinary authenticated daemon command socket.
    command_socket: AbsolutePath,
}

impl InstallationRecord {
    /// Construct the exact standard version-1 record.
    ///
    /// # Errors
    ///
    /// Returns [`ScalarError`] if the compiled standard command-socket path
    /// does not satisfy the protocol's absolute-path invariant.
    pub fn v1() -> Result<Self, ScalarError> {
        Ok(Self {
            schema_version: 1,
            publisher_protocol_version: PROTOCOL_VERSION,
            command_socket: AbsolutePath::parse(STANDARD_COMMAND_SOCKET)?,
        })
    }

    /// Record schema version.
    #[must_use]
    pub const fn schema_version(&self) -> u32 {
        self.schema_version
    }

    /// Advertised publisher protocol version.
    #[must_use]
    pub const fn publisher_protocol_version(&self) -> u32 {
        self.publisher_protocol_version
    }

    /// Exact standard command socket.
    #[must_use]
    pub const fn command_socket(&self) -> &AbsolutePath {
        &self.command_socket
    }

    /// Verify the exact version-1 record contract.
    ///
    /// # Errors
    ///
    /// Returns [`ScalarError`] when the record selects another schema or
    /// protocol version, or names a nonstandard command socket.
    pub fn validate(&self) -> Result<(), ScalarError> {
        check_policy("schema_version", 1, u64::from(self.schema_version))?;
        check_policy(
            "publisher_protocol_version",
            u64::from(PROTOCOL_VERSION),
            u64::from(self.publisher_protocol_version),
        )?;
        if self.command_socket.as_str() != STANDARD_COMMAND_SOCKET {
            return Err(ScalarError::InvalidInstallationCommandSocket);
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for InstallationRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            schema_version: u32,
            publisher_protocol_version: u32,
            command_socket: AbsolutePath,
        }

        let raw = Raw::deserialize(deserializer)?;
        let record = Self {
            schema_version: raw.schema_version,
            publisher_protocol_version: raw.publisher_protocol_version,
            command_socket: raw.command_socket,
        };
        record.validate().map_err(serde::de::Error::custom)?;
        Ok(record)
    }
}

/// State of one server-issued acquisition or rebind attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    /// The attempt is available for its first capability-bearing request.
    Pending,
    /// An exact request is currently executing.
    InFlight,
    /// The attempt has one bounded terminal result available for exact replay.
    Terminal,
}

/// Privacy-safe publication state vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PublicationState {
    /// The declaration exists without a publisher lease.
    WaitingForPublisher,
    /// A current binding is being checked.
    CheckingEndpoint,
    /// The current binding failed its HTTP policy.
    EndpointUnhealthy,
    /// The exact current binding has route authorization.
    Ready,
    /// Project pause suppresses the route.
    RoutePaused,
    /// The physical project instance is missing.
    InstanceMissing,
}

/// A successful result that violates the version-1 authority or timing contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ResultValidationError {
    /// Initial acquisition must install the first binding generation.
    #[error("initial acquisition binding_revision must be 1, got {actual}")]
    InitialBindingRevision {
        /// Rejected initial binding revision.
        actual: u64,
    },
    /// A successful lease operation returned a state that has no live lease.
    #[error("successful lease result cannot have publication_state {state}")]
    InactivePublicationState {
        /// Rejected unavailable publication state.
        state: PublicationState,
    },
    /// A server-issued attempt was already expired or exceeded its fixed TTL.
    #[error("attempt_expires_in_ms must be between 1 and {maximum} inclusive, got {actual}")]
    AttemptExpiresInOutOfRange {
        /// Rejected remaining lifetime.
        actual: u64,
        /// Fixed version-1 maximum.
        maximum: u64,
    },
    /// A lease was already expired or exceeded its fixed TTL.
    #[error("expires_in_ms must be between 1 and {maximum} inclusive, got {actual}")]
    LeaseExpiresInOutOfRange {
        /// Rejected remaining lifetime.
        actual: u64,
        /// Fixed version-1 maximum.
        maximum: u64,
    },
    /// A response asked the publisher to wait beyond the fixed renewal target.
    #[error("renew_after_ms must be at most {maximum}, got {actual}")]
    RenewAfterExceedsTarget {
        /// Rejected renewal delay.
        actual: u64,
        /// Fixed version-1 maximum.
        maximum: u64,
    },
    /// A response scheduled renewal after the advertised lease expiry.
    #[error("renew_after_ms ({renew_after_ms}) must not exceed expires_in_ms ({expires_in_ms})")]
    RenewAfterExceedsExpiry {
        /// Rejected renewal delay.
        renew_after_ms: u64,
        /// Advertised remaining lease lifetime.
        expires_in_ms: u64,
    },
}

pub(super) fn validate_attempt_timing(
    attempt_expires_in_ms: u64,
) -> Result<(), ResultValidationError> {
    if (1..=ATTEMPT_TTL_MS).contains(&attempt_expires_in_ms) {
        Ok(())
    } else {
        Err(ResultValidationError::AttemptExpiresInOutOfRange {
            actual: attempt_expires_in_ms,
            maximum: ATTEMPT_TTL_MS,
        })
    }
}

pub(super) fn validate_lease_timing(
    renew_after_ms: u64,
    expires_in_ms: u64,
) -> Result<(), ResultValidationError> {
    if !(1..=LEASE_TTL_MS).contains(&expires_in_ms) {
        return Err(ResultValidationError::LeaseExpiresInOutOfRange {
            actual: expires_in_ms,
            maximum: LEASE_TTL_MS,
        });
    }
    if renew_after_ms > RENEW_TARGET_MS {
        return Err(ResultValidationError::RenewAfterExceedsTarget {
            actual: renew_after_ms,
            maximum: RENEW_TARGET_MS,
        });
    }
    if renew_after_ms > expires_in_ms {
        return Err(ResultValidationError::RenewAfterExceedsExpiry {
            renew_after_ms,
            expires_in_ms,
        });
    }
    Ok(())
}

pub(super) const fn validate_live_publication_state(
    publication_state: PublicationState,
) -> Result<(), ResultValidationError> {
    match publication_state {
        PublicationState::WaitingForPublisher | PublicationState::InstanceMissing => {
            Err(ResultValidationError::InactivePublicationState {
                state: publication_state,
            })
        }
        PublicationState::CheckingEndpoint
        | PublicationState::EndpointUnhealthy
        | PublicationState::Ready
        | PublicationState::RoutePaused => Ok(()),
    }
}

pub(super) fn deserialize_omitted_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

pub(super) fn deserialize_raw_arguments<T, E>(value: &serde_json::value::RawValue) -> Result<T, E>
where
    T: DeserializeOwned,
    E: serde::de::Error,
{
    serde_json::from_str(value.get()).map_err(E::custom)
}

impl fmt::Display for PublicationState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::WaitingForPublisher => "waiting_for_publisher",
            Self::CheckingEndpoint => "checking_endpoint",
            Self::EndpointUnhealthy => "endpoint_unhealthy",
            Self::Ready => "ready",
            Self::RoutePaused => "route_paused",
            Self::InstanceMissing => "instance_missing",
        };
        formatter.write_str(value)
    }
}
