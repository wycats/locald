//! Typed wire messages for the dedicated locald publisher protocol.

mod envelope;
mod operations;
mod policy;
#[cfg(test)]
mod tests;

/// Version implemented by this crate.
pub const PROTOCOL_VERSION: u32 = 1;
/// Maximum JSON body accepted by either framed direction.
pub const MAX_FRAME_JSON_BYTES: usize = 65_536;
/// First-use preparation deadline.
pub const PREPARATION_TIMEOUT_MS: u64 = 60_000;
/// Acquisition and rebind attempt lifetime.
pub const ATTEMPT_TTL_MS: u64 = 15_000;
/// Publisher lease lifetime.
pub const LEASE_TTL_MS: u64 = 30_000;
/// Normal client renewal target.
pub const RENEW_TARGET_MS: u64 = 10_000;
/// Maximum duration of one readiness wait.
pub const WAIT_TIMEOUT_MS: u64 = 30_000;
/// Maximum time to deliver a request frame.
pub const FRAME_TIMEOUT_MS: u64 = 5_000;
/// Fixed transport-only audit-token proof inserted after the request prelude on macOS.
pub const MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES: usize = 32;
/// Setup-owned installation-record filename under locald's standard data directory.
pub const INSTALLATION_RECORD_NAME: &str = "publisher-installation-v1.json";
/// Maximum setup-owned installation-record size.
pub const INSTALLATION_RECORD_MAX_BYTES: usize = 4_096;
/// Exact ordinary daemon socket advertised by a version-1 standard installation.
pub const STANDARD_COMMAND_SOCKET: &str = "/tmp/locald.sock";
/// Publisher socket path relative to the selected locald data directory.
pub const PUBLISHER_SOCKET_RELATIVE_PATH: &str = "run/publisher-v1.sock";

pub use envelope::{PublisherRequest, RequestEnvelope, ResponseEnvelope, ResponsePayload};
pub use operations::{
    AcquireArguments, AcquireResult, BeginAcquisitionArguments, BeginAcquisitionResult,
    BeginRebindArguments, BeginRebindResult, ReadyState, RebindArguments, RebindResult,
    ReleaseArguments, ReleaseResult, RenewArguments, RenewResult, WaitReadyArguments,
    WaitReadyResult,
};
pub use policy::{
    AttemptState, InstallationRecord, PublicationState, PublishedEndpointProtocolInfo,
    ResultValidationError,
};
