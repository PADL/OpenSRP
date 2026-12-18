// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::ops::RangeInclusive;

use crate::base::cursor::Cursor;
use crate::base::error::{CodecError, Result};
use crate::base::eui48::{CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS, Eui48};
use crate::base::types::{AttributeType, ProtocolVersion, Vlan};
use crate::base::value::{ApplicationCodec, AttributeValue};

/// 10.12.1.4 MVRP application EtherType
pub const MVRP_ETHER_TYPE: u16 = 0x88F5;

/// MVRP's only AttributeType (11.2.3.1.6).
pub const MVRP_VID_ATTRIBUTE_TYPE: AttributeType = 1;

/// MVRP's attribute value is the VID.
pub type MvrpValue = Vlan;

/// The highest VID an MVRP FirstValue may carry (11.2.3.1.7).
pub const MVRP_MAX_VID: u16 = 4094;

impl Vlan {
    /// # Errors
    /// `Truncated`, or `InvalidAttributeValue` for a VID above 4094 (11.2.3.1.7).
    pub fn parse(input: &mut Cursor<'_>) -> Result<Self> {
        match input.read_u16()? {
            vid @ 0..=MVRP_MAX_VID => Ok(Self(vid)),
            _ => Err(CodecError::InvalidAttributeValue),
        }
    }
}

impl AttributeValue for Vlan {
    fn attribute_type(&self) -> AttributeType {
        MVRP_VID_ATTRIBUTE_TYPE
    }

    fn index(&self) -> u64 {
        u64::from(self.0)
    }

    fn make_value(&self, offset: u64) -> Result<Self> {
        self.index()
            .checked_add(offset)
            .and_then(|vid| u16::try_from(vid).ok())
            .filter(|vid| *vid <= MVRP_MAX_VID)
            .map(Self)
            .ok_or(CodecError::InvalidAttributeValue)
    }

    fn is_equal_identity(&self, other: &Self) -> bool {
        other.index() == self.index()
    }

    fn serialize(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0.to_be_bytes());
    }
}

/// MVRP PDU codec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Mvrp;

impl ApplicationCodec for Mvrp {
    type Value = Vlan;

    fn name(&self) -> &'static str {
        "MVRP"
    }

    fn group_address(&self) -> Eui48 {
        CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS
    }

    fn ether_type(&self) -> u16 {
        MVRP_ETHER_TYPE
    }

    fn protocol_version(&self) -> ProtocolVersion {
        0
    }

    fn has_attribute_list_length(&self) -> bool {
        false
    }

    fn valid_attribute_types(&self) -> RangeInclusive<AttributeType> {
        MVRP_VID_ATTRIBUTE_TYPE..=MVRP_VID_ATTRIBUTE_TYPE
    }

    fn has_attribute_subtype(&self, _attribute_type: AttributeType) -> bool {
        false
    }

    fn make_null_value(&self, attribute_type: AttributeType) -> Result<Vlan> {
        match attribute_type {
            MVRP_VID_ATTRIBUTE_TYPE => Ok(Vlan::default()),
            _ => Err(CodecError::UnknownAttributeType),
        }
    }

    fn deserialize(&self, attribute_type: AttributeType, input: &mut Cursor<'_>) -> Result<Vlan> {
        match attribute_type {
            MVRP_VID_ATTRIBUTE_TYPE => Vlan::parse(input),
            _ => Err(CodecError::UnknownAttributeType),
        }
    }
}
