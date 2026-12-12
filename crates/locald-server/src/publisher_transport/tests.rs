#[cfg(not(target_os = "macos"))]
use super::framing::receive_owned_chunk;
use super::framing::{
    ReceivedRequest, make_close_on_exec, peer_connection_closed, receive_owned_request_chunk,
    receive_request, validate_response_frame,
};
use super::listener_validation::validate_listener;
#[cfg(target_os = "macos")]
use super::peer_auth::macos_audit_token_identity;
use super::peer_auth::{
    MacOsAuditToken, MacOsPeerIdentity, capture_process_birth_while_same_peer,
    parse_linux_pidfd_proc_pid, positive_linux_peer_pid, validate_macos_peer_proof_values,
};
use super::socket_lifecycle::{
    SocketFileIdentity, SocketOwnership, connect_for_stale_check, prepare_run_directory,
    remove_safe_stale_socket, require_linux_peer_identity_capability,
};
use super::*;
use crate::publication::PublisherProcessBirth;
use locald_publisher_protocol::{
    DescriptorPrelude, MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES, ResponseEnvelope, StableErrorCode,
    encode_response_frame,
};
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::sys::socket::{MsgFlags, SockType};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(test)]
pub(super) fn test_spawn_barrier() -> Option<Arc<dyn PublisherSpawnBarrier>> {
    #[cfg(target_os = "macos")]
    {
        Some(Arc::new(TestSpawnBarrier))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(all(test, target_os = "macos"))]
#[derive(Debug)]
struct TestSpawnBarrier;

#[cfg(all(test, target_os = "macos"))]
struct TestSpawnBarrierGuard;

#[cfg(all(test, target_os = "macos"))]
impl PublisherSpawnBarrierGuard for TestSpawnBarrierGuard {}

#[cfg(all(test, target_os = "macos"))]
impl PublisherSpawnBarrier for TestSpawnBarrier {
    fn enter_descriptor_receipt(
        &self,
    ) -> Result<Box<dyn PublisherSpawnBarrierGuard + '_>, PublisherSocketError> {
        Ok(Box::new(TestSpawnBarrierGuard))
    }
}

use locald_publisher_protocol::{
    AcquireArguments, AcquisitionAttemptHandle, DaemonEpoch, PublisherRequest, ReleaseArguments,
    encode_request_frame,
};
use nix::sys::socket::{ControlMessage, sendmsg};
use std::io::IoSlice;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Debug)]
struct PeerCloseTestHandler {
    entered: Arc<Notify>,
    canceled: Arc<Notify>,
}

#[derive(Debug)]
struct RejectionTestHandler {
    epoch: DaemonEpoch,
    dispatches: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct CapacityTestHandler {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Semaphore>,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct CountingSpawnBarrier {
    entries: AtomicUsize,
}

#[cfg(target_os = "macos")]
struct CountingSpawnBarrierGuard;

#[cfg(target_os = "macos")]
impl PublisherSpawnBarrierGuard for CountingSpawnBarrierGuard {}

#[cfg(target_os = "macos")]
impl PublisherSpawnBarrier for CountingSpawnBarrier {
    fn enter_descriptor_receipt(
        &self,
    ) -> Result<Box<dyn PublisherSpawnBarrierGuard + '_>, PublisherSocketError> {
        self.entries.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(CountingSpawnBarrierGuard))
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct ReadinessRaceSpawnBarrier {
    drain: UnixStream,
    entries: AtomicUsize,
    dropped: Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
}

#[cfg(target_os = "macos")]
struct ReadinessRaceSpawnBarrierGuard {
    dropped: Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
}

#[cfg(target_os = "macos")]
impl Drop for ReadinessRaceSpawnBarrierGuard {
    fn drop(&mut self) {
        let (count, changed) = &*self.dropped;
        *count.lock().expect("lock guard-drop count") += 1;
        changed.notify_all();
    }
}

#[cfg(target_os = "macos")]
impl PublisherSpawnBarrierGuard for ReadinessRaceSpawnBarrierGuard {}

#[cfg(target_os = "macos")]
impl PublisherSpawnBarrier for ReadinessRaceSpawnBarrier {
    fn enter_descriptor_receipt(
        &self,
    ) -> Result<Box<dyn PublisherSpawnBarrierGuard + '_>, PublisherSocketError> {
        if self.entries.fetch_add(1, Ordering::SeqCst) == 0 {
            let mut byte = [0_u8; 1];
            loop {
                // SAFETY: `drain` owns a live socket and `byte` is writable
                // for exactly the supplied length.
                #[allow(unsafe_code)]
                let received = unsafe {
                    libc::recv(
                        self.drain.as_raw_fd(),
                        byte.as_mut_ptr().cast(),
                        byte.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if received == 1 {
                    break;
                }
                if received == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                {
                    continue;
                }
                assert_eq!(
                    received, 1,
                    "first readiness byte must be available before gate entry"
                );
                break;
            }
        }
        Ok(Box::new(ReadinessRaceSpawnBarrierGuard {
            dropped: Arc::clone(&self.dropped),
        }))
    }
}

#[async_trait]
impl PublisherRequestHandler for RejectionTestHandler {
    async fn daemon_epoch(&self) -> DaemonEpoch {
        self.epoch.clone()
    }

    async fn handle(
        &self,
        _request: RequestEnvelope,
        _context: PublisherRequestContext,
    ) -> Result<Vec<u8>, PublisherSocketError> {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        encode_response_frame(&ResponseEnvelope::success(
            self.epoch.clone(),
            serde_json::json!({}),
        ))
        .map_err(PublisherSocketError::InvalidFrame)
    }
}

#[async_trait]
impl PublisherRequestHandler for PeerCloseTestHandler {
    async fn daemon_epoch(&self) -> DaemonEpoch {
        DaemonEpoch::from_bytes([1; 16])
    }

    async fn handle(
        &self,
        _request: RequestEnvelope,
        mut context: PublisherRequestContext,
    ) -> Result<Vec<u8>, PublisherSocketError> {
        self.entered.notify_one();
        context.wait_for_peer_close().await;
        self.canceled.notify_one();
        Ok(vec![0, 0, 0, 2, b'{', b'}'])
    }
}

#[async_trait]
impl PublisherRequestHandler for CapacityTestHandler {
    async fn daemon_epoch(&self) -> DaemonEpoch {
        DaemonEpoch::from_bytes([1; 16])
    }

    async fn handle(
        &self,
        _request: RequestEnvelope,
        _context: PublisherRequestContext,
    ) -> Result<Vec<u8>, PublisherSocketError> {
        self.entered
            .send(())
            .map_err(|_| PublisherSocketError::Io(io::Error::other("entry receiver closed")))?;
        let permit = Arc::clone(&self.release)
            .acquire_owned()
            .await
            .map_err(|_| PublisherSocketError::Io(io::Error::other("release gate closed")))?;
        permit.forget();
        Ok(vec![0, 0, 0, 2, b'{', b'}'])
    }
}

fn release_request() -> RequestEnvelope {
    RequestEnvelope::v1(
        DaemonEpoch::from_bytes([1; 16]),
        PublisherRequest::Release(ReleaseArguments {
            lease_handle: locald_publisher_protocol::LeaseHandle::from_bytes([2; 32]),
        }),
    )
}

fn acquire_request() -> RequestEnvelope {
    RequestEnvelope::v1(
        DaemonEpoch::from_bytes([1; 16]),
        PublisherRequest::Acquire(AcquireArguments {
            acquisition_attempt_handle: AcquisitionAttemptHandle::from_bytes([2; 32]),
            acknowledged_origin: locald_publisher_protocol::SemanticOrigin::parse(
                "https://workbench.example.localhost",
            )
            .expect("test origin is valid"),
        }),
    )
}

#[cfg(target_os = "macos")]
fn current_macos_audit_proof() -> MacOsAuditToken {
    MacOsAuditToken(
        locald_utils::unix_cmsg::current_macos_audit_token().expect("obtain current audit token"),
    )
}

fn write_frame(stream: &mut UnixStream, request: &RequestEnvelope, descriptor: Option<RawFd>) {
    let frame = encode_request_frame(request).expect("test request encodes");
    let mut request_start = vec![frame.as_bytes()[0]];
    #[cfg(target_os = "macos")]
    request_start.extend_from_slice(&current_macos_audit_proof().0);
    let first = [IoSlice::new(&request_start)];
    let sent = match descriptor {
        Some(descriptor) => sendmsg::<nix::sys::socket::UnixAddr>(
            stream.as_raw_fd(),
            &first,
            &[ControlMessage::ScmRights(&[descriptor])],
            MsgFlags::empty(),
            None,
        )
        .expect("descriptor send succeeds"),
        None => sendmsg::<nix::sys::socket::UnixAddr>(
            stream.as_raw_fd(),
            &first,
            &[],
            MsgFlags::empty(),
            None,
        )
        .expect("frame send succeeds"),
    };
    assert_eq!(sent, request_start.len());
    stream
        .write_all(&frame.as_bytes()[1..])
        .expect("frame body writes");
}

fn send_frame(stream: &mut UnixStream, request: &RequestEnvelope, descriptor: Option<RawFd>) {
    write_frame(stream, request, descriptor);
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("finish publisher request");
}

fn send_raw_body(socket_path: &Path, prelude: DescriptorPrelude, body: &[u8]) -> UnixStream {
    let mut publisher = UnixStream::connect(socket_path).expect("connect publisher");
    let length = u32::try_from(body.len())
        .expect("test frame length fits")
        .to_be_bytes();
    publisher
        .write_all(&[prelude as u8])
        .expect("write descriptor prelude");
    #[cfg(target_os = "macos")]
    publisher
        .write_all(&current_macos_audit_proof().0)
        .expect("write publisher audit proof");
    publisher.write_all(&length).expect("write body length");
    publisher.write_all(body).expect("write request body");
    publisher
        .shutdown(std::net::Shutdown::Write)
        .expect("finish publisher request");
    publisher
}

fn read_rejection(mut publisher: UnixStream, expected_epoch: &DaemonEpoch) -> StableErrorCode {
    publisher
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("bound rejection read");
    let mut frame = Vec::new();
    publisher
        .read_to_end(&mut frame)
        .expect("read framed publisher rejection");
    assert!(!frame.is_empty(), "semantic rejection must be framed");
    let response = locald_publisher_protocol::decode_response_frame::<serde_json::Value>(&frame)
        .expect("decode publisher rejection");
    assert_eq!(response.daemon_epoch(), expected_epoch);
    response
        .into_result()
        .expect_err("semantic rejection is not a success")
        .code()
}

fn assert_silent_close(mut publisher: UnixStream) {
    publisher
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("bound silent close read");
    let mut response = Vec::new();
    match publisher.read_to_end(&mut response) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
        Err(error) => panic!("read silent transport close: {error}"),
    }
    assert!(
        response.is_empty(),
        "transport, framing, and ancillary failures close without a response"
    );
}

fn request_json(request: &RequestEnvelope) -> serde_json::Value {
    serde_json::to_value(request).expect("serialize request as test JSON")
}

#[test]
fn peer_close_probe_distinguishes_request_eof_from_full_close() {
    let (sender, receiver) = UnixStream::pair().expect("socket pair");
    sender
        .shutdown(std::net::Shutdown::Write)
        .expect("finish publisher request");
    assert!(
        !peer_connection_closed(&receiver).expect("inspect cooperative request EOF"),
        "request write-half EOF is framing, not cancellation"
    );
    drop(sender);
    assert!(
        peer_connection_closed(&receiver).expect("inspect full publisher close"),
        "closing the complete publisher socket is cancellation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_server_delivers_only_full_peer_close_as_cancellation() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let socket_path = temporary.path().join("run/publisher-v1.sock");
    let entered = Arc::new(Notify::new());
    let canceled = Arc::new(Notify::new());
    let server = PublisherSocketServer::bind(
        PublisherSocketConfig::for_test(socket_path.clone(), []),
        Arc::new(PeerCloseTestHandler {
            entered: Arc::clone(&entered),
            canceled: Arc::clone(&canceled),
        }),
    )
    .await
    .expect("bind publisher socket");

    let mut publisher = UnixStream::connect(&socket_path).expect("connect publisher");
    send_frame(&mut publisher, &release_request(), None);
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("dispatch starts after request EOF");
    assert!(
        tokio::time::timeout(Duration::from_millis(75), canceled.notified())
            .await
            .is_err(),
        "cooperative request EOF keeps the waiter active"
    );

    drop(publisher);
    tokio::time::timeout(Duration::from_secs(1), canceled.notified())
        .await
        .expect("full publisher close cancels the waiter");
    tokio::time::timeout(Duration::from_secs(1), server.shutdown())
        .await
        .expect("server joins the canceled connection task")
        .expect("publisher server shuts down");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_socket_frames_only_authenticated_semantic_and_listener_rejections() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let socket_path = temporary.path().join("run/publisher-v1.sock");
    let epoch = DaemonEpoch::from_bytes([1; 16]);
    let dispatches = Arc::new(AtomicUsize::new(0));
    let server = PublisherSocketServer::bind(
        PublisherSocketConfig::for_test(socket_path.clone(), []),
        Arc::new(RejectionTestHandler {
            epoch: epoch.clone(),
            dispatches: Arc::clone(&dispatches),
        }),
    )
    .await
    .expect("bind publisher socket");

    let mut unknown_field = request_json(&release_request());
    unknown_field
        .as_object_mut()
        .expect("request is an object")
        .insert("unexpected".to_owned(), serde_json::Value::Bool(true));
    let unknown_field = serde_json::to_vec(&unknown_field).expect("encode unknown field");
    assert_eq!(
        read_rejection(
            send_raw_body(&socket_path, DescriptorPrelude::None, &unknown_field),
            &epoch,
        ),
        StableErrorCode::InvalidRequest
    );

    let mut bad_scalar = request_json(&release_request());
    bad_scalar["arguments"]["lease_handle"] = serde_json::Value::String("bad".to_owned());
    let bad_scalar = serde_json::to_vec(&bad_scalar).expect("encode bad scalar");
    assert_eq!(
        read_rejection(
            send_raw_body(&socket_path, DescriptorPrelude::None, &bad_scalar),
            &epoch,
        ),
        StableErrorCode::InvalidRequest
    );

    let mut protocol_mismatch = request_json(&release_request());
    protocol_mismatch["protocol_version"] = serde_json::Value::from(2);
    let protocol_mismatch =
        serde_json::to_vec(&protocol_mismatch).expect("encode protocol mismatch");
    assert_eq!(
        read_rejection(
            send_raw_body(&socket_path, DescriptorPrelude::None, &protocol_mismatch,),
            &epoch,
        ),
        StableErrorCode::ProtocolMismatch
    );

    let invalid_listener = std::fs::File::open("/dev/null").expect("open non-socket FD");
    let mut publisher = UnixStream::connect(&socket_path).expect("connect publisher");
    send_frame(
        &mut publisher,
        &acquire_request(),
        Some(invalid_listener.as_raw_fd()),
    );
    assert_eq!(
        read_rejection(publisher, &epoch),
        StableErrorCode::ListenerInvalid
    );

    assert_silent_close(send_raw_body(
        &socket_path,
        DescriptorPrelude::None,
        br#"{"protocol_version":1,"#,
    ));

    let late_descriptor = std::fs::File::open("/dev/null").expect("open late FD");
    let frame = encode_request_frame(&release_request()).expect("encode release frame");
    let publisher = UnixStream::connect(&socket_path).expect("connect publisher");
    let first = [IoSlice::new(&frame.as_bytes()[..1])];
    assert_eq!(
        sendmsg::<nix::sys::socket::UnixAddr>(
            publisher.as_raw_fd(),
            &first,
            &[],
            MsgFlags::empty(),
            None,
        )
        .expect("send descriptor-free prelude"),
        1
    );
    let late = [IoSlice::new(&frame.as_bytes()[1..])];
    assert!(
        sendmsg::<nix::sys::socket::UnixAddr>(
            publisher.as_raw_fd(),
            &late,
            &[ControlMessage::ScmRights(&[late_descriptor.as_raw_fd()])],
            MsgFlags::empty(),
            None,
        )
        .expect("send late descriptor")
            > 0
    );
    let _ = publisher.shutdown(std::net::Shutdown::Write);
    assert_silent_close(publisher);

    assert_eq!(
        dispatches.load(Ordering::SeqCst),
        0,
        "rejected requests never cross the mutation-dispatch boundary"
    );
    server.shutdown().await.expect("stop publisher socket");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_server_bounds_admitted_connections_until_one_completes() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let socket_path = temporary.path().join("run/publisher-v1.sock");
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let mut config = PublisherSocketConfig::for_test(socket_path.clone(), []);
    config.max_connections = 2;
    let server = PublisherSocketServer::bind(
        config,
        Arc::new(CapacityTestHandler {
            entered: entered_tx,
            release: Arc::clone(&release),
        }),
    )
    .await
    .expect("bind publisher socket");

    let mut publishers = Vec::new();
    for _ in 0..2 {
        let mut publisher = UnixStream::connect(&socket_path).expect("connect publisher");
        send_frame(&mut publisher, &release_request(), None);
        publishers.push(publisher);
    }
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
            .await
            .expect("admitted request enters handler")
            .expect("entry channel remains open");
    }

    let mut waiting = UnixStream::connect(&socket_path).expect("connect waiting publisher");
    send_frame(&mut waiting, &release_request(), None);
    assert!(
        tokio::time::timeout(Duration::from_millis(75), entered_rx.recv())
            .await
            .is_err(),
        "the configured admission cap blocks a third handler"
    );

    release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
        .await
        .expect("waiting request enters after one admitted task completes")
        .expect("entry channel remains open");

    release.add_permits(2);
    tokio::time::timeout(Duration::from_secs(1), server.shutdown())
        .await
        .expect("bounded connections drain during shutdown")
        .expect("publisher server shuts down");
    drop((publishers, waiting));
}

#[test]
fn accept_failure_backoff_grows_to_a_cap_and_resets_after_success() {
    let mut backoff = AcceptFailureBackoff::new();
    assert_eq!(backoff.next_delay(), Duration::from_millis(100));
    assert_eq!(backoff.next_delay(), Duration::from_millis(200));
    assert_eq!(backoff.next_delay(), Duration::from_millis(400));
    assert_eq!(backoff.next_delay(), Duration::from_millis(800));
    assert_eq!(backoff.next_delay(), Duration::from_secs(1));
    assert_eq!(backoff.next_delay(), Duration::from_secs(1));
    backoff.reset();
    assert_eq!(backoff.next_delay(), Duration::from_millis(100));
}

#[test]
fn real_socket_frame_authenticates_peer_without_a_descriptor() {
    let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
    send_frame(&mut sender, &release_request(), None);
    let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
    let received = receive_request(receiver, &config).expect("request is accepted");
    let ReceivedRequest::Dispatch {
        request, context, ..
    } = received
    else {
        panic!("valid request must reach dispatch");
    };
    assert_eq!(request, release_request());
    assert_eq!(context.principal.uid(), config.expected_uid);
    #[cfg(target_os = "macos")]
    {
        let (_, expected_process_id_version) =
            macos_audit_token_identity(current_macos_audit_proof())
                .expect("current audit token has a process generation");
        assert_eq!(
            context.principal.birth(),
            &PublisherProcessBirth::MacOs {
                process_id_version: expected_process_id_version,
            }
        );
    }
    assert!(context.listener.is_none());
}

#[test]
fn macos_audit_proof_parser_and_socket_binding_fail_closed() {
    let proof = MacOsAuditToken([7; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES]);
    let mut replacement = proof;
    replacement.0[MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES - size_of::<i32>()..]
        .copy_from_slice(&8_i32.to_ne_bytes());
    let expected_identity = MacOsPeerIdentity {
        user_id: 501,
        process_id: 41,
    };
    let other_user = MacOsPeerIdentity {
        user_id: 502,
        process_id: 41,
    };
    let other_process = MacOsPeerIdentity {
        user_id: 501,
        process_id: 42,
    };
    assert_eq!(
        MacOsAuditToken::parse(&proof.0).expect("exact audit proof"),
        proof
    );
    assert!(
        MacOsAuditToken::parse(&proof.0[..MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES - 1]).is_err()
    );
    assert!(
        validate_macos_peer_proof_values(
            proof,
            proof,
            expected_identity,
            expected_identity,
            expected_identity,
        )
        .is_ok()
    );

    for result in [
        validate_macos_peer_proof_values(
            proof,
            replacement,
            expected_identity,
            expected_identity,
            expected_identity,
        ),
        validate_macos_peer_proof_values(
            proof,
            proof,
            expected_identity,
            other_user,
            expected_identity,
        ),
        validate_macos_peer_proof_values(
            proof,
            proof,
            expected_identity,
            other_process,
            expected_identity,
        ),
        validate_macos_peer_proof_values(
            proof,
            proof,
            expected_identity,
            expected_identity,
            other_user,
        ),
        validate_macos_peer_proof_values(
            proof,
            proof,
            expected_identity,
            expected_identity,
            other_process,
        ),
    ] {
        assert!(matches!(
            result,
            Err(PublisherSocketError::PeerIdentityUnavailable(_))
        ));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_audit_token_generation_distinguishes_one_pid_incarnation_from_another() {
    let principal = PublisherPrincipal::new(
        501,
        41,
        PublisherProcessBirth::MacOs {
            process_id_version: 17,
        },
    );
    let replacement = PublisherPrincipal::new(
        501,
        41,
        PublisherProcessBirth::MacOs {
            process_id_version: 18,
        },
    );

    assert_ne!(principal, replacement);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_real_socket_rejects_a_forged_audit_proof() {
    let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
    let frame = encode_request_frame(&release_request()).expect("encode release frame");
    let mut proof = current_macos_audit_proof();
    proof.0[0] ^= 1;
    let mut request_start = vec![frame.as_bytes()[0]];
    request_start.extend_from_slice(&proof.0);
    assert_eq!(
        sendmsg::<nix::sys::socket::UnixAddr>(
            sender.as_raw_fd(),
            &[IoSlice::new(&request_start)],
            &[],
            MsgFlags::empty(),
            None,
        )
        .expect("send forged audit proof"),
        request_start.len()
    );
    sender
        .write_all(&frame.as_bytes()[1..])
        .expect("write request body");
    sender
        .shutdown(std::net::Shutdown::Write)
        .expect("finish publisher request");

    let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
    assert!(matches!(
        receive_request(receiver, &config),
        Err(PublisherSocketError::PeerIdentityUnavailable(_))
    ));
}

#[test]
fn process_birth_capture_rejects_a_peer_that_exits_after_lookup() {
    let checks = std::cell::Cell::new(0);
    let captures = std::cell::Cell::new(0);
    let result = capture_process_birth_while_same_peer(
        || {
            let check = checks.get();
            checks.set(check + 1);
            if check == 0 {
                Ok(41_u32)
            } else {
                Err(PublisherSocketError::PeerIdentityUnavailable(
                    "simulated peer exit".to_owned(),
                ))
            }
        },
        |peer_pid| {
            assert_eq!(*peer_pid, 41);
            captures.set(captures.get() + 1);
            Ok(42_u64)
        },
    );
    assert!(matches!(
        result,
        Err(PublisherSocketError::PeerIdentityUnavailable(message))
            if message == "simulated peer exit"
    ));
    assert_eq!(checks.get(), 2);
    assert_eq!(captures.get(), 1);
}

#[test]
fn process_birth_capture_rejects_a_changed_peer_pid() {
    let checks = std::cell::Cell::new(0);
    let result = capture_process_birth_while_same_peer(
        || {
            let check = checks.get();
            checks.set(check + 1);
            Ok(if check == 0 { 41_u32 } else { 42_u32 })
        },
        |peer_pid| {
            assert_eq!(*peer_pid, 41);
            Ok(17_u64)
        },
    );
    assert!(matches!(
        result,
        Err(PublisherSocketError::PeerIdentityUnavailable(message))
            if message == "peer process changed during identity capture"
    ));
    assert_eq!(checks.get(), 2);
}

#[test]
fn process_birth_capture_skips_lookup_for_an_already_stale_peer() {
    let captures = std::cell::Cell::new(0);
    let result = capture_process_birth_while_same_peer(
        || {
            Err::<u32, _>(PublisherSocketError::PeerIdentityUnavailable(
                "simulated stale peer".to_owned(),
            ))
        },
        |_| {
            captures.set(captures.get() + 1);
            Ok(42_u64)
        },
    );
    assert!(matches!(
        result,
        Err(PublisherSocketError::PeerIdentityUnavailable(message))
            if message == "simulated stale peer"
    ));
    assert_eq!(captures.get(), 0);
}

#[test]
fn linux_pidfd_process_identity_parser_rejects_stale_or_ambiguous_values() {
    assert_eq!(
        parse_linux_pidfd_proc_pid("pos:\t0\nflags:\t02\nPid:\t41\nNSpid:\t41\n")
            .expect("live pidfd process identity"),
        41
    );
    for invalid in [
        "",
        "Pid:\t-1\n",
        "Pid:\t0\n",
        "Pid:\tnot-a-pid\n",
        "Pid:\t41\nPid:\t42\n",
    ] {
        assert!(
            parse_linux_pidfd_proc_pid(invalid).is_err(),
            "invalid fdinfo must fail closed: {invalid:?}"
        );
    }
}

#[test]
fn linux_peer_credential_pid_must_be_positive() {
    assert_eq!(positive_linux_peer_pid(41).expect("positive peer PID"), 41);
    for invalid in [0, -1] {
        assert!(matches!(
            positive_linux_peer_pid(invalid),
            Err(PublisherSocketError::PeerIdentityUnavailable(_))
        ));
    }
}

#[test]
fn linux_peer_identity_capability_fails_closed_when_unavailable_or_malformed() {
    assert!(require_linux_peer_identity_capability(|| Ok(41)).is_ok());
    for result in [
        require_linux_peer_identity_capability(|| Ok(0)),
        require_linux_peer_identity_capability(|| {
            Err(PublisherSocketError::PeerIdentityUnavailable(
                "simulated missing SO_PEERPIDFD".to_owned(),
            ))
        }),
        require_linux_peer_identity_capability(|| parse_linux_pidfd_proc_pid("Pid:\t-1\n")),
    ] {
        assert!(matches!(
            result,
            Err(PublisherSocketError::UnsupportedPlatform)
        ));
    }
}

#[test]
fn real_socket_frame_receives_and_validates_exact_listener_capability() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
    let port = listener.local_addr().expect("listener address").port();
    let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
    send_frame(&mut sender, &acquire_request(), Some(listener.as_raw_fd()));
    let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
    let received = receive_request(receiver, &config).expect("request is accepted");
    let ReceivedRequest::Dispatch {
        request, context, ..
    } = received
    else {
        panic!("valid listener request must reach dispatch");
    };
    assert_eq!(request, acquire_request());
    let capability = context.listener.expect("listener capability");
    assert_eq!(
        capability.identity().address(),
        Ipv4Addr::LOCALHOST.octets()
    );
    assert_eq!(capability.identity().port(), port);
    drop(listener);
    assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_err());
    drop(capability);
    assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
}

#[test]
fn descriptor_contract_rejects_missing_and_surplus_descriptors() {
    let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
    send_frame(&mut sender, &acquire_request(), None);
    let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
    assert!(matches!(
        receive_request(receiver, &config),
        Err(PublisherSocketError::ListenerMissing)
    ));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
    let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
    send_frame(&mut sender, &release_request(), Some(listener.as_raw_fd()));
    assert!(matches!(
        receive_request(receiver, &config),
        Err(PublisherSocketError::InvalidDescriptorTransfer)
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_silent_request_times_out_without_entering_spawn_gate() {
    let (_sender, receiver) = UnixStream::pair().expect("socket pair");
    let barrier = Arc::new(CountingSpawnBarrier::default());
    let mut config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
    config.spawn_barrier = Some(barrier.clone());
    let mut byte = [0_u8; 1];

    assert!(matches!(
        receive_owned_request_chunk(
            &receiver,
            &mut byte,
            Instant::now() + Duration::from_millis(25),
            &config,
        ),
        Err(PublisherSocketError::FrameTimeout)
    ));
    assert_eq!(
        barrier.entries.load(Ordering::SeqCst),
        0,
        "readiness waiting must happen outside the daemon spawn gate"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_readiness_race_drops_spawn_gate_before_repolling() {
    let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
    let drain = receiver.try_clone().expect("clone receiver for race");
    let dropped = Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new()));
    let barrier = Arc::new(ReadinessRaceSpawnBarrier {
        drain,
        entries: AtomicUsize::new(0),
        dropped: Arc::clone(&dropped),
    });
    let mut config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
    config.spawn_barrier = Some(barrier.clone());

    let receiver = std::thread::spawn(move || {
        let mut byte = [0_u8; 1];
        let chunk = receive_owned_request_chunk(
            &receiver,
            &mut byte,
            Instant::now() + Duration::from_secs(1),
            &config,
        )
        .expect("second readiness event is received");
        (chunk, byte)
    });

    sender.write_all(&[1]).expect("write first readiness byte");
    let (count, changed) = &*dropped;
    let first_drop = count.lock().expect("lock guard-drop count");
    let (first_drop, timeout) = changed
        .wait_timeout_while(first_drop, Duration::from_secs(1), |count| *count < 1)
        .expect("wait for first guard drop");
    assert!(!timeout.timed_out(), "EAGAIN must drop the spawn guard");
    drop(first_drop);

    sender.write_all(&[2]).expect("write second readiness byte");
    let (chunk, byte) = receiver.join().expect("receive thread completes");
    assert_eq!(chunk.bytes, 1);
    assert_eq!(byte, [2]);
    assert_eq!(barrier.entries.load(Ordering::SeqCst), 2);
    assert_eq!(*count.lock().expect("lock final guard-drop count"), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn truncated_descriptor_control_is_owned_before_rejection() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
    let duplicates = (0..=MAX_RECEIVED_DESCRIPTORS)
        .map(|_| nix::unistd::dup(&listener).expect("duplicate listener"))
        .collect::<Vec<_>>();
    let raw_descriptors = duplicates
        .iter()
        .map(AsRawFd::as_raw_fd)
        .collect::<Vec<_>>();
    let (sender, receiver) = UnixStream::pair().expect("socket pair");
    let sent = sendmsg::<nix::sys::socket::UnixAddr>(
        sender.as_raw_fd(),
        &[IoSlice::new(&[DescriptorPrelude::Listener as u8])],
        &[ControlMessage::ScmRights(&raw_descriptors)],
        MsgFlags::empty(),
        None,
    )
    .expect("send oversized descriptor control");
    assert_eq!(sent, 1);

    let mut byte = [0_u8; 1];
    let received = receive_owned_chunk(&receiver, &mut byte, MsgFlags::MSG_CMSG_CLOEXEC)
        .expect("receive truncated control while retaining installed descriptors");
    assert!(received.flags.contains(MsgFlags::MSG_CTRUNC));
    assert_eq!(received.descriptors.len(), MAX_RECEIVED_DESCRIPTORS);
    let installed = received
        .descriptors
        .iter()
        .map(AsRawFd::as_raw_fd)
        .collect::<Vec<_>>();
    for descriptor in &received.descriptors {
        let flags = nix::fcntl::fcntl(descriptor, FcntlArg::F_GETFD)
            .expect("installed descriptor remains owned");
        assert!(FdFlag::from_bits_truncate(flags).contains(FdFlag::FD_CLOEXEC));
    }
    drop(received);
    for descriptor in installed {
        // SAFETY: querying an invalid raw descriptor is defined to fail
        // with EBADF and does not dereference user memory.
        #[allow(unsafe_code)]
        let result = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
        assert_eq!(
            result, -1,
            "installed descriptor unexpectedly remained open"
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF),
            "every installed descriptor closes on rejection"
        );
    }
}

#[test]
fn listener_front_door_collision_is_rejected() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
    let port = listener.local_addr().expect("listener address").port();
    let duplicated = nix::unistd::dup(&listener).expect("duplicate listener");
    assert!(matches!(
        validate_listener(duplicated, &BTreeSet::from([port])),
        Err(PublisherSocketError::ListenerFrontDoorConflict(actual)) if actual == port
    ));
}

#[tokio::test]
async fn stale_check_preserves_a_listener_with_a_full_backlog_without_waiting() {
    let temporary = tempfile::tempdir().unwrap();
    let run = temporary.path().join("run");
    let path = run.join("busy.sock");
    let barrier = publisher_spawn_barrier();
    // No ownership record: this must not be mistaken for a dead legacy
    // publisher just because Darwin refuses its full backlog.
    prepare_run_directory(&run, nix::unistd::geteuid().as_raw()).unwrap();
    let listener = StdUnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let identity = SocketFileIdentity::of(&fs::symlink_metadata(&path).unwrap());
    nix::sys::socket::listen(&listener, nix::sys::socket::Backlog::new(1).unwrap()).unwrap();
    let mut connections = Vec::new();
    let mut saturation_error = None;
    for _ in 0..16 {
        match connect_for_stale_check(&path, barrier.as_ref())
            .await
            .unwrap()
        {
            Ok(connection) => connections.push(connection),
            Err(error) => {
                saturation_error = Some(error);
                break;
            }
        }
    }
    let saturation_error =
        saturation_error.expect("fixture must actually fill its listener backlog");
    let started = Instant::now();
    let removal =
        remove_safe_stale_socket(&path, nix::unistd::geteuid().as_raw(), barrier.as_ref()).await;
    let after = fs::symlink_metadata(&path);
    assert!(
        matches!(&removal, Err(PublisherSocketError::UnsafeSocketOccupant(_))),
        "occupied backlog must not authorize stale-socket removal: \
         saturation={saturation_error:?}, removal={removal:?}, after={after:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    let metadata = after.expect("occupied socket must remain present");
    assert_eq!(
        (metadata.dev(), metadata.ino()),
        (identity.device, identity.inode)
    );
    drop(connections);
    drop(listener);
    remove_owned_socket(&path, identity);
}

#[tokio::test]
async fn stale_socket_cleanup_rejects_active_and_removes_inactive_occupants() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let run = temporary.path().join("run");
    let active_socket = run.join("active.sock");
    let stale_socket = run.join("stale.sock");
    prepare_run_directory(&run, nix::unistd::geteuid().as_raw()).expect("secure run dir");
    let spawn_barrier = publisher_spawn_barrier();
    let active_config =
        PublisherSocketConfig::for_current_user(active_socket.clone(), [], spawn_barrier.clone());
    let (listener, identity, ownership) = bind_socket(&active_config).await.expect("active socket");
    assert!(matches!(
        remove_safe_stale_socket(
            &active_socket,
            nix::unistd::geteuid().as_raw(),
            spawn_barrier.as_ref(),
        )
        .await,
        Err(PublisherSocketError::UnsafeSocketOccupant(_))
    ));
    assert!(active_socket.exists());
    drop(listener);
    remove_owned_socket(&active_socket, identity);
    drop(ownership);

    // A bound stream socket that was never placed into listening state is
    // the same refused-connect stale occupant left by a dead listener, but
    // cannot remain active if a parallel test child inherited its fd.
    let stale_descriptor = nix::sys::socket::socket(
        nix::sys::socket::AddressFamily::Unix,
        SockType::Stream,
        nix::sys::socket::SockFlag::empty(),
        None::<nix::sys::socket::SockProtocol>,
    )
    .expect("create stale socket fixture");
    make_close_on_exec(&stale_descriptor).expect("secure stale socket fixture");
    let stale_address = nix::sys::socket::UnixAddr::new(stale_socket.as_path())
        .expect("create stale socket address");
    nix::sys::socket::bind(stale_descriptor.as_raw_fd(), &stale_address)
        .expect("bind stale socket fixture");
    let mut ownership = SocketOwnership::acquire(&stale_socket, nix::unistd::geteuid().as_raw())
        .expect("own the fixture socket");
    ownership
        .record(SocketFileIdentity::of(
            &fs::symlink_metadata(&stale_socket).unwrap(),
        ))
        .expect("record the fixture socket before abandoning it");
    drop(stale_descriptor);
    drop(ownership);
    remove_safe_stale_socket(
        &stale_socket,
        nix::unistd::geteuid().as_raw(),
        spawn_barrier.as_ref(),
    )
    .await
    .expect("stale socket removed");
    assert!(!stale_socket.exists());
}

#[tokio::test]
async fn publisher_listener_keeps_exclusive_ownership_until_it_closes() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("run/publisher.sock");
    let config =
        PublisherSocketConfig::for_current_user(path.clone(), [], publisher_spawn_barrier());
    let (listener, identity, ownership) = bind_socket(&config).await.unwrap();
    let competing = bind_socket(&config).await;
    assert!(matches!(
        competing,
        Err(PublisherSocketError::UnsafeSocketOccupant(_))
    ));
    assert_eq!(
        SocketFileIdentity::of(&fs::symlink_metadata(&path).unwrap()),
        identity
    );
    let held_flags = fcntl(&ownership.file, FcntlArg::F_GETFD).unwrap();
    assert!(FdFlag::from_bits_truncate(held_flags).contains(FdFlag::FD_CLOEXEC));
    drop(listener);
    remove_owned_socket(&path, identity);
    drop(ownership);
    let (next, next_identity, next_ownership) = bind_socket(&config).await.unwrap();
    drop(next);
    remove_owned_socket(&path, next_identity);
    drop(next_ownership);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_unrecorded_refused_socket_is_preserved_for_inspection() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("legacy.sock");
    let descriptor = nix::sys::socket::socket(
        nix::sys::socket::AddressFamily::Unix,
        SockType::Stream,
        nix::sys::socket::SockFlag::empty(),
        None::<nix::sys::socket::SockProtocol>,
    )
    .unwrap();
    make_close_on_exec(&descriptor).unwrap();
    nix::sys::socket::bind(
        descriptor.as_raw_fd(),
        &nix::sys::socket::UnixAddr::new(path.as_path()).unwrap(),
    )
    .unwrap();
    let identity = SocketFileIdentity::of(&fs::symlink_metadata(&path).unwrap());
    drop(descriptor);
    let refused = remove_safe_stale_socket(
        &path,
        nix::unistd::geteuid().as_raw(),
        publisher_spawn_barrier().as_ref(),
    )
    .await;
    assert!(matches!(
        refused,
        Err(PublisherSocketError::UnsafeSocketOccupant(_))
    ));
    assert_eq!(
        SocketFileIdentity::of(&fs::symlink_metadata(&path).unwrap()),
        identity
    );
    remove_owned_socket(&path, identity);
}

#[test]
fn response_validation_is_exact_and_bounded() {
    assert!(validate_response_frame(&[0, 0, 0, 2, b'{', b'}']).is_ok());
    assert!(matches!(
        validate_response_frame(&[0, 0, 0, 1, b'{', b'}']),
        Err(PublisherSocketError::InvalidResponseFrame)
    ));
}

#[test]
fn trailing_buffered_bytes_are_rejected() {
    let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
    write_frame(&mut sender, &release_request(), None);
    sender.write_all(b"late").expect("trailing bytes write");
    sender
        .shutdown(std::net::Shutdown::Write)
        .expect("finish malformed publisher request");
    let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
    assert!(matches!(
        receive_request(receiver, &config),
        Err(PublisherSocketError::InvalidDescriptorTransfer)
    ));
    let mut ignored = [0_u8; 1];
    let _ = sender.read(&mut ignored);
}
