// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift: State Machine and Table 10-3 sections,
// LeaveAll, timers, attribute value filtering and enqueued-event keying.

mod common;

use std::time::Duration;

use mrp::base::event::{ProtocolEvent as E, StateMachineHandlerFlags as F};
use mrp::mmrp::{MmrpServiceRequirement, MmrpValue};
use mrp::model::{
    ApplicantAction as A, ApplicantState, AttributeFilter, EnqueuedEvent, LeaveAll, LeaveAllAction,
    LeaveAllState, Registrar, RegistrarAction, RegistrarState as R, Rng, Timer, TimerConfiguration,
    TxEvent,
};
use mrp::msrp::{
    MsrpDataFrameParameters, MsrpPriorityAndRank, MsrpStreamId, MsrpTalker, MsrpTspec, MsrpValue,
};
use mrp::{AttributeEvent, AttributeValue, Eui48, Pcp, Vlan};

const NONE: F = F::empty();
const LT: Duration = mrp::LEAVE_TIME;

fn handle(r: &mut Registrar, event: E, flags: F) -> Option<RegistrarAction> {
    r.handle(event, flags, Duration::ZERO, LT)
}

fn leave_all(interval: Duration) -> LeaveAll {
    LeaveAll::new(interval, Duration::ZERO, &mut Rng::new(1))
}

#[test]
fn test_applicant_state_machine() {
    let mut a = ApplicantState::default();
    let p2p = F::OPER_POINT_TO_POINT_MAC;
    assert_eq!(a.to_string(), "VO");
    assert_eq!(a.handle(E::Begin, None, NONE).0, None);
    assert_eq!(a.to_string(), "VO");
    assert_eq!(a.handle(E::New, None, NONE), (None, true));
    assert_eq!(a.to_string(), "VN");
    assert_eq!(a.handle(E::Tx, None, NONE), (Some(A::SN), true));
    assert_eq!(a.to_string(), "AN");
    assert_eq!(a.handle(E::Tx, Some(R::In), NONE), (Some(A::SN), false));
    assert_eq!(a.to_string(), "QA");
    assert_eq!(a.handle(E::RJoinIn, None, p2p).0, None);
    assert_eq!(a.to_string(), "QA");
    assert_eq!(a.handle(E::RJoinIn, None, NONE).0, None);
    assert_eq!(a.to_string(), "QA");
    // fn 4: rJoinIn! is ignored in VO and VP on a point-to-point MAC
    for (from, shared) in [(ApplicantState::Vo, "AO"), (ApplicantState::Vp, "AP")] {
        let mut b = from;
        b.handle(E::RJoinIn, None, p2p);
        assert_eq!(b, from, "p2p rJoinIn! from {from}");
        let mut b = from;
        b.handle(E::RJoinIn, None, NONE);
        assert_eq!(b.to_string(), shared, "rJoinIn! from {from}");
    }
    // fn 5: rIn! takes AA to QA only on a point-to-point MAC
    let mut b = ApplicantState::Aa;
    b.handle(E::RIn, None, p2p);
    assert_eq!(b, ApplicantState::Qa);
    let mut b = ApplicantState::Aa;
    b.handle(E::RIn, None, NONE);
    assert_eq!(b, ApplicantState::Aa);
    assert_eq!(a.handle(E::Lv, None, NONE), (None, true));
    assert_eq!(a.to_string(), "LA");
    assert_eq!(a.handle(E::Tx, None, NONE).0, Some(A::SL));
    assert_eq!(a.to_string(), "VO");
}

#[test]
fn test_applicant_join_transitions() {
    let mut a = ApplicantState::default();
    assert_eq!(a.handle(E::Begin, None, NONE).0, None);
    assert_eq!(a.to_string(), "VO");
    assert_eq!(a.handle(E::Join, None, NONE), (None, true));
    assert_eq!(a.to_string(), "VP");
    assert_eq!(a.handle(E::Tx, None, NONE), (Some(A::SJ), true));
    assert_eq!(a.to_string(), "AA");
    assert_eq!(a.handle(E::RJoinIn, None, NONE).0, None);
    assert_eq!(a.to_string(), "QA");
    assert_eq!(a.handle(E::Periodic, None, NONE), (None, true));
    assert_eq!(a.to_string(), "AA");
}

#[test]
fn test_applicant_tx_from_an_depends_on_registrar_state() {
    fn to_an() -> ApplicantState {
        let mut a = ApplicantState::default();
        a.handle(E::New, None, NONE);
        a.handle(E::Tx, None, NONE);
        assert_eq!(a.to_string(), "AN");
        a
    }
    let mut a = to_an();
    assert_eq!(a.handle(E::Tx, Some(R::In), NONE), (Some(A::SN), false));
    assert_eq!(a.to_string(), "QA");
    let mut a = to_an();
    assert_eq!(a.handle(E::Tx, Some(R::Lv), NONE), (Some(A::SN), true));
    assert_eq!(a.to_string(), "AA");
    let mut a = to_an();
    assert_eq!(a.handle(E::Tx, Some(R::Mt), NONE).0, Some(A::SN));
    assert_eq!(a.to_string(), "AA");
    let mut a = to_an();
    a.handle(E::Tx, None, NONE);
    assert_eq!(a.to_string(), "AA");
    for state in [R::In, R::Lv, R::Mt] {
        let mut a = to_an();
        assert_eq!(a.handle(E::TxLa, Some(state), NONE).0, Some(A::SN));
        assert_eq!(
            a.to_string(),
            "QA",
            "txLA! from AN must be QA for registrar {state}"
        );
    }
}

#[test]
fn test_registrar_state_machine() {
    let mut r = Registrar::default();
    assert_eq!(r.state(), R::Mt);
    assert_eq!(handle(&mut r, E::Begin, NONE), None);
    assert_eq!(r.state(), R::Mt);
    assert_eq!(handle(&mut r, E::RNew, NONE), Some(RegistrarAction::New));
    assert_eq!(r.state(), R::In);
    assert_eq!(handle(&mut r, E::RJoinIn, NONE), None);
    assert_eq!(r.state(), R::In);
    assert_eq!(handle(&mut r, E::RLv, NONE), None);
    assert_eq!(r.state(), R::Lv);
    assert_eq!(handle(&mut r, E::RJoinIn, NONE), None);
    assert_eq!(r.state(), R::In);
    assert_eq!(handle(&mut r, E::RLa, NONE), None);
    assert_eq!(r.state(), R::Lv);
    assert_eq!(
        handle(&mut r, E::LeaveTimer, NONE),
        Some(RegistrarAction::Lv)
    );
    assert_eq!(r.state(), R::Mt);
}

#[test]
fn test_registrar_leave_immediate() {
    let immediate = F::LEAVE_IMMEDIATE;
    let mut r1 = Registrar::default();
    assert_eq!(
        handle(&mut r1, E::RNew, immediate),
        Some(RegistrarAction::New)
    );
    assert_eq!(r1.state(), R::In);
    assert_eq!(
        handle(&mut r1, E::RLv, immediate),
        Some(RegistrarAction::Lv)
    );
    assert_eq!(r1.state(), R::Mt);
    assert!(!r1.leave_timer().is_running());

    let mut r2 = Registrar::default();
    handle(&mut r2, E::RNew, immediate);
    assert_eq!(handle(&mut r2, E::RLa, immediate), None);
    assert_eq!(r2.state(), R::Lv);

    let mut r3 = Registrar::default();
    handle(&mut r3, E::RNew, immediate);
    assert_eq!(handle(&mut r3, E::TxLa, immediate), None);
    assert_eq!(r3.state(), R::Lv);
}

#[test]
fn test_registrar_flags_handling() {
    let mut r = Registrar::default();
    assert_eq!(handle(&mut r, E::RNew, F::REGISTRATION_FORBIDDEN), None);
    assert_eq!(r.state(), R::Mt);
    assert_eq!(
        handle(&mut r, E::RNew, F::REGISTRATION_FIXED_NEW_IGNORED),
        None
    );
    assert_eq!(r.state(), R::Mt);
    let propagated = F::REGISTRATION_FIXED_NEW_PROPAGATED;
    assert_eq!(
        handle(&mut r, E::RNew, propagated),
        Some(RegistrarAction::New)
    );
    assert_eq!(r.state(), R::In);
    assert_eq!(handle(&mut r, E::RJoinIn, propagated), None);
    assert_eq!(r.state(), R::In);
}

#[test]
fn test_registrar_point_to_point_behavior() {
    let mut r = Registrar::default();
    handle(&mut r, E::RNew, NONE);
    handle(&mut r, E::RLa, NONE);
    assert_eq!(r.state(), R::Lv);
    assert_eq!(
        handle(&mut r, E::LeaveTimer, F::OPER_POINT_TO_POINT_MAC),
        Some(RegistrarAction::Lv)
    );
    assert_eq!(r.state(), R::Mt);
    // from MT the flag decides: Lv on a point-to-point MAC (Table 10-4 fn a), else nothing
    assert_eq!(
        handle(&mut r, E::LeaveTimer, F::OPER_POINT_TO_POINT_MAC),
        Some(RegistrarAction::Lv)
    );
    assert_eq!(r.state(), R::Mt);
    assert_eq!(handle(&mut r, E::LeaveTimer, NONE), None);
    assert_eq!(r.state(), R::Mt);
}

#[test]
fn test_leave_all_state_machine() {
    let mut la = leave_all(Duration::from_millis(100));
    assert_eq!(la.state(), LeaveAllState::Passive);
    assert_eq!(
        la.handle(E::Begin),
        (Some(LeaveAllAction::StartLeaveAllTimer), false)
    );
    assert_eq!(la.state(), LeaveAllState::Passive);
    assert_eq!(
        la.handle(E::LeaveAllTimer),
        (Some(LeaveAllAction::StartLeaveAllTimer), true)
    );
    assert_eq!(la.state(), LeaveAllState::Active);
    assert_eq!(la.handle(E::Tx), (Some(LeaveAllAction::SLa), false));
    assert_eq!(la.state(), LeaveAllState::Passive);
    assert_eq!(
        la.handle(E::RLa),
        (Some(LeaveAllAction::StartLeaveAllTimer), false)
    );
    assert_eq!(la.state(), LeaveAllState::Passive);
    assert_eq!(
        la.handle(E::Flush),
        (Some(LeaveAllAction::StartLeaveAllTimer), false)
    );
    assert_eq!(la.state(), LeaveAllState::Passive);
    assert_eq!(la.handle(E::New).0, None);
}

#[test]
fn test_applicant_leave_all_transitions() {
    let mut a = ApplicantState::default();
    a.handle(E::New, None, NONE);
    a.handle(E::Tx, None, NONE);
    a.handle(E::Tx, Some(R::In), NONE);
    assert_eq!(a.to_string(), "QA");
    assert_eq!(a.handle(E::TxLa, None, NONE).0, Some(A::SJ));
    assert_eq!(a.to_string(), "QA");
    assert_eq!(a.handle(E::TxLaf, None, NONE), (None, true));
    assert_eq!(a.to_string(), "VP");
}

#[test]
fn test_state_machine_integration() {
    let mut a = ApplicantState::default();
    let mut r = Registrar::default();
    let mut la = leave_all(Duration::from_millis(100));
    assert_eq!(a.handle(E::Begin, None, NONE).0, None);
    assert_eq!(handle(&mut r, E::Begin, NONE), None);
    assert_eq!(
        la.handle(E::Begin),
        (Some(LeaveAllAction::StartLeaveAllTimer), false)
    );
    assert_eq!(a.to_string(), "VO");
    assert_eq!(r.state(), R::Mt);
    assert_eq!(la.state(), LeaveAllState::Passive);

    assert_eq!(a.handle(E::New, None, NONE), (None, true));
    assert_eq!(a.to_string(), "VN");
    assert_eq!(a.handle(E::Tx, Some(r.state()), NONE).0, Some(A::SN));
    assert_eq!(a.to_string(), "AN");
    assert_eq!(handle(&mut r, E::RNew, NONE), Some(RegistrarAction::New));
    assert_eq!(r.state(), R::In);
    assert_eq!(a.handle(E::Tx, Some(r.state()), NONE).0, Some(A::SN));
    assert_eq!(a.to_string(), "QA");
    assert_eq!(a.handle(E::RJoinIn, None, NONE).0, None);
    assert_eq!(a.to_string(), "QA");
    assert_eq!(a.handle(E::RLa, None, NONE), (None, true));
    assert_eq!(a.to_string(), "VP");
    assert_eq!(handle(&mut r, E::RLa, NONE), None);
    assert_eq!(r.state(), R::Lv);
    assert_eq!(
        la.handle(E::RLa),
        (Some(LeaveAllAction::StartLeaveAllTimer), false)
    );
    assert_eq!(la.state(), LeaveAllState::Passive);
}

#[test]
fn test_disabled_leave_all_timer_does_not_trap() {
    let mut rng = Rng::new(7);
    let mut la = LeaveAll::new(Duration::ZERO, Duration::ZERO, &mut rng);
    assert!(!la.timer().is_running());
    la.start_timer(Duration::ZERO, &mut rng);
    assert_eq!(
        la.handle(E::RLa).0,
        Some(LeaveAllAction::StartLeaveAllTimer)
    );
    la.start_timer(Duration::ZERO, &mut rng);
    assert!(
        !la.timer().is_running(),
        "a zero LeaveAllTime never arms the timer"
    );
}

#[test]
fn test_registration_forbidden_emits_leave_when_registered() {
    let mut r = Registrar::default();
    handle(&mut r, E::RJoinIn, NONE);
    assert_eq!(r.state().to_string(), "IN");
    assert_eq!(
        handle(&mut r, E::ReDeclare, F::REGISTRATION_FORBIDDEN),
        Some(RegistrarAction::Lv)
    );
    assert_eq!(r.state().to_string(), "MT");
    assert_eq!(
        handle(&mut r, E::ReDeclare, F::REGISTRATION_FORBIDDEN),
        None
    );
}

#[test]
fn test_flush_stops_registrar_leave_timer() {
    let mut r = Registrar::default();
    let leave = Duration::from_millis(50);
    r.handle(E::RJoinIn, NONE, Duration::ZERO, leave);
    r.handle(E::RLa, NONE, Duration::ZERO, leave);
    assert!(r.leave_timer().is_running(), "IN -> LV arms the leavetimer");
    r.handle(E::Flush, NONE, Duration::ZERO, leave);
    assert!(
        !r.leave_timer().is_running(),
        "Flush must stop the leavetimer"
    );
    assert!(!r.fire_leave_timer(Duration::from_millis(250)));
}

// MARK: Table 10-3 Registrar-state tests

#[test]
fn test_applicant_lo_suppression_when_unregistered_r_la() {
    let mut a = ApplicantState::default();
    assert_eq!(a.handle(E::RLa, None, NONE).0, None);
    assert_eq!(a.to_string(), "VO");
    a.handle(E::RJoinIn, None, NONE);
    assert_eq!(a.to_string(), "AO");
    assert_eq!(a.handle(E::RLa, None, NONE).0, None);
    assert_eq!(a.to_string(), "AO");
    a.handle(E::RJoinIn, None, NONE);
    assert_eq!(a.to_string(), "QO");
    assert_eq!(a.handle(E::RLa, None, NONE).0, None);
    assert_eq!(a.to_string(), "QO");
}

#[test]
fn test_applicant_lo_transition_when_registered_r_la() {
    let reg = Some(R::In);
    let mut a = ApplicantState::default();
    assert_eq!(a.handle(E::RLa, reg, NONE), (None, true));
    assert_eq!(a.to_string(), "LO");
    let mut a2 = ApplicantState::default();
    a2.handle(E::RJoinIn, reg, NONE);
    assert_eq!(a2.to_string(), "AO");
    assert_eq!(a2.handle(E::RLa, reg, NONE), (None, true));
    assert_eq!(a2.to_string(), "LO");
    let mut a3 = ApplicantState::default();
    a3.handle(E::RJoinIn, reg, NONE);
    a3.handle(E::RJoinIn, reg, NONE);
    assert_eq!(a3.to_string(), "QO");
    assert_eq!(a3.handle(E::RLa, reg, NONE), (None, true));
    assert_eq!(a3.to_string(), "LO");
}

#[test]
fn test_applicant_lo_suppression_when_unregistered_tx_la() {
    let mut a = ApplicantState::default();
    assert_eq!(a.handle(E::TxLa, None, NONE).0, Some(A::SOptional));
    assert_eq!(a.to_string(), "VO");
    a.handle(E::RJoinIn, None, NONE);
    assert_eq!(a.to_string(), "AO");
    assert_eq!(a.handle(E::TxLa, None, NONE).0, Some(A::SOptional));
    assert_eq!(a.to_string(), "AO");
    a.handle(E::RJoinIn, None, NONE);
    assert_eq!(a.to_string(), "QO");
    assert_eq!(a.handle(E::TxLa, None, NONE).0, Some(A::SOptional));
    assert_eq!(a.to_string(), "QO");
}

#[test]
fn test_applicant_lo_transition_when_registered_tx_la() {
    let reg = Some(R::In);
    let mut a1 = ApplicantState::default();
    assert_eq!(a1.handle(E::TxLa, reg, NONE).0, Some(A::SOptional));
    assert_eq!(a1.to_string(), "LO");
    let mut a2 = ApplicantState::default();
    a2.handle(E::RJoinIn, None, NONE);
    assert_eq!(a2.to_string(), "AO");
    assert_eq!(a2.handle(E::TxLa, reg, NONE).0, Some(A::SOptional));
    assert_eq!(a2.to_string(), "LO");
    let mut a3 = ApplicantState::default();
    a3.handle(E::RJoinIn, None, NONE);
    a3.handle(E::RJoinIn, None, NONE);
    assert_eq!(a3.to_string(), "QO");
    assert_eq!(a3.handle(E::TxLa, reg, NONE).0, Some(A::SOptional));
    assert_eq!(a3.to_string(), "LO");
}

#[test]
fn test_applicant_lo_suppression_when_unregistered_tx_laf() {
    let mut a1 = ApplicantState::default();
    assert_eq!(a1.handle(E::TxLaf, None, NONE), (None, false));
    assert_eq!(a1.to_string(), "VO");
    let mut a2 = ApplicantState::default();
    a2.handle(E::RJoinIn, None, NONE);
    assert_eq!(a2.to_string(), "AO");
    assert_eq!(a2.handle(E::TxLaf, None, NONE), (None, false));
    assert_eq!(a2.to_string(), "AO");
    let mut a3 = ApplicantState::default();
    a3.handle(E::RJoinIn, None, NONE);
    a3.handle(E::RJoinIn, None, NONE);
    assert_eq!(a3.to_string(), "QO");
    assert_eq!(a3.handle(E::TxLaf, None, NONE), (None, false));
    assert_eq!(a3.to_string(), "QO");
}

#[test]
fn test_applicant_lo_transition_when_registered_tx_laf() {
    let reg = Some(R::In);
    let mut a1 = ApplicantState::default();
    assert_eq!(a1.handle(E::TxLaf, reg, NONE), (None, true));
    assert_eq!(a1.to_string(), "LO");
    let mut a2 = ApplicantState::default();
    a2.handle(E::RJoinIn, None, NONE);
    assert_eq!(a2.to_string(), "AO");
    assert_eq!(a2.handle(E::TxLaf, reg, NONE), (None, true));
    assert_eq!(a2.to_string(), "LO");
    let mut a3 = ApplicantState::default();
    a3.handle(E::RJoinIn, None, NONE);
    a3.handle(E::RJoinIn, None, NONE);
    assert_eq!(a3.to_string(), "QO");
    assert_eq!(a3.handle(E::TxLaf, reg, NONE), (None, true));
    assert_eq!(a3.to_string(), "LO");
}

#[test]
fn test_applicant_la_tx_laf_always_transitions_to_lo() {
    let mut a1 = ApplicantState::default();
    a1.handle(E::New, None, NONE);
    a1.handle(E::Tx, None, NONE);
    a1.handle(E::Tx, None, NONE);
    a1.handle(E::Lv, None, NONE);
    assert_eq!(a1.to_string(), "LA");
    assert_eq!(a1.handle(E::TxLaf, None, NONE), (None, true));
    assert_eq!(a1.to_string(), "LO");

    let reg = Some(R::In);
    let mut a2 = ApplicantState::default();
    a2.handle(E::New, reg, NONE);
    a2.handle(E::Tx, reg, NONE);
    a2.handle(E::Tx, reg, NONE);
    a2.handle(E::Lv, reg, NONE);
    assert_eq!(a2.to_string(), "LA");
    assert_eq!(a2.handle(E::TxLaf, reg, NONE), (None, true));
    assert_eq!(a2.to_string(), "LO");
}

#[test]
fn test_applicant_la_tx_la_goes_to_leaving_observer_regardless_of_registrar() {
    let mut a1 = ApplicantState::default();
    a1.handle(E::New, None, NONE);
    a1.handle(E::Tx, None, NONE);
    a1.handle(E::Tx, None, NONE);
    a1.handle(E::Lv, None, NONE);
    assert_eq!(a1.to_string(), "LA");
    assert_eq!(a1.handle(E::TxLa, None, NONE).0, Some(A::SOptional));
    assert_eq!(a1.to_string(), "LO");

    let reg = Some(R::In);
    let mut a2 = ApplicantState::default();
    a2.handle(E::New, reg, NONE);
    a2.handle(E::Tx, reg, NONE);
    a2.handle(E::Tx, reg, NONE);
    a2.handle(E::Lv, reg, NONE);
    assert_eq!(a2.to_string(), "LA");
    assert_eq!(a2.handle(E::TxLa, reg, NONE).0, Some(A::SOptional));
    assert_eq!(a2.to_string(), "LO");
}

// MARK: timers (deadline form)

#[test]
fn test_timer_rescheduling_from_callback() {
    let mut t = Timer::default();
    t.start(Duration::ZERO, Duration::from_millis(10));
    assert!(t.fire(Duration::from_millis(10)));
    assert!(!t.is_running());
    t.start(Duration::from_millis(10), Duration::from_millis(10));
    assert!(
        t.fire(Duration::from_millis(20)),
        "a fired timer may be restarted"
    );
    assert!(!t.is_running());
}

#[test]
fn test_stopped_timer_does_not_fire() {
    let mut t = Timer::default();
    t.start(Duration::ZERO, Duration::from_millis(20));
    assert!(t.is_running());
    t.stop();
    assert!(!t.is_running());
    assert!(!t.fire(Duration::from_millis(100)));
}

#[test]
fn test_timer_restart_supersedes_earlier_deadline() {
    let mut t = Timer::default();
    t.start(Duration::ZERO, Duration::from_millis(20));
    t.start(Duration::ZERO, Duration::from_millis(300));
    assert!(!t.fire(Duration::from_millis(150)));
    assert!(t.is_running());
    assert!(t.fire(Duration::from_millis(550)));
    assert!(!t.is_running());
}

#[test]
fn test_timer_with_overflowing_interval_arms() {
    let mut t = Timer::default();
    t.start(
        Duration::from_secs(1),
        Duration::from_secs(18_446_744_073) + Duration::from_millis(900),
    );
    assert!(t.is_running());
    t.start(Duration::from_secs(1), Duration::MAX);
    assert!(t.is_running());
    t.stop();
}

#[test]
fn test_timer_configuration_clamps() {
    let c = TimerConfiguration::new(
        Some(Duration::ZERO),
        Some(Duration::from_secs(60)),
        Some(Duration::ZERO),
        Some(Duration::from_millis(100)),
    );
    assert_eq!(c.join_time, Duration::from_millis(100));
    assert_eq!(c.leave_time, Duration::from_millis(7500));
    assert_eq!(c.leave_all_time, Duration::ZERO);
    assert_eq!(c.periodic_time, Duration::from_millis(900));
    let d = TimerConfiguration::default();
    assert_eq!(d.join_time, Duration::from_millis(200));
    assert_eq!(d.leave_time, Duration::from_secs(5));
    assert_eq!(d.leave_all_time, Duration::from_secs(10));
    assert_eq!(d.periodic_time, Duration::from_secs(1));
}

// MARK: attribute value identity and filtering

fn identity<V: AttributeValue>(a: &V, b: &V) -> bool {
    a.attribute_type() == b.attribute_type() && AttributeFilter::Identity(b.clone()).matches(a)
}

#[test]
fn test_attribute_value_equality() {
    let (v1, v2, v3) = (Vlan(100), Vlan(100), Vlan(200));
    assert!(identity(&v1, &v2));
    assert!(!identity(&v1, &v3));
    let sr = MmrpValue::ServiceRequirement;
    let all = sr(MmrpServiceRequirement::AllGroups);
    let unregistered = sr(MmrpServiceRequirement::AllUnregisteredGroups);
    assert!(identity(&all, &all));
    assert!(!identity(&all, &unregistered));
    let mac = |last| MmrpValue::Mac(Eui48([0x01, 0x80, 0xC2, 0x00, 0x00, last]));
    assert!(identity(&mac(0x21), &mac(0x21)));
    assert!(!identity(&mac(0x21), &mac(0x22)));
    // the attribute type is part of identity: index 0 of each MMRP type differs
    let zero_mac = MmrpValue::Mac(Eui48([0; 6]));
    assert_eq!(all.index(), zero_mac.index());
    assert!(!identity(&all, &zero_mac));
}

#[test]
fn test_attribute_value_matches_filtering() {
    let (v1, v2) = (Vlan(100), Vlan(105));
    assert!(AttributeFilter::Any.matches(&v1));
    assert!(AttributeFilter::Identity(v1).matches(&v1));
    assert!(!AttributeFilter::Identity(v2).matches(&v1));
    // matchAnyIndex and matchIndex are both an index filter
    assert!(AttributeFilter::Index(v1.index()).matches(&v1));
    assert!(!AttributeFilter::Index(v2.index()).matches(&v1));
    assert!(AttributeFilter::Index(100).matches(&v1));
    assert!(!AttributeFilter::Index(105).matches(&v1));
    assert!(AttributeFilter::Relative(Vlan(95), 5).matches(&v1));
    assert!(!AttributeFilter::Relative(Vlan(90), 5).matches(&v1));
}

#[test]
fn test_attribute_value_matches_error_handling() {
    let v = Vlan(4095);
    assert!(!AttributeFilter::Relative(v, 1).matches(&v));
    assert!(!AttributeFilter::Relative(v, 1).matches(&Vlan(0)));
}

#[test]
fn test_msrp_equality() {
    let talker = MsrpValue::TalkerAdvertise(MsrpTalker {
        stream_id: MsrpStreamId(0x0001_F2FE_D2A4_0000),
        data_frame_parameters: MsrpDataFrameParameters {
            destination_address: Eui48([0x91, 0xE0, 0xF0, 0x00, 0x01, 0x02]),
            vlan_identifier: Vlan(2),
        },
        tspec: MsrpTspec {
            max_frame_size: 224,
            max_interval_frames: 1,
        },
        priority_and_rank: MsrpPriorityAndRank::new(Pcp::Ca, true),
        accumulated_latency: 650_000,
    });
    assert_eq!(talker, talker);
    assert!(identity(&talker, &talker));
    let event = |value| TxEvent {
        event: AttributeEvent::JoinIn,
        value,
        subtype: None,
        encoding_optional: false,
    };
    assert_eq!(event(talker), event(talker));
    let (e1, e2) = (
        EnqueuedEvent::Attribute(event(talker)),
        EnqueuedEvent::Attribute(event(talker)),
    );
    assert_eq!(e1, e2);
    assert_eq!(
        e1.index(),
        e2.index(),
        "the transmit queue orders events by index"
    );
    assert_eq!(e1.attribute_type(), 1);
}
