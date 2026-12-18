// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! `LinuxBridge`: the MRP bridge traits over rtnetlink, `AF_PACKET`, mstpd and ptp4l.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::AsFd;
use std::time::Duration;

use log::{debug, error, info, warn};
use mrp::mmrp::{MmrpBridge, MmrpRegistrationFlags, MmrpServiceRequirement};
use mrp::model::{Bridge, Port, PortId, StpPortStatus};
use mrp::msrp::{SrClassPriority, SrClassPriorityMap};
use mrp::mvrp::MvrpBridge;
use mrp::{Eui48, Ieee802Packet, Vlan};
use netlink::rtnl::{AF_BRIDGE, AF_UNSPEC, RTNLGRP_BRVLAN, RTNLGRP_LINK, RTNLGRP_TC};
use netlink::{
    BridgeVlan, BridgeVlanFlags, Devlink, DevlinkPort, IfIndex, Link, MdbState, NftDropTable,
    Notification, Qdisc, RtnlNotifier, RtnlSocket, Vid, VlanDb,
};

use crate::avb::{FlowerClasses, IngressQueues, sr_class_priority_map};
use crate::config::LinuxBridgeConfig;
use crate::error::{Error, Result};
use crate::ethtool::Ethtool;
use crate::ethtool::LinkSettings;
use crate::packet::{RxSocket, TxSocket};
use crate::poller::{Poller, Token};
use crate::ports::{Member, PortCache, ifindex, port_id};
use crate::ptp::{Ptp, PtpChange};
use crate::stp::StpMonitor;

const NFT_TABLE: &str = "mrpd";
const NFT_CHAIN: &str = "prerouting";

/// Inputs for MSRP, which the event loop hands to the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsrpEvent {
    AsCapableChanged(PortId),
    PortLatencyChanged(PortId),
    /// An SR class mqprio root appeared, changed or (`removed`) went away.
    SrClassPriorityMapChanged {
        port: PortId,
        map: SrClassPriorityMap,
        removed: bool,
    },
}

/// What the platform observed, in order, for the event loop to feed to the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformEvent {
    /// A member port appeared or changed.
    Port(Port),
    PortRemoved(PortId),
    /// A port's static VLAN membership may have changed.
    VlanRegistrationChanged(PortId),
    StpStatus(PortId, StpPortStatus),
    Msrp(MsrpEvent),
}

/// What a receive socket yielded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Received {
    Frame(PortId, usize),
    /// Nothing more for now.
    Empty,
    /// The socket is gone (its port was removed).
    Closed,
}

type Registration = ([u8; 6], u16);

/// VLAN DB entries by port, from a dump.
type VlanDump = BTreeMap<IfIndex, Vec<BridgeVlan>>;

/// Delay before a failed re-read of kernel state is tried again.
const RESYNC_RETRY: Duration = Duration::from_secs(1);

struct Rx {
    port: IfIndex,
    registration: Registration,
    socket: RxSocket,
}

/// A Linux bridge and its member ports, as seen by MRP.
pub struct LinuxBridge {
    pub(crate) config: LinuxBridgeConfig,
    pub(crate) rtnl: RtnlSocket,
    /// Link and bridge VLAN notifications.
    notifier: Option<RtnlNotifier>,
    /// TC notifications, apart so our own qdisc changes never crowd out link changes.
    tc_notifier: Option<RtnlNotifier>,
    pub(crate) devlink: Option<Devlink>,
    pub(crate) devlink_ports: BTreeMap<IfIndex, DevlinkPort>,
    nft: Option<NftDropTable>,
    pub(crate) ethtool: Ethtool,
    poller: Poller,
    /// The bridge device's own link.
    bridge: Link,
    pub(crate) ports: PortCache,
    /// Removed members, kept until the core has undone their configuration.
    pub(crate) departed: BTreeMap<IfIndex, Member>,
    registrations: BTreeSet<Registration>,
    rx: BTreeMap<Token, Rx>,
    tx: BTreeMap<IfIndex, TxSocket>,
    next_rx_token: u64,
    stp: StpMonitor,
    pub(crate) ptp: Ptp,
    /// Whether member ports' gPTP state is tracked (MSRP is its only consumer).
    gptp: bool,
    pub(crate) ingress: IngressQueues,
    pub(crate) flower: BTreeMap<PortId, FlowerClasses>,
    /// Each port's SR class priorities: as its mqprio root holds them, or the defaults
    /// for an internal port.
    pub(crate) priority_maps: BTreeMap<PortId, SrClassPriorityMap>,
    /// Ports whose mqprio root could not be read: re-read on their next link change.
    pub(crate) unknown_priority_maps: BTreeSet<PortId>,
    /// PFC-enabled priorities, read when a port is first seen.
    pub(crate) pfc: BTreeMap<PortId, BTreeSet<SrClassPriority>>,
    /// When to re-read ports and VLANs after lost notifications.
    resync_at: Option<Duration>,
    /// When to re-read every member's mqprio root after lost TC notifications.
    tc_resync_at: Option<Duration>,
    pub(crate) events: Vec<PlatformEvent>,
}

impl LinuxBridge {
    /// Opens the kernel interfaces and finds the bridge; ports are read by [`Self::start`].
    ///
    /// # Errors
    /// `BridgeNotFound`, or a socket error.
    pub fn new(config: LinuxBridgeConfig) -> Result<Self> {
        let mut rtnl = RtnlSocket::new()?;
        let mut bridges = rtnl
            .links(AF_BRIDGE)?
            .into_iter()
            .filter(|l| l.is_bridge_self() && l.name == config.bridge_name);
        let (Some(bridge), None) = (bridges.next(), bridges.next()) else {
            return Err(Error::BridgeNotFound(config.bridge_name));
        };
        let devlink = Devlink::new()
            .inspect_err(|e| debug!("devlink unavailable: {e}"))
            .ok();
        let ptp = Ptp::new(
            config.pmc_uds_path.as_deref(),
            config.pmc_transport_specific,
        )?;
        let stp = StpMonitor::new(bridge.index().0, config.stp_poll_interval);
        let poller = Poller::new()?;
        ptp.register(&poller)?;
        if let Some(fd) = stp.fd() {
            poller.add(fd, Token::MSTP)?;
        }
        Ok(Self {
            config,
            rtnl,
            notifier: None,
            tc_notifier: None,
            devlink,
            devlink_ports: BTreeMap::new(),
            nft: None,
            ethtool: Ethtool::new()?,
            poller,
            bridge,
            ports: PortCache::default(),
            departed: BTreeMap::new(),
            registrations: BTreeSet::new(),
            rx: BTreeMap::new(),
            tx: BTreeMap::new(),
            next_rx_token: Token::FIRST_RX.0,
            stp,
            ptp,
            gptp: true,
            ingress: IngressQueues::default(),
            flower: BTreeMap::new(),
            priority_maps: BTreeMap::new(),
            unknown_priority_maps: BTreeSet::new(),
            pfc: BTreeMap::new(),
            resync_at: None,
            tc_resync_at: None,
            events: Vec::new(),
        })
    }

    #[must_use]
    pub fn config(&self) -> &LinuxBridgeConfig {
        &self.config
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.bridge.name
    }

    pub(crate) fn bridge_address(&self) -> [u8; 6] {
        self.bridge.address.unwrap_or_default()
    }

    pub(crate) fn poller(&self) -> &Poller {
        &self.poller
    }

    fn bridge_index(&self) -> IfIndex {
        self.bridge.index()
    }

    fn is_excluded(&self, name: &str) -> bool {
        self.config.port_exclusions.contains(name)
    }

    /// Whether a port is a virtual link to an end station on this host.
    pub(crate) fn is_internal(&self, port: PortId) -> bool {
        let index = crate::ports::ifindex(port);
        self.ports
            .member(index)
            .or_else(|| self.departed.get(&index))
            .is_some_and(|m| self.config.internal_ports.contains(&m.link.name))
    }

    /// A member's interface name, for logs.
    pub(crate) fn port_name_or_index(&self, index: IfIndex) -> String {
        self.ports
            .member(index)
            .or_else(|| self.departed.get(&index))
            .map_or_else(|| format!("ifindex {index}"), |m| m.link.name.clone())
    }

    /// Whether to track member ports' gPTP state; set before [`Self::start`].
    pub fn set_gptp_tracking(&mut self, enabled: bool) {
        self.gptp = enabled;
    }

    /// Subscribes to notifications, then reads the VLAN database, the TX queue counts and
    /// the member ports, each reported as a [`PlatformEvent::Port`].
    ///
    /// # Errors
    /// A netlink error.
    pub fn start(&mut self, now: Duration) -> Result<()> {
        let notifier = RtnlNotifier::with_groups(&[RTNLGRP_LINK, RTNLGRP_BRVLAN])?;
        self.poller.add(notifier.as_fd(), Token::NETLINK)?;
        self.notifier = Some(notifier);
        let tc_notifier = RtnlNotifier::with_groups(&[RTNLGRP_TC])?;
        self.poller.add(tc_notifier.as_fd(), Token::NETLINK_TC)?;
        self.tc_notifier = Some(tc_notifier);
        let dump = match self.rtnl.bridge_vlans() {
            Ok(dbs) => {
                self.ports.set_vlan_db(true);
                Some(vlan_dump(dbs))
            }
            Err(e) => {
                info!("VLAN DB dump failed, falling back to AF_BRIDGE info: {e}");
                None
            }
        };
        // AF_BRIDGE links omit IFLA_NUM_TX_QUEUES
        let links = self.rtnl.links(AF_UNSPEC)?;
        self.ports.seed_tx_queues(&links);
        self.refresh_devlink_ports();
        for link in self.rtnl.links(AF_BRIDGE)? {
            self.handle_link(now, link, true, dump.as_ref())?;
        }
        debug!(
            "bridge {}: TX queues per port: {:?}",
            self.name(),
            self.ports.min_tx_queue_count()
        );
        Ok(())
    }

    /// Re-reads devlink ports, which address the per-port AVB configuration.
    pub(crate) fn refresh_devlink_ports(&mut self) {
        let Some(devlink) = self.devlink.as_mut() else {
            return;
        };
        match devlink.ports() {
            Ok(ports) => {
                self.devlink_ports = ports
                    .into_iter()
                    .filter_map(|p| p.netdev_ifindex.map(|i| (i, p)))
                    .collect();
            }
            Err(e) => debug!("devlink port dump failed: {e}"),
        }
    }

    /// Events observed since the last call.
    pub fn take_events(&mut self) -> Vec<PlatformEvent> {
        std::mem::take(&mut self.events)
    }

    /// Drains both rtnetlink notification sockets; lost notifications are made up for
    /// by re-reading the kernel's state, retried until it succeeds.
    ///
    /// # Errors
    /// `BridgeRemoved`, or a notification socket error other than an overrun.
    pub fn handle_netlink(&mut self, now: Duration) -> Result<()> {
        let mut notifications = Vec::new();
        let links = self.notifier.as_mut().map(|n| n.recv(&mut notifications));
        let tc = self
            .tc_notifier
            .as_mut()
            .map(|n| n.recv(&mut notifications));
        for notification in notifications {
            match notification {
                Notification::NewLink(link) => self.handle_link(now, link, true, None)?,
                Notification::DelLink(link) => self.handle_link(now, link, false, None)?,
                Notification::NewQdisc(qdisc) => self.handle_qdisc(&qdisc, true),
                Notification::DelQdisc(qdisc) => self.handle_qdisc(&qdisc, false),
                Notification::NewVlan(db) => self.handle_vlan_db(&db, true),
                Notification::DelVlan(db) => self.handle_vlan_db(&db, false),
            }
        }
        match tc {
            Some(Err(e)) if e.is_overrun() => {
                warn!("netlink TC notifications lost; re-reading SR class queues");
                self.tc_resync_at = Some(now);
            }
            Some(Err(e)) => return Err(e.into()),
            _ => {}
        }
        match links {
            Some(Err(e)) if e.is_overrun() => {
                warn!("netlink link notifications lost; re-reading ports");
                self.resync_at = Some(now);
            }
            Some(Err(e)) => return Err(e.into()),
            _ => {}
        }
        self.run_resyncs(now)
    }

    fn handle_link(
        &mut self,
        now: Duration,
        link: Link,
        is_new: bool,
        dump: Option<&VlanDump>,
    ) -> Result<()> {
        let index = link.index();
        if index == self.bridge_index() {
            // the kernel announces the bridge's removal as an AF_UNSPEC RTM_DELLINK
            if is_new {
                self.update_bridge(&link);
            } else if link.header.family == AF_UNSPEC {
                return Err(Error::BridgeRemoved);
            }
        } else if is_new && link.master == Some(self.bridge_index()) {
            self.update_member(now, link, dump);
            if let Some(port) = self.ports.port(index) {
                self.events.push(PlatformEvent::Port(port));
            }
        } else if self.ports.is_member(index) {
            // deleted, or now enslaved elsewhere (or nowhere)
            self.remove_member(index);
        } else {
            debug!(
                "ignoring link {} ({index}): not a member or self",
                link.name
            );
        }
        Ok(())
    }

    /// The bridge's name and address (hence MSRP's System ID) may change.
    fn update_bridge(&mut self, link: &Link) {
        if !link.name.is_empty() && link.name != self.bridge.name {
            info!("bridge {} renamed {}", self.bridge.name, link.name);
            link.name.clone_into(&mut self.bridge.name);
        }
        if link.address.is_some() && link.address != self.bridge.address {
            debug!(
                "bridge {} address now {}",
                self.bridge.name,
                Eui48(link.address.unwrap_or_default())
            );
            self.bridge.address = link.address;
        }
    }

    /// Records a member's link; with `dump`, its VLANs are replaced from it.
    fn update_member(&mut self, now: Duration, link: Link, dump: Option<&VlanDump>) {
        let index = link.index();
        let name = link.name.clone();
        let mut settings = self.ethtool.link_settings(&name);
        let internal = self.config.internal_ports.contains(&name);
        // a virtual link may report no speed, and admission cannot work against none
        if internal && settings.speed == 0 {
            settings = LinkSettings::INTERNAL;
        }
        let is_new = self.ports.update_member(link, settings, !internal);
        self.departed.remove(&index);
        if self.ports.has_vlan_db() {
            match dump {
                Some(dump) => self
                    .ports
                    .set_vlans(index, dump.get(&index).map_or(&[], Vec::as_slice)),
                // its VLAN notifications may have preceded this one
                None if is_new => self.read_port_vlans(index),
                None => {}
            }
        }
        if is_new {
            let channels = self.ethtool.channels(&name).ok();
            self.ports.set_channels(index, channels);
            self.seed_avb_state(index);
        } else if self.unknown_priority_maps.contains(&port_id(index)) {
            self.refresh_priority_map(index, true);
        }
        if !self.is_excluded(&name) {
            self.open_sockets(index);
            self.stp.request(now, port_id(index));
            // a link change may follow a gPTP restart on the port: refresh it now
            // ptp4l has no port for a virtual link
            if self.gptp && !internal {
                self.ptp.track(now, port_id(index), &name);
            }
        }
    }

    fn read_port_vlans(&mut self, index: IfIndex) {
        match self.rtnl.bridge_vlans() {
            Ok(dbs) => {
                let entries = dbs.into_iter().find(|db| db.ifindex == index);
                let entries = entries.map(|db| db.entries).unwrap_or_default();
                self.ports.set_vlans(index, &entries);
            }
            Err(e) => warn!(
                "{}: VLAN DB dump failed, using AF_BRIDGE info: {e}",
                self.port_name_or_index(index)
            ),
        }
    }

    fn remove_member(&mut self, index: IfIndex) {
        self.close_rx(|rx| rx.port == index);
        self.tx.remove(&index);
        self.ptp.untrack(port_id(index));
        if let Some(member) = self.ports.remove_member(index) {
            debug!("{}: left bridge {}", member.link.name, self.bridge.name);
            self.departed.insert(index, member);
            self.events.push(PlatformEvent::PortRemoved(port_id(index)));
        }
    }

    /// The core has undone a removed port's configuration: forget it.
    pub fn port_removal_applied(&mut self, port: PortId) {
        let index = ifindex(port);
        if self.departed.remove(&index).is_some() && !self.ports.is_member(index) {
            self.forget_avb_state(port);
        }
    }

    fn handle_vlan_db(&mut self, db: &VlanDb, is_new: bool) {
        // a port's VLANs may precede its link: they are read when it joins
        if !self.ports.has_vlan_db() || !self.ports.apply_vlan_db(db, is_new) {
            return;
        }
        debug!(
            "VLAN {} on {}: {:?}",
            if is_new { "new" } else { "del" },
            self.port_name_or_index(db.ifindex),
            db.entries
        );
        if let Some(port) = self.ports.port(db.ifindex) {
            let id = port.id;
            self.events.push(PlatformEvent::Port(port));
            self.events.push(PlatformEvent::VlanRegistrationChanged(id));
        }
    }

    fn handle_qdisc(&mut self, qdisc: &Qdisc, is_new: bool) {
        let Some(mqprio) = qdisc.mqprio.as_ref() else {
            return;
        };
        // a joining port's root is read when it joins; an internal port's is not ours
        if qdisc.handle().major() != self.config.qdisc_handle
            || !self.ports.is_member(qdisc.ifindex())
            || self.is_internal(port_id(qdisc.ifindex()))
        {
            return;
        }
        let port = port_id(qdisc.ifindex());
        let map = sr_class_priority_map(mqprio);
        self.sr_class_qdisc_changed(port, &map, is_new);
        self.events
            .push(PlatformEvent::Msrp(MsrpEvent::SrClassPriorityMapChanged {
                port,
                map,
                removed: !is_new,
            }));
    }

    /// Runs any due re-read; a failed one is retried after [`RESYNC_RETRY`].
    fn run_resyncs(&mut self, now: Duration) -> Result<()> {
        if self.resync_at.is_some_and(|at| at <= now) {
            match self.resync(now) {
                Ok(()) => self.resync_at = None,
                Err(Error::BridgeRemoved) => return Err(Error::BridgeRemoved),
                Err(e) => {
                    warn!("re-reading ports failed, retrying: {e}");
                    self.resync_at = Some(now + RESYNC_RETRY);
                }
            }
        }
        if self.tc_resync_at.is_some_and(|at| at <= now) {
            self.tc_resync_at = if self.refresh_priority_maps() {
                None
            } else {
                warn!("re-reading SR class queues failed, retrying");
                Some(now + RESYNC_RETRY)
            };
        }
        Ok(())
    }

    /// Notifications were lost: rebuilds members and their VLANs from fresh dumps,
    /// reporting what changed, then re-reads the SR class queues.
    fn resync(&mut self, now: Duration) -> Result<()> {
        let dump = if self.ports.has_vlan_db() {
            Some(vlan_dump(self.rtnl.bridge_vlans()?))
        } else {
            None
        };
        let unspec = self.rtnl.links(AF_UNSPEC)?;
        let links = self.rtnl.links(AF_BRIDGE)?;
        let bridge = self.bridge_index();
        let Some(own) = unspec.iter().find(|l| l.index() == bridge) else {
            return Err(Error::BridgeRemoved);
        };
        self.update_bridge(own);
        self.ports.seed_tx_queues(&unspec);
        let members: Vec<Link> = links
            .into_iter()
            .filter(|l| l.master == Some(bridge) && l.index() != bridge)
            .collect();
        let present: BTreeSet<IfIndex> = members.iter().map(Link::index).collect();
        let gone: Vec<IfIndex> = self
            .ports
            .members()
            .map(|(i, _)| i)
            .filter(|i| !present.contains(i))
            .collect();
        for index in gone {
            self.remove_member(index);
        }
        for link in members {
            let index = link.index();
            let before = self.ports.port(index);
            self.update_member(now, link, dump.as_ref());
            let Some(after) = self.ports.port(index) else {
                continue;
            };
            let vlans_changed = before.as_ref().is_none_or(|b| {
                (&b.vlans, &b.dynamic_vlans, b.pvid)
                    != (&after.vlans, &after.dynamic_vlans, after.pvid)
            });
            if before.as_ref() != Some(&after) {
                self.events.push(PlatformEvent::Port(after));
            }
            if vlans_changed {
                self.events
                    .push(PlatformEvent::VlanRegistrationChanged(port_id(index)));
            }
        }
        self.tc_resync_at = Some(now);
        Ok(())
    }

    /// Opens the TX socket and any missing RX socket of a member; a failure is retried
    /// on the port's next link notification.
    fn open_sockets(&mut self, index: IfIndex) {
        let Some(member) = self.ports.member(index) else {
            return;
        };
        let name = member.link.name.clone();
        let mac = member.link.address.unwrap_or_default();
        if let Entry::Vacant(slot) = self.tx.entry(index) {
            match TxSocket::open(index.0) {
                Ok(socket) => {
                    slot.insert(socket);
                }
                Err(e) => error!("{name}: cannot open TX socket: {e}"),
            }
        }
        let registrations: Vec<Registration> = self.registrations.iter().copied().collect();
        for registration in registrations {
            if self
                .rx
                .values()
                .any(|rx| rx.port == index && rx.registration == registration)
            {
                continue;
            }
            if let Err(e) = self.open_rx(index, mac, registration) {
                error!(
                    "{name}: cannot receive {} ethertype {:#06x}: {e}",
                    Eui48(registration.0),
                    registration.1
                );
            }
        }
    }

    fn open_rx(
        &mut self,
        index: IfIndex,
        mac: [u8; 6],
        registration: Registration,
    ) -> io::Result<()> {
        let (group, ether_type) = registration;
        let socket = RxSocket::open(index.0, mac, group, ether_type)?;
        let token = Token(self.next_rx_token);
        self.poller.add(socket.as_fd(), token)?;
        self.next_rx_token += 1;
        debug!(
            "receiving {} ethertype {ether_type:#06x} on {}",
            Eui48(group),
            self.port_name_or_index(index)
        );
        self.rx.insert(
            token,
            Rx {
                port: index,
                registration,
                socket,
            },
        );
        Ok(())
    }

    fn close_rx(&mut self, matches: impl Fn(&Rx) -> bool) {
        let tokens: Vec<Token> = self
            .rx
            .iter()
            .filter(|(_, rx)| matches(rx))
            .map(|(&t, _)| t)
            .collect();
        for token in tokens {
            if let Some(rx) = self.rx.remove(&token) {
                let _ = self.poller.delete(rx.socket.as_fd());
            }
        }
    }

    /// Reads one frame from a receive socket. A link flap reports `ENETDOWN` once; the
    /// socket keeps its binding and resumes when the link returns, so errors are transient.
    pub fn recv(&self, token: Token, buf: &mut [u8]) -> Received {
        let Some(rx) = self.rx.get(&token) else {
            return Received::Closed;
        };
        match rx.socket.recv(buf) {
            Ok(n) => Received::Frame(port_id(rx.port), n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Received::Empty,
            Err(e) => {
                debug!("{}: receive: {e}", self.port_name_or_index(rx.port));
                Received::Empty
            }
        }
    }

    pub fn handle_stp_readable(&mut self, now: Duration) {
        let statuses = self.stp.handle_readable(now);
        self.push_stp(statuses);
    }

    pub fn handle_ptp_readable(&mut self, now: Duration, token: Token) {
        self.ptp.handle_readable(now, token);
        self.push_ptp_changes();
    }

    fn push_stp(&mut self, statuses: Vec<(PortId, StpPortStatus)>) {
        self.events.extend(
            statuses
                .into_iter()
                .map(|(port, status)| PlatformEvent::StpStatus(port, status)),
        );
    }

    fn push_ptp_changes(&mut self) {
        for change in self.ptp.cache.take_changes() {
            let event = match change {
                PtpChange::AsCapable(port) => MsrpEvent::AsCapableChanged(port),
                PtpChange::MeanLinkDelay(port) => MsrpEvent::PortLatencyChanged(port),
            };
            self.events.push(PlatformEvent::Msrp(event));
        }
    }

    /// Runs the PMC and mstpd timers, the STP poll and any due re-read of kernel state.
    ///
    /// # Errors
    /// `BridgeRemoved`, found by a re-read.
    pub fn handle_timeout(&mut self, now: Duration) -> Result<()> {
        self.ptp.handle_timeout(now);
        self.push_ptp_changes();
        let (ports, exclusions) = (&self.ports, &self.config.port_exclusions);
        let statuses = self.stp.handle_timeout(now, || {
            ports
                .members()
                .filter(|(_, m)| !exclusions.contains(&m.link.name))
                .map(|(i, _)| port_id(i))
                .collect()
        });
        self.push_stp(statuses);
        self.run_resyncs(now)
    }

    /// Sends the requests queued by cache queries since the last call.
    pub fn flush(&mut self, now: Duration) {
        self.ptp.flush(now, &self.poller);
        self.push_ptp_changes();
    }

    /// The earliest PMC, mstpd, STP poll or re-read deadline.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        [
            self.ptp.next_deadline(),
            self.stp.next_deadline(),
            self.resync_at,
            self.tc_resync_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Withdraws the gPTP subscription; sockets and the nftables table close on drop.
    pub fn shutdown(&mut self, now: Duration) {
        self.ptp.shutdown(now);
    }

    /// The link and TC notification sockets.
    #[cfg(test)]
    pub(crate) fn notifiers(
        &self,
    ) -> Option<(std::os::fd::BorrowedFd<'_>, std::os::fd::BorrowedFd<'_>)> {
        Some((
            self.notifier.as_ref()?.as_fd(),
            self.tc_notifier.as_ref()?.as_fd(),
        ))
    }

    /// Whether any cache still mentions the port.
    #[cfg(test)]
    pub(crate) fn mentions(&self, index: IfIndex) -> bool {
        let port = port_id(index);
        self.ports.mentions(index)
            || self.departed.contains_key(&index)
            || self.tx.contains_key(&index)
            || self.rx.values().any(|rx| rx.port == index)
            || self.priority_maps.contains_key(&port)
            || self.unknown_priority_maps.contains(&port)
            || self.pfc.contains_key(&port)
            || self.flower.contains_key(&port)
    }

    fn member_index(&self, port: &Port) -> Result<IfIndex> {
        let index = ifindex(port.id);
        if self.ports.is_member(index) {
            Ok(index)
        } else {
            Err(Error::PortNotFound(port.id))
        }
    }

    fn add_mac(
        &mut self,
        mac: Eui48,
        vid: Option<Vid>,
        state: MdbState,
        port: IfIndex,
    ) -> Result<()> {
        let bridge = self.bridge_index();
        if !mac.is_multicast() {
            return Ok(self.rtnl.add_fdb(bridge, port, mac.0)?);
        }
        match self.rtnl.add_mdb(bridge, port, mac.0, vid, state) {
            // kernels predating MDB_DYNAMIC_RESERVATION reject the state: install it permanent
            Err(e) if state == MdbState::DynamicReservation => {
                let name = self.port_name_or_index(port);
                debug!("dynamic reservation MDB entry for {mac} on {name}: {e}; using permanent");
                Ok(self
                    .rtnl
                    .add_mdb(bridge, port, mac.0, vid, MdbState::Permanent)?)
            }
            result => Ok(result?),
        }
    }

    fn del_mac(&mut self, mac: Eui48, vid: Option<Vid>, port: IfIndex) -> Result<()> {
        let bridge = self.bridge_index();
        if mac.is_multicast() {
            Ok(self.rtnl.del_mdb(bridge, port, mac.0, vid)?)
        } else {
            Ok(self.rtnl.del_fdb(bridge, port, mac.0, None)?)
        }
    }
}

fn vlan_dump(dbs: Vec<VlanDb>) -> VlanDump {
    dbs.into_iter().map(|db| (db.ifindex, db.entries)).collect()
}

fn vid(vlan: Vlan) -> Result<Vid> {
    Vid::try_from(vlan.vid()).map_err(|_| Error::InvalidArgument("VLAN id"))
}

impl Bridge for LinuxBridge {
    type Error = Error;

    fn tx(&mut self, port: &Port, packet: &Ieee802Packet) -> Result<()> {
        let socket = self
            .tx
            .get(&ifindex(port.id))
            .ok_or(Error::PortNotFound(port.id))?;
        let frame = packet.to_bytes();
        Ok(socket.send(packet.dest_mac_address.0, packet.ether_type, &frame)?)
    }

    fn register_group_address(&mut self, group: Eui48, ether_type: u16) -> Result<()> {
        if !group.is_link_local() && !group.is_mrp_application_group_address() {
            return Ok(());
        }
        self.registrations.insert((group.0, ether_type));
        let members: Vec<IfIndex> = self
            .ports
            .members()
            .filter(|(_, m)| !self.is_excluded(&m.link.name))
            .map(|(i, _)| i)
            .collect();
        for index in members {
            self.open_sockets(index);
        }
        Ok(())
    }

    fn deregister_group_address(&mut self, group: Eui48, ether_type: u16) -> Result<()> {
        let registration = (group.0, ether_type);
        self.registrations.remove(&registration);
        self.close_rx(|rx| rx.registration == registration);
        Ok(())
    }

    fn suppress_group_forwarding(&mut self, groups: &[Eui48]) {
        if !self.config.configure_nft_drop || groups.is_empty() {
            return;
        }
        let bridge = self.bridge.name.clone();
        let installed = NftDropTable::new(NFT_TABLE, NFT_CHAIN).and_then(|mut table| {
            for group in groups {
                table.add_drop(&bridge, group.0)?;
                debug!("installed nftables drop ({group}) on {bridge}");
            }
            Ok(table)
        });
        match installed {
            Ok(table) => self.nft = Some(table),
            Err(e) => error!("failed to install nftables MRP frame drop on {bridge}: {e}"),
        }
    }
}

impl MvrpBridge for LinuxBridge {
    fn register_vlan(&mut self, vlan: Vlan, port: &Port, is_static: bool) -> Result<()> {
        let index = self.member_index(port)?;
        let vid = vid(vlan)?;
        let mut flags = BridgeVlanFlags::empty();
        if !is_static {
            flags |= BridgeVlanFlags::DYNAMIC;
        }
        // keep untagged egress (not per spec, but spares a management VLAN)
        if self.ports.is_untagged(index, vid.get()) {
            flags |= BridgeVlanFlags::UNTAGGED;
        }
        if self.ports.pvid(index) == Some(vid.get()) {
            flags |= BridgeVlanFlags::PVID;
        }
        Ok(self.rtnl.add_bridge_vlan(index, vid, flags, false)?)
    }

    fn deregister_vlan(&mut self, vlan: Vlan, port: &Port) -> Result<()> {
        let index = self.member_index(port)?;
        Ok(self.rtnl.del_bridge_vlan(index, vid(vlan)?, false)?)
    }

    fn flush_dynamic_fdb(&mut self, vlan: Vlan, port: &Port) -> Result<()> {
        let index = self.member_index(port)?;
        // a port without an offloaded FDB reports EOPNOTSUPP after the bridge flush ran
        self.rtnl.flush_dynamic_fdb(index, Some(vid(vlan)?))?;
        Ok(())
    }
}

impl MmrpBridge for LinuxBridge {
    fn register_mac(
        &mut self,
        mac: Eui48,
        vlan: Option<Vlan>,
        flags: MmrpRegistrationFlags,
        ports: &[&Port],
    ) -> BTreeSet<PortId> {
        let state = if flags.contains(MmrpRegistrationFlags::DYNAMIC_RESERVATION) {
            MdbState::DynamicReservation
        } else {
            MdbState::Permanent
        };
        let mut programmed = BTreeSet::new();
        for port in ports {
            let result = self.member_index(port).and_then(|index| {
                let vid = vlan.map(vid).transpose()?;
                self.add_mac(mac, vid, state, index)
            });
            match result {
                Ok(()) => {
                    programmed.insert(port.id);
                }
                Err(e) => error!("failed to register MDB entry for {mac} on {port}: {e}"),
            }
        }
        programmed
    }

    fn deregister_mac(
        &mut self,
        mac: Eui48,
        vlan: Option<Vlan>,
        ports: &[&Port],
    ) -> BTreeSet<PortId> {
        let mut removed = BTreeSet::new();
        for port in ports {
            let result = self.member_index(port).and_then(|index| {
                let vid = vlan.map(vid).transpose()?;
                self.del_mac(mac, vid, index)
            });
            match result {
                Ok(()) => {
                    removed.insert(port.id);
                }
                Err(e) => error!("failed to deregister MDB entry for {mac} on {port}: {e}"),
            }
        }
        removed
    }

    fn register_service_requirement(
        &mut self,
        _requirement: MmrpServiceRequirement,
        _ports: &[&Port],
    ) -> Result<()> {
        Ok(())
    }

    fn deregister_service_requirement(
        &mut self,
        _requirement: MmrpServiceRequirement,
        _ports: &[&Port],
    ) -> Result<()> {
        Ok(())
    }
}
