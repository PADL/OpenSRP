// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: the stream's destination reservation entries,
// including the ingress admission entry on the Talker's port (--configure-ingress-mdb).

mod common;

use std::collections::BTreeSet;

use common::{Harness, STREAM_DEST, advertise, config_timers, mock_port, sid};
use mrp::AttributeEvent::{JoinIn, Lv};
use mrp::model::PortId;
use mrp::msrp::{MsrpAttributeSubtype::Ready, MsrpConfig, ReservationRole};

fn ingress_config() -> MsrpConfig {
    MsrpConfig {
        ingress_admission: true,
        ..MsrpConfig::default()
    }
}

fn ingress(ids: &[u32]) -> Harness {
    Harness::recompute_msrp_with(ids, ingress_config(), None, |_| {})
}

fn ports(ids: &[u32]) -> BTreeSet<PortId> {
    ids.iter().copied().map(PortId).collect()
}

fn members(h: &Harness) -> BTreeSet<PortId> {
    h.bridge().fdb_members(STREAM_DEST)
}

#[test]
fn test_recompute_ingress_mdb_entry_on_talker_port() {
    let mut h = ingress(&[0, 1]);
    let s = 0x0001_0000_0000_00A0;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    let has = |h: &Harness, port| {
        h.bridge()
            .fdb_register
            .iter()
            .any(|(mac, _, p)| *mac == STREAM_DEST && p.contains(&PortId(port)))
    };
    assert!(
        h.wait(|h| has(h, 0)),
        "talker ingress port (0) should get an admission MDB entry"
    );
    assert!(
        has(&h, 1),
        "listener egress port (1) should still get its reservation entry"
    );
    assert!(h.bridge().stream_reservations.iter().any(|(_, role, p)| {
        *role == ReservationRole::IngressAdmission && p.contains(&PortId(0))
    }));
}

#[test]
fn test_recompute_no_mdb_until_stream_vlan_present() {
    let ports = vec![
        common::mock_port_with(0, None, &[], &[]),
        common::mock_port_with(1, None, &[], &[]),
    ];
    let mut h = Harness::msrp_with(
        ports,
        ingress_config(),
        true,
        config_timers(None, Some(std::time::Duration::ZERO)),
        |_| {},
    );
    let s = 0x0001_0000_0000_00B0;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| !h.cbs_on(1).is_empty()),
        "the listener reservation should still run with the VLAN absent"
    );
    assert!(
        !h.bridge()
            .fdb_register
            .iter()
            .any(|(mac, _, _)| *mac == STREAM_DEST),
        "no MDB entry may install while the stream VLAN is absent from the ports"
    );
}

/// The stream's VLAN reaching the ports later installs the entries; an unrelated VLAN change
/// re-plans nothing, and the VLAN leaving the Listener's port releases its entry there.
#[test]
fn test_stream_vlan_membership_changes_replan_only_its_streams() {
    let mut h = Harness::msrp_with(
        vec![
            common::mock_port_with(0, None, &[], &[]),
            common::mock_port_with(1, None, &[], &[]),
        ],
        MsrpConfig::default(),
        true,
        config_timers(None, Some(std::time::Duration::ZERO)),
        |_| {},
    );
    let s = 0x0001_0000_0000_00B2;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(members(&h).is_empty());
    let plans = common::recompute_count();
    h.update_port(common::mock_port_with(1, None, &[7], &[]));
    assert_eq!(common::recompute_count(), plans, "VLAN 7 carries no stream");
    h.update_port(common::mock_port_with(1, None, &[2, 7], &[]));
    assert_eq!(members(&h), ports(&[1]));
    h.update_port(common::mock_port_with(1, None, &[7], &[]));
    assert!(members(&h).is_empty());
}

#[test]
fn test_recompute_mdb_offload_is_idempotent() {
    let mut h = ingress(&[0, 1]);
    let s = 0x0001_0000_0000_00B1;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| members(h) == ports(&[0, 1])));
    let count = |list: &[(mrp::Eui48, Option<mrp::Vlan>, BTreeSet<PortId>)]| {
        list.iter()
            .filter(|(mac, _, p)| *mac == STREAM_DEST && p.contains(&PortId(0)))
            .count()
    };
    assert_eq!(
        count(&h.bridge().fdb_register),
        1,
        "the ingress entry is registered once; recompute is idempotent"
    );
    assert_eq!(
        count(&h.bridge().fdb_deregister),
        0,
        "a later recompute must not churn the offloaded entry"
    );
}

#[test]
fn test_recompute_ingress_mdb_withheld_without_listener() {
    let mut h = ingress(&[0, 1]);
    let s = 0x0001_0000_0000_00A1;
    h.drive_talker(0, advertise(s), JoinIn);
    h.advance_ms(200);
    assert!(
        members(&h).is_empty(),
        "no ingress-admission entry may exist for a Talker with no reserved Listener"
    );
}

#[test]
fn test_recompute_no_ingress_mdb_entry_when_disabled() {
    let mut h = Harness::recompute_msrp(&[0, 1]);
    let s = 0x0001_0000_0000_00A2;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    assert!(
        !h.fdb_registered_on(0),
        "no ingress MDB entry may be installed on the talker port when the flag is off"
    );
}

#[test]
fn test_recompute_ingress_mdb_removed_when_last_listener_leaves() {
    let mut h = ingress(&[0, 1]);
    let s = 0x0001_0000_0000_00A3;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| members(h).contains(&PortId(0))),
        "precondition: reserved stream installs the ingress entry (port 0)"
    );
    h.drive_listener(1, sid(s), Lv, Ready);
    assert!(
        h.wait(|h| members(h).is_empty()),
        "the last Listener leaving must tear down the whole group entry, ingress port included"
    );
}

#[test]
fn test_recompute_no_ingress_mdb_on_shared_talker_port() {
    let mut shared = mock_port(0);
    shared.is_point_to_point = false;
    let config = MsrpConfig {
        force_avb_capable: true,
        ..ingress_config()
    };
    let mut h = Harness::msrp_with(
        vec![shared, mock_port(1)],
        config,
        true,
        config_timers(None, Some(std::time::Duration::ZERO)),
        |_| {},
    );
    let s = 0x0001_0000_0000_00A4;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(1, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| h.fdb_registered_on(1)));
    assert!(
        !h.fdb_registered_on(0),
        "no ingress MDB entry may be installed on a non-point-to-point talker port"
    );
}

#[test]
fn test_recompute_ingress_mdb_follows_talker_relocation_keeping_fixed_listener() {
    let mut h = ingress(&[0, 1, 2]);
    let s = 0x0001_0000_0000_00A5;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(2, sid(s), JoinIn, Ready);
    assert!(
        h.wait(|h| members(h) == ports(&[0, 2])),
        "group should converge to {{ingress 0, egress 2}}; got {:?}",
        members(&h)
    );
    // make-before-break, as in a ring
    h.drive_talker(1, advertise(s), JoinIn);
    h.drive_talker(0, advertise(s), Lv);
    assert!(
        h.wait(|h| members(h) == ports(&[1, 2])),
        "ingress must follow the Talker to port 1, egress 2 kept; got {:?}",
        members(&h)
    );
    assert!(
        !h.bridge()
            .fdb_deregister
            .iter()
            .any(|(mac, _, p)| *mac == STREAM_DEST && p.contains(&PortId(2))),
        "the fixed Listener's egress entry (port 2) must not be torn down by the relocation"
    );
}

#[test]
fn test_recompute_ingress_mdb_union_of_multiple_listeners() {
    let mut h = ingress(&[0, 1, 2, 3]);
    let s = 0x0001_0000_0000_00A6;
    h.drive_talker(0, advertise(s), JoinIn);
    for port in [1, 2, 3] {
        h.drive_listener(port, sid(s), JoinIn, Ready);
    }
    assert!(
        h.wait(|h| members(h) == ports(&[0, 1, 2, 3])),
        "group should be ingress 0 + listeners 1,2,3; got {:?}",
        members(&h)
    );
    h.drive_listener(2, sid(s), Lv, Ready);
    assert!(
        h.wait(|h| members(h) == ports(&[0, 1, 3])),
        "only the departed Listener (port 2) should be pruned; got {:?}",
        members(&h)
    );
}

#[test]
fn test_recompute_ingress_mdb_torn_down_on_talker_leave_and_rebuilt() {
    let mut h = ingress(&[0, 1, 2]);
    let s = 0x0001_0000_0000_00A7;
    h.drive_talker(0, advertise(s), JoinIn);
    h.drive_listener(2, sid(s), JoinIn, Ready);
    assert!(h.wait(|h| members(h) == ports(&[0, 2])));
    h.drive_talker(0, advertise(s), Lv);
    assert!(
        h.wait(|h| members(h).is_empty()),
        "talker leave must tear the whole group down"
    );
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| members(h) == ports(&[0, 2])),
        "re-declaring the Talker must rebuild the group; got {:?}",
        members(&h)
    );
}
