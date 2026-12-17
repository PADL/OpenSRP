// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::time::Duration;

use crate::base::event::{ProtocolEvent, StateMachineHandlerFlags};

use super::timer::Timer;

/// Registrar state (Table 10-4); `Mt` is the Begin! state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RegistrarState {
    /// Registered
    In,
    /// Previously registered, being timed out
    Lv,
    /// Not registered
    #[default]
    Mt,
}

impl RegistrarState {
    #[must_use]
    pub fn is_registered(self) -> bool {
        self != Self::Mt
    }

    /// Table 10-4 transition, excluding leavetimer control and Registration Forbidden.
    #[must_use]
    pub fn step(
        self,
        event: ProtocolEvent,
        flags: StateMachineHandlerFlags,
    ) -> (Self, Option<RegistrarAction>) {
        use ProtocolEvent as E;
        use RegistrarState::{In, Lv, Mt};

        let fixed_new_propagated =
            flags.contains(StateMachineHandlerFlags::REGISTRATION_FIXED_NEW_PROPAGATED);
        let fixed_new_ignored =
            flags.contains(StateMachineHandlerFlags::REGISTRATION_FIXED_NEW_IGNORED);
        if (fixed_new_propagated && event != E::RNew) || (fixed_new_ignored && event == E::RNew) {
            return (self, None);
        }

        match event {
            E::Begin => (Mt, None),
            E::RNew => (In, Some(RegistrarAction::New)),
            E::RJoinIn | E::RJoinMt => (In, (self == Mt).then_some(RegistrarAction::Join)),
            // ProAV Bridge 9.2: leaveImmediate skips the leavetimer
            E::RLv if self == In => {
                if flags.contains(StateMachineHandlerFlags::LEAVE_IMMEDIATE) {
                    (Mt, Some(RegistrarAction::Lv))
                } else {
                    (Lv, None)
                }
            }
            E::RLa | E::TxLa | E::ReDeclare if self == In => (Lv, None),
            // ProAV Bridge 8.4: IN / Flush! emits Lv
            E::Flush => (Mt, (self != Mt).then_some(RegistrarAction::Lv)),
            E::LeaveTimer if self == In => (In, None),
            // MT emits Lv on point-to-point: a reading of Table 10-4 fn a, whose placement in
            // the table is ambiguous; not covered by ProAV Bridge
            E::LeaveTimer => {
                let lv =
                    self == Lv || flags.contains(StateMachineHandlerFlags::OPER_POINT_TO_POINT_MAC);
                (Mt, lv.then_some(RegistrarAction::Lv))
            }
            E::RLvNow if self != Mt => (Mt, Some(RegistrarAction::Lv)),
            _ => (self, None),
        }
    }
}

/// Registrar indications to MAP and the application (10.7.6.12-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegistrarAction {
    New,
    Join,
    Lv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaveTimerCommand {
    None,
    Start,
    Stop,
}

/// A per-attribute Registrar with its leavetimer (10.7.8).
#[derive(Debug, Clone, Default)]
pub struct Registrar {
    state: RegistrarState,
    leave_timer: Timer,
    /// Registration Fixed (10.7.2): held IN, ignores MRP messages; immutable.
    administratively_registered: bool,
}

impl Registrar {
    #[must_use]
    pub fn new(administratively_registered: bool) -> Self {
        Self {
            administratively_registered,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn state(&self) -> RegistrarState {
        if self.administratively_registered {
            RegistrarState::In
        } else {
            self.state
        }
    }

    #[must_use]
    pub fn is_administratively_registered(&self) -> bool {
        self.administratively_registered
    }

    #[must_use]
    pub fn leave_timer(&self) -> &Timer {
        &self.leave_timer
    }

    /// Runs the event, starting or stopping the leavetimer at `now` as Table 10-4 requires.
    pub fn handle(
        &mut self,
        event: ProtocolEvent,
        flags: StateMachineHandlerFlags,
        now: Duration,
        leave_time: Duration,
    ) -> Option<RegistrarAction> {
        use ProtocolEvent as E;

        if self.administratively_registered {
            return None;
        }

        // 10.7.8 Registration Forbidden: force MT, emitting Lv if registered
        if flags.contains(StateMachineHandlerFlags::REGISTRATION_FORBIDDEN) {
            let action = (self.state != RegistrarState::Mt).then_some(RegistrarAction::Lv);
            self.state = RegistrarState::Mt;
            self.leave_timer.stop();
            return action;
        }

        let state = self.state;
        let leave_immediate = flags.contains(StateMachineHandlerFlags::LEAVE_IMMEDIATE);
        let command = if (state == RegistrarState::Lv && event.indicates_registration())
            || (state != RegistrarState::Mt && event == E::RLvNow)
        {
            LeaveTimerCommand::Stop
        } else if state == RegistrarState::In
            && (matches!(event, E::RLa | E::TxLa | E::ReDeclare)
                || (event == E::RLv && !leave_immediate))
        {
            LeaveTimerCommand::Start
        } else if event == E::Flush && state != RegistrarState::Mt {
            // a flushed attribute must not later see a spurious leavetimer Lv
            LeaveTimerCommand::Stop
        } else {
            LeaveTimerCommand::None
        };

        let (state, action) = state.step(event, flags);
        self.state = state;
        match command {
            LeaveTimerCommand::Start => self.leave_timer.start(now, leave_time),
            LeaveTimerCommand::Stop => self.leave_timer.stop(),
            LeaveTimerCommand::None => {}
        }
        action
    }

    /// Stops the leavetimer and reports whether it had expired at `now`.
    pub fn fire_leave_timer(&mut self, now: Duration) -> bool {
        self.leave_timer.fire(now)
    }
}

impl fmt::Display for RegistrarState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::In => "IN",
            Self::Lv => "LV",
            Self::Mt => "MT",
        })
    }
}
