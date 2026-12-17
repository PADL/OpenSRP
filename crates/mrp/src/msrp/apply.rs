// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Applying a stream plan: declarations, per-port reservations (credit-based shaper) and the
//! stream's destination reservation entries. Each bridge failure is confined to its port.

use std::collections::{BTreeMap, BTreeSet};

use log::{debug, error, info, trace};

use crate::base::event::EventSource;
use crate::base::types::{MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier};
use crate::base::value::AttributeValue;
use crate::model::{
    AttributeFilter, Context, Env, MrpError, MrpResult, Participant, ParticipantSet, Port, PortId,
    PortTable,
};

use super::application::MsrpApplication;
use super::attributes::MsrpAttributeType;
use super::attributes::{MsrpTalker, MsrpValue};
use super::bridge::{MsrpBridge, PortLatencyError, ReservationRole, SrClassQueues};
use super::cbs::{CbsSlopes, calc_cbs_slopes};
use super::display::{PortName, PortNames, Tspecs};
use super::plan::{BoundTalker, StreamPlan, TalkerDeclaration};
use super::port_state::{Reservation, ReservationEpoch};
use super::types::{
    AVB_MAX_FRAME_SIZE, MsrpDataFrameParameters, MsrpDeclarationType, MsrpFailure, MsrpStreamId,
    MsrpTspec, SrClassId, TsnFailureCode, srp_port_tc_max_latency,
};
use super::view::MsrpPeers;

const BASE: MapContextIdentifier = MAP_BASE_SPANNING_TREE_CONTEXT;

const TALKER_TYPES: [MsrpAttributeType; 2] = [
    MsrpAttributeType::TalkerAdvertise,
    MsrpAttributeType::TalkerFailed,
];

/// A stream's programmed destination reservation entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupReservation {
    pub params: MsrpDataFrameParameters,
    pub ports: BTreeSet<PortId>,
}

/// An over-estimate of the unmeasured link delay (802.1AS neighborPropDelayThresh).
const PROVISIONAL_LINK_DELAY_NS: i64 = 800;

fn port_refs<'a>(ports: &'a PortTable, ids: impl IntoIterator<Item = &'a PortId>) -> Vec<&'a Port> {
    ids.into_iter().filter_map(|id| ports.get(id)).collect()
}

/// Programs a port's SR class shapers from the reserving streams' TSpecs; no streams
/// clears every SR class queue.
///
/// # Errors
/// `Bridge`: a `ShaperError` for the port's link speed, else the first shaper failure.
pub fn program_credit_based_shapers<B: MsrpBridge>(
    bridge: &mut B,
    port: &Port,
    queues: &SrClassQueues,
    streams: &BTreeMap<SrClassId, Vec<MsrpTspec>>,
) -> MrpResult<()> {
    if streams.is_empty() {
        let mut all: Vec<u32> = queues.values().copied().collect();
        all.sort_unstable();
        for queue in all {
            bridge
                .set_credit_based_shaper(port, queue, &CbsSlopes::default())
                .map_err(MrpError::bridge)?;
        }
        return Ok(());
    }
    let tspecs = |class| streams.get(&class).map_or(&[][..], Vec::as_slice);
    let link_speed = i64::try_from(port.link_speed).unwrap_or(i64::MAX);
    let (a, b) = calc_cbs_slopes(
        tspecs(SrClassId::A),
        tspecs(SrClassId::B),
        link_speed,
        i64::from(port.mtu),
    )
    .map_err(MrpError::bridge)?;
    for (class, slopes) in [(SrClassId::A, a), (SrClassId::B, b)] {
        if let Some(&queue) = queues.get(&class) {
            trace!("MSRP: CBS class {class} queue {queue} on {port}: {slopes}");
            bridge
                .set_credit_based_shaper(port, queue, &slopes)
                .map_err(MrpError::bridge)?;
        }
    }
    Ok(())
}

/// Streams declared Talker Failed out a port for want of bandwidth.
fn bandwidth_failed_streams(
    participant: &Participant<MsrpValue>,
) -> impl Iterator<Item = MsrpStreamId> + '_ {
    participant
        .attributes_matching(
            MsrpAttributeType::TalkerFailed.into(),
            &AttributeFilter::Any,
        )
        .filter(|attribute| attribute.is_declared())
        .filter_map(|attribute| match attribute.value() {
            MsrpValue::TalkerFailed(talker, failure)
                if matches!(
                    failure.failure_code,
                    TsnFailureCode::InsufficientBandwidth
                        | TsnFailureCode::StreamPreemptedByHigherRank
                ) =>
            {
                Some(talker.stream_id)
            }
            _ => None,
        })
}

impl MsrpApplication {
    fn failure(&self, code: TsnFailureCode) -> MsrpFailure {
        MsrpFailure {
            system_id: self.system_id(),
            failure_code: code,
        }
    }

    /// Leaves our declarations of these types for a stream on a port (source Map leaves the
    /// Registrar alone). Returns whether any existed.
    pub(crate) fn leave_declared(
        &self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        port: PortId,
        stream_id: MsrpStreamId,
        types: &[MsrpAttributeType],
        source: EventSource,
    ) -> bool {
        let Some(participant) = participants.get(BASE, port) else {
            return false;
        };
        let filter = AttributeFilter::Index(stream_id.0);
        let declared: Vec<MsrpValue> = types
            .iter()
            .flat_map(|&t| participant.attributes_matching(t.into(), &filter))
            .filter(|attribute| attribute.is_declared())
            .map(|attribute| *attribute.value())
            .collect();
        for value in &declared {
            let _ = participants.leave(self, env, BASE, port, value, source);
        }
        !declared.is_empty()
    }

    /// Withholds a Talker declaration from a port where MMRP has no registration for the
    /// stream's destination (35.2.4.3.4); a port without state is pruned.
    fn should_prune<P: MsrpPeers>(&self, peers: &P, port: PortId, talker: &MsrpTalker) -> bool {
        if !self.port_states.contains_key(&port) {
            return true;
        }
        let destination = talker.data_frame_parameters.destination_address;
        if self.config.talker_pruning && peers.mmrp_registers_mac(port, destination) == Some(false)
        {
            trace!("MSRP: pruning stream {} on port #{port}", talker.stream_id);
            return true;
        }
        false
    }

    /// The per-hop latency terms b-d for an egress (35.2.2.8.6), cached once measured; an
    /// unmeasured link gives an uncached over-estimate, flagged provisional.
    fn port_latency<B: MsrpBridge>(
        &mut self,
        bridge: &B,
        port: &Port,
        talker: &MsrpTalker,
    ) -> (i64, bool) {
        if let Some(cached) = self
            .port_states
            .get(&port.id)
            .and_then(|state| state.port_tc_max_latency)
        {
            return (cached, false);
        }
        match bridge.port_tc_max_latency(port, talker.priority_and_rank.data_frame_priority()) {
            Ok(sampled) => {
                if let Some(state) = self.port_states.get_mut(&port.id) {
                    state.port_tc_max_latency = Some(sampled);
                    state.provisional_latency = false;
                }
                return (sampled, false);
            }
            Err(PortLatencyError::NotReady) => {}
            Err(PortLatencyError::Failed(e)) => {
                error!("MSRP: failed to sample per-hop latency on {port}: {e}");
            }
        }
        if let Some(state) = self.port_states.get_mut(&port.id) {
            state.provisional_latency = true;
        }
        let provisional = srp_port_tc_max_latency(
            PROVISIONAL_LINK_DELAY_NS,
            port.link_speed,
            AVB_MAX_FRAME_SIZE,
        );
        (provisional, true)
    }

    /// The AccumulatedLatency to declare out an egress, and whether it is provisional.
    fn accumulated_latency<B: MsrpBridge>(
        &mut self,
        bridge: &B,
        port: &Port,
        talker: &MsrpTalker,
    ) -> (u32, bool) {
        let (tc_latency, provisional) = self.port_latency(bridge, port, talker);
        // term a): one class measurement interval of queuing (125 us A, 250 us B)
        let cmi_latency = self
            .port_states
            .get(&port.id)
            .and_then(|state| {
                state.sr_class_for_priority(talker.priority_and_rank.data_frame_priority())
            })
            .and_then(|class| class.class_measurement_interval().ok())
            .map_or(0, |cmi| i64::from(cmi) * 1000);
        let hop = tc_latency
            .saturating_add(cmi_latency)
            .clamp(0, i64::from(u32::MAX));
        let hop = u32::try_from(hop).unwrap_or(u32::MAX);
        // the received latency is peer-supplied: saturate rather than wrap
        (talker.accumulated_latency.saturating_add(hop), provisional)
    }

    /// Declares the bound Talker out one egress, Advertise or Failed; false if pruned.
    #[allow(clippy::too_many_arguments, reason = "one declaration's inputs")]
    fn declare_talker<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        stream_id: MsrpStreamId,
        bound: &BoundTalker,
        declaration: &TalkerDeclaration,
        is_new: bool,
    ) -> MrpResult<bool> {
        let talker = bound.talker();
        let id = declaration.port;
        if self.should_prune(&cx.peers, id, &talker) {
            return Ok(false);
        }
        let ports = cx.env.ports;
        let Some(port) = ports.get(&id) else {
            return Ok(false);
        };
        let (latency, provisional) = self.accumulated_latency(cx.bridge, port, &talker);

        let mut failure = declaration.failure;
        // 35.2.2.8: a peer changed the FirstValue; failed until the Talker withdraws
        if self
            .first_value_violations
            .get(&stream_id)
            .is_some_and(|ports| ports.contains(&bound.port))
        {
            failure = Some(self.failure(TsnFailureCode::ChangeInFirstValueForRegisteredStreamId));
        }
        // 35.2.2.8.6: the reported latency must not rise during the reservation's life
        if failure.is_none() && !provisional {
            let system_id = self.system_id();
            if let Some(state) = self.port_states.get_mut(&id) {
                match state.configured_latency.get(&stream_id) {
                    Some(&baseline) if latency > baseline => {
                        failure = Some(MsrpFailure {
                            system_id,
                            failure_code: TsnFailureCode::ReportedLatencyHasChanged,
                        });
                    }
                    Some(_) => {}
                    None => {
                        state.configured_latency.insert(stream_id, latency);
                    }
                }
            }
        }

        let talker = talker.with_accumulated_latency(latency);
        let value = match failure {
            Some(failure) => MsrpValue::TalkerFailed(talker, failure),
            None => MsrpValue::TalkerAdvertise(talker),
        };
        // 35.2.6: a type change, or a FirstValue the bound Talker no longer has, is withdrawn
        if let Some(participant) = participants.get(BASE, id) {
            let filter = AttributeFilter::Index(stream_id.0);
            let stale: Vec<MsrpValue> = TALKER_TYPES
                .into_iter()
                .flat_map(|t| participant.attributes_matching(t.into(), &filter))
                .filter(|attribute| attribute.is_declared())
                .map(|attribute| *attribute.value())
                .filter(|declared| {
                    declared.msrp_attribute_type() != value.msrp_attribute_type()
                        || !declared.is_equal_identity(&value)
                })
                .collect();
            for declared in &stale {
                let _ =
                    participants.leave(&*self, &mut cx.env, BASE, id, declared, EventSource::Map);
            }
        }
        participants.join(
            &*self,
            &mut cx.env,
            BASE,
            id,
            None,
            &value,
            is_new,
            EventSource::Map,
        )?;
        Ok(true)
    }

    /// Applies a plan: declarations, then per-port reservations, then destination entries.
    pub(crate) fn apply_plan<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        plan: &StreamPlan,
    ) -> MrpResult<()> {
        let stream_id = plan.stream_id;
        let Some(bound) = plan.bound_talker else {
            self.withdraw_stream(participants, cx, stream_id);
            return Ok(());
        };
        // 10.3 a): received New, or a topology change on the source port, propagates New
        let is_new = |port: &PortId| {
            self.received_new
                .get(&stream_id)
                .is_some_and(|ports| ports.contains(port))
                || self.tc_detected.contains(port)
        };
        let talker_is_new = is_new(&bound.port);
        let listener_is_new = plan.listener_source_ports.iter().any(is_new);

        let mut declared = BTreeSet::new();
        for declaration in &plan.talker_declarations {
            if self.declare_talker(
                participants,
                cx,
                stream_id,
                &bound,
                declaration,
                talker_is_new,
            )? {
                declared.insert(declaration.port);
            }
        }
        let all_ports: Vec<PortId> = participants
            .in_context(BASE)
            .map(Participant::port)
            .collect();
        for &port in all_ports.iter().filter(|port| !declared.contains(port)) {
            // the reservation ended here: drop its latency guarantee
            if let Some(state) = self.port_states.get_mut(&port) {
                state.configured_latency.remove(&stream_id);
            }
            self.leave_declared(
                participants,
                &mut cx.env,
                port,
                stream_id,
                &[
                    MsrpAttributeType::TalkerAdvertise,
                    MsrpAttributeType::TalkerFailed,
                ],
                EventSource::Map,
            );
        }

        if let Some(merged) = plan.merged_listener {
            participants.join(
                &*self,
                &mut cx.env,
                BASE,
                bound.port,
                merged.attribute_subtype().map(Into::into),
                &MsrpValue::Listener(stream_id),
                listener_is_new,
                EventSource::Map,
            )?;
        }
        let listener_port = plan.merged_listener.map(|_| bound.port);
        for &port in all_ports
            .iter()
            .filter(|&&port| Some(port) != listener_port)
        {
            self.leave_declared(
                participants,
                &mut cx.env,
                port,
                stream_id,
                &[MsrpAttributeType::Listener],
                EventSource::Map,
            );
        }

        self.apply_reservations(participants, cx, plan, &bound);
        self.update_group_reservations(cx, stream_id, &bound, plan);
        Ok(())
    }

    /// Programs each listener port's reservation where it changed (a failed port stays
    /// unrecorded and is retried next time), then withdraws the rest.
    fn apply_reservations<B: MsrpBridge, P>(
        &mut self,
        participants: &ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        plan: &StreamPlan,
        bound: &BoundTalker,
    ) {
        let stream_id = plan.stream_id;
        for &(port, declaration) in &plan.listener_ports {
            let desired = Reservation {
                declaration,
                talker: bound.value,
            };
            let current = self
                .port_states
                .get(&port)
                .and_then(|state| state.reservations.get(&stream_id));
            if !current.is_some_and(|current| current.programs_same(&desired))
                && let Err(e) = self.update_port_parameters(
                    participants,
                    cx,
                    port,
                    stream_id,
                    Some(declaration),
                    &bound.value,
                )
            {
                let name = PortName(cx.env.ports, port);
                error!("MSRP: failed to program reservation for stream {stream_id} on {name}: {e}");
                continue;
            }
            if let Some(state) = self.port_states.get_mut(&port) {
                state.reservations.insert(stream_id, desired);
            }
        }
        let keep: BTreeSet<PortId> = plan.listener_ports.iter().map(|(port, _)| *port).collect();
        self.withdraw_reservations(participants, cx, stream_id, &keep);
    }

    /// Withdraws a stream's reservations on every port not kept.
    fn withdraw_reservations<B: MsrpBridge, P>(
        &mut self,
        participants: &ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        stream_id: MsrpStreamId,
        keep: &BTreeSet<PortId>,
    ) {
        let withdrawn: Vec<(PortId, MsrpValue)> = self
            .port_states
            .iter()
            .filter(|(port, _)| !keep.contains(port))
            .filter_map(|(port, state)| {
                state
                    .reservations
                    .get(&stream_id)
                    .map(|reservation| (*port, reservation.talker))
            })
            .collect();
        for (port, talker) in withdrawn {
            if let Err(e) =
                self.update_port_parameters(participants, cx, port, stream_id, None, &talker)
            {
                let name = PortName(cx.env.ports, port);
                debug!("MSRP: withdrawing stream {stream_id} on {name}: {e}");
            }
            if let Some(state) = self.port_states.get_mut(&port) {
                state.reservations.remove(&stream_id);
            }
            // freed bandwidth: a stream failed for want of it may now fit (ProAV Bridge 9.1)
            if let Some(participant) = participants.get(BASE, port) {
                let failed = bandwidth_failed_streams(participant);
                self.knock_on
                    .extend(failed.map(|failed| (stream_id, failed)));
            }
        }
    }

    /// Records the reservation age and reprograms the port's shapers with the stream added
    /// (Ready or Ready Failed) or removed; forced AVB capability ignores a shaper failure.
    fn update_port_parameters<B: MsrpBridge, P>(
        &mut self,
        participants: &ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        stream_id: MsrpStreamId,
        declaration: Option<MsrpDeclarationType>,
        talker: &MsrpValue,
    ) -> MrpResult<()> {
        let ready = declaration.is_some_and(MsrpDeclarationType::is_listener_ready);
        let epoch = self.next_epoch(cx.env.now);
        let state = self
            .port_states
            .get_mut(&port)
            .ok_or(MrpError::PortNotFound)?;
        if ready {
            state.register_stream(stream_id, epoch);
        } else {
            state.deregister_stream(stream_id);
        }
        let name = PortName(cx.env.ports, port);
        match declaration {
            Some(declaration) => {
                info!("MSRP: {name} reserving {declaration} for {talker}");
            }
            None => info!("MSRP: {name} releasing {stream_id}"),
        }
        let (Some(bridge_port), Some(_)) = (cx.env.ports.get(&port), participants.get(BASE, port))
        else {
            error!("MSRP: no participant for {name}");
            return Ok(());
        };
        let mut streams: BTreeMap<SrClassId, Vec<MsrpTspec>> = BTreeMap::new();
        let added = match talker {
            MsrpValue::TalkerAdvertise(talker) if ready => Some(talker),
            _ => None,
        };
        let reserving = state
            .reserving_talkers()
            .filter(|t| t.stream_id != stream_id)
            .chain(added);
        for talker in reserving {
            if let Some(class) =
                state.sr_class_for_priority(talker.priority_and_rank.data_frame_priority())
            {
                streams.entry(class).or_default().push(talker.tspec);
            }
        }
        debug!("MSRP: {name} shaping {}", Tspecs(&streams));
        let queues = self.config.sr_class_queues(cx.bridge.tx_queue_count());
        match program_credit_based_shapers(cx.bridge, bridge_port, &queues, &streams) {
            Ok(()) => Ok(()),
            Err(e) if self.config.force_avb_capable => {
                error!("MSRP: failed to adjust credit based shaper on {name}: {e}, ignoring");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Reprograms a port's shapers for its current reservations, e.g. at a new link speed.
    pub(crate) fn reprogram_shapers<B: MsrpBridge, P>(
        &self,
        cx: &mut Context<'_, B, P>,
        port: &Port,
    ) {
        let Some(state) = self.port_states.get(&port.id) else {
            return;
        };
        if state.reservations.is_empty() {
            return;
        }
        let mut streams: BTreeMap<SrClassId, Vec<MsrpTspec>> = BTreeMap::new();
        for talker in state.reserving_talkers() {
            let priority = talker.priority_and_rank.data_frame_priority();
            if let Some(class) = state.sr_class_for_priority(priority) {
                streams.entry(class).or_default().push(talker.tspec);
            }
        }
        let queues = self.config.sr_class_queues(cx.bridge.tx_queue_count());
        if let Err(e) = program_credit_based_shapers(cx.bridge, port, &queues, &streams) {
            error!("MSRP: failed to reprogram shapers on {port}: {e}");
        }
    }

    pub(crate) fn next_epoch(&mut self, now: std::time::Duration) -> ReservationEpoch {
        self.epoch_sequence += 1;
        ReservationEpoch {
            at: now,
            sequence: self.epoch_sequence,
        }
    }

    /// The stream's destination entries: each recorded Ready egress in its VLAN (an entry
    /// only offloads there), plus the point-to-point Talker port for ingress admission.
    fn desired_group(
        &self,
        ports: &PortTable,
        stream_id: MsrpStreamId,
        bound: &BoundTalker,
        plan: &StreamPlan,
    ) -> BTreeMap<PortId, ReservationRole> {
        let mut desired = BTreeMap::new();
        let MsrpValue::TalkerAdvertise(talker) = bound.value else {
            return desired;
        };
        let vlan = talker.data_frame_parameters.vlan_identifier;
        let in_vlan = |id: &PortId| ports.get(id).is_some_and(|p| p.vlans.contains(&vlan));
        for (port, _) in &plan.listener_ports {
            let recorded = self
                .port_states
                .get(port)
                .and_then(|state| state.reservations.get(&stream_id))
                .is_some_and(Reservation::is_listener_ready);
            if recorded && in_vlan(port) {
                desired.insert(*port, ReservationRole::Egress);
            }
        }
        // alone it would admit the stream without forwarding it anywhere useful
        let point_to_point = ports.get(&bound.port).is_some_and(|p| p.is_point_to_point);
        if self.config.ingress_admission
            && !desired.is_empty()
            && point_to_point
            && in_vlan(&bound.port)
        {
            desired.insert(bound.port, ReservationRole::IngressAdmission);
        }
        desired
    }

    fn update_group_reservations<B: MsrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        stream_id: MsrpStreamId,
        bound: &BoundTalker,
        plan: &StreamPlan,
    ) {
        let desired = self.desired_group(cx.env.ports, stream_id, bound, plan);
        let params = bound.talker().data_frame_parameters;
        self.reconcile_group(cx, stream_id, Some(params), &desired);
    }

    /// Converges a stream's destination entries to `desired` by diffing against those
    /// programmed; None tears the group down.
    pub(crate) fn reconcile_group<B: MsrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        stream_id: MsrpStreamId,
        params: Option<MsrpDataFrameParameters>,
        desired: &BTreeMap<PortId, ReservationRole>,
    ) {
        let ports = cx.env.ports;
        // changed frame parameters orphan the entries under the old destination
        if let Some(stale) = self.groups.get(&stream_id)
            && Some(stale.params) != params
        {
            cx.bridge
                .release_stream(&stale.params, &port_refs(ports, &stale.ports));
            self.groups.remove(&stream_id);
        }
        let Some(params) = params else {
            return;
        };
        let current = self
            .groups
            .get(&stream_id)
            .map(|group| group.ports.clone())
            .unwrap_or_default();
        let mut programmed: BTreeSet<PortId> = current
            .iter()
            .filter(|port| desired.contains_key(port))
            .copied()
            .collect();
        for role in [ReservationRole::Egress, ReservationRole::IngressAdmission] {
            let add: Vec<&PortId> = desired
                .iter()
                .filter(|(port, r)| **r == role && !current.contains(port))
                .map(|(port, _)| port)
                .collect();
            if add.is_empty() {
                continue;
            }
            let names: BTreeSet<PortId> = add.iter().map(|&&id| id).collect();
            debug!(
                "MSRP: adding {role:?} entry for {params} on {}",
                PortNames(ports, &names)
            );
            // a port the bridge failed to program stays untracked and is retried
            programmed.extend(
                cx.bridge
                    .reserve_stream(&params, role, &port_refs(ports, add)),
            );
        }
        let remove: Vec<&PortId> = current
            .iter()
            .filter(|port| !desired.contains_key(port))
            .collect();
        if !remove.is_empty() {
            let names: BTreeSet<PortId> = remove.iter().map(|&&id| id).collect();
            debug!(
                "MSRP: removing entry for {params} on {}",
                PortNames(ports, &names)
            );
            cx.bridge.release_stream(&params, &port_refs(ports, remove));
        }
        if programmed.is_empty() {
            self.groups.remove(&stream_id);
        } else {
            self.groups.insert(
                stream_id,
                GroupReservation {
                    params,
                    ports: programmed,
                },
            );
        }
    }

    /// No Talker: withdraw every reservation and our declarations for the stream. Leaving
    /// the Listener toward the departed Talker proxies its Leave (ProAV Bridge 9.1).
    pub(crate) fn withdraw_stream<B: MsrpBridge, P>(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        stream_id: MsrpStreamId,
    ) {
        self.reconcile_group(cx, stream_id, None, &BTreeMap::new());
        // a later re-declaration starts clean (35.2.2.8)
        self.first_value_violations.remove(&stream_id);
        self.withdraw_reservations(participants, cx, stream_id, &BTreeSet::new());
        let ports: Vec<PortId> = participants
            .in_context(BASE)
            .map(Participant::port)
            .collect();
        for port in ports {
            if let Some(state) = self.port_states.get_mut(&port) {
                state.configured_latency.remove(&stream_id);
            }
            self.leave_declared(
                participants,
                &mut cx.env,
                port,
                stream_id,
                &[
                    MsrpAttributeType::TalkerAdvertise,
                    MsrpAttributeType::TalkerFailed,
                    MsrpAttributeType::Listener,
                ],
                EventSource::Map,
            );
        }
    }
}
