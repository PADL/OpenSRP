// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Management data sets: IEEE 1588-2019 15.5.3 and the linuxptp NP extensions.

use crate::Error;
use crate::codec::{Reader, Wire, Writer, public_wire};
use crate::types::{
    ClockIdentity, ClockQuality, DelayMechanism as DelayMechanismKind, ManagementId, MessageType,
    PhysicalAddress, PortAddress, PortIdentity, PortState, PtpText, ScaledNs, TimeFlags,
    TimeInterval, TimeSource, Timestamp, flag_set, wire_enum,
};

flag_set! {
    DefaultDataSetFlags: u8 { TWO_STEP = 0, SLAVE_ONLY = 1 }
}

flag_set! {
    PortHwclockFlags: u8 { VCLOCK = 0 }
}

wire_enum! {
    pub enum Timestamping: u8 {
        Software = 0,
        Hardware = 1,
        LegacyHw = 2,
        OneStep = 3,
        P2pOneStep = 4,
    }
}

wire_enum! {
    pub enum Uncertain: u8 { False = 0, True = 1, DontCare = 0xFF }
}

wire_enum! {
    /// Unicast client FSM state of a unicast master table entry.
    pub enum UnicastMasterState: u8 {
        Wait = 0,
        HaveAnnounce = 1,
        NeedSyncDelayResponse = 2,
        HaveSyncDelayResponse = 3,
    }
}

wire_enum! {
    pub enum PowerProfileVersion: u16 {
        None = 0,
        IeeeC37_238_2011 = 1,
        IeeeC37_238_2017 = 2,
    }
}

fn read_bool(r: &mut Reader) -> Result<bool, Error> {
    Ok(r.u8()? & 1 != 0)
}

/// A single-octet value followed by a reserved octet.
fn octet(r: &mut Reader) -> Result<u8, Error> {
    let v = r.u8()?;
    r.skip(1)?;
    Ok(v)
}

fn put_octet(w: &mut Vec<u8>, v: u8) {
    w.put_u8(v);
    w.put_u8(0);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockDescription {
    pub clock_type: u16,
    pub physical_layer_protocol: PtpText,
    pub physical_address: PhysicalAddress,
    pub protocol_address: PortAddress,
    pub manufacturer_identity: [u8; 3],
    pub product_description: PtpText,
    pub revision_data: PtpText,
    pub user_description: PtpText,
    pub profile_identity: [u8; 6],
}

impl Wire for ClockDescription {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        let clock_type = r.u16()?;
        let physical_layer_protocol = PtpText::read(r)?;
        let physical_address = PhysicalAddress::read(r)?;
        let protocol_address = PortAddress::read(r)?;
        let manufacturer_identity = r.array()?;
        r.skip(1)?; // reserved
        Ok(Self {
            clock_type,
            physical_layer_protocol,
            physical_address,
            protocol_address,
            manufacturer_identity,
            product_description: PtpText::read(r)?,
            revision_data: PtpText::read(r)?,
            user_description: PtpText::read(r)?,
            profile_identity: r.array()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u16(self.clock_type);
        self.physical_layer_protocol.write(w)?;
        self.physical_address.write(w)?;
        self.protocol_address.write(w)?;
        w.put_bytes(&self.manufacturer_identity);
        w.put_u8(0);
        self.product_description.write(w)?;
        self.revision_data.write(w)?;
        self.user_description.write(w)?;
        w.put_bytes(&self.profile_identity);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultDataSet {
    pub flags: DefaultDataSetFlags,
    pub number_ports: u16,
    pub priority1: u8,
    pub clock_quality: ClockQuality,
    pub priority2: u8,
    pub clock_identity: ClockIdentity,
    pub domain_number: u8,
}

impl Wire for DefaultDataSet {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        let flags = DefaultDataSetFlags(r.u8()?);
        r.skip(1)?; // reserved1
        let v = Self {
            flags,
            number_ports: r.u16()?,
            priority1: r.u8()?,
            clock_quality: ClockQuality::read(r)?,
            priority2: r.u8()?,
            clock_identity: ClockIdentity::read(r)?,
            domain_number: r.u8()?,
        };
        r.skip(1)?; // reserved2
        Ok(v)
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u8(self.flags.0);
        w.put_u8(0);
        w.put_u16(self.number_ports);
        w.put_u8(self.priority1);
        self.clock_quality.write(w);
        w.put_u8(self.priority2);
        self.clock_identity.write(w);
        w.put_u8(self.domain_number);
        w.put_u8(0);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurrentDataSet {
    pub steps_removed: u16,
    pub offset_from_master: TimeInterval,
    pub mean_path_delay: TimeInterval,
}

impl Wire for CurrentDataSet {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            steps_removed: r.u16()?,
            offset_from_master: r.i64()?,
            mean_path_delay: r.i64()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u16(self.steps_removed);
        w.put_i64(self.offset_from_master);
        w.put_i64(self.mean_path_delay);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParentDataSet {
    pub parent_port_identity: PortIdentity,
    pub parent_stats: u8,
    pub observed_parent_offset_scaled_log_variance: u16,
    pub observed_parent_clock_phase_change_rate: i32,
    pub grandmaster_priority1: u8,
    pub grandmaster_clock_quality: ClockQuality,
    pub grandmaster_priority2: u8,
    pub grandmaster_identity: ClockIdentity,
}

impl Wire for ParentDataSet {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        let parent_port_identity = PortIdentity::read(r)?;
        let parent_stats = r.u8()?;
        r.skip(1)?; // reserved
        Ok(Self {
            parent_port_identity,
            parent_stats,
            observed_parent_offset_scaled_log_variance: r.u16()?,
            observed_parent_clock_phase_change_rate: r.i32()?,
            grandmaster_priority1: r.u8()?,
            grandmaster_clock_quality: ClockQuality::read(r)?,
            grandmaster_priority2: r.u8()?,
            grandmaster_identity: ClockIdentity::read(r)?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.parent_port_identity.write(w);
        w.put_u8(self.parent_stats);
        w.put_u8(0);
        w.put_u16(self.observed_parent_offset_scaled_log_variance);
        w.put_i32(self.observed_parent_clock_phase_change_rate);
        w.put_u8(self.grandmaster_priority1);
        self.grandmaster_clock_quality.write(w);
        w.put_u8(self.grandmaster_priority2);
        self.grandmaster_identity.write(w);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimePropertiesDataSet {
    pub current_utc_offset: i16,
    pub flags: TimeFlags,
    pub time_source: TimeSource,
}

impl Wire for TimePropertiesDataSet {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            current_utc_offset: r.i16()?,
            flags: TimeFlags(r.u8()?),
            time_source: TimeSource(r.u8()?),
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_i16(self.current_utc_offset);
        w.put_u8(self.flags.0);
        w.put_u8(self.time_source.0);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortDataSet {
    pub port_identity: PortIdentity,
    pub port_state: PortState,
    pub log_min_delay_req_interval: i8,
    pub mean_link_delay: TimeInterval,
    pub log_announce_interval: i8,
    pub announce_receipt_timeout: u8,
    pub log_sync_interval: i8,
    pub delay_mechanism: DelayMechanismKind,
    pub log_min_pdelay_req_interval: i8,
    /// reserved (high nibble) and versionNumber (low nibble)
    pub reserved_version_number: u8,
}

impl PortDataSet {
    pub fn version_number(&self) -> u8 {
        self.reserved_version_number & 0x0F
    }
}

impl Wire for PortDataSet {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            port_identity: PortIdentity::read(r)?,
            port_state: r.enum_u8()?,
            log_min_delay_req_interval: r.i8()?,
            mean_link_delay: r.i64()?,
            log_announce_interval: r.i8()?,
            announce_receipt_timeout: r.u8()?,
            log_sync_interval: r.i8()?,
            delay_mechanism: r.enum_u8()?,
            log_min_pdelay_req_interval: r.i8()?,
            reserved_version_number: r.u8()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.port_identity.write(w);
        w.put_u8(self.port_state.into());
        w.put_i8(self.log_min_delay_req_interval);
        w.put_i64(self.mean_link_delay);
        w.put_i8(self.log_announce_interval);
        w.put_u8(self.announce_receipt_timeout);
        w.put_i8(self.log_sync_interval);
        w.put_u8(self.delay_mechanism.into());
        w.put_i8(self.log_min_pdelay_req_interval);
        w.put_u8(self.reserved_version_number);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlternateTimeOffsetEnable {
    /// 0xFF enables or disables all alternate time offsets
    pub key_field: u8,
    pub enabled: bool,
}

impl Wire for AlternateTimeOffsetEnable {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            key_field: r.u8()?,
            enabled: read_bool(r)?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u8(self.key_field);
        w.put_u8(u8::from(self.enabled));
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlternateTimeOffsetName {
    pub key_field: u8,
    pub display_name: PtpText,
}

impl Wire for AlternateTimeOffsetName {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            key_field: r.u8()?,
            display_name: PtpText::read(r)?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u8(self.key_field);
        self.display_name.write(w)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlternateTimeOffsetProperties {
    pub key_field: u8,
    pub current_offset: i32,
    pub jump_seconds: i32,
    /// 48 bits on the wire
    pub time_of_next_jump: u64,
}

impl Wire for AlternateTimeOffsetProperties {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        let key_field = r.u8()?;
        let current_offset = r.i32()?;
        let jump_seconds = r.i32()?;
        let msb = r.u16()?;
        let lsb = r.u32()?;
        r.skip(1)?; // pad
        Ok(Self {
            key_field,
            current_offset,
            jump_seconds,
            time_of_next_jump: (u64::from(msb) << 32) | u64::from(lsb),
        })
    }

    #[allow(clippy::cast_possible_truncation, reason = "48-bit wire field split")]
    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u8(self.key_field);
        w.put_i32(self.current_offset);
        w.put_i32(self.jump_seconds);
        w.put_u16((self.time_of_next_jump >> 32) as u16);
        w.put_u32(self.time_of_next_jump as u32);
        w.put_u8(0);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeStatusNp {
    pub master_offset: i64,
    pub ingress_time: i64,
    pub cumulative_scaled_rate_offset: i32,
    pub scaled_last_gm_phase_change: i32,
    pub gm_time_base_indicator: u16,
    pub last_gm_phase_change: ScaledNs,
    pub gm_present: i32,
    pub gm_identity: ClockIdentity,
}

impl Wire for TimeStatusNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            master_offset: r.i64()?,
            ingress_time: r.i64()?,
            cumulative_scaled_rate_offset: r.i32()?,
            scaled_last_gm_phase_change: r.i32()?,
            gm_time_base_indicator: r.u16()?,
            last_gm_phase_change: ScaledNs::read(r)?,
            gm_present: r.i32()?,
            gm_identity: ClockIdentity::read(r)?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_i64(self.master_offset);
        w.put_i64(self.ingress_time);
        w.put_i32(self.cumulative_scaled_rate_offset);
        w.put_i32(self.scaled_last_gm_phase_change);
        w.put_u16(self.gm_time_base_indicator);
        self.last_gm_phase_change.write(w);
        w.put_i32(self.gm_present);
        self.gm_identity.write(w);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrandmasterSettingsNp {
    pub clock_quality: ClockQuality,
    pub current_utc_offset: i16,
    pub time_flags: TimeFlags,
    pub time_source: TimeSource,
}

impl Wire for GrandmasterSettingsNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            clock_quality: ClockQuality::read(r)?,
            current_utc_offset: r.i16()?,
            time_flags: TimeFlags(r.u8()?),
            time_source: TimeSource(r.u8()?),
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.clock_quality.write(w);
        w.put_i16(self.current_utc_offset);
        w.put_u8(self.time_flags.0);
        w.put_u8(self.time_source.0);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortDataSetNp {
    pub neighbor_prop_delay_thresh: u32,
    pub as_capable: i32,
}

impl Wire for PortDataSetNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            neighbor_prop_delay_thresh: r.u32()?,
            as_capable: r.i32()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u32(self.neighbor_prop_delay_thresh);
        w.put_i32(self.as_capable);
        Ok(())
    }
}

/// linuxptp `enum notification`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Event {
    PortState = 0,
    TimeSync = 1,
    ParentDataSet = 2,
    Cmlds = 3,
}

impl Event {
    pub const ALL: [Event; 4] = [
        Event::PortState,
        Event::TimeSync,
        Event::ParentDataSet,
        Event::Cmlds,
    ];

    fn bit(self) -> (usize, u8) {
        let n = self as usize;
        (n / 8, 1 << (n % 8))
    }
}

pub const EVENT_BITMASK_COUNT: usize = 64;

/// `SUBSCRIBE_EVENTS_NP`: a duration in seconds, then a 64-byte event bitmask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscribeEventsNp {
    pub duration: u16,
    pub bitmask: [u8; EVENT_BITMASK_COUNT],
}

impl SubscribeEventsNp {
    /// A zero bitmask removes the subscription; `u16::MAX` never expires.
    pub fn new(duration: u16, events: &[Event]) -> Self {
        let mut bitmask = [0u8; EVENT_BITMASK_COUNT];
        for event in events {
            let (byte, bit) = event.bit();
            if let Some(b) = bitmask.get_mut(byte) {
                *b |= bit;
            }
        }
        Self { duration, bitmask }
    }

    pub fn is_subscribed(&self, event: Event) -> bool {
        let (byte, bit) = event.bit();
        self.bitmask.get(byte).is_some_and(|b| b & bit != 0)
    }

    pub fn events(&self) -> Vec<Event> {
        Event::ALL
            .into_iter()
            .filter(|&e| self.is_subscribed(e))
            .collect()
    }

    /// Whether this GET reply shows ptp4l holding exactly `subscription`.
    pub fn holds(&self, subscription: &SubscribeEventsNp) -> bool {
        self.duration > 0 && self.bitmask == subscription.bitmask
    }
}

impl Wire for SubscribeEventsNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            duration: r.u16()?,
            bitmask: r.array()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u16(self.duration);
        w.put_bytes(&self.bitmask);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortPropertiesNp {
    pub port_identity: PortIdentity,
    pub port_state: PortState,
    pub timestamping: Timestamping,
    pub interface: PtpText,
}

impl Wire for PortPropertiesNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            port_identity: PortIdentity::read(r)?,
            port_state: r.enum_u8()?,
            timestamping: r.enum_u8()?,
            interface: PtpText::read(r)?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.port_identity.write(w);
        w.put_u8(self.port_state.into());
        w.put_u8(self.timestamping.into());
        self.interface.write(w)
    }
}

/// Four bits are dedicated to the messageType field.
pub const MAX_MESSAGE_TYPES: usize = 16;

/// Counters are little-endian on the wire, as linuxptp sends them on every host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortStatsNp {
    pub port_identity: PortIdentity,
    pub rx_msg_type: [u64; MAX_MESSAGE_TYPES],
    pub tx_msg_type: [u64; MAX_MESSAGE_TYPES],
}

impl PortStatsNp {
    pub fn rx(&self, message_type: MessageType) -> u64 {
        let i = usize::from(u8::from(message_type));
        self.rx_msg_type.get(i).copied().unwrap_or(0)
    }

    pub fn tx(&self, message_type: MessageType) -> u64 {
        let i = usize::from(u8::from(message_type));
        self.tx_msg_type.get(i).copied().unwrap_or(0)
    }
}

impl Wire for PortStatsNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        let port_identity = PortIdentity::read(r)?;
        let mut rx_msg_type = [0u64; MAX_MESSAGE_TYPES];
        let mut tx_msg_type = [0u64; MAX_MESSAGE_TYPES];
        for v in rx_msg_type.iter_mut().chain(tx_msg_type.iter_mut()) {
            *v = r.u64_le()?;
        }
        Ok(Self {
            port_identity,
            rx_msg_type,
            tx_msg_type,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.port_identity.write(w);
        for &c in self.rx_msg_type.iter().chain(&self.tx_msg_type) {
            w.put_u64_le(c);
        }
        Ok(())
    }
}

/// Counters are little-endian on the wire, as linuxptp sends them on every host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortServiceStatsNp {
    pub port_identity: PortIdentity,
    pub announce_timeout: u64,
    pub sync_timeout: u64,
    pub delay_timeout: u64,
    pub unicast_service_timeout: u64,
    pub unicast_request_timeout: u64,
    pub master_announce_timeout: u64,
    pub master_sync_timeout: u64,
    pub qualification_timeout: u64,
    pub sync_mismatch: u64,
    pub follow_up_mismatch: u64,
}

impl Wire for PortServiceStatsNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            port_identity: PortIdentity::read(r)?,
            announce_timeout: r.u64_le()?,
            sync_timeout: r.u64_le()?,
            delay_timeout: r.u64_le()?,
            unicast_service_timeout: r.u64_le()?,
            unicast_request_timeout: r.u64_le()?,
            master_announce_timeout: r.u64_le()?,
            master_sync_timeout: r.u64_le()?,
            qualification_timeout: r.u64_le()?,
            sync_mismatch: r.u64_le()?,
            follow_up_mismatch: r.u64_le()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.port_identity.write(w);
        for c in [
            self.announce_timeout,
            self.sync_timeout,
            self.delay_timeout,
            self.unicast_service_timeout,
            self.unicast_request_timeout,
            self.master_announce_timeout,
            self.master_sync_timeout,
            self.qualification_timeout,
            self.sync_mismatch,
            self.follow_up_mismatch,
        ] {
            w.put_u64_le(c);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnicastMasterEntry {
    pub port_identity: PortIdentity,
    pub clock_quality: ClockQuality,
    pub selected: bool,
    pub state: UnicastMasterState,
    pub priority1: u8,
    pub priority2: u8,
    pub address: PortAddress,
}

impl Wire for UnicastMasterEntry {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            port_identity: PortIdentity::read(r)?,
            clock_quality: ClockQuality::read(r)?,
            selected: read_bool(r)?,
            state: r.enum_u8()?,
            priority1: r.u8()?,
            priority2: r.u8()?,
            address: PortAddress::read(r)?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.port_identity.write(w);
        self.clock_quality.write(w);
        w.put_u8(u8::from(self.selected));
        w.put_u8(self.state.into());
        w.put_u8(self.priority1);
        w.put_u8(self.priority2);
        self.address.write(w)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UnicastMasterTableNp {
    pub entries: Vec<UnicastMasterEntry>,
}

impl Wire for UnicastMasterTableNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        let count = r.u16()?;
        // no preallocation from a wire count: truncation ends the loop
        let entries = (0..count)
            .map(|_| UnicastMasterEntry::read(r))
            .collect::<Result<_, _>>()?;
        Ok(Self { entries })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        let count = u16::try_from(self.entries.len()).map_err(|_| Error::ValueTooLarge)?;
        w.put_u16(count);
        self.entries.iter().try_for_each(|e| e.write(w))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortHwclockNp {
    pub port_identity: PortIdentity,
    pub phc_index: i32,
    pub flags: PortHwclockFlags,
}

impl Wire for PortHwclockNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        let v = Self {
            port_identity: PortIdentity::read(r)?,
            phc_index: r.i32()?,
            flags: PortHwclockFlags(r.u8()?),
        };
        r.skip(1)?; // reserved
        Ok(v)
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.port_identity.write(w);
        w.put_i32(self.phc_index);
        w.put_u8(self.flags.0);
        w.put_u8(0);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerProfileSettingsNp {
    pub version: PowerProfileVersion,
    pub grandmaster_id: u16,
    pub grandmaster_time_inaccuracy: u32,
    pub network_time_inaccuracy: u32,
    pub total_time_inaccuracy: u32,
}

impl Wire for PowerProfileSettingsNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            version: r.enum_u16()?,
            grandmaster_id: r.u16()?,
            grandmaster_time_inaccuracy: r.u32()?,
            network_time_inaccuracy: r.u32()?,
            total_time_inaccuracy: r.u32()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_u16(self.version.into());
        w.put_u16(self.grandmaster_id);
        w.put_u32(self.grandmaster_time_inaccuracy);
        w.put_u32(self.network_time_inaccuracy);
        w.put_u32(self.total_time_inaccuracy);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmldsInfoNp {
    pub mean_link_delay: TimeInterval,
    pub scaled_neighbor_rate_ratio: i32,
    pub as_capable: u32,
}

impl Wire for CmldsInfoNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            mean_link_delay: r.i64()?,
            scaled_neighbor_rate_ratio: r.i32()?,
            as_capable: r.u32()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_i64(self.mean_link_delay);
        w.put_i32(self.scaled_neighbor_rate_ratio);
        w.put_u32(self.as_capable);
        Ok(())
    }
}

/// Network order; ptp4l builds to date exchange these in host order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortCorrectionsNp {
    pub egress_latency: i64,
    pub ingress_latency: i64,
    pub delay_asymmetry: i64,
}

impl Wire for PortCorrectionsNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            egress_latency: r.i64()?,
            ingress_latency: r.i64()?,
            delay_asymmetry: r.i64()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        w.put_i64(self.egress_latency);
        w.put_i64(self.ingress_latency);
        w.put_i64(self.delay_asymmetry);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalGrandmasterPropertiesNp {
    pub gm_identity: ClockIdentity,
    pub steps_removed: u16,
}

impl Wire for ExternalGrandmasterPropertiesNp {
    fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            gm_identity: ClockIdentity::read(r)?,
            steps_removed: r.u16()?,
        })
    }

    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.gm_identity.write(w);
        w.put_u16(self.steps_removed);
        Ok(())
    }
}

public_wire!(
    ClockDescription,
    DefaultDataSet,
    CurrentDataSet,
    ParentDataSet,
    TimePropertiesDataSet,
    PortDataSet,
    AlternateTimeOffsetEnable,
    AlternateTimeOffsetName,
    AlternateTimeOffsetProperties,
    TimeStatusNp,
    GrandmasterSettingsNp,
    PortDataSetNp,
    SubscribeEventsNp,
    PortPropertiesNp,
    PortStatsNp,
    PortServiceStatsNp,
    UnicastMasterEntry,
    UnicastMasterTableNp,
    PortHwclockNp,
    PowerProfileSettingsNp,
    CmldsInfoNp,
    PortCorrectionsNp,
    ExternalGrandmasterPropertiesNp,
);

/// The data field of a MANAGEMENT TLV; single-octet values carry a reserved
/// pad octet on the wire, sent as zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementData {
    Null,
    ClockDescription(ClockDescription),
    UserDescription(PtpText),
    Time(Timestamp),
    Priority1(u8),
    Priority2(u8),
    ClockAccuracy(u8),
    DefaultDataSet(DefaultDataSet),
    CurrentDataSet(CurrentDataSet),
    ParentDataSet(ParentDataSet),
    TimePropertiesDataSet(TimePropertiesDataSet),
    Domain(u8),
    SlaveOnly(bool),
    PortDataSet(PortDataSet),
    LogAnnounceInterval(i8),
    AnnounceReceiptTimeout(u8),
    LogSyncInterval(i8),
    VersionNumber(u8),
    EnablePort,
    DisablePort,
    TraceabilityProperties(TimeFlags),
    TimescaleProperties(TimeFlags),
    AlternateTimeOffsetEnable(AlternateTimeOffsetEnable),
    AlternateTimeOffsetName(AlternateTimeOffsetName),
    AlternateTimeOffsetMaxKey(u8),
    AlternateTimeOffsetProperties(AlternateTimeOffsetProperties),
    MasterOnly(bool),
    DelayMechanism(DelayMechanismKind),
    LogMinPdelayReqInterval(i8),
    TimeStatusNp(TimeStatusNp),
    GrandmasterSettingsNp(GrandmasterSettingsNp),
    PortDataSetNp(PortDataSetNp),
    SubscribeEventsNp(SubscribeEventsNp),
    PortPropertiesNp(PortPropertiesNp),
    PortStatsNp(Box<PortStatsNp>),
    SynchronizationUncertainNp(Uncertain),
    PortServiceStatsNp(PortServiceStatsNp),
    UnicastMasterTableNp(UnicastMasterTableNp),
    PortHwclockNp(PortHwclockNp),
    PowerProfileSettingsNp(PowerProfileSettingsNp),
    CmldsInfoNp(CmldsInfoNp),
    PortCorrectionsNp(PortCorrectionsNp),
    ExternalGrandmasterPropertiesNp(ExternalGrandmasterPropertiesNp),
}

impl ManagementData {
    pub fn management_id(&self) -> ManagementId {
        use ManagementData as D;
        use ManagementId as I;
        match self {
            D::Null => I::NullPtpManagement,
            D::ClockDescription(_) => I::ClockDescription,
            D::UserDescription(_) => I::UserDescription,
            D::Time(_) => I::Time,
            D::Priority1(_) => I::Priority1,
            D::Priority2(_) => I::Priority2,
            D::ClockAccuracy(_) => I::ClockAccuracy,
            D::DefaultDataSet(_) => I::DefaultDataSet,
            D::CurrentDataSet(_) => I::CurrentDataSet,
            D::ParentDataSet(_) => I::ParentDataSet,
            D::TimePropertiesDataSet(_) => I::TimePropertiesDataSet,
            D::Domain(_) => I::Domain,
            D::SlaveOnly(_) => I::SlaveOnly,
            D::PortDataSet(_) => I::PortDataSet,
            D::LogAnnounceInterval(_) => I::LogAnnounceInterval,
            D::AnnounceReceiptTimeout(_) => I::AnnounceReceiptTimeout,
            D::LogSyncInterval(_) => I::LogSyncInterval,
            D::VersionNumber(_) => I::VersionNumber,
            D::EnablePort => I::EnablePort,
            D::DisablePort => I::DisablePort,
            D::TraceabilityProperties(_) => I::TraceabilityProperties,
            D::TimescaleProperties(_) => I::TimescaleProperties,
            D::AlternateTimeOffsetEnable(_) => I::AlternateTimeOffsetEnable,
            D::AlternateTimeOffsetName(_) => I::AlternateTimeOffsetName,
            D::AlternateTimeOffsetMaxKey(_) => I::AlternateTimeOffsetMaxKey,
            D::AlternateTimeOffsetProperties(_) => I::AlternateTimeOffsetProperties,
            D::MasterOnly(_) => I::MasterOnly,
            D::DelayMechanism(_) => I::DelayMechanism,
            D::LogMinPdelayReqInterval(_) => I::LogMinPdelayReqInterval,
            D::TimeStatusNp(_) => I::TimeStatusNp,
            D::GrandmasterSettingsNp(_) => I::GrandmasterSettingsNp,
            D::PortDataSetNp(_) => I::PortDataSetNp,
            D::SubscribeEventsNp(_) => I::SubscribeEventsNp,
            D::PortPropertiesNp(_) => I::PortPropertiesNp,
            D::PortStatsNp(_) => I::PortStatsNp,
            D::SynchronizationUncertainNp(_) => I::SynchronizationUncertainNp,
            D::PortServiceStatsNp(_) => I::PortServiceStatsNp,
            D::UnicastMasterTableNp(_) => I::UnicastMasterTableNp,
            D::PortHwclockNp(_) => I::PortHwclockNp,
            D::PowerProfileSettingsNp(_) => I::PowerProfileSettingsNp,
            D::CmldsInfoNp(_) => I::CmldsInfoNp,
            D::PortCorrectionsNp(_) => I::PortCorrectionsNp,
            D::ExternalGrandmasterPropertiesNp(_) => I::ExternalGrandmasterPropertiesNp,
        }
    }

    /// Parses a data field for `id`; trailing bytes (TLV padding) are ignored.
    pub fn parse(id: ManagementId, bytes: &[u8]) -> Result<Self, Error> {
        use ManagementData as D;
        use ManagementId as I;
        let r = &mut Reader::new(bytes);
        Ok(match id {
            I::NullPtpManagement => D::Null,
            I::ClockDescription => D::ClockDescription(Wire::read(r)?),
            I::UserDescription => D::UserDescription(PtpText::read(r)?),
            I::Time => D::Time(Timestamp::read(r)?),
            I::Priority1 => D::Priority1(octet(r)?),
            I::Priority2 => D::Priority2(octet(r)?),
            I::ClockAccuracy => D::ClockAccuracy(octet(r)?),
            I::DefaultDataSet => D::DefaultDataSet(Wire::read(r)?),
            I::CurrentDataSet => D::CurrentDataSet(Wire::read(r)?),
            I::ParentDataSet => D::ParentDataSet(Wire::read(r)?),
            I::TimePropertiesDataSet => D::TimePropertiesDataSet(Wire::read(r)?),
            I::Domain => D::Domain(octet(r)?),
            I::SlaveOnly => D::SlaveOnly(octet(r)? & 1 != 0),
            I::PortDataSet => D::PortDataSet(Wire::read(r)?),
            I::LogAnnounceInterval => D::LogAnnounceInterval(octet(r)?.cast_signed()),
            I::AnnounceReceiptTimeout => D::AnnounceReceiptTimeout(octet(r)?),
            I::LogSyncInterval => D::LogSyncInterval(octet(r)?.cast_signed()),
            I::VersionNumber => D::VersionNumber(octet(r)?),
            I::EnablePort => D::EnablePort,
            I::DisablePort => D::DisablePort,
            I::TraceabilityProperties => D::TraceabilityProperties(TimeFlags(octet(r)?)),
            I::TimescaleProperties => D::TimescaleProperties(TimeFlags(octet(r)?)),
            I::AlternateTimeOffsetEnable => D::AlternateTimeOffsetEnable(Wire::read(r)?),
            I::AlternateTimeOffsetName => D::AlternateTimeOffsetName(Wire::read(r)?),
            I::AlternateTimeOffsetMaxKey => D::AlternateTimeOffsetMaxKey(octet(r)?),
            I::AlternateTimeOffsetProperties => D::AlternateTimeOffsetProperties(Wire::read(r)?),
            I::MasterOnly => D::MasterOnly(octet(r)? & 1 != 0),
            I::DelayMechanism => D::DelayMechanism(DelayMechanismKind::try_from(octet(r)?)?),
            I::LogMinPdelayReqInterval => D::LogMinPdelayReqInterval(octet(r)?.cast_signed()),
            I::TimeStatusNp => D::TimeStatusNp(Wire::read(r)?),
            I::GrandmasterSettingsNp => D::GrandmasterSettingsNp(Wire::read(r)?),
            I::PortDataSetNp => D::PortDataSetNp(Wire::read(r)?),
            I::SubscribeEventsNp => D::SubscribeEventsNp(Wire::read(r)?),
            I::PortPropertiesNp => D::PortPropertiesNp(Wire::read(r)?),
            I::PortStatsNp => D::PortStatsNp(Box::new(Wire::read(r)?)),
            I::SynchronizationUncertainNp => {
                D::SynchronizationUncertainNp(Uncertain::try_from(octet(r)?)?)
            }
            I::PortServiceStatsNp => D::PortServiceStatsNp(Wire::read(r)?),
            I::UnicastMasterTableNp => D::UnicastMasterTableNp(Wire::read(r)?),
            I::PortHwclockNp => D::PortHwclockNp(Wire::read(r)?),
            I::PowerProfileSettingsNp => D::PowerProfileSettingsNp(Wire::read(r)?),
            I::CmldsInfoNp => D::CmldsInfoNp(Wire::read(r)?),
            I::PortCorrectionsNp => D::PortCorrectionsNp(Wire::read(r)?),
            I::ExternalGrandmasterPropertiesNp => {
                D::ExternalGrandmasterPropertiesNp(Wire::read(r)?)
            }
            I::SaveInNonVolatileStorage
            | I::ResetNonVolatileStorage
            | I::Initialize
            | I::FaultLog
            | I::FaultLogReset
            | I::UtcProperties
            | I::UnicastNegotiationEnable
            | I::PathTraceList
            | I::PathTraceEnable
            | I::GrandmasterClusterTable
            | I::UnicastMasterTable
            | I::UnicastMasterMaxTableSize
            | I::AcceptableMasterTable
            | I::AcceptableMasterTableEnabled
            | I::AcceptableMasterMaxTableSize
            | I::AlternateMaster
            | I::ExternalPortConfigurationEnabled
            | I::HoldoverUpgradeEnable
            | I::ExtPortConfigPortDataSet
            | I::TransparentClockDefaultDataSet
            | I::TransparentClockPortDataSet
            | I::PrimaryDomain => return Err(Error::UnsupportedManagementId),
        })
    }

    /// Appends the data field, without TLV padding.
    pub fn serialize(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        use ManagementData as D;
        match self {
            D::Null | D::EnablePort | D::DisablePort => {}
            D::Priority1(v)
            | D::Priority2(v)
            | D::ClockAccuracy(v)
            | D::Domain(v)
            | D::AnnounceReceiptTimeout(v)
            | D::VersionNumber(v)
            | D::AlternateTimeOffsetMaxKey(v) => put_octet(w, *v),
            D::LogAnnounceInterval(v) | D::LogSyncInterval(v) | D::LogMinPdelayReqInterval(v) => {
                put_octet(w, v.cast_unsigned());
            }
            D::SlaveOnly(v) | D::MasterOnly(v) => put_octet(w, u8::from(*v)),
            D::TraceabilityProperties(v) | D::TimescaleProperties(v) => put_octet(w, v.0),
            D::DelayMechanism(v) => put_octet(w, (*v).into()),
            D::SynchronizationUncertainNp(v) => put_octet(w, (*v).into()),
            D::UserDescription(v) => v.write(w)?,
            D::Time(v) => v.write(w),
            D::ClockDescription(v) => v.write(w)?,
            D::DefaultDataSet(v) => v.write(w)?,
            D::CurrentDataSet(v) => v.write(w)?,
            D::ParentDataSet(v) => v.write(w)?,
            D::TimePropertiesDataSet(v) => v.write(w)?,
            D::PortDataSet(v) => v.write(w)?,
            D::AlternateTimeOffsetEnable(v) => v.write(w)?,
            D::AlternateTimeOffsetName(v) => v.write(w)?,
            D::AlternateTimeOffsetProperties(v) => v.write(w)?,
            D::TimeStatusNp(v) => v.write(w)?,
            D::GrandmasterSettingsNp(v) => v.write(w)?,
            D::PortDataSetNp(v) => v.write(w)?,
            D::SubscribeEventsNp(v) => v.write(w)?,
            D::PortPropertiesNp(v) => v.write(w)?,
            D::PortStatsNp(v) => v.write(w)?,
            D::PortServiceStatsNp(v) => v.write(w)?,
            D::UnicastMasterTableNp(v) => v.write(w)?,
            D::PortHwclockNp(v) => v.write(w)?,
            D::PowerProfileSettingsNp(v) => v.write(w)?,
            D::CmldsInfoNp(v) => v.write(w)?,
            D::PortCorrectionsNp(v) => v.write(w)?,
            D::ExternalGrandmasterPropertiesNp(v) => v.write(w)?,
        }
        Ok(())
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let mut w = Vec::new();
        self.serialize(&mut w)?;
        Ok(w)
    }
}
