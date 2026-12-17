// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Traffic control: mqprio, cbs, `fq_codel` and clsact qdiscs and `cls_flower`
//! ingress filters.

use super::{AF_UNSPEC, RTM_DELQDISC, RTM_DELTFILTER, RTM_GETQDISC, RTM_NEWQDISC, RTM_NEWTFILTER};
use crate::error::{Error, Result};
use crate::msg::{Message, NlMsg, NlmFlags, read, read_i32, read_u16, read_u32};
use crate::types::{IfIndex, TcHandle};

pub const TCA_KIND: u16 = 1;
pub const TCA_OPTIONS: u16 = 2;
pub const TCA_MQPRIO_MODE: u16 = 1;
pub const TCA_MQPRIO_SHAPER: u16 = 2;
pub const TCA_CBS_PARMS: u16 = 1;
pub const TCA_FLOWER_ACT: u16 = 3;
pub const TCA_FLOWER_KEY_VLAN_PRIO: u16 = 24;
/// Out-of-tree: matches frames that did (1) or did not (0) hit a reservation.
pub const TCA_FLOWER_DYNAMIC_RESERVATION_HIT: u16 = 112;
pub const TCA_ACT_KIND: u16 = 1;
pub const TCA_ACT_OPTIONS: u16 = 2;
pub const TCA_GACT_PARMS: u16 = 2;
pub const TCA_PEDIT_PARMS_EX: u16 = 4;
pub const TCA_PEDIT_KEYS_EX: u16 = 5;
pub const TCA_PEDIT_KEY_EX: u16 = 6;
pub const TCA_PEDIT_KEY_EX_HTYPE: u16 = 1;
pub const TCA_PEDIT_KEY_EX_CMD: u16 = 2;
pub const TCA_PEDIT_KEY_EX_HDR_TYPE_ETH: u16 = 1;
pub const TCA_PEDIT_KEY_EX_CMD_SET: u16 = 0;
pub const TC_ACT_SHOT: i32 = 2;
pub const TC_ACT_PIPE: i32 = 3;
pub const TC_QOPT_MAX_QUEUE: usize = 16;
pub const ETH_P_8021Q: u16 = 0x8100;

/// `struct tcmsg`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TcMsg {
    pub family: u8,
    pub ifindex: IfIndex,
    pub handle: TcHandle,
    pub parent: TcHandle,
    pub info: u32,
}

impl TcMsg {
    pub const LEN: usize = 20;

    #[must_use]
    pub fn new(ifindex: IfIndex, handle: TcHandle, parent: TcHandle) -> Self {
        Self {
            family: AF_UNSPEC,
            ifindex,
            handle,
            parent,
            info: 0,
        }
    }

    #[must_use]
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0; Self::LEN];
        b[0] = self.family;
        b[4..8].copy_from_slice(&self.ifindex.to_c_int().to_ne_bytes());
        b[8..12].copy_from_slice(&self.handle.0.to_ne_bytes());
        b[12..16].copy_from_slice(&self.parent.0.to_ne_bytes());
        b[16..20].copy_from_slice(&self.info.to_ne_bytes());
        b
    }

    pub fn parse(data: &[u8]) -> Result<Self> {
        let malformed = || Error::Malformed("tcmsg");
        let ifindex = read_i32(data, 4).ok_or_else(malformed)?;
        Ok(Self {
            family: *data.first().ok_or_else(malformed)?,
            ifindex: IfIndex(u32::try_from(ifindex).map_err(|_| malformed())?),
            handle: TcHandle(read_u32(data, 8).ok_or_else(malformed)?),
            parent: TcHandle(read_u32(data, 12).ok_or_else(malformed)?),
            info: read_u32(data, 16).ok_or_else(malformed)?,
        })
    }
}

/// `TC_MQPRIO_MODE_*`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MqprioMode {
    Dcb = 0,
    Channel = 1,
}

/// `TC_MQPRIO_SHAPER_*`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MqprioShaper {
    Dcb = 0,
    BwRate = 1,
}

impl TryFrom<u16> for MqprioMode {
    type Error = Error;

    fn try_from(v: u16) -> Result<Self> {
        match v {
            0 => Ok(Self::Dcb),
            1 => Ok(Self::Channel),
            _ => Err(Error::Malformed("mqprio mode")),
        }
    }
}

impl TryFrom<u16> for MqprioShaper {
    type Error = Error;

    fn try_from(v: u16) -> Result<Self> {
        match v {
            0 => Ok(Self::Dcb),
            1 => Ok(Self::BwRate),
            _ => Err(Error::Malformed("mqprio shaper")),
        }
    }
}

/// mqprio options: `struct tc_mqprio_qopt` plus mode and shaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mqprio {
    pub num_tc: u8,
    /// Frame priority to traffic class.
    pub prio_tc_map: [u8; TC_QOPT_MAX_QUEUE],
    pub hw: bool,
    /// Per-TC queue count and first queue.
    pub count: [u16; TC_QOPT_MAX_QUEUE],
    pub offset: [u16; TC_QOPT_MAX_QUEUE],
    /// Sent only with `hw`.
    pub mode: Option<MqprioMode>,
    pub shaper: Option<MqprioShaper>,
}

impl Mqprio {
    /// `sizeof(struct tc_mqprio_qopt)`, which has no tail padding.
    pub const QOPT_LEN: usize = 82;

    /// Validates as libnl's mqprio setters do.
    pub fn new(
        num_tc: u8,
        priority_map: impl IntoIterator<Item = (u8, u8)>,
        queues: &[(u16, u16)],
        hw: bool,
    ) -> Result<Self> {
        let mut mqprio = Self {
            num_tc,
            hw,
            ..Self::default()
        };
        for (prio, tc) in priority_map {
            let slot = mqprio
                .prio_tc_map
                .get_mut(usize::from(prio))
                .ok_or(Error::InvalidArgument("mqprio priority"))?;
            if tc > num_tc {
                return Err(Error::InvalidArgument("mqprio traffic class"));
            }
            *slot = tc;
        }
        if queues.len() > TC_QOPT_MAX_QUEUE {
            return Err(Error::InvalidArgument("mqprio queue count"));
        }
        for (i, &(count, offset)) in queues.iter().enumerate() {
            mqprio.count[i] = count;
            mqprio.offset[i] = offset;
        }
        Ok(mqprio)
    }

    #[must_use]
    pub fn mode(self, mode: MqprioMode) -> Self {
        Self {
            mode: Some(mode),
            ..self
        }
    }

    #[must_use]
    pub fn shaper(self, shaper: MqprioShaper) -> Self {
        Self {
            shaper: Some(shaper),
            ..self
        }
    }

    fn qopt_bytes(&self) -> [u8; Self::QOPT_LEN] {
        let mut b = [0; Self::QOPT_LEN];
        b[0] = self.num_tc;
        b[1..17].copy_from_slice(&self.prio_tc_map);
        b[17] = u8::from(self.hw);
        for (i, (c, o)) in self.count.iter().zip(&self.offset).enumerate() {
            b[18 + 2 * i..20 + 2 * i].copy_from_slice(&c.to_ne_bytes());
            b[50 + 2 * i..52 + 2 * i].copy_from_slice(&o.to_ne_bytes());
        }
        b
    }

    /// Decodes a qdisc's `TCA_OPTIONS` payload.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let malformed = || Error::Malformed("tc_mqprio_qopt");
        let qopt: [u8; Self::QOPT_LEN] = read(data, 0).ok_or_else(malformed)?;
        let mut m = Self {
            num_tc: qopt[0],
            hw: qopt[17] != 0,
            ..Self::default()
        };
        m.prio_tc_map.copy_from_slice(&qopt[1..17]);
        for i in 0..TC_QOPT_MAX_QUEUE {
            m.count[i] = read_u16(&qopt, 18 + 2 * i).ok_or_else(malformed)?;
            m.offset[i] = read_u16(&qopt, 50 + 2 * i).ok_or_else(malformed)?;
        }
        let tail = data
            .get(crate::msg::align(Self::QOPT_LEN)..)
            .unwrap_or_default();
        for a in crate::msg::Attrs::new(tail).map_while(Result::ok) {
            match a.kind() {
                TCA_MQPRIO_MODE => m.mode = a.u16().ok().and_then(|v| v.try_into().ok()),
                TCA_MQPRIO_SHAPER => m.shaper = a.u16().ok().and_then(|v| v.try_into().ok()),
                _ => {}
            }
        }
        Ok(m)
    }
}

/// A decoded qdisc message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Qdisc {
    pub header: TcMsg,
    pub kind: String,
    /// Set for an mqprio qdisc with well-formed options.
    pub mqprio: Option<Mqprio>,
}

impl Qdisc {
    pub fn parse(msg: &NlMsg<'_>) -> Result<Self> {
        let header = TcMsg::parse(msg.payload)?;
        let mut kind = String::new();
        let mut options = None;
        for a in msg.attrs(TcMsg::LEN).map_while(Result::ok) {
            match a.kind() {
                TCA_KIND => a.str()?.clone_into(&mut kind),
                TCA_OPTIONS => options = Some(a.data()),
                _ => {}
            }
        }
        let mqprio = options
            .filter(|_| kind == "mqprio")
            .and_then(|o| Mqprio::parse(o).ok());
        Ok(Self {
            header,
            kind,
            mqprio,
        })
    }

    #[must_use]
    pub fn ifindex(&self) -> IfIndex {
        self.header.ifindex
    }

    #[must_use]
    pub fn handle(&self) -> TcHandle {
        self.header.handle
    }
}

/// `RTM_GETQDISC` dump (the kernel may return other interfaces too).
#[must_use]
pub fn build_get_qdiscs(ifindex: IfIndex) -> Vec<u8> {
    Message::new(RTM_GETQDISC, NlmFlags::DUMP | NlmFlags::REQUEST_ACK)
        .header(&TcMsg::new(ifindex, TcHandle::UNSPEC, TcHandle::UNSPEC).to_bytes())
        .finish()
}

fn tc_request(
    kind: u16,
    flags: NlmFlags,
    header: TcMsg,
    qdisc: &str,
    options: impl FnOnce(Message) -> Message,
) -> Vec<u8> {
    let delete = kind == RTM_DELQDISC || kind == RTM_DELTFILTER;
    Message::new(kind, flags | NlmFlags::REQUEST_ACK)
        .header(&header.to_bytes())
        .attr_str(TCA_KIND, qdisc)
        .when(!delete, |m| m.nest(TCA_OPTIONS, options))
        .finish()
}

/// `RTM_NEWQDISC` creating or replacing an mqprio qdisc.
#[must_use]
pub fn build_add_mqprio(
    ifindex: IfIndex,
    handle: TcHandle,
    parent: TcHandle,
    mqprio: &Mqprio,
) -> Vec<u8> {
    let header = TcMsg::new(ifindex, handle, parent);
    tc_request(
        RTM_NEWQDISC,
        NlmFlags::ADD_OR_UPDATE,
        header,
        "mqprio",
        |m| {
            m.raw_unpadded(&mqprio.qopt_bytes()).when(mqprio.hw, |m| {
                m.when_some(mqprio.mode, |m, v| m.attr_u16(TCA_MQPRIO_MODE, v as u16))
                    .when_some(mqprio.shaper, |m, v| {
                        m.attr_u16(TCA_MQPRIO_SHAPER, v as u16)
                    })
            })
        },
    )
}

/// `RTM_DELQDISC` for the mqprio qdisc at `handle`/`parent`.
#[must_use]
pub fn build_del_mqprio(ifindex: IfIndex, handle: TcHandle, parent: TcHandle) -> Vec<u8> {
    let header = TcMsg::new(ifindex, handle, parent);
    tc_request(RTM_DELQDISC, NlmFlags::empty(), header, "mqprio", |m| m)
}

/// `struct tc_cbs_qopt` parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cbs {
    pub offload: bool,
    pub hicredit: i32,
    pub locredit: i32,
    pub idleslope: i32,
    pub sendslope: i32,
}

impl Cbs {
    fn to_bytes(self) -> [u8; 20] {
        let mut b = [0; 20];
        b[0] = u8::from(self.offload);
        b[4..8].copy_from_slice(&self.hicredit.to_ne_bytes());
        b[8..12].copy_from_slice(&self.locredit.to_ne_bytes());
        b[12..16].copy_from_slice(&self.idleslope.to_ne_bytes());
        b[16..20].copy_from_slice(&self.sendslope.to_ne_bytes());
        b
    }
}

/// `RTM_NEWQDISC` creating or replacing a cbs qdisc under `parent`.
#[must_use]
pub fn build_add_cbs(ifindex: IfIndex, handle: TcHandle, parent: TcHandle, cbs: Cbs) -> Vec<u8> {
    let header = TcMsg::new(ifindex, handle, parent);
    tc_request(RTM_NEWQDISC, NlmFlags::ADD_OR_UPDATE, header, "cbs", |m| {
        m.attr(TCA_CBS_PARMS, &cbs.to_bytes())
    })
}

/// `RTM_NEWQDISC` replacing the qdisc under `parent` with a default
/// `fq_codel`, which is how the shaper is removed without stalling the queue.
#[must_use]
pub fn build_replace_with_fq_codel(
    ifindex: IfIndex,
    handle: TcHandle,
    parent: TcHandle,
) -> Vec<u8> {
    let header = TcMsg::new(ifindex, handle, parent);
    tc_request(
        RTM_NEWQDISC,
        NlmFlags::ADD_OR_UPDATE,
        header,
        "fq_codel",
        |m| m,
    )
}

fn clsact_header(ifindex: IfIndex) -> TcMsg {
    TcMsg::new(ifindex, TcHandle::CLSACT_QDISC, TcHandle::CLSACT)
}

/// `RTM_NEWQDISC` creating (or keeping) the clsact qdisc.
#[must_use]
pub fn build_add_clsact(ifindex: IfIndex) -> Vec<u8> {
    let header = clsact_header(ifindex);
    tc_request(
        RTM_NEWQDISC,
        NlmFlags::ADD_OR_UPDATE,
        header,
        "clsact",
        |m| m,
    )
}

/// `RTM_DELQDISC` removing clsact and every filter attached to it.
#[must_use]
pub fn build_del_clsact(ifindex: IfIndex) -> Vec<u8> {
    tc_request(
        RTM_DELQDISC,
        NlmFlags::empty(),
        clsact_header(ifindex),
        "clsact",
        |m| m,
    )
}

/// The ingress flower filter header: priority `pref`, protocol 802.1Q.
fn flower_header(ifindex: IfIndex, pref: u16) -> TcMsg {
    TcMsg {
        info: u32::from(pref) << 16 | u32::from(ETH_P_8021Q.to_be()),
        ..TcMsg::new(ifindex, TcHandle::UNSPEC, TcHandle::CLSACT_INGRESS)
    }
}

/// `struct tc_gen` with `action` and zeroed index/capab/refcnt/bindcnt.
fn tc_gen(action: i32) -> [u8; 20] {
    let mut b = [0; 20];
    b[8..12].copy_from_slice(&action.to_ne_bytes());
    b
}

/// `TCA_FLOWER_ACT` holding a single action (index 1) of `kind`.
fn single_action(
    m: Message,
    kind: &str,
    parms: (u16, &[u8]),
    extra: impl FnOnce(Message) -> Message,
) -> Message {
    m.nest(TCA_FLOWER_ACT, |m| {
        m.nest(1, |m| {
            m.attr_str(TCA_ACT_KIND, kind)
                .nest(TCA_ACT_OPTIONS, |m| extra(m.attr(parms.0, parms.1)))
        })
    })
}

/// `RTM_NEWTFILTER`: drop ingress frames with VLAN PCP `vlan_prio` that hit
/// no dynamic reservation.
#[must_use]
pub fn build_add_flower_reservation_drop(ifindex: IfIndex, vlan_prio: u8, pref: u16) -> Vec<u8> {
    let header = flower_header(ifindex, pref);
    tc_request(
        RTM_NEWTFILTER,
        NlmFlags::ADD_OR_UPDATE,
        header,
        "flower",
        |m| {
            let m = m
                .attr_u8(TCA_FLOWER_KEY_VLAN_PRIO, vlan_prio)
                .attr_u8(TCA_FLOWER_DYNAMIC_RESERVATION_HIT, 0);
            single_action(m, "gact", (TCA_GACT_PARMS, &tc_gen(TC_ACT_SHOT)), |m| m)
        },
    )
}

/// `tc_pedit_sel` with one `tc_pedit_key` clearing the PCP bits of the
/// 802.1Q TCI at Ethernet offset 12.
fn pcp_clear_pedit() -> [u8; 48] {
    let mut b = [0; 48];
    b[..20].copy_from_slice(&tc_gen(TC_ACT_PIPE));
    b[20] = 1; // nkeys
    b[24..28].copy_from_slice(&0xFFFF_1FFFu32.to_be_bytes()); // mask
    b[32..36].copy_from_slice(&12u32.to_ne_bytes()); // off
    b
}

/// `RTM_NEWTFILTER`: regenerate VLAN PCP `vlan_prio` to 0 on ingress.
#[must_use]
pub fn build_add_flower_priority_regen(ifindex: IfIndex, vlan_prio: u8, pref: u16) -> Vec<u8> {
    let header = flower_header(ifindex, pref);
    tc_request(
        RTM_NEWTFILTER,
        NlmFlags::ADD_OR_UPDATE,
        header,
        "flower",
        |m| {
            let m = m.attr_u8(TCA_FLOWER_KEY_VLAN_PRIO, vlan_prio);
            single_action(m, "pedit", (TCA_PEDIT_PARMS_EX, &pcp_clear_pedit()), |m| {
                m.nest(TCA_PEDIT_KEYS_EX, |m| {
                    m.nest(TCA_PEDIT_KEY_EX, |m| {
                        m.attr_u16(TCA_PEDIT_KEY_EX_HTYPE, TCA_PEDIT_KEY_EX_HDR_TYPE_ETH)
                            .attr_u16(TCA_PEDIT_KEY_EX_CMD, TCA_PEDIT_KEY_EX_CMD_SET)
                    })
                })
            })
        },
    )
}

/// `RTM_DELTFILTER` removing the ingress flower filter at priority `pref`.
#[must_use]
pub fn build_del_flower(ifindex: IfIndex, pref: u16) -> Vec<u8> {
    let header = flower_header(ifindex, pref);
    tc_request(RTM_DELTFILTER, NlmFlags::empty(), header, "flower", |m| m)
}
