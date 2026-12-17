// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: admission control (bandwidth, preemption,
// destination address, MTU, SR class priority) and the global Talker registration limit.

mod common;

use common::{Harness, TalkerSpec, advertise, advertise_with, sid};
use mrp::AttributeEvent::{JoinIn, Lv};
use mrp::Eui48;
use mrp::Pcp;
use mrp::model::{ApplicantState, StpPortState};
use mrp::msrp::{
    MsrpAttributeSubtype::Ready,
    MsrpAttributeType::{TalkerAdvertise, TalkerFailed},
    MsrpConfig, MsrpTspec, MsrpValue, TsnFailureCode,
};

fn dest(tail: u8) -> Eui48 {
    Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, tail])
}

fn tspec(max_frame_size: u16, max_interval_frames: u16) -> MsrpTspec {
    MsrpTspec {
        max_frame_size,
        max_interval_frames,
    }
}

/// A class A Talker Advertise (Emergency rank, latency 1000).
fn class_a(stream: u64, tail: u8, frames: u16) -> MsrpValue {
    advertise_with(
        stream,
        TalkerSpec {
            dest: dest(tail),
            tspec: tspec(1000, frames),
            ..TalkerSpec::default()
        },
    )
}

/// Swift `_classATalker`: latency 0, explicit rank.
fn class_a_ranked(stream: u64, tail: u8, frames: u16, rank: bool) -> MsrpValue {
    advertise_with(
        stream,
        TalkerSpec {
            dest: dest(tail),
            tspec: tspec(1000, frames),
            rank,
            accumulated_latency: 0,
            ..TalkerSpec::default()
        },
    )
}

/// Swift `_reserve`: the Talker on port 0, a Ready Listener on port 1.
fn reserve(h: &mut Harness, value: MsrpValue) {
    let stream = value.stream_id().unwrap();
    h.drive_talker(0, value, JoinIn);
    h.drive_listener(1, stream, JoinIn, Ready);
}

#[test]
fn test_talker_registration_limit_is_global_across_ports() {
    let config = MsrpConfig {
        max_talker_attributes: 2,
        ..MsrpConfig::default()
    };
    let mut h = Harness::recompute_msrp_with(&[0, 1, 2], config, None, |_| {});
    let (a, b, c) = (
        0x0001_0000_0000_0001,
        0x0001_0000_0000_0002,
        0x0001_0000_0000_0003,
    );
    h.drive_talker(0, advertise(a), JoinIn);
    h.drive_talker(1, advertise(b), JoinIn);
    assert!(
        h.wait(|h| h.is_talker_registered(sid(a), 0) && h.is_talker_registered(sid(b), 1)),
        "the first two Talker streams should register"
    );
    h.drive_talker(2, advertise(c), JoinIn);
    assert!(
        !h.wait_for(common::ms(500), |h| h.is_talker_registered(sid(c), 2)),
        "a Talker stream over the global limit must not be registered"
    );
    h.drive_talker(0, advertise(a), Lv);
    assert!(
        h.wait(|h| !h.is_talker_registered(sid(a), 0)),
        "the withdrawn stream should deregister"
    );
    h.drive_talker(2, advertise(c), JoinIn);
    assert!(
        h.wait(|h| h.is_talker_registered(sid(c), 2)),
        "a slot freed by the leave should admit the previously-ignored stream"
    );
}

#[test]
fn test_admission_loss_to_same_rank_is_insufficient_bandwidth_not_preemption() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let big = tspec(1000, 7);
    let drive = |h: &mut Harness, id: u64, tail: u8, rank: bool, tspec: MsrpTspec| {
        let value = advertise_with(
            id,
            TalkerSpec {
                dest: dest(tail),
                rank,
                tspec,
                ..TalkerSpec::default()
            },
        );
        reserve(h, value);
    };
    let (n1, n2) = (0x0001_0000_0000_00A1, 0x0001_0000_0000_00A2);
    drive(&mut h, 0x0001_0000_0000_00E0, 0xE0, false, tspec(64, 1));
    drive(&mut h, n1, 0xA1, true, big);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(n1), 1).is_some()),
        "the first big Non-emergency stream must be admitted"
    );
    drive(&mut h, n2, 0xA2, true, big);
    assert!(
        h.wait_for(common::ms(1000), |h| h
            .declared_talker_failure_code(sid(n2), 1)
            .is_some()),
        "the younger big stream must be Talker Failed (bandwidth exhausted)"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(n2), 1),
        Some(TsnFailureCode::InsufficientBandwidth),
        "a same-Rank age-tiebreak loser is insufficientBandwidth (1), not preempted-by-Rank (6)"
    );
}

#[test]
fn test_recompute_bandwidth_exceeded_demotes_to_failed() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0032;
    h.drive_talker(
        0,
        advertise_with(
            s,
            TalkerSpec {
                dest: dest(2),
                tspec: tspec(1000, 1000),
                ..TalkerSpec::default()
            },
        ),
        JoinIn,
    );
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(s), 1)),
        "an unbridgeable talker must be declared talkerFailed on the egress"
    );
    assert!(
        !h.is_declared(TalkerAdvertise, sid(s), 1),
        "should not also be advertised"
    );
}

#[test]
fn test_recompute_advertised_stream_demoted_when_reservations_fill_egress() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2, 3]);
    let (a, b, c) = (
        0x0001_0000_0000_0071,
        0x0001_0000_0000_0072,
        0x0001_0000_0000_0073,
    );
    // ~35% of the 75% class A limit each: two fit, three do not
    for (stream, ingress, tail) in [(a, 0, 1), (b, 1, 2), (c, 2, 3)] {
        h.drive_talker(ingress, class_a(stream, tail, 4), JoinIn);
    }
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(c), 3)),
        "C advertises on the egress while the port has room"
    );
    for stream in [a, b] {
        h.drive_listener(3, sid(stream), JoinIn, Ready);
        assert!(
            h.wait(|h| h.is_declared(TalkerAdvertise, sid(stream), 3)),
            "{stream:#x} reserves on the egress"
        );
    }
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(c), 3)
            == Some(TsnFailureCode::InsufficientBandwidth)),
        "C re-declares Talker Failed (insufficientBandwidth) once over budget"
    );
    let state = h.declared_applicant_state(TalkerAdvertise, sid(c), 3);
    assert!(
        matches!(state, None | Some(ApplicantState::La | ApplicantState::Lo)),
        "C's Talker Advertise must be withdrawn, not actively declared (got {state:?})"
    );
}

#[test]
fn test_recompute_bandwidth_accounting_follows_reservations() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let (a, b) = (0x0001_0000_0000_0040, 0x0001_0000_0000_0041);
    // one fits, two exceed the class A limit
    h.drive_talker(0, class_a(a, 1, 6), JoinIn);
    h.drive_listener(2, sid(a), JoinIn, Ready);
    assert!(
        h.wait(|h| h.reserved_on(2)),
        "stream A reserves on the shared egress"
    );
    h.drive_talker(1, class_a(b, 2, 6), JoinIn);
    h.drive_listener(2, sid(b), JoinIn, Ready);
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(b), 2)),
        "B fails admission against A's reservation on the shared egress"
    );
    let before = h.bridge().fdb_deregister.len();
    h.drive_listener(2, sid(a), Lv, Ready);
    assert!(h.wait(|h| h.bridge().fdb_deregister.len() > before));
    h.recompute_stream(sid(b));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(b), 2)),
        "B is admitted once A's reservation is released"
    );
}

#[test]
fn test_recompute_registered_but_unreserved_stream_frees_bandwidth() {
    let mut h = Harness::recompute_msrp(&[0, 1, 2]);
    let (a, b) = (0x0001_0000_0000_0042, 0x0001_0000_0000_0043);
    h.drive_talker(0, class_a(a, 3, 6), JoinIn);
    h.drive_listener(2, sid(a), JoinIn, Ready);
    assert!(h.wait(|h| h.reserved_on(2)));
    h.drive_talker(1, class_a(b, 4, 6), JoinIn);
    h.drive_listener(2, sid(b), JoinIn, Ready);
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(b), 2)),
        "B fails admission against A's reservation"
    );
    // A's talker source blocked: its reservation goes, its registrations stay
    let before = h.bridge().fdb_deregister.len();
    h.set_msrp_stp_states(&[0, 1, 2], &[(0, StpPortState::Blocking)]);
    assert!(h.wait(|h| h.bridge().fdb_deregister.len() > before));
    h.recompute_stream(sid(b));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(b), 2)),
        "B is admitted once A (still registered) no longer holds a reservation"
    );
}

#[test]
fn test_recompute_admission_failed_egress_listener_gets_no_reservation() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_003A;
    h.drive_talker(
        0,
        advertise_with(
            s,
            TalkerSpec {
                dest: dest(2),
                tspec: tspec(1000, 1000),
                ..TalkerSpec::default()
            },
        ),
        JoinIn,
    );
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(s), 1)),
        "the unbridgeable talker must be declared talkerFailed on the egress"
    );
    h.advance_ms(200);
    assert!(
        !h.reserved_on(1),
        "no bandwidth may be reserved on an admission-failed egress"
    );
    assert!(
        !h.fdb_registered_on(1),
        "no FDB reservation may be programmed on an admission-failed egress"
    );
}

#[test]
fn test_recompute_asking_failed_listener_touches_no_shaper() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0044;
    h.drive_talker(
        0,
        advertise_with(
            s,
            TalkerSpec {
                dest: dest(5),
                tspec: tspec(1000, 1000),
                ..TalkerSpec::default()
            },
        ),
        JoinIn,
    );
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(s), 1)),
        "the unbridgeable talker is declared Failed on the egress"
    );
    h.advance_ms(200);
    assert!(
        h.cbs_on(1).is_empty(),
        "an Asking Failed listener must not touch the CBS shaper at all"
    );
}

#[test]
fn test_recompute_non_sr_class_priority_declares_requested_priority_failure() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00D1;
    h.drive_talker(
        0,
        advertise_with(
            s,
            TalkerSpec {
                dest: dest(0x0D),
                priority: Pcp::Be,
                ..TalkerSpec::default()
            },
        ),
        JoinIn,
    );
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(s), 1)),
        "a non-SR-class priority must be declared Talker Failed on the egress"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(s), 1),
        Some(TsnFailureCode::RequestedPriorityIsNotAnSrClassPriority)
    );
}

#[test]
fn test_recompute_preempts_lower_rank_stream() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let (low, high) = (0x0001_0000_0000_0100, 0x0001_0000_0000_0101);
    reserve(&mut h, class_a_ranked(low, 0x10, 8, true));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(low), 1)),
        "the first stream fits and is admitted"
    );
    reserve(&mut h, class_a_ranked(high, 0x11, 4, false));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(high), 1)),
        "the Emergency stream must be admitted"
    );
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(low), 1)),
        "the Non-emergency stream must be preempted"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(low), 1),
        Some(TsnFailureCode::StreamPreemptedByHigherRank)
    );
}

#[test]
fn test_recompute_preempts_only_youngest_to_make_room() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let (old, young, emergency) = (
        0x0001_0000_0000_0200,
        0x0001_0000_0000_0201,
        0x0001_0000_0000_0202,
    );
    reserve(&mut h, class_a_ranked(old, 0x20, 6, true));
    reserve(&mut h, class_a_ranked(young, 0x21, 5, true));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(old), 1)
            && h.is_declared(TalkerAdvertise, sid(young), 1)),
        "both Non-emergency streams fit within the budget"
    );
    reserve(&mut h, class_a_ranked(emergency, 0x22, 3, false));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(emergency), 1)),
        "the Emergency stream must be admitted"
    );
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(young), 1)),
        "the youngest stream is preempted to make room"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(young), 1),
        Some(TsnFailureCode::StreamPreemptedByHigherRank)
    );
    assert!(
        h.is_declared(TalkerAdvertise, sid(old), 1),
        "the older stream that need not be cancelled must be kept"
    );
    assert!(
        !h.is_declared(TalkerFailed, sid(old), 1),
        "the older stream must not be preempted"
    );
}

#[test]
fn test_recompute_preempt_trim_readmits_more_important_stream() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let (big, mid, small, emergency) = (
        0x0001_0000_0000_0300,
        0x0001_0000_0000_0301,
        0x0001_0000_0000_0302,
        0x0001_0000_0000_0303,
    );
    reserve(&mut h, class_a_ranked(big, 0x30, 6, true));
    reserve(&mut h, class_a_ranked(mid, 0x31, 3, true));
    reserve(&mut h, class_a_ranked(small, 0x32, 2, true));
    assert!(
        h.wait(|h| [big, mid, small]
            .iter()
            .all(|&s| h.is_declared(TalkerAdvertise, sid(s), 1))),
        "the three Non-emergency streams fit within the budget"
    );
    reserve(&mut h, class_a_ranked(emergency, 0x33, 7, false));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(emergency), 1)),
        "the Emergency stream must be admitted"
    );
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(mid), 1)),
        "the more important cancelled stream must be re-admitted by the trim"
    );
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(small), 1)),
        "the least important stream stays cancelled"
    );
    assert!(
        !h.is_declared(TalkerFailed, sid(mid), 1),
        "the more important stream must not be the one dropped"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(small), 1),
        Some(TsnFailureCode::StreamPreemptedByHigherRank)
    );
}

#[test]
fn test_recompute_oversized_stream_fails_insufficient_not_preempted() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let (high, big) = (0x0001_0000_0000_0400, 0x0001_0000_0000_0401);
    reserve(&mut h, class_a_ranked(high, 0x40, 2, false));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(high), 1)),
        "the small Emergency stream is admitted"
    );
    reserve(&mut h, class_a_ranked(big, 0x41, 12, true));
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(big), 1)),
        "an oversized stream cannot be admitted"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(big), 1),
        Some(TsnFailureCode::InsufficientBandwidth),
        "a stream that does not fit even alone fails insufficientBandwidth, not preempted"
    );
    assert!(
        h.is_declared(TalkerAdvertise, sid(high), 1),
        "the Emergency stream must not be affected"
    );
}

#[test]
fn test_recompute_equal_rank_loser_fails_insufficient_not_preempted() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let (old, new) = (0x0001_0000_0000_0500, 0x0001_0000_0000_0501);
    reserve(&mut h, class_a_ranked(old, 0x50, 6, true));
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(old), 1)),
        "the first equal-rank stream is admitted"
    );
    reserve(&mut h, class_a_ranked(new, 0x51, 6, true));
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(new), 1)),
        "the newer equal-rank stream does not fit"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(new), 1),
        Some(TsnFailureCode::InsufficientBandwidth),
        "an equal-rank loser fails insufficientBandwidth, not streamPreemptedByHigherRank"
    );
    assert!(
        h.is_declared(TalkerAdvertise, sid(old), 1),
        "the older equal-rank stream must not be affected"
    );
}

#[test]
fn test_recompute_admission_failed_egress_propagates_asking_failed_toward_talker() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_003B;
    h.drive_talker(
        0,
        advertise_with(
            s,
            TalkerSpec {
                dest: dest(2),
                tspec: tspec(1000, 1000),
                ..TalkerSpec::default()
            },
        ),
        JoinIn,
    );
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 0)
            == Some(mrp::msrp::MsrpAttributeSubtype::AskingFailed)),
        "a listener whose local egress failed admission propagates Asking Failed toward the talker"
    );
}

#[test]
fn test_recompute_registered_talker_failed_merges_asking_failed_toward_talker() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_003D;
    h.drive_talker(
        0,
        common::talker_failed(s, TsnFailureCode::InsufficientBandwidth),
        JoinIn,
    );
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 0)
            == Some(mrp::msrp::MsrpAttributeSubtype::AskingFailed)),
        "a registered Talker Failed forces the merged listener toward the talker to Asking Failed"
    );
}

/// Swift `_talker`: class A, destination ..:05, latency 1000.
fn sized(stream: u64, max_frame_size: u16) -> MsrpValue {
    advertise_with(
        stream,
        TalkerSpec {
            dest: dest(5),
            tspec: tspec(max_frame_size, 1),
            ..TalkerSpec::default()
        },
    )
}

#[test]
fn test_can_bridge_talker_max_frame_size_at_port_mtu() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0050;
    h.drive_talker(0, sized(s, 1500), JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "MaxFrameSize == port MTU must be admitted and advertised"
    );
    assert!(
        !h.is_declared(TalkerFailed, sid(s), 1),
        "MaxFrameSize == port MTU must not be declared TalkerFailed"
    );
}

#[test]
fn test_can_bridge_talker_max_frame_size_above_port_mtu() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0051;
    h.drive_talker(0, sized(s, 1501), JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(s), 1)),
        "MaxFrameSize > port MTU must be declared TalkerFailed"
    );
}

#[test]
fn test_can_bridge_talker_rejects_globally_administered_unicast_destination() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0054;
    h.drive_talker(
        0,
        advertise_with(
            s,
            TalkerSpec {
                dest: Eui48([0x00, 0x11, 0x22, 0x33, 0x44, 0x55]),
                ..TalkerSpec::default()
            },
        ),
        JoinIn,
    );
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(s), 1)),
        "a globally-administered unicast destination must be TalkerFailed"
    );
}

#[test]
fn test_can_bridge_talker_rejects_duplicate_destination_address() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let shared = dest(0x60);
    let (a, b) = (0x0001_0000_0000_0055, 0x0001_0000_0000_0056);
    let spec = TalkerSpec {
        dest: shared,
        ..TalkerSpec::default()
    };
    h.drive_talker(0, advertise_with(a, spec), JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(a), 1)),
        "first stream must be advertised"
    );
    h.drive_talker(0, advertise_with(b, spec), JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(b), 1)),
        "a second stream reusing the destination address must be TalkerFailed"
    );
}
