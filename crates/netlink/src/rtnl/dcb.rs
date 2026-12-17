// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! DCBNL IEEE 802.1Qaz: APP table and PFC (`RTM_GETDCB`/`RTM_SETDCB`).

use super::{AF_UNSPEC, RTM_GETDCB, RTM_SETDCB};
use crate::error::{Error, Result};
use crate::msg::{Attr, Message, NlMsg, NlmFlags, read_u16};

pub const DCB_CMD_IEEE_SET: u8 = 20;
pub const DCB_CMD_IEEE_GET: u8 = 21;
pub const DCB_CMD_IEEE_DEL: u8 = 27;
pub const DCB_ATTR_IFNAME: u16 = 1;
pub const DCB_ATTR_IEEE: u16 = 13;
pub const DCB_ATTR_IEEE_PFC: u16 = 2;
pub const DCB_ATTR_IEEE_APP_TABLE: u16 = 3;
pub const DCB_ATTR_IEEE_APP: u16 = 1;
pub const DCB_ATTR_DCB_APP: u16 = 2;
pub const DCB_APP_SEL_PCP: u8 = 255;

/// `struct dcb_app`: for the PCP selector, ingress PCP (`protocol`, 0-15
/// with DEI in bit 3) to internal frame priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DcbApp {
    pub selector: u8,
    pub priority: u8,
    pub protocol: u16,
}

impl DcbApp {
    /// A `DCB_APP_SEL_PCP` entry mapping `pcp` to `priority`.
    #[must_use]
    pub fn pcp(pcp: u8, priority: u8) -> Self {
        Self {
            selector: DCB_APP_SEL_PCP,
            priority,
            protocol: u16::from(pcp),
        }
    }

    #[must_use]
    pub fn is_pcp(&self) -> bool {
        self.selector == DCB_APP_SEL_PCP
    }

    fn to_bytes(self) -> [u8; 4] {
        let [p0, p1] = self.protocol.to_ne_bytes();
        [self.selector, self.priority, p0, p1]
    }

    fn parse(data: &[u8]) -> Option<Self> {
        Some(Self {
            selector: *data.first()?,
            priority: *data.get(1)?,
            protocol: read_u16(data, 2)?,
        })
    }
}

/// A decoded DCB reply.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Dcb {
    pub ifname: Option<String>,
    pub apps: Vec<DcbApp>,
    /// `ieee_pfc.pfc_en`: bit p set if PFC is enabled for priority p.
    pub pfc_enabled: u8,
    /// Positive errno of a SET/DEL, which dcbnl reports in the reply body
    /// (a `DCB_ATTR_IEEE` u8) rather than in the netlink ACK.
    pub error: Option<i32>,
}

impl Dcb {
    pub const HEADER_LEN: usize = 4;

    pub fn parse(msg: &NlMsg<'_>) -> Result<Self> {
        if msg.payload.len() < Self::HEADER_LEN {
            return Err(Error::Malformed("dcbmsg"));
        }
        let mut dcb = Dcb::default();
        for a in msg.attrs(Self::HEADER_LEN).map_while(Result::ok) {
            match a.kind() {
                DCB_ATTR_IFNAME => dcb.ifname = a.str().ok().map(str::to_owned),
                // a lone u8 is the negated SET/DEL result
                DCB_ATTR_IEEE if a.data().len() == 1 => {
                    let raw = a.u8()?;
                    dcb.error = (raw != 0).then(|| 256 - i32::from(raw));
                }
                DCB_ATTR_IEEE => dcb.parse_ieee(&a),
                _ => {}
            }
        }
        Ok(dcb)
    }

    fn parse_ieee(&mut self, ieee: &Attr<'_>) {
        for a in ieee.nested().map_while(Result::ok) {
            match a.kind() {
                DCB_ATTR_IEEE_PFC => {
                    if let Some(&en) = a.data().get(1) {
                        self.pfc_enabled = en;
                    }
                }
                DCB_ATTR_IEEE_APP_TABLE => self.apps.extend(
                    a.nested()
                        .map_while(Result::ok)
                        .filter(|e| matches!(e.kind(), DCB_ATTR_IEEE_APP | DCB_ATTR_DCB_APP))
                        .filter_map(|e| DcbApp::parse(e.data())),
                ),
                _ => {}
            }
        }
    }
}

fn dcbmsg(cmd: u8) -> [u8; 4] {
    [AF_UNSPEC, cmd, 0, 0]
}

/// `DCB_CMD_IEEE_GET` for `ifname`.
#[must_use]
pub fn build_dcb_ieee_get(ifname: &str) -> Vec<u8> {
    Message::new(RTM_GETDCB, NlmFlags::REQUEST_ACK)
        .header(&dcbmsg(DCB_CMD_IEEE_GET))
        .attr_str(DCB_ATTR_IFNAME, ifname)
        .finish()
}

fn app_request(cmd: u8, ifname: &str, apps: &[DcbApp]) -> Vec<u8> {
    Message::new(RTM_SETDCB, NlmFlags::REQUEST_ACK)
        .header(&dcbmsg(cmd))
        .attr_str(DCB_ATTR_IFNAME, ifname)
        .nest(DCB_ATTR_IEEE, |m| {
            m.nest(DCB_ATTR_IEEE_APP_TABLE, |m| {
                m.for_each(apps, |m, app| {
                    // PCP entries use DCB_ATTR_DCB_APP, standard selectors IEEE_APP
                    let kind = if app.is_pcp() {
                        DCB_ATTR_DCB_APP
                    } else {
                        DCB_ATTR_IEEE_APP
                    };
                    m.attr(kind, &app.to_bytes())
                })
            })
        })
        .finish()
}

/// `DCB_CMD_IEEE_SET` adding `apps` to the APP table of `ifname`.
#[must_use]
pub fn build_dcb_add_apps(ifname: &str, apps: &[DcbApp]) -> Vec<u8> {
    app_request(DCB_CMD_IEEE_SET, ifname, apps)
}

/// `DCB_CMD_IEEE_DEL` removing `apps` from the APP table of `ifname`.
#[must_use]
pub fn build_dcb_del_apps(ifname: &str, apps: &[DcbApp]) -> Vec<u8> {
    app_request(DCB_CMD_IEEE_DEL, ifname, apps)
}
