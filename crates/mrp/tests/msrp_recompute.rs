// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: the MSRP per-stream recompute (reservations,
// propagation, STP gating, New marking, listener merge), plus planner tests of our own.

mod common;

use std::collections::BTreeSet;

use common::{
    Harness, MockBridge, advertise, advertise_with, is_new_marked, mock_port, ms, sid,
    talker_failed,
};
use mrp::AttributeEvent::{JoinIn, Lv, New};
use mrp::model::{PortId, StpPortState};
use mrp::msrp::{
    MsrpAttributeSubtype::{AskingFailed, Ignore, Ready, ReadyFailed},
    MsrpAttributeType::{Listener, TalkerAdvertise, TalkerFailed},
    MsrpConfig, MsrpDeclarationType, MsrpTspec, SrClassId, SrClassQueues, TalkerDeclaration,
    TsnFailureCode, merge_listener, program_credit_based_shapers,
};

fn class_a_reservation_queue(tx_queues: Option<u32>, queues: SrClassQueues) -> Option<u32> {
    let config = MsrpConfig {
        queues,
        ..MsrpConfig::default()
    };
    let mut h = Harness::recompute_msrp_with(&[0, 1], config, None, |b: &mut MockBridge| {
        b.tx_queues = tx_queues;
    });
    let s = 0x0001_0000_0000_0001;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.reserved_on(1)));
    h.cbs_on(1)
        .into_iter()
        .find(|(_, idle)| *idle > 0)
        .map(|(queue, _)| queue)
}

#[test]
fn test_sr_class_queues_follow_the_port_queue_count() {
    assert_eq!(
        class_a_reservation_queue(None, SrClassQueues::new()),
        Some(4),
        "an unreadable queue count must fall back to the four-queue layout"
    );
    assert_eq!(
        class_a_reservation_queue(Some(4), SrClassQueues::new()),
        Some(4),
        "class A takes queue 4 (QPri 3) on a four-queue switch"
    );
    assert_eq!(
        class_a_reservation_queue(Some(8), SrClassQueues::new()),
        Some(8),
        "class A takes queue 8 (QPri 7) on an eight-queue switch"
    );
    assert_eq!(
        class_a_reservation_queue(Some(8), [(SrClassId::A, 1), (SrClassId::B, 2)].into()),
        Some(1),
        "an explicit assignment (i210 layout) overrides the derived one"
    );
}

#[test]
fn test_recompute_programs_listener_reservation_no_reflection() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0001;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| !h.cbs_on(1).is_empty()),
        "expected a CBS reservation on the listener port (1)"
    );
    assert!(
        h.reserved_on(1),
        "listener port should get a positive idleslope"
    );
    assert!(
        h.cbs_on(0).is_empty(),
        "talker port must never receive a reservation (reflection)"
    );
    assert!(
        h.fdb_registered_on(1),
        "listener port should get a dynamic FDB reservation entry"
    );
}

#[test]
fn test_msrp_listener_subtype_change_via_new_is_applied() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0001;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, ReadyFailed);
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 0) == Some(ReadyFailed)),
        "toward-talker declaration should start at readyFailed"
    );
    h.drive_listener(1, sid(s), New, Ready);
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 0) == Some(Ready)),
        "a New re-declaration with a changed subtype must update the propagated declaration"
    );
}

#[test]
fn test_recompute_idempotent_reapply() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0002;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| !h.cbs_on(1).is_empty()));
    let cbs_before = h.bridge().cbs.len();
    let fdb_before = h.bridge().fdb_register.len();
    for _ in 0..3 {
        h.recompute_stream(sid(s));
    }
    h.advance_ms(200);
    assert_eq!(
        h.bridge().cbs.len(),
        cbs_before,
        "idempotent recompute must not re-program CBS"
    );
    assert_eq!(
        h.bridge().fdb_register.len(),
        fdb_before,
        "idempotent recompute must not re-program FDB"
    );
}

#[test]
fn test_recompute_duplicate_talker_single_bound_talker() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let s = 0x0001_0000_0000_0003;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_talker(1, advertise(s), JoinIn);
    h.drive_listener(2, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| !h.cbs_on(2).is_empty()),
        "expected a reservation on the listener port (2)"
    );
    assert!(
        h.cbs_on(0).is_empty() && h.cbs_on(1).is_empty(),
        "neither talker port may receive a reservation"
    );
}

#[test]
fn test_recompute_ignore_subtype_listener_gets_no_reservation() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0010;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ignore);
    h.advance_ms(300);
    assert!(
        h.cbs_on(1).is_empty(),
        "an ignore-subtype listener must not get a reservation"
    );
}

#[test]
fn test_ignore_subtype_values_in_a_listener_vector_are_not_registered() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0030;
    // as a peer packs it: two declarations around an unused StreamID, whose event is zero
    let vector = mrp::VectorAttribute::with_subtypes(
        mrp::LeaveAllEvent::NullLeaveAllEvent,
        mrp::msrp::MsrpValue::Listener(sid(s)),
        &[
            (JoinIn, Ready.into()),
            (New, Ignore.into()),
            (JoinIn, Ready.into()),
        ],
    );
    let message = mrp::Message::new(Listener.into(), vec![vector]);
    h.rx_pdu(&mrp::msrp::Msrp, 1, &mrp::Mrpdu::new(0, vec![message]));
    let listeners: Vec<u64> = h
        .msrp_participant(1)
        .unwrap()
        .attributes_matching(Listener.into(), &mrp::model::AttributeFilter::Any)
        .filter_map(|a| a.value().stream_id())
        .map(|id| id.0)
        .collect();
    assert_eq!(listeners, [s, s + 2]);
}

#[test]
fn test_recompute_port_readd_reprograms_reservation() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0011;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| !h.cbs_on(1).is_empty()));
    let before = h.cbs_on(1).len();
    h.msrp_context_removed(&[1]);
    h.msrp_context_added(&[1]);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.cbs_on(1).len() > before),
        "reservation must be reprogrammed after a port is removed and re-added"
    );
}

#[test]
fn test_recompute_withdraws_talker_declaration_when_port_becomes_registrar() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0012;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "talker should be declared toward port 1"
    );
    h.drive_talker(1, advertise(s), JoinIn);
    assert!(
        h.wait(|h| !h.is_declared(TalkerAdvertise, sid(s), 1)),
        "talker declaration on port 1 must be withdrawn once port 1 registers it"
    );
}

#[test]
fn test_recompute_per_port_reservation_mixed_listener_states() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let s = 0x0001_0000_0000_0020;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.drive_listener(2, sid(s), JoinIn, AskingFailed);
    assert!(
        h.wait(|h| h.reserved_on(1)),
        "ready listener port (1) should reserve idleslope"
    );
    h.advance_ms(200);
    assert!(
        !h.reserved_on(2),
        "asking-failed listener port (2) must not reserve idleslope"
    );
}

#[test]
fn test_listener_subtype_change_is_observed() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0031;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, AskingFailed);
    h.advance_ms(200);
    assert!(
        !h.reserved_on(1),
        "an asking-failed listener must not reserve idleslope"
    );
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.reserved_on(1)),
        "a listener subtype change AskingFailed->Ready must be observed and reserve idleslope"
    );
}

/// The port's reservations are gone and every SR class shaper was last set to idle slope 0.
fn assert_torn_down(h: &Harness, port: u32) {
    assert!(h.msrp_state(port).reservations().is_empty());
    let mut last = std::collections::BTreeMap::new();
    for (queue, idle) in h.cbs_on(port) {
        last.insert(queue, idle);
    }
    assert!(!last.is_empty(), "no shaper was programmed on port {port}");
    assert!(
        last.values().all(|idle| *idle == 0),
        "shaper left on port {port}: {last:?}"
    );
}

#[test]
fn test_recompute_talker_failed_no_reservation_and_propagates() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0030;
    h.drive_talker(
        0,
        talker_failed(s, TsnFailureCode::InsufficientBandwidth),
        JoinIn,
    );
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(s), 1)),
        "talkerFailed should propagate to the other port"
    );
    h.advance_ms(200);
    assert!(
        !h.reserved_on(1),
        "a failed talker must not reserve idleslope"
    );
}

#[test]
fn test_recompute_listener_withdrawal_tears_down_reservation() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0031;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    let before = h.bridge().fdb_deregister.len();
    h.drive_listener(1, sid(s), Lv, Ready);
    assert!(
        h.wait(|h| h.bridge().fdb_deregister.len() > before),
        "withdrawing the listener should deregister its FDB reservation"
    );
    assert_torn_down(&h, 1);
}

#[test]
fn test_recompute_blocked_port_withdraws_and_restores() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0033;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    assert!(h.reserved_on(1), "listener port reserves while Forwarding");

    let before = h.bridge().fdb_deregister.len();
    h.set_msrp_stp_states(&[0, 1], &[(1, StpPortState::Blocking)]);
    assert!(
        h.wait(|h| h.bridge().fdb_deregister.len() > before),
        "a blocked port must withdraw its reservation (35.1.3.1)"
    );
    assert_torn_down(&h, 1);
    assert!(
        h.wait(|h| !h.is_declared(TalkerAdvertise, sid(s), 1)),
        "a blocked port must not propagate the talker declaration"
    );

    let before = h.bridge().fdb_register.len();
    h.set_msrp_stp_states(&[0, 1], &[]);
    assert!(
        h.wait(|h| h.bridge().fdb_register.len() > before),
        "restoring Forwarding should reprogram the reservation"
    );
}

#[test]
fn test_talker_port_non_forwarding_withdraws_propagated_declaration() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0099;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "precondition: talker is propagated to the listener-facing port"
    );
    h.set_msrp_stp(0, StpPortState::Disabled);
    assert!(
        h.wait(|h| !h.is_declared(TalkerAdvertise, sid(s), 1)),
        "a talker whose ingress port left the set must withdraw the propagated declaration"
    );
}

#[test]
fn test_recompute_blocked_listener_gets_no_reservation() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0034;
    h.set_msrp_stp_states(&[0, 1], &[(1, StpPortState::Blocking)]);
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.advance_ms(200);
    assert!(
        !h.reserved_on(1),
        "a blocked listener port must not be programmed"
    );
    assert!(
        !h.fdb_registered_on(1),
        "a blocked listener port must not get an FDB reservation"
    );
}

#[test]
fn test_recompute_received_new_marks_propagated_talker_new() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0046;
    let failed = talker_failed(s, TsnFailureCode::InsufficientBandwidth);
    h.drive_talker(0, failed, JoinIn);
    assert!(h.wait(|h| h.is_declared(TalkerFailed, sid(s), 1)));
    let before = h.declared_applicant_state(TalkerFailed, sid(s), 1);
    assert!(before.is_some());
    assert!(
        !is_new_marked(before),
        "a JoinIn-registered talker propagates as a plain Join"
    );
    h.drive_talker(0, failed, New);
    assert!(
        h.wait(|h| is_new_marked(h.declared_applicant_state(TalkerFailed, sid(s), 1))),
        "a Talker received New must be propagated as New (10.3 a)"
    );
}

#[test]
fn test_recompute_received_new_marks_merged_listener_new() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0047;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.is_declared(Listener, sid(s), 0)));
    let before = h.declared_applicant_state(Listener, sid(s), 0);
    assert!(before.is_some());
    assert!(
        !is_new_marked(before),
        "a JoinIn-registered listener propagates as a plain Join"
    );
    h.drive_listener(1, sid(s), New, Ready);
    assert!(
        h.wait(|h| is_new_marked(h.declared_applicant_state(Listener, sid(s), 0))),
        "a Listener received New must be propagated as New (10.3 a)"
    );
}

#[test]
fn test_recompute_topology_change_marks_propagated_talker_new() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0048;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)));
    let before = h.declared_applicant_state(TalkerAdvertise, sid(s), 1);
    assert!(before.is_some());
    assert!(
        !is_new_marked(before),
        "no New on the propagated talker before a topology change"
    );
    h.set_msrp_stp_states(&[0, 1], &[(0, StpPortState::Blocking)]);
    h.set_msrp_stp_states(&[0, 1], &[]);
    assert!(
        h.wait(|h| is_new_marked(h.declared_applicant_state(TalkerAdvertise, sid(s), 1))),
        "a Talker re-propagated after a topology change on its source must be New (10.3 a)"
    );
}

#[test]
fn test_recompute_reservation_failure_on_one_port_still_programs_others() {
    let mut h = Harness::recompute_msrp_with(&[0, 1, 2], MsrpConfig::default(), None, |b| {
        b.fail_cbs.insert(1);
    });
    let s = 0x0001_0000_0000_00C0;
    h.drive_talker(0, advertise(s), JoinIn);
    for port in [1, 2] {
        h.drive_listener(port, sid(s), JoinIn, Ready);
    }
    assert!(
        h.wait(|h| h.fdb_registered_on(2)),
        "a failure on port 1 must not prevent port 2's reservation"
    );
    assert!(
        !h.fdb_registered_on(1),
        "the failed port must not be recorded as reserved"
    );
}

#[test]
fn test_recompute_blocked_port_blocks_talker_propagation() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let s = 0x0001_0000_0000_0035;
    h.set_msrp_stp_states(&[0, 1, 2], &[(2, StpPortState::Blocking)]);
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "advertise should reach the Forwarding egress (1)"
    );
    assert!(
        !h.is_declared(TalkerAdvertise, sid(s), 2),
        "advertise must not be forwarded out the blocked egress (2)"
    );
}

#[test]
fn test_talker_propagation_follows_forwarding_edge_not_intermediate_stp_states() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00E1;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "the talker must propagate to the egress port while forwarding"
    );
    h.set_msrp_stp(0, StpPortState::Blocking);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_none()),
        "leaving Forwarding must withdraw the propagated talker"
    );
    h.set_msrp_stp(0, StpPortState::Learning);
    h.advance_ms(150);
    assert!(
        h.declared_talker_advertise(sid(s), 1).is_none(),
        "a non-Forwarding intermediate step must not restore the talker"
    );
    h.set_msrp_stp(0, StpPortState::Forwarding);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "returning to Forwarding must restore the propagated talker"
    );
}

#[test]
fn test_in_place_value_update_is_retransmitted_from_quiet_active() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00C0;
    let spec = |latency| common::TalkerSpec {
        accumulated_latency: latency,
        ..common::TalkerSpec::default()
    };
    h.drive_talker(0, advertise_with(s, spec(1000)), JoinIn);
    assert!(
        h.wait(|h| h.transmitted_advertise_latencies(1, sid(s)).len() >= 2),
        "the initial advertise must be transmitted into QA"
    );
    let initial = *h.transmitted_advertise_latencies(1, sid(s)).last().unwrap();
    h.drive_talker(0, advertise_with(s, spec(500)), JoinIn);
    let expected = initial - 500;
    assert!(
        h.wait(|h| h
            .transmitted_advertise_latencies(1, sid(s))
            .contains(&expected)),
        "the updated payload must be retransmitted from a QA applicant"
    );
}

#[test]
fn test_recompute_learning_state_also_gates() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0036;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    let before = h.bridge().fdb_deregister.len();
    h.set_msrp_stp_states(&[0, 1], &[(1, StpPortState::Learning)]);
    assert!(
        h.wait(|h| h.bridge().fdb_deregister.len() > before),
        "a Learning (non-Forwarding) port must also withdraw its reservation"
    );
    assert_torn_down(&h, 1);
}

#[test]
fn test_recompute_one_of_two_listeners_blocked() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let s = 0x0001_0000_0000_0037;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.drive_listener(2, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    assert!(h.wait(|h| h.fdb_registered_on(2)));
    let before = h.bridge().fdb_deregister.len();
    h.set_msrp_stp_states(&[0, 1, 2], &[(1, StpPortState::Blocking)]);
    assert!(
        h.wait(|h| h.bridge().fdb_deregister.len() > before),
        "the blocked listener (1) must be withdrawn"
    );
    assert!(
        h.fdb_deregistered_on(1),
        "blocked listener (1) deregistered"
    );
    assert!(
        !h.fdb_deregistered_on(2),
        "the Forwarding listener (2) must keep its reservation"
    );
    assert_torn_down(&h, 1);
    assert!(h.msrp_state(2).reservations().contains_key(&sid(s)));
}

#[test]
fn test_recompute_blocked_talker_source_no_propagation() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0038;
    h.set_msrp_stp_states(&[0, 1], &[(0, StpPortState::Blocking)]);
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.advance_ms(200);
    assert!(
        !h.is_declared(TalkerAdvertise, sid(s), 1),
        "a talker on a blocked source port must not be forwarded out a Forwarding port"
    );
    assert!(
        !h.reserved_on(1),
        "no reservation may be programmed from a blocked talker source"
    );
    assert!(
        !h.fdb_registered_on(1),
        "no FDB reservation may be programmed from a blocked talker source"
    );
}

#[test]
fn test_recompute_talker_source_blocked_after_propagation() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0039;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    assert!(
        h.is_declared(TalkerAdvertise, sid(s), 1),
        "talker propagates to the Forwarding egress while its source is Forwarding"
    );
    let before = h.bridge().fdb_deregister.len();
    h.set_msrp_stp_states(&[0, 1], &[(0, StpPortState::Blocking)]);
    assert!(
        h.wait(|h| h.bridge().fdb_deregister.len() > before),
        "blocking the talker source must withdraw the egress reservation"
    );
    assert!(
        h.wait(|h| !h.is_declared(TalkerAdvertise, sid(s), 1)),
        "blocking the talker source must withdraw the propagated declaration"
    );
    let before = h.bridge().fdb_register.len();
    h.set_msrp_stp_states(&[0, 1], &[]);
    assert!(
        h.wait(|h| h.bridge().fdb_register.len() > before),
        "restoring the talker source to Forwarding should reprogram the reservation"
    );
}

#[test]
fn test_recompute_proxies_listener_leave_on_talker_leave() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0F01;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.is_declared(Listener, sid(s), 0)),
        "the bridge declares a Listener toward the talker"
    );
    h.drive_talker(0, advertise(s), Lv);
    assert!(
        h.wait(|h| !h.is_declared(Listener, sid(s), 0)),
        "the bridge must withdraw the Listener toward the departed talker"
    );
}

#[test]
fn test_recompute_no_reservation_back_toward_point_to_point_talker() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_003C;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(0, sid(s), JoinIn, Ready);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.fdb_registered_on(1)),
        "the genuine downstream listener (port 1) must reserve"
    );
    h.advance_ms(200);
    assert!(
        !h.reserved_on(0),
        "no reservation may be programmed back out the point-to-point talker port"
    );
    assert!(
        !h.fdb_registered_on(0),
        "no FDB reservation may be programmed on the point-to-point talker port"
    );
}

#[test]
fn test_recompute_talker_port_removal_withdraws_reservation() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0033;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    let before = h.bridge().fdb_deregister.len();
    h.msrp_context_removed(&[0]);
    assert!(
        h.wait_for(ms(1500), |h| h.bridge().fdb_deregister.len() > before),
        "removing the talker port should withdraw the listener reservation"
    );
    assert_torn_down(&h, 1);
}

#[test]
fn test_recompute_three_listener_states() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2, 3]);
    let s = 0x0001_0000_0000_0040;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.drive_listener(2, sid(s), JoinIn, ReadyFailed);
    h.drive_listener(3, sid(s), JoinIn, AskingFailed);
    assert!(h.wait(|h| h.reserved_on(2)));
    h.advance_ms(250);
    assert!(h.reserved_on(1), "ready reserves");
    assert!(h.reserved_on(2), "readyFailed reserves");
    assert!(!h.reserved_on(3), "askingFailed does not reserve");
}

#[test]
fn test_recompute_merges_mixed_listeners_toward_talker() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let s = 0x0001_0000_0000_0041;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.drive_listener(2, sid(s), JoinIn, AskingFailed);
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 0) == Some(ReadyFailed)),
        "Ready + AskingFailed must propagate toward the talker as ReadyFailed"
    );
}

#[test]
fn test_recompute_merges_all_ready_listeners_as_ready() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let s = 0x0001_0000_0000_0042;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.drive_listener(2, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 0) == Some(Ready)),
        "two Ready listeners must propagate toward the talker as Ready"
    );
}

#[test]
fn test_recompute_multiple_streams_share_listener_port() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let (a, b) = (0x0001_0000_0000_0041, 0x0001_0000_0000_0042);
    let mac_a = mrp::Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x41]);
    let mac_b = mrp::Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x42]);
    let spec = |dest| common::TalkerSpec {
        dest,
        ..common::TalkerSpec::default()
    };
    h.drive_talker(0, advertise_with(a, spec(mac_a)), JoinIn);
    h.drive_talker(1, advertise_with(b, spec(mac_b)), JoinIn);
    h.drive_listener(2, sid(a), JoinIn, Ready);
    h.drive_listener(2, sid(b), JoinIn, Ready);
    assert!(
        h.wait(|h| {
            h.bridge()
                .fdb_register
                .iter()
                .filter(|(_, _, ports)| ports.contains(&PortId(2)))
                .map(|(mac, _, _)| *mac)
                .collect::<BTreeSet<_>>()
                .len()
                == 2
        }),
        "both streams reserve FDB on the shared listener port (2)"
    );
    assert!(
        !h.fdb_registered_on(0) && !h.fdb_registered_on(1),
        "no reservation on either talker port"
    );
}

#[test]
fn test_recompute_talker_advertise_failed_transitions() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0043;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    let before = h.bridge().fdb_deregister.len();

    h.drive_talker(
        0,
        talker_failed(s, TsnFailureCode::InsufficientBandwidth),
        JoinIn,
    );
    assert!(
        h.wait(|h| h.bridge().fdb_deregister.len() > before),
        "advertise -> failed must withdraw the listener reservation"
    );
    assert!(
        h.is_declared(TalkerFailed, sid(s), 1),
        "failed talker should be propagated"
    );
    assert!(
        h.wait(|h| !h.is_declared(TalkerAdvertise, sid(s), 1)),
        "talkerAdvertise must clear after advertise -> failed"
    );

    let registered_on_1 = |h: &Harness| {
        h.bridge()
            .fdb_register
            .iter()
            .filter(|(_, _, ports)| ports.contains(&PortId(1)))
            .count()
    };
    let before = registered_on_1(&h);
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| registered_on_1(h) > before),
        "failed -> advertise must re-establish the reservation"
    );
    assert!(
        h.wait(|h| !h.is_declared(TalkerFailed, sid(s), 1)),
        "talkerFailed must clear after failed -> advertise"
    );
    assert!(
        h.is_declared(TalkerAdvertise, sid(s), 1),
        "talkerAdvertise must be declared after re-advertise"
    );
}

// Our own: the planner is a pure function of registrations and port state.

#[test]
fn test_plan_is_pure_and_describes_the_stream() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let s = 0x0001_0000_0000_0500;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.drive_listener(2, sid(s), JoinIn, AskingFailed);
    h.settle();
    let ops = (
        h.bridge().cbs.len(),
        h.bridge().fdb_ops.len(),
        h.bridge().tx_packets.len(),
    );
    let app = h.controller.msrp().unwrap();
    let plan = || {
        app.logic
            .plan(&app.participants, h.controller.ports(), true, sid(s))
    };
    let first = plan();
    assert_eq!(first, plan(), "planning twice must give the same plan");
    assert_eq!(
        ops,
        (
            h.bridge().cbs.len(),
            h.bridge().fdb_ops.len(),
            h.bridge().tx_packets.len()
        ),
        "planning must touch neither the bridge nor the wire"
    );
    let bound = first.bound_talker.unwrap();
    assert_eq!(bound.port, PortId(0));
    assert_eq!(bound.value, advertise(s));
    assert_eq!(
        first.talker_declarations,
        vec![
            TalkerDeclaration {
                port: PortId(1),
                failure: None
            },
            TalkerDeclaration {
                port: PortId(2),
                failure: None
            },
        ]
    );
    assert_eq!(
        first.listener_ports,
        vec![(PortId(1), MsrpDeclarationType::ListenerReady)]
    );
    assert_eq!(
        first.merged_listener,
        Some(MsrpDeclarationType::ListenerReadyFailed)
    );
    assert_eq!(
        first.listener_source_ports,
        [PortId(1), PortId(2)].into_iter().collect()
    );
    assert!(first.displaced_streams.is_empty());
    // a stream nobody talks has nothing to plan
    let empty = app
        .logic
        .plan(&app.participants, h.controller.ports(), true, sid(s + 1));
    assert!(empty.bound_talker.is_none() && empty.talker_declarations.is_empty());
}

#[test]
fn test_merge_listener_follows_table_35_12() {
    use MsrpDeclarationType::{
        ListenerAskingFailed as Af, ListenerReady as R, ListenerReadyFailed as Rf,
    };
    let cases = [
        (R, None, R),
        (R, Some(R), R),
        (R, Some(Rf), Rf),
        (R, Some(Af), Rf),
        (Rf, None, Rf),
        (Rf, Some(R), Rf),
        (Rf, Some(Af), Rf),
        (Af, None, Af),
        (Af, Some(Af), Af),
        (Af, Some(R), Rf),
        (Af, Some(Rf), Rf),
    ];
    for (declaration, merged, expected) in cases {
        assert_eq!(
            merge_listener(declaration, merged),
            expected,
            "{declaration:?} + {merged:?}"
        );
    }
}

#[test]
fn test_shaper_failure_on_one_port_is_retried_and_spares_the_others() {
    let mut h = Harness::recompute_msrp_with(&[0, 1, 2], MsrpConfig::default(), None, |b| {
        b.fail_cbs.insert(1);
    });
    let s = 0x0001_0000_0000_0600;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    h.drive_listener(2, sid(s), JoinIn, Ready);
    h.settle();
    assert!(h.reserved_on(2) && h.fdb_registered_on(2));
    assert!(!h.fdb_registered_on(1));
    let reservation = |h: &Harness, port| h.msrp_state(port).reservations().contains_key(&sid(s));
    assert!(!reservation(&h, 1), "the failed port stays unrecorded");
    assert!(reservation(&h, 2));
    // the withdraw sweep still runs past a failing port: block port 2
    h.set_msrp_stp(2, StpPortState::Blocking);
    assert!(
        !reservation(&h, 2),
        "the withdraw sweep must run despite port 1 failing"
    );
    // the platform recovers: the next recompute retries port 1
    h.bridge_mut().fail_cbs.clear();
    h.recompute_stream(sid(s));
    assert!(reservation(&h, 1) && h.reserved_on(1) && h.fdb_registered_on(1));
}

// programming the shaper on a port whose link speed reads 0 fails instead of programming
// meaningless credits
#[test]
fn test_adjust_credit_based_shaper_with_zero_link_speed_throws() {
    let mut port = mock_port(0);
    port.link_speed = 0;
    let mut bridge = MockBridge::default();
    let queues = MsrpConfig::default().sr_class_queues(None);
    let streams = [(
        SrClassId::A,
        vec![MsrpTspec {
            max_frame_size: 224,
            max_interval_frames: 1,
        }],
    )]
    .into();
    let result = program_credit_based_shapers(&mut bridge, &port, &queues, &streams);
    assert!(
        matches!(&result, Err(mrp::model::MrpError::Bridge(e))
            if e.downcast_ref() == Some(&mrp::msrp::cbs::ShaperError::InvalidLinkSpeed)),
        "a zero link speed must fail the shaper update: {result:?}"
    );
    assert!(bridge.cbs_slopes.is_empty());
}

/// The full path at 0 kb/s: a Ready Listener reserves nothing and nothing is programmed until
/// the link speed is known; then the stream reserves and the shaper is programmed.
#[test]
fn test_zero_link_speed_port_reserves_once_speed_is_known() {
    for force_avb_capable in [false, true] {
        let mut zero = mock_port(1);
        zero.link_speed = 0;
        let config = MsrpConfig {
            force_avb_capable,
            ..MsrpConfig::default()
        };
        let mut h = Harness::msrp_with(
            vec![mock_port(0), zero],
            config,
            true,
            common::config_timers(None, None),
            |_| {},
        );
        let s = 0x0001_0000_0000_00E0;
        h.drive_talker(0, advertise(s), JoinIn);
        h.drive_listener(1, sid(s), JoinIn, Ready);
        h.advance_ms(200);
        assert!(h.cbs_on(1).is_empty(), "forced {force_avb_capable}");
        if !force_avb_capable {
            assert!(h.msrp_state(1).reservations().is_empty());
            assert_eq!(
                h.declared_talker_failure_code(sid(s), 1),
                Some(TsnFailureCode::EgressPortIsNotAvbCapable)
            );
        }
        h.update_port(mock_port(1));
        assert!(h.msrp_state(1).reservations().contains_key(&sid(s)));
        assert!(h.reserved_on(1), "forced {force_avb_capable}");
        assert!(h.declared_talker_advertise(sid(s), 1).is_some());
    }
}

/// A link renegotiated to a lower speed reprograms the shaper's credits and re-runs admission.
#[test]
fn test_link_speed_change_reprograms_shaper_and_readmits() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    // 267 Mb/s each: both fit at 1 Gb/s, neither at 100 Mb/s
    let big = |stream, tail| {
        advertise_with(
            stream,
            common::TalkerSpec {
                dest: mrp::Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, tail]),
                tspec: MsrpTspec {
                    max_frame_size: 1000,
                    max_interval_frames: 4,
                },
                ..common::TalkerSpec::default()
            },
        )
    };
    let small = 0x0001_0000_0000_00E1;
    let large = 0x0001_0000_0000_00E2;
    h.drive_talker(0, advertise(small), JoinIn);
    h.drive_listener(1, sid(small), JoinIn, Ready);
    h.drive_talker(0, big(large, 2), JoinIn);
    h.drive_listener(1, sid(large), JoinIn, Ready);
    assert_eq!(h.msrp_state(1).reservations().len(), 2);
    // faster: both still fit, so the credits change and the per-hop latency is re-sampled
    h.bridge_mut().latency.insert(1, 400);
    assert_eq!(h.msrp_state(1).port_tc_max_latency(), Some(0));
    let mut fast = mock_port(1);
    fast.link_speed = 2_500_000;
    h.update_port(fast);
    let (_, _, slopes) = h.bridge().cbs_slopes.last().copied().unwrap();
    assert_eq!(slopes.send_slope, slopes.idle_slope - 2_500_000);
    assert_eq!(h.msrp_state(1).reservations().len(), 2);
    assert_eq!(h.msrp_state(1).port_tc_max_latency(), Some(400));
    let mut slow = mock_port(1);
    slow.link_speed = 100_000;
    h.update_port(slow);
    let (_, _, slopes) = h.bridge().cbs_slopes.last().copied().unwrap();
    assert_eq!(slopes.send_slope, slopes.idle_slope - 100_000);
    assert_eq!(
        h.declared_talker_failure_code(sid(large), 1),
        Some(TsnFailureCode::InsufficientBandwidth)
    );
    assert!(h.msrp_state(1).reservations().contains_key(&sid(small)));
    assert!(!h.msrp_state(1).reservations().contains_key(&sid(large)));
}

/// An unknown speed (0 kb/s, a link going down) is not a renegotiated speed: nothing is
/// reprogrammed for it, and the port's streams fail as on any port that is not AVB capable.
#[test]
fn test_unknown_link_speed_is_not_a_speed_change() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00E3;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.reserved_on(1));
    let errors = common::log_count(mrp::log::Level::Error);
    let mut down = mock_port(1);
    down.link_speed = 0;
    h.update_port(down);
    assert_eq!(common::log_count(mrp::log::Level::Error), errors);
    assert_eq!(
        h.declared_talker_failure_code(sid(s), 1),
        Some(TsnFailureCode::EgressPortIsNotAvbCapable)
    );
    assert!(h.msrp_state(1).reservations().is_empty());
}
