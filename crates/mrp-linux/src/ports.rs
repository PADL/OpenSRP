// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Bridge member ports as rtnetlink reports them, translated into `mrp::model::Port`.

use std::collections::{BTreeMap, BTreeSet};

use mrp::Eui48;
use mrp::Vlan;
use mrp::model::{Port, PortId, StpPortState};
use netlink::{BridgePortState, BridgeVlan, IfIndex, Link, VlanDb};

use crate::ethtool::{Channels, LinkSettings};

/// A bridge member port's last-known link state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// The latest `RTM_NEWLINK`, of either family.
    pub link: Link,
    pub settings: LinkSettings,
    /// Fixed by the silicon, so read once; None if the driver lacks `ETHTOOL_GCHANNELS`.
    pub channels: Option<Channels>,
    /// Live `BR_STATE_*`; kept when a message carries none.
    pub stp_state: Option<StpPortState>,
}

/// The STP state a link message implies: a non-member is Forwarding, an
/// `AF_UNSPEC` message carries none.
#[must_use]
pub fn stp_state(link: &Link) -> Option<StpPortState> {
    if link.master.is_none() {
        return Some(StpPortState::Forwarding);
    }
    if !link.is_bridge() {
        return None;
    }
    Some(match link.port_state {
        Some(BridgePortState::Listening) => StpPortState::Listening,
        Some(BridgePortState::Learning) => StpPortState::Learning,
        Some(BridgePortState::Forwarding) => StpPortState::Forwarding,
        Some(BridgePortState::Blocking) => StpPortState::Blocking,
        Some(BridgePortState::Disabled) | None => StpPortState::Disabled,
    })
}

#[must_use]
pub fn port_id(ifindex: IfIndex) -> PortId {
    PortId(ifindex.0)
}

#[must_use]
pub fn ifindex(port: PortId) -> IfIndex {
    IfIndex(port.0)
}

/// A member's VLANs: tagged VIDs (each flagged when dynamic), untagged VIDs and the PVID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PortVlans {
    tagged: BTreeMap<u16, bool>,
    untagged: BTreeSet<u16>,
    pvid: Option<u16>,
}

impl PortVlans {
    fn new(entries: &[BridgeVlan]) -> Self {
        let mut vlans = Self::default();
        vlans.add(entries);
        vlans
    }

    /// From flagless `AF_BRIDGE` link info, where every VID is a static member.
    fn from_link(entries: &[BridgeVlan]) -> Self {
        let mut vlans = Self::new(entries);
        vlans.tagged = entries.iter().map(|e| (e.vid.get(), false)).collect();
        vlans
    }

    /// A re-add updates the flags; one without PVID on the PVID clears it, as the kernel does.
    fn add(&mut self, entries: &[BridgeVlan]) {
        for entry in entries {
            let vid = entry.vid.get();
            if entry.is_untagged() {
                self.tagged.remove(&vid);
                self.untagged.insert(vid);
            } else {
                self.untagged.remove(&vid);
                self.tagged.insert(vid, entry.is_dynamic());
            }
            if entry.is_pvid() {
                self.pvid = Some(vid);
            } else if self.pvid == Some(vid) {
                self.pvid = None;
            }
        }
    }

    /// Deletions carry no flags: the VID leaves every set.
    fn delete(&mut self, entries: &[BridgeVlan]) {
        for entry in entries {
            let vid = entry.vid.get();
            self.tagged.remove(&vid);
            self.untagged.remove(&vid);
            if self.pvid == Some(vid) {
                self.pvid = None;
            }
        }
    }
}

/// Member ports and their VLANs, as rtnetlink reports them.
#[derive(Debug, Default)]
pub struct PortCache {
    members: BTreeMap<IfIndex, Member>,
    /// Members only.
    vlans: BTreeMap<IfIndex, PortVlans>,
    /// `real_num_tx_queues` from links that carry it (`AF_BRIDGE` messages do not).
    tx_queues: BTreeMap<IfIndex, u32>,
    min_tx_queues: Option<u32>,
    /// VLANs come from `RTM_GETVLAN` and its notifications, which (unlike `AF_BRIDGE`
    /// links) carry the dynamic flag; otherwise from each `AF_BRIDGE` link.
    vlan_db: bool,
}

impl PortCache {
    pub fn set_vlan_db(&mut self, vlan_db: bool) {
        self.vlan_db = vlan_db;
    }

    #[must_use]
    pub fn has_vlan_db(&self) -> bool {
        self.vlan_db
    }

    /// Seeds TX queue counts from an `AF_UNSPEC` dump.
    pub fn seed_tx_queues(&mut self, links: &[Link]) {
        for link in links {
            if let Some(n) = link.num_tx_queues.filter(|&n| n > 0) {
                self.tx_queues.insert(link.index(), n);
            }
        }
    }

    /// Records a member's `RTM_NEWLINK`; true if the port is new. `sizes_queues` is false
    /// for a port whose transmit queues the SR classes are not laid out over.
    pub fn update_member(
        &mut self,
        link: Link,
        settings: LinkSettings,
        sizes_queues: bool,
    ) -> bool {
        let index = link.index();
        if let Some(n) = link.num_tx_queues.filter(|&n| n > 0) {
            self.tx_queues.insert(index, n);
        }
        // an AF_BRIDGE link lists every VLAN of the port, but without the dynamic flag
        if let Some(entries) = link.bridge_vlans.as_ref()
            && (!self.vlan_db || !self.vlans.contains_key(&index))
        {
            self.vlans.insert(index, PortVlans::from_link(entries));
        }
        let derived = stp_state(&link);
        let is_new = !self.members.contains_key(&index);
        let member = self.members.entry(index).or_insert_with(|| Member {
            link: link.clone(),
            settings,
            channels: None,
            stp_state: None,
        });
        member.link = link;
        member.settings = settings;
        if derived.is_some() {
            member.stp_state = derived;
        }
        // a port added later can only lower the queue count the SR classes are sized for
        if is_new
            && sizes_queues
            && let Some(n) = self.tx_queue_count(index)
        {
            self.min_tx_queues = Some(self.min_tx_queues.map_or(n, |m| m.min(n)));
        }
        is_new
    }

    /// Replaces a member's VLANs with those of a VLAN DB dump.
    pub fn set_vlans(&mut self, index: IfIndex, entries: &[BridgeVlan]) {
        if self.members.contains_key(&index) {
            self.vlans.insert(index, PortVlans::new(entries));
        }
    }

    pub fn set_channels(&mut self, index: IfIndex, channels: Option<Channels>) {
        if let Some(member) = self.members.get_mut(&index) {
            member.channels = channels;
        }
    }

    pub fn remove_member(&mut self, index: IfIndex) -> Option<Member> {
        self.vlans.remove(&index);
        self.members.remove(&index)
    }

    /// Applies an `RTM_NEWVLAN`/`RTM_DELVLAN` of a member; true if it was one.
    pub fn apply_vlan_db(&mut self, db: &VlanDb, is_new: bool) -> bool {
        if !self.members.contains_key(&db.ifindex) {
            return false;
        }
        let vlans = self.vlans.entry(db.ifindex).or_default();
        if is_new {
            vlans.add(&db.entries);
        } else {
            vlans.delete(&db.entries);
        }
        true
    }

    #[must_use]
    pub fn member(&self, index: IfIndex) -> Option<&Member> {
        self.members.get(&index)
    }

    pub fn members(&self) -> impl Iterator<Item = (IfIndex, &Member)> {
        self.members.iter().map(|(&i, m)| (i, m))
    }

    #[must_use]
    pub fn is_member(&self, index: IfIndex) -> bool {
        self.members.contains_key(&index)
    }

    /// The port's TX queue count, if known.
    #[must_use]
    pub fn tx_queue_count(&self, index: IfIndex) -> Option<u32> {
        self.tx_queues.get(&index).copied().filter(|&n| n > 0)
    }

    /// The lowest TX queue count across member ports.
    #[must_use]
    pub fn min_tx_queue_count(&self) -> Option<u32> {
        self.min_tx_queues
    }

    #[must_use]
    pub fn is_untagged(&self, index: IfIndex, vid: u16) -> bool {
        self.vlans
            .get(&index)
            .is_some_and(|v| v.untagged.contains(&vid))
    }

    #[must_use]
    pub fn pvid(&self, index: IfIndex) -> Option<u16> {
        self.vlans.get(&index)?.pvid
    }

    /// The MRP view of a member port.
    #[must_use]
    pub fn port(&self, index: IfIndex) -> Option<Port> {
        let member = self.members.get(&index)?;
        let link = &member.link;
        let tagged = self.vlans.get(&index).map(|v| &v.tagged);
        let vids = tagged.into_iter().flatten();
        Some(Port {
            id: port_id(index),
            name: link.name.clone(),
            mac_address: Eui48(link.address.unwrap_or_default()),
            is_operational: link.is_running(),
            is_enabled: link.is_up(),
            is_point_to_point: member.settings.is_full_duplex() || link.is_point_to_point(),
            stp_port_state: member.stp_state,
            pvid: self.pvid(index),
            vlans: vids.clone().map(|(&v, _)| Vlan(v)).collect(),
            dynamic_vlans: vids.filter(|(_, d)| **d).map(|(&v, _)| Vlan(v)).collect(),
            mtu: link.mtu,
            link_speed: u64::from(member.settings.speed) * 1000,
        })
    }

    /// Whether any per-port state mentions `index`.
    #[cfg(test)]
    pub fn mentions(&self, index: IfIndex) -> bool {
        self.members.contains_key(&index) || self.vlans.contains_key(&index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ethtool::DUPLEX_FULL;
    use netlink::msg::{Messages, NlmFlags};
    use netlink::rtnl::link::{
        IFF_RUNNING, IFF_UP, IFLA_ADDRESS, IFLA_AF_SPEC, IFLA_BRPORT_STATE, IFLA_IFNAME,
        IFLA_MASTER, IFLA_MTU, IFLA_PROTINFO, IfInfoMsg,
    };
    use netlink::rtnl::{AF_BRIDGE, AF_UNSPEC, RTM_NEWLINK};
    use netlink::{BridgeVlanFlags, Message, Vid};

    const BRIDGE_VLAN_INFO: u16 = 2;
    const GIGABIT_FULL: LinkSettings = LinkSettings {
        speed: 1000,
        duplex: DUPLEX_FULL,
    };

    fn vlan_info(flags: BridgeVlanFlags, vid: u16) -> [u8; 4] {
        let [f0, f1] = flags.bits().to_ne_bytes();
        let [v0, v1] = vid.to_ne_bytes();
        [f0, f1, v0, v1]
    }

    /// An `AF_BRIDGE` `RTM_NEWLINK` for port `lan1` (ifindex 5) of bridge 3.
    fn bridge_port_message(state: u8, flags: u32) -> Link {
        let mut header = IfInfoMsg::new(AF_BRIDGE, IfIndex(5));
        header.flags = flags;
        let bytes = Message::new(RTM_NEWLINK, NlmFlags::empty())
            .header(&header.to_bytes())
            .attr_str(IFLA_IFNAME, "lan1")
            .attr(IFLA_ADDRESS, &[0x48, 0x0b, 0xb2, 0, 0, 5])
            .attr_u32(IFLA_MTU, 1500)
            .attr_u32(IFLA_MASTER, 3)
            .nest(IFLA_PROTINFO, |m| m.attr_u8(IFLA_BRPORT_STATE, state))
            .nest(IFLA_AF_SPEC, |m| {
                m.attr(
                    BRIDGE_VLAN_INFO,
                    &vlan_info(BridgeVlanFlags::PVID | BridgeVlanFlags::UNTAGGED, 1),
                )
                .attr(BRIDGE_VLAN_INFO, &vlan_info(BridgeVlanFlags::empty(), 2))
            })
            .finish();
        let msg = Messages::new(&bytes).next().unwrap().unwrap();
        Link::parse(&msg).unwrap()
    }

    fn vlan(vid: u16, flags: BridgeVlanFlags) -> BridgeVlan {
        BridgeVlan {
            vid: Vid::try_from(vid).unwrap(),
            flags,
        }
    }

    #[test]
    fn bridge_link_message_becomes_port() {
        let mut cache = PortCache::default();
        let link = bridge_port_message(3, IFF_UP | IFF_RUNNING);
        assert!(cache.update_member(link, GIGABIT_FULL, true));
        let port = cache.port(IfIndex(5)).unwrap();
        assert_eq!(port.id, PortId(5));
        assert_eq!(port.name, "lan1");
        assert_eq!(port.mac_address, Eui48([0x48, 0x0b, 0xb2, 0, 0, 5]));
        assert!(port.is_operational && port.is_enabled && port.is_point_to_point);
        assert_eq!(port.stp_port_state, Some(StpPortState::Forwarding));
        assert_eq!(port.pvid, Some(1));
        // without a VLAN DB dump every VID of the AF_BRIDGE info is a static member
        assert_eq!(port.vlans, [Vlan(1), Vlan(2)].into());
        assert!(port.dynamic_vlans.is_empty());
        assert_eq!((port.mtu, port.link_speed), (1500, 1_000_000));
        assert!(cache.is_untagged(IfIndex(5), 1));
    }

    #[test]
    fn unspec_message_keeps_last_stp_state() {
        let mut cache = PortCache::default();
        cache.update_member(
            bridge_port_message(4, IFF_UP),
            LinkSettings::default(),
            true,
        );
        let mut unspec = bridge_port_message(0, IFF_UP | IFF_RUNNING);
        unspec.header.family = AF_UNSPEC;
        unspec.port_state = None;
        unspec.num_tx_queues = Some(8);
        assert!(!cache.update_member(unspec, LinkSettings::default(), true));
        let port = cache.port(IfIndex(5)).unwrap();
        assert_eq!(port.stp_port_state, Some(StpPortState::Blocking));
        assert!(port.is_operational);
        // half duplex, not POINTOPOINT
        assert!(!port.is_point_to_point);
        assert_eq!(cache.tx_queue_count(IfIndex(5)), Some(8));
    }

    #[test]
    fn stp_state_mapping() {
        let mut link = Link::default();
        assert_eq!(stp_state(&link), Some(StpPortState::Forwarding));
        link.master = Some(IfIndex(3));
        assert_eq!(stp_state(&link), None);
        link.header.family = AF_BRIDGE;
        assert_eq!(stp_state(&link), Some(StpPortState::Disabled));
        link.port_state = Some(BridgePortState::Learning);
        assert_eq!(stp_state(&link), Some(StpPortState::Learning));
    }

    fn db(vlans: Vec<BridgeVlan>) -> VlanDb {
        VlanDb {
            ifindex: IfIndex(5),
            entries: vlans,
        }
    }

    /// Port 5 as a member of a bridge with a VLAN DB, with VLAN 1 untagged PVID,
    /// static VLAN 2 and dynamic VLAN 10.
    fn vlan_db_cache() -> PortCache {
        let mut cache = PortCache::default();
        cache.set_vlan_db(true);
        cache.update_member(bridge_port_message(3, IFF_UP), GIGABIT_FULL, true);
        cache.set_vlans(
            IfIndex(5),
            &[
                vlan(1, BridgeVlanFlags::PVID | BridgeVlanFlags::UNTAGGED),
                vlan(2, BridgeVlanFlags::empty()),
                vlan(10, BridgeVlanFlags::DYNAMIC),
            ],
        );
        cache
    }

    #[test]
    fn vlan_db_tracks_dynamic_entries() {
        let mut cache = vlan_db_cache();
        let port = cache.port(IfIndex(5)).unwrap();
        // the dump is authoritative: untagged VID 1 is not a tagged member
        assert_eq!(port.vlans, [Vlan(2), Vlan(10)].into());
        assert_eq!(port.dynamic_vlans, [Vlan(10)].into());
        // a later AF_BRIDGE link, without the dynamic flag, does not override the DB
        cache.update_member(bridge_port_message(3, IFF_UP), GIGABIT_FULL, true);
        assert_eq!(
            cache.port(IfIndex(5)).unwrap().dynamic_vlans,
            [Vlan(10)].into()
        );

        // a static re-add promotes VID 10; a new dynamic VID 20 arrives
        let new = db(vec![
            vlan(10, BridgeVlanFlags::empty()),
            vlan(20, BridgeVlanFlags::DYNAMIC | BridgeVlanFlags::PVID),
        ]);
        assert!(cache.apply_vlan_db(&new, true));
        let port = cache.port(IfIndex(5)).unwrap();
        assert_eq!(port.vlans, [Vlan(2), Vlan(10), Vlan(20)].into());
        assert_eq!(port.dynamic_vlans, [Vlan(20)].into());
        assert_eq!(port.pvid, Some(20));

        let del = db(vec![
            vlan(2, BridgeVlanFlags::empty()),
            vlan(10, BridgeVlanFlags::empty()),
        ]);
        cache.apply_vlan_db(&del, false);
        let port = cache.port(IfIndex(5)).unwrap();
        assert_eq!(port.vlans, [Vlan(20)].into());
        assert_eq!(port.pvid, Some(20));
    }

    #[test]
    fn vlan_delete_clears_untagged_and_pvid() {
        let mut cache = vlan_db_cache();
        assert!(cache.is_untagged(IfIndex(5), 1));
        assert_eq!(cache.pvid(IfIndex(5)), Some(1));
        // the kernel never fills the flags of a deleted entry
        cache.apply_vlan_db(&db(vec![vlan(1, BridgeVlanFlags::empty())]), false);
        assert!(!cache.is_untagged(IfIndex(5), 1));
        assert_eq!(cache.pvid(IfIndex(5)), None);
        // so a later dynamic registration of VID 1 is neither untagged nor the PVID
        cache.apply_vlan_db(&db(vec![vlan(1, BridgeVlanFlags::DYNAMIC)]), true);
        let port = cache.port(IfIndex(5)).unwrap();
        assert!(!cache.is_untagged(IfIndex(5), 1));
        assert_eq!(port.pvid, None);
        assert!(port.dynamic_vlans.contains(&Vlan(1)));
        // re-adding the PVID without the flag clears it, as the kernel does
        cache.apply_vlan_db(&db(vec![vlan(2, BridgeVlanFlags::PVID)]), true);
        assert_eq!(cache.pvid(IfIndex(5)), Some(2));
        cache.apply_vlan_db(&db(vec![vlan(2, BridgeVlanFlags::UNTAGGED)]), true);
        assert_eq!(cache.pvid(IfIndex(5)), None);
        assert!(cache.is_untagged(IfIndex(5), 2));
        assert!(!cache.port(IfIndex(5)).unwrap().vlans.contains(&Vlan(2)));
    }

    #[test]
    fn vlans_of_non_members_are_not_kept() {
        let mut cache = vlan_db_cache();
        let other = VlanDb {
            ifindex: IfIndex(9),
            entries: vec![vlan(7, BridgeVlanFlags::PVID)],
        };
        assert!(!cache.apply_vlan_db(&other, true));
        cache.set_vlans(IfIndex(9), &other.entries);
        assert!(!cache.mentions(IfIndex(9)));
        assert_eq!(cache.pvid(IfIndex(9)), None);
        // a member's VLANs go with it
        cache.remove_member(IfIndex(5));
        assert!(!cache.mentions(IfIndex(5)));
        assert!(!cache.apply_vlan_db(&db(vec![vlan(3, BridgeVlanFlags::empty())]), true));
        assert!(!cache.mentions(IfIndex(5)));
    }

    #[test]
    fn set_vlans_replaces_everything() {
        let mut cache = vlan_db_cache();
        // a port whose VLAN DB is now empty is absent from a dump: it ends with none
        cache.set_vlans(IfIndex(5), &[]);
        let port = cache.port(IfIndex(5)).unwrap();
        assert!(port.vlans.is_empty() && port.dynamic_vlans.is_empty());
        assert_eq!(port.pvid, None);
        assert!(!cache.is_untagged(IfIndex(5), 1));
    }

    #[test]
    fn without_vlan_db_each_bridge_link_is_authoritative() {
        let mut cache = PortCache::default();
        cache.update_member(bridge_port_message(3, IFF_UP), GIGABIT_FULL, true);
        assert_eq!(cache.pvid(IfIndex(5)), Some(1));
        let mut link = bridge_port_message(3, IFF_UP);
        link.bridge_vlans = Some(vec![vlan(4, BridgeVlanFlags::PVID)]);
        cache.update_member(link, GIGABIT_FULL, true);
        let port = cache.port(IfIndex(5)).unwrap();
        assert_eq!(port.pvid, Some(4));
        assert_eq!(port.vlans, [Vlan(4)].into());
        assert!(port.dynamic_vlans.is_empty());
        assert!(!cache.is_untagged(IfIndex(5), 1));
        // an AF_UNSPEC link carries no VLANs and leaves them be
        let mut unspec = bridge_port_message(3, IFF_UP);
        unspec.header.family = AF_UNSPEC;
        unspec.bridge_vlans = None;
        cache.update_member(unspec, GIGABIT_FULL, true);
        assert_eq!(cache.pvid(IfIndex(5)), Some(4));
    }

    #[test]
    fn removal_forgets_vlans_and_lowest_queue_count() {
        let mut cache = PortCache::default();
        let mut unspec = Link::default();
        unspec.header.index = IfIndex(5);
        unspec.num_tx_queues = Some(4);
        let mut other = unspec.clone();
        other.header.index = IfIndex(6);
        other.num_tx_queues = Some(8);
        cache.seed_tx_queues(&[unspec, other]);
        cache.update_member(bridge_port_message(3, IFF_UP), GIGABIT_FULL, true);
        let mut second = bridge_port_message(3, IFF_UP);
        second.header.index = IfIndex(6);
        cache.update_member(second, GIGABIT_FULL, true);
        assert_eq!(cache.min_tx_queue_count(), Some(4));
        assert!(cache.remove_member(IfIndex(5)).is_some());
        assert!(cache.port(IfIndex(5)).is_none());
        assert!(!cache.is_member(IfIndex(5)));
        assert!(cache.pvid(IfIndex(5)).is_none());
    }
}
