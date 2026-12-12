#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::disallowed_methods,
    reason = "backend unit tests assert OS socket behavior directly"
)]

use super::transport::publisher_receive_failure;
#[cfg(target_os = "macos")]
use super::transport::receive_publisher_chunk_with_barrier;
use super::unix_io::create_nonblocking_unix_socket_before;
#[cfg(target_os = "macos")]
use super::unix_io::{
    create_nonblocking_unix_socket_before_with_barrier, create_nonblocking_unix_socket_with_barrier,
};
#[cfg(target_os = "macos")]
use locald_publisher_protocol::MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES;
use nix::errno::Errno;
use nix::sys::socket::{ControlMessage, getsockopt};
use nix::unistd::Uid;
use std::io::IoSlice;
use std::net::Shutdown;
use std::time::Instant;

use std::fs::File;
use std::io::{IoSliceMut, Read as _, Write as _};
use std::net::TcpListener;
use std::os::fd::{AsFd as _, AsRawFd as _, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

use locald_publisher_protocol::{
    AcquireArguments, AcquisitionAttemptHandle, DaemonEpoch, LeaseHandle, PublisherRequest,
    ReleaseArguments, ReleaseResult, RequestEnvelope, ResponseEnvelope, SemanticOrigin,
    encode_request_frame, encode_response_frame,
};
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::sys::socket::{ControlMessageOwned, MsgFlags, UnixAddr, recvmsg, sendmsg};
use tempfile::TempDir;

use super::*;

fn epoch() -> DaemonEpoch {
    DaemonEpoch::from_bytes([1; 16])
}

fn release_frame() -> EncodedRequestFrame {
    encode_request_frame(&RequestEnvelope::v1(
        epoch(),
        PublisherRequest::Release(ReleaseArguments {
            lease_handle: LeaseHandle::from_bytes([2; 32]),
        }),
    ))
    .expect("encode release frame")
}

fn acquire_frame() -> EncodedRequestFrame {
    encode_request_frame(&RequestEnvelope::v1(
        epoch(),
        PublisherRequest::Acquire(AcquireArguments {
            acquisition_attempt_handle: AcquisitionAttemptHandle::from_bytes([3; 32]),
            acknowledged_origin: SemanticOrigin::parse("https://workbench.example.localhost")
                .expect("semantic origin"),
        }),
    ))
    .expect("encode acquire frame")
}

fn release_response() -> Vec<u8> {
    encode_response_frame(&ResponseEnvelope::success(
        epoch(),
        ReleaseResult::released(),
    ))
    .expect("encode release response")
}

fn publisher_listener() -> (TempDir, AbsolutePath, UnixListener) {
    let directory = tempfile::tempdir().expect("publisher tempdir");
    let path = directory.path().join("publisher-v1.sock");
    let listener = UnixListener::bind(&path).expect("bind publisher socket");
    let path = AbsolutePath::parse(path.to_str().expect("UTF-8 publisher path"))
        .expect("absolute publisher path");
    (directory, path, listener)
}

#[test]
fn created_unix_transport_socket_is_nonblocking_and_close_on_exec() {
    let descriptor =
        create_nonblocking_unix_socket_before(Instant::now() + PUBLISHER_REQUEST_TIMEOUT)
            .expect("create Unix transport socket");
    let descriptor_flags = FdFlag::from_bits_truncate(
        fcntl(&descriptor, FcntlArg::F_GETFD).expect("read descriptor flags"),
    );
    let status_flags = OFlag::from_bits_truncate(
        fcntl(&descriptor, FcntlArg::F_GETFL).expect("read socket status flags"),
    );

    assert!(descriptor_flags.contains(FdFlag::FD_CLOEXEC));
    assert!(status_flags.contains(OFlag::O_NONBLOCK));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_socket_creation_fails_before_acquisition_during_spawn() {
    let barrier = crate::ProcessSpawnBarrier::isolated_for_test();
    let _spawn = barrier.enter_spawn();
    let mut socket_created = false;

    let error = create_nonblocking_unix_socket_with_barrier(
        &barrier,
        || {
            socket_created = true;
        },
        || {},
    )
    .expect_err("active spawn must close the descriptor-acquisition gate");

    assert_eq!(error, Errno::EBUSY);
    assert!(!socket_created);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_socket_creation_waits_for_spawn_before_acquiring_a_descriptor() {
    let barrier = crate::ProcessSpawnBarrier::isolated_for_test();
    let spawn = barrier.enter_spawn();
    let worker_barrier = barrier.clone();
    let (socket_created_tx, socket_created_rx) = std::sync::mpsc::channel();

    let worker = thread::spawn(move || {
        create_nonblocking_unix_socket_before_with_barrier(
            &worker_barrier,
            Instant::now() + Duration::from_secs(1),
            || {
                socket_created_tx
                    .send(())
                    .expect("announce socket creation")
            },
            || {},
        )
        .expect("socket creation waits for active spawn")
    });

    assert!(
        socket_created_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err(),
        "contention wait must not acquire a descriptor during the spawn"
    );
    drop(spawn);
    socket_created_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("socket is created after spawn finishes");
    let descriptor = worker.join().expect("socket worker exits");
    let descriptor_flags = FdFlag::from_bits_truncate(
        fcntl(&descriptor, FcntlArg::F_GETFD).expect("read descriptor flags"),
    );
    let status_flags = OFlag::from_bits_truncate(
        fcntl(&descriptor, FcntlArg::F_GETFL).expect("read socket status flags"),
    );
    assert!(descriptor_flags.contains(FdFlag::FD_CLOEXEC));
    assert!(status_flags.contains(OFlag::O_NONBLOCK));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_socket_contention_deadline_expires_before_descriptor_creation() {
    let barrier = crate::ProcessSpawnBarrier::isolated_for_test();
    let _spawn = barrier.enter_spawn();
    let mut socket_created = false;

    let error = create_nonblocking_unix_socket_before_with_barrier(
        &barrier,
        Instant::now(),
        || {
            socket_created = true;
        },
        || {},
    )
    .expect_err("expired contention wait must fail before socket creation");

    assert_eq!(error, Errno::EBUSY);
    assert!(!socket_created);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_socket_creation_excludes_spawn_until_cloexec_is_installed() {
    let barrier = crate::ProcessSpawnBarrier::isolated_for_test();
    let worker_barrier = barrier.clone();
    let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
    let mut worker = None;

    let descriptor = create_nonblocking_unix_socket_with_barrier(
        &barrier,
        || {
            worker = Some(thread::spawn(move || {
                let _spawn = worker_barrier.enter_spawn();
                acquired_tx.send(()).expect("announce spawn permit");
            }));

            let deadline = Instant::now() + Duration::from_secs(1);
            while barrier.announced_spawns_for_test() == 0 {
                assert!(
                    Instant::now() < deadline,
                    "spawn intent must become observable"
                );
                thread::yield_now();
            }
            assert_eq!(
                acquired_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty),
                "spawn must remain excluded before close-on-exec setup",
            );
        },
        || {
            assert_eq!(
                acquired_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty),
                "spawn must remain excluded after both descriptor flags are installed",
            );
        },
    )
    .expect("create guarded Unix transport socket");

    let descriptor_flags = FdFlag::from_bits_truncate(
        fcntl(&descriptor, FcntlArg::F_GETFD).expect("read descriptor flags"),
    );
    let status_flags = OFlag::from_bits_truncate(
        fcntl(&descriptor, FcntlArg::F_GETFL).expect("read socket status flags"),
    );
    assert!(descriptor_flags.contains(FdFlag::FD_CLOEXEC));
    assert!(status_flags.contains(OFlag::O_NONBLOCK));
    acquired_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("spawn proceeds after guarded socket setup");
    worker.expect("spawn worker").join().expect("worker exits");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_response_receive_fails_before_recv_during_spawn() {
    let (sender, receiver) = UnixStream::pair().expect("create response socket pair");
    let file = File::open("/dev/null").expect("open descriptor fixture");
    let descriptors = [file.as_raw_fd()];
    let control = [ControlMessage::ScmRights(&descriptors)];
    let response = [IoSlice::new(b"x")];
    assert_eq!(
        sendmsg::<UnixAddr>(
            sender.as_raw_fd(),
            &response,
            &control,
            MsgFlags::empty(),
            None,
        )
        .expect("send response descriptor"),
        1
    );

    let barrier = crate::ProcessSpawnBarrier::isolated_for_test();
    let spawn = barrier.enter_spawn();
    let mut chunk = [0_u8; 1];
    let mut received = false;
    let error = receive_publisher_chunk_with_barrier(
        &barrier,
        receiver.as_raw_fd(),
        &mut chunk,
        || {
            received = true;
        },
        |_| {},
        || {},
    )
    .expect_err("active spawn must close the response descriptor-acquisition gate");

    assert_eq!(error, Errno::EBUSY);
    assert!(!received, "barrier contention must fail before recvmsg");
    assert_eq!(
        publisher_receive_failure(error).certainty,
        DeliveryCertainty::OutcomeUnknown,
        "post-send response-barrier contention has uncertain outcome",
    );
    drop(spawn);

    let closed_descriptors = std::cell::Cell::new(0);
    let (count, _, had_control) = receive_publisher_chunk_with_barrier(
        &barrier,
        receiver.as_raw_fd(),
        &mut chunk,
        || {},
        |_| closed_descriptors.set(closed_descriptors.get() + 1),
        || {},
    )
    .expect("receive response after spawn finishes");
    assert_eq!(count, 1);
    assert_eq!(chunk, *b"x");
    assert!(had_control);
    assert_eq!(closed_descriptors.get(), 1);
}

#[cfg(target_os = "macos")]
#[test]
#[allow(
    unsafe_code,
    reason = "the fixture verifies that each raw descriptor installed by recvmsg is closed before the acquisition guard is released"
)]
fn macos_response_receive_excludes_spawn_until_descriptors_are_closed() {
    let (sender, receiver) = UnixStream::pair().expect("create response socket pair");
    let first_file = File::open("/dev/null").expect("open first descriptor fixture");
    let second_file = File::open("/dev/null").expect("open second descriptor fixture");
    let descriptors = [first_file.as_raw_fd(), second_file.as_raw_fd()];
    let control = [ControlMessage::ScmRights(&descriptors)];
    let response = [IoSlice::new(b"x")];
    assert_eq!(
        sendmsg::<UnixAddr>(
            sender.as_raw_fd(),
            &response,
            &control,
            MsgFlags::empty(),
            None,
        )
        .expect("send response descriptors"),
        1
    );

    let barrier = crate::ProcessSpawnBarrier::isolated_for_test();
    let worker_barrier = barrier.clone();
    let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
    let closed_descriptors = std::cell::Cell::new(0);
    let mut worker = None;
    let mut chunk = [0_u8; 1];

    let (count, _, had_control) = receive_publisher_chunk_with_barrier(
        &barrier,
        receiver.as_raw_fd(),
        &mut chunk,
        || {
            worker = Some(thread::spawn(move || {
                let _spawn = worker_barrier.enter_spawn();
                acquired_tx.send(()).expect("announce spawn permit");
            }));

            let deadline = Instant::now() + Duration::from_secs(1);
            while barrier.announced_spawns_for_test() == 0 {
                assert!(
                    Instant::now() < deadline,
                    "spawn intent must become observable"
                );
                thread::yield_now();
            }
            assert_eq!(
                acquired_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty),
                "spawn must remain excluded after recvmsg installs descriptors",
            );
        },
        |descriptor| {
            // SAFETY: The cleanup callback runs immediately after the
            // transport closes this kernel-installed raw descriptor.
            assert_eq!(unsafe { libc::fcntl(descriptor, libc::F_GETFD) }, -1);
            assert_eq!(Errno::last(), Errno::EBADF);
            closed_descriptors.set(closed_descriptors.get() + 1);
            assert_eq!(
                acquired_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty),
                "spawn must remain excluded while response descriptors are closed",
            );
        },
        || {
            assert_eq!(closed_descriptors.get(), 2);
            assert_eq!(
                acquired_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty),
                "spawn must remain excluded after cleanup and before guard release",
            );
        },
    )
    .expect("receive guarded response descriptors");

    assert_eq!(count, 1);
    assert_eq!(chunk, *b"x");
    assert!(had_control);
    acquired_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("spawn proceeds after response descriptor cleanup");
    worker.expect("spawn worker").join().expect("worker exits");
}

fn receive_request(mut stream: UnixStream) -> (Vec<u8>, Vec<RawFd>) {
    let mut first = [0_u8; 1];
    let descriptors = {
        let mut iov = [IoSliceMut::new(&mut first)];
        let mut control = nix::cmsg_space!([RawFd; 2]);
        let message = recvmsg::<UnixAddr>(
            stream.as_raw_fd(),
            &mut iov,
            Some(&mut control),
            MsgFlags::empty(),
        )
        .expect("receive first request byte");
        assert_eq!(message.bytes, 1);
        assert!(!message.flags.contains(MsgFlags::MSG_CTRUNC));
        let mut descriptors = Vec::new();
        for message in message.cmsgs().expect("decode request control messages") {
            match message {
                ControlMessageOwned::ScmRights(received) => descriptors.extend(received),
                other => panic!("unexpected request control message: {other:?}"),
            }
        }
        descriptors
    };
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).expect("read request frame");
    #[cfg(target_os = "macos")]
    {
        assert!(
            rest.len() >= MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES,
            "macOS request carries a complete audit proof"
        );
        let received_proof = rest
            .drain(..MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES)
            .collect::<Vec<_>>();
        let peer_token = getsockopt(&stream, nix::sys::socket::sockopt::LocalPeerToken)
            .expect("read kernel publisher peer audit token");
        let mut expected_proof = [0_u8; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES];
        for (bytes, word) in expected_proof
            .as_chunks_mut::<{ size_of::<u32>() }>()
            .0
            .iter_mut()
            .zip(peer_token.val)
        {
            bytes.copy_from_slice(&word.to_ne_bytes());
        }
        assert_eq!(
            received_proof, expected_proof,
            "request proof matches the kernel-observed client"
        );
    }
    let mut frame = first.to_vec();
    frame.extend(rest);
    (frame, descriptors)
}

fn send_response(mut stream: UnixStream, response: &[u8]) {
    stream
        .write_all(response)
        .expect("write publisher response");
    stream
        .shutdown(Shutdown::Write)
        .expect("finish publisher response");
}

#[test]
fn unix_transport_preserves_exact_request_bytes_without_a_descriptor() {
    let (_directory, socket, listener) = publisher_listener();
    let request = release_frame();
    let expected_request = request.as_bytes().to_vec();
    let response = release_response();
    let expected_response = response.clone();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept publisher connection");
        let (actual_request, descriptors) = receive_request(stream.try_clone().expect("clone"));
        assert_eq!(actual_request, expected_request);
        assert!(descriptors.is_empty());
        send_response(stream, &response);
    });

    let reply = UnixPublisherTransport
        .exchange(&socket, &request, None)
        .expect("publisher exchange");
    assert_eq!(reply.peer_uid, Uid::effective().as_raw());
    assert_eq!(reply.response_frame, expected_response);
    server.join().expect("publisher server");
}

#[test]
fn unix_transport_transfers_exactly_one_listener_with_the_first_byte() {
    let (_directory, socket, listener) = publisher_listener();
    let request = acquire_frame();
    let expected_request = request.as_bytes().to_vec();
    let response = release_response();
    let published_listener = TcpListener::bind("127.0.0.1:0").expect("published listener");
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept publisher connection");
        let (actual_request, descriptors) = receive_request(stream.try_clone().expect("clone"));
        assert_eq!(actual_request, expected_request);
        assert_eq!(descriptors.len(), 1);
        nix::unistd::close(descriptors[0]).expect("close received listener");
        send_response(stream, &response);
    });

    UnixPublisherTransport
        .exchange(&socket, &request, Some(published_listener.as_fd()))
        .expect("publisher exchange");
    server.join().expect("publisher server");
}

#[test]
fn unix_transport_classifies_pre_send_and_post_send_failures_conservatively() {
    let directory = tempfile::tempdir().expect("publisher tempdir");
    let missing = AbsolutePath::parse(
        directory
            .path()
            .join("missing.sock")
            .to_str()
            .expect("UTF-8 publisher path"),
    )
    .expect("absolute publisher path");
    let request = release_frame();
    let failure = UnixPublisherTransport
        .exchange(&missing, &request, None)
        .expect_err("missing publisher socket");
    assert_eq!(failure.certainty, DeliveryCertainty::NotSent);

    let (_directory, socket, listener) = publisher_listener();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept publisher connection");
        let (actual_request, descriptors) = receive_request(stream);
        assert_eq!(actual_request, request.as_bytes());
        assert!(descriptors.is_empty());
    });
    let failure = UnixPublisherTransport
        .exchange(&socket, &release_frame(), None)
        .expect_err("publisher closed without response");
    assert_eq!(failure.certainty, DeliveryCertainty::OutcomeUnknown);
    server.join().expect("publisher server");
}

#[test]
fn unix_transport_rejects_listener_contract_mismatch_before_connecting() {
    let directory = tempfile::tempdir().expect("publisher tempdir");
    let missing = AbsolutePath::parse(
        directory
            .path()
            .join("missing.sock")
            .to_str()
            .expect("UTF-8 publisher path"),
    )
    .expect("absolute publisher path");
    let listener = TcpListener::bind("127.0.0.1:0").expect("published listener");

    for failure in [
        UnixPublisherTransport
            .exchange(&missing, &acquire_frame(), None)
            .expect_err("missing required listener"),
        UnixPublisherTransport
            .exchange(&missing, &release_frame(), Some(listener.as_fd()))
            .expect_err("surplus listener"),
    ] {
        assert_eq!(failure.certainty, DeliveryCertainty::Fatal);
        assert_eq!(failure.error.kind, BackendErrorKind::Protocol);
    }
}

#[test]
fn unix_transport_rejects_response_descriptors() {
    let (_directory, socket, listener) = publisher_listener();
    let response = release_response();
    let file = File::open("/dev/null").expect("open descriptor fixture");
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept publisher connection");
        let (request, descriptors) = receive_request(stream.try_clone().expect("clone"));
        assert_eq!(request, release_frame().as_bytes());
        assert!(descriptors.is_empty());

        let last = response.len() - 1;
        let mut stream = stream;
        stream
            .write_all(&response[..last])
            .expect("send response before unexpected descriptor");
        let descriptors = [file.as_raw_fd()];
        let control = [ControlMessage::ScmRights(&descriptors)];
        let final_byte = [IoSlice::new(&response[last..])];
        assert_eq!(
            sendmsg::<UnixAddr>(
                stream.as_raw_fd(),
                &final_byte,
                &control,
                MsgFlags::empty(),
                None,
            )
            .expect("send unexpected response descriptor"),
            1
        );
    });
    let failure = UnixPublisherTransport
        .exchange(&socket, &release_frame(), None)
        .expect_err("unexpected response descriptor");
    assert_eq!(failure.certainty, DeliveryCertainty::OutcomeUnknown);
    assert_eq!(failure.error.kind, BackendErrorKind::Protocol);
    server.join().expect("publisher server");
}

#[test]
fn unix_transport_rejects_trailing_bytes() {
    let (_directory, socket, listener) = publisher_listener();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept publisher connection");
        let (_request, descriptors) = receive_request(stream.try_clone().expect("clone"));
        assert!(descriptors.is_empty());
        let mut response = release_response();
        response.push(0);
        send_response(stream, &response);
    });
    let failure = UnixPublisherTransport
        .exchange(&socket, &release_frame(), None)
        .expect_err("trailing response byte");
    assert_eq!(failure.certainty, DeliveryCertainty::OutcomeUnknown);
    assert_eq!(failure.error.kind, BackendErrorKind::Protocol);
    server.join().expect("publisher server");
}
