// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Bounds-checked big-endian reader and writer helpers for the wire codec.

use crate::Error;

pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

macro_rules! read_be {
    ($name:ident, $ty:ty) => {
        pub(crate) fn $name(&mut self) -> Result<$ty, Error> {
            let bytes = self.array::<{ core::mem::size_of::<$ty>() }>()?;
            Ok(<$ty>::from_be_bytes(bytes))
        }
    };
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub(crate) fn bytes(&mut self, count: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(count).ok_or(Error::MessageTruncated)?;
        let slice = self.buf.get(self.pos..end).ok_or(Error::MessageTruncated)?;
        self.pos = end;
        Ok(slice)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.bytes(N)?
            .try_into()
            .map_err(|_| Error::MessageTruncated)
    }

    pub(crate) fn skip(&mut self, count: usize) -> Result<(), Error> {
        self.bytes(count).map(|_| ())
    }

    /// Reads a byte and converts it into a wire enum.
    pub(crate) fn enum_u8<T: TryFrom<u8, Error = Error>>(&mut self) -> Result<T, Error> {
        T::try_from(self.u8()?)
    }

    pub(crate) fn enum_u16<T: TryFrom<u16, Error = Error>>(&mut self) -> Result<T, Error> {
        T::try_from(self.u16()?)
    }

    read_be!(u8, u8);
    read_be!(i8, i8);
    read_be!(u16, u16);
    read_be!(i16, i16);
    read_be!(u32, u32);
    read_be!(i32, i32);
    read_be!(u64, u64);
    read_be!(i64, i64);

    // linuxptp converts its statistics counters to little-endian on every host
    pub(crate) fn u64_le(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.array::<8>()?))
    }
}

pub(crate) trait Writer {
    fn put_u8(&mut self, v: u8);
    fn put_i8(&mut self, v: i8);
    fn put_u16(&mut self, v: u16);
    fn put_i16(&mut self, v: i16);
    fn put_u32(&mut self, v: u32);
    fn put_i32(&mut self, v: i32);
    fn put_u64(&mut self, v: u64);
    fn put_i64(&mut self, v: i64);
    fn put_u64_le(&mut self, v: u64);
    fn put_bytes(&mut self, v: &[u8]);
}

impl Writer for Vec<u8> {
    fn put_u8(&mut self, v: u8) {
        self.push(v);
    }
    fn put_i8(&mut self, v: i8) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn put_u16(&mut self, v: u16) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn put_i16(&mut self, v: i16) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn put_u32(&mut self, v: u32) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn put_i32(&mut self, v: i32) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn put_u64(&mut self, v: u64) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn put_i64(&mut self, v: i64) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn put_u64_le(&mut self, v: u64) {
        self.extend_from_slice(&v.to_le_bytes());
    }
    fn put_bytes(&mut self, v: &[u8]) {
        self.extend_from_slice(v);
    }
}

/// A fixed wire layout read from and written to a byte stream.
pub(crate) trait Wire: Sized {
    fn read(r: &mut Reader) -> Result<Self, Error>;
    fn write(&self, w: &mut Vec<u8>) -> Result<(), Error>;
}

/// Adds the public `parse`/`serialize` pair to a `Wire` type.
macro_rules! public_wire {
    ($($ty:ty),+ $(,)?) => {$(
        impl $ty {
            /// Parses the type from the start of `bytes`; trailing bytes are ignored.
            pub fn parse(bytes: &[u8]) -> Result<Self, crate::Error> {
                <Self as crate::codec::Wire>::read(&mut crate::codec::Reader::new(bytes))
            }

            pub fn serialize(&self, out: &mut Vec<u8>) -> Result<(), crate::Error> {
                <Self as crate::codec::Wire>::write(self, out)
            }
        }
    )+};
}
pub(crate) use public_wire;
