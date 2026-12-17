// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// PTP primitive, header and management TLV codec tests.

use pmc::{
    ClockIdentity, ClockQuality, ControlField, Error, FlagField0, FlagField1, HEADER_SIZE, Header,
    MajorSdoId, ManagementErrorId, ManagementId, ManagementMessage, ManagementTlv, MessageType,
    OrganizationExtension, PortIdentity, PtpVersion, Timestamp,
};

const CLOCK_ID: ClockIdentity = ClockIdentity([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]);

/// The 34-byte management header shared by the hand-built messages below.
fn management_header(message_length: u16, sequence_id: u16) -> Vec<u8> {
    let [len_hi, len_lo] = message_length.to_be_bytes();
    let [seq_hi, seq_lo] = sequence_id.to_be_bytes();
    #[rustfmt::skip]
    let bytes = vec![
        0x0D, 0x02, len_hi, len_lo, // majorSdoId|messageType, version, messageLength
        0x00, 0x00, 0x00, 0x00,     // domainNumber, minorSdoId, flagField0/1
        0, 0, 0, 0, 0, 0, 0, 0,     // correctionField
        0, 0, 0, 0,                 // messageTypeSpecific
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x00, 0x01, // sourcePortIdentity
        seq_hi, seq_lo, 0x04, 0x7F, // sequenceId, controlField, logMessageInterval
    ];
    bytes
}

/// Management fields between the header and the TLV.
fn management_body(action: u8) -> [u8; 14] {
    #[rustfmt::skip]
    let body = [
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // targetPortIdentity
        0x01, 0x01, action, 0x00, // starting/boundaryHops, actionField, reserved
    ];
    body
}

#[test]
fn test_ptp_timestamp_serialization() {
    let timestamp = Timestamp {
        seconds_msb: 0x0000,
        seconds_lsb: 0x1234_5678,
        nanoseconds: 0x9ABC_DEF0,
    };
    let mut bytes = Vec::new();
    timestamp.serialize(&mut bytes);

    // 48 bits of seconds + 32 bits of nanoseconds
    assert_eq!(bytes.len(), 10);
    assert_eq!(
        bytes,
        [0x00, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0]
    );

    let deserialized = Timestamp::parse(&bytes).unwrap();
    assert_eq!(deserialized.seconds_msb, 0x0000);
    assert_eq!(deserialized.seconds_lsb, 0x1234_5678);
    assert_eq!(deserialized.nanoseconds, 0x9ABC_DEF0);
}

#[test]
fn test_ptp_clock_identity_serialization() {
    let mut bytes = Vec::new();
    CLOCK_ID.serialize(&mut bytes);

    assert_eq!(bytes.len(), 8);
    assert_eq!(bytes, [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]);
    assert_eq!(ClockIdentity::parse(&bytes).unwrap(), CLOCK_ID);
}

#[test]
fn test_ptp_clock_identity_from_eui48() {
    let clock_id = ClockIdentity::from_eui48([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    let mut bytes = Vec::new();
    clock_id.serialize(&mut bytes);

    // FF:FE is inserted in the middle
    assert_eq!(bytes, [0xAA, 0xBB, 0xCC, 0xFF, 0xFE, 0xDD, 0xEE, 0xFF]);
}

#[test]
fn test_ptp_port_identity_serialization() {
    let port_id = PortIdentity::new(CLOCK_ID, 0x1234);
    let mut bytes = Vec::new();
    port_id.serialize(&mut bytes);

    assert_eq!(bytes.len(), 10);
    assert_eq!(
        bytes,
        [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x12, 0x34]
    );

    let deserialized = PortIdentity::parse(&bytes).unwrap();
    assert_eq!(deserialized.clock_identity, CLOCK_ID);
    assert_eq!(deserialized.port_number, 0x1234);
}

#[test]
fn test_ptp_clock_quality_serialization() {
    let clock_quality = ClockQuality {
        clock_class: 248,
        clock_accuracy: 0x21,
        offset_scaled_log_variance: 0x4321,
    };
    let mut bytes = Vec::new();
    clock_quality.serialize(&mut bytes);

    assert_eq!(bytes.len(), 4);
    assert_eq!(bytes, [248, 0x21, 0x43, 0x21]);

    let deserialized = ClockQuality::parse(&bytes).unwrap();
    assert_eq!(deserialized.clock_class, 248);
    assert_eq!(deserialized.clock_accuracy, 0x21);
    assert_eq!(deserialized.offset_scaled_log_variance, 0x4321);
}

#[test]
fn test_ptp_header_serialization() {
    // messageLength is checked against the bytes remaining after the first four
    let total_bytes = 54;
    let message_length = 50;
    let header = Header {
        major_sdo_id: MajorSdoId::IEEE_8021AS.0,
        message_type: MessageType::Management,
        version: PtpVersion::V2,
        message_length,
        domain_number: 0,
        minor_sdo_id: 0,
        flag_field0: FlagField0::UNICAST,
        flag_field1: FlagField1::PTP_TIMESCALE,
        correction_field: 0,
        message_type_specific: [0; 4],
        source_port_identity: PortIdentity::new(CLOCK_ID, 1),
        sequence_id: 42,
        control_field: ControlField::for_message_type(MessageType::Management),
        log_message_interval: 0,
    };
    let mut bytes = Vec::new();
    header.serialize(&mut bytes);

    assert_eq!(bytes.len(), HEADER_SIZE);
    assert_eq!(header.message_type, MessageType::Management);
    assert_eq!(header.version, PtpVersion::V2);
    assert_eq!(header.sequence_id, 42);

    bytes.resize(total_bytes, 0);
    let deserialized = Header::parse(&bytes).unwrap();
    assert_eq!(deserialized.message_type, MessageType::Management);
    assert_eq!(deserialized.version, PtpVersion::V2);
    assert_eq!(deserialized.message_length, message_length);
    assert_eq!(deserialized.sequence_id, 42);
}

#[test]
fn test_ptp_management_error_status_parsing() {
    let mut bytes = management_header(54, 1);
    bytes.extend_from_slice(&management_body(0x02)); // RESPONSE
    #[rustfmt::skip]
    bytes.extend_from_slice(&[
        0x00, 0x02, 0x00, 0x0C, // MANAGEMENT_ERROR_STATUS, length 12
        0x00, 0x01, 0x20, 0x00, // RESPONSE_TOO_BIG, DEFAULT_DATA_SET
        0x00, 0x00, 0x00, 0x00, // reserved
        b'T', b'E', b'S', b'T', // displayData
    ]);

    // the error status is decoded as a TLV, not raised as a parse error
    let message = ManagementMessage::parse(&bytes).unwrap();
    assert_eq!(
        message.tlv,
        ManagementTlv::Error {
            error: ManagementErrorId::ResponseTooBig,
            id: ManagementId::DefaultDataSet.into(),
            display_data: b"TEST".to_vec(),
        }
    );
}

#[test]
fn test_ptp_unknown_management_id_parsing() {
    let mut bytes = management_header(56, 2);
    bytes.extend_from_slice(&management_body(0x00)); // GET
    #[rustfmt::skip]
    bytes.extend_from_slice(&[
        0x00, 0x01, 0x00, 0x08, // MANAGEMENT, length 8
        0xFF, 0xFF,             // unknown managementId
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, // dataField
    ]);

    assert_eq!(
        ManagementMessage::parse(&bytes),
        Err(Error::UnknownEnumerationValue)
    );
}

#[test]
fn test_ptp_header_message_length_validation() {
    // messageLength is validated against the whole buffer, not what follows it
    let bytes = management_header(34, 1);
    assert!(Header::parse(&bytes).is_ok());
}

#[test]
fn test_ptp_header_message_length_truncated() {
    let bytes = management_header(100, 1);
    assert_eq!(Header::parse(&bytes), Err(Error::MessageTruncated));
}

#[test]
fn test_ptp_header_with_70_byte_message() {
    let mut bytes = management_header(70, 1);
    bytes.extend_from_slice(&management_body(0x00)); // GET
    // MANAGEMENT, length 18, NULL_PTP_MANAGEMENT, 16 bytes of data
    bytes.extend_from_slice(&[0x00, 0x01, 0x00, 0x12, 0x00, 0x00]);
    bytes.extend_from_slice(&[0; 16]);
    assert_eq!(bytes.len(), 70);

    let message = ManagementMessage::parse(&bytes).unwrap();
    assert_eq!(message.header.message_length, 70);
}

#[test]
fn test_ptp_header_round_trip() {
    let header = Header {
        message_type_specific: [0x01, 0x02, 0x03, 0x04],
        ..Header::management(
            MajorSdoId::IEEE_8021AS.0,
            u16::try_from(HEADER_SIZE).unwrap(),
            0,
            PortIdentity::new(CLOCK_ID, 0x0102),
            0xABCD,
        )
    };
    let mut bytes = Vec::new();
    header.serialize(&mut bytes);
    assert_eq!(bytes.len(), HEADER_SIZE);
    // messageTypeSpecific, then sourcePortIdentity
    assert_eq!(bytes[16..20], [0x01, 0x02, 0x03, 0x04]);
    assert_eq!(
        bytes[20..30],
        [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x01, 0x02]
    );

    let parsed = Header::parse(&bytes).unwrap();
    assert_eq!(parsed.message_type_specific, [0x01, 0x02, 0x03, 0x04]);
    assert_eq!(parsed.source_port_identity, header.source_port_identity);
    assert_eq!(parsed.sequence_id, 0xABCD);
}

#[test]
fn test_organization_extension_tlv_round_trip() {
    // organizationId 00-80-C2, organizationSubType 00-00-01
    let bytes = [0x00, 0x80, 0xC2, 0x00, 0x00, 0x01];
    let tlv = OrganizationExtension::decode(&bytes).unwrap();
    assert_eq!(tlv.id, [0x00, 0x80, 0xC2]);
    assert_eq!(tlv.subtype, [0x00, 0x00, 0x01]);
    assert_eq!(tlv.encode(), bytes);
}
