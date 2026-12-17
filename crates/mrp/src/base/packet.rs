// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;

use super::cursor::Cursor;
use super::error::{CodecError, Result};
use super::eui48::Eui48;

/// 802.1Q C-VLAN tag EtherType.
pub const IEEE8021Q_TAGGED: u16 = 0x8100;

/// 802.1Q priority code point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Pcp {
    Bk = 0,
    Be = 1,
    /// SR class B default
    Ee = 2,
    /// SR class A default
    Ca = 3,
    Vi = 4,
    Vo = 5,
    Ic = 6,
    Nc = 7,
}

impl Pcp {
    const ALL: [Pcp; 8] = [
        Pcp::Bk,
        Pcp::Be,
        Pcp::Ee,
        Pcp::Ca,
        Pcp::Vi,
        Pcp::Vo,
        Pcp::Ic,
        Pcp::Nc,
    ];

    /// The PCP in the low three bits of `v`.
    #[must_use]
    pub fn from_bits(v: u8) -> Self {
        Self::ALL[usize::from(v & 7)]
    }
}

impl From<Pcp> for u8 {
    fn from(pcp: Pcp) -> Self {
        pcp as u8
    }
}

impl TryFrom<u8> for Pcp {
    type Error = CodecError;

    fn try_from(v: u8) -> Result<Self> {
        Self::ALL
            .get(usize::from(v))
            .copied()
            .ok_or(CodecError::InvalidAttributeValue)
    }
}

impl fmt::Display for Pcp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bk => "BK",
            Self::Be => "BE",
            Self::Ee => "EE",
            Self::Ca => "CA",
            Self::Vi => "VI",
            Self::Vo => "VO",
            Self::Ic => "IC",
            Self::Nc => "NC",
        })
    }
}

/// 802.1Q Tag Control Information.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Tci(pub u16);

impl Tci {
    #[must_use]
    pub fn pcp(self) -> Pcp {
        Pcp::from_bits((self.0 >> 13) as u8)
    }

    #[must_use]
    pub fn vid(self) -> u16 {
        self.0 & 0xFFF
    }

    /// Only the low 12 bits of `vid` are used.
    pub fn set_vid(&mut self, vid: u16) {
        self.0 = (self.0 & !0xFFF) | (vid & 0xFFF);
    }
}

/// An Ethernet frame: destination, source, optional 802.1Q tag, EtherType, payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ieee802Packet {
    pub dest_mac_address: Eui48,
    pub source_mac_address: Eui48,
    pub tci: Option<Tci>,
    pub ether_type: u16,
    pub payload: Vec<u8>,
}

impl Ieee802Packet {
    #[must_use]
    pub fn vid(&self) -> Option<u16> {
        self.tci.map(Tci::vid)
    }

    /// # Errors
    /// `Truncated` if the header is incomplete.
    pub fn parse(input: &mut Cursor<'_>) -> Result<Self> {
        let dest_mac_address = input.read_eui48()?;
        let source_mac_address = input.read_eui48()?;
        let mut ether_type = input.read_u16()?;
        let tci = if ether_type == IEEE8021Q_TAGGED {
            let tci = Tci(input.read_u16()?);
            ether_type = input.read_u16()?;
            Some(tci)
        } else {
            None
        };
        let payload = input.read_bytes(input.remaining())?.to_vec();
        Ok(Self {
            dest_mac_address,
            source_mac_address,
            tci,
            ether_type,
            payload,
        })
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.reserve(18 + self.payload.len());
        out.extend_from_slice(&self.dest_mac_address.0);
        out.extend_from_slice(&self.source_mac_address.0);
        if let Some(tci) = self.tci {
            out.extend_from_slice(&IEEE8021Q_TAGGED.to_be_bytes());
            out.extend_from_slice(&tci.0.to_be_bytes());
        }
        out.extend_from_slice(&self.ether_type.to_be_bytes());
        out.extend_from_slice(&self.payload);
    }

    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.serialize(&mut out);
        out
    }
}

impl TryFrom<&[u8]> for Ieee802Packet {
    type Error = CodecError;

    fn try_from(bytes: &[u8]) -> Result<Self> {
        Self::parse(&mut Cursor::new(bytes))
    }
}
