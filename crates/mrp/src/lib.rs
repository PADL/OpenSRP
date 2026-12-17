// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! OpenSRP mrp: sans-IO IEEE 802.1Q MRP/MVRP/MMRP/MSRP core.
//!
//! Layering: `base` (codec) <- `model` (state machines, participants, MAP, generic
//! controller) <- applications (`mvrp`, `mmrp`, `msrp`) <- `controller` (composition).

#![allow(
    clippy::doc_markdown,
    reason = "802.1Q field names (AttributeLength, LeaveAll, ...) are prose, not code"
)]

pub mod base;
pub mod controller;
pub mod mmrp;
pub mod model;
pub mod msrp;
pub mod mvrp;

pub use base::cursor::Cursor;
pub use base::error::{CodecError, Result};
pub use base::eui48::{
    CUSTOMER_BRIDGE_MMRP_GROUP_ADDRESS, CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS, Eui48,
    INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS,
};
pub use base::event::{AttributeEvent, EventSource, ProtocolEvent, StateMachineHandlerFlags};
pub use base::packet::{IEEE8021Q_TAGGED, Ieee802Packet, Pcp, Tci};
pub use base::pdu::{
    END_MARK, FourPackedEvents, LeaveAllEvent, MAX_NUMBER_OF_VALUES, Message, Mrpdu,
    ThreePackedEvents, VectorAttribute, VectorHeader, max_vector_values,
};
pub use base::types::{
    AttributeLength, AttributeListLength, AttributeSubtype, AttributeType, JOIN_TIME,
    LEAVE_ALL_TIME, LEAVE_TIME, MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier,
    NumberOfValues, ProtocolVersion, Vlan,
};
pub use base::value::{ApplicationCodec, AttributeValue};
pub use controller::{Applications, MrpController, Peers};

/// The logging facade the core logs through, for tests that install a logger.
#[doc(hidden)]
pub use log;
