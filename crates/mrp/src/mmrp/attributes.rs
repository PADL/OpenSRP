// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::ops::RangeInclusive;

use crate::base::cursor::Cursor;
use crate::base::error::{CodecError, Result};
use crate::base::eui48::{CUSTOMER_BRIDGE_MMRP_GROUP_ADDRESS, Eui48};
use crate::base::types::{AttributeType, ProtocolVersion};
use crate::base::value::{ApplicationCodec, AttributeValue};

/// 10.12.1.4 MMRP application EtherType
pub const MMRP_ETHER_TYPE: u16 = 0x88F6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum MmrpAttributeType {
    ServiceRequirement = 1,
    Mac = 2,
}

impl MmrpAttributeType {
    pub const VALID: RangeInclusive<AttributeType> = 1..=2;
}

impl TryFrom<AttributeType> for MmrpAttributeType {
    type Error = CodecError;

    fn try_from(v: AttributeType) -> Result<Self> {
        match v {
            1 => Ok(Self::ServiceRequirement),
            2 => Ok(Self::Mac),
            _ => Err(CodecError::UnknownAttributeType),
        }
    }
}

impl From<MmrpAttributeType> for AttributeType {
    fn from(t: MmrpAttributeType) -> Self {
        t as u8
    }
}

/// Service Requirement attribute (10.12.1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(u8)]
pub enum MmrpServiceRequirement {
    #[default]
    AllGroups = 0,
    AllUnregisteredGroups = 1,
}

impl TryFrom<u64> for MmrpServiceRequirement {
    type Error = CodecError;

    fn try_from(v: u64) -> Result<Self> {
        match v {
            0 => Ok(Self::AllGroups),
            1 => Ok(Self::AllUnregisteredGroups),
            _ => Err(CodecError::InvalidAttributeValue),
        }
    }
}

/// An MMRP attribute value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MmrpValue {
    ServiceRequirement(MmrpServiceRequirement),
    Mac(Eui48),
}

impl fmt::Display for MmrpValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServiceRequirement(MmrpServiceRequirement::AllGroups) => f.write_str("AllGroups"),
            Self::ServiceRequirement(MmrpServiceRequirement::AllUnregisteredGroups) => {
                f.write_str("AllUnregisteredGroups")
            }
            Self::Mac(mac) => mac.fmt(f),
        }
    }
}

impl AttributeValue for MmrpValue {
    fn attribute_type(&self) -> AttributeType {
        match self {
            Self::ServiceRequirement(_) => MmrpAttributeType::ServiceRequirement,
            Self::Mac(_) => MmrpAttributeType::Mac,
        }
        .into()
    }

    fn index(&self) -> u64 {
        match *self {
            Self::ServiceRequirement(v) => v as u64,
            Self::Mac(mac) => mac.into(),
        }
    }

    fn make_value(&self, offset: u64) -> Result<Self> {
        match *self {
            Self::ServiceRequirement(v) => (v as u64)
                .checked_add(offset)
                .ok_or(CodecError::InvalidAttributeValue)
                .and_then(MmrpServiceRequirement::try_from)
                .map(Self::ServiceRequirement),
            // 10.8.2.8 d): reject an increment past 48 bits
            Self::Mac(mac) => mac
                .checked_add(offset)
                .map(Self::Mac)
                .ok_or(CodecError::InvalidAttributeValue),
        }
    }

    fn is_equal_identity(&self, other: &Self) -> bool {
        other.index() == self.index()
    }

    fn serialize(&self, out: &mut Vec<u8>) {
        match self {
            Self::ServiceRequirement(v) => out.push(*v as u8),
            Self::Mac(mac) => out.extend_from_slice(&mac.0),
        }
    }
}

/// MMRP PDU codec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Mmrp;

impl ApplicationCodec for Mmrp {
    type Value = MmrpValue;

    fn name(&self) -> &'static str {
        "MMRP"
    }

    fn group_address(&self) -> Eui48 {
        CUSTOMER_BRIDGE_MMRP_GROUP_ADDRESS
    }

    fn ether_type(&self) -> u16 {
        MMRP_ETHER_TYPE
    }

    fn protocol_version(&self) -> ProtocolVersion {
        0
    }

    fn has_attribute_list_length(&self) -> bool {
        false
    }

    fn valid_attribute_types(&self) -> RangeInclusive<AttributeType> {
        MmrpAttributeType::VALID
    }

    fn has_attribute_subtype(&self, _attribute_type: AttributeType) -> bool {
        false
    }

    fn make_null_value(&self, attribute_type: AttributeType) -> Result<MmrpValue> {
        Ok(match MmrpAttributeType::try_from(attribute_type)? {
            MmrpAttributeType::ServiceRequirement => {
                MmrpValue::ServiceRequirement(MmrpServiceRequirement::default())
            }
            MmrpAttributeType::Mac => MmrpValue::Mac(Eui48::default()),
        })
    }

    fn deserialize(
        &self,
        attribute_type: AttributeType,
        input: &mut Cursor<'_>,
    ) -> Result<MmrpValue> {
        Ok(match MmrpAttributeType::try_from(attribute_type)? {
            MmrpAttributeType::ServiceRequirement => MmrpValue::ServiceRequirement(
                MmrpServiceRequirement::try_from(u64::from(input.read_u8()?))?,
            ),
            MmrpAttributeType::Mac => MmrpValue::Mac(input.read_eui48()?),
        })
    }
}
