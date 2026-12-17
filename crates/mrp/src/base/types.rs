// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::time::Duration;

use super::eui48::Eui48;
use super::packet::{Ieee802Packet, Tci};

pub type ProtocolVersion = u8;
pub type AttributeType = u8;
pub type AttributeSubtype = u8;
pub type AttributeLength = u8;
pub type AttributeListLength = u16;
pub type NumberOfValues = u16;

/// 802.1Q VLAN identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Vlan(pub u16);

impl Vlan {
    #[must_use]
    pub fn vid(self) -> u16 {
        self.0
    }
}

impl fmt::Display for Vlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<u16> for Vlan {
    fn from(vid: u16) -> Self {
        Self(vid)
    }
}

impl From<MapContextIdentifier> for Vlan {
    fn from(id: MapContextIdentifier) -> Self {
        Self(id.0)
    }
}

/// MAP context: the base spanning tree context (0) or a VID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct MapContextIdentifier(pub u16);

pub const MAP_BASE_SPANNING_TREE_CONTEXT: MapContextIdentifier = MapContextIdentifier(0);

impl MapContextIdentifier {
    /// The tag to transmit with; none for the base spanning tree context.
    #[must_use]
    pub fn tci(self) -> Option<Tci> {
        (self != MAP_BASE_SPANNING_TREE_CONTEXT).then_some(Tci(self.0))
    }

    /// Builds a frame tagged for this context.
    #[must_use]
    pub fn packet(
        self,
        dest_mac_address: Eui48,
        source_mac_address: Eui48,
        ether_type: u16,
        payload: Vec<u8>,
    ) -> Ieee802Packet {
        Ieee802Packet {
            dest_mac_address,
            source_mac_address,
            tci: self.tci(),
            ether_type,
            payload,
        }
    }
}

impl From<u16> for MapContextIdentifier {
    fn from(id: u16) -> Self {
        Self(id)
    }
}

impl From<Vlan> for MapContextIdentifier {
    fn from(vlan: Vlan) -> Self {
        Self(vlan.0)
    }
}

impl From<Option<Tci>> for MapContextIdentifier {
    fn from(tci: Option<Tci>) -> Self {
        tci.map_or(MAP_BASE_SPANNING_TREE_CONTEXT, |tci| Self(tci.vid()))
    }
}

impl From<&Ieee802Packet> for MapContextIdentifier {
    fn from(packet: &Ieee802Packet) -> Self {
        packet.tci.into()
    }
}

/// 200 milliseconds
pub const JOIN_TIME: Duration = Duration::from_millis(200);
/// 5000 milliseconds
pub const LEAVE_TIME: Duration = Duration::from_secs(5);
/// 10-15 seconds
pub const LEAVE_ALL_TIME: Duration = Duration::from_secs(10);
