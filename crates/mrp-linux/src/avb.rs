// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The kernel side of MSRP: SR class queues, shapers, admission filtering and the
//! per-port AVB queries. Policy (which classes, when) stays in the MSRP application.

use std::collections::{BTreeMap, BTreeSet};

use log::{debug, warn};
use mrp::Vlan;
use mrp::mmrp::{MmrpBridge, MmrpRegistrationFlags};
use mrp::model::{Port, PortId};
use mrp::msrp::cbs::CbsSlopes;
use mrp::msrp::{
    AVB_MAX_FRAME_SIZE, MsrpBridge, MsrpDataFrameParameters, MsrpSystemId, PortLatencyError,
    ReservationRole, SrClassId, SrClassPriority, SrClassPriorityMap, SrClassQueues,
    default_sr_class_priority_map, srp_port_tc_max_latency,
};
use netlink::{
    Cbs, DcbApp, DevlinkParamCmode, IfIndex, Mqprio, MqprioMode, MqprioShaper, TcHandle,
};

use crate::bridge::{LinuxBridge, MsrpEvent, PlatformEvent};
use crate::config::FilteringType;
use crate::error::{Error, Result};
use crate::ethtool::PauseParams;
use crate::ports::Member;

const IEEE_8021Q_MAX_PRIORITIES: usize = 8;
const DEFAULT_LEGACY_QUEUE_COUNT: u16 = 2;

/// The mqprio traffic class of an SR class: A is TC2, B is TC1, the rest best effort.
#[must_use]
pub fn traffic_class(class: SrClassId) -> u8 {
    match class {
        SrClassId::A => 2,
        SrClassId::B => 1,
        _ => 0,
    }
}

fn sr_class(traffic_class: u8) -> Option<SrClassId> {
    match traffic_class {
        2 => Some(SrClassId::A),
        1 => Some(SrClassId::B),
        _ => None,
    }
}

fn queue_index(queue: u32) -> Result<u16> {
    queue
        .checked_sub(1)
        .and_then(|q| u16::try_from(q).ok())
        .ok_or(Error::InvalidArgument("SR class queue"))
}

/// Count and first queue of the legacy (TC0) block; None selects mqprio's defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LegacyQueues {
    pub count: Option<u16>,
    pub offset: Option<u16>,
}

/// The queues no AVB class claims: below the AVB queues, or (i210) above them, sized by
/// the port's TX queue count.
///
/// # Errors
/// `EgressPortNotAvbCapable` if an inverted layout leaves no legacy queue.
pub fn legacy_queues(
    queues: &SrClassQueues,
    tx_queue_count: Option<u32>,
    force_avb_capable: bool,
) -> Result<LegacyQueues> {
    let mut avb: Vec<u16> = queues
        .iter()
        .filter(|(class, _)| traffic_class(**class) != 0)
        .map(|(_, &queue)| queue_index(queue))
        .collect::<Result<_>>()?;
    avb.sort_unstable();
    let (Some(&lowest), Some(&highest)) = (avb.first(), avb.last()) else {
        return Ok(LegacyQueues::default());
    };
    if lowest > 0 {
        return Ok(LegacyQueues {
            count: Some(lowest),
            offset: Some(0),
        });
    }
    let first_legacy = u32::from(highest) + 1;
    match tx_queue_count.unwrap_or(0) {
        n if n > first_legacy => Ok(LegacyQueues {
            count: u16::try_from(n - first_legacy).ok(),
            offset: u16::try_from(first_legacy).ok(),
        }),
        _ if force_avb_capable => Ok(LegacyQueues::default()),
        _ => Err(Error::EgressPortNotAvbCapable),
    }
}

/// PCP to traffic class for the SR classes.
fn priority_to_traffic_class(map: &SrClassPriorityMap) -> BTreeMap<u8, u8> {
    map.iter()
        .map(|(&class, &pcp)| (u8::from(pcp), traffic_class(class)))
        .collect()
}

/// PCP to 0-based queue as mv88e6xxx distributes it, matching [`mqprio`]'s layout:
/// SR class PCPs to their queues, the rest round-robin over the legacy queues.
///
/// # Errors
/// `InvalidArgument` for a queue outside 1..=256.
pub fn ieee_priority_map(
    map: &SrClassPriorityMap,
    queues: &SrClassQueues,
    legacy: LegacyQueues,
) -> Result<[u8; IEEE_8021Q_MAX_PRIORITIES]> {
    let to_tc = priority_to_traffic_class(map);
    let mut avb_offset = BTreeMap::new();
    for (&class, &queue) in queues {
        let tc = traffic_class(class);
        if tc != 0 {
            let index = u8::try_from(queue_index(queue)?)
                .map_err(|_| Error::InvalidArgument("SR class queue"))?;
            avb_offset.insert(tc, index);
        }
    }
    let base = usize::from(legacy.offset.unwrap_or(0));
    let legacy_count = usize::from(legacy.count.unwrap_or(DEFAULT_LEGACY_QUEUE_COUNT)).max(1);
    let legacy_frames = IEEE_8021Q_MAX_PRIORITIES.saturating_sub(map.len()).max(1);
    let frames_per_queue = legacy_frames.div_ceil(legacy_count).max(1);
    let base_u8 = u8::try_from(base).map_err(|_| Error::InvalidArgument("legacy queue offset"))?;
    let mut out = [0; IEEE_8021Q_MAX_PRIORITIES];
    let mut legacy_counter = 0;
    for (pcp, slot) in (0u8..).zip(out.iter_mut()) {
        let tc = to_tc.get(&pcp).copied().unwrap_or(0);
        *slot = if tc == 0 {
            let queue = base + legacy_counter / frames_per_queue;
            legacy_counter += 1;
            u8::try_from(queue).map_err(|_| Error::InvalidArgument("legacy queue"))?
        } else {
            avb_offset.get(&tc).copied().unwrap_or(base_u8)
        };
    }
    Ok(out)
}

/// The ingress PCP to queue map as DCB APP entries (PCP selector, DEI clear), in PCP order.
///
/// # Errors
/// As [`ieee_priority_map`].
pub fn ingress_dcb_apps(
    map: &SrClassPriorityMap,
    queues: &SrClassQueues,
    legacy: LegacyQueues,
) -> Result<Vec<DcbApp>> {
    let priorities = ieee_priority_map(map, queues, legacy)?;
    Ok((0u8..)
        .zip(priorities)
        .map(|(pcp, queue)| DcbApp::pcp(pcp, queue))
        .collect())
}

/// The DCB-mode, hardware-offloaded mqprio for the SR classes: TC0 legacy, one queue per class.
///
/// # Errors
/// `InvalidArgument` for a queue of 0 or an unencodable layout.
pub fn mqprio(
    map: &SrClassPriorityMap,
    queues: &SrClassQueues,
    legacy: LegacyQueues,
) -> Result<Mqprio> {
    let classes = map.len();
    let mut layout = vec![(1u16, 0u16); classes + 1];
    layout[0] = (
        legacy.count.unwrap_or(DEFAULT_LEGACY_QUEUE_COUNT),
        legacy.offset.unwrap_or(0),
    );
    for class in map.keys() {
        let tc = usize::from(traffic_class(*class));
        if let (true, Some(slot), Some(&queue)) = (tc != 0, layout.get_mut(tc), queues.get(class)) {
            slot.1 = queue_index(queue)?;
        }
    }
    let num_tc = u8::try_from(classes + 1).map_err(|_| Error::InvalidArgument("SR classes"))?;
    Ok(
        Mqprio::new(num_tc, priority_to_traffic_class(map), &layout, true)?
            .mode(MqprioMode::Dcb)
            .shaper(MqprioShaper::Dcb),
    )
}

/// The SR class PCPs an mqprio qdisc implies; the lowest PCP wins a class.
#[must_use]
pub fn sr_class_priority_map(mqprio: &Mqprio) -> SrClassPriorityMap {
    let mut map = SrClassPriorityMap::new();
    for (up, &tc) in (0u8..).zip(&mqprio.prio_tc_map) {
        if let Some(class) = sr_class(tc) {
            map.entry(class)
                .or_insert_with(|| SrClassPriority::try_from(up).unwrap_or(SrClassPriority::Be));
        }
    }
    map
}

/// Flower preference of a class's un-reserved-frame drop rule.
#[must_use]
pub fn flower_drop_priority(class: SrClassId) -> u16 {
    0xB000 | u16::from(u8::from(class))
}

/// Flower preference of a class's priority-regeneration rule.
#[must_use]
pub fn flower_regen_priority(class: SrClassId) -> u16 {
    0xC000 | u16::from(u8::from(class))
}

/// What to do to the ingress DCB APP table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngressPlan {
    /// The map is switch-global and already holds every entry: nothing to do.
    Global,
    /// Delete `stale`, then add `missing` (`dcb app replace` semantics).
    Apply {
        stale: Vec<DcbApp>,
        missing: Vec<DcbApp>,
    },
}

/// A later port already showing the full desired set means the switch mirrors one global map.
#[must_use]
pub fn plan_ingress(current: &[DcbApp], desired: &[DcbApp], first_port: bool) -> IngressPlan {
    if !first_port && desired.iter().all(|a| current.contains(a)) {
        return IngressPlan::Global;
    }
    IngressPlan::Apply {
        stale: current
            .iter()
            .filter(|a| !desired.contains(a))
            .copied()
            .collect(),
        missing: desired
            .iter()
            .filter(|a| !current.contains(a))
            .copied()
            .collect(),
    }
}

/// mv88e6xxx `PORT_AVB_CFG` admission mode (datasheet names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarvellAvbMode {
    Legacy = 0x0000,
    Standard = 0x4000,
    Enhanced = 0x8000,
    Secure = 0xC000,
}

/// mv88e6xxx per-port AVB configuration, written as the `avb_cfg` devlink parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarvellAvbPortConfig {
    pub mode: MarvellAvbMode,
    pub filter_bad_avb: bool,
}

impl MarvellAvbPortConfig {
    pub const AVB_OVERRIDE: u16 = 0x2000;
    pub const FILTER_BAD_AVB: u16 = 0x1000;
    pub const AVB_TUNNEL: u16 = 0x0800;
    /// 6341 only: also keep bad-AVB frames off non-AVB egress ports.
    pub const DISCARD_BAD_AVB: u16 = 0x0400;

    #[must_use]
    pub fn raw(self) -> u16 {
        let flags = if self.filter_bad_avb {
            Self::FILTER_BAD_AVB
        } else {
            0
        };
        self.mode as u16 | flags
    }
}

/// The ingress-map ports and whether the switch shares one map across them.
#[derive(Debug, Default)]
pub(crate) struct IngressQueues {
    ports: BTreeSet<PortId>,
    global: bool,
}

/// The classes with flower rules installed on a port.
#[derive(Debug, Clone, Default)]
pub(crate) struct FlowerClasses {
    filter: BTreeSet<SrClassId>,
    regenerate: BTreeSet<SrClassId>,
}

impl FlowerClasses {
    fn is_empty(&self) -> bool {
        self.filter.is_empty() && self.regenerate.is_empty()
    }
}

/// A member port is AVB capable when its frames fit the latency bound and its link
/// can carry SR classes: running, full duplex, at least 100 Mb/s and enough queues.
fn is_avb_capable(member: &Member, tx_queue_count: Option<u32>) -> bool {
    if u64::from(member.link.mtu) > AVB_MAX_FRAME_SIZE || !member.link.is_running() {
        return false;
    }
    if !member.settings.is_full_duplex() || member.settings.speed < 100 {
        return false;
    }
    // a DSA port lacks GCHANNELS: use the netlink count, and assume capable if unknown
    match member.channels {
        Some(c) => c.tx > 2 || c.combined > 2,
        None => tx_queue_count.is_none_or(|n| n > 2),
    }
}

/// The interface no longer exists.
fn is_gone(e: &netlink::Error) -> bool {
    e.errno() == Some(libc::ENODEV)
}

/// A stream's destination VLAN for the MDB; VID 0 (priority-tagged) installs VLAN-less.
fn stream_vlan(destination: MsrpDataFrameParameters) -> Option<Vlan> {
    let vlan = destination.vlan_identifier;
    (vlan.vid() != 0).then_some(vlan)
}

impl LinuxBridge {
    fn avb_member(&self, port: PortId) -> Result<(IfIndex, &Member)> {
        let index = crate::ports::ifindex(port);
        self.ports
            .member(index)
            .map(|m| (index, m))
            .ok_or(Error::PortNotFound(port))
    }

    fn is_departed(&self, port: PortId) -> bool {
        self.departed.contains_key(&crate::ports::ifindex(port))
    }

    fn port_name(&self, port: PortId) -> Result<String> {
        self.avb_member(port).map(|(_, m)| m.link.name.clone())
    }

    fn mqprio_handle(&self) -> TcHandle {
        TcHandle::new(self.config.qdisc_handle, 0)
    }

    fn legacy_queues(
        &self,
        index: IfIndex,
        queues: &SrClassQueues,
        force_avb_capable: bool,
    ) -> Result<LegacyQueues> {
        legacy_queues(queues, self.ports.tx_queue_count(index), force_avb_capable)
    }

    /// The configured admission-control mechanism, if any.
    #[must_use]
    pub fn filtering_type(&self) -> Option<FilteringType> {
        self.config.filtering
    }

    /// Reads a new member's SR class mqprio root and PFC state, which notifications and
    /// our own (un)configuration keep current afterwards.
    pub(crate) fn seed_avb_state(&mut self, index: IfIndex) {
        let port = crate::ports::port_id(index);
        if self.is_internal(port) {
            // no qdisc to read: the SR classes keep their default priorities
            self.priority_maps
                .insert(port, default_sr_class_priority_map());
            return;
        }
        self.refresh_priority_map(index, false);
        let pfc = self.read_pfc_enabled_priorities(port);
        self.pfc.insert(port, pfc);
    }

    /// Re-reads a port's mqprio root, reporting a change if `report`; false on failure,
    /// which leaves the map unknown until the next re-read.
    pub(crate) fn refresh_priority_map(&mut self, index: IfIndex, report: bool) -> bool {
        let port = crate::ports::port_id(index);
        let map = match self.read_sr_class_priority_map(index) {
            Ok(map) => map,
            Err(e) => {
                let name = self.port_name_or_index(index);
                warn!("{name}: qdisc dump failed: {e}");
                self.unknown_priority_maps.insert(port);
                return false;
            }
        };
        self.unknown_priority_maps.remove(&port);
        let previous = match &map {
            Some(map) => self.priority_maps.insert(port, map.clone()),
            None => self.priority_maps.remove(&port),
        };
        if report && previous != map {
            let removed = map.is_none();
            if let Some(map) = map.or(previous) {
                self.events
                    .push(PlatformEvent::Msrp(MsrpEvent::SrClassPriorityMapChanged {
                        port,
                        map,
                        removed,
                    }));
            }
        }
        true
    }

    /// Re-reads every member's mqprio root; false if any read failed.
    pub(crate) fn refresh_priority_maps(&mut self) -> bool {
        let members: Vec<IfIndex> = self
            .ports
            .members()
            .map(|(i, _)| i)
            .filter(|&i| !self.is_internal(crate::ports::port_id(i)))
            .collect();
        let mut ok = true;
        for index in members {
            ok &= self.refresh_priority_map(index, true);
        }
        ok
    }

    pub(crate) fn forget_avb_state(&mut self, port: PortId) {
        self.priority_maps.remove(&port);
        self.unknown_priority_maps.remove(&port);
        self.pfc.remove(&port);
        self.flower.remove(&port);
        self.ingress.ports.remove(&port);
    }

    /// An SR class mqprio root qdisc of ours appeared or went away.
    pub(crate) fn sr_class_qdisc_changed(
        &mut self,
        port: PortId,
        map: &SrClassPriorityMap,
        is_new: bool,
    ) {
        self.unknown_priority_maps.remove(&port);
        if is_new {
            self.priority_maps.insert(port, map.clone());
        } else {
            self.priority_maps.remove(&port);
        }
    }

    /// The SR class PCPs of the port's mqprio root, if it is ours.
    fn read_sr_class_priority_map(&mut self, index: IfIndex) -> Result<Option<SrClassPriorityMap>> {
        let qdiscs = self.rtnl.qdiscs(index)?;
        let Some(qdisc) = qdiscs.iter().find(|q| q.mqprio.is_some()) else {
            return Ok(None);
        };
        if qdisc.handle().major() != self.config.qdisc_handle {
            return Ok(None);
        }
        Ok(qdisc.mqprio.as_ref().map(sr_class_priority_map))
    }

    /// Priorities with PFC enabled (`ieee_pfc.pfc_en`); none when DCB is unavailable.
    fn read_pfc_enabled_priorities(&mut self, port: PortId) -> BTreeSet<SrClassPriority> {
        let Ok(name) = self.port_name(port) else {
            return BTreeSet::new();
        };
        let Ok(dcb) = self.rtnl.dcb_ieee(&name) else {
            return BTreeSet::new();
        };
        (0u8..8)
            .filter(|p| dcb.pfc_enabled & (1 << p) != 0)
            .map(SrClassPriority::from_bits)
            .collect()
    }

    /// Per-port admission control: `require_ingress_fdb_entry` selects the secure mode;
    /// `filter` drops and `regenerate` re-prioritises un-reserved SR frames of those classes.
    fn configure_filtering(
        &mut self,
        port: PortId,
        require_ingress_fdb_entry: bool,
        filter: &BTreeSet<SrClassId>,
        regenerate: &BTreeSet<SrClassId>,
    ) -> Result<()> {
        match self.config.filtering {
            None => Err(Error::NotSupported),
            Some(FilteringType::Marvell) => {
                // a single per-port bit: set only if every class the port carries is filtered
                let supported: BTreeSet<SrClassId> = self
                    .priority_maps
                    .get(&port)
                    .map(|m| m.keys().copied().collect())
                    .unwrap_or_default();
                let config = MarvellAvbPortConfig {
                    mode: if require_ingress_fdb_entry {
                        MarvellAvbMode::Secure
                    } else {
                        MarvellAvbMode::Enhanced
                    },
                    filter_bad_avb: !supported.is_empty() && supported.is_subset(filter),
                };
                self.set_avb_port_config(port, config)
            }
            Some(FilteringType::TcFlower) => self.configure_flower(port, filter, regenerate),
        }
    }

    fn unconfigure_filtering(&mut self, port: PortId) -> Result<()> {
        match self.config.filtering {
            None => Err(Error::NotSupported),
            Some(FilteringType::Marvell) => {
                let legacy = MarvellAvbPortConfig {
                    mode: MarvellAvbMode::Legacy,
                    filter_bad_avb: false,
                };
                match self.set_avb_port_config(port, legacy) {
                    // a removed interface took its devlink port with it
                    Err(Error::PortNotFound(_)) if self.is_departed(port) => Ok(()),
                    result => result,
                }
            }
            Some(FilteringType::TcFlower) => {
                // removing clsact tears down every ingress rule at once
                if self.flower.get(&port).is_some_and(|c| !c.is_empty()) {
                    let _ = self.rtnl.del_clsact(crate::ports::ifindex(port));
                }
                self.flower.remove(&port);
                Ok(())
            }
        }
    }

    fn set_avb_port_config(&mut self, port: PortId, config: MarvellAvbPortConfig) -> Result<()> {
        let index = crate::ports::ifindex(port);
        if self.devlink.is_none() {
            return Err(Error::NotSupported);
        }
        if !self.devlink_ports.contains_key(&index) {
            self.refresh_devlink_ports();
        }
        let name = self.port_name_or_index(index);
        let (Some(devlink), Some(dlport)) = (self.devlink.as_mut(), self.devlink_ports.get(&index))
        else {
            return Err(Error::PortNotFound(port));
        };
        debug!(
            "{name} AVB mode -> {:?} (avb_cfg {:#x})",
            config.mode,
            config.raw()
        );
        Ok(devlink.set_port_param_u16(
            dlport,
            "avb_cfg",
            config.raw(),
            DevlinkParamCmode::Runtime,
        )?)
    }

    /// Adds and removes flower rules against the recorded classes; after a partial failure
    /// a re-apply meets `EEXIST` for the rules already added.
    fn configure_flower(
        &mut self,
        port: PortId,
        filter: &BTreeSet<SrClassId>,
        regenerate: &BTreeSet<SrClassId>,
    ) -> Result<()> {
        let (index, _) = self.avb_member(port)?;
        let priorities = self.priority_maps.get(&port).cloned().unwrap_or_default();
        let current = self.flower.get(&port).cloned().unwrap_or_default();
        if !(filter.is_empty() && regenerate.is_empty()) && current.is_empty() {
            self.rtnl.add_clsact(index)?;
        }
        for class in filter.difference(&current.filter) {
            if let Some(&pcp) = priorities.get(class) {
                let pref = flower_drop_priority(*class);
                self.rtnl
                    .add_flower_reservation_drop(index, u8::from(pcp), pref)?;
            }
        }
        for class in current.filter.difference(filter) {
            let _ = self.rtnl.del_flower(index, flower_drop_priority(*class));
        }
        for class in regenerate.difference(&current.regenerate) {
            if let Some(&pcp) = priorities.get(class) {
                let pref = flower_regen_priority(*class);
                self.rtnl
                    .add_flower_priority_regen(index, u8::from(pcp), pref)?;
            }
        }
        for class in current.regenerate.difference(regenerate) {
            let _ = self.rtnl.del_flower(index, flower_regen_priority(*class));
        }
        self.flower.insert(
            port,
            FlowerClasses {
                filter: filter.clone(),
                regenerate: regenerate.clone(),
            },
        );
        Ok(())
    }

    /// The port's TX queue count, if known.
    #[must_use]
    pub fn port_tx_queue_count(&self, port: PortId) -> Option<u32> {
        self.ports.tx_queue_count(crate::ports::ifindex(port))
    }
}

/// The per-hop latency terms in ns from a PTP meanLinkDelay (ns scaled by 2^16); a
/// negative delay is not yet measured.
fn tc_max_latency(mean_link_delay: Option<i64>, speed_mbps: u32) -> Option<i64> {
    let delay = mean_link_delay.filter(|&d| d >= 0)?;
    let speed = u64::from(speed_mbps) * 1000;
    Some(srp_port_tc_max_latency(
        delay >> 16,
        speed,
        AVB_MAX_FRAME_SIZE,
    ))
}

impl MsrpBridge for LinuxBridge {
    fn configure_sr_class_filtering(
        &mut self,
        port: &Port,
        require_ingress_reservation: bool,
        filter: &BTreeSet<SrClassId>,
        regenerate: &BTreeSet<SrClassId>,
    ) -> Result<()> {
        if self.is_internal(port.id) {
            return Ok(());
        }
        self.configure_filtering(port.id, require_ingress_reservation, filter, regenerate)
    }

    fn unconfigure_sr_class_filtering(&mut self, port: &Port) -> Result<()> {
        if self.is_internal(port.id) {
            return Ok(());
        }
        self.unconfigure_filtering(port.id)
    }

    /// Installs the SR class mqprio root qdisc.
    fn configure_egress_queues(
        &mut self,
        port: &Port,
        priorities: &SrClassPriorityMap,
        queues: &SrClassQueues,
        force_avb_capable: bool,
    ) -> Result<()> {
        if self.is_internal(port.id) {
            // a virtual link has no queues: only the priorities are recorded
            self.priority_maps.insert(port.id, priorities.clone());
            return Ok(());
        }
        let (index, _) = self.avb_member(port.id)?;
        let legacy = self.legacy_queues(index, queues, force_avb_capable)?;
        let mqprio = mqprio(priorities, queues, legacy)?;
        debug!(
            "mqprio on port {port}: queues {queues:?} priomap {:?} TC0 {legacy:?}",
            &mqprio.prio_tc_map[..IEEE_8021Q_MAX_PRIORITIES]
        );
        let handle = self.mqprio_handle();
        self.rtnl
            .add_mqprio(index, handle, TcHandle::ROOT, &mqprio)?;
        self.priority_maps
            .insert(port.id, sr_class_priority_map(&mqprio));
        Ok(())
    }

    /// Also undoes a port that has just left the bridge, or whose interface is gone.
    fn unconfigure_egress_queues(&mut self, port: &Port) -> Result<()> {
        if self.is_internal(port.id) {
            return Ok(());
        }
        let index = crate::ports::ifindex(port.id);
        let handle = self.mqprio_handle();
        match self.rtnl.del_mqprio(index, handle, TcHandle::ROOT) {
            Err(e) if !is_gone(&e) => return Err(e.into()),
            _ => {}
        }
        self.priority_maps.remove(&port.id);
        Ok(())
    }

    /// Reconciles the port's ingress PCP to queue map with the egress layout.
    fn configure_ingress_queues(
        &mut self,
        port: &Port,
        priorities: &SrClassPriorityMap,
        queues: &SrClassQueues,
        force_avb_capable: bool,
    ) -> Result<()> {
        if self.is_internal(port.id) {
            return Ok(());
        }
        let (index, member) = self.avb_member(port.id)?;
        let name = member.link.name.clone();
        let legacy = self.legacy_queues(index, queues, force_avb_capable)?;
        let apps = ingress_dcb_apps(priorities, queues, legacy)?;
        debug!("ingress PCP map on {name}: {apps:?}");
        let first_port = self.ingress.ports.is_empty();
        self.ingress.ports.insert(port.id);
        if self.ingress.global {
            return Ok(());
        }
        let current: Vec<DcbApp> = self
            .rtnl
            .dcb_ieee(&name)
            .map(|dcb| dcb.apps)
            .unwrap_or_default()
            .into_iter()
            .filter(DcbApp::is_pcp)
            .collect();
        match plan_ingress(&current, &apps, first_port) {
            IngressPlan::Global => self.ingress.global = true,
            IngressPlan::Apply { stale, missing } => {
                if !stale.is_empty() {
                    let _ = self.rtnl.del_dcb_apps(&name, &stale);
                }
                if !missing.is_empty() {
                    match self.rtnl.add_dcb_apps(&name, &missing) {
                        // entries already mirrored from another port: the map is global
                        Err(e) if e.is_exists() => self.ingress.global = true,
                        result => result?,
                    }
                }
            }
        }
        Ok(())
    }

    /// A global map is torn down only when its last port leaves.
    fn unconfigure_ingress_queues(
        &mut self,
        port: &Port,
        priorities: &SrClassPriorityMap,
        queues: &SrClassQueues,
        force_avb_capable: bool,
    ) -> Result<()> {
        if !self.ingress.ports.remove(&port.id) {
            return Ok(());
        }
        if self.ingress.global && !self.ingress.ports.is_empty() {
            return Ok(());
        }
        let index = crate::ports::ifindex(port.id);
        let legacy = self.legacy_queues(index, queues, force_avb_capable)?;
        let apps = ingress_dcb_apps(priorities, queues, legacy)?;
        match self.rtnl.del_dcb_apps(&port.name, &apps) {
            Err(e) if e.is_not_found() || is_gone(&e) => Ok(()),
            result => Ok(result?),
        }
    }

    /// The shaper on a 1-based queue of the mqprio root.
    fn set_credit_based_shaper(
        &mut self,
        port: &Port,
        queue: u32,
        slopes: &CbsSlopes,
    ) -> Result<()> {
        if self.is_internal(port.id) {
            // a virtual link has no rate to protect: streams toward the host go unshaped
            return Ok(());
        }
        let (index, _) = self.avb_member(port.id)?;
        let minor = u16::try_from(queue).map_err(|_| Error::InvalidArgument("queue"))?;
        let parent = TcHandle::new(self.config.qdisc_handle, minor);
        let result = if slopes.hi_credit == 0 && slopes.lo_credit == 0 && slopes.idle_slope == 0 {
            self.rtnl.remove_cbs(index, TcHandle::UNSPEC, parent)
        } else {
            let value = |v: i64| i32::try_from(v).map_err(|_| Error::InvalidArgument("CBS value"));
            let cbs = Cbs {
                offload: true,
                hicredit: value(slopes.hi_credit)?,
                locredit: value(slopes.lo_credit)?,
                idleslope: value(slopes.idle_slope)?,
                sendslope: value(slopes.send_slope)?,
            };
            self.rtnl.add_cbs(index, TcHandle::UNSPEC, parent, cbs)
        };
        result.map_err(|e| {
            debug!("CBS on port {port} parent {parent} {slopes:?} failed: {e}");
            e.into()
        })
    }

    /// Both roles install the same dynamic-reservation entry.
    fn reserve_stream(
        &mut self,
        destination: &MsrpDataFrameParameters,
        _role: ReservationRole,
        ports: &[&Port],
    ) -> BTreeSet<PortId> {
        self.register_mac(
            destination.destination_address,
            stream_vlan(*destination),
            MmrpRegistrationFlags::DYNAMIC_RESERVATION,
            ports,
        )
    }

    fn release_stream(&mut self, destination: &MsrpDataFrameParameters, ports: &[&Port]) {
        self.deregister_mac(
            destination.destination_address,
            stream_vlan(*destination),
            ports,
        );
    }

    /// 802.3x PAUSE on or off; skipped when already so, as applying it flaps the link.
    fn set_flow_control(&mut self, port: &Port, enabled: bool) -> Result<()> {
        if self.is_internal(port.id) {
            return Ok(());
        }
        let name = self.port_name(port.id)?;
        let want = PauseParams {
            autoneg: enabled,
            rx_pause: enabled,
            tx_pause: enabled,
        };
        if self.ethtool.pause(&name).ok() == Some(want) {
            return Ok(());
        }
        match self.ethtool.set_pause(&name, want) {
            Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => Err(Error::NotSupported),
            result => Ok(result?),
        }
    }

    fn sr_class_priority_map(&self, port: &Port) -> Option<SrClassPriorityMap> {
        self.priority_maps.get(&port.id).cloned()
    }

    /// The lowest TX queue count across member ports: SR class queues are switch-wide.
    fn tx_queue_count(&self) -> Option<u32> {
        self.ports.min_tx_queue_count()
    }

    /// The bridge's System ID (priority 0x8000 and base MAC) for Talker Failed (35.2.2.8.7).
    fn system_id(&self) -> MsrpSystemId {
        let mac = mrp::Eui48(self.bridge_address());
        MsrpSystemId(0x8000_0000_0000_0000 | u64::from(mac))
    }

    /// A removed port answers from its last-known link until the core has undone it.
    fn is_avb_capable(&self, port: &Port) -> bool {
        let index = crate::ports::ifindex(port.id);
        let internal = self.is_internal(port.id);
        self.ports
            .member(index)
            .or_else(|| self.departed.get(&index))
            .is_some_and(|m| {
                // a virtual link only has to be up: it has no queues or duplex to judge
                if internal {
                    m.link.is_running()
                } else {
                    is_avb_capable(m, self.ports.tx_queue_count(index))
                }
            })
    }

    fn as_capable(&self, port: &Port) -> Option<bool> {
        self.ptp.cache.as_capable(port.id)
    }

    fn notifies_as_capable(&self, port: &Port) -> bool {
        self.ptp.cache.notifies_as_capable(port.id)
    }

    /// The same for every SR class; NotReady until gPTP has a usable meanLinkDelay.
    fn port_tc_max_latency(
        &self,
        port: &Port,
        _priority: SrClassPriority,
    ) -> std::result::Result<i64, PortLatencyError<Error>> {
        if self.is_internal(port.id) {
            // no wire and no gPTP port: the hop adds nothing
            return Ok(0);
        }
        let (_, member) = self.avb_member(port.id).map_err(PortLatencyError::Failed)?;
        tc_max_latency(
            self.ptp.cache.mean_link_delay(port.id),
            member.settings.speed,
        )
        .ok_or(PortLatencyError::NotReady)
    }

    fn pfc_enabled_priorities(&self, port: &Port) -> BTreeSet<SrClassPriority> {
        self.pfc.get(&port.id).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ethtool::{Channels, DUPLEX_FULL, LinkSettings};
    use netlink::Link;
    use netlink::rtnl::link::{IFF_RUNNING, IFF_UP};

    fn default_map() -> SrClassPriorityMap {
        [
            (SrClassId::A, SrClassPriority::Ca),
            (SrClassId::B, SrClassPriority::Ee),
        ]
        .into()
    }

    fn queues(a: u32, b: u32) -> SrClassQueues {
        [(SrClassId::A, a), (SrClassId::B, b)].into()
    }

    #[test]
    fn legacy_queue_layouts() {
        // AVB classes on the top queues: legacy is [0, lowest)
        assert_eq!(
            legacy_queues(&queues(4, 3), None, false).unwrap(),
            LegacyQueues {
                count: Some(2),
                offset: Some(0)
            }
        );
        // inverted (i210): legacy follows the AVB queues
        assert_eq!(
            legacy_queues(&queues(1, 2), Some(4), false).unwrap(),
            LegacyQueues {
                count: Some(2),
                offset: Some(2)
            }
        );
        assert!(matches!(
            legacy_queues(&queues(1, 2), Some(2), false),
            Err(Error::EgressPortNotAvbCapable)
        ));
        assert_eq!(
            legacy_queues(&queues(1, 2), Some(2), true).unwrap(),
            LegacyQueues::default()
        );
        assert_eq!(
            legacy_queues(&SrClassQueues::new(), None, false).unwrap(),
            LegacyQueues::default()
        );
        assert!(legacy_queues(&queues(0, 3), None, false).is_err());
    }

    #[test]
    fn mqprio_default_layout() {
        let legacy = legacy_queues(&queues(4, 3), None, false).unwrap();
        let m = mqprio(&default_map(), &queues(4, 3), legacy).unwrap();
        assert_eq!(m.num_tc, 3);
        assert_eq!(&m.prio_tc_map[..8], &[0, 0, 1, 2, 0, 0, 0, 0]);
        assert_eq!(&m.count[..3], &[2, 1, 1]);
        assert_eq!(&m.offset[..3], &[0, 2, 3]);
        assert!(m.hw);
        assert_eq!(
            (m.mode, m.shaper),
            (Some(MqprioMode::Dcb), Some(MqprioShaper::Dcb))
        );
        assert_eq!(sr_class_priority_map(&m), default_map());
    }

    #[test]
    fn mqprio_inverted_and_forced_layouts() {
        let legacy = legacy_queues(&queues(1, 2), Some(4), false).unwrap();
        let m = mqprio(&default_map(), &queues(1, 2), legacy).unwrap();
        assert_eq!(&m.count[..3], &[2, 1, 1]);
        assert_eq!(&m.offset[..3], &[2, 1, 0]);
        let m = mqprio(&default_map(), &queues(1, 2), LegacyQueues::default()).unwrap();
        assert_eq!(&m.offset[..3], &[0, 1, 0]);
    }

    #[test]
    fn ieee_priority_maps() {
        let legacy = legacy_queues(&queues(4, 3), None, false).unwrap();
        let map = ieee_priority_map(&default_map(), &queues(4, 3), legacy).unwrap();
        assert_eq!(map, [0, 0, 2, 3, 0, 1, 1, 1]);
        let legacy = legacy_queues(&queues(1, 2), Some(4), false).unwrap();
        let map = ieee_priority_map(&default_map(), &queues(1, 2), legacy).unwrap();
        assert_eq!(map, [2, 2, 1, 0, 2, 3, 3, 3]);
        let apps = ingress_dcb_apps(&default_map(), &queues(4, 3), LegacyQueues::default());
        let apps = apps.unwrap();
        assert_eq!(apps.len(), 8);
        assert_eq!(apps[3], DcbApp::pcp(3, 3));
        assert!(apps.iter().all(DcbApp::is_pcp));
    }

    #[test]
    fn ingress_reconcile() {
        let desired = vec![DcbApp::pcp(0, 0), DcbApp::pcp(3, 3)];
        let stale = DcbApp::pcp(3, 1);
        // first port: replace the stale entry, add the missing ones
        assert_eq!(
            plan_ingress(&[DcbApp::pcp(0, 0), stale], &desired, true),
            IngressPlan::Apply {
                stale: vec![stale],
                missing: vec![DcbApp::pcp(3, 3)]
            }
        );
        // a later port mirroring the full set: the map is global
        assert_eq!(plan_ingress(&desired, &desired, false), IngressPlan::Global);
        // the first port is programmed even if the set is already present
        assert_eq!(
            plan_ingress(&desired, &desired, true),
            IngressPlan::Apply {
                stale: vec![],
                missing: vec![]
            }
        );
        // a later, empty per-port map is programmed individually
        assert_eq!(
            plan_ingress(&[], &desired, false),
            IngressPlan::Apply {
                stale: vec![],
                missing: desired.clone()
            }
        );
    }

    #[test]
    fn filter_priorities_and_avb_cfg() {
        assert_eq!(flower_drop_priority(SrClassId::A), 0xB006);
        assert_eq!(flower_regen_priority(SrClassId::B), 0xC005);
        let secure = MarvellAvbPortConfig {
            mode: MarvellAvbMode::Secure,
            filter_bad_avb: true,
        };
        assert_eq!(secure.raw(), 0xD000);
        let legacy = MarvellAvbPortConfig {
            mode: MarvellAvbMode::Legacy,
            filter_bad_avb: false,
        };
        assert_eq!(legacy.raw(), 0);
        assert_eq!(MarvellAvbMode::Enhanced as u16, 0x8000);
    }

    #[test]
    fn link_delay_to_latency() {
        // unmeasured (absent or negative) is NotReady, not a failure
        assert_eq!(tc_max_latency(None, 1000), None);
        assert_eq!(tc_max_latency(Some(-1), 1000), None);
        let measured = tc_max_latency(Some(500 << 16), 1000);
        assert_eq!(
            measured,
            Some(srp_port_tc_max_latency(500, 1_000_000, AVB_MAX_FRAME_SIZE))
        );
        // sub-nanosecond fractions are dropped
        assert_eq!(tc_max_latency(Some((500 << 16) + 0xFFFF), 1000), measured);
    }

    #[test]
    fn stream_destination_vlan() {
        let params = |vid| MsrpDataFrameParameters {
            destination_address: mrp::Eui48([0x91, 0xE0, 0xF0, 0, 0, 1]),
            vlan_identifier: Vlan(vid),
        };
        assert_eq!(stream_vlan(params(2)), Some(Vlan(2)));
        assert_eq!(stream_vlan(params(0)), None);
    }

    #[test]
    fn avb_capability() {
        let mut link = Link {
            mtu: 1500,
            ..Link::default()
        };
        link.header.flags = IFF_UP | IFF_RUNNING;
        let mut member = Member {
            link,
            settings: LinkSettings {
                speed: 1000,
                duplex: DUPLEX_FULL,
            },
            channels: None,
            stp_state: None,
        };
        assert!(is_avb_capable(&member, None));
        assert!(is_avb_capable(&member, Some(4)));
        assert!(!is_avb_capable(&member, Some(2)));
        member.channels = Some(Channels {
            combined: 4,
            ..Channels::default()
        });
        assert!(is_avb_capable(&member, Some(1)));
        member.settings.speed = 10;
        assert!(!is_avb_capable(&member, None));
        member.settings.speed = 1000;
        member.link.mtu = 9000;
        assert!(!is_avb_capable(&member, None));
        member.link.mtu = 1500;
        member.link.header.flags = IFF_UP;
        assert!(!is_avb_capable(&member, None));
    }
}
