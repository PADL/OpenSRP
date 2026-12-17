// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt::{Debug, Display};
use std::hash::Hash;
use std::ops::RangeInclusive;

use super::cursor::Cursor;
use super::error::Result;
use super::eui48::Eui48;
use super::types::{AttributeSubtype, AttributeType, ProtocolVersion};

/// An application's attribute value; each application implements this on one enum.
pub trait AttributeValue: Clone + Eq + Hash + Debug + Display {
    /// The MRPDU AttributeType this value is encoded under.
    fn attribute_type(&self) -> AttributeType;

    /// Position of the value in its vector-increment ordering (10.8.2.8).
    fn index(&self) -> u64;

    /// The value `offset` steps on, as a receiver reconstructs a vector.
    /// # Errors
    /// Fails if the increment overruns the value's range.
    fn make_value(&self, offset: u64) -> Result<Self>;

    /// True when two values share a MAD Applicant/Registrar slot (ignores mutable payload).
    fn is_equal_identity(&self, other: &Self) -> bool;

    /// Appends the FirstValue octets.
    fn serialize(&self, out: &mut Vec<u8>);

    #[must_use]
    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.serialize(&mut out);
        out
    }
}

/// The stateless part of an MRP application needed to encode and decode its MRPDUs.
pub trait ApplicationCodec {
    type Value: AttributeValue;

    fn name(&self) -> &'static str;

    /// 10.12.1.3 application address
    fn group_address(&self) -> Eui48;

    /// 10.12.1.4 application EtherType
    fn ether_type(&self) -> u16;

    /// 10.12.1.5 ProtocolVersion
    fn protocol_version(&self) -> ProtocolVersion;

    /// Whether Messages carry an AttributeListLength (MSRP, 35.2.2.2).
    fn has_attribute_list_length(&self) -> bool;

    fn valid_attribute_types(&self) -> RangeInclusive<AttributeType>;

    /// Whether vectors of this type carry FourPackedEvents.
    fn has_attribute_subtype(&self, attribute_type: AttributeType) -> bool;

    /// Whether a received FourPackedEvent leaves its value undefined in the PDU, so
    /// that the value's AttributeEvent is ignored (35.2.2.7.2 a).
    fn is_undefined_subtype(
        &self,
        attribute_type: AttributeType,
        subtype: AttributeSubtype,
    ) -> bool {
        let _ = (attribute_type, subtype);
        false
    }

    /// The all-zero value of a type, used for a LeaveAll-only vector.
    /// # Errors
    /// `UnknownAttributeType` for a type the application does not define.
    fn make_null_value(&self, attribute_type: AttributeType) -> Result<Self::Value>;

    /// # Errors
    /// `UnknownAttributeType`, `Truncated` or a value-specific error.
    fn deserialize(
        &self,
        attribute_type: AttributeType,
        input: &mut Cursor<'_>,
    ) -> Result<Self::Value>;
}
