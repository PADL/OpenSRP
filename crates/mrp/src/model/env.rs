// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::time::Duration;

use bitflags::bitflags;

use super::port::PortTable;
use super::timer::{Rng, TimerConfiguration};

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct MrpFlags: u8 {
        /// Use full participants even on point-to-point ports.
        const FORCE_FULL_PARTICIPANT = 1 << 0;
        /// Behave as an end station (no relay) whatever the port count.
        const END_STATION = 1 << 1;
    }
}

/// What participant operations need from their owner: the time, timers, jitter and ports.
#[derive(Debug)]
pub struct Env<'a> {
    pub now: Duration,
    pub timers: &'a TimerConfiguration,
    pub rng: &'a mut Rng,
    pub ports: &'a PortTable,
    pub flags: MrpFlags,
}

impl Env<'_> {
    /// Fewer than two ports, or configured as an end station.
    #[must_use]
    pub fn is_end_station(&self) -> bool {
        self.flags.contains(MrpFlags::END_STATION) || self.ports.len() < 2
    }
}
