// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// SUBSCRIBE_EVENTS_NP push notifications and the subscription renewal schedule.

use std::time::Duration;

use crate::Error;
use crate::datasets::{CmldsInfoNp, ManagementData, ParentDataSet, PortDataSet, TimeStatusNp};
use crate::message::ManagementMessage;
use crate::types::{ActionField, PortIdentity};

/// A subscribed event, which ptp4l pushes as an unsolicited RESPONSE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notification {
    /// `NOTIFY_PORT_STATE`: `PORT_DATA_SET` on every port state transition.
    PortState(PortDataSet),
    /// `NOTIFY_TIME_SYNC`: `TIME_STATUS_NP` on every servo update.
    TimeSync(TimeStatusNp),
    /// `NOTIFY_PARENT_DATA_SET`: `PARENT_DATA_SET` on parent/grandmaster change.
    ParentDataSet(ParentDataSet),
    /// `NOTIFY_CMLDS`: sent by the port, so the header names it.
    Cmlds {
        port_identity: PortIdentity,
        info: CmldsInfoNp,
    },
}

impl Notification {
    /// None for a message that is not a notification of a known event.
    pub fn from_message(message: &ManagementMessage) -> Result<Option<Self>, Error> {
        if message.action != ActionField::Response {
            return Ok(None);
        }
        Ok(match message.tlv.data()? {
            ManagementData::PortDataSet(v) => Some(Self::PortState(v)),
            ManagementData::TimeStatusNp(v) => Some(Self::TimeSync(v)),
            ManagementData::ParentDataSet(v) => Some(Self::ParentDataSet(v)),
            ManagementData::CmldsInfoNp(info) => Some(Self::Cmlds {
                port_identity: message.header.source_port_identity,
                info,
            }),
            _ => None,
        })
    }

    pub fn parse(bytes: &[u8]) -> Result<Option<Self>, Error> {
        Self::from_message(&ManagementMessage::parse(bytes)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Subscribed,
    Unsubscribed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub transition: Option<Transition>,
    pub delay: Duration,
}

/// Renewal schedule of a subscription; each renewal first probes with a GET.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionState {
    duration: u16,
    is_subscribed: bool,
    failures: u32,
}

impl SubscriptionState {
    /// Three renewals per duration need at least 3 s; `u16::MAX` never expires.
    pub const MIN_DURATION: u16 = 3;
    pub const MAX_DURATION: u16 = u16::MAX - 1;
    pub const RETRY_INTERVAL: Duration = Duration::from_secs(1);
    /// Renewals ptp4l may miss before the subscription is given up for lost.
    pub const TOLERATED_FAILURES: u32 = 1;

    pub fn new(duration: u16) -> Self {
        Self {
            duration: duration.clamp(Self::MIN_DURATION, Self::MAX_DURATION),
            is_subscribed: false,
            failures: 0,
        }
    }

    pub fn duration(&self) -> u16 {
        self.duration
    }

    pub fn is_subscribed(&self) -> bool {
        self.is_subscribed
    }

    /// Three renewals per duration, as phc2sys does.
    pub fn renewal_interval(&self) -> Duration {
        Duration::from_secs(u64::from(self.duration)) / 3
    }

    /// Whether the next renewal should first check ptp4l still holds it.
    pub fn needs_probe(&self) -> bool {
        self.is_subscribed
    }

    /// The SET succeeded; `was_held` is what the probe found (false if none).
    pub fn renewed(&mut self, was_held: bool) -> Step {
        let lost = !self.is_subscribed || !was_held;
        self.is_subscribed = true;
        self.failures = 0;
        Step {
            transition: lost.then_some(Transition::Subscribed),
            delay: self.renewal_interval(),
        }
    }

    /// ptp4l did not answer, or the socket failed: retry soon.
    pub fn failed(&mut self) -> Step {
        self.failures = self.failures.saturating_add(1);
        if !self.is_subscribed || self.failures <= Self::TOLERATED_FAILURES {
            return Step {
                transition: None,
                delay: Self::RETRY_INTERVAL,
            };
        }
        self.is_subscribed = false;
        Step {
            transition: Some(Transition::Unsubscribed),
            delay: Self::RETRY_INTERVAL,
        }
    }
}
