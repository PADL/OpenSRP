// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/PMCEventTests.swift.

use std::time::Duration;

use pmc::{
    ActionField, ClockIdentity, DelayMechanism, EVENT_BITMASK_COUNT, Event, ManagementData,
    ManagementId, ManagementMessage, ManagementTlv, Notification, PortIdentity, PortState, Step,
    SubscribeEventsNp, SubscriptionState, Transition,
};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

// A notification as ptp4l sends it: a RESPONSE with both boundary hops 1, the
// subscriber's sequence ID and identity, and linuxptp's version byte 0x12.
fn notification(source: PortIdentity, management_id: u16, data: &[u8]) -> Vec<u8> {
    let mut data = data.to_vec();
    if !data.len().is_multiple_of(2) {
        data.push(0);
    }
    let tlv_len = u16::try_from(2 + data.len()).unwrap();
    let mut tlv = Vec::new();
    tlv.extend_from_slice(&1u16.to_be_bytes());
    tlv.extend_from_slice(&tlv_len.to_be_bytes());
    tlv.extend_from_slice(&management_id.to_be_bytes());
    tlv.extend_from_slice(&data);
    let message_length = u16::try_from(48 + tlv.len()).unwrap();
    let mut bytes = vec![0x1D, 0x12];
    bytes.extend_from_slice(&message_length.to_be_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(&[0; 12]); // correctionField, messageTypeSpecific
    bytes.extend_from_slice(&source.encode());
    bytes.extend_from_slice(&7u16.to_be_bytes());
    bytes.extend_from_slice(&[0x04, 0x7F]);
    bytes.extend_from_slice(&[0xEE; 10]); // targetPortIdentity: the subscriber's
    bytes.extend_from_slice(&[0x01, 0x01, 0x02, 0x00]); // hops, RESPONSE, reserved
    bytes.extend_from_slice(&tlv);
    bytes
}

const CLOCK: ClockIdentity = ClockIdentity([0x00, 0x1B, 0x21, 0xFF, 0xFE, 0xAA, 0xBB, 0xCC]);

// MARK: - SUBSCRIBE_EVENTS_NP encoding

#[test]
fn test_subscribe_events_bitmask_matches_linuxptp() {
    // notification.h: event n is bit n % 8 of byte n / 8
    let subscription = SubscribeEventsNp::new(30, &[Event::PortState, Event::Cmlds]);
    let mut bytes = Vec::new();
    subscription.serialize(&mut bytes).unwrap();
    assert_eq!(bytes.len(), 2 + EVENT_BITMASK_COUNT); // tlv.h: 66
    assert_eq!(&bytes[0..2], &[0x00, 0x1E]); // duration, network order
    assert_eq!(bytes[2], 0x09);
    assert!(bytes[3..].iter().all(|&b| b == 0));

    let all = SubscribeEventsNp::new(1, &Event::ALL);
    let mut bytes = Vec::new();
    all.serialize(&mut bytes).unwrap();
    assert_eq!(bytes[2], 0x0F);
    assert_eq!(all.events(), Event::ALL.to_vec());
}

#[test]
fn test_subscribe_events_set_matches_linuxptp_pmc() {
    // captured from linuxptp's pmc (v4.4-87): pmc -u -b 0 "SET SUBSCRIBE_EVENTS_NP
    // duration 30 NOTIFY_PORT_STATE on ... NOTIFY_CMLDS on"
    let captured = hex(&format!(
        "{}{}{}{}",
        "0d12007800000000000000000000000000000000000000000000001fb1be0000007f",
        "ffffffffffffffffffff00000100",
        "00010044c003001e09",
        "00".repeat(63)
    ));
    assert_eq!(captured.len(), 120);

    let subscription = SubscribeEventsNp::new(30, &[Event::PortState, Event::Cmlds]);
    let data = ManagementData::SubscribeEventsNp(subscription);
    // pmc -u sends transportSpecific 0 unless given -t
    let request = ManagementMessage::request(
        0,
        0,
        PortIdentity::new(ClockIdentity([0, 0, 0, 0, 0, 0, 0, 0x1F]), 0xB1BE),
        PortIdentity::WILDCARD,
        0,
        ActionField::Set,
        ManagementTlv::with_data(&data).unwrap(),
    );
    let bytes = request.to_bytes().unwrap();
    assert_eq!(bytes.len(), captured.len());
    // the management body and every header field ptp4l reads are identical
    assert_eq!(&bytes[34..], &captured[34..]);
    assert_eq!(&bytes[2..4], &captured[2..4]); // messageLength
    assert_eq!(&bytes[20..32], &captured[20..32]); // source, sequenceId
    assert_eq!(bytes[0], captured[0]); // transportSpecific, messageType
    // minor version, flags, controlField, logMessageInterval: ignored by ptp4l
    let differing: Vec<usize> = (0..34).filter(|&i| bytes[i] != captured[i]).collect();
    assert!(
        differing.iter().all(|i| [1, 6, 7, 32, 33].contains(i)),
        "{differing:?}"
    );
}

#[test]
fn test_subscription_holds_only_matching_unexpired_reply() {
    let ours = SubscribeEventsNp::new(30, &[Event::PortState, Event::Cmlds]);
    let reply = |duration: u16, mask: u8| {
        let mut bytes = duration.to_be_bytes().to_vec();
        bytes.push(mask);
        bytes.extend_from_slice(&[0; 63]);
        SubscribeEventsNp::parse(&bytes).unwrap()
    };
    assert!(reply(17, 0x09).holds(&ours));
    // clock_get_subscription(): an unknown client reads back zero mask and duration
    assert!(!reply(0, 0x00).holds(&ours));
    assert!(!reply(0, 0x09).holds(&ours)); // expired, not yet pruned
    assert!(!reply(17, 0x01).holds(&ours));
    // the generic data path agrees
    let mut bytes = 17u16.to_be_bytes().to_vec();
    bytes.push(0x09);
    bytes.extend_from_slice(&[0; 63]);
    assert_eq!(
        ManagementData::parse(ManagementId::SubscribeEventsNp, &bytes).unwrap(),
        ManagementData::SubscribeEventsNp(reply(17, 0x09))
    );
}

// MARK: - notification decoding

#[test]
fn test_port_state_notification_decodes() {
    // struct portDS: identity, SLAVE, logMinDelayReqInterval, peerMeanPathDelay,
    // announce/sync intervals, P2P, logMinPdelayReqInterval, versionNumber
    let port = PortIdentity::new(CLOCK, 2);
    let mut data = port.encode().to_vec();
    data.extend_from_slice(&[9, 0]);
    data.extend_from_slice(&((612i64 << 16) | 0x8000).to_be_bytes());
    data.extend_from_slice(&[0, 3, 0xFD, 2, 0, 2]);
    let pdu = notification(port, 0x2004, &data);
    let Some(Notification::PortState(ds)) = Notification::parse(&pdu).unwrap() else {
        panic!("expected a port state event");
    };
    assert_eq!(ds.port_identity, port);
    assert_eq!(ds.port_state, PortState::Slave);
    assert_eq!(ds.mean_link_delay, (612 << 16) | 0x8000);
    assert_eq!(ds.delay_mechanism, DelayMechanism::P2p);
    assert_eq!(ds.log_sync_interval, -3);
}

#[test]
fn test_cmlds_notification_names_the_sending_port() {
    // struct cmlds_info_np: meanLinkDelay, scaledNeighborRateRatio, as_capable
    let port = PortIdentity::new(CLOCK, 3);
    let mut data = (1200i64 << 16).to_be_bytes().to_vec();
    data.extend_from_slice(&(-42i32).to_be_bytes());
    data.extend_from_slice(&1u32.to_be_bytes());
    let pdu = notification(port, 0xC00B, &data);
    let Some(Notification::Cmlds {
        port_identity,
        info,
    }) = Notification::parse(&pdu).unwrap()
    else {
        panic!("expected a CMLDS event");
    };
    assert_eq!(port_identity, port);
    assert_eq!(info.mean_link_delay, 1200 << 16);
    assert_eq!(info.scaled_neighbor_rate_ratio, -42);
    assert_eq!(info.as_capable, 1);
}

#[test]
fn test_time_sync_notification_decodes() {
    let uds = PortIdentity::new(CLOCK, 0);
    let mut data = (-25i64).to_be_bytes().to_vec();
    data.extend_from_slice(&1_700_000_000_000_000_000i64.to_be_bytes());
    data.extend_from_slice(&5i32.to_be_bytes());
    data.extend_from_slice(&0i32.to_be_bytes());
    data.extend_from_slice(&1u16.to_be_bytes());
    data.extend_from_slice(&[0; 12]);
    data.extend_from_slice(&1i32.to_be_bytes());
    data.extend_from_slice(&[0x00, 0x1B, 0x21, 0xFF, 0xFE, 0x01, 0x02, 0x03]);
    let pdu = notification(uds, 0xC000, &data);
    let Some(Notification::TimeSync(status)) = Notification::parse(&pdu).unwrap() else {
        panic!("expected a time sync event");
    };
    assert_eq!(status.master_offset, -25);
    assert_eq!(status.gm_present, 1);
    assert_eq!(
        status.gm_identity,
        ClockIdentity([0x00, 0x1B, 0x21, 0xFF, 0xFE, 0x01, 0x02, 0x03])
    );
}

#[test]
fn test_parent_data_set_notification_decodes() {
    let uds = PortIdentity::new(CLOCK, 0);
    let parent = PortIdentity::new(CLOCK, 1);
    let mut data = parent.encode().to_vec();
    data.extend_from_slice(&[0, 0]);
    data.extend_from_slice(&0xFFFFu16.to_be_bytes());
    data.extend_from_slice(&0x7FFF_FFFFi32.to_be_bytes());
    data.extend_from_slice(&[246, 248, 0xFE, 0x43, 0x6A, 248]);
    data.extend_from_slice(&[0x00, 0x1B, 0x21, 0xFF, 0xFE, 0x0A, 0x0B, 0x0C]);
    let pdu = notification(uds, 0x2002, &data);
    let Some(Notification::ParentDataSet(ds)) = Notification::parse(&pdu).unwrap() else {
        panic!("expected a parent data set event");
    };
    assert_eq!(ds.parent_port_identity, parent);
    assert_eq!(ds.grandmaster_priority1, 246);
    assert_eq!(ds.grandmaster_clock_quality.clock_class, 248);
    assert_eq!(
        ds.grandmaster_identity,
        ClockIdentity([0x00, 0x1B, 0x21, 0xFF, 0xFE, 0x0A, 0x0B, 0x0C])
    );
}

#[test]
fn test_other_responses_are_not_events() {
    let uds = PortIdentity::new(CLOCK, 0);
    // the reply to our own SUBSCRIBE_EVENTS_NP SET
    let mut data = 30u16.to_be_bytes().to_vec();
    data.push(0x09);
    data.extend_from_slice(&[0; 63]);
    let reply = notification(uds, 0xC003, &data);
    assert_eq!(Notification::parse(&reply).unwrap(), None);
    // a GET request is not a notification even when it names an event's data set
    let mut get = notification(uds, 0xC00B, &[]);
    get[46] = 0x00;
    assert_eq!(Notification::parse(&get).unwrap(), None);
}

// MARK: - renewal

fn step(transition: Option<Transition>, secs: u64) -> Step {
    Step {
        transition,
        delay: Duration::from_secs(secs),
    }
}

#[test]
fn test_renewal_interval_is_a_third_of_the_duration() {
    let secs = Duration::from_secs;
    assert_eq!(SubscriptionState::new(30).renewal_interval(), secs(10));
    assert_eq!(SubscriptionState::new(180).renewal_interval(), secs(60));
    // too short to renew thrice, or never expiring: clamped
    assert_eq!(SubscriptionState::new(0).duration(), 3);
    assert_eq!(SubscriptionState::new(1).renewal_interval(), secs(1));
    assert_eq!(SubscriptionState::new(u16::MAX).duration(), u16::MAX - 1);
    for duration in [3u16, 4, 30, 100, u16::MAX - 1] {
        let state = SubscriptionState::new(duration);
        assert!(state.renewal_interval() * 2 < secs(u64::from(state.duration())));
    }
}

#[test]
fn test_renewal_announces_subscription_only_on_change() {
    let mut state = SubscriptionState::new(30);
    assert!(!state.needs_probe()); // nothing to probe before the first SET

    assert_eq!(state.renewed(false), step(Some(Transition::Subscribed), 10));
    assert!(state.needs_probe());
    assert_eq!(state.renewed(true), step(None, 10));
    assert_eq!(state.renewed(true), step(None, 10));
}

#[test]
fn test_restart_between_renewals_resubscribes() {
    // ptp4l restarted within one renewal interval: it answers, but has forgotten us
    let mut state = SubscriptionState::new(30);
    let _ = state.renewed(false);
    assert_eq!(state.renewed(false), step(Some(Transition::Subscribed), 10));
    assert!(state.is_subscribed());
}

#[test]
fn test_unreachable_ptp4l_is_retried_every_second() {
    let mut state = SubscriptionState::new(30);
    // not up yet at start: retried quietly
    assert_eq!(state.failed(), step(None, 1));
    assert_eq!(
        state.renewed(false).transition,
        Some(Transition::Subscribed)
    );
    // one missed renewal is retried without giving the subscription up
    assert_eq!(state.failed(), step(None, 1));
    assert!(state.needs_probe());
    assert_eq!(state.renewed(true), step(None, 10));
    // stopped: announced on the second miss in a row, then retried quietly
    assert_eq!(state.failed(), step(None, 1));
    assert_eq!(state.failed(), step(Some(Transition::Unsubscribed), 1));
    assert!(!state.needs_probe());
    assert_eq!(state.failed(), step(None, 1));
    assert_eq!(state.renewed(false), step(Some(Transition::Subscribed), 10));
}
