// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Netlink message builder and borrowing message/attribute parsers.

use crate::error::{Error, Result};
use bitflags::bitflags;

pub const NLMSG_HDRLEN: usize = 16;
pub const NLA_HDRLEN: usize = 4;
pub const NLMSG_NOOP: u16 = 1;
pub const NLMSG_ERROR: u16 = 2;
pub const NLMSG_DONE: u16 = 3;
pub const NLA_F_NESTED: u16 = 1 << 15;
pub const NLA_F_NET_BYTEORDER: u16 = 1 << 14;
pub const NLA_TYPE_MASK: u16 = !(NLA_F_NESTED | NLA_F_NET_BYTEORDER);
pub const NLMSGERR_ATTR_MSG: u16 = 1;

bitflags! {
    /// `nlmsghdr.nlmsg_flags`; several names share bits, as in the UAPI.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct NlmFlags: u16 {
        const REQUEST = 0x01;
        const MULTI = 0x02;
        const ACK = 0x04;
        const ECHO = 0x08;
        const DUMP_INTR = 0x10;
        const DUMP_FILTERED = 0x20;
        const ROOT = 0x100;
        const MATCH = 0x200;
        const DUMP = 0x300;
        const REPLACE = 0x100;
        const EXCL = 0x200;
        const CREATE = 0x400;
        const APPEND = 0x800;
        const BULK = 0x200;
        const CAPPED = 0x100;
        const ACK_TLVS = 0x200;
    }
}

impl NlmFlags {
    /// libnl's "add or update" (`NLM_F_CREATE | NLM_F_REPLACE`).
    pub const ADD_OR_UPDATE: Self = Self::CREATE.union(Self::REPLACE);
    /// `NLM_F_REQUEST | NLM_F_ACK`, which libnl adds to every request it sends.
    pub const REQUEST_ACK: Self = Self::REQUEST.union(Self::ACK);
}

pub(crate) const fn align(len: usize) -> usize {
    (len + 3) & !3
}

/// The offset of the extended-ACK TLVs after a `nlmsgerr` echoing `orig_len` octets.
fn ack_tlv_offset(orig_len: usize) -> Option<usize> {
    orig_len.checked_add(3).map(|l| l & !3)?.checked_add(4)
}

/// Checks that each message's `nlmsg_len` fits; a message [`Message`] poisoned fails here.
pub(crate) fn check_lengths(mut buf: &[u8]) -> Result<()> {
    while !buf.is_empty() {
        let len = read_u32(buf, 0).map_or(0, |l| l as usize);
        if len < NLMSG_HDRLEN || len > buf.len() {
            return Err(Error::InvalidArgument("message length"));
        }
        buf = buf.get(align(len)..).unwrap_or_default();
    }
    Ok(())
}

/// A netlink message under construction, after libnl (empty nests are dropped);
/// an attribute over 65535 octets poisons it, so the sockets refuse to send it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    buf: Vec<u8>,
    overlong: bool,
}

impl Message {
    /// Starts a message with zero sequence number and port id.
    #[must_use]
    pub fn new(kind: u16, flags: NlmFlags) -> Self {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&0u32.to_ne_bytes());
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(&flags.bits().to_ne_bytes());
        buf.extend_from_slice(&[0; 8]);
        Self {
            buf,
            overlong: false,
        }
    }

    fn wire_len(&mut self, len: usize) -> [u8; 2] {
        let len = u16::try_from(len).unwrap_or_else(|_| {
            self.overlong = true;
            0
        });
        len.to_ne_bytes()
    }

    fn pad(&mut self) {
        self.buf.resize(align(self.buf.len()), 0);
    }

    /// Sets `nlmsg_seq`.
    #[must_use]
    pub fn seq(mut self, seq: u32) -> Self {
        self.buf[8..12].copy_from_slice(&seq.to_ne_bytes());
        self
    }

    /// Appends a fixed family header, zero-padded to 4 bytes.
    #[must_use]
    pub fn header(mut self, bytes: &[u8]) -> Self {
        self.buf.extend_from_slice(bytes);
        self.pad();
        self
    }

    /// Appends raw bytes without trailing padding (libnl `NL_DONTPAD`).
    #[must_use]
    pub fn raw_unpadded(mut self, bytes: &[u8]) -> Self {
        self.buf.extend_from_slice(bytes);
        self
    }

    /// Appends attribute `kind` with `data` as payload.
    #[must_use]
    pub fn attr(mut self, kind: u16, data: &[u8]) -> Self {
        self.pad();
        let len = self.wire_len(NLA_HDRLEN + data.len());
        self.buf.extend_from_slice(&len);
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(data);
        self.pad();
        self
    }

    #[must_use]
    pub fn attr_u8(self, kind: u16, value: u8) -> Self {
        self.attr(kind, &[value])
    }

    #[must_use]
    pub fn attr_u16(self, kind: u16, value: u16) -> Self {
        self.attr(kind, &value.to_ne_bytes())
    }

    #[must_use]
    pub fn attr_u32(self, kind: u16, value: u32) -> Self {
        self.attr(kind, &value.to_ne_bytes())
    }

    /// A big-endian u32, as `nf_tables` expects.
    #[must_use]
    pub fn attr_u32_be(self, kind: u16, value: u32) -> Self {
        self.attr(kind, &value.to_be_bytes())
    }

    /// A NUL-terminated string.
    #[must_use]
    pub fn attr_str(self, kind: u16, value: &str) -> Self {
        let mut data = Vec::with_capacity(value.len() + 1);
        data.extend_from_slice(value.as_bytes());
        data.push(0);
        self.attr(kind, &data)
    }

    /// A nested attribute, removed again if `f` adds nothing (libnl).
    #[must_use]
    pub fn nest(self, kind: u16, f: impl FnOnce(Self) -> Self) -> Self {
        self.nest_impl(kind, false, f)
    }

    /// A nested attribute that is kept even when empty (libmnl).
    #[must_use]
    pub fn nest_keep_empty(self, kind: u16, f: impl FnOnce(Self) -> Self) -> Self {
        self.nest_impl(kind, true, f)
    }

    fn nest_impl(mut self, kind: u16, keep_empty: bool, f: impl FnOnce(Self) -> Self) -> Self {
        self.pad();
        let start = self.buf.len();
        self = self.attr(kind | NLA_F_NESTED, &[]);
        self = f(self);
        self.pad();
        let len = self.buf.len() - start;
        if len == NLA_HDRLEN && !keep_empty {
            self.buf.truncate(start);
        } else {
            let len = self.wire_len(len);
            self.buf[start..start + 2].copy_from_slice(&len);
        }
        self
    }

    /// Applies `f`, for parts built elsewhere.
    #[must_use]
    pub fn with(self, f: impl FnOnce(Self) -> Self) -> Self {
        f(self)
    }

    /// Applies `f` only if `cond` holds.
    #[must_use]
    pub fn when(self, cond: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if cond { f(self) } else { self }
    }

    /// Applies `f` to the value of `opt`, if any.
    #[must_use]
    pub fn when_some<T>(self, opt: Option<T>, f: impl FnOnce(Self, T) -> Self) -> Self {
        match opt {
            Some(v) => f(self, v),
            None => self,
        }
    }

    /// Applies `f` for each item, for repeated attributes.
    #[must_use]
    pub fn for_each<T>(
        self,
        items: impl IntoIterator<Item = T>,
        f: impl Fn(Self, T) -> Self,
    ) -> Self {
        items.into_iter().fold(self, f)
    }

    /// Writes `nlmsg_len` (0 if poisoned) and returns the encoded message.
    #[must_use]
    pub fn finish(mut self) -> Vec<u8> {
        let len = u32::try_from(self.buf.len()).unwrap_or(0);
        let len = if self.overlong { 0 } else { len };
        self.buf[..4].copy_from_slice(&len.to_ne_bytes());
        self.buf
    }
}

/// Overwrites the sequence number and port id of an encoded message.
pub(crate) fn stamp(buf: &mut [u8], seq: u32, pid: u32) {
    if let Some(hdr) = buf.get_mut(8..16) {
        hdr[..4].copy_from_slice(&seq.to_ne_bytes());
        hdr[4..].copy_from_slice(&pid.to_ne_bytes());
    }
}

pub(crate) fn read<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..)?.first_chunk::<N>().copied()
}

pub(crate) fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    read(data, offset).map(u16::from_ne_bytes)
}

pub(crate) fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    read(data, offset).map(u32::from_ne_bytes)
}

pub(crate) fn read_i32(data: &[u8], offset: usize) -> Option<i32> {
    read(data, offset).map(i32::from_ne_bytes)
}

/// One decoded netlink message, borrowing its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NlMsg<'a> {
    pub kind: u16,
    pub flags: NlmFlags,
    pub seq: u32,
    pub pid: u32,
    pub payload: &'a [u8],
}

impl<'a> NlMsg<'a> {
    /// Attributes following a family header of `header_len` bytes.
    #[must_use]
    pub fn attrs(&self, header_len: usize) -> Attrs<'a> {
        Attrs::new(self.payload.get(align(header_len)..).unwrap_or_default())
    }

    /// For `NLMSG_ERROR`: the positive errno (0 for an ACK) and any
    /// extended-ACK message.
    pub fn error(&self) -> Result<(i32, Option<String>)> {
        let code = read_i32(self.payload, 0).ok_or(Error::Malformed("nlmsgerr"))?;
        let mut text = None;
        if self.flags.contains(NlmFlags::ACK_TLVS) {
            let orig_len = if self.flags.contains(NlmFlags::CAPPED) {
                NLMSG_HDRLEN
            } else {
                read_u32(self.payload, 4).map_or(NLMSG_HDRLEN, |l| l as usize)
            };
            // an echoed length past the payload, or past usize, just has no TLVs
            let tlvs = ack_tlv_offset(orig_len)
                .and_then(|offset| self.payload.get(offset..))
                .unwrap_or_default();
            text = Attrs::new(tlvs)
                .map_while(Result::ok)
                .find(|a| a.kind() == NLMSGERR_ATTR_MSG)
                .and_then(|a| a.str().ok().map(str::to_owned));
        }
        Ok((code.saturating_neg(), text))
    }
}

/// Iterator over the netlink messages in a datagram; yields one error and
/// stops at a malformed header.
#[derive(Debug, Clone)]
pub struct Messages<'a> {
    buf: &'a [u8],
}

impl<'a> Messages<'a> {
    #[must_use]
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }
}

impl<'a> Iterator for Messages<'a> {
    type Item = Result<NlMsg<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.buf.is_empty() {
            return None;
        }
        let buf = std::mem::take(&mut self.buf);
        let (Some(len), Some(kind), Some(flags), Some(seq), Some(pid)) = (
            read_u32(buf, 0),
            read_u16(buf, 4),
            read_u16(buf, 6),
            read_u32(buf, 8),
            read_u32(buf, 12),
        ) else {
            return Some(Err(Error::Malformed("message header")));
        };
        let len = len as usize;
        let Some(payload) = buf.get(NLMSG_HDRLEN..len) else {
            return Some(Err(Error::Malformed("message length")));
        };
        self.buf = buf.get(align(len)..).unwrap_or_default();
        Some(Ok(NlMsg {
            kind,
            flags: NlmFlags::from_bits_retain(flags),
            seq,
            pid,
            payload,
        }))
    }
}

/// One attribute, borrowing its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr<'a> {
    raw_kind: u16,
    data: &'a [u8],
}

impl<'a> Attr<'a> {
    /// The attribute type without the nested/byte-order flag bits.
    #[must_use]
    pub fn kind(&self) -> u16 {
        self.raw_kind & NLA_TYPE_MASK
    }

    #[must_use]
    pub fn is_nested(&self) -> bool {
        self.raw_kind & NLA_F_NESTED != 0
    }

    #[must_use]
    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    fn fixed<const N: usize>(&self) -> Result<[u8; N]> {
        read(self.data, 0).ok_or(Error::Malformed("attribute payload"))
    }

    pub fn u8(&self) -> Result<u8> {
        self.fixed::<1>().map(|[b]| b)
    }

    pub fn u16(&self) -> Result<u16> {
        self.fixed().map(u16::from_ne_bytes)
    }

    pub fn u32(&self) -> Result<u32> {
        self.fixed().map(u32::from_ne_bytes)
    }

    /// A string attribute, up to its first NUL.
    pub fn str(&self) -> Result<&'a str> {
        let end = self
            .data
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.data.len());
        std::str::from_utf8(&self.data[..end]).map_err(|_| Error::Malformed("string attribute"))
    }

    /// The attributes nested in this one.
    #[must_use]
    pub fn nested(&self) -> Attrs<'a> {
        Attrs::new(self.data)
    }
}

/// Iterator over a run of attributes; yields one error and stops at a
/// malformed attribute header.
#[derive(Debug, Clone)]
pub struct Attrs<'a> {
    buf: &'a [u8],
}

impl<'a> Attrs<'a> {
    #[must_use]
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }
}

impl<'a> Iterator for Attrs<'a> {
    type Item = Result<Attr<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.buf.is_empty() {
            return None;
        }
        let buf = std::mem::take(&mut self.buf);
        let (Some(len), Some(raw_kind)) = (read_u16(buf, 0), read_u16(buf, 2)) else {
            return Some(Err(Error::Malformed("attribute header")));
        };
        let len = usize::from(len);
        let Some(data) = buf.get(NLA_HDRLEN..len) else {
            return Some(Err(Error::Malformed("attribute length")));
        };
        self.buf = buf.get(align(len)..).unwrap_or_default();
        Some(Ok(Attr { raw_kind, data }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_nest_is_dropped_and_kept() {
        let m = Message::new(16, NlmFlags::REQUEST).nest(2, |m| m).finish();
        assert_eq!(m.len(), NLMSG_HDRLEN);
        let m = Message::new(16, NlmFlags::REQUEST)
            .nest_keep_empty(2, |m| m)
            .finish();
        assert_eq!(&m[16..], &[4, 0, 2, 0x80]);
    }

    #[test]
    fn unpadded_payload_then_attr_is_aligned() {
        let m = Message::new(1, NlmFlags::empty())
            .nest(2, |m| m.raw_unpadded(&[1, 2, 3]).attr_u8(5, 9))
            .finish();
        // nest hdr 4 + 3 bytes + 1 pad + attr 8 = 16
        assert_eq!(
            &m[16..],
            &[16, 0, 2, 0x80, 1, 2, 3, 0, 5, 0, 5, 0, 9, 0, 0, 0]
        );
    }

    #[test]
    fn parsers_never_panic_on_garbage() {
        let mut seed = 0x1234_5678u32;
        for len in 0..200 {
            let buf: Vec<u8> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    seed.to_be_bytes()[1]
                })
                .collect();
            for m in Messages::new(&buf).flatten() {
                let _ = m.error();
                for a in m.attrs(4).flatten() {
                    let _ = (a.u8(), a.u16(), a.u32(), a.str());
                    let _ = a.nested().count();
                }
            }
            let _ = Attrs::new(&buf).count();
        }
    }

    #[test]
    fn truncated_message_reports_error() {
        let m = Message::new(16, NlmFlags::REQUEST).attr_u32(1, 7).finish();
        let r: Vec<_> = Messages::new(&m[..m.len() - 1]).collect();
        assert!(matches!(r.as_slice(), [Err(Error::Malformed(_))]));
        let r: Vec<_> = Attrs::new(&[8, 0, 1, 0, 1]).collect();
        assert!(matches!(r.as_slice(), [Err(Error::Malformed(_))]));
        assert!(Attrs::new(&[2, 0, 1, 0]).next().unwrap().is_err());
    }

    #[test]
    fn overlong_attributes_poison_the_message() {
        let big = vec![0; 70_000];
        let ok = Message::new(16, NlmFlags::REQUEST)
            .attr(1, &big[..100])
            .finish();
        assert!(check_lengths(&ok).is_ok());
        let m = Message::new(16, NlmFlags::REQUEST).attr(1, &big).finish();
        assert!(matches!(check_lengths(&m), Err(Error::InvalidArgument(_))));
        let m = Message::new(16, NlmFlags::REQUEST)
            .nest(2, |m| m.attr(1, &big[..40_000]).attr(1, &big[..40_000]))
            .finish();
        assert!(check_lengths(&m).is_err());
        // a poisoned message inside a batch fails the whole batch
        let batch = [ok.clone(), m, ok].concat();
        assert!(check_lengths(&batch).is_err());
    }

    #[test]
    fn ack_offset_arithmetic_is_checked() {
        assert_eq!(ack_tlv_offset(16), Some(20));
        assert_eq!(ack_tlv_offset(17), Some(24));
        assert_eq!(ack_tlv_offset(usize::MAX - 2), None);
        assert_eq!(ack_tlv_offset(usize::MAX - 3), None);
        // an echoed length past the payload just has no TLVs
        let mut payload = (-1i32).to_ne_bytes().to_vec();
        payload.extend_from_slice(&u32::MAX.to_ne_bytes());
        let ack = Message::new(NLMSG_ERROR, NlmFlags::ACK_TLVS)
            .header(&payload)
            .finish();
        let msg = Messages::new(&ack).next().unwrap().unwrap();
        assert_eq!(msg.error().unwrap(), (1, None));
    }

    #[test]
    fn error_with_extack_message() {
        let mut payload = (-22i32).to_ne_bytes().to_vec();
        let orig = Message::new(16, NlmFlags::REQUEST).finish();
        payload.extend_from_slice(&orig);
        let ack = Message::new(NLMSG_ERROR, NlmFlags::CAPPED | NlmFlags::ACK_TLVS)
            .header(&payload)
            .attr_str(NLMSGERR_ATTR_MSG, "bad vid")
            .finish();
        let msg = Messages::new(&ack).next().unwrap().unwrap();
        assert_eq!(msg.error().unwrap(), (22, Some("bad vid".to_owned())));
    }
}
