// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift (CBS and latency arithmetic).
#![allow(
    clippy::cast_possible_truncation,
    reason = "mirrors the Swift Int(ceil(x))"
)]

use mrp::msrp::cbs::{
    ShaperError, calc_cbs_slopes, calc_class_a_credits, calc_class_b_credits, calc_frame_size,
    calculate_bandwidth_used,
};
use mrp::msrp::{AVB_MAX_FRAME_SIZE, MsrpTspec, SrClassId, srp_port_tc_max_latency};

fn tspec(max_frame_size: u16, max_interval_frames: u16) -> MsrpTspec {
    MsrpTspec {
        max_frame_size,
        max_interval_frames,
    }
}

#[test]
fn test_calculate_bandwidth_used_8000_packets_per_second() {
    let (frame_size, bandwidth_used) =
        calculate_bandwidth_used(SrClassId::A, tspec(224, 1), true).unwrap();

    let expected_frame_size: u32 = 224 + 4 + 18 + 20;
    assert_eq!(frame_size, expected_frame_size);

    let max_frame_rate = 1.0 * (1_000_000.0 / 125.0);
    let expected = max_frame_rate * f64::from(expected_frame_size) * 8.0 / 1000.0;
    assert!((max_frame_rate - 8000.0_f64).abs() < f64::EPSILON);
    assert_eq!(bandwidth_used, expected.ceil() as i64);
    assert_eq!(bandwidth_used, 17024);
}

#[test]
fn test_calculate_bandwidth_used_max_frame_size_65535_does_not_trap() {
    // a peer-supplied MaxFrameSize of 0xFFFF plus overhead exceeds u16
    let tspec = tspec(0xFFFF, 1);

    let (nominal_frame_size, nominal_bandwidth) =
        calculate_bandwidth_used(SrClassId::A, tspec, true).unwrap();
    assert_eq!(nominal_frame_size, 65535 + 4 + 18 + 20);
    assert_eq!(nominal_bandwidth, 8000 * 65577 * 8 / 1000);

    let (frame_size, bandwidth) = calculate_bandwidth_used(SrClassId::A, tspec, false).unwrap();
    assert_eq!(frame_size, 65535 + 4 + 18 + 20 + 1);
    assert_eq!(bandwidth, 8000 * 65578 * 8 / 1000);
}

#[test]
fn test_srp_port_tc_max_latency_adds_frame_terms_at_link_rate() {
    let one_gbps = srp_port_tc_max_latency(500, 1_000_000, AVB_MAX_FRAME_SIZE);
    assert_eq!(one_gbps, 500 + 2 * 16000);
    let ten_gbps = srp_port_tc_max_latency(500, 10_000_000, AVB_MAX_FRAME_SIZE);
    assert_eq!(ten_gbps, 500 + 2 * 1600);
    assert!(ten_gbps < one_gbps);
    assert_eq!(srp_port_tc_max_latency(500, 0, AVB_MAX_FRAME_SIZE), 500);
}

// the latency terms are computed in 64 bits and saturate rather than overflow
#[test]
fn test_srp_port_tc_max_latency_saturates_instead_of_trapping() {
    assert_eq!(
        srp_port_tc_max_latency(500, 1, AVB_MAX_FRAME_SIZE),
        500 + 2 * 16_000_000_000
    );
    assert_eq!(
        srp_port_tc_max_latency(i64::MAX, 1_000_000, AVB_MAX_FRAME_SIZE),
        i64::MAX
    );
}

// an unknown (0) link speed, or class A consuming the whole link, is an error
#[test]
fn test_cbs_credits_reject_degenerate_link_speed() {
    assert_eq!(
        calc_class_a_credits(0, 0, 0, 1500, 0),
        Err(ShaperError::InvalidLinkSpeed)
    );
    assert_eq!(
        calc_class_b_credits(0, 1000, -1000, 0, 1500, 0, 100),
        Err(ShaperError::InvalidLinkSpeed)
    );
    assert_eq!(
        calc_class_b_credits(1_000_000, 0, -1_000_000, 1_000_000, 1500, 100, 0),
        Err(ShaperError::InvalidLinkSpeed)
    );
}

#[test]
fn test_cbs_parameters_class_a() {
    let idleslope_a = 20_000;
    let link_speed = 1_000_000;
    let sendslope_a = idleslope_a - link_speed;
    let (hicredit, locredit) =
        calc_class_a_credits(idleslope_a, sendslope_a, link_speed, 1500, 1500).unwrap();

    assert_eq!(idleslope_a, 20_000);
    assert_eq!(sendslope_a, -980_000);
    assert_eq!(hicredit, 30);
    assert_eq!(locredit, -1470);
}

// Additional coverage (not in the Swift suite).

#[test]
fn frame_size_floor_and_maximum() {
    assert_eq!(calc_frame_size(tspec(0, 1)), 68 + 20);
    assert_eq!(calc_frame_size(tspec(u16::MAX, 1)), 65535 + 4 + 18 + 20);
    assert!(calculate_bandwidth_used(SrClassId::C, tspec(64, 1), true).is_err());
}

#[test]
fn cbs_slopes_for_one_class_a_stream() {
    let (a, b) = calc_cbs_slopes(&[tspec(224, 1)], &[], 1_000_000, 1500).unwrap();
    // the non-nominal frame is 267 octets: 8000 * 267 * 8 / 1000
    assert_eq!(a.idle_slope, 17088);
    assert_eq!(a.send_slope, 17088 - 1_000_000);
    assert_eq!(a.hi_credit, 26);
    assert_eq!(a.lo_credit, -262);
    assert_eq!((b.idle_slope, b.hi_credit, b.lo_credit), (0, 0, 0));
}
