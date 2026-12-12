//! Transferred IPv4 loopback TCP listener validation and platform identity.

use super::PublisherSocketError;
use crate::publication::{ListenerIdentity, RetainedListenerCapability};
#[cfg(not(target_os = "macos"))]
use nix::sys::socket::sockopt::{AcceptConn, ReusePort};
use nix::sys::socket::{SockType, getsockopt, sockopt::SockType as SocketType};
use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
#[cfg(target_os = "macos")]
use std::os::fd::RawFd;
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd as _, FromRawFd as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::sync::Arc;

pub(super) fn validate_listener(
    descriptor: OwnedFd,
    front_door_ports: &BTreeSet<u16>,
) -> Result<RetainedListenerCapability, PublisherSocketError> {
    let socket_type =
        getsockopt(&descriptor, SocketType).map_err(|_| PublisherSocketError::ListenerInvalid)?;
    #[cfg(not(target_os = "macos"))]
    let accepting =
        getsockopt(&descriptor, AcceptConn).map_err(|_| PublisherSocketError::ListenerInvalid)?;
    if socket_type != SockType::Stream {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    #[cfg(not(target_os = "macos"))]
    if !accepting {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    #[cfg(not(target_os = "macos"))]
    let reuse_port =
        getsockopt(&descriptor, ReusePort).map_err(|_| PublisherSocketError::ListenerInvalid)?;
    #[cfg(not(target_os = "macos"))]
    if reuse_port {
        return Err(PublisherSocketError::ListenerShareable);
    }

    let listener = TcpListener::from(descriptor);
    let address = listener
        .local_addr()
        .map_err(|_| PublisherSocketError::ListenerInvalid)?;
    let SocketAddr::V4(address) = address else {
        return Err(PublisherSocketError::ListenerNotIpv4Loopback);
    };
    if *address.ip() != Ipv4Addr::LOCALHOST || address.port() == 0 {
        return Err(PublisherSocketError::ListenerNotIpv4Loopback);
    }
    if front_door_ports.contains(&address.port()) {
        return Err(PublisherSocketError::ListenerFrontDoorConflict(
            address.port(),
        ));
    }
    let identity = platform_listener_identity(&listener, address.port())?;
    Ok(RetainedListenerCapability::new(
        identity,
        Arc::new(listener),
    ))
}

#[cfg(target_os = "linux")]
fn platform_listener_identity(
    listener: &TcpListener,
    port: u16,
) -> Result<ListenerIdentity, PublisherSocketError> {
    let socket_cookie = linux_socket_cookie(listener.as_fd(), libc::SO_COOKIE)
        .map_err(|_| PublisherSocketError::ListenerInvalid)?;
    let listener_namespace = linux_socket_cookie(listener.as_fd(), libc::SO_NETNS_COOKIE)
        .map_err(|error| PublisherSocketError::NetworkNamespaceUnverifiable(error.to_string()))?;
    let reference = create_linux_namespace_reference()
        .map_err(|error| PublisherSocketError::NetworkNamespaceUnverifiable(error.to_string()))?;
    let daemon_namespace = linux_socket_cookie(reference.as_fd(), libc::SO_NETNS_COOKIE)
        .map_err(|error| PublisherSocketError::NetworkNamespaceUnverifiable(error.to_string()))?;
    if listener_namespace != daemon_namespace {
        return Err(PublisherSocketError::NetworkNamespaceMismatch);
    }
    Ok(ListenerIdentity::LinuxIpv4 {
        address: Ipv4Addr::LOCALHOST.octets(),
        port,
        socket_cookie,
        network_namespace_cookie: listener_namespace,
    })
}

#[cfg(target_os = "linux")]
fn linux_socket_cookie(
    descriptor: std::os::fd::BorrowedFd<'_>,
    option: libc::c_int,
) -> io::Result<u64> {
    let mut value = 0_u64;
    let mut length = libc::socklen_t::try_from(std::mem::size_of::<u64>()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket-cookie storage length does not fit socklen_t",
        )
    })?;
    // SAFETY: the descriptor is borrowed for the syscall and the output points
    // to initialized, correctly sized writable storage.
    #[allow(unsafe_code)]
    let result = unsafe {
        libc::getsockopt(
            descriptor.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &raw mut length,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    if length as usize != std::mem::size_of::<u64>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel returned an invalid socket-cookie length",
        ));
    }
    Ok(value)
}

#[cfg(target_os = "linux")]
fn create_linux_namespace_reference() -> io::Result<OwnedFd> {
    // SAFETY: `socket` returns a new descriptor or -1. Successful ownership is
    // transferred immediately to `OwnedFd`.
    #[allow(unsafe_code)]
    let descriptor = unsafe {
        libc::socket(
            libc::AF_INET,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            libc::IPPROTO_TCP,
        )
    };
    if descriptor == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful `socket` call returned a uniquely owned fd.
    #[allow(unsafe_code)]
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

#[cfg(target_os = "macos")]
fn platform_listener_identity(
    listener: &TcpListener,
    port: u16,
) -> Result<ListenerIdentity, PublisherSocketError> {
    let pcb_generation = macos_listener_generation(listener.as_raw_fd())?;
    Ok(ListenerIdentity::MacOsIpv4 {
        address: Ipv4Addr::LOCALHOST.octets(),
        port,
        pcb_generation,
    })
}

#[cfg(target_os = "macos")]
fn macos_listener_generation(descriptor: RawFd) -> Result<u64, PublisherSocketError> {
    let info = libproc::file_info::pidfdinfo::<libproc::net_info::SocketFDInfo>(
        std::process::id() as i32,
        descriptor,
    )
    .map_err(|_| PublisherSocketError::ListenerInvalid)?;
    if info.psi.soi_type != libc::SOCK_STREAM
        || info.psi.soi_protocol != libc::IPPROTO_TCP
        || info.psi.soi_family != libc::AF_INET
        || !matches!(
            libproc::net_info::SocketInfoKind::from(info.psi.soi_kind),
            libproc::net_info::SocketInfoKind::Tcp
        )
    {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    let options = libc::c_int::from(info.psi.soi_options);
    if options & libc::SO_ACCEPTCONN == 0 {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    if options & libc::SO_REUSEPORT != 0 {
        return Err(PublisherSocketError::ListenerShareable);
    }
    // SAFETY: `soi_kind == SOCKINFO_TCP`, so Darwin initialized the TCP arm of
    // this C union.
    #[allow(unsafe_code)]
    let tcp = unsafe { info.psi.soi_proto.pri_tcp };
    if !matches!(
        libproc::net_info::TcpSIState::from(tcp.tcpsi_state),
        libproc::net_info::TcpSIState::Listen
    ) {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    Ok(tcp.tcpsi_ini.insi_gencnt)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_listener_identity(
    _listener: &TcpListener,
    _port: u16,
) -> Result<ListenerIdentity, PublisherSocketError> {
    Err(PublisherSocketError::UnsupportedPlatform)
}
