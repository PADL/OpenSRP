// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: 150 Talker streams through a two-port bridge.

mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::{Harness, TalkerSpec, advertise_with, sid};
use mrp::AttributeEvent::JoinIn;
use mrp::msrp::{
    MsrpAttributeSubtype::Ready,
    MsrpAttributeType::{Listener, TalkerAdvertise, TalkerFailed},
    MsrpDomain, MsrpStreamId, MsrpTspec, MsrpValue, SrClassId,
};
use mrp::{Eui48, Pcp};

/// 150 stream indices, as captured.
fn ids() -> std::ops::RangeInclusive<u64> {
    0x0A..=0x9F
}

fn stream(idx: u64) -> u64 {
    0x001B_C50A_CF00_0000 + idx
}

fn port_of(idx: u64) -> u32 {
    u32::from(idx > 0x54)
}

fn other_of(idx: u64) -> u32 {
    1 - port_of(idx)
}

/// The captured `FirstValue`: class A, non-emergency, 100-octet frames.
fn talker(idx: u64) -> MsrpValue {
    advertise_with(
        stream(idx),
        TalkerSpec {
            dest: Eui48([0x91, 0xE0, 0xF0, 0x00, 0xFE, u8::try_from(idx).unwrap()]),
            priority: Pcp::Ca,
            accumulated_latency: 100_000,
            rank: true,
            tspec: MsrpTspec {
                max_frame_size: 100,
                max_interval_frames: 1,
            },
        },
    )
}

/// Swift `_makeScaleBridge`: two ports through the controller, so a bridge.
fn scale_bridge() -> Harness {
    Harness::bridge_msrp(&[0, 1], None)
}

fn all_registered(h: &Harness) -> bool {
    ids().all(|idx| h.is_talker_registered(sid(stream(idx)), port_of(idx)))
}

#[test]
fn test_scale_150_talkers_mirrors_capture() {
    let mut h = scale_bridge();
    let listeners = [0x55, 0x5D, 0x10, 0x30, 0x70, 0x90];
    let ramp_start = h.now;
    for idx in ids() {
        h.drive_talker(port_of(idx), talker(idx), JoinIn);
    }
    for idx in listeners {
        h.drive_listener(other_of(idx), sid(stream(idx)), JoinIn, Ready);
    }
    let registered = h.wait_for(Duration::from_secs(15), all_registered);
    let ramp = h.now.saturating_sub(ramp_start);
    assert!(registered, "all 150 talkers must register");

    let talker_prop = ids()
        .filter(|&idx| {
            let id = sid(stream(idx));
            h.is_declared(TalkerAdvertise, id, other_of(idx))
                || h.is_declared(TalkerFailed, id, other_of(idx))
        })
        .count();
    let listener_prop = listeners
        .iter()
        .filter(|&&idx| h.is_declared(Listener, sid(stream(idx)), port_of(idx)))
        .count();

    // a LeaveAll-style mass refresh must settle, not spin: one plan per refreshed stream at
    // most, then nothing more while the join timers run out (before our own LeaveAll)
    let refresh_start = h.now;
    let plans = common::recompute_count();
    for idx in ids() {
        h.drive_talker(port_of(idx), talker(idx), JoinIn);
    }
    let refreshed = common::recompute_count() - plans;
    assert!(
        refreshed <= 150,
        "{refreshed} plans for a 150-stream refresh"
    );
    h.advance(Duration::from_secs(5));
    let refresh = h.now.saturating_sub(refresh_start);
    assert!(
        all_registered(&h),
        "all 150 talkers must remain registered after a refresh"
    );
    let plans = common::recompute_count();
    let tx = h.bridge().tx_packets.len();
    h.advance(Duration::from_secs(3));
    assert_eq!(common::recompute_count(), plans, "no re-plan without input");
    assert_eq!(h.bridge().tx_packets.len(), tx, "nothing left to transmit");
    assert_eq!(talker_prop, 150);
    assert_eq!(listener_prop, listeners.len());
    println!(
        "SCALECAP ramp={ramp:?} refresh={refresh:?} talkerProp={talker_prop}/150 \
         listenerProp={listener_prop}/{}",
        listeners.len()
    );
}

/// 150 class A 1500-octet streams (98.8 Mb/s) with Ready Listeners on 7 of 8 ports: 7 reserve
/// per port, 143 fail. Planning and a refresh of every registration cost work linear in streams.
#[test]
fn test_scale_150_mostly_failing_streams_on_8_ports_bounded_work() {
    let ports: Vec<u32> = (0..8).collect();
    let mut h = Harness::bridge_msrp(&ports, None);
    for &port in &ports {
        for (class, pcp) in [(SrClassId::A, Pcp::Ca), (SrClassId::B, Pcp::Ee)] {
            let domain = MsrpDomain {
                sr_class_id: class,
                sr_class_priority: pcp,
                sr_class_vid: 2,
            };
            h.drive_msrp(port, MsrpValue::Domain(domain), JoinIn, None);
        }
    }
    let failing = |idx: u64| {
        advertise_with(
            stream(idx),
            TalkerSpec {
                dest: Eui48::try_from(0x91E0_F000_0000 + idx).unwrap(),
                priority: Pcp::Ca,
                accumulated_latency: 100_000,
                rank: true,
                tspec: MsrpTspec {
                    max_frame_size: 1500,
                    max_interval_frames: 1,
                },
            },
        )
    };
    let drive_all = |h: &mut Harness| {
        for idx in ids() {
            h.drive_talker(0, failing(idx), JoinIn);
            for port in 1..8 {
                h.drive_listener(port, sid(stream(idx)), JoinIn, Ready);
            }
        }
    };
    let n = 150;
    drive_all(&mut h);
    let planned = common::recompute_count();
    assert!(planned <= 9 * n, "{planned} plans to set up {n} streams");
    let failed = ids()
        .filter(|&idx| {
            h.declared_talker_failure_code(sid(stream(idx)), 1)
                == Some(mrp::msrp::TsnFailureCode::InsufficientBandwidth)
        })
        .count();
    assert_eq!(failed, n - 7);
    for port in 1..8 {
        assert_eq!(h.msrp_state(port).reservations().len(), 7);
    }
    let plans = common::recompute_count();
    let cbs = h.bridge().cbs.len();
    let fdb = h.bridge().fdb_ops.len();
    drive_all(&mut h);
    h.advance(Duration::from_secs(5));
    let planned = common::recompute_count() - plans;
    assert!(planned <= 8 * n, "{planned} plans to refresh {n} streams");
    assert_eq!(
        h.bridge().cbs.len(),
        cbs,
        "no reservation, no shaper change"
    );
    assert_eq!(h.bridge().fdb_ops.len(), fdb);
}

#[test]
fn test_scale_150_transmitted_pdu_carries_all_streams() {
    let mut h = scale_bridge();
    for idx in ids() {
        h.drive_talker(port_of(idx), talker(idx), JoinIn);
    }
    assert!(h.wait_for(Duration::from_secs(5), |h| {
        h.transmitted_talker_streams_and_max_size().0.len() >= 150
    }));
    let (streams, max_bytes) = h.transmitted_talker_streams_and_max_size();
    println!(
        "SCALETX distinctTransmittedStreams={}/150 maxPduBytes={max_bytes}",
        streams.len()
    );
    assert_eq!(
        streams.len(),
        150,
        "all 150 talkers must be serialized to the wire"
    );
}

#[test]
fn test_scale_150_re_declarations_do_not_duplicate_within_pdu() {
    let mut h = scale_bridge();
    for _ in 0..3 {
        for idx in ids() {
            h.drive_talker(port_of(idx), talker(idx), JoinIn);
        }
    }
    assert!(h.wait_for(Duration::from_secs(5), |h| {
        h.transmitted_talker_streams_and_max_size().0.len() >= 150
    }));
    let mut worst = 0;
    for (_, _, pdu) in h.msrp_tx() {
        let mut per_pdu: BTreeMap<MsrpStreamId, usize> = BTreeMap::new();
        for value in Harness::pdu_values(&pdu, &[TalkerAdvertise, TalkerFailed]) {
            if let Some(id) = value.stream_id() {
                *per_pdu.entry(id).or_default() += 1;
            }
        }
        worst = worst.max(per_pdu.values().copied().max().unwrap_or(0));
    }
    println!("SCALEDUP worstPerPduStreamCount={worst}");
    assert_eq!(
        worst, 1,
        "no streamID may be encoded twice within a single transmit PDU"
    );
}

/// 150 talkers whose IDs and destinations do not coalesce exceed one MRPDU: each frame fits
/// the MTU and parses alone, and together they carry every stream (10.8.2.8 c).
#[test]
fn test_scale_150_scattered_talkers_fragment_within_mtu() {
    let mut h = scale_bridge();
    let scattered = |idx: u64| {
        let mut value = talker(idx);
        if let MsrpValue::TalkerAdvertise(t) = &mut value {
            t.stream_id = sid(stream(3 * idx));
            t.data_frame_parameters.destination_address =
                Eui48::try_from(0x91E0_F000_0000 + 5 * idx).unwrap();
        }
        value
    };
    for idx in ids() {
        h.drive_talker(0, scattered(idx), JoinIn);
    }
    let on_port_1 = |h: &Harness| {
        h.msrp_tx()
            .into_iter()
            .filter(|(port, _, _)| port.0 == 1)
            .collect::<Vec<_>>()
    };
    let streams = |h: &Harness| {
        on_port_1(h)
            .iter()
            .flat_map(|(_, _, pdu)| Harness::pdu_values(pdu, &[TalkerAdvertise, TalkerFailed]))
            .filter_map(|value| value.stream_id())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert!(h.wait_for(Duration::from_secs(5), |h| streams(h).len() >= 150));
    let frames = on_port_1(&h);
    assert!(
        frames.len() > 1,
        "150 scattered talkers need several MRPDUs"
    );
    for (_, size, _) in &frames {
        assert!(*size <= 1500, "{size}-octet MRPDU exceeds the MTU");
    }
    let raw = h
        .bridge()
        .tx_packets
        .iter()
        .filter(|(p, _)| p.0 == 1)
        .count();
    assert_eq!(raw, frames.len(), "every frame parses on its own");
    let expected = ids().map(|idx| sid(stream(3 * idx))).collect();
    assert_eq!(streams(&h), expected);
}
