// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Participant, transmit and controller behaviour of the deadline/FIFO model (no Swift
// counterpart: these cover mechanisms the Swift actors and Dispatch timers provided).
#![allow(clippy::doc_markdown, reason = "Swift names in prose")]

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{BASE, Harness, advertise, config, mock_port, mock_port_with, sid};
use mrp::log::Level;
use mrp::mmrp::{MmrpApplication, MmrpAttributeType, MmrpValue};
use mrp::model::{AttributeFilter, EnqueuedEvent, PortId, TxEvent, TxQueue};
use mrp::msrp::{
    Msrp, MsrpApplication, MsrpAttributeSubtype::Ready, MsrpAttributeType, MsrpConfig, MsrpDomain,
    MsrpValue, SR_PVID, SrClassId,
};
use mrp::mvrp::{MVRP_VID_ATTRIBUTE_TYPE, Mvrp, MvrpApplication};
use mrp::{
    AttributeEvent::JoinIn, AttributeValue, Eui48, LeaveAllEvent, MAX_NUMBER_OF_VALUES, Message,
    Mrpdu, VectorAttribute, Vlan,
};
use mrp::{EventSource, Pcp};

fn mvrp(ids: &[u32]) -> Harness {
    Harness::mvrp(ids.iter().map(|&id| mock_port(id)).collect(), &[], false)
}

fn pdus(h: &Harness, port: u32) -> Vec<Mrpdu<Vlan>> {
    h.bridge()
        .tx_packets
        .iter()
        .filter(|(p, _)| *p == PortId(port))
        .map(|(_, payload)| Mrpdu::from_bytes(payload, &Mvrp).unwrap())
        .collect()
}

/// One received PDU's propagations leave as one MRPDU per egress port, coalesced.
#[test]
fn received_pdu_propagates_as_one_coalesced_mrpdu() {
    let mut h = mvrp(&[0, 1]);
    h.settle();
    let before = pdus(&h, 1).len();
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MVRP_VID_ATTRIBUTE_TYPE,
            vec![VectorAttribute::new(
                LeaveAllEvent::NullLeaveAllEvent,
                Vlan(100),
                &[JoinIn, JoinIn, JoinIn],
            )],
        )],
    );
    h.rx_pdu(&Mvrp, 0, &pdu);
    h.settle();
    let sent = pdus(&h, 1);
    assert_eq!(sent.len(), before + 1, "one MRPDU per egress port");
    let last = sent.last().unwrap();
    let vector = last.messages[0]
        .attribute_list
        .iter()
        .find(|v| v.first_value == Vlan(100))
        .expect("a vector starting at VID 100");
    assert_eq!(vector.number_of_values(), 3, "consecutive VIDs coalesce");
}

/// Point-to-point: at most three transmissions in any 1.5 x JoinTime.
#[test]
fn point_to_point_transmissions_are_rate_limited() {
    let mut h = mvrp(&[0, 1]);
    h.settle();
    let start = h.bridge().tx_packets.len();
    for vid in 100..110 {
        h.drive_mvrp(0, vid, JoinIn);
        h.settle();
    }
    let burst = h
        .bridge()
        .tx_packets
        .iter()
        .skip(start)
        .filter(|(p, _)| *p == PortId(1))
        .count();
    assert!(burst <= 3, "{burst} transmissions at one instant");
    h.advance(Duration::from_millis(301));
    assert!(
        pdus(&h, 1).len() > start,
        "the deferred opportunity fires after the window"
    );
}

/// Shared media: the opportunity is random in [0, JoinTime).
#[test]
fn shared_media_transmit_opportunity_is_within_join_time() {
    let mut h = Harness::new(config(None, Some(Duration::ZERO)));
    h.controller
        .enable_mvrp(MvrpApplication::default())
        .unwrap();
    let mut a = mock_port(0);
    a.is_point_to_point = false;
    let mut b = mock_port(1);
    b.is_point_to_point = false;
    h.add_ports(vec![a, b]);
    let deadline = h.controller.next_deadline().unwrap();
    assert!(deadline < h.now + Duration::from_millis(200));
    assert!(
        h.wait_for(Duration::from_millis(200), |h| h.is_vlan_declared(2, 1)
            && !h.bridge().tx_packets.is_empty())
    );
}

/// The LeaveAll timer fires in [LeaveAllTime, 1.5 x LeaveAllTime) and sends a LeaveAll.
#[test]
fn leave_all_timer_sends_leave_all() {
    let mut h = mvrp(&[0, 1]);
    h.advance(Duration::from_millis(9_999));
    let has_leave_all = |h: &Harness| {
        pdus(h, 0).iter().any(|pdu| {
            pdu.messages
                .iter()
                .flat_map(|m| &m.attribute_list)
                .any(|v| v.leave_all_event() == LeaveAllEvent::LeaveAll)
        })
    };
    assert!(!has_leave_all(&h));
    assert!(h.wait_for(Duration::from_secs(6), has_leave_all));
}

/// Each MT -> IN edge stamps a newer generation.
#[test]
fn newest_registered_value_follows_registration_order() {
    let mut h = mvrp(&[0]);
    h.drive_mvrp(0, 300, JoinIn);
    h.drive_mvrp(0, 200, JoinIn);
    let participant = h
        .controller
        .mvrp()
        .unwrap()
        .participants
        .get(BASE, PortId(0))
        .unwrap();
    let newest =
        participant.newest_registered_value(MVRP_VID_ATTRIBUTE_TYPE, &AttributeFilter::Any);
    assert_eq!(newest, Some(Vlan(200)));
}

/// Removing a port withdraws its participants and the declarations it backed.
#[test]
fn port_removal_withdraws_propagated_declarations() {
    let mut h = mvrp(&[0, 1]);
    h.drive_mvrp(0, 200, JoinIn);
    assert!(h.wait(|h| h.is_vlan_declared(200, 1)));
    h.controller.port_removed(h.now, PortId(0)).unwrap();
    assert!(
        h.controller
            .mvrp()
            .unwrap()
            .participants
            .get(BASE, PortId(0))
            .is_none()
    );
    assert!(h.wait(|h| !h.is_vlan_declared(200, 1)));
}

/// A failed transmit (e.g. a down port) is attempted, logged at debug only, and leaves the
/// participant usable.
#[test]
fn transmit_failure_is_not_fatal() {
    let mut h = mvrp(&[0, 1]);
    h.bridge_mut().fail_tx = true;
    let (errors, warnings) = (
        common::log_count(Level::Error),
        common::log_count(Level::Warn),
    );
    h.drive_mvrp(0, 100, JoinIn);
    h.advance(Duration::from_secs(30));
    assert_eq!(common::log_count(Level::Error), errors);
    assert_eq!(common::log_count(Level::Warn), warnings);
    h.bridge_mut().fail_tx = false;
    h.drive_mvrp(0, 101, JoinIn);
    assert!(h.wait(|h| !h.bridge().tx_packets.is_empty()));
}

// MRPDU fragmentation within the port MTU (10.8.2.8 c).

/// MVRP on port 0 (MTU 1500) and port 1 (MTU `mtu`), neither a VLAN member.
fn mvrp_with_mtu(mtu: u32) -> Harness {
    let mut small = mock_port_with(1, None, &[], &[]);
    small.mtu = mtu;
    Harness::mvrp(vec![mock_port_with(0, None, &[], &[]), small], &[], false)
}

/// JoinIn for `count` consecutive VIDs from 1, received on port 0.
fn join_vids(h: &mut Harness, count: usize) {
    let pdu = Mrpdu::new(
        0,
        vec![Message::new(
            MVRP_VID_ATTRIBUTE_TYPE,
            vec![VectorAttribute::new(
                LeaveAllEvent::NullLeaveAllEvent,
                Vlan(1),
                &vec![JoinIn; count],
            )],
        )],
    );
    h.rx_pdu(&Mvrp, 0, &pdu);
}

fn vids(pdus: &[Mrpdu<Vlan>]) -> BTreeSet<u16> {
    pdus.iter()
        .flat_map(|pdu| &pdu.messages)
        .filter(|m| m.attribute_type == MVRP_VID_ATTRIBUTE_TYPE)
        .flat_map(|m| &m.attribute_list)
        .flat_map(|v| {
            (0..u64::from(v.number_of_values())).map(move |i| v.first_value.make_value(i))
        })
        .filter_map(|value| value.ok().map(Vlan::vid))
        .collect()
}

fn has_leave_all(pdu: &Mrpdu<Vlan>) -> bool {
    pdu.messages
        .iter()
        .flat_map(|m| &m.attribute_list)
        .any(|v| v.leave_all_event() == LeaveAllEvent::LeaveAll)
}

/// Swift testLargeDeclarationFragmentsAcrossPDUs: a set too large for one MRPDU fragments
/// across frames within the MTU, losing no attribute.
#[test]
fn test_large_declaration_fragments_across_pdus() {
    let mut h = mvrp_with_mtu(50);
    let count = 150;
    join_vids(&mut h, count);

    // the applicant paces the propagated declarations across a few tx opportunities
    let complete = h.wait_for(Duration::from_secs(6), |h| vids(&pdus(h, 1)).len() >= count);
    assert!(complete, "port 1 must transmit all {count} propagated VIDs");

    let packets: Vec<_> = h
        .bridge()
        .tx_packets
        .iter()
        .filter(|(p, _)| *p == PortId(1))
        .map(|(_, payload)| payload.clone())
        .collect();
    assert!(
        packets.len() > 1,
        "an oversized declaration must fragment into multiple PDUs"
    );
    for packet in &packets {
        assert!(packet.len() <= 50, "each PDU must fit the port MTU");
        let pdu = Mrpdu::from_bytes(packet, &Mvrp).unwrap();
        for vector in pdu.messages.iter().flat_map(|m| &m.attribute_list) {
            assert!(
                vector.number_of_values() <= 0x1FFF,
                "NumberOfValues is 13-bit"
            );
        }
    }
    let expected: BTreeSet<u16> = (1..=u16::try_from(count).unwrap()).collect();
    assert!(
        vids(&pdus(&h, 1)).is_superset(&expected),
        "fragmentation must not drop any attribute"
    );
}

/// A frame that fails does not stop the other frames of its opportunity going out.
#[test]
fn failed_frame_does_not_abandon_the_rest_of_the_opportunity() {
    let mut h = mvrp_with_mtu(50);
    h.advance(Duration::from_secs(1));
    let start = pdus(&h, 1).len();
    h.bridge_mut().fail_next_tx_on = Some(PortId(1));
    join_vids(&mut h, 150);
    h.settle();
    assert_eq!(h.bridge().fail_next_tx_on, None);
    // two opportunities of two frames, less the one that failed
    assert_eq!(pdus(&h, 1).len() - start, 3);
}

/// The frames of one opportunity count once against the 10.7.11 rate limit.
#[test]
fn fragments_of_one_opportunity_count_once_against_rate_limit() {
    let mut h = mvrp_with_mtu(50);
    h.advance(Duration::from_secs(1));
    let start = pdus(&h, 1).len();
    join_vids(&mut h, 150);
    h.settle();
    let first = pdus(&h, 1).len() - start;
    assert!(first > 1, "one opportunity, {first} frames");
    for vid in [300, 302, 304] {
        h.drive_mvrp(0, vid, JoinIn);
        h.settle();
    }
    // the declaration took two opportunities (sJ, then sJ again from AA, 10.7.7)
    assert_eq!(first, 4, "two opportunities of two frames");
    let burst = pdus(&h, 1).len() - start;
    assert_eq!(burst, first + 1, "one more opportunity, then the limit");
}

/// A LeaveAll rides only the first fragment: a later one must not undo registrations the
/// earlier ones re-declared.
#[test]
fn fragmented_leave_all_keeps_peer_registrations() {
    let mut h = mvrp_with_mtu(50);
    join_vids(&mut h, 150);
    assert!(h.wait(|h| vids(&pdus(h, 1)).len() >= 150));
    let (mut sent, mut sent_0) = (pdus(&h, 1).len(), pdus(&h, 0).len());
    let leave_all = loop {
        let deadline = h.controller.next_deadline().unwrap();
        assert!(deadline < Duration::from_secs(20), "no LeaveAll sent");
        h.now = h.now.max(deadline);
        h.settle();
        // port 0's peer answers its LeaveAll, keeping the source registrations
        let frames_0 = pdus(&h, 0).split_off(sent_0);
        sent_0 += frames_0.len();
        if frames_0.iter().any(has_leave_all) {
            join_vids(&mut h, 150);
        }
        let frames = pdus(&h, 1).split_off(sent);
        sent += frames.len();
        if frames.iter().any(has_leave_all) {
            break frames;
        }
    };
    // the LeaveAll opportunity's fragments re-declare all 150 once; later ones repeat them
    let mut covered = BTreeSet::new();
    let fragments: Vec<_> = leave_all
        .into_iter()
        .take_while(|pdu| {
            let done = covered.len() >= 150;
            covered.extend(vids(std::slice::from_ref(pdu)));
            !done
        })
        .collect();
    assert!(fragments.len() > 1, "the LeaveAll transmission fragments");
    assert!(has_leave_all(&fragments[0]));
    assert!(!fragments[1..].iter().any(has_leave_all));

    // a peer that held every registration receives just those fragments, in order
    let mut peer = Harness::mvrp(vec![mock_port(0)], &[], false);
    join_vids(&mut peer, 150);
    for pdu in &fragments {
        peer.rx_pdu(&Mvrp, 0, pdu);
    }
    peer.advance(Duration::from_secs(2));
    assert!(
        (1..=150).all(|vid| peer.is_vlan_registered(vid, 0)),
        "a later fragment deregistered an earlier fragment's declarations"
    );
}

/// An MTU too small for one value still sends each value, alone, and terminates.
#[test]
fn tiny_mtu_sends_one_value_per_frame() {
    let mut h = mvrp_with_mtu(8);
    join_vids(&mut h, 5);
    assert!(h.wait(|h| vids(&pdus(h, 1)).len() >= 5));
    let sent = pdus(&h, 1);
    assert!(
        sent.iter()
            .all(|pdu| vids(std::slice::from_ref(pdu)).len() == 1)
    );
    assert_eq!(vids(&sent), (1..=5).collect());
}

fn mac_queue(count: u64) -> TxQueue<MmrpValue> {
    let mut queue = TxQueue::default();
    for i in 0..count {
        queue.enqueue(EnqueuedEvent::Attribute(TxEvent {
            event: JoinIn,
            value: MmrpValue::Mac(Eui48::try_from(0x0200_0000_0000 + i).unwrap()),
            subtype: None,
            encoding_optional: false,
        }));
    }
    queue
}

/// A coalescible run beyond 8191 values splits into vectors the 13-bit field can count.
#[test]
fn long_run_splits_at_number_of_values_limit() {
    let messages = mac_queue(10_000)
        .pack(&MmrpApplication, usize::MAX)
        .unwrap();
    let counts: Vec<u16> = messages[0]
        .attribute_list
        .iter()
        .map(VectorAttribute::number_of_values)
        .collect();
    assert_eq!(
        counts,
        [MAX_NUMBER_OF_VALUES, 10_000 - MAX_NUMBER_OF_VALUES]
    );
    let second = &messages[0].attribute_list[1].first_value;
    assert_eq!(
        *second,
        MmrpValue::Mac(Eui48::try_from(0x0200_0000_1FFF).unwrap())
    );

    // within an MTU each vector also fits one MRPDU
    let messages = mac_queue(10_000).pack(&MmrpApplication, 1500).unwrap();
    assert_eq!(messages[0].attribute_type, u8::from(MmrpAttributeType::Mac));
    let pdus = Mrpdu::fragment(&MmrpApplication, messages, 1500);
    let mut next = 0x0200_0000_0000u64;
    for pdu in &pdus {
        assert!(pdu.to_bytes(&MmrpApplication).len() <= 1500);
        for vector in pdu.messages.iter().flat_map(|m| &m.attribute_list) {
            assert_eq!(
                vector.first_value,
                MmrpValue::Mac(Eui48::try_from(next).unwrap())
            );
            next += u64::from(vector.number_of_values());
        }
    }
    assert_eq!(next, 0x0200_0000_0000 + 10_000);
}

// rLA! once per received Message (10.7.5.20 b).

/// One VID Message of `(LeaveAll, first VID, JoinIn count)` vectors received on port 0.
fn rx_vid_message(h: &mut Harness, vectors: &[(bool, u16, usize)]) {
    let vectors = vectors
        .iter()
        .map(|&(leave_all, vid, count)| {
            let event = if leave_all {
                LeaveAllEvent::LeaveAll
            } else {
                LeaveAllEvent::NullLeaveAllEvent
            };
            VectorAttribute::new(event, Vlan(vid), &vec![JoinIn; count])
        })
        .collect();
    let pdu = Mrpdu::new(0, vec![Message::new(MVRP_VID_ATTRIBUTE_TYPE, vectors)]);
    h.rx_pdu(&Mvrp, 0, &pdu);
}

/// VIDs registered on port 0 by a peer JoinIn, then the given LeaveAll Message and LeaveTime.
fn after_leave_all(registered: &[u16], vectors: &[(bool, u16, usize)]) -> Harness {
    let mut h = mvrp(&[0, 1]);
    for &vid in registered {
        h.drive_mvrp(0, vid, JoinIn);
        assert!(h.is_vlan_registered(vid, 0));
    }
    rx_vid_message(&mut h, vectors);
    h.advance(Duration::from_secs(2));
    h
}

fn deregistered(h: &Harness, vid: u16) -> bool {
    h.bridge()
        .vlan_deregister
        .iter()
        .any(|&(v, p)| v == Vlan(vid) && p == PortId(0))
}

/// A later LeaveAll vector of the same Message must not undo an earlier one's re-declarations.
#[test]
fn test_leave_all_is_applied_once_per_message() {
    let h = after_leave_all(&[10, 20], &[(true, 10, 1), (true, 20, 1)]);
    for vid in [10, 20] {
        assert!(h.is_vlan_registered(vid, 0), "VID {vid} stays registered");
        assert!(!deregistered(&h, vid), "no Leave indication for VID {vid}");
    }
}

#[test]
fn leave_all_on_a_later_vector_applies_to_the_whole_message() {
    let h = after_leave_all(&[10, 20], &[(false, 10, 1), (true, 20, 1)]);
    for vid in [10, 20] {
        assert!(h.is_vlan_registered(vid, 0), "VID {vid} stays registered");
        assert!(!deregistered(&h, vid));
    }
}

#[test]
fn leave_all_only_first_vector_keeps_following_redeclarations() {
    let h = after_leave_all(
        &[10, 20, 30],
        &[(true, 1, 0), (false, 10, 1), (false, 20, 1)],
    );
    for vid in [10, 20] {
        assert!(h.is_vlan_registered(vid, 0), "VID {vid} stays registered");
        assert!(!deregistered(&h, vid));
    }
    assert!(!h.is_vlan_registered(30, 0), "VID 30 was not re-declared");
    assert!(deregistered(&h, 30));
}

#[test]
fn leave_all_deregisters_values_not_redeclared_in_the_message() {
    let h = after_leave_all(&[10, 20, 30], &[(true, 10, 1), (true, 20, 1)]);
    assert!(h.is_vlan_registered(10, 0) && h.is_vlan_registered(20, 0));
    assert!(
        !h.is_vlan_registered(30, 0),
        "VID 30 leaves after LeaveTime"
    );
    assert!(deregistered(&h, 30));
}

/// A LeaveAll in the Talker Message leaves the PDU's Listener Message unaffected.
#[test]
fn leave_all_is_scoped_to_its_message_attribute_type() {
    let mut h = Harness::recompute_msrp_with(
        &[0, 1],
        MsrpConfig::default(),
        Some(Duration::from_secs(1)),
        |_| {},
    );
    let (t1, t2, l1, l2) = (1, 2, 3, 4);
    for t in [t1, t2] {
        h.drive_talker(0, advertise(t), JoinIn);
    }
    for l in [l1, l2] {
        h.drive_listener(0, sid(l), JoinIn, Ready);
    }
    let listener = |l| {
        VectorAttribute::with_subtypes(
            LeaveAllEvent::NullLeaveAllEvent,
            MsrpValue::Listener(sid(l)),
            &[(JoinIn, Ready.into())],
        )
    };
    let pdu = Mrpdu::new(
        0,
        vec![
            Message::new(
                MsrpAttributeType::TalkerAdvertise.into(),
                vec![VectorAttribute::new(
                    LeaveAllEvent::LeaveAll,
                    advertise(t1),
                    &[JoinIn],
                )],
            ),
            Message::new(MsrpAttributeType::Listener.into(), vec![listener(l1)]),
        ],
    );
    h.rx_pdu(&Msrp, 0, &pdu);
    h.advance(Duration::from_secs(2));
    assert!(h.is_talker_registered(sid(t1), 0));
    assert!(!h.is_talker_registered(sid(t2), 0), "not re-declared");
    let participant = h.msrp_participant(0).unwrap();
    for l in [l1, l2] {
        let filter = AttributeFilter::Index(sid(l).0);
        assert!(
            participant.is_registered(MsrpAttributeType::Listener.into(), &filter),
            "Listener {l} is outside the LeaveAll's attribute type"
        );
    }
}

fn domain(priority: Pcp) -> MsrpValue {
    MsrpValue::Domain(MsrpDomain {
        sr_class_id: SrClassId::A,
        sr_class_priority: priority,
        sr_class_vid: SR_PVID.0,
    })
}

fn tx_event(event: mrp::AttributeEvent, value: MsrpValue) -> EnqueuedEvent<MsrpValue> {
    EnqueuedEvent::Attribute(TxEvent {
        event,
        value,
        subtype: None,
        encoding_optional: false,
    })
}

/// Same-index attributes of different identity each get their event; the same attribute's
/// later event replaces its earlier one.
#[test]
fn transmit_queue_keeps_each_identity_of_an_index() {
    let (old, new) = (domain(Pcp::Ca), domain(Pcp::Ee));
    assert_eq!(old.index(), new.index());
    let mut queue = TxQueue::default();
    queue.enqueue(tx_event(mrp::AttributeEvent::New, new));
    queue.enqueue(tx_event(mrp::AttributeEvent::Mt, old));
    queue.enqueue(tx_event(mrp::AttributeEvent::JoinIn, old));
    let app = MsrpApplication::new(MsrpConfig::default());
    let messages = queue.pack(&app, usize::MAX).unwrap();
    let sent: Vec<(MsrpValue, Vec<mrp::AttributeEvent>)> = messages[0]
        .attribute_list
        .iter()
        .map(|v| (v.first_value, v.attribute_events().unwrap()))
        .collect();
    assert_eq!(sent.len(), 2);
    assert!(sent.contains(&(new, vec![mrp::AttributeEvent::New])));
    assert!(sent.contains(&(old, vec![mrp::AttributeEvent::JoinIn])));
}

/// A changed Domain declaration (leave the old, join the new) is transmitted while the peer
/// still declares the old one.
#[test]
fn changed_declaration_is_sent_while_peer_registers_the_old_one() {
    let mut h = Harness::bridge_msrp(&[0, 1], None);
    h.settle();
    let (old, new) = (domain(Pcp::Ca), domain(Pcp::Ee));
    h.drive_talker(0, old, JoinIn);
    h.settle();
    let now = h.now;
    h.controller
        .with_msrp(now, |app, cx| {
            app.with(cx, |participants, logic, cx| {
                let source = EventSource::Application;
                participants.leave(logic, &mut cx.env, BASE, PortId(0), &old, source)?;
                participants.join(
                    logic,
                    &mut cx.env,
                    BASE,
                    PortId(0),
                    None,
                    &new,
                    false,
                    source,
                )
            })
        })
        .unwrap();
    let from = h.bridge().tx_packets.len();
    for _ in 0..10 {
        h.advance_ms(500);
        h.drive_talker(0, old, JoinIn);
    }
    let sent: Vec<MsrpValue> = h.msrp_tx()[..]
        .iter()
        .skip(from)
        .filter(|(port, _, _)| *port == PortId(0))
        .flat_map(|(_, _, pdu)| Harness::pdu_values(pdu, &[MsrpAttributeType::Domain]))
        .collect();
    assert!(
        sent.contains(&new),
        "the new Domain is never transmitted: {sent:?}"
    );
}

// as Swift, withdrawing a static registration propagates even if it was not Registration Fixed
#[test]
fn administrative_deregister_of_unfixed_attribute_propagates() {
    let mut h = mvrp(&[0, 1, 2]);
    h.controller
        .with_mvrp(h.now, |mvrp, cx| mvrp.register_vlan_member(cx, Vlan(300)))
        .unwrap();
    assert!(h.wait(|h| (0..3).all(|p| h.is_vlan_declared(300, p))));
    h.controller
        .with_mvrp(h.now, |app, cx| {
            app.with(cx, |participants, logic, cx| {
                participants.administratively_deregister(
                    &*logic,
                    &mut cx.env,
                    BASE,
                    PortId(0),
                    &Vlan(300),
                )
            })
        })
        .unwrap();
    assert!(h.wait(|h| !h.is_vlan_declared(300, 1) && !h.is_vlan_declared(300, 2)));
    assert!(h.is_vlan_declared(300, 0));
}

// a LeaveAll received while the transmit rate limit is reached is answered once it lifts
#[test]
fn leave_all_while_rate_limited_is_answered_after_the_window() {
    let mut h = mvrp(&[0, 1]);
    h.advance(Duration::from_secs(1));
    let start = pdus(&h, 0).len();
    for vid in 100..103 {
        h.drive_mvrp(1, vid, JoinIn);
        h.settle();
    }
    assert_eq!(pdus(&h, 0).len(), start + 3);
    let at = h.now;
    h.mvrp_leave_all(0, 0);
    h.settle();
    assert_eq!(pdus(&h, 0).len(), start + 3, "rate limited");
    h.advance(Duration::from_millis(299));
    assert_eq!(pdus(&h, 0).len(), start + 3, "still within 1.5 x JoinTime");
    h.advance(Duration::from_millis(2));
    let answer = pdus(&h, 0);
    assert!(
        answer.len() > start + 3,
        "unanswered at {:?}",
        h.now.saturating_sub(at)
    );
    let vids: BTreeSet<u16> = answer[start + 3].messages[0]
        .attribute_list
        .iter()
        .flat_map(|v| (0..v.number_of_values()).map(move |i| v.first_value.0 + i))
        .collect();
    assert!(vids.is_superset(&[2, 100, 101, 102].into()), "{vids:?}");
}
