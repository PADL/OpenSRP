// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! rtnetlink (`NETLINK_ROUTE`): links, bridge VLANs/MDB/FDB, qdiscs,
//! filters and DCB.

pub mod bridge;
pub mod dcb;
pub mod link;
pub mod tc;

use crate::error::{Error, Result};
use crate::msg::NlMsg;
use crate::socket::{NETLINK_ROUTE, NotifySocket, Reply, Socket};
use crate::types::{IfIndex, MacAddr, TcHandle, Vid};
use bridge::{BridgeVlanFlags, MdbState, VlanDb};
use dcb::{Dcb, DcbApp};
use link::Link;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use tc::{Cbs, Mqprio, Qdisc};

pub const AF_UNSPEC: u8 = 0;
pub const AF_BRIDGE: u8 = 7;

pub const RTM_NEWLINK: u16 = 16;
pub const RTM_DELLINK: u16 = 17;
pub const RTM_GETLINK: u16 = 18;
pub const RTM_SETLINK: u16 = 19;
pub const RTM_NEWNEIGH: u16 = 28;
pub const RTM_DELNEIGH: u16 = 29;
pub const RTM_NEWQDISC: u16 = 36;
pub const RTM_DELQDISC: u16 = 37;
pub const RTM_GETQDISC: u16 = 38;
pub const RTM_NEWTFILTER: u16 = 44;
pub const RTM_DELTFILTER: u16 = 45;
pub const RTM_GETDCB: u16 = 78;
pub const RTM_SETDCB: u16 = 79;
pub const RTM_NEWMDB: u16 = 84;
pub const RTM_DELMDB: u16 = 85;
pub const RTM_NEWVLAN: u16 = 112;
pub const RTM_DELVLAN: u16 = 113;
pub const RTM_GETVLAN: u16 = 114;

pub const RTNLGRP_LINK: u32 = 1;
pub const RTNLGRP_TC: u32 = 4;
pub const RTNLGRP_BRVLAN: u32 = 33;

/// Decodes the replies of a request, skipping those `parse` rejects.
fn parse_replies<T>(
    replies: &[Reply],
    kinds: &[u16],
    parse: impl Fn(&NlMsg<'_>) -> Result<T>,
) -> Vec<T> {
    replies
        .iter()
        .filter(|r| kinds.contains(&r.kind))
        .filter_map(|r| {
            parse(&r.as_msg())
                .inspect_err(|e| log::debug!("netlink: skipping reply {}: {e}", r.kind))
                .ok()
        })
        .collect()
}

/// A blocking rtnetlink request socket.
#[derive(Debug)]
pub struct RtnlSocket {
    socket: Socket,
}

impl RtnlSocket {
    pub fn new() -> Result<Self> {
        Ok(Self {
            socket: Socket::new(NETLINK_ROUTE)?,
        })
    }

    fn ack(&mut self, request: Vec<u8>) -> Result<()> {
        self.socket.request(request).map(drop)
    }

    /// All links, decoded from an `RTM_GETLINK` dump of `family`
    /// ([`AF_BRIDGE`] for bridge port state and VLANs, [`AF_UNSPEC`] for all).
    pub fn links(&mut self, family: u8) -> Result<Vec<Link>> {
        let replies = self.socket.dump(&link::build_get_links(family))?;
        Ok(parse_replies(&replies, &[RTM_NEWLINK], Link::parse))
    }

    /// Every bridge port's VLAN database, with per-VID flags.
    pub fn bridge_vlans(&mut self) -> Result<Vec<VlanDb>> {
        let replies = self.socket.dump(&bridge::build_get_bridge_vlans())?;
        Ok(parse_replies(&replies, &[RTM_NEWVLAN], VlanDb::parse))
    }

    /// The qdiscs of `ifindex`.
    pub fn qdiscs(&mut self, ifindex: IfIndex) -> Result<Vec<Qdisc>> {
        let replies = self.socket.dump(&tc::build_get_qdiscs(ifindex))?;
        let mut qdiscs = parse_replies(&replies, &[RTM_NEWQDISC], Qdisc::parse);
        qdiscs.retain(|q| q.ifindex() == ifindex);
        Ok(qdiscs)
    }

    pub fn add_bridge_vlan(
        &mut self,
        ifindex: IfIndex,
        vid: Vid,
        flags: BridgeVlanFlags,
        bridge_self: bool,
    ) -> Result<()> {
        self.ack(bridge::build_add_bridge_vlan(
            ifindex,
            vid,
            flags,
            bridge_self,
        ))
    }

    pub fn del_bridge_vlan(&mut self, ifindex: IfIndex, vid: Vid, bridge_self: bool) -> Result<()> {
        self.ack(bridge::build_del_bridge_vlan(ifindex, vid, bridge_self))
    }

    pub fn add_mdb(
        &mut self,
        bridge: IfIndex,
        port: IfIndex,
        group: MacAddr,
        vid: Option<Vid>,
        state: MdbState,
    ) -> Result<()> {
        self.ack(bridge::build_add_mdb(bridge, port, group, vid, state))
    }

    pub fn del_mdb(
        &mut self,
        bridge: IfIndex,
        port: IfIndex,
        group: MacAddr,
        vid: Option<Vid>,
    ) -> Result<()> {
        self.ack(bridge::build_del_mdb(bridge, port, group, vid))
    }

    pub fn add_fdb(&mut self, bridge: IfIndex, port: IfIndex, mac: MacAddr) -> Result<()> {
        self.ack(bridge::build_add_fdb(bridge, port, mac))
    }

    pub fn del_fdb(
        &mut self,
        bridge: IfIndex,
        port: IfIndex,
        mac: MacAddr,
        vid: Option<Vid>,
    ) -> Result<()> {
        self.ack(bridge::build_del_fdb(bridge, port, mac, vid))
    }

    /// Flushes `port`'s learned FDB entries. Returns `false` if the port's
    /// own FDB reported `EOPNOTSUPP` (the bridge FDB was still flushed).
    pub fn flush_dynamic_fdb(&mut self, port: IfIndex, vid: Option<Vid>) -> Result<bool> {
        match self.ack(bridge::build_flush_dynamic_fdb(port, vid)) {
            Ok(()) => Ok(true),
            Err(e) if e.is_not_supported() => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn add_mqprio(
        &mut self,
        ifindex: IfIndex,
        handle: TcHandle,
        parent: TcHandle,
        mqprio: &Mqprio,
    ) -> Result<()> {
        self.ack(tc::build_add_mqprio(ifindex, handle, parent, mqprio))
    }

    pub fn del_mqprio(
        &mut self,
        ifindex: IfIndex,
        handle: TcHandle,
        parent: TcHandle,
    ) -> Result<()> {
        self.ack(tc::build_del_mqprio(ifindex, handle, parent))
    }

    pub fn add_cbs(
        &mut self,
        ifindex: IfIndex,
        handle: TcHandle,
        parent: TcHandle,
        cbs: Cbs,
    ) -> Result<()> {
        self.ack(tc::build_add_cbs(ifindex, handle, parent, cbs))
    }

    /// Removes a cbs shaper by replacing it with `fq_codel`.
    pub fn remove_cbs(
        &mut self,
        ifindex: IfIndex,
        handle: TcHandle,
        parent: TcHandle,
    ) -> Result<()> {
        self.ack(tc::build_replace_with_fq_codel(ifindex, handle, parent))
    }

    pub fn add_clsact(&mut self, ifindex: IfIndex) -> Result<()> {
        self.ack(tc::build_add_clsact(ifindex))
    }

    pub fn del_clsact(&mut self, ifindex: IfIndex) -> Result<()> {
        self.ack(tc::build_del_clsact(ifindex))
    }

    pub fn add_flower_reservation_drop(
        &mut self,
        ifindex: IfIndex,
        vlan_prio: u8,
        pref: u16,
    ) -> Result<()> {
        self.ack(tc::build_add_flower_reservation_drop(
            ifindex, vlan_prio, pref,
        ))
    }

    pub fn add_flower_priority_regen(
        &mut self,
        ifindex: IfIndex,
        vlan_prio: u8,
        pref: u16,
    ) -> Result<()> {
        self.ack(tc::build_add_flower_priority_regen(
            ifindex, vlan_prio, pref,
        ))
    }

    pub fn del_flower(&mut self, ifindex: IfIndex, pref: u16) -> Result<()> {
        self.ack(tc::build_del_flower(ifindex, pref))
    }

    /// The IEEE DCB state (APP table and PFC) of `ifname`.
    pub fn dcb_ieee(&mut self, ifname: &str) -> Result<Dcb> {
        let replies = self.socket.request(dcb::build_dcb_ieee_get(ifname))?;
        parse_replies(&replies, &[RTM_GETDCB], Dcb::parse)
            .into_iter()
            .next()
            .ok_or(Error::Malformed("DCB reply"))
    }

    pub fn add_dcb_apps(&mut self, ifname: &str, apps: &[DcbApp]) -> Result<()> {
        self.dcb_set(dcb::build_dcb_add_apps(ifname, apps))
    }

    pub fn del_dcb_apps(&mut self, ifname: &str, apps: &[DcbApp]) -> Result<()> {
        self.dcb_set(dcb::build_dcb_del_apps(ifname, apps))
    }

    fn dcb_set(&mut self, request: Vec<u8>) -> Result<()> {
        let replies = self.socket.request(request)?;
        let error = parse_replies(&replies, &[RTM_SETDCB, RTM_GETDCB], Dcb::parse)
            .into_iter()
            .find_map(|d| d.error);
        error.map_or(Ok(()), |errno| Err(Error::from_errno(errno, None)))
    }
}

impl AsFd for RtnlSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl AsRawFd for RtnlSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

/// An rtnetlink notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notification {
    NewLink(Link),
    DelLink(Link),
    NewQdisc(Qdisc),
    DelQdisc(Qdisc),
    NewVlan(VlanDb),
    DelVlan(VlanDb),
}

impl Notification {
    /// Decodes one message; `None` for kinds not handled or malformed.
    #[must_use]
    pub fn parse(msg: &NlMsg<'_>) -> Option<Self> {
        let parsed = match msg.kind {
            RTM_NEWLINK => Link::parse(msg).map(Self::NewLink),
            RTM_DELLINK => Link::parse(msg).map(Self::DelLink),
            RTM_NEWQDISC => Qdisc::parse(msg).map(Self::NewQdisc),
            RTM_DELQDISC => Qdisc::parse(msg).map(Self::DelQdisc),
            RTM_NEWVLAN => VlanDb::parse(msg).map(Self::NewVlan),
            RTM_DELVLAN => VlanDb::parse(msg).map(Self::DelVlan),
            _ => return None,
        };
        parsed
            .inspect_err(|e| log::debug!("netlink: dropping notification {}: {e}", msg.kind))
            .ok()
    }
}

/// A non-blocking rtnetlink socket subscribed to link, TC and bridge VLAN
/// notifications; poll [`AsRawFd::as_raw_fd`] and call [`Self::recv`].
#[derive(Debug)]
pub struct RtnlNotifier {
    socket: NotifySocket,
}

impl RtnlNotifier {
    /// Subscribes to `RTNLGRP_LINK`, `RTNLGRP_TC` and `RTNLGRP_BRVLAN`.
    pub fn new() -> Result<Self> {
        Self::with_groups(&[RTNLGRP_LINK, RTNLGRP_TC, RTNLGRP_BRVLAN])
    }

    /// Subscribes to `groups` only, e.g. to give `RTNLGRP_TC` a socket of its own.
    pub fn with_groups(groups: &[u32]) -> Result<Self> {
        Ok(Self {
            socket: NotifySocket::new(NETLINK_ROUTE, groups)?,
        })
    }

    #[must_use]
    pub fn socket(&self) -> &NotifySocket {
        &self.socket
    }

    /// Appends every queued notification to `out`, emptying the queue. On
    /// [`Error::is_overrun`] `out` is left unchanged: re-read state from a dump.
    pub fn recv(&mut self, out: &mut Vec<Notification>) -> Result<()> {
        let len = out.len();
        let result = self.socket.drain(|m| out.extend(Notification::parse(m)));
        if result.as_ref().is_err_and(Error::is_overrun) {
            out.truncate(len);
        }
        result
    }
}

impl AsFd for RtnlNotifier {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl AsRawFd for RtnlNotifier {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}
