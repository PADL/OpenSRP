// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;

use bitflags::bitflags;

use super::error::CodecError;

/// Encoded attribute event (10.8.2.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum AttributeEvent {
    New = 0,
    JoinIn = 1,
    In = 2,
    JoinMt = 3,
    Mt = 4,
    Lv = 5,
}

impl TryFrom<u8> for AttributeEvent {
    type Error = CodecError;

    fn try_from(v: u8) -> Result<Self, CodecError> {
        Ok(match v {
            0 => Self::New,
            1 => Self::JoinIn,
            2 => Self::In,
            3 => Self::JoinMt,
            4 => Self::Mt,
            5 => Self::Lv,
            _ => return Err(CodecError::UnknownAttributeEvent),
        })
    }
}

impl From<AttributeEvent> for u8 {
    fn from(event: AttributeEvent) -> Self {
        event as u8
    }
}

impl fmt::Display for AttributeEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::New => "New",
            Self::JoinIn => "JoinIn",
            Self::In => "In",
            Self::JoinMt => "JoinMt",
            Self::Mt => "Mt",
            Self::Lv => "Lv",
        })
    }
}

impl AttributeEvent {
    /// The receive event this encoded event drives (10.7.5.14-19).
    #[must_use]
    pub fn protocol_event(self) -> ProtocolEvent {
        match self {
            Self::New => ProtocolEvent::RNew,
            Self::JoinIn => ProtocolEvent::RJoinIn,
            Self::In => ProtocolEvent::RIn,
            Self::JoinMt => ProtocolEvent::RJoinMt,
            Self::Mt => ProtocolEvent::RMt,
            Self::Lv => ProtocolEvent::RLv,
        }
    }
}

/// State machine events (10.7.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtocolEvent {
    /// Initialize state machine (10.7.5.1)
    Begin,
    /// A new declaration (10.7.5.4)
    New,
    /// Declaration without signaling new registration (10.7.5.5)
    Join,
    /// Withdraw a declaration (10.7.5.6)
    Lv,
    /// Transmission opportunity without a LeaveAll (10.7.5.7)
    Tx,
    /// Transmission opportunity with a LeaveAll (10.7.5.8)
    TxLa,
    /// Transmission opportunity with a LeaveAll and no room (10.7.5.9)
    TxLaf,
    /// receive New (10.7.5.14)
    RNew,
    /// receive JoinIn (10.7.5.15)
    RJoinIn,
    /// receive In (10.7.5.18)
    RIn,
    /// receive JoinEmpty (10.7.5.16)
    RJoinMt,
    /// receive Empty (10.7.5.19)
    RMt,
    /// receive Leave (10.7.5.17)
    RLv,
    /// receive LeaveAll (10.7.5.20)
    RLa,
    /// Port role changes to Designated Port (10.7.5.2)
    Flush,
    /// Port role changes from Designated to Root or Alternate (10.7.5.3)
    ReDeclare,
    /// A periodic transmission event occurs (10.7.5.10)
    Periodic,
    /// leavetimer has expired (10.7.5.21)
    LeaveTimer,
    /// leavealltimer has expired (10.7.5.22)
    LeaveAllTimer,
    /// periodictimer has expired (10.7.5.23)
    PeriodicTimer,
    /// receive Leave with immediate leavetimer expiration (35.2.6)
    RLvNow,
}

impl ProtocolEvent {
    /// Received events that drive the Registrar toward IN (10.7.7).
    #[must_use]
    pub fn indicates_registration(self) -> bool {
        matches!(self, Self::RNew | Self::RJoinIn | Self::RJoinMt)
    }
}

impl fmt::Display for ProtocolEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Begin => "Begin",
            Self::New => "New",
            Self::Join => "Join",
            Self::Lv => "Lv",
            Self::Tx => "tx",
            Self::TxLa => "txLA",
            Self::TxLaf => "txLAF",
            Self::RNew => "rNew",
            Self::RJoinIn => "rJoinIn",
            Self::RIn => "rIn",
            Self::RJoinMt => "rJoinMt",
            Self::RMt => "rMt",
            Self::RLv => "rLv",
            Self::RLa => "rLA",
            Self::Flush => "Flush",
            Self::ReDeclare => "ReDeclare",
            Self::Periodic => "periodic",
            Self::LeaveTimer => "leavetimer",
            Self::LeaveAllTimer => "leavealltimer",
            Self::PeriodicTimer => "periodictimer",
            Self::RLvNow => "rLvNow",
        };
        f.write_str(s)
    }
}

/// Origin of a state machine event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventSource {
    JoinTimer,
    LeaveTimer,
    LeaveAllTimer,
    PeriodicTimer,
    /// a remote peer
    Peer,
    /// explicit administrative control (e.g. TSN endpoint)
    Internal,
    /// transitive via the MAP function
    Map,
    /// an application event handler hook
    Application,
    /// immediate re-registration after LeaveAll processing
    LeaveAll,
}

impl fmt::Display for EventSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::JoinTimer => "jointimer",
            Self::LeaveTimer => "leavetimer",
            Self::LeaveAllTimer => "leavealltimer",
            Self::PeriodicTimer => "periodictimer",
            Self::Peer => "peer",
            Self::Internal => "internal",
            Self::Map => "MAP",
            Self::Application => "application",
            Self::LeaveAll => "LeaveAll",
        })
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct StateMachineHandlerFlags: u32 {
        const OPER_POINT_TO_POINT_MAC = 1 << 0;
        const REGISTRATION_FIXED_NEW_IGNORED = 1 << 1;
        const REGISTRATION_FIXED_NEW_PROPAGATED = 1 << 2;
        const REGISTRATION_FORBIDDEN = 1 << 3;
        const APPLICANT_ONLY_PARTICIPANT = 1 << 4;
        const IS_REPLACING_SUBTYPE = 1 << 5;
        /// Registrar IN / rLv! -> MT without the leavetimer (MSRP only)
        const LEAVE_IMMEDIATE = 1 << 6;
    }
}

impl fmt::Display for StateMachineHandlerFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: [(StateMachineHandlerFlags, &str); 7] = [
            (
                StateMachineHandlerFlags::OPER_POINT_TO_POINT_MAC,
                "operPointToPointMAC",
            ),
            (
                StateMachineHandlerFlags::REGISTRATION_FIXED_NEW_IGNORED,
                "registrationFixedNewIgnored",
            ),
            (
                StateMachineHandlerFlags::REGISTRATION_FIXED_NEW_PROPAGATED,
                "registrationFixedNewPropagated",
            ),
            (
                StateMachineHandlerFlags::REGISTRATION_FORBIDDEN,
                "registrationForbidden",
            ),
            (
                StateMachineHandlerFlags::APPLICANT_ONLY_PARTICIPANT,
                "applicantOnlyParticipant",
            ),
            (
                StateMachineHandlerFlags::IS_REPLACING_SUBTYPE,
                "isReplacingSubtype",
            ),
            (StateMachineHandlerFlags::LEAVE_IMMEDIATE, "leaveImmediate"),
        ];
        let names: Vec<&str> = NAMES
            .iter()
            .filter(|(flag, _)| self.contains(*flag))
            .map(|(_, name)| *name)
            .collect();
        write!(f, "[{}]", names.join(", "))
    }
}
