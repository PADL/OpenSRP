// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! A populated mock controller for the REST tests, the socket server tests and the
//! `rest_mock` example; it reuses the core's test harness by path.

#![allow(dead_code, reason = "each including crate uses a different part")]

#[path = "../../../mrp/tests/common/mod.rs"]
pub mod common;

use std::time::Duration;

use mrp::mmrp::{MmrpApplication, MmrpValue};
use mrp::msrp::{
    MsrpApplication, MsrpAttributeSubtype, MsrpConfig, MsrpDomain, MsrpValue, SrClassId,
    TsnFailureCode,
};
use mrp::mvrp::MvrpApplication;
use mrp::{AttributeEvent, Eui48, Pcp};

pub use common::{Harness, advertise, advertise_with, config_timers, mock_port, talker_failed};

pub const MAC: Eui48 = Eui48([0x91, 0xE0, 0xF0, 0x00, 0xFE, 0x01]);

pub fn domain(sr_class_id: SrClassId, priority: Pcp) -> MsrpValue {
    MsrpValue::Domain(MsrpDomain {
        sr_class_id,
        sr_class_priority: priority,
        sr_class_vid: 2,
    })
}

/// Three bridge ports running MMRP, MVRP and MSRP, nothing registered.
#[must_use]
pub fn bridge() -> Harness {
    bridge_at(1_000_000)
}

/// `bridge` with ports at a link speed in kbit/s.
#[must_use]
pub fn bridge_at(link_speed: u64) -> Harness {
    let mut h = Harness::new(config_timers(None, Some(Duration::ZERO)));
    h.controller.enable_mmrp(MmrpApplication).unwrap();
    h.controller
        .enable_mvrp(MvrpApplication::new([].into(), false))
        .unwrap();
    h.controller
        .enable_msrp(MsrpApplication::new(MsrpConfig::default()))
        .unwrap();
    h.add_ports(
        (1..=3)
            .map(|id| {
                let mut port = mock_port(id);
                port.link_speed = link_speed;
                port
            })
            .collect(),
    );
    h.advance_ms(100);
    h
}

/// Peers on ports 1 and 2 declare matching class A and B Domains.
pub fn peer_domains(h: &mut Harness) {
    for port in [1, 2] {
        h.drive_talker(port, domain(SrClassId::A, Pcp::Ca), AttributeEvent::JoinIn);
        h.drive_talker(port, domain(SrClassId::B, Pcp::Ee), AttributeEvent::JoinIn);
    }
}

/// Every peer declaration of `populated`, re-sent as a live peer would.
fn declare_peers(h: &mut Harness) {
    peer_domains(h);
    h.drive_mvrp(1, 2, AttributeEvent::JoinIn);
    h.drive_mmrp(1, MmrpValue::Mac(MAC), AttributeEvent::JoinIn);
    h.drive_talker(1, advertise(1), AttributeEvent::JoinIn);
    h.drive_listener(
        2,
        common::sid(1),
        AttributeEvent::JoinIn,
        MsrpAttributeSubtype::Ready,
    );
    h.drive_talker(
        3,
        talker_failed(2, TsnFailureCode::InsufficientBandwidth),
        AttributeEvent::JoinIn,
    );
}

/// A talker on port 1 (stream 1), a Ready listener on port 2, a Failed talker on port 3
/// (stream 2), a VLAN and a MAC registered on port 1; peers keep declaring for 65 s.
#[must_use]
pub fn populated() -> Harness {
    let mut h = bridge();
    for _ in 0..66 {
        declare_peers(&mut h);
        h.advance(Duration::from_secs(1));
    }
    h
}

/// `count` class A talkers on port 1, each with a Ready listener on port 2; the 10 Gb/s
/// links admit them all.
#[must_use]
pub fn scaled(count: u64) -> Harness {
    let mut h = bridge_at(10_000_000);
    peer_domains(&mut h);
    let spec = common::TalkerSpec::default();
    for stream in 1..=count {
        let spec = common::TalkerSpec {
            dest: Eui48::try_from(0x91E0_F000_0000 + stream).unwrap(),
            ..spec
        };
        h.drive_talker(1, advertise_with(stream, spec), AttributeEvent::JoinIn);
    }
    h.advance_ms(500);
    for stream in 1..=count {
        h.drive_listener(
            2,
            common::sid(stream),
            AttributeEvent::JoinIn,
            MsrpAttributeSubtype::Ready,
        );
    }
    h.advance_ms(500);
    h
}
