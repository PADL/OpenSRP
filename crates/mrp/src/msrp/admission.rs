// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Admission control: bandwidth (34.3, 35.2.4.2) with preemption by importance (ProAV Bridge
//! 9.1, 35.2.4.1), and the per-egress checks of 35.2.4.3.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{AttributeFilter, Participant, Port};

use super::attributes::MsrpAttributeType;
use super::attributes::{MsrpTalker, MsrpValue};
use super::cbs::calculate_bandwidth_used;
use super::config::MsrpConfig;
use super::domain::srp_domain_boundary;
use super::plan::{PlanContext, talker_registration};
use super::port_state::{MsrpPortState, ReservationEpoch};
use super::types::{MsrpFailure, MsrpStreamId, SrClassId, TsnFailureCode};

/// Bandwidth in kbit/s per SR class, indexed by SR class identifier.
#[derive(Debug, Clone, Copy, Default)]
struct ClassBandwidth([i64; SrClassId::ALL.len()]);

impl ClassBandwidth {
    /// Adds a demand; false if it cannot be sized (callers then fail closed).
    fn add(&mut self, demand: Demand) -> bool {
        match demand {
            Demand::None => true,
            Demand::Unsizable => false,
            Demand::Class(class, used) => {
                if let Some(slot) = self.0.get_mut(usize::from(u8::from(class))) {
                    *slot = slot.saturating_add(used);
                }
                true
            }
        }
    }

    /// Every class within its cumulative deltaBandwidth; filling the limit exactly is admissible.
    fn fits(&self, link_speed: u64, config: &MsrpConfig) -> bool {
        SrClassId::ALL.iter().all(|&lowest| {
            let classes = u8::from(lowest)..=u8::from(SrClassId::A);
            let limit = classes
                .clone()
                .filter_map(|id| SrClassId::try_from(id).ok())
                .map(|class| u64::from(config.delta_bandwidth(class)))
                .sum::<u64>()
                .min(100);
            let used: i64 = classes.filter_map(|id| self.0.get(usize::from(id))).sum();
            i128::from(used) * 100 <= i128::from(link_speed) * i128::from(limit)
        })
    }

    /// Whether `self` plus `demand` fits.
    fn admits(&self, demand: Demand, link_speed: u64, config: &MsrpConfig) -> Option<Self> {
        let mut trial = *self;
        (trial.add(demand) && trial.fits(link_speed, config)).then_some(trial)
    }
}

/// The bandwidth a talker reserves on a port.
#[derive(Debug, Clone, Copy)]
enum Demand {
    /// a priority that maps to no SR class reserves nothing
    None,
    Class(SrClassId, i64),
    Unsizable,
}

impl Demand {
    fn of(state: &MsrpPortState, talker: &MsrpTalker) -> Self {
        let Some(class) =
            state.sr_class_for_priority(talker.priority_and_rank.data_frame_priority())
        else {
            return Self::None;
        };
        match calculate_bandwidth_used(class, talker.tspec, false) {
            Ok((_, used)) => Self::Class(class, used),
            Err(_) => Self::Unsizable,
        }
    }
}

/// A stream's age on a port, oldest first; one about to reserve is younger than any
/// reservation and older than an unreserved stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Age {
    Reserved(ReservationEpoch),
    Reserving,
    Unreserved,
}

/// Sorts most important first: Emergency rank (35.2.2.8.5), then the older reservation, then
/// the lower StreamID (35.2.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Importance {
    /// set is non-emergency, so sorts after emergency
    rank: bool,
    age: Age,
    stream_id: MsrpStreamId,
}

/// How a stream takes part in a port's admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// consumes bandwidth if admitted
    Reserving,
    /// declared Advertise without a reservation: only asks whether it would fit
    Advertised,
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    key: Importance,
    demand: Demand,
    role: Role,
}

impl Candidate {
    fn new(state: &MsrpPortState, talker: &MsrpTalker, age: Option<Age>, role: Role) -> Self {
        let epoch = state.reservation_epoch(talker.stream_id);
        Self {
            key: Importance {
                rank: talker.priority_and_rank.rank(),
                age: epoch.map_or(age.unwrap_or(Age::Unreserved), Age::Reserved),
                stream_id: talker.stream_id,
            },
            demand: Demand::of(state, talker),
            role,
        }
    }
}

/// The streams not admitted on a port (ProAV Bridge 9.1): most important first, each if it fits
/// beside the reservations admitted before it; an advertised one takes no bandwidth.
fn rejected_streams(
    mut candidates: Vec<Candidate>,
    link_speed: u64,
    config: &MsrpConfig,
) -> BTreeSet<MsrpStreamId> {
    candidates.sort_unstable_by_key(|candidate| candidate.key);
    let mut kept = ClassBandwidth::default();
    let mut rejected = BTreeSet::new();
    for candidate in candidates {
        match kept.admits(candidate.demand, link_speed, config) {
            Some(trial) if candidate.role == Role::Reserving => kept = trial,
            Some(_) => {}
            None => {
                rejected.insert(candidate.key.stream_id);
            }
        }
    }
    rejected
}

/// The reservations on a port, by stream, other than `except`.
fn reserving(state: &MsrpPortState, except: MsrpStreamId) -> impl Iterator<Item = &MsrpTalker> {
    state
        .reserving_talkers()
        .filter(move |talker| talker.stream_id != except)
}

impl PlanContext<'_> {
    fn failure(&self, code: TsnFailureCode) -> MsrpFailure {
        MsrpFailure {
            system_id: self.system_id,
            failure_code: code,
        }
    }

    /// None if the talker is admitted on the port, else why not: preempted (code 6) only
    /// when strictly higher-rank streams took the bandwidth, otherwise insufficient (code 1).
    fn admission_failure(
        &self,
        state: &MsrpPortState,
        port: &Port,
        talker: &MsrpTalker,
    ) -> Option<MsrpFailure> {
        // the same competition `displaced_streams` judges, seen from this stream
        let own = Candidate::new(state, talker, None, Role::Advertised);
        let others: Vec<Candidate> = reserving(state, talker.stream_id)
            .map(|other| Candidate::new(state, other, None, Role::Reserving))
            .collect();
        let admitted = |mut candidates: Vec<Candidate>| {
            candidates.push(own);
            !rejected_streams(candidates, port.link_speed, self.config).contains(&talker.stream_id)
        };
        if admitted(others.clone()) {
            return None;
        }
        let strictly_higher = |c: &Candidate| !c.key.rank && own.key.rank;
        let lower: Vec<Candidate> = others
            .iter()
            .filter(|c| !strictly_higher(c))
            .copied()
            .collect();
        let lost_to_higher = lower.len() < others.len() && admitted(lower);
        Some(self.failure(if lost_to_higher {
            TsnFailureCode::StreamPreemptedByHigherRank
        } else {
            TsnFailureCode::InsufficientBandwidth
        }))
    }

    /// The streams `talker`, about to reserve on a port, displaces there: reservations it
    /// outranks, and Advertises declared out the port that would no longer be admitted.
    pub(crate) fn displaced_streams(
        &self,
        participant: &Participant<MsrpValue>,
        state: &MsrpPortState,
        port: &Port,
        talker: &MsrpTalker,
    ) -> BTreeSet<MsrpStreamId> {
        let mut candidates: BTreeMap<MsrpStreamId, Candidate> = reserving(state, talker.stream_id)
            .map(|other| {
                let candidate = Candidate::new(state, other, None, Role::Reserving);
                (other.stream_id, candidate)
            })
            .collect();
        candidates.insert(
            talker.stream_id,
            Candidate::new(state, talker, Some(Age::Reserving), Role::Reserving),
        );
        let advertise = MsrpAttributeType::TalkerAdvertise.into();
        for attribute in participant.attributes_matching(advertise, &AttributeFilter::Any) {
            if let MsrpValue::TalkerAdvertise(declared) = attribute.value()
                && attribute.is_declared()
            {
                candidates
                    .entry(declared.stream_id)
                    .or_insert_with(|| Candidate::new(state, declared, None, Role::Advertised));
            }
        }
        let mut displaced = rejected_streams(
            candidates.into_values().collect(),
            port.link_speed,
            self.config,
        );
        displaced.remove(&talker.stream_id);
        displaced
    }

    /// Whether `talker` may be propagated out an egress port (35.2.4.3); `stream_checks`
    /// carries the port-independent checks, computed once per plan.
    pub(crate) fn can_bridge(
        &self,
        participant: &Participant<MsrpValue>,
        talker: &MsrpTalker,
        stream_checks: &mut StreamChecks,
    ) -> Result<(), MsrpFailure> {
        let fail = |code| Err(self.failure(code));
        let id = participant.port();
        let (Some(state), Some(port)) = (self.port_states.get(&id), self.ports.get(&id)) else {
            return fail(TsnFailureCode::InsufficientBridgeResources);
        };
        if !state.enabled {
            return fail(TsnFailureCode::EgressPortIsNotAvbCapable);
        }
        if talker_registration(participant, talker.stream_id)
            .and_then(|value| value.as_talker().copied())
            .is_some_and(|registered| !registered.is_equal_identity(talker))
        {
            return fail(TsnFailureCode::ChangeInFirstValueForRegisteredStreamId);
        }
        // 35.2.2.8.3: multicast or locally administered destinations only, one stream each
        let address = talker.data_frame_parameters.destination_address;
        if !address.is_multicast() && address.0[0] & 0x02 == 0 {
            return fail(TsnFailureCode::UseDifferentDestinationAddress);
        }
        if stream_checks.destination_in_use(self, talker) {
            return fail(TsnFailureCode::StreamDestinationAddressAlreadyInUse);
        }
        let priority = talker.priority_and_rank.data_frame_priority();
        let Some(sr_class_id) = state.sr_class_for_priority(priority) else {
            return fail(TsnFailureCode::RequestedPriorityIsNotAnSrClassPriority);
        };
        // undetermined (None) propagates; a boundary converts to Failed (35.2.4.3)
        if srp_domain_boundary(
            participant,
            state,
            sr_class_id,
            self.config.ignore_as_capable,
            self.is_end_station,
        ) == Some(true)
        {
            return fail(TsnFailureCode::EgressPortIsNotAvbCapable);
        }
        if stream_checks.fan_in_limit_reached(self) {
            return fail(TsnFailureCode::FanInPortLimitReached);
        }
        // Table 35-6 has no code for a zero MaxIntervalFrames
        if talker.tspec.max_interval_frames == 0 {
            return fail(TsnFailureCode::InsufficientBridgeResources);
        }
        // MaxFrameSize and the MTU both exclude media framing (35.2.2.8.4)
        if u32::from(talker.tspec.max_frame_size) > port.mtu {
            return fail(TsnFailureCode::MaxFrameSizeTooLargeForMedia);
        }
        self.admission_failure(state, port, talker)
            .map_or(Ok(()), Err)
    }
}

/// Checks that do not depend on the egress port, evaluated lazily once per plan.
#[derive(Debug, Default)]
pub(crate) struct StreamChecks {
    destination_in_use: Option<bool>,
    fan_in_limit_reached: Option<bool>,
}

impl StreamChecks {
    /// 35.2.2.8.3: another stream's registered Talker uses this destination.
    fn destination_in_use(&mut self, cx: &PlanContext<'_>, talker: &MsrpTalker) -> bool {
        *self.destination_in_use.get_or_insert_with(|| {
            let address = talker.data_frame_parameters.destination_address;
            cx.base_participants().any(|participant| {
                [
                    MsrpAttributeType::TalkerAdvertise,
                    MsrpAttributeType::TalkerFailed,
                ]
                .into_iter()
                .flat_map(|t| participant.registered(t.into(), &AttributeFilter::Any))
                .filter_map(|attribute| attribute.value().as_talker())
                .any(|other| {
                    other.stream_id != talker.stream_id
                        && other.data_frame_parameters.destination_address == address
                })
            })
        })
    }

    /// Ports with a registered Listener reach the configured fan-in limit.
    fn fan_in_limit_reached(&mut self, cx: &PlanContext<'_>) -> bool {
        let max = cx.config.max_fan_in_ports;
        if max == 0 {
            return false;
        }
        *self.fan_in_limit_reached.get_or_insert_with(|| {
            let listener = MsrpAttributeType::Listener.into();
            cx.base_participants()
                .filter(|p| p.is_registered(listener, &AttributeFilter::Any))
                .count()
                >= max
        })
    }
}
