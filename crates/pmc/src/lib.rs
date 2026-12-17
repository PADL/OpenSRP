// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! IEEE 1588 management client for linuxptp's ptp4l: a pure codec, and a
//! non-blocking `PmcClient` driven by an external loop with caller-supplied time.

#![allow(
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    reason = "every fallible call returns this crate's documented Error"
)]

mod client;
mod codec;
mod datasets;
mod events;
mod message;
mod sys;
mod types;

use core::fmt;

pub use client::{
    ClientError, DEFAULT_REQUEST_TIMEOUT, DEFAULT_SUBSCRIPTION_DURATION,
    DEFAULT_TRANSPORT_SPECIFIC, DEFAULT_UDS_PATH, DEFAULT_UDS_RO_PATH, PmcClient, PmcEvent,
    RequestError, RequestInfo, SequenceId,
};
pub use datasets::*;
pub use events::{Notification, Step, SubscriptionState, Transition};
pub use message::{HEADER_SIZE, Header, MANAGEMENT_MESSAGE_SIZE, ManagementMessage, ManagementTlv};
pub use types::*;

/// Codec errors; decoding never panics on any input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidManagementActionField,
    InvalidManagementTlvType,
    InvalidManagementTlvLength,
    MessageTruncated,
    UnknownMessageType,
    UnknownEnumerationValue,
    UnknownTlvType,
    UnsupportedManagementId,
    ValueTooLarge,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::InvalidManagementActionField => "invalid management action field",
            Self::InvalidManagementTlvType => "invalid management TLV type",
            Self::InvalidManagementTlvLength => "invalid management TLV length",
            Self::MessageTruncated => "message truncated",
            Self::UnknownMessageType => "unknown message type",
            Self::UnknownEnumerationValue => "unknown enumeration value",
            Self::UnknownTlvType => "unknown TLV type",
            Self::UnsupportedManagementId => "unsupported management ID",
            Self::ValueTooLarge => "value too large",
        };
        f.write_str(s)
    }
}

impl std::error::Error for Error {}
