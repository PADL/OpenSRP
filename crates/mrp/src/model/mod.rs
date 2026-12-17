// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Application-independent MRP: state machines, participants, MAP, ports, timers and the
//! generic controller. Layering: applications -> model -> base, never the reverse.

pub mod applicant;
pub mod application;
pub mod attribute;
pub mod bridge;
pub mod controller;
pub mod env;
pub mod error;
pub mod leave_all;
pub mod participant;
pub mod participant_set;
pub mod port;
pub mod registrar;
pub mod timer;

pub use applicant::{ApplicantAction, ApplicantState};
pub use application::{
    AdministrativeControl, ApplicantAdministrativeControl, Application, ApplicationHooks, Context,
    Indication, IndicationKind, MrpApplication, Propagation, RegistrarAdministrativeControl,
};
pub use attribute::{Attribute, AttributeFilter, EventCounters};
pub use bridge::Bridge;
pub use controller::{ApplicationSet, Controller, Shared};
pub use env::{Env, MrpFlags};
pub use error::{MrpError, MrpResult};
pub use leave_all::{LeaveAll, LeaveAllAction, LeaveAllState};
pub use participant::{EnqueuedEvent, Participant, ParticipantType, TxEvent, TxQueue};
pub use participant_set::ParticipantSet;
pub(crate) use port::PortLabel;
pub use port::{
    Port, PortId, PortTable, StpPortRole, StpPortState, StpPortStatus, context_ports, is_forwarding,
};
pub use registrar::{Registrar, RegistrarAction, RegistrarState};
pub use timer::{Rng, Timer, TimerConfiguration};
