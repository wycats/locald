//! Shared Unix `SCM_RIGHTS` control-message receipt and macOS audit-token helpers.

use std::mem::{size_of, zeroed};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};

use nix::errno::Errno;
use nix::libc;
use nix::sys::socket::MsgFlags;

/// Result of one `recvmsg` call with every received `SCM_RIGHTS` descriptor
/// owned immediately, even when ancillary data is truncated (`MSG_CTRUNC`).
#[derive(Debug)]
pub struct OwnedControlReceive {
    /// Payload bytes received into the caller's buffer.
    pub bytes: usize,
    /// `msghdr::msg_flags` returned by the kernel.
    pub flags: MsgFlags,
    /// Every `SCM_RIGHTS` file descriptor installed by the kernel, already owned.
    pub descriptors: Vec<OwnedFd>,
    /// True if any control record was present (including `SCM_RIGHTS` or others).
    pub had_control: bool,
    /// True if any non-`SCM_RIGHTS`, truncated, or malformed control record was observed.
    pub unexpected_control: bool,
}

/// Receive one chunk from a Unix socket via `recvmsg`, immediately taking
/// ownership of every `SCM_RIGHTS` descriptor installed by the kernel.
///
/// Uses `read_unaligned` and clamps each header's declared length to
/// `msg_controllen` so truncated or unaligned ancillary records never leak FDs.
///
/// # Errors
///
/// Returns the raw `Errno` from `libc::recvmsg` (or `EINVAL` if the control
/// buffer length cannot be represented in `msghdr::msg_controllen`).
#[allow(
    unsafe_code,
    reason = "recvmsg control records must be walked directly so SCM_RIGHTS descriptors are owned and closed even when MSG_CTRUNC is set"
)]
pub fn receive_owned_chunk<const CONTROL_WORDS: usize>(
    descriptor: RawFd,
    buffer: &mut [u8],
    flags: MsgFlags,
) -> Result<OwnedControlReceive, Errno> {
    let mut control = [0_usize; CONTROL_WORDS];
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: all pointers installed below reference live, correctly aligned
    // stack allocations for the duration of recvmsg.
    let mut message = unsafe { zeroed::<libc::msghdr>() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    #[cfg_attr(
        target_os = "linux",
        allow(
            clippy::useless_conversion,
            reason = "libc::msghdr::msg_controllen uses target-specific integer types"
        )
    )]
    let control_length = size_of::<[usize; CONTROL_WORDS]>()
        .try_into()
        .map_err(|_| Errno::EINVAL)?;
    message.msg_controllen = control_length;

    // SAFETY: `message` describes initialized writable storage and `descriptor`
    // remains open for the complete syscall.
    let received = unsafe { libc::recvmsg(descriptor, &raw mut message, flags.bits()) };
    if received < 0 {
        return Err(Errno::last());
    }
    let (descriptors, had_control, unexpected_control) = own_received_control_messages(&message);
    Ok(OwnedControlReceive {
        bytes: received as usize,
        flags: MsgFlags::from_bits_truncate(message.msg_flags),
        descriptors,
        had_control,
        unexpected_control,
    })
}

#[allow(
    unsafe_code,
    reason = "kernel-produced cmsghdr records must be bounds-walked to own every installed SCM_RIGHTS descriptor before rejecting malformed or truncated ancillary data"
)]
fn own_received_control_messages(message: &libc::msghdr) -> (Vec<OwnedFd>, bool, bool) {
    let control_start = message.msg_control as usize;
    #[cfg_attr(
        target_os = "linux",
        allow(
            clippy::unnecessary_cast,
            reason = "libc::msghdr::msg_controllen uses target-specific integer types"
        )
    )]
    let control_end = control_start.saturating_add(message.msg_controllen as usize);
    let mut descriptors = Vec::new();
    let mut had_control = false;
    let mut unexpected_control = false;
    // SAFETY: recvmsg initialized the control storage described by `message`.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(message) };
    while !header.is_null() {
        had_control = true;
        let header_address = header as usize;
        if header_address < control_start
            || header_address.saturating_add(size_of::<libc::cmsghdr>()) > control_end
        {
            unexpected_control = true;
            break;
        }
        // SAFETY: the complete fixed header was bounds-checked above.
        let header_value = unsafe { &*header };
        let header_length = header_value.cmsg_len as usize;
        // SAFETY: CMSG_LEN computes only the platform's aligned fixed-header
        // size for an empty payload.
        let data_offset = unsafe { libc::CMSG_LEN(0) as usize };
        // SAFETY: CMSG_DATA performs pointer arithmetic from the checked header.
        let data_address = unsafe { libc::CMSG_DATA(header) as usize };
        let declared_end = header_address.saturating_add(header_length);
        let payload_end = declared_end.min(control_end);
        let header_is_complete = header_length >= data_offset && declared_end <= control_end;
        if header_length < data_offset || data_address > payload_end {
            unexpected_control = true;
            break;
        }
        if header_value.cmsg_level == libc::SOL_SOCKET && header_value.cmsg_type == libc::SCM_RIGHTS
        {
            let descriptor_bytes = payload_end - data_address;
            if !descriptor_bytes.is_multiple_of(size_of::<RawFd>()) {
                unexpected_control = true;
            }
            for offset in (0..descriptor_bytes).step_by(size_of::<RawFd>()) {
                if offset + size_of::<RawFd>() > descriptor_bytes {
                    break;
                }
                // SAFETY: this whole RawFd lies inside the bounds-checked
                // SCM_RIGHTS payload. recvmsg transferred its ownership.
                let raw = unsafe {
                    (data_address as *const RawFd)
                        .add(offset / size_of::<RawFd>())
                        .read_unaligned()
                };
                // SAFETY: every SCM_RIGHTS value installed by recvmsg is now
                // uniquely owned by this process.
                descriptors.push(unsafe { OwnedFd::from_raw_fd(raw) });
            }
        } else {
            unexpected_control = true;
        }
        if !header_is_complete {
            unexpected_control = true;
            break;
        }
        // SAFETY: the current header is complete and lies within `message`.
        header = unsafe { libc::CMSG_NXTHDR(message, header) };
    }
    (descriptors, had_control, unexpected_control)
}

/// Return the current process's 32-byte macOS `audit_token_t` bytes.
///
/// # Errors
///
/// Returns an error string if `task_info(TASK_AUDIT_TOKEN)` fails or returns an
/// unexpected word count.
#[cfg(target_os = "macos")]
pub fn current_macos_audit_token() -> Result<[u8; 32], String> {
    const TASK_AUDIT_TOKEN: libc::task_flavor_t = 15;
    const TASK_AUDIT_TOKEN_WORDS: usize = 32 / size_of::<u32>();

    let mut words = [0_u32; TASK_AUDIT_TOKEN_WORDS];
    let mut word_count = libc::mach_msg_type_number_t::try_from(words.len())
        .map_err(|error| format!("audit-token length is invalid: {error}"))?;
    // SAFETY: `words` is writable storage for exactly `word_count` Mach
    // natural words, and the current task port remains valid for this call.
    #[allow(unsafe_code, deprecated)]
    let result = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            TASK_AUDIT_TOKEN,
            words.as_mut_ptr().cast(),
            &raw mut word_count,
        )
    };
    if result != libc::KERN_SUCCESS {
        return Err(format!("cannot obtain audit token: Mach error {result}"));
    }
    if usize::try_from(word_count).ok() != Some(words.len()) {
        return Err("audit token had an invalid length".to_owned());
    }

    let mut token = [0_u8; 32];
    for (bytes, word) in token
        .as_chunks_mut::<{ size_of::<u32>() }>()
        .0
        .iter_mut()
        .zip(words)
    {
        bytes.copy_from_slice(&word.to_ne_bytes());
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use std::io::IoSlice;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};

    use super::*;

    #[test]
    fn receive_owned_chunk_transfers_payload_and_scm_rights_descriptors() {
        let (sender, receiver) = UnixStream::pair().expect("create socketpair");
        let (pipe_reader, _pipe_writer) = UnixStream::pair().expect("create dummy fd pair");
        let fds = [pipe_reader.as_raw_fd()];
        let payload = b"hello";
        let iov = [IoSlice::new(payload)];
        let cmsg = [ControlMessage::ScmRights(&fds)];
        sendmsg::<()>(sender.as_raw_fd(), &iov, &cmsg, MsgFlags::empty(), None)
            .expect("send payload with SCM_RIGHTS");

        let mut buf = [0_u8; 16];
        let received = receive_owned_chunk::<32>(receiver.as_raw_fd(), &mut buf, MsgFlags::empty())
            .expect("receive payload with SCM_RIGHTS");
        assert_eq!(&buf[..received.bytes], payload);
        assert!(received.had_control);
        assert!(!received.unexpected_control);
        assert_eq!(received.descriptors.len(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn current_macos_audit_token_is_stable_for_current_process() {
        let first = current_macos_audit_token().expect("first audit token");
        let second = current_macos_audit_token().expect("second audit token");
        assert_eq!(first, second);
        assert_ne!(first, [0_u8; 32]);
    }
}
