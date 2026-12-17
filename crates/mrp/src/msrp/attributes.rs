// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::ops::RangeInclusive;

use crate::base::cursor::Cursor;
use crate::base::error::{CodecError, Result};
use crate::base::packet::Pcp;
use crate::base::types::{AttributeSubtype, AttributeType, Vlan};
use crate::base::value::AttributeValue;

use super::types::{
    MsrpDataFrameParameters, MsrpDeclarationType, MsrpDirection, MsrpFailure, MsrpPriorityAndRank,
    MsrpStreamId, MsrpTspec, SR_PVID, SrClassId, SrClassPriority, SrClassVid,
};

/// MSRP attribute types (35.2.2.4); the v1 enhanced types are not supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum MsrpAttributeType {
    /// 25 octets
    TalkerAdvertise = 1,
    /// 34 octets
    TalkerFailed = 2,
    /// 8 octets
    Listener = 3,
    /// 4 octets
    Domain = 4,
}

impl MsrpAttributeType {
    pub const VALID: RangeInclusive<AttributeType> = 1..=4;

    #[must_use]
    pub fn direction(self) -> Option<MsrpDirection> {
        match self {
            Self::TalkerAdvertise | Self::TalkerFailed => Some(MsrpDirection::Talker),
            Self::Listener => Some(MsrpDirection::Listener),
            Self::Domain => None,
        }
    }

    #[must_use]
    pub fn opposite_attribute_type(self) -> Option<Self> {
        match self {
            Self::TalkerAdvertise => Some(Self::TalkerFailed),
            Self::TalkerFailed => Some(Self::TalkerAdvertise),
            Self::Listener | Self::Domain => None,
        }
    }
}

impl TryFrom<AttributeType> for MsrpAttributeType {
    type Error = CodecError;

    fn try_from(v: AttributeType) -> Result<Self> {
        match v {
            1 => Ok(Self::TalkerAdvertise),
            2 => Ok(Self::TalkerFailed),
            3 => Ok(Self::Listener),
            4 => Ok(Self::Domain),
            _ => Err(CodecError::UnknownAttributeType),
        }
    }
}

impl From<MsrpAttributeType> for AttributeType {
    fn from(t: MsrpAttributeType) -> Self {
        t as u8
    }
}

/// Listener declaration subtypes, carried in FourPackedEvents (35.2.2.7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum MsrpAttributeSubtype {
    Ignore = 0,
    AskingFailed = 1,
    Ready = 2,
    ReadyFailed = 3,
}

impl TryFrom<AttributeSubtype> for MsrpAttributeSubtype {
    type Error = CodecError;

    fn try_from(v: AttributeSubtype) -> Result<Self> {
        match v {
            0 => Ok(Self::Ignore),
            1 => Ok(Self::AskingFailed),
            2 => Ok(Self::Ready),
            3 => Ok(Self::ReadyFailed),
            _ => Err(CodecError::InvalidAttributeValue),
        }
    }
}

impl From<MsrpAttributeSubtype> for AttributeSubtype {
    fn from(s: MsrpAttributeSubtype) -> Self {
        s as u8
    }
}

/// The FirstValue fields shared by Talker Advertise and Talker Failed (35.2.2.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MsrpTalker {
    pub stream_id: MsrpStreamId,
    pub data_frame_parameters: MsrpDataFrameParameters,
    pub tspec: MsrpTspec,
    pub priority_and_rank: MsrpPriorityAndRank,
    pub accumulated_latency: u32,
}

impl MsrpTalker {
    /// Identity excludes AccumulatedLatency (and a Failed's FailureInformation).
    #[must_use]
    pub fn is_equal_identity(&self, other: &Self) -> bool {
        Self {
            accumulated_latency: other.accumulated_latency,
            ..*self
        } == *other
    }

    #[must_use]
    pub fn with_accumulated_latency(self, accumulated_latency: u32) -> Self {
        Self {
            accumulated_latency,
            ..self
        }
    }

    /// # Errors
    /// `Truncated`, or `InvalidAttributeValue` for a VID above 0xFFF.
    pub fn parse(input: &mut Cursor<'_>) -> Result<Self> {
        Ok(Self {
            stream_id: MsrpStreamId(input.read_u64()?),
            data_frame_parameters: MsrpDataFrameParameters::parse(input)?,
            tspec: MsrpTspec::parse(input)?,
            priority_and_rank: input.read_u8()?.into(),
            accumulated_latency: input.read_u32()?,
        })
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.stream_id.0.to_be_bytes());
        self.data_frame_parameters.serialize(out);
        self.tspec.serialize(out);
        out.push(self.priority_and_rank.value());
        out.extend_from_slice(&self.accumulated_latency.to_be_bytes());
    }

    /// Increments StreamID and destination address together.
    ///
    /// # Errors
    /// `InvalidAttributeValue` or `InvalidArgument` on overflow.
    pub fn checked_add(self, offset: u64) -> Result<Self> {
        Ok(Self {
            stream_id: self.stream_id.checked_add(offset)?,
            data_frame_parameters: self.data_frame_parameters.checked_add(offset)?,
            ..self
        })
    }
}

impl fmt::Display for MsrpTalker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} to {} {} tspec {} latency {}",
            self.stream_id,
            self.data_frame_parameters,
            self.priority_and_rank,
            self.tspec,
            self.accumulated_latency
        )
    }
}

/// SRP domain declaration (35.2.2.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MsrpDomain {
    pub sr_class_id: SrClassId,
    pub sr_class_priority: SrClassPriority,
    pub sr_class_vid: SrClassVid,
}

/// Class B, priority EE, `SR_PVID`.
impl Default for MsrpDomain {
    fn default() -> Self {
        Self {
            sr_class_id: SrClassId::B,
            sr_class_priority: Pcp::Ee,
            sr_class_vid: SR_PVID.0,
        }
    }
}

impl MsrpDomain {
    #[must_use]
    pub fn vlan(&self) -> Vlan {
        Vlan(self.sr_class_vid)
    }

    /// # Errors
    /// `Truncated`, `InvalidSrClassId`, `InvalidSrClassPriority` or `InvalidSrClassVid`.
    pub fn parse(input: &mut Cursor<'_>) -> Result<Self> {
        // validated field by field, in wire order
        let sr_class_id = SrClassId::try_from(input.read_u8()?)?;
        let priority =
            Pcp::try_from(input.read_u8()?).map_err(|_| CodecError::InvalidSrClassPriority)?;
        let vid = input.read_u16()?;
        if vid & 0xF000 != 0 {
            return Err(CodecError::InvalidSrClassVid);
        }
        Ok(Self {
            sr_class_id,
            sr_class_priority: priority,
            sr_class_vid: vid,
        })
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.push(self.sr_class_id.into());
        out.push(self.sr_class_priority.into());
        out.extend_from_slice(&self.sr_class_vid.to_be_bytes());
    }

    /// Increments class and priority; the FirstValue's VID is preserved.
    ///
    /// # Errors
    /// `InvalidSrClassId` or `InvalidSrClassPriority` past class A or priority 7.
    pub fn checked_add(self, offset: u64) -> Result<Self> {
        let add = |v: u8| {
            u64::from(v)
                .checked_add(offset)
                .and_then(|v| u8::try_from(v).ok())
        };
        let sr_class_id = add(self.sr_class_id.into())
            .filter(|v| *v <= u8::from(SrClassId::A))
            .ok_or(CodecError::InvalidSrClassId)
            .and_then(SrClassId::try_from)?;
        let sr_class_priority = add(self.sr_class_priority.into())
            .and_then(|v| Pcp::try_from(v).ok())
            .ok_or(CodecError::InvalidSrClassPriority)?;
        Ok(Self {
            sr_class_id,
            sr_class_priority,
            ..self
        })
    }
}

impl fmt::Display for MsrpDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "class {} priority {} vlan {}",
            self.sr_class_id,
            u8::from(self.sr_class_priority),
            self.sr_class_vid
        )
    }
}

/// An MSRP attribute value, one variant per AttributeType.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MsrpValue {
    TalkerAdvertise(MsrpTalker),
    TalkerFailed(MsrpTalker, MsrpFailure),
    Listener(MsrpStreamId),
    Domain(MsrpDomain),
}

impl MsrpValue {
    #[must_use]
    pub fn msrp_attribute_type(&self) -> MsrpAttributeType {
        match self {
            Self::TalkerAdvertise(_) => MsrpAttributeType::TalkerAdvertise,
            Self::TalkerFailed(..) => MsrpAttributeType::TalkerFailed,
            Self::Listener(_) => MsrpAttributeType::Listener,
            Self::Domain(_) => MsrpAttributeType::Domain,
        }
    }

    /// The StreamID of a Talker or Listener value.
    #[must_use]
    pub fn stream_id(&self) -> Option<MsrpStreamId> {
        match self {
            Self::TalkerAdvertise(t) | Self::TalkerFailed(t, _) => Some(t.stream_id),
            Self::Listener(id) => Some(*id),
            Self::Domain(_) => None,
        }
    }

    #[must_use]
    pub fn as_talker(&self) -> Option<&MsrpTalker> {
        match self {
            Self::TalkerAdvertise(t) | Self::TalkerFailed(t, _) => Some(t),
            Self::Listener(_) | Self::Domain(_) => None,
        }
    }

    /// Talker declaration type; None for Listener and Domain values.
    #[must_use]
    pub fn declaration_type(&self) -> Option<MsrpDeclarationType> {
        match self {
            Self::TalkerAdvertise(_) => Some(MsrpDeclarationType::TalkerAdvertise),
            Self::TalkerFailed(..) => Some(MsrpDeclarationType::TalkerFailed),
            Self::Listener(_) | Self::Domain(_) => None,
        }
    }

    /// # Errors
    /// `UnknownAttributeType`, `Truncated` or a field-specific error.
    pub fn parse(attribute_type: MsrpAttributeType, input: &mut Cursor<'_>) -> Result<Self> {
        Ok(match attribute_type {
            MsrpAttributeType::TalkerAdvertise => Self::TalkerAdvertise(MsrpTalker::parse(input)?),
            MsrpAttributeType::TalkerFailed => {
                Self::TalkerFailed(MsrpTalker::parse(input)?, MsrpFailure::parse(input)?)
            }
            MsrpAttributeType::Listener => Self::Listener(MsrpStreamId(input.read_u64()?)),
            MsrpAttributeType::Domain => Self::Domain(MsrpDomain::parse(input)?),
        })
    }

    /// The all-zero value of a type (Domain: class B, EE, `SR_PVID`).
    #[must_use]
    pub fn null(attribute_type: MsrpAttributeType) -> Self {
        match attribute_type {
            MsrpAttributeType::TalkerAdvertise => Self::TalkerAdvertise(MsrpTalker::default()),
            MsrpAttributeType::TalkerFailed => {
                Self::TalkerFailed(MsrpTalker::default(), MsrpFailure::default())
            }
            MsrpAttributeType::Listener => Self::Listener(MsrpStreamId::default()),
            MsrpAttributeType::Domain => Self::Domain(MsrpDomain::default()),
        }
    }
}

impl fmt::Display for MsrpValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TalkerAdvertise(talker) => write!(f, "Advertise {talker}"),
            Self::TalkerFailed(talker, failure) => write!(f, "Failed {talker} {failure}"),
            Self::Listener(stream_id) => write!(f, "Listener {stream_id}"),
            Self::Domain(domain) => write!(f, "Domain {domain}"),
        }
    }
}

impl AttributeValue for MsrpValue {
    fn attribute_type(&self) -> AttributeType {
        self.msrp_attribute_type().into()
    }

    fn index(&self) -> u64 {
        match self {
            Self::TalkerAdvertise(t) | Self::TalkerFailed(t, _) => t.stream_id.0,
            Self::Listener(id) => id.0,
            Self::Domain(d) => u64::from(u8::from(d.sr_class_id)),
        }
    }

    fn make_value(&self, offset: u64) -> Result<Self> {
        Ok(match *self {
            Self::TalkerAdvertise(t) => Self::TalkerAdvertise(t.checked_add(offset)?),
            Self::TalkerFailed(t, f) => Self::TalkerFailed(t.checked_add(offset)?, f),
            Self::Listener(id) => Self::Listener(id.checked_add(offset)?),
            Self::Domain(d) => Self::Domain(d.checked_add(offset)?),
        })
    }

    /// Talkers: immutable FirstValue fields, across Advertise/Failed; Listener: index
    /// only; Domain: the whole declaration (35.2.1.4 h).
    fn is_equal_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::TalkerAdvertise(a) | Self::TalkerFailed(a, _), _) => {
                other.as_talker().is_some_and(|b| a.is_equal_identity(b))
            }
            (Self::Listener(id), _) => other.index() == id.0,
            (Self::Domain(a), Self::Domain(b)) => a == b,
            (Self::Domain(_), _) => false,
        }
    }

    fn serialize(&self, out: &mut Vec<u8>) {
        match self {
            Self::TalkerAdvertise(t) => t.serialize(out),
            Self::TalkerFailed(t, f) => {
                t.serialize(out);
                f.serialize(out);
            }
            Self::Listener(id) => out.extend_from_slice(&id.0.to_be_bytes()),
            Self::Domain(d) => d.serialize(out),
        }
    }
}
