// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Per-stream planning: a pure function of the registrations and port states giving the
//! declarations and reservations a stream should have (35.2.4).

use std::collections::{BTreeMap, BTreeSet};

use crate::base::types::MAP_BASE_SPANNING_TREE_CONTEXT;
use crate::model::{AttributeFilter, Participant, ParticipantSet, PortId, PortTable};

use super::admission::StreamChecks;
use super::attributes::MsrpAttributeType;
use super::attributes::{MsrpTalker, MsrpValue};
use super::config::MsrpConfig;
use super::domain::srp_domain_boundary;
use super::port_state::MsrpPortState;
use super::types::{MsrpDeclarationType, MsrpFailure, MsrpStreamId, MsrpSystemId, TsnFailureCode};

/// The read-only inputs of a stream plan.
#[derive(Debug, Clone, Copy)]
pub struct PlanContext<'a> {
    pub participants: &'a ParticipantSet<MsrpValue>,
    pub ports: &'a PortTable,
    pub port_states: &'a BTreeMap<PortId, MsrpPortState>,
    pub config: &'a MsrpConfig,
    pub system_id: MsrpSystemId,
    pub is_end_station: bool,
}

/// The registered Talker a stream's declarations and reservations derive from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundTalker {
    /// the port facing the Talker
    pub port: PortId,
    /// a Talker Advertise or Talker Failed
    pub value: MsrpValue,
}

impl BoundTalker {
    #[must_use]
    pub fn talker(&self) -> MsrpTalker {
        self.value.as_talker().copied().unwrap_or_default()
    }

    /// The FailureInformation of a Talker Failed.
    #[must_use]
    pub fn failure(&self) -> Option<MsrpFailure> {
        match self.value {
            MsrpValue::TalkerFailed(_, failure) => Some(failure),
            _ => None,
        }
    }
}

/// A Talker declaration to make out a port: Advertise, or Failed with this failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TalkerDeclaration {
    pub port: PortId,
    pub failure: Option<MsrpFailure>,
}

/// The desired declarations and reservations for one stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPlan {
    pub stream_id: MsrpStreamId,
    pub bound_talker: Option<BoundTalker>,
    pub talker_declarations: Vec<TalkerDeclaration>,
    /// the merged Listener declaration propagated toward the Talker (35.2.4.4.3)
    pub merged_listener: Option<MsrpDeclarationType>,
    /// ports whose Listeners were merged; a New on one marks the merge New (10.3 a)
    pub listener_source_ports: BTreeSet<PortId>,
    /// ports reserving for the stream, with their Ready or Ready Failed declaration
    pub listener_ports: Vec<(PortId, MsrpDeclarationType)>,
    /// lower-importance streams this one displaces by reserving (ProAV Bridge 9.1)
    pub displaced_streams: BTreeSet<MsrpStreamId>,
}

impl StreamPlan {
    fn new(stream_id: MsrpStreamId) -> Self {
        Self {
            stream_id,
            bound_talker: None,
            talker_declarations: Vec::new(),
            merged_listener: None,
            listener_source_ports: BTreeSet::new(),
            listener_ports: Vec::new(),
            displaced_streams: BTreeSet::new(),
        }
    }
}

/// Merges Listener declarations toward the Talker (35.2.4.4.3, Table 35-12).
#[must_use]
pub fn merge_listener(
    declaration: MsrpDeclarationType,
    merged: Option<MsrpDeclarationType>,
) -> MsrpDeclarationType {
    use MsrpDeclarationType::{ListenerAskingFailed, ListenerReady, ListenerReadyFailed};
    match declaration {
        ListenerReady if matches!(merged, None | Some(ListenerReady)) => ListenerReady,
        ListenerReady | ListenerReadyFailed => ListenerReadyFailed,
        ListenerAskingFailed if matches!(merged, Some(ListenerReady | ListenerReadyFailed)) => {
            ListenerReadyFailed
        }
        ListenerAskingFailed => ListenerAskingFailed,
        // only Listener declarations are merged
        _ => merged.unwrap_or(declaration),
    }
}

/// The registered Listener declaration for a stream on a port; Ignore is none.
pub(crate) fn listener_registration(
    participant: &Participant<MsrpValue>,
    stream_id: MsrpStreamId,
) -> Option<MsrpDeclarationType> {
    let (subtype, _) = participant.find_attribute(
        MsrpAttributeType::Listener.into(),
        &AttributeFilter::Index(stream_id.0),
    )?;
    MsrpDeclarationType::from_listener_subtype(subtype)
        .ok()
        .flatten()
}

/// The registered Talker for a stream on a port; Talker Failed takes precedence.
pub(crate) fn talker_registration(
    participant: &Participant<MsrpValue>,
    stream_id: MsrpStreamId,
) -> Option<MsrpValue> {
    let filter = AttributeFilter::Index(stream_id.0);
    [
        MsrpAttributeType::TalkerFailed,
        MsrpAttributeType::TalkerAdvertise,
    ]
    .into_iter()
    .find_map(|t| participant.find_attribute(t.into(), &filter))
    .map(|(_, value)| value)
}

impl PlanContext<'_> {
    pub(crate) fn base_participants(&self) -> impl Iterator<Item = &Participant<MsrpValue>> {
        self.participants.in_context(MAP_BASE_SPANNING_TREE_CONTEXT)
    }

    fn is_forwarding(&self, port: PortId) -> bool {
        self.port_states
            .get(&port)
            .is_some_and(MsrpPortState::is_forwarding)
    }

    /// The Talker registration to bind: on a Forwarding port (35.1.3.1), an Advertise
    /// preferred over a Failed, else the lowest port.
    #[must_use]
    pub fn bound_talker(&self, stream_id: MsrpStreamId) -> Option<BoundTalker> {
        let mut bound: Option<BoundTalker> = None;
        for participant in self.base_participants() {
            if !self.is_forwarding(participant.port()) {
                continue;
            }
            let Some(value) = talker_registration(participant, stream_id) else {
                continue;
            };
            let replaces = bound.is_none_or(|b| {
                matches!(b.value, MsrpValue::TalkerFailed(..))
                    && matches!(value, MsrpValue::TalkerAdvertise(_))
            });
            if replaces {
                bound = Some(BoundTalker {
                    port: participant.port(),
                    value,
                });
            }
        }
        bound
    }

    /// 35.2.1.4 h.1: a Talker whose own port is not positively in the domain is outside
    /// it, so its Advertise is converted to Failed everywhere (35.2.4.3).
    fn ingress_boundary_failure(&self, bound: &BoundTalker) -> Option<MsrpFailure> {
        let MsrpValue::TalkerAdvertise(talker) = bound.value else {
            return None;
        };
        let state = self.port_states.get(&bound.port)?;
        let sr_class_id =
            state.sr_class_for_priority(talker.priority_and_rank.data_frame_priority())?;
        let participant = self
            .participants
            .get(MAP_BASE_SPANNING_TREE_CONTEXT, bound.port)?;
        let boundary = srp_domain_boundary(
            participant,
            state,
            sr_class_id,
            self.config.ignore_as_capable,
            self.is_end_station,
        );
        (boundary != Some(false)).then_some(MsrpFailure {
            system_id: self.system_id,
            failure_code: TsnFailureCode::EgressPortIsNotAvbCapable,
        })
    }

    /// Plans one stream.
    #[must_use]
    pub fn plan(&self, stream_id: MsrpStreamId) -> StreamPlan {
        let mut plan = StreamPlan::new(stream_id);
        let Some(bound) = self.bound_talker(stream_id) else {
            return plan;
        };
        plan.bound_talker = Some(bound);
        let talker = bound.talker();
        let failed = bound.failure();
        // an end station does not propagate, so has no ingress to judge
        let ingress_failure = if self.is_end_station || failed.is_some() {
            None
        } else {
            self.ingress_boundary_failure(&bound)
        };
        let mut checks = StreamChecks::default();

        for participant in self.base_participants() {
            let id = participant.port();
            // a blocked port propagates and reserves nothing (35.1.3.1)
            if !self.is_forwarding(id) {
                continue;
            }
            // the Talker's own port: only a Listener on a shared medium reserves there
            if id == bound.port {
                let shared = self.ports.get(&id).is_some_and(|p| !p.is_point_to_point);
                if shared
                    && failed.is_none()
                    && let Some(declaration) = listener_registration(participant, stream_id)
                    && declaration.is_listener_ready()
                {
                    plan.listener_ports.push((id, declaration));
                }
                continue;
            }

            let egress_failure = failed
                .or(ingress_failure)
                .or_else(|| self.can_bridge(participant, &talker, &mut checks).err());

            if let Some(own) = listener_registration(participant, stream_id) {
                // a failed egress reserves nothing and merges Asking Failed (Table 35-12)
                let declaration = if egress_failure.is_some() {
                    MsrpDeclarationType::ListenerAskingFailed
                } else {
                    own
                };
                if declaration.is_listener_ready() {
                    plan.listener_ports.push((id, declaration));
                    if let (Some(state), Some(port)) =
                        (self.port_states.get(&id), self.ports.get(&id))
                    {
                        plan.displaced_streams.extend(self.displaced_streams(
                            participant,
                            state,
                            port,
                            &talker,
                        ));
                    }
                }
                plan.merged_listener = Some(merge_listener(declaration, plan.merged_listener));
                plan.listener_source_ports.insert(id);
            }

            // never declare the Talker onto a port that registers it
            if talker_registration(participant, stream_id).is_none() {
                plan.talker_declarations.push(TalkerDeclaration {
                    port: id,
                    failure: egress_failure,
                });
            }
        }
        plan
    }
}
