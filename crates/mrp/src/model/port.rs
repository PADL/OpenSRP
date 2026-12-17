// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::base::eui48::Eui48;
use crate::base::types::{MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier, Vlan};

/// Bridge port identifier, assigned by the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct PortId(pub u32);

impl fmt::Display for PortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<u32> for PortId {
    fn from(id: u32) -> Self {
        Self(id)
    }
}

/// Spanning-tree port role (CIST), as reported by the STP daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StpPortRole {
    Disabled,
    Root,
    Designated,
    Alternate,
    Backup,
    Master,
}

impl fmt::Display for StpPortRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "Disabled",
            Self::Root => "Root",
            Self::Designated => "Designated",
            Self::Alternate => "Alternate",
            Self::Backup => "Backup",
            Self::Master => "Master",
        })
    }
}

/// Spanning-tree port state (8.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StpPortState {
    Disabled,
    Listening,
    Learning,
    Forwarding,
    Blocking,
}

impl StpPortState {
    /// 10.3: MAP propagates only across Forwarding ports.
    #[must_use]
    pub fn is_forwarding(self) -> bool {
        self == Self::Forwarding
    }
}

/// An unknown STP state (no bridge-port state) counts as Forwarding.
#[must_use]
pub fn is_forwarding(state: Option<StpPortState>) -> bool {
    state.is_none_or(StpPortState::is_forwarding)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StpPortStatus {
    pub role: StpPortRole,
    pub state: StpPortState,
}

/// A snapshot of a bridge port, fed in by the platform on add and update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub id: PortId,
    pub name: String,
    pub mac_address: Eui48,
    pub is_operational: bool,
    pub is_enabled: bool,
    /// operPointToPointMAC (6.6.3), e.g. a full-duplex link
    pub is_point_to_point: bool,
    /// None when indeterminate; treated as Forwarding.
    pub stp_port_state: Option<StpPortState>,
    pub pvid: Option<u16>,
    pub vlans: BTreeSet<Vlan>,
    /// The subset of `vlans` that are Dynamic VLAN Registration Entries.
    pub dynamic_vlans: BTreeSet<Vlan>,
    /// octets
    pub mtu: u32,
    /// kb/s
    pub link_speed: u64,
}

impl Port {
    /// An operational, forwarding, point-to-point port with no VLANs.
    #[must_use]
    pub fn new(id: PortId, name: impl Into<String>, mac_address: Eui48) -> Self {
        Self {
            id,
            name: name.into(),
            mac_address,
            is_operational: true,
            is_enabled: true,
            is_point_to_point: true,
            stp_port_state: Some(StpPortState::Forwarding),
            pvid: None,
            vlans: BTreeSet::new(),
            dynamic_vlans: BTreeSet::new(),
            mtu: 1500,
            link_speed: 1_000_000,
        }
    }

    #[must_use]
    pub fn is_forwarding(&self) -> bool {
        is_forwarding(self.stp_port_state)
    }

    /// The VLAN contexts this port is a member of (the base context excluded).
    #[must_use]
    pub fn context_identifiers(&self) -> BTreeSet<MapContextIdentifier> {
        self.vlans
            .iter()
            .copied()
            .map(MapContextIdentifier::from)
            .collect()
    }

    /// Whether the port belongs to a MAP context.
    #[must_use]
    pub fn is_in_context(&self, context: MapContextIdentifier) -> bool {
        context == MAP_BASE_SPANNING_TREE_CONTEXT || self.vlans.contains(&Vlan::from(context))
    }

    /// True when the fields MRP reacts to are unchanged (a no-op update).
    #[must_use]
    pub fn is_mrp_equivalent(&self, other: &Self) -> bool {
        self.is_operational == other.is_operational
            && self.is_enabled == other.is_enabled
            && self.is_point_to_point == other.is_point_to_point
            && self.stp_port_state == other.stp_port_state
            && self.pvid == other.pvid
            && self.vlans == other.vlans
            && self.mtu == other.mtu
            && self.link_speed == other.link_speed
    }
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

/// The controller's ports, by id.
pub type PortTable = BTreeMap<PortId, Port>;

/// Displays a port by name, or by id when the table lacks it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PortLabel<'a>(pub(crate) &'a PortTable, pub(crate) PortId);

impl fmt::Display for PortLabel<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.get(&self.1) {
            Some(port) => f.write_str(&port.name),
            None => write!(f, "port {}", self.1),
        }
    }
}

/// The ports of a MAP context, in id order.
#[must_use]
pub fn context_ports(ports: &PortTable, context: MapContextIdentifier) -> Vec<&Port> {
    ports
        .values()
        .filter(|port| port.is_in_context(context))
        .collect()
}
