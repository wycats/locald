use super::*;
use futures::task::noop_waker;
use std::{
    collections::HashMap,
    ffi::{c_void, CString},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    task::Context,
    time::Instant,
};
use xpc_connection_sys::{
    xpc_connection_create, xpc_connection_create_from_endpoint, xpc_connection_set_context,
    xpc_connection_set_finalizer_f, xpc_endpoint_create,
};

const DEADLINE: Duration = Duration::from_secs(2);

// These native tests deliberately have no Tokio runtime. Polling is bounded
// by a wall-clock deadline rather than an async runtime whose shutdown could
// itself conceal the cleanup regression.
#[allow(clippy::disallowed_methods)]
fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    let end = Instant::now() + DEADLINE;
    let waker = noop_waker();
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(value) = Pin::new(&mut *stream).poll_next(&mut context) {
            return value;
        }
        assert!(
            Instant::now() < end,
            "stream did not answer within the test deadline"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn absent_client() -> XpcClient {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let name = CString::new(format!(
        "org.locald.cleanup-test.absent.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
    .unwrap();
    let client = XpcClient::connect(name);
    client.send_message(Message::Dictionary(HashMap::new()));
    client
}

fn pair_observed(
    observe: impl Fn(&Message) + Send + 'static,
) -> (XpcListener, XpcClient, XpcClient) {
    // An anonymous endpoint never registers a Mach service or reaches the
    // installed helper. Every reference returned here is owned by a wrapper.
    let mut listener = XpcListener::from_raw(unsafe {
        xpc_connection_create(std::ptr::null(), std::ptr::null_mut())
    });
    let endpoint = unsafe { xpc_endpoint_create(listener.connection) };
    let raw_client = unsafe { xpc_connection_create_from_endpoint(endpoint) };
    unsafe { xpc_release(endpoint as xpc_object_t) };
    let client = XpcClient::from_raw_observed(raw_client, observe);
    client.send_message(Message::Dictionary(HashMap::new()));
    let mut peer = next(&mut listener).expect("anonymous listener peer");
    assert!(matches!(next(&mut peer), Some(Message::Dictionary(_))));
    (listener, client, peer)
}

fn pair() -> (XpcListener, XpcClient, XpcClient) {
    pair_observed(|_| {})
}

struct Finalizer {
    count: Arc<AtomicUsize>,
    finished: mpsc::Sender<()>,
}

unsafe extern "C" fn finalized(context: *mut c_void) {
    let finalizer = unsafe { Box::from_raw(context.cast::<Finalizer>()) };
    finalizer.count.fetch_add(1, Ordering::SeqCst);
    let _ = finalizer.finished.send(());
}

fn finalizer(connection: xpc_connection_t) -> (Arc<AtomicUsize>, mpsc::Receiver<()>) {
    let (finished, receiver) = mpsc::channel();
    let count = Arc::new(AtomicUsize::new(0));
    let context = Box::into_raw(Box::new(Finalizer {
        count: Arc::clone(&count),
        finished,
    }));
    unsafe {
        xpc_connection_set_context(connection, context.cast());
        xpc_connection_set_finalizer_f(connection, Some(finalized));
    }
    (count, receiver)
}

#[allow(clippy::disallowed_methods)] // bounded native finalizer observation
fn wait_released(completion: std::sync::Weak<Completion>) {
    let end = Instant::now() + DEADLINE;
    while completion.upgrade().is_some() {
        assert!(
            Instant::now() < end,
            "native block retained completion after teardown"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn invalidation_before_stream_poll_does_not_wait_for_a_second_event() {
    let client = absent_client();
    client.completion.wait(DEADLINE).unwrap();
    // This ordering deadlocked the pinned upstream Drop.
    client.close(Duration::ZERO).unwrap();
    let (count, done) = finalizer(client.connection);
    let weak = Arc::downgrade(&client.completion);
    drop(client);
    done.recv_timeout(DEADLINE).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    wait_released(weak);
}

#[test]
fn consumed_invalidation_closes_the_stream_and_close_is_idempotent() {
    let mut client = absent_client();
    assert!(next(&mut client).is_none());
    client.close(DEADLINE).unwrap();
    client.close(Duration::ZERO).unwrap();
    assert!(next(&mut client).is_none());
}

#[test]
fn no_response_does_not_prevent_close_without_stream_progress() {
    let (_listener, client, _peer) = pair();
    // The peer accepted the request but intentionally sends no reply. Closing
    // does not require another response or polling the client's message queue.
    client.close(DEADLINE).unwrap();
    let (count, done) = finalizer(client.connection);
    drop(client);
    done.recv_timeout(DEADLINE).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn ordinary_response_and_listener_cleanup_release_native_owners() {
    let (mut listener, mut client, peer) = pair();
    peer.send_message(Message::Dictionary(HashMap::from([(
        CString::new("ok").unwrap(),
        Message::Bool(true),
    )])));
    assert!(matches!(next(&mut client), Some(Message::Dictionary(_))));
    let (client_count, client_done) = finalizer(client.connection);
    let (peer_count, peer_done) = finalizer(peer.connection);
    let (listener_count, listener_done) = finalizer(listener.connection);
    client.close(DEADLINE).unwrap();
    peer.close(DEADLINE).unwrap();
    listener.close(DEADLINE).unwrap();
    assert!(next(&mut listener).is_none());
    drop((client, peer, listener));
    for (count, done) in [
        (client_count, client_done),
        (peer_count, peer_done),
        (listener_count, listener_done),
    ] {
        done.recv_timeout(DEADLINE).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn interruption_is_not_final_invalidation() {
    let (_listener, mut client, peer) = pair();
    peer.close(DEADLINE).unwrap();
    drop(peer);
    assert_eq!(
        next(&mut client),
        Some(Message::Error(MessageError::ConnectionInterrupted))
    );
    assert_eq!(
        client.completion.wait(Duration::ZERO).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    client.close(DEADLINE).unwrap();
}

#[test]
fn close_deadline_and_owner_drop_allow_a_late_callback_to_finish() {
    let (entered_tx, entered) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (_listener, client, peer) = pair_observed(move |message| {
        if matches!(message, Message::Dictionary(_)) {
            let _ = entered_tx.send(());
            // Even a test failure eventually releases this native callback.
            let _ = released.recv_timeout(DEADLINE);
        }
    });
    peer.send_message(Message::Dictionary(HashMap::new()));
    entered.recv_timeout(DEADLINE).unwrap();
    let weak = Arc::downgrade(&client.completion);
    let (count, done) = finalizer(client.connection);
    let started = Instant::now();
    assert_eq!(
        client.close(Duration::from_millis(20)).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    let started = Instant::now();
    drop(client);
    assert!(started.elapsed() < Duration::from_secs(1));
    // The native callback still owns the completion and sender. Drop did not
    // free state it needs, replace the callback, or create another worker.
    assert!(weak.upgrade().is_some());
    release.send(()).unwrap();
    done.recv_timeout(DEADLINE).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    wait_released(weak);
}

fn fd_reply(fd: std::os::fd::RawFd) -> Message {
    Message::Dictionary(HashMap::from([(
        CString::new("fd").unwrap(),
        Message::Fd(fd),
    )]))
}

#[allow(clippy::disallowed_methods)] // bounded synchronous socket EOF observation
fn assert_peer_closed(mut stream: UnixStream) {
    // Darwin can reject SO_RCVTIMEO once the peer is closed. Nonblocking reads
    // preserve the actual EOF check without changing socket timeout options.
    stream.set_nonblocking(true).unwrap();
    let end = Instant::now() + DEADLINE;
    let mut byte = [0];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < end, "a received descriptor leaked");
                std::thread::sleep(Duration::from_millis(1));
            }
            other => panic!("expected peer EOF, received {:?}", other),
        }
    }
}

#[test]
fn unread_nested_descriptor_is_closed_when_client_drops() {
    let (arrived_tx, arrived) = mpsc::channel();
    let (_listener, client, peer) = pair_observed(move |message| {
        if matches!(message, Message::Dictionary(_)) {
            let _ = arrived_tx.send(());
        }
    });
    let (opposite, transferred) = UnixStream::pair().unwrap();
    peer.send_message(fd_reply(transferred.as_raw_fd()));
    drop(transferred);
    arrived.recv_timeout(DEADLINE).unwrap();
    client.close(DEADLINE).unwrap();
    // The descriptor was never yielded by the Rust stream.
    drop(client);
    assert_peer_closed(opposite);
}

#[test]
fn rejected_late_descriptor_is_closed_after_owner_drop() {
    let (entered_tx, entered) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (_listener, client, peer) = pair_observed(move |message| {
        if matches!(message, Message::Dictionary(_)) {
            let _ = entered_tx.send(());
            let _ = released.recv_timeout(DEADLINE);
        }
    });
    let (opposite, transferred) = UnixStream::pair().unwrap();
    peer.send_message(fd_reply(transferred.as_raw_fd()));
    drop(transferred);
    entered.recv_timeout(DEADLINE).unwrap();
    assert!(client.close(Duration::ZERO).is_err());
    let (count, done) = finalizer(client.connection);
    drop(client);
    release.send(()).unwrap();
    done.recv_timeout(DEADLINE).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_peer_closed(opposite);
}

#[test]
fn received_descriptor_can_outlive_message_and_connection() {
    let (_listener, mut client, peer) = pair();
    let (mut opposite, transferred) = UnixStream::pair().unwrap();
    peer.send_message(fd_reply(transferred.as_raw_fd()));
    drop(transferred);
    let Some(Message::Dictionary(mut dictionary)) = next(&mut client) else {
        panic!("descriptor reply")
    };
    let Message::ReceivedFd(fd) = dictionary.remove(&CString::new("fd").unwrap()).unwrap() else {
        panic!("owned received descriptor")
    };
    let mut retained = UnixStream::from(fd.into_owned_fd());
    drop(dictionary);
    client.close(DEADLINE).unwrap();
    drop(client);
    opposite.write_all(b"x").unwrap();
    retained.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut byte = [0];
    retained.read_exact(&mut byte).unwrap();
    assert_eq!(byte, *b"x");
    drop(retained);
    assert_peer_closed(opposite);
}
