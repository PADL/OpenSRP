// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Golden-byte codec tests, laid out after linuxptp's msg.h, tlv.h and ddt.h.

use pmc::{
    ActionField, AlternateTimeOffsetEnable, AlternateTimeOffsetName, AlternateTimeOffsetProperties,
    ClockDescription, ClockIdentity, ClockQuality, CmldsInfoNp, CurrentDataSet, DefaultDataSet,
    DefaultDataSetFlags, DelayMechanism, Error, Event, ExternalGrandmasterPropertiesNp,
    GrandmasterSettingsNp, ManagementData, ManagementErrorId, ManagementId, ManagementMessage,
    ManagementTlv, MessageType, Notification, ParentDataSet, PhysicalAddress, PortAddress,
    PortCorrectionsNp, PortDataSet, PortDataSetNp, PortHwclockFlags, PortHwclockNp, PortIdentity,
    PortPropertiesNp, PortServiceStatsNp, PortState, PortStatsNp, PowerProfileSettingsNp,
    PowerProfileVersion, PtpText, ScaledNs, SubscribeEventsNp, TimeFlags, TimePropertiesDataSet,
    TimeSource, TimeStatusNp, Timestamp, Timestamping, Uncertain, UnicastMasterEntry,
    UnicastMasterState, UnicastMasterTableNp,
};

const SOURCE: PortIdentity = PortIdentity {
    clock_identity: ClockIdentity([0, 0, 0, 0, 0, 0, 0x12, 0x34]),
    port_number: 0x5678,
};

#[test]
fn get_default_data_set_request_matches_linuxptp_layout() {
    let request = ManagementMessage::request(
        1,
        0,
        SOURCE,
        PortIdentity::WILDCARD,
        5,
        ActionField::Get,
        ManagementTlv::empty(ManagementId::DefaultDataSet),
    );
    #[rustfmt::skip]
    let expected: Vec<u8> = vec![
        0x1D, 0x02, 0x00, 0x36, // majorSdoId|type, version, messageLength 54
        0x00, 0x00, 0x04, 0x08, // domain, minorSdoId, flags (unicast, PTP timescale)
        0, 0, 0, 0, 0, 0, 0, 0, // correctionField
        0, 0, 0, 0,             // messageTypeSpecific
        0, 0, 0, 0, 0, 0, 0x12, 0x34, 0x56, 0x78, // sourcePortIdentity
        0x00, 0x05, 0x04, 0x00, // sequenceId, controlField, logMessageInterval
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // targetPortIdentity
        0x00, 0x00, 0x00, 0x00, // boundary hops, GET, reserved
        0x00, 0x01, 0x00, 0x02, 0x20, 0x00, // MANAGEMENT TLV, length 2, id
    ];
    assert_eq!(request.to_bytes().unwrap(), expected);
    assert_eq!(ManagementMessage::parse(&expected).unwrap(), request);
}

#[test]
fn default_data_set_decodes_struct_default_ds() {
    #[rustfmt::skip]
    let data = [
        0x03, 0x00, 0x00, 0x04, // flags (twoStep, slaveOnly), reserved1, numberPorts
        0xF6,                   // priority1
        0xF8, 0xFE, 0x43, 0x6A, // clockQuality
        0xF8,                   // priority2
        0x00, 0x1B, 0x21, 0xFF, 0xFE, 0x01, 0x02, 0x03, // clockIdentity
        0x00, 0x00,             // domainNumber, reserved2
    ];
    let ds = DefaultDataSet::parse(&data).unwrap();
    assert_eq!(
        ds.flags,
        DefaultDataSetFlags::TWO_STEP | DefaultDataSetFlags::SLAVE_ONLY
    );
    assert_eq!(ds.number_ports, 4);
    assert_eq!(ds.priority1, 246);
    assert_eq!(ds.clock_quality.offset_scaled_log_variance, 0x436A);
    assert_eq!(ds.clock_identity.to_string(), "001b21.fffe.010203");
    let mut out = Vec::new();
    ds.serialize(&mut out).unwrap();
    assert_eq!(out, data);
}

#[test]
fn port_properties_reply_with_odd_interface_is_padded() {
    let props = PortPropertiesNp {
        port_identity: PortIdentity::new(ClockIdentity::from_eui48([2, 0, 0, 0, 0, 1]), 1),
        port_state: PortState::Master,
        timestamping: Timestamping::Hardware,
        interface: PtpText::from("lan0"),
    };
    let tlv = ManagementTlv::with_data(&ManagementData::PortPropertiesNp(props.clone())).unwrap();
    let message = ManagementMessage::request(1, 0, SOURCE, SOURCE, 9, ActionField::Response, tlv);
    let bytes = message.to_bytes().unwrap();
    // 17 data octets padded to 18: TLV length 20, message 48 + 4 + 20
    assert_eq!(bytes.len(), 72);
    assert_eq!(&bytes[2..4], &[0, 72]);
    assert_eq!(&bytes[48..54], &[0x00, 0x01, 0x00, 0x14, 0xC0, 0x04]);
    assert_eq!(
        &bytes[64..],
        &[0x06, 0x01, 0x04, b'l', b'a', b'n', b'0', 0x00]
    );
    let parsed = ManagementMessage::parse(&bytes).unwrap();
    assert_eq!(
        parsed.tlv.data().unwrap(),
        ManagementData::PortPropertiesNp(props)
    );
}

#[test]
fn management_error_status_matches_struct_management_error_status() {
    #[rustfmt::skip]
    let tlv = [
        0x00, 0x02, 0x00, 0x08, // MANAGEMENT_ERROR_STATUS, length 8
        0x00, 0x06, 0xC0, 0x03, // NOT_SUPPORTED, SUBSCRIBE_EVENTS_NP
        0x00, 0x00, 0x00, 0x00, // reserved
    ];
    let mut bytes = ManagementMessage::request(
        1,
        0,
        SOURCE,
        SOURCE,
        3,
        ActionField::Response,
        ManagementTlv::empty(ManagementId::NullPtpManagement),
    )
    .to_bytes()
    .unwrap();
    bytes.truncate(48);
    bytes.extend_from_slice(&tlv);
    let message = ManagementMessage::parse(&bytes).unwrap();
    assert_eq!(
        message.tlv,
        ManagementTlv::Error {
            error: ManagementErrorId::NotSupported,
            id: 0xC003,
            display_data: vec![],
        }
    );
    assert_eq!(
        message.tlv.management_id(),
        Some(ManagementId::SubscribeEventsNp)
    );
    assert_eq!(message.to_bytes().unwrap(), bytes);
}

#[test]
fn port_stats_counters_are_little_endian() {
    let mut data = SOURCE.encode().to_vec();
    for i in 0..32u64 {
        data.extend_from_slice(&(i + 1).to_le_bytes());
    }
    let stats = PortStatsNp::parse(&data).unwrap();
    assert_eq!(stats.rx(MessageType::Sync), 1);
    assert_eq!(stats.rx(MessageType::Management), 14);
    assert_eq!(stats.tx(MessageType::Sync), 17);
    let mut out = Vec::new();
    stats.serialize(&mut out).unwrap();
    assert_eq!(out, data);
}

#[test]
fn single_octet_values_carry_a_reserved_octet() {
    for (data, bytes) in [
        (ManagementData::Priority1(128), vec![0x80, 0x00]),
        (ManagementData::LogSyncInterval(-3), vec![0xFD, 0x00]),
        (ManagementData::SlaveOnly(true), vec![0x01, 0x00]),
        (
            ManagementData::DelayMechanism(DelayMechanism::P2p),
            vec![0x02, 0x00],
        ),
        (
            ManagementData::SynchronizationUncertainNp(Uncertain::DontCare),
            vec![0xFF, 0x00],
        ),
    ] {
        assert_eq!(data.to_bytes().unwrap(), bytes);
        assert_eq!(
            ManagementData::parse(data.management_id(), &bytes).unwrap(),
            data
        );
        // the reserved octet is required
        assert_eq!(
            ManagementData::parse(data.management_id(), &bytes[..1]),
            Err(Error::MessageTruncated)
        );
    }
}

#[allow(clippy::too_many_lines, reason = "one value per data set")]
fn all_data() -> Vec<ManagementData> {
    let cq = ClockQuality {
        clock_class: 6,
        clock_accuracy: 0x21,
        offset_scaled_log_variance: 0x4E5D,
    };
    let ci = ClockIdentity([1, 2, 3, 4, 5, 6, 7, 8]);
    let text = PtpText::from("text");
    vec![
        ManagementData::Null,
        ManagementData::ClockDescription(ClockDescription {
            clock_type: 0x8000,
            physical_layer_protocol: PtpText::from("IEEE 802.3"),
            physical_address: PhysicalAddress(vec![1, 2, 3, 4, 5, 6]),
            protocol_address: PortAddress {
                network_protocol: 3,
                address: vec![1, 2, 3, 4, 5, 6],
            },
            manufacturer_identity: [0, 0x1B, 0x21],
            product_description: PtpText::from(";;"),
            revision_data: PtpText::from(";;"),
            user_description: PtpText::default(),
            profile_identity: [0, 0x80, 0xC2, 0, 1, 0],
        }),
        ManagementData::UserDescription(text.clone()),
        ManagementData::Time(Timestamp {
            seconds_msb: 1,
            seconds_lsb: 2,
            nanoseconds: 3,
        }),
        ManagementData::Priority2(248),
        ManagementData::ClockAccuracy(0xFE),
        ManagementData::DefaultDataSet(DefaultDataSet {
            flags: DefaultDataSetFlags::TWO_STEP,
            number_ports: 5,
            priority1: 1,
            clock_quality: cq,
            priority2: 2,
            clock_identity: ci,
            domain_number: 0,
        }),
        ManagementData::CurrentDataSet(CurrentDataSet {
            steps_removed: 1,
            offset_from_master: -5,
            mean_path_delay: 7,
        }),
        ManagementData::ParentDataSet(ParentDataSet {
            parent_port_identity: SOURCE,
            parent_stats: 0,
            observed_parent_offset_scaled_log_variance: 0xFFFF,
            observed_parent_clock_phase_change_rate: 0x7FFF_FFFF,
            grandmaster_priority1: 246,
            grandmaster_clock_quality: cq,
            grandmaster_priority2: 248,
            grandmaster_identity: ci,
        }),
        ManagementData::TimePropertiesDataSet(TimePropertiesDataSet {
            current_utc_offset: 37,
            flags: TimeFlags::PTP_TIMESCALE | TimeFlags::CURRENT_UTC_OFFSET_VALID,
            time_source: TimeSource::GPS,
        }),
        ManagementData::Domain(0),
        ManagementData::PortDataSet(PortDataSet {
            port_identity: SOURCE,
            port_state: PortState::Passive,
            log_min_delay_req_interval: 0,
            mean_link_delay: 1 << 16,
            log_announce_interval: 0,
            announce_receipt_timeout: 3,
            log_sync_interval: -3,
            delay_mechanism: DelayMechanism::CommonP2p,
            log_min_pdelay_req_interval: 0,
            reserved_version_number: 2,
        }),
        ManagementData::LogAnnounceInterval(1),
        ManagementData::AnnounceReceiptTimeout(3),
        ManagementData::VersionNumber(2),
        ManagementData::EnablePort,
        ManagementData::DisablePort,
        ManagementData::TraceabilityProperties(TimeFlags::TIME_TRACEABLE),
        ManagementData::TimescaleProperties(TimeFlags::PTP_TIMESCALE),
        ManagementData::AlternateTimeOffsetEnable(AlternateTimeOffsetEnable {
            key_field: 0xFF,
            enabled: true,
        }),
        ManagementData::AlternateTimeOffsetName(AlternateTimeOffsetName {
            key_field: 1,
            display_name: text.clone(),
        }),
        ManagementData::AlternateTimeOffsetMaxKey(4),
        ManagementData::AlternateTimeOffsetProperties(AlternateTimeOffsetProperties {
            key_field: 1,
            current_offset: -3600,
            jump_seconds: 3600,
            time_of_next_jump: 0x1234_5678_9ABC,
        }),
        ManagementData::MasterOnly(false),
        ManagementData::LogMinPdelayReqInterval(-2),
        ManagementData::TimeStatusNp(TimeStatusNp {
            master_offset: -1,
            ingress_time: 2,
            cumulative_scaled_rate_offset: 3,
            scaled_last_gm_phase_change: 4,
            gm_time_base_indicator: 5,
            last_gm_phase_change: ScaledNs {
                nanoseconds_msb: -1,
                nanoseconds_lsb: 6,
                fractional_nanoseconds: 7,
            },
            gm_present: 1,
            gm_identity: ci,
        }),
        ManagementData::GrandmasterSettingsNp(GrandmasterSettingsNp {
            clock_quality: cq,
            current_utc_offset: 37,
            time_flags: TimeFlags::LEAP61,
            time_source: TimeSource(0xF5),
        }),
        ManagementData::PortDataSetNp(PortDataSetNp {
            neighbor_prop_delay_thresh: 800,
            as_capable: 1,
        }),
        ManagementData::SubscribeEventsNp(SubscribeEventsNp::new(60, &[Event::TimeSync])),
        ManagementData::PortPropertiesNp(PortPropertiesNp {
            port_identity: SOURCE,
            port_state: PortState::Slave,
            timestamping: Timestamping::P2pOneStep,
            interface: text,
        }),
        ManagementData::PortStatsNp(Box::new(PortStatsNp {
            port_identity: SOURCE,
            rx_msg_type: [3; 16],
            tx_msg_type: [u64::MAX; 16],
        })),
        ManagementData::SynchronizationUncertainNp(Uncertain::True),
        ManagementData::PortServiceStatsNp(PortServiceStatsNp {
            port_identity: SOURCE,
            announce_timeout: 1,
            sync_timeout: 2,
            delay_timeout: 3,
            unicast_service_timeout: 4,
            unicast_request_timeout: 5,
            master_announce_timeout: 6,
            master_sync_timeout: 7,
            qualification_timeout: 8,
            sync_mismatch: 9,
            follow_up_mismatch: 10,
        }),
        ManagementData::UnicastMasterTableNp(UnicastMasterTableNp {
            entries: vec![UnicastMasterEntry {
                port_identity: SOURCE,
                clock_quality: cq,
                selected: true,
                state: UnicastMasterState::HaveSyncDelayResponse,
                priority1: 1,
                priority2: 2,
                address: PortAddress {
                    network_protocol: 1,
                    address: vec![10, 0, 0, 1],
                },
            }],
        }),
        ManagementData::PortHwclockNp(PortHwclockNp {
            port_identity: SOURCE,
            phc_index: 2,
            flags: PortHwclockFlags::VCLOCK,
        }),
        ManagementData::PowerProfileSettingsNp(PowerProfileSettingsNp {
            version: PowerProfileVersion::IeeeC37_238_2017,
            grandmaster_id: 1,
            grandmaster_time_inaccuracy: 2,
            network_time_inaccuracy: 3,
            total_time_inaccuracy: 4,
        }),
        ManagementData::CmldsInfoNp(CmldsInfoNp {
            mean_link_delay: 1,
            scaled_neighbor_rate_ratio: -1,
            as_capable: 1,
        }),
        ManagementData::PortCorrectionsNp(PortCorrectionsNp {
            egress_latency: 1,
            ingress_latency: -2,
            delay_asymmetry: 3,
        }),
        ManagementData::ExternalGrandmasterPropertiesNp(ExternalGrandmasterPropertiesNp {
            gm_identity: ci,
            steps_removed: 2,
        }),
    ]
}

#[test]
fn every_data_set_round_trips_through_a_management_message() {
    for data in all_data() {
        let tlv = ManagementTlv::with_data(&data).unwrap();
        let message =
            ManagementMessage::request(1, 0, SOURCE, SOURCE, 1, ActionField::Response, tlv);
        let bytes = message.to_bytes().unwrap();
        assert_eq!(bytes.len() % 2, 0, "{data:?}");
        // the parsed data field keeps its pad octet, so compare the wire form
        let parsed = ManagementMessage::parse(&bytes).unwrap();
        assert_eq!(parsed.header, message.header);
        assert_eq!(parsed.to_bytes().unwrap(), bytes);
        assert_eq!(parsed.tlv.data().unwrap(), data);
    }
}

#[test]
fn unsupported_management_ids_are_refused() {
    assert_eq!(
        ManagementData::parse(ManagementId::FaultLog, &[0; 16]),
        Err(Error::UnsupportedManagementId)
    );
}

// a tiny deterministic generator: no rand dependency
fn lcg(state: &mut u64) -> u8 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1);
    (*state >> 56) as u8
}

#[test]
fn arbitrary_and_truncated_bytes_never_panic() {
    let mut seeds = Vec::new();
    for data in all_data() {
        let tlv = ManagementTlv::with_data(&data).unwrap();
        let message =
            ManagementMessage::request(1, 0, SOURCE, SOURCE, 1, ActionField::Response, tlv);
        seeds.push(message.to_bytes().unwrap());
    }
    let mut state = 1u64;
    for seed in &seeds {
        for len in 0..seed.len() {
            let _ = ManagementMessage::parse(&seed[..len]);
            let _ = Notification::parse(&seed[..len]);
        }
        for _ in 0..64 {
            let mut bytes = seed.clone();
            let i = usize::from(lcg(&mut state)) % bytes.len();
            bytes[i] = lcg(&mut state);
            if let Ok(message) = ManagementMessage::parse(&bytes) {
                let _ = message.tlv.data();
            }
        }
    }
    let ids: Vec<ManagementId> = (0..=u16::MAX)
        .filter_map(|id| ManagementId::try_from(id).ok())
        .collect();
    for _ in 0..2000 {
        let len = usize::from(lcg(&mut state));
        let bytes: Vec<u8> = (0..len).map(|_| lcg(&mut state)).collect();
        let _ = ManagementMessage::parse(&bytes);
        for &id in &ids {
            let _ = ManagementData::parse(id, &bytes);
        }
    }
}
