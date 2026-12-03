//! Durable launch records, written straight to the retained launch log.
//!
//! A launch crosses three processes before tracing exists: the launcher, the
//! forked supervisor and the candidate up to daemon control. Each writes whole
//! lines to the same append-only log with one `write`. Every line carries the
//! system-wide monotonic clock, so intervals between processes can be read
//! directly.
//!
//! Three kinds of record appear, and only the first is a pair:
//!
//! - `start` and `return` bracket an operation in one process. A `start`
//!   with no `return` from the same PID locates work that never finished.
//! - `completed` reports a finished operation whose start could not be
//!   written: the reservation precedes the log it is recorded in.
//! - Every other event is a fact with no duration. `launch.candidate_exec
//!   attempt` is one of these, because a successful exec does not return. Its
//!   acknowledgement is `daemon.entry start` from the same PID; a `failed`
//!   note follows otherwise. An attempt followed by neither is a candidate
//!   still inside exec or not yet at daemon entry.
//!
//! This code also runs after `fork`, where allocation and formatting are not
//! available. Lines are assembled in a fixed buffer and silently truncated.
//! Operation and event names are static; values are identifiers and numbers,
//! never paths, arguments or error text.
#![allow(unsafe_code)]

use nix::libc;
use std::os::fd::RawFd;

/// Microseconds on the system-wide monotonic clock.
pub(super) fn monotonic_us() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec; clock_gettime is async-signal-safe.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
    (now.tv_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add(now.tv_nsec as u64 / 1_000)
}

/// Bytes assembled without allocation; excess input is dropped.
pub(super) struct Line<const CAPACITY: usize> {
    bytes: [u8; CAPACITY],
    len: usize,
}

impl<const CAPACITY: usize> Line<CAPACITY> {
    pub(super) const fn new() -> Self {
        Self {
            bytes: [0; CAPACITY],
            len: 0,
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if let Some(slot) = self.bytes.get_mut(self.len) {
                *slot = byte;
                self.len = self.len.saturating_add(1);
            }
        }
    }

    pub(super) fn push_number(&mut self, mut value: u64) {
        let mut digits = [0_u8; 20];
        let mut at = digits.len();
        loop {
            at = at.saturating_sub(1);
            if let Some(digit) = digits.get_mut(at) {
                *digit = b'0'.saturating_add((value % 10) as u8);
            }
            value /= 10;
            if value == 0 || at == 0 {
                break;
            }
        }
        if let Some(significant) = digits.get(at..) {
            self.push(significant);
        }
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }
}

/// One line of the launch log.
pub(super) struct Record(Line<320>);

impl Record {
    fn new(operation: &[u8], event: &[u8]) -> Self {
        let mut line = Line::new();
        line.push(b"locald_startup pid=");
        // SAFETY: getpid has no preconditions and is async-signal-safe.
        line.push_number(unsafe { libc::getpid() } as u64);
        line.push(b" operation=");
        line.push(operation);
        line.push(b" event=");
        line.push(event);
        line.push(b" monotonic_us=");
        line.push_number(monotonic_us());
        Self(line)
    }

    /// Entry into an operation that might not return.
    pub(super) fn start(operation: &[u8]) -> Self {
        Self::new(operation, b"start")
    }

    /// Return from an operation begun at `started_us`, without its error text.
    pub(super) fn finish(operation: &[u8], started_us: u64, succeeded: bool) -> Self {
        let outcome: &[u8] = if succeeded { b"ok" } else { b"error" };
        Self::new(operation, b"return")
            .text(b"outcome", outcome)
            .number(b"elapsed_us", monotonic_us().saturating_sub(started_us))
    }

    /// A finished operation whose start preceded the log.
    pub(super) fn completed(operation: &[u8], started_us: u64) -> Self {
        Self::new(operation, b"completed")
            .number(b"elapsed_us", monotonic_us().saturating_sub(started_us))
    }

    /// A fact with no duration, such as a signal sent or a child reaped.
    pub(super) fn note(operation: &[u8], event: &[u8]) -> Self {
        Self::new(operation, event)
    }

    /// Add an identifier. Anything outside `[A-Za-z0-9._-]` becomes `_`.
    pub(super) fn text(mut self, name: &[u8], value: &[u8]) -> Self {
        self.0.push(b" ");
        self.0.push(name);
        self.0.push(b"=");
        for &byte in value {
            let plain = byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-');
            self.0.push(&[if plain { byte } else { b'_' }]);
        }
        self
    }

    pub(super) fn number(mut self, name: &[u8], value: u64) -> Self {
        self.0.push(b" ");
        self.0.push(name);
        self.0.push(b"=");
        self.0.push_number(value);
        self
    }

    /// Append the line. A failed diagnostic write never changes the launch.
    pub(super) fn write(mut self, log: Option<RawFd>) {
        let Some(log) = log else { return };
        self.0.push(b"\n");
        let line = self.0.as_bytes();
        // SAFETY: `line` is valid for `line.len()` bytes; write is async-signal-safe.
        unsafe { libc::write(log, line.as_ptr().cast(), line.len()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_truncation_never_overrun_the_buffer() {
        let mut line = Line::<8>::new();
        line.push_number(0);
        line.push(b"-");
        line.push_number(u64::MAX);
        assert_eq!(line.as_bytes(), b"0-184467");

        let mut line = Line::<32>::new();
        line.push_number(u64::MAX);
        assert_eq!(line.as_bytes(), b"18446744073709551615");
    }

    #[test]
    fn values_cannot_forge_fields_or_lines() {
        let record = Record::note(b"launch.fixture", b"noted")
            .text(b"launch", b"a b=c\nlocald_startup /private/path")
            .number(b"exit", 3);
        let line = String::from_utf8(record.0.as_bytes().to_vec()).unwrap();
        assert!(line.ends_with(" launch=a_b_c_locald_startup__private_path exit=3"));
        assert!(line.starts_with(&format!(
            "locald_startup pid={} operation=launch.fixture event=noted monotonic_us=",
            std::process::id()
        )));
    }
}
