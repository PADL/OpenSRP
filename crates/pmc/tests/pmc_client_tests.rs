// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/PMCClientTests.swift, plus client behaviour
// tests that drive handle_readable/handle_timeout with explicit time.

use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use pmc::{
    ActionField, ClientError, CmldsInfoNp, DEFAULT_TRANSPORT_SPECIFIC, Error, Event, Header,
    ManagementData, ManagementErrorId, ManagementId, ManagementMessage, ManagementTlv, MessageType,
    Notification, PmcClient, PmcEvent, PortIdentity, RequestError, SequenceId, SubscribeEventsNp,
};

// A ptp4l stand-in bound to a temp-dir path: it answers each request by
// sendto() to the sender, as uds.c does.
struct FakePtp4l {
    path: PathBuf,
    socket: UnixDatagram,
}

impl FakePtp4l {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pmc-test.{}.{n}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let socket = UnixDatagram::bind(&path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        Self { path, socket }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn receive(&self) -> (ManagementMessage, SocketAddr) {
        let mut buf = [0u8; 1500];
        let (n, from) = self.socket.recv_from(&mut buf).unwrap();
        (ManagementMessage::parse(&buf[..n]).unwrap(), from)
    }

    fn send(&self, to: &SocketAddr, message: &ManagementMessage) {
        self.socket
            .send_to_addr(&message.to_bytes().unwrap(), to)
            .unwrap();
    }

    // replies to the next request with `data`, under the given transportSpecific
    fn reply(&self, transport_specific: u8, data: &ManagementData) -> ManagementMessage {
        let (request, from) = self.receive();
        let reply = ManagementMessage::request(
            transport_specific,
            0,
            PortIdentity::WILDCARD,
            request.header.source_port_identity,
            request.header.sequence_id,
            ActionField::Response,
            ManagementTlv::with_data(data).unwrap(),
        );
        self.send(&from, &reply);
        request
    }

    fn reply_error(&self, error: ManagementErrorId) -> ManagementMessage {
        let (request, from) = self.receive();
        let tlv = ManagementTlv::Error {
            error,
            id: request.tlv.management_id().map_or(0, u16::from),
            display_data: Vec::new(),
        };
        let reply = ManagementMessage::request(
            request.header.major_sdo_id,
            0,
            PortIdentity::WILDCARD,
            request.header.source_port_identity,
            request.header.sequence_id,
            ActionField::Response,
            tlv,
        );
        self.send(&from, &reply);
        request
    }
}

impl Drop for FakePtp4l {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

// MARK: - transportSpecific

#[test]
fn test_transport_specific_is_the_header_high_nibble() {
    for transport_specific in [0u8, 1, 0xF] {
        let request = ManagementMessage::request(
            transport_specific,
            0,
            PortIdentity::WILDCARD,
            PortIdentity::WILDCARD,
            1,
            ActionField::Get,
            ManagementTlv::empty(ManagementId::Priority1),
        );
        let bytes = request.to_bytes().unwrap();
        assert_eq!(bytes[0], (transport_specific << 4) | 0x0D);
        let header = Header::parse(&bytes).unwrap();
        assert_eq!(header.major_sdo_id, transport_specific);
        assert_eq!(header.message_type, MessageType::Management);
    }
}

// MARK: - local address

#[test]
fn test_request_client_and_subscriber_autobind_distinct_abstract_addresses() {
    let path = Some(Path::new("/nonexistent"));
    let requests = PmcClient::open(path, DEFAULT_TRANSPORT_SPECIFIC).unwrap();
    let subscriber = PmcClient::open_subscriber(path, DEFAULT_TRANSPORT_SPECIFIC).unwrap();
    let mut names = Vec::new();
    for client in [&requests, &subscriber] {
        // unix(7): an autobound name is abstract, five hex digits after the NUL
        let name = client.local_abstract_name().expect("abstract name");
        assert!(name.iter().any(|&b| b != 0));
        names.push(name);
    }
    assert_ne!(names[0], names[1]);
    // ptp4l keys subscriptions by source port identity, so these must differ too
    assert_ne!(
        requests.source_port_identity(),
        subscriber.source_port_identity()
    );
}

#[test]
fn test_replies_are_accepted_only_with_the_configured_transport_specific() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open(Some(server.path()), 0).unwrap();
    let now = ms(1000);

    let seq = pmc.request_priority1(now, 0).unwrap();
    let request = server.reply(0, &ManagementData::Priority1(128));
    assert_eq!(request.header.major_sdo_id, 0);
    let events = pmc.handle_readable(now);
    let [PmcEvent::Response { request, data }] = events.as_slice() else {
        panic!("expected one response, got {events:?}");
    };
    assert_eq!(request.sequence_id, seq);
    assert_eq!(request.management_id, ManagementId::Priority1);
    assert_eq!(*data, ManagementData::Priority1(128));

    // as ptp4l would never send it: a reply with another transportSpecific is not ours
    let seq = pmc.request_priority1(now, 0).unwrap();
    let request = server.reply(1, &ManagementData::Priority1(128));
    assert_eq!(request.header.major_sdo_id, 0);
    assert!(pmc.handle_readable(now).is_empty());
    assert_eq!(pmc.next_deadline(), Some(now + ms(100)));
    assert!(pmc.handle_timeout(now + ms(99)).is_empty());
    let events = pmc.handle_timeout(now + ms(100));
    let [PmcEvent::Failed { request, error }] = events.as_slice() else {
        panic!("expected a timeout, got {events:?}");
    };
    assert_eq!(request.sequence_id, seq);
    assert_eq!(*error, RequestError::TimedOut);
}

#[test]
fn test_transport_specific_above_four_bits_is_refused() {
    let result = PmcClient::open(Some(Path::new("/nonexistent")), 0x10);
    assert!(matches!(
        result,
        Err(ClientError::Codec(Error::ValueTooLarge))
    ));
}

// MARK: - request correlation

#[test]
fn port_requests_target_the_port_and_correlate_by_sequence_and_id() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open(Some(server.path()), 1).unwrap();
    let now = ms(5);
    let seq = pmc.request_cmlds_info_np(now, 0, 3).unwrap();
    let (request, from) = server.receive();
    assert_eq!(request.action, ActionField::Get);
    assert_eq!(request.target_port_identity, PortIdentity::port(3));
    assert_eq!(request.header.sequence_id, seq.0);

    // the same sequence ID with another management ID is not our reply
    let info = CmldsInfoNp {
        mean_link_delay: 100 << 16,
        scaled_neighbor_rate_ratio: 0,
        as_capable: 1,
    };
    for data in [
        ManagementData::Priority1(1),
        ManagementData::CmldsInfoNp(info),
    ] {
        let reply = ManagementMessage::request(
            1,
            0,
            PortIdentity::port(3),
            request.header.source_port_identity,
            request.header.sequence_id,
            ActionField::Response,
            ManagementTlv::with_data(&data).unwrap(),
        );
        server.send(&from, &reply);
    }
    let events = pmc.handle_readable(now);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(matches!(
        &events[0],
        PmcEvent::Response { request, data: ManagementData::CmldsInfoNp(i) }
            if request.target == PortIdentity::port(3) && i.as_capable == 1
    ));
    assert_eq!(pmc.pending_requests(), 0);
    assert_eq!(pmc.next_deadline(), None);
}

#[test]
fn management_error_fails_the_request() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open(Some(server.path()), 1).unwrap();
    let seq = pmc.request_port_data_set_np(ms(0), 0, 9).unwrap();
    server.reply_error(ManagementErrorId::NoSuchId);
    let events = pmc.handle_readable(ms(1));
    assert_eq!(
        events,
        vec![PmcEvent::Failed {
            request: pmc::RequestInfo {
                sequence_id: seq,
                action: ActionField::Get,
                management_id: ManagementId::PortDataSetNp,
                domain_number: 0,
                target: PortIdentity::port(9),
            },
            error: RequestError::Management(ManagementErrorId::NoSuchId),
        }]
    );
}

#[test]
fn unreachable_ptp4l_fails_the_send_immediately() {
    let mut pmc = PmcClient::open(Some(Path::new("/nonexistent/ptp4l")), 1).unwrap();
    assert!(matches!(
        pmc.request_default_data_set(ms(0), 0),
        Err(ClientError::Io(_))
    ));
    assert_eq!(pmc.next_deadline(), None);
}

#[test]
fn request_client_drops_unsolicited_responses() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open(Some(server.path()), 1).unwrap();
    let _ = pmc.request_null(ms(0), 0).unwrap();
    let (request, from) = server.receive();
    let data = ManagementData::CmldsInfoNp(CmldsInfoNp {
        mean_link_delay: 0,
        scaled_neighbor_rate_ratio: 0,
        as_capable: 1,
    });
    let push = ManagementMessage::request(
        1,
        0,
        PortIdentity::port(1),
        request.header.source_port_identity,
        999,
        ActionField::Response,
        ManagementTlv::with_data(&data).unwrap(),
    );
    server.send(&from, &push);
    assert!(pmc.handle_readable(ms(1)).is_empty());
}

// MARK: - subscription

fn subscribe_events() -> SubscribeEventsNp {
    SubscribeEventsNp::new(60, &[Event::PortState, Event::Cmlds])
}

#[test]
fn subscription_subscribes_renews_with_probe_and_delivers_notifications() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open_subscriber(Some(server.path()), 1).unwrap();
    let mut now = ms(0);
    pmc.subscribe(now, &[Event::PortState, Event::Cmlds], 60, 0);
    assert_eq!(pmc.next_deadline(), Some(now));

    // first renewal: a SET with no probe
    assert!(pmc.handle_timeout(now).is_empty());
    let set = server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(set.action, ActionField::Set);
    assert_eq!(
        set.tlv.data().unwrap(),
        ManagementData::SubscribeEventsNp(subscribe_events())
    );
    assert_eq!(pmc.handle_readable(now), vec![PmcEvent::Subscribed]);
    assert!(pmc.is_subscribed());
    assert_eq!(pmc.next_deadline(), Some(now + Duration::from_secs(20)));

    // a push notification on the subscriber socket
    let (_, from) = {
        now += ms(10);
        let _ = pmc.request_null(now, 0).unwrap();
        server.receive()
    };
    let _ = pmc.handle_timeout(now + ms(100));
    let info = CmldsInfoNp {
        mean_link_delay: 7 << 16,
        scaled_neighbor_rate_ratio: 0,
        as_capable: 1,
    };
    let push = ManagementMessage::request(
        1,
        0,
        PortIdentity::port(2),
        pmc.source_port_identity(),
        4242,
        ActionField::Response,
        ManagementTlv::with_data(&ManagementData::CmldsInfoNp(info)).unwrap(),
    );
    server.send(&from, &push);
    assert_eq!(
        pmc.handle_readable(now),
        vec![PmcEvent::Notification(Notification::Cmlds {
            port_identity: PortIdentity::port(2),
            info
        })]
    );

    // second renewal: GET probe (held), then SET, and no transition
    now = Duration::from_secs(20);
    assert!(pmc.handle_timeout(now).is_empty());
    let probe = server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(probe.action, ActionField::Get);
    assert!(pmc.handle_readable(now).is_empty());
    let set = server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(set.action, ActionField::Set);
    assert!(pmc.handle_readable(now).is_empty());
    assert_eq!(pmc.next_deadline(), Some(now + Duration::from_secs(20)));

    // third renewal: ptp4l restarted and forgot us
    now = Duration::from_secs(40);
    let _ = pmc.handle_timeout(now);
    server.reply(
        1,
        &ManagementData::SubscribeEventsNp(SubscribeEventsNp::new(0, &[])),
    );
    assert!(pmc.handle_readable(now).is_empty());
    server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(pmc.handle_readable(now), vec![PmcEvent::Subscribed]);

    // two missed renewals in a row: unsubscribed, then retried every second
    now = Duration::from_secs(60);
    let _ = pmc.handle_timeout(now);
    let _ = server.receive();
    assert!(pmc.handle_timeout(now + ms(100)).is_empty());
    assert_eq!(pmc.next_deadline(), Some(now + ms(1100)));
    now += ms(1100);
    let _ = pmc.handle_timeout(now);
    let _ = server.receive();
    assert_eq!(
        pmc.handle_timeout(now + ms(100)),
        vec![PmcEvent::Unsubscribed]
    );
    assert!(!pmc.is_subscribed());
    assert_eq!(pmc.next_deadline(), Some(now + ms(1100)));
}

#[test]
fn subscription_retries_every_second_while_ptp4l_is_absent() {
    let mut pmc = PmcClient::open_subscriber(Some(Path::new("/nonexistent/ptp4l")), 1).unwrap();
    pmc.subscribe(ms(0), &[Event::Cmlds], 60, 0);
    for i in 0..3 {
        let now = Duration::from_secs(i);
        assert!(pmc.handle_timeout(now).is_empty());
        assert_eq!(pmc.next_deadline(), Some(now + Duration::from_secs(1)));
    }
}

#[test]
fn subscription_refused_by_ptp4l_is_dropped() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open_subscriber(Some(server.path()), 1).unwrap();
    pmc.subscribe(ms(0), &[Event::Cmlds], 60, 0);
    let _ = pmc.handle_timeout(ms(0));
    server.reply_error(ManagementErrorId::NotSupported);
    assert_eq!(
        pmc.handle_readable(ms(1)),
        vec![PmcEvent::SubscriptionRefused(
            ManagementErrorId::NotSupported
        )]
    );
    assert_eq!(pmc.next_deadline(), None);
}

#[test]
fn unsubscribe_sends_an_empty_subscription() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open_subscriber(Some(server.path()), 1).unwrap();
    pmc.subscribe(ms(0), &[Event::Cmlds], 60, 0);
    let _ = pmc.handle_timeout(ms(0));
    server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(pmc.handle_readable(ms(0)), vec![PmcEvent::Subscribed]);
    pmc.unsubscribe(ms(1));
    let (request, _) = server.receive();
    assert_eq!(request.action, ActionField::Set);
    assert_eq!(
        request.tlv.data().unwrap(),
        ManagementData::SubscribeEventsNp(SubscribeEventsNp::new(0, &[]))
    );
    assert_eq!(pmc.next_deadline(), Some(ms(101)));
    assert!(pmc.handle_timeout(ms(101)).is_empty());
    assert_eq!(pmc.next_deadline(), None);
}

// MARK: - late, duplicate and busy

#[test]
fn late_reply_after_timeout_is_ignored() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open(Some(server.path()), 1).unwrap();
    let seq = pmc.request_priority1(ms(0), 0).unwrap();
    let (request, from) = server.receive();
    let events = pmc.handle_timeout(ms(100));
    assert!(matches!(
        events.as_slice(),
        [PmcEvent::Failed { request, error: RequestError::TimedOut }] if request.sequence_id == seq
    ));
    let reply = ManagementMessage::request(
        1,
        0,
        PortIdentity::WILDCARD,
        request.header.source_port_identity,
        request.header.sequence_id,
        ActionField::Response,
        ManagementTlv::with_data(&ManagementData::Priority1(128)).unwrap(),
    );
    server.send(&from, &reply);
    assert!(pmc.handle_readable(ms(150)).is_empty());
    assert_eq!(pmc.next_deadline(), None);
}

#[test]
fn duplicate_reply_is_ignored() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open(Some(server.path()), 1).unwrap();
    let seq = pmc.request_priority1(ms(0), 0).unwrap();
    let (request, from) = server.receive();
    let reply = ManagementMessage::request(
        1,
        0,
        PortIdentity::WILDCARD,
        request.header.source_port_identity,
        request.header.sequence_id,
        ActionField::Response,
        ManagementTlv::with_data(&ManagementData::Priority1(128)).unwrap(),
    );
    server.send(&from, &reply);
    server.send(&from, &reply);
    let events = pmc.handle_readable(ms(1));
    assert!(
        matches!(events.as_slice(), [PmcEvent::Response { request, .. }] if request.sequence_id == seq),
        "{events:?}"
    );
    assert!(pmc.handle_readable(ms(2)).is_empty());
}

// sends until the socket is busy (server queue or our send buffer full)
fn fill_queue(pmc: &mut PmcClient) -> Vec<SequenceId> {
    let mut sent = Vec::new();
    for _ in 0..100_000 {
        match pmc.request_null(ms(0), 0) {
            Ok(seq) => sent.push(seq),
            Err(ClientError::Busy) => return sent,
            Err(e) => panic!("{e}"),
        }
    }
    panic!("the server queue never filled");
}

// fills the queue from `pmc` itself, then forgets those requests
fn fill_and_forget(pmc: &mut PmcClient) -> usize {
    let sent = fill_queue(pmc);
    for &seq in &sent {
        pmc.cancel(seq);
    }
    sent.len()
}

fn drain(server: &FakePtp4l, n: usize) {
    for _ in 0..n {
        let _ = server.receive();
    }
}

#[test]
fn busy_send_leaves_nothing_pending_and_can_be_retried() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open(Some(server.path()), 1).unwrap();
    let sent = fill_queue(&mut pmc).len();
    assert_eq!(pmc.pending_requests(), sent);
    assert!(matches!(
        pmc.request_priority1(ms(0), 0),
        Err(ClientError::Busy)
    ));
    assert_eq!(pmc.pending_requests(), sent);
    // the queued requests time out; nothing for the busy one
    assert_eq!(pmc.handle_timeout(ms(100)).len(), sent);
    assert_eq!(pmc.next_deadline(), None);
    drain(&server, sent);
    let seq = pmc.request_priority1(ms(200), 0).unwrap();
    server.reply(1, &ManagementData::Priority1(7));
    assert!(matches!(
        pmc.handle_readable(ms(200)).as_slice(),
        [PmcEvent::Response { request, data: ManagementData::Priority1(7) }]
            if request.sequence_id == seq
    ));
}

#[test]
fn busy_subscription_renewal_is_retried_promptly_without_counting_a_failure() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open_subscriber(Some(server.path()), 1).unwrap();
    pmc.subscribe(ms(0), &[Event::PortState, Event::Cmlds], 60, 0);
    let sent = fill_and_forget(&mut pmc);
    assert!(pmc.handle_timeout(ms(0)).is_empty());
    assert_eq!(pmc.next_deadline(), Some(ms(10)));
    drain(&server, sent);
    assert!(pmc.handle_timeout(ms(10)).is_empty());
    let request = server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(request.action, ActionField::Set);
    assert_eq!(pmc.handle_readable(ms(10)), vec![PmcEvent::Subscribed]);

    // while subscribed, a busy probe is no missed renewal either
    let now = ms(10) + Duration::from_secs(20);
    let sent = fill_and_forget(&mut pmc);
    for i in 0..5 {
        assert!(pmc.handle_timeout(now + ms(10 * i)).is_empty());
    }
    assert!(pmc.is_subscribed());
    drain(&server, sent);
    let at = now + ms(50);
    assert!(pmc.handle_timeout(at).is_empty());
    let probe = server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(probe.action, ActionField::Get);
    assert!(pmc.handle_readable(at).is_empty());
    server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert!(pmc.handle_readable(at).is_empty());
    assert!(pmc.is_subscribed());
}

#[test]
fn probe_timeouts_follow_the_subscription_state_machine() {
    let server = FakePtp4l::new();
    let mut pmc = PmcClient::open_subscriber(Some(server.path()), 1).unwrap();
    pmc.subscribe(ms(0), &[Event::PortState, Event::Cmlds], 60, 0);
    let _ = pmc.handle_timeout(ms(0));
    server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(pmc.handle_readable(ms(0)), vec![PmcEvent::Subscribed]);

    // a renewal probes first; one unanswered probe is tolerated
    let mut now = Duration::from_secs(20);
    assert!(pmc.handle_timeout(now).is_empty());
    let (probe, _) = server.receive();
    assert_eq!(probe.action, ActionField::Get);
    assert!(pmc.handle_timeout(now + ms(100)).is_empty());
    assert!(pmc.is_subscribed());
    assert_eq!(pmc.next_deadline(), Some(now + ms(1100)));

    // a second in a row loses the subscription; retries continue every second
    now += ms(1100);
    assert!(pmc.handle_timeout(now).is_empty());
    let (probe, _) = server.receive();
    assert_eq!(probe.action, ActionField::Get);
    assert_eq!(
        pmc.handle_timeout(now + ms(100)),
        vec![PmcEvent::Unsubscribed]
    );
    assert!(!pmc.is_subscribed());
    assert_eq!(pmc.next_deadline(), Some(now + ms(1100)));

    // unsubscribed, the next attempt is a SET without a probe
    now += ms(1100);
    assert!(pmc.handle_timeout(now).is_empty());
    let set = server.reply(1, &ManagementData::SubscribeEventsNp(subscribe_events()));
    assert_eq!(set.action, ActionField::Set);
    assert_eq!(pmc.handle_readable(now), vec![PmcEvent::Subscribed]);
}
