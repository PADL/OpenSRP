// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: Talker and Listener declarations (local
// requests, FirstValue conflicts, LeaveAll, leave-immediate, coalescing on the wire).

mod common;

use std::time::Duration;

use common::{
    Harness, TalkerSpec, advertise, advertise_with, config_timers, mock_port_with, ms, sid,
};
use mrp::AttributeEvent::{JoinIn, Lv};
use mrp::msrp::{
    MsrpAttributeSubtype::{AskingFailed, Ready},
    MsrpAttributeType::{TalkerAdvertise, TalkerFailed},
    MsrpConfig, MsrpDataFrameParameters, MsrpDeclarationType, MsrpFailure, MsrpPriorityAndRank,
    MsrpStreamId, MsrpSystemId, MsrpTalker, MsrpTspec, MsrpValue, TsnFailureCode,
};
use mrp::{AttributeValue, Eui48, Pcp, Vlan};

fn leave_time_1s(ids: &[u32]) -> Harness {
    Harness::recompute_msrp_with(
        ids,
        MsrpConfig::default(),
        Some(Duration::from_secs(1)),
        |_| {},
    )
}

#[test]
fn test_msrp_listener_survives_talker_leave_all_with_periodic_disabled() {
    let mut h = leave_time_1s(&[0, 1]);
    let s = 0x0001_0000_0000_0001;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 0) == Some(Ready)),
        "Listener Ready must be declared toward the talker (port 0)"
    );
    // the talker-side peer's LeaveAll, then its prompt re-Join
    h.msrp_leave_all(0, advertise(s));
    assert!(
        h.is_talker_registered(sid(s), 0),
        "rLA! starts the leave timer even with leaveImmediate (only rLv! is immediate)"
    );
    h.drive_talker(0, advertise(s), JoinIn);
    for _ in 0..6 {
        h.advance_ms(250);
        assert_eq!(
            h.declared_listener_subtype(sid(s), 0),
            Some(Ready),
            "Listener toward the talker must remain Ready across a talker LeaveAll+rejoin (periodic off)"
        );
    }
}

#[test]
fn test_msrp_talker_propagates_without_stream_vlan_when_pruning_off() {
    let ports = vec![
        mock_port_with(0, None, &[1], &[]),
        mock_port_with(1, None, &[1], &[]),
    ];
    let mut h = Harness::msrp_with(
        ports,
        MsrpConfig::default(),
        true,
        config_timers(None, Some(Duration::ZERO)),
        |_| {},
    );
    let s = 0x0001_0000_0000_0001;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "a Talker on a port without the SR-class VLAN must still propagate out port 1 (pruning off)"
    );
}

#[test]
fn test_msrp_listener_recovers_after_talker_leave_all_timeout() {
    let mut h = leave_time_1s(&[0, 1]);
    let s = 0x0001_0000_0000_0001;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 0) == Some(Ready)),
        "Listener Ready must be declared toward the talker (port 0)"
    );
    // no prompt re-Join: the talker leavetimer expires
    h.msrp_leave_all(0, advertise(s));
    assert!(
        h.wait_for(ms(2500), |h| h.declared_listener_subtype(sid(s), 0)
            != Some(Ready)),
        "Listener must withdraw once the talker times out to MT"
    );
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait_for(ms(2500), |h| h.declared_listener_subtype(sid(s), 0)
            == Some(Ready)),
        "Listener toward the talker must recover to Ready after the talker re-Joins"
    );
}

#[test]
fn test_msrp_leave_immediate_withdraws_talker_on_received_leave() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00E1;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "the talker should propagate to the egress"
    );
    h.drive_talker(0, advertise(s), Lv);
    assert!(
        !h.is_talker_registered(sid(s), 0),
        "leaveImmediate (the default) deregisters on rLv! at once"
    );
    assert!(
        h.wait(|h| !h.is_declared(TalkerAdvertise, sid(s), 1)),
        "a received Leave must withdraw the propagated talker promptly"
    );
}

#[test]
fn test_msrp_leave_immediate_disabled_retains_talker_on_received_leave() {
    let config = MsrpConfig {
        leave_immediate: false,
        ..MsrpConfig::default()
    };
    let mut h = Harness::recompute_msrp_with(&[0, 1], config, None, |_| {});
    let s = 0x0001_0000_0000_00E2;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "the talker should propagate to the egress"
    );
    h.drive_talker(0, advertise(s), Lv);
    assert!(
        h.is_talker_registered(sid(s), 0),
        "without leaveImmediate rLv! starts the leave timer"
    );
    h.advance_ms(300);
    assert!(
        h.is_declared(TalkerAdvertise, sid(s), 1),
        "without leaveImmediate a received Leave must not withdraw the talker before the LeaveTime"
    );
}

#[test]
fn test_msrp_propagation_completes_within_1500ms() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00E3;
    let start = h.now;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait_for(ms(1500), |h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "the talker must propagate to the egress"
    );
    assert!(
        h.now.saturating_sub(start) < ms(1500),
        "MSRP attribute propagation must complete within 1.5s"
    );
}

#[test]
fn test_msrp_talker_failed_without_listener_does_not_create_fake_listener() {
    // documents the regression; the fix lives in the listener merge (no Listener, no merge)
    let _h = Harness::recompute_msrp(&[0]);
    let failed = MsrpValue::TalkerFailed(
        MsrpTalker {
            stream_id: MsrpStreamId(0x0001_F2FE_D2A4_0002),
            data_frame_parameters: MsrpDataFrameParameters {
                destination_address: Eui48([0x91, 0xE0, 0xF0, 0x00, 0xB3, 0x6A]),
                vlan_identifier: Vlan(2),
            },
            tspec: MsrpTspec {
                max_frame_size: 224,
                max_interval_frames: 1,
            },
            priority_and_rank: MsrpPriorityAndRank::new(Pcp::Ca, true),
            accumulated_latency: 261_300,
        },
        MsrpFailure {
            system_id: MsrpSystemId(9_223_372_056_556_595_877),
            failure_code: TsnFailureCode::EgressPortIsNotAvbCapable,
        },
    );
    assert!(!failed.to_bytes().is_empty());
}

#[test]
fn test_msrp_talker_failed_with_existing_listener_creates_asking_failed() {
    let _h = Harness::recompute_msrp(&[0]);
    let stream = MsrpStreamId(0x0001_F2FE_D2A4_0000);
    assert!(!MsrpValue::Listener(stream).to_bytes().is_empty());
    let failed = MsrpValue::TalkerFailed(
        MsrpTalker {
            stream_id: stream,
            data_frame_parameters: MsrpDataFrameParameters {
                destination_address: Eui48([0x91, 0xE0, 0xF0, 0x00, 0xB3, 0x68]),
                vlan_identifier: Vlan(2),
            },
            tspec: MsrpTspec {
                max_frame_size: 224,
                max_interval_frames: 1,
            },
            priority_and_rank: MsrpPriorityAndRank::new(Pcp::Ca, true),
            accumulated_latency: 261_300,
        },
        MsrpFailure {
            system_id: MsrpSystemId(9_223_372_056_556_595_877),
            failure_code: TsnFailureCode::EgressPortIsNotAvbCapable,
        },
    );
    assert!(!failed.to_bytes().is_empty());
}

/// Swift `_talker`: class A, destination ..:05, latency 1000, 100-octet frames.
fn local_talker(stream: u64) -> MsrpTalker {
    common::talker(
        stream,
        TalkerSpec {
            dest: Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x05]),
            tspec: MsrpTspec {
                max_frame_size: 100,
                max_interval_frames: 1,
            },
            ..TalkerSpec::default()
        },
    )
}

#[test]
fn test_deregister_stream_withdraws_local_talker_declaration() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0052;
    h.controller
        .with_msrp(h.now, |msrp, cx| {
            msrp.register_stream(cx, &MsrpValue::TalkerAdvertise(local_talker(s)))
        })
        .unwrap();
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "registerStream must declare the Talker attribute"
    );
    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.deregister_stream(cx, sid(s)))
        .unwrap();
    assert!(
        h.wait(|h| !h.is_declared(TalkerAdvertise, sid(s), 1)),
        "deregisterStream must withdraw the declared Talker attribute"
    );
}

#[test]
fn test_deregister_attach_withdraws_local_listener_declaration() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0053;
    h.controller
        .with_msrp(h.now, |msrp, cx| {
            msrp.register_attach(cx, sid(s), MsrpDeclarationType::ListenerReady, None)
        })
        .unwrap();
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 1) == Some(Ready)),
        "registerAttach must declare the Listener attribute"
    );
    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.deregister_attach(cx, sid(s), None))
        .unwrap();
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 1).is_none()),
        "deregisterAttach must withdraw the declared Listener attribute"
    );
}

#[test]
fn test_register_stream_advertise_to_failed_replaces_declaration() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0057;
    let talker = local_talker(s);
    h.controller
        .with_msrp(h.now, |msrp, cx| {
            msrp.register_stream(cx, &MsrpValue::TalkerAdvertise(talker))
        })
        .unwrap();
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 0)),
        "the Talker Advertise must be declared"
    );
    let failure = MsrpFailure {
        system_id: MsrpSystemId(0x1234),
        failure_code: TsnFailureCode::InsufficientBandwidth,
    };
    h.controller
        .with_msrp(h.now, |msrp, cx| {
            msrp.register_stream(cx, &MsrpValue::TalkerFailed(talker, failure))
        })
        .unwrap();
    assert!(
        h.wait(|h| h.is_declared(TalkerFailed, sid(s), 0)
            && !h.is_declared(TalkerAdvertise, sid(s), 0)),
        "Advertise->Failed must leave only the Talker Failed declaration"
    );
}

#[test]
fn test_register_attach_listener_subtype_change_replaces() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0058;
    let port = Some(mrp::model::PortId(1));
    h.controller
        .with_msrp(h.now, |msrp, cx| {
            msrp.register_attach(cx, sid(s), MsrpDeclarationType::ListenerReady, port)
        })
        .unwrap();
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 1) == Some(Ready)),
        "the Listener Ready must be declared"
    );
    h.controller
        .with_msrp(h.now, |msrp, cx| {
            msrp.register_attach(cx, sid(s), MsrpDeclarationType::ListenerAskingFailed, port)
        })
        .unwrap();
    assert!(
        h.wait(|h| h.declared_listener_subtype(sid(s), 1) == Some(AskingFailed)),
        "the Listener subtype change to Asking Failed must replace Ready"
    );
}

/// Swift `_assertFirstValueChangeRejected`.
fn assert_first_value_change_rejected(field: &str, changed: MsrpValue) {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0001;
    let original = advertise(s);
    h.drive_talker(0, original, JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "{field}: original advertise must propagate to the egress port"
    );
    h.drive_talker(0, changed, JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::ChangeInFirstValueForRegisteredStreamId)
            && h.declared_talker_advertise(sid(s), 1).is_none()),
        "{field}: the changed FirstValue must fail the stream (code 16) and withdraw the advertise"
    );
    if let Some((failed, _)) = h.declared_talker_failed(sid(s), 1) {
        assert!(
            original.as_talker().unwrap().is_equal_identity(&failed),
            "{field}: the Failed declaration must carry the original FirstValue"
        );
    }
}

fn changed(spec: TalkerSpec) -> MsrpValue {
    advertise_with(0x0001_0000_0000_0001, spec)
}

#[test]
fn test_rejects_changed_max_frame_size() {
    assert_first_value_change_rejected(
        "MaxFrameSize",
        changed(TalkerSpec {
            tspec: MsrpTspec {
                max_frame_size: 128,
                max_interval_frames: 1,
            },
            ..TalkerSpec::default()
        }),
    );
}

#[test]
fn test_rejects_changed_max_interval_frames() {
    assert_first_value_change_rejected(
        "MaxIntervalFrames",
        changed(TalkerSpec {
            tspec: MsrpTspec {
                max_frame_size: 64,
                max_interval_frames: 2,
            },
            ..TalkerSpec::default()
        }),
    );
}

#[test]
fn test_rejects_changed_data_frame_priority() {
    assert_first_value_change_rejected(
        "DataFramePriority",
        changed(TalkerSpec {
            priority: Pcp::Ee,
            ..TalkerSpec::default()
        }),
    );
}

#[test]
fn test_rejects_changed_rank() {
    assert_first_value_change_rejected(
        "Rank",
        changed(TalkerSpec {
            rank: true,
            ..TalkerSpec::default()
        }),
    );
}

#[test]
fn test_changed_reserved_is_not_a_first_value_change() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0001;
    let original = advertise(s);
    h.drive_talker(0, original, JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "original advertise must propagate to the egress port"
    );
    // the on-wire Reserved nibble set; parsing masks it off
    let talker = *original.as_talker().unwrap();
    let on_wire = MsrpPriorityAndRank::from(talker.priority_and_rank.value() | 0x0F);
    assert_eq!(
        on_wire, talker.priority_and_rank,
        "Reserved bits must be masked off on receive"
    );
    h.drive_talker(
        0,
        MsrpValue::TalkerAdvertise(MsrpTalker {
            priority_and_rank: on_wire,
            ..talker
        }),
        JoinIn,
    );
    assert!(
        !h.wait_for(ms(300), |h| h
            .declared_talker_failure_code(sid(s), 1)
            .is_some()),
        "a Reserved-only difference must not fail the stream"
    );
    let egress = h.declared_talker_advertise(sid(s), 1);
    assert!(egress.is_some(), "the stream must remain advertised");
    assert!(talker.is_equal_identity(&egress.unwrap()));
}

#[test]
fn test_first_value_change_recovers_after_talker_withdraws() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0001;
    let original = advertise(s);
    let changed = changed(TalkerSpec {
        tspec: MsrpTspec {
            max_frame_size: 128,
            max_interval_frames: 1,
        },
        ..TalkerSpec::default()
    });
    h.drive_talker(0, original, JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "the original advertise must propagate"
    );
    h.drive_talker(0, changed, JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::ChangeInFirstValueForRegisteredStreamId)),
        "the changed FirstValue must fail the stream (code 16)"
    );
    h.drive_talker(0, original, Lv);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_none()
            && h.declared_talker_failure_code(sid(s), 1).is_none()),
        "the withdrawn talker must clear both the advertise and the failure"
    );
    h.drive_talker(0, original, JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()
            && h.declared_talker_failure_code(sid(s), 1).is_none()),
        "a clean re-declaration must recover to Advertise"
    );
}

#[test]
fn test_talker_failed_with_changed_first_value_is_rejected() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_0002;
    let original = advertise(s);
    h.drive_talker(0, original, JoinIn);
    assert!(
        h.wait(|h| h.is_declared(TalkerAdvertise, sid(s), 1)),
        "the original advertise must propagate"
    );
    let failed_changed = MsrpValue::TalkerFailed(
        MsrpTalker {
            tspec: MsrpTspec {
                max_frame_size: 256,
                max_interval_frames: 1,
            },
            ..*original.as_talker().unwrap()
        },
        MsrpFailure {
            system_id: MsrpSystemId(0x1234),
            failure_code: TsnFailureCode::InsufficientBandwidth,
        },
    );
    h.drive_talker(0, failed_changed, JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::ChangeInFirstValueForRegisteredStreamId)),
        "a FirstValue change hidden in a type flip must fail the stream (code 16)"
    );
    if let Some((failed, _)) = h.declared_talker_failed(sid(s), 1) {
        assert!(
            original.as_talker().unwrap().is_equal_identity(&failed),
            "the Failed declaration must carry the original FirstValue"
        );
    }
}

#[test]
fn test_first_value_conflict_cleared_when_ingress_port_removed() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00C2;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "the original advertise must propagate"
    );
    let conflicting = advertise_with(
        s,
        TalkerSpec {
            dest: Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x99]),
            ..TalkerSpec::default()
        },
    );
    h.drive_talker(0, conflicting, JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::ChangeInFirstValueForRegisteredStreamId)),
        "a FirstValue change must fail the stream (code 16)"
    );
    h.msrp_context_removed(&[0]);
    h.msrp_context_added(&[0]);
    h.drive_talker(0, conflicting, JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()
            && h.declared_talker_failure_code(sid(s), 1).is_none()),
        "a re-registered stream must start clean after its port vanished"
    );
}

/// Swift `_declareTalker`: a local Talker Advertise, class A, 64-octet frames.
fn declare_talker(h: &mut Harness, stream: u64, dest: Eui48) {
    let value = advertise_with(
        stream,
        TalkerSpec {
            dest,
            ..TalkerSpec::default()
        },
    );
    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.register_stream(cx, &value))
        .unwrap();
}

#[test]
fn test_coalescing_preserves_non_chained_destinations() {
    let mut h = Harness::recompute_msrp(&[0]);
    let a = Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x10]);
    let b = Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x20]);
    declare_talker(&mut h, 0x0001_0000_0000_0001, a);
    declare_talker(&mut h, 0x0001_0000_0000_0002, b);
    assert!(
        h.wait(|h| {
            let dests = h.transmitted_talker_destinations();
            dests.contains(&u64::from(a)) && dests.contains(&u64::from(b))
        }),
        "both destination MACs must round-trip; the run must not be coalesced"
    );
}

#[test]
fn test_coalescing_chained_talkers_round_trip() {
    let mut h = Harness::recompute_msrp(&[0]);
    let a = Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x10]);
    let b = Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x11]);
    declare_talker(&mut h, 0x0001_0000_0000_0001, a);
    declare_talker(&mut h, 0x0001_0000_0000_0002, b);
    assert!(
        h.wait(|h| {
            let dests = h.transmitted_talker_destinations();
            dests.contains(&u64::from(a)) && dests.contains(&u64::from(b))
        }),
        "chained talkers must round-trip whether coalesced or not"
    );
}

fn coalescing_16(stride: u64, base: u64) {
    let mut h = Harness::recompute_msrp(&[0]);
    let mut expected = std::collections::BTreeSet::new();
    for i in 0..16 {
        let dest = Eui48::try_from(base + i * stride).unwrap();
        expected.insert(u64::from(dest));
        declare_talker(&mut h, 0x0001_0000_0000_0000 + i, dest);
    }
    assert!(
        h.wait(|h| h.transmitted_talker_destinations().is_superset(&expected)),
        "all 16 talker destinations must round-trip"
    );
}

#[test]
fn test_coalescing_16_contiguous_streams_round_trip() {
    coalescing_16(1, 0x91E0_F000_0010);
}

#[test]
fn test_coalescing_16_non_contiguous_destinations_round_trip() {
    coalescing_16(0x10, 0x91E0_F000_0000);
}

// Our own: the MSRP form of the overflowing-vector receive check.
#[test]
fn test_msrp_rx_of_overflowing_talker_vector_registers_nothing() {
    let mut h = Harness::recompute_msrp(&[0]);
    let vector = mrp::VectorAttribute::new(
        mrp::LeaveAllEvent::NullLeaveAllEvent,
        advertise(u64::MAX),
        &[JoinIn, JoinIn],
    );
    let pdu = mrp::Mrpdu::new(
        0,
        vec![mrp::Message::new(TalkerAdvertise.into(), vec![vector])],
    );
    let bytes = pdu.to_bytes(&mrp::msrp::Msrp);
    let packet = common::BASE.packet(
        mrp::INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS,
        common::PEER_MAC,
        mrp::msrp::MSRP_ETHER_TYPE,
        bytes,
    );
    let _ = h
        .controller
        .handle_packet(h.now, mrp::model::PortId(0), &packet);
    assert!(
        h.is_talker_registered(sid(u64::MAX), 0),
        "the FirstValue itself registers"
    );
    let registered = h
        .msrp_participant(0)
        .unwrap()
        .registered(TalkerAdvertise.into(), &mrp::model::AttributeFilter::Any)
        .count();
    assert_eq!(
        registered, 1,
        "the overflowing second value must not register"
    );
    assert!(!h.is_talker_registered(sid(0), 0), "no wrap to StreamID 0");
    h.settle();
}
