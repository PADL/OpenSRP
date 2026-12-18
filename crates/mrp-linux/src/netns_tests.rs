// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! `LinuxBridge` against a real kernel, in an unprivileged user and network namespace
//! (`unshare -Urn`); each test re-runs itself there and skips where that is unavailable.

use std::collections::BTreeSet;
use std::os::fd::AsFd;
use std::process::Command;
use std::time::Duration;

use mrp::model::Bridge;
use mrp::model::{MrpFlags, PortId, TimerConfiguration};
use mrp::msrp::MSRP_ETHER_TYPE;
use mrp::msrp::cbs::CbsSlopes;
use mrp::msrp::{
    MsrpApplication, MsrpBridge, MsrpConfig, SrClassId, default_sr_class_priority_map,
};
use mrp::{Applications, Eui48, Ieee802Packet, MrpController};
use netlink::IfIndex;

use crate::bridge::{LinuxBridge, MsrpEvent, PlatformEvent, Received};
use crate::config::LinuxBridgeConfig;
use crate::error::Error;
use crate::event_loop::{EventLoop, Turn};
use crate::packet::{RxSocket, TxSocket};
use crate::poller::Token;
use crate::ports::port_id;
use crate::sys;

const NETNS_ENV: &str = "MRP_LINUX_TEST_IN_NETNS";
const MVRP_GROUP: [u8; 6] = [0x01, 0x80, 0xC2, 0x00, 0x00, 0x21];
const MSRP_GROUP: [u8; 6] = [0x01, 0x80, 0xC2, 0x00, 0x00, 0x0E];
const MVRP_ETHER_TYPE: u16 = 0x88F5;
const NOW: Duration = Duration::from_secs(100);

/// True inside the namespace; outside, reruns `test` there and returns false.
fn in_netns(test: &str) -> bool {
    if std::env::var_os(NETNS_ENV).is_some() {
        return true;
    }
    let probe = Command::new("unshare")
        .args(["-Urn", "ip", "link", "add", "probe0", "type", "dummy"])
        .output();
    if !probe.is_ok_and(|o| o.status.success()) {
        eprintln!("skipping {test}: no unprivileged network namespace");
        return false;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("unshare")
        .arg("-Urn")
        .arg(exe)
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(NETNS_ENV, "1")
        .status()
        .unwrap();
    assert!(status.success(), "{test} failed in its network namespace");
    false
}

fn sh(script: &str) {
    let status = Command::new("sh").args(["-c", script]).status().unwrap();
    assert!(status.success(), "{script}");
}

fn output(script: &str) -> String {
    let out = Command::new("sh").args(["-c", script]).output().unwrap();
    assert!(out.status.success(), "{script}");
    String::from_utf8(out.stdout).unwrap()
}

fn ifindex_of(name: &str) -> IfIndex {
    let line = output(&format!("ip -o link show dev {name}"));
    IfIndex(line.split(':').next().unwrap().trim().parse().unwrap())
}

fn kernel_members(bridge: &str) -> BTreeSet<String> {
    output(&format!("ip -br link show master {bridge}"))
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(|name| name.split('@').next().unwrap_or(name).to_owned())
        .collect()
}

fn is_up(name: &str) -> bool {
    let line = output(&format!("ip -o link show dev {name}"));
    let flags = line.split('<').nth(1).unwrap().split('>').next().unwrap();
    flags.split(',').any(|f| f == "UP")
}

/// A port's tagged VIDs, PVID and untagged VIDs per `bridge vlan show`.
fn kernel_vlans(name: &str) -> (BTreeSet<u16>, Option<u16>, BTreeSet<u16>) {
    let (mut tagged, mut pvid, mut untagged) = (BTreeSet::new(), None, BTreeSet::new());
    for line in output(&format!("bridge vlan show dev {name}"))
        .lines()
        .skip(1)
    {
        let mut tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.first() == Some(&name) {
            tokens.remove(0);
        }
        let Some(vid) = tokens.first().and_then(|t| t.parse::<u16>().ok()) else {
            continue;
        };
        if tokens.contains(&"PVID") {
            pvid = Some(vid);
        }
        if tokens.contains(&"Untagged") {
            untagged.insert(vid);
        } else {
            tagged.insert(vid);
        }
    }
    (tagged, pvid, untagged)
}

fn config(bridge: &str) -> LinuxBridgeConfig {
    let mut config = LinuxBridgeConfig::new(bridge);
    config.configure_nft_drop = false;
    config.pmc_uds_path = Some(std::env::temp_dir().join("mrp-linux-test-no-ptp4l"));
    config
}

fn started(bridge: &str) -> LinuxBridge {
    let mut bridge = LinuxBridge::new(config(bridge)).unwrap();
    bridge.start(NOW).unwrap();
    bridge
}

/// Every member's link state and VLANs as the kernel reports them.
fn assert_matches_kernel(bridge: &LinuxBridge) {
    let ours: BTreeSet<String> = bridge
        .ports
        .members()
        .map(|(_, m)| m.link.name.clone())
        .collect();
    assert_eq!(ours, kernel_members(bridge.name()));
    for (index, member) in bridge.ports.members() {
        let name = &member.link.name;
        let port = bridge.ports.port(index).unwrap();
        assert_eq!(port.is_enabled, is_up(name), "{name} up");
        let (tagged, pvid, untagged) = kernel_vlans(name);
        assert_eq!(port.pvid, pvid, "{name} PVID");
        let vlans: BTreeSet<u16> = port.vlans.iter().map(|v| v.0).collect();
        assert_eq!(vlans, tagged, "{name} VLANs");
        for vid in 1..=4094 {
            let ours = bridge.ports.is_untagged(index, vid);
            assert_eq!(ours, untagged.contains(&vid), "{name} untagged {vid}");
        }
    }
}

fn ports_of(events: &[PlatformEvent]) -> BTreeSet<String> {
    events
        .iter()
        .filter_map(|e| match e {
            PlatformEvent::Port(p) => Some(p.name.clone()),
            _ => None,
        })
        .collect()
}

fn removed(events: &[PlatformEvent]) -> BTreeSet<PortId> {
    events
        .iter()
        .filter_map(|e| match e {
            PlatformEvent::PortRemoved(id) => Some(*id),
            _ => None,
        })
        .collect()
}

fn mqprio_on(name: &str) -> bool {
    output(&format!("tc qdisc show dev {name}")).contains("mqprio 9000:")
}

const MQPRIO: &str = "root handle 9000: mqprio num_tc 3 map 0 0 1 2 0 0 0 0 0 0 0 0 0 0 0 0 \
                      queues 2@0 1@2 1@3 hw 0";

#[test]
fn startup_enumerates_members() {
    if !in_netns("netns_tests::startup_enumerates_members") {
        return;
    }
    sh(
        "ip link add br0 type bridge vlan_filtering 1 && ip link add br1 type bridge \
        && for p in p0 p1; do ip link add $p type dummy && ip link set $p master br0; done \
        && ip link add q0 type dummy && ip link set q0 master br1 && ip link add d0 type dummy \
        && ip link set p0 up && bridge vlan add dev p1 vid 10 && bridge vlan del dev p1 vid 1",
    );
    let mut bridge = started("br0");
    let events = bridge.take_events();
    assert_eq!(ports_of(&events), ["p0", "p1"].map(String::from).into());
    assert_matches_kernel(&bridge);
    let p1 = bridge.ports.port(ifindex_of("p1")).unwrap();
    assert_eq!((p1.pvid, p1.vlans.len()), (None, 1));
    // only br0's own link is the bridge
    assert!(LinuxBridge::new(config("q0")).is_err());
}

#[test]
fn hot_add_and_removal() {
    if !in_netns("netns_tests::hot_add_and_removal") {
        return;
    }
    sh(
        "ip link add br0 type bridge vlan_filtering 1 && ip link add br1 type bridge \
        && for p in p0 p1 p2; do ip link add $p type dummy; done && ip link set p0 master br0",
    );
    let mut bridge = started("br0");
    let _ = bridge.take_events();
    sh("ip link set p1 master br0 && ip link set p2 master br0 && ip link set p1 up");
    bridge.handle_netlink(NOW).unwrap();
    let events = bridge.take_events();
    assert_eq!(ports_of(&events), ["p1", "p2"].map(String::from).into());
    assert!(removed(&events).is_empty());
    assert_matches_kernel(&bridge);

    // leaving, moving to another bridge and deletion are all removals
    let (p0, p1, p2) = (ifindex_of("p0"), ifindex_of("p1"), ifindex_of("p2"));
    sh("ip link set p0 nomaster && ip link set p1 master br1 && ip link del p2");
    bridge.handle_netlink(NOW).unwrap();
    let events = bridge.take_events();
    let gone = [p0, p1, p2].map(port_id).into();
    assert_eq!(removed(&events), gone);
    assert!(bridge.ports.members().next().is_none());
    // kept for the core's unconfiguration, then forgotten
    for index in [p0, p1, p2] {
        assert!(bridge.departed.contains_key(&index));
        bridge.port_removal_applied(port_id(index));
        assert!(!bridge.mentions(index));
    }
    // later changes to departed ports are not reported
    sh("ip link set p0 up");
    bridge.handle_netlink(NOW).unwrap();
    assert!(bridge.take_events().is_empty());
}

#[test]
fn vlans_before_and_after_the_link() {
    if !in_netns("netns_tests::vlans_before_and_after_the_link") {
        return;
    }
    sh("ip link add br0 type bridge vlan_filtering 1 && ip link add p0 type dummy");
    let mut bridge = started("br0");
    // the VLAN changes reach the socket before the link is handled
    sh(
        "ip link set p0 master br0 && bridge vlan add dev p0 vid 20 && \
        bridge vlan add dev p0 vid 30 pvid untagged",
    );
    let p0 = ifindex_of("p0");
    // a VLAN notification ahead of its port's link is dropped, not kept
    let early = netlink::VlanDb {
        ifindex: p0,
        entries: vec![],
    };
    bridge.events.clear();
    assert!(!bridge.ports.apply_vlan_db(&early, true));
    bridge.handle_netlink(NOW).unwrap();
    assert_matches_kernel(&bridge);
    let port = bridge.ports.port(p0).unwrap();
    assert_eq!(port.pvid, Some(30));
    // after the link: each notification applies, and a deleted PVID is no PVID
    sh("bridge vlan add dev p0 vid 40 && bridge vlan del dev p0 vid 30");
    bridge.handle_netlink(NOW).unwrap();
    let events = bridge.take_events();
    assert!(events.contains(&PlatformEvent::VlanRegistrationChanged(port_id(p0))));
    assert_matches_kernel(&bridge);
    assert_eq!(bridge.ports.pvid(p0), None);
    assert!(!bridge.ports.is_untagged(p0, 30));
}

/// Shrinks the link notification socket so a burst overruns it.
fn shrink_link_notifier(bridge: &LinuxBridge) {
    let (links, _) = bridge.notifiers().unwrap();
    sys::set_receive_buffer(links, 4096).unwrap();
}

#[test]
fn overrun_resyncs_from_fresh_dumps() {
    if !in_netns("netns_tests::overrun_resyncs_from_fresh_dumps") {
        return;
    }
    sh(
        "ip link add br0 type bridge vlan_filtering 1 && ip link add br1 type bridge \
        && for p in p0 p1 p2 p3; do ip link add $p type dummy && ip link set $p master br0; done \
        && ip link set p0 up && bridge vlan add dev p3 vid 7",
    );
    let mut bridge = started("br0");
    let _ = bridge.take_events();
    shrink_link_notifier(&bridge);
    let p1 = ifindex_of("p1");
    // during the loss: p0 flaps, p1 moves to br1, p2 loses every VLAN, p3's PVID moves
    sh(
        "ip link set p0 down && for i in $(seq 1 100); do ip link add d$i type dummy; done \
        && ip link set p0 up && ip link set p1 master br1 && bridge vlan del dev p2 vid 1 \
        && bridge vlan add dev p3 vid 7 pvid",
    );
    bridge.handle_netlink(NOW).unwrap();
    let events = bridge.take_events();
    assert_eq!(removed(&events), [port_id(p1)].into());
    assert_matches_kernel(&bridge);
    let (p2, p3) = (ifindex_of("p2"), ifindex_of("p3"));
    assert!(bridge.ports.port(p2).unwrap().vlans.is_empty());
    assert_eq!(bridge.ports.pvid(p2), None);
    assert_eq!(bridge.ports.pvid(p3), Some(7));
    // only what changed is reported; p0 ends where it started
    assert_eq!(ports_of(&events), ["p2", "p3"].map(String::from).into());
    for index in [p2, p3] {
        assert!(events.contains(&PlatformEvent::VlanRegistrationChanged(port_id(index))));
    }
    // nothing stale follows, and a later change is seen
    bridge.handle_netlink(NOW).unwrap();
    assert!(ports_of(&bridge.take_events()).is_empty());
    sh("ip link set p0 down");
    bridge.handle_netlink(NOW).unwrap();
    let events = bridge.take_events();
    assert_eq!(ports_of(&events), ["p0"].map(String::from).into());
    assert_matches_kernel(&bridge);
}

#[test]
fn failed_resync_is_retried() {
    if !in_netns("netns_tests::failed_resync_is_retried") {
        return;
    }
    sh(
        "ip link add br0 type bridge vlan_filtering 1 && ip link add p0 type dummy \
        && ip link set p0 master br0",
    );
    let mut bridge = started("br0");
    let _ = bridge.take_events();
    shrink_link_notifier(&bridge);
    // the request socket's descriptor is pointed at a file, so its requests fail
    let socket = bridge.rtnl.as_fd().try_clone_to_owned().unwrap();
    let null = std::fs::File::open("/dev/null").unwrap();
    sys::replace_fd(bridge.rtnl.as_fd(), null.as_fd()).unwrap();
    sh("for i in $(seq 1 100); do ip link add d$i type dummy; done && ip link set p0 up");
    // a failed re-read is not fatal: it is retried on the loop's deadline
    bridge.handle_netlink(NOW).unwrap();
    let retry = bridge.next_deadline().unwrap();
    assert!(retry > NOW && retry <= NOW + Duration::from_secs(1));
    bridge.handle_timeout(retry).unwrap();
    assert!(ports_of(&bridge.take_events()).is_empty());
    let retry = bridge.next_deadline().unwrap();
    sys::replace_fd(bridge.rtnl.as_fd(), socket.as_fd()).unwrap();
    bridge.handle_timeout(retry).unwrap();
    assert_eq!(
        ports_of(&bridge.take_events()),
        ["p0"].map(String::from).into()
    );
    assert_matches_kernel(&bridge);
    assert!(bridge.next_deadline().is_none_or(|d| d > retry));
}

#[test]
fn tc_overrun_rereads_priority_maps() {
    if !in_netns("netns_tests::tc_overrun_rereads_priority_maps") {
        return;
    }
    sh("ip link add br0 type bridge vlan_filtering 1 \
        && for p in p0 p1; do ip link add $p numtxqueues 4 type dummy \
        && ip link set $p master br0; done");
    sh(&format!("tc qdisc add dev p1 {MQPRIO}"));
    let mut bridge = started("br0");
    let (p0, p1) = (port_id(ifindex_of("p0")), port_id(ifindex_of("p1")));
    assert!(bridge.priority_maps.contains_key(&p1));
    let _ = bridge.take_events();
    let (_, tc) = bridge.notifiers().unwrap();
    sys::set_receive_buffer(tc, 4096).unwrap();
    // our qdisc goes on p0 and off p1 amid a burst of other qdisc changes
    sh(&format!(
        "tc qdisc add dev p0 {MQPRIO} && tc qdisc del dev p1 root \
         && for i in $(seq 1 60); do ip link add d$i type dummy \
         && tc qdisc add dev d$i root handle 1: prio && tc qdisc del dev d$i root; done"
    ));
    bridge.handle_netlink(NOW).unwrap();
    let events = bridge.take_events();
    let changes: Vec<(PortId, bool)> = events
        .iter()
        .filter_map(|e| match e {
            PlatformEvent::Msrp(MsrpEvent::SrClassPriorityMapChanged { port, removed, .. }) => {
                Some((*port, *removed))
            }
            _ => None,
        })
        .collect();
    assert_eq!(changes, [(p0, false), (p1, true)]);
    assert!(bridge.priority_maps.contains_key(&p0));
    assert!(!bridge.priority_maps.contains_key(&p1));
    // the link socket did not overrun: no port was re-read
    assert!(ports_of(&events).is_empty());
}

#[test]
fn unknown_priority_map_is_reread_on_the_next_link_change() {
    if !in_netns("netns_tests::unknown_priority_map_is_reread_on_the_next_link_change") {
        return;
    }
    sh(
        "ip link add br0 type bridge vlan_filtering 1 && ip link add p0 numtxqueues 4 type dummy \
        && ip link set p0 master br0",
    );
    sh(&format!("tc qdisc add dev p0 {MQPRIO}"));
    let mut bridge = started("br0");
    let p0 = port_id(ifindex_of("p0"));
    // as if the first read had failed
    bridge.priority_maps.remove(&p0);
    bridge.unknown_priority_maps.insert(p0);
    let _ = bridge.take_events();
    sh("ip link set p0 up");
    bridge.handle_netlink(NOW).unwrap();
    let events = bridge.take_events();
    assert!(events.iter().any(|e| matches!(
        e,
        PlatformEvent::Msrp(MsrpEvent::SrClassPriorityMapChanged { port, removed: false, .. })
            if *port == p0
    )));
    assert!(bridge.priority_maps.contains_key(&p0));
    assert!(bridge.unknown_priority_maps.is_empty());
}

#[test]
fn bridge_removal_is_fatal_and_identity_follows() {
    if !in_netns("netns_tests::bridge_removal_is_fatal_and_identity_follows") {
        return;
    }
    sh("ip link add br0 type bridge && ip link add p0 type dummy && ip link set p0 master br0");
    let mut bridge = started("br0");
    let mac = [0x02, 0, 0, 0, 0, 0x42];
    sh("ip link set br0 address 02:00:00:00:00:42 && ip link set br0 name brx");
    bridge.handle_netlink(NOW).unwrap();
    assert_eq!(bridge.name(), "brx");
    assert_eq!(bridge.bridge_address(), mac);
    sh("ip link del brx");
    assert!(matches!(
        bridge.handle_netlink(NOW),
        Err(Error::BridgeRemoved)
    ));
}

fn controller(bridge: LinuxBridge, msrp: Option<MsrpConfig>) -> crate::Controller {
    let timers = TimerConfiguration::new(None, None, None, None);
    let mut controller = MrpController::new(
        bridge,
        timers,
        MrpFlags::empty(),
        BTreeSet::new(),
        1,
        Applications::default(),
    );
    if let Some(config) = msrp {
        controller
            .enable_msrp(MsrpApplication::new(config))
            .unwrap();
    }
    controller
}

/// Runs loop turns of at most 10 ms until `done` or a second has passed.
fn run_until(event_loop: &mut EventLoop, mut done: impl FnMut(&EventLoop) -> bool) -> bool {
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
    let mut ready = Vec::new();
    for _ in 0..100 {
        let turn = event_loop
            .turn(&mut events, &mut ready, Some(Duration::from_millis(10)))
            .unwrap();
        assert_eq!(turn, Turn::Continue);
        if done(event_loop) {
            return true;
        }
    }
    false
}

#[test]
fn internal_port_has_no_queues_or_shaper_to_configure() {
    if !in_netns("netns_tests::internal_port_has_no_queues_or_shaper_to_configure") {
        return;
    }
    // net has four TX queues; the internal port's two must not size the SR classes
    sh("ip link add br0 type bridge && ip link set br0 up \
        && ip link add net numtxqueues 4 type veth peer name netp numtxqueues 4 \
        && ip link add es numtxqueues 2 type veth peer name es0 \
        && for p in net es; do ip link set $p master br0 && ip link set $p up; done \
        && ip link set netp up && ip link set es0 up \
        && ip link add br1 type bridge && ip link add nk type dummy \
        && ip link set nk master br1 && ip link set nk up");
    // alone on a bridge, an internal port has no gPTP state to track; a link that
    // reports no speed is given one, or nothing could be admitted on it
    let mut alone = config("br1");
    alone.internal_ports.insert("nk".to_owned());
    let mut alone = LinuxBridge::new(alone).unwrap();
    alone.start(NOW).unwrap();
    assert!(!alone.ptp.cache.is_tracking());
    let speedless = alone.ports.port(ifindex_of("nk")).unwrap();
    assert_eq!(speedless.link_speed, 10_000_000);
    drop(alone);

    let mut config = config("br0");
    config.internal_ports.insert("es".to_owned());
    let mut bridge = LinuxBridge::new(config).unwrap();
    bridge.start(NOW).unwrap();
    let _ = bridge.take_events();
    let port = bridge.ports.port(ifindex_of("es")).unwrap();
    let priorities = default_sr_class_priority_map();
    assert!(bridge.is_avb_capable(&port));
    assert_eq!(bridge.tx_queue_count(), Some(4));
    assert_eq!(
        bridge.sr_class_priority_map(&port),
        Some(priorities.clone())
    );
    assert_eq!(
        bridge.port_tc_max_latency(&port, mrp::Pcp::Ca).ok(),
        Some(0)
    );
    // every configuration step succeeds and leaves the interface alone
    let queues = [(SrClassId::A, 4), (SrClassId::B, 3)].into();
    bridge
        .configure_egress_queues(&port, &priorities, &queues, false)
        .unwrap();
    bridge
        .configure_ingress_queues(&port, &priorities, &queues, false)
        .unwrap();
    let slopes = CbsSlopes {
        idle_slope: 5_696,
        send_slope: -9_994_304,
        hi_credit: 1,
        lo_credit: -88,
    };
    bridge.set_credit_based_shaper(&port, 4, &slopes).unwrap();
    bridge.set_flow_control(&port, false).unwrap();
    let classes = BTreeSet::from([SrClassId::A, SrClassId::B]);
    bridge
        .configure_sr_class_filtering(&port, true, &classes, &classes)
        .unwrap();
    bridge.unconfigure_sr_class_filtering(&port).unwrap();
    let qdiscs = output("tc qdisc show dev es");
    assert!(
        !qdiscs.contains("mqprio") && !qdiscs.contains("cbs"),
        "{qdiscs}"
    );
    assert_eq!(bridge.sr_class_priority_map(&port), Some(priorities));
    // a qdisc dump re-read leaves the internal port's priorities in place
    assert!(bridge.refresh_priority_maps());
    assert!(bridge.priority_maps.contains_key(&port.id));
    // nor does a qdisc someone else puts on it, or taking the queues down, change them
    sh("tc qdisc add dev es root handle 9000: mqprio num_tc 2 \
        map 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 queues 1@0 1@1 hw 0");
    for _ in 0..20 {
        bridge.handle_netlink(NOW).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    bridge.unconfigure_egress_queues(&port).unwrap();
    assert!(output("tc qdisc show dev es").contains("mqprio"));
    assert_eq!(
        bridge.sr_class_priority_map(&port),
        Some(default_sr_class_priority_map())
    );
    // it is capable only while its link is up
    sh("ip link set es0 down");
    let mut down = false;
    for _ in 0..100 {
        bridge.handle_netlink(NOW).unwrap();
        down = !bridge.is_avb_capable(&port);
        if down {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(down, "the internal port stayed capable with its link down");
}

/// An MSRPDU frame from `source` carrying one vector of `attribute_type`.
fn msrpdu(source: [u8; 6], attribute_type: u8, first_value: &[u8], events: &[u8]) -> Vec<u8> {
    let length = u8::try_from(first_value.len()).unwrap();
    let list_length = u16::try_from(2 + first_value.len() + events.len() + 2).unwrap();
    let values = if attribute_type == 4 { 2u16 } else { 1 };
    let mut frame = MSRP_GROUP.to_vec();
    frame.extend_from_slice(&source);
    frame.extend_from_slice(&MSRP_ETHER_TYPE.to_be_bytes());
    frame.extend_from_slice(&[0, attribute_type, length]);
    frame.extend_from_slice(&list_length.to_be_bytes());
    frame.extend_from_slice(&values.to_be_bytes());
    frame.extend_from_slice(first_value);
    frame.extend_from_slice(events);
    frame.extend_from_slice(&[0; 4]);
    frame.resize(60, 0);
    frame
}

#[test]
fn stream_is_reserved_toward_internal_port() {
    if !in_netns("netns_tests::stream_is_reserved_toward_internal_port") {
        return;
    }
    // the end station's port is a plain veth: one queue, nothing to offload a shaper to
    sh(&format!(
        "ip link add br0 type bridge vlan_filtering 1 && ip link set br0 up \
        && ip link add net numtxqueues 4 type veth peer name netp numtxqueues 4 \
        && ip link add es numtxqueues 1 type veth peer name es0 \
        && for p in net es; do ip link set $p master br0 && ip link set $p up \
        && bridge vlan add dev $p vid 2; done && ip link set netp up && ip link set es0 up \
        && tc qdisc add dev net {MQPRIO}"
    ));
    let mut config = config("br0");
    config.internal_ports.insert("es".to_owned());
    let bridge = LinuxBridge::new(config).unwrap();
    let mut event_loop = EventLoop::new(controller(bridge, Some(MsrpConfig::default()))).unwrap();
    let talker = TxSocket::open(ifindex_of("netp").0).unwrap();
    let listener = TxSocket::open(ifindex_of("es0").0).unwrap();
    let (talker_mac, listener_mac) = ([0x02, 0, 0, 0, 0, 1], [0x02, 0, 0, 0, 0, 2]);
    let send = |socket: &TxSocket, frame: Vec<u8>| {
        socket.send(MSRP_GROUP, MSRP_ETHER_TYPE, &frame).unwrap();
    };
    // both neighbours declare SR classes B and A (JoinIn, JoinIn) on VLAN 2
    let domain = [5, 2, 0, 2];
    send(&talker, msrpdu(talker_mac, 4, &domain, &[42]));
    send(&listener, msrpdu(listener_mac, 4, &domain, &[42]));
    // a class A Talker Advertise (New) from the network, then a Listener Ready (JoinIn)
    let stream = [0x02, 0, 0, 0, 0, 1, 0, 1];
    let mut advertise = stream.to_vec();
    advertise.extend_from_slice(&[0x91, 0xE0, 0xF0, 0, 0xFE, 1, 0, 2, 0, 224, 0, 1, 0x70]);
    advertise.extend_from_slice(&1000u32.to_be_bytes());
    send(&talker, msrpdu(talker_mac, 1, &advertise, &[0]));
    let reserved = |_: &EventLoop| output("bridge mdb show").contains("port es grp 91:e0:f0");
    assert!(!run_until(&mut event_loop, reserved));
    send(&listener, msrpdu(listener_mac, 3, &stream, &[36, 0x80]));
    assert!(
        run_until(&mut event_loop, reserved),
        "no reservation entry toward the internal port: {}",
        output("bridge mdb show")
    );
    assert!(!output("tc qdisc show dev es").contains("cbs"));
    drop(event_loop.shutdown());
}

#[test]
fn departed_port_is_unconfigured() {
    if !in_netns("netns_tests::departed_port_is_unconfigured") {
        return;
    }
    // veth reports 10 Gb/s full duplex and four TX channels: AVB capable once running
    sh("ip link add br0 type bridge && ip link set br0 up \
        && for p in v0 w0; do ip link add $p numtxqueues 4 type veth peer name ${p}p numtxqueues 4 \
        && ip link set $p master br0 && ip link set $p up && ip link set ${p}p up; done");
    let bridge = LinuxBridge::new(config("br0")).unwrap();
    let msrp = MsrpConfig {
        configure_egress_queues: true,
        ..MsrpConfig::default()
    };
    let mut event_loop = EventLoop::new(controller(bridge, Some(msrp))).unwrap();
    let (v0, w0) = (ifindex_of("v0"), ifindex_of("w0"));
    assert!(event_loop.controller().port(port_id(v0)).is_some());
    assert!(event_loop.controller().bridge().ptp.cache.is_tracking());
    // these ports cannot offload, so the SR class queues are installed in software here
    sh(&format!(
        "tc qdisc add dev v0 {MQPRIO} && tc qdisc add dev w0 {MQPRIO}"
    ));
    let seen = run_until(&mut event_loop, |l| {
        let maps = &l.controller().bridge().priority_maps;
        maps.contains_key(&port_id(v0)) && maps.contains_key(&port_id(w0))
    });
    assert!(seen && mqprio_on("v0"));
    // one leaves the bridge, the other disappears altogether
    sh("ip link set v0 nomaster && ip link del w0");
    let forgotten = run_until(&mut event_loop, |l| {
        let bridge = l.controller().bridge();
        !bridge.mentions(v0) && !bridge.mentions(w0)
    });
    assert!(forgotten, "the departed ports are still cached");
    assert!(
        !mqprio_on("v0"),
        "the departed port kept its SR class queues"
    );
    assert!(event_loop.controller().port(port_id(v0)).is_none());
    drop(event_loop.shutdown());
}

fn wait_frame(bridge: &LinuxBridge, buf: &mut [u8], timeout_ms: i32) -> Option<(PortId, usize)> {
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
    let mut ready = Vec::new();
    bridge
        .poller()
        .wait(&mut events, timeout_ms, &mut ready)
        .unwrap();
    for token in ready.into_iter().filter(|t| t.0 >= Token::FIRST_RX.0) {
        if let Received::Frame(port, n) = bridge.recv(token, buf) {
            return Some((port, n));
        }
    }
    None
}

fn frame(source: [u8; 6], ether_type: u16) -> Vec<u8> {
    let mut frame = MVRP_GROUP.to_vec();
    frame.extend_from_slice(&source);
    frame.extend_from_slice(&ether_type.to_be_bytes());
    frame.resize(60, 0xA5);
    frame
}

#[test]
fn frames_through_packet_sockets() {
    if !in_netns("netns_tests::frames_through_packet_sockets") {
        return;
    }
    sh("ip link add br0 type bridge && ip link set br0 up \
        && ip link add v0 type veth peer name v1 && ip link set v0 master br0 \
        && ip link set v0 up && ip link set v1 up");
    let mut bridge = started("br0");
    bridge
        .register_group_address(Eui48(MVRP_GROUP), MVRP_ETHER_TYPE)
        .unwrap();
    let (v0, v1) = (ifindex_of("v0"), ifindex_of("v1"));
    let peer_mac = [0x02, 0, 0, 0, 0, 1];
    let peer = TxSocket::open(v1.0).unwrap();
    let mut buf = [0u8; 2048];

    // an MRP frame to the application's group address arrives
    let mrp = frame(peer_mac, MVRP_ETHER_TYPE);
    peer.send(MVRP_GROUP, MVRP_ETHER_TYPE, &mrp).unwrap();
    let (port, n) = wait_frame(&bridge, &mut buf, 1000).expect("MVRP frame");
    assert_eq!((port, &buf[..n]), (port_id(v0), &mrp[..]));

    // another ethertype to the same group does not
    let other = frame(peer_mac, 0x88F6);
    peer.send(MVRP_GROUP, 0x88F6, &other).unwrap();
    assert!(wait_frame(&bridge, &mut buf, 200).is_none());

    // our own frame leaves the port but is not received back
    let watch = RxSocket::open(v1.0, peer_mac, MVRP_GROUP, MVRP_ETHER_TYPE).unwrap();
    let port = bridge.ports.port(v0).unwrap();
    let packet = Ieee802Packet {
        dest_mac_address: Eui48(MVRP_GROUP),
        source_mac_address: port.mac_address,
        tci: None,
        ether_type: MVRP_ETHER_TYPE,
        payload: vec![0; 46],
    };
    bridge.tx(&port, &packet).unwrap();
    assert!(wait_frame(&bridge, &mut buf, 200).is_none());
    let mut sent = None;
    for _ in 0..100 {
        if let Ok(n) = watch.recv(&mut buf) {
            sent = Some(n);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let n = sent.expect("our frame on the wire");
    assert_eq!(&buf[..6], &MVRP_GROUP);
    assert_eq!(&buf[12..14], &MVRP_ETHER_TYPE.to_be_bytes());
    assert!(n >= 14 + 46);
}

#[test]
fn sigterm_stops_the_loop() {
    if !in_netns("netns_tests::sigterm_stops_the_loop") {
        return;
    }
    sh("ip link add br0 type bridge && ip link add p0 type dummy && ip link set p0 master br0");
    let bridge = LinuxBridge::new(config("br0")).unwrap();
    let mut event_loop = EventLoop::new(controller(bridge, None)).unwrap();
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
    let mut ready = Vec::new();
    sys::signal_current_thread(libc::SIGTERM).unwrap();
    let mut stopped = false;
    for _ in 0..100 {
        let turn = event_loop
            .turn(&mut events, &mut ready, Some(Duration::from_millis(10)))
            .unwrap();
        if turn == Turn::Stop {
            stopped = true;
            break;
        }
    }
    assert!(stopped, "SIGTERM did not stop the loop");
    // without MSRP no port's gPTP state is tracked
    assert!(!event_loop.controller().bridge().ptp.cache.wants_events());
    // the clean shutdown path runs and hands back the controller
    let controller = event_loop.shutdown();
    assert_eq!(controller.bridge().name(), "br0");
}
