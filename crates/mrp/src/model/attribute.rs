// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::cmp::Ordering;

use crate::base::event::{AttributeEvent, EventSource, ProtocolEvent};
use crate::base::types::{AttributeSubtype, AttributeType};
use crate::base::value::AttributeValue;

use super::applicant::ApplicantState;
use super::registrar::{Registrar, RegistrarState};

/// Selects attribute values within one attribute type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributeFilter<V> {
    Any,
    /// any value with this index
    Index(u64),
    /// the value with this identity (index plus immutable fields)
    Identity(V),
    /// the identity of the value `offset` steps on from this one
    Relative(V, u64),
}

impl<V: AttributeValue> AttributeFilter<V> {
    /// Whether `value` passes; an unreconstructible relative value matches nothing.
    #[must_use]
    pub fn matches(&self, value: &V) -> bool {
        match self {
            Self::Any => true,
            Self::Index(index) => value.index() == *index,
            Self::Identity(identity) => value.is_equal_identity(identity),
            Self::Relative(first, offset) => first
                .make_value(*offset)
                .is_ok_and(|identity| value.is_equal_identity(&identity)),
        }
    }

    /// The one index a filter other than `Any` matches; None if unreconstructible.
    pub(crate) fn index(&self) -> Option<u64> {
        match self {
            Self::Any => None,
            Self::Index(index) => Some(*index),
            Self::Identity(value) => Some(value.index()),
            Self::Relative(first, offset) => first.make_value(*offset).ok().map(|v| v.index()),
        }
    }

    /// The value this filter names, for creating a missing attribute.
    pub(crate) fn value(&self) -> Option<V> {
        match self {
            Self::Any | Self::Index(_) => None,
            Self::Identity(value) => Some(value.clone()),
            Self::Relative(first, offset) => first.make_value(*offset).ok(),
        }
    }
}

/// Message counts kept per attribute (10.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EventCounters {
    pub new_messages_sent: u64,
    pub join_in_messages_sent: u64,
    pub join_empty_messages_sent: u64,
    pub join_in_messages_received: u64,
    pub did_receive_leave_all_message: bool,
    pub did_receive_leave_message: bool,
}

impl EventCounters {
    /// Counts a message received from a peer (10.6).
    pub fn count_received(&mut self, event: ProtocolEvent, source: EventSource) {
        if source != EventSource::Peer {
            return;
        }
        match event {
            ProtocolEvent::RJoinIn => self.join_in_messages_received += 1,
            ProtocolEvent::RLv => self.did_receive_leave_message = true,
            ProtocolEvent::RLa => self.did_receive_leave_all_message = true,
            _ => {}
        }
    }

    /// Counts a message sent (10.6).
    pub fn count_sent(&mut self, attribute_event: AttributeEvent) {
        match attribute_event {
            AttributeEvent::New => self.new_messages_sent += 1,
            AttributeEvent::JoinIn => self.join_in_messages_sent += 1,
            AttributeEvent::JoinMt => self.join_empty_messages_sent += 1,
            _ => {}
        }
    }
}

/// One attribute's Applicant and Registrar.
#[derive(Debug, Clone)]
pub struct Attribute<V> {
    pub(crate) value: V,
    pub(crate) subtype: Option<AttributeSubtype>,
    pub(crate) applicant: ApplicantState,
    pub(crate) registrar: Option<Registrar>,
    /// stamped on each MT -> IN edge, to order same-index registrations by recency
    pub(crate) generation: u64,
    pub(crate) counters: EventCounters,
}

impl<V: AttributeValue> Attribute<V> {
    pub(crate) fn new(
        value: V,
        subtype: Option<AttributeSubtype>,
        applicant: ApplicantState,
        registrar: Option<Registrar>,
    ) -> Self {
        Self {
            value,
            subtype,
            applicant,
            registrar,
            generation: 0,
            counters: EventCounters::default(),
        }
    }

    #[must_use]
    pub fn attribute_type(&self) -> AttributeType {
        self.value.attribute_type()
    }

    #[must_use]
    pub fn value(&self) -> &V {
        &self.value
    }

    #[must_use]
    pub fn subtype(&self) -> Option<AttributeSubtype> {
        self.subtype
    }

    #[must_use]
    pub fn applicant_state(&self) -> ApplicantState {
        self.applicant
    }

    #[must_use]
    pub fn registrar_state(&self) -> Option<RegistrarState> {
        self.registrar.as_ref().map(Registrar::state)
    }

    #[must_use]
    pub fn is_declared(&self) -> bool {
        self.applicant.is_declared()
    }

    #[must_use]
    pub fn is_registered(&self) -> bool {
        self.registrar_state()
            .is_some_and(RegistrarState::is_registered)
    }

    #[must_use]
    pub fn is_administratively_registered(&self) -> bool {
        self.registrar
            .as_ref()
            .is_some_and(Registrar::is_administratively_registered)
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn counters(&self) -> &EventCounters {
        &self.counters
    }

    /// Neither registered nor declared: the state machines can be discarded (Table 10-3 fn 11).
    pub(crate) fn can_gc(&self) -> bool {
        !self.is_registered() && !self.is_declared()
    }

    /// Registration recency: generation, then subtype rank, then index.
    #[must_use]
    pub fn recency_cmp(&self, other: &Self) -> Ordering {
        let rank = |subtype: Option<AttributeSubtype>| subtype.map_or(0, |s| u16::from(s) + 1);
        self.generation.cmp(&other.generation).then_with(|| {
            (rank(self.subtype), self.value.index())
                .cmp(&(rank(other.subtype), other.value.index()))
        })
    }
}
