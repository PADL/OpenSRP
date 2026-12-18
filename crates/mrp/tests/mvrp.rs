// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: MVRP indication paths, static VLANs,
// LeaveAll/periodic, and the 10.3 Forwarding-set tests.

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{BASE, Harness, PEER_MAC, config, mock_port, mock_port_with, with_stp};
use mrp::log::Level;
use mrp::model::{
    ApplicationHooks, Indication, IndicationKind, PortId, RegistrarState, StpPortState,
    TimerConfiguration,
};
use mrp::mvrp::{MVRP_VID_ATTRIBUTE_TYPE, Mvrp, MvrpApplication};
use mrp::{
    ApplicationCodec,
    AttributeEvent::{In, JoinIn, Lv, New},
    CodecError, Eui48, EventSource, LeaveAllEvent, Message, Mrpdu, VectorAttribute, Vlan,
};

fn ports(ids: &[u32]) -> Vec<mrp::model::Port> {
    ids.iter().map(|&id| mock_port(id)).collect()
}

fn mvrp(ids: &[u32]) -> Harness {
    Harness::mvrp(ports(ids), &[], false)
}

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

#[test]
fn test_reserved_attribute_event_does_not_trap_debug_log() {
    let mut h = mvrp(&[0]);
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MVRP_VID_ATTRIBUTE_TYPE,
            vec![VectorAttribute::new(
                LeaveAllEvent::NullLeaveAllEvent,
                Vlan(1),
                &[JoinIn],
            )],
        )],
    );
    let mut bytes = pdu.to_bytes(&Mvrp);
    let tpe = bytes.len() - 5;
    assert_eq!(
        bytes[tpe], 0x24,
        "layout sanity: JoinIn ThreePackedEvents octet"
    );
    bytes[tpe] = 0xFF;
    let parsed = Mrpdu::from_bytes(&bytes, &Mvrp).unwrap();
    assert_eq!(
        parsed.messages[0].attribute_list[0].attribute_events(),
        Err(CodecError::UnknownAttributeEvent)
    );
    // rx debug-logs the PDU, then discards the vector with an error and registers nothing
    let packet = BASE.packet(
        mrp::CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS,
        PEER_MAC,
        mrp::mvrp::MVRP_ETHER_TYPE,
        bytes,
    );
    let logged = common::log_count(Level::Debug);
    let _ = h.controller.handle_packet(h.now, PortId(0), &packet);
    assert!(
        common::log_count(Level::Debug) > logged,
        "the PDU must reach the debug log"
    );
    assert!(
        !h.is_vlan_registered(1, 0),
        "a reserved-AttributeEvent attribute must register nothing"
    );
}

#[test]
fn test_reserved_leave_all_event_discards_pdu_and_recovers() {
    let mut h = mvrp(&[0]);
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MVRP_VID_ATTRIBUTE_TYPE,
            vec![VectorAttribute::new(
                LeaveAllEvent::NullLeaveAllEvent,
                Vlan(1),
                &[New],
            )],
        )],
    );
    let mut bytes = pdu.to_bytes(&Mvrp);
    bytes[3] = (bytes[3] & 0x1F) | (3 << 5);
    let parsed = Mrpdu::from_bytes(&bytes, &Mvrp).unwrap();
    assert_eq!(
        parsed.messages.len(),
        0,
        "the reserved-LeaveAllEvent message must be discarded"
    );
    h.rx_bytes(&Mvrp, 0, bytes);
    h.drive_mvrp(0, 16, New);
    assert!(h.wait(|h| h.is_vlan_registered(16, 0)));
}

#[test]
fn test_leave_all_reasserts_declaration_with_periodic_transmission_disabled() {
    let mut h = Harness::new(config(Some(Duration::from_secs(1)), Some(Duration::ZERO)));
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    h.add_ports(vec![
        mock_port_with(0, None, &[2, 100], &[]),
        mock_port_with(1, None, &[2], &[]),
    ]);
    assert!(h.wait(|h| h.transmitted_vlan_events(0, 100).contains(&JoinIn)));
    h.advance(Duration::from_secs(1));
    let before = h.vlan_join_count(0, 100);
    h.mvrp_leave_all(0, 100);
    assert!(
        h.wait_for(ms(1500), |h| h.vlan_join_count(0, 100) > before),
        "with periodic TX disabled, a LeaveAll must re-emit the Registration Fixed VID 100 JoinIn"
    );
}

#[test]
fn test_mvrp_periodic_reasserts_active_declaration() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 200, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(200, 1)));
    assert!(h.wait(|h| h.vlan_join_count(1, 200) >= 1));
    h.advance_ms(400);
    let before = h.vlan_join_count(1, 200);
    h.controller
        .with_mvrp(h.now, |app, cx| {
            app.with(cx, |participants, logic, cx| {
                ApplicationHooks::periodic(logic, participants, cx)
            })
        })
        .unwrap();
    assert!(h.wait_for(ms(1500), |h| h.vlan_join_count(1, 200) > before));
}

#[test]
fn test_mvrp_new_after_leave_all_stays_registered() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(1, 16, New);
    assert!(h.wait(|h| h.is_vlan_declared(16, 0)));
    h.mvrp_leave_all(0, 0);
    h.drive_mvrp(0, 16, New);
    assert!(
        h.is_vlan_registered(16, 0),
        "the New must register VID 16 on port 0"
    );
    // a benign context update must not Re-declare!
    h.mvrp_context_updated(&[0, 1]);
    assert_eq!(h.vlan_registrar_state(16, 0), Some(RegistrarState::In));
    h.advance(Duration::from_secs(2));
    assert!(
        h.is_vlan_registered(16, 0),
        "VID 16 must not be aged out by a stale leaveTimer"
    );
}

#[test]
fn test_new_indication_flushes_dynamic_fdb_for_vid_only() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 200, JoinIn);
    h.advance_ms(100);
    assert!(
        h.bridge().flushed_dynamic_fdb.is_empty(),
        "a non-New Join must not flush the FDB"
    );
    h.drive_mvrp(0, 100, New);
    assert!(h.wait(|h| h.bridge().flushed_dynamic_fdb.len() >= 2));
    let entries = &h.bridge().flushed_dynamic_fdb;
    assert!(entries.contains(&(PortId(0), 100)));
    assert!(entries.contains(&(PortId(1), 100)));
    assert!(entries.iter().all(|(_, vid)| *vid == 100));
}

#[test]
fn test_mvrp_rejected_registration_is_not_deregistered_on_leave() {
    let mut h = mvrp(&[0, 1]);
    h.bridge_mut().fail_vlan_registration = [100].into();
    h.drive_mvrp(0, 100, JoinIn);
    h.drive_mvrp(0, 101, JoinIn);
    assert!(h.wait(|h| h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 101)));
    assert!(!h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 100));
    h.drive_mvrp(0, 100, Lv);
    h.drive_mvrp(0, 101, Lv);
    assert!(h.wait(|h| h.bridge().vlan_deregister.iter().any(|(v, _)| v.0 == 101)));
    assert!(!h.bridge().vlan_deregister.iter().any(|(v, _)| v.0 == 100));
}

#[test]
fn test_mvrp_new_port_receives_existing_dynamic_registrations() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 100, JoinIn);
    assert!(h.wait(|h| h.is_vlan_registered(100, 0)));
    h.add_ports(vec![mock_port(2)]);
    assert!(h.wait(|h| h.is_vlan_declared(100, 2)));
}

#[test]
fn test_mvrp_received_vid_zero_translated_to_pvid() {
    let mut h = Harness::mvrp(
        vec![
            mock_port_with(0, Some(5), &[2], &[]),
            mock_port_with(1, Some(5), &[2], &[]),
        ],
        &[],
        true,
    );
    h.drive_mvrp(0, 0, JoinIn);
    h.drive_mvrp(0, 100, JoinIn);
    assert!(h.wait(|h| h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 100)));
    assert!(!h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 0));
    assert!(
        h.is_vlan_registered(5, 0),
        "the PVID must be Registration Fixed"
    );
}

#[test]
fn test_mvrp_join_indication_registers_vlan() {
    let mut h = mvrp(&[0]);
    h.drive_mvrp(0, 100, JoinIn);
    assert!(h.wait(|h| h.bridge().vlan_register.contains(&(Vlan(100), PortId(0)))));
}

#[test]
fn test_mvrp_excluded_vlan_not_registered() {
    let mut h = Harness::mvrp(ports(&[0]), &[100], false);
    h.drive_mvrp(0, 100, JoinIn);
    h.drive_mvrp(0, 200, JoinIn);
    assert!(h.wait(|h| h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 200)));
    assert!(!h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 100));
}

#[test]
fn test_mvrp_static_vlan_registered_fixed_and_propagated() {
    let h = mvrp(&[0, 1]);
    assert!(h.is_vlan_registered(2, 0));
    assert!(h.is_vlan_declared(2, 0));
    assert!(h.is_vlan_declared(2, 1));
}

#[test]
fn test_mvrp_static_vlan_single_port_observer_state() {
    let h = mvrp(&[0]);
    assert!(h.is_vlan_registered(2, 0));
    assert!(!h.is_vlan_declared(2, 0), "the Applicant stays an Observer");
}

#[test]
fn test_mvrp_static_vlan_emits_join_in_on_own_port() {
    let mut h = Harness::mvrp(
        vec![
            mock_port_with(0, None, &[2, 100], &[]),
            mock_port_with(1, None, &[2], &[]),
        ],
        &[],
        false,
    );
    assert!(h.wait(|h| h.transmitted_vlan_events(0, 100).contains(&JoinIn)));
    assert!(
        !h.transmitted_vlan_events(0, 100).contains(&In),
        "never a bare In (10.7.2)"
    );
}

// a VLAN context delivered before the base context (no base participant yet) must not mark the
// static VLAN as registered: adding the base context afterwards must still register it
#[test]
fn test_mvrp_static_vlan_registered_when_vlan_context_added_before_base() {
    let mut h = Harness::new(config(Some(Duration::from_secs(1)), Some(Duration::ZERO)));
    h.add_ports(ports(&[0, 1]));
    h.controller
        .enable_mvrp(MvrpApplication::new(BTreeSet::new(), false))
        .unwrap();
    let ids = [PortId(0), PortId(1)];
    let (applications, mut shared) = h.controller.split(h.now);
    let app = applications.mvrp.as_mut().unwrap();
    let mut cx = shared.context(mrp::Peers::default());
    app.context_added(&mut cx, Vlan(2).into(), &ids).unwrap();
    app.context_added(&mut cx, BASE, &ids).unwrap();

    assert!(
        h.is_vlan_registered(2, 0),
        "static VID 2 must be registered once the base context is added"
    );
    assert!(
        h.is_vlan_declared(2, 1),
        "static VID 2 must be declared on the other port"
    );
}

#[test]
fn test_mvrp_excluded_static_vlan_not_registered() {
    let h = Harness::mvrp(ports(&[0, 1]), &[2], false);
    assert!(!h.is_vlan_registered(2, 0));
    assert!(!h.is_vlan_declared(2, 1));
}

#[test]
fn test_mvrp_declares_pvid() {
    let h = Harness::mvrp(
        vec![
            mock_port_with(0, Some(1), &[2], &[]),
            mock_port_with(1, Some(1), &[2], &[]),
        ],
        &[],
        true,
    );
    assert!(
        h.is_vlan_registered(1, 0),
        "PVID must be Registration Fixed (11.2.1.3)"
    );
    assert!(
        h.is_vlan_declared(1, 1),
        "PVID membership must be propagated"
    );
}

#[test]
fn test_mvrp_static_vlan_not_demoted_by_racing_indication() {
    let mut h = mvrp(&[0, 1]);
    let indication = |kind| Indication {
        context: BASE,
        port: PortId(0),
        attribute_type: MVRP_VID_ATTRIBUTE_TYPE,
        subtype: None,
        value: Vlan(2),
        kind,
        source: EventSource::Peer,
    };
    h.controller
        .with_mvrp(h.now, |app, cx| {
            app.with(cx, |participants, logic, cx| {
                logic.on_join_indication(
                    participants,
                    cx,
                    &indication(IndicationKind::Join { is_new: false }),
                )?;
                logic.on_leave_indication(participants, cx, &indication(IndicationKind::Leave))?;
                Ok(())
            })
        })
        .unwrap();
    assert!(!h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 2));
    assert!(!h.bridge().vlan_deregister.iter().any(|(v, _)| v.0 == 2));
}

#[test]
fn test_mvrp_static_vlan_not_overridden_by_peer_join() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 2, JoinIn);
    h.drive_mvrp(0, 100, JoinIn);
    assert!(h.wait(|h| h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 100)));
    assert!(!h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 2));
    assert!(h.is_vlan_registered(2, 0));
}

#[test]
fn test_mvrp_static_vlan_survives_peer_leave() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 2, Lv);
    assert!(h.is_vlan_registered(2, 0));
    assert!(h.is_vlan_declared(2, 1));
}

#[test]
fn test_mvrp_dynamic_vlan_withdrawn_after_all_peers_leave() {
    let vid = 100;
    let mut h = mvrp(&[0, 1, 2]);
    h.drive_mvrp(0, vid, JoinIn);
    h.drive_mvrp(1, vid, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(vid, 2)));
    h.drive_mvrp(0, vid, Lv);
    h.drive_mvrp(1, vid, Lv);
    assert!(
        h.wait(|h| !h.is_vlan_declared(vid, 2)),
        "withdrawn on port 2 (10.3 b)"
    );
    assert!(h.transmitted_vlan_events(2, vid).contains(&Lv));
}

fn admin_deregister(h: &mut Harness, port: u32, vid: u16) {
    h.controller
        .with_mvrp(h.now, |app, cx| {
            app.with(cx, |participants, logic, cx| {
                participants.administratively_deregister(
                    &*logic,
                    &mut cx.env,
                    BASE,
                    PortId(port),
                    &Vlan(vid),
                )
            })
        })
        .unwrap();
}

#[test]
fn test_mvrp_administrative_withdraw_is_refcounted() {
    let mut h = mvrp(&[0, 1, 2]);
    admin_deregister(&mut h, 0, 2);
    assert!(h.is_vlan_declared(2, 2));
    admin_deregister(&mut h, 1, 2);
    assert!(h.wait(|h| !h.is_vlan_declared(2, 2)));
    assert!(h.is_vlan_declared(2, 0));
}

#[test]
fn test_mvrp_static_vlan_deregister_clears_registrar() {
    let mut h = mvrp(&[0, 1]);
    assert!(h.is_vlan_registered(2, 0));
    admin_deregister(&mut h, 0, 2);
    assert!(!h.is_vlan_registered(2, 0));
    assert!(h.is_vlan_declared(2, 0));
    admin_deregister(&mut h, 1, 2);
    assert!(!h.is_vlan_registered(2, 1));
    assert!(h.wait(|h| !h.is_vlan_declared(2, 0)));
}

fn static_vlans(h: &Harness, port: u32) -> Vec<u16> {
    let mvrp = &h.controller.mvrp().unwrap().logic;
    mvrp.static_vlans(PortId(port))
        .map(|vids| vids.iter().map(|v| v.vid()).collect())
        .unwrap_or_default()
}

#[test]
fn test_mvrp_static_vlan_removed_at_runtime_deregisters() {
    let mut h = Harness::mvrp(
        vec![
            mock_port_with(0, None, &[2, 100], &[]),
            mock_port_with(1, None, &[2, 100], &[]),
            mock_port_with(2, None, &[2], &[]),
        ],
        &[],
        false,
    );
    h.settle();
    assert!(h.is_vlan_registered(100, 0));
    assert!(h.is_vlan_declared(100, 2));
    for id in [0, 1] {
        h.report_vlans(id, &[2], &[]);
    }
    assert!(h.wait(|h| !h.is_vlan_registered(100, 0) && !h.is_vlan_registered(100, 1)));
    assert!(
        h.wait(|h| !h.is_vlan_declared(100, 2)),
        "withdrawn from the other ports"
    );
    assert_eq!(static_vlans(&h, 0), [2]);
}

#[test]
fn test_mvrp_kernel_dynamic_vlan_not_captured_as_static() {
    let h = Harness::mvrp(
        vec![
            mock_port_with(0, None, &[2, 100], &[100]),
            mock_port_with(1, None, &[2, 100], &[100]),
        ],
        &[],
        false,
    );
    assert!(h.is_vlan_registered(2, 0));
    assert!(!h.is_vlan_registered(100, 0));
    assert!(!h.is_vlan_declared(100, 1));
}

// the kernel echo of a dynamic entry, without the dynamic flag, must not make it static
#[test]
fn test_mvrp_dynamic_registration_not_promoted_to_static() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 100, JoinIn);
    assert!(h.wait(|h| h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 100)));
    h.report_vlans(0, &[2, 100], &[]);
    assert_eq!(static_vlans(&h, 0), [2]);
    h.drive_mvrp(0, 100, Lv);
    assert!(h.wait_for(Duration::from_secs(4), |h| !h.is_vlan_registered(100, 0)));
    assert!(h.bridge().vlan_deregister.contains(&(Vlan(100), PortId(0))));
}

/// Two dynamic VLANs on a port; the first leaves (its kernel entry removal echoed back), then
/// the second must still be deregistered, and never promoted to static.
fn second_dynamic_vlan_still_tracked(flagged: bool) {
    let dynamic = |vids: &'static [u16]| if flagged { vids } else { &[] };
    let mut h = mvrp(&[0, 1]);
    h.settle();
    h.drive_mvrp(0, 100, JoinIn);
    h.drive_mvrp(0, 200, JoinIn);
    h.report_vlans(0, &[2, 100, 200], dynamic(&[100, 200]));
    h.drive_mvrp(0, 100, Lv);
    h.advance(Duration::from_secs(2));
    assert!(h.bridge().vlan_deregister.contains(&(Vlan(100), PortId(0))));
    h.report_vlans(0, &[2, 200], dynamic(&[200]));
    assert_eq!(static_vlans(&h, 0), [2], "VLAN 200 promoted to static");
    h.drive_mvrp(0, 200, Lv);
    h.advance(Duration::from_secs(2));
    assert!(!h.is_vlan_registered(200, 0));
    assert!(
        h.bridge().vlan_deregister.contains(&(Vlan(200), PortId(0))),
        "VLAN 200 left the Registrar but its kernel entry was never removed"
    );
    assert!(!h.is_vlan_declared(200, 1));
}

#[test]
fn second_dynamic_vlan_deregistered_after_first_leaves() {
    second_dynamic_vlan_still_tracked(true);
}

#[test]
fn second_dynamic_vlan_without_dynamic_flag_not_promoted_to_static() {
    second_dynamic_vlan_still_tracked(false);
}

// 10.3 d) re-propagation runs once per added port, not once per VLAN context added
#[test]
fn static_vlans_on_many_ports_are_added_in_bounded_work() {
    let vids: Vec<u16> = (2..258).collect();
    let before = common::log_total();
    let h = Harness::mvrp(
        (0..8)
            .map(|id| mock_port_with(id, None, &vids, &[]))
            .collect(),
        &[],
        false,
    );
    let records = common::log_total() - before;
    assert!(records > 0, "the trace logger must be installed");
    assert!(records < 200_000, "{records} log records to add the ports");
    assert!((0..8).all(|port| h.is_vlan_declared(257, port)));
}

#[test]
fn test_mvrp_static_vlans_registered_fixed_and_declared() {
    let h = Harness::mvrp(
        vec![
            mock_port_with(0, None, &[2, 3], &[]),
            mock_port_with(1, None, &[2, 3], &[]),
        ],
        &[],
        false,
    );
    for vid in [2, 3] {
        assert!(h.is_vlan_registered(vid, 0));
        assert!(h.is_vlan_declared(vid, 1));
    }
}

#[test]
fn test_mvrp_static_vlan_quiet_does_not_reemit_on_unrelated_tx_opportunity() {
    let mut h = mvrp(&[0, 1]);
    assert!(h.wait(|h| h.is_vlan_declared(2, 1)));
    assert!(h.wait(|h| h.vlan_join_count(1, 2) >= 1));
    h.advance_ms(250);
    let before = h.vlan_join_count(1, 2);
    for vid in [100, 101, 102] {
        h.drive_mvrp(0, vid, JoinIn);
    }
    h.advance_ms(150);
    assert_eq!(
        h.vlan_join_count(1, 2),
        before,
        "10.7.6.3: a quiet static VID must not re-emit"
    );
}

// MARK: 10.3 Forwarding set

fn blocked(id: u32) -> mrp::model::Port {
    with_stp(mock_port(id), Some(StpPortState::Blocking))
}

#[test]
fn test_port_leaving_active_topology_withdraws_declarations() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 200, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(200, 1)));
    h.update_port(mock_port(1));
    h.update_port(blocked(1));
    assert!(h.wait(|h| h.transmitted_vlan_events(1, 200).contains(&Lv)));
    assert!(!h.is_vlan_declared(200, 1));
}

#[test]
fn test_port_leaving_forwarding_set_from_unknown_state_withdraws() {
    let mut h = mvrp(&[0, 1]);
    h.update_port(with_stp(mock_port(1), None));
    h.drive_mvrp(0, 200, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(200, 1)));
    h.update_port(blocked(1));
    assert!(h.wait(|h| h.transmitted_vlan_events(1, 200).contains(&Lv)));
}

#[test]
fn test_registering_port_leaving_withdraws_other_port_declarations() {
    let mut h = mvrp(&[0, 1]);
    h.update_port(mock_port(0));
    h.drive_mvrp(0, 200, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(200, 1)));
    h.update_port(blocked(0));
    assert!(h.wait(|h| !h.is_vlan_declared(200, 1)));
}

#[test]
fn test_declaration_survives_when_another_registrar_remains() {
    let mut h = mvrp(&[0, 1, 2]);
    h.update_port(mock_port(0));
    h.drive_mvrp(0, 200, JoinIn);
    h.drive_mvrp(2, 200, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(200, 1)));
    h.update_port(blocked(0));
    h.advance_ms(300);
    assert!(h.is_vlan_declared(200, 1), "port 2 still registers VID 200");
}

#[test]
fn test_port_reentering_forwarding_set_redeclares() {
    let mut h = mvrp(&[0, 1]);
    h.update_port(mock_port(1));
    h.drive_mvrp(0, 200, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(200, 1)));
    h.update_port(blocked(1));
    assert!(h.wait(|h| !h.is_vlan_declared(200, 1)));
    h.update_port(mock_port(1));
    assert!(
        h.wait_for(ms(1500), |h| h.is_vlan_declared(200, 1)),
        "10.3 d)"
    );
}

#[test]
fn test_leave_propagation_excludes_non_forwarding_registration() {
    let mut h = Harness::mvrp(vec![mock_port(0), mock_port(1), blocked(2)], &[], false);
    h.drive_mvrp(2, 200, JoinIn);
    h.drive_mvrp(0, 200, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(200, 1)));
    h.drive_mvrp(0, 200, Lv);
    assert!(
        h.wait(|h| !h.is_vlan_declared(200, 1)),
        "a blocked port is outside the set (10.3 b)"
    );
}

// 10.3 b): a propagated Leave must reach every other in-set port even when one of them has no
// such attribute; the Leave is a no-op there and does not abort the rest of the propagation
#[test]
fn test_leave_propagation_skips_port_lacking_attribute() {
    for lacking in 1..=3 {
        let mut h = mvrp(&[0, 1, 2, 3]);
        let others: Vec<u32> = (1..=3).filter(|&p| p != lacking).collect();
        h.drive_mvrp(0, 200, JoinIn);
        assert!(
            h.wait(|h| (1..=3).all(|p| h.is_vlan_declared(200, p))),
            "VID 200 must be declared on ports 1-3"
        );

        // withdraw the declaration on one port until the attribute is gone from it entirely
        h.controller
            .with_mvrp(h.now, |app, cx| {
                app.with(cx, |participants, logic, cx| {
                    participants.withdraw_declarations(logic, &mut cx.env, BASE, PortId(lacking))
                })
            })
            .unwrap();
        assert!(
            h.wait(|h| !h.has_vlan_attribute(200, lacking)),
            "port {lacking} must no longer have VID 200"
        );

        // the sole registrant leaves; every other port must withdraw its declaration
        h.drive_mvrp(0, 200, Lv);
        for &port in &others {
            assert!(
                h.wait(|h| !h.is_vlan_declared(200, port)),
                "port {port} must withdraw VID 200 (port {lacking} lacks it)"
            );
        }
    }
}

// an application Leave across a context skips a port lacking the attribute and still
// withdraws it from the others
#[test]
fn test_mvrp_local_leave_skips_port_lacking_attribute() {
    for lacking in 0..=3 {
        let mut h = mvrp(&[0, 1, 2, 3]);
        h.controller
            .with_mvrp(h.now, |mvrp, cx| mvrp.register_vlan_member(cx, Vlan(300)))
            .unwrap();
        assert!(h.wait(|h| (0..=3).all(|p| h.is_vlan_declared(300, p))));
        h.controller
            .with_mvrp(h.now, |app, cx| {
                app.with(cx, |participants, logic, cx| {
                    participants.withdraw_declarations(logic, &mut cx.env, BASE, PortId(lacking))
                })
            })
            .unwrap();
        assert!(h.wait(|h| !h.has_vlan_attribute(300, lacking)));

        h.controller
            .with_mvrp(h.now, |mvrp, cx| mvrp.deregister_vlan_member(cx, Vlan(300)))
            .unwrap();
        for port in (0..=3).filter(|&p| p != lacking) {
            assert!(
                h.wait(|h| !h.is_vlan_declared(300, port)),
                "port {port} must withdraw VID 300 (port {lacking} lacks it)"
            );
        }
        // a value no port declares is withdrawn silently
        assert!(
            h.controller
                .with_mvrp(h.now, |mvrp, cx| mvrp.deregister_vlan_member(cx, Vlan(301)))
                .is_ok()
        );
    }
}

// MAD_Leave.request on a participant with no such attribute is a no-op (Applicant VO)
#[test]
fn test_participant_leave_lacking_attribute_is_noop() {
    let mut h = mvrp(&[0, 1]);
    h.controller
        .with_mvrp(h.now, |mvrp, cx| mvrp.register_vlan_member(cx, Vlan(300)))
        .unwrap();
    assert!(h.wait(|h| h.is_vlan_declared(300, 1)));
    h.controller
        .with_mvrp(h.now, |app, cx| {
            app.with(cx, |participants, logic, cx| {
                let source = EventSource::Application;
                participants.leave(logic, &mut cx.env, BASE, PortId(1), &Vlan(301), source)
            })
        })
        .unwrap();
    assert!(!h.has_vlan_attribute(301, 1));
    assert!(
        h.is_vlan_declared(300, 1),
        "an unrelated declaration is unaffected"
    );
}

// received JoinIn/Lv/LeaveAll update the per-attribute receive counters (exactly once each);
// transmitted Joins update only the sent counters
#[test]
fn test_attribute_event_counters_count_received_and_sent_messages() {
    let mut h = Harness::new(config(Some(Duration::from_secs(30)), Some(Duration::ZERO)));
    h.controller
        .enable_mvrp(MvrpApplication::new(BTreeSet::new(), false))
        .unwrap();
    h.add_ports(vec![
        mock_port_with(0, None, &[2, 100], &[]),
        mock_port_with(1, None, &[2], &[]),
    ]);

    // the Registration Fixed VID 100 is transmitted: sent counters only
    assert!(h.wait(|h| h.transmitted_vlan_events(0, 100).contains(&JoinIn)));
    let sent = h.vlan_counters(100, 0).unwrap();
    assert!(sent.join_in_messages_sent > 0);
    assert_eq!(sent.join_in_messages_received, 0);
    assert!(!sent.did_receive_leave_message);
    assert!(!sent.did_receive_leave_all_message);

    h.drive_mvrp(0, 200, JoinIn);
    h.drive_mvrp(0, 200, JoinIn);
    let c = h.vlan_counters(200, 0).unwrap();
    assert_eq!(c.join_in_messages_received, 2);
    assert!(!c.did_receive_leave_message);
    assert!(!c.did_receive_leave_all_message);
    assert_eq!(
        c.new_messages_sent + c.join_in_messages_sent + c.join_empty_messages_sent,
        0
    );

    h.drive_mvrp(0, 200, Lv);
    let c = h.vlan_counters(200, 0).unwrap();
    assert_eq!(c.join_in_messages_received, 2);
    assert!(c.did_receive_leave_message);
    assert!(!c.did_receive_leave_all_message);

    h.mvrp_leave_all(0, 200);
    let c = h.vlan_counters(200, 0).unwrap();
    assert!(c.did_receive_leave_all_message);
    assert_eq!(c.join_in_messages_received, 2);
}

// 10.5 a): an MRPDU not addressed to the application's group address is ignored
#[test]
fn frame_to_other_destination_is_ignored() {
    let mut h = mvrp(&[0, 1]);
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MVRP_VID_ATTRIBUTE_TYPE,
            vec![VectorAttribute::new(
                LeaveAllEvent::NullLeaveAllEvent,
                Vlan(300),
                &[JoinIn],
            )],
        )],
    );
    for dest in [
        mrp::CUSTOMER_BRIDGE_MMRP_GROUP_ADDRESS,
        mrp::INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS,
        Eui48([0xFF; 6]),
    ] {
        let packet = BASE.packet(dest, PEER_MAC, Mvrp.ether_type(), pdu.to_bytes(&Mvrp));
        h.controller
            .handle_packet(h.now, PortId(0), &packet)
            .unwrap();
        assert!(!h.has_vlan_attribute(300, 0), "registered from {dest}");
    }
    h.rx_pdu(&Mvrp, 0, &pdu);
    assert!(h.is_vlan_registered(300, 0));
}

// 10.3: MAP propagates a Join neither to nor from a non-Forwarding port
#[test]
fn join_not_propagated_to_or_from_blocked_port() {
    let mut h = Harness::mvrp(vec![mock_port(0), mock_port(1), blocked(2)], &[], false);
    h.drive_mvrp(0, 200, JoinIn);
    h.advance_ms(500);
    assert!(h.is_vlan_declared(200, 1));
    assert!(!h.is_vlan_declared(200, 2), "declared out a blocked port");
    h.drive_mvrp(2, 201, JoinIn);
    h.advance_ms(500);
    assert!(h.is_vlan_registered(201, 2));
    assert!(
        !h.is_vlan_declared(201, 0) && !h.is_vlan_declared(201, 1),
        "propagated from a blocked port"
    );
}

// LeaveTime (1 s here) is exact on the manual clock
#[test]
fn leave_timer_expires_at_leave_time() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 200, JoinIn);
    h.drive_mvrp(0, 200, Lv);
    assert_eq!(h.vlan_registrar_state(200, 0), Some(RegistrarState::Lv));
    h.advance_ms(999);
    assert!(h.is_vlan_registered(200, 0));
    h.advance_ms(2);
    assert!(!h.is_vlan_registered(200, 0));
}

/// When the first `LeaveAll` leaves a port whose `LeaveAllTime` is `period`.
fn first_leave_all(seed: u64, period: Duration) -> Duration {
    let timers = TimerConfiguration::new(None, None, Some(period), Some(Duration::ZERO));
    let mut h = Harness::with_seed(timers, seed);
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    h.add_ports(vec![mock_port(0), mock_port(1)]);
    let sent = |h: &Harness| {
        h.bridge().tx_packets.iter().any(|(_, payload)| {
            Mrpdu::from_bytes(payload, &Mvrp).is_ok_and(|pdu| {
                pdu.messages.iter().any(|m| {
                    m.attribute_list
                        .iter()
                        .any(|v| v.leave_all_event() == LeaveAllEvent::LeaveAll)
                })
            })
        })
    };
    assert!(h.wait_for(period * 2, sent));
    h.now
}

// 10.7.11: the leavealltimer runs for a random T in [LeaveAllTime, 1.5 x LeaveAllTime)
#[test]
fn leave_all_fires_within_one_and_a_half_leave_all_times() {
    let period = Duration::from_secs(10);
    let fired: BTreeSet<Duration> = (1..=8).map(|seed| first_leave_all(seed, period)).collect();
    for &at in &fired {
        assert!(at >= period && at < period * 3 / 2, "LeaveAll at {at:?}");
    }
    assert!(fired.len() > 1, "the LeaveAll period is not randomized");
}

// a failed kernel deregistration is logged; the VID is no longer tracked as dynamic
#[test]
fn dynamic_vlan_deregistration_failure_is_logged() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 100, JoinIn);
    h.settle();
    h.bridge_mut().fail_vlan_deregistration.insert(100);
    let errors = common::log_count(Level::Error);
    h.drive_mvrp(0, 100, Lv);
    h.advance(Duration::from_secs(2));
    assert!(!h.is_vlan_registered(100, 0));
    assert!(h.bridge().vlan_deregister.is_empty());
    assert!(common::log_count(Level::Error) > errors);
    let mvrp = &h.controller.mvrp().unwrap().logic;
    assert!(
        mvrp.dynamic_vlans(PortId(0))
            .is_none_or(|vids| !vids.contains(&Vlan(100)))
    );
}

// a vector counting past 4094 registers its values up to 4094 and never wraps (11.2.3.1.7)
#[test]
fn test_mvrp_vector_past_4094_registers_up_to_4094_only() {
    let mut h = mvrp(&[0]);
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MVRP_VID_ATTRIBUTE_TYPE,
            vec![VectorAttribute::new(
                LeaveAllEvent::NullLeaveAllEvent,
                Vlan(4090),
                &[JoinIn; 10],
            )],
        )],
    );
    h.rx_pdu(&Mvrp, 0, &pdu);
    assert!(h.wait(|h| h.bridge().vlan_register.iter().any(|(v, _)| v.0 == 4094)));
    let registered: BTreeSet<u16> = h.bridge().vlan_register.iter().map(|(v, _)| v.0).collect();
    assert_eq!(registered, (4090..=4094).collect::<BTreeSet<u16>>());
}
