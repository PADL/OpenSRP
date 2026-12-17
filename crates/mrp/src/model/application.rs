// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;

use log::{debug, error, warn};

use crate::base::event::EventSource;
use crate::base::packet::Ieee802Packet;
use crate::base::pdu::Mrpdu;
use crate::base::types::{
    AttributeSubtype, AttributeType, MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier,
};
use crate::base::value::ApplicationCodec;

use super::bridge::Bridge;
use super::env::Env;
use super::error::MrpResult;
use super::participant::log_pdu;
use super::participant_set::ParticipantSet;
use super::port::{Port, PortId, PortLabel, StpPortState};

/// 10.7.8 Registrar Administrative Control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RegistrarAdministrativeControl {
    #[default]
    NormalRegistration,
    /// held IN regardless of received messages (New still propagated)
    RegistrationFixed,
    /// held MT
    RegistrationForbidden,
}

/// 10.7.7 Applicant Administrative Control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ApplicantAdministrativeControl {
    #[default]
    NormalParticipant,
    /// a received LeaveAll returns the Applicant to VO, not LO (fn 1 behaviour)
    NewOnlyParticipant,
}

/// The orthogonal Registrar (10.7.8) and Applicant (10.7.7) controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AdministrativeControl {
    pub registrar: RegistrarAdministrativeControl,
    pub applicant: ApplicantAdministrativeControl,
}

/// The bridge-independent policy of an MRP application, consulted by its participants.
pub trait Application: ApplicationCodec {
    /// Whether participants exist per VLAN context, not only the base spanning tree context.
    fn non_base_contexts_supported(&self) -> bool;

    fn administrative_control(&self, attribute_type: AttributeType) -> AdministrativeControl;

    /// Registrar IN / rLv! -> MT without the leavetimer (ProAV Bridge 9.2, MSRP only).
    fn registrar_leave_immediate(&self) -> bool;

    /// False holds the Registrar MT; re-evaluated on every registering event (35.1.3.1).
    fn is_registration_allowed(
        &self,
        participants: &ParticipantSet<Self::Value>,
        port: &Port,
        subtype: Option<AttributeSubtype>,
        value: &Self::Value,
    ) -> bool;
}

/// Whether an indication is a MAD_Join or a MAD_Leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndicationKind {
    Join { is_new: bool },
    Leave,
}

impl fmt::Display for IndicationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Join { is_new: true } => "New",
            Self::Join { is_new: false } => "Join",
            Self::Leave => "Lv",
        })
    }
}

/// A Registrar indication (10.7.6.12-14), queued while an input is processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Indication<V> {
    pub context: MapContextIdentifier,
    pub port: PortId,
    pub attribute_type: AttributeType,
    pub subtype: Option<AttributeSubtype>,
    pub value: V,
    pub kind: IndicationKind,
    pub source: EventSource,
}

/// An indication hook's verdict on generic MAP propagation (10.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Propagation {
    Propagate,
    Suppress,
}

/// What application hooks receive. `P` is a read-only view of the other applications,
/// chosen by the controller that composes them.
#[derive(Debug)]
pub struct Context<'a, B, P> {
    pub env: Env<'a>,
    pub bridge: &'a mut B,
    pub peers: P,
}

/// The application-specific behaviour of an MRP application on a bridge `B`.
#[allow(
    clippy::missing_errors_doc,
    reason = "hook errors are application-specific and logged by the caller"
)]
pub trait ApplicationHooks<B: Bridge, P>: Application + Sized {
    /// After participants for `ports` are created in `context`.
    fn on_context_added(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>;

    fn on_context_updated(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>;

    /// Before the participants for `ports` are flushed and removed.
    fn on_context_removed(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>;

    /// MAD_Join.indication; an error suppresses propagation and is logged.
    fn on_join_indication(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<Self::Value>,
    ) -> MrpResult<Propagation>;

    /// MAD_Leave.indication; an error suppresses propagation and is logged.
    fn on_leave_indication(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<Self::Value>,
    ) -> MrpResult<Propagation>;

    /// A port entered or left the Forwarding set; `state` is the new state.
    fn forwarding_state_changed(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        state: Option<StpPortState>,
        context: MapContextIdentifier,
    ) -> MrpResult<()>;

    /// Once every indication queued by an input has been handled.
    fn indications_drained(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
    );

    /// The controller's periodic tick.
    fn periodic(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
    ) -> MrpResult<()>;

    /// Withdraws programmed hardware state on graceful shutdown.
    fn shutdown(
        &mut self,
        participants: &mut ParticipantSet<Self::Value>,
        cx: &mut Context<'_, B, P>,
    );
}

/// Bounds `drain` should the drained hook keep queueing indications.
const MAX_DRAIN_ROUNDS: usize = 64;

/// An application's participants paired with its logic. Every operation that can produce
/// Registrar indications runs them (hook, then MAP) before returning.
#[derive(Debug, Clone)]
pub struct MrpApplication<A: Application> {
    pub participants: ParticipantSet<A::Value>,
    pub logic: A,
}

impl<A: Application> MrpApplication<A> {
    #[must_use]
    pub fn new(logic: A) -> Self {
        Self {
            participants: ParticipantSet::default(),
            logic,
        }
    }

    fn is_participant_valid(&self, context: MapContextIdentifier) -> bool {
        self.logic.non_base_contexts_supported() || context == MAP_BASE_SPANNING_TREE_CONTEXT
    }

    /// Runs queued indications in order (the application hook, then generic MAP propagation),
    /// then `indications_drained`, until no indication remains.
    pub fn drain<B: Bridge, P>(&mut self, cx: &mut Context<'_, B, P>)
    where
        A: ApplicationHooks<B, P>,
    {
        for _ in 0..MAX_DRAIN_ROUNDS {
            while let Some(indication) = self.participants.pop_indication() {
                self.indicate(cx, &indication);
            }
            self.logic.indications_drained(&mut self.participants, cx);
            if !self.participants.has_indications() {
                return;
            }
        }
        warn!(
            "{}: indications still queued after draining",
            self.logic.name()
        );
    }

    fn indicate<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<A::Value>,
    ) where
        A: ApplicationHooks<B, P>,
    {
        let hook = match indication.kind {
            IndicationKind::Join { .. } => {
                self.logic
                    .on_join_indication(&mut self.participants, cx, indication)
            }
            IndicationKind::Leave => {
                self.logic
                    .on_leave_indication(&mut self.participants, cx, indication)
            }
        };
        let propagated = match hook {
            Ok(Propagation::Propagate) => match indication.kind {
                IndicationKind::Join { .. } => {
                    self.participants
                        .propagate_join(&self.logic, &mut cx.env, indication)
                }
                IndicationKind::Leave => {
                    self.participants
                        .propagate_leave(&self.logic, &mut cx.env, indication)
                }
            },
            Ok(Propagation::Suppress) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = propagated {
            error!(
                "{}@{}: {} {} from {} failed: {e}",
                self.logic.name(),
                PortLabel(cx.env.ports, indication.port),
                indication.kind,
                indication.value,
                indication.source
            );
        }
    }

    /// Runs an operation on the participants and logic, then the resulting indications.
    ///
    /// # Errors
    /// The operation's error.
    pub fn with<B: Bridge, P, T>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        operation: impl FnOnce(
            &mut ParticipantSet<A::Value>,
            &mut A,
            &mut Context<'_, B, P>,
        ) -> MrpResult<T>,
    ) -> MrpResult<T>
    where
        A: ApplicationHooks<B, P>,
    {
        let result = operation(&mut self.participants, &mut self.logic, cx);
        self.drain(cx);
        result
    }

    /// # Errors
    /// `PortAlreadyExists`, or the hook's error.
    pub fn context_added<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        let valid = self.is_participant_valid(context);
        self.with(cx, |participants, logic, cx| {
            if valid {
                for &port in ports {
                    participants.add(&mut cx.env, context, port)?;
                }
            }
            // observers hear of every context, so MVRP sees VLAN changes on a port
            logic.on_context_added(participants, cx, context, ports)
        })
    }

    /// No Re-declare! here: 10.7.5.3 scopes it to an STP topology change.
    ///
    /// # Errors
    /// The hook's error.
    pub fn context_updated<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        self.with(cx, |participants, logic, cx| {
            logic.on_context_updated(participants, cx, context, ports)
        })
    }

    /// # Errors
    /// `ParticipantNotFound`, or the hook's error.
    pub fn context_removed<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        let valid = self.is_participant_valid(context);
        self.with(cx, |participants, logic, cx| {
            // the hook runs first so it can clean up while participants still exist
            logic.on_context_removed(participants, cx, context, ports)?;
            if valid {
                for &port in ports {
                    participants.flush(logic, &mut cx.env, context, port)?;
                    participants.remove(context, port);
                }
            }
            Ok(())
        })
    }

    /// Receives a frame for this application.
    ///
    /// # Errors
    /// Codec errors, or `ParticipantNotFound`.
    pub fn rx<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        packet: &Ieee802Packet,
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        // an MRPDU is addressed to the application group address (10.5 a)
        if packet.dest_mac_address != self.logic.group_address() {
            debug!(
                "{}: ignoring frame to {}",
                self.logic.name(),
                packet.dest_mac_address
            );
            return Ok(());
        }
        let pdu = Mrpdu::from_bytes(&packet.payload, &self.logic)?;
        self.rx_pdu(cx, port, MapContextIdentifier::from(packet), &pdu)
    }

    /// Receives a decoded MRPDU on a participant.
    ///
    /// # Errors
    /// `ParticipantNotFound`, or an undecodable vector (the prefix is still applied).
    pub fn rx_pdu<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        context: MapContextIdentifier,
        pdu: &Mrpdu<A::Value>,
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        log_pdu(self.logic.name(), PortLabel(cx.env.ports, port), "RX", pdu);
        self.with(cx, |participants, logic, cx| {
            participants.rx(logic, &mut cx.env, context, port, pdu)
        })
    }

    /// MAD_Join.request on every participant of a context (source Application).
    ///
    /// # Errors
    /// Participant errors.
    pub fn join<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        subtype: Option<AttributeSubtype>,
        value: &A::Value,
        is_new: bool,
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        self.with(cx, |participants, logic, cx| {
            participants.join_all(logic, &mut cx.env, context, subtype, value, is_new)
        })
    }

    /// MAD_Leave.request on every participant of a context (source Application).
    ///
    /// # Errors
    /// Participant errors.
    pub fn leave<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        value: &A::Value,
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        self.with(cx, |participants, logic, cx| {
            participants.leave_all_participants(logic, &mut cx.env, context, value)
        })
    }

    /// Flush! on one port (10.7.5.2).
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn flush<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        port: PortId,
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        self.with(cx, |participants, logic, cx| {
            participants.flush(logic, &mut cx.env, context, port)
        })
    }

    /// Re-declare! on one port (10.7.5.3).
    ///
    /// # Errors
    /// `ParticipantNotFound`.
    pub fn redeclare<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        port: PortId,
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        self.with(cx, |participants, logic, cx| {
            participants.redeclare(logic, &mut cx.env, context, port)
        })
    }

    /// # Errors
    /// The hook's error.
    pub fn forwarding_state_changed<B: Bridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        state: Option<StpPortState>,
    ) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        self.with(cx, |participants, logic, cx| {
            logic.forwarding_state_changed(
                participants,
                cx,
                port,
                state,
                MAP_BASE_SPANNING_TREE_CONTEXT,
            )
        })
    }

    /// # Errors
    /// The hook's error.
    pub fn periodic<B: Bridge, P>(&mut self, cx: &mut Context<'_, B, P>) -> MrpResult<()>
    where
        A: ApplicationHooks<B, P>,
    {
        self.with(cx, |participants, logic, cx| {
            logic.periodic(participants, cx)
        })
    }

    pub fn shutdown<B: Bridge, P>(&mut self, cx: &mut Context<'_, B, P>)
    where
        A: ApplicationHooks<B, P>,
    {
        self.logic.shutdown(&mut self.participants, cx);
        self.drain(cx);
    }

    /// Fires due participant timers, then runs the resulting indications.
    pub fn handle_timeout<B: Bridge, P>(&mut self, cx: &mut Context<'_, B, P>)
    where
        A: ApplicationHooks<B, P>,
    {
        self.participants
            .handle_timeout(&self.logic, &mut cx.env, cx.bridge);
        self.drain(cx);
    }
}
