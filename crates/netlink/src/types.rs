// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Typed wrappers for wire values shared across families.

use crate::error::Error;
use std::fmt;

/// An Ethernet MAC address.
pub type MacAddr = [u8; 6];

/// A network interface index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct IfIndex(pub u32);

impl IfIndex {
    /// The value as the kernel's signed `int` fields carry it.
    #[must_use]
    pub fn to_c_int(self) -> i32 {
        i32::try_from(self.0).unwrap_or(i32::MAX)
    }
}

impl From<u32> for IfIndex {
    fn from(v: u32) -> Self {
        Self(v)
    }
}

impl From<IfIndex> for u32 {
    fn from(v: IfIndex) -> Self {
        v.0
    }
}

impl fmt::Display for IfIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// An IEEE 802.1Q VLAN identifier in 1..=4094.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Vid(u16);

impl Vid {
    pub const MIN: u16 = 1;
    pub const MAX: u16 = 4094;

    #[must_use]
    pub fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for Vid {
    type Error = Error;

    fn try_from(v: u16) -> Result<Self, Error> {
        if (Self::MIN..=Self::MAX).contains(&v) {
            Ok(Self(v))
        } else {
            Err(Error::InvalidArgument("VLAN id"))
        }
    }
}

impl From<Vid> for u16 {
    fn from(v: Vid) -> Self {
        v.0
    }
}

impl fmt::Display for Vid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A traffic-control handle (`major:minor`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct TcHandle(pub u32);

impl TcHandle {
    pub const UNSPEC: Self = Self(0);
    /// `TC_H_ROOT`
    pub const ROOT: Self = Self(0xFFFF_FFFF);
    /// `TC_H_CLSACT`, the clsact qdisc's parent.
    pub const CLSACT: Self = Self(0xFFFF_FFF1);
    /// `TC_H_MAKE(TC_H_CLSACT, 0)`, the clsact qdisc's own handle.
    pub const CLSACT_QDISC: Self = Self(0xFFFF_0000);
    /// `TC_H_MAKE(TC_H_CLSACT, TC_H_MIN_INGRESS)`
    pub const CLSACT_INGRESS: Self = Self(0xFFFF_FFF2);

    /// `TC_H_MAKE(major << 16, minor)`
    #[must_use]
    pub fn new(major: u16, minor: u16) -> Self {
        Self(u32::from(major) << 16 | u32::from(minor))
    }

    #[must_use]
    pub fn major(self) -> u16 {
        (self.0 >> 16) as u16
    }

    #[must_use]
    pub fn minor(self) -> u16 {
        (self.0 & 0xFFFF) as u16
    }
}

impl From<u32> for TcHandle {
    fn from(v: u32) -> Self {
        Self(v)
    }
}

impl fmt::Display for TcHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:x}:{:x}", self.major(), self.minor())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vid_range() {
        assert!(Vid::try_from(0).is_err());
        assert!(Vid::try_from(4095).is_err());
        assert_eq!(Vid::try_from(2).unwrap().get(), 2);
    }

    #[test]
    fn tc_handle_parts() {
        let h = TcHandle::new(0x9000, 3);
        assert_eq!(h.0, 0x9000_0003);
        assert_eq!((h.major(), h.minor()), (0x9000, 3));
        assert_eq!(h.to_string(), "9000:3");
    }
}
