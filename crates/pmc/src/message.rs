// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// PTP common header and management message (IEEE 1588-2019 13.3, 15.4).

use crate::Error;
use crate::codec::{Reader, Writer};
use crate::datasets::ManagementData;
use crate::types::{
    ActionField, ControlField, FlagField0, FlagField1, ManagementErrorId, ManagementId,
    MessageType, PortIdentity, PtpVersion, TlvType,
};

pub const HEADER_SIZE: usize = 34;
/// Management message size excluding the TLV.
pub const MANAGEMENT_MESSAGE_SIZE: usize = HEADER_SIZE + 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// majorSdoId (linuxptp transportSpecific), the high nibble of byte 0.
    pub major_sdo_id: u8,
    pub message_type: MessageType,
    pub version: PtpVersion,
    pub message_length: u16,
    pub domain_number: u8,
    pub minor_sdo_id: u8,
    pub flag_field0: FlagField0,
    pub flag_field1: FlagField1,
    pub correction_field: i64,
    pub message_type_specific: [u8; 4],
    pub source_port_identity: PortIdentity,
    pub sequence_id: u16,
    pub control_field: ControlField,
    pub log_message_interval: u8,
}

impl Header {
    /// A management header with the defaults this client has always sent.
    pub fn management(
        major_sdo_id: u8,
        message_length: u16,
        domain_number: u8,
        source_port_identity: PortIdentity,
        sequence_id: u16,
    ) -> Self {
        Self {
            major_sdo_id: major_sdo_id & 0x0F,
            message_type: MessageType::Management,
            version: PtpVersion::V2,
            message_length,
            domain_number,
            minor_sdo_id: 0,
            flag_field0: FlagField0::UNICAST,
            flag_field1: FlagField1::PTP_TIMESCALE,
            correction_field: 0,
            message_type_specific: [0; 4],
            source_port_identity,
            sequence_id,
            control_field: ControlField::for_message_type(MessageType::Management),
            log_message_interval: 0,
        }
    }

    pub fn is_event_message(&self) -> bool {
        u8::from(self.message_type) < u8::from(MessageType::FollowUp)
    }

    pub fn is_p2p_message(&self) -> bool {
        matches!(
            self.message_type,
            MessageType::PdelayReq | MessageType::PdelayResp | MessageType::PdelayRespFollowUp
        )
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        Self::read(&mut Reader::new(bytes))
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        self.write(out);
    }

    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        let b0 = r.u8()?;
        let message_type =
            MessageType::try_from(b0 & 0x0F).map_err(|_| Error::UnknownMessageType)?;
        // high nibble is minorVersionPTP, which linuxptp sets to 1
        let version = PtpVersion::try_from(r.u8()? & 0x0F)?;
        let message_length = r.u16()?;
        if usize::from(message_length) > r.remaining() + 4 {
            return Err(Error::MessageTruncated);
        }
        Ok(Self {
            major_sdo_id: b0 >> 4,
            message_type,
            version,
            message_length,
            domain_number: r.u8()?,
            minor_sdo_id: r.u8()?,
            flag_field0: FlagField0(r.u8()?),
            flag_field1: FlagField1(r.u8()?),
            correction_field: r.i64()?,
            message_type_specific: r.array()?,
            source_port_identity: PortIdentity::read(r)?,
            sequence_id: r.u16()?,
            control_field: r.enum_u8()?,
            log_message_interval: r.u8()?,
        })
    }

    pub(crate) fn write(&self, w: &mut Vec<u8>) {
        w.put_u8((self.major_sdo_id << 4) | (u8::from(self.message_type) & 0x0F));
        w.put_u8(self.version.into());
        w.put_u16(self.message_length);
        w.put_u8(self.domain_number);
        w.put_u8(self.minor_sdo_id);
        w.put_u8(self.flag_field0.0);
        w.put_u8(self.flag_field1.0);
        w.put_i64(self.correction_field);
        w.put_bytes(&self.message_type_specific);
        self.source_port_identity.write(w);
        w.put_u16(self.sequence_id);
        w.put_u8(self.control_field.into());
        w.put_u8(self.log_message_interval);
    }
}

/// The single TLV a management message carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementTlv {
    /// MANAGEMENT TLV; `data` is the raw data field, padding included.
    Management { id: ManagementId, data: Vec<u8> },
    /// `MANAGEMENT_ERROR_STATUS` TLV.
    Error {
        error: ManagementErrorId,
        id: u16,
        display_data: Vec<u8>,
    },
}

impl ManagementTlv {
    /// A TLV with no data field, for GET and COMMAND.
    pub fn empty(id: ManagementId) -> Self {
        Self::Management {
            id,
            data: Vec::new(),
        }
    }

    pub fn with_data(data: &ManagementData) -> Result<Self, Error> {
        Ok(Self::Management {
            id: data.management_id(),
            data: data.to_bytes()?,
        })
    }

    pub fn management_id(&self) -> Option<ManagementId> {
        match self {
            Self::Management { id, .. } => Some(*id),
            Self::Error { id, .. } => ManagementId::try_from(*id).ok(),
        }
    }

    /// Decodes the data field according to the management ID.
    pub fn data(&self) -> Result<ManagementData, Error> {
        match self {
            Self::Management { id, data } => ManagementData::parse(*id, data),
            Self::Error { .. } => Err(Error::InvalidManagementTlvType),
        }
    }

    /// Encoded size: type, length and the (even-padded) value.
    pub fn size(&self) -> usize {
        match self {
            Self::Management { data, .. } => 6 + data.len() + data.len() % 2,
            Self::Error { display_data, .. } => 12 + display_data.len() + display_data.len() % 2,
        }
    }

    pub(crate) fn write(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        // the TLV value is padded to an even length (14.1.1)
        let (body_len, pad) = match self {
            Self::Management { data, .. } => (2 + data.len(), data.len() % 2),
            Self::Error { display_data, .. } => (8 + display_data.len(), display_data.len() % 2),
        };
        let len = u16::try_from(body_len + pad).map_err(|_| Error::ValueTooLarge)?;
        match self {
            Self::Management { id, data } => {
                w.put_u16(TlvType::Management.into());
                w.put_u16(len);
                w.put_u16((*id).into());
                w.put_bytes(data);
            }
            Self::Error {
                error,
                id,
                display_data,
            } => {
                w.put_u16(TlvType::ManagementErrorStatus.into());
                w.put_u16(len);
                w.put_u16((*error).into());
                w.put_u16(*id);
                w.put_u32(0);
                w.put_bytes(display_data);
            }
        }
        if pad != 0 {
            w.put_u8(0);
        }
        Ok(())
    }

    pub(crate) fn read(r: &mut Reader) -> Result<Self, Error> {
        let tlv_type = TlvType::try_from(r.u16()?).map_err(|_| Error::UnknownTlvType)?;
        let len = r.u16()?;
        match tlv_type {
            TlvType::Management => {
                if len < 2 {
                    return Err(Error::InvalidManagementTlvLength);
                }
                let raw_id = r.u16()?;
                let data = r.bytes(usize::from(len - 2))?.to_vec();
                let id = ManagementId::try_from(raw_id)?;
                Ok(Self::Management { id, data })
            }
            TlvType::ManagementErrorStatus => {
                if len < 8 {
                    return Err(Error::InvalidManagementTlvLength);
                }
                let error = r.enum_u16()?;
                let id = r.u16()?;
                r.skip(4)?; // reserved
                let display_data = r.bytes(usize::from(len - 8))?.to_vec();
                Ok(Self::Error {
                    error,
                    id,
                    display_data,
                })
            }
            _ => Err(Error::InvalidManagementTlvType),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagementMessage {
    pub header: Header,
    pub target_port_identity: PortIdentity,
    pub starting_boundary_hops: u8,
    pub boundary_hops: u8,
    pub action: ActionField,
    pub tlv: ManagementTlv,
}

impl ManagementMessage {
    /// Builds a request (or, in tests, a reply) as this client sends it.
    pub fn request(
        transport_specific: u8,
        domain_number: u8,
        source_port_identity: PortIdentity,
        target_port_identity: PortIdentity,
        sequence_id: u16,
        action: ActionField,
        tlv: ManagementTlv,
    ) -> Self {
        let length = MANAGEMENT_MESSAGE_SIZE + tlv.size();
        let header = Header::management(
            transport_specific,
            u16::try_from(length).unwrap_or(u16::MAX),
            domain_number,
            source_port_identity,
            sequence_id,
        );
        Self {
            header,
            target_port_identity,
            starting_boundary_hops: 0,
            boundary_hops: 0,
            action,
            tlv,
        }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(bytes);
        let header = Header::read(&mut r)?;
        let target_port_identity = PortIdentity::read(&mut r)?;
        let starting_boundary_hops = r.u8()?;
        let boundary_hops = r.u8()?;
        let action =
            ActionField::try_from(r.u8()?).map_err(|_| Error::InvalidManagementActionField)?;
        r.skip(1)?; // reserved
        let tlv = ManagementTlv::read(&mut r)?;
        Ok(Self {
            header,
            target_port_identity,
            starting_boundary_hops,
            boundary_hops,
            action,
            tlv,
        })
    }

    pub fn serialize(&self, w: &mut Vec<u8>) -> Result<(), Error> {
        self.header.write(w);
        self.target_port_identity.write(w);
        w.put_u8(self.starting_boundary_hops);
        w.put_u8(self.boundary_hops);
        w.put_u8(self.action.into());
        w.put_u8(0);
        self.tlv.write(w)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let mut w = Vec::with_capacity(MANAGEMENT_MESSAGE_SIZE + self.tlv.size());
        self.serialize(&mut w)?;
        Ok(w)
    }
}
