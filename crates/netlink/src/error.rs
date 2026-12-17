// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::io;

/// Errors returned by this crate.
#[derive(Debug)]
pub enum Error {
    /// The kernel rejected a request; `source` carries the errno.
    Kernel {
        source: io::Error,
        /// Extended-ACK text, when the kernel supplied one.
        message: Option<String>,
    },
    /// A socket syscall failed.
    Io(io::Error),
    /// No reply arrived within the socket's receive timeout.
    Timeout,
    /// A dump changed while being read (`NLM_F_DUMP_INTR`) on every attempt.
    DumpInterrupted,
    /// A kernel message could not be decoded.
    Malformed(&'static str),
    /// A request argument was out of range.
    InvalidArgument(&'static str),
}

impl Error {
    pub(crate) fn from_errno(errno: i32, message: Option<String>) -> Self {
        Error::Kernel {
            source: io::Error::from_raw_os_error(errno),
            message,
        }
    }

    /// The positive errno carried by a kernel or syscall error.
    #[must_use]
    pub fn errno(&self) -> Option<i32> {
        match self {
            Error::Kernel { source, .. } | Error::Io(source) => source.raw_os_error(),
            Error::Timeout => Some(libc::EAGAIN),
            _ => None,
        }
    }

    /// True for `EOPNOTSUPP`.
    #[must_use]
    pub fn is_not_supported(&self) -> bool {
        self.errno() == Some(libc::EOPNOTSUPP)
    }

    /// True for `EEXIST`.
    #[must_use]
    pub fn is_exists(&self) -> bool {
        self.errno() == Some(libc::EEXIST)
    }

    /// True for `ENOENT`.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        self.errno() == Some(libc::ENOENT)
    }

    /// A dump the kernel interrupted, or refused while an earlier one ran.
    pub(crate) fn is_dump_retryable(&self) -> bool {
        matches!(self, Error::DumpInterrupted) || self.errno() == Some(libc::EBUSY)
    }

    /// True if notifications were dropped (`ENOBUFS`): resynchronise state.
    #[must_use]
    pub fn is_overrun(&self) -> bool {
        matches!(self, Error::Io(e) if e.raw_os_error() == Some(libc::ENOBUFS))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Kernel {
                source,
                message: Some(m),
            } => write!(f, "netlink: {source} ({m})"),
            Error::Kernel { source, .. } => write!(f, "netlink: {source}"),
            Error::Io(e) => write!(f, "netlink socket: {e}"),
            Error::Timeout => f.write_str("netlink: timed out waiting for reply"),
            Error::DumpInterrupted => f.write_str("netlink: dump interrupted"),
            Error::Malformed(what) => write!(f, "netlink: malformed {what}"),
            Error::InvalidArgument(what) => write!(f, "netlink: invalid {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Kernel { source, .. } | Error::Io(source) => Some(source),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        if matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) {
            Error::Timeout
        } else {
            Error::Io(e)
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
