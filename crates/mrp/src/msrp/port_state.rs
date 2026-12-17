// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::base::types::Vlan;
use crate::model::StpPortState;

use super::attributes::{MsrpDomain, MsrpTalker, MsrpValue};
use super::bridge::SrClassPriorityMap;
use super::types::{MsrpDeclarationType, MsrpStreamId, SrClassId, SrClassPriority};

/// When a stream first reserved on a port; the sequence orders reservations at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReservationEpoch {
    pub at: Duration,
    pub sequence: u64,
}

/// A reservation programmed on a port: the merged Listener declaration and the bound Talker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub declaration: MsrpDeclarationType,
    pub talker: MsrpValue,
}

impl Reservation {
    #[must_use]
    pub fn is_listener_ready(&self) -> bool {
        self.declaration.is_listener_ready()
    }

    /// The Talker Advertise a Ready reservation consumes bandwidth for.
    #[must_use]
    pub fn reserving_talker(&self) -> Option<&MsrpTalker> {
        match &self.talker {
            MsrpValue::TalkerAdvertise(talker) if self.is_listener_ready() => Some(talker),
            _ => None,
        }
    }

    /// Equal for programming: ignores AccumulatedLatency and FailureInformation.
    #[must_use]
    pub fn programs_same(&self, other: &Self) -> bool {
        let fields = |r: &Self| {
            r.talker
                .as_talker()
                .map(|t| (t.data_frame_parameters, t.tspec, t.priority_and_rank))
        };
        self.declaration == other.declaration && fields(self) == fields(other)
    }
}

/// MSRP's state for one port (35.2.1, 35.2.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsrpPortState {
    /// msrpPortEnabledStatus: AVB capable or forced.
    pub(crate) enabled: bool,
    /// The link speed (kb/s) the shapers were last computed for.
    pub(crate) link_speed: u64,
    /// Non-Forwarding ports propagate nothing (35.1.3.1).
    pub(crate) stp_state: StpPortState,
    pub(crate) stream_epochs: BTreeMap<MsrpStreamId, ReservationEpoch>,
    /// The Domain last declared per class, so a value is re-declared only when it changes.
    pub(crate) declared_domains: BTreeMap<SrClassId, MsrpDomain>,
    /// Some Domain was registered; separates "never seen" from "withdrawn" (35.2.1.4 h).
    pub(crate) domain_seen: bool,
    pub(crate) sr_class_vids: BTreeMap<SrClassId, Vlan>,
    /// An SR class mapped to one of these is always a boundary (34.5).
    pub(crate) pfc_enabled_priorities: BTreeSet<SrClassPriority>,
    pub(crate) sr_class_priority_map: SrClassPriorityMap,
    /// Cached per-hop latency terms b-d (35.2.2.8.6); None until measured.
    pub(crate) port_tc_max_latency: Option<i64>,
    /// A declaration out this port used a provisional latency, to replace once measured.
    pub(crate) provisional_latency: bool,
    /// Last-known 802.1AS asCapable; None until sampled.
    pub(crate) as_capable: Option<bool>,
    /// The latency guarantee first declared per stream (35.2.2.8.6).
    pub(crate) configured_latency: BTreeMap<MsrpStreamId, u32>,
    pub(crate) reservations: BTreeMap<MsrpStreamId, Reservation>,
}

impl MsrpPortState {
    pub(crate) fn new(
        enabled: bool,
        link_speed: u64,
        stp_state: Option<StpPortState>,
        sr_classes: &[SrClassId],
        sr_pvid: Vlan,
    ) -> Self {
        Self {
            enabled,
            link_speed,
            stp_state: stp_state.unwrap_or(StpPortState::Forwarding),
            stream_epochs: BTreeMap::new(),
            declared_domains: BTreeMap::new(),
            domain_seen: false,
            sr_class_vids: sr_classes.iter().map(|&class| (class, sr_pvid)).collect(),
            pfc_enabled_priorities: BTreeSet::new(),
            sr_class_priority_map: SrClassPriorityMap::new(),
            port_tc_max_latency: None,
            provisional_latency: false,
            as_capable: None,
            configured_latency: BTreeMap::new(),
            reservations: BTreeMap::new(),
        }
    }

    /// Drops the cached per-hop latency and asCapable so they are re-sampled; latency
    /// guarantees survive (35.2.2.8.6).
    pub fn invalidate(&mut self) {
        self.port_tc_max_latency = None;
        self.provisional_latency = false;
        self.as_capable = None;
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub fn stp_state(&self) -> StpPortState {
        self.stp_state
    }

    #[must_use]
    pub fn is_forwarding(&self) -> bool {
        self.stp_state.is_forwarding()
    }

    #[must_use]
    pub fn as_capable(&self) -> Option<bool> {
        self.as_capable
    }

    #[must_use]
    pub fn port_tc_max_latency(&self) -> Option<i64> {
        self.port_tc_max_latency
    }

    #[must_use]
    pub fn configured_latency(&self, stream_id: MsrpStreamId) -> Option<u32> {
        self.configured_latency.get(&stream_id).copied()
    }

    #[must_use]
    pub fn sr_class_priority_map(&self) -> &SrClassPriorityMap {
        &self.sr_class_priority_map
    }

    #[must_use]
    pub fn sr_class_vid(&self, sr_class_id: SrClassId) -> Option<Vlan> {
        self.sr_class_vids.get(&sr_class_id).copied()
    }

    #[must_use]
    pub fn pfc_enabled_priorities(&self) -> &BTreeSet<SrClassPriority> {
        &self.pfc_enabled_priorities
    }

    #[must_use]
    pub fn declared_domains(&self) -> &BTreeMap<SrClassId, MsrpDomain> {
        &self.declared_domains
    }

    #[must_use]
    pub fn is_domain_seen(&self) -> bool {
        self.domain_seen
    }

    #[must_use]
    pub fn reservations(&self) -> &BTreeMap<MsrpStreamId, Reservation> {
        &self.reservations
    }

    #[must_use]
    pub fn reservation_epoch(&self, stream_id: MsrpStreamId) -> Option<ReservationEpoch> {
        self.stream_epochs.get(&stream_id).copied()
    }

    /// Whole seconds since the stream reserved on this port; 0 if it has not.
    #[must_use]
    pub fn stream_age(&self, stream_id: MsrpStreamId, now: Duration) -> u32 {
        self.stream_epochs.get(&stream_id).map_or(0, |epoch| {
            u32::try_from(now.saturating_sub(epoch.at).as_secs()).unwrap_or(u32::MAX)
        })
    }

    /// The SR class a priority belongs to (first in class order when several share it).
    #[must_use]
    pub fn sr_class_for_priority(&self, priority: SrClassPriority) -> Option<SrClassId> {
        self.sr_class_priority_map
            .iter()
            .find(|(_, p)| **p == priority)
            .map(|(class, _)| *class)
    }

    /// The Domain this port declares for a class, if it has a priority for it.
    #[must_use]
    pub fn domain(&self, sr_class_id: SrClassId, default_vid: Vlan) -> Option<MsrpDomain> {
        let priority = *self.sr_class_priority_map.get(&sr_class_id)?;
        Some(MsrpDomain {
            sr_class_id,
            sr_class_priority: priority,
            sr_class_vid: self.sr_class_vid(sr_class_id).unwrap_or(default_vid).vid(),
        })
    }

    /// The first reservation instant only, so preemption ordering stays stable.
    pub(crate) fn register_stream(&mut self, stream_id: MsrpStreamId, epoch: ReservationEpoch) {
        self.stream_epochs.entry(stream_id).or_insert(epoch);
    }

    pub(crate) fn deregister_stream(&mut self, stream_id: MsrpStreamId) {
        self.stream_epochs.remove(&stream_id);
    }

    /// The Talker Advertises holding Ready reservations, by stream.
    pub(crate) fn reserving_talkers(&self) -> impl Iterator<Item = &MsrpTalker> {
        self.reservations
            .values()
            .filter_map(Reservation::reserving_talker)
    }
}
