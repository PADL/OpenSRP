// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;
use std::str::FromStr;

use super::error::CodecError;

/// IEEE 802 48-bit MAC address.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Eui48(pub [u8; 6]);

/// Customer Bridge MVRP address (Table 10-1).
pub const CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS: Eui48 = Eui48([0x01, 0x80, 0xC2, 0x00, 0x00, 0x21]);
/// Customer and Provider Bridge MMRP address (Table 10-1).
pub const CUSTOMER_BRIDGE_MMRP_GROUP_ADDRESS: Eui48 = Eui48([0x01, 0x80, 0xC2, 0x00, 0x00, 0x20]);
/// Individual LAN Scope group address, used by MSRP (not forwarded by bridges).
pub const INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS: Eui48 = Eui48([0x01, 0x80, 0xC2, 0x00, 0x00, 0x0E]);

impl Eui48 {
    #[must_use]
    pub fn is_multicast(self) -> bool {
        self.0[0] & 1 != 0
    }

    /// 01-80-C2-00-00-0x: reserved link-local addresses.
    #[must_use]
    pub fn is_link_local(self) -> bool {
        matches!(self.0, [0x01, 0x80, 0xC2, 0x00, 0x00, last] if last & 0xF0 == 0)
    }

    /// The MVRP/MMRP application group addresses (Table 10-1).
    #[must_use]
    pub fn is_mrp_application_group_address(self) -> bool {
        self == CUSTOMER_BRIDGE_MVRP_GROUP_ADDRESS || self == CUSTOMER_BRIDGE_MMRP_GROUP_ADDRESS
    }

    /// The address `offset` steps on, or None past 48 bits.
    #[must_use]
    pub fn checked_add(self, offset: u64) -> Option<Self> {
        u64::from(self)
            .checked_add(offset)
            .and_then(|v| Self::try_from(v).ok())
    }
}

impl From<[u8; 6]> for Eui48 {
    fn from(bytes: [u8; 6]) -> Self {
        Self(bytes)
    }
}

impl From<Eui48> for u64 {
    fn from(mac: Eui48) -> Self {
        let mut bytes = [0u8; 8];
        bytes[2..].copy_from_slice(&mac.0);
        u64::from_be_bytes(bytes)
    }
}

impl TryFrom<u64> for Eui48 {
    type Error = CodecError;

    fn try_from(value: u64) -> Result<Self, CodecError> {
        match value.to_be_bytes() {
            [0, 0, rest @ ..] => Ok(Self(rest)),
            _ => Err(CodecError::InvalidArgument),
        }
    }
}

impl fmt::Display for Eui48 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, octet) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(":")?;
            }
            write!(f, "{octet:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Eui48 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Eui48 {
    type Err = CodecError;

    /// Colon-separated, two hex digits per octet; empty components are ignored.
    fn from_str(s: &str) -> Result<Self, CodecError> {
        let mut out = [0u8; 6];
        let mut components = s.split(':').filter(|c| !c.is_empty());
        for octet in &mut out {
            let c = components.next().ok_or(CodecError::InvalidArgument)?;
            if c.len() != 2 || !c.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(CodecError::InvalidArgument);
            }
            *octet = u8::from_str_radix(c, 16).map_err(|_| CodecError::InvalidArgument)?;
        }
        if components.next().is_some() {
            return Err(CodecError::InvalidArgument);
        }
        Ok(Self(out))
    }
}
