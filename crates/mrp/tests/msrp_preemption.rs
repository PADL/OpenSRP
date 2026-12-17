// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Admission with displacement (ProAV Bridge 9.1): termination, budgets and final states.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{Harness, TalkerSpec, advertise_with, mock_port, sid};
use mrp::AttributeEvent::{JoinIn, Lv};
use mrp::model::{AttributeFilter, PortId};
use mrp::msrp::cbs::calculate_bandwidth_used;
use mrp::msrp::{
    MsrpAttributeSubtype::{AskingFailed, Ready},
    MsrpAttributeType::{self, TalkerAdvertise, TalkerFailed},
    MsrpConfig, MsrpDomain, MsrpStreamId, MsrpTspec, MsrpValue, SrClassId, TsnFailureCode,
};
use mrp::{Eui48, Pcp};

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

/// A bridge over ports at `link_speed` kb/s, every peer in the SRP domain.
fn bridge(ids: &[u32], link_speed: u64) -> Harness {
    let ports = ids
        .iter()
        .map(|&id| {
            let mut port = mock_port(id);
            port.link_speed = link_speed;
            port
        })
        .collect();
    let mut h = Harness::msrp_with(
        ports,
        MsrpConfig::default(),
        false,
        common::config_timers(None, None),
        |_| {},
    );
    for &id in ids {
        drive_domains(&mut h, id);
    }
    h
}

fn stream(i: u64, frame: u16, frames: u16, rank: bool, priority: Pcp) -> MsrpValue {
    advertise_with(
        0x0001_0000_0000_0000 + i,
        TalkerSpec {
            dest: Eui48::try_from(0x91E0_F000_0000 + i).unwrap(),
            priority,
            rank,
            tspec: MsrpTspec {
                max_frame_size: frame,
                max_interval_frames: frames,
            },
            ..TalkerSpec::default()
        },
    )
}

fn id(i: u64) -> MsrpStreamId {
    sid(0x0001_0000_0000_0000 + i)
}

fn reserved(h: &Harness, port: u32) -> BTreeSet<MsrpStreamId> {
    h.msrp_state(port)
        .reservations()
        .iter()
        .filter(|(_, r)| r.reserving_talker().is_some())
        .map(|(id, _)| *id)
        .collect()
}

/// The last idle slope programmed per queue on a port.
fn idle_slopes(h: &Harness, port: u32) -> BTreeMap<u32, i64> {
    h.cbs_on(port).into_iter().collect()
}

/// Asserts each SR class within its cumulative deltaBandwidth (75% for A, A+B by default).
fn assert_within_budget(h: &Harness, port: u32, link_speed: u64) {
    let state = h.msrp_state(port);
    let mut used: BTreeMap<SrClassId, i64> = BTreeMap::new();
    for reservation in state.reservations().values() {
        let Some(talker) = reservation.reserving_talker() else {
            continue;
        };
        let priority = talker.priority_and_rank.data_frame_priority();
        let Some(class) = state.sr_class_for_priority(priority) else {
            continue;
        };
        let (_, kbps) = calculate_bandwidth_used(class, talker.tspec, false).unwrap();
        *used.entry(class).or_default() += kbps;
    }
    let a = used.get(&SrClassId::A).copied().unwrap_or(0);
    let b = used.get(&SrClassId::B).copied().unwrap_or(0);
    let limit = i64::try_from(link_speed).unwrap() * 75 / 100;
    assert!(a <= limit, "port {port}: class A {a} kb/s over {limit}");
    assert!(
        a + b <= limit,
        "port {port}: classes A+B {} kb/s over {limit}",
        a + b
    );
}

/// 75 class A 100-octet streams (9.152 Mb/s each, 686 Mb/s in all) fit in 750 Mb/s; counting
/// a reserved stream's own declared Advertise twice once spun the recompute forever.
#[test]
fn test_reserving_beyond_half_the_budget_terminates() {
    let mut h = bridge(&[0, 1], 1_000_000);
    for i in 1..=75 {
        h.drive_talker(0, stream(i, 100, 1, true, Pcp::Ca), JoinIn);
        h.drive_listener(1, id(i), JoinIn, Ready);
    }
    assert_eq!(reserved(&h, 1), (1..=75).map(id).collect());
    for i in 1..=75 {
        assert!(
            h.declared_talker_advertise(id(i), 1).is_some(),
            "stream {i}"
        );
    }
    assert_eq!(idle_slopes(&h, 1).get(&4), Some(&(75 * 9152)));
    assert_within_budget(&h, 1, 1_000_000);
}

/// 100 Mb/s: four 224-octet class A streams (17.088 Mb/s) fit in 75 Mb/s, a fifth does not.
#[test]
fn test_fifth_stream_on_100m_fails_insufficient_bandwidth() {
    let mut h = bridge(&[0, 1], 100_000);
    for i in 1..=5 {
        h.drive_talker(0, stream(i, 224, 1, true, Pcp::Ca), JoinIn);
        h.drive_listener(1, id(i), JoinIn, Ready);
    }
    assert_eq!(reserved(&h, 1), (1..=4).map(id).collect());
    for i in 1..=4 {
        assert!(
            h.declared_talker_advertise(id(i), 1).is_some(),
            "stream {i}"
        );
        assert_eq!(h.declared_listener_subtype(id(i), 0), Some(Ready));
    }
    assert_eq!(
        h.declared_talker_failure_code(id(5), 1),
        Some(TsnFailureCode::InsufficientBandwidth)
    );
    assert_eq!(h.declared_listener_subtype(id(5), 0), Some(AskingFailed));
    assert_eq!(idle_slopes(&h, 1).get(&4), Some(&(4 * 17_088)));
    assert_within_budget(&h, 1, 100_000);
}

/// Three 267 Mb/s streams from port 0, Listeners on two different ports: each port admits two,
/// so no stream displaces another however often they are re-planned.
#[test]
fn test_listeners_on_two_ports_over_subscribed_advertise_set() {
    let mut h = bridge(&[0, 1, 2], 1_000_000);
    for i in 1..=3 {
        h.drive_talker(0, stream(i, 1000, 4, false, Pcp::Ca), JoinIn);
    }
    h.drive_listener(1, id(2), JoinIn, Ready);
    h.drive_listener(2, id(3), JoinIn, Ready);
    h.recompute_stream(id(2));
    h.recompute_stream(id(3));
    assert_eq!(reserved(&h, 1), [id(2)].into());
    assert_eq!(reserved(&h, 2), [id(3)].into());
    // with one reservation, each other stream would still fit: all stay Advertise
    for port in 1..=2 {
        for i in 1..=3 {
            assert!(
                h.declared_talker_advertise(id(i), port).is_some(),
                "stream {i} port {port}"
            );
        }
    }
    // a second reservation on port 1 leaves no room for the third stream there
    h.drive_listener(1, id(1), JoinIn, Ready);
    assert_eq!(reserved(&h, 1), [id(1), id(2)].into());
    assert_eq!(
        h.declared_talker_failure_code(id(3), 1),
        Some(TsnFailureCode::InsufficientBandwidth)
    );
    assert!(h.declared_talker_advertise(id(3), 2).is_some());
    assert_eq!(reserved(&h, 2), [id(3)].into());
    // releasing it frees the bandwidth: the third stream is advertised again
    h.drive_listener(1, id(1), Lv, Ready);
    assert_eq!(reserved(&h, 1), [id(2)].into());
    assert!(h.declared_talker_advertise(id(3), 1).is_some());
    for port in 1..=2 {
        assert_within_budget(&h, port, 1_000_000);
    }
}

/// An Emergency stream displaces the youngest normal reservation (code 6); once it leaves,
/// the displaced stream reserves again.
#[test]
fn test_emergency_stream_displaces_and_restores() {
    let mut h = bridge(&[0, 1], 1_000_000);
    // two 267 Mb/s normal-rank streams reserve 534 of 750 Mb/s
    for i in 1..=2 {
        h.drive_talker(0, stream(i, 1000, 4, true, Pcp::Ca), JoinIn);
        h.drive_listener(1, id(i), JoinIn, Ready);
    }
    assert_eq!(reserved(&h, 1), [id(1), id(2)].into());
    h.drive_talker(0, stream(3, 1000, 4, false, Pcp::Ca), JoinIn);
    h.drive_listener(1, id(3), JoinIn, Ready);
    assert_eq!(reserved(&h, 1), [id(1), id(3)].into());
    assert_eq!(
        h.declared_talker_failure_code(id(2), 1),
        Some(TsnFailureCode::StreamPreemptedByHigherRank)
    );
    assert_within_budget(&h, 1, 1_000_000);
    h.drive_talker(0, stream(3, 1000, 4, false, Pcp::Ca), Lv);
    assert_eq!(reserved(&h, 1), [id(1), id(2)].into());
    assert!(h.declared_talker_advertise(id(2), 1).is_some());
}

/// Equal rank: a reservation outranks an unreserved stream, whatever their `StreamIDs`.
#[test]
fn test_reservation_outranks_lower_stream_id() {
    let mut h = bridge(&[0, 1], 1_000_000);
    // 534 Mb/s each: only one fits in 750 Mb/s
    for i in [2, 1] {
        h.drive_talker(0, stream(i, 1000, 8, true, Pcp::Ca), JoinIn);
    }
    h.drive_listener(1, id(2), JoinIn, Ready);
    assert_eq!(reserved(&h, 1), [id(2)].into());
    assert_eq!(
        h.declared_talker_failure_code(id(1), 1),
        Some(TsnFailureCode::InsufficientBandwidth),
        "the reserved stream is older than the unreserved one"
    );
}

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Every port's reservations and declared Talker and Listener attributes.
fn snapshot(h: &Harness, ports: u32) -> Vec<String> {
    let mut out = Vec::new();
    for port in 0..ports {
        out.push(format!("{port}: {:?}", h.msrp_state(port).reservations()));
        let participant = h.msrp_participant(port).unwrap();
        for t in [TalkerAdvertise, TalkerFailed, MsrpAttributeType::Listener] {
            for a in participant.attributes_matching(t.into(), &AttributeFilter::Any) {
                if a.is_declared() {
                    out.push(format!("{port}: {:?} {:?}", a.subtype(), a.value()));
                }
            }
        }
    }
    out
}

/// Random Talker and Listener joins and leaves at random sizes on 2-4 ports always settle,
/// keep every port within its class budgets, and a further recompute changes nothing.
#[test]
fn test_random_joins_and_leaves_terminate_within_budget_and_idempotent() {
    const LINK: u64 = 100_000;
    let frames = [64, 224, 500, 1000, 1500];
    for seed in 1..=40u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let ports = 2 + u32::try_from(rng.below(3)).unwrap();
        let ids: Vec<u32> = (0..ports).collect();
        let mut h = bridge(&ids, LINK);
        let mut talkers: BTreeMap<u64, (u32, MsrpValue)> = BTreeMap::new();
        for _ in 0..60 {
            let i = 1 + rng.below(8);
            let port = u32::try_from(rng.below(u64::from(ports))).unwrap();
            match rng.below(4) {
                0 => {
                    let frame = frames[usize::try_from(rng.below(5)).unwrap()];
                    let count = 1 + u16::try_from(rng.below(2)).unwrap();
                    let rank = rng.below(4) != 0;
                    let pcp = if rng.below(3) == 0 { Pcp::Ee } else { Pcp::Ca };
                    if let Some((at, value)) = talkers.remove(&i) {
                        h.drive_talker(at, value, Lv);
                    }
                    let value = stream(i, frame, count, rank, pcp);
                    h.drive_talker(port, value, JoinIn);
                    talkers.insert(i, (port, value));
                }
                1 => {
                    if let Some((at, value)) = talkers.remove(&i) {
                        h.drive_talker(at, value, Lv);
                    }
                }
                2 => h.drive_listener(port, id(i), JoinIn, Ready),
                _ => h.drive_listener(port, id(i), Lv, Ready),
            }
            h.advance_ms(rng.below(50));
            for port in 0..ports {
                assert_within_budget(&h, port, LINK);
            }
        }
        h.advance_ms(2000);
        let before = snapshot(&h, ports);
        let cbs = h.bridge().cbs.len();
        let fdb = h.bridge().fdb_ops.len();
        for i in 1..=8 {
            h.recompute_stream(id(i));
        }
        assert_eq!(
            snapshot(&h, ports),
            before,
            "seed {seed}: recompute changed state"
        );
        assert_eq!(
            h.bridge().cbs.len(),
            cbs,
            "seed {seed}: shaper reprogrammed"
        );
        assert_eq!(
            h.bridge().fdb_ops.len(),
            fdb,
            "seed {seed}: entries reprogrammed"
        );
        let _ = PortId(0);
    }
}

/// Port 1 at `link_speed`, ports 0 and 2 at 1 Gb/s, every peer in the domain.
fn bridge_with(config: MsrpConfig, link_speed: u64) -> Harness {
    let mut ports: Vec<_> = (0..3).map(mock_port).collect();
    ports[1].link_speed = link_speed;
    let mut h = Harness::msrp_with(
        ports,
        config,
        false,
        common::config_timers(None, None),
        |_| {},
    );
    for port in 0..3 {
        drive_domains(&mut h, port);
    }
    h
}

/// Exactly filling 75% is admissible (35.2.4.2); one kb/s less link is not.
#[test]
fn test_exact_fill_is_admitted() {
    // 2 x 836-octet frames per 125 us: 64 x 2 x 879 = 112512 kb/s = 75% of 150016 kb/s
    for (link_speed, admitted) in [(150_016, true), (150_015, false)] {
        let mut h = bridge_with(MsrpConfig::default(), link_speed);
        h.drive_talker(0, stream(1, 836, 2, true, Pcp::Ca), JoinIn);
        h.drive_listener(1, id(1), JoinIn, Ready);
        assert_eq!(reserved(&h, 1).contains(&id(1)), admitted, "{link_speed}");
        let code = h.declared_talker_failure_code(id(1), 1);
        assert_eq!(code.is_none(), admitted, "{link_speed}");
    }
}

/// Table 35-6 has no code for `MaxIntervalFrames` 0: it fails as insufficient resources.
#[test]
fn test_zero_max_interval_frames_fails() {
    let mut h = bridge_with(MsrpConfig::default(), 1_000_000);
    h.drive_talker(0, stream(1, 100, 0, true, Pcp::Ca), JoinIn);
    h.drive_listener(1, id(1), JoinIn, Ready);
    assert_eq!(
        h.declared_talker_failure_code(id(1), 1),
        Some(TsnFailureCode::InsufficientBridgeResources)
    );
    assert!(reserved(&h, 1).is_empty());
}

/// Fan-in: once the configured number of ports register a Listener, admission fails (code 15).
#[test]
fn test_fan_in_limit() {
    let config = MsrpConfig {
        max_fan_in_ports: 2,
        ..MsrpConfig::default()
    };
    let mut h = bridge_with(config, 1_000_000);
    h.drive_talker(0, stream(1, 100, 1, true, Pcp::Ca), JoinIn);
    h.drive_listener(1, id(1), JoinIn, Ready);
    assert!(reserved(&h, 1).contains(&id(1)));
    h.drive_listener(2, id(1), JoinIn, Ready);
    for port in 1..=2 {
        assert_eq!(
            h.declared_talker_failure_code(id(1), port),
            Some(TsnFailureCode::FanInPortLimitReached),
            "port {port}"
        );
        assert!(reserved(&h, port).is_empty());
    }
}

/// The bound Talker prefers a registered Advertise to a Failed on a lower port.
#[test]
fn test_bound_talker_prefers_advertise() {
    let mut h = Harness::msrp_with(
        (0..4).map(mock_port).collect(),
        MsrpConfig::default(),
        false,
        common::config_timers(None, None),
        |_| {},
    );
    for port in 0..4 {
        drive_domains(&mut h, port);
    }
    let MsrpValue::TalkerAdvertise(talker) = stream(1, 100, 1, true, Pcp::Ca) else {
        unreachable!()
    };
    let failure = mrp::msrp::MsrpFailure {
        system_id: mrp::msrp::MsrpSystemId(0x1234),
        failure_code: TsnFailureCode::InsufficientBandwidth,
    };
    h.drive_talker(0, MsrpValue::TalkerFailed(talker, failure), JoinIn);
    h.drive_talker(2, MsrpValue::TalkerAdvertise(talker), JoinIn);
    assert!(h.declared_talker_advertise(id(1), 1).is_some());
    assert!(h.declared_talker_advertise(id(1), 3).is_some());
    h.drive_listener(1, id(1), JoinIn, Ready);
    assert_eq!(h.declared_listener_subtype(id(1), 2), Some(Ready));
    assert_eq!(h.declared_listener_subtype(id(1), 0), None);
}

/// Talker pruning (35.2.4.3.4): no Talker out a port without an MMRP registration for its
/// destination.
#[test]
fn test_talker_pruning_follows_mmrp_registrations() {
    let config = MsrpConfig {
        talker_pruning: true,
        ..MsrpConfig::default()
    };
    let mut h = Harness::new(common::config_timers(None, None));
    h.controller
        .enable_mmrp(mrp::mmrp::MmrpApplication)
        .unwrap();
    h.controller
        .enable_msrp(mrp::msrp::MsrpApplication::new(config))
        .unwrap();
    h.add_ports((0..3).map(mock_port).collect());
    for port in 0..3 {
        drive_domains(&mut h, port);
    }
    let value = stream(1, 100, 1, true, Pcp::Ca);
    let mac = value
        .as_talker()
        .unwrap()
        .data_frame_parameters
        .destination_address;
    h.drive_mmrp(2, mrp::mmrp::MmrpValue::Mac(mac), JoinIn);
    h.drive_talker(0, value, JoinIn);
    assert!(!h.is_declared(TalkerAdvertise, id(1), 1), "pruned");
    assert!(h.is_declared(TalkerAdvertise, id(1), 2));
}
