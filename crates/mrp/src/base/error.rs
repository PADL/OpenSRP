// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;

/// Errors from decoding or reconstructing MRPDUs and attribute values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodecError {
    /// The input ended inside a field.
    Truncated,
    /// A length field disagrees with the octets present (10.8.3).
    BadPduLength,
    /// A Message's EndMark is not 0x0000.
    BadPduEndMark,
    /// A reserved LeaveAllEvent value (10.8.2.6).
    InvalidLeaveAllEvent,
    /// An AttributeType the application does not define.
    UnknownAttributeType,
    /// A reserved AttributeEvent value (10.8.2.9).
    UnknownAttributeEvent,
    InvalidAttributeValue,
    InvalidFailureCode,
    InvalidSrClassId,
    InvalidSrClassPriority,
    InvalidSrClassVid,
    /// A value outside its domain, e.g. an address past 48 bits.
    InvalidArgument,
    /// A link speed the shaper credits cannot be computed at.
    InvalidLinkSpeed,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "input truncated",
            Self::BadPduLength => "bad PDU length",
            Self::BadPduEndMark => "bad PDU end mark",
            Self::InvalidLeaveAllEvent => "invalid LeaveAllEvent",
            Self::UnknownAttributeType => "unknown attribute type",
            Self::UnknownAttributeEvent => "unknown attribute event",
            Self::InvalidAttributeValue => "invalid attribute value",
            Self::InvalidFailureCode => "invalid failure code",
            Self::InvalidSrClassId => "invalid SR class ID",
            Self::InvalidSrClassPriority => "invalid SR class priority",
            Self::InvalidSrClassVid => "invalid SR class VID",
            Self::InvalidArgument => "invalid argument",
            Self::InvalidLinkSpeed => "invalid link speed",
        })
    }
}

impl std::error::Error for CodecError {}

pub type Result<T, E = CodecError> = std::result::Result<T, E>;
