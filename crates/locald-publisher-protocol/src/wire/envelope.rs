//! Framed request/response envelopes and tagged operation dispatch.

use super::PROTOCOL_VERSION;
use super::operations::{
    AcquireArguments, BeginAcquisitionArguments, BeginRebindArguments, RebindArguments,
    ReleaseArguments, RenewArguments, WaitReadyArguments,
};
use super::policy::deserialize_raw_arguments;
use crate::{DaemonEpoch, ProtocolError};
use serde::de::DeserializeOwned;
use serde::ser::SerializeStruct as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// One of the seven exact version-1 requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublisherRequest {
    /// Prepare a published-service acquisition.
    BeginAcquisition(BeginAcquisitionArguments),
    /// Install a listener capability and acquire a lease.
    Acquire(AcquireArguments),
    /// Renew a live lease.
    Renew(RenewArguments),
    /// Prepare a compare-and-swap rebind.
    BeginRebind(BeginRebindArguments),
    /// Validate and install a candidate listener capability.
    Rebind(RebindArguments),
    /// Wait for exact route authorization.
    WaitReady(WaitReadyArguments),
    /// Release a live lease.
    Release(ReleaseArguments),
}

impl PublisherRequest {
    /// Return the stable operation string.
    #[must_use]
    pub const fn operation(&self) -> &'static str {
        match self {
            Self::BeginAcquisition(_) => "begin_acquisition",
            Self::Acquire(_) => "acquire",
            Self::Renew(_) => "renew",
            Self::BeginRebind(_) => "begin_rebind",
            Self::Rebind(_) => "rebind",
            Self::WaitReady(_) => "wait_ready",
            Self::Release(_) => "release",
        }
    }

    /// Whether the first frame byte must carry exactly one listener descriptor.
    #[must_use]
    pub const fn requires_listener_descriptor(&self) -> bool {
        matches!(self, Self::Acquire(_) | Self::Rebind(_))
    }
}

/// Strict versioned request envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestEnvelope {
    /// Protocol version echoed by the caller.
    protocol_version: u32,
    /// Daemon lifetime observed through authenticated discovery.
    daemon_epoch: DaemonEpoch,
    /// Exact operation and arguments.
    request: PublisherRequest,
}

impl RequestEnvelope {
    /// Construct a version-1 request.
    #[must_use]
    pub const fn v1(daemon_epoch: DaemonEpoch, request: PublisherRequest) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            daemon_epoch,
            request,
        }
    }

    /// Exact wire version.
    #[must_use]
    pub const fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    /// Daemon lifetime named by this request.
    #[must_use]
    pub const fn daemon_epoch(&self) -> &DaemonEpoch {
        &self.daemon_epoch
    }

    /// Exact typed operation.
    #[must_use]
    pub const fn request(&self) -> &PublisherRequest {
        &self.request
    }

    /// Consume the envelope into its exact operation.
    #[must_use]
    pub fn into_request(self) -> PublisherRequest {
        self.request
    }
}

impl Serialize for RequestEnvelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("RequestEnvelope", 4)?;
        state.serialize_field("protocol_version", &self.protocol_version)?;
        state.serialize_field("daemon_epoch", &self.daemon_epoch)?;
        state.serialize_field("operation", self.request.operation())?;
        match &self.request {
            PublisherRequest::BeginAcquisition(arguments) => {
                state.serialize_field("arguments", arguments)?;
            }
            PublisherRequest::Acquire(arguments) => {
                state.serialize_field("arguments", arguments)?;
            }
            PublisherRequest::Renew(arguments) => state.serialize_field("arguments", arguments)?,
            PublisherRequest::BeginRebind(arguments) => {
                state.serialize_field("arguments", arguments)?;
            }
            PublisherRequest::Rebind(arguments) => state.serialize_field("arguments", arguments)?,
            PublisherRequest::WaitReady(arguments) => {
                state.serialize_field("arguments", arguments)?;
            }
            PublisherRequest::Release(arguments) => {
                state.serialize_field("arguments", arguments)?;
            }
        }
        state.end()
    }
}

impl<'de> Deserialize<'de> for RequestEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            protocol_version: u32,
            daemon_epoch: DaemonEpoch,
            operation: String,
            arguments: Box<serde_json::value::RawValue>,
        }

        let raw = Raw::deserialize(deserializer)?;
        if raw.protocol_version != PROTOCOL_VERSION {
            return Err(serde::de::Error::custom(format!(
                "unsupported publisher protocol version {}",
                raw.protocol_version
            )));
        }
        let request = match raw.operation.as_str() {
            "begin_acquisition" => {
                PublisherRequest::BeginAcquisition(deserialize_raw_arguments::<
                    BeginAcquisitionArguments,
                    D::Error,
                >(&raw.arguments)?)
            }
            "acquire" => PublisherRequest::Acquire(deserialize_raw_arguments::<
                AcquireArguments,
                D::Error,
            >(&raw.arguments)?),
            "renew" => PublisherRequest::Renew(deserialize_raw_arguments::<
                RenewArguments,
                D::Error,
            >(&raw.arguments)?),
            "begin_rebind" => PublisherRequest::BeginRebind(deserialize_raw_arguments::<
                BeginRebindArguments,
                D::Error,
            >(&raw.arguments)?),
            "rebind" => PublisherRequest::Rebind(deserialize_raw_arguments::<
                RebindArguments,
                D::Error,
            >(&raw.arguments)?),
            "wait_ready" => PublisherRequest::WaitReady(deserialize_raw_arguments::<
                WaitReadyArguments,
                D::Error,
            >(&raw.arguments)?),
            "release" => PublisherRequest::Release(deserialize_raw_arguments::<
                ReleaseArguments,
                D::Error,
            >(&raw.arguments)?),
            other => {
                return Err(serde::de::Error::custom(format!(
                    "unknown publisher operation `{other}`"
                )));
            }
        };
        Ok(Self {
            protocol_version: raw.protocol_version,
            daemon_epoch: raw.daemon_epoch,
            request,
        })
    }
}

/// Exact success or error payload in a publisher response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponsePayload<R> {
    /// Operation-specific success result.
    Ok(R),
    /// Structured stable error.
    Error(ProtocolError),
}

/// Strict versioned response envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseEnvelope<R> {
    /// Protocol version selected by the daemon.
    protocol_version: u32,
    /// Current daemon lifetime.
    daemon_epoch: DaemonEpoch,
    /// Success or error payload.
    payload: ResponsePayload<R>,
}

impl<R> ResponseEnvelope<R> {
    /// Construct a version-1 success response.
    pub const fn success(daemon_epoch: DaemonEpoch, result: R) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            daemon_epoch,
            payload: ResponsePayload::Ok(result),
        }
    }

    /// Construct a version-1 error response.
    pub const fn error(daemon_epoch: DaemonEpoch, error: ProtocolError) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            daemon_epoch,
            payload: ResponsePayload::Error(error),
        }
    }

    /// Convert the payload into an ordinary result.
    ///
    /// # Errors
    ///
    /// Returns the structured [`ProtocolError`] carried by an error response.
    pub fn into_result(self) -> Result<R, ProtocolError> {
        match self.payload {
            ResponsePayload::Ok(result) => Ok(result),
            ResponsePayload::Error(error) => Err(error),
        }
    }

    /// Exact wire version.
    #[must_use]
    pub const fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    /// Daemon lifetime that produced this response.
    #[must_use]
    pub const fn daemon_epoch(&self) -> &DaemonEpoch {
        &self.daemon_epoch
    }

    /// Borrow the exact success or error payload.
    #[must_use]
    pub const fn payload(&self) -> &ResponsePayload<R> {
        &self.payload
    }
}

impl<R: Serialize> Serialize for ResponseEnvelope<R> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("ResponseEnvelope", 4)?;
        state.serialize_field("protocol_version", &self.protocol_version)?;
        state.serialize_field("daemon_epoch", &self.daemon_epoch)?;
        match &self.payload {
            ResponsePayload::Ok(result) => {
                state.serialize_field("status", "ok")?;
                state.serialize_field("result", result)?;
            }
            ResponsePayload::Error(error) => {
                state.serialize_field("status", "error")?;
                state.serialize_field("error", error)?;
            }
        }
        state.end()
    }
}

impl<'de, R> Deserialize<'de> for ResponseEnvelope<R>
where
    R: DeserializeOwned,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            protocol_version: u32,
            daemon_epoch: DaemonEpoch,
            status: String,
            #[serde(default)]
            result: Presence<Box<serde_json::value::RawValue>>,
            #[serde(default)]
            error: Presence<ProtocolError>,
        }

        let raw = Raw::deserialize(deserializer)?;
        if raw.protocol_version != PROTOCOL_VERSION {
            return Err(serde::de::Error::custom(format!(
                "unsupported publisher protocol version {}",
                raw.protocol_version
            )));
        }
        let payload = match (raw.status.as_str(), raw.result, raw.error) {
            ("ok", Presence::Present(result), Presence::Missing) => {
                if result.get().trim() == "null" {
                    return Err(serde::de::Error::custom(
                        "response result must be an object, not null",
                    ));
                }
                ResponsePayload::Ok(
                    serde_json::from_str(result.get()).map_err(serde::de::Error::custom)?,
                )
            }
            ("error", Presence::Missing, Presence::Present(error)) => ResponsePayload::Error(error),
            _ => {
                return Err(serde::de::Error::custom(
                    "response status must select exactly one result or error object",
                ));
            }
        };
        Ok(Self {
            protocol_version: raw.protocol_version,
            daemon_epoch: raw.daemon_epoch,
            payload,
        })
    }
}

#[derive(Default)]
enum Presence<T> {
    #[default]
    Missing,
    Present(T),
}

impl<'de, T> Deserialize<'de> for Presence<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        T::deserialize(deserializer).map(Self::Present)
    }
}
