// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use crate::base::eui48::Eui48;
use crate::model::PortId;

/// What MSRP may read of the other applications, supplied by the composing controller.
pub trait MsrpPeers {
    /// Whether MMRP registers `mac` on `port`; None without an MMRP participant there.
    fn mmrp_registers_mac(&self, port: PortId, mac: Eui48) -> Option<bool>;
}

/// No other applications.
impl MsrpPeers for () {
    fn mmrp_registers_mac(&self, _port: PortId, _mac: Eui48) -> Option<bool> {
        None
    }
}
