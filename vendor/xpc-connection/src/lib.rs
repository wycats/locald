//! Owned XPC connections with explicit bounded close and nonblocking Drop.
#![cfg(target_os = "macos")]

mod message;
mod received_fd;
pub use message::*;
pub use received_fd::ReceivedFd;

use block::ConcreteBlock;
use futures::{
    channel::mpsc::{unbounded, UnboundedReceiver},
    Stream,
};
use std::{
    ffi::CStr,
    io,
    ops::Deref,
    pin::Pin,
    sync::{Arc, Condvar, Mutex},
    task::Poll,
    time::Duration,
};
use xpc_connection_sys::{
    _xpc_error_connection_invalid, xpc_connection_cancel, xpc_connection_create_mach_service,
    xpc_connection_resume, xpc_connection_send_message, xpc_connection_set_event_handler,
    xpc_connection_t, xpc_object_t, xpc_release, XPC_CONNECTION_MACH_SERVICE_LISTENER,
    XPC_CONNECTION_MACH_SERVICE_PRIVILEGED,
};

fn is_final_invalidation(event: xpc_object_t) -> bool {
    // Only this native event establishes final invalidation. Other XPC errors
    // must not accidentally satisfy close's completion condition.
    std::ptr::eq(
        event.cast_const(),
        std::ptr::addr_of!(_xpc_error_connection_invalid).cast::<std::ffi::c_void>(),
    )
}

/// Native final invalidation, independent of whether a stream consumer runs.
#[derive(Debug, Default)]
struct Completion {
    invalid: Mutex<bool>,
    changed: Condvar,
}

impl Completion {
    fn finish(&self) {
        *self
            .invalid
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.changed.notify_all();
    }

    fn wait(&self, timeout: Duration) -> io::Result<()> {
        let invalid = self
            .invalid
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (invalid, _) = self
            .changed
            .wait_timeout_while(invalid, timeout, |invalid| !*invalid)
            .unwrap_or_else(|error| error.into_inner());
        if *invalid {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "XPC connection cleanup did not complete before its deadline",
            ))
        }
    }
}

// SAFETY: Constructors activate every connection, and none of this wrapper's
// APIs suspend it. The SDK permits releasing an activated, unsuspended
// connection without waiting for cancellation. XPC retains its heap-copied
// event block until native teardown. That block owns all captured Rust state;
// it never borrows a client/listener or their receiver. Late delivery can only
// fail a non-panicking channel send, disposing the owned message.
fn cancel_and_release(connection: xpc_connection_t) {
    unsafe {
        xpc_connection_cancel(connection);
        xpc_release(connection as xpc_object_t);
    }
}

#[derive(Debug)]
pub struct XpcListener {
    connection: xpc_connection_t,
    receiver: UnboundedReceiver<XpcClient>,
    completion: Arc<Completion>,
}

impl PartialEq for XpcListener {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.connection, other.connection)
    }
}

impl Drop for XpcListener {
    fn drop(&mut self) {
        self.receiver.close();
        cancel_and_release(self.connection);
    }
}

impl Stream for XpcListener {
    type Item = XpcClient;
    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        Stream::poll_next(Pin::new(&mut self.receiver), cx)
    }
}

impl XpcListener {
    /// Takes an owned, inactive listener connection and activates it.
    fn from_raw(connection: xpc_connection_t) -> Self {
        let (sender, receiver) = unbounded();
        let completion = Arc::new(Completion::default());
        let callback_completion = Arc::clone(&completion);
        let block = ConcreteBlock::new(move |event| {
            let invalid = is_final_invalidation(event);
            if let Message::Client(client) = xpc_object_to_message(event) {
                let _ = sender.unbounded_send(client);
            }
            if invalid {
                sender.close_channel();
                callback_completion.finish();
            }
        })
        .copy();
        unsafe {
            xpc_connection_set_event_handler(connection, block.deref() as *const _ as *mut _);
            xpc_connection_resume(connection);
        }
        Self {
            connection,
            receiver,
            completion,
        }
    }

    pub fn listen(name: impl AsRef<CStr>) -> Self {
        let connection = unsafe {
            xpc_connection_create_mach_service(
                name.as_ref().as_ptr(),
                std::ptr::null_mut(),
                XPC_CONNECTION_MACH_SERVICE_LISTENER as u64,
            )
        };
        Self::from_raw(connection)
    }

    /// Cancel and wait at most `timeout` for native final invalidation.
    /// A timeout does not prevent safely dropping this owner afterwards.
    pub fn close(&self, timeout: Duration) -> io::Result<()> {
        unsafe { xpc_connection_cancel(self.connection) };
        self.completion.wait(timeout)
    }
}

#[derive(Debug)]
pub struct XpcClient {
    connection: xpc_connection_t,
    receiver: UnboundedReceiver<Message>,
    completion: Arc<Completion>,
}

// Native connections support cross-thread use; the receiver has one Rust owner.
unsafe impl Send for XpcClient {}

impl PartialEq for XpcClient {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.connection, other.connection)
    }
}

impl Drop for XpcClient {
    fn drop(&mut self) {
        self.receiver.close();
        cancel_and_release(self.connection);
    }
}

impl Stream for XpcClient {
    type Item = Message;
    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        match Stream::poll_next(Pin::new(&mut self.receiver), cx) {
            Poll::Ready(Some(Message::Error(MessageError::ConnectionInvalid))) => Poll::Ready(None),
            value => value,
        }
    }
}

impl XpcClient {
    /// Takes an owned, inactive connection and activates it.
    fn from_raw(connection: xpc_connection_t) -> Self {
        Self::from_raw_observed(connection, |_| {})
    }

    // The observer is private and only used by tests to hold native callbacks
    // while exercising caller timeout and Drop. Production supplies a no-op.
    fn from_raw_observed(
        connection: xpc_connection_t,
        observe: impl Fn(&Message) + Send + 'static,
    ) -> Self {
        let (sender, receiver) = unbounded();
        let completion = Arc::new(Completion::default());
        let callback_completion = Arc::clone(&completion);
        let block = ConcreteBlock::new(move |event| {
            let invalid = is_final_invalidation(event);
            let message = xpc_object_to_message(event);
            observe(&message);
            let _ = sender.unbounded_send(message);
            if invalid {
                sender.close_channel();
                callback_completion.finish();
            }
        })
        .copy();
        unsafe {
            xpc_connection_set_event_handler(connection, block.deref() as *const _ as *mut _);
            xpc_connection_resume(connection);
        }
        Self {
            connection,
            receiver,
            completion,
        }
    }

    pub fn connect(name: impl AsRef<CStr>) -> Self {
        let connection = unsafe {
            xpc_connection_create_mach_service(
                name.as_ref().as_ptr(),
                std::ptr::null_mut(),
                XPC_CONNECTION_MACH_SERVICE_PRIVILEGED as u64,
            )
        };
        Self::from_raw(connection)
    }

    pub fn send_message(&self, message: Message) {
        let object = message_to_xpc_object(message);
        unsafe {
            xpc_connection_send_message(self.connection, object);
            xpc_release(object);
        }
    }

    /// Cancel and wait at most `timeout` for native final invalidation.
    /// A timeout does not prevent safely dropping this owner afterwards.
    pub fn close(&self, timeout: Duration) -> io::Result<()> {
        unsafe { xpc_connection_cancel(self.connection) };
        self.completion.wait(timeout)
    }

    #[cfg(feature = "audit_token")]
    pub fn audit_token(&self) -> [u8; 32] {
        extern "C" {
            fn xpc_connection_get_audit_token(
                connection: xpc_connection_t,
                token: *mut std::ffi::c_void,
            );
        }
        let mut token = [0; 32];
        unsafe { xpc_connection_get_audit_token(self.connection, token.as_mut_ptr().cast()) };
        token
    }
}

#[cfg(test)]
mod tests;
