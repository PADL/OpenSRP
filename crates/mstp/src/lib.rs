// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Client for mstpd's control socket (CIST port role and state), laid out after
//! mstpd's headers; `MstpClient` is non-blocking, driven by an external loop.

#![allow(
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    reason = "every fallible call returns this crate's documented Error"
)]

mod client;
mod sys;
mod wire;

use core::fmt;
use std::io;

pub use client::{DEFAULT_REQUEST_TIMEOUT, MstpClient, MstpEvent, RequestId};
pub use wire::{
    CIST_PORT_STATUS_SIZE, CMD_GET_CIST_PORT_STATUS, CistPortStatus, HEADER_SIZE, LOG_STRING_LEN,
    MAX_REPLY_SIZE, PortRole, PortState, REQUEST_SIZE, ROLE_OFFSET, SERVER_NAME, STATE_OFFSET,
    cist_port_status_request, parse_cist_port_status_reply,
};

#[derive(Debug)]
pub enum Error {
    /// Socket failure, including mstpd not running.
    Io(io::Error),
    TimedOut,
    /// mstpd's handler returned this non-zero result.
    Rejected(i32),
    Truncated,
    UnknownRole(i32),
    UnknownState(i32),
    /// An earlier request on the same connection failed.
    ConnectionDropped,
    /// mstpd's receive queue is full; nothing was sent, so retry later.
    Busy,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "mstpd socket: {e}"),
            Self::TimedOut => f.write_str("mstpd did not reply in time"),
            Self::Rejected(res) => write!(f, "mstpd rejected the request ({res})"),
            Self::Truncated => f.write_str("truncated mstpd reply"),
            Self::UnknownRole(v) => write!(f, "unknown port role {v}"),
            Self::UnknownState(v) => write!(f, "unknown port state {v}"),
            Self::ConnectionDropped => f.write_str("mstpd connection dropped"),
            Self::Busy => f.write_str("mstpd is busy"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
