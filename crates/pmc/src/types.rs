// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// IEEE 1588 primitive types and enumerations used by management messages.

use core::fmt;

use crate::Error;
use crate::codec::{Reader, Writer};

macro_rules! wire_enum {
    (
        $(#[$m:meta])*
        $vis:vis enum $name:ident : $repr:ty {
            $($(#[$vm:meta])* $var:ident = $val:literal),+ $(,)?
        }
    ) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr($repr)]
        $vis enum $name { $($(#[$vm])* $var = $val),+ }

        impl TryFrom<$repr> for $name {
            type Error = crate::Error;

            fn try_from(raw: $repr) -> Result<Self, crate::Error> {
                match raw {
                    $($val => Ok(Self::$var),)+
                    _ => Err(crate::Error::UnknownEnumerationValue),
                }
            }
        }

        impl From<$name> for $repr {
            fn from(value: $name) -> $repr {
                value as $repr
            }
        }
    };
}
pub(crate) use wire_enum;

wire_enum! {
    pub enum PtpVersion: u8 { V1 = 1, V2 = 2 }
}

wire_enum! {
    pub enum MessageType: u8 {
        Sync = 0,
        DelayReq = 1,
        PdelayReq = 2,
        PdelayResp = 3,
        FollowUp = 8,
        DelayResp = 9,
        PdelayRespFollowUp = 10,
        Announce = 11,
        Signalling = 12,
        Management = 13,
    }
}

wire_enum! {
    pub enum ControlField: u8 {
        Sync = 0,
        DelayReq = 1,
        FollowUp = 2,
        DelayResp = 3,
        Management = 4,
        Other = 5,
    }
}

impl ControlField {
    pub fn for_message_type(message_type: MessageType) -> Self {
        match message_type {
            MessageType::Sync => Self::Sync,
            MessageType::DelayReq => Self::DelayReq,
            MessageType::FollowUp => Self::FollowUp,
            MessageType::DelayResp => Self::DelayResp,
            MessageType::Management => Self::Management,
            _ => Self::Other,
        }
    }
}

wire_enum! {
    pub enum DelayMechanism: u8 {
        E2e = 0x01,
        P2p = 0x02,
        CommonP2p = 0x03,
        Special = 0x04,
        NoMechanism = 0xFE,
    }
}

wire_enum! {
    pub enum PortState: u8 {
        Initializing = 1,
        Faulty = 2,
        Disabled = 3,
        Listening = 4,
        PreMaster = 5,
        Master = 6,
        Passive = 7,
        Uncalibrated = 8,
        Slave = 9,
        GrandMaster = 10,
    }
}

wire_enum! {
    pub enum ActionField: u8 {
        Get = 0,
        Set = 1,
        Response = 2,
        Command = 3,
        Acknowledge = 4,
    }
}

wire_enum! {
    pub enum TlvType: u16 {
        Management = 0x0001,
        ManagementErrorStatus = 0x0002,
        OrganizationExtension = 0x0003,
        RequestUnicastTransmission = 0x0004,
        GrantUnicastTransmission = 0x0005,
        CancelUnicastTransmission = 0x0006,
        AcknowledgeCancelUnicastTransmission = 0x0007,
        PathTrace = 0x0008,
        AlternateTimeOffsetIndicator = 0x0009,
        OrganizationExtensionPropagate = 0x4000,
        EnhancedAccuracyMetrics = 0x4001,
        OrganizationExtensionDoNotPropagate = 0x8000,
        L1Sync = 0x8001,
        PortCommunicationAvailability = 0x8002,
        ProtocolAddress = 0x8003,
        SlaveRxSyncTimingData = 0x8004,
        SlaveRxSyncComputedData = 0x8005,
        SlaveTxEventTimestamps = 0x8006,
        CumulativeRateRatio = 0x8007,
        Pad = 0x8008,
        Authentication = 0x8009,
    }
}

wire_enum! {
    pub enum ManagementErrorId: u16 {
        NoError = 0,
        ResponseTooBig = 1,
        NoSuchId = 2,
        WrongLength = 3,
        WrongValue = 4,
        NotSetable = 5,
        NotSupported = 6,
        Unpopulated = 7,
        GeneralError = 0xFFFE,
        Reserved = 0xFFFF,
    }
}

wire_enum! {
    pub enum ManagementId: u16 {
        NullPtpManagement = 0x0000,
        ClockDescription = 0x0001,
        UserDescription = 0x0002,
        SaveInNonVolatileStorage = 0x0003,
        ResetNonVolatileStorage = 0x0004,
        Initialize = 0x0005,
        FaultLog = 0x0006,
        FaultLogReset = 0x0007,
        DefaultDataSet = 0x2000,
        CurrentDataSet = 0x2001,
        ParentDataSet = 0x2002,
        TimePropertiesDataSet = 0x2003,
        PortDataSet = 0x2004,
        Priority1 = 0x2005,
        Priority2 = 0x2006,
        Domain = 0x2007,
        SlaveOnly = 0x2008,
        LogAnnounceInterval = 0x2009,
        AnnounceReceiptTimeout = 0x200A,
        LogSyncInterval = 0x200B,
        VersionNumber = 0x200C,
        EnablePort = 0x200D,
        DisablePort = 0x200E,
        Time = 0x200F,
        ClockAccuracy = 0x2010,
        UtcProperties = 0x2011,
        TraceabilityProperties = 0x2012,
        TimescaleProperties = 0x2013,
        UnicastNegotiationEnable = 0x2014,
        PathTraceList = 0x2015,
        PathTraceEnable = 0x2016,
        GrandmasterClusterTable = 0x2017,
        UnicastMasterTable = 0x2018,
        UnicastMasterMaxTableSize = 0x2019,
        AcceptableMasterTable = 0x201A,
        AcceptableMasterTableEnabled = 0x201B,
        AcceptableMasterMaxTableSize = 0x201C,
        AlternateMaster = 0x201D,
        AlternateTimeOffsetEnable = 0x201E,
        AlternateTimeOffsetName = 0x201F,
        AlternateTimeOffsetMaxKey = 0x2020,
        AlternateTimeOffsetProperties = 0x2021,
        ExternalPortConfigurationEnabled = 0x3000,
        MasterOnly = 0x3001,
        HoldoverUpgradeEnable = 0x3002,
        ExtPortConfigPortDataSet = 0x3003,
        TransparentClockDefaultDataSet = 0x4000,
        TransparentClockPortDataSet = 0x4001,
        PrimaryDomain = 0x4002,
        DelayMechanism = 0x6000,
        LogMinPdelayReqInterval = 0x6001,
        TimeStatusNp = 0xC000,
        GrandmasterSettingsNp = 0xC001,
        PortDataSetNp = 0xC002,
        SubscribeEventsNp = 0xC003,
        PortPropertiesNp = 0xC004,
        PortStatsNp = 0xC005,
        SynchronizationUncertainNp = 0xC006,
        PortServiceStatsNp = 0xC007,
        UnicastMasterTableNp = 0xC008,
        PortHwclockNp = 0xC009,
        PowerProfileSettingsNp = 0xC00A,
        CmldsInfoNp = 0xC00B,
        PortCorrectionsNp = 0xC00C,
        ExternalGrandmasterPropertiesNp = 0xC00D,
    }
}

macro_rules! flag_set {
    ($(#[$m:meta])* $name:ident : $repr:ty { $($flag:ident = $bit:expr),* $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        pub struct $name(pub $repr);

        impl $name {
            $(pub const $flag: Self = Self(1 << $bit);)*

            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }
        }

        impl core::ops::BitOr for $name {
            type Output = Self;
            fn bitor(self, rhs: Self) -> Self {
                Self(self.0 | rhs.0)
            }
        }
    };
}
pub(crate) use flag_set;

flag_set! {
    /// majorSdoId values (transportSpecific in linuxptp).
    MajorSdoId: u8 { IEEE_8021AS = 0, CMLDS = 1 }
}

flag_set! {
    FlagField0: u8 { ALT_MASTER = 0, TWO_STEP = 1, UNICAST = 2 }
}

flag_set! {
    FlagField1: u8 {
        LEAP61 = 0,
        LEAP59 = 1,
        UTC_OFFSET_VALID = 2,
        PTP_TIMESCALE = 3,
        TIME_TRACEABLE = 4,
        FREQ_TRACEABLE = 5,
        SYNC_UNCERTAIN = 6,
    }
}

flag_set! {
    /// flagField[1] of the announce message, as carried by time property data sets.
    TimeFlags: u8 {
        LEAP61 = 0,
        LEAP59 = 1,
        CURRENT_UTC_OFFSET_VALID = 2,
        PTP_TIMESCALE = 3,
        TIME_TRACEABLE = 4,
        FREQUENCY_TRACEABLE = 5,
    }
}

flag_set! {
    L1SyncFlagField0: u16 {
        TX_COHERENT_IS_REQUIRED = 0,
        RX_COHERENT_IS_REQUIRED = 1,
        CONGRUENT_IS_REQUIRED = 2,
        OPT_PARAMS_ENABLED = 3,
    }
}

flag_set! {
    L1SyncFlagField1: u16 { IS_TX_COHERENT = 0, IS_RX_COHERENT = 1, IS_CONGRUENT = 2 }
}

/// Adds a public `parse`/`serialize` pair to an infallibly written primitive.
macro_rules! public_primitive {
    ($($ty:ty),+ $(,)?) => {$(
        impl $ty {
            /// Parses the type from the start of `bytes`; trailing bytes are ignored.
            pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
                Self::read(&mut Reader::new(bytes))
            }

            pub fn serialize(&self, out: &mut Vec<u8>) {
                self.write(out);
            }
        }
    )+};
}

public_primitive!(Timestamp, ClockIdentity, PortIdentity, ClockQuality);

/// `TimeInterval`: nanoseconds scaled by 2^16.
pub type TimeInterval = i64;

/// timeSource: 0xF0-0xFE are profile specific, so any value round-trips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeSource(pub u8);

impl TimeSource {
    pub const ATOMIC_CLOCK: Self = Self(0x10);
    pub const GPS: Self = Self(0x20);
    pub const TERRESTRIAL_RADIO: Self = Self(0x30);
    pub const SERIAL_TIME_CODE: Self = Self(0x39);
    pub const PTP: Self = Self(0x40);
    pub const NTP: Self = Self(0x50);
    pub const HAND_SET: Self = Self(0x60);
    pub const OTHER: Self = Self(0x90);
    pub const INTERNAL_OSCILLATOR: Self = Self(0xA0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ScaledNs {
    pub nanoseconds_msb: i16,
    pub nanoseconds_lsb: u64,
    pub fractional_nanoseconds: u16,
}

impl ScaledNs {
    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            nanoseconds_msb: r.i16()?,
            nanoseconds_lsb: r.u64()?,
            fractional_nanoseconds: r.u16()?,
        })
    }

    pub(crate) fn write(&self, w: &mut Vec<u8>) {
        w.put_i16(self.nanoseconds_msb);
        w.put_u64(self.nanoseconds_lsb);
        w.put_u16(self.fractional_nanoseconds);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Timestamp {
    pub seconds_msb: u16,
    pub seconds_lsb: u32,
    pub nanoseconds: u32,
}

impl Timestamp {
    pub fn seconds(&self) -> u64 {
        (u64::from(self.seconds_msb) << 32) | u64::from(self.seconds_lsb)
    }

    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            seconds_msb: r.u16()?,
            seconds_lsb: r.u32()?,
            nanoseconds: r.u32()?,
        })
    }

    pub(crate) fn write(&self, w: &mut Vec<u8>) {
        w.put_u16(self.seconds_msb);
        w.put_u32(self.seconds_lsb);
        w.put_u32(self.nanoseconds);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct ClockIdentity(pub [u8; 8]);

impl ClockIdentity {
    pub const ALL_ONES: Self = Self([0xFF; 8]);

    /// EUI-64 from an EUI-48 by inserting FF:FE in the middle.
    pub fn from_eui48(mac: [u8; 6]) -> Self {
        Self([mac[0], mac[1], mac[2], 0xFF, 0xFE, mac[3], mac[4], mac[5]])
    }

    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self(r.array()?))
    }

    pub(crate) fn write(self, w: &mut Vec<u8>) {
        w.put_bytes(&self.0);
    }
}

impl fmt::Display for ClockIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:02x}{:02x}{:02x}.{:02x}{:02x}.{:02x}{:02x}{:02x}",
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PortIdentity {
    pub clock_identity: ClockIdentity,
    pub port_number: u16,
}

impl PortIdentity {
    /// The wildcard identity (all ones), which addresses every port or clock.
    pub const WILDCARD: Self = Self {
        clock_identity: ClockIdentity::ALL_ONES,
        port_number: 0xFFFF,
    };

    pub fn new(clock_identity: ClockIdentity, port_number: u16) -> Self {
        Self {
            clock_identity,
            port_number,
        }
    }

    /// Any clock, the given port number.
    pub fn port(port_number: u16) -> Self {
        Self {
            clock_identity: ClockIdentity::ALL_ONES,
            port_number,
        }
    }

    pub fn encode(&self) -> [u8; 10] {
        let mut out = [0u8; 10];
        out[..8].copy_from_slice(&self.clock_identity.0);
        out[8..].copy_from_slice(&self.port_number.to_be_bytes());
        out
    }

    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            clock_identity: ClockIdentity::read(r)?,
            port_number: r.u16()?,
        })
    }

    pub(crate) fn write(&self, w: &mut Vec<u8>) {
        w.put_bytes(&self.encode());
    }
}

impl Default for PortIdentity {
    fn default() -> Self {
        Self::WILDCARD
    }
}

impl fmt::Display for PortIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.clock_identity, self.port_number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct PortAddress {
    pub network_protocol: u16,
    pub address: Vec<u8>,
}

impl PortAddress {
    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        let network_protocol = r.u16()?;
        let len = r.u16()?;
        Ok(Self {
            network_protocol,
            address: r.bytes(usize::from(len))?.to_vec(),
        })
    }

    pub(crate) fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        let len = u16::try_from(self.address.len()).map_err(|_| Error::ValueTooLarge)?;
        w.put_u16(self.network_protocol);
        w.put_u16(len);
        w.put_bytes(&self.address);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct PhysicalAddress(pub Vec<u8>);

impl PhysicalAddress {
    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        let len = r.u16()?;
        Ok(Self(r.bytes(usize::from(len))?.to_vec()))
    }

    pub(crate) fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        let len = u16::try_from(self.0.len()).map_err(|_| Error::ValueTooLarge)?;
        w.put_u16(len);
        w.put_bytes(&self.0);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ClockQuality {
    pub clock_class: u8,
    pub clock_accuracy: u8,
    pub offset_scaled_log_variance: u16,
}

impl ClockQuality {
    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        Ok(Self {
            clock_class: r.u8()?,
            clock_accuracy: r.u8()?,
            offset_scaled_log_variance: r.u16()?,
        })
    }

    pub(crate) fn write(self, w: &mut Vec<u8>) {
        w.put_u8(self.clock_class);
        w.put_u8(self.clock_accuracy);
        w.put_u16(self.offset_scaled_log_variance);
    }
}

/// `PTPText`: a length-prefixed, not necessarily UTF-8, string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct PtpText(pub Vec<u8>);

impl PtpText {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        let len = r.u8()?;
        Ok(Self(r.bytes(usize::from(len))?.to_vec()))
    }

    pub(crate) fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        let len = u8::try_from(self.0.len()).map_err(|_| Error::ValueTooLarge)?;
        w.put_u8(len);
        w.put_bytes(&self.0);
        Ok(())
    }
}

impl From<&str> for PtpText {
    fn from(s: &str) -> Self {
        Self(s.as_bytes().to_vec())
    }
}

impl fmt::Display for PtpText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct FaultRecord {
    pub fault_time: Timestamp,
    pub severity_code: u8,
    pub fault_name: PtpText,
    pub fault_value: PtpText,
    pub fault_description: PtpText,
}

impl FaultRecord {
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(bytes);
        r.skip(2)?; // faultRecordLength
        Ok(Self {
            fault_time: Timestamp::read(&mut r)?,
            severity_code: r.u8()?,
            fault_name: PtpText::read(&mut r)?,
            fault_value: PtpText::read(&mut r)?,
            fault_description: PtpText::read(&mut r)?,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut body = Vec::new();
        self.fault_time.write(&mut body);
        body.put_u8(self.severity_code);
        self.fault_name.write(&mut body)?;
        self.fault_value.write(&mut body)?;
        self.fault_description.write(&mut body)?;
        let len = u16::try_from(body.len()).map_err(|_| Error::ValueTooLarge)?;
        let mut out = Vec::with_capacity(body.len() + 2);
        out.put_u16(len);
        out.extend_from_slice(&body);
        Ok(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct OrganizationExtension {
    pub id: [u8; 3],
    pub subtype: [u8; 3],
}

impl OrganizationExtension {
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(bytes);
        Ok(Self {
            id: r.array()?,
            subtype: r.array()?,
        })
    }

    pub fn encode(&self) -> [u8; 6] {
        let mut out = [0u8; 6];
        out[..3].copy_from_slice(&self.id);
        out[3..].copy_from_slice(&self.subtype);
        out
    }
}
