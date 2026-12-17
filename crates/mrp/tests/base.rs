// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift (IEEE 802 primitives, serialization).

use mrp::{
    AttributeEvent, CodecError, Cursor, Eui48, Ieee802Packet, MapContextIdentifier, Pcp, Tci,
};

#[test]
fn test_eui48() {
    let eui48 = Eui48([0, 0, 0, 0, 0x1, 0xFF]);
    assert_eq!(u64::from(eui48), 0x1FF);
    assert_eq!(Eui48::try_from(0x1FF), Ok(eui48));
}

#[test]
fn test_string_to_mac_address() {
    let valid = [
        ("01:02:03:04:05:06", "01:02:03:04:05:06"),
        ("aa:bb:cc:dd:ee:ff", "aa:bb:cc:dd:ee:ff"),
        ("AA:BB:CC:DD:EE:FF", "aa:bb:cc:dd:ee:ff"),
        ("aA:bB:cC:dD:eE:fF", "aa:bb:cc:dd:ee:ff"),
        ("ff:ff:ff:ff:ff:ff", "ff:ff:ff:ff:ff:ff"),
        ("00:00:00:00:00:00", "00:00:00:00:00:00"),
    ];
    for (input, expected) in valid {
        let mac: Eui48 = input.parse().unwrap();
        assert_eq!(mac.to_string(), expected);
    }

    let invalid = [
        "010203040506",
        "01:02:03:04:05",
        "01:02:03:04:05:06:07",
        "zz:zz:zz:zz:zz:zz",
        "1:2:3:4:5:6",
        "001:002:003:004:005:006",
        "",
        ":::::",
        "01:02:03:04",
        "01:02:03:04:05:06:07:08",
    ];
    for input in invalid {
        assert!(input.parse::<Eui48>().is_err(), "{input}");
    }

    let converted = "01:23:45:67:89:ab".parse::<Eui48>().unwrap().to_string();
    let round_trip: Eui48 = converted.parse().unwrap();
    assert_eq!(round_trip.to_string(), converted);
}

#[test]
fn test_attribute_event_equality() {
    assert_eq!(AttributeEvent::JoinMt, AttributeEvent::JoinMt);
}

#[test]
fn test_big_endian_integer_serialization() {
    assert_eq!(0x1234u16.to_be_bytes(), [0x12, 0x34]);
    assert_eq!(0x1234_5678u32.to_be_bytes(), [0x12, 0x34, 0x56, 0x78]);
    assert_eq!(
        0x1234_5678_9ABC_DEF0u64.to_be_bytes(),
        [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0]
    );

    assert_eq!(Cursor::new(&[0x12, 0x34]).read_u16(), Ok(0x1234));
    assert_eq!(
        Cursor::new(&[0x12, 0x34, 0x56, 0x78]).read_u32(),
        Ok(0x1234_5678)
    );
    assert_eq!(
        Cursor::new(&[0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0]).read_u64(),
        Ok(0x1234_5678_9ABC_DEF0)
    );
}

#[test]
fn test_eui48_serialization() {
    let bytes = [0x01, 0x80, 0xC2, 0x00, 0x00, 0x21];
    let eui48 = Eui48(bytes);
    assert_eq!(eui48.0, bytes);
    assert_eq!(Cursor::new(&bytes).read_eui48(), Ok(eui48));
}

// Additional coverage (not in the Swift suite).

#[test]
fn eui48_predicates_and_overflow() {
    assert!(mrp::INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS.is_link_local());
    assert!(!mrp::CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS.is_link_local());
    assert!(mrp::CUSTOMER_BRIDGE_MMRP_GROUP_ADDRESS.is_mrp_application_group_address());
    assert!(mrp::CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS.is_multicast());
    assert!(!Eui48([0x02, 0, 0, 0, 0, 1]).is_multicast());
    assert_eq!(
        Eui48::try_from(1u64 << 48),
        Err(CodecError::InvalidArgument)
    );
    assert_eq!(Eui48([0xFF; 6]).checked_add(1), None);
    assert_eq!(Cursor::new(&[0x01]).read_u16(), Err(CodecError::Truncated));
}

#[test]
fn tagged_packet_round_trips() {
    let ctx = MapContextIdentifier(2);
    let packet = ctx.packet(
        mrp::INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS,
        Eui48([0x02, 0, 0, 0, 0, 1]),
        0x22EA,
        vec![0, 1, 2],
    );
    let bytes = packet.to_bytes();
    assert_eq!(bytes[12..16], [0x81, 0x00, 0x00, 0x02]);
    let parsed = Ieee802Packet::try_from(bytes.as_slice()).unwrap();
    assert_eq!(parsed, packet);
    assert_eq!(MapContextIdentifier::from(&parsed), ctx);
    assert!(Ieee802Packet::try_from(&bytes[..13]).is_err());

    let mut tci = Tci(0x7000);
    tci.set_vid(2);
    assert_eq!(tci, Tci(0x7002));
    assert_eq!(tci.pcp(), Pcp::Ca);
}
