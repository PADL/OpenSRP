// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: accumulated latency per hop (35.2.2.8.6), the
// reported-latency guarantee (code 7) and provisional latency before gPTP is ready.

mod common;

use common::{Harness, MockBridge, TalkerSpec, advertise, advertise_with, sid, talker_failed};
use mrp::AttributeEvent::JoinIn;
use mrp::Pcp;
use mrp::model::{PortId, StpPortState};
use mrp::msrp::{MsrpConfig, TsnFailureCode};

fn with_latency(ids: &[u32], port: u32, latency: i64) -> Harness {
    Harness::recompute_msrp_with(ids, MsrpConfig::default(), None, |b: &mut MockBridge| {
        b.latency.insert(port, latency);
    })
}

fn latency(value: u32) -> TalkerSpec {
    TalkerSpec {
        accumulated_latency: value,
        ..TalkerSpec::default()
    }
}

#[test]
fn test_talker_advertise_accumulates_egress_per_hop_latency() {
    let per_hop = 12345;
    let mut h = with_latency(&[0, 1], 1, per_hop);
    let s = 0x0001_0000_0000_00AA;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "advertise must propagate to the egress"
    );
    assert_eq!(
        h.declared_talker_advertise(sid(s), 1)
            .map(|t| t.accumulated_latency),
        Some(1000 + 12345 + 125_000),
        "the relayed advertise must add the egress per-hop latency (class-independent + class interval)"
    );
}

#[test]
fn test_talker_advertise_per_hop_latency_is_class_dependent() {
    let mut h = with_latency(&[0, 1], 1, 12345);
    let s = 0x0002_0000_0000_00AB;
    h.drive_talker(
        0,
        advertise_with(
            s,
            TalkerSpec {
                priority: Pcp::Ee,
                ..TalkerSpec::default()
            },
        ),
        JoinIn,
    );
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "class B advertise must propagate to the egress"
    );
    assert_eq!(
        h.declared_talker_advertise(sid(s), 1)
            .map(|t| t.accumulated_latency),
        Some(1000 + 12345 + 250_000),
        "a class B stream must add the 250 us class B measurement interval"
    );
}

#[test]
fn test_talker_latency_increase_converts_to_failed_code_7() {
    let mut h = with_latency(&[0, 1, 2], 1, 12345);
    let s = 0x0001_0000_0000_00AC;
    h.drive_talker(0, advertise_with(s, latency(1000)), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "advertise must propagate to the egress and set the initial guarantee"
    );
    h.drive_talker(0, advertise_with(s, latency(90000)), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::ReportedLatencyHasChanged)),
        "an upstream latency increase must declare Talker Failed with code 7"
    );
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_none()),
        "the Talker Advertise must no longer be declared once failed"
    );
}

#[test]
fn test_talker_latency_decrease_clears_failed_code_7() {
    let mut h = with_latency(&[0, 1, 2], 1, 12345);
    let s = 0x0001_0000_0000_00AD;
    h.drive_talker(0, advertise_with(s, latency(1000)), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "advertise must propagate and set the initial guarantee"
    );
    h.drive_talker(0, advertise_with(s, latency(90000)), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::ReportedLatencyHasChanged)),
        "the latency spike must fail the stream (code 7)"
    );
    h.drive_talker(0, advertise_with(s, latency(1000)), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()
            && h.declared_talker_failure_code(sid(s), 1).is_none()),
        "a latency decrease back within the guarantee must clear code 7"
    );
}

#[test]
fn test_talker_failed_failure_code_change_propagates() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00AF;
    h.drive_talker(
        0,
        talker_failed(s, TsnFailureCode::InsufficientBandwidth),
        JoinIn,
    );
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::InsufficientBandwidth)),
        "the Talker Failed must propagate with its original failure code"
    );
    h.drive_talker(
        0,
        talker_failed(s, TsnFailureCode::EgressPortIsNotAvbCapable),
        JoinIn,
    );
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::EgressPortIsNotAvbCapable)),
        "a changed failure code must update the registration and propagate"
    );
}

#[test]
fn test_provisional_latency_before_ptp_ready_does_not_fail_stream() {
    let mut h = Harness::recompute_msrp_with(&[0, 1, 2], MsrpConfig::default(), None, |b| {
        b.ptp_not_ready.insert(1);
    });
    let s = 0x0001_0000_0000_00AD;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "advertise must propagate even before gPTP is ready (provisional latency)"
    );
    // gPTP converges on a much larger delay; a topology change on port 2 forces a recompute
    h.bridge_mut().ptp_not_ready.remove(&1);
    h.bridge_mut().latency.insert(1, 500_000);
    h.set_msrp_stp(2, StpPortState::Blocking);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 2).is_none()),
        "the flap recompute must run (blocked port 2 withdrawn)"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(s), 1),
        None,
        "a provisional latency must not be pinned as the guarantee and fail the real value"
    );
    assert!(
        h.declared_talker_advertise(sid(s), 1).is_some(),
        "the stream must stay advertised, not convert to Talker Failed"
    );
}

#[test]
fn test_measured_latency_replaces_provisional_when_notified() {
    let mut h = Harness::recompute_msrp_with(&[0, 1], MsrpConfig::default(), None, |b| {
        b.ptp_not_ready.insert(1);
    });
    let s = 0x0001_0000_0000_00AE;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()));
    let provisional = h
        .declared_talker_advertise(sid(s), 1)
        .map(|t| t.accumulated_latency);
    // the platform measures the link: only then is the stream re-planned
    h.bridge_mut().ptp_not_ready.remove(&1);
    h.bridge_mut().latency.insert(1, 100);
    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.port_latency_changed(cx, PortId(1)))
        .unwrap();
    let measured = |h: &Harness| {
        h.declared_talker_advertise(sid(s), 1)
            .map(|t| t.accumulated_latency)
    };
    assert!(
        h.wait(|h| measured(h).is_some() && measured(h) != provisional),
        "a measured link delay must replace the provisional latency"
    );
    let first = measured(&h);
    // once cached, a later delay change keeps the per-hop latency until invalidated
    h.bridge_mut().latency.insert(1, 900);
    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.port_latency_changed(cx, PortId(1)))
        .unwrap();
    h.advance_ms(1000);
    assert_eq!(measured(&h), first);
}

#[test]
fn test_invalidate_keeps_latency_guarantees() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00C3;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.msrp_state(1).configured_latency(sid(s)).is_some()),
        "the first declaration must set the guarantee"
    );
    // a link flap invalidates the port; gPTP has not re-measured the link yet
    h.bridge_mut().ptp_not_ready.insert(1);
    let mut down = common::mock_port(1);
    down.link_speed = 0;
    h.update_port(down);
    assert!(
        h.msrp_state(1).configured_latency(sid(s)).is_some(),
        "invalidate() must keep the per-stream guarantee"
    );
    assert_eq!(
        h.msrp_state(1).port_tc_max_latency(),
        None,
        "invalidate() must clear the cached per-hop latency"
    );
}

#[test]
fn test_port_removal_clears_latency_guarantee() {
    let mut h = with_latency(&[0, 1, 2], 1, 12345);
    let s = 0x0001_0000_0000_00AE;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "advertise must set the initial guarantee on port 1"
    );
    h.msrp_context_removed(&[1]);
    h.bridge_mut().latency.insert(1, 500_000);
    h.msrp_context_added(&[1]);
    h.set_msrp_stp(2, StpPortState::Blocking);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 2).is_none()),
        "the flap recompute must run (blocked port 2 withdrawn)"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(s), 1),
        None,
        "a stale guarantee must not survive port removal and fail the returning stream"
    );
    assert!(
        h.declared_talker_advertise(sid(s), 1).is_some(),
        "the returning stream must stay advertised, not convert to Talker Failed"
    );
}

#[test]
fn test_talker_advertise_latency_saturates_on_overflow() {
    let mut h = with_latency(&[0, 1], 1, 12345);
    let s = 0x0001_0000_0000_00AB;
    h.drive_talker(0, advertise_with(s, latency(u32::MAX - 100)), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "advertise must propagate to the egress"
    );
    assert_eq!(
        h.declared_talker_advertise(sid(s), 1)
            .map(|t| t.accumulated_latency),
        Some(u32::MAX),
        "adding the per-hop latency to a near-max received latency must saturate, not wrap"
    );
}
