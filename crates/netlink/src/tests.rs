// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Golden-byte encoder tests, decoder tests and unprivileged live smoke tests.
//! Expected bytes are spelled out from the UAPI struct layouts (little-endian
//! host), independently of the builder.

#![cfg(target_endian = "little")]

use crate::genl::{self, DevlinkParamCmode, DevlinkPort};
use crate::msg::{Messages, NlMsg};
use crate::nftables;
use crate::rtnl::{self, bridge, dcb, link, tc};
use crate::*;
use std::os::fd::AsFd;

/// `nlmsghdr` with zero sequence number and port id.
fn nlh(len: u32, kind: u16, flags: u16) -> Vec<u8> {
    let mut v = len.to_le_bytes().to_vec();
    v.extend_from_slice(&kind.to_le_bytes());
    v.extend_from_slice(&flags.to_le_bytes());
    v.extend_from_slice(&[0; 8]);
    v
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn check(actual: &[u8], expected: &[u8]) {
    assert_eq!(actual.len(), expected.len(), "length");
    assert_eq!(actual, expected);
}

fn vid(v: u16) -> Vid {
    Vid::try_from(v).unwrap()
}

const MAC: MacAddr = [0x91, 0xe0, 0xf0, 0x00, 0xfe, 0x01];

#[test]
fn get_links() {
    let ifi = [7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let ext_mask = [8, 0, 29, 0, 19, 0, 0, 0];
    let expected = cat(&[&nlh(40, 18, 0x305), &ifi, &ext_mask]);
    check(&link::build_get_links(rtnl::AF_BRIDGE), &expected);
}

#[test]
fn get_bridge_vlans() {
    let expected = cat(&[&nlh(24, 114, 0x305), &[7, 0, 0, 0, 0, 0, 0, 0]]);
    check(&bridge::build_get_bridge_vlans(), &expected);
}

#[test]
fn get_qdiscs() {
    let tcm = [0, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    check(
        &tc::build_get_qdiscs(IfIndex(5)),
        &cat(&[&nlh(36, 38, 0x305), &tcm]),
    );
}

const PORT_IFI: [u8; 16] = [7, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

#[test]
fn add_bridge_vlan() {
    let flags = BridgeVlanFlags::DYNAMIC | BridgeVlanFlags::UNTAGGED;
    let af_spec = [12, 0, 26, 0x80, 8, 0, 2, 0, 0x84, 0, 100, 0];
    let expected = cat(&[&nlh(44, 19, 0x505), &PORT_IFI, &af_spec]);
    check(
        &bridge::build_add_bridge_vlan(IfIndex(5), vid(100), flags, false),
        &expected,
    );

    let af_spec = [
        20, 0, 26, 0x80, 6, 0, 0, 0, 2, 0, 0, 0, 8, 0, 2, 0, 0x02, 0, 1, 0,
    ];
    let expected = cat(&[&nlh(52, 19, 0x505), &PORT_IFI, &af_spec]);
    let pvid = BridgeVlanFlags::PVID;
    check(
        &bridge::build_add_bridge_vlan(IfIndex(5), vid(1), pvid, true),
        &expected,
    );
}

#[test]
fn del_bridge_vlan() {
    let af_spec = [12, 0, 26, 0x80, 8, 0, 2, 0, 0, 0, 100, 0];
    let expected = cat(&[&nlh(44, 17, 0x5), &PORT_IFI, &af_spec]);
    check(
        &bridge::build_del_bridge_vlan(IfIndex(5), vid(100), false),
        &expected,
    );
}

fn mdb_entry(state: u8, vid: u16) -> Vec<u8> {
    let mut e = vec![32, 0, 1, 0, 5, 0, 0, 0, state, 0];
    e.extend_from_slice(&vid.to_le_bytes());
    e.extend_from_slice(&MAC);
    e.extend_from_slice(&[0; 10]); // rest of the address union
    e.extend_from_slice(&[0, 0, 0, 0]); // proto 0 (L2) and tail padding
    e
}

#[test]
fn add_mdb() {
    let bpm = [7, 0, 0, 0, 3, 0, 0, 0];
    let expected = cat(&[&nlh(56, 84, 0x505), &bpm, &mdb_entry(2, 2)]);
    let state = MdbState::DynamicReservation;
    check(
        &bridge::build_add_mdb(IfIndex(3), IfIndex(5), MAC, Some(vid(2)), state),
        &expected,
    );
}

#[test]
fn del_mdb() {
    let bpm = [7, 0, 0, 0, 3, 0, 0, 0];
    let expected = cat(&[&nlh(56, 85, 0x5), &bpm, &mdb_entry(1, 0)]);
    check(
        &bridge::build_del_mdb(IfIndex(3), IfIndex(5), MAC, None),
        &expected,
    );
}

const UNICAST: MacAddr = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];

#[test]
fn add_fdb() {
    let ndm = [7, 0, 0, 0, 5, 0, 0, 0, 0xc0, 0, 0x06, 0];
    let lladdr = [10, 0, 2, 0, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0, 0];
    let master = [8, 0, 9, 0, 3, 0, 0, 0];
    let expected = cat(&[&nlh(48, 28, 0x505), &ndm, &lladdr, &master]);
    check(
        &bridge::build_add_fdb(IfIndex(3), IfIndex(5), UNICAST),
        &expected,
    );

    // the bridge itself: NTF_SELF only, no NDA_MASTER
    let ndm = [7, 0, 0, 0, 3, 0, 0, 0, 0xc0, 0, 0x02, 0];
    let expected = cat(&[&nlh(40, 28, 0x505), &ndm, &lladdr]);
    check(
        &bridge::build_add_fdb(IfIndex(3), IfIndex(3), UNICAST),
        &expected,
    );
}

#[test]
fn del_fdb() {
    let ndm = [7, 0, 0, 0, 5, 0, 0, 0, 0xc0, 0, 0x06, 0];
    let lladdr = [10, 0, 2, 0, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0, 0];
    let master = [8, 0, 9, 0, 3, 0, 0, 0];
    let vlan = [6, 0, 5, 0, 10, 0, 0, 0];
    let expected = cat(&[&nlh(56, 29, 0x5), &ndm, &lladdr, &master, &vlan]);
    check(
        &bridge::build_del_fdb(IfIndex(3), IfIndex(5), UNICAST, Some(vid(10))),
        &expected,
    );
}

#[test]
fn flush_dynamic_fdb() {
    let ndm = [7, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0x06, 0];
    let mask = [6, 0, 16, 0, 0x80, 0, 0, 0];
    let vlan = [6, 0, 5, 0, 10, 0, 0, 0];
    let expected = cat(&[&nlh(44, 29, 0x205), &ndm, &mask, &vlan]);
    check(
        &bridge::build_flush_dynamic_fdb(IfIndex(5), Some(vid(10))),
        &expected,
    );
    let expected = cat(&[&nlh(36, 29, 0x205), &ndm, &mask]);
    check(
        &bridge::build_flush_dynamic_fdb(IfIndex(5), None),
        &expected,
    );
}

fn tcmsg(ifindex: u8, handle: u32, parent: u32, info: u32) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 0, ifindex, 0, 0, 0];
    v.extend_from_slice(&handle.to_le_bytes());
    v.extend_from_slice(&parent.to_le_bytes());
    v.extend_from_slice(&info.to_le_bytes());
    v
}

const KIND_MQPRIO: [u8; 12] = [11, 0, 1, 0, b'm', b'q', b'p', b'r', b'i', b'o', 0, 0];

fn sample_mqprio() -> Mqprio {
    Mqprio::new(3, [(3, 2), (2, 1)], &[(2, 0), (1, 2), (1, 3)], true)
        .unwrap()
        .mode(MqprioMode::Dcb)
        .shaper(MqprioShaper::Dcb)
}

#[test]
fn add_mqprio() {
    let mut options = vec![104, 0, 2, 0x80];
    options.push(3); // num_tc
    options.extend_from_slice(&[0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    options.push(1); // hw
    let mut count = [0u8; 32];
    count[..6].copy_from_slice(&[2, 0, 1, 0, 1, 0]);
    let mut offset = [0u8; 32];
    offset[..6].copy_from_slice(&[0, 0, 2, 0, 3, 0]);
    options.extend_from_slice(&count);
    options.extend_from_slice(&offset);
    options.extend_from_slice(&[0, 0]); // align past the 82-byte qopt
    options.extend_from_slice(&[6, 0, 1, 0, 0, 0, 0, 0, 6, 0, 2, 0, 0, 0, 0, 0]);
    let header = tcmsg(5, 0x9000_0000, 0xFFFF_FFFF, 0);
    let expected = cat(&[&nlh(152, 36, 0x505), &header, &KIND_MQPRIO, &options]);
    let actual = tc::build_add_mqprio(
        IfIndex(5),
        TcHandle::new(0x9000, 0),
        TcHandle::ROOT,
        &sample_mqprio(),
    );
    check(&actual, &expected);
}

#[test]
fn mqprio_validation() {
    assert!(Mqprio::new(2, [(16, 0)], &[], true).is_err());
    assert!(Mqprio::new(2, [(1, 3)], &[], true).is_err());
    assert!(Mqprio::new(2, [], &[(1, 0); 17], true).is_err());
}

#[test]
fn del_mqprio() {
    let header = tcmsg(5, 0x9000_0000, 0xFFFF_FFFF, 0);
    let expected = cat(&[&nlh(48, 37, 0x5), &header, &KIND_MQPRIO]);
    let actual = tc::build_del_mqprio(IfIndex(5), TcHandle::new(0x9000, 0), TcHandle::ROOT);
    check(&actual, &expected);
}

#[test]
fn add_cbs() {
    let cbs = Cbs {
        offload: true,
        hicredit: 100,
        locredit: -200,
        idleslope: 5000,
        sendslope: -995_000,
    };
    let mut options = vec![28, 0, 2, 0x80, 24, 0, 1, 0, 1, 0, 0, 0];
    for v in [100i32, -200, 5000, -995_000] {
        options.extend_from_slice(&v.to_le_bytes());
    }
    let kind = [8, 0, 1, 0, b'c', b'b', b's', 0];
    let header = tcmsg(5, 0, 0x9000_0001, 0);
    let expected = cat(&[&nlh(72, 36, 0x505), &header, &kind, &options]);
    let parent = TcHandle::new(0x9000, 1);
    check(
        &tc::build_add_cbs(IfIndex(5), TcHandle::UNSPEC, parent, cbs),
        &expected,
    );
}

#[test]
fn replace_with_fq_codel() {
    let kind = [
        13, 0, 1, 0, b'f', b'q', b'_', b'c', b'o', b'd', b'e', b'l', 0, 0, 0, 0,
    ];
    let header = tcmsg(5, 0, 0x9000_0001, 0);
    let expected = cat(&[&nlh(52, 36, 0x505), &header, &kind]);
    let parent = TcHandle::new(0x9000, 1);
    check(
        &tc::build_replace_with_fq_codel(IfIndex(5), TcHandle::UNSPEC, parent),
        &expected,
    );
}

#[test]
fn clsact() {
    let kind = [11, 0, 1, 0, b'c', b'l', b's', b'a', b'c', b't', 0, 0];
    let header = tcmsg(5, 0xFFFF_0000, 0xFFFF_FFF1, 0);
    let expected = cat(&[&nlh(48, 36, 0x505), &header, &kind]);
    check(&tc::build_add_clsact(IfIndex(5)), &expected);
    let expected = cat(&[&nlh(48, 37, 0x5), &header, &kind]);
    check(&tc::build_del_clsact(IfIndex(5)), &expected);
}

const KIND_FLOWER: [u8; 12] = [11, 0, 1, 0, b'f', b'l', b'o', b'w', b'e', b'r', 0, 0];
// tcm_info = pref << 16 | htons(ETH_P_8021Q)
const FLOWER_INFO: u32 = 0xB001_0081;

#[test]
fn add_flower_reservation_drop() {
    let mut options = vec![68, 0, 2, 0x80];
    options.extend_from_slice(&[5, 0, 24, 0, 3, 0, 0, 0]); // KEY_VLAN_PRIO
    options.extend_from_slice(&[5, 0, 112, 0, 0, 0, 0, 0]); // DYNAMIC_RESERVATION_HIT
    options.extend_from_slice(&[48, 0, 3, 0x80, 44, 0, 1, 0x80]); // ACT, action 1
    options.extend_from_slice(&[9, 0, 1, 0, b'g', b'a', b'c', b't', 0, 0, 0, 0]);
    options.extend_from_slice(&[28, 0, 2, 0x80, 24, 0, 2, 0]); // ACT_OPTIONS, GACT_PARMS
    options.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let header = tcmsg(5, 0, 0xFFFF_FFF2, FLOWER_INFO);
    let expected = cat(&[&nlh(116, 44, 0x505), &header, &KIND_FLOWER, &options]);
    check(
        &tc::build_add_flower_reservation_drop(IfIndex(5), 3, 0xB001),
        &expected,
    );
}

#[test]
fn add_flower_priority_regen() {
    let mut options = vec![112, 0, 2, 0x80];
    options.extend_from_slice(&[5, 0, 24, 0, 3, 0, 0, 0]);
    options.extend_from_slice(&[100, 0, 3, 0x80, 96, 0, 1, 0x80]);
    options.extend_from_slice(&[10, 0, 1, 0, b'p', b'e', b'd', b'i', b't', 0, 0, 0]);
    options.extend_from_slice(&[80, 0, 2, 0x80, 52, 0, 4, 0]); // ACT_OPTIONS, PARMS_EX
    // tc_pedit_sel: tc_gen (action PIPE), nkeys 1, flags 0, padding
    options.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    options.extend_from_slice(&[1, 0, 0, 0]);
    // tc_pedit_key: mask (network order), val, off 12, at, offmask, shift
    options.extend_from_slice(&[0xff, 0xff, 0x1f, 0xff, 0, 0, 0, 0, 12, 0, 0, 0]);
    options.extend_from_slice(&[0; 12]);
    options.extend_from_slice(&[24, 0, 5, 0x80, 20, 0, 6, 0x80]); // KEYS_EX, KEY_EX
    options.extend_from_slice(&[6, 0, 1, 0, 1, 0, 0, 0, 6, 0, 2, 0, 0, 0, 0, 0]);
    let header = tcmsg(5, 0, 0xFFFF_FFF2, 0xC001_0081);
    let expected = cat(&[&nlh(160, 44, 0x505), &header, &KIND_FLOWER, &options]);
    check(
        &tc::build_add_flower_priority_regen(IfIndex(5), 3, 0xC001),
        &expected,
    );
}

#[test]
fn del_flower() {
    let header = tcmsg(5, 0, 0xFFFF_FFF2, FLOWER_INFO);
    let expected = cat(&[&nlh(48, 45, 0x5), &header, &KIND_FLOWER]);
    check(&tc::build_del_flower(IfIndex(5), 0xB001), &expected);
}

const IFNAME_ETH0: [u8; 12] = [9, 0, 1, 0, b'e', b't', b'h', b'0', 0, 0, 0, 0];

#[test]
fn dcb_ieee_get() {
    let expected = cat(&[&nlh(32, 78, 0x5), &[0, 21, 0, 0], &IFNAME_ETH0]);
    check(&dcb::build_dcb_ieee_get("eth0"), &expected);
}

#[test]
fn dcb_apps() {
    let apps = [DcbApp::pcp(3, 2), DcbApp::pcp(2, 1)];
    let ieee = [
        24, 0, 13, 0x80, 20, 0, 3, 0x80, 8, 0, 2, 0, 255, 2, 3, 0, 8, 0, 2, 0, 255, 1, 2, 0,
    ];
    let expected = cat(&[&nlh(56, 79, 0x5), &[0, 20, 0, 0], &IFNAME_ETH0, &ieee]);
    check(&dcb::build_dcb_add_apps("eth0", &apps), &expected);
    let expected = cat(&[&nlh(56, 79, 0x5), &[0, 27, 0, 0], &IFNAME_ETH0, &ieee]);
    check(&dcb::build_dcb_del_apps("eth0", &apps), &expected);
    // a standard selector uses DCB_ATTR_IEEE_APP; empty nests are dropped
    let ethertype = DcbApp {
        selector: 1,
        priority: 4,
        protocol: 0x22f0,
    };
    let encoded = dcb::build_dcb_add_apps("eth0", &[ethertype]);
    assert_eq!(&encoded[40..48], &[8, 0, 1, 0, 1, 4, 0xf0, 0x22]);
    let expected = cat(&[&nlh(32, 79, 0x5), &[0, 20, 0, 0], &IFNAME_ETH0]);
    check(&dcb::build_dcb_add_apps("eth0", &[]), &expected);
}

#[test]
fn genl_get_family() {
    let name = [11, 0, 2, 0, b'n', b'l', b'c', b't', b'r', b'l', 0, 0];
    let expected = cat(&[&nlh(32, 16, 0x5), &[3, 1, 0, 0], &name]);
    check(&genl::build_get_family("nlctrl"), &expected);
}

#[test]
fn devlink_requests() {
    let expected = cat(&[&nlh(20, 20, 0x305), &[5, 1, 0, 0]]);
    check(&genl::build_devlink_port_dump(20), &expected);

    let port = DevlinkPort {
        bus_name: "mdio_bus".into(),
        dev_name: "dsa0".into(),
        port_index: 3,
        netdev_ifindex: Some(IfIndex(5)),
        netdev_name: None,
    };
    let body: &[&[u8]] = &[
        &[48, 1, 0, 0],
        &[
            13, 0, 1, 0, b'm', b'd', b'i', b'o', b'_', b'b', b'u', b's', 0, 0, 0, 0,
        ],
        &[9, 0, 2, 0, b'd', b's', b'a', b'0', 0, 0, 0, 0],
        &[8, 0, 3, 0, 3, 0, 0, 0],
        &[12, 0, 81, 0, b'a', b'v', b'b', b'_', b'c', b'f', b'g', 0],
        &[5, 0, 83, 0, 2, 0, 0, 0],
        &[6, 0, 86, 0, 0x00, 0xc0, 0, 0],
        &[5, 0, 87, 0, 0, 0, 0, 0],
    ];
    let expected = cat(&[&nlh(92, 20, 0x5), &body.concat()]);
    let actual = genl::build_devlink_port_param_set_u16(
        20,
        &port,
        "avb_cfg",
        0xC000,
        DevlinkParamCmode::Runtime,
    );
    check(&actual, &expected);
}

fn nfnl_hdr(len: u32, kind: u16, flags: u16, seq: u32) -> Vec<u8> {
    let mut v = len.to_le_bytes().to_vec();
    v.extend_from_slice(&kind.to_le_bytes());
    v.extend_from_slice(&flags.to_le_bytes());
    v.extend_from_slice(&seq.to_le_bytes());
    v.extend_from_slice(&[0; 4]);
    v
}

const BATCH_NFGEN: [u8; 4] = [0, 0, 0, 10];
const BRIDGE_NFGEN: [u8; 4] = [7, 0, 0, 0];
const TABLE_MRPD: [u8; 12] = [9, 0, 1, 0, b'm', b'r', b'p', b'd', 0, 0, 0, 0];
const CHAIN_PREROUTING: [u8; 16] = [
    15, 0, 3, 0, b'p', b'r', b'e', b'r', b'o', b'u', b't', b'i', b'n', b'g', 0, 0,
];

#[test]
fn nft_create_table() {
    let (bytes, acks, next) = nftables::build_create_drop_table(1, "mrpd", "prerouting").finish();
    let chain_body: &[&[u8]] = &[
        &BRIDGE_NFGEN,
        &TABLE_MRPD,
        &CHAIN_PREROUTING,
        // hook nest: hooknum 0, priority -300, both big-endian
        &[
            20, 0, 4, 0x80, 8, 0, 1, 0, 0, 0, 0, 0, 8, 0, 2, 0, 0xff, 0xff, 0xfe, 0xd4,
        ],
        &[8, 0, 5, 0, 0, 0, 0, 1],
        &[11, 0, 7, 0, b'f', b'i', b'l', b't', b'e', b'r', 0, 0],
    ];
    let expected = cat(&[
        &nfnl_hdr(20, 16, 0x1, 1),
        &BATCH_NFGEN,
        &nfnl_hdr(40, 0x0a00, 0x405, 2),
        &BRIDGE_NFGEN,
        &TABLE_MRPD,
        &[8, 0, 2, 0, 0, 0, 0, 2],
        &nfnl_hdr(88, 0x0a03, 0x405, 3),
        &chain_body.concat(),
        &nfnl_hdr(20, 17, 0x1, 4),
        &BATCH_NFGEN,
    ]);
    check(&bytes, &expected);
    assert_eq!(acks, [2, 3]);
    assert_eq!(next, 5);
}

#[test]
fn nft_add_drop() {
    let mac = [0x01, 0x80, 0xc2, 0x00, 0x00, 0x21];
    let (bytes, acks, next) =
        nftables::build_add_drop(5, "mrpd", "prerouting", "br0", mac).finish();
    let exprs: &[&[u8]] = &[
        &[232, 0, 4, 0x80],
        // meta bri_iifname -> reg 1
        &[
            36, 0, 1, 0x80, 9, 0, 1, 0, b'm', b'e', b't', b'a', 0, 0, 0, 0,
        ],
        &[
            20, 0, 2, 0x80, 8, 0, 2, 0, 0, 0, 0, 17, 8, 0, 1, 0, 0, 0, 0, 1,
        ],
        // cmp reg 1 == "br0\0"
        &[44, 0, 1, 0x80, 8, 0, 1, 0, b'c', b'm', b'p', 0],
        &[
            32, 0, 2, 0x80, 8, 0, 1, 0, 0, 0, 0, 1, 8, 0, 2, 0, 0, 0, 0, 0,
        ],
        &[12, 0, 3, 0x80, 8, 0, 1, 0, b'b', b'r', b'0', 0],
        // payload ll[0:6] -> reg 1
        &[
            52, 0, 1, 0x80, 12, 0, 1, 0, b'p', b'a', b'y', b'l', b'o', b'a', b'd', 0,
        ],
        &[
            36, 0, 2, 0x80, 8, 0, 1, 0, 0, 0, 0, 1, 8, 0, 2, 0, 0, 0, 0, 0,
        ],
        &[8, 0, 3, 0, 0, 0, 0, 0, 8, 0, 4, 0, 0, 0, 0, 6],
        // cmp reg 1 == mac
        &[48, 0, 1, 0x80, 8, 0, 1, 0, b'c', b'm', b'p', 0],
        &[
            36, 0, 2, 0x80, 8, 0, 1, 0, 0, 0, 0, 1, 8, 0, 2, 0, 0, 0, 0, 0,
        ],
        &[
            16, 0, 3, 0x80, 10, 0, 1, 0, 0x01, 0x80, 0xc2, 0x00, 0x00, 0x21, 0, 0,
        ],
        // immediate verdict drop
        &[48, 0, 1, 0x80, 14, 0, 1, 0],
        &[
            b'i', b'm', b'm', b'e', b'd', b'i', b'a', b't', b'e', 0, 0, 0,
        ],
        &[28, 0, 2, 0x80, 8, 0, 1, 0, 0, 0, 0, 0],
        &[16, 0, 2, 0x80, 12, 0, 2, 0x80, 8, 0, 1, 0, 0, 0, 0, 0],
    ];
    let expected = cat(&[
        &nfnl_hdr(20, 16, 0x1, 5),
        &BATCH_NFGEN,
        &nfnl_hdr(280, 0x0a06, 0xc05, 6),
        &BRIDGE_NFGEN,
        &TABLE_MRPD,
        // NFTA_RULE_CHAIN
        &[
            15, 0, 2, 0, b'p', b'r', b'e', b'r', b'o', b'u', b't', b'i', b'n', b'g', 0, 0,
        ],
        &exprs.concat(),
        &nfnl_hdr(20, 17, 0x1, 7),
        &BATCH_NFGEN,
    ]);
    check(&bytes, &expected);
    assert_eq!(acks, [6]);
    assert_eq!(next, 8);
}

// ---- decoders ----

fn first(buf: &[u8]) -> NlMsg<'_> {
    Messages::new(buf).next().unwrap().unwrap()
}

/// An `AF_BRIDGE` `RTM_NEWLINK` for port 5 of bridge 3 in state forwarding,
/// with VLAN 1 (PVID, untagged) and the range 10-12 (dynamic).
fn bridge_port_link() -> Vec<u8> {
    Message::new(rtnl::RTM_NEWLINK, NlmFlags::empty())
        .header(&[7, 0, 1, 0, 5, 0, 0, 0, 0x43, 0x10, 0, 0, 0, 0, 0, 0])
        .attr_str(link::IFLA_IFNAME, "lan1")
        .attr_u32(link::IFLA_MASTER, 3)
        .attr_u32(link::IFLA_MTU, 1500)
        .attr_u8(link::IFLA_OPERSTATE, 6)
        .attr(link::IFLA_ADDRESS, &UNICAST)
        .nest(link::IFLA_PROTINFO, |m| {
            m.attr_u8(link::IFLA_BRPORT_STATE, 3)
        })
        .nest(link::IFLA_AF_SPEC, |m| {
            m.attr(bridge::IFLA_BRIDGE_VLAN_INFO, &[0x06, 0, 1, 0])
                .attr(bridge::IFLA_BRIDGE_VLAN_INFO, &[0x88, 0, 10, 0])
                .attr(bridge::IFLA_BRIDGE_VLAN_INFO, &[0x90, 0, 12, 0])
        })
        .finish()
}

#[test]
fn parse_bridge_port_link() {
    let buf = bridge_port_link();
    let link = Link::parse(&first(&buf)).unwrap();
    assert_eq!(link.index(), IfIndex(5));
    assert_eq!(link.name, "lan1");
    assert_eq!(link.master, Some(IfIndex(3)));
    assert_eq!(link.mtu, 1500);
    assert_eq!(link.address, Some(UNICAST));
    assert!(link.is_bridge() && !link.is_bridge_self() && !link.is_vlan());
    assert!(link.is_up() && link.is_running());
    assert_eq!(link.port_state, Some(BridgePortState::Forwarding));
    assert_eq!(link.bridge_pvid(), Some(vid(1)));
    let vids: Vec<u16> = link
        .bridge_vids()
        .unwrap()
        .iter()
        .map(|v| v.get())
        .collect();
    assert_eq!(vids, [1, 10, 11, 12]);
    assert_eq!(link.bridge_untagged_vids().unwrap().len(), 1);
    let vlans = link.bridge_vlans.as_ref().unwrap();
    assert!(vlans[1].is_dynamic() && !vlans[1].is_pvid());
    assert!(!vlans[1].flags.contains(BridgeVlanFlags::RANGE_BEGIN));
}

#[test]
fn parse_unspec_links() {
    let buf = Message::new(rtnl::RTM_NEWLINK, NlmFlags::empty())
        .header(&[0, 0, 1, 0, 3, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0])
        .attr_str(link::IFLA_IFNAME, "br0")
        .attr_u32(link::IFLA_NUM_TX_QUEUES, 8)
        .nest(link::IFLA_LINKINFO, |m| {
            m.attr_str(link::IFLA_INFO_KIND, "bridge")
        })
        .finish();
    let link = Link::parse(&first(&buf)).unwrap();
    assert!(link.is_bridge() && !link.is_bridge_self());
    assert_eq!(link.num_tx_queues, Some(8));
    assert_eq!(link.master, None);
    assert_eq!(link.bridge_vlans, None);

    let buf = Message::new(rtnl::RTM_DELLINK, NlmFlags::empty())
        .header(&[0, 0, 1, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
        .nest(link::IFLA_LINKINFO, |m| {
            m.attr_str(link::IFLA_INFO_KIND, "vlan")
        })
        .attr(link::IFLA_PROTINFO, &[4]) // legacy bare state
        .finish();
    let Some(Notification::DelLink(link)) = Notification::parse(&first(&buf)) else {
        panic!("expected DelLink");
    };
    assert!(link.is_vlan() && !link.is_bridge());
    assert_eq!(link.port_state, Some(BridgePortState::Blocking));
}

#[test]
fn parse_vlandb() {
    let buf = Message::new(rtnl::RTM_NEWVLAN, NlmFlags::empty())
        .header(&[7, 0, 0, 0, 5, 0, 0, 0])
        .nest(bridge::BRIDGE_VLANDB_ENTRY, |m| {
            m.attr(bridge::BRIDGE_VLANDB_ENTRY_INFO, &[0x80, 0, 20, 0])
                .attr_u16(bridge::BRIDGE_VLANDB_ENTRY_RANGE, 22)
        })
        .nest(bridge::BRIDGE_VLANDB_ENTRY, |m| {
            m.attr(bridge::BRIDGE_VLANDB_ENTRY_INFO, &[0x06, 0, 1, 0])
        })
        .finish();
    let Some(Notification::NewVlan(db)) = Notification::parse(&first(&buf)) else {
        panic!("expected NewVlan");
    };
    assert_eq!(db.ifindex, IfIndex(5));
    let vids: Vec<_> = db
        .entries
        .iter()
        .map(|e| (e.vid.get(), e.is_dynamic()))
        .collect();
    assert_eq!(vids, [(20, true), (21, true), (22, true), (1, false)]);
    assert!(db.entries[3].is_pvid() && db.entries[3].is_untagged());
}

#[test]
fn parse_vlandb_delete_has_no_flags() {
    let buf = Message::new(rtnl::RTM_DELVLAN, NlmFlags::empty())
        .header(&[7, 0, 0, 0, 5, 0, 0, 0])
        .nest(bridge::BRIDGE_VLANDB_ENTRY, |m| {
            m.attr(bridge::BRIDGE_VLANDB_ENTRY_INFO, &[0x06, 0, 30, 0])
                .attr_u16(bridge::BRIDGE_VLANDB_ENTRY_RANGE, 31)
        })
        .finish();
    let Some(Notification::DelVlan(db)) = Notification::parse(&first(&buf)) else {
        panic!("expected DelVlan");
    };
    let vids: Vec<_> = db.entries.iter().map(|e| (e.vid.get(), e.flags)).collect();
    assert_eq!(
        vids,
        [
            (30, BridgeVlanFlags::empty()),
            (31, BridgeVlanFlags::empty())
        ]
    );
}

#[test]
fn parse_mqprio_qdisc() {
    // the kernel dumps the qopt as TCA_OPTIONS payload followed by attributes
    let request = tc::build_add_mqprio(
        IfIndex(5),
        TcHandle::new(0x9000, 0),
        TcHandle::ROOT,
        &sample_mqprio(),
    );
    let mut reply = request.clone();
    reply[4] = 36; // RTM_NEWQDISC already; keep type
    let msg = first(&reply);
    let Some(Notification::NewQdisc(q)) = Notification::parse(&msg) else {
        panic!("expected NewQdisc");
    };
    assert_eq!(
        (q.ifindex(), q.handle().major(), q.kind.as_str()),
        (IfIndex(5), 0x9000, "mqprio")
    );
    assert_eq!(q.mqprio, Some(sample_mqprio()));

    let short = Message::new(rtnl::RTM_DELQDISC, NlmFlags::empty())
        .header(&tcmsg(5, 0x9000_0000, 0xFFFF_FFFF, 0))
        .attr_str(tc::TCA_KIND, "mqprio")
        .attr(tc::TCA_OPTIONS, &[3, 0, 0])
        .finish();
    let Some(Notification::DelQdisc(q)) = Notification::parse(&first(&short)) else {
        panic!("expected DelQdisc");
    };
    assert_eq!(q.mqprio, None);
}

#[test]
fn parse_dcb_replies() {
    let mut pfc = vec![0u8; 136];
    pfc[0] = 8;
    pfc[1] = 0x0c;
    let buf = Message::new(rtnl::RTM_GETDCB, NlmFlags::empty())
        .header(&[0, 21, 0, 0])
        .attr_str(dcb::DCB_ATTR_IFNAME, "lan1")
        .nest(dcb::DCB_ATTR_IEEE, |m| {
            m.attr(dcb::DCB_ATTR_IEEE_PFC, &pfc)
                .nest(dcb::DCB_ATTR_IEEE_APP_TABLE, |m| {
                    m.attr(dcb::DCB_ATTR_DCB_APP, &[255, 2, 3, 0])
                        .attr(dcb::DCB_ATTR_IEEE_APP, &[1, 4, 0xf0, 0x22])
                        .attr(dcb::DCB_ATTR_DCB_APP, &[255, 1]) // short: skipped
                })
        })
        .finish();
    let reply = Dcb::parse(&first(&buf)).unwrap();
    assert_eq!(reply.ifname.as_deref(), Some("lan1"));
    assert_eq!(reply.pfc_enabled, 0x0c);
    assert_eq!(reply.apps.len(), 2);
    assert_eq!(reply.apps[0], DcbApp::pcp(3, 2));
    assert_eq!(reply.error, None);

    let buf = Message::new(rtnl::RTM_SETDCB, NlmFlags::empty())
        .header(&[0, 20, 0, 0])
        .attr_u8(dcb::DCB_ATTR_IEEE, 0xef) // -EEXIST as u8
        .finish();
    assert_eq!(Dcb::parse(&first(&buf)).unwrap().error, Some(libc::EEXIST));
}

#[test]
fn parse_devlink_port() {
    let buf = genl::genl_message(20, NlmFlags::MULTI, genl::DEVLINK_CMD_PORT_NEW, 1)
        .attr_str(genl::DEVLINK_ATTR_BUS_NAME, "mdio_bus")
        .attr_str(genl::DEVLINK_ATTR_DEV_NAME, "dsa0")
        .attr_u32(genl::DEVLINK_ATTR_PORT_INDEX, 2)
        .attr_u32(genl::DEVLINK_ATTR_PORT_NETDEV_IFINDEX, 7)
        .attr_str(genl::DEVLINK_ATTR_PORT_NETDEV_NAME, "lan2")
        .finish();
    let port = DevlinkPort::parse(&first(&buf)).unwrap().unwrap();
    assert_eq!(port.port_index, 2);
    assert_eq!(port.netdev_ifindex, Some(IfIndex(7)));
    assert_eq!(port.netdev_name.as_deref(), Some("lan2"));

    let other = genl::genl_message(20, NlmFlags::empty(), 3, 1).finish();
    assert!(DevlinkPort::parse(&first(&other)).is_none());
    let incomplete = genl::genl_message(20, NlmFlags::empty(), genl::DEVLINK_CMD_PORT_NEW, 1)
        .attr_str(genl::DEVLINK_ATTR_BUS_NAME, "pci")
        .finish();
    assert!(DevlinkPort::parse(&first(&incomplete)).unwrap().is_err());
}

/// Every truncation and a byte-flipped copy of each sample through every decoder.
#[test]
fn decoders_never_panic() {
    let samples = [
        bridge_port_link(),
        bridge::build_get_bridge_vlans(),
        tc::build_add_mqprio(IfIndex(5), TcHandle::ROOT, TcHandle::ROOT, &sample_mqprio()),
        tc::build_add_flower_priority_regen(IfIndex(1), 3, 1),
        dcb::build_dcb_add_apps("eth0", &[DcbApp::pcp(1, 1)]),
        genl::build_devlink_port_param_set_u16(
            20,
            &DevlinkPort {
                bus_name: "a".into(),
                dev_name: "b".into(),
                port_index: 0,
                netdev_ifindex: None,
                netdev_name: None,
            },
            "x",
            1,
            DevlinkParamCmode::Runtime,
        ),
    ];
    let kinds = [16, 17, 36, 37, 112, 113, 78, 79];
    for sample in &samples {
        for cut in 0..=sample.len() {
            let mut variants = vec![sample[..cut].to_vec()];
            let mut flipped = sample[..cut].to_vec();
            for (i, b) in flipped.iter_mut().enumerate() {
                *b ^= i.to_le_bytes()[0].wrapping_mul(37);
            }
            variants.push(flipped);
            for v in &variants {
                for m in Messages::new(v).flatten() {
                    for kind in kinds {
                        let m = NlMsg { kind, ..m };
                        let _ = Notification::parse(&m);
                        let _ = Dcb::parse(&m);
                    }
                    let _ = DevlinkPort::parse(&m);
                    let _ = Mqprio::parse(m.payload);
                    let _ = m.error();
                }
            }
        }
    }
}

// ---- unprivileged live-kernel smoke tests; skip when netlink is unavailable ----

fn rtnl_or_skip() -> Option<RtnlSocket> {
    RtnlSocket::new()
        .inspect_err(|e| eprintln!("skipping: {e}"))
        .ok()
}

#[test]
fn live_link_dumps() {
    let Some(mut rtnl) = rtnl_or_skip() else {
        return;
    };
    let links = rtnl.links(rtnl::AF_UNSPEC).unwrap();
    let lo = links.iter().find(|l| l.name == "lo").expect("lo");
    assert!(lo.is_up());
    assert!(lo.num_tx_queues.is_some_and(|n| n > 0));
    rtnl.links(rtnl::AF_BRIDGE).unwrap();
    rtnl.qdiscs(lo.index()).unwrap();
    // fails if the bridge module is not loaded
    if let Err(e) = rtnl.bridge_vlans() {
        assert!(e.errno().is_some(), "{e}");
    }
    // lo has no dcbnl ops: the request must still complete with an errno
    let err = rtnl.dcb_ieee("lo").unwrap_err();
    assert!(err.errno().is_some(), "{err}");
}

#[test]
fn live_genl_resolve() {
    let Ok(mut socket) = Socket::new(socket::NETLINK_GENERIC) else {
        return;
    };
    assert_eq!(
        genl::resolve_family(&mut socket, "nlctrl").unwrap(),
        genl::GENL_ID_CTRL
    );
    let err = genl::resolve_family(&mut socket, "no-such-family").unwrap_err();
    assert_eq!(err.errno(), Some(libc::ENOENT));
    if let Ok(mut devlink) = Devlink::new() {
        devlink.ports().unwrap();
    }
}

#[test]
fn live_notifier() {
    let Ok(mut notifier) = RtnlNotifier::new() else {
        return;
    };
    let mut out = Vec::new();
    notifier.recv(&mut out).unwrap();
}

#[test]
fn zero_timeout_does_not_block_forever() {
    let Ok(socket) = Socket::new(socket::NETLINK_ROUTE) else {
        return;
    };
    socket.set_timeout(std::time::Duration::ZERO).unwrap();
    let err = crate::sys::recv(socket.as_fd(), &mut vec![0; 64]).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn interrupted_or_busy_dumps_are_retried() {
    let mut calls = 0;
    let result = socket::retry_dump(|| {
        calls += 1;
        if calls < 3 {
            Err(Error::DumpInterrupted)
        } else {
            Ok(calls)
        }
    });
    assert_eq!(result.unwrap(), 3);
    calls = 0;
    let result: Result<()> = socket::retry_dump(|| {
        calls += 1;
        Err(Error::from_errno(libc::EBUSY, None))
    });
    assert_eq!(result.unwrap_err().errno(), Some(libc::EBUSY));
    assert_eq!(calls, 5);
    calls = 0;
    let result: Result<()> = socket::retry_dump(|| {
        calls += 1;
        Err(Error::DumpInterrupted)
    });
    assert!(matches!(result, Err(Error::DumpInterrupted)));
    assert_eq!(calls, 5);
    calls = 0;
    let result: Result<()> = socket::retry_dump(|| {
        calls += 1;
        Err(Error::from_errno(libc::ENOENT, None))
    });
    assert!(result.unwrap_err().is_not_found());
    assert_eq!(calls, 1);
}

// ---- tests in an unprivileged user and network namespace (`unshare -Urn`) ----

const NETNS_ENV: &str = "NETLINK_TEST_IN_NETNS";

/// True inside the namespace; outside, reruns `test` there and returns false.
fn in_netns(test: &str) -> bool {
    use std::process::Command;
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
    let status = std::process::Command::new("sh")
        .args(["-c", script])
        .status()
        .unwrap();
    assert!(status.success(), "{script}");
}

fn link_names(out: &[Notification]) -> Vec<&str> {
    out.iter()
        .filter_map(|n| match n {
            Notification::NewLink(l) | Notification::DelLink(l) => Some(l.name.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn overrun_empties_the_queue_and_later_events_arrive() {
    if !in_netns("tests::overrun_empties_the_queue_and_later_events_arrive") {
        return;
    }
    let mut notifier = RtnlNotifier::with_groups(&[rtnl::RTNLGRP_LINK]).unwrap();
    // the old 32 KiB buffer, which a burst of link changes overflows
    let fd = notifier.as_fd();
    crate::sys::setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, 32768).unwrap();
    sh("for i in $(seq 1 100); do ip link add d$i type dummy; done");
    let mut out = vec![Notification::DelLink(Link::default())];
    let err = notifier.recv(&mut out).unwrap_err();
    assert!(err.is_overrun(), "{err}");
    assert_eq!(
        out.len(),
        1,
        "nothing that predates the overrun is delivered"
    );
    let mut stale = Vec::new();
    notifier.recv(&mut stale).unwrap();
    assert!(
        stale.is_empty(),
        "stale after overrun: {:?}",
        link_names(&stale)
    );
    // the queue was emptied, so the socket is no longer congested
    sh("ip link add late type dummy");
    let mut later = Vec::new();
    notifier.recv(&mut later).unwrap();
    assert_eq!(link_names(&later), ["late"]);
}

#[test]
fn notifier_buffer_absorbs_a_burst() {
    if !in_netns("tests::notifier_buffer_absorbs_a_burst") {
        return;
    }
    let mut notifier = RtnlNotifier::new().unwrap();
    // the kernel reports twice the size set; the old buffer reported 64 KiB
    let size = notifier.socket().receive_buffer_size().unwrap();
    assert!(size > 2 * 32768, "receive buffer {size}");
    sh("for i in $(seq 1 100); do ip link add d$i type dummy; done");
    let mut out = Vec::new();
    notifier.recv(&mut out).unwrap();
    assert!(link_names(&out).len() >= 100, "{} links", out.len());
}

#[test]
fn abandoned_dump_does_not_fail_the_next() {
    if !in_netns("tests::abandoned_dump_does_not_fail_the_next") {
        return;
    }
    sh("for i in $(seq 1 200); do ip link add d$i type dummy; done");
    let mut rtnl = RtnlSocket::new().unwrap();
    // a dump left unread, as after a timeout: the kernel answers a new one with EBUSY
    let mut dump = link::build_get_links(rtnl::AF_UNSPEC);
    crate::msg::stamp(&mut dump, 7, 0);
    crate::sys::send(rtnl.as_fd(), &dump).unwrap();
    let links = rtnl.links(rtnl::AF_UNSPEC).unwrap();
    assert!(links.len() > 200, "{} links", links.len());
    assert!(rtnl.links(rtnl::AF_UNSPEC).unwrap().len() > 200);
}
