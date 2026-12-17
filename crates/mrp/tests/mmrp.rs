// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: MMRP indication-path tests.

mod common;

use std::time::Duration;

use common::{BASE, Harness, mock_port, with_stp};
use mrp::AttributeEvent::{JoinIn, Lv};
use mrp::log::Level;
use mrp::mmrp::{Mmrp, MmrpAttributeType, MmrpServiceRequirement, MmrpValue};
use mrp::model::{PortId, StpPortState};
use mrp::{Eui48, LeaveAllEvent, Message, Mrpdu, VectorAttribute};

fn mmrp(ids: &[u32]) -> Harness {
    Harness::mmrp(ids.iter().map(|&id| mock_port(id)).collect())
}

#[test]
fn test_mmrp_join_indication_registers_group_address() {
    let mut h = mmrp(&[0, 1]);
    let group = Eui48([0x01, 0x00, 0x5E, 0x00, 0x00, 0x01]);
    h.drive_mmrp(0, MmrpValue::Mac(group), JoinIn);
    assert!(h.wait(|h| {
        h.bridge()
            .fdb_register
            .iter()
            .any(|(mac, ..)| *mac == group)
    }));
}

#[test]
fn test_mmrp_join_propagated_to_other_ports() {
    let mut h = mmrp(&[0, 1]);
    let group = Eui48([0x01, 0x00, 0x5E, 0x00, 0x00, 0x03]);
    h.drive_mmrp(0, MmrpValue::Mac(group), JoinIn);
    assert!(h.wait(|h| h.is_mmrp_mac_declared(group, 1)));
    assert!(
        !h.is_mmrp_mac_declared(group, 0),
        "MAP must not echo to the registering port"
    );
}

#[test]
fn test_mmrp_leave_indication_deregisters_group_address() {
    let mut h = mmrp(&[0]);
    let group = Eui48([0x01, 0x00, 0x5E, 0x00, 0x00, 0x02]);
    h.drive_mmrp(0, MmrpValue::Mac(group), JoinIn);
    assert!(h.wait(|h| {
        h.bridge()
            .fdb_register
            .iter()
            .any(|(mac, ..)| *mac == group)
    }));
    h.drive_mmrp(0, MmrpValue::Mac(group), Lv);
    assert!(h.wait_for(Duration::from_secs(5), |h| {
        h.bridge()
            .fdb_deregister
            .iter()
            .any(|(mac, ..)| *mac == group)
    }));
}

/// A two-value vector whose second value overruns 48 bits registers only its first value.
#[test]
fn test_mmrp_rx_of_overflowing_vector_registers_only_first_value() {
    let mut h = mmrp(&[0]);
    let max = MmrpValue::Mac(Eui48([0xFF; 6]));
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MmrpAttributeType::Mac.into(),
            vec![VectorAttribute::new(
                LeaveAllEvent::NullLeaveAllEvent,
                max,
                &[JoinIn, JoinIn],
            )],
        )],
    );
    h.rx_pdu(&Mmrp, 0, &pdu);
    h.advance_ms(100);
    let participant = h
        .controller
        .mmrp()
        .unwrap()
        .participants
        .get(BASE, PortId(0));
    let registered: Vec<MmrpValue> = participant
        .unwrap()
        .attributes()
        .filter(|a| a.is_registered())
        .map(|a| *a.value())
        .collect();
    assert_eq!(registered, [max]);
}

// a ServiceRequirement vector with NumberOfValues > 256 must not panic expanding its values
#[test]
fn test_mmrp_service_requirement_long_vector_does_not_trap() {
    let mut h = mmrp(&[0]);
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MmrpAttributeType::ServiceRequirement.into(),
            vec![VectorAttribute::new(
                LeaveAllEvent::NullLeaveAllEvent,
                MmrpValue::ServiceRequirement(MmrpServiceRequirement::AllUnregisteredGroups),
                &[JoinIn; 300],
            )],
        )],
    );
    h.rx_pdu(&Mmrp, 0, &pdu);
    h.advance_ms(100);
    // only the in-range first value registers; the out-of-range rest are skipped
    let registered: Vec<_> = h
        .bridge()
        .service_requirements
        .iter()
        .map(|(register, requirement, _)| (*register, *requirement))
        .collect();
    assert_eq!(
        registered,
        [(true, MmrpServiceRequirement::AllUnregisteredGroups)]
    );
}

fn is_declared(h: &Harness, value: MmrpValue, port: u32) -> bool {
    h.controller
        .mmrp()
        .and_then(|app| app.participants.get(BASE, PortId(port)))
        .is_some_and(|p| {
            p.attributes()
                .any(|a| a.is_declared() && *a.value() == value)
        })
}

// 10.3: MAP propagates a Join neither to nor from a non-Forwarding port
#[test]
fn join_not_propagated_to_or_from_blocked_port() {
    let blocked = with_stp(mock_port(2), Some(StpPortState::Blocking));
    let mut h = Harness::mmrp(vec![mock_port(0), mock_port(1), blocked]);
    let (a, b) = (
        MmrpValue::Mac(Eui48([0x01, 0x00, 0x5E, 0x00, 0x00, 0x0A])),
        MmrpValue::Mac(Eui48([0x01, 0x00, 0x5E, 0x00, 0x00, 0x0B])),
    );
    h.drive_mmrp(0, a, JoinIn);
    h.advance_ms(500);
    assert!(is_declared(&h, a, 1));
    assert!(!is_declared(&h, a, 2), "declared out a blocked port");
    h.drive_mmrp(2, b, JoinIn);
    h.advance_ms(500);
    assert!(!is_declared(&h, b, 0) && !is_declared(&h, b, 1));
}

// a failed service requirement registration is logged and not propagated (10.12.2.3)
#[test]
fn service_requirement_registration_failure_is_not_propagated() {
    let mut h = mmrp(&[0, 1]);
    let all = MmrpValue::ServiceRequirement(MmrpServiceRequirement::AllGroups);
    let vector = |value, event| {
        Mrpdu::new(
            0,
            vec![Message::new(
                MmrpAttributeType::ServiceRequirement.into(),
                vec![VectorAttribute::new(
                    LeaveAllEvent::NullLeaveAllEvent,
                    value,
                    &[event],
                )],
            )],
        )
    };
    h.bridge_mut()
        .fail_service_requirement
        .insert(MmrpServiceRequirement::AllGroups);
    let errors = common::log_count(Level::Error);
    h.rx_pdu(&Mmrp, 0, &vector(all, JoinIn));
    h.advance_ms(100);
    assert!(common::log_count(Level::Error) > errors);
    assert!(h.bridge().service_requirements.is_empty());
    assert!(!is_declared(&h, all, 1));
    // the registration stands, so the next Join (a fresh Registrar edge) is the retry
    h.bridge_mut().fail_service_requirement.clear();
    h.rx_pdu(&Mmrp, 0, &vector(all, Lv));
    h.advance_ms(1100);
    h.rx_pdu(&Mmrp, 0, &vector(all, JoinIn));
    h.advance_ms(100);
    let registered = h.bridge().service_requirements.iter().filter(|r| r.0);
    assert_eq!(registered.count(), 1);
    assert!(is_declared(&h, all, 1));
}
