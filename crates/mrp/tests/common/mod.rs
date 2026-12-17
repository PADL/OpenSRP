// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Shared test support translated from Tests/MRPTests/MRPTests.swift (MockPort,
//! MRPTestRecorder, MockBridge, PDU helpers), plus a manual-clock `Harness`.
//!
//! Swift `_waitFor` polls and `Task.sleep`s become `Harness::wait_for` / `advance`: virtual
//! time only. Tests that called `app.didAdd(...)` directly never started the controller's
//! periodic timer, so `Harness::mvrp`/`mmrp` disable it (periodic time zero) to match.
//!
//! Dropped or reshaped Swift tests:
//! - testStpRoleIsPolledOnEveryPortUpdate: dropped; the STP role is an input
//!   (`stp_status_changed`), there is no bridge poll left to count.
//! - testRedeclareOnRoleChangeWithoutPortEvent: reshaped; the role change is fed via
//!   `stp_status_changed` with no port update, replacing the poll timer.
//! - testRedeclareOnPureDesignatedToRootRoleChange, testFlushOnAlternateToDesignatedRoleChange,
//!   testNoFlushOnLinkFlapRecoveryToDesignated, testRedeclareOnDesignatedToRootRoleChange,
//!   testBenignPortUpdateDoesNotRedeclare: reshaped; the mocked STP status is fed in by the
//!   harness alongside each port update instead of being polled.
//! - testTimerReschedulingFromCallback: reshaped; a fired deadline timer can be restarted.
//! - testReleasedTimerDoesNotFire: dropped; a deadline owned by a dropped value cannot fire.
//! - testFlushStopsRegistrarLeaveTimer: reshaped; asserts the leave deadline is cleared.
//! - testDisabledLeaveAllTimerDoesNotTrap: reshaped; asserts no deadline is armed.
//! - DrainBarrierTests (7 tests): dropped; indications are drained synchronously, no barrier.
//! - testAttributeValueEquality/MatchesFiltering/MatchesErrorHandling: the Swift subject is a
//!   test-local class; translated against `AttributeFilter::matches` and the value's type.
//! - testMSRPEquality: translated against `EnqueuedEvent`/`TxEvent` with MSRP values.
//! - testMSRPRxRejectsOverflowingVectorWithoutTrapping: ported with an MMRP MAC vector whose
//!   reconstruction overflows 48 bits (same subject, MRP core rx) as
//!   test_mmrp_rx_of_overflowing_vector_registers_only_first_value; the MSRP form is
//!   msrp_talker.rs test_msrp_rx_of_overflowing_talker_vector_registers_nothing.
//! - testReservedAttributeEventDoesNotTrapDebugLog: every harness installs a logger that
//!   formats each record at Trace, standing in for the Swift test's debug logger.
//! - testMVRPNewAfterLeaveAllStaysRegistered: the context update is delivered to MVRP directly
//!   (`mvrp_context_updated`), as the controller absorbs an unchanged port.
//! - testMVRPStaticVLANRemovedAtRuntimeDeregisters, testMVRPDynamicRegistrationNotPromotedToStatic:
//!   the VLAN change is reported as the platform does, `port_updated` then
//!   `vlan_registration_changed`, rather than by calling `_updateStaticVLANs`.
//! - testRedeclareOnDesignatedToRootRoleChange, testRedeclareOnPureDesignatedToRootRoleChange,
//!   testRedeclareOnRoleChangeWithoutPortEvent: each first shows its port event alone does not
//!   Re-declare!, then feeds the role change.
//! - testRegistrarPointToPointBehavior: also run from MT, where operPointToPointMAC matters.
//!
//! MSRP (Phase 4):
//! - Tests built with `_makeRecomputeMSRP` or `msrp.didAdd` (ports never reached the controller,
//!   so `isEndStation` held with several ports) run with `MrpFlags::END_STATION`.
//! - MockPort's static asCapable/latency/PTP-ready overrides are MockBridge fields; isAvbCapable
//!   assertions on MockPort are made on `MockBridge::is_avb_capable`.
//! - The asCapable notification stream is `MrpController::as_capable_changed`; tests that called
//!   `invalidate()` through `withPortState` invalidate through a link flap via `port_updated`.
//! - testHalfDuplexOrSlowPortIsNotAVBCapable, testLateLinkPort* and
//!   testEgressConfigFailureLeavesPortRetryable: the changed port is fed through
//!   `port_updated` (the port snapshot lives in the controller); the retry with an unchanged port
//!   calls the application's `context_updated` directly, as the controller absorbs a no-op.
//! - testEgressConfigFailureAtStartupThrows: now `…_is_retryable`; the failure is logged and
//!   retried rather than failing the port add.
//! - testPFCBoundarySurvivesMatchingDomain, testNonAvbBoundarySurvivesMatchingDomain: the port
//!   receives a matching Domain PDU instead of a direct call to the join hook.
//! - testAdjustCreditBasedShaperWithZeroLinkSpeedThrows: calls `program_credit_based_shapers`
//!   directly; the shaper needs no MSRP application or port state here.
//! - testLateDomainRegistrationReplansFailedTalker: the second wait is 301 ms: the 10.7.11
//!   rate-limit retry is armed at oldest + window + 1 ns, so the Failed Lv goes out just after.
//! - Not ours: the PTP management codec tests belong to the pmc crate:
//!   testPTPTimestampSerialization, testPTPClockIdentitySerialization,
//!   testPTPClockIdentityFromEUI48, testPTPPortIdentitySerialization,
//!   testPTPClockQualitySerialization, testPTPHeaderSerialization,
//!   testPTPManagementErrorStatusParsing, testPTPUnknownManagementIDParsing,
//!   testPTPHeaderMessageLengthValidation, testPTPHeaderMessageLengthTruncated,
//!   testPTPHeaderWith70ByteMessage, testPTPHeaderRoundTrip, testOrganizationExtensionTLVRoundTrip.

#![allow(
    dead_code,
    clippy::missing_panics_doc,
    clippy::doc_markdown,
    reason = "shared by several test crates; Swift names in prose"
)]

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Once;
use std::time::Duration;

use mrp::controller::{Applications, MrpController};
use mrp::mmrp::{
    Mmrp, MmrpApplication, MmrpAttributeType, MmrpBridge, MmrpRegistrationFlags,
    MmrpServiceRequirement, MmrpValue,
};
use mrp::model::{
    ApplicantState, ApplicationHooks, AttributeFilter, Bridge, MrpFlags, Participant, Port, PortId,
    RegistrarState, StpPortState, StpPortStatus, TimerConfiguration,
};
use mrp::msrp::cbs::CbsSlopes;
use mrp::msrp::{
    Msrp, MsrpApplication, MsrpAttributeSubtype, MsrpAttributeType, MsrpBridge, MsrpConfig,
    MsrpDataFrameParameters, MsrpFailure, MsrpPortState, MsrpPriorityAndRank, MsrpStreamId,
    MsrpSystemId, MsrpTalker, MsrpTspec, MsrpValue, PortLatencyError, ReservationRole, SrClassId,
    SrClassPriority, SrClassPriorityMap, SrClassQueues, TsnFailureCode,
    default_sr_class_priority_map,
};
use mrp::mvrp::{MVRP_VID_ATTRIBUTE_TYPE, Mvrp, MvrpApplication, MvrpBridge};
use mrp::{
    ApplicationCodec, AttributeEvent, Eui48, Ieee802Packet, LeaveAllEvent,
    MAP_BASE_SPANNING_TREE_CONTEXT, Message, Mrpdu, Pcp, VectorAttribute, Vlan,
};

pub const BASE: mrp::MapContextIdentifier = MAP_BASE_SPANNING_TREE_CONTEXT;

/// Formats every record (so every log statement's arguments run) and counts them per level,
/// and the stream recomputes among them, on the logging thread.
struct TraceLogger;

thread_local! {
    static LOG_COUNTS: [Cell<usize>; 6] = Default::default();
    static RECOMPUTES: Cell<usize> = const { Cell::new(0) };
}

impl mrp::log::Log for TraceLogger {
    fn enabled(&self, _: &mrp::log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &mrp::log::Record<'_>) {
        let message = record.args().to_string();
        if message.starts_with("MSRP: recomputing stream ") {
            RECOMPUTES.with(|count| count.set(count.get() + 1));
        }
        LOG_COUNTS.with(|counts| {
            if let Some(count) = counts.get(record.level() as usize) {
                count.set(count.get() + 1);
            }
        });
    }

    fn flush(&self) {}
}

static TRACE_LOGGER: TraceLogger = TraceLogger;

/// Installs the trace logger for the core's own tests (not the crates sharing this file).
pub fn install_trace_logger() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        if env!("CARGO_PKG_NAME") == "mrp" && mrp::log::set_logger(&TRACE_LOGGER).is_ok() {
            mrp::log::set_max_level(mrp::log::LevelFilter::Trace);
        }
    });
}

/// Records logged at `level` on this thread since it started.
#[must_use]
pub fn log_count(level: mrp::log::Level) -> usize {
    LOG_COUNTS.with(|counts| counts.get(level as usize).map_or(0, Cell::get))
}

/// Streams MSRP recomputed on this thread since it started, going by its trace log.
#[must_use]
pub fn recompute_count() -> usize {
    RECOMPUTES.with(Cell::get)
}

/// Records logged on this thread since it started, at every level.
#[must_use]
pub fn log_total() -> usize {
    LOG_COUNTS.with(|counts| counts.iter().map(Cell::get).sum())
}
pub const PEER_MAC: Eui48 = Eui48([0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MockError;

impl fmt::Display for MockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("mock failure")
    }
}

impl std::error::Error for MockError {}

/// A MockPort: full duplex (point-to-point), Forwarding, VLAN 2, MAC ff:ff:ff:ff:ff:ff.
#[must_use]
pub fn mock_port(id: u32) -> Port {
    let mut port = Port::new(PortId(id), format!("eth{id}"), Eui48([0xFF; 6]));
    port.vlans = [Vlan(2)].into();
    port
}

#[must_use]
pub fn mock_port_with(id: u32, pvid: Option<u16>, vlans: &[u16], dynamic: &[u16]) -> Port {
    let mut port = mock_port(id);
    port.pvid = pvid;
    port.vlans = vlans.iter().copied().map(Vlan).collect();
    port.dynamic_vlans = dynamic.iter().copied().map(Vlan).collect();
    port
}

#[must_use]
pub fn with_stp(mut port: Port, state: Option<StpPortState>) -> Port {
    port.stp_port_state = state;
    port
}

/// Records every bridge operation (MRPTestRecorder) with failure-injection knobs.
#[derive(Debug, Default)]
pub struct MockBridge {
    pub tx_packets: Vec<(PortId, Vec<u8>)>,
    pub group_registrations: Vec<(Eui48, u16)>,
    pub suppressed_groups: Vec<Eui48>,
    pub fail_tx: bool,
    /// Fails the next frame sent on this port, once.
    pub fail_next_tx_on: Option<PortId>,
    // MVRP
    pub vlan_register: Vec<(Vlan, PortId)>,
    pub vlan_deregister: Vec<(Vlan, PortId)>,
    pub flushed_dynamic_fdb: Vec<(PortId, u16)>,
    /// VIDs whose dynamic registration fails (FDB full, 11.2.3.2.2)
    pub fail_vlan_registration: BTreeSet<u16>,
    /// VIDs whose dynamic deregistration fails
    pub fail_vlan_deregistration: BTreeSet<u16>,
    // MMRP
    pub fdb_register: Vec<(Eui48, Option<Vlan>, BTreeSet<PortId>)>,
    pub fdb_deregister: Vec<(Eui48, Option<Vlan>, BTreeSet<PortId>)>,
    /// register/deregister in the order applied
    pub fdb_ops: Vec<(bool, Eui48, BTreeSet<PortId>)>,
    pub service_requirements: Vec<(bool, MmrpServiceRequirement, BTreeSet<PortId>)>,
    /// service requirements whose registration fails
    pub fail_service_requirement: BTreeSet<MmrpServiceRequirement>,
    // MSRP
    /// (port, queue, idle slope) per shaper programmed, as MRPTestRecorder.cbs
    pub cbs: Vec<(PortId, u32, i64)>,
    pub cbs_slopes: Vec<(PortId, u32, CbsSlopes)>,
    /// ports whose shaper programming fails
    pub fail_cbs: BTreeSet<u32>,
    pub egress_configured: BTreeSet<PortId>,
    pub egress_unconfigured: Vec<PortId>,
    pub ingress_configured: Vec<PortId>,
    pub ingress_unconfigured: Vec<PortId>,
    /// ports whose egress queue configuration fails
    pub fail_egress_config: BTreeSet<u32>,
    /// no readable priority map (and no queues to remove) until egress queues are configured
    pub priority_map_requires_egress_config: bool,
    /// (port, filter, regenerate) per admission filtering configured; None for a reset
    pub filtering: Vec<(PortId, Option<FilteringClasses>)>,
    pub flow_control: Vec<(PortId, bool)>,
    /// (destination, role, ports) per reservation entry request
    pub stream_reservations: Vec<(Eui48, ReservationRole, BTreeSet<PortId>)>,
    /// None models an unreadable queue count
    pub tx_queues: Option<u32>,
    /// asCapable per port; absent ones are asCapable
    pub as_capable: BTreeMap<u32, bool>,
    pub notifies_as_capable: bool,
    /// per-hop latency per port (default 0); ptp_not_ready ports have none yet
    pub latency: BTreeMap<u32, i64>,
    pub ptp_not_ready: BTreeSet<u32>,
    pub pfc: BTreeMap<u32, BTreeSet<SrClassPriority>>,
}

/// The (filter, regenerate) SR class sets of a filtering configuration.
pub type FilteringClasses = (BTreeSet<SrClassId>, BTreeSet<SrClassId>);

/// The mock bridge's SystemID.
pub const MOCK_SYSTEM_ID: MsrpSystemId = MsrpSystemId(0x8000_FFFF_FFFF_FFFF);

impl MockBridge {
    /// Ports currently carrying a group entry for `mac` (replays `fdb_ops`).
    #[must_use]
    pub fn fdb_members(&self, mac: Eui48) -> BTreeSet<PortId> {
        let mut members = BTreeSet::new();
        for (register, op_mac, ports) in &self.fdb_ops {
            if *op_mac == mac {
                if *register {
                    members.extend(ports);
                } else {
                    members.retain(|p| !ports.contains(p));
                }
            }
        }
        members
    }
}

fn ids(ports: &[&Port]) -> BTreeSet<PortId> {
    ports.iter().map(|p| p.id).collect()
}

impl Bridge for MockBridge {
    type Error = MockError;

    fn tx(&mut self, port: &Port, packet: &Ieee802Packet) -> Result<(), MockError> {
        if self.fail_tx || self.fail_next_tx_on.take_if(|id| *id == port.id).is_some() {
            return Err(MockError);
        }
        self.tx_packets.push((port.id, packet.payload.clone()));
        Ok(())
    }

    fn register_group_address(&mut self, group: Eui48, ether_type: u16) -> Result<(), MockError> {
        self.group_registrations.push((group, ether_type));
        Ok(())
    }

    fn deregister_group_address(&mut self, group: Eui48, ether_type: u16) -> Result<(), MockError> {
        self.group_registrations
            .retain(|r| *r != (group, ether_type));
        Ok(())
    }

    fn suppress_group_forwarding(&mut self, groups: &[Eui48]) {
        self.suppressed_groups = groups.to_vec();
    }
}

impl MvrpBridge for MockBridge {
    fn register_vlan(&mut self, vlan: Vlan, port: &Port, is_static: bool) -> Result<(), MockError> {
        if is_static {
            return Ok(()); // static VLANs preexist; nothing to record
        }
        if self.fail_vlan_registration.contains(&vlan.vid()) {
            return Err(MockError);
        }
        self.vlan_register.push((vlan, port.id));
        Ok(())
    }

    fn deregister_vlan(&mut self, vlan: Vlan, port: &Port) -> Result<(), MockError> {
        if self.fail_vlan_deregistration.contains(&vlan.vid()) {
            return Err(MockError);
        }
        self.vlan_deregister.push((vlan, port.id));
        Ok(())
    }

    fn flush_dynamic_fdb(&mut self, vlan: Vlan, port: &Port) -> Result<(), MockError> {
        self.flushed_dynamic_fdb.push((port.id, vlan.vid()));
        Ok(())
    }
}

impl MmrpBridge for MockBridge {
    fn register_mac(
        &mut self,
        mac: Eui48,
        vlan: Option<Vlan>,
        _flags: MmrpRegistrationFlags,
        ports: &[&Port],
    ) -> BTreeSet<PortId> {
        let ids = ids(ports);
        self.fdb_register.push((mac, vlan, ids.clone()));
        self.fdb_ops.push((true, mac, ids.clone()));
        ids
    }

    fn deregister_mac(
        &mut self,
        mac: Eui48,
        vlan: Option<Vlan>,
        ports: &[&Port],
    ) -> BTreeSet<PortId> {
        let ids = ids(ports);
        self.fdb_deregister.push((mac, vlan, ids.clone()));
        self.fdb_ops.push((false, mac, ids.clone()));
        ids
    }

    fn register_service_requirement(
        &mut self,
        requirement: MmrpServiceRequirement,
        ports: &[&Port],
    ) -> Result<(), MockError> {
        if self.fail_service_requirement.contains(&requirement) {
            return Err(MockError);
        }
        self.service_requirements
            .push((true, requirement, ids(ports)));
        Ok(())
    }

    fn deregister_service_requirement(
        &mut self,
        requirement: MmrpServiceRequirement,
        ports: &[&Port],
    ) -> Result<(), MockError> {
        self.service_requirements
            .push((false, requirement, ids(ports)));
        Ok(())
    }
}

impl MsrpBridge for MockBridge {
    fn configure_sr_class_filtering(
        &mut self,
        port: &Port,
        _require_ingress_reservation: bool,
        filter: &BTreeSet<SrClassId>,
        regenerate: &BTreeSet<SrClassId>,
    ) -> Result<(), MockError> {
        self.filtering
            .push((port.id, Some((filter.clone(), regenerate.clone()))));
        Ok(())
    }

    fn unconfigure_sr_class_filtering(&mut self, port: &Port) -> Result<(), MockError> {
        self.filtering.push((port.id, None));
        Ok(())
    }

    fn configure_egress_queues(
        &mut self,
        port: &Port,
        _priorities: &SrClassPriorityMap,
        _queues: &SrClassQueues,
        _force_avb_capable: bool,
    ) -> Result<(), MockError> {
        if self.fail_egress_config.contains(&port.id.0) {
            return Err(MockError);
        }
        self.egress_configured.insert(port.id);
        Ok(())
    }

    /// A port with no configured queues has nothing to remove.
    fn unconfigure_egress_queues(&mut self, port: &Port) -> Result<(), MockError> {
        if self.priority_map_requires_egress_config && !self.egress_configured.contains(&port.id) {
            return Err(MockError);
        }
        self.egress_unconfigured.push(port.id);
        Ok(())
    }

    fn configure_ingress_queues(
        &mut self,
        port: &Port,
        _priorities: &SrClassPriorityMap,
        _queues: &SrClassQueues,
        _force_avb_capable: bool,
    ) -> Result<(), MockError> {
        self.ingress_configured.push(port.id);
        Ok(())
    }

    fn unconfigure_ingress_queues(
        &mut self,
        port: &Port,
        _priorities: &SrClassPriorityMap,
        _queues: &SrClassQueues,
        _force_avb_capable: bool,
    ) -> Result<(), MockError> {
        self.ingress_unconfigured.push(port.id);
        Ok(())
    }

    fn set_credit_based_shaper(
        &mut self,
        port: &Port,
        queue: u32,
        slopes: &CbsSlopes,
    ) -> Result<(), MockError> {
        if self.fail_cbs.contains(&port.id.0) {
            return Err(MockError);
        }
        self.cbs.push((port.id, queue, slopes.idle_slope));
        self.cbs_slopes.push((port.id, queue, *slopes));
        Ok(())
    }

    fn reserve_stream(
        &mut self,
        destination: &MsrpDataFrameParameters,
        role: ReservationRole,
        ports: &[&Port],
    ) -> BTreeSet<PortId> {
        let ids = ids(ports);
        let mac = destination.destination_address;
        self.stream_reservations.push((mac, role, ids.clone()));
        self.fdb_register
            .push((mac, Some(destination.vlan_identifier), ids.clone()));
        self.fdb_ops.push((true, mac, ids.clone()));
        ids
    }

    fn release_stream(&mut self, destination: &MsrpDataFrameParameters, ports: &[&Port]) {
        let ids = ids(ports);
        let mac = destination.destination_address;
        self.fdb_deregister
            .push((mac, Some(destination.vlan_identifier), ids.clone()));
        self.fdb_ops.push((false, mac, ids));
    }

    fn set_flow_control(&mut self, port: &Port, enabled: bool) -> Result<(), MockError> {
        self.flow_control.push((port.id, enabled));
        Ok(())
    }

    fn sr_class_priority_map(&self, port: &Port) -> Option<SrClassPriorityMap> {
        if self.priority_map_requires_egress_config && !self.egress_configured.contains(&port.id) {
            return None;
        }
        Some(default_sr_class_priority_map())
    }

    fn tx_queue_count(&self) -> Option<u32> {
        self.tx_queues
    }

    fn system_id(&self) -> MsrpSystemId {
        MOCK_SYSTEM_ID
    }

    /// As MockPort: MTU within the AVB maximum, full duplex, at least 100 Mb/s.
    fn is_avb_capable(&self, port: &Port) -> bool {
        port.mtu <= 2000 && port.is_point_to_point && port.link_speed >= 100_000
    }

    fn as_capable(&self, port: &Port) -> Option<bool> {
        Some(self.as_capable.get(&port.id.0).copied().unwrap_or(true))
    }

    fn notifies_as_capable(&self, _port: &Port) -> bool {
        self.notifies_as_capable
    }

    fn port_tc_max_latency(
        &self,
        port: &Port,
        _priority: SrClassPriority,
    ) -> Result<i64, PortLatencyError<MockError>> {
        if self.ptp_not_ready.contains(&port.id.0) {
            return Err(PortLatencyError::NotReady);
        }
        Ok(self.latency.get(&port.id.0).copied().unwrap_or_default())
    }

    fn pfc_enabled_priorities(&self, port: &Port) -> BTreeSet<SrClassPriority> {
        self.pfc.get(&port.id.0).cloned().unwrap_or_default()
    }
}

/// A controller over `MockBridge` with a manual clock.
pub struct Harness {
    pub controller: MrpController<MockBridge>,
    pub now: Duration,
}

#[must_use]
pub fn config(leave: Option<Duration>, periodic: Option<Duration>) -> TimerConfiguration {
    TimerConfiguration::new(None, leave, None, periodic)
}

impl Harness {
    #[must_use]
    pub fn new(timers: TimerConfiguration) -> Self {
        Self::with_seed(timers, 0x5EED)
    }

    /// A harness whose controller draws its timer jitter from `seed`.
    #[must_use]
    pub fn with_seed(timers: TimerConfiguration, seed: u64) -> Self {
        install_trace_logger();
        Self {
            controller: MrpController::new(
                MockBridge::default(),
                timers,
                MrpFlags::empty(),
                BTreeSet::new(),
                seed,
                Applications::default(),
            ),
            now: Duration::ZERO,
        }
    }

    /// Swift `mvrp.didUpdate(contextIdentifier:with:)`: the application alone.
    pub fn mvrp_context_updated(&mut self, ids: &[u32]) {
        let ports: Vec<PortId> = ids.iter().copied().map(PortId).collect();
        let (applications, mut shared) = self.controller.split(self.now);
        let app = applications.mvrp.as_mut().unwrap();
        let mut cx = shared.context(mrp::Peers::default());
        app.context_updated(&mut cx, BASE, &ports).unwrap();
    }

    /// What the platform reports when a port's VLAN membership changes: the port, then the
    /// VLAN registration change (in that order).
    pub fn report_vlans(&mut self, id: u32, vlans: &[u16], dynamic: &[u16]) {
        self.update_port(mock_port_with(id, None, vlans, dynamic));
        self.controller
            .with_mvrp(self.now, |mvrp, cx| {
                mvrp.vlan_registration_changed(cx, PortId(id))
            })
            .unwrap();
    }

    /// Swift `_makeMVRP`: leaveTime 1s, ports added in id order.
    #[must_use]
    pub fn mvrp(ports: Vec<Port>, exclusions: &[u16], declare_pvid: bool) -> Self {
        let mut h = Self::new(config(Some(Duration::from_secs(1)), Some(Duration::ZERO)));
        let exclusions = exclusions.iter().copied().map(Vlan).collect();
        h.controller
            .enable_mvrp(MvrpApplication::new(exclusions, declare_pvid))
            .unwrap();
        h.add_ports(ports);
        h
    }

    /// Swift `_makeMMRP`: leaveTime 1s.
    #[must_use]
    pub fn mmrp(ports: Vec<Port>) -> Self {
        let mut h = Self::new(config(Some(Duration::from_secs(1)), Some(Duration::ZERO)));
        h.controller.enable_mmrp(MmrpApplication).unwrap();
        h.add_ports(ports);
        h
    }

    pub fn add_ports(&mut self, ports: Vec<Port>) {
        for port in ports {
            self.controller.port_added(self.now, port).unwrap();
        }
    }

    pub fn update_port(&mut self, port: Port) {
        self.controller.port_updated(self.now, port).unwrap();
    }

    pub fn set_stp(&mut self, id: u32, status: StpPortStatus) {
        self.controller
            .stp_status_changed(self.now, PortId(id), status);
    }

    #[must_use]
    pub fn bridge(&self) -> &MockBridge {
        self.controller.bridge()
    }

    pub fn bridge_mut(&mut self) -> &mut MockBridge {
        self.controller.bridge_mut()
    }

    /// Fires everything due now.
    pub fn settle(&mut self) {
        self.controller.handle_timeout(self.now);
    }

    /// Steps through each deadline up to `now + duration`.
    pub fn advance(&mut self, duration: Duration) {
        let end = self.now + duration;
        loop {
            self.settle();
            match self.controller.next_deadline() {
                Some(deadline) if deadline <= end => self.now = self.now.max(deadline),
                _ => break,
            }
        }
        self.now = end;
        self.settle();
    }

    pub fn advance_ms(&mut self, ms: u64) {
        self.advance(Duration::from_millis(ms));
    }

    /// Swift `_waitFor`: steps through deadlines until `condition` holds or `timeout` passes.
    pub fn wait_for(
        &mut self,
        timeout: Duration,
        mut condition: impl FnMut(&Self) -> bool,
    ) -> bool {
        let end = self.now + timeout;
        loop {
            self.settle();
            if condition(self) {
                return true;
            }
            match self.controller.next_deadline() {
                Some(deadline) if deadline <= end => self.now = self.now.max(deadline),
                _ => {
                    self.now = end;
                    self.settle();
                    return condition(self);
                }
            }
        }
    }

    /// `_waitFor` with the default 3 s timeout.
    pub fn wait(&mut self, condition: impl FnMut(&Self) -> bool) -> bool {
        self.wait_for(Duration::from_secs(3), condition)
    }

    /// Receives an MRPDU on a port through the full frame path.
    pub fn rx_bytes<C: ApplicationCodec>(&mut self, codec: &C, port: u32, payload: Vec<u8>) {
        let packet = BASE.packet(codec.group_address(), PEER_MAC, codec.ether_type(), payload);
        if let Err(e) = self
            .controller
            .handle_packet(self.now, PortId(port), &packet)
        {
            panic!("rx failed: {e}");
        }
    }

    pub fn rx_pdu<C: ApplicationCodec>(&mut self, codec: &C, port: u32, pdu: &Mrpdu<C::Value>) {
        let bytes = pdu.to_bytes(codec);
        self.rx_bytes(codec, port, bytes);
    }

    /// Swift `_driveMVRP`.
    pub fn drive_mvrp(&mut self, port: u32, vid: u16, event: AttributeEvent) {
        let pdu = Mrpdu::new(
            0,
            vec![Message::new(
                MVRP_VID_ATTRIBUTE_TYPE,
                vec![VectorAttribute::new(
                    LeaveAllEvent::NullLeaveAllEvent,
                    Vlan(vid),
                    &[event],
                )],
            )],
        );
        self.rx_pdu(&Mvrp, port, &pdu);
    }

    /// A pure LeaveAll for MVRP (no events).
    pub fn mvrp_leave_all(&mut self, port: u32, first: u16) {
        let pdu = Mrpdu::new(
            0,
            vec![Message::new(
                MVRP_VID_ATTRIBUTE_TYPE,
                vec![VectorAttribute::new(
                    LeaveAllEvent::LeaveAll,
                    Vlan(first),
                    &[],
                )],
            )],
        );
        self.rx_pdu(&Mvrp, port, &pdu);
    }

    /// Swift `_driveMMRP`.
    pub fn drive_mmrp(&mut self, port: u32, value: MmrpValue, event: AttributeEvent) {
        let pdu = Mrpdu::new(
            0,
            vec![Message::new(
                MmrpAttributeType::Mac.into(),
                vec![VectorAttribute::new(
                    LeaveAllEvent::NullLeaveAllEvent,
                    value,
                    &[event],
                )],
            )],
        );
        self.rx_pdu(&Mmrp, port, &pdu);
    }

    /// Every AttributeEvent transmitted for a VID out a port.
    #[must_use]
    pub fn transmitted_vlan_events(&self, port: u32, vid: u16) -> Vec<AttributeEvent> {
        let mut events = Vec::new();
        for (tx_port, payload) in &self.bridge().tx_packets {
            if *tx_port != PortId(port) {
                continue;
            }
            let Ok(pdu) = Mrpdu::from_bytes(payload, &Mvrp) else {
                continue;
            };
            for message in pdu
                .messages
                .iter()
                .filter(|m| m.attribute_type == MVRP_VID_ATTRIBUTE_TYPE)
            {
                for vector in &message.attribute_list {
                    let Ok(vector_events) = vector.attribute_events() else {
                        continue;
                    };
                    for (i, event) in (0u64..).zip(vector_events) {
                        if vector.first_value.0.checked_add(u16::try_from(i).unwrap()) == Some(vid)
                        {
                            events.push(event);
                        }
                    }
                }
            }
        }
        events
    }

    /// Join/New events transmitted for a VID on a port.
    #[must_use]
    pub fn vlan_join_count(&self, port: u32, vid: u16) -> usize {
        self.transmitted_vlan_events(port, vid)
            .into_iter()
            .filter(|e| {
                matches!(
                    e,
                    AttributeEvent::JoinIn | AttributeEvent::JoinMt | AttributeEvent::New
                )
            })
            .count()
    }

    fn vlan_attribute(&self, vid: u16, port: u32) -> Option<&mrp::model::Attribute<Vlan>> {
        self.controller
            .mvrp()?
            .participants
            .get(BASE, PortId(port))?
            .attributes()
            .find(|a| a.value().vid() == vid)
    }

    /// The message counters of MVRP's attribute for a VID on a port.
    #[must_use]
    pub fn vlan_counters(&self, vid: u16, port: u32) -> Option<mrp::model::EventCounters> {
        self.vlan_attribute(vid, port).map(|a| *a.counters())
    }

    /// Whether MVRP has any attribute (declared or registered) for a VID on a port.
    #[must_use]
    pub fn has_vlan_attribute(&self, vid: u16, port: u32) -> bool {
        self.vlan_attribute(vid, port).is_some()
    }

    #[must_use]
    pub fn is_vlan_declared(&self, vid: u16, port: u32) -> bool {
        self.vlan_attribute(vid, port)
            .is_some_and(mrp::model::Attribute::is_declared)
    }

    #[must_use]
    pub fn is_vlan_registered(&self, vid: u16, port: u32) -> bool {
        self.vlan_attribute(vid, port)
            .is_some_and(mrp::model::Attribute::is_registered)
    }

    #[must_use]
    pub fn vlan_registrar_state(&self, vid: u16, port: u32) -> Option<RegistrarState> {
        self.vlan_attribute(vid, port)?.registrar_state()
    }

    #[must_use]
    pub fn vlan_applicant_state(&self, vid: u16, port: u32) -> Option<ApplicantState> {
        self.vlan_attribute(vid, port)
            .map(mrp::model::Attribute::applicant_state)
    }

    #[must_use]
    pub fn is_mmrp_mac_declared(&self, mac: Eui48, port: u32) -> bool {
        self.controller
            .mmrp()
            .and_then(|app| app.participants.get(BASE, PortId(port)))
            .is_some_and(|p| {
                p.attributes()
                    .any(|a| a.is_declared() && *a.value() == MmrpValue::Mac(mac))
            })
    }

    /// A controller running MSRP. `end_station` mirrors Swift tests that added ports to the
    /// application but not the controller (so `isEndStation` held with several ports).
    #[must_use]
    pub fn msrp_with(
        ports: Vec<Port>,
        config: MsrpConfig,
        end_station: bool,
        timers: TimerConfiguration,
        setup: impl FnOnce(&mut MockBridge),
    ) -> Self {
        let flags = if end_station {
            MrpFlags::END_STATION
        } else {
            MrpFlags::empty()
        };
        install_trace_logger();
        let mut bridge = MockBridge::default();
        setup(&mut bridge);
        let mut h = Self {
            controller: MrpController::new(
                bridge,
                timers,
                flags,
                BTreeSet::new(),
                0x5EED,
                Applications::default(),
            ),
            now: Duration::ZERO,
        };
        h.controller
            .enable_msrp(MsrpApplication::new(config))
            .unwrap();
        h.add_ports(ports);
        h
    }

    /// Swift `_makeRecomputeMSRP`: default flags, an end station (ports never reached the
    /// controller there), no periodic tick.
    #[must_use]
    pub fn recompute_msrp(ids: &[u32]) -> Self {
        Self::recompute_msrp_with(ids, MsrpConfig::default(), None, |_| {})
    }

    #[must_use]
    pub fn recompute_msrp_with(
        ids: &[u32],
        config: MsrpConfig,
        leave: Option<Duration>,
        setup: impl FnOnce(&mut MockBridge),
    ) -> Self {
        let ports = ids.iter().map(|&id| mock_port(id)).collect();
        Self::msrp_with(
            ports,
            config,
            true,
            config_timers(leave, Some(Duration::ZERO)),
            setup,
        )
    }

    /// Swift `_makeBridgeMSRP`: ports added through the controller, so a bridge.
    #[must_use]
    pub fn bridge_msrp(ids: &[u32], leave: Option<Duration>) -> Self {
        let ports = ids.iter().map(|&id| mock_port(id)).collect();
        Self::msrp_with(
            ports,
            MsrpConfig::default(),
            false,
            config_timers(leave, None),
            |_| {},
        )
    }

    /// Swift `msrp.didRemove(contextIdentifier:with:)`: the application alone, the
    /// controller keeps the ports.
    pub fn msrp_context_removed(&mut self, ids: &[u32]) {
        let ports: Vec<PortId> = ids.iter().copied().map(PortId).collect();
        let (applications, mut shared) = self.controller.split(self.now);
        let app = applications.msrp.as_mut().unwrap();
        let mut cx = shared.context(mrp::Peers::default());
        app.context_removed(&mut cx, BASE, &ports).unwrap();
    }

    /// Swift `msrp.didAdd(contextIdentifier:with:)`.
    pub fn msrp_context_added(&mut self, ids: &[u32]) {
        let ports: Vec<PortId> = ids.iter().copied().map(PortId).collect();
        let (applications, mut shared) = self.controller.split(self.now);
        let app = applications.msrp.as_mut().unwrap();
        let mut cx = shared.context(mrp::Peers::default());
        app.context_added(&mut cx, BASE, &ports).unwrap();
    }

    /// Swift `msrp.didUpdate(contextIdentifier:with:)` with the ports as the controller has them.
    pub fn msrp_context_updated(&mut self, ids: &[u32]) {
        let ports: Vec<PortId> = ids.iter().copied().map(PortId).collect();
        let (applications, mut shared) = self.controller.split(self.now);
        let app = applications.msrp.as_mut().unwrap();
        let mut cx = shared.context(mrp::Peers::default());
        app.context_updated(&mut cx, BASE, &ports).unwrap();
    }

    /// Swift `_drive`: a single-value MSRP vector from a peer.
    pub fn drive_msrp(
        &mut self,
        port: u32,
        value: MsrpValue,
        event: AttributeEvent,
        subtype: Option<MsrpAttributeSubtype>,
    ) {
        let vector = match subtype {
            Some(subtype) => VectorAttribute::with_subtypes(
                LeaveAllEvent::NullLeaveAllEvent,
                value,
                &[(event, subtype.into())],
            ),
            None => VectorAttribute::new(LeaveAllEvent::NullLeaveAllEvent, value, &[event]),
        };
        let pdu = Mrpdu::new(
            0,
            vec![Message::new(
                value.msrp_attribute_type().into(),
                vec![vector],
            )],
        );
        self.rx_pdu(&Msrp, port, &pdu);
    }

    pub fn drive_listener(
        &mut self,
        port: u32,
        stream: MsrpStreamId,
        event: AttributeEvent,
        subtype: MsrpAttributeSubtype,
    ) {
        self.drive_msrp(port, MsrpValue::Listener(stream), event, Some(subtype));
    }

    pub fn drive_talker(&mut self, port: u32, value: MsrpValue, event: AttributeEvent) {
        self.drive_msrp(port, value, event, None);
    }

    /// A LeaveAll-only MSRP message for an attribute type.
    pub fn msrp_leave_all(&mut self, port: u32, first: MsrpValue) {
        let pdu = Mrpdu::new(
            0,
            vec![Message::new(
                first.msrp_attribute_type().into(),
                vec![VectorAttribute::new(LeaveAllEvent::LeaveAll, first, &[])],
            )],
        );
        self.rx_pdu(&Msrp, port, &pdu);
    }

    /// Swift `_setStpStates`: the forwarding-state hook, as the controller reports it.
    pub fn set_msrp_stp(&mut self, port: u32, state: StpPortState) {
        self.controller
            .with_msrp(self.now, |app, cx| {
                app.with(cx, |participants, logic, cx| {
                    ApplicationHooks::forwarding_state_changed(
                        logic,
                        participants,
                        cx,
                        PortId(port),
                        Some(state),
                        BASE,
                    )
                })
            })
            .unwrap();
    }

    /// Swift `_setStpStates`: every listed port Forwarding unless named in `states`.
    pub fn set_msrp_stp_states(&mut self, ids: &[u32], states: &[(u32, StpPortState)]) {
        for &id in ids {
            let state = states
                .iter()
                .find(|(port, _)| *port == id)
                .map_or(StpPortState::Forwarding, |(_, state)| *state);
            self.set_msrp_stp(id, state);
        }
    }

    /// Swift `_streamDidUpdate`.
    pub fn recompute_stream(&mut self, stream: MsrpStreamId) {
        self.controller
            .with_msrp(self.now, |app, cx| {
                app.with(cx, |_, logic, _| {
                    logic.request_recompute(stream);
                    Ok(())
                })
            })
            .unwrap();
    }

    /// MSRP's periodic hook.
    pub fn msrp_periodic(&mut self) {
        self.controller
            .with_msrp(self.now, |app, cx| {
                app.with(cx, |participants, logic, cx| {
                    ApplicationHooks::periodic(logic, participants, cx)
                })
            })
            .unwrap();
    }

    #[must_use]
    pub fn msrp(&self) -> &MsrpApplication {
        &self.controller.msrp().unwrap().logic
    }

    #[must_use]
    pub fn msrp_state(&self, port: u32) -> &MsrpPortState {
        self.msrp().port_state(PortId(port)).unwrap()
    }

    #[must_use]
    pub fn boundary(&self, port: u32, class: SrClassId) -> Option<bool> {
        let is_end_station = self.controller.is_end_station();
        self.controller
            .msrp()?
            .is_srp_domain_boundary(PortId(port), class, is_end_station)
    }

    #[must_use]
    pub fn msrp_participant(&self, port: u32) -> Option<&Participant<MsrpValue>> {
        self.controller.msrp()?.participants.get(BASE, PortId(port))
    }

    fn declared_values(
        &self,
        t: MsrpAttributeType,
        stream: MsrpStreamId,
        port: u32,
    ) -> Vec<(Option<u8>, MsrpValue, ApplicantState)> {
        let Some(participant) = self.msrp_participant(port) else {
            return Vec::new();
        };
        participant
            .attributes_matching(t.into(), &AttributeFilter::Index(stream.0))
            .filter(|a| a.is_declared())
            .map(|a| (a.subtype(), *a.value(), a.applicant_state()))
            .collect()
    }

    /// Swift `_isDeclared`.
    #[must_use]
    pub fn is_declared(&self, t: MsrpAttributeType, stream: MsrpStreamId, port: u32) -> bool {
        !self.declared_values(t, stream, port).is_empty()
    }

    /// Swift `_isTalkerRegistered`.
    #[must_use]
    pub fn is_talker_registered(&self, stream: MsrpStreamId, port: u32) -> bool {
        self.msrp_participant(port).is_some_and(|participant| {
            [
                MsrpAttributeType::TalkerAdvertise,
                MsrpAttributeType::TalkerFailed,
            ]
            .into_iter()
            .any(|t| participant.is_registered(t.into(), &AttributeFilter::Index(stream.0)))
        })
    }

    /// Swift `_declaredListenerSubtype`.
    #[must_use]
    pub fn declared_listener_subtype(
        &self,
        stream: MsrpStreamId,
        port: u32,
    ) -> Option<MsrpAttributeSubtype> {
        let (subtype, _, _) = self
            .declared_values(MsrpAttributeType::Listener, stream, port)
            .into_iter()
            .next()?;
        MsrpAttributeSubtype::try_from(subtype?).ok()
    }

    /// Swift `_declaredApplicantState`.
    #[must_use]
    pub fn declared_applicant_state(
        &self,
        t: MsrpAttributeType,
        stream: MsrpStreamId,
        port: u32,
    ) -> Option<ApplicantState> {
        self.declared_values(t, stream, port)
            .into_iter()
            .next()
            .map(|(_, _, state)| state)
    }

    /// Swift `_declaredTalkerFailed`: the talker fields and failure.
    #[must_use]
    pub fn declared_talker_failed(
        &self,
        stream: MsrpStreamId,
        port: u32,
    ) -> Option<(MsrpTalker, MsrpFailure)> {
        self.declared_values(MsrpAttributeType::TalkerFailed, stream, port)
            .into_iter()
            .find_map(|(_, value, _)| match value {
                MsrpValue::TalkerFailed(talker, failure) => Some((talker, failure)),
                _ => None,
            })
    }

    /// Swift `_declaredTalkerFailureCode`.
    #[must_use]
    pub fn declared_talker_failure_code(
        &self,
        stream: MsrpStreamId,
        port: u32,
    ) -> Option<TsnFailureCode> {
        self.declared_talker_failed(stream, port)
            .map(|(_, failure)| failure.failure_code)
    }

    /// Swift `_declaredTalkerAdvertise`.
    #[must_use]
    pub fn declared_talker_advertise(&self, stream: MsrpStreamId, port: u32) -> Option<MsrpTalker> {
        self.declared_values(MsrpAttributeType::TalkerAdvertise, stream, port)
            .into_iter()
            .find_map(|(_, value, _)| value.as_talker().copied())
    }

    /// Every transmitted MSRP PDU, decoded, with its port and size.
    #[must_use]
    pub fn msrp_tx(&self) -> Vec<(PortId, usize, Mrpdu<MsrpValue>)> {
        self.bridge()
            .tx_packets
            .iter()
            .filter_map(|(port, payload)| {
                Mrpdu::from_bytes(payload, &Msrp)
                    .ok()
                    .map(|pdu| (*port, payload.len(), pdu))
            })
            .collect()
    }

    /// Every value of the given types carried by one PDU, vectors expanded.
    #[must_use]
    pub fn pdu_values(pdu: &Mrpdu<MsrpValue>, types: &[MsrpAttributeType]) -> Vec<MsrpValue> {
        let types: Vec<u8> = types.iter().map(|&t| t.into()).collect();
        let mut values = Vec::new();
        for message in pdu
            .messages
            .iter()
            .filter(|m| types.contains(&m.attribute_type))
        {
            for vector in &message.attribute_list {
                for i in 0..u64::from(vector.number_of_values()) {
                    if let Ok(value) = mrp::AttributeValue::make_value(&vector.first_value, i) {
                        values.push(value);
                    }
                }
            }
        }
        values
    }

    /// Swift `_transmittedTalkerDestinations`.
    #[must_use]
    pub fn transmitted_talker_destinations(&self) -> BTreeSet<u64> {
        self.msrp_tx()
            .iter()
            .flat_map(|(_, _, pdu)| Self::pdu_values(pdu, &[MsrpAttributeType::TalkerAdvertise]))
            .filter_map(|value| value.as_talker().copied())
            .map(|talker| u64::from(talker.data_frame_parameters.destination_address))
            .collect()
    }

    /// Swift `_transmittedTalkerStreamsAndMaxSize`.
    #[must_use]
    pub fn transmitted_talker_streams_and_max_size(&self) -> (BTreeSet<u64>, usize) {
        let mut streams = BTreeSet::new();
        let mut max = 0;
        for (_, size, pdu) in self.msrp_tx() {
            max = max.max(size);
            for value in Self::pdu_values(
                &pdu,
                &[
                    MsrpAttributeType::TalkerAdvertise,
                    MsrpAttributeType::TalkerFailed,
                ],
            ) {
                if let Some(id) = value.stream_id() {
                    streams.insert(id.0);
                }
            }
        }
        (streams, max)
    }

    /// Swift `_transmittedDomainVIDs`.
    #[must_use]
    pub fn transmitted_domain_vids(&self) -> BTreeMap<SrClassId, u16> {
        let mut vids = BTreeMap::new();
        for (_, _, pdu) in self.msrp_tx() {
            for value in Self::pdu_values(&pdu, &[MsrpAttributeType::Domain]) {
                if let MsrpValue::Domain(domain) = value {
                    vids.insert(domain.sr_class_id, domain.sr_class_vid);
                }
            }
        }
        vids
    }

    /// Swift `_transmittedAdvertiseLatencies`: FirstValues only.
    #[must_use]
    pub fn transmitted_advertise_latencies(&self, port: u32, stream: MsrpStreamId) -> Vec<u32> {
        let mut latencies = Vec::new();
        for (tx_port, _, pdu) in self.msrp_tx() {
            if tx_port != PortId(port) {
                continue;
            }
            for message in pdu
                .messages
                .iter()
                .filter(|m| m.attribute_type == u8::from(MsrpAttributeType::TalkerAdvertise))
            {
                for vector in &message.attribute_list {
                    if let MsrpValue::TalkerAdvertise(talker) = vector.first_value
                        && talker.stream_id == stream
                    {
                        latencies.push(talker.accumulated_latency);
                    }
                }
            }
        }
        latencies
    }

    /// CBS entries recorded for a port.
    #[must_use]
    pub fn cbs_on(&self, port: u32) -> Vec<(u32, i64)> {
        self.bridge()
            .cbs
            .iter()
            .filter(|(p, _, _)| *p == PortId(port))
            .map(|(_, queue, idle)| (*queue, *idle))
            .collect()
    }

    #[must_use]
    pub fn reserved_on(&self, port: u32) -> bool {
        self.cbs_on(port).iter().any(|(_, idle)| *idle > 0)
    }

    #[must_use]
    pub fn fdb_registered_on(&self, port: u32) -> bool {
        self.bridge()
            .fdb_register
            .iter()
            .any(|(_, _, ports)| ports.contains(&PortId(port)))
    }

    #[must_use]
    pub fn fdb_deregistered_on(&self, port: u32) -> bool {
        self.bridge()
            .fdb_deregister
            .iter()
            .any(|(_, _, ports)| ports.contains(&PortId(port)))
    }
}

/// Timer configuration with a LeaveTime and PeriodicTime (None for the defaults).
#[must_use]
pub fn config_timers(leave: Option<Duration>, periodic: Option<Duration>) -> TimerConfiguration {
    TimerConfiguration::new(None, leave, None, periodic)
}

/// A 10.3 a) New-marked Applicant.
#[must_use]
pub fn is_new_marked(state: Option<ApplicantState>) -> bool {
    matches!(state, Some(ApplicantState::Vn | ApplicantState::An))
}

/// The default group of `talker_advertise`.
pub const STREAM_DEST: Eui48 = Eui48([0x91, 0xE0, 0xF0, 0x00, 0x00, 0x01]);

/// Swift `_talkerAdvertise` parameters (defaults: class A, latency 1000, Emergency rank,
/// 64-octet single-frame TSpec, VID 2).
#[derive(Debug, Clone, Copy)]
pub struct TalkerSpec {
    pub dest: Eui48,
    pub priority: Pcp,
    pub accumulated_latency: u32,
    pub rank: bool,
    pub tspec: MsrpTspec,
}

impl Default for TalkerSpec {
    fn default() -> Self {
        Self {
            dest: STREAM_DEST,
            priority: Pcp::Ca,
            accumulated_latency: 1000,
            rank: false,
            tspec: MsrpTspec {
                max_frame_size: 64,
                max_interval_frames: 1,
            },
        }
    }
}

#[must_use]
pub fn talker(stream: u64, spec: TalkerSpec) -> MsrpTalker {
    MsrpTalker {
        stream_id: MsrpStreamId(stream),
        data_frame_parameters: MsrpDataFrameParameters {
            destination_address: spec.dest,
            vlan_identifier: Vlan(2),
        },
        tspec: spec.tspec,
        priority_and_rank: MsrpPriorityAndRank::new(spec.priority, spec.rank),
        accumulated_latency: spec.accumulated_latency,
    }
}

/// Swift `_talkerAdvertise` with defaults.
#[must_use]
pub fn advertise(stream: u64) -> MsrpValue {
    MsrpValue::TalkerAdvertise(talker(stream, TalkerSpec::default()))
}

#[must_use]
pub fn advertise_with(stream: u64, spec: TalkerSpec) -> MsrpValue {
    MsrpValue::TalkerAdvertise(talker(stream, spec))
}

/// Swift `_talkerFailed`: the `_talkerAdvertise` FirstValue with FailureInformation.
#[must_use]
pub fn talker_failed(stream: u64, code: TsnFailureCode) -> MsrpValue {
    MsrpValue::TalkerFailed(
        talker(stream, TalkerSpec::default()),
        MsrpFailure {
            system_id: MsrpSystemId(0x1234),
            failure_code: code,
        },
    )
}

#[must_use]
pub fn sid(stream: u64) -> MsrpStreamId {
    MsrpStreamId(stream)
}

#[must_use]
pub fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}
