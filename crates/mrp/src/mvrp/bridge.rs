// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use crate::base::types::Vlan;
use crate::model::{Bridge, Port};

/// VLAN registration entries (11.2).
pub trait MvrpBridge: Bridge {
    /// Dynamic entries reflect peer registrations; static ones are administrative (8.8.2).
    ///
    /// # Errors
    /// For example a full FDB (11.2.3.2.2).
    fn register_vlan(
        &mut self,
        vlan: Vlan,
        port: &Port,
        is_static: bool,
    ) -> Result<(), Self::Error>;

    /// # Errors
    /// The platform's error.
    fn deregister_vlan(&mut self, vlan: Vlan, port: &Port) -> Result<(), Self::Error>;

    /// 11.2.5: removes learned filtering entries for a port and VID.
    ///
    /// # Errors
    /// The platform's error.
    fn flush_dynamic_fdb(&mut self, vlan: Vlan, port: &Port) -> Result<(), Self::Error>;
}
