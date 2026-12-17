// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// mstpd control protocol: a native-endian C header, then IN/OUT structs.

use core::fmt;
use core::mem::{offset_of, size_of};

use crate::Error;

/// `CMD_CODE_get_cist_port_status`.
pub const CMD_GET_CIST_PORT_STATUS: i32 = 105;
/// mstpd's abstract server socket name.
pub const SERVER_NAME: &str = ".mstp_server";
/// `LOG_STRING_LEN`: the reply may append up to this many log bytes.
pub const LOG_STRING_LEN: usize = 256;

/// `struct ctl_msg_hdr { int cmd, lin, lout, llog, res; }`.
pub const HEADER_SIZE: usize = 5 * size_of::<i32>();
const RES_OFFSET: usize = 4 * size_of::<i32>();
/// Header plus `struct get_cist_port_status_IN { int br_index, port_index; }`.
pub const REQUEST_SIZE: usize = HEADER_SIZE + 2 * size_of::<i32>();
/// Largest reply: header, `CIST_PortStatus` and the log buffer.
pub const MAX_REPLY_SIZE: usize = HEADER_SIZE + CIST_PORT_STATUS_SIZE + LOG_STRING_LEN;

/// Layout mirror of mstpd's `CIST_PortStatus` (mstp.h); `bridge_identifier_t`
/// is a union with a `__u64`, hence u64 alignment (8 on armv7 EABI too).
#[repr(C)]
#[allow(dead_code, reason = "layout mirror; fields are never read")]
struct CistPortStatusLayout {
    uptime: u32,
    state: i32,
    port_id: u16,
    admin_external_port_path_cost: u32,
    external_port_path_cost: u32,
    designated_root: u64,
    designated_external_cost: u32,
    designated_bridge: u64,
    designated_port: u16,
    tc_ack: bool,
    port_hello_time: u8,
    admin_edge_port: bool,
    auto_edge_port: bool,
    oper_edge_port: bool,
    enabled: bool,
    admin_p2p: i32,
    oper_p2p: bool,
    restricted_role: bool,
    restricted_tcn: bool,
    role: i32,
    disputed: bool,
    designated_regional_root: u64,
    designated_internal_cost: u32,
    admin_internal_port_path_cost: u32,
    internal_port_path_cost: u32,
    bpdu_guard_port: bool,
    bpdu_guard_error: bool,
    bpdu_filter_port: bool,
    network_port: bool,
    ba_inconsistent: bool,
    num_rx_bpdu_filtered: u32,
    num_rx_bpdu: u32,
    num_rx_tcn: u32,
    num_tx_bpdu: u32,
    num_tx_tcn: u32,
    num_trans_fwd: u32,
    num_trans_blk: u32,
    rcvd_bpdu: bool,
    rcvd_rstp: bool,
    rcvd_stp: bool,
    rcvd_tc_ack: bool,
    rcvd_tcn: bool,
    send_rstp: bool,
}

/// `sizeof(CIST_PortStatus)` for the target (136 on `x86_64`, `aarch64`, armv7).
pub const CIST_PORT_STATUS_SIZE: usize = size_of::<CistPortStatusLayout>();
/// Offset of `state` (4 on every supported target).
pub const STATE_OFFSET: usize = offset_of!(CistPortStatusLayout, state);
/// Offset of `role` (64 on `x86_64`, `aarch64`, armv7; 56 on i386).
pub const ROLE_OFFSET: usize = offset_of!(CistPortStatusLayout, role);

/// `port_role_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortRole {
    Disabled,
    Root,
    Designated,
    Alternate,
    Backup,
    Master,
}

impl TryFrom<i32> for PortRole {
    type Error = Error;

    fn try_from(raw: i32) -> Result<Self, Error> {
        Ok(match raw {
            0 => Self::Disabled,
            1 => Self::Root,
            2 => Self::Designated,
            3 => Self::Alternate,
            4 => Self::Backup,
            5 => Self::Master,
            _ => return Err(Error::UnknownRole(raw)),
        })
    }
}

impl From<PortRole> for i32 {
    fn from(role: PortRole) -> i32 {
        match role {
            PortRole::Disabled => 0,
            PortRole::Root => 1,
            PortRole::Designated => 2,
            PortRole::Alternate => 3,
            PortRole::Backup => 4,
            PortRole::Master => 5,
        }
    }
}

impl fmt::Display for PortRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "Disabled",
            Self::Root => "Root",
            Self::Designated => "Designated",
            Self::Alternate => "Alternate",
            Self::Backup => "Backup",
            Self::Master => "Master",
        })
    }
}

/// `BR_STATE_xxx`, as carried in `CIST_PortStatus.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortState {
    Disabled,
    Listening,
    Learning,
    Forwarding,
    Blocking,
}

impl TryFrom<i32> for PortState {
    type Error = Error;

    fn try_from(raw: i32) -> Result<Self, Error> {
        Ok(match raw {
            0 => Self::Disabled,
            1 => Self::Listening,
            2 => Self::Learning,
            3 => Self::Forwarding,
            4 => Self::Blocking,
            _ => return Err(Error::UnknownState(raw)),
        })
    }
}

impl From<PortState> for i32 {
    fn from(state: PortState) -> i32 {
        match state {
            PortState::Disabled => 0,
            PortState::Listening => 1,
            PortState::Learning => 2,
            PortState::Forwarding => 3,
            PortState::Blocking => 4,
        }
    }
}

impl fmt::Display for PortState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "disabled",
            Self::Listening => "listening",
            Self::Learning => "learning",
            Self::Forwarding => "forwarding",
            Self::Blocking => "blocking",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CistPortStatus {
    pub role: PortRole,
    pub state: PortState,
}

fn i32_at(bytes: &[u8], offset: usize) -> Option<i32> {
    let chunk = bytes.get(offset..)?.first_chunk::<4>()?;
    Some(i32::from_ne_bytes(*chunk))
}

/// The `CTL_GET_CIST_PORT_STATUS` request datagram.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "small constants"
)]
#[must_use]
pub fn cist_port_status_request(bridge_index: i32, port_index: i32) -> [u8; REQUEST_SIZE] {
    let fields = [
        CMD_GET_CIST_PORT_STATUS,
        (2 * size_of::<i32>()) as i32, // lin
        CIST_PORT_STATUS_SIZE as i32,  // lout
        (LOG_STRING_LEN - 1) as i32,   // llog
        0,                             // res
        bridge_index,
        port_index,
    ];
    let mut out = [0u8; REQUEST_SIZE];
    for (chunk, field) in out.as_chunks_mut().0.iter_mut().zip(fields) {
        *chunk = field.to_ne_bytes();
    }
    out
}

/// Parses a reply: header, then `CIST_PortStatus`, then optional log text.
pub fn parse_cist_port_status_reply(bytes: &[u8]) -> Result<CistPortStatus, Error> {
    if bytes.len() < HEADER_SIZE + CIST_PORT_STATUS_SIZE {
        return Err(Error::Truncated);
    }
    let res = i32_at(bytes, RES_OFFSET).ok_or(Error::Truncated)?;
    if res != 0 {
        return Err(Error::Rejected(res));
    }
    let role = i32_at(bytes, HEADER_SIZE + ROLE_OFFSET).ok_or(Error::Truncated)?;
    let state = i32_at(bytes, HEADER_SIZE + STATE_OFFSET).ok_or(Error::Truncated)?;
    Ok(CistPortStatus {
        role: PortRole::try_from(role)?,
        state: PortState::try_from(state)?,
    })
}
