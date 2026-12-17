// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::error::Error;

use crate::base::eui48::Eui48;
use crate::base::packet::Ieee802Packet;

use super::port::Port;

/// Synchronous kernel/bridge operations needed by every MRP application.
pub trait Bridge {
    type Error: Error + Send + Sync + 'static;

    /// Transmits a frame on a port.
    ///
    /// # Errors
    /// The platform's transmit error.
    fn tx(&mut self, port: &Port, packet: &Ieee802Packet) -> Result<(), Self::Error>;

    /// Starts receiving an application's frames.
    ///
    /// # Errors
    /// The platform's error.
    fn register_group_address(&mut self, group: Eui48, ether_type: u16) -> Result<(), Self::Error>;

    /// # Errors
    /// The platform's error.
    fn deregister_group_address(
        &mut self,
        group: Eui48,
        ether_type: u16,
    ) -> Result<(), Self::Error>;

    /// MRP handles these application group addresses itself: the bridge should not also
    /// forward them (a platform without such control may ignore this).
    fn suppress_group_forwarding(&mut self, groups: &[Eui48]);
}
