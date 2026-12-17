// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::RangeInclusive;

use log::{debug, error, info, trace, warn};

use crate::base::cursor::Cursor;
use crate::base::error::Result;
use crate::base::eui48::Eui48;
use crate::base::event::EventSource;
use crate::base::types::{
    AttributeSubtype, AttributeType, MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier,
    ProtocolVersion, Vlan,
};
use crate::base::value::ApplicationCodec;
use crate::model::{
    AdministrativeControl, Application, ApplicationHooks, Attribute, AttributeFilter, Context, Env,
    Indication, IndicationKind, MrpError, MrpResult, Participant, ParticipantSet, Port, PortId,
    PortTable, Propagation, StpPortState,
};

use super::Msrp;
use super::apply::{GroupReservation, program_credit_based_shapers};
use super::attributes::MsrpAttributeType;
use super::attributes::{MsrpDomain, MsrpTalker, MsrpValue};
use super::bridge::{MsrpBridge, SrClassPriorityMap, default_sr_class_priority_map};
use super::cbs::calculate_bandwidth_used;
use super::config::MsrpConfig;
use super::display::{PortName, Priorities, Queues};
use super::domain::PortFiltering;
use super::plan::{PlanContext, StreamPlan};
use super::port_state::MsrpPortState;
use super::types::{MsrpDeclarationType, MsrpStreamId, MsrpSystemId, SrClassId};
use super::view::MsrpPeers;

const BASE: MapContextIdentifier = MAP_BASE_SPANNING_TREE_CONTEXT;

const TALKER_TYPES: [MsrpAttributeType; 2] = [
    MsrpAttributeType::TalkerAdvertise,
    MsrpAttributeType::TalkerFailed,
];

/// Streams awaiting a recompute, in the order first marked.
#[derive(Debug, Clone, Default)]
struct PendingStreams {
    order: VecDeque<MsrpStreamId>,
    members: BTreeSet<MsrpStreamId>,
}

impl PendingStreams {
    fn mark(&mut self, stream_id: MsrpStreamId) {
        if self.members.insert(stream_id) {
            self.order.push_back(stream_id);
        }
    }

    fn pop(&mut self) -> Option<MsrpStreamId> {
        let stream_id = self.order.pop_front()?;
        self.members.remove(&stream_id);
        Some(stream_id)
    }
}

/// MSRP (35): stream reservation on a bridge or end station. Indications mark streams;
/// each marked stream is planned and applied once the input's indications are drained.
#[derive(Debug, Clone, Default)]
pub struct MsrpApplication {
    pub(crate) config: MsrpConfig,
    pub(crate) port_states: BTreeMap<PortId, MsrpPortState>,
    pending: PendingStreams,
    /// streams whose FirstValue a peer changed, by ingress port; Failed until withdrawn
    pub(crate) first_value_violations: BTreeMap<MsrpStreamId, BTreeSet<PortId>>,
    /// ingress ports that registered a stream New, consumed by its recompute (10.3 a)
    pub(crate) received_new: BTreeMap<MsrpStreamId, BTreeSet<PortId>>,
    /// ports whose Forwarding state just changed; approximates tcDetected (13.25)
    pub(crate) tc_detected: BTreeSet<PortId>,
    pub(crate) groups: BTreeMap<MsrpStreamId, GroupReservation>,
    pub(crate) filtering_applied: BTreeMap<PortId, PortFiltering>,
    /// (cause, stream): streams whose admission another stream's change affected
    pub(crate) knock_on: Vec<(MsrpStreamId, MsrpStreamId)>,
    /// every active stream is re-planned at the next recompute
    replan_all: bool,
    /// after shutdown nothing more is programmed
    pub(crate) shut_down: bool,
    system_id: Option<MsrpSystemId>,
    pub(crate) epoch_sequence: u64,
}

impl MsrpApplication {
    #[must_use]
    pub fn new(config: MsrpConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn config(&self) -> &MsrpConfig {
        &self.config
    }

    #[must_use]
    pub fn ignore_as_capable(&self) -> bool {
        self.config.ignore_as_capable
    }

    #[must_use]
    pub fn max_talker_attributes(&self) -> usize {
        self.config.max_talker_attributes
    }

    #[must_use]
    pub fn port_state(&self, port: PortId) -> Option<&MsrpPortState> {
        self.port_states.get(&port)
    }

    pub fn port_states(&self) -> impl Iterator<Item = (PortId, &MsrpPortState)> {
        self.port_states.iter().map(|(id, state)| (*id, state))
    }

    /// The SystemID for FailureInformation; zero (unknown) before the bridge supplied it.
    #[must_use]
    pub fn system_id(&self) -> MsrpSystemId {
        self.system_id.unwrap_or_default()
    }

    /// The Domain a port declares for a class.
    #[must_use]
    pub fn domain(&self, port: PortId, sr_class_id: SrClassId) -> Option<MsrpDomain> {
        self.port_states
            .get(&port)?
            .domain(sr_class_id, self.config.sr_pvid)
    }

    /// kbit/s a Talker reserves on a port (non-nominal, 35.2.4.2); 0 for a non-SR priority,
    /// None if its class cannot be sized.
    #[must_use]
    pub fn bandwidth_used(&self, port: PortId, talker: &MsrpTalker) -> Option<i64> {
        let state = self.port_states.get(&port)?;
        let Some(class) =
            state.sr_class_for_priority(talker.priority_and_rank.data_frame_priority())
        else {
            return Some(0);
        };
        calculate_bandwidth_used(class, talker.tspec, false)
            .ok()
            .map(|(_, bandwidth)| bandwidth)
    }

    /// kbit/s of the Talker Advertises registered on a port.
    #[must_use]
    pub fn transmit_rate(&self, participants: &ParticipantSet<MsrpValue>, port: PortId) -> i64 {
        let Some(participant) = participants.get(BASE, port) else {
            return 0;
        };
        participant
            .registered(
                MsrpAttributeType::TalkerAdvertise.into(),
                &AttributeFilter::Any,
            )
            .filter_map(|attribute| attribute.value().as_talker())
            .filter_map(|talker| self.bandwidth_used(port, talker))
            .sum()
    }

    /// The read-only inputs to plan streams against the current state.
    #[must_use]
    pub fn plan_context<'a>(
        &'a self,
        participants: &'a ParticipantSet<MsrpValue>,
        ports: &'a PortTable,
        is_end_station: bool,
    ) -> PlanContext<'a> {
        PlanContext {
            participants,
            ports,
            port_states: &self.port_states,
            config: &self.config,
            system_id: self.system_id(),
            is_end_station,
        }
    }

    /// Plans a stream without applying it.
    #[must_use]
    pub fn plan(
        &self,
        participants: &ParticipantSet<MsrpValue>,
        ports: &PortTable,
        is_end_station: bool,
        stream_id: MsrpStreamId,
    ) -> StreamPlan {
        self.plan_context(participants, ports, is_end_station)
            .plan(stream_id)
    }

    /// Marks a stream for recompute when the current input's indications are drained.
    pub fn request_recompute(&mut self, stream_id: MsrpStreamId) {
        self.pending.mark(stream_id);
    }

    /// Adopts a port's SR class priority map, as reported by the bridge; a change re-plans.
    pub fn set_sr_class_priority_map(&mut self, port: PortId, map: SrClassPriorityMap) {
        if let Some(state) = self.port_states.get_mut(&port)
            && state.sr_class_priority_map != map
        {
            state.sr_class_priority_map = map;
            self.replan_all = true;
        }
    }

    /// Re-reads a port's asCapable; a change re-plans every registered Talker (35.2.1).
    pub fn as_capable_changed<B: MsrpBridge>(
        &mut self,
        participants: &ParticipantSet<MsrpValue>,
        bridge: &B,
        port: &Port,
    ) {
        if self.update_as_capable(bridge, port) && !self.config.ignore_as_capable {
            self.replan_registered_talkers(participants);
        }
    }

    /// The platform has a new link delay for a port: re-plans only if a declaration out it
    /// used a provisional latency; a cached one is kept until invalidated.
    pub fn port_latency_changed(&mut self, participants: &ParticipantSet<MsrpValue>, port: PortId) {
        let provisional = self.port_states.get(&port).is_some_and(|state| {
            state.enabled && state.port_tc_max_latency.is_none() && state.provisional_latency
        });
        if provisional {
            self.force_update_active_streams(participants);
        }
    }

    /// Refreshes the cached asCapable of an enabled port; an unknown value keeps the last
    /// known one. Returns whether it changed.
    fn update_as_capable<B: MsrpBridge>(&mut self, bridge: &B, port: &Port) -> bool {
        let Some(state) = self.port_states.get_mut(&port.id) else {
            return false;
        };
        // a port that is not enabled has no gPTP peer: leave it unsampled
        if !state.enabled {
            return false;
        }
        let Some(as_capable) = bridge.as_capable(port) else {
            trace!("MSRP: keeping last-known asCapable for {port}");
            return false;
        };
        let changed = state.as_capable != Some(as_capable);
        state.as_capable = Some(as_capable);
        changed
    }

    fn registered_talker_streams(
        participants: &ParticipantSet<MsrpValue>,
    ) -> BTreeSet<MsrpStreamId> {
        participants
            .in_context(BASE)
            .flat_map(|participant| {
                TALKER_TYPES
                    .into_iter()
                    .flat_map(|t| participant.registered(t.into(), &AttributeFilter::Any))
            })
            .filter_map(|attribute| attribute.value().stream_id())
            .collect()
    }

    fn replan_registered_talkers(&mut self, participants: &ParticipantSet<MsrpValue>) {
        for stream_id in Self::registered_talker_streams(participants) {
            self.pending.mark(stream_id);
        }
    }

    /// Re-plans every stream with a registered Talker or a programmed reservation.
    pub(crate) fn force_update_active_streams(&mut self, participants: &ParticipantSet<MsrpValue>) {
        let mut streams = Self::registered_talker_streams(participants);
        for state in self.port_states.values() {
            streams.extend(state.reservations.keys());
        }
        for stream_id in streams {
            self.pending.mark(stream_id);
        }
    }

    /// Ports joined or left a VLAN: re-plans the streams in it that reserve on those ports or
    /// whose Talker they register, as only those destination entries depend on it.
    fn vlan_membership_changed(
        &mut self,
        participants: &ParticipantSet<MsrpValue>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) {
        let vlan = Vlan::from(context);
        let in_vlan = |talker: &MsrpTalker| talker.data_frame_parameters.vlan_identifier == vlan;
        let mut streams = BTreeSet::new();
        for port in ports {
            if let Some(state) = self.port_states.get(port) {
                let reserved = state.reservations.values();
                let talkers = reserved.filter_map(|r| r.talker.as_talker());
                streams.extend(talkers.filter(|t| in_vlan(t)).map(|t| t.stream_id));
            }
            let Some(participant) = participants.get(BASE, *port) else {
                continue;
            };
            for t in TALKER_TYPES {
                let registered = participant.registered(t.into(), &AttributeFilter::Any);
                let talkers = registered.filter_map(|attribute| attribute.value().as_talker());
                streams.extend(talkers.filter(|t| in_vlan(t)).map(|t| t.stream_id));
            }
        }
        for stream_id in streams {
            self.pending.mark(stream_id);
        }
    }

    /// Plans and applies every marked stream, including those displaced meanwhile. A stream
    /// is re-queued at most once per cause, so the loop ends whatever the plans say.
    fn recompute<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
    ) {
        if self.shut_down {
            self.pending = PendingStreams::default();
            self.knock_on.clear();
            return;
        }
        if std::mem::take(&mut self.replan_all) {
            self.force_update_active_streams(participants);
        }
        let is_end_station = cx.env.is_end_station();
        let mut requeued = BTreeSet::new();
        while let Some(stream_id) = self.pending.pop() {
            trace!("MSRP: recomputing stream {stream_id}");
            let plan = self.plan(participants, cx.env.ports, is_end_station, stream_id);
            if let Err(e) = self.apply_plan(participants, cx, &plan) {
                error!("MSRP: recompute failed for stream {stream_id}: {e}");
            }
            // the propagated declarations now carry any New marking
            self.received_new.remove(&stream_id);
            let displaced = plan.displaced_streams.iter().map(|&id| (stream_id, id));
            let knock_on: Vec<_> = displaced.chain(self.knock_on.drain(..)).collect();
            for (cause, affected) in knock_on {
                if affected != cause && requeued.insert((cause, affected)) {
                    self.pending.mark(affected);
                }
            }
        }
        self.tc_detected.clear();
    }

    /// ProAV Bridge 9.3: a global cap on registered Talker streams; one already registered
    /// (either type) is always allowed.
    fn talker_registration_permitted(
        &self,
        participants: &ParticipantSet<MsrpValue>,
        stream_id: MsrpStreamId,
    ) -> bool {
        let max = self.config.max_talker_attributes;
        if max == 0 {
            return true;
        }
        let registered = || {
            participants.iter().flat_map(|participant| {
                TALKER_TYPES
                    .into_iter()
                    .flat_map(|t| participant.registered(t.into(), &AttributeFilter::Any))
                    .filter_map(|attribute| attribute.value().stream_id())
            })
        };
        // fewer registrations than the limit need no distinct count
        let mut count = 0;
        for id in registered() {
            if id == stream_id {
                return true;
            }
            count += 1;
        }
        count < max || registered().collect::<BTreeSet<_>>().len() < max
    }

    /// 35.2.2.8: a registered Talker for the stream differs in an immutable field.
    fn first_value_conflicts(participant: &Participant<MsrpValue>, talker: &MsrpTalker) -> bool {
        let filter = AttributeFilter::Index(talker.stream_id.0);
        TALKER_TYPES
            .into_iter()
            .flat_map(|t| participant.registered(t.into(), &filter))
            .filter_map(|attribute| attribute.value().as_talker())
            .any(|registered| !registered.is_equal_identity(talker))
    }

    /// 35.2.6: a peer's Talker of one type supersedes its registration of the other.
    fn deregister_opposite_talker(
        &self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        port: PortId,
        value: &MsrpValue,
    ) {
        let Some(opposite) = value.msrp_attribute_type().opposite_attribute_type() else {
            return;
        };
        let Some(participant) = participants.get(BASE, port) else {
            return;
        };
        let filter = AttributeFilter::Index(value.stream_id().map_or(0, |id| id.0));
        let registered: Vec<MsrpValue> = participant
            .registered(opposite.into(), &filter)
            .map(|attribute| *attribute.value())
            .collect();
        for value in registered {
            let _ = participants.deregister(self, env, BASE, port, &value, EventSource::Peer);
        }
    }

    fn talker_joined<B: MsrpBridge, P>(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<MsrpValue>,
        talker: &MsrpTalker,
    ) -> MrpResult<()> {
        let port = indication.port;
        let participant = participants
            .get(indication.context, port)
            .ok_or(MrpError::ParticipantNotFound)?;
        let stream_id = talker.stream_id;
        if Self::first_value_conflicts(participant, talker) {
            // reject the newcomer, keep the original, fail the stream until withdrawn
            let name = PortName(cx.env.ports, port);
            error!("MSRP: stream {stream_id} FirstValue conflict on {name}; failing");
            self.first_value_violations
                .entry(stream_id)
                .or_default()
                .insert(port);
            let _ = participants.deregister(
                &*self,
                &mut cx.env,
                indication.context,
                port,
                &indication.value,
                EventSource::Peer,
            );
        } else {
            if let Some(ports) = self.first_value_violations.get_mut(&stream_id) {
                ports.remove(&port);
            }
            if indication.source == EventSource::Peer {
                self.deregister_opposite_talker(participants, &mut cx.env, port, &indication.value);
            }
        }
        Ok(())
    }

    fn setup_flow_control<B: MsrpBridge>(&self, bridge: &mut B, port: &Port) {
        if !self.config.disable_flow_control
            || !(bridge.is_avb_capable(port) || self.config.force_avb_capable)
        {
            return;
        }
        // 802.1BA 6.4: AVB ports do not use 802.3x flow control
        if let Err(e) = bridge.set_flow_control(port, false) {
            warn!("MSRP: failed to disable flow control on port {port}: {e}");
        }
    }

    /// Sets up an AVB port's queues and filtering, returning the SR class priority map to
    /// record; None when the port is neither AVB capable nor forced.
    fn configure_avb_capable_port<B: MsrpBridge, P>(
        &mut self,
        participants: &ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        port: &Port,
    ) -> MrpResult<Option<SrClassPriorityMap>> {
        let avb_capable = cx.bridge.is_avb_capable(port);
        let force = self.config.force_avb_capable;
        if !avb_capable && !force {
            return Ok(None);
        }
        let queues = self.config.sr_class_queues(cx.bridge.tx_queue_count());
        debug!("MSRP: port {port} SR class queues {}", Queues(&queues));
        // admission control first, so it is up before the queues
        self.apply_port_filtering(participants, cx, port.id);
        let default_map = default_sr_class_priority_map();
        if self.config.configure_egress_queues || self.config.configure_ingress_queues {
            if self.config.configure_egress_queues {
                // a fresh port has nothing to remove; that must not abort the configure
                let _ = cx.bridge.unconfigure_egress_queues(port);
                cx.bridge
                    .configure_egress_queues(port, &default_map, &queues, force)
                    .map_err(MrpError::bridge)?;
            }
            if self.config.configure_ingress_queues
                && let Err(e) =
                    cx.bridge
                        .configure_ingress_queues(port, &default_map, &queues, force)
            {
                error!("MSRP: failed to configure ingress queues for port {port}: {e}");
            }
            Ok(Some(default_map))
        } else if avb_capable {
            Ok(Some(
                cx.bridge.sr_class_priority_map(port).unwrap_or_default(),
            ))
        } else {
            warn!("MSRP: forcing port {port} to advertise as AVB capable");
            Ok(Some(default_map))
        }
    }

    fn unconfigure_port<B: MsrpBridge>(&mut self, bridge: &mut B, port: &Port) {
        let force = self.config.force_avb_capable;
        if !(bridge.is_avb_capable(port) || force) {
            return;
        }
        if self.config.configure_egress_queues
            && let Err(e) = bridge.unconfigure_egress_queues(port)
        {
            error!("MSRP: failed to unconfigure queues for port {port}: {e}");
        }
        if self.config.configure_ingress_queues {
            let queues = self.config.sr_class_queues(bridge.tx_queue_count());
            if let Err(e) = bridge.unconfigure_ingress_queues(
                port,
                &default_sr_class_priority_map(),
                &queues,
                force,
            ) {
                error!("MSRP: failed to unconfigure ingress queues for port {port}: {e}");
            }
        }
        // skipped once shutdown has withdrawn it
        if self.config.admission_filtering
            && self.filtering_applied.contains_key(&port.id)
            && let Err(e) = bridge.unconfigure_sr_class_filtering(port)
        {
            error!("MSRP: failed to reset admission control on port {port}: {e}");
        }
    }

    /// REGISTER_STREAM.request (35.2.3.1.2): declares a Talker Advertise or Failed on every
    /// port, replacing a declaration of the other type (35.2.6).
    ///
    /// # Errors
    /// `InvalidAttributeValue` for a value other than a Talker, or a participant error.
    pub fn register_stream(
        &self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        value: &MsrpValue,
    ) -> MrpResult<()> {
        let (Some(talker), Some(opposite)) = (
            value.as_talker(),
            value.msrp_attribute_type().opposite_attribute_type(),
        ) else {
            return Err(MrpError::InvalidAttributeValue);
        };
        let ports: Vec<PortId> = participants
            .in_context(BASE)
            .map(Participant::port)
            .collect();
        for port in ports {
            let replacing = self.leave_declared(
                participants,
                env,
                port,
                talker.stream_id,
                &[opposite],
                EventSource::Application,
            );
            participants.join(
                self,
                env,
                BASE,
                port,
                None,
                value,
                !replacing,
                EventSource::Application,
            )?;
        }
        Ok(())
    }

    /// DEREGISTER_STREAM.request (35.2.3.1.3): withdraws the locally declared Talker.
    ///
    /// # Errors
    /// `ParticipantNotFound` if no Talker was declared.
    pub fn deregister_stream(
        &self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        stream_id: MsrpStreamId,
    ) -> MrpResult<()> {
        let ports: Vec<PortId> = participants
            .in_context(BASE)
            .map(Participant::port)
            .collect();
        let mut declared = false;
        for port in ports {
            declared |= self.leave_declared(
                participants,
                env,
                port,
                stream_id,
                &TALKER_TYPES,
                EventSource::Application,
            );
        }
        if declared {
            Ok(())
        } else {
            Err(MrpError::ParticipantNotFound)
        }
    }

    /// REGISTER_ATTACH.request (35.2.3.1.6): declares a Listener on every port, or one.
    ///
    /// # Errors
    /// `InvalidAttributeValue` for a Talker declaration type, or a participant error.
    pub fn register_attach(
        &self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        stream_id: MsrpStreamId,
        declaration: MsrpDeclarationType,
        port: Option<PortId>,
    ) -> MrpResult<()> {
        let subtype = declaration
            .attribute_subtype()
            .ok_or(MrpError::InvalidAttributeValue)?;
        let value = MsrpValue::Listener(stream_id);
        let ports: Vec<PortId> = participants
            .in_context(BASE)
            .map(Participant::port)
            .filter(|id| port.is_none_or(|port| port == *id))
            .collect();
        let filter = AttributeFilter::Index(stream_id.0);
        for id in ports {
            // a changed Declaration Type replaces the existing declaration (35.2.6)
            let declared = participants.get(BASE, id).is_some_and(|participant| {
                participant
                    .attributes_matching(MsrpAttributeType::Listener.into(), &filter)
                    .any(Attribute::is_declared)
            });
            participants.join(
                self,
                env,
                BASE,
                id,
                Some(subtype.into()),
                &value,
                !declared,
                EventSource::Application,
            )?;
        }
        Ok(())
    }

    /// DEREGISTER_ATTACH.request (35.2.3.1.7): withdraws the locally declared Listener.
    pub fn deregister_attach(
        &self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        stream_id: MsrpStreamId,
        port: Option<PortId>,
    ) {
        let ports: Vec<PortId> = participants
            .in_context(BASE)
            .map(Participant::port)
            .filter(|id| port.is_none_or(|port| port == *id))
            .collect();
        for id in ports {
            self.leave_declared(
                participants,
                env,
                id,
                stream_id,
                &[MsrpAttributeType::Listener],
                EventSource::Application,
            );
        }
    }
}

impl ApplicationCodec for MsrpApplication {
    type Value = MsrpValue;

    fn name(&self) -> &'static str {
        Msrp.name()
    }

    fn group_address(&self) -> Eui48 {
        Msrp.group_address()
    }

    fn ether_type(&self) -> u16 {
        Msrp.ether_type()
    }

    fn protocol_version(&self) -> ProtocolVersion {
        Msrp.protocol_version()
    }

    fn has_attribute_list_length(&self) -> bool {
        Msrp.has_attribute_list_length()
    }

    fn valid_attribute_types(&self) -> RangeInclusive<AttributeType> {
        Msrp.valid_attribute_types()
    }

    fn has_attribute_subtype(&self, attribute_type: AttributeType) -> bool {
        Msrp.has_attribute_subtype(attribute_type)
    }

    fn is_undefined_subtype(
        &self,
        attribute_type: AttributeType,
        subtype: AttributeSubtype,
    ) -> bool {
        Msrp.is_undefined_subtype(attribute_type, subtype)
    }

    fn make_null_value(&self, attribute_type: AttributeType) -> Result<MsrpValue> {
        Msrp.make_null_value(attribute_type)
    }

    fn deserialize(
        &self,
        attribute_type: AttributeType,
        input: &mut Cursor<'_>,
    ) -> Result<MsrpValue> {
        Msrp.deserialize(attribute_type, input)
    }
}

impl Application for MsrpApplication {
    /// Only the base spanning tree context, for now.
    fn non_base_contexts_supported(&self) -> bool {
        false
    }

    fn administrative_control(&self, _attribute_type: AttributeType) -> AdministrativeControl {
        AdministrativeControl::default()
    }

    fn registrar_leave_immediate(&self) -> bool {
        self.config.leave_immediate
    }

    /// Talker Registrars are held MT once the global Talker limit is reached.
    fn is_registration_allowed(
        &self,
        participants: &ParticipantSet<MsrpValue>,
        _port: &Port,
        _subtype: Option<AttributeSubtype>,
        value: &MsrpValue,
    ) -> bool {
        match value {
            MsrpValue::TalkerAdvertise(talker) | MsrpValue::TalkerFailed(talker, _) => {
                self.talker_registration_permitted(participants, talker.stream_id)
            }
            MsrpValue::Listener(_) | MsrpValue::Domain(_) => true,
        }
    }
}

impl<B: MsrpBridge, P: MsrpPeers> ApplicationHooks<B, P> for MsrpApplication {
    fn on_context_added(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        if context != BASE {
            // a stream's destination entry only offloads on a port in its VLAN
            self.vlan_membership_changed(participants, context, ports);
            return Ok(());
        }
        self.system_id = Some(cx.bridge.system_id());
        let table = cx.env.ports;
        let mut configured = BTreeMap::new();
        for port in ports.iter().filter_map(|id| table.get(id)) {
            self.setup_flow_control(cx.bridge, port);
            let map = match self.configure_avb_capable_port(participants, cx, port) {
                Ok(Some(map)) => map,
                Ok(None) => {
                    debug!("MSRP: port {port} is not AVB capable, skipping");
                    continue;
                }
                // left map-less, so a later update retries it
                Err(e) => {
                    error!("MSRP: failed to configure AVB port {port}: {e}");
                    continue;
                }
            };
            debug!("MSRP: port {port} priorities {}", Priorities(&map));
            configured.insert(port.id, (map, cx.bridge.pfc_enabled_priorities(port)));
        }
        let classes = self.config.sr_classes();
        for port in ports.iter().filter_map(|id| table.get(id)) {
            let enabled = cx.bridge.is_avb_capable(port) || self.config.force_avb_capable;
            let mut state = MsrpPortState::new(
                enabled,
                port.link_speed,
                port.stp_port_state,
                &classes,
                self.config.sr_pvid,
            );
            if let Some((map, pfc)) = configured.remove(&port.id) {
                state.sr_class_priority_map = map;
                state.pfc_enabled_priorities = pfc;
            }
            self.port_states.insert(port.id, state);
        }
        for &port in ports {
            self.declare_domains(participants, &mut cx.env, port)?;
        }
        Ok(())
    }

    fn on_context_updated(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        if context != BASE {
            return Ok(());
        }
        let table = cx.env.ports;
        let force = self.config.force_avb_capable;
        // a Forwarding change in the same update was planned against the stale state
        let mut replan = false;
        for port in ports.iter().filter_map(|id| table.get(id)) {
            // credits, admission and the per-hop latency depend on the link speed; 0 is
            // unknown (link down), not a speed the shapers could be computed for
            if port.link_speed != 0
                && let Some(state) = self.port_states.get_mut(&port.id)
                && state.link_speed != port.link_speed
            {
                state.link_speed = port.link_speed;
                state.invalidate();
                self.reprogram_shapers(cx, port);
                replan = true;
            }
            let avb_capable = cx.bridge.is_avb_capable(port);
            if !force && let Some(state) = self.port_states.get_mut(&port.id) {
                if state.enabled != avb_capable {
                    info!("MSRP: port {port} changed isAvbCapable, now {avb_capable}");
                    // the link flapped: re-sample the per-hop latency
                    state.invalidate();
                    replan = true;
                }
                state.enabled = avb_capable;
            }
        }
        self.system_id = Some(cx.bridge.system_id());
        // a port that became AVB capable after it was added is configured now
        for port in ports.iter().filter_map(|id| table.get(id)) {
            let unconfigured = self
                .port_states
                .get(&port.id)
                .is_some_and(|state| state.sr_class_priority_map.is_empty());
            if !unconfigured || !(force || cx.bridge.is_avb_capable(port)) {
                continue;
            }
            match self.configure_avb_capable_port(participants, cx, port) {
                Ok(Some(map)) if !map.is_empty() => self.set_sr_class_priority_map(port.id, map),
                Ok(_) => {}
                // left map-less, so a later update retries it
                Err(e) => error!("MSRP: failed to configure late-AVB-capable port {port}: {e}"),
            }
        }
        for &port in ports {
            self.declare_domains(participants, &mut cx.env, port)?;
        }
        if replan {
            self.force_update_active_streams(participants);
        }
        Ok(())
    }

    fn on_context_removed(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        if context != BASE {
            self.vlan_membership_changed(participants, context, ports);
            return Ok(());
        }
        let config = &self.config;
        if config.configure_egress_queues
            || config.configure_ingress_queues
            || config.admission_filtering
        {
            for port in ports.iter().filter_map(|id| cx.env.ports.get(id)) {
                self.unconfigure_port(cx.bridge, port);
            }
        }
        let vanished: BTreeSet<PortId> = ports.iter().copied().collect();
        for port in &vanished {
            debug!("MSRP: port {} removed", PortName(cx.env.ports, *port));
            self.port_states.remove(port);
            self.filtering_applied.remove(port);
        }
        // a conflict whose registration vanished with its port sees no withdraw
        self.first_value_violations.retain(|_, ports| {
            ports.retain(|port| !vanished.contains(port));
            !ports.is_empty()
        });
        // the bridge drops entries on a vanished port
        self.groups.retain(|_, group| {
            group.ports.retain(|port| !vanished.contains(port));
            !group.ports.is_empty()
        });
        Ok(())
    }

    fn on_join_indication(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<MsrpValue>,
    ) -> MrpResult<Propagation> {
        let IndicationKind::Join { is_new } = indication.kind else {
            return Ok(Propagation::Suppress);
        };
        // MSRP propagates through its own recompute, never generic MAP (35.2.4)
        if indication.source == EventSource::Map {
            return Ok(Propagation::Suppress);
        }
        let port = indication.port;
        if let Some(bridge_port) = cx.env.ports.get(&port) {
            self.update_as_capable(cx.bridge, bridge_port);
        }
        match indication.value {
            MsrpValue::TalkerAdvertise(talker) | MsrpValue::TalkerFailed(talker, _) => {
                self.talker_joined(participants, cx, indication, &talker)?;
                if is_new {
                    self.received_new
                        .entry(talker.stream_id)
                        .or_default()
                        .insert(port);
                }
                self.pending.mark(talker.stream_id);
            }
            MsrpValue::Listener(stream_id) => {
                if is_new {
                    self.received_new.entry(stream_id).or_default().insert(port);
                }
                self.pending.mark(stream_id);
            }
            MsrpValue::Domain(domain) => self.domain_joined(participants, cx, port, domain)?,
        }
        Ok(Propagation::Suppress)
    }

    fn on_leave_indication(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<MsrpValue>,
    ) -> MrpResult<Propagation> {
        if indication.source == EventSource::Map {
            return Ok(Propagation::Suppress);
        }
        let port = indication.port;
        if let Some(bridge_port) = cx.env.ports.get(&port) {
            self.update_as_capable(cx.bridge, bridge_port);
        }
        match indication.value {
            MsrpValue::TalkerAdvertise(_)
            | MsrpValue::TalkerFailed(..)
            | MsrpValue::Listener(_) => {
                if let Some(stream_id) = indication.value.stream_id() {
                    self.pending.mark(stream_id);
                }
            }
            MsrpValue::Domain(_) => self.domain_left(participants, cx, port),
        }
        Ok(Propagation::Suppress)
    }

    /// MSRP re-derives declarations in its recompute instead of the generic 10.3 handling.
    fn forwarding_state_changed(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        state: Option<StpPortState>,
        context: MapContextIdentifier,
    ) -> MrpResult<()> {
        if context != BASE {
            return Ok(());
        }
        let Some(port_state) = self.port_states.get_mut(&port) else {
            return Ok(());
        };
        let was_forwarding = port_state.is_forwarding();
        port_state.stp_state = state.unwrap_or(StpPortState::Forwarding);
        if port_state.is_forwarding() == was_forwarding {
            return Ok(());
        }
        info!(
            "MSRP: port {} spanning-tree state now {:?}",
            PortName(cx.env.ports, port),
            port_state.stp_state
        );
        // a topology change can move the worst-case latency (35.2.2.8.6); re-declarations
        // from this port are New (10.3 a)
        port_state.invalidate();
        self.tc_detected.insert(port);
        self.force_update_active_streams(participants);
        Ok(())
    }

    fn indications_drained(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
    ) {
        self.recompute(participants, cx);
    }

    /// No PeriodicTransmission (ProAV Bridge 9.1): the tick re-samples asCapable where the
    /// platform does not report changes, or has not yet given a value.
    fn periodic(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
    ) -> MrpResult<()> {
        let table = cx.env.ports;
        let ports: Vec<PortId> = participants
            .in_context(BASE)
            .map(Participant::port)
            .collect();
        let mut changed = false;
        for port in ports.iter().filter_map(|id| table.get(id)) {
            let known = self
                .port_states
                .get(&port.id)
                .is_some_and(|state| state.as_capable.is_some());
            if known && cx.bridge.notifies_as_capable(port) {
                continue;
            }
            changed |= self.update_as_capable(cx.bridge, port);
        }
        if changed && !self.config.ignore_as_capable {
            self.replan_registered_talkers(participants);
        }
        Ok(())
    }

    /// Withdraws the stream reservation entries and admission filtering we programmed.
    fn shutdown(
        &mut self,
        _participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
    ) {
        self.shut_down = true;
        let streams: Vec<MsrpStreamId> = self.groups.keys().copied().collect();
        for stream_id in streams {
            self.reconcile_group(cx, stream_id, None, &BTreeMap::new());
        }
        let queues = self.config.sr_class_queues(cx.bridge.tx_queue_count());
        for (id, state) in &mut self.port_states {
            if std::mem::take(&mut state.reservations).is_empty() {
                continue;
            }
            state.stream_epochs.clear();
            let Some(port) = cx.env.ports.get(id) else {
                continue;
            };
            if let Err(e) = program_credit_based_shapers(cx.bridge, port, &queues, &BTreeMap::new())
            {
                error!("MSRP: failed to clear shapers on port {port}: {e}");
            }
        }
        if !self.config.admission_filtering {
            return;
        }
        let ports: Vec<PortId> = self.filtering_applied.keys().copied().collect();
        for port in ports.iter().filter_map(|id| cx.env.ports.get(id)) {
            match cx.bridge.unconfigure_sr_class_filtering(port) {
                Ok(()) => {
                    self.filtering_applied.remove(&port.id);
                }
                Err(e) => error!("MSRP: failed to reset admission control on port {port}: {e}"),
            }
        }
    }
}
