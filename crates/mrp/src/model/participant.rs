// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use log::{Level, debug, log_enabled, trace, warn};

use crate::base::event::{AttributeEvent, EventSource, ProtocolEvent, StateMachineHandlerFlags};
use crate::base::pdu::{LeaveAllEvent, Message, Mrpdu, VectorAttribute, max_vector_values};
use crate::base::types::{AttributeSubtype, AttributeType, MapContextIdentifier};
use crate::base::value::AttributeValue;

use super::applicant::{ApplicantAction, ApplicantState};
use super::application::{
    ApplicantAdministrativeControl, Application, Indication, IndicationKind,
    RegistrarAdministrativeControl,
};
use super::attribute::{Attribute, AttributeFilter};
use super::bridge::Bridge;
use super::env::{Env, MrpFlags};
use super::error::{MrpError, MrpResult};
use super::leave_all::{LeaveAll, LeaveAllAction, LeaveAllState};
use super::port::{PortId, PortLabel};
use super::registrar::{Registrar, RegistrarAction, RegistrarState};
use super::timer::{Timer, earliest};

/// The participant variants of 10.6 that are modelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParticipantType {
    Full,
    PointToPoint,
}

/// An attribute event queued for the next MRPDU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxEvent<V> {
    pub event: AttributeEvent,
    pub value: V,
    pub subtype: Option<AttributeSubtype>,
    pub encoding_optional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueuedEvent<V> {
    Attribute(TxEvent<V>),
    LeaveAll(AttributeType),
}

impl<V: AttributeValue> EnqueuedEvent<V> {
    #[must_use]
    pub fn attribute_type(&self) -> AttributeType {
        match self {
            Self::Attribute(event) => event.value.attribute_type(),
            Self::LeaveAll(attribute_type) => *attribute_type,
        }
    }

    /// The coalescing key: the attribute index, None for LeaveAll.
    #[must_use]
    pub fn index(&self) -> Option<u64> {
        match self {
            Self::Attribute(event) => Some(event.value.index()),
            Self::LeaveAll(_) => None,
        }
    }
}

/// Events queued during one transmit opportunity: per (type, index), one per identity.
#[derive(Debug, Clone)]
pub struct TxQueue<V> {
    events: BTreeMap<AttributeType, BTreeMap<Option<u64>, Vec<EnqueuedEvent<V>>>>,
}

impl<V> Default for TxQueue<V> {
    fn default() -> Self {
        Self {
            events: BTreeMap::new(),
        }
    }
}

impl<V: AttributeValue> TxQueue<V> {
    /// Queues an event, replacing any earlier one for the same attribute (or LeaveAll).
    pub fn enqueue(&mut self, event: EnqueuedEvent<V>) {
        let slot = self
            .events
            .entry(event.attribute_type())
            .or_default()
            .entry(event.index())
            .or_default();
        let same = slot.iter_mut().find(|queued| match (&**queued, &event) {
            (EnqueuedEvent::Attribute(a), EnqueuedEvent::Attribute(b)) => {
                a.value.is_equal_identity(&b.value)
            }
            _ => true,
        });
        match same {
            Some(queued) => *queued = event,
            None => slot.push(event),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Packs the queue into Messages: ascending indices, coalesced only along exact increment
    /// chains, with trailing optional events trimmed; each vector fits an MRPDU of `max_length`.
    ///
    /// # Errors
    /// `UnknownAttributeType` for a LeaveAll of a type the application lacks.
    pub fn pack<A: Application<Value = V>>(
        &self,
        app: &A,
        max_length: usize,
    ) -> MrpResult<Vec<Message<V>>> {
        let mut messages = Vec::new();
        for (&attribute_type, events) in &self.events {
            let leave_all = if events.contains_key(&None) {
                LeaveAllEvent::LeaveAll
            } else {
                LeaveAllEvent::NullLeaveAllEvent
            };
            let attribute_events: Vec<&TxEvent<V>> = events
                .values()
                .flatten()
                .filter_map(|event| match event {
                    EnqueuedEvent::Attribute(event) => Some(event),
                    EnqueuedEvent::LeaveAll(_) => None,
                })
                .collect();
            let has_subtype = app.has_attribute_subtype(attribute_type);
            let max_values = max_vector_values(
                attribute_events
                    .first()
                    .map_or(0, |e| e.value.to_bytes().len()),
                has_subtype,
                app.has_attribute_list_length(),
                max_length,
            );
            let mut vectors: Vec<VectorAttribute<V>> = chunk(&attribute_events, max_values)
                .into_iter()
                .filter_map(|chunk| {
                    let first = chunk.first()?.value.clone();
                    Some(if has_subtype {
                        let events: Vec<_> = chunk
                            .iter()
                            .map(|e| (e.event, e.subtype.unwrap_or_default()))
                            .collect();
                        VectorAttribute::with_subtypes(leave_all, first, &events)
                    } else {
                        let events: Vec<_> = chunk.iter().map(|e| e.event).collect();
                        VectorAttribute::new(leave_all, first, &events)
                    })
                })
                .collect();
            if vectors.is_empty() && leave_all == LeaveAllEvent::LeaveAll {
                let null = app.make_null_value(attribute_type)?;
                vectors.push(VectorAttribute::new(LeaveAllEvent::LeaveAll, null, &[]));
            }
            if !vectors.is_empty() {
                messages.push(Message::new(attribute_type, vectors));
            }
        }
        Ok(messages)
    }
}

/// Splits sorted events into vectors of at most `max_values`: value[i] must equal value[i-1] + 1
/// exactly (the receiver reconstructs from FirstValue); optional events never start or end one.
fn chunk<'a, V: AttributeValue>(
    events: &[&'a TxEvent<V>],
    max_values: usize,
) -> Vec<Vec<&'a TxEvent<V>>> {
    fn finalize<'a, V>(chunk: &mut Vec<&'a TxEvent<V>>, chunks: &mut Vec<Vec<&'a TxEvent<V>>>) {
        while chunk.last().is_some_and(|e| e.encoding_optional) {
            chunk.pop();
        }
        if !chunk.is_empty() {
            chunks.push(std::mem::take(chunk));
        }
    }

    let mut chunks = Vec::new();
    let mut current: Vec<&TxEvent<V>> = Vec::new();
    for &event in events {
        let chains = current.len() < max_values
            && current
                .last()
                .and_then(|previous| previous.value.make_value(1).ok())
                .is_some_and(|expected| expected == event.value);
        if chains {
            current.push(event);
        } else {
            finalize(&mut current, &mut chunks);
            current.clear();
            if !event.encoding_optional {
                current.push(event);
            }
        }
    }
    finalize(&mut current, &mut chunks);
    chunks
}

/// Locates an attribute: (type, index) bucket and position within it.
pub(crate) type Slot = (AttributeType, u64, usize);

/// One MRP participant: an application's state machines on one port and MAP context (10.6).
#[derive(Debug, Clone)]
pub struct Participant<V> {
    port: PortId,
    context: MapContextIdentifier,
    kind: ParticipantType,
    /// same-index, different-identity values coexist in one bucket
    attributes: BTreeMap<(AttributeType, u64), Vec<Attribute<V>>>,
    generation: u64,
    leave_all: LeaveAll,
    join_timer: Timer,
    /// lower bound on the earliest running leavetimer (exact after a scan)
    leave_timer_floor: Option<Duration>,
    tx_timestamps: VecDeque<Duration>,
}

impl<V: AttributeValue> Participant<V> {
    pub(crate) fn new(env: &mut Env<'_>, port: PortId, context: MapContextIdentifier) -> Self {
        let point_to_point = env.ports.get(&port).is_some_and(|p| p.is_point_to_point);
        let kind = if env.flags.contains(MrpFlags::FORCE_FULL_PARTICIPANT) || !point_to_point {
            ParticipantType::Full
        } else {
            ParticipantType::PointToPoint
        };
        Self {
            port,
            context,
            kind,
            attributes: BTreeMap::new(),
            generation: 0,
            leave_all: LeaveAll::new(env.timers.leave_all_time, env.now, env.rng),
            join_timer: Timer::default(),
            leave_timer_floor: None,
            tx_timestamps: VecDeque::new(),
        }
    }

    #[must_use]
    pub fn port(&self) -> PortId {
        self.port
    }

    #[must_use]
    pub fn context(&self) -> MapContextIdentifier {
        self.context
    }

    #[must_use]
    pub fn kind(&self) -> ParticipantType {
        self.kind
    }

    #[must_use]
    pub fn leave_all_state(&self) -> LeaveAllState {
        self.leave_all.state()
    }

    #[must_use]
    pub fn join_timer(&self) -> &Timer {
        &self.join_timer
    }

    /// Every attribute, declared, registered or merely tracked.
    pub fn attributes(&self) -> impl Iterator<Item = &Attribute<V>> {
        self.attributes.values().flatten()
    }

    /// The (type, index) buckets a filter can match: one, unless it is `Any`.
    fn buckets<'a>(
        &'a self,
        attribute_type: AttributeType,
        filter: &AttributeFilter<V>,
    ) -> impl Iterator<Item = (u64, &'a Vec<Attribute<V>>)> + 'a {
        let range = match filter {
            AttributeFilter::Any => Some((attribute_type, 0)..=(attribute_type, u64::MAX)),
            _ => filter
                .index()
                .map(|index| (attribute_type, index)..=(attribute_type, index)),
        };
        range
            .into_iter()
            .flat_map(|range| self.attributes.range(range))
            .map(|(&(_, index), bucket)| (index, bucket))
    }

    /// Attributes of a type matching the filter, registered or not.
    pub fn attributes_matching<'a>(
        &'a self,
        attribute_type: AttributeType,
        filter: &'a AttributeFilter<V>,
    ) -> impl Iterator<Item = &'a Attribute<V>> + 'a {
        self.buckets(attribute_type, filter)
            .flat_map(|(_, bucket)| bucket.iter())
            .filter(move |attribute| filter.matches(&attribute.value))
    }

    /// Registered (Registrar IN or LV) attributes of a type matching the filter.
    pub fn registered<'a>(
        &'a self,
        attribute_type: AttributeType,
        filter: &'a AttributeFilter<V>,
    ) -> impl Iterator<Item = &'a Attribute<V>> + 'a {
        self.attributes_matching(attribute_type, filter)
            .filter(|attribute| attribute.is_registered())
    }

    /// (subtype, value) of each registered attribute matching the filter.
    #[must_use]
    pub fn find_attributes(
        &self,
        attribute_type: AttributeType,
        filter: &AttributeFilter<V>,
    ) -> Vec<(Option<AttributeSubtype>, V)> {
        self.registered(attribute_type, filter)
            .map(|attribute| (attribute.subtype, attribute.value.clone()))
            .collect()
    }

    #[must_use]
    pub fn find_attribute(
        &self,
        attribute_type: AttributeType,
        filter: &AttributeFilter<V>,
    ) -> Option<(Option<AttributeSubtype>, V)> {
        self.registered(attribute_type, filter)
            .next()
            .map(|attribute| (attribute.subtype, attribute.value.clone()))
    }

    #[must_use]
    pub fn is_registered(
        &self,
        attribute_type: AttributeType,
        filter: &AttributeFilter<V>,
    ) -> bool {
        self.registered(attribute_type, filter).next().is_some()
    }

    /// The most recently registered matching value (by MT -> IN order).
    #[must_use]
    pub fn newest_registered_value(
        &self,
        attribute_type: AttributeType,
        filter: &AttributeFilter<V>,
    ) -> Option<V> {
        self.registered(attribute_type, filter)
            .max_by(|a, b| a.recency_cmp(b))
            .map(|attribute| attribute.value.clone())
    }

    /// The earliest of this participant's timers (possibly early for a stopped leavetimer).
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        earliest(
            earliest(
                self.join_timer.deadline(),
                self.leave_all.timer().deadline(),
            ),
            self.leave_timer_floor,
        )
    }

    pub(crate) fn slot(&self, slot: Slot) -> Option<&Attribute<V>> {
        self.attributes.get(&(slot.0, slot.1))?.get(slot.2)
    }

    pub(crate) fn slot_mut(&mut self, slot: Slot) -> Option<&mut Attribute<V>> {
        self.attributes.get_mut(&(slot.0, slot.1))?.get_mut(slot.2)
    }

    pub(crate) fn find_slot(
        &self,
        attribute_type: AttributeType,
        filter: &AttributeFilter<V>,
    ) -> Option<Slot> {
        self.buckets(attribute_type, filter)
            .find_map(|(index, bucket)| {
                bucket
                    .iter()
                    .position(|a| filter.matches(&a.value))
                    .map(|position| (attribute_type, index, position))
            })
    }

    /// Finds the attribute matching the filter, creating it if allowed. An existing dynamic
    /// attribute becomes Registration Fixed by replacement, keeping its Applicant.
    pub(crate) fn find_or_create(
        &mut self,
        attribute_type: AttributeType,
        filter: &AttributeFilter<V>,
        subtype: Option<AttributeSubtype>,
        create: bool,
        administratively_registered: bool,
    ) -> MrpResult<Slot> {
        if let Some(slot) = self.find_slot(attribute_type, filter) {
            if administratively_registered
                && let Some(attribute) = self.slot_mut(slot)
                && !attribute.is_administratively_registered()
            {
                replace_registrar(attribute, true);
            }
            return Ok(slot);
        }
        if !create {
            return Err(MrpError::InvalidAttributeValue);
        }
        let value = filter.value().ok_or(MrpError::InvalidAttributeValue)?;
        let registrar = Some(Registrar::new(administratively_registered));
        let index = value.index();
        let bucket = self.attributes.entry((attribute_type, index)).or_default();
        bucket.push(Attribute::new(
            value,
            subtype,
            ApplicantState::Vo,
            registrar,
        ));
        Ok((attribute_type, index, bucket.len() - 1))
    }

    /// Clears Registration Fixed by replacement, keeping the Applicant.
    pub(crate) fn clear_administrative_registration(&mut self, slot: Slot) {
        if let Some(attribute) = self.slot_mut(slot) {
            replace_registrar(attribute, false);
        }
    }

    fn remove_slot(&mut self, slot: Slot) {
        let key = (slot.0, slot.1);
        if let Some(bucket) = self.attributes.get_mut(&key) {
            if slot.2 < bucket.len() {
                bucket.remove(slot.2);
            }
            if bucket.is_empty() {
                self.attributes.remove(&key);
            }
        }
    }

    fn sm_flags<A: Application<Value = V>>(
        &self,
        app: &A,
        attribute_type: AttributeType,
    ) -> StateMachineHandlerFlags {
        let mut flags = StateMachineHandlerFlags::empty();
        if self.kind == ParticipantType::PointToPoint {
            flags |= StateMachineHandlerFlags::OPER_POINT_TO_POINT_MAC;
        }
        let control = app.administrative_control(attribute_type);
        match control.registrar {
            RegistrarAdministrativeControl::NormalRegistration => {}
            RegistrarAdministrativeControl::RegistrationFixed => {
                flags |= StateMachineHandlerFlags::REGISTRATION_FIXED_NEW_PROPAGATED;
            }
            RegistrarAdministrativeControl::RegistrationForbidden => {
                flags |= StateMachineHandlerFlags::REGISTRATION_FORBIDDEN;
            }
        }
        if control.applicant == ApplicantAdministrativeControl::NewOnlyParticipant {
            // differs from Table 10-3 fn 12 (New-Only acts only on Begin!, New!, tx!): this
            // sets the Applicant-Only flag, whose behaviour is fn 1 (VO, not LO)
            flags |= StateMachineHandlerFlags::APPLICANT_ONLY_PARTICIPANT;
        }
        if app.registrar_leave_immediate() {
            flags |= StateMachineHandlerFlags::LEAVE_IMMEDIATE;
        }
        flags
    }

    /// Runs one event through an attribute's Registrar then Applicant, queueing any indication
    /// and returning any transmit event. A replacing event suppresses the Lv indication and GC.
    #[allow(clippy::too_many_arguments, reason = "the per-event inputs of 10.7")]
    pub(crate) fn handle<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        slot: Slot,
        event: ProtocolEvent,
        source: EventSource,
        replacing: bool,
        forbidden: bool,
        indications: &mut VecDeque<Indication<V>>,
    ) -> Option<TxEvent<V>> {
        let mut flags = self.sm_flags(app, slot.0);
        if replacing {
            flags |= StateMachineHandlerFlags::IS_REPLACING_SUBTYPE;
        }
        if forbidden {
            flags |= StateMachineHandlerFlags::REGISTRATION_FORBIDDEN;
        }
        let (port, context) = (self.port, self.context);
        let attribute = self
            .attributes
            .get_mut(&(slot.0, slot.1))?
            .get_mut(slot.2)?;
        trace!(
            "{}@{}: {event} from {source} on {} (A {} R {}, {flags})",
            app.name(),
            PortLabel(env.ports, port),
            attribute.value,
            attribute.applicant,
            attribute
                .registrar_state()
                .map_or_else(|| "-".to_string(), |state| state.to_string())
        );

        attribute.counters.count_received(event, source);

        let was_registered = attribute.is_registered();
        if let Some(registrar) = attribute.registrar.as_mut() {
            let action = registrar.handle(event, flags, env.now, env.timers.leave_time);
            if let Some(deadline) = registrar.leave_timer().deadline() {
                self.leave_timer_floor = earliest(self.leave_timer_floor, Some(deadline));
            }
            if let Some(action) = action
                && !replacing
            {
                indications.push_back(Indication {
                    context,
                    port,
                    attribute_type: slot.0,
                    subtype: attribute.subtype,
                    value: attribute.value.clone(),
                    kind: match action {
                        RegistrarAction::New => IndicationKind::Join { is_new: true },
                        RegistrarAction::Join => IndicationKind::Join { is_new: false },
                        RegistrarAction::Lv => IndicationKind::Leave,
                    },
                    source,
                });
            }
        }
        if !was_registered && attribute.is_registered() {
            self.generation += 1;
            attribute.generation = self.generation;
        }

        let registrar_state = attribute.registrar_state();
        let (action, tx_opportunity) = attribute.applicant.handle(event, registrar_state, flags);
        let tx = action.map(|action| {
            // a Registration Fixed Registrar never sends In/Empty/Leave (10.7.2)
            let action = if attribute.is_administratively_registered()
                && !matches!(
                    action,
                    ApplicantAction::SN | ApplicantAction::SJ | ApplicantAction::SJOptional
                ) {
                ApplicantAction::SJ
            } else {
                action
            };
            let is_in = registrar_state == Some(RegistrarState::In);
            let attribute_event = match action {
                ApplicantAction::SN => AttributeEvent::New,
                ApplicantAction::SJ | ApplicantAction::SJOptional if is_in => {
                    AttributeEvent::JoinIn
                }
                ApplicantAction::SJ | ApplicantAction::SJOptional => AttributeEvent::JoinMt,
                ApplicantAction::SL => AttributeEvent::Lv,
                ApplicantAction::S | ApplicantAction::SOptional if is_in => AttributeEvent::In,
                ApplicantAction::S | ApplicantAction::SOptional => AttributeEvent::Mt,
            };
            attribute.counters.count_sent(attribute_event);
            TxEvent {
                event: attribute_event,
                value: attribute.value.clone(),
                subtype: attribute.subtype,
                encoding_optional: action.is_encoding_optional(),
            }
        });
        let gc = !replacing && attribute.can_gc();

        if tx_opportunity {
            self.request_tx_opportunity(env, source);
        }
        if gc {
            self.remove_slot(slot);
        }
        tx
    }

    /// Applies an event to every attribute (of one type, if given), queueing transmit events.
    #[allow(clippy::too_many_arguments, reason = "the per-event inputs of 10.7")]
    pub(crate) fn apply_all<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        attribute_type: Option<AttributeType>,
        event: ProtocolEvent,
        source: EventSource,
        indications: &mut VecDeque<Indication<V>>,
        mut queue: Option<&mut TxQueue<V>>,
    ) {
        let keys: Vec<_> = self
            .attributes
            .iter()
            .filter(|((t, _), _)| attribute_type.is_none_or(|filter| *t == filter))
            .map(|(&key, bucket)| (key, bucket.len()))
            .collect();
        for ((t, index), len) in keys {
            // in reverse, so GC of the handled attribute leaves earlier positions intact
            for position in (0..len).rev() {
                let tx = self.handle(
                    app,
                    env,
                    (t, index, position),
                    event,
                    source,
                    false,
                    false,
                    indications,
                );
                if let (Some(tx), Some(queue)) = (tx, queue.as_deref_mut()) {
                    queue.enqueue(EnqueuedEvent::Attribute(tx));
                }
            }
        }
    }

    /// A subtype or payload replacement: reset the Registrar without a Leave indication.
    pub(crate) fn will_replace<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        slot: Slot,
        source: EventSource,
        indications: &mut VecDeque<Indication<V>>,
    ) {
        self.handle(
            app,
            env,
            slot,
            ProtocolEvent::RLvNow,
            source,
            true,
            false,
            indications,
        );
        self.request_tx_opportunity(env, source);
    }

    /// The LeaveAll state machine (10.7.9).
    pub(crate) fn handle_leave_all<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        event: ProtocolEvent,
        source: EventSource,
        indications: &mut VecDeque<Indication<V>>,
        queue: Option<&mut TxQueue<V>>,
    ) {
        let (action, tx_opportunity) = self.leave_all.handle(event);
        if tx_opportunity {
            self.request_tx_opportunity(env, EventSource::LeaveAll);
        }
        match action {
            Some(LeaveAllAction::StartLeaveAllTimer) => {
                self.leave_all.start_timer(env.now, env.rng);
            }
            Some(LeaveAllAction::SLa) => {
                debug!(
                    "{}@{}: sending LeaveAll, source {source}",
                    app.name(),
                    PortLabel(env.ports, self.port)
                );
                // 10.7.6.6: sLA also gives rise to rLA! against every attribute
                self.apply_all(
                    app,
                    env,
                    None,
                    ProtocolEvent::RLa,
                    source,
                    indications,
                    None,
                );
                if let Some(queue) = queue {
                    for attribute_type in app.valid_attribute_types() {
                        queue.enqueue(EnqueuedEvent::LeaveAll(attribute_type));
                    }
                }
            }
            None => {}
        }
    }

    /// Point-to-point: an immediate opportunity; shared media: random in [0, JoinTime) (10.7.11).
    pub(crate) fn request_tx_opportunity(&mut self, env: &mut Env<'_>, source: EventSource) {
        if self.join_timer.is_running() {
            return;
        }
        trace!(
            "{}: {source} requests TX opportunity",
            PortLabel(env.ports, self.port)
        );
        let point_to_point = env
            .ports
            .get(&self.port)
            .is_some_and(|p| p.is_point_to_point);
        let interval = if point_to_point {
            Duration::ZERO
        } else {
            env.rng.duration_below(env.timers.join_time)
        };
        self.join_timer.start(env.now, interval);
    }

    /// Fires whichever of this participant's timers are due at `now`.
    pub(crate) fn handle_timeout<A: Application<Value = V>, B: Bridge>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        bridge: &mut B,
        indications: &mut VecDeque<Indication<V>>,
    ) -> MrpResult<()> {
        let now = env.now;
        if self.leave_timer_floor.is_some_and(|floor| floor <= now) {
            self.fire_leave_timers(app, env, indications);
        }
        if self.leave_all.fire_timer(now) {
            self.handle_leave_all(
                app,
                env,
                ProtocolEvent::LeaveAllTimer,
                EventSource::LeaveAllTimer,
                indications,
                None,
            );
        }
        if self.join_timer.fire(now) {
            self.tx_opportunity(app, env, bridge, indications)?;
        }
        Ok(())
    }

    fn fire_leave_timers<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        indications: &mut VecDeque<Indication<V>>,
    ) {
        let now = env.now;
        let mut expired = Vec::new();
        for (&(t, index), bucket) in &mut self.attributes {
            for (position, attribute) in bucket.iter_mut().enumerate() {
                if attribute
                    .registrar
                    .as_mut()
                    .is_some_and(|registrar| registrar.fire_leave_timer(now))
                {
                    expired.push((t, index, position));
                }
            }
        }
        // in reverse, so GC leaves earlier positions intact
        for slot in expired.into_iter().rev() {
            self.handle(
                app,
                env,
                slot,
                ProtocolEvent::LeaveTimer,
                EventSource::LeaveTimer,
                false,
                false,
                indications,
            );
        }
        self.leave_timer_floor = self
            .attributes()
            .filter_map(|a| a.registrar.as_ref()?.leave_timer().deadline())
            .min();
    }

    fn tx_opportunity<A: Application<Value = V>, B: Bridge>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        bridge: &mut B,
        indications: &mut VecDeque<Indication<V>>,
    ) -> MrpResult<()> {
        let now = env.now;
        let source = EventSource::JoinTimer;
        let point_to_point = env
            .ports
            .get(&self.port)
            .is_some_and(|p| p.is_point_to_point);
        if point_to_point {
            // at most three transmit opportunities in any 1.5 x JoinTime (10.7.11)
            let window = env.timers.join_time * 3 / 2;
            self.tx_timestamps
                .retain(|&t| now.saturating_sub(t) <= window);
            if self.tx_timestamps.len() >= 3 {
                if let Some(&oldest) = self.tx_timestamps.front() {
                    trace!(
                        "{}: transmit rate limit reached",
                        PortLabel(env.ports, self.port)
                    );
                    self.join_timer
                        .start_at(oldest + window + Duration::from_nanos(1));
                }
                return Ok(());
            }
        }

        let mut queue = TxQueue::default();
        match self.leave_all.state() {
            LeaveAllState::Active => {
                // encode with the current Registrar states, then process the LeaveAll
                self.apply_all(
                    app,
                    env,
                    None,
                    ProtocolEvent::TxLa,
                    source,
                    indications,
                    Some(&mut queue),
                );
                self.handle_leave_all(
                    app,
                    env,
                    ProtocolEvent::Tx,
                    source,
                    indications,
                    Some(&mut queue),
                );
            }
            LeaveAllState::Passive => {
                self.apply_all(
                    app,
                    env,
                    None,
                    ProtocolEvent::Tx,
                    source,
                    indications,
                    Some(&mut queue),
                );
            }
        }

        // the MTU is the L2 payload, which an MRPDU must fit (10.8.2.8 c)
        let max_length = env.ports.get(&self.port).map_or(usize::MAX, |port| {
            usize::try_from(port.mtu).unwrap_or(usize::MAX)
        });
        let messages = queue.pack(app, max_length)?;
        if messages.is_empty() {
            return Ok(());
        }
        let port = env.ports.get(&self.port).ok_or(MrpError::PortNotFound)?;
        // one opportunity, several frames: each is attempted, the first failure reported
        let mut result = Ok(());
        for pdu in Mrpdu::fragment(app, messages, max_length) {
            log_pdu(app.name(), port, "TX", &pdu);
            let payload = pdu.to_bytes(app);
            if payload.len() > max_length {
                warn!(
                    "{}@{port}: {}-octet MRPDU exceeds the port MTU {max_length}",
                    app.name(),
                    payload.len()
                );
            }
            let packet = self.context.packet(
                app.group_address(),
                port.mac_address,
                app.ether_type(),
                payload,
            );
            if let Err(e) = bridge.tx(port, &packet)
                && result.is_ok()
            {
                result = Err(MrpError::bridge(e));
            }
        }
        if point_to_point {
            self.tx_timestamps.push_back(now);
        }
        result
    }
}

fn replace_registrar<V>(attribute: &mut Attribute<V>, fixed: bool) {
    attribute.registrar = Some(Registrar::new(fixed));
    attribute.generation = 0;
    attribute.counters = super::attribute::EventCounters::default();
}

/// Debug-logs a PDU; reserved event values render as "?" rather than failing.
pub(crate) fn log_pdu<V: AttributeValue>(
    name: &str,
    port: impl std::fmt::Display,
    direction: &str,
    pdu: &Mrpdu<V>,
) {
    if !log_enabled!(Level::Debug) {
        return;
    }
    for message in &pdu.messages {
        for vector in &message.attribute_list {
            let events = vector.attribute_events().map_or_else(
                |_| "?".to_string(),
                |events| {
                    let names: Vec<String> = events.iter().map(ToString::to_string).collect();
                    format!("[{}]", names.join(", "))
                },
            );
            let leave_all = if vector.leave_all_event() == LeaveAllEvent::LeaveAll {
                "LA"
            } else {
                "--"
            };
            let first = if vector.number_of_values() > 0 {
                vector.first_value.to_string()
            } else {
                "--".to_string()
            };
            let subtypes = vector.application_events().map(|subtypes| {
                let n = usize::from(vector.number_of_values());
                format!(" AS {:?}", subtypes.get(..n).unwrap_or(&subtypes))
            });
            debug!(
                "{name}@{port}: {direction}: AT {} {leave_all} AV {first} AE {events}{}",
                message.attribute_type,
                subtypes.unwrap_or_default()
            );
        }
    }
}
