// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! MSRP (802.1Q 35): attribute codec, stream planning and reservation.

mod admission;
mod application;
mod apply;
mod attributes;
mod bridge;
pub mod cbs;
mod config;
mod display;
mod domain;
mod plan;
mod port_state;
mod service;
mod types;
mod view;

use std::ops::RangeInclusive;

pub use application::MsrpApplication;
pub use apply::program_credit_based_shapers;
pub use attributes::*;
pub use bridge::{
    MsrpBridge, PortLatencyError, ReservationRole, SrClassPriorityMap, SrClassQueues,
    default_sr_class_priority_map,
};
pub use config::MsrpConfig;
pub use domain::srp_domain_boundary;
pub use plan::{BoundTalker, PlanContext, StreamPlan, TalkerDeclaration, merge_listener};
pub use port_state::{MsrpPortState, Reservation, ReservationEpoch};
pub use types::*;
pub use view::MsrpPeers;

use crate::base::cursor::Cursor;
use crate::base::error::Result;
use crate::base::eui48::{Eui48, INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS};
use crate::base::types::{AttributeSubtype, AttributeType, ProtocolVersion};
use crate::base::value::ApplicationCodec;

pub const MSRP_ETHER_TYPE: u16 = 0x22EA;

/// MSRP PDU codec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Msrp;

impl ApplicationCodec for Msrp {
    type Value = MsrpValue;

    fn name(&self) -> &'static str {
        "MSRP"
    }

    fn group_address(&self) -> Eui48 {
        INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS
    }

    fn ether_type(&self) -> u16 {
        MSRP_ETHER_TYPE
    }

    fn protocol_version(&self) -> ProtocolVersion {
        MsrpProtocolVersion::V0 as u8
    }

    fn has_attribute_list_length(&self) -> bool {
        true
    }

    fn valid_attribute_types(&self) -> RangeInclusive<AttributeType> {
        MsrpAttributeType::VALID
    }

    fn has_attribute_subtype(&self, attribute_type: AttributeType) -> bool {
        attribute_type == MsrpAttributeType::Listener.into()
    }

    fn is_undefined_subtype(
        &self,
        attribute_type: AttributeType,
        subtype: AttributeSubtype,
    ) -> bool {
        self.has_attribute_subtype(attribute_type)
            && subtype == AttributeSubtype::from(MsrpAttributeSubtype::Ignore)
    }

    fn make_null_value(&self, attribute_type: AttributeType) -> Result<MsrpValue> {
        MsrpAttributeType::try_from(attribute_type).map(MsrpValue::null)
    }

    fn deserialize(
        &self,
        attribute_type: AttributeType,
        input: &mut Cursor<'_>,
    ) -> Result<MsrpValue> {
        MsrpValue::parse(attribute_type.try_into()?, input)
    }
}
