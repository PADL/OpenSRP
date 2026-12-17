// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! `nf_tables` (`NETLINK_NETFILTER`): a socket-owned bridge table that drops
//! frames by destination MAC so the bridge does not flood them.

use crate::error::Result;
use crate::msg::{Message, NlmFlags};
use crate::socket::{NETLINK_NETFILTER, Socket};
use crate::types::MacAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};

pub const NFNL_MSG_BATCH_BEGIN: u16 = 16;
pub const NFNL_MSG_BATCH_END: u16 = 17;
pub const NFNL_SUBSYS_NFTABLES: u16 = 10;
pub const NFNETLINK_V0: u8 = 0;
pub const NFPROTO_UNSPEC: u8 = 0;
pub const NFPROTO_BRIDGE: u8 = 7;
pub const NFT_MSG_NEWTABLE: u16 = 0;
pub const NFT_MSG_NEWCHAIN: u16 = 3;
pub const NFT_MSG_NEWRULE: u16 = 6;
pub const NFT_TABLE_F_OWNER: u32 = 2;
pub const NFTA_TABLE_NAME: u16 = 1;
pub const NFTA_TABLE_FLAGS: u16 = 2;
pub const NFTA_CHAIN_TABLE: u16 = 1;
pub const NFTA_CHAIN_NAME: u16 = 3;
pub const NFTA_CHAIN_HOOK: u16 = 4;
pub const NFTA_CHAIN_POLICY: u16 = 5;
pub const NFTA_CHAIN_TYPE: u16 = 7;
pub const NFTA_HOOK_HOOKNUM: u16 = 1;
pub const NFTA_HOOK_PRIORITY: u16 = 2;
pub const NFTA_RULE_TABLE: u16 = 1;
pub const NFTA_RULE_CHAIN: u16 = 2;
pub const NFTA_RULE_EXPRESSIONS: u16 = 4;
pub const NFTA_LIST_ELEM: u16 = 1;
pub const NFTA_EXPR_NAME: u16 = 1;
pub const NFTA_EXPR_DATA: u16 = 2;
pub const NFTA_META_DREG: u16 = 1;
pub const NFTA_META_KEY: u16 = 2;
pub const NFTA_CMP_SREG: u16 = 1;
pub const NFTA_CMP_OP: u16 = 2;
pub const NFTA_CMP_DATA: u16 = 3;
pub const NFTA_DATA_VALUE: u16 = 1;
pub const NFTA_DATA_VERDICT: u16 = 2;
pub const NFTA_VERDICT_CODE: u16 = 1;
pub const NFTA_PAYLOAD_DREG: u16 = 1;
pub const NFTA_PAYLOAD_BASE: u16 = 2;
pub const NFTA_PAYLOAD_OFFSET: u16 = 3;
pub const NFTA_PAYLOAD_LEN: u16 = 4;
pub const NFTA_IMMEDIATE_DREG: u16 = 1;
pub const NFTA_IMMEDIATE_DATA: u16 = 2;
pub const NFT_REG_VERDICT: u32 = 0;
pub const NFT_REG_1: u32 = 1;
pub const NFT_CMP_EQ: u32 = 0;
pub const NFT_META_BRI_IIFNAME: u32 = 17;
pub const NFT_PAYLOAD_LL_HEADER: u32 = 0;
pub const NF_BR_PRE_ROUTING: u32 = 0;
pub const NF_BR_PRI_NAT_DST_BRIDGED: i32 = -300;
pub const NF_DROP: i32 = 0;
pub const NF_ACCEPT: u32 = 1;

/// An `nf_tables` chain's base hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NftHook {
    pub number: u32,
    pub priority: i32,
}

/// One rule expression, encoded as libnftnl does (integers big-endian).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NftExpr {
    /// Load meta `key` into register `dreg`.
    Meta { key: u32, dreg: u32 },
    /// Compare register `sreg` against `data` with operator `op`.
    Cmp { sreg: u32, op: u32, data: Vec<u8> },
    /// Load `len` bytes at `offset` from header `base` into `dreg`.
    Payload {
        base: u32,
        offset: u32,
        len: u32,
        dreg: u32,
    },
    /// Set the verdict register (e.g. [`NF_DROP`]).
    Verdict(i32),
}

impl NftExpr {
    fn name(&self) -> &'static str {
        match self {
            Self::Meta { .. } => "meta",
            Self::Cmp { .. } => "cmp",
            Self::Payload { .. } => "payload",
            Self::Verdict(_) => "immediate",
        }
    }

    fn encode(&self, m: Message) -> Message {
        m.attr_str(NFTA_EXPR_NAME, self.name())
            .nest_keep_empty(NFTA_EXPR_DATA, |m| match self {
                Self::Meta { key, dreg } => m
                    .attr_u32_be(NFTA_META_KEY, *key)
                    .attr_u32_be(NFTA_META_DREG, *dreg),
                Self::Cmp { sreg, op, data } => m
                    .attr_u32_be(NFTA_CMP_SREG, *sreg)
                    .attr_u32_be(NFTA_CMP_OP, *op)
                    .nest_keep_empty(NFTA_CMP_DATA, |m| m.attr(NFTA_DATA_VALUE, data)),
                Self::Payload {
                    base,
                    offset,
                    len,
                    dreg,
                } => m
                    .attr_u32_be(NFTA_PAYLOAD_DREG, *dreg)
                    .attr_u32_be(NFTA_PAYLOAD_BASE, *base)
                    .attr_u32_be(NFTA_PAYLOAD_OFFSET, *offset)
                    .attr_u32_be(NFTA_PAYLOAD_LEN, *len),
                Self::Verdict(code) => m
                    .attr_u32_be(NFTA_IMMEDIATE_DREG, NFT_REG_VERDICT)
                    .nest_keep_empty(NFTA_IMMEDIATE_DATA, |m| {
                        m.nest_keep_empty(NFTA_DATA_VERDICT, |m| {
                            m.attr(NFTA_VERDICT_CODE, &code.to_be_bytes())
                        })
                    }),
            })
    }
}

/// An `nf_tables` transaction (`NFNL_MSG_BATCH_BEGIN` .. `END`); each object
/// requests an ACK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NftBatch {
    buf: Vec<u8>,
    next_seq: u32,
    acks: Vec<u32>,
}

impl NftBatch {
    /// Starts a batch whose messages are numbered from `first_seq`.
    #[must_use]
    pub fn new(first_seq: u32) -> Self {
        let mut batch = Self {
            buf: Vec::new(),
            next_seq: first_seq,
            acks: Vec::new(),
        };
        batch.control(NFNL_MSG_BATCH_BEGIN);
        batch
    }

    fn seq(&mut self) -> u32 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        seq
    }

    fn control(&mut self, kind: u16) {
        let seq = self.seq();
        let msg = Message::new(kind, NlmFlags::REQUEST)
            .seq(seq)
            .header(&nfgenmsg(NFPROTO_UNSPEC, NFNL_SUBSYS_NFTABLES))
            .finish();
        self.buf.extend_from_slice(&msg);
    }

    fn object(mut self, kind: u16, flags: NlmFlags, f: impl FnOnce(Message) -> Message) -> Self {
        let seq = self.seq();
        self.acks.push(seq);
        let msg = Message::new(
            NFNL_SUBSYS_NFTABLES << 8 | kind,
            flags | NlmFlags::REQUEST_ACK,
        )
        .seq(seq)
        .header(&nfgenmsg(NFPROTO_BRIDGE, 0))
        .with(f)
        .finish();
        self.buf.extend_from_slice(&msg);
        self
    }

    #[must_use]
    pub fn new_table(self, name: &str, flags: Option<u32>) -> Self {
        self.object(NFT_MSG_NEWTABLE, NlmFlags::CREATE, |m| {
            m.attr_str(NFTA_TABLE_NAME, name)
                .when_some(flags, |m, f| m.attr_u32_be(NFTA_TABLE_FLAGS, f))
        })
    }

    #[must_use]
    pub fn new_chain(
        self,
        table: &str,
        name: &str,
        kind: Option<&str>,
        hook: Option<NftHook>,
        policy: Option<u32>,
    ) -> Self {
        self.object(NFT_MSG_NEWCHAIN, NlmFlags::CREATE, |m| {
            m.attr_str(NFTA_CHAIN_TABLE, table)
                .attr_str(NFTA_CHAIN_NAME, name)
                .when_some(hook, |m, h| {
                    m.nest_keep_empty(NFTA_CHAIN_HOOK, |m| {
                        m.attr_u32_be(NFTA_HOOK_HOOKNUM, h.number)
                            .attr(NFTA_HOOK_PRIORITY, &h.priority.to_be_bytes())
                    })
                })
                .when_some(policy, |m, p| m.attr_u32_be(NFTA_CHAIN_POLICY, p))
                .when_some(kind, |m, k| m.attr_str(NFTA_CHAIN_TYPE, k))
        })
    }

    #[must_use]
    pub fn new_rule(self, table: &str, chain: &str, exprs: &[NftExpr]) -> Self {
        self.object(NFT_MSG_NEWRULE, NlmFlags::CREATE | NlmFlags::APPEND, |m| {
            m.attr_str(NFTA_RULE_TABLE, table)
                .attr_str(NFTA_RULE_CHAIN, chain)
                .when(!exprs.is_empty(), |m| {
                    m.nest_keep_empty(NFTA_RULE_EXPRESSIONS, |m| {
                        m.for_each(exprs, |m, e| {
                            m.nest_keep_empty(NFTA_LIST_ELEM, |m| e.encode(m))
                        })
                    })
                })
        })
    }

    /// Appends `BATCH_END`; returns the bytes, the sequence numbers to be
    /// `ACKed`, and the next free sequence number.
    #[must_use]
    pub fn finish(mut self) -> (Vec<u8>, Vec<u32>, u32) {
        self.control(NFNL_MSG_BATCH_END);
        (self.buf, self.acks, self.next_seq)
    }
}

/// `struct nfgenmsg` (`res_id` big-endian).
fn nfgenmsg(family: u8, res_id: u16) -> [u8; 4] {
    let [r0, r1] = res_id.to_be_bytes();
    [family, NFNETLINK_V0, r0, r1]
}

/// The rule matching frames received on `bridge` and sent to `mac`.
#[must_use]
pub fn drop_rule(bridge: &str, mac: MacAddr) -> Vec<NftExpr> {
    let mut ifname = bridge.as_bytes().to_vec();
    ifname.push(0);
    vec![
        NftExpr::Meta {
            key: NFT_META_BRI_IIFNAME,
            dreg: NFT_REG_1,
        },
        NftExpr::Cmp {
            sreg: NFT_REG_1,
            op: NFT_CMP_EQ,
            data: ifname,
        },
        NftExpr::Payload {
            base: NFT_PAYLOAD_LL_HEADER,
            offset: 0,
            len: 6,
            dreg: NFT_REG_1,
        },
        NftExpr::Cmp {
            sreg: NFT_REG_1,
            op: NFT_CMP_EQ,
            data: mac.to_vec(),
        },
        NftExpr::Verdict(NF_DROP),
    ]
}

/// Batch creating the owner-flagged bridge `table` with an accepting
/// prerouting filter `chain`.
#[must_use]
pub fn build_create_drop_table(first_seq: u32, table: &str, chain: &str) -> NftBatch {
    let hook = NftHook {
        number: NF_BR_PRE_ROUTING,
        priority: NF_BR_PRI_NAT_DST_BRIDGED,
    };
    NftBatch::new(first_seq)
        .new_table(table, Some(NFT_TABLE_F_OWNER))
        .new_chain(table, chain, Some("filter"), Some(hook), Some(NF_ACCEPT))
}

/// Batch appending a drop rule for frames to `mac` received on `bridge`.
#[must_use]
pub fn build_add_drop(
    first_seq: u32,
    table: &str,
    chain: &str,
    bridge: &str,
    mac: MacAddr,
) -> NftBatch {
    NftBatch::new(first_seq).new_rule(table, chain, &drop_rule(bridge, mac))
}

/// A bridge table owned by this handle's socket: the kernel deletes the
/// table, and every rule in it, when the handle is dropped.
#[derive(Debug)]
pub struct NftDropTable {
    socket: Socket,
    table: String,
    chain: String,
    next_seq: u32,
}

impl NftDropTable {
    /// Creates `table` (family bridge) with base chain `chain`.
    pub fn new(table: &str, chain: &str) -> Result<Self> {
        let mut this = Self {
            socket: Socket::new(NETLINK_NETFILTER)?,
            table: table.to_owned(),
            chain: chain.to_owned(),
            next_seq: 1,
        };
        let batch = build_create_drop_table(this.next_seq, table, chain);
        this.commit(batch)?;
        Ok(this)
    }

    fn commit(&mut self, batch: NftBatch) -> Result<()> {
        let (bytes, acks, next_seq) = batch.finish();
        self.next_seq = next_seq;
        self.socket.request_batch(&bytes, &acks)
    }

    /// Drops frames received on `bridge` whose destination is `mac`.
    pub fn add_drop(&mut self, bridge: &str, mac: MacAddr) -> Result<()> {
        let batch = build_add_drop(self.next_seq, &self.table, &self.chain, bridge, mac);
        self.commit(batch)
    }
}

impl AsFd for NftDropTable {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl AsRawFd for NftDropTable {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}
