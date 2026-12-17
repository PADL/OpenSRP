// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::error::Error;
use std::fmt;

use crate::base::error::CodecError;

/// Errors from the MRP model, applications and controller.
#[derive(Debug)]
pub enum MrpError {
    Codec(CodecError),
    ApplicationAlreadyRegistered,
    UnknownApplication,
    ParticipantNotFound,
    PortAlreadyExists,
    PortNotFound,
    /// A vector carries fewer events than NumberOfValues.
    BadVectorAttribute,
    /// No attribute matches the request.
    InvalidAttributeValue,
    /// A bridge (kernel) operation failed.
    Bridge(Box<dyn Error + Send + Sync>),
}

impl MrpError {
    /// Boxes a bridge error.
    pub fn bridge(error: impl Error + Send + Sync + 'static) -> Self {
        Self::Bridge(Box::new(error))
    }
}

impl fmt::Display for MrpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codec(e) => write!(f, "codec error: {e}"),
            Self::ApplicationAlreadyRegistered => f.write_str("application already registered"),
            Self::UnknownApplication => f.write_str("unknown application"),
            Self::ParticipantNotFound => f.write_str("participant not found"),
            Self::PortAlreadyExists => f.write_str("port already exists"),
            Self::PortNotFound => f.write_str("port not found"),
            Self::BadVectorAttribute => f.write_str("bad vector attribute"),
            Self::InvalidAttributeValue => f.write_str("invalid attribute value"),
            Self::Bridge(e) => write!(f, "bridge error: {e}"),
        }
    }
}

impl Error for MrpError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Codec(e) => Some(e),
            Self::Bridge(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl From<CodecError> for MrpError {
    fn from(e: CodecError) -> Self {
        Self::Codec(e)
    }
}

pub type MrpResult<T, E = MrpError> = std::result::Result<T, E>;
