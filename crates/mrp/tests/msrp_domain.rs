// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: SR domain declaration and boundary derivation
// (35.2.1.4, 35.2.2.9), asCapable, AVB capability, port setup (queues) and the periodic tick.

mod common;

use std::time::Duration;

use common::{Harness, MockBridge, advertise, config_timers, mock_port, ms, sid};
use mrp::AttributeEvent::{JoinIn, Lv};
use mrp::model::PortId;
use mrp::msrp::{
    MsrpAttributeType::TalkerAdvertise, MsrpConfig, MsrpDomain, MsrpValue, SR_PVID, SrClassId,
    TsnFailureCode,
};
use mrp::{Pcp, Vlan};

fn domain(class: SrClassId, priority: Pcp, vid: u16) -> MsrpValue {
    MsrpValue::Domain(MsrpDomain {
        sr_class_id: class,
        sr_class_priority: priority,
        sr_class_vid: vid,
    })
}

fn class_a(priority: Pcp) -> MsrpValue {
    domain(SrClassId::A, priority, SR_PVID.0)
}

#[test]
fn test_domain_priority_mismatch_marks_boundary_port() {
    let mut h = Harness::bridge_msrp(&[0, 1], None);
    h.drive_talker(0, class_a(Pcp::Ca), JoinIn);
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::A) == Some(false)),
        "a matching SRclassPriority must leave the port a core port"
    );
    h.drive_talker(0, class_a(Pcp::Ee), JoinIn);
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::A) == Some(true)),
        "a mismatched SRclassPriority must mark the port an SRP domain boundary port"
    );
}

#[test]
fn test_single_class_peer_makes_undeclared_class_a_boundary() {
    let mut h = Harness::bridge_msrp(&[0, 1], None);
    h.drive_talker(0, class_a(Pcp::Ca), JoinIn);
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::A) == Some(false)),
        "the peer's declared class A must be a core (non-boundary) port"
    );
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::B) == Some(true)),
        "an SR class we declare with no peer registration must be a boundary port (35.2.1.4 h.1)"
    );
}

#[test]
fn test_not_enabled_port_keeps_as_capable_nil() {
    // half duplex: not AVB capable, so not enabled; the mock reports asCapable true
    let mut half = mock_port(0);
    half.is_point_to_point = false;
    let mut h = Harness::msrp_with(
        vec![half, mock_port(1)],
        MsrpConfig::default(),
        false,
        config_timers(None, None),
        |_| {},
    );
    h.msrp_periodic();
    assert_eq!(
        h.msrp_state(0).as_capable(),
        None,
        "a not-enabled port must keep asCapable nil, not a stale PMC true"
    );
}

/// A port that is not asCapable is an SRP domain boundary (35.2.1): Talkers fail out it.
#[test]
fn test_not_as_capable_port_is_boundary_and_fails_talkers() {
    let mut h = Harness::bridge_msrp(&[7, 8], None);
    for port in [7, 8] {
        h.drive_talker(port, class_a(Pcp::Ca), JoinIn);
        h.drive_talker(port, domain(SrClassId::B, Pcp::Ee, SR_PVID.0), JoinIn);
    }
    let s = 0x0001_0000_0000_00D0;
    h.drive_talker(8, advertise(s), JoinIn);
    assert_eq!(h.boundary(7, SrClassId::A), Some(false));
    assert!(h.declared_talker_advertise(sid(s), 7).is_some());
    h.bridge_mut().as_capable.insert(7, false);
    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.as_capable_changed(cx, PortId(7)))
        .unwrap();
    assert_eq!(h.boundary(7, SrClassId::A), Some(true));
    assert_eq!(
        h.declared_talker_failure_code(sid(s), 7),
        Some(TsnFailureCode::EgressPortIsNotAvbCapable)
    );
}

#[test]
fn test_notified_as_capable_change_replaces_periodic_resample() {
    let mut h = Harness::msrp_with(
        vec![mock_port(7), mock_port(8)],
        MsrpConfig::default(),
        false,
        config_timers(None, None),
        |b: &mut MockBridge| b.notifies_as_capable = true,
    );
    let as_capable = |h: &Harness| h.msrp_state(7).as_capable();

    h.bridge_mut().as_capable.insert(7, false);
    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.as_capable_changed(cx, PortId(7)))
        .unwrap();
    assert!(
        h.wait(|h| as_capable(h) == Some(false)),
        "a notified asCapable change must reach the port state"
    );

    // gPTP changes without a notification: the tick leaves the notified value alone
    h.bridge_mut().as_capable.insert(7, true);
    h.msrp_periodic();
    assert_eq!(
        as_capable(&h),
        Some(false),
        "the periodic tick must not resample a known notified value"
    );

    h.controller
        .with_msrp(h.now, |msrp, cx| msrp.as_capable_changed(cx, PortId(7)))
        .unwrap();
    assert!(h.wait(|h| as_capable(h) == Some(true)));

    // a link flap invalidates the port state; no notification follows, so the tick samples it
    h.bridge_mut().as_capable.insert(7, false);
    let mut down = mock_port(7);
    down.link_speed = 0;
    h.update_port(down);
    h.update_port(mock_port(7));
    h.msrp_periodic();
    assert_eq!(
        as_capable(&h),
        Some(false),
        "an invalidated notifying port must be resampled by the tick"
    );
}

#[test]
fn test_end_station_adopts_neighbour_sr_class_priority_and_vid() {
    let mut h = Harness::recompute_msrp(&[0]);
    h.drive_talker(0, domain(SrClassId::A, Pcp::Vi, 3), JoinIn);
    assert!(
        h.wait(|h| h.msrp_state(0).sr_class_priority_map().get(&SrClassId::A) == Some(&Pcp::Vi)),
        "an end station must adopt the neighbour's SRclassPriority"
    );
    assert_eq!(
        h.msrp_state(0).sr_class_vid(SrClassId::A),
        Some(Vlan(3)),
        "an end station must adopt the neighbour's SRclassVID"
    );
    assert_eq!(
        h.boundary(0, SrClassId::A),
        Some(false),
        "an end station that adopted the domain is not a boundary port"
    );
}

#[test]
fn test_domain_leave_restores_boundary_port() {
    let mut h = Harness::bridge_msrp(&[0, 1], Some(Duration::from_secs(1)));
    let value = class_a(Pcp::Ca);
    h.drive_talker(0, value, JoinIn);
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::A) == Some(false)),
        "a matching Domain registration makes the port a core port"
    );
    h.drive_talker(0, value, Lv);
    assert!(
        h.wait_for(ms(4000), |h| h.boundary(0, SrClassId::A) == Some(true)),
        "withdrawing the Domain returns the port to boundary state"
    );
}

#[test]
fn test_domain_priority_change_supersedes_stale_registration() {
    let mut h = Harness::bridge_msrp(&[0, 1], None);
    h.drive_talker(0, class_a(Pcp::Ee), JoinIn);
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::A) == Some(true)),
        "a mismatching peer Domain marks the port a boundary"
    );
    h.drive_talker(0, class_a(Pcp::Ca), JoinIn);
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::A) == Some(false)),
        "a matching re-declaration supersedes the stale priority and clears the boundary"
    );
}

#[test]
fn test_end_station_domain_leave_reverts_to_boundary() {
    let mut h = Harness::recompute_msrp_with(
        &[0],
        MsrpConfig::default(),
        Some(Duration::from_secs(1)),
        |_| {},
    );
    let value = domain(SrClassId::A, Pcp::Vi, 3);
    h.drive_talker(0, value, JoinIn);
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::A) == Some(false)),
        "an end station that adopted the neighbour domain is not a boundary"
    );
    h.drive_talker(0, value, Lv);
    assert!(
        h.wait_for(ms(4000), |h| h.boundary(0, SrClassId::A) == Some(true)),
        "an end station reverts to boundary when the adopted domain is withdrawn"
    );
}

#[test]
fn test_end_station_domain_priority_change_keeps_adoption() {
    let mut h = Harness::recompute_msrp_with(
        &[0],
        MsrpConfig::default(),
        Some(Duration::from_secs(1)),
        |_| {},
    );
    h.drive_talker(0, domain(SrClassId::A, Pcp::Vi, 3), JoinIn);
    h.drive_talker(0, domain(SrClassId::A, Pcp::Vo, 3), JoinIn);
    assert!(
        h.wait(|h| h.boundary(0, SrClassId::A) == Some(false)),
        "an end station adopts the neighbour's domain (not a boundary)"
    );
    h.drive_talker(0, domain(SrClassId::A, Pcp::Vi, 3), Lv);
    assert!(
        !h.wait_for(ms(4000), |h| h.boundary(0, SrClassId::A) == Some(true)),
        "a superseded-priority leave must not drop the still-adopted domain"
    );
}

#[test]
fn test_pfc_on_sr_class_priority_marks_boundary_port() {
    let h = Harness::msrp_with(
        vec![mock_port(0)],
        MsrpConfig::default(),
        false,
        config_timers(None, None),
        |b: &mut MockBridge| {
            b.pfc.insert(0, [Pcp::Ca].into());
        },
    );
    assert_eq!(
        h.boundary(0, SrClassId::A),
        Some(true),
        "PFC on Class A priority must mark the port a boundary port for A"
    );
    assert_eq!(
        h.boundary(0, SrClassId::B),
        None,
        "Class B (no PFC on its priority) stays undetermined until a Domain is registered"
    );
}

fn high_mtu_port(id: u32) -> mrp::model::Port {
    let mut port = mock_port(id);
    port.mtu = 9000;
    port
}

#[test]
fn test_high_mtu_port_is_not_avb_capable() {
    use mrp::msrp::MsrpBridge as _;
    let bridge = MockBridge::default();
    assert!(
        !bridge.is_avb_capable(&high_mtu_port(0)),
        "MTU > 2000 must be non-AVB-capable"
    );
    let mut at_limit = mock_port(0);
    at_limit.mtu = 2000;
    assert!(
        bridge.is_avb_capable(&at_limit),
        "MTU == 2000 must remain AVB-capable"
    );
    let h = Harness::msrp_with(
        vec![high_mtu_port(0)],
        MsrpConfig::default(),
        false,
        config_timers(None, None),
        |_| {},
    );
    assert!(
        !h.msrp_state(0).is_enabled(),
        "a high-MTU port must have MSRP disabled (not AVB capable)"
    );
    assert_eq!(
        h.boundary(0, SrClassId::A),
        Some(true),
        "a non-AVB port must be an SRP domain boundary port"
    );
}

/// Swift `_makeBoundaryMSRP` + `_receiveMatchingDomainA`: a matching peer Domain PDU.
fn boundary_after_matching_domain(
    port0: mrp::model::Port,
    setup: fn(&mut MockBridge),
) -> Option<bool> {
    let mut h = Harness::msrp_with(
        vec![port0, mock_port(1)],
        MsrpConfig::default(),
        true,
        config_timers(None, Some(Duration::ZERO)),
        setup,
    );
    h.drive_msrp(0, class_a(Pcp::Ca), JoinIn, None);
    let filter = mrp::model::AttributeFilter::Index(u64::from(u8::from(SrClassId::A)));
    assert!(
        h.msrp_participant(0).unwrap().is_registered(4, &filter),
        "the peer Domain must be registered"
    );
    h.boundary(0, SrClassId::A)
}

#[test]
fn test_matching_domain_makes_a_core_port() {
    assert_eq!(
        boundary_after_matching_domain(mock_port(0), |_| {}),
        Some(false),
        "without PFC or a non-AVB link the matching Domain makes a core port"
    );
}

#[test]
fn test_pfc_boundary_survives_matching_domain() {
    assert_eq!(
        boundary_after_matching_domain(mock_port(0), |b| {
            b.pfc.insert(0, [Pcp::Ca].into());
        }),
        Some(true),
        "PFC keeps the port a boundary even when the peer Domain matches"
    );
}

#[test]
fn test_non_avb_boundary_survives_matching_domain() {
    assert_eq!(
        boundary_after_matching_domain(high_mtu_port(0), |_| {}),
        Some(true),
        "a non-AVB port stays a boundary even when the peer Domain matches"
    );
}

#[test]
fn test_half_duplex_or_slow_port_is_not_avb_capable() {
    use mrp::msrp::MsrpBridge as _;
    let bridge = MockBridge::default();
    let mut half = mock_port(0);
    half.is_point_to_point = false;
    assert!(
        !bridge.is_avb_capable(&half),
        "a half-duplex link is non-AVB-capable"
    );
    let mut slow = mock_port(0);
    slow.link_speed = 10_000;
    assert!(
        !bridge.is_avb_capable(&slow),
        "a 10 Mb/s link is non-AVB-capable"
    );
    let mut fast = mock_port(0);
    fast.link_speed = 100_000;
    assert!(
        bridge.is_avb_capable(&fast),
        "a 100 Mb/s full-duplex link is AVB-capable"
    );

    let mut h = Harness::msrp_with(
        vec![mock_port(0)],
        MsrpConfig::default(),
        false,
        config_timers(None, None),
        |_| {},
    );
    assert!(
        h.msrp_state(0).is_enabled(),
        "a full-duplex gigabit port must start AVB capable"
    );
    let mut renegotiated = mock_port(0);
    renegotiated.link_speed = 100_000;
    renegotiated.is_point_to_point = false;
    h.update_port(renegotiated);
    assert!(
        !h.msrp_state(0).is_enabled(),
        "a renegotiated half-duplex port must have MSRP disabled"
    );
    assert_eq!(
        h.boundary(0, SrClassId::A),
        Some(true),
        "a renegotiated non-AVB port must be an SRP domain boundary"
    );
}

fn slow_port(id: u32) -> mrp::model::Port {
    let mut port = mock_port(id);
    port.link_speed = 10_000;
    port
}

/// Swift `MSRPApplication(flags: [.configureEgressQueues])`: no other flag set.
fn egress_only() -> MsrpConfig {
    MsrpConfig {
        configure_egress_queues: true,
        leave_immediate: false,
        disable_flow_control: false,
        ..MsrpConfig::default()
    }
}

#[test]
fn test_late_link_port_fetches_priority_map_and_declares_domains() {
    let mut h = Harness::msrp_with(
        vec![slow_port(0)],
        MsrpConfig::default(),
        false,
        config_timers(None, None),
        |_| {},
    );
    assert!(
        h.msrp_state(0).sr_class_priority_map().is_empty(),
        "a non-AVB port must not have a priority map at startup"
    );
    assert!(
        h.msrp_state(0).declared_domains().is_empty(),
        "a non-AVB port must not declare SR domains"
    );
    h.update_port(mock_port(0));
    assert_eq!(
        h.msrp_state(0).sr_class_priority_map(),
        &[(SrClassId::A, Pcp::Ca), (SrClassId::B, Pcp::Ee)].into(),
        "a late-linking port must fetch its priority map"
    );
    let domains = h.msrp_state(0).declared_domains();
    assert!(
        domains.contains_key(&SrClassId::A),
        "the port must declare its Class A domain once up"
    );
    assert!(
        domains.contains_key(&SrClassId::B),
        "the port must declare its Class B domain once up"
    );
}

#[test]
fn test_late_link_port_configures_queues_when_owning_them() {
    let mut h = Harness::msrp_with(
        vec![slow_port(0)],
        egress_only(),
        false,
        config_timers(None, None),
        |b: &mut MockBridge| b.priority_map_requires_egress_config = true,
    );
    assert!(
        !h.bridge().egress_configured.contains(&PortId(0)),
        "a port that is down at startup must not have its queues configured yet"
    );
    assert!(
        h.msrp_state(0).declared_domains().is_empty(),
        "a non-AVB port must not declare SR domains"
    );
    h.update_port(mock_port(0));
    assert!(
        h.bridge().egress_configured.contains(&PortId(0)),
        "onContextUpdated must configure the queues of a port that becomes AVB capable after startup"
    );
    assert_eq!(
        h.msrp_state(0).sr_class_priority_map(),
        &[(SrClassId::A, Pcp::Ca), (SrClassId::B, Pcp::Ee)].into(),
        "the port must adopt the default map we configured"
    );
    let domains = h.msrp_state(0).declared_domains();
    assert!(
        domains.contains_key(&SrClassId::A),
        "the port must declare its Class A domain once configured"
    );
    assert!(
        domains.contains_key(&SrClassId::B),
        "the port must declare its Class B domain once configured"
    );
}

/// A failed configuration at add is logged, not thrown, leaving the port retryable.
#[test]
fn test_egress_config_failure_at_startup_is_retryable() {
    let mut h = Harness::msrp_with(
        Vec::new(),
        egress_only(),
        false,
        config_timers(None, None),
        |b: &mut MockBridge| {
            b.priority_map_requires_egress_config = true;
            b.fail_egress_config.insert(0);
        },
    );
    h.controller.port_added(h.now, mock_port(0)).unwrap();
    assert!(
        h.msrp_state(0).sr_class_priority_map().is_empty(),
        "a port whose egress config failed must not keep a priority map"
    );
    h.bridge_mut().fail_egress_config.clear();
    h.msrp_context_updated(&[0]);
    assert_eq!(
        h.msrp_state(0).sr_class_priority_map(),
        &[(SrClassId::A, Pcp::Ca), (SrClassId::B, Pcp::Ee)].into(),
        "a later update must retry egress configuration"
    );
}

#[test]
fn test_egress_config_failure_leaves_port_retryable() {
    let mut h = Harness::msrp_with(
        vec![slow_port(0)],
        egress_only(),
        false,
        config_timers(None, None),
        |b: &mut MockBridge| b.priority_map_requires_egress_config = true,
    );
    h.bridge_mut().fail_egress_config.insert(0);
    h.update_port(mock_port(0));
    assert!(
        h.msrp_state(0).sr_class_priority_map().is_empty(),
        "a port whose egress config failed must not keep a priority map"
    );
    assert!(
        h.msrp_state(0).declared_domains().is_empty(),
        "a port with no mqprio must not declare SR domains"
    );
    h.bridge_mut().fail_egress_config.clear();
    h.msrp_context_updated(&[0]);
    assert!(
        h.bridge().egress_configured.contains(&PortId(0)),
        "a later update must retry egress configuration after a transient failure"
    );
    assert_eq!(
        h.msrp_state(0).sr_class_priority_map(),
        &[(SrClassId::A, Pcp::Ca), (SrClassId::B, Pcp::Ee)].into(),
        "the port must adopt the default map once configured"
    );
    assert!(
        h.msrp_state(0)
            .declared_domains()
            .contains_key(&SrClassId::A),
        "the port must declare its Class A domain once configured"
    );
}

#[test]
fn test_domain_uses_srp_vid() {
    let mut h = Harness::recompute_msrp(&[0]);
    assert!(
        h.wait(|h| {
            let vids = h.transmitted_domain_vids();
            vids.get(&SrClassId::A) == Some(&SR_PVID.0)
                && vids.get(&SrClassId::B) == Some(&SR_PVID.0)
        }),
        "both SR classes must declare srClassVID {}",
        SR_PVID.0
    );
}

#[test]
fn test_msrp_periodic_transmission_is_no_op() {
    let mut h = Harness::recompute_msrp(&[0]);
    let on_port = |h: &Harness| {
        h.bridge()
            .tx_packets
            .iter()
            .filter(|(port, _)| *port == PortId(0))
            .count()
    };
    assert!(
        h.wait(|h| on_port(h) > 0),
        "MSRP must declare its domains on the port"
    );
    h.advance_ms(500);
    let before = on_port(&h);
    h.msrp_periodic();
    h.advance_ms(500);
    assert_eq!(on_port(&h), before, "MSRP periodic() must not re-transmit");
}

#[test]
fn test_talker_on_ingress_boundary_converts_to_failed_code_8() {
    let mut h = Harness::bridge_msrp(&[0, 1, 2], None);
    h.drive_talker(1, class_a(Pcp::Ca), JoinIn);
    let s = 0x0001_0000_0000_00B0;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::EgressPortIsNotAvbCapable)),
        "a Talker on an ingress boundary port must propagate Failed code 8"
    );
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_none()),
        "no Talker Advertise may propagate from an out-of-domain Talker"
    );
}

#[test]
fn test_talker_on_in_domain_ingress_propagates_advertise() {
    let mut h = Harness::bridge_msrp(&[0, 1, 2], None);
    h.drive_talker(0, class_a(Pcp::Ca), JoinIn);
    h.drive_talker(1, class_a(Pcp::Ca), JoinIn);
    let s = 0x0001_0000_0000_00B1;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_advertise(sid(s), 1).is_some()),
        "an in-domain Talker must propagate Advertise, not Failed"
    );
    assert_eq!(
        h.declared_talker_failure_code(sid(s), 1),
        None,
        "an in-domain Talker must not be converted to Failed"
    );
}

#[test]
fn test_late_domain_registration_replans_failed_talker() {
    let mut h = Harness::bridge_msrp(&[0, 1, 2], None);
    h.drive_talker(1, class_a(Pcp::Ca), JoinIn);
    let s = 0x0001_0000_0000_00B2;
    h.drive_talker(0, advertise(s), JoinIn);
    assert!(
        h.wait(|h| h.declared_talker_failure_code(sid(s), 1)
            == Some(TsnFailureCode::EgressPortIsNotAvbCapable)),
        "a Talker arriving before its Domain must be Failed (h.1 boundary)"
    );
    h.drive_talker(0, class_a(Pcp::Ca), JoinIn);
    assert!(
        h.wait_for(ms(300), |h| h
            .declared_talker_advertise(sid(s), 1)
            .is_some()),
        "a late Domain must re-plan the stream so the Advertise propagates"
    );
    // the rate-limit retry is armed at oldest + window + 1 ns, so 300 ms misses it by 1 ns
    assert!(
        h.wait_for(ms(301), |h| h
            .declared_talker_failure_code(sid(s), 1)
            .is_none()),
        "the Talker must no longer be Failed once its Domain registers"
    );
    assert!(h.is_declared(TalkerAdvertise, sid(s), 1));
}
