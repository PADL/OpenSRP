// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::str::FromStr;

use crate::base::cursor::Cursor;
use crate::base::error::{CodecError, Result};
use crate::base::eui48::Eui48;
use crate::base::packet::Pcp;
use crate::base::types::{AttributeSubtype, Vlan};

use super::attributes::{MsrpAttributeSubtype, MsrpAttributeType};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MsrpDirection {
    Talker,
    Listener,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MsrpDeclarationType {
    TalkerAdvertise,
    TalkerFailed,
    ListenerAskingFailed,
    ListenerReady,
    ListenerReadyFailed,
}

impl MsrpDeclarationType {
    /// Ready or Ready Failed: the stream reserves bandwidth (Table 35-13/35-14).
    #[must_use]
    pub fn is_listener_ready(self) -> bool {
        matches!(self, Self::ListenerReady | Self::ListenerReadyFailed)
    }

    #[must_use]
    pub fn attribute_type(self) -> MsrpAttributeType {
        match self {
            Self::TalkerAdvertise => MsrpAttributeType::TalkerAdvertise,
            Self::TalkerFailed => MsrpAttributeType::TalkerFailed,
            Self::ListenerAskingFailed | Self::ListenerReady | Self::ListenerReadyFailed => {
                MsrpAttributeType::Listener
            }
        }
    }

    #[must_use]
    pub fn attribute_subtype(self) -> Option<MsrpAttributeSubtype> {
        match self {
            Self::TalkerAdvertise | Self::TalkerFailed => None,
            Self::ListenerAskingFailed => Some(MsrpAttributeSubtype::AskingFailed),
            Self::ListenerReady => Some(MsrpAttributeSubtype::Ready),
            Self::ListenerReadyFailed => Some(MsrpAttributeSubtype::ReadyFailed),
        }
    }

    #[must_use]
    pub fn direction(self) -> MsrpDirection {
        match self {
            Self::TalkerAdvertise | Self::TalkerFailed => MsrpDirection::Talker,
            Self::ListenerAskingFailed | Self::ListenerReady | Self::ListenerReadyFailed => {
                MsrpDirection::Listener
            }
        }
    }

    /// The Listener declaration for a received subtype; `Ignore` yields `None`.
    ///
    /// # Errors
    /// `InvalidAttributeValue` for a missing or unknown subtype.
    pub fn from_listener_subtype(subtype: Option<AttributeSubtype>) -> Result<Option<Self>> {
        let subtype = subtype.ok_or(CodecError::InvalidAttributeValue)?;
        Ok(MsrpAttributeSubtype::try_from(subtype)?.into())
    }
}

impl fmt::Display for MsrpDeclarationType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TalkerAdvertise => "Advertise",
            Self::TalkerFailed => "Failed",
            Self::ListenerAskingFailed => "AskingFailed",
            Self::ListenerReady => "Ready",
            Self::ListenerReadyFailed => "ReadyFailed",
        })
    }
}

impl From<MsrpAttributeSubtype> for Option<MsrpDeclarationType> {
    fn from(subtype: MsrpAttributeSubtype) -> Self {
        match subtype {
            MsrpAttributeSubtype::Ignore => None,
            MsrpAttributeSubtype::AskingFailed => Some(MsrpDeclarationType::ListenerAskingFailed),
            MsrpAttributeSubtype::Ready => Some(MsrpDeclarationType::ListenerReady),
            MsrpAttributeSubtype::ReadyFailed => Some(MsrpDeclarationType::ListenerReadyFailed),
        }
    }
}

pub type MsrpPortLatency = i64;

/// 64-bit SystemID carried in FailureInformation (35.2.2.8.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct MsrpSystemId(pub u64);

impl fmt::Display for MsrpSystemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// 64-bit StreamID (35.2.2.8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct MsrpStreamId(pub u64);

impl MsrpStreamId {
    /// Rejects a FirstValue + offset that overruns 64 bits (10.8.2.8 d).
    ///
    /// # Errors
    /// `InvalidAttributeValue` on overflow.
    pub fn checked_add(self, offset: u64) -> Result<Self> {
        self.0
            .checked_add(offset)
            .map(Self)
            .ok_or(CodecError::InvalidAttributeValue)
    }
}

impl From<u64> for MsrpStreamId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

/// `0x` followed by 16 lowercase hex digits.
impl fmt::Display for MsrpStreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:016x}", self.0)
    }
}

impl fmt::LowerHex for MsrpStreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}

/// Hex digits without a `0x` prefix.
impl FromStr for MsrpStreamId {
    type Err = CodecError;

    fn from_str(s: &str) -> Result<Self> {
        u64::from_str_radix(s, 16)
            .map(Self)
            .map_err(|_| CodecError::InvalidArgument)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum MsrpProtocolVersion {
    V0 = 0,
}

/// TSN failure codes (Table 35-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TsnFailureCode {
    /// seen with LeaveAll PDUs
    #[default]
    Unknown = 0,
    InsufficientBandwidth = 1,
    InsufficientBridgeResources = 2,
    InsufficientBandwidthForTrafficClass = 3,
    StreamIdAlreadyInUse = 4,
    StreamDestinationAddressAlreadyInUse = 5,
    StreamPreemptedByHigherRank = 6,
    ReportedLatencyHasChanged = 7,
    EgressPortIsNotAvbCapable = 8,
    UseDifferentDestinationAddress = 9,
    OutOfMsrpResources = 10,
    OutOfMmrpResources = 11,
    CannotStoreDestinationAddress = 12,
    RequestedPriorityIsNotAnSrClassPriority = 13,
    MaxFrameSizeTooLargeForMedia = 14,
    FanInPortLimitReached = 15,
    ChangeInFirstValueForRegisteredStreamId = 16,
    VlanBlockedOnEgressPort = 17,
    VlanTaggingDisabledOnEgressPort = 18,
    SrClassPriorityMismatch = 19,
    EnhancedFeatureCannotBePropagated = 20,
    MaxLatencyExceeded = 21,
    NearestBridgeNetworkIdentificationFailed = 22,
    StreamTransformationNotSupported = 23,
    StreamIdTypeNotSupportedForTransformation = 24,
    EnhancedFeatureRequiresCnc = 25,
}

impl TsnFailureCode {
    const ALL: [Self; 26] = [
        Self::Unknown,
        Self::InsufficientBandwidth,
        Self::InsufficientBridgeResources,
        Self::InsufficientBandwidthForTrafficClass,
        Self::StreamIdAlreadyInUse,
        Self::StreamDestinationAddressAlreadyInUse,
        Self::StreamPreemptedByHigherRank,
        Self::ReportedLatencyHasChanged,
        Self::EgressPortIsNotAvbCapable,
        Self::UseDifferentDestinationAddress,
        Self::OutOfMsrpResources,
        Self::OutOfMmrpResources,
        Self::CannotStoreDestinationAddress,
        Self::RequestedPriorityIsNotAnSrClassPriority,
        Self::MaxFrameSizeTooLargeForMedia,
        Self::FanInPortLimitReached,
        Self::ChangeInFirstValueForRegisteredStreamId,
        Self::VlanBlockedOnEgressPort,
        Self::VlanTaggingDisabledOnEgressPort,
        Self::SrClassPriorityMismatch,
        Self::EnhancedFeatureCannotBePropagated,
        Self::MaxLatencyExceeded,
        Self::NearestBridgeNetworkIdentificationFailed,
        Self::StreamTransformationNotSupported,
        Self::StreamIdTypeNotSupportedForTransformation,
        Self::EnhancedFeatureRequiresCnc,
    ];
}

/// The code and a short name, e.g. `1 (insufficient bandwidth)`.
impl fmt::Display for TsnFailureCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Unknown => "unknown",
            Self::InsufficientBandwidth => "insufficient bandwidth",
            Self::InsufficientBridgeResources => "insufficient bridge resources",
            Self::InsufficientBandwidthForTrafficClass => "insufficient class bandwidth",
            Self::StreamIdAlreadyInUse => "StreamID in use",
            Self::StreamDestinationAddressAlreadyInUse => "destination in use",
            Self::StreamPreemptedByHigherRank => "preempted",
            Self::ReportedLatencyHasChanged => "latency changed",
            Self::EgressPortIsNotAvbCapable => "egress not AVB capable",
            Self::UseDifferentDestinationAddress => "use different destination",
            Self::OutOfMsrpResources => "out of MSRP resources",
            Self::OutOfMmrpResources => "out of MMRP resources",
            Self::CannotStoreDestinationAddress => "cannot store destination",
            Self::RequestedPriorityIsNotAnSrClassPriority => "not an SR class priority",
            Self::MaxFrameSizeTooLargeForMedia => "frame too large",
            Self::FanInPortLimitReached => "fan-in limit",
            Self::ChangeInFirstValueForRegisteredStreamId => "FirstValue changed",
            Self::VlanBlockedOnEgressPort => "VLAN blocked",
            Self::VlanTaggingDisabledOnEgressPort => "VLAN tagging disabled",
            Self::SrClassPriorityMismatch => "SR class priority mismatch",
            Self::EnhancedFeatureCannotBePropagated => "enhanced feature not propagated",
            Self::MaxLatencyExceeded => "max latency exceeded",
            Self::NearestBridgeNetworkIdentificationFailed => "nearest bridge failed",
            Self::StreamTransformationNotSupported => "transformation unsupported",
            Self::StreamIdTypeNotSupportedForTransformation => "StreamID type unsupported",
            Self::EnhancedFeatureRequiresCnc => "requires CNC",
        };
        write!(f, "{} ({name})", u8::from(*self))
    }
}

impl TryFrom<u8> for TsnFailureCode {
    type Error = CodecError;

    fn try_from(v: u8) -> Result<Self> {
        Self::ALL
            .get(usize::from(v))
            .copied()
            .ok_or(CodecError::InvalidFailureCode)
    }
}

impl From<TsnFailureCode> for u8 {
    fn from(code: TsnFailureCode) -> Self {
        code as u8
    }
}

/// FailureInformation (35.2.2.8.7): the failing bridge and reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MsrpFailure {
    pub system_id: MsrpSystemId,
    pub failure_code: TsnFailureCode,
}

impl fmt::Display for MsrpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "code {} from {}", self.failure_code, self.system_id)
    }
}

impl MsrpFailure {
    /// # Errors
    /// `Truncated` or `InvalidFailureCode`.
    pub fn parse(input: &mut Cursor<'_>) -> Result<Self> {
        Ok(Self {
            system_id: MsrpSystemId(input.read_u64()?),
            failure_code: input.read_u8()?.try_into()?,
        })
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.system_id.0.to_be_bytes());
        out.push(self.failure_code.into());
    }
}

/// Traffic specification (35.2.2.8.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MsrpTspec {
    pub max_frame_size: u16,
    pub max_interval_frames: u16,
}

impl MsrpTspec {
    /// # Errors
    /// `Truncated`.
    pub fn parse(input: &mut Cursor<'_>) -> Result<Self> {
        Ok(Self {
            max_frame_size: input.read_u16()?,
            max_interval_frames: input.read_u16()?,
        })
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.max_frame_size.to_be_bytes());
        out.extend_from_slice(&self.max_interval_frames.to_be_bytes());
    }
}

/// `MaxFrameSize` octets times `MaxIntervalFrames`, e.g. `224x1`.
impl fmt::Display for MsrpTspec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.max_frame_size, self.max_interval_frames)
    }
}

/// DataFrameParameters (35.2.2.8.3); vector increments apply to the address only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MsrpDataFrameParameters {
    pub destination_address: Eui48,
    pub vlan_identifier: Vlan,
}

impl MsrpDataFrameParameters {
    /// # Errors
    /// `Truncated`, or `InvalidAttributeValue` for a VID above 0xFFF.
    pub fn parse(input: &mut Cursor<'_>) -> Result<Self> {
        Ok(Self {
            destination_address: input.read_eui48()?,
            vlan_identifier: Vlan::parse(input)?,
        })
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.destination_address.0);
        out.extend_from_slice(&self.vlan_identifier.0.to_be_bytes());
    }

    /// # Errors
    /// `InvalidArgument` if the address overruns 48 bits.
    pub fn checked_add(self, offset: u64) -> Result<Self> {
        let destination_address = self
            .destination_address
            .checked_add(offset)
            .ok_or(CodecError::InvalidArgument)?;
        Ok(Self {
            destination_address,
            ..self
        })
    }
}

impl fmt::Display for MsrpDataFrameParameters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} vlan {}",
            self.destination_address,
            self.vlan_identifier.vid()
        )
    }
}

/// PriorityAndRank (35.2.2.8.5); the Reserved nibble is always zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct MsrpPriorityAndRank(u8);

impl MsrpPriorityAndRank {
    /// `rank` set is non-emergency.
    #[must_use]
    pub fn new(data_frame_priority: SrClassPriority, rank: bool) -> Self {
        Self((u8::from(data_frame_priority) << 5) | if rank { 0x10 } else { 0 })
    }

    #[must_use]
    pub fn value(self) -> u8 {
        self.0
    }

    #[must_use]
    pub fn data_frame_priority(self) -> SrClassPriority {
        Pcp::from_bits(self.0 >> 5)
    }

    /// Set is non-emergency, clear is emergency.
    #[must_use]
    pub fn rank(self) -> bool {
        self.0 & 0x10 != 0
    }
}

/// 35.2.2.8.5(c): the Reserved nibble is ignored on receive.
impl From<u8> for MsrpPriorityAndRank {
    fn from(value: u8) -> Self {
        Self(value & 0xF0)
    }
}

impl fmt::Display for MsrpPriorityAndRank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rank = if self.rank() { "normal" } else { "emergency" };
        let priority = u8::from(self.data_frame_priority());
        write!(f, "priority {priority} rank {rank}")
    }
}

/// SR class identifier (35.2.2.9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum SrClassId {
    A = 6,
    B = 5,
    C = 4,
    D = 3,
    E = 2,
    F = 1,
    G = 0,
}

impl SrClassId {
    pub const ALL: [Self; 7] = [
        Self::A,
        Self::B,
        Self::C,
        Self::D,
        Self::E,
        Self::F,
        Self::G,
    ];

    /// In microseconds; only classes A and B are defined.
    ///
    /// # Errors
    /// `InvalidSrClassId` for classes C to G.
    pub fn class_measurement_interval(self) -> Result<u32> {
        match self {
            Self::A => Ok(125),
            Self::B => Ok(250),
            _ => Err(CodecError::InvalidSrClassId),
        }
    }
}

impl TryFrom<u8> for SrClassId {
    type Error = CodecError;

    fn try_from(v: u8) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|c| *c as u8 == v)
            .ok_or(CodecError::InvalidSrClassId)
    }
}

impl From<SrClassId> for u8 {
    fn from(id: SrClassId) -> Self {
        id as u8
    }
}

impl fmt::Display for SrClassId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

pub type SrClassPriority = Pcp;
pub type SrClassVid = u16;

pub const SR_PVID: Vlan = Vlan(2);

/// Reference AVB maximum frame size, also msrpLatencyMaxFrameSize (35.2.2.8.4, 35.2.2.8.6).
pub const AVB_MAX_FRAME_SIZE: u64 = 2000;

/// Per-hop latency in ns (35.2.2.8.6): propagation plus store-and-forward and one
/// interfering frame at the egress rate; queue drain (a) is not observable.
#[must_use]
pub fn srp_port_tc_max_latency(
    mean_link_delay_ns: i64,
    link_speed_kbps: u64,
    max_frame_size: u64,
) -> i64 {
    if link_speed_kbps == 0 {
        return mean_link_delay_ns;
    }
    let frame_time_ns = max_frame_size.saturating_mul(8_000_000) / link_speed_kbps;
    let frame_time_ns = i64::try_from(frame_time_ns).unwrap_or(i64::MAX);
    mean_link_delay_ns.saturating_add(frame_time_ns.saturating_mul(2))
}
