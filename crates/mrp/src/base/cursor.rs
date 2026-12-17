// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use super::error::{CodecError, Result};
use super::eui48::Eui48;

/// Bounds-checked big-endian reader over a borrowed byte slice.
///
/// Every `read_*` and `peek_*` fails with `Truncated` when too few octets remain.
#[derive(Debug, Clone, Copy)]
pub struct Cursor<'a> {
    rest: &'a [u8],
}

#[allow(
    clippy::missing_errors_doc,
    reason = "the only error, Truncated, is documented on the type"
)]
impl<'a> Cursor<'a> {
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    /// Octets not yet consumed.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.rest.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    #[must_use]
    pub fn as_slice(&self) -> &'a [u8] {
        self.rest
    }

    pub fn read_bytes(&mut self, count: usize) -> Result<&'a [u8]> {
        let (head, rest) = self
            .rest
            .split_at_checked(count)
            .ok_or(CodecError::Truncated)?;
        self.rest = rest;
        Ok(head)
    }

    pub fn skip(&mut self, count: usize) -> Result<()> {
        self.read_bytes(count).map(drop)
    }

    pub fn read_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (head, rest) = self
            .rest
            .split_first_chunk::<N>()
            .ok_or(CodecError::Truncated)?;
        self.rest = rest;
        Ok(*head)
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        let [v] = self.read_array()?;
        Ok(v)
    }

    pub fn read_u16(&mut self) -> Result<u16> {
        self.read_array().map(u16::from_be_bytes)
    }

    pub fn read_u32(&mut self) -> Result<u32> {
        self.read_array().map(u32::from_be_bytes)
    }

    pub fn read_u64(&mut self) -> Result<u64> {
        self.read_array().map(u64::from_be_bytes)
    }

    pub fn read_eui48(&mut self) -> Result<Eui48> {
        self.read_array().map(Eui48)
    }

    /// Reads a big-endian u16 without consuming it.
    pub fn peek_u16(&self) -> Result<u16> {
        let mut peek = *self;
        peek.read_u16()
    }
}
