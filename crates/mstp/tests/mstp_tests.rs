// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// mstpd control client: golden bytes after mstpd's ctl_functions.h/mstp.h,
// and client behaviour against a fake mstpd on an abstract socket.

use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use mstp::{
    CIST_PORT_STATUS_SIZE, CistPortStatus, Error, HEADER_SIZE, MstpClient, MstpEvent, PortRole,
    PortState, REQUEST_SIZE, ROLE_OFFSET, STATE_OFFSET, cist_port_status_request,
    parse_cist_port_status_reply,
};

fn ne(values: &[i32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

// header (cmd, lin, lout, llog, res) then a CIST_PortStatus with role/state set
fn reply(res: i32, role: i32, state: i32) -> Vec<u8> {
    let mut bytes = ne(&[105, 8, 136, 0, res]);
    let mut status = vec![0xA5u8; 136];
    status[4..8].copy_from_slice(&state.to_ne_bytes());
    status[64..68].copy_from_slice(&role.to_ne_bytes());
    bytes.extend_from_slice(&status);
    bytes
}

#[test]
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm"))]
fn cist_port_status_layout_matches_mstpd() {
    // verified with offsetof() for x86_64 gcc and arm-linux-gnueabihf-gcc
    assert_eq!(CIST_PORT_STATUS_SIZE, 136);
    assert_eq!(STATE_OFFSET, 4);
    assert_eq!(ROLE_OFFSET, 64);
}

#[test]
fn request_matches_ctl_msg_hdr_and_get_cist_port_status_in() {
    let expected = ne(&[105, 8, 136, 255, 0, 7, 12]);
    assert_eq!(REQUEST_SIZE, 28);
    assert_eq!(cist_port_status_request(7, 12).to_vec(), expected);
}

#[test]
fn reply_parses_role_and_state() {
    let status = parse_cist_port_status_reply(&reply(0, 2, 3)).unwrap();
    assert_eq!(
        status,
        CistPortStatus {
            role: PortRole::Designated,
            state: PortState::Forwarding
        }
    );
    assert_eq!(status.role.to_string(), "Designated");
    assert_eq!(status.state.to_string(), "forwarding");
    // trailing log text is ignored
    let mut with_log = reply(0, 1, 4);
    with_log.extend_from_slice(b"log\0");
    let status = parse_cist_port_status_reply(&with_log).unwrap();
    assert_eq!(
        (status.role, status.state),
        (PortRole::Root, PortState::Blocking)
    );
}

#[test]
fn bad_replies_are_errors_not_panics() {
    assert!(matches!(
        parse_cist_port_status_reply(&reply(-1, 2, 3)),
        Err(Error::Rejected(-1))
    ));
    assert!(matches!(
        parse_cist_port_status_reply(&reply(0, 9, 3)),
        Err(Error::UnknownRole(9))
    ));
    assert!(matches!(
        parse_cist_port_status_reply(&reply(0, 2, -1)),
        Err(Error::UnknownState(-1))
    ));
    let full = reply(0, 2, 3);
    for len in 0..full.len() {
        assert!(matches!(
            parse_cist_port_status_reply(&full[..len]),
            Err(Error::Truncated)
        ));
    }
    assert_eq!(HEADER_SIZE + CIST_PORT_STATUS_SIZE, full.len());
}

// MARK: - client against a fake mstpd

struct FakeMstpd {
    name: String,
    socket: UnixDatagram,
}

impl FakeMstpd {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("mstp-test-{}-{n}", std::process::id());
        // padded to the full sun_path, as mstpd's set_socket_address() does
        let mut padded = name.as_bytes().to_vec();
        padded.resize(107, 0);
        let addr = SocketAddr::from_abstract_name(padded).unwrap();
        let socket = UnixDatagram::bind_addr(&addr).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        Self { name, socket }
    }

    fn receive(&self) -> (Vec<u8>, SocketAddr) {
        let mut buf = [0u8; 512];
        let (n, from) = self.socket.recv_from(&mut buf).unwrap();
        (buf[..n].to_vec(), from)
    }

    fn answer(&self, bytes: &[u8]) -> SocketAddr {
        let (_, from) = self.receive();
        self.socket.send_to_addr(bytes, &from).unwrap();
        from
    }
}

fn readable(fd: i32) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, zero timeout.
    let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
    rc == 1 && pfd.revents & libc::POLLIN != 0
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn client_reports_status_through_its_stable_fd() {
    let server = FakeMstpd::new();
    let mut client = MstpClient::with_server_name(&server.name).unwrap();
    let fd = client.as_raw_fd();
    assert!(!client.is_connected());

    let id = client.request_cist_port_status(secs(1), 3, 5).unwrap();
    let (request, from) = server.receive();
    assert_eq!(request, cist_port_status_request(3, 5));
    // the client binds a padded abstract name of its own
    assert_eq!(from.as_abstract_name().map(<[u8]>::len), Some(107));
    assert!(!readable(fd));
    server.socket.send_to_addr(&reply(0, 3, 2), &from).unwrap();
    assert!(readable(fd));

    let events = client.handle_readable(secs(1));
    let [
        MstpEvent::Status {
            request,
            bridge_index: 3,
            port_index: 5,
            status,
        },
    ] = events.as_slice()
    else {
        panic!("unexpected {events:?}");
    };
    assert_eq!(*request, id);
    assert_eq!(
        (status.role, status.state),
        (PortRole::Alternate, PortState::Learning)
    );
    assert!(!readable(fd));
    assert_eq!(client.next_deadline(), None);
    assert_eq!(client.as_raw_fd(), fd);
}

#[test]
fn replies_are_matched_in_request_order() {
    let server = FakeMstpd::new();
    let mut client = MstpClient::with_server_name(&server.name).unwrap();
    let a = client.request_cist_port_status(secs(0), 1, 10).unwrap();
    let b = client.request_cist_port_status(secs(0), 1, 11).unwrap();
    server.answer(&reply(0, 1, 3));
    server.answer(&reply(0, 2, 3));
    let events = client.handle_readable(secs(0));
    let got: Vec<_> = events
        .iter()
        .map(|e| match e {
            MstpEvent::Status {
                request,
                port_index,
                status,
                ..
            } => (*request, *port_index, status.role),
            MstpEvent::Failed { .. } => panic!("unexpected {e:?}"),
        })
        .collect();
    assert_eq!(
        got,
        vec![(a, 10, PortRole::Root), (b, 11, PortRole::Designated)]
    );
}

#[test]
fn timeout_drops_the_connection_and_reconnects_with_a_fresh_socket() {
    let server = FakeMstpd::new();
    let mut client = MstpClient::with_server_name(&server.name).unwrap();
    let fd = client.as_raw_fd();
    let first = client.request_cist_port_status(secs(10), 1, 2).unwrap();
    let second = client.request_cist_port_status(secs(10), 1, 3).unwrap();
    let (_, old) = server.receive();
    let _ = server.receive();
    assert_eq!(client.next_deadline(), Some(secs(11)));
    assert!(
        client
            .handle_timeout(Duration::from_millis(10_999))
            .is_empty()
    );

    let events = client.handle_timeout(secs(11));
    assert!(matches!(
        events.as_slice(),
        [
            MstpEvent::Failed { request: r1, error: Error::TimedOut, .. },
            MstpEvent::Failed { request: r2, error: Error::ConnectionDropped, .. },
        ] if *r1 == first && *r2 == second
    ));
    assert!(!client.is_connected());

    // a late reply goes to the closed socket; the next request uses a new one
    assert!(server.socket.send_to_addr(&reply(0, 1, 3), &old).is_err());
    client.request_cist_port_status(secs(12), 1, 2).unwrap();
    let new = server.answer(&reply(0, 2, 3));
    assert_ne!(new.as_abstract_name(), old.as_abstract_name());
    assert!(readable(fd));
    assert!(matches!(
        client.handle_readable(secs(12)).as_slice(),
        [MstpEvent::Status { port_index: 2, .. }]
    ));
}

#[test]
fn rejected_reply_fails_only_its_request_and_keeps_the_connection() {
    let server = FakeMstpd::new();
    let mut client = MstpClient::with_server_name(&server.name).unwrap();
    let a = client.request_cist_port_status(secs(0), 1, 2).unwrap();
    let b = client.request_cist_port_status(secs(0), 1, 3).unwrap();
    let c = client.request_cist_port_status(secs(0), 1, 4).unwrap();
    server.answer(&reply(-1, 0, 0));
    server.answer(&reply(0, 1, 3));
    server.answer(&reply(0, 9, 3));
    let events = client.handle_readable(secs(0));
    assert!(
        matches!(
            events.as_slice(),
            [
                MstpEvent::Failed { request: r1, port_index: 2, error: Error::Rejected(-1), .. },
                MstpEvent::Status { request: r2, port_index: 3, .. },
                MstpEvent::Failed { request: r3, port_index: 4, error: Error::UnknownRole(9), .. },
            ] if (*r1, *r2, *r3) == (a, b, c)
        ),
        "{events:?}"
    );
    assert!(client.is_connected());
    client.request_cist_port_status(secs(0), 1, 5).unwrap();
    server.answer(&reply(0, 2, 3));
    assert!(matches!(
        client.handle_readable(secs(0)).as_slice(),
        [MstpEvent::Status { port_index: 5, .. }]
    ));
}

#[test]
fn send_failure_reports_every_pending_request() {
    let server = FakeMstpd::new();
    let mut client = MstpClient::with_server_name(&server.name).unwrap();
    let a = client.request_cist_port_status(secs(5), 1, 2).unwrap();
    let b = client.request_cist_port_status(secs(5), 1, 3).unwrap();
    // mstpd exits: the next send is refused
    drop(server);
    assert!(matches!(
        client.request_cist_port_status(secs(5), 1, 4),
        Err(Error::Io(_))
    ));
    assert!(!client.is_connected());
    assert_eq!(client.next_deadline(), Some(Duration::ZERO));
    let events = client.handle_timeout(secs(5));
    assert!(
        matches!(
            events.as_slice(),
            [
                MstpEvent::Failed { request: r1, bridge_index: 1, port_index: 2, error: Error::ConnectionDropped },
                MstpEvent::Failed { request: r2, bridge_index: 1, port_index: 3, error: Error::ConnectionDropped },
            ] if (*r1, *r2) == (a, b)
        ),
        "{events:?}"
    );
    assert_eq!(client.next_deadline(), None);
    assert!(client.handle_timeout(secs(5)).is_empty());
}

#[test]
fn full_server_queue_is_busy_and_loses_nothing() {
    let server = FakeMstpd::new();
    let mut client = MstpClient::with_server_name(&server.name).unwrap();
    let mut sent = Vec::new();
    let mut busy = 0;
    for port in 0..10_000 {
        match client.request_cist_port_status(secs(0), 1, port) {
            Ok(id) => sent.push((id, port)),
            Err(Error::Busy) => {
                busy += 1;
                if busy == 3 {
                    break;
                }
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(busy, 3, "the server queue never filled");
    assert!(client.is_connected());
    assert_eq!(client.pending_requests(), sent.len());
    for _ in &sent {
        server.answer(&reply(0, 2, 3));
    }
    let mut got = Vec::new();
    while got.len() < sent.len() {
        for event in client.handle_readable(secs(0)) {
            let MstpEvent::Status {
                request,
                port_index,
                ..
            } = event
            else {
                panic!("unexpected {event:?}");
            };
            got.push((request, port_index));
        }
    }
    assert_eq!(got, sent);
    // the queue has room again
    client.request_cist_port_status(secs(0), 1, 0).unwrap();
}

#[test]
fn absent_mstpd_fails_the_request_and_retries_next_time() {
    let mut client = MstpClient::with_server_name("mstp-test-nobody-listens").unwrap();
    assert!(matches!(
        client.request_cist_port_status(secs(0), 1, 2),
        Err(Error::Io(_))
    ));
    assert!(!client.is_connected());
    assert_eq!(client.next_deadline(), None);
    assert!(client.handle_readable(secs(0)).is_empty());
}
