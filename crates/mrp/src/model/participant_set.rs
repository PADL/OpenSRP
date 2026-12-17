// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use log::debug;

use crate::base::event::{EventSource, ProtocolEvent};
use crate::base::pdu::{LeaveAllEvent, Mrpdu};
use crate::base::types::{AttributeSubtype, AttributeType, MapContextIdentifier};
use crate::base::value::AttributeValue;

use super::application::{Application, Indication, IndicationKind};
use super::attribute::AttributeFilter;
use super::bridge::Bridge;
use super::env::Env;
use super::error::{MrpError, MrpResult};
use super::participant::{Participant, Slot};
use super::port::{Port, PortId, PortLabel};
use super::timer::earliest;

type Key = (MapContextIdentifier, PortId);

/// A registered attribute, as MAP sees it.
type Registration<V> = (AttributeType, Option<AttributeSubtype>, V);

/// All of one application's participants, plus the indications awaiting the application.
#[derive(Debug, Clone)]
pub struct ParticipantSet<V> {
    participants: BTreeMap<Key, Participant<V>>,
    indications: VecDeque<Indication<V>>,
}

impl<V> Default for ParticipantSet<V> {
    fn default() -> Self {
        Self {
            participants: BTreeMap::new(),
            indications: VecDeque::new(),
        }
    }
}

/// 10.3: Joins and Leaves from these sources are propagated by MAP.
fn should_propagate(source: EventSource) -> bool {
    match source {
        EventSource::JoinTimer
        | EventSource::Peer
        | EventSource::Application
        | EventSource::LeaveTimer => true,
        EventSource::Internal
        | EventSource::Map
        | EventSource::LeaveAll
        | EventSource::LeaveAllTimer
        | EventSource::PeriodicTimer => false,
    }
}

fn is_forwarding(env: &Env<'_>, port: PortId) -> bool {
    env.ports.get(&port).is_some_and(Port::is_forwarding)
}

impl<V: AttributeValue> ParticipantSet<V> {
    /// # Errors
    /// `PortAlreadyExists` if the port already has a participant in the context.
    pub fn add(
        &mut self,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
    ) -> MrpResult<()> {
        let key = (context, port);
        if self.participants.contains_key(&key) {
            return Err(MrpError::PortAlreadyExists);
        }
        self.participants
            .insert(key, Participant::new(env, port, context));
        Ok(())
    }

    pub fn remove(
        &mut self,
        context: MapContextIdentifier,
        port: PortId,
    ) -> Option<Participant<V>> {
        self.participants.remove(&(context, port))
    }

    #[must_use]
    pub fn get(&self, context: MapContextIdentifier, port: PortId) -> Option<&Participant<V>> {
        self.participants.get(&(context, port))
    }

    /// Every participant, ordered by context then port.
    pub fn iter(&self) -> impl Iterator<Item = &Participant<V>> {
        self.participants.values()
    }

    /// The participants of one context.
    pub fn in_context(
        &self,
        context: MapContextIdentifier,
    ) -> impl Iterator<Item = &Participant<V>> {
        self.participants
            .range((context, PortId(0))..=(context, PortId(u32::MAX)))
            .map(|(_, participant)| participant)
    }

    fn ports_in_context(&self, context: MapContextIdentifier) -> Vec<PortId> {
        self.in_context(context).map(Participant::port).collect()
    }

    fn participant_mut(&mut self, key: Key) -> MrpResult<&mut Participant<V>> {
        self.participants
            .get_mut(&key)
            .ok_or(MrpError::ParticipantNotFound)
    }

    pub(crate) fn pop_indication(&mut self) -> Option<Indication<V>> {
        self.indications.pop_front()
    }

    pub(crate) fn has_indications(&self) -> bool {
        !self.indications.is_empty()
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        self.participants
            .values()
            .map(Participant::next_deadline)
            .fold(None, earliest)
    }

    pub(crate) fn handle_timeout<A: Application<Value = V>, B: Bridge>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        bridge: &mut B,
    ) {
        for participant in self.participants.values_mut() {
            // as in Swift, a failed transmit (e.g. a down port) is not an error worth reporting
            if participant.next_deadline().is_some_and(|d| d <= env.now)
                && let Err(e) = participant.handle_timeout(app, env, bridge, &mut self.indications)
            {
                debug!(
                    "{}@{}: transmit failed: {e}",
                    app.name(),
                    PortLabel(env.ports, participant.port())
                );
            }
        }
    }

    /// Handles one event, consulting the registration veto for a registering event.
    #[allow(clippy::too_many_arguments, reason = "the per-event inputs of 10.7")]
    fn handle<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        key: Key,
        slot: Slot,
        event: ProtocolEvent,
        source: EventSource,
        replacing: bool,
    ) {
        let forbidden = event.indicates_registration()
            && self
                .participants
                .get(&key)
                .and_then(|participant| participant.slot(slot))
                .filter(|attribute| !attribute.is_registered())
                .zip(env.ports.get(&key.1))
                .is_some_and(|(attribute, port)| {
                    !app.is_registration_allowed(self, port, attribute.subtype, &attribute.value)
                });
        if let Some(participant) = self.participants.get_mut(&key) {
            if replacing {
                participant.will_replace(app, env, slot, source, &mut self.indications);
            } else {
                participant.handle(
                    app,
                    env,
                    slot,
                    event,
                    source,
                    false,
                    forbidden,
                    &mut self.indications,
                );
            }
        }
    }

    /// Processes a received MRPDU (10.6): LeaveAll first, then each vector's events.
    ///
    /// # Errors
    /// `ParticipantNotFound`, or a vector with a reserved event (the prefix stays applied).
    pub fn rx<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
        pdu: &Mrpdu<V>,
    ) -> MrpResult<()> {
        let key = (context, port);
        let source = EventSource::Peer;
        self.participant_mut(key)?;
        let mut leave_all = false;
        for message in &pdu.messages {
            // 10.7.5.20 b): rLA! occurs once per Message, before any of its
            // vectors, so a later vector cannot undo an earlier one's re-declarations.
            if message
                .attribute_list
                .iter()
                .any(|vector| vector.leave_all_event() == LeaveAllEvent::LeaveAll)
            {
                let participant = self
                    .participants
                    .get_mut(&key)
                    .ok_or(MrpError::ParticipantNotFound)?;
                participant.apply_all(
                    app,
                    env,
                    Some(message.attribute_type),
                    ProtocolEvent::RLa,
                    source,
                    &mut self.indications,
                    None,
                );
                leave_all = true;
            }
            for vector in &message.attribute_list {
                let events = vector.attribute_events()?;
                if events.len() < usize::from(vector.number_of_values()) {
                    return Err(MrpError::BadVectorAttribute);
                }
                let subtypes = vector.application_events();
                for (i, event) in (0u64..).zip(events) {
                    let subtype = subtypes
                        .as_ref()
                        .and_then(|s| s.get(usize::try_from(i).ok()?))
                        .copied();
                    // a value the PDU leaves undefined: its event is not applied
                    if subtype.is_some_and(|s| app.is_undefined_subtype(message.attribute_type, s))
                    {
                        continue;
                    }
                    self.rx_event(
                        app,
                        env,
                        key,
                        &vector.first_value,
                        i,
                        event.protocol_event(),
                        subtype,
                    );
                }
            }
        }
        if leave_all {
            let participant = self
                .participants
                .get_mut(&key)
                .ok_or(MrpError::ParticipantNotFound)?;
            participant.handle_leave_all(
                app,
                env,
                ProtocolEvent::RLa,
                source,
                &mut self.indications,
                None,
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments, reason = "one received vector position")]
    fn rx_event<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        key: Key,
        first_value: &V,
        offset: u64,
        event: ProtocolEvent,
        subtype: Option<AttributeSubtype>,
    ) {
        let source = EventSource::Peer;
        let attribute_type = first_value.attribute_type();
        let filter = AttributeFilter::Relative(first_value.clone(), offset);
        let Some(participant) = self.participants.get_mut(&key) else {
            return;
        };
        // an unreconstructible value (e.g. an index overflow) is skipped
        let Ok(slot) = participant.find_or_create(attribute_type, &filter, subtype, true, false)
        else {
            return;
        };
        if event.indicates_registration() {
            // 35.2.6: a changed FourPackedEvent behaves as leave + rejoin
            if let Some(subtype) = subtype
                && participant
                    .slot(slot)
                    .is_some_and(|a| a.subtype != Some(subtype))
            {
                self.handle(app, env, key, slot, ProtocolEvent::RLvNow, source, true);
                if let Some(attribute) = self.slot_mut(key, slot) {
                    attribute.subtype = Some(subtype);
                }
            }
            // a same-identity payload change resets the Registrar, then adopts the new value
            if let Ok(received) = first_value.make_value(offset)
                && self
                    .participants
                    .get(&key)
                    .and_then(|p| p.slot(slot))
                    .is_some_and(|a| a.value != received)
            {
                self.handle(app, env, key, slot, ProtocolEvent::RLvNow, source, true);
                if let Some(attribute) = self.slot_mut(key, slot) {
                    attribute.value = received;
                }
            }
        }
        self.handle(app, env, key, slot, event, source, false);
    }

    fn slot_mut(&mut self, key: Key, slot: Slot) -> Option<&mut super::attribute::Attribute<V>> {
        self.participants.get_mut(&key)?.slot_mut(slot)
    }

    fn locate(&self, key: Key, value: &V) -> Option<Slot> {
        self.participants.get(&key)?.find_slot(
            value.attribute_type(),
            &AttributeFilter::Identity(value.clone()),
        )
    }

    /// MAD_Join.request on one participant. A changed payload re-arms a quiet Applicant
    /// (periodic!); a changed subtype replaces the registration first.
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    #[allow(clippy::too_many_arguments, reason = "MAD_Join.request parameters")]
    pub fn join<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
        subtype: Option<AttributeSubtype>,
        value: &V,
        is_new: bool,
        source: EventSource,
    ) -> MrpResult<()> {
        let key = (context, port);
        let filter = AttributeFilter::Identity(value.clone());
        let participant = self.participant_mut(key)?;
        let slot =
            participant.find_or_create(value.attribute_type(), &filter, subtype, true, false)?;
        if let Some(attribute) = participant.slot_mut(slot)
            && attribute.value != *value
        {
            attribute.value = value.clone();
            self.handle(app, env, key, slot, ProtocolEvent::Periodic, source, false);
        }
        let Some(slot) = self.locate(key, value) else {
            return Ok(());
        };
        // apply a changed subtype even when re-declaring New, so New never carries a stale one
        if let Some(subtype) = subtype
            && self
                .participants
                .get(&key)
                .and_then(|p| p.slot(slot))
                .is_some_and(|a| a.subtype != Some(subtype))
        {
            self.handle(app, env, key, slot, ProtocolEvent::RLvNow, source, true);
            if let Some(attribute) = self.slot_mut(key, slot) {
                attribute.subtype = Some(subtype);
            }
        }
        let event = if is_new {
            ProtocolEvent::New
        } else {
            ProtocolEvent::Join
        };
        self.handle(app, env, key, slot, event, source, false);
        Ok(())
    }

    /// MAD_Leave.request on one participant.
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn leave<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
        value: &V,
        source: EventSource,
    ) -> MrpResult<()> {
        let key = (context, port);
        self.participant_mut(key)?;
        // with no state machine the Applicant is effectively VO: Lv! is no action (Table 10-3)
        if let Some(slot) = self.locate(key, value) {
            self.handle(app, env, key, slot, ProtocolEvent::Lv, source, false);
        }
        Ok(())
    }

    /// Deregisters immediately, as for a received Leave with an expired leavetimer.
    ///
    /// # Errors
    /// `ParticipantNotFound`, or `InvalidAttributeValue` if it has no such attribute.
    pub fn deregister<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
        value: &V,
        source: EventSource,
    ) -> MrpResult<()> {
        let key = (context, port);
        self.participant_mut(key)?;
        let slot = self
            .locate(key, value)
            .ok_or(MrpError::InvalidAttributeValue)?;
        self.handle(app, env, key, slot, ProtocolEvent::RLvNow, source, false);
        Ok(())
    }

    /// MAD_Join.request on every participant of a context, from the application.
    ///
    /// # Errors
    /// The first participant error.
    pub fn join_all<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        subtype: Option<AttributeSubtype>,
        value: &V,
        is_new: bool,
    ) -> MrpResult<()> {
        for port in self.ports_in_context(context) {
            self.join(
                app,
                env,
                context,
                port,
                subtype,
                value,
                is_new,
                EventSource::Application,
            )?;
        }
        Ok(())
    }

    /// MAD_Leave.request on every participant of a context, from the application.
    ///
    /// # Errors
    /// The first participant error.
    pub fn leave_all_participants<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        value: &V,
    ) -> MrpResult<()> {
        for port in self.ports_in_context(context) {
            self.leave(app, env, context, port, value, EventSource::Application)?;
        }
        Ok(())
    }

    fn apply<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        key: Key,
        event: ProtocolEvent,
        source: EventSource,
    ) -> MrpResult<()> {
        let participant = self
            .participants
            .get_mut(&key)
            .ok_or(MrpError::ParticipantNotFound)?;
        participant.apply_all(app, env, None, event, source, &mut self.indications, None);
        Ok(())
    }

    /// Flush! (10.7.5.2): deregister everything rapidly and restart the LeaveAll timer.
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn flush<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
    ) -> MrpResult<()> {
        let key = (context, port);
        let source = EventSource::Internal;
        self.apply(app, env, key, ProtocolEvent::Flush, source)?;
        self.participants
            .get_mut(&key)
            .ok_or(MrpError::ParticipantNotFound)?
            .handle_leave_all(
                app,
                env,
                ProtocolEvent::Flush,
                source,
                &mut self.indications,
                None,
            );
        Ok(())
    }

    /// Re-declare! (10.7.5.3).
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn redeclare<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
    ) -> MrpResult<()> {
        self.apply(
            app,
            env,
            (context, port),
            ProtocolEvent::ReDeclare,
            EventSource::Internal,
        )
    }

    /// 10.3 NOTE: a port leaving the active topology sends Lv for everything it declared;
    /// its registrations are unaffected.
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn withdraw_declarations<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
    ) -> MrpResult<()> {
        self.apply(
            app,
            env,
            (context, port),
            ProtocolEvent::Lv,
            EventSource::Internal,
        )
    }

    /// periodic! on every participant, or those of one context.
    pub fn periodic<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: Option<MapContextIdentifier>,
    ) {
        let keys: Vec<Key> = self
            .participants
            .keys()
            .filter(|(c, _)| context.is_none_or(|context| *c == context))
            .copied()
            .collect();
        for key in keys {
            // the keys were just read, so the participant exists
            let _ = self.apply(
                app,
                env,
                key,
                ProtocolEvent::Periodic,
                EventSource::PeriodicTimer,
            );
        }
    }

    /// 10.3 a): propagates a Join indication to the other Forwarding ports.
    ///
    /// # Errors
    /// The first participant error.
    pub fn propagate_join<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        indication: &Indication<V>,
    ) -> MrpResult<()> {
        let IndicationKind::Join { is_new } = indication.kind else {
            return Ok(());
        };
        if !should_propagate(indication.source) || !is_forwarding(env, indication.port) {
            return Ok(());
        }
        for port in self.ports_in_context(indication.context) {
            if port == indication.port || !is_forwarding(env, port) {
                continue;
            }
            self.join(
                app,
                env,
                indication.context,
                port,
                indication.subtype,
                &indication.value,
                is_new,
                EventSource::Map,
            )?;
        }
        Ok(())
    }

    /// Whether a Forwarding port other than those excluded registers this index.
    fn is_registered_elsewhere(
        &self,
        env: &Env<'_>,
        context: MapContextIdentifier,
        excluded: &[PortId],
        attribute_type: AttributeType,
        index: u64,
    ) -> bool {
        let filter = AttributeFilter::Index(index);
        self.in_context(context).any(|participant| {
            !excluded.contains(&participant.port())
                && is_forwarding(env, participant.port())
                && participant.is_registered(attribute_type, &filter)
        })
    }

    /// 10.3 b): withdraws a declaration from each other Forwarding port unless another
    /// Forwarding port still registers it.
    ///
    /// # Errors
    /// The first participant error.
    pub fn propagate_leave<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        indication: &Indication<V>,
    ) -> MrpResult<()> {
        if !should_propagate(indication.source) || !is_forwarding(env, indication.port) {
            return Ok(());
        }
        let context = indication.context;
        let attribute_type = indication.value.attribute_type();
        let index = indication.value.index();
        for port in self.ports_in_context(context) {
            if port == indication.port || !is_forwarding(env, port) {
                continue;
            }
            if self.is_registered_elsewhere(env, context, &[port], attribute_type, index) {
                continue;
            }
            self.leave(app, env, context, port, &indication.value, EventSource::Map)?;
        }
        Ok(())
    }

    fn registrations<A: Application<Value = V>>(&self, app: &A, key: Key) -> Vec<Registration<V>> {
        let Some(participant) = self.participants.get(&key) else {
            return Vec::new();
        };
        let types = app.valid_attribute_types();
        participant
            .attributes()
            .filter(|a| a.is_registered() && types.contains(&a.attribute_type()))
            .map(|a| (a.attribute_type(), a.subtype, a.value.clone()))
            .collect()
    }

    /// Generic 10.3 handling of a port entering or leaving the Forwarding set.
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn forwarding_state_change<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
        is_forwarding: bool,
    ) -> MrpResult<()> {
        if is_forwarding {
            self.propagate_declarations_joining_set(app, env, context, port)
        } else {
            self.withdraw_declarations(app, env, context, port)?;
            self.withdraw_propagated_declarations(app, env, context, port)
        }
    }

    /// 10.3 e): a port leaving the set no longer backs the other ports' declarations.
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn withdraw_propagated_declarations<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
    ) -> MrpResult<()> {
        if !self.participants.contains_key(&(context, port)) {
            return Err(MrpError::ParticipantNotFound);
        }
        for (attribute_type, _, value) in self.registrations(app, (context, port)) {
            for other in self.ports_in_context(context) {
                if other == port || !is_forwarding(env, other) {
                    continue;
                }
                let excluded = [other, port];
                if self.is_registered_elsewhere(
                    env,
                    context,
                    &excluded,
                    attribute_type,
                    value.index(),
                ) {
                    continue;
                }
                self.leave(app, env, context, other, &value, EventSource::Map)?;
            }
        }
        Ok(())
    }

    /// 10.3 c)/d): a port joining the set and the other Forwarding ports declare each
    /// other's registrations, marked New (10.3 a).
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn propagate_declarations_joining_set<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
    ) -> MrpResult<()> {
        if !self.participants.contains_key(&(context, port)) {
            return Err(MrpError::ParticipantNotFound);
        }
        let others: Vec<PortId> = self
            .ports_in_context(context)
            .into_iter()
            .filter(|&other| other != port && is_forwarding(env, other))
            .collect();
        for (_, subtype, value) in self.registrations(app, (context, port)) {
            for &other in &others {
                self.join(
                    app,
                    env,
                    context,
                    other,
                    subtype,
                    &value,
                    true,
                    EventSource::Map,
                )?;
            }
        }
        for &other in &others {
            for (_, subtype, value) in self.registrations(app, (context, other)) {
                self.join(
                    app,
                    env,
                    context,
                    port,
                    subtype,
                    &value,
                    true,
                    EventSource::Map,
                )?;
            }
        }
        Ok(())
    }

    /// Registration Fixed (10.7.2) on a port, propagated by MAP (10.3 a) without an
    /// application indication.
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn administratively_register<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
        value: &V,
        is_new: bool,
    ) -> MrpResult<()> {
        let filter = AttributeFilter::Identity(value.clone());
        self.participant_mut((context, port))?.find_or_create(
            value.attribute_type(),
            &filter,
            None,
            true,
            true,
        )?;
        self.propagate_join(
            app,
            env,
            &Indication {
                context,
                port,
                attribute_type: value.attribute_type(),
                subtype: None,
                value: value.clone(),
                kind: IndicationKind::Join { is_new },
                source: EventSource::Application,
            },
        )
    }

    /// Clears Registration Fixed; the state machines act as though rLv! occurred, and the
    /// withdrawal propagates by MAP (10.3 b).
    ///
    /// # Errors
    /// `ParticipantNotFound`, or `InvalidAttributeValue` if there is no such attribute.
    pub fn administratively_deregister<A: Application<Value = V>>(
        &mut self,
        app: &A,
        env: &mut Env<'_>,
        context: MapContextIdentifier,
        port: PortId,
        value: &V,
    ) -> MrpResult<()> {
        let key = (context, port);
        let participant = self.participant_mut(key)?;
        let filter = AttributeFilter::Identity(value.clone());
        let slot =
            participant.find_or_create(value.attribute_type(), &filter, None, false, false)?;
        // as Swift, the withdrawal propagates even when the attribute was not fixed
        if participant
            .slot(slot)
            .is_some_and(super::attribute::Attribute::is_administratively_registered)
        {
            participant.clear_administrative_registration(slot);
            self.handle(
                app,
                env,
                key,
                slot,
                ProtocolEvent::RLv,
                EventSource::Application,
                false,
            );
        }
        self.propagate_leave(
            app,
            env,
            &Indication {
                context,
                port,
                attribute_type: value.attribute_type(),
                subtype: None,
                value: value.clone(),
                kind: IndicationKind::Leave,
                source: EventSource::Application,
            },
        )
    }
}
