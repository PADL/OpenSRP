// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::io;

use mrp::model::PortId;

/// Errors of the Linux platform.
#[derive(Debug)]
pub enum Error {
    Netlink(netlink::Error),
    Io(io::Error),
    Pmc(pmc::ClientError),
    /// No bridge (or more than one) of this name.
    BridgeNotFound(String),
    /// The bridge device itself went away.
    BridgeRemoved,
    PortNotFound(PortId),
    /// The port or driver lacks the facility.
    NotSupported,
    /// An SR class queue layout the port cannot hold (35.2.2.8.7 egressPortIsNotAvbCapable).
    EgressPortNotAvbCapable,
    InvalidArgument(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Netlink(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
            Self::Pmc(e) => write!(f, "pmc: {e}"),
            Self::BridgeNotFound(name) => write!(f, "bridge {name} not found"),
            Self::BridgeRemoved => f.write_str("bridge device removed"),
            Self::PortNotFound(id) => write!(f, "port {id} not found"),
            Self::NotSupported => f.write_str("not supported"),
            Self::EgressPortNotAvbCapable => f.write_str("egress port is not AVB capable"),
            Self::InvalidArgument(what) => write!(f, "invalid {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Netlink(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Pmc(e) => Some(e),
            _ => None,
        }
    }
}

impl From<netlink::Error> for Error {
    fn from(e: netlink::Error) -> Self {
        Self::Netlink(e)
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<pmc::ClientError> for Error {
    fn from(e: pmc::ClientError) -> Self {
        Self::Pmc(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
