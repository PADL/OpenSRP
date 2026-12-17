// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! `AF_PACKET` sockets: a filtered receive socket per (port, application) and a
//! transmit socket per port.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use crate::sys;

/// A classic BPF instruction (`struct sock_filter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

const ETH_ALEN: usize = 6;
const ETH_P_ALL: u16 = 0x0003;
const PACKET_MULTICAST: u8 = 2;
const PACKET_OUTGOING: u32 = 4;
const PACKET_MR_MULTICAST: u16 = 0;

const BPF_LD_B_ABS: u16 = 0x30;
const BPF_LD_H_ABS: u16 = 0x28;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_RET_K: u16 = 0x06;
/// `SKF_AD_OFF + SKF_AD_PKTTYPE`
const SKF_AD_PKTTYPE: u32 = 0xFFFF_F004;
/// After the destination and source addresses.
const ETHER_TYPE_OFFSET: u32 = 12;
const DROP_FRAME: u32 = 0;
const ACCEPT_FRAME: u32 = 0x0004_0000;

/// Accepts frames of `ether_type` that were not sent by this host.
#[must_use]
pub fn ether_type_filter(ether_type: u16) -> [SockFilter; 6] {
    let op = |code, jt, jf, k| SockFilter { code, jt, jf, k };
    [
        op(BPF_LD_B_ABS, 0, 0, SKF_AD_PKTTYPE),
        op(BPF_JMP_JEQ_K, 2, 0, PACKET_OUTGOING),
        op(BPF_LD_H_ABS, 0, 0, ETHER_TYPE_OFFSET),
        op(BPF_JMP_JEQ_K, 1, 0, u32::from(ether_type)),
        op(BPF_RET_K, 0, 0, DROP_FRAME),
        op(BPF_RET_K, 0, 0, ACCEPT_FRAME),
    ]
}

/// A `sockaddr_ll` to bind or send on `ifindex`, with `mac` as its address if given.
#[must_use]
pub fn link_layer_address(
    mac: Option<[u8; 6]>,
    ether_type: u16,
    packet_type: u8,
    ifindex: u32,
) -> libc::sockaddr_ll {
    let mut sll_addr = [0; 8];
    if let Some(mac) = mac {
        sll_addr[..ETH_ALEN].copy_from_slice(&mac);
    }
    libc::sockaddr_ll {
        sll_family: u16::try_from(libc::AF_PACKET).unwrap_or_default(),
        sll_protocol: ether_type.to_be(),
        sll_ifindex: i32::try_from(ifindex).unwrap_or(i32::MAX),
        sll_hatype: 0,
        sll_pkttype: packet_type,
        sll_halen: if mac.is_some() { 6 } else { 0 },
        sll_addr,
    }
}

/// `PACKET_MR_MULTICAST` membership of `group` on `ifindex`.
#[must_use]
pub fn multicast_membership(group: [u8; 6], ifindex: u32) -> libc::packet_mreq {
    let mut mr_address = [0; 8];
    mr_address[..ETH_ALEN].copy_from_slice(&group);
    libc::packet_mreq {
        mr_ifindex: i32::try_from(ifindex).unwrap_or(i32::MAX),
        mr_type: PACKET_MR_MULTICAST,
        mr_alen: 6,
        mr_address,
    }
}

/// Receives one application's frames on one port.
#[derive(Debug)]
pub struct RxSocket {
    fd: OwnedFd,
}

impl RxSocket {
    /// The filter is attached before bind, so no unfiltered frame is ever queued.
    pub fn open(
        ifindex: u32,
        port_mac: [u8; 6],
        group: [u8; 6],
        ether_type: u16,
    ) -> io::Result<Self> {
        let fd = sys::packet_socket()?;
        sys::attach_filter(fd.as_fd(), &ether_type_filter(ether_type))?;
        let bind_to = link_layer_address(Some(port_mac), ETH_P_ALL, PACKET_MULTICAST, ifindex);
        sys::bind_link_layer(fd.as_fd(), &bind_to)?;
        sys::add_packet_membership(fd.as_fd(), &multicast_membership(group, ifindex))?;
        Ok(Self { fd })
    }

    /// One frame into `buf`; `WouldBlock` when none is queued.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        sys::recv(self.fd.as_fd(), buf)
    }
}

impl AsFd for RxSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Sends complete Ethernet frames on one port.
#[derive(Debug)]
pub struct TxSocket {
    fd: OwnedFd,
    ifindex: u32,
}

impl TxSocket {
    pub fn open(ifindex: u32) -> io::Result<Self> {
        Ok(Self {
            fd: sys::packet_socket()?,
            ifindex,
        })
    }

    /// `frame` starts with its Ethernet header.
    pub fn send(&self, destination: [u8; 6], ether_type: u16, frame: &[u8]) -> io::Result<()> {
        let address = link_layer_address(Some(destination), ether_type, 0, self.ifindex);
        sys::send_to_link_layer(self.fd.as_fd(), frame, &address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ether_type_filter_matches_ieee802swift() {
        // makeEtherTypeFilter(etherTypes: [0x88F6]) with dropsOutgoing, assembled by hand
        let expected = [
            (0x30, 0, 0, 0xFFFF_F004),
            (0x15, 2, 0, 4),
            (0x28, 0, 0, 12),
            (0x15, 1, 0, 0x88F6),
            (0x06, 0, 0, 0),
            (0x06, 0, 0, 0x0004_0000),
        ];
        let program = ether_type_filter(0x88F6);
        assert_eq!(program.len(), expected.len());
        for (i, (code, jt, jf, k)) in expected.into_iter().enumerate() {
            assert_eq!(
                program[i],
                SockFilter { code, jt, jf, k },
                "instruction {i}"
            );
        }
    }

    #[test]
    fn filter_jumps_land_on_returns() {
        let program = ether_type_filter(0x22EA);
        let target = |i: usize, off: u8| i + 1 + usize::from(off);
        assert_eq!(program[target(1, program[1].jt)].k, DROP_FRAME);
        assert_eq!(program[target(3, program[3].jt)].k, ACCEPT_FRAME);
        assert_eq!(program[target(3, program[3].jf)].k, DROP_FRAME);
    }

    #[test]
    fn rx_bind_address() {
        let mac = [0x48, 0x0b, 0xb2, 1, 2, 3];
        let sll = link_layer_address(Some(mac), ETH_P_ALL, PACKET_MULTICAST, 7);
        assert_eq!(i32::from(sll.sll_family), libc::AF_PACKET);
        assert_eq!(sll.sll_protocol, 0x0003u16.to_be());
        assert_eq!(sll.sll_ifindex, 7);
        assert_eq!(sll.sll_pkttype, 2);
        assert_eq!(sll.sll_halen, 6);
        assert_eq!(sll.sll_addr, [0x48, 0x0b, 0xb2, 1, 2, 3, 0, 0]);
    }

    #[test]
    fn tx_destination_address() {
        let group = [0x01, 0x80, 0xC2, 0, 0, 0x21];
        let sll = link_layer_address(Some(group), 0x88F5, 0, 3);
        assert_eq!(sll.sll_protocol.to_ne_bytes(), [0x88, 0xF5]);
        assert_eq!(sll.sll_pkttype, 0);
        assert_eq!(sll.sll_hatype, 0);
        assert_eq!(&sll.sll_addr[..6], &group);
        let bare = link_layer_address(None, ETH_P_ALL, 0, 0);
        assert_eq!((bare.sll_halen, bare.sll_addr), (0, [0; 8]));
    }

    #[test]
    fn membership_request() {
        let mreq = multicast_membership([0x01, 0x80, 0xC2, 0, 0, 0x20], 9);
        assert_eq!(mreq.mr_ifindex, 9);
        assert_eq!(mreq.mr_type, 0);
        assert_eq!(mreq.mr_alen, 6);
        assert_eq!(mreq.mr_address, [0x01, 0x80, 0xC2, 0, 0, 0x20, 0, 0]);
    }
}
