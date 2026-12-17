// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: STP role (Flush!/Re-declare!) and
// controller application registration tests. The role is fed in, not polled.

mod common;

use std::time::Duration;

use common::{Harness, config, mock_port, with_stp};
use mrp::AttributeEvent::JoinIn;
use mrp::model::{MrpError, RegistrarState, StpPortRole, StpPortState, StpPortStatus};
use mrp::mvrp::MvrpApplication;

fn status(role: StpPortRole, state: StpPortState) -> StpPortStatus {
    StpPortStatus { role, state }
}

/// Swift: an MVRP controller with port 0 added via the controller, STP role `role`.
fn stp_harness(role: StpPortRole, timers: mrp::model::TimerConfiguration) -> Harness {
    let mut h = Harness::new(timers);
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    h.add_ports(vec![mock_port(0)]);
    h.set_stp(0, status(role, StpPortState::Forwarding));
    h.drive_mvrp(0, 100, JoinIn);
    assert!(h.wait(|h| h.vlan_registrar_state(100, 0) == Some(RegistrarState::In)));
    h
}

fn registrar(h: &Harness) -> Option<RegistrarState> {
    h.vlan_registrar_state(100, 0)
}

// the port event (state change to Listening) alone does not Re-declare!; the role change does
#[test]
fn test_redeclare_on_designated_to_root_role_change() {
    let mut h = stp_harness(StpPortRole::Designated, config(None, None));
    h.update_port(with_stp(mock_port(0), Some(StpPortState::Listening)));
    h.set_stp(0, status(StpPortRole::Designated, StpPortState::Listening));
    assert_eq!(registrar(&h), Some(RegistrarState::In));
    h.set_stp(0, status(StpPortRole::Root, StpPortState::Listening));
    assert_eq!(registrar(&h), Some(RegistrarState::Lv));
}

// the role alone changes: an unchanged port and state, then Designated -> Root
#[test]
fn test_redeclare_on_pure_designated_to_root_role_change() {
    let mut h = stp_harness(StpPortRole::Designated, config(None, None));
    h.update_port(mock_port(0));
    h.set_stp(0, status(StpPortRole::Designated, StpPortState::Forwarding));
    assert_eq!(registrar(&h), Some(RegistrarState::In));
    h.set_stp(0, status(StpPortRole::Root, StpPortState::Forwarding));
    assert_eq!(registrar(&h), Some(RegistrarState::Lv));
}

// no port event at all; the Re-declared registration then ages out after LeaveTime
#[test]
fn test_redeclare_on_role_change_without_port_event() {
    let mut h = stp_harness(
        StpPortRole::Designated,
        config(Some(Duration::from_secs(1)), Some(Duration::ZERO)),
    );
    h.set_stp(0, status(StpPortRole::Root, StpPortState::Forwarding));
    assert_eq!(registrar(&h), Some(RegistrarState::Lv));
    h.advance(Duration::from_millis(1001));
    assert_eq!(registrar(&h), None, "the Re-declared registration ages out");
}

// 10.7.5.3: Designated -> Alternate is also Re-declare!
#[test]
fn redeclare_on_designated_to_alternate_role_change() {
    let mut h = stp_harness(StpPortRole::Designated, config(None, None));
    h.set_stp(0, status(StpPortRole::Alternate, StpPortState::Blocking));
    assert_eq!(registrar(&h), Some(RegistrarState::Lv));
}

// 10.7.5.2: Root -> Designated is Flush!: deregistered at once, the entry removed
#[test]
fn flush_on_root_to_designated_role_change() {
    let mut h = stp_harness(StpPortRole::Root, config(None, None));
    h.set_stp(0, status(StpPortRole::Designated, StpPortState::Forwarding));
    assert!(!h.is_vlan_registered(100, 0));
    assert!(
        h.bridge()
            .vlan_deregister
            .contains(&(mrp::Vlan(100), mrp::model::PortId(0)))
    );
}

// transitions neither into nor out of Designated (from Root/Alternate) do nothing
#[test]
fn no_flush_or_redeclare_on_other_role_changes() {
    let mut h = stp_harness(StpPortRole::Root, config(None, None));
    for role in [
        StpPortRole::Alternate,
        StpPortRole::Backup,
        StpPortRole::Designated,
    ] {
        h.set_stp(0, status(StpPortRole::Disabled, StpPortState::Disabled));
        h.set_stp(0, status(role, StpPortState::Forwarding));
        assert_eq!(registrar(&h), Some(RegistrarState::In), "{role:?}");
    }
    h.set_stp(0, status(StpPortRole::Designated, StpPortState::Learning));
    assert_eq!(registrar(&h), Some(RegistrarState::In), "Designated again");
}

#[test]
fn test_benign_port_update_does_not_redeclare() {
    let mut h = stp_harness(StpPortRole::Designated, config(None, None));
    h.update_port(with_stp(mock_port(0), Some(StpPortState::Learning)));
    h.advance_ms(200);
    assert_eq!(h.vlan_registrar_state(100, 0), Some(RegistrarState::In));
}

#[test]
fn test_flush_on_alternate_to_designated_role_change() {
    let mut h = stp_harness(StpPortRole::Alternate, config(None, None));
    h.set_stp(0, status(StpPortRole::Designated, StpPortState::Forwarding));
    h.update_port(mock_port(0));
    assert_eq!(registrar(&h), None, "Flush! deregisters at once");
}

#[test]
fn test_no_flush_on_link_flap_recovery_to_designated() {
    let mut h = stp_harness(StpPortRole::Designated, config(None, None));
    h.set_stp(0, status(StpPortRole::Disabled, StpPortState::Disabled));
    h.update_port(mock_port(0));
    h.set_stp(0, status(StpPortRole::Designated, StpPortState::Forwarding));
    h.update_port(mock_port(0));
    h.advance_ms(200);
    assert_eq!(h.vlan_registrar_state(100, 0), Some(RegistrarState::In));
}

#[test]
fn test_deregister_application_succeeds_for_registered_app() {
    let mut h = Harness::new(config(None, None));
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    assert!(h.controller.disable_mvrp().is_ok());
    assert!(matches!(
        h.controller.disable_mvrp(),
        Err(MrpError::UnknownApplication)
    ));
}
