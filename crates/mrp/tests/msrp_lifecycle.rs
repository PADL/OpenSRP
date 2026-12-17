// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// MSRP through port updates, removal and shutdown, driven through the controller.

mod common;

use std::collections::BTreeSet;

use common::{Harness, TalkerSpec, advertise_with, mock_port, mock_port_with, sid};
use mrp::AttributeEvent::{JoinIn, Lv};
use mrp::model::{AttributeFilter, PortId, StpPortState};
use mrp::msrp::{
    Msrp, MsrpApplication, MsrpAttributeSubtype::Ready, MsrpAttributeType, MsrpConfig, MsrpDomain,
    MsrpStreamId, MsrpTspec, MsrpValue, SrClassId, TsnFailureCode,
};
use mrp::mvrp::MvrpApplication;
use mrp::{Eui48, LeaveAllEvent, Message, Mrpdu, Pcp, VectorAttribute};

fn domain(class: SrClassId, pcp: Pcp) -> MsrpValue {
    MsrpValue::Domain(MsrpDomain {
        sr_class_id: class,
        sr_class_priority: pcp,
        sr_class_vid: 2,
    })
}

fn drive_domains(h: &mut Harness, port: u32) {
    h.drive_msrp(port, domain(SrClassId::A, Pcp::Ca), JoinIn, None);
    h.drive_msrp(port, domain(SrClassId::B, Pcp::Ee), JoinIn, None);
}

fn stream(i: u64, frame: u16) -> MsrpValue {
    advertise_with(
        0x0001_0000_0000_0000 + i,
        TalkerSpec {
            dest: Eui48::try_from(0x91E0_F000_0000 + i).unwrap(),
            rank: true,
            tspec: MsrpTspec {
                max_frame_size: frame,
                max_interval_frames: 1,
            },
            ..TalkerSpec::default()
        },
    )
}

fn id(i: u64) -> MsrpStreamId {
    sid(0x0001_0000_0000_0000 + i)
}

fn harness(ports: Vec<mrp::model::Port>, config: MsrpConfig) -> Harness {
    Harness::msrp_with(
        ports,
        config,
        false,
        common::config_timers(None, None),
        |_| {},
    )
}

/// A link that is down and Disabled.
fn down_port(id: u32) -> mrp::model::Port {
    let mut port = mock_port(id);
    port.link_speed = 0;
    port.stp_port_state = Some(StpPortState::Disabled);
    port
}

/// The last filtering call per port: Some(..) configured, None reset.
fn last_filtering(h: &Harness, port: u32) -> Option<bool> {
    h.bridge()
        .filtering
        .iter()
        .rev()
        .find(|(p, _)| *p == PortId(port))
        .map(|(_, f)| f.is_some())
}

/// Without STP the kernel reports Forwarding at carrier-up, in the same update that makes the
/// port AVB capable: the Talker must be advertised out it, not failed for a stale state.
#[test]
fn test_forwarding_and_avb_capable_in_one_update_advertises() {
    let mut h = harness(vec![mock_port(0), down_port(1)], MsrpConfig::default());
    drive_domains(&mut h, 0);
    h.drive_talker(0, stream(1, 224), JoinIn);
    assert!(!h.msrp_state(1).is_enabled());
    h.update_port(mock_port(1));
    assert!(h.msrp_state(1).is_enabled());
    assert!(h.declared_talker_advertise(id(1), 1).is_some());
    assert_eq!(h.declared_talker_failure_code(id(1), 1), None);
}

/// The reverse: leaving Forwarding and losing AVB capability at once withdraws everything.
#[test]
fn test_leaving_forwarding_and_avb_capability_in_one_update_withdraws() {
    let mut h = harness(vec![mock_port(0), mock_port(1)], MsrpConfig::default());
    drive_domains(&mut h, 0);
    drive_domains(&mut h, 1);
    h.drive_talker(0, stream(1, 224), JoinIn);
    h.drive_listener(1, id(1), JoinIn, Ready);
    assert!(h.msrp_state(1).reservations().contains_key(&id(1)));
    h.update_port(down_port(1));
    assert!(!h.msrp_state(1).is_enabled());
    assert!(h.msrp_state(1).reservations().is_empty());
    assert!(!h.is_declared(MsrpAttributeType::TalkerAdvertise, id(1), 1));
    assert!(!h.is_declared(MsrpAttributeType::TalkerFailed, id(1), 1));
    assert_eq!(h.cbs_on(1).last().map(|(_, idle)| *idle), Some(0));
}

/// Graceful shutdown resets filtering last: the Domain Leaves of the port removals that follow
/// must not put the ports back into AVB filtering.
#[test]
fn test_shutdown_leaves_filtering_reset() {
    let config = MsrpConfig {
        admission_filtering: true,
        ..MsrpConfig::default()
    };
    let mut h = harness((0..3).map(mock_port).collect(), config);
    drive_domains(&mut h, 1);
    drive_domains(&mut h, 2);
    assert_eq!(last_filtering(&h, 1), Some(true));
    let now = h.now;
    h.controller.shutdown(now);
    for port in 1..=2 {
        assert_eq!(last_filtering(&h, port), Some(false), "port {port}");
    }
}

#[test]
fn test_port_removal_leaves_filtering_reset() {
    let config = MsrpConfig {
        admission_filtering: true,
        ..MsrpConfig::default()
    };
    let mut h = harness((0..3).map(mock_port).collect(), config);
    drive_domains(&mut h, 2);
    h.controller.port_removed(h.now, PortId(2)).unwrap();
    assert_eq!(last_filtering(&h, 2), Some(false));
    assert!(h.msrp().port_state(PortId(2)).is_none());
}

/// Shutdown releases the reservation entries and clears the shapers once; the port removals
/// that follow program nothing more, and no deadline is left.
#[test]
fn test_shutdown_is_final() {
    let mut h = harness((0..3).map(mock_port).collect(), MsrpConfig::default());
    for port in 0..3 {
        drive_domains(&mut h, port);
    }
    let value = stream(1, 100);
    h.drive_talker(1, value, JoinIn);
    h.drive_listener(2, id(1), JoinIn, Ready);
    let mac = value
        .as_talker()
        .unwrap()
        .data_frame_parameters
        .destination_address;
    assert_eq!(h.bridge().fdb_members(mac), [PortId(2)].into());
    let ops = h.bridge().fdb_ops.len();
    let cbs = h.bridge().cbs.len();
    let now = h.now;
    h.controller.shutdown(now);
    let after: Vec<bool> = h.bridge().fdb_ops[ops..].iter().map(|op| op.0).collect();
    assert_eq!(after, [false], "one release, nothing re-installed");
    assert!(h.bridge().fdb_members(mac).is_empty());
    let shapers: Vec<i64> = h.bridge().cbs[cbs..].iter().map(|c| c.2).collect();
    assert!(!shapers.is_empty() && shapers.iter().all(|idle| *idle == 0));
    assert_eq!(h.controller.next_deadline(), None);
}

/// A failed queue configuration does not fail the port add: MSRP keeps a map-less port state,
/// MVRP still propagates the port's VLANs, and a later update configures it.
#[test]
fn test_egress_config_failure_at_add_is_retried() {
    let mut h = Harness::new(common::config_timers(None, None));
    h.controller
        .enable_mvrp(MvrpApplication::new(BTreeSet::new(), false))
        .unwrap();
    let config = MsrpConfig {
        configure_egress_queues: true,
        ..MsrpConfig::default()
    };
    h.controller
        .enable_msrp(MsrpApplication::new(config))
        .unwrap();
    h.bridge_mut().fail_egress_config.insert(1);
    let now = h.now;
    h.controller
        .port_added(now, mock_port_with(0, Some(1), &[1], &[]))
        .unwrap();
    h.controller
        .port_added(now, mock_port_with(1, Some(1), &[1, 5], &[]))
        .unwrap();
    h.controller
        .port_added(now, mock_port_with(2, Some(1), &[1], &[]))
        .unwrap();
    assert!(h.is_vlan_declared(5, 0) && h.is_vlan_declared(5, 2));
    assert!(h.msrp_state(1).sr_class_priority_map().is_empty());
    assert!(h.msrp_state(1).declared_domains().is_empty());
    h.bridge_mut().fail_egress_config.clear();
    h.controller
        .port_updated(now, mock_port_with(1, Some(1), &[1, 5, 6], &[]))
        .unwrap();
    assert!(h.is_vlan_declared(6, 0) && h.is_vlan_declared(6, 2));
    assert!(h.bridge().egress_configured.contains(&PortId(1)));
    assert!(
        h.msrp_state(1)
            .declared_domains()
            .contains_key(&SrClassId::A)
    );
}

/// A port that only registers Talkers never declares one, so it never uses a provisional
/// latency: its link-delay notifications re-plan nothing.
#[test]
fn test_link_delay_on_talker_only_port_does_not_replan() {
    let mut h = harness(vec![mock_port(0), mock_port(1)], MsrpConfig::default());
    drive_domains(&mut h, 0);
    drive_domains(&mut h, 1);
    h.bridge_mut().ptp_not_ready.insert(0);
    for i in 1..=10 {
        h.drive_talker(0, stream(i, 46), JoinIn);
        h.drive_listener(1, id(i), JoinIn, Ready);
    }
    assert_eq!(h.msrp_state(0).port_tc_max_latency(), None);
    let plans = common::recompute_count();
    for _ in 0..5 {
        h.controller
            .with_msrp(h.now, |msrp, cx| msrp.port_latency_changed(cx, PortId(0)))
            .unwrap();
    }
    assert_eq!(common::recompute_count(), plans);
    // a port that declared with a provisional latency re-plans once measured
    let mut h = harness(vec![mock_port(0), mock_port(1)], MsrpConfig::default());
    drive_domains(&mut h, 0);
    drive_domains(&mut h, 1);
    h.bridge_mut().ptp_not_ready.insert(1);
    h.drive_talker(0, stream(1, 46), JoinIn);
    assert_eq!(h.msrp_state(1).port_tc_max_latency(), None);
    h.bridge_mut().ptp_not_ready.clear();
    let plans = common::recompute_count();
    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.port_latency_changed(cx, PortId(1)))
        .unwrap();
    assert!(common::recompute_count() > plans);
    assert!(h.msrp_state(1).port_tc_max_latency().is_some());
}

fn withdraw_v1_declare_v2(h: &mut Harness, v1: MsrpValue, v2: MsrpValue) {
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MsrpAttributeType::TalkerAdvertise.into(),
            vec![
                VectorAttribute::new(LeaveAllEvent::NullLeaveAllEvent, v1, &[Lv]),
                VectorAttribute::new(LeaveAllEvent::NullLeaveAllEvent, v2, &[JoinIn]),
            ],
        )],
    );
    h.rx_pdu(&Msrp, 0, &pdu);
}

/// `MaxFrameSize` of each Talker declared out a port.
fn declared_frame_sizes(h: &Harness, port: u32, stream: MsrpStreamId) -> Vec<u16> {
    let participant = h.msrp_participant(port).unwrap();
    let filter = AttributeFilter::Index(stream.0);
    [
        MsrpAttributeType::TalkerAdvertise,
        MsrpAttributeType::TalkerFailed,
    ]
    .into_iter()
    .flat_map(|t| participant.attributes_matching(t.into(), &filter))
    .filter(|a| a.is_declared())
    .map(|a| a.value().as_talker().unwrap().tspec.max_frame_size)
    .collect()
}

/// A changed `FirstValue` in one PDU (Lv V1, `JoinIn` V2) replaces V1 out the egress.
#[test]
fn test_first_value_change_in_one_pdu_withdraws_old_value() {
    let mut h = harness(vec![mock_port(0), mock_port(1)], MsrpConfig::default());
    drive_domains(&mut h, 0);
    drive_domains(&mut h, 1);
    let (v1, v2) = (stream(1, 100), stream(1, 200));
    h.drive_talker(0, v1, JoinIn);
    assert_eq!(declared_frame_sizes(&h, 1, id(1)), [100]);
    h.advance_ms(2000);
    let before = h.msrp_tx().len();
    withdraw_v1_declare_v2(&mut h, v1, v2);
    // V1 is withdrawn (Leaving until its Lv is sent)
    h.advance_ms(3000);
    assert_eq!(declared_frame_sizes(&h, 1, id(1)), [200]);
    // a peer LeaveAll re-declares everything: V1 is never joined again
    h.msrp_leave_all(1, v2);
    h.advance_ms(3000);
    let mut joined = BTreeSet::new();
    for (port, _, pdu) in h.msrp_tx().into_iter().skip(before) {
        if port != PortId(1) {
            continue;
        }
        for message in pdu.messages.iter().filter(|m| m.attribute_type <= 2) {
            for vector in &message.attribute_list {
                let joins = vector.attribute_events().unwrap().into_iter().any(|e| {
                    matches!(
                        e,
                        mrp::AttributeEvent::JoinIn
                            | mrp::AttributeEvent::JoinMt
                            | mrp::AttributeEvent::New
                    )
                });
                if joins {
                    joined.insert(vector.first_value.as_talker().unwrap().tspec.max_frame_size);
                }
            }
        }
    }
    assert_eq!(joined, [200].into());
    assert_eq!(h.declared_talker_failure_code(id(1), 1), None);
    let _ = TsnFailureCode::Unknown;
}

/// Removing a Listener's port through the controller: the reservation and the Listener
/// toward the Talker are withdrawn, its shaper is idle and its filtering reset last.
#[test]
fn test_listener_port_removal_through_controller() {
    let config = MsrpConfig {
        admission_filtering: true,
        ..MsrpConfig::default()
    };
    let mut h = harness((0..3).map(mock_port).collect(), config);
    for port in 0..3 {
        drive_domains(&mut h, port);
    }
    let value = stream(1, 100);
    h.drive_talker(0, value, JoinIn);
    h.drive_listener(2, id(1), JoinIn, Ready);
    assert!(h.reserved_on(2));
    assert_eq!(h.declared_listener_subtype(id(1), 0), Some(Ready));
    h.controller.port_removed(h.now, PortId(2)).unwrap();
    assert!(h.msrp().port_state(PortId(2)).is_none());
    assert_eq!(h.cbs_on(2).last().map(|(_, idle)| *idle), Some(0));
    assert_eq!(last_filtering(&h, 2), Some(false));
    assert!(h.wait(|h| h.declared_listener_subtype(id(1), 0).is_none()));
    // the port re-added starts clean and reserves again
    h.controller.port_added(h.now, mock_port(2)).unwrap();
    drive_domains(&mut h, 2);
    h.drive_listener(2, id(1), JoinIn, Ready);
    assert!(h.msrp_state(2).reservations().contains_key(&id(1)));
}

/// Shutdown with admission filtering and a live reservation: filtering is reset last on
/// every port and no deadline is left.
#[test]
fn test_shutdown_resets_filtering_last_and_leaves_no_deadline() {
    let config = MsrpConfig {
        admission_filtering: true,
        ..MsrpConfig::default()
    };
    let mut h = harness((0..3).map(mock_port).collect(), config);
    for port in 0..3 {
        drive_domains(&mut h, port);
    }
    h.drive_talker(0, stream(1, 100), JoinIn);
    h.drive_listener(1, id(1), JoinIn, Ready);
    let now = h.now;
    h.controller.shutdown(now);
    for port in 0..3 {
        assert_eq!(last_filtering(&h, port), Some(false), "port {port}");
    }
    assert!(
        h.bridge()
            .fdb_members(Eui48::try_from(0x91E0_F000_0001).unwrap())
            .is_empty()
    );
    assert_eq!(h.cbs_on(1).last().map(|(_, idle)| *idle), Some(0));
    assert_eq!(h.controller.next_deadline(), None);
}

/// A peer `LeaveAll` of every type with 150 streams: the re-declarations fragment into
/// MTU-sized MRPDUs that together carry every Talker, Listener and Domain.
#[test]
fn test_leave_all_of_every_type_fragments_within_mtu() {
    let mut h = harness(vec![mock_port(0), mock_port(1)], MsrpConfig::default());
    drive_domains(&mut h, 0);
    drive_domains(&mut h, 1);
    // scattered StreamIDs and destinations so nothing coalesces
    let scattered = |i: u64| {
        let mut value = stream(i, 100);
        if let MsrpValue::TalkerAdvertise(t) = &mut value {
            t.stream_id = id(3 * i);
            t.data_frame_parameters.destination_address =
                Eui48::try_from(0x91E0_F000_0000 + 5 * i).unwrap();
        }
        value
    };
    for i in 1..=150 {
        h.drive_talker(0, scattered(i), JoinIn);
        h.drive_listener(1, id(3 * i), JoinIn, Ready);
    }
    h.advance_ms(3000);
    let before = h.bridge().tx_packets.len();
    // one PDU per peer, a LeaveAll for every attribute type
    let MsrpValue::TalkerAdvertise(talker) = scattered(1) else {
        unreachable!()
    };
    let firsts = [
        scattered(1),
        MsrpValue::TalkerFailed(talker, mrp::msrp::MsrpFailure::default()),
        MsrpValue::Listener(id(3)),
        domain(SrClassId::A, Pcp::Ca),
    ];
    let leave_all = Mrpdu::new(
        0,
        firsts
            .iter()
            .map(|first| {
                let vector = VectorAttribute::new(LeaveAllEvent::LeaveAll, *first, &[]);
                Message::new(first.msrp_attribute_type().into(), vec![vector])
            })
            .collect(),
    );
    h.rx_pdu(&Msrp, 0, &leave_all);
    h.rx_pdu(&Msrp, 1, &leave_all);
    h.advance_ms(3000);
    let mut talkers = BTreeSet::new();
    let mut listeners = BTreeSet::new();
    let mut domains = [0usize; 2];
    let mut frames = 0;
    for (port, payload) in &h.bridge().tx_packets[before..] {
        let Ok(pdu) = Mrpdu::from_bytes(payload, &Msrp) else {
            continue;
        };
        frames += 1;
        assert!(payload.len() <= 1500, "{}-octet MRPDU", payload.len());
        let index = usize::try_from(port.0).unwrap();
        for value in Harness::pdu_values(&pdu, &[MsrpAttributeType::Domain]) {
            let _ = value;
            domains[index] += 1;
        }
        if port.0 == 1 {
            // 81 fit in 750 Mb/s at 9.152 Mb/s each; the rest are declared Failed
            let types = [
                MsrpAttributeType::TalkerAdvertise,
                MsrpAttributeType::TalkerFailed,
            ];
            for value in Harness::pdu_values(&pdu, &types) {
                talkers.insert(value.stream_id().unwrap());
            }
        } else {
            for value in Harness::pdu_values(&pdu, &[MsrpAttributeType::Listener]) {
                listeners.insert(value.stream_id().unwrap());
            }
        }
    }
    let all: BTreeSet<MsrpStreamId> = (1..=150).map(|i| id(3 * i)).collect();
    assert!(frames > 2, "{frames} frames");
    assert_eq!(talkers, all);
    assert_eq!(listeners, all);
    assert!(domains.iter().all(|&n| n >= 2), "{domains:?}");
}
