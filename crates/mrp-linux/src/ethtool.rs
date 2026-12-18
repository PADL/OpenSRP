// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! `SIOCETHTOOL` queries: channels, link settings and pause parameters.

use std::io;
use std::os::fd::{AsFd, OwnedFd};

use crate::sys;

pub(crate) const ETHTOOL_GSET: u32 = 0x01;
pub(crate) const ETHTOOL_GPAUSEPARAM: u32 = 0x12;
pub(crate) const ETHTOOL_SPAUSEPARAM: u32 = 0x13;
pub(crate) const ETHTOOL_GCHANNELS: u32 = 0x3c;
pub(crate) const ETHTOOL_GLINKSETTINGS: u32 = 0x4c;

pub const DUPLEX_FULL: u8 = 1;
const SPEED_UNKNOWN: u32 = u32::MAX;
/// The legacy `ethtool_cmd` speed field truncates `SPEED_UNKNOWN` to 16 bits.
const LEGACY_SPEED_UNKNOWN: u32 = 0xFFFF;

/// `sizeof(struct ethtool_link_settings)`, excluding the link mode masks.
pub(crate) const LINK_SETTINGS_LEN: usize = 48;
/// `sizeof(struct ethtool_cmd)`
pub(crate) const CMD_LEN: usize = 44;
pub(crate) const CHANNELS_LEN: usize = 36;
pub(crate) const PAUSE_LEN: usize = 16;

fn word(buf: &[u8], offset: usize) -> u32 {
    buf.get(offset..offset + 4)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u32::from_ne_bytes)
}

fn put_word(buf: &mut [u8], offset: usize, value: u32) {
    if let Some(b) = buf.get_mut(offset..offset + 4) {
        b.copy_from_slice(&value.to_ne_bytes());
    }
}

/// `struct ethtool_channels` counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Channels {
    pub max_rx: u32,
    pub max_tx: u32,
    pub max_other: u32,
    pub max_combined: u32,
    pub rx: u32,
    pub tx: u32,
    pub other: u32,
    pub combined: u32,
}

impl Channels {
    fn parse(buf: &[u8]) -> Self {
        let w = |i: usize| word(buf, 4 * i);
        Self {
            max_rx: w(1),
            max_tx: w(2),
            max_other: w(3),
            max_combined: w(4),
            rx: w(5),
            tx: w(6),
            other: w(7),
            combined: w(8),
        }
    }
}

/// The link-volatile settings MRP reads: speed in Mb/s (0 when unknown) and duplex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LinkSettings {
    pub speed: u32,
    pub duplex: u8,
}

impl LinkSettings {
    /// What a virtual link to this host is taken to be when it reports no speed (as veth).
    pub const INTERNAL: Self = Self {
        speed: 10_000,
        duplex: DUPLEX_FULL,
    };

    fn new(speed: u32, duplex: u8) -> Self {
        let speed = match speed {
            SPEED_UNKNOWN | LEGACY_SPEED_UNKNOWN => 0,
            speed => speed,
        };
        Self { speed, duplex }
    }

    #[must_use]
    pub fn is_full_duplex(self) -> bool {
        self.duplex == DUPLEX_FULL
    }
}

/// `struct ethtool_pauseparam` flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PauseParams {
    pub autoneg: bool,
    pub rx_pause: bool,
    pub tx_pause: bool,
}

/// An ioctl socket for ethtool commands.
#[derive(Debug)]
pub struct Ethtool {
    fd: OwnedFd,
}

impl Ethtool {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            fd: sys::ioctl_socket()?,
        })
    }

    fn ioctl(&self, name: &str, data: &mut [u8]) -> io::Result<()> {
        sys::ethtool(self.fd.as_fd(), name, data)
    }

    /// `ETHTOOL_GCHANNELS`; DSA switch ports typically return `EOPNOTSUPP`.
    pub fn channels(&self, name: &str) -> io::Result<Channels> {
        let mut buf = [0; CHANNELS_LEN];
        put_word(&mut buf, 0, ETHTOOL_GCHANNELS);
        self.ioctl(name, &mut buf)?;
        Ok(Channels::parse(&buf))
    }

    /// `ETHTOOL_GLINKSETTINGS`, then the legacy `ETHTOOL_GSET`, then a down link.
    #[must_use]
    pub fn link_settings(&self, name: &str) -> LinkSettings {
        self.glinksettings(name)
            .or_else(|_| self.gset(name))
            .unwrap_or_default()
    }

    fn glinksettings(&self, name: &str) -> io::Result<LinkSettings> {
        let invalid = || io::Error::from_raw_os_error(libc::EINVAL);
        // header plus room for three masks of the largest nwords an s8 can report
        let mut buf = vec![0u8; LINK_SETTINGS_LEN + 3 * 4 * 127];
        put_word(&mut buf, 0, ETHTOOL_GLINKSETTINGS);
        // the first call is the mask-size handshake: nwords comes back negated
        self.ioctl(name, &mut buf)?;
        let nwords = buf[15].cast_signed();
        if nwords >= 0 || word(&buf, 0) != ETHTOOL_GLINKSETTINGS {
            return Err(invalid());
        }
        buf[15] = nwords.unsigned_abs();
        self.ioctl(name, &mut buf)?;
        if buf[15].cast_signed() <= 0 || word(&buf, 0) != ETHTOOL_GLINKSETTINGS {
            return Err(invalid());
        }
        Ok(LinkSettings::new(word(&buf, 4), buf[8]))
    }

    fn gset(&self, name: &str) -> io::Result<LinkSettings> {
        let mut buf = [0u8; CMD_LEN];
        put_word(&mut buf, 0, ETHTOOL_GSET);
        self.ioctl(name, &mut buf)?;
        let speed = u32::from(u16::from_ne_bytes([buf[12], buf[13]]));
        let speed_hi = u32::from(u16::from_ne_bytes([buf[28], buf[29]]));
        let speed = if speed == LEGACY_SPEED_UNKNOWN && speed_hi == 0xFFFF {
            SPEED_UNKNOWN
        } else {
            speed_hi << 16 | speed
        };
        Ok(LinkSettings::new(speed, buf[14]))
    }

    pub fn pause(&self, name: &str) -> io::Result<PauseParams> {
        let mut buf = [0u8; PAUSE_LEN];
        put_word(&mut buf, 0, ETHTOOL_GPAUSEPARAM);
        self.ioctl(name, &mut buf)?;
        Ok(PauseParams {
            autoneg: word(&buf, 4) != 0,
            rx_pause: word(&buf, 8) != 0,
            tx_pause: word(&buf, 12) != 0,
        })
    }

    pub fn set_pause(&self, name: &str, params: PauseParams) -> io::Result<()> {
        let mut buf = [0u8; PAUSE_LEN];
        put_word(&mut buf, 0, ETHTOOL_SPAUSEPARAM);
        put_word(&mut buf, 4, u32::from(params.autoneg));
        put_word(&mut buf, 8, u32::from(params.rx_pause));
        put_word(&mut buf, 12, u32::from(params.tx_pause));
        self.ioctl(name, &mut buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_speed_reads_as_zero() {
        assert_eq!(LinkSettings::new(u32::MAX, 0xFF).speed, 0);
        assert_eq!(LinkSettings::new(0xFFFF, 0xFF).speed, 0);
        assert_eq!(LinkSettings::new(1000, DUPLEX_FULL).speed, 1000);
        assert!(LinkSettings::new(1000, DUPLEX_FULL).is_full_duplex());
        assert!(!LinkSettings::default().is_full_duplex());
    }

    #[test]
    fn channels_layout() {
        let mut buf = [0u8; 36];
        for i in 0..9 {
            put_word(&mut buf, 4 * i, u32::try_from(i).unwrap());
        }
        let c = Channels::parse(&buf);
        assert_eq!((c.max_rx, c.max_combined, c.tx, c.combined), (1, 4, 6, 8));
    }

    #[test]
    fn unprivileged_ethtool_smoke() {
        let ethtool = Ethtool::new().unwrap();
        let _ = ethtool.link_settings("lo");
        let too_long = ethtool.channels("an-interface-name-too-long").unwrap_err();
        assert_eq!(too_long.raw_os_error(), Some(libc::ERANGE));
        assert!(ethtool.channels("no-such-if0").is_err());
    }
}
