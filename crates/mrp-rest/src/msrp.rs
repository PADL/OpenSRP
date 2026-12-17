// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! `/api/avb/msrp`: ports, declarations and streams (Swift MSRPHandler).

use std::collections::BTreeSet;

use ::mrp::MAP_BASE_SPANNING_TREE_CONTEXT as BASE;
use ::mrp::model::{AttributeFilter, MrpApplication, Participant, PortId};
use ::mrp::msrp::{
    MsrpApplication, MsrpAttributeSubtype, MsrpAttributeType, MsrpPortState, MsrpStreamId,
    MsrpValue, SrClassId, TsnFailureCode,
};
use serde::{Serialize, Serializer};

use crate::{Body, Cx, Path, RestBridge, json};

type Msrp = MrpApplication<MsrpApplication>;
type Attribute = ::mrp::model::Attribute<MsrpValue>;

/// A stream ID as Swift's `streamIDString`: 16 lowercase hex digits, no `0x`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamId(MsrpStreamId);

impl Serialize for StreamId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:016x}", self.0.0))
    }
}

/// Swift `TSNFailureCode`'s case name, its `String(describing:)`.
fn failure_reason(code: TsnFailureCode) -> &'static str {
    match code {
        TsnFailureCode::Unknown => "unknown",
        TsnFailureCode::InsufficientBandwidth => "insufficientBandwidth",
        TsnFailureCode::InsufficientBridgeResources => "insufficientBridgeResources",
        TsnFailureCode::InsufficientBandwidthForTrafficClass => {
            "insufficientBandwidthForTrafficClass"
        }
        TsnFailureCode::StreamIdAlreadyInUse => "streamIDAlreadyInUse",
        TsnFailureCode::StreamDestinationAddressAlreadyInUse => {
            "streamDestinationAddressAlreadyInUse"
        }
        TsnFailureCode::StreamPreemptedByHigherRank => "streamPreemptedByHigherRank",
        TsnFailureCode::ReportedLatencyHasChanged => "reportedLatencyHasChanged",
        TsnFailureCode::EgressPortIsNotAvbCapable => "egressPortIsNotAvbCapable",
        TsnFailureCode::UseDifferentDestinationAddress => "useDifferentDestinationAddress",
        TsnFailureCode::OutOfMsrpResources => "outOfMSRPResources",
        TsnFailureCode::OutOfMmrpResources => "outOfMMRPResources",
        TsnFailureCode::CannotStoreDestinationAddress => "cannotStoreDestinationAddress",
        TsnFailureCode::RequestedPriorityIsNotAnSrClassPriority => {
            "requestedPriorityIsNotAnSRClassPriority"
        }
        TsnFailureCode::MaxFrameSizeTooLargeForMedia => "maxFrameSizeTooLargeForMedia",
        TsnFailureCode::FanInPortLimitReached => "fanInPortLimitReached",
        TsnFailureCode::ChangeInFirstValueForRegisteredStreamId => {
            "changeInFirstValueForRegisteredStreamID"
        }
        TsnFailureCode::VlanBlockedOnEgressPort => "vlanBlockedOnEgressPort",
        TsnFailureCode::VlanTaggingDisabledOnEgressPort => "vlanTaggingDisabledOnEgressPort",
        TsnFailureCode::SrClassPriorityMismatch => "srClassPriorityMismatch",
        TsnFailureCode::EnhancedFeatureCannotBePropagated => "enhancedFeatureCannotBePropagated",
        TsnFailureCode::MaxLatencyExceeded => "maxLatencyExceeded",
        TsnFailureCode::NearestBridgeNetworkIdentificationFailed => {
            "nearestBridgeNetworkIdentificationFailed"
        }
        TsnFailureCode::StreamTransformationNotSupported => "streamTransformationNotSupported",
        TsnFailureCode::StreamIdTypeNotSupportedForTransformation => {
            "streamIDTypeNotSupportedForTransformation"
        }
        TsnFailureCode::EnhancedFeatureRequiresCnc => "enhancedFeatureRequiresCNC",
    }
}

/// A Listener declaration type; "" for none or Ignore.
fn listener_type(attribute: &Attribute) -> &'static str {
    match attribute
        .subtype()
        .and_then(|s| MsrpAttributeSubtype::try_from(s).ok())
    {
        Some(MsrpAttributeSubtype::Ready) => "ready",
        Some(MsrpAttributeSubtype::ReadyFailed) => "ready_failed",
        Some(MsrpAttributeSubtype::AskingFailed) => "asking_failed",
        Some(MsrpAttributeSubtype::Ignore) | None => "",
    }
}

/// Swift `MSRPStreamID(stringLiteral:)`: hex digits, zero rejected.
fn parse_stream_id(s: &str) -> Option<MsrpStreamId> {
    u64::from_str_radix(s, 16)
        .ok()
        .filter(|id| *id != 0)
        .map(MsrpStreamId)
}

/// Every attribute of a type, registered or not, optionally of one stream.
fn attributes(
    participant: &Participant<MsrpValue>,
    attribute_type: MsrpAttributeType,
    stream_id: Option<MsrpStreamId>,
) -> Vec<&Attribute> {
    participant
        .attributes_matching(attribute_type.into(), &AttributeFilter::Any)
        .filter(|attribute| stream_id.is_none_or(|id| attribute.value().stream_id() == Some(id)))
        .collect()
}

/// MSRPHandler.TalkerFailed's additions to MSRPHandler.Talker.
#[derive(Debug, Serialize)]
struct Failure {
    failure_code: u8,
    failure_reason: &'static str,
    system_id: String,
}

/// MSRPHandler.Talker, or MSRPHandler.TalkerFailed with a failure.
#[derive(Debug, Serialize)]
struct Talker {
    stream_id: StreamId,
    #[serde(flatten)]
    failure: Option<Failure>,
    accumulated_latency: u32,
    destination: String,
    registered: bool,
    declared: bool,
}

/// MSRPHandler.Listener
#[derive(Debug, Serialize)]
struct Listener {
    stream_id: StreamId,
    #[serde(rename = "type")]
    kind: &'static str,
    registered: bool,
    declared: bool,
}

/// A Talker or Listener declaration, by attribute value.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Declaration {
    Talker(Talker),
    Listener(Listener),
}

impl Declaration {
    fn new(attribute: &Attribute) -> Option<Self> {
        let (registered, declared) = (attribute.is_registered(), attribute.is_declared());
        let (talker, failure) = match attribute.value() {
            MsrpValue::TalkerAdvertise(talker) => (talker, None),
            MsrpValue::TalkerFailed(talker, failure) => (talker, Some(failure)),
            MsrpValue::Listener(stream_id) => {
                return Some(Self::Listener(Listener {
                    stream_id: StreamId(*stream_id),
                    kind: listener_type(attribute),
                    registered,
                    declared,
                }));
            }
            MsrpValue::Domain(_) => return None,
        };
        Some(Self::Talker(Talker {
            stream_id: StreamId(talker.stream_id),
            failure: failure.map(|failure| Failure {
                failure_code: failure.failure_code.into(),
                failure_reason: failure_reason(failure.failure_code),
                system_id: failure.system_id.to_string(),
            }),
            accumulated_latency: talker.accumulated_latency,
            destination: talker.data_frame_parameters.destination_address.to_string(),
            registered,
            declared,
        }))
    }
}

fn declarations(
    participant: &Participant<MsrpValue>,
    attribute_type: MsrpAttributeType,
) -> Vec<Declaration> {
    attributes(participant, attribute_type, None)
        .into_iter()
        .filter_map(Declaration::new)
        .collect()
}

/// MSRPHandler.Stream.Listener: a registered Listener on one port.
#[derive(Debug, Serialize)]
struct StreamListener<'a> {
    port_number: u32,
    port_name: &'a str,
    connected: bool,
    #[serde(rename = "type")]
    kind: &'static str,
    stream_age: u32,
}

impl<'a> StreamListener<'a> {
    fn new<B: RestBridge>(
        cx: &Cx<'a, B>,
        msrp: &Msrp,
        participant: &Participant<MsrpValue>,
        stream_id: MsrpStreamId,
    ) -> Option<Self> {
        let attribute = attributes(participant, MsrpAttributeType::Listener, Some(stream_id))
            .into_iter()
            .find(|attribute| attribute.is_registered())?;
        let kind = listener_type(attribute);
        let port = participant.port();
        Some(Self {
            port_number: port.0,
            port_name: cx.port_name(port),
            connected: kind == "ready",
            kind,
            stream_age: msrp
                .logic
                .port_state(port)
                .map_or(0, |state| state.stream_age(stream_id, cx.now)),
        })
    }
}

/// MSRPHandler.Stream.Talker
#[derive(Debug, Serialize)]
struct StreamTalker<'a> {
    port_number: u32,
    port_name: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
}

/// MSRPHandler.Stream: a registered Talker and the Listeners registered for it.
#[derive(Debug, Serialize)]
struct Stream<'a> {
    stream_id: StreamId,
    vid: u16,
    priority: u8,
    bandwidth: i64,
    destination: String,
    rank: &'static str,
    talker: StreamTalker<'a>,
    listener: Vec<StreamListener<'a>>,
}

impl<'a> Stream<'a> {
    /// None where Swift's initializer threw: no port state, or an unsizable class.
    fn new<B: RestBridge>(
        cx: &Cx<'a, B>,
        msrp: &Msrp,
        participant: &Participant<MsrpValue>,
        attribute: &Attribute,
    ) -> Option<Self> {
        let port = participant.port();
        msrp.logic.port_state(port)?;
        let (talker, bandwidth, talker_type) = match attribute.value() {
            MsrpValue::TalkerAdvertise(talker) => (
                talker,
                msrp.logic.bandwidth_used(port, talker)?,
                "talker_advertise",
            ),
            MsrpValue::TalkerFailed(talker, _) => (talker, 0, "talker_failed"),
            MsrpValue::Listener(_) | MsrpValue::Domain(_) => return None,
        };
        let listener = msrp
            .participants
            .in_context(BASE)
            .filter_map(|p| StreamListener::new(cx, msrp, p, talker.stream_id))
            .collect();
        Some(Self {
            stream_id: StreamId(talker.stream_id),
            vid: talker.data_frame_parameters.vlan_identifier.vid(),
            priority: talker.priority_and_rank.data_frame_priority().into(),
            bandwidth,
            destination: talker.data_frame_parameters.destination_address.to_string(),
            // the rank bit is set for non-emergency traffic
            rank: if talker.priority_and_rank.rank() {
                "non_emergency"
            } else {
                "emergency"
            },
            talker: StreamTalker {
                port_number: port.0,
                port_name: cx.port_name(port),
                kind: talker_type,
            },
            listener,
        })
    }
}

/// Registered Talkers by port, then stream ID (Swift's order came from a Set).
fn streams<'a, B: RestBridge>(
    cx: &Cx<'a, B>,
    msrp: &Msrp,
    stream_id: Option<MsrpStreamId>,
) -> Vec<Stream<'a>> {
    let mut streams = Vec::new();
    for participant in msrp.participants.in_context(BASE) {
        let mut talkers: Vec<&Attribute> = [
            MsrpAttributeType::TalkerAdvertise,
            MsrpAttributeType::TalkerFailed,
        ]
        .into_iter()
        .flat_map(|t| attributes(participant, t, stream_id))
        .filter(|attribute| attribute.is_registered())
        .collect();
        talkers.sort_by_key(|attribute| attribute.value().stream_id());
        streams.extend(
            talkers
                .into_iter()
                .filter_map(|attribute| Stream::new(cx, msrp, participant, attribute)),
        );
    }
    streams
}

/// MSRPHandler.SRClass for a class the port has a priority for.
#[derive(Debug, Serialize)]
struct SrClass {
    delta_bandwidth: u32,
    present: bool,
    domain_boundary_port: bool,
    vid: u16,
    sr_class_id: u8,
    priority: u8,
    oper_idle_slope: i64,
    #[serde(rename = "_applicant_state")]
    applicant_state: String,
    #[serde(rename = "_registrar_state")]
    registrar_state: String,
}

impl SrClass {
    /// `streams` are the registered streams this port has a Listener attribute for.
    fn new<B: RestBridge>(
        cx: &Cx<'_, B>,
        msrp: &Msrp,
        participant: &Participant<MsrpValue>,
        class: SrClassId,
        streams: &[&Stream<'_>],
    ) -> Option<Self> {
        let port = participant.port();
        let state = msrp.logic.port_state(port)?;
        let domain = msrp.logic.domain(port, class)?;
        // our own Domain's Applicant, and any registration for the class (maybe a peer's)
        let domains: Vec<&Attribute> = attributes(participant, MsrpAttributeType::Domain, None)
            .into_iter()
            .filter(|a| matches!(a.value(), MsrpValue::Domain(d) if d.sr_class_id == class))
            .collect();
        let applicant_state = domains
            .iter()
            .find(|a| *a.value() == MsrpValue::Domain(domain))
            .map_or_else(|| "VO".to_owned(), |a| a.applicant_state().to_string());
        let registrar_state = domains
            .iter()
            .find(|a| a.is_registered())
            .and_then(|a| a.registrar_state())
            .map_or_else(|| "MT".to_owned(), |s| s.to_string());
        let priority = state
            .sr_class_priority_map()
            .get(&class)
            .map_or(0, |&p| u8::from(p));
        let bandwidths: Vec<i64> = streams
            .iter()
            .filter(|stream| stream.priority == priority)
            .map(|stream| stream.bandwidth)
            .collect();
        Some(Self {
            delta_bandwidth: msrp.logic.config().delta_bandwidth(class),
            present: !bandwidths.is_empty(),
            domain_boundary_port: msrp
                .is_srp_domain_boundary(port, class, cx.controller.is_end_station())
                .unwrap_or(true),
            vid: domain.sr_class_vid,
            sr_class_id: class.into(),
            priority,
            // kbit/s to bit/s
            oper_idle_slope: bandwidths.iter().sum::<i64>().saturating_mul(1000),
            applicant_state,
            registrar_state,
        })
    }
}

/// The streams a port has Listener attributes for.
fn active_streams<'s, 'a>(
    participant: &Participant<MsrpValue>,
    streams: &'s [Stream<'a>],
) -> Vec<&'s Stream<'a>> {
    let listening: BTreeSet<MsrpStreamId> =
        attributes(participant, MsrpAttributeType::Listener, None)
            .into_iter()
            .filter_map(|attribute| attribute.value().stream_id())
            .collect();
    streams
        .iter()
        .filter(|stream| listening.contains(&stream.stream_id.0))
        .collect()
}

/// The `sr_class` dictionary, keyed by lowercase class letter.
#[derive(Debug)]
struct SrClasses(Vec<(SrClassId, SrClass)>);

impl SrClasses {
    fn new<B: RestBridge>(
        cx: &Cx<'_, B>,
        msrp: &Msrp,
        participant: &Participant<MsrpValue>,
        streams: &[Stream<'_>],
    ) -> Self {
        let active = active_streams(participant, streams);
        Self(
            SrClassId::ALL
                .into_iter()
                .filter_map(|class| {
                    SrClass::new(cx, msrp, participant, class, &active)
                        .map(|sr_class| (class, sr_class))
                })
                .collect(),
        )
    }
}

impl Serialize for SrClasses {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.0
                .iter()
                .map(|(class, sr_class)| (class.to_string().to_ascii_lowercase(), sr_class)),
        )
    }
}

fn is_enabled(msrp: &Msrp, port: PortId) -> bool {
    msrp.logic
        .port_state(port)
        .is_some_and(MsrpPortState::is_enabled)
}

/// The cached asCapable admission relies on, not a fresh query.
fn is_as_capable(msrp: &Msrp, port: PortId) -> bool {
    msrp.logic
        .port_state(port)
        .and_then(MsrpPortState::as_capable)
        .unwrap_or(false)
}

/// Spanning-tree Forwarding, not AVB admission.
fn is_forwarding(msrp: &Msrp, port: PortId) -> bool {
    msrp.logic
        .port_state(port)
        .is_some_and(MsrpPortState::is_forwarding)
}

/// MSRPHandler.Port
#[derive(Debug, Serialize)]
struct Port<'a> {
    enabled: bool,
    talker: Vec<Declaration>,
    talker_failed: Vec<Declaration>,
    listener: Vec<Declaration>,
    sr_class: SrClasses,
    port_number: u32,
    port_name: &'a str,
    transmit_rate: i64,
    as_capable: bool,
    forwarding: bool,
}

impl<'a> Port<'a> {
    fn new<B: RestBridge>(
        cx: &Cx<'a, B>,
        msrp: &Msrp,
        participant: &Participant<MsrpValue>,
        streams: &[Stream<'_>],
    ) -> Self {
        let port = participant.port();
        Self {
            enabled: is_enabled(msrp, port),
            talker: declarations(participant, MsrpAttributeType::TalkerAdvertise),
            talker_failed: declarations(participant, MsrpAttributeType::TalkerFailed),
            listener: declarations(participant, MsrpAttributeType::Listener),
            sr_class: SrClasses::new(cx, msrp, participant, streams),
            port_number: port.0,
            port_name: cx.port_name(port),
            transmit_rate: msrp.logic.transmit_rate(&msrp.participants, port),
            as_capable: is_as_capable(msrp, port),
            forwarding: is_forwarding(msrp, port),
        }
    }
}

fn ports<'a, B: RestBridge>(cx: &Cx<'a, B>, msrp: &Msrp, streams: &[Stream<'_>]) -> Vec<Port<'a>> {
    msrp.participants
        .in_context(BASE)
        .map(|participant| Port::new(cx, msrp, participant, streams))
        .collect()
}

/// MSRPHandler.Status
#[derive(Debug, Serialize)]
struct Status<'a> {
    ignore_as_capable: bool,
    max_talker_attributes: usize,
    port: Vec<Port<'a>>,
    stream: Vec<Stream<'a>>,
}

pub(crate) fn route<B: RestBridge>(cx: &Cx<'_, B>, path: Path<'_>) -> Option<Body> {
    let msrp = cx.controller.msrp()?;
    match path.key {
        [] => {
            let stream = streams(cx, msrp, None);
            Some(json(&Status {
                ignore_as_capable: msrp.logic.ignore_as_capable(),
                max_talker_attributes: msrp.logic.max_talker_attributes(),
                port: ports(cx, msrp, &stream),
                stream,
            }))
        }
        ["ignore_as_capable"] => Some(json(&msrp.logic.ignore_as_capable())),
        ["max_talker_attributes"] => Some(json(&msrp.logic.max_talker_attributes())),
        ["port"] => Some(json(&ports(cx, msrp, &streams(cx, msrp, None)))),
        ["stream"] => Some(json(&streams(cx, msrp, None))),
        ["port", _, ..] => port_route(cx, msrp, path.arg(1)?, path.skip(2)?),
        ["stream", _, ..] => stream_route(cx, msrp, path.arg(1)?, path.skip(2)?),
        _ => None,
    }
}

/// `/port/:port_number/...`
fn port_route<B: RestBridge>(
    cx: &Cx<'_, B>,
    msrp: &Msrp,
    port: &str,
    path: Path<'_>,
) -> Option<Body> {
    let port = cx.port(port)?.id;
    let participant = msrp.participants.get(BASE, port)?;
    match path.key {
        [] => {
            let streams = streams(cx, msrp, None);
            Some(json(&Port::new(cx, msrp, participant, &streams)))
        }
        ["as_capable"] => Some(json(&is_as_capable(msrp, port))),
        ["enabled"] => Some(json(&is_enabled(msrp, port))),
        ["forwarding"] => Some(json(&is_forwarding(msrp, port))),
        ["port_number"] => Some(json(&port.0)),
        ["transmit_rate"] => Some(json(&msrp.logic.transmit_rate(&msrp.participants, port))),
        ["sr_class", rest @ ..] => {
            let streams = streams(cx, msrp, None);
            sr_class_route(&SrClasses::new(cx, msrp, participant, &streams), rest)
        }
        ["listener", ..] => {
            declaration_route(participant, MsrpAttributeType::Listener, path.skip(1)?)
        }
        ["talker", ..] => declaration_route(
            participant,
            MsrpAttributeType::TalkerAdvertise,
            path.skip(1)?,
        ),
        ["talker_failed", ..] => {
            declaration_route(participant, MsrpAttributeType::TalkerFailed, path.skip(1)?)
        }
        _ => None,
    }
}

/// `/port/:port_number/sr_class[/a|b[/field]]`, the class letter without case.
fn sr_class_route(classes: &SrClasses, key: &[&str]) -> Option<Body> {
    let (class, rest) = match key {
        [] => return Some(json(classes)),
        ["a", rest @ ..] => (SrClassId::A, rest),
        ["b", rest @ ..] => (SrClassId::B, rest),
        _ => return None,
    };
    let (_, c) = classes.0.iter().find(|(id, _)| *id == class)?;
    match rest {
        [] => Some(json(c)),
        ["delta_bandwidth"] => Some(json(&c.delta_bandwidth)),
        ["domain_boundary_port"] => Some(json(&c.domain_boundary_port)),
        ["present"] => Some(json(&c.present)),
        ["priority"] => Some(json(&c.priority)),
        ["sr_class_id"] => Some(json(&c.sr_class_id)),
        ["vid"] => Some(json(&c.vid)),
        _ => None,
    }
}

/// `/port/:port_number/{listener,talker,talker_failed}[/:stream_id[/field]]`
fn declaration_route(
    participant: &Participant<MsrpValue>,
    attribute_type: MsrpAttributeType,
    path: Path<'_>,
) -> Option<Body> {
    let [_, rest @ ..] = path.key else {
        return Some(json(&declarations(participant, attribute_type)));
    };
    let stream_id = parse_stream_id(path.arg(0)?)?;
    let attribute = *attributes(participant, attribute_type, Some(stream_id)).first()?;
    let declaration = Declaration::new(attribute)?;
    let (talker, listener) = match &declaration {
        Declaration::Talker(talker) => (Some(talker), None),
        Declaration::Listener(listener) => (None, Some(listener)),
    };
    let failure = talker.and_then(|talker| talker.failure.as_ref());
    match rest {
        [] => Some(json(&declaration)),
        ["declared"] => Some(json(&attribute.is_declared())),
        ["registered"] => Some(json(&attribute.is_registered())),
        ["stream_id"] => Some(json(&StreamId(stream_id))),
        ["type"] => Some(json(listener?.kind)),
        ["accumulated_latency"] => Some(json(&talker?.accumulated_latency)),
        ["destination"] => Some(json(&talker?.destination)),
        ["failure_code"] => Some(json(&failure?.failure_code)),
        ["failure_reason"] => Some(json(failure?.failure_reason)),
        ["system_id"] => Some(json(&failure?.system_id)),
        _ => None,
    }
}

/// `/stream/:stream_id/...`
fn stream_route<B: RestBridge>(
    cx: &Cx<'_, B>,
    msrp: &Msrp,
    id: &str,
    path: Path<'_>,
) -> Option<Body> {
    let stream_id = parse_stream_id(id)?;
    match path.key {
        // Swift looked for a "port" segment after the stream here and never matched
        ["listener", _, rest @ ..] => {
            let port = cx.port(path.arg(1)?)?.id;
            let participant = msrp.participants.get(BASE, port)?;
            let listener = StreamListener::new(cx, msrp, participant, stream_id)?;
            match rest {
                [] => Some(json(&listener)),
                ["connected"] => Some(json(&listener.connected)),
                ["port_number"] => Some(json(&listener.port_number)),
                ["type"] => Some(json(listener.kind)),
                _ => None,
            }
        }
        key => {
            let stream = streams(cx, msrp, Some(stream_id)).into_iter().next()?;
            match key {
                [] => Some(json(&stream)),
                ["bandwidth"] => Some(json(&stream.bandwidth)),
                ["destination"] => Some(json(&stream.destination)),
                ["listener"] => Some(json(&stream.listener)),
                ["priority"] => Some(json(&stream.priority)),
                ["rank"] => Some(json(stream.rank)),
                ["stream_id"] => Some(json(&stream.stream_id)),
                ["talker"] => Some(json(&stream.talker)),
                ["vid"] => Some(json(&stream.vid)),
                ["talker", "port_number"] => Some(json(&stream.talker.port_number)),
                ["talker", "type"] => Some(json(stream.talker.kind)),
                _ => None,
            }
        }
    }
}
