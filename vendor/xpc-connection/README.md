# locald's XPC cleanup patch

This is the `xpc-connection` crate from
[`dfrankland/xpc-connection-rs`](https://github.com/dfrankland/xpc-connection-rs),
revision `cd4fb3d05edb4292ccb9566ae27cdeb874222d2a`, version 0.2.3.
The original MIT license is retained. The generated sys bindings still use
the original locked Git dependency. This directory is maintained in locald
so the correction is reviewable without modifying a shared Cargo cache.

The original Drop replaced the native handler and waited indefinitely for a
new invalidation callback. If native invalidation had already happened but
Rust had not polled the stream, that callback never arrived. The correction
keeps one handler and records native invalidation independently of polling.
`close(Duration)` waits only for the given duration. Drop cancels and releases
without waiting, including after a close timeout.

Every connection is activated and never suspended. Apple's XPC connection
contract permits releasing such connections when no longer needed. Native
event blocks are heap-copied and retained by XPC; their captures own their
channel sender and shared completion state. They do not borrow the Rust
client/listener. Consequently a callback can safely finish after the Rust
owner is dropped. Native teardown releases the block and its captures; no
background waiter or permanent quarantine is created. A close timeout is
not a claim that native cleanup has completed.

Outbound `Message::Fd` remains a borrowed descriptor. Incoming XPC descriptors
are duplicated into `Message::ReceivedFd`, which owns its descriptor and
closes it on drop. Unread, rejected, or nested messages therefore release
their descriptors, including when an owner stops waiting. To retain one,
consume it with `ReceivedFd::into_owned_fd()`.

The tests use anonymous endpoints or nonexistent process-specific service
names. They do not contact the installed locald helper or system services.
The old upstream tests that contacted `com.apple.blued` and a registered echo
service are intentionally not used. The crate is empty on other platforms
so the workspace's Linux tests do not try to link macOS XPC.
