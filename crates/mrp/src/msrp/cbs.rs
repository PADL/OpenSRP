// SPDX-License-Identifier: BSD-3-Clause
//
// Copyright (c) 2019, Intel Corporation
// Portions Copyright (c) 2024, PADL Software Pty Ltd
//
// Redistribution and use in source and binary forms, with or without
// modification, are permitted provided that the following conditions are met:
//
// 1. Redistributions of source code must retain the above copyright notice,
// this list of conditions and the following disclaimer.
//
// 2. Redistributions in binary form must reproduce the above copyright notice,
// this list of conditions and the following disclaimer in the documentation
// and/or other materials provided with the distribution.
//
// 3. Neither the name of the copyright holder nor the names of its
// contributors may be used to endorse or promote products derived from this
// software without specific prior written permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
// AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
// IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
// ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE
// LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
// CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
// SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
// INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
// CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
// ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
// POSSIBILITY OF SUCH DAMAGE.
//

//! Credit-based shaper arithmetic (802.1Q Annex L). Rates are in kbit/s.

use std::error::Error;
use std::fmt;

use crate::base::error::Result;

use super::types::{MsrpTspec, SrClassId};

/// Why shaper settings cannot be computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaperError {
    /// The link speed is unknown (0), or class A would take all of it.
    InvalidLinkSpeed,
}

impl fmt::Display for ShaperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLinkSpeed => f.write_str("invalid link speed"),
        }
    }
}

impl Error for ShaperError {}

// 35.2.2.8.3: an 802.3 port adds 42 octets of media-specific framing overhead
const VLAN_OVERHEAD: u32 = 4; // VLAN tag
const L2_OVERHEAD: u32 = 18; // Ethernet header + CRC
const L1_OVERHEAD: u32 = 20; // preamble + frame delimiter + interpacket gap

// saturating float-to-int
#[allow(clippy::cast_possible_truncation, reason = "f64 to i64 saturates")]
fn ceil_to_i64(v: f64) -> i64 {
    v.ceil() as i64
}

/// hiCredit and loCredit for SR class A (equations L-10 and L-12).
///
/// # Errors
/// `InvalidLinkSpeed` if the link speed is not positive.
#[allow(clippy::cast_precision_loss, reason = "rates are far below 2^52")]
pub fn calc_class_a_credits(
    idleslope_a: i64,
    sendslope_a: i64,
    link_speed: i64,
    frame_non_sr: i64,
    max_frame_size_a: u32,
) -> std::result::Result<(i64, i64), ShaperError> {
    // an unknown (0) link speed gives meaningless credits
    if link_speed <= 0 {
        return Err(ShaperError::InvalidLinkSpeed);
    }
    let hicredit = ceil_to_i64(idleslope_a as f64 * frame_non_sr as f64 / link_speed as f64);
    let locredit =
        ceil_to_i64(sendslope_a as f64 * f64::from(max_frame_size_a) / link_speed as f64);
    Ok((hicredit, locredit))
}

/// hiCredit and loCredit for SR class B.
///
/// # Errors
/// `InvalidLinkSpeed` if the link speed is not positive or equals class A's idle slope.
#[allow(clippy::cast_precision_loss, reason = "rates are far below 2^52")]
pub fn calc_class_b_credits(
    idleslope_a: i64,
    idleslope_b: i64,
    sendslope_b: i64,
    link_speed: i64,
    frame_non_sr: i64,
    max_frame_size_a: u32,
    max_frame_size_b: u32,
) -> std::result::Result<(i64, i64), ShaperError> {
    // hiCredit B also divides by (link speed - idleslope A)
    if link_speed <= 0 || link_speed == idleslope_a {
        return Err(ShaperError::InvalidLinkSpeed);
    }
    let hicredit = ceil_to_i64(
        idleslope_b as f64
            * ((frame_non_sr as f64 / (link_speed - idleslope_a) as f64)
                + (f64::from(max_frame_size_a) / link_speed as f64)),
    );
    let locredit =
        ceil_to_i64(sendslope_b as f64 * f64::from(max_frame_size_b) / link_speed as f64);
    Ok((hicredit, locredit))
}

/// Wire frame size: TSpec plus VLAN, L2 and L1 overhead, at least 68 octets before L1.
#[must_use]
pub fn calc_frame_size(tspec: MsrpTspec) -> u32 {
    // u32, not u16: MaxFrameSize near 65535 plus overhead must not overflow
    let frame_size = (u32::from(tspec.max_frame_size) + VLAN_OVERHEAD + L2_OVERHEAD).max(68);
    frame_size + L1_OVERHEAD
}

/// Returns (frame size, kbit/s); non-nominal adds one octet for clock drift.
///
/// # Errors
/// `InvalidSrClassId` for classes other than A and B.
pub fn calculate_bandwidth_used(
    sr_class_id: SrClassId,
    tspec: MsrpTspec,
    nominal_bandwidth: bool,
) -> Result<(u32, i64)> {
    let mut frame_size = calc_frame_size(tspec);
    if !nominal_bandwidth {
        frame_size += 1;
    }
    let class_measurement_interval = sr_class_id.class_measurement_interval()?;
    let max_frame_rate = f64::from(tspec.max_interval_frames)
        * (1_000_000.0 / f64::from(class_measurement_interval));
    let bandwidth_used = max_frame_rate * f64::from(frame_size) * 8.0 / 1000.0;
    Ok((frame_size, ceil_to_i64(bandwidth_used)))
}

/// (max frame size, idle slope) over one class's streams, at non-nominal bandwidth.
///
/// # Errors
/// `InvalidSrClassId` for classes other than A and B.
pub fn calc_sr_class_params(sr_class_id: SrClassId, tspecs: &[MsrpTspec]) -> Result<(u32, i64)> {
    tspecs
        .iter()
        .try_fold((0, 0), |(max_frame_size, idleslope), tspec| {
            let (frame_size, bandwidth_used) =
                calculate_bandwidth_used(sr_class_id, *tspec, false)?;
            Ok((max_frame_size.max(frame_size), idleslope + bandwidth_used))
        })
}

/// Shaper settings for one SR class queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CbsSlopes {
    pub idle_slope: i64,
    pub send_slope: i64,
    pub hi_credit: i64,
    pub lo_credit: i64,
}

impl fmt::Display for CbsSlopes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "idle {} send {} hi {} lo {}",
            self.idle_slope, self.send_slope, self.hi_credit, self.lo_credit
        )
    }
}

/// Class A and B shaper settings from each class's stream TSpecs.
///
/// # Errors
/// `InvalidLinkSpeed` for a link speed the credits cannot be computed at.
pub fn calc_cbs_slopes(
    class_a: &[MsrpTspec],
    class_b: &[MsrpTspec],
    link_speed: i64,
    frame_non_sr: i64,
) -> std::result::Result<(CbsSlopes, CbsSlopes), ShaperError> {
    let (max_frame_size_a, idleslope_a) = class_params(SrClassId::A, class_a);
    let sendslope_a = idleslope_a - link_speed;
    let (hi_a, lo_a) = calc_class_a_credits(
        idleslope_a,
        sendslope_a,
        link_speed,
        frame_non_sr,
        max_frame_size_a,
    )?;
    let (max_frame_size_b, idleslope_b) = class_params(SrClassId::B, class_b);
    let sendslope_b = idleslope_b - link_speed;
    let (hi_b, lo_b) = calc_class_b_credits(
        idleslope_a,
        idleslope_b,
        sendslope_b,
        link_speed,
        frame_non_sr,
        max_frame_size_a,
        max_frame_size_b,
    )?;
    Ok((
        CbsSlopes {
            idle_slope: idleslope_a,
            send_slope: sendslope_a,
            hi_credit: hi_a,
            lo_credit: lo_a,
        },
        CbsSlopes {
            idle_slope: idleslope_b,
            send_slope: sendslope_b,
            hi_credit: hi_b,
            lo_credit: lo_b,
        },
    ))
}

fn class_params(sr_class_id: SrClassId, tspecs: &[MsrpTspec]) -> (u32, i64) {
    // A and B always have a class measurement interval
    calc_sr_class_params(sr_class_id, tspecs).unwrap_or_default()
}
