// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift (MRPDU codec).

use mrp::msrp::{
    Msrp, MsrpAttributeType, MsrpDataFrameParameters, MsrpDomain, MsrpPriorityAndRank,
    MsrpStreamId, MsrpTalker, MsrpTspec, MsrpValue, SR_PVID, SrClassId,
};
use mrp::mvrp::{MVRP_VID_ATTRIBUTE_TYPE, Mvrp};
use mrp::{
    ApplicationCodec, AttributeEvent, CodecError, Cursor, Eui48, FourPackedEvents, Ieee802Packet,
    LeaveAllEvent, Message, Mrpdu, Pcp, ThreePackedEvents, VectorAttribute, VectorHeader, Vlan,
};

use AttributeEvent::{JoinIn, JoinMt, Lv, New};

fn vlan_vector(vid: u16, events: &[AttributeEvent]) -> VectorAttribute<Vlan> {
    VectorAttribute::new(LeaveAllEvent::NullLeaveAllEvent, Vlan(vid), events)
}

fn vlan_message(vid: u16) -> Message<Vlan> {
    Message::new(MVRP_VID_ATTRIBUTE_TYPE, vec![vlan_vector(vid, &[JoinIn])])
}

fn talker(stream_id: u64, latency: u32) -> MsrpValue {
    MsrpValue::TalkerAdvertise(MsrpTalker {
        stream_id: MsrpStreamId(stream_id),
        accumulated_latency: latency,
        ..MsrpTalker::default()
    })
}

fn msrp_vector(value: MsrpValue, events: &[AttributeEvent]) -> VectorAttribute<MsrpValue> {
    VectorAttribute::new(LeaveAllEvent::NullLeaveAllEvent, value, events)
}

fn parse<C: ApplicationCodec>(bytes: &[u8], codec: &C) -> Mrpdu<C::Value> {
    Mrpdu::from_bytes(bytes, codec).unwrap()
}

fn serialize_message<C: ApplicationCodec>(message: &Message<C::Value>, codec: &C) -> Vec<u8> {
    let mut out = Vec::new();
    message.serialize(&mut out, codec);
    out
}

fn parse_message<C: ApplicationCodec>(bytes: &[u8], codec: &C) -> Message<C::Value> {
    Message::parse(&mut Cursor::new(bytes), codec).unwrap()
}

#[test]
fn test_basic() {
    let mut bytes: Vec<u8> = vec![
        0x01, 0x80, 0xC2, 0x00, 0x00, 0x21, 0x00, 0x04, 0x96, 0x51, 0xEA, 0xA5, 0x88, 0xF5, 0x00,
        0x01, 0x02, 0x00, 0x02, 0x00, 0x01, 0x72, 0x00, 0x01, 0x00, 0x21, 0x6C, 0x00, 0x01, 0x00,
        0x64, 0x48,
    ];
    bytes.extend_from_slice(&[0u8; 28]);
    assert_eq!(bytes.len(), 60);

    let packet = Ieee802Packet::try_from(bytes.as_slice()).unwrap();
    let pdu = parse(&packet.payload, &Mvrp);
    assert_eq!(pdu.protocol_version, 0);
    assert_eq!(pdu.messages.len(), 1);
    let message = &pdu.messages[0];
    assert_eq!(message.attribute_type, 1);
    assert_eq!(message.attribute_list.len(), 3);
    let first = &message.attribute_list[0];
    assert_eq!(first.first_value, Vlan(1));
    assert_eq!(first.leave_all_event(), LeaveAllEvent::NullLeaveAllEvent);
    assert_eq!(first.three_packed_events, [ThreePackedEvents(114)]);
    assert_eq!(first.attribute_events().unwrap(), [JoinMt, JoinIn]);
    assert_eq!(&vlan_vector(1, &[JoinMt, JoinIn]), first);

    assert_eq!(packet.to_bytes(), bytes);

    // the captured frame has trailing padding
    let serialized = pdu.to_bytes(&Mvrp);
    assert_eq!(&packet.payload[..serialized.len()], &serialized[..]);
}

#[test]
fn test_malformed_pdu_keeps_valid_prefix() {
    let valid_bytes = Mrpdu::new(0, vec![vlan_message(1)]).to_bytes(&Mvrp);
    assert_eq!(parse(&valid_bytes, &Mvrp).messages.len(), 1);

    // drop the MRPDU EndMark so the malformations land before the end
    let prefix = &valid_bytes[..valid_bytes.len() - 2];

    let mut stray = prefix.to_vec();
    stray.push(0x01);
    assert_eq!(parse(&stray, &Mvrp).messages.len(), 1);

    let mut truncated = prefix.to_vec();
    truncated.extend_from_slice(&[0x01, 0x02, 0xFF]);
    assert_eq!(parse(&truncated, &Mvrp).messages.len(), 1);
}

#[test]
fn test_unknown_attribute_type_skipped_to_next_message() {
    let middle_attribute_type_index = 1 + 9;
    let messages = vec![vlan_message(10), vlan_message(99), vlan_message(14)];

    let mut bytes = Mrpdu::new(1, messages.clone()).to_bytes(&Mvrp);
    assert_eq!(bytes[middle_attribute_type_index], MVRP_VID_ATTRIBUTE_TYPE);
    bytes[middle_attribute_type_index] = 2;
    let pdu = parse(&bytes, &Mvrp);
    assert_eq!(pdu.messages.len(), 2);
    let types: Vec<u8> = pdu.messages.iter().map(|m| m.attribute_type).collect();
    assert_eq!(types, [1, 1]);
    assert_eq!(pdu.messages[0].attribute_list[0].first_value, Vlan(10));
    assert_eq!(pdu.messages[1].attribute_list[0].first_value, Vlan(14));

    let mut bytes0 = Mrpdu::new(0, messages).to_bytes(&Mvrp);
    bytes0[middle_attribute_type_index] = 2;
    let pdu0 = parse(&bytes0, &Mvrp);
    assert_eq!(pdu0.messages.len(), 1);
    assert_eq!(pdu0.messages[0].attribute_list[0].first_value, Vlan(10));
}

#[test]
fn test_leave_all_only_vector_attribute() {
    let vector = VectorAttribute::new(
        LeaveAllEvent::LeaveAll,
        MsrpValue::TalkerAdvertise(MsrpTalker::default()),
        &[],
    );
    let vectors = [vector.clone()];
    assert_eq!(vectors.len(), 1);
    assert_eq!(vector.number_of_values(), 0);
}

#[test]
fn test_three_packed_events() {
    let e = ThreePackedEvents::from([1, 2, 3]);
    assert_eq!(e.0, (6 + 2) * 6 + 3);
    assert_eq!(e.events(), [1, 2, 3]);

    let e2 = ThreePackedEvents::from([4, 5, 0]);
    assert_eq!(e2.0, (4 * 6 + 5) * 6);
    assert_eq!(e2.events(), [4, 5, 0]);
}

#[test]
fn test_four_packed_events() {
    assert_eq!(FourPackedEvents::from([1, 2, 3, 4]), FourPackedEvents(112));
    assert_eq!(FourPackedEvents::from([0, 1, 2, 3]), FourPackedEvents(27));
    assert_eq!(FourPackedEvents(27).events(), [0, 1, 2, 3]);
}

#[test]
fn test_vector_header_serialization() {
    let header1 = VectorHeader {
        leave_all_event: LeaveAllEvent::NullLeaveAllEvent,
        number_of_values: 0x1234,
    };
    let mut out = Vec::new();
    header1.serialize(&mut out);
    assert_eq!(out, [0x12, 0x34]);
    let parsed1 = VectorHeader::parse(&mut Cursor::new(&[0x12, 0x34])).unwrap();
    assert_eq!(parsed1.leave_all_event, LeaveAllEvent::NullLeaveAllEvent);
    assert_eq!(parsed1.number_of_values, 0x1234);

    // the LeaveAll bit is bit 13
    let header2 = VectorHeader {
        leave_all_event: LeaveAllEvent::LeaveAll,
        number_of_values: 0x0234,
    };
    let mut out = Vec::new();
    header2.serialize(&mut out);
    assert_eq!(out, [0x22, 0x34]);
    let parsed2 = VectorHeader::parse(&mut Cursor::new(&[0x22, 0x34])).unwrap();
    assert_eq!(parsed2.leave_all_event, LeaveAllEvent::LeaveAll);
    assert_eq!(parsed2.number_of_values, 0x0234);
}

#[test]
fn test_msrp_attribute_list_length_parsing() {
    let message = Message::new(
        1,
        vec![msrp_vector(talker(0x0001_F2FE_D2A4_0000, 1000), &[JoinMt])],
    );
    let parsed = parse_message(&serialize_message(&message, &Msrp), &Msrp);
    assert_eq!(parsed.attribute_type, 1);
    assert_eq!(parsed.attribute_list.len(), 1);
}

#[test]
fn test_msrp_attribute_list_length_with_multiple_attributes() {
    let message = Message::new(
        1,
        vec![
            msrp_vector(talker(0x0001_0000_0000_0001, 1000), &[JoinMt]),
            msrp_vector(talker(0x0001_0000_0000_0002, 2000), &[JoinMt]),
            msrp_vector(talker(0x0001_0000_0000_0003, 3000), &[JoinMt]),
        ],
    );
    let parsed = parse_message(&serialize_message(&message, &Msrp), &Msrp);
    assert_eq!(parsed.attribute_type, 1);
    assert_eq!(parsed.attribute_list.len(), 3);
}

#[test]
fn test_mvrp_without_attribute_list_length() {
    assert!(!Mvrp.has_attribute_list_length());
    let message = Message::new(
        1,
        vec![
            vlan_vector(100, &[JoinMt, JoinIn]),
            vlan_vector(200, &[JoinMt]),
        ],
    );
    let parsed = parse_message(&serialize_message(&message, &Mvrp), &Mvrp);
    assert_eq!(parsed.attribute_type, 1);
    assert_eq!(parsed.attribute_list.len(), 2);
}

#[test]
fn test_attribute_list_length_boundary_conditions() {
    let message = Message::new(
        1,
        vec![msrp_vector(talker(0x0001_0000_0000_0001, 1000), &[JoinMt])],
    );
    let parsed = parse_message(&serialize_message(&message, &Msrp), &Msrp);
    assert_eq!(parsed.attribute_type, 1);
    assert_eq!(parsed.attribute_list.len(), 1);
}

#[test]
fn test_msrp_listener_with_ignore_subtype() {
    let pdu_bytes: [u8; 48] = [
        0x00, 0x04, 0x04, 0x00, 0x09, 0x00, 0x02, 0x05, 0x02, 0x00, 0x02, 0x7E, 0x00, 0x00, 0x03,
        0x08, 0x00, 0x0E, 0x00, 0x03, 0x00, 0x01, 0xF2, 0xFE, 0xD2, 0xA4, 0x00, 0x00, 0x94, 0x88,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00,
    ];
    let pdu = parse(&pdu_bytes, &Msrp);
    assert_eq!(pdu.protocol_version, 0);
    assert_eq!(pdu.messages.len(), 2);

    let listener_message = &pdu.messages[1];
    assert_eq!(listener_message.attribute_type, 3);
    assert_eq!(listener_message.attribute_list.len(), 1);
    let listener_attribute = &listener_message.attribute_list[0];
    assert_eq!(listener_attribute.number_of_values(), 3);
    let application_events = listener_attribute.application_events().unwrap();
    assert!(application_events.len() >= 3);
    assert_eq!(application_events[0], 2);
    assert_eq!(application_events[1], 0);
    assert_eq!(application_events[2], 2);
}

#[test]
fn test_msrp_rejects_mismatched_attribute_length() {
    let message = Message::new(
        MsrpAttributeType::TalkerAdvertise.into(),
        vec![msrp_vector(talker(0x0001_0000_0000_0001, 1000), &[JoinMt])],
    );
    let bytes = Mrpdu::new(0, vec![message]).to_bytes(&Msrp);
    assert_eq!(parse(&bytes, &Msrp).messages.len(), 1);
    assert_eq!(bytes[2], 25);

    let mut too_small = bytes.clone();
    too_small[2] = 4;
    assert_eq!(parse(&too_small, &Msrp).messages.len(), 0);

    let mut too_large = bytes;
    too_large[2] = 30;
    assert_eq!(parse(&too_large, &Msrp).messages.len(), 0);
}

#[test]
fn test_msrp_rejects_number_of_values_overrun() {
    let bytes = [
        0x00, // protocolVersion
        0x04, // attributeType = domain
        0x04, // attributeLength
        0x00, 0x09, // attributeListLength
        0x00, 0x32, // numberOfValues = 50
        0x06, 0x03, 0x00, 0x02, // Domain FirstValue
        0x00, 0x00, 0x00,
    ];
    assert_eq!(parse(&bytes, &Msrp).messages.len(), 0);
}

#[test]
fn test_msrp_rejects_wrong_protocol_version_truncated() {
    let bytes = [0x01, 0x04, 0x04, 0x00, 0x09];
    assert_eq!(parse(&bytes, &Msrp).messages.len(), 0);
}

#[test]
fn test_msrp_rejects_unknown_attribute_type() {
    let bytes = [
        0x00, 0x07, 0x04, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    assert_eq!(parse(&bytes, &Msrp).messages.len(), 0);
}

#[test]
fn test_msrp_rejects_three_packed_event_out_of_range() {
    let mut bytes = vec![0x00, 0x01, 0x19, 0x00, 0x1E, 0x00, 0x01];
    bytes.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0xBE, 0xEF]); // streamID
    bytes.extend_from_slice(&[0x91, 0xE0, 0xF0, 0x00, 0x12, 0x34]); // dest MAC
    bytes.extend_from_slice(&[0x00, 0x02]); // vlan
    bytes.extend_from_slice(&[0x00, 0x96]); // maxFrameSize
    bytes.extend_from_slice(&[0x00, 0x01]); // maxIntervalFrames
    bytes.push(0x60); // priorityAndRank
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // accumulatedLatency
    bytes.push(0xFA); // first event = 6
    bytes.extend_from_slice(&[0x00, 0x00]);

    let pdu = parse(&bytes, &Msrp);
    assert_eq!(pdu.messages.len(), 1);
    let vector = &pdu.messages[0].attribute_list[0];
    assert_eq!(
        vector.attribute_events(),
        Err(CodecError::UnknownAttributeEvent)
    );
}

#[test]
fn test_mvrp_rejects_undersized_attribute_length() {
    let bytes = [0x00, 0x01, 0x00, 0x00, 0x01];
    assert_eq!(parse(&bytes, &Mvrp).messages.len(), 0);
}

#[test]
fn test_mvrp_rejects_number_of_values_overrun() {
    let bytes = [
        0x00, 0x01, 0x02, 0x00, 0x64, 0x00, 0x64, 0x24, 0x00, 0x00, 0x00,
    ];
    assert_eq!(parse(&bytes, &Mvrp).messages.len(), 0);
}

#[test]
fn test_higher_protocol_version_parses_known_attributes() {
    let message = Message::new(
        MsrpAttributeType::TalkerAdvertise.into(),
        vec![msrp_vector(talker(0x0001_0000_0000_0001, 0), &[JoinMt])],
    );
    let mut bytes = Mrpdu::new(0, vec![message]).to_bytes(&Msrp);
    bytes[0] = 0x02;
    let pdu = parse(&bytes, &Msrp);
    assert_eq!(pdu.protocol_version, 2);
    assert_eq!(pdu.messages.len(), 1);
}

#[test]
fn test_mvrp_multi_value_vector_round_trips() {
    let message = Message::new(
        MVRP_VID_ATTRIBUTE_TYPE,
        vec![vlan_vector(100, &[JoinIn, JoinIn, JoinIn])],
    );
    let bytes = Mrpdu::new(0, vec![message]).to_bytes(&Mvrp);
    let pdu = parse(&bytes, &Mvrp);
    assert_eq!(pdu.messages.len(), 1);
    assert_eq!(pdu.messages[0].attribute_list.len(), 1);
    assert_eq!(pdu.messages[0].attribute_list[0].number_of_values(), 3);
}

#[test]
fn test_msrp_multi_message_pdu_round_trips() {
    let domain = MsrpValue::Domain(MsrpDomain {
        sr_class_id: SrClassId::A,
        sr_class_priority: Pcp::Ca,
        sr_class_vid: SR_PVID.0,
    });
    let messages = vec![
        Message::new(
            MsrpAttributeType::TalkerAdvertise.into(),
            vec![msrp_vector(talker(0x0001_0000_0000_0001, 0), &[JoinMt])],
        ),
        Message::new(
            MsrpAttributeType::Domain.into(),
            vec![msrp_vector(domain, &[JoinIn])],
        ),
    ];
    let bytes = Mrpdu::new(0, messages).to_bytes(&Msrp);
    assert_eq!(parse(&bytes, &Msrp).messages.len(), 2);
}

#[test]
fn test_mvrp_multi_vector_non_consecutive_round_trips() {
    let message = Message::new(
        MVRP_VID_ATTRIBUTE_TYPE,
        vec![
            vlan_vector(1, &[JoinIn, JoinIn]),
            vlan_vector(666, &[JoinIn]),
        ],
    );
    let bytes = Mrpdu::new(0, vec![message]).to_bytes(&Mvrp);
    let pdu = parse(&bytes, &Mvrp);
    assert_eq!(pdu.messages.len(), 1);
    let list = &pdu.messages[0].attribute_list;
    assert_eq!(list.len(), 2);
    let vids: Vec<Vlan> = list.iter().map(|v| v.first_value).collect();
    assert_eq!(vids, [Vlan(1), Vlan(666)]);
    assert_eq!(list[0].number_of_values(), 2);
    assert_eq!(list[1].number_of_values(), 1);
}

#[test]
fn test_end_of_pdu_is_an_implicit_end_mark() {
    let mrpdu = [
        0x00, 0x01, 0x02, 0x00, 0x01, 0x00, 0x66, 0x6C, 0x00, 0x01, 0x00, 0xCA, 0x6C, 0x00, 0x01,
        0x01, 0x2E, 0x6C, 0x00, 0x01, 0x01, 0x92, 0x6C, 0x00, 0x01, 0x01, 0xF6, 0x6C, 0x00, 0x01,
        0x02, 0x5A, 0x6C, 0x00, 0x01, 0x02, 0xBE, 0x6C, 0x00, 0x01, 0x03, 0x22, 0x6C, 0x00, 0x01,
        0x03, 0x86, 0x6C,
    ];
    let pdu = parse(&mrpdu, &Mvrp);
    assert_eq!(pdu.messages.len(), 1);
    let vids: Vec<u16> = pdu.messages[0]
        .attribute_list
        .iter()
        .map(|v| v.first_value.vid())
        .collect();
    assert_eq!(vids, [102, 202, 302, 402, 502, 602, 702, 802, 902]);
}

// PackedEncodingTests

#[test]
fn test_packed_events_pad_the_last_octet() {
    let values = |v: Vec<ThreePackedEvents>| v.into_iter().map(|e| e.0).collect::<Vec<u8>>();
    assert_eq!(values(ThreePackedEvents::chunked(&[1, 3, 0, 5])), [54, 180]);
    assert_eq!(values(ThreePackedEvents::chunked(&[1, 3, 0])), [54]);
    assert_eq!(values(ThreePackedEvents::chunked(&[])), Vec::<u8>::new());
    assert_eq!(
        FourPackedEvents::chunked(&[1, 2, 3, 0, 2]),
        [FourPackedEvents(108), FourPackedEvents(128)]
    );
    let events: Vec<u8> = [JoinIn, JoinMt, New, Lv]
        .into_iter()
        .map(u8::from)
        .collect();
    assert_eq!(values(ThreePackedEvents::chunked(&events)), [54, 180]);
}

#[test]
fn test_vector_attribute_serializes_packed_events() {
    let vector = VectorAttribute::with_subtypes(
        LeaveAllEvent::LeaveAll,
        Vlan(1),
        &[(JoinIn, 1), (JoinMt, 2), (New, 3), (Lv, 0)],
    );
    let mut out = Vec::new();
    let attribute_length = vector.serialize(&mut out);
    assert_eq!(attribute_length, 2);
    assert_eq!(out, [0x20, 0x04, 0x00, 0x01, 54, 180, 108]);
}

// Additional coverage (not in the Swift suite).

fn golden_msrp_pdu() -> (Mrpdu<MsrpValue>, Vec<u8>) {
    let talker = MsrpValue::TalkerAdvertise(MsrpTalker {
        stream_id: MsrpStreamId(0x0001_F2FE_D2A4_0000),
        data_frame_parameters: MsrpDataFrameParameters {
            destination_address: Eui48([0x91, 0xE0, 0xF0, 0x00, 0xB3, 0x68]),
            vlan_identifier: Vlan(2),
        },
        tspec: MsrpTspec {
            max_frame_size: 224,
            max_interval_frames: 1,
        },
        priority_and_rank: MsrpPriorityAndRank::new(Pcp::Ca, true),
        accumulated_latency: 784_711,
    });
    let listener = MsrpValue::Listener(MsrpStreamId(0x0001_F2FE_D2A4_0000));
    let domain = MsrpValue::Domain(MsrpDomain {
        sr_class_id: SrClassId::A,
        sr_class_priority: Pcp::Ca,
        sr_class_vid: 2,
    });
    let pdu = Mrpdu::new(
        0,
        vec![
            Message::new(1, vec![msrp_vector(talker, &[JoinIn])]),
            Message::new(
                3,
                vec![VectorAttribute::with_subtypes(
                    LeaveAllEvent::NullLeaveAllEvent,
                    listener,
                    &[(JoinIn, 2)],
                )],
            ),
            Message::new(4, vec![msrp_vector(domain, &[JoinIn])]),
        ],
    );
    #[rustfmt::skip]
    let bytes = vec![
        0x00,
        // Talker Advertise: type, length 25, list length 30
        0x01, 0x19, 0x00, 0x1E,
        0x00, 0x01,
        0x00, 0x01, 0xF2, 0xFE, 0xD2, 0xA4, 0x00, 0x00,
        0x91, 0xE0, 0xF0, 0x00, 0xB3, 0x68, 0x00, 0x02,
        0x00, 0xE0, 0x00, 0x01, 0x70, 0x00, 0x0B, 0xF9, 0x47,
        36,
        0x00, 0x00,
        // Listener: type, length 8, list length 14
        0x03, 0x08, 0x00, 0x0E,
        0x00, 0x01,
        0x00, 0x01, 0xF2, 0xFE, 0xD2, 0xA4, 0x00, 0x00,
        36, 128,
        0x00, 0x00,
        // Domain: type, length 4, list length 9
        0x04, 0x04, 0x00, 0x09,
        0x00, 0x01,
        0x06, 0x03, 0x00, 0x02,
        36,
        0x00, 0x00,
        // MRPDU EndMark
        0x00, 0x00,
    ];
    (pdu, bytes)
}

#[test]
fn golden_msrp_pdu_encodes_byte_exact() {
    let (pdu, bytes) = golden_msrp_pdu();
    assert_eq!(pdu.to_bytes(&Msrp), bytes);
    assert_eq!(parse(&bytes, &Msrp), pdu);
}

#[test]
fn golden_mmrp_pdu_round_trips() {
    use mrp::mmrp::{Mmrp, MmrpServiceRequirement, MmrpValue};
    let pdu = Mrpdu::new(
        0,
        vec![
            Message::new(
                1,
                vec![VectorAttribute::new(
                    LeaveAllEvent::LeaveAll,
                    MmrpValue::ServiceRequirement(MmrpServiceRequirement::AllGroups),
                    &[JoinIn, JoinMt],
                )],
            ),
            Message::new(
                2,
                vec![VectorAttribute::new(
                    LeaveAllEvent::NullLeaveAllEvent,
                    MmrpValue::Mac(Eui48([0x91, 0xE0, 0xF0, 0, 0, 1])),
                    &[New],
                )],
            ),
        ],
    );
    let bytes = pdu.to_bytes(&Mmrp);
    #[rustfmt::skip]
    let expected = [
        0x00,
        0x01, 0x01, 0x20, 0x02, 0x00, 6 * 6 + 3 * 6, 0x00, 0x00,
        0x02, 0x06, 0x00, 0x01, 0x91, 0xE0, 0xF0, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    assert_eq!(bytes, expected);
    assert_eq!(parse(&bytes, &Mmrp), pdu);
}

#[test]
fn reserved_leave_all_event_discards_message() {
    let mut bytes =
        Mrpdu::new(0, vec![Message::new(1, vec![vlan_vector(1, &[New])])]).to_bytes(&Mvrp);
    bytes[3] = (bytes[3] & 0x1F) | (3 << 5);
    assert_eq!(parse(&bytes, &Mvrp).messages.len(), 0);
}

#[test]
fn empty_input_is_an_error() {
    assert_eq!(Mrpdu::from_bytes(&[], &Msrp), Err(CodecError::Truncated));
}

#[test]
fn truncations_of_valid_pdus_never_panic() {
    let (_, golden) = golden_msrp_pdu();
    for len in 1..=golden.len() {
        let pdu = parse(&golden[..len], &Msrp);
        assert!(pdu.messages.len() <= 3);
    }
    let vlans = Mrpdu::new(1, vec![vlan_message(10), vlan_message(99)]).to_bytes(&Mvrp);
    for len in 1..=vlans.len() {
        let _ = parse(&vlans[..len], &Mvrp);
    }
}

#[test]
fn arbitrary_bytes_never_panic() {
    // xorshift: deterministic pseudo-random inputs plus every single-octet corruption
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..20_000 {
        let len = usize::try_from(next() % 80).unwrap();
        let bytes: Vec<u8> = (0..len).map(|_| next().to_le_bytes()[0]).collect();
        let _ = Mrpdu::from_bytes(&bytes, &Msrp);
        let _ = Mrpdu::from_bytes(&bytes, &Mvrp);
        let _ = Mrpdu::from_bytes(&bytes, &mrp::mmrp::Mmrp);
    }
    let (_, golden) = golden_msrp_pdu();
    for i in 0..golden.len() {
        for v in [0x00, 0x01, 0x7F, 0x80, 0xFF] {
            let mut bytes = golden.clone();
            bytes[i] = v;
            if let Ok(pdu) = Mrpdu::from_bytes(&bytes, &Msrp) {
                for m in &pdu.messages {
                    for a in &m.attribute_list {
                        let _ = a.attribute_events();
                        let _ = a.application_events();
                    }
                }
            }
        }
    }
}

// MRPDU fragmentation within the port MTU (10.8.2.8 c).

/// 150 talkers whose stream IDs and destinations do not chain: one vector each.
fn scattered_talker(i: u64) -> MsrpValue {
    MsrpValue::TalkerAdvertise(MsrpTalker {
        stream_id: MsrpStreamId(0x001B_C50A_CF00_0000 + 2 * i),
        data_frame_parameters: MsrpDataFrameParameters {
            destination_address: Eui48::try_from(0x91E0_F000_FE00 + 2 * i).unwrap(),
            vlan_identifier: Vlan(2),
        },
        ..MsrpTalker::default()
    })
}

fn fragment_values<C: ApplicationCodec>(
    pdus: &[Mrpdu<C::Value>],
    codec: &C,
    max_length: usize,
) -> Vec<C::Value> {
    let mut values = Vec::new();
    for pdu in pdus {
        let bytes = pdu.to_bytes(codec);
        assert!(bytes.len() <= max_length, "{} > {max_length}", bytes.len());
        let parsed = parse(&bytes, codec);
        assert_eq!(&parsed, pdu, "each fragment parses on its own");
        for vector in parsed.messages.iter().flat_map(|m| &m.attribute_list) {
            for i in 0..u64::from(vector.number_of_values()) {
                values.push(mrp::AttributeValue::make_value(&vector.first_value, i).unwrap());
            }
        }
    }
    values
}

#[test]
fn fragment_msrp_talkers_within_mtu() {
    let talkers: Vec<MsrpValue> = (0..150).map(scattered_talker).collect();
    let vectors = talkers.iter().map(|&t| msrp_vector(t, &[JoinIn])).collect();
    let listeners = (0..150)
        .map(|i| {
            VectorAttribute::with_subtypes(
                LeaveAllEvent::NullLeaveAllEvent,
                MsrpValue::Listener(MsrpStreamId(0x001B_C50A_CF00_0000 + 2 * i)),
                &[(JoinIn, 2)],
            )
        })
        .collect();
    let messages = vec![Message::new(1, vectors), Message::new(3, listeners)];
    let whole = Mrpdu::new(0, messages.clone()).to_bytes(&Msrp).len();
    let pdus = Mrpdu::fragment(&Msrp, messages, 1500);
    assert!(
        pdus.len() >= whole.div_ceil(1500),
        "{whole} octets in {} PDUs",
        pdus.len()
    );
    let values = fragment_values(&pdus, &Msrp, 1500);
    let listeners =
        (0..150).map(|i| MsrpValue::Listener(MsrpStreamId(0x001B_C50A_CF00_0000 + 2 * i)));
    let expected: Vec<MsrpValue> = talkers.into_iter().chain(listeners).collect();
    assert_eq!(values, expected, "every value, once, in order");
}

#[test]
fn fragment_mvrp_vectors_within_mtu() {
    let vectors = (1..=2046u16)
        .map(|i| vlan_vector(2 * i, &[JoinIn, Lv]))
        .collect();
    let messages = vec![Message::new(MVRP_VID_ATTRIBUTE_TYPE, vectors)];
    for mtu in [1500, 100, 12] {
        let pdus = Mrpdu::fragment(&Mvrp, messages.clone(), mtu);
        let values = fragment_values(&pdus, &Mvrp, mtu);
        let expected: Vec<Vlan> = (1..=2046u16)
            .flat_map(|i| [Vlan(2 * i), Vlan(2 * i + 1)])
            .collect();
        assert_eq!(values, expected);
    }
}

#[test]
fn small_declaration_is_one_unchanged_pdu() {
    let (pdu, bytes) = golden_msrp_pdu();
    let pdus = Mrpdu::fragment(&Msrp, pdu.messages.clone(), 1500);
    assert_eq!(pdus, [pdu]);
    assert_eq!(pdus[0].to_bytes(&Msrp), bytes);
    // exactly at the budget still fits
    assert_eq!(
        Mrpdu::fragment(&Msrp, pdus[0].messages.clone(), bytes.len()).len(),
        1
    );
    assert_eq!(
        Mrpdu::fragment(&Msrp, pdus[0].messages.clone(), bytes.len() - 1).len(),
        2
    );
}

#[test]
fn fragment_keeps_leave_all_in_first_pdu_of_each_type() {
    let leave_all = |vid| VectorAttribute::new(LeaveAllEvent::LeaveAll, Vlan(vid), &[JoinIn]);
    let messages = vec![Message::new(
        MVRP_VID_ATTRIBUTE_TYPE,
        (1..=40).map(|i| leave_all(3 * i)).collect(),
    )];
    let pdus = Mrpdu::fragment(&Mvrp, messages, 64);
    assert!(pdus.len() > 1);
    for (n, pdu) in pdus.iter().enumerate() {
        let expected = if n == 0 {
            LeaveAllEvent::LeaveAll
        } else {
            LeaveAllEvent::NullLeaveAllEvent
        };
        for vector in pdu.messages.iter().flat_map(|m| &m.attribute_list) {
            assert_eq!(vector.leave_all_event(), expected, "PDU {n}");
        }
    }
    let values = fragment_values(&pdus, &Mvrp, 64);
    assert_eq!(values, (1..=40).map(|i| Vlan(3 * i)).collect::<Vec<_>>());
}

#[test]
fn fragment_carries_a_bare_leave_all_once() {
    let talkers = (0..60)
        .map(|i| msrp_vector(scattered_talker(i), &[JoinIn]))
        .collect();
    let bare = |value| VectorAttribute::new(LeaveAllEvent::LeaveAll, value, &[]);
    let messages = vec![
        Message::new(1, talkers),
        Message::new(4, vec![bare(MsrpValue::Domain(MsrpDomain::default()))]),
    ];
    let pdus = Mrpdu::fragment(&Msrp, messages, 1500);
    assert!(pdus.len() > 1);
    let domain: Vec<_> = pdus
        .iter()
        .flat_map(|p| &p.messages)
        .filter(|m| m.attribute_type == 4)
        .collect();
    assert_eq!(domain.len(), 1, "one Domain LeaveAll");
    assert_eq!(
        domain[0].attribute_list[0].leave_all_event(),
        LeaveAllEvent::LeaveAll
    );
}

#[test]
fn oversized_vector_is_sent_alone() {
    let messages = vec![Message::new(
        MVRP_VID_ATTRIBUTE_TYPE,
        (1..=4).map(|i| vlan_vector(2 * i, &[JoinIn])).collect(),
    )];
    // one vector needs 1 + 4 + 5 + 2 = 12 octets; 8 fits none
    let pdus = Mrpdu::fragment(&Mvrp, messages, 8);
    assert_eq!(pdus.len(), 4);
    assert!(
        pdus.iter()
            .all(|p| p.messages.len() == 1 && p.messages[0].attribute_list.len() == 1)
    );
    assert!(Mrpdu::fragment(&Mvrp, Vec::new(), 8).is_empty());
}

#[test]
fn max_vector_values_bounds() {
    use mrp::{MAX_NUMBER_OF_VALUES, max_vector_values};
    // MVRP: 3 + 4 + 2 + 2 framing leaves 39 octets of ThreePackedEvents
    assert_eq!(max_vector_values(2, false, false, 50), 117);
    // MSRP Listener: 3 + 6 + 2 + 8 framing leaves 81 octets of packed events and subtypes
    let n = max_vector_values(8, true, true, 100);
    assert!(n.div_ceil(3) + n.div_ceil(4) <= 81);
    assert!((n + 1).div_ceil(3) + (n + 1).div_ceil(4) > 81);
    assert_eq!(
        max_vector_values(6, false, false, 9000),
        usize::from(MAX_NUMBER_OF_VALUES)
    );
    assert_eq!(max_vector_values(25, true, true, 10), 1);
}

// a bare LeaveAll vector that lands after its type's first MRPDU has nothing left to say
#[test]
fn fragment_drops_a_bare_leave_all_vector_after_the_first_pdu() {
    let leave_all = |vid, events: &[AttributeEvent]| {
        VectorAttribute::new(LeaveAllEvent::LeaveAll, Vlan(vid), events)
    };
    let messages = vec![Message::new(
        MVRP_VID_ATTRIBUTE_TYPE,
        vec![leave_all(10, &[JoinIn; 30]), leave_all(0, &[])],
    )];
    let pdus = Mrpdu::fragment(&Mvrp, messages, 24);
    assert_eq!(pdus.len(), 1);
    let vectors = &pdus[0].messages[0].attribute_list;
    assert_eq!(vectors.len(), 1);
    assert_eq!(vectors[0].leave_all_event(), LeaveAllEvent::LeaveAll);
}

// NumberOfValues is 13 bits (10.8.2.8 e): a longer vector is a caller error
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "MAX_NUMBER_OF_VALUES")]
fn vector_of_more_than_8191_events_is_rejected() {
    let _ = vlan_vector(1, &[JoinIn; 8192]);
}

#[test]
fn test_mvrp_rejects_first_value_4095() {
    let mut bytes = Mrpdu::new(0, vec![vlan_message(4094)]).to_bytes(&Mvrp);
    let at = bytes.windows(2).position(|w| w == [0x0F, 0xFE]).unwrap();
    bytes[at + 1] = 0xFF;
    assert_eq!(parse(&bytes, &Mvrp).messages.len(), 0);
}
