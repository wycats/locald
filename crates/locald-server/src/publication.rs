//! Ephemeral authority for externally fulfilled published services.
//!
//! Durable published-service declarations live in the project catalog. This
//! module deliberately owns only daemon-lifetime authority: publisher
//! principals, attempts, retained listener capabilities, leases, and their
//! suspend-inclusive deadlines. None of these types is serializable.

#![allow(clippy::redundant_pub_crate)] // Sibling modules share this crate-internal authority API.

mod authority;
mod health_probe;
mod registry;
#[cfg(test)]
mod tests;
mod types;

pub(crate) use authority::{
    PublisherAuthority, PublisherCandidateAcquisitionPreparation, PublisherPreparationWaiter,
};
pub(crate) use types::{
    ListenerIdentity, PublisherPreparationDeadline, PublisherPrincipal, PublisherProcessBirth,
    RetainedListenerCapability,
};
