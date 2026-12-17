// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Links: `RTM_GETLINK` dumps and `RTM_NEWLINK`/`RTM_DELLINK` decoding.

use super::bridge::{BridgeVlan, BridgeVlanFlags, parse_bridge_af_spec};
use super::{AF_BRIDGE, AF_UNSPEC, RTM_GETLINK};
use crate::error::{Error, Result};
use crate::msg::{Attr, Message, NlMsg, NlmFlags, read, read_i32, read_u16, read_u32};
use crate::types::{IfIndex, MacAddr, Vid};
use std::collections::BTreeSet;

pub const IFLA_ADDRESS: u16 = 1;
pub const IFLA_IFNAME: u16 = 3;
pub const IFLA_MTU: u16 = 4;
pub const IFLA_MASTER: u16 = 10;
pub const IFLA_PROTINFO: u16 = 12;
pub const IFLA_OPERSTATE: u16 = 16;
pub const IFLA_LINKINFO: u16 = 18;
pub const IFLA_AF_SPEC: u16 = 26;
pub const IFLA_EXT_MASK: u16 = 29;
pub const IFLA_NUM_TX_QUEUES: u16 = 31;
pub const IFLA_CARRIER: u16 = 33;
pub const IFLA_INFO_KIND: u16 = 1;
pub const IFLA_BRPORT_STATE: u16 = 1;

pub const RTEXT_FILTER_VF: u32 = 1 << 0;
pub const RTEXT_FILTER_BRVLAN: u32 = 1 << 1;
pub const RTEXT_FILTER_MRP: u32 = 1 << 4;

pub const IFF_UP: u32 = 0x1;
pub const IFF_POINTOPOINT: u32 = 0x10;
pub const IFF_RUNNING: u32 = 0x40;

/// `struct ifinfomsg`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IfInfoMsg {
    pub family: u8,
    pub link_type: u16,
    pub index: IfIndex,
    pub flags: u32,
    pub change: u32,
}

impl IfInfoMsg {
    pub const LEN: usize = 16;

    #[must_use]
    pub fn new(family: u8, index: IfIndex) -> Self {
        Self {
            family,
            index,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0; Self::LEN];
        b[0] = self.family;
        b[2..4].copy_from_slice(&self.link_type.to_ne_bytes());
        b[4..8].copy_from_slice(&self.index.to_c_int().to_ne_bytes());
        b[8..12].copy_from_slice(&self.flags.to_ne_bytes());
        b[12..16].copy_from_slice(&self.change.to_ne_bytes());
        b
    }

    pub fn parse(data: &[u8]) -> Result<Self> {
        let malformed = || Error::Malformed("ifinfomsg");
        let index = read_i32(data, 4).ok_or_else(malformed)?;
        Ok(Self {
            family: *data.first().ok_or_else(malformed)?,
            link_type: read_u16(data, 2).ok_or_else(malformed)?,
            index: IfIndex(u32::try_from(index).map_err(|_| malformed())?),
            flags: read_u32(data, 8).ok_or_else(malformed)?,
            change: read_u32(data, 12).ok_or_else(malformed)?,
        })
    }
}

/// `BR_STATE_*`, a bridge port's STP state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BridgePortState {
    Disabled = 0,
    Listening = 1,
    Learning = 2,
    Forwarding = 3,
    Blocking = 4,
}

impl TryFrom<u8> for BridgePortState {
    type Error = Error;

    fn try_from(v: u8) -> Result<Self> {
        Ok(match v {
            0 => Self::Disabled,
            1 => Self::Listening,
            2 => Self::Learning,
            3 => Self::Forwarding,
            4 => Self::Blocking,
            _ => return Err(Error::Malformed("bridge port state")),
        })
    }
}

/// A decoded `RTM_NEWLINK`/`RTM_DELLINK` message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Link {
    pub header: IfInfoMsg,
    pub name: String,
    pub mtu: u32,
    /// `IFLA_MASTER`; a bridge reports itself as master in `AF_BRIDGE` messages.
    pub master: Option<IfIndex>,
    pub address: Option<MacAddr>,
    pub operstate: Option<u8>,
    pub carrier: Option<bool>,
    pub num_tx_queues: Option<u32>,
    /// `IFLA_INFO_KIND`, e.g. `bridge` or `vlan`.
    pub kind: Option<String>,
    /// `IFLA_BRPORT_STATE` from `IFLA_PROTINFO` (bridge port messages).
    pub port_state: Option<BridgePortState>,
    /// Per-VID entries from `IFLA_AF_SPEC` (`AF_BRIDGE` messages), ranges expanded.
    pub bridge_vlans: Option<Vec<BridgeVlan>>,
}

impl Link {
    /// Decodes a link message, as libnl would.
    pub fn parse(msg: &NlMsg<'_>) -> Result<Self> {
        let header = IfInfoMsg::parse(msg.payload)?;
        let mut link = Link {
            header,
            ..Link::default()
        };
        for attr in msg.attrs(IfInfoMsg::LEN).map_while(Result::ok) {
            match attr.kind() {
                IFLA_IFNAME => attr.str()?.clone_into(&mut link.name),
                IFLA_MTU => link.mtu = attr.u32()?,
                IFLA_MASTER => link.master = Some(IfIndex(attr.u32()?)).filter(|m| m.0 != 0),
                IFLA_ADDRESS => {
                    link.address = read(attr.data(), 0).filter(|_| attr.data().len() == 6);
                }
                IFLA_OPERSTATE => link.operstate = Some(attr.u8()?),
                IFLA_CARRIER => link.carrier = Some(attr.u8()? != 0),
                IFLA_NUM_TX_QUEUES => link.num_tx_queues = Some(attr.u32()?),
                IFLA_LINKINFO => link.kind = info_kind(&attr),
                IFLA_PROTINFO => link.port_state = port_state(&attr),
                IFLA_AF_SPEC if header.family == AF_BRIDGE => {
                    link.bridge_vlans = parse_bridge_af_spec(&attr);
                }
                _ => {}
            }
        }
        Ok(link)
    }

    #[must_use]
    pub fn index(&self) -> IfIndex {
        self.header.index
    }

    /// libnl's `rtnl_link_is_bridge`: an `AF_BRIDGE` message, or an
    /// `AF_UNSPEC` one for a link of kind `bridge`.
    #[must_use]
    pub fn is_bridge(&self) -> bool {
        self.header.family == AF_BRIDGE
            || (self.header.family == AF_UNSPEC && self.kind.as_deref() == Some("bridge"))
    }

    #[must_use]
    pub fn is_vlan(&self) -> bool {
        self.kind.as_deref() == Some("vlan")
    }

    /// A bridge device's own `AF_BRIDGE` entry (its master is itself).
    #[must_use]
    pub fn is_bridge_self(&self) -> bool {
        self.is_bridge() && self.master == Some(self.index())
    }

    #[must_use]
    pub fn is_up(&self) -> bool {
        self.header.flags & IFF_UP != 0
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.header.flags & IFF_RUNNING != 0
    }

    #[must_use]
    pub fn is_point_to_point(&self) -> bool {
        self.header.flags & IFF_POINTOPOINT != 0
    }

    /// Every VID on the port, tagged or not (libnl's VLAN bitmap).
    #[must_use]
    pub fn bridge_vids(&self) -> Option<BTreeSet<Vid>> {
        Some(self.bridge_vlans.as_ref()?.iter().map(|v| v.vid).collect())
    }

    /// The VIDs egressing untagged.
    #[must_use]
    pub fn bridge_untagged_vids(&self) -> Option<BTreeSet<Vid>> {
        Some(
            self.bridge_vlans
                .as_ref()?
                .iter()
                .filter(|v| v.flags.contains(BridgeVlanFlags::UNTAGGED))
                .map(|v| v.vid)
                .collect(),
        )
    }

    /// The port VID, if any entry carries `BRIDGE_VLAN_INFO_PVID`.
    #[must_use]
    pub fn bridge_pvid(&self) -> Option<Vid> {
        self.bridge_vlans
            .as_ref()?
            .iter()
            .rev()
            .find(|v| v.flags.contains(BridgeVlanFlags::PVID))
            .map(|v| v.vid)
    }
}

fn info_kind(attr: &Attr<'_>) -> Option<String> {
    attr.nested()
        .map_while(Result::ok)
        .find(|a| a.kind() == IFLA_INFO_KIND)
        .and_then(|a| a.str().ok().map(str::to_owned))
}

fn port_state(attr: &Attr<'_>) -> Option<BridgePortState> {
    // a non-nested IFLA_PROTINFO is the legacy bare u8 state
    let raw = if attr.is_nested() {
        attr.nested()
            .map_while(Result::ok)
            .find(|a| a.kind() == IFLA_BRPORT_STATE)?
            .u8()
            .ok()?
    } else {
        attr.u8().ok()?
    };
    BridgePortState::try_from(raw).ok()
}

/// `RTM_GETLINK` dump for `family` with VF, bridge-VLAN and MRP extended info.
#[must_use]
pub fn build_get_links(family: u8) -> Vec<u8> {
    Message::new(RTM_GETLINK, NlmFlags::DUMP | NlmFlags::REQUEST_ACK)
        .header(&IfInfoMsg::new(family, IfIndex(0)).to_bytes())
        .attr_u32(
            IFLA_EXT_MASK,
            RTEXT_FILTER_VF | RTEXT_FILTER_BRVLAN | RTEXT_FILTER_MRP,
        )
        .finish()
}
