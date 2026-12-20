//! Thin, explicit wrappers over the camera's libc.
//!
//! The engine cannot use Rust's `std` (see the crate documentation), so the few
//! POSIX calls it needs are wrapped here by hand. Two rules keep this safe on
//! the board's uClibc runtime:
//!
//! * Structures passed across the libc boundary are defined *here* to the
//!   kernel's layout where the `libc` crate's definition follows musl and would
//!   differ, notably `struct timeval` (musl's 32-bit targets use a 64-bit
//!   `time_t`) and `struct sigaction` (which is why the engine uses `signal`).
//! * Nothing else is passed but integers and pointers.

use core::ffi::c_int;
use core::fmt;

pub mod alloc;
pub(crate) mod event;
pub mod file;
pub mod net;
pub mod signal;
pub mod sync;
pub mod thread;
pub mod v4l2;

/// A failed libc or vendor call.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Error {
    cause: Cause,
}

/// What produced the failure.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// A libc call set `errno`.
    Errno(c_int),
    /// A vendor library returned a non-zero status of its own.
    Vendor(i32),
}

impl Error {
    /// Capture the current `errno`.
    pub(crate) fn last() -> Self {
        Self {
            // SAFETY: `__errno_location` always returns a valid, aligned pointer
            // to the calling thread's `errno`, read here on that same thread.
            cause: Cause::Errno(unsafe { *libc::__errno_location() }),
        }
    }

    /// Build an error for a known `errno` value.
    pub const fn from_errno(errno: c_int) -> Self {
        Self {
            cause: Cause::Errno(errno),
        }
    }

    /// Build an error from a vendor library's status code.
    ///
    /// Vendor calls report failure as a negative or otherwise non-zero status
    /// whose meaning is library-specific, so it is kept as-is instead of being
    /// mapped onto an `errno`.
    pub const fn from_vendor_status(status: i32) -> Self {
        Self {
            cause: Cause::Vendor(status),
        }
    }

    /// The `errno` value, when the failure came from libc.
    pub const fn errno(self) -> Option<c_int> {
        match self.cause {
            Cause::Errno(errno) => Some(errno),
            Cause::Vendor(_) => None,
        }
    }

    /// The vendor status code, when the failure came from a vendor library.
    pub const fn vendor_status(self) -> Option<i32> {
        match self.cause {
            Cause::Errno(_) => None,
            Cause::Vendor(status) => Some(status),
        }
    }

    /// The message for this failure, for diagnostics.
    pub fn message(self) -> &'static str {
        match self.cause {
            // uClibc's strerror may reuse mutable storage. Keep diagnostics
            // reentrant without adding a target-specific strerror_r ABI; both
            // formatting implementations also print the exact errno.
            Cause::Errno(errno) => match errno {
                libc::EACCES => "Permission denied",
                libc::EADDRINUSE => "Address already in use",
                libc::EAGAIN => "Resource temporarily unavailable",
                libc::EBADF => "Bad file descriptor",
                libc::EBUSY => "Device or resource busy",
                libc::ECONNRESET => "Connection reset by peer",
                libc::EINTR => "Interrupted system call",
                libc::EINVAL => "Invalid argument",
                libc::EIO => "Input/output error",
                libc::EMFILE => "Too many open files",
                libc::ENODEV => "No such device",
                libc::ENOENT => "No such file or directory",
                libc::ENOMEM => "Cannot allocate memory",
                libc::ENOSPC => "No space left on device",
                libc::ENOTTY => "Inappropriate ioctl for device",
                libc::EPERM => "Operation not permitted",
                libc::EPIPE => "Broken pipe",
                libc::ETIMEDOUT => "Connection timed out",
                _ => "unknown error",
            },
            Cause::Vendor(_) => "vendor library error",
        }
    }

    /// Whether the call was interrupted by a signal.
    pub(crate) const fn is_interrupted(self) -> bool {
        matches!(self.cause, Cause::Errno(libc::EINTR))
    }

    /// Whether a non-blocking or timed-out call would have blocked.
    ///
    /// `EWOULDBLOCK` is the same value as `EAGAIN` on Linux.
    pub(crate) const fn would_block(self) -> bool {
        matches!(self.cause, Cause::Errno(libc::EAGAIN))
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.cause {
            Cause::Errno(errno) => write!(formatter, "errno {errno}: {}", self.message()),
            Cause::Vendor(status) => {
                write!(formatter, "vendor status {status}: {}", self.message())
            }
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.cause {
            Cause::Errno(errno) => write!(formatter, "{} (errno {errno})", self.message()),
            Cause::Vendor(status) => write!(formatter, "{} (status {status})", self.message()),
        }
    }
}

impl core::error::Error for Error {}

#[test]
fn unknown_errno_messages_are_stable_and_codes_remain_visible() {
    let error = Error::from_errno(-12345);
    let message = error.message();
    assert_eq!(
        Error::from_errno(libc::EINVAL).message(),
        "Invalid argument"
    );
    assert_eq!(Error::from_errno(-54321).message(), "unknown error");
    assert_eq!(message, "unknown error");
    assert_eq!(std::format!("{error}"), "unknown error (errno -12345)");
}

/// Longest diagnostic line kept as one write.
///
/// Assembling the line first matters: several threads log, and a line split
/// across writes could interleave with another thread's and become unreadable.
/// Longer lines are truncated rather than dropped. One byte is kept back for the
/// newline, so a full line still ends where it should and the next one starts
/// where it should.
const LOG_LINE_LEN: usize = 256;

/// Bytes of the line available to the message itself.
const LOG_MESSAGE_LEN: usize = LOG_LINE_LEN - 1;

/// Write one diagnostic line to stderr, best effort.
///
/// Lines keep the reference engine's `media_key=value` shape, which the boot
/// console and the operator's shell are read by hand.
pub fn log(arguments: fmt::Arguments<'_>) {
    struct Line {
        bytes: [u8; LOG_LINE_LEN],
        len: usize,
    }

    impl fmt::Write for Line {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let room = LOG_MESSAGE_LEN - self.len;
            let taken = text.len().min(room);
            self.bytes[self.len..self.len + taken].copy_from_slice(&text.as_bytes()[..taken]);
            self.len += taken;
            // Truncating is not an error: the line is a diagnostic.
            Ok(())
        }
    }

    let mut line = Line {
        bytes: [0_u8; LOG_LINE_LEN],
        len: 0,
    };
    let _ = fmt::Write::write_fmt(&mut line, arguments);
    let _ = fmt::Write::write_str(&mut line, "\n");
    let mut remaining = &line.bytes[..line.len.min(LOG_LINE_LEN)];
    while !remaining.is_empty() {
        // SAFETY: `remaining` is a live, initialized slice of `line.bytes`, so the
        // pointer is valid for reads of `remaining.len()` bytes during the call.
        let written = unsafe {
            libc::write(
                libc::STDERR_FILENO,
                remaining.as_ptr() as *const core::ffi::c_void,
                remaining.len(),
            )
        };
        if written <= 0 {
            return;
        }
        remaining = &remaining[written as usize..];
    }
}

/// Log one diagnostic line: `media_log!("media_key={}", value)`.
macro_rules! media_log {
    ($($argument:tt)*) => {
        $crate::platform::log(format_args!($($argument)*))
    };
}

pub(crate) use media_log;

/// Sleep for the given number of microseconds.
///
/// `usleep` takes an unsigned integer, so no structure crosses the boundary and
/// the reference engine's sleeps map over directly.
pub fn sleep_us(microseconds: u32) {
    // SAFETY: `usleep` takes a plain integer and touches no Rust memory.
    unsafe { libc::usleep(microseconds) };
}

/// Terminate immediately, without running destructors.
pub fn exit(code: c_int) -> ! {
    // SAFETY: `_exit` takes an integer and never returns; skipping destructors and
    // atexit handlers is the documented intent and leaves no memory unsound.
    unsafe { libc::_exit(code) }
}
