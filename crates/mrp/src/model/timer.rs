// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::ops::RangeInclusive;
use std::time::Duration;

use crate::base::types::{JOIN_TIME, LEAVE_ALL_TIME, LEAVE_TIME};

/// A one-shot timer held as an optional deadline on the caller's monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timer {
    deadline: Option<Duration>,
}

impl Timer {
    /// Starts (or restarts) the timer; a new start supersedes any earlier one (10.7.3 d).
    pub fn start(&mut self, now: Duration, interval: Duration) {
        self.deadline = Some(now.saturating_add(interval));
    }

    /// Arms the timer at an absolute deadline.
    pub fn start_at(&mut self, deadline: Duration) {
        self.deadline = Some(deadline);
    }

    pub fn stop(&mut self) {
        self.deadline = None;
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.deadline.is_some()
    }

    #[must_use]
    pub fn deadline(&self) -> Option<Duration> {
        self.deadline
    }

    #[must_use]
    pub fn is_due(&self, now: Duration) -> bool {
        self.deadline.is_some_and(|deadline| deadline <= now)
    }

    /// Stops the timer and returns true if it was due at `now`.
    pub fn fire(&mut self, now: Duration) -> bool {
        let due = self.is_due(now);
        if due {
            self.deadline = None;
        }
        due
    }
}

/// Earlier of two optional deadlines.
#[must_use]
pub fn earliest(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// MRP timer values, clamped to the ranges used in practice (10.7.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerConfiguration {
    pub join_time: Duration,
    pub leave_time: Duration,
    /// Zero disables the LeaveAll timer.
    pub leave_all_time: Duration,
    /// Zero disables periodic transmission.
    pub periodic_time: Duration,
}

impl TimerConfiguration {
    const VALID_JOIN_TIMES: RangeInclusive<Duration> =
        Duration::from_millis(100)..=Duration::from_millis(600);
    const VALID_LEAVE_TIMES: RangeInclusive<Duration> =
        Duration::from_secs(1)..=Duration::from_millis(7500);
    const VALID_LEAVE_ALL_TIMES: RangeInclusive<Duration> =
        Duration::from_millis(9500)..=Duration::from_millis(15_500);
    const VALID_PERIODIC_TIMES: RangeInclusive<Duration> =
        Duration::from_millis(900)..=Duration::from_millis(1500);
    const PERIODIC_TIME: Duration = Duration::from_secs(1);

    /// None selects the default; out-of-range values are clamped.
    #[must_use]
    pub fn new(
        join_time: Option<Duration>,
        leave_time: Option<Duration>,
        leave_all_time: Option<Duration>,
        periodic_time: Option<Duration>,
    ) -> Self {
        Self {
            join_time: clamp(join_time, JOIN_TIME, &Self::VALID_JOIN_TIMES, false),
            leave_time: clamp(leave_time, LEAVE_TIME, &Self::VALID_LEAVE_TIMES, false),
            leave_all_time: clamp(
                leave_all_time,
                LEAVE_ALL_TIME,
                &Self::VALID_LEAVE_ALL_TIMES,
                true,
            ),
            periodic_time: clamp(
                periodic_time,
                Self::PERIODIC_TIME,
                &Self::VALID_PERIODIC_TIMES,
                true,
            ),
        }
    }
}

impl Default for TimerConfiguration {
    fn default() -> Self {
        Self::new(None, None, None, None)
    }
}

fn clamp(
    value: Option<Duration>,
    default: Duration,
    range: &RangeInclusive<Duration>,
    zero_disables: bool,
) -> Duration {
    match value {
        None => default,
        Some(Duration::ZERO) if zero_disables => Duration::ZERO,
        Some(value) => value.clamp(*range.start(), *range.end()),
    }
}

/// Small seeded PRNG (SplitMix64) for timer jitter; not cryptographic.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, bound)`; zero when `bound` is zero.
    pub fn below(&mut self, bound: u64) -> u64 {
        let wide = u128::from(self.next_u64()) * u128::from(bound);
        u64::try_from(wide >> 64).unwrap_or(0)
    }

    /// Uniform in `[0, bound)` at nanosecond resolution.
    pub fn duration_below(&mut self, bound: Duration) -> Duration {
        let nanos = u64::try_from(bound.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(self.below(nanos))
    }
}
