// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// The generic controller: port add/update/remove, the periodic timer, shutdown, exclusions
// and frame dispatch (no Swift counterpart beyond the MRPController behaviour they pin).

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{
    BASE, Harness, MockBridge, PEER_MAC, config, config_timers, install_trace_logger, mock_port,
    mock_port_with,
};
use mrp::controller::{Applications, MrpController};
use mrp::mmrp::{MmrpApplication, MmrpValue};
use mrp::model::{
    ApplicationSet, Controller, MrpError, MrpFlags, MrpResult, PortId, Shared, StpPortState,
    TimerConfiguration,
};
use mrp::msrp::{MsrpApplication, MsrpConfig};
use mrp::mvrp::{MVRP_VID_ATTRIBUTE_TYPE, Mvrp, MvrpApplication};
use mrp::{
    ApplicationCodec, AttributeEvent::JoinIn, Eui48, Ieee802Packet, LeaveAllEvent,
    MapContextIdentifier, Message, Mrpdu, VectorAttribute, Vlan,
};

// MARK: the controller over a recording application set

/// One application-set call: the operation, the context's VID and the ports.
type Call = (&'static str, u16, Vec<u32>);

/// Records every call, failing the context operations named in `fail`.
#[derive(Debug, Default)]
struct Recorder {
    calls: Vec<Call>,
    fail: BTreeSet<(&'static str, u16)>,
}

impl Recorder {
    fn record(
        &mut self,
        operation: &'static str,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        self.calls
            .push((operation, context.0, ports.iter().map(|p| p.0).collect()));
        if self.fail.contains(&(operation, context.0)) {
            Err(MrpError::InvalidAttributeValue)
        } else {
            Ok(())
        }
    }
}

impl ApplicationSet<MockBridge> for Recorder {
    fn addresses(&self) -> Vec<(Eui48, u16)> {
        Vec::new()
    }

    fn context_added(
        &mut self,
        _: &mut Shared<'_, MockBridge>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        self.record("added", context, ports)
    }

    fn context_updated(
        &mut self,
        _: &mut Shared<'_, MockBridge>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        self.record("updated", context, ports)
    }

    fn context_removed(
        &mut self,
        _: &mut Shared<'_, MockBridge>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        self.record("removed", context, ports)
    }

    fn forwarding_state_changed(
        &mut self,
        _: &mut Shared<'_, MockBridge>,
        port: PortId,
        _: Option<StpPortState>,
    ) {
        self.calls.push(("forwarding", 0, vec![port.0]));
    }

    fn flush(&mut self, _: &mut Shared<'_, MockBridge>, port: PortId) {
        self.calls.push(("flush", 0, vec![port.0]));
    }

    fn redeclare(&mut self, _: &mut Shared<'_, MockBridge>, port: PortId) {
        self.calls.push(("redeclare", 0, vec![port.0]));
    }

    fn rx(
        &mut self,
        _: &mut Shared<'_, MockBridge>,
        _: PortId,
        _: &Ieee802Packet,
    ) -> MrpResult<()> {
        Ok(())
    }

    fn periodic(&mut self, _: &mut Shared<'_, MockBridge>) {
        self.calls.push(("periodic", 0, Vec::new()));
    }

    fn handle_timeout(&mut self, _: &mut Shared<'_, MockBridge>) {}

    fn next_deadline(&self) -> Option<Duration> {
        None
    }

    fn shutdown(&mut self, _: &mut Shared<'_, MockBridge>) {}
}

type Recording = Controller<MockBridge, Recorder>;

fn recording(timers: TimerConfiguration) -> Recording {
    install_trace_logger();
    Controller::new(
        MockBridge::default(),
        timers,
        MrpFlags::empty(),
        BTreeSet::new(),
        1,
        Recorder::default(),
    )
}

/// The calls since `from`, and the failures to inject from now on.
fn calls(c: &Recording, from: usize) -> Vec<Call> {
    c.applications().calls[from..].to_vec()
}

fn fail(c: &mut Recording, failures: &[(&'static str, u16)]) {
    let (recorder, _) = c.split(Duration::ZERO);
    recorder.fail = failures.iter().copied().collect();
}

fn call(operation: &'static str, vid: u16, port: u32) -> Call {
    (operation, vid, vec![port])
}

const T: Duration = Duration::ZERO;

// a failed add leaves no trace, so the platform's next report of the port retries it
#[test]
fn failed_port_add_is_undone_and_retried() {
    let mut c = recording(TimerConfiguration::default());
    fail(&mut c, &[("added", 20)]);
    let port = mock_port_with(0, None, &[10, 20, 30], &[]);
    assert!(c.port_added(T, port.clone()).is_err());
    assert!(c.port(PortId(0)).is_none());
    assert_eq!(
        calls(&c, 0),
        [
            call("added", 0, 0),
            call("added", 10, 0),
            call("added", 20, 0),
            call("forwarding", 0, 0),
            call("removed", 10, 0),
            call("removed", 20, 0),
            call("removed", 30, 0),
            call("removed", 0, 0),
        ]
    );
    assert_eq!(c.next_deadline(), None, "no periodic timer for no port");
    fail(&mut c, &[]);
    let from = c.applications().calls.len();
    c.port_updated(T, port).unwrap();
    assert!(c.port(PortId(0)).is_some());
    assert_eq!(
        calls(&c, from),
        [
            call("added", 0, 0),
            call("added", 10, 0),
            call("added", 20, 0),
            call("added", 30, 0),
        ]
    );
}

// a failure while updating a port leaves no context unprocessed
#[test]
fn port_update_processes_every_context_despite_a_failure() {
    let mut c = recording(TimerConfiguration::default());
    c.port_added(T, mock_port_with(0, None, &[10, 20], &[]))
        .unwrap();
    fail(&mut c, &[("removed", 10)]);
    let from = c.applications().calls.len();
    let updated = mock_port_with(0, None, &[20, 30], &[]);
    assert!(c.port_updated(T, updated.clone()).is_err());
    assert_eq!(
        calls(&c, from),
        [
            call("removed", 10, 0),
            call("updated", 0, 0),
            call("updated", 20, 0),
            call("added", 30, 0),
        ]
    );
    // the snapshot was stored: the same report again is a no-op
    let from = c.applications().calls.len();
    c.port_updated(T, updated).unwrap();
    assert!(calls(&c, from).is_empty());
}

// a change to any field MRP reacts to reaches the applications; an unchanged report does not
#[test]
fn port_updates_of_single_fields_reach_the_applications() {
    let mut c = recording(TimerConfiguration::default());
    let base = mock_port_with(0, None, &[], &[]);
    c.port_added(T, base.clone()).unwrap();
    let changes: [fn(&mut mrp::model::Port); 6] = [
        |p| p.mtu = 9000,
        |p| p.is_point_to_point = false,
        |p| p.pvid = Some(5),
        |p| p.is_operational = false,
        |p| p.is_enabled = false,
        |p| p.link_speed = 100_000,
    ];
    for (n, change) in changes.iter().enumerate() {
        let mut port = base.clone();
        change(&mut port);
        for port in [port, base.clone()] {
            let from = c.applications().calls.len();
            c.port_updated(T, port).unwrap();
            assert_eq!(calls(&c, from), [call("updated", 0, 0)], "change {n}");
        }
    }
    let from = c.applications().calls.len();
    c.port_updated(T, base.clone()).unwrap();
    let mut flagged = base;
    flagged.dynamic_vlans = [Vlan(2)].into();
    c.port_updated(T, flagged).unwrap();
    assert!(calls(&c, from).is_empty(), "no MRP-relevant change");
}

// the periodic tick is delivered every PeriodicTime while a port remains
#[test]
fn periodic_timer_ticks_until_the_last_port_is_removed() {
    let period = Duration::from_secs(1);
    let mut c = recording(TimerConfiguration::new(None, None, None, Some(period)));
    assert_eq!(c.next_deadline(), None);
    c.port_added(T, mock_port(0)).unwrap();
    c.port_added(T, mock_port(1)).unwrap();
    let ticks = |c: &Recording| {
        c.applications()
            .calls
            .iter()
            .filter(|(op, ..)| *op == "periodic")
            .count()
    };
    for n in 1..=3 {
        assert_eq!(c.next_deadline(), Some(period * n));
        c.handle_timeout(period * n);
        assert_eq!(ticks(&c), n as usize);
    }
    c.port_removed(period * 3, PortId(0)).unwrap();
    assert_eq!(c.next_deadline(), Some(period * 4), "a port remains");
    c.port_removed(period * 3, PortId(1)).unwrap();
    assert_eq!(c.next_deadline(), None);
}

// MARK: the controller over the applications

fn mvrp_periodic() -> Harness {
    let mut h = Harness::new(config(None, Some(Duration::from_secs(1))));
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    h.add_ports(vec![
        mock_port_with(0, None, &[2, 100], &[]),
        mock_port_with(1, None, &[2], &[]),
    ]);
    h
}

// periodic transmission (10.7.10) re-asserts a quiet declaration every PeriodicTime
#[test]
fn mvrp_periodic_transmission_reasserts_declaration() {
    let mut h = mvrp_periodic();
    assert!(h.wait(|h| h.vlan_join_count(0, 100) > 0));
    let mut joins = h.vlan_join_count(0, 100);
    for _ in 0..3 {
        h.advance(Duration::from_secs(1));
        let now = h.vlan_join_count(0, 100);
        assert!(now > joins, "no periodic re-assertion at {:?}", h.now);
        joins = now;
    }
    h.controller.port_removed(h.now, PortId(0)).unwrap();
    h.controller.port_removed(h.now, PortId(1)).unwrap();
    assert_eq!(h.controller.next_deadline(), None);
}

#[test]
fn mmrp_periodic_transmission_reasserts_declaration() {
    let mut h = Harness::new(config(None, Some(Duration::from_secs(1))));
    h.controller.enable_mmrp(MmrpApplication).unwrap();
    h.add_ports(vec![mock_port(0), mock_port(1)]);
    let group = Eui48([0x01, 0x00, 0x5E, 0x00, 0x00, 0x07]);
    h.controller
        .with_mmrp(h.now, |mmrp, cx| mmrp.register_mac_address(cx, group))
        .unwrap();
    h.settle();
    let mut sent = h.bridge().tx_packets.len();
    for _ in 0..3 {
        h.advance(Duration::from_secs(1));
        let now = h.bridge().tx_packets.len();
        assert!(now > sent, "no periodic re-assertion at {:?}", h.now);
        sent = now;
    }
    assert!(h.is_mmrp_mac_declared(group, 0));
}

// shutdown removes every port, withdrawing what the applications installed
#[test]
fn shutdown_withdraws_and_leaves_no_deadline() {
    let mut h = Harness::mmrp(vec![mock_port(0), mock_port(1)]);
    let group = Eui48([0x01, 0x00, 0x5E, 0x00, 0x00, 0x09]);
    h.drive_mmrp(0, MmrpValue::Mac(group), JoinIn);
    h.settle();
    assert!(!h.bridge().fdb_members(group).is_empty());
    h.controller.shutdown(h.now);
    assert!(h.controller.ports().is_empty());
    assert!(
        h.controller
            .mmrp()
            .unwrap()
            .participants
            .iter()
            .next()
            .is_none()
    );
    assert!(h.bridge().fdb_members(group).is_empty());
    assert_eq!(h.controller.next_deadline(), None);
}

// an excluded port is never added nor updated
#[test]
fn excluded_port_is_ignored() {
    install_trace_logger();
    let mut h = Harness {
        controller: MrpController::new(
            MockBridge::default(),
            config(None, Some(Duration::ZERO)),
            MrpFlags::empty(),
            ["eth1".to_string()].into(),
            1,
            Applications::default(),
        ),
        now: Duration::ZERO,
    };
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    h.add_ports(vec![mock_port(0), mock_port(1)]);
    h.update_port(mock_port_with(1, None, &[2, 3], &[]));
    assert!(h.controller.port(PortId(0)).is_some());
    assert!(h.controller.port(PortId(1)).is_none());
    assert!(h.controller.is_end_station(), "one port");
    let participants = &h.controller.mvrp().unwrap().participants;
    assert!(participants.get(BASE, PortId(1)).is_none());
}

// start asks the bridge not to forward the applications' groups, MSRP's excepted
#[test]
fn start_suppresses_application_group_forwarding() {
    let mut h = Harness::msrp_with(
        Vec::new(),
        MsrpConfig::default(),
        false,
        config_timers(None, None),
        |_| {},
    );
    h.controller.enable_mmrp(MmrpApplication).unwrap();
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    assert_eq!(h.bridge().group_registrations.len(), 3);
    h.controller.start();
    assert_eq!(
        h.bridge().suppressed_groups,
        [
            mrp::CUSTOMER_BRIDGE_MMRP_GROUP_ADDRESS,
            mrp::CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS
        ]
    );
    assert!(matches!(
        h.controller
            .enable_msrp(MsrpApplication::new(MsrpConfig::default())),
        Err(MrpError::ApplicationAlreadyRegistered)
    ));
}

// a raw frame's 802.1Q tag selects the MAP context (MVRP has only the base context)
#[test]
fn handle_frame_maps_the_tag_to_a_context() {
    let mut h = Harness::mvrp(vec![mock_port(0), mock_port(1)], &[], false);
    let frame = |context: MapContextIdentifier, vid| {
        let pdu = Mrpdu::new(
            0,
            vec![Message::new(
                MVRP_VID_ATTRIBUTE_TYPE,
                vec![VectorAttribute::new(
                    LeaveAllEvent::NullLeaveAllEvent,
                    Vlan(vid),
                    &[JoinIn],
                )],
            )],
        );
        context
            .packet(
                Mvrp.group_address(),
                PEER_MAC,
                Mvrp.ether_type(),
                pdu.to_bytes(&Mvrp),
            )
            .to_bytes()
    };
    let tagged = h
        .controller
        .handle_frame(h.now, PortId(0), &frame(MapContextIdentifier(5), 301));
    assert!(matches!(tagged, Err(MrpError::ParticipantNotFound)));
    assert!(!h.has_vlan_attribute(301, 0));
    h.controller
        .handle_frame(h.now, PortId(0), &frame(BASE, 300))
        .unwrap();
    assert!(h.is_vlan_registered(300, 0));
    assert!(
        h.controller
            .handle_frame(h.now, PortId(0), &[0; 13])
            .is_err()
    );
    h.controller
        .handle_frame(h.now, PortId(7), &frame(BASE, 302))
        .unwrap();
}

// MSRP records a port whose queue configuration fails and retries later, so the
// add succeeds and the other applications get the port.
#[test]
fn msrp_queue_failure_does_not_fail_the_port_add() {
    let egress_only = MsrpConfig {
        configure_egress_queues: true,
        leave_immediate: false,
        disable_flow_control: false,
        ..MsrpConfig::default()
    };
    let mut h = Harness::msrp_with(
        Vec::new(),
        egress_only,
        false,
        config_timers(None, None),
        |b| {
            b.priority_map_requires_egress_config = true;
            b.fail_egress_config.insert(1);
        },
    );
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    h.add_ports(vec![mock_port_with(0, None, &[2], &[])]);
    let port = mock_port_with(1, None, &[2, 100], &[]);
    assert!(h.controller.port_added(h.now, port).is_ok());
    assert!(h.controller.port(PortId(1)).is_some());
    let mvrp = h.controller.mvrp().unwrap();
    assert!(mvrp.participants.get(BASE, PortId(1)).is_some());
    assert!(h.msrp_participant(1).is_some());
    assert!(h.msrp_state(1).sr_class_priority_map().is_empty());
    assert!(h.wait(|h| h.is_vlan_declared(100, 0)));
}
