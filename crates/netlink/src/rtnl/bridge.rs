// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Bridge VLAN, VLAN database, MDB and FDB requests.

use super::link::{IFLA_AF_SPEC, IfInfoMsg};
use super::{
    AF_BRIDGE, RTM_DELLINK, RTM_DELMDB, RTM_DELNEIGH, RTM_DELVLAN, RTM_GETVLAN, RTM_NEWMDB,
    RTM_NEWNEIGH, RTM_SETLINK,
};
use crate::error::{Error, Result};
use crate::msg::{Attr, Message, NlMsg, NlmFlags, read_u16, read_u32};
use crate::types::{IfIndex, MacAddr, Vid};
use bitflags::bitflags;

pub const IFLA_BRIDGE_FLAGS: u16 = 0;
pub const IFLA_BRIDGE_VLAN_INFO: u16 = 2;
pub const BRIDGE_FLAGS_SELF: u16 = 2;
pub const BRIDGE_VLANDB_ENTRY: u16 = 1;
pub const BRIDGE_VLANDB_ENTRY_INFO: u16 = 1;
pub const BRIDGE_VLANDB_ENTRY_RANGE: u16 = 2;
pub const MDBA_SET_ENTRY: u16 = 1;
pub const NDA_LLADDR: u16 = 2;
pub const NDA_VLAN: u16 = 5;
pub const NDA_MASTER: u16 = 9;
pub const NDA_NDM_STATE_MASK: u16 = 16;
pub const NUD_NOARP: u16 = 0x40;
pub const NUD_PERMANENT: u16 = 0x80;
pub const NTF_SELF: u8 = 1 << 1;
pub const NTF_MASTER: u8 = 1 << 2;

bitflags! {
    /// `bridge_vlan_info.flags` (`BRIDGE_VLAN_INFO_*`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct BridgeVlanFlags: u16 {
        const MASTER = 1 << 0;
        const PVID = 1 << 1;
        const UNTAGGED = 1 << 2;
        const RANGE_BEGIN = 1 << 3;
        const RANGE_END = 1 << 4;
        const BRENTRY = 1 << 5;
        const ONLY_OPTS = 1 << 6;
        /// 802.1Q Dynamic VLAN Registration Entry (out-of-tree kernel flag).
        const DYNAMIC = 1 << 7;
    }
}

/// One VID with its `bridge_vlan_info` flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BridgeVlan {
    pub vid: Vid,
    pub flags: BridgeVlanFlags,
}

impl BridgeVlan {
    #[must_use]
    pub fn is_untagged(&self) -> bool {
        self.flags.contains(BridgeVlanFlags::UNTAGGED)
    }

    #[must_use]
    pub fn is_pvid(&self) -> bool {
        self.flags.contains(BridgeVlanFlags::PVID)
    }

    #[must_use]
    pub fn is_dynamic(&self) -> bool {
        self.flags.contains(BridgeVlanFlags::DYNAMIC)
    }
}

/// `struct bridge_vlan_info` as `(flags, vid)`.
fn vlan_info(data: &[u8]) -> Option<(BridgeVlanFlags, u16)> {
    Some((
        BridgeVlanFlags::from_bits_retain(read_u16(data, 0)?),
        read_u16(data, 2)?,
    ))
}

fn vlan_info_bytes(flags: BridgeVlanFlags, vid: Vid) -> [u8; 4] {
    let [f0, f1] = flags.bits().to_ne_bytes();
    let [v0, v1] = vid.get().to_ne_bytes();
    [f0, f1, v0, v1]
}

fn expand(first: u16, last: u16, flags: BridgeVlanFlags) -> impl Iterator<Item = BridgeVlan> {
    let flags = flags - (BridgeVlanFlags::RANGE_BEGIN | BridgeVlanFlags::RANGE_END);
    (first..=last).filter_map(move |v| {
        Some(BridgeVlan {
            vid: Vid::try_from(v).ok()?,
            flags,
        })
    })
}

/// Decodes the `IFLA_BRIDGE_VLAN_INFO` entries of an `AF_BRIDGE`
/// `IFLA_AF_SPEC`, expanding ranges; `None` if it has none.
pub(crate) fn parse_bridge_af_spec(attr: &Attr<'_>) -> Option<Vec<BridgeVlan>> {
    let mut vlans = Vec::new();
    let mut range_start = None;
    for a in attr.nested().map_while(Result::ok) {
        if a.kind() != IFLA_BRIDGE_VLAN_INFO || a.data().len() != 4 {
            continue;
        }
        let Some((flags, vid)) = vlan_info(a.data()) else {
            continue;
        };
        if flags.contains(BridgeVlanFlags::RANGE_BEGIN) {
            range_start = Some(vid);
            continue;
        }
        let first = if flags.contains(BridgeVlanFlags::RANGE_END) {
            range_start.take().unwrap_or(vid)
        } else {
            vid
        };
        vlans.extend(expand(first, vid, flags));
    }
    (!vlans.is_empty()).then_some(vlans)
}

/// `struct br_vlan_msg`
fn br_vlan_msg(family: u8, ifindex: IfIndex) -> [u8; 8] {
    let mut b = [0; 8];
    b[0] = family;
    b[4..].copy_from_slice(&ifindex.0.to_ne_bytes());
    b
}

/// `struct br_port_msg`, which shares `br_vlan_msg`'s layout.
fn br_port_msg(bridge: IfIndex) -> [u8; 8] {
    br_vlan_msg(AF_BRIDGE, bridge)
}

/// A decoded `RTM_NEWVLAN`/`RTM_DELVLAN` (bridge VLAN database) message.
/// The kernel reports no flags on deletion, so `RTM_DELVLAN` entries have none.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VlanDb {
    pub ifindex: IfIndex,
    pub entries: Vec<BridgeVlan>,
}

impl VlanDb {
    pub const HEADER_LEN: usize = 8;

    pub fn parse(msg: &NlMsg<'_>) -> Result<Self> {
        let ifindex = read_u32(msg.payload, 4).ok_or(Error::Malformed("br_vlan_msg"))?;
        let mut entries = Vec::new();
        for entry in msg.attrs(Self::HEADER_LEN).map_while(Result::ok) {
            if entry.kind() != BRIDGE_VLANDB_ENTRY {
                continue;
            }
            let mut info = None;
            let mut range_end = None;
            for a in entry.nested().map_while(Result::ok) {
                match a.kind() {
                    BRIDGE_VLANDB_ENTRY_INFO => info = vlan_info(a.data()),
                    BRIDGE_VLANDB_ENTRY_RANGE => range_end = a.u16().ok(),
                    _ => {}
                }
            }
            if let Some((flags, vid)) = info {
                let flags = if msg.kind == RTM_DELVLAN {
                    BridgeVlanFlags::empty()
                } else {
                    flags
                };
                entries.extend(expand(vid, range_end.unwrap_or(vid), flags));
            }
        }
        Ok(Self {
            ifindex: IfIndex(ifindex),
            entries,
        })
    }
}

/// `RTM_GETVLAN` dump of every bridge port's VLAN database.
#[must_use]
pub fn build_get_bridge_vlans() -> Vec<u8> {
    Message::new(RTM_GETVLAN, NlmFlags::DUMP | NlmFlags::REQUEST_ACK)
        .header(&br_vlan_msg(AF_BRIDGE, IfIndex(0)))
        .finish()
}

fn vlan_request(
    kind: u16,
    flags: NlmFlags,
    ifindex: IfIndex,
    vid: Vid,
    vlan_flags: BridgeVlanFlags,
    bridge_self: bool,
) -> Vec<u8> {
    Message::new(kind, flags | NlmFlags::REQUEST_ACK)
        .header(&IfInfoMsg::new(AF_BRIDGE, ifindex).to_bytes())
        .nest(IFLA_AF_SPEC, |m| {
            m.when(bridge_self, |m| {
                m.attr_u16(IFLA_BRIDGE_FLAGS, BRIDGE_FLAGS_SELF)
            })
            .attr(IFLA_BRIDGE_VLAN_INFO, &vlan_info_bytes(vlan_flags, vid))
        })
        .finish()
}

/// `RTM_SETLINK` adding (or updating) `vid` on a port; `bridge_self` adds
/// `BRIDGE_FLAGS_SELF` for the bridge device itself.
#[must_use]
pub fn build_add_bridge_vlan(
    ifindex: IfIndex,
    vid: Vid,
    flags: BridgeVlanFlags,
    bridge_self: bool,
) -> Vec<u8> {
    vlan_request(
        RTM_SETLINK,
        NlmFlags::ADD_OR_UPDATE,
        ifindex,
        vid,
        flags,
        bridge_self,
    )
}

/// `RTM_DELLINK` removing `vid` from a port.
#[must_use]
pub fn build_del_bridge_vlan(ifindex: IfIndex, vid: Vid, bridge_self: bool) -> Vec<u8> {
    vlan_request(
        RTM_DELLINK,
        NlmFlags::empty(),
        ifindex,
        vid,
        BridgeVlanFlags::empty(),
        bridge_self,
    )
}

/// `br_mdb_entry.state`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MdbState {
    Temporary = 0,
    #[default]
    Permanent = 1,
    /// `MDB_DYNAMIC_RESERVATION` (out-of-tree): permanent, marked reserved.
    DynamicReservation = 2,
}

impl From<MdbState> for u8 {
    fn from(s: MdbState) -> Self {
        s as u8
    }
}

/// `struct br_mdb_entry` for an L2 group (`proto` 0).
fn br_mdb_entry(port: IfIndex, state: MdbState, vid: Option<Vid>, group: MacAddr) -> [u8; 28] {
    let mut b = [0; 28];
    b[..4].copy_from_slice(&port.0.to_ne_bytes());
    b[4] = state.into();
    b[6..8].copy_from_slice(&vid.map_or(0, Vid::get).to_ne_bytes());
    b[8..14].copy_from_slice(&group);
    b
}

fn mdb_request(
    kind: u16,
    flags: NlmFlags,
    bridge: IfIndex,
    port: IfIndex,
    group: MacAddr,
    vid: Option<Vid>,
    state: MdbState,
) -> Vec<u8> {
    Message::new(kind, flags | NlmFlags::REQUEST_ACK)
        .header(&br_port_msg(bridge))
        .attr(MDBA_SET_ENTRY, &br_mdb_entry(port, state, vid, group))
        .finish()
}

/// `RTM_NEWMDB` adding (or updating) `group` on `port` of `bridge`.
#[must_use]
pub fn build_add_mdb(
    bridge: IfIndex,
    port: IfIndex,
    group: MacAddr,
    vid: Option<Vid>,
    state: MdbState,
) -> Vec<u8> {
    let flags = NlmFlags::ADD_OR_UPDATE;
    mdb_request(RTM_NEWMDB, flags, bridge, port, group, vid, state)
}

/// `RTM_DELMDB` for `group` on `port`; the entry carries `MDB_PERMANENT`.
#[must_use]
pub fn build_del_mdb(bridge: IfIndex, port: IfIndex, group: MacAddr, vid: Option<Vid>) -> Vec<u8> {
    let flags = NlmFlags::empty();
    mdb_request(
        RTM_DELMDB,
        flags,
        bridge,
        port,
        group,
        vid,
        MdbState::Permanent,
    )
}

/// `struct ndmsg`
fn ndmsg(ifindex: IfIndex, state: u16, flags: u8) -> [u8; 12] {
    let mut b = [0; 12];
    b[0] = AF_BRIDGE;
    b[4..8].copy_from_slice(&ifindex.to_c_int().to_ne_bytes());
    b[8..10].copy_from_slice(&state.to_ne_bytes());
    b[10] = flags;
    b
}

fn fdb_request(
    kind: u16,
    flags: NlmFlags,
    bridge: IfIndex,
    port: IfIndex,
    mac: MacAddr,
    vid: Option<Vid>,
) -> Vec<u8> {
    // the bridge itself is addressed with NTF_SELF alone
    let master = (port != bridge).then_some(bridge);
    let ntf = NTF_SELF | if master.is_some() { NTF_MASTER } else { 0 };
    let ifindex = master.map_or(bridge, |_| port);
    Message::new(kind, flags | NlmFlags::REQUEST_ACK)
        .header(&ndmsg(ifindex, NUD_NOARP | NUD_PERMANENT, ntf))
        .attr(NDA_LLADDR, &mac)
        .when_some(master, |m, b| m.attr_u32(NDA_MASTER, b.0))
        .when_some(vid, |m, v| m.attr_u16(NDA_VLAN, v.get()))
        .finish()
}

/// `RTM_NEWNEIGH` adding (or updating) a permanent FDB entry for `mac` on
/// `port`, applied to both the bridge (`NTF_MASTER`) and the port (`NTF_SELF`).
#[must_use]
pub fn build_add_fdb(bridge: IfIndex, port: IfIndex, mac: MacAddr) -> Vec<u8> {
    fdb_request(
        RTM_NEWNEIGH,
        NlmFlags::ADD_OR_UPDATE,
        bridge,
        port,
        mac,
        None,
    )
}

/// `RTM_DELNEIGH` removing the entry added by [`build_add_fdb`].
#[must_use]
pub fn build_del_fdb(bridge: IfIndex, port: IfIndex, mac: MacAddr, vid: Option<Vid>) -> Vec<u8> {
    fdb_request(RTM_DELNEIGH, NlmFlags::empty(), bridge, port, mac, vid)
}

/// Bulk `RTM_DELNEIGH` of `port`'s non-permanent FDB entries (optionally
/// only on `vid`) from both the bridge and the port's own FDB.
#[must_use]
pub fn build_flush_dynamic_fdb(port: IfIndex, vid: Option<Vid>) -> Vec<u8> {
    Message::new(RTM_DELNEIGH, NlmFlags::BULK | NlmFlags::REQUEST_ACK)
        .header(&ndmsg(port, 0, NTF_MASTER | NTF_SELF))
        .attr_u16(NDA_NDM_STATE_MASK, NUD_PERMANENT)
        .when_some(vid, |m, v| m.attr_u16(NDA_VLAN, v.get()))
        .finish()
}
