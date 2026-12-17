// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! The REST server over loopback sockets: non-blocking clients and a bounded pump on
//! the server's poller, with the server's clock set by hand.

#[path = "../../mrp-rest/tests/fixture/mod.rs"]
mod fixture;

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use fixture::common::Harness;
use mrp_linux::{
    ACCEPT_PAUSE, LINGER_TIMEOUT, MAX_CONNECTIONS, MAX_REQUEST_SIZE, Poller, REQUEST_TIMEOUT,
    RestServer, Token,
};

const PUMP_ROUNDS: usize = 2000;

struct Rig {
    server: RestServer,
    poller: Poller,
    h: Harness,
    now: Duration,
}

impl Rig {
    fn new(h: Harness) -> Self {
        let server = RestServer::bind_address(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let poller = Poller::new().unwrap();
        server.register(&poller).unwrap();
        Self {
            server,
            poller,
            h,
            now: Duration::from_secs(100),
        }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.server.local_addr().unwrap()).unwrap();
        stream.set_nonblocking(true).unwrap();
        stream
    }

    /// One poll of the server, waiting at most 1 ms.
    fn pump(&mut self) {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
        let mut ready = Vec::new();
        self.poller.wait(&mut events, 1, &mut ready).unwrap();
        for token in ready {
            self.server
                .handle_ready(&self.poller, token, self.now, &self.h.controller);
        }
        self.server.handle_timeout(&self.poller, self.now);
    }

    /// Pumps while reading a client to EOF; None if it never closes.
    fn read_to_end(&mut self, client: &mut TcpStream) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        for _ in 0..PUMP_ROUNDS {
            self.pump();
            loop {
                match client.read(&mut buf) {
                    Ok(0) => return Some(out),
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => return Some(out),
                    Err(e) => panic!("{e}"),
                }
            }
        }
        None
    }

    fn exchange(&mut self, request: &[u8]) -> (String, Vec<u8>) {
        let mut client = self.connect();
        client.write_all(request).unwrap();
        let response = self.read_to_end(&mut client).unwrap();
        drop(client);
        self.settle();
        split(&response)
    }

    /// Pumps until every connection the clients closed is gone.
    fn settle(&mut self) {
        for _ in 0..PUMP_ROUNDS {
            if self.server.connection_count() == 0 {
                return;
            }
            self.pump();
        }
    }
}

/// Head text and body of a response.
fn split(response: &[u8]) -> (String, Vec<u8>) {
    let end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head");
    (
        String::from_utf8(response[..end].to_vec()).unwrap(),
        response[end + 4..].to_vec(),
    )
}

fn expected(h: &Harness, target: &str) -> Vec<u8> {
    let request = mrp_rest::Request {
        method: "GET",
        target,
    };
    mrp_rest::handle(&request, &h.controller, Duration::from_secs(100))
        .body
        .unwrap()
}

#[test]
fn serves_one_request_per_connection() {
    let mut rig = Rig::new(fixture::populated());
    let (head, body) = rig.exchange(b"GET /api/avb/mrp HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(head.contains("Content-Type: application/json"));
    assert!(head.contains("Connection: close"));
    assert!(head.contains(&format!("Content-Length: {}", body.len())));
    assert_eq!(body, expected(&rig.h, "/api/avb/mrp"));
    assert_eq!(rig.server.connection_count(), 0);
}

#[test]
fn errors_close_the_connection() {
    let mut rig = Rig::new(fixture::populated());
    let (head, body) = rig.exchange(b"GET /api/avb/nothing HTTP/1.1\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
    assert!(body.is_empty());
    let (head, _) = rig.exchange(b"HEAD /api/avb/mrp HTTP/1.1\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let (head, _) = rig.exchange(b"GARBAGE\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 400 Bad Request"), "{head}");
    let (head, _) = rig.exchange(b"GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 501"), "{head}");
    // pipelined: the first is answered, then the connection closes
    let mut client = rig.connect();
    client
        .write_all(b"GET /api/device/api_version HTTP/1.1\r\n\r\nGET /api/avb/mrp HTTP/1.1\r\n\r\n")
        .unwrap();
    let response = rig.read_to_end(&mut client).unwrap();
    assert!(response.ends_with(b"\r\n\r\n\"0.0.0\""));
    drop(client);
    rig.settle();
    assert_eq!(rig.server.connection_count(), 0);
}

#[test]
fn oversized_requests_are_refused() {
    let mut rig = Rig::new(fixture::bridge());
    let mut head = b"GET / HTTP/1.1\r\nX: ".to_vec();
    head.resize(MAX_REQUEST_SIZE + 100, b'a');
    let (status, _) = rig.exchange(&head);
    assert!(status.starts_with("HTTP/1.1 431"), "{status}");
    let (status, _) = rig.exchange(b"GET / HTTP/1.1\r\nContent-Length: 100000\r\n\r\n");
    assert!(status.starts_with("HTTP/1.1 413"), "{status}");
    // a small body is read and ignored
    let (status, _) = rig.exchange(b"GET /api/avb/mrp HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc");
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
}

#[test]
fn excess_connections_are_closed() {
    let mut rig = Rig::new(fixture::populated());
    let mut clients: Vec<TcpStream> = (0..MAX_CONNECTIONS + 2).map(|_| rig.connect()).collect();
    for _ in 0..50 {
        rig.pump();
    }
    assert_eq!(rig.server.connection_count(), MAX_CONNECTIONS);
    let (served, refused) = clients.split_at_mut(MAX_CONNECTIONS);
    for client in refused {
        assert_eq!(rig.read_to_end(client), Some(Vec::new()));
    }
    for client in served.iter_mut() {
        client
            .write_all(b"GET /api/avb/msrp/stream HTTP/1.1\r\n\r\n")
            .unwrap();
    }
    for client in served {
        let (head, body) = split(&rig.read_to_end(client).unwrap());
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(body, expected(&rig.h, "/api/avb/msrp/stream"));
    }
    drop(clients);
    rig.settle();
    assert_eq!(rig.server.connection_count(), 0);
}

#[test]
fn slow_clients_time_out() {
    let mut rig = Rig::new(fixture::bridge());
    let mut client = rig.connect();
    client.write_all(b"GET /api/avb/mrp HTTP/1.1\r\n").unwrap();
    for _ in 0..20 {
        rig.pump();
    }
    assert_eq!(rig.server.connection_count(), 1);
    assert_eq!(
        rig.server.next_deadline(),
        Some(rig.now + REQUEST_TIMEOUT),
        "deadline from accept"
    );
    rig.now += REQUEST_TIMEOUT.saturating_sub(Duration::from_millis(1));
    rig.pump();
    assert_eq!(rig.server.connection_count(), 1);
    rig.now += Duration::from_millis(1);
    rig.pump();
    assert_eq!(rig.server.connection_count(), 0);
    assert_eq!(rig.read_to_end(&mut client), Some(Vec::new()));
    assert_eq!(rig.server.next_deadline(), None);
}

#[test]
fn a_client_that_never_closes_lingers_briefly() {
    let mut rig = Rig::new(fixture::bridge());
    let mut client = rig.connect();
    client
        .write_all(b"GET /api/device/api_version HTTP/1.1\r\n\r\n")
        .unwrap();
    let mut buf = [0u8; 1024];
    let mut got = 0;
    for _ in 0..PUMP_ROUNDS {
        rig.pump();
        if let Ok(n) = client.read(&mut buf[got..]) {
            got += n;
            if n == 0 {
                break;
            }
        }
    }
    assert!(buf[..got].ends_with(b"\"0.0.0\""));
    // the server half-closed and waits for the client, no longer than the linger time
    assert_eq!(rig.server.connection_count(), 1);
    rig.now += LINGER_TIMEOUT;
    rig.pump();
    assert_eq!(rig.server.connection_count(), 0);
}

#[test]
fn large_responses_are_written_in_parts() {
    let mut rig = Rig::new(fixture::scaled(150));
    let expected = expected(&rig.h, "/api/avb/msrp");
    assert!(expected.len() > 200_000, "{}", expected.len());
    let mut clients: Vec<TcpStream> = (0..3).map(|_| rig.connect()).collect();
    for client in &mut clients {
        client
            .write_all(b"GET /api/avb/msrp HTTP/1.1\r\n\r\n")
            .unwrap();
    }
    for _ in 0..50 {
        rig.pump();
    }
    // no client has read, so the responses cannot have fit in the socket buffers
    assert_eq!(rig.server.connection_count(), 3);
    for client in &mut clients {
        let (head, body) = split(&rig.read_to_end(client).unwrap());
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(body, expected);
    }
}

#[test]
fn shutdown_closes_everything() {
    let mut rig = Rig::new(fixture::bridge());
    let mut client = rig.connect();
    for _ in 0..20 {
        rig.pump();
    }
    assert_eq!(rig.server.connection_count(), 1);
    rig.server.shutdown(&rig.poller);
    assert_eq!(rig.server.connection_count(), 0);
    let mut buf = [0u8; 16];
    for _ in 0..PUMP_ROUNDS {
        match client.read(&mut buf) {
            Ok(0) => return,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => return,
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    panic!("client was not closed");
}

const CHILD_ENV: &str = "MRP_LINUX_REST_TEST_CHILD";

/// True in a child process of its own; outside, runs `test` there and returns false.
fn in_child(test: &str) -> bool {
    if std::env::var_os(CHILD_ENV).is_some() {
        return true;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .status()
        .unwrap();
    assert!(status.success(), "{test} failed in its child process");
    false
}

fn set_open_file_limit(limit: u32) {
    let status = std::process::Command::new("prlimit")
        .arg(format!("--pid={}", std::process::id()))
        .arg(format!("--nofile={limit}:{limit}"))
        .status();
    assert!(status.is_ok_and(|s| s.success()), "prlimit");
}

#[test]
fn accept_errors_pause_the_listener() {
    if !in_child("accept_errors_pause_the_listener") {
        return;
    }
    let mut rig = Rig::new(fixture::bridge());
    let _client = rig.connect();
    // no descriptor left for the accepted connection
    set_open_file_limit(256);
    let mut filler = Vec::new();
    while let Ok(f) = std::fs::File::open("/dev/null") {
        filler.push(f);
    }
    rig.pump();
    assert!(rig.server.is_paused());
    assert_eq!(rig.server.next_deadline(), Some(rig.now + ACCEPT_PAUSE));
    // the listener, still readable, no longer wakes the loop
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
    let mut ready = Vec::new();
    rig.poller.wait(&mut events, 0, &mut ready).unwrap();
    assert!(!ready.contains(&Token::REST), "{ready:?}");
    // descriptors free again: listening resumes and the client is served
    drop(filler);
    rig.now += ACCEPT_PAUSE;
    rig.pump();
    assert!(!rig.server.is_paused());
    for _ in 0..50 {
        rig.pump();
    }
    assert_eq!(rig.server.connection_count(), 1);
}
