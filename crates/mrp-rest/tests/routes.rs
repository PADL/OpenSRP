// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! Every route against a populated mock controller; bodies are in `golden.txt` (bless with
//! `MRP_REST_BLESS=1`), fields as the Swift handlers' structs declare them, snake-cased.

mod fixture;

use std::fmt::Write as _;
use std::time::Duration;

use mrp::AttributeEvent;
use mrp::msrp::{MsrpApplication, MsrpConfig, MsrpTspec};
use mrp_rest::{Request, Response, Status, handle};

use fixture::common::{Harness, TalkerSpec, config_timers, mock_port};

const GOLDEN: &str = "tests/golden.txt";

const ROUTES: &[&str] = &[
    "/api/device/api_version",
    "/api/avb/mrp",
    "/api/avb/mrp/port",
    "/api/avb/mrp/port/1",
    "/api/avb/mrp/port/eth1/leave_time",
    "/api/avb/mrp/port/eth2/port_number",
    "/api/avb/mvrp",
    "/api/avb/mvrp/port",
    "/api/avb/mvrp/port/1",
    "/api/avb/mvrp/port/1/enabled",
    "/api/avb/mvrp/port/eth1/port_number",
    "/api/avb/mvrp/port/1/vlan",
    "/api/avb/mvrp/port/1/vlan/2",
    "/api/avb/mvrp/port/1/vlan/2/vid",
    "/api/avb/mvrp/port/1/vlan/2/registered",
    "/api/avb/mvrp/port/1/vlan/2/declared",
    "/api/avb/mmrp",
    "/api/avb/mmrp/port",
    "/api/avb/mmrp/port/eth1",
    "/api/avb/mmrp/port/eth1/enabled",
    "/api/avb/mmrp/port/eth1/port_number",
    "/api/avb/mmrp/port/eth1/mac",
    "/api/avb/mmrp/port/eth1/mac/91:e0:f0:00:fe:01",
    "/api/avb/mmrp/port/eth1/mac/91:E0:F0:00:FE:01/mac",
    "/api/avb/mmrp/port/eth1/mac/91:e0:f0:00:fe:01/registered",
    "/api/avb/mmrp/port/eth1/mac/91:e0:f0:00:fe:01/declared",
    "/api/avb/msrp",
    "/api/avb/msrp/ignore_as_capable",
    "/api/avb/msrp/max_talker_attributes",
    "/api/avb/msrp/port",
    "/api/avb/msrp/port/eth2",
    "/api/avb/msrp/port/eth2/as_capable",
    "/api/avb/msrp/port/eth2/enabled",
    "/api/avb/msrp/port/eth2/forwarding",
    "/api/avb/msrp/port/eth2/port_number",
    "/api/avb/msrp/port/1/transmit_rate",
    "/api/avb/msrp/port/eth2/listener",
    "/api/avb/msrp/port/eth2/listener/1",
    "/api/avb/msrp/port/eth2/listener/0000000000000001/declared",
    "/api/avb/msrp/port/eth2/listener/0000000000000001/registered",
    "/api/avb/msrp/port/eth2/listener/0000000000000001/stream_id",
    "/api/avb/msrp/port/eth2/listener/0000000000000001/type",
    "/api/avb/msrp/port/eth2/sr_class",
    "/api/avb/msrp/port/eth2/sr_class/a",
    "/api/avb/msrp/port/eth2/sr_class/a/delta_bandwidth",
    "/api/avb/msrp/port/eth2/sr_class/a/domain_boundary_port",
    "/api/avb/msrp/port/eth2/sr_class/a/present",
    "/api/avb/msrp/port/eth2/sr_class/a/priority",
    "/api/avb/msrp/port/eth2/sr_class/a/sr_class_id",
    "/api/avb/msrp/port/eth2/sr_class/a/vid",
    "/api/avb/msrp/port/eth3/sr_class/b",
    "/api/avb/msrp/port/eth3/sr_class/b/domain_boundary_port",
    "/api/avb/msrp/port/1/talker",
    "/api/avb/msrp/port/1/talker/1",
    "/api/avb/msrp/port/1/talker/1/accumulated_latency",
    "/api/avb/msrp/port/1/talker/1/declared",
    "/api/avb/msrp/port/1/talker/1/destination",
    "/api/avb/msrp/port/1/talker/1/registered",
    "/api/avb/msrp/port/1/talker/1/stream_id",
    "/api/avb/msrp/port/3/talker_failed",
    "/api/avb/msrp/port/3/talker_failed/2",
    "/api/avb/msrp/port/3/talker_failed/2/accumulated_latency",
    "/api/avb/msrp/port/3/talker_failed/2/declared",
    "/api/avb/msrp/port/3/talker_failed/2/destination",
    "/api/avb/msrp/port/3/talker_failed/2/failure_code",
    "/api/avb/msrp/port/3/talker_failed/2/failure_reason",
    "/api/avb/msrp/port/3/talker_failed/2/registered",
    "/api/avb/msrp/port/3/talker_failed/2/stream_id",
    "/api/avb/msrp/port/3/talker_failed/2/system_id",
    "/api/avb/msrp/stream",
    "/api/avb/msrp/stream/1",
    "/api/avb/msrp/stream/0000000000000001/bandwidth",
    "/api/avb/msrp/stream/1/destination",
    "/api/avb/msrp/stream/1/listener",
    "/api/avb/msrp/stream/1/priority",
    "/api/avb/msrp/stream/1/rank",
    "/api/avb/msrp/stream/1/stream_id",
    "/api/avb/msrp/stream/1/talker",
    "/api/avb/msrp/stream/1/talker/port_number",
    "/api/avb/msrp/stream/1/talker/type",
    "/api/avb/msrp/stream/1/vid",
    "/api/avb/msrp/stream/2",
    "/api/avb/msrp/stream/1/listener/eth2",
    "/api/avb/msrp/stream/1/listener/eth2/connected",
    "/api/avb/msrp/stream/1/listener/2/port_number",
    "/api/avb/msrp/stream/1/listener/eth2/type",
];

fn get(h: &Harness, target: &str) -> Response {
    let request = Request {
        method: "GET",
        target,
    };
    handle(&request, &h.controller, h.now)
}

fn body(h: &Harness, target: &str) -> String {
    let response = get(h, target);
    assert_eq!(response.status, Status::Ok, "{target}");
    String::from_utf8(response.body.unwrap_or_default()).unwrap()
}

#[test]
fn every_route_matches_golden() {
    let h = fixture::populated();
    let mut actual = String::new();
    for route in ROUTES {
        let _ = write!(actual, "=== GET {route}\n{}\n", body(&h, route));
    }
    if std::env::var_os("MRP_REST_BLESS").is_some() {
        std::fs::write(GOLDEN, &actual).unwrap();
    }
    let golden = std::fs::read_to_string(GOLDEN).unwrap();
    for (a, g) in actual.split("=== ").zip(golden.split("=== ")) {
        assert_eq!(a, g);
    }
    assert_eq!(actual, golden);
}

#[test]
fn values_are_formatted_as_swift_did() {
    let h = fixture::populated();
    // streamIDString: 16 lowercase hex digits, no 0x
    assert_eq!(
        body(&h, "/api/avb/msrp/stream/1/stream_id"),
        "\"0000000000000001\""
    );
    // String(describing: TSNFailureCode)
    assert_eq!(
        body(&h, "/api/avb/msrp/port/3/talker_failed/2/failure_reason"),
        "\"insufficientBandwidth\""
    );
    // MSRPSystemID.description
    assert_eq!(
        body(&h, "/api/avb/msrp/port/3/talker_failed/2/system_id"),
        "\"0000000000001234\""
    );
    // _macAddressToString: lowercase, colon separated
    assert_eq!(
        body(&h, "/api/avb/msrp/stream/1/destination"),
        "\"91:e0:f0:00:00:01\""
    );
    // priorityAndRank.rank clear is "emergency"
    assert_eq!(body(&h, "/api/avb/msrp/stream/1/rank"), "\"emergency\"");
    assert_eq!(
        body(&h, "/api/avb/msrp/stream/1/listener/eth2/connected"),
        "true"
    );
    // LeaveTime in ms
    assert_eq!(body(&h, "/api/avb/mrp/port/1/leave_time"), "5000");
    // stream age in whole seconds since the reservation
    assert!(body(&h, "/api/avb/msrp/stream/1/listener").contains("\"stream_age\": 6"));
    assert_eq!(body(&h, "/api/device/api_version"), "\"0.0.0\"");
}

#[test]
fn undeclared_domain_reports_vo_and_mt() {
    let h = fixture::bridge();
    let sr_class = body(&h, "/api/avb/msrp/port/eth3/sr_class/a");
    assert!(sr_class.contains("\"_registrar_state\": \"MT\""));
    assert!(sr_class.contains("\"domain_boundary_port\": true"));
    assert_eq!(body(&h, "/api/avb/msrp/stream"), "[]", "an empty array");
}

#[test]
fn port_and_literal_matching() {
    let h = fixture::populated();
    let by_number = body(&h, "/api/avb/mrp/port/2");
    assert_eq!(by_number, body(&h, "/api/avb/mrp/port/eth2"));
    // FlyingFox matched literals without case and ignored empty segments
    assert_eq!(body(&h, "/API/AVB/MRP/port/eth2/"), by_number);
    assert_eq!(body(&h, "//api/avb/mrp/./port//eth2?x=1"), by_number);
    assert_eq!(body(&h, "/api/avb/mrp/port/eth%32"), by_number);
}

#[test]
fn unknown_resources_are_not_found() {
    let h = fixture::populated();
    for target in [
        "/",
        "/api",
        "/api/avb",
        "/api/device",
        "/api/avb/srp",
        "/api/avb/mrp/port/eth9",
        "/api/avb/mrp/port/02",
        "/api/avb/mrp/port/1/bogus",
        "/api/avb/mvrp/port/1/vlan/3",
        "/api/avb/mvrp/port/1/vlan/x",
        "/api/avb/mvrp/port/1/vlan/2/bogus",
        "/api/avb/mmrp/port/1/mac/91:e0:f0:00:fe:02",
        "/api/avb/mmrp/port/1/mac/91-e0-f0-00-fe-01",
        "/api/avb/msrp/port/eth2/listener/0",
        "/api/avb/msrp/port/eth2/listener/xyz",
        "/api/avb/msrp/port/eth2/listener/10000000000000001",
        "/api/avb/msrp/port/eth2/listener/2",
        "/api/avb/msrp/port/eth2/listener/1/accumulated_latency",
        "/api/avb/msrp/port/1/talker/1/failure_code",
        "/api/avb/msrp/port/1/talker/1/type",
        "/api/avb/msrp/port/eth2/sr_class/c",
        "/api/avb/msrp/port/eth2/sr_class/a/oper_idle_slope",
        "/api/avb/msrp/stream/0",
        "/api/avb/msrp/stream/3",
        "/api/avb/msrp/stream/0x1",
        "/api/avb/msrp/stream/1/listener/eth3",
        "/api/avb/msrp/stream/1/talker/bogus",
        "/api/avb/msrp/port/%zz",
    ] {
        assert_eq!(
            get(&h, target),
            Response::empty(Status::NotFound),
            "{target}"
        );
    }
    for method in ["HEAD", "POST", "PUT", "DELETE"] {
        let request = Request {
            method,
            target: "/api/avb/mrp",
        };
        assert_eq!(
            handle(&request, &h.controller, h.now).status,
            Status::NotFound
        );
    }
}

#[test]
fn absent_applications_are_not_found() {
    let mut h = Harness::new(config_timers(None, None));
    h.controller
        .enable_msrp(MsrpApplication::new(MsrpConfig::default()))
        .unwrap();
    h.add_ports(vec![mock_port(1)]);
    for target in [
        "/api/avb/mvrp",
        "/api/avb/mmrp/port",
        "/api/avb/mvrp/port/1",
    ] {
        assert_eq!(get(&h, target).status, Status::NotFound, "{target}");
    }
    assert_eq!(get(&h, "/api/avb/msrp").status, Status::Ok);
    assert_eq!(get(&h, "/api/avb/mrp").status, Status::Ok);
}

#[test]
fn largest_tspec_renders() {
    // Swift's REST path could trap computing the bandwidth of a MaxFrameSize near 65535
    let mut h = fixture::bridge();
    fixture::peer_domains(&mut h);
    let spec = TalkerSpec {
        tspec: MsrpTspec {
            max_frame_size: u16::MAX,
            max_interval_frames: u16::MAX,
        },
        ..TalkerSpec::default()
    };
    h.drive_talker(1, fixture::advertise_with(7, spec), AttributeEvent::JoinIn);
    h.advance(Duration::from_millis(500));
    let stream = body(&h, "/api/avb/msrp/stream/7");
    assert!(stream.contains("\"bandwidth\": 275049870720"), "{stream}");
    assert_eq!(get(&h, "/api/avb/msrp").status, Status::Ok);
}

#[test]
fn scaled_status_lists_every_stream() {
    let h = fixture::scaled(150);
    let streams = body(&h, "/api/avb/msrp/stream");
    assert_eq!(streams.matches("\"talker_advertise\"").count(), 150);
    let status = body(&h, "/api/avb/msrp");
    assert!(status.len() > 100_000, "{}", status.len());
    assert_eq!(
        body(&h, "/api/avb/msrp/port/eth2/sr_class/a/present"),
        "true"
    );
    assert_eq!(streams.matches("\"connected\": true").count(), 150);
}

#[test]
fn arbitrary_targets_never_panic() {
    let h = fixture::populated();
    let words = [
        "api",
        "avb",
        "mrp",
        "mvrp",
        "mmrp",
        "msrp",
        "port",
        "stream",
        "eth1",
        "eth2",
        "3",
        "1",
        "0",
        "ffffffffffffffff",
        "listener",
        "talker",
        "talker_failed",
        "sr_class",
        "a",
        "b",
        "vlan",
        "2",
        "mac",
        "91:e0:f0:00:fe:01",
        "%",
        "%e9",
        "..",
        ".",
        "",
        "?",
        "type",
    ];
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    for _ in 0..20_000 {
        let mut target = String::new();
        for _ in 0..=seed % 9 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            target.push('/');
            target.push_str(words[usize::try_from(seed % 31).unwrap()]);
        }
        let response = get(&h, &target);
        assert!(matches!(response.status, Status::Ok | Status::NotFound));
    }
}
