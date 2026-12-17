// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Translated from Tests/MRPTests/MRPTests.swift (attribute value codecs).

use std::collections::HashSet;

use mrp::mmrp::{Mmrp, MmrpServiceRequirement, MmrpValue};
use mrp::msrp::{
    Msrp, MsrpAttributeType, MsrpDataFrameParameters, MsrpDomain, MsrpFailure, MsrpPriorityAndRank,
    MsrpStreamId, MsrpSystemId, MsrpTalker, MsrpTspec, MsrpValue, SrClassId, TsnFailureCode,
};
use mrp::{ApplicationCodec, AttributeValue, CodecError, Cursor, Eui48, Pcp, Vlan};

fn talker(stream_id: u64, dest: [u8; 6], latency: u32) -> MsrpTalker {
    MsrpTalker {
        stream_id: MsrpStreamId(stream_id),
        data_frame_parameters: MsrpDataFrameParameters {
            destination_address: Eui48(dest),
            vlan_identifier: Vlan(2),
        },
        tspec: MsrpTspec {
            max_frame_size: 64,
            max_interval_frames: 1,
        },
        priority_and_rank: MsrpPriorityAndRank::new(Pcp::Ca, false),
        accumulated_latency: latency,
    }
}

fn round_trip<C: ApplicationCodec>(codec: &C, value: &C::Value) -> C::Value {
    let bytes = value.to_bytes();
    codec
        .deserialize(value.attribute_type(), &mut Cursor::new(&bytes))
        .unwrap()
}

#[test]
fn test_mmrp_serialization() {
    let service_req = MmrpValue::ServiceRequirement(MmrpServiceRequirement::AllGroups);
    assert_eq!(service_req.to_bytes(), [0x00]);
    assert_eq!(
        Mmrp.deserialize(1, &mut Cursor::new(&[0x00])),
        Ok(service_req)
    );

    let mac = Eui48([0x01, 0x80, 0xC2, 0x00, 0x00, 0x0E]);
    let mac_value = MmrpValue::Mac(mac);
    let deserialized = round_trip(&Mmrp, &mac_value);
    assert_eq!(deserialized.to_bytes(), mac_value.to_bytes());
    assert_eq!(deserialized, MmrpValue::Mac(mac));
}

#[test]
fn test_msrp_talker_advertise_encoding() {
    let bytes = [
        0x00, 0x01, 0xF2, 0xFE, 0xD2, 0xA4, 0x00, 0x00, 0x91, 0xE0, 0xF0, 0x00, 0xB3, 0x68, 0x00,
        0x02, 0x00, 0xE0, 0x00, 0x01, 0x70, 0x00, 0x0B, 0xF9, 0x47,
    ];
    let talker_advertise = MsrpValue::TalkerAdvertise(MsrpTalker {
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
    assert_eq!(talker_advertise.to_bytes(), bytes);
}

#[test]
fn test_msrp_priority_and_rank_ignores_reserved_bits() {
    let clean = MsrpPriorityAndRank::new(Pcp::Ca, true);
    assert_eq!(clean.value() & 0x0F, 0);

    let parsed = MsrpPriorityAndRank::from(clean.value() | 0x0F);
    assert_eq!(parsed, clean);
    assert_eq!(parsed.data_frame_priority(), clean.data_frame_priority());
    assert_eq!(parsed.rank(), clean.rank());
    assert_eq!(parsed.value(), clean.value());
}

#[test]
fn test_msrp_system_id_creation() {
    assert_eq!(MsrpSystemId(0x7FFF_F8FB_1C25).0, 0x7FFF_F8FB_1C25);
    assert_eq!(
        MsrpSystemId(9_223_372_056_556_595_877).0,
        9_223_372_056_556_595_877
    );
}

#[test]
fn test_msrp_system_id_equality() {
    let a = MsrpSystemId(0x7FFF_F8FB_1C25);
    assert_eq!(a, MsrpSystemId(0x7FFF_F8FB_1C25));
    assert_ne!(a, MsrpSystemId(0x1234_5678_90AB_CDEF));
}

#[test]
fn test_msrp_system_id_description() {
    assert_eq!(
        MsrpSystemId(0x7FFF_F8FB_1C25).to_string(),
        "00007ffff8fb1c25"
    );
    assert_eq!(
        MsrpSystemId(0x1234_5678_90AB_CDEF).to_string(),
        "1234567890abcdef"
    );
}

#[test]
fn test_msrp_system_id_serialization() {
    let failure = MsrpFailure {
        system_id: MsrpSystemId(0x1234_5678_90AB_CDEF),
        failure_code: TsnFailureCode::Unknown,
    };
    let mut out = Vec::new();
    failure.serialize(&mut out);
    assert_eq!(out[..8], [0x12, 0x34, 0x56, 0x78, 0x90, 0xAB, 0xCD, 0xEF]);
}

#[test]
fn test_msrp_system_id_parsing() {
    let bytes = [0x12, 0x34, 0x56, 0x78, 0x90, 0xAB, 0xCD, 0xEF, 0x01];
    let failure = MsrpFailure::parse(&mut Cursor::new(&bytes)).unwrap();
    assert_eq!(failure.system_id.0, 0x1234_5678_90AB_CDEF);
}

#[test]
fn test_msrp_system_id_hashable() {
    let mut set = HashSet::new();
    set.insert(MsrpSystemId(0x7FFF_F8FB_1C25));
    set.insert(MsrpSystemId(0x7FFF_F8FB_1C25));
    assert_eq!(set.len(), 1);
    set.insert(MsrpSystemId(0x1234_5678_90AB_CDEF));
    assert_eq!(set.len(), 2);
}

#[test]
fn test_msrp_serialization() {
    let stream_id = MsrpStreamId(0x1234_5678_9ABC_DEF0);
    let talker = MsrpValue::TalkerAdvertise(MsrpTalker {
        stream_id,
        accumulated_latency: 1000,
        ..MsrpTalker::default()
    });
    let MsrpValue::TalkerAdvertise(parsed) = round_trip(&Msrp, &talker) else {
        panic!("not a Talker Advertise");
    };
    assert_eq!(parsed.stream_id, stream_id);
    assert_eq!(parsed.accumulated_latency, 1000);

    let listener = MsrpValue::Listener(stream_id);
    assert_eq!(round_trip(&Msrp, &listener).stream_id(), Some(stream_id));

    let domain = MsrpDomain::default();
    let MsrpValue::Domain(parsed) = round_trip(&Msrp, &MsrpValue::Domain(domain)) else {
        panic!("not a Domain");
    };
    assert_eq!(parsed.sr_class_id, domain.sr_class_id);
    assert_eq!(parsed.sr_class_priority, domain.sr_class_priority);
    assert_eq!(parsed.sr_class_vid, domain.sr_class_vid);
}

#[test]
fn test_value_make_relative() {
    assert_eq!(Vlan(100).make_value(5), Ok(Vlan(105)));
    assert_eq!(
        MmrpValue::ServiceRequirement(MmrpServiceRequirement::AllGroups).make_value(1),
        Ok(MmrpValue::ServiceRequirement(
            MmrpServiceRequirement::AllUnregisteredGroups
        ))
    );
    assert_eq!(
        MmrpValue::Mac(Eui48([0x01, 0x80, 0xC2, 0x00, 0x00, 0x10])).make_value(0x05),
        Ok(MmrpValue::Mac(Eui48([0x01, 0x80, 0xC2, 0x00, 0x00, 0x15])))
    );
}

// a received ServiceRequirement vector longer than the value space is rejected
#[test]
fn test_mmrp_service_requirement_make_value_rejects_out_of_range() {
    let sr = MmrpValue::ServiceRequirement;
    assert_eq!(
        sr(MmrpServiceRequirement::AllGroups).make_value(1),
        Ok(sr(MmrpServiceRequirement::AllUnregisteredGroups))
    );
    for index in [2, 255, 256, 1 << 32] {
        assert!(
            sr(MmrpServiceRequirement::AllGroups)
                .make_value(index)
                .is_err()
        );
        assert!(
            sr(MmrpServiceRequirement::AllUnregisteredGroups)
                .make_value(index)
                .is_err()
        );
    }
}

#[test]
fn test_serialization_error_handling() {
    assert_eq!(
        Vlan(0x1000).make_value(1),
        Err(CodecError::InvalidAttributeValue)
    );
    assert_eq!(
        MsrpStreamId(u64::MAX).checked_add(1),
        Err(CodecError::InvalidAttributeValue)
    );
    assert_eq!(
        MsrpValue::Listener(MsrpStreamId(u64::MAX)).make_value(1),
        Err(CodecError::InvalidAttributeValue)
    );
    assert_eq!(
        MmrpValue::Mac(Eui48([0xFF; 6])).make_value(1),
        Err(CodecError::InvalidAttributeValue)
    );
    assert_eq!(
        Vlan::parse(&mut Cursor::new(&[0xFF, 0xFF])),
        Err(CodecError::InvalidAttributeValue)
    );
    assert!(Cursor::new(&[0x01]).read_u16().is_err());
}

#[test]
fn test_talker_coalescing_is_latency_sensitive() {
    let first = MsrpValue::TalkerAdvertise(talker(
        0x0001_0000_0000_0000,
        [0x91, 0xE0, 0xF0, 0, 0, 1],
        1000,
    ));
    let reconstructed = first.make_value(1).unwrap();
    let same_latency = MsrpValue::TalkerAdvertise(talker(
        0x0001_0000_0000_0001,
        [0x91, 0xE0, 0xF0, 0, 0, 2],
        1000,
    ));
    let diff_latency = MsrpValue::TalkerAdvertise(talker(
        0x0001_0000_0000_0001,
        [0x91, 0xE0, 0xF0, 0, 0, 2],
        2000,
    ));

    assert_eq!(reconstructed.to_bytes(), same_latency.to_bytes());
    assert_ne!(reconstructed.to_bytes(), diff_latency.to_bytes());
    assert_eq!(reconstructed, same_latency);
    assert_ne!(reconstructed, diff_latency);
    assert_eq!(reconstructed.index(), diff_latency.index());
}

// Additional coverage (not in the Swift suite).

#[test]
fn identity_semantics_match_swift() {
    let t = talker(7, [0x91, 0xE0, 0xF0, 0, 0, 1], 1000);
    let failure = MsrpFailure {
        system_id: MsrpSystemId(1),
        failure_code: TsnFailureCode::InsufficientBandwidth,
    };
    let advertise = MsrpValue::TalkerAdvertise(t);
    let failed = MsrpValue::TalkerFailed(t.with_accumulated_latency(2000), failure);
    assert!(advertise.is_equal_identity(&failed));
    assert!(failed.is_equal_identity(&advertise));
    assert_ne!(advertise, failed);

    let mut changed = t;
    changed.tspec.max_frame_size = 65;
    assert!(!advertise.is_equal_identity(&MsrpValue::TalkerAdvertise(changed)));

    // Listener identity is index-only, as Swift's `other.index == index`
    let listener = MsrpValue::Listener(MsrpStreamId(7));
    assert!(listener.is_equal_identity(&advertise));
    assert!(!advertise.is_equal_identity(&listener));

    let class_a = |priority| {
        MsrpValue::Domain(MsrpDomain {
            sr_class_id: SrClassId::A,
            sr_class_priority: priority,
            sr_class_vid: 2,
        })
    };
    assert!(class_a(Pcp::Ca).is_equal_identity(&class_a(Pcp::Ca)));
    assert!(!class_a(Pcp::Ca).is_equal_identity(&class_a(Pcp::Ee)));

    let service = MmrpValue::ServiceRequirement(MmrpServiceRequirement::AllGroups);
    assert!(service.is_equal_identity(&MmrpValue::Mac(Eui48::default())));
}

#[test]
fn talker_failed_encodes_failure_information() {
    let t = talker(7, [0x91, 0xE0, 0xF0, 0, 0, 1], 1000);
    let failure = MsrpFailure {
        system_id: MsrpSystemId(0x0102_0304_0506_0708),
        failure_code: TsnFailureCode::EgressPortIsNotAvbCapable,
    };
    let failed = MsrpValue::TalkerFailed(t, failure);
    let bytes = failed.to_bytes();
    assert_eq!(bytes.len(), 34);
    assert_eq!(bytes[25..], [1, 2, 3, 4, 5, 6, 7, 8, 8]);
    assert_eq!(round_trip(&Msrp, &failed), failed);

    let mut bad = bytes;
    bad[33] = 26;
    assert_eq!(
        Msrp.deserialize(
            MsrpAttributeType::TalkerFailed.into(),
            &mut Cursor::new(&bad)
        ),
        Err(CodecError::InvalidFailureCode)
    );
}

#[test]
fn domain_make_value_bounds() {
    let domain = |sr_class_id, sr_class_priority, sr_class_vid| MsrpDomain {
        sr_class_id,
        sr_class_priority,
        sr_class_vid,
    };
    let b = domain(SrClassId::B, Pcp::Ee, 2);
    assert_eq!(b.checked_add(1), Ok(domain(SrClassId::A, Pcp::Ca, 2)));
    assert_eq!(b.checked_add(2), Err(CodecError::InvalidSrClassId));
    assert_eq!(
        domain(SrClassId::G, Pcp::Nc, 3).checked_add(1),
        Err(CodecError::InvalidSrClassPriority)
    );
    assert_eq!(b.checked_add(u64::MAX), Err(CodecError::InvalidSrClassId));

    let parse = |bytes: [u8; 4]| MsrpDomain::parse(&mut Cursor::new(&bytes));
    assert_eq!(parse([7, 3, 0, 2]), Err(CodecError::InvalidSrClassId));
    assert_eq!(parse([6, 8, 0, 2]), Err(CodecError::InvalidSrClassPriority));
    assert_eq!(parse([6, 3, 0x10, 2]), Err(CodecError::InvalidSrClassVid));
}

#[test]
fn service_requirement_make_value_never_panics() {
    let v = MmrpValue::ServiceRequirement(MmrpServiceRequirement::AllUnregisteredGroups);
    for offset in [1, 256, u64::MAX] {
        assert_eq!(v.make_value(offset), Err(CodecError::InvalidAttributeValue));
    }
}

#[test]
fn stream_id_formatting() {
    let id: MsrpStreamId = "0001f2fed2a40000".parse().unwrap();
    assert_eq!(id, MsrpStreamId(0x0001_F2FE_D2A4_0000));
    assert_eq!(id.to_string(), "0x0001f2fed2a40000");
    assert_eq!(format!("{id:016x}"), "0001f2fed2a40000");
    assert!("xyz".parse::<MsrpStreamId>().is_err());
}

#[test]
fn null_values() {
    assert_eq!(
        Msrp.make_null_value(4),
        Ok(MsrpValue::Domain(MsrpDomain::default()))
    );
    assert_eq!(
        MsrpValue::Domain(MsrpDomain::default()).to_bytes(),
        [5, 2, 0, 2]
    );
    assert_eq!(
        Msrp.make_null_value(5),
        Err(CodecError::UnknownAttributeType)
    );
    assert_eq!(
        Mmrp.make_null_value(2),
        Ok(MmrpValue::Mac(Eui48::default()))
    );
}
