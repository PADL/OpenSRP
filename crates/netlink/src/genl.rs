// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Generic netlink: family resolution and the devlink port commands.

use crate::error::{Error, Result};
use crate::msg::{Message, NlMsg, NlmFlags};
use crate::socket::{NETLINK_GENERIC, Socket};
use crate::types::IfIndex;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};

pub const GENL_HDRLEN: usize = 4;
pub const GENL_ID_CTRL: u16 = 16;
pub const CTRL_CMD_GETFAMILY: u8 = 3;
pub const CTRL_ATTR_FAMILY_ID: u16 = 1;
pub const CTRL_ATTR_FAMILY_NAME: u16 = 2;

pub const DEVLINK_GENL_NAME: &str = "devlink";
pub const DEVLINK_GENL_VERSION: u8 = 1;
pub const DEVLINK_CMD_PORT_GET: u8 = 5;
pub const DEVLINK_CMD_PORT_NEW: u8 = 7;
pub const DEVLINK_CMD_PORT_PARAM_SET: u8 = 48;
pub const DEVLINK_ATTR_BUS_NAME: u16 = 1;
pub const DEVLINK_ATTR_DEV_NAME: u16 = 2;
pub const DEVLINK_ATTR_PORT_INDEX: u16 = 3;
pub const DEVLINK_ATTR_PORT_NETDEV_IFINDEX: u16 = 6;
pub const DEVLINK_ATTR_PORT_NETDEV_NAME: u16 = 7;
pub const DEVLINK_ATTR_PARAM_NAME: u16 = 81;
pub const DEVLINK_ATTR_PARAM_TYPE: u16 = 83;
pub const DEVLINK_ATTR_PARAM_VALUE_DATA: u16 = 86;
pub const DEVLINK_ATTR_PARAM_VALUE_CMODE: u16 = 87;
/// `DEVLINK_VAR_ATTR_TYPE_U16`
pub const DEVLINK_PARAM_TYPE_U16: u8 = 2;

/// A generic netlink message starting with `struct genlmsghdr`.
#[must_use]
pub fn genl_message(family: u16, flags: NlmFlags, cmd: u8, version: u8) -> Message {
    Message::new(family, flags).header(&[cmd, version, 0, 0])
}

/// `CTRL_CMD_GETFAMILY` for `name`, as libnl's `genl_ctrl_resolve` sends it.
#[must_use]
pub fn build_get_family(name: &str) -> Vec<u8> {
    genl_message(GENL_ID_CTRL, NlmFlags::REQUEST_ACK, CTRL_CMD_GETFAMILY, 1)
        .attr_str(CTRL_ATTR_FAMILY_NAME, name)
        .finish()
}

/// Resolves a generic netlink family name to its id.
pub fn resolve_family(socket: &mut Socket, name: &str) -> Result<u16> {
    socket
        .request(build_get_family(name))?
        .iter()
        .filter(|r| r.kind == GENL_ID_CTRL)
        .find_map(|r| {
            r.as_msg()
                .attrs(GENL_HDRLEN)
                .map_while(Result::ok)
                .find(|a| a.kind() == CTRL_ATTR_FAMILY_ID)?
                .u16()
                .ok()
        })
        .ok_or(Error::Malformed("CTRL_CMD_GETFAMILY reply"))
}

/// `DEVLINK_PARAM_CMODE_*`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DevlinkParamCmode {
    #[default]
    Runtime = 0,
    DriverInit = 1,
    Permanent = 2,
}

/// A devlink port, as reported by `DEVLINK_CMD_PORT_GET`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DevlinkPort {
    pub bus_name: String,
    pub dev_name: String,
    pub port_index: u32,
    pub netdev_ifindex: Option<IfIndex>,
    pub netdev_name: Option<String>,
}

impl DevlinkPort {
    /// Decodes a `DEVLINK_CMD_PORT_NEW` message; `None` for other commands.
    pub fn parse(msg: &NlMsg<'_>) -> Option<Result<Self>> {
        if msg.payload.first() != Some(&DEVLINK_CMD_PORT_NEW) {
            return None;
        }
        let (mut bus, mut dev, mut index, mut ifindex, mut ifname) = (None, None, None, None, None);
        for a in msg.attrs(GENL_HDRLEN).map_while(Result::ok) {
            match a.kind() {
                DEVLINK_ATTR_BUS_NAME => bus = a.str().ok(),
                DEVLINK_ATTR_DEV_NAME => dev = a.str().ok(),
                DEVLINK_ATTR_PORT_INDEX => index = a.u32().ok(),
                DEVLINK_ATTR_PORT_NETDEV_IFINDEX => ifindex = a.u32().ok().map(IfIndex),
                DEVLINK_ATTR_PORT_NETDEV_NAME => ifname = a.str().ok(),
                _ => {}
            }
        }
        Some(match (bus, dev, index) {
            (Some(bus), Some(dev), Some(port_index)) => Ok(Self {
                bus_name: bus.to_owned(),
                dev_name: dev.to_owned(),
                port_index,
                netdev_ifindex: ifindex,
                netdev_name: ifname.map(str::to_owned),
            }),
            _ => Err(Error::Malformed("devlink port")),
        })
    }
}

/// `DEVLINK_CMD_PORT_GET` dump of every devlink port.
#[must_use]
pub fn build_devlink_port_dump(family: u16) -> Vec<u8> {
    let flags = NlmFlags::DUMP | NlmFlags::REQUEST_ACK;
    genl_message(family, flags, DEVLINK_CMD_PORT_GET, DEVLINK_GENL_VERSION).finish()
}

/// `DEVLINK_CMD_PORT_PARAM_SET` of a u16 driver parameter on a port.
#[must_use]
pub fn build_devlink_port_param_set_u16(
    family: u16,
    port: &DevlinkPort,
    name: &str,
    value: u16,
    cmode: DevlinkParamCmode,
) -> Vec<u8> {
    let cmd = DEVLINK_CMD_PORT_PARAM_SET;
    genl_message(family, NlmFlags::REQUEST_ACK, cmd, DEVLINK_GENL_VERSION)
        .attr_str(DEVLINK_ATTR_BUS_NAME, &port.bus_name)
        .attr_str(DEVLINK_ATTR_DEV_NAME, &port.dev_name)
        .attr_u32(DEVLINK_ATTR_PORT_INDEX, port.port_index)
        .attr_str(DEVLINK_ATTR_PARAM_NAME, name)
        .attr_u8(DEVLINK_ATTR_PARAM_TYPE, DEVLINK_PARAM_TYPE_U16)
        .attr_u16(DEVLINK_ATTR_PARAM_VALUE_DATA, value)
        .attr_u8(DEVLINK_ATTR_PARAM_VALUE_CMODE, cmode as u8)
        .finish()
}

/// A devlink client on its own generic netlink socket.
#[derive(Debug)]
pub struct Devlink {
    socket: Socket,
    family: u16,
}

impl Devlink {
    /// Opens a socket and resolves the devlink family (absent without devlink).
    pub fn new() -> Result<Self> {
        let mut socket = Socket::new(NETLINK_GENERIC)?;
        let family = resolve_family(&mut socket, DEVLINK_GENL_NAME)?;
        Ok(Self { socket, family })
    }

    /// Every devlink port across all devlink instances.
    pub fn ports(&mut self) -> Result<Vec<DevlinkPort>> {
        self.socket
            .dump(&build_devlink_port_dump(self.family))?
            .iter()
            .filter(|r| r.kind == self.family)
            .filter_map(|r| DevlinkPort::parse(&r.as_msg()))
            .collect()
    }

    /// Sets a u16 per-port driver parameter (e.g. `avb_cfg`).
    pub fn set_port_param_u16(
        &mut self,
        port: &DevlinkPort,
        name: &str,
        value: u16,
        cmode: DevlinkParamCmode,
    ) -> Result<()> {
        let request = build_devlink_port_param_set_u16(self.family, port, name, value, cmode);
        self.socket.request(request).map(drop)
    }
}

impl AsFd for Devlink {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl AsRawFd for Devlink {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}
