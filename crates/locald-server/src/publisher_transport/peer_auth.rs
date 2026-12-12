//! Kernel-authenticated peer identity and process-birth capture.

use super::PublisherSocketError;
use crate::publication::{PublisherPrincipal, PublisherProcessBirth};
#[cfg(any(target_os = "macos", test))]
use locald_publisher_protocol::MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use nix::sys::socket::getsockopt;
#[cfg(any(target_os = "macos", test))]
use std::fmt;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "macos")]
use std::mem::size_of;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MacOsAuditToken(pub(super) [u8; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES]);

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MacOsPeerIdentity {
    pub(super) user_id: u32,
    pub(super) process_id: u32,
}

#[cfg(target_os = "macos")]
const _: [(); MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES] =
    [(); size_of::<nix::sys::socket::audit_token_t>()];

#[cfg(any(target_os = "macos", test))]
impl MacOsAuditToken {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, PublisherSocketError> {
        bytes.try_into().map(Self).map_err(|_| {
            PublisherSocketError::PeerIdentityUnavailable(
                "macOS publisher audit proof has an invalid length".to_owned(),
            )
        })
    }

    #[cfg(target_os = "macos")]
    fn from_native(token: nix::sys::socket::audit_token_t) -> Self {
        let mut bytes = [0_u8; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES];
        for (bytes, word) in bytes
            .as_chunks_mut::<{ size_of::<u32>() }>()
            .0
            .iter_mut()
            .zip(token.val)
        {
            bytes.copy_from_slice(&word.to_ne_bytes());
        }
        Self(bytes)
    }

    #[cfg(target_os = "macos")]
    fn into_native(self) -> nix::sys::socket::audit_token_t {
        let mut words = [0_u32; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES / size_of::<u32>()];
        for (word, bytes) in words
            .iter_mut()
            .zip(self.0.as_chunks::<{ size_of::<u32>() }>().0)
        {
            *word = u32::from_ne_bytes(*bytes);
        }
        nix::sys::socket::audit_token_t { val: words }
    }
}

#[cfg(any(target_os = "macos", test))]
impl fmt::Debug for MacOsAuditToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MacOsAuditToken(<redacted>)")
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn observe_peer_principal(
    stream: &UnixStream,
    expected_uid: u32,
) -> Result<PublisherPrincipal, PublisherSocketError> {
    let (uid, pid) = peer_uid_pid(stream)?;
    if uid != expected_uid {
        return Err(PublisherSocketError::PeerUidMismatch {
            expected: expected_uid,
            actual: uid,
        });
    }
    let birth = process_birth_for_peer(stream, pid)?;
    Ok(PublisherPrincipal::new(uid, pid, birth))
}

#[cfg(target_os = "linux")]
pub(super) fn peer_uid_pid(stream: &UnixStream) -> Result<(u32, u32), PublisherSocketError> {
    let credentials = getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let pid = positive_linux_peer_pid(credentials.pid())?;
    Ok((credentials.uid(), pid))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn positive_linux_peer_pid(pid: libc::pid_t) -> Result<u32, PublisherSocketError> {
    u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable("peer PID is not positive".to_owned())
        })
}

#[cfg(target_os = "macos")]
fn peer_uid_pid(stream: &UnixStream) -> Result<(u32, u32), PublisherSocketError> {
    let (uid, _) = nix::unistd::getpeereid(stream)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let pid = getsockopt(stream, nix::sys::socket::sockopt::LocalPeerPid)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let pid = u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable("peer PID is not positive".to_owned())
        })?;
    Ok((uid.as_raw(), pid))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_uid_pid(_stream: &UnixStream) -> Result<(u32, u32), PublisherSocketError> {
    Err(PublisherSocketError::UnsupportedPlatform)
}

#[cfg(target_os = "macos")]
pub(super) fn observe_macos_peer_principal(
    stream: &UnixStream,
    expected_uid: u32,
    audit_proof: MacOsAuditToken,
) -> Result<PublisherPrincipal, PublisherSocketError> {
    let (user_id, process_id) = peer_uid_pid(stream)?;
    let identity = MacOsPeerIdentity {
        user_id,
        process_id,
    };
    if identity.user_id != expected_uid {
        return Err(PublisherSocketError::PeerUidMismatch {
            expected: expected_uid,
            actual: identity.user_id,
        });
    }
    let process_id_version = validate_current_macos_peer(stream, audit_proof, identity)?;
    let birth = PublisherProcessBirth::MacOs { process_id_version };
    Ok(PublisherPrincipal::new(
        identity.user_id,
        identity.process_id,
        birth,
    ))
}

#[cfg(target_os = "macos")]
pub(super) fn validate_current_macos_peer(
    stream: &UnixStream,
    audit_proof: MacOsAuditToken,
    credentials: MacOsPeerIdentity,
) -> Result<i32, PublisherSocketError> {
    let (user_id, process_id) = peer_uid_pid(stream)?;
    let current = MacOsPeerIdentity {
        user_id,
        process_id,
    };
    let socket_token = getsockopt(stream, nix::sys::socket::sockopt::LocalPeerToken)
        .map(MacOsAuditToken::from_native)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let (proof_identity, process_id_version) = macos_audit_token_identity(audit_proof)?;
    validate_macos_peer_proof_values(
        audit_proof,
        socket_token,
        credentials,
        current,
        proof_identity,
    )?;
    Ok(process_id_version)
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn validate_macos_peer_proof_values(
    audit_proof: MacOsAuditToken,
    socket_token: MacOsAuditToken,
    credentials: MacOsPeerIdentity,
    current: MacOsPeerIdentity,
    proof_identity: MacOsPeerIdentity,
) -> Result<(), PublisherSocketError> {
    if audit_proof != socket_token {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "macOS socket peer audit token does not match the request proof".to_owned(),
        ));
    }
    if current != credentials || proof_identity != credentials {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "macOS publisher audit proof does not match the socket credentials".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[link(name = "bsm")]
#[allow(
    unsafe_code,
    reason = "public libbsm audit-token accessors are not exposed by libc or nix"
)]
unsafe extern "C" {
    fn audit_token_to_euid(token: nix::sys::socket::audit_token_t) -> libc::uid_t;
    fn audit_token_to_pid(token: nix::sys::socket::audit_token_t) -> libc::pid_t;
    fn audit_token_to_pidversion(token: nix::sys::socket::audit_token_t) -> libc::c_int;
}

#[cfg(target_os = "macos")]
pub(super) fn macos_audit_token_identity(
    token: MacOsAuditToken,
) -> Result<(MacOsPeerIdentity, i32), PublisherSocketError> {
    let native = token.into_native();
    // SAFETY: these public libbsm accessors accept one complete audit_token_t
    // value and do not retain references to caller memory.
    #[allow(unsafe_code)]
    let (uid, pid, process_id_version) = unsafe {
        (
            audit_token_to_euid(native),
            audit_token_to_pid(native),
            audit_token_to_pidversion(native),
        )
    };
    let pid = u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable(
                "macOS publisher audit proof has no positive PID".to_owned(),
            )
        })?;
    Ok((
        MacOsPeerIdentity {
            user_id: uid,
            process_id: pid,
        },
        process_id_version,
    ))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn capture_process_birth_while_same_peer<Peer: PartialEq, Birth>(
    mut observe_peer: impl FnMut() -> Result<Peer, PublisherSocketError>,
    capture_birth: impl FnOnce(&Peer) -> Result<Birth, PublisherSocketError>,
) -> Result<Birth, PublisherSocketError> {
    let peer_before = observe_peer()?;
    let birth = capture_birth(&peer_before)?;
    let peer_after = observe_peer()?;
    if peer_before != peer_after {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "peer process changed during identity capture".to_owned(),
        ));
    }
    Ok(birth)
}

#[cfg(target_os = "linux")]
pub(super) fn process_birth_for_peer(
    stream: &UnixStream,
    _credential_pid: u32,
) -> Result<PublisherProcessBirth, PublisherSocketError> {
    let peer_pidfd = getsockopt(stream, nix::sys::socket::sockopt::PeerPidfd)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    // pidfd fdinfo renders `Pid` in the procfs mount's PID namespace. Use
    // that value for `/proc/<pid>/stat` rather than assuming that the numeric
    // SO_PEERCRED PID resolves through the same procfs mount.
    capture_process_birth_while_same_peer(
        || linux_pidfd_proc_pid(&peer_pidfd),
        |proc_pid| process_birth(*proc_pid),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_birth_for_peer(
    _stream: &UnixStream,
    pid: u32,
) -> Result<PublisherProcessBirth, PublisherSocketError> {
    process_birth(pid)
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::disallowed_methods,
    reason = "peer authentication requires synchronous pidfd state from the daemon's procfs namespace"
)]
pub(super) fn linux_pidfd_proc_pid(peer_pidfd: &OwnedFd) -> Result<u32, PublisherSocketError> {
    let fdinfo = fs::read_to_string(format!("/proc/self/fdinfo/{}", peer_pidfd.as_raw_fd()))
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    parse_linux_pidfd_proc_pid(&fdinfo)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_linux_pidfd_proc_pid(fdinfo: &str) -> Result<u32, PublisherSocketError> {
    let mut pid_values = fdinfo.lines().filter_map(|line| line.strip_prefix("Pid:"));
    let pid = pid_values
        .next()
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable(
                "peer pidfd has no process identity".to_owned(),
            )
        })?
        .trim()
        .parse::<i64>()
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    if pid_values.next().is_some() {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "peer pidfd has ambiguous process identity".to_owned(),
        ));
    }
    u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable(
                "peer pidfd process is no longer live".to_owned(),
            )
        })
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::disallowed_methods,
    reason = "peer authentication requires one synchronous snapshot of the Linux procfs birth identifiers"
)]
fn process_birth(pid: u32) -> Result<PublisherProcessBirth, PublisherSocketError> {
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let boot_id = boot_id.trim();
    if boot_id.is_empty() {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "Linux boot ID is empty".to_owned(),
        ));
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let command_end = stat.rfind(") ").ok_or_else(|| {
        PublisherSocketError::PeerIdentityUnavailable("malformed Linux process stat".to_owned())
    })?;
    let start_ticks = stat[command_end + 2..]
        .split_ascii_whitespace()
        .nth(19)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable(
                "Linux process stat has no start time".to_owned(),
            )
        })?
        .parse::<u64>()
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    Ok(PublisherProcessBirth::Linux {
        boot_id: boot_id.into(),
        start_ticks,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_birth(_pid: u32) -> Result<PublisherProcessBirth, PublisherSocketError> {
    Err(PublisherSocketError::UnsupportedPlatform)
}
