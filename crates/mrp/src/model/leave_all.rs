// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::time::Duration;

use crate::base::event::ProtocolEvent;

use super::timer::{Rng, Timer};

/// LeaveAll state (Table 10-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LeaveAllState {
    Active,
    #[default]
    Passive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaveAllAction {
    StartLeaveAllTimer,
    /// send LeaveAll (10.7.6.6)
    SLa,
}

impl LeaveAllState {
    /// Table 10-5 transition: new state, action, and whether a transmit opportunity is requested.
    #[must_use]
    pub fn step(self, event: ProtocolEvent) -> (Self, Option<LeaveAllAction>, bool) {
        use LeaveAllAction::{SLa, StartLeaveAllTimer};
        match event {
            // Flush! is treated as Begin!; 10.7.5.2/10.7.5.22 treat it as leavealltimer!
            ProtocolEvent::Begin | ProtocolEvent::Flush | ProtocolEvent::RLa => {
                (Self::Passive, Some(StartLeaveAllTimer), false)
            }
            ProtocolEvent::Tx if self == Self::Active => (Self::Passive, Some(SLa), false),
            // note a: request a transmit opportunity on entry to Active
            ProtocolEvent::LeaveAllTimer => (
                Self::Active,
                Some(StartLeaveAllTimer),
                self == Self::Passive,
            ),
            _ => (self, None, false),
        }
    }
}

/// The per-participant LeaveAll state machine and its leavealltimer (10.7.9).
#[derive(Debug, Clone)]
pub struct LeaveAll {
    state: LeaveAllState,
    timer: Timer,
    #[allow(
        clippy::struct_field_names,
        reason = "LeaveAllTime is the 10.7.4.3 name"
    )]
    leave_all_time: Duration,
}

impl LeaveAll {
    /// Begins Passive with the leavealltimer running (equivalent to Begin!).
    #[must_use]
    pub fn new(leave_all_time: Duration, now: Duration, rng: &mut Rng) -> Self {
        let mut leave_all = Self {
            state: LeaveAllState::Passive,
            timer: Timer::default(),
            leave_all_time,
        };
        leave_all.start_timer(now, rng);
        leave_all
    }

    #[must_use]
    pub fn state(&self) -> LeaveAllState {
        self.state
    }

    #[must_use]
    pub fn timer(&self) -> &Timer {
        &self.timer
    }

    pub fn handle(&mut self, event: ProtocolEvent) -> (Option<LeaveAllAction>, bool) {
        let (state, action, tx_opportunity) = self.state.step(event);
        self.state = state;
        (action, tx_opportunity)
    }

    /// 10.7.4.3: random T in [LeaveAllTime, 1.5 x LeaveAllTime); a zero LeaveAllTime disables it.
    pub fn start_timer(&mut self, now: Duration, rng: &mut Rng) {
        if self.leave_all_time.is_zero() {
            return;
        }
        let jitter = rng.duration_below(self.leave_all_time / 2);
        self.timer.start(now, self.leave_all_time + jitter);
    }

    pub fn stop_timer(&mut self) {
        self.timer.stop();
    }

    pub fn fire_timer(&mut self, now: Duration) -> bool {
        self.timer.fire(now)
    }
}

impl fmt::Display for LeaveAllState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Active => "Active",
            Self::Passive => "Passive",
        })
    }
}
