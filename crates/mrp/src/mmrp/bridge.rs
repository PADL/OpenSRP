// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::BTreeSet;

use bitflags::bitflags;

use crate::base::eui48::Eui48;
use crate::base::types::Vlan;
use crate::model::{Bridge, Port, PortId};

use super::MmrpServiceRequirement;

bitflags! {
    /// Per-registration hints for MAC address registrations.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct MmrpRegistrationFlags: u32 {
        /// An SR stream destination: install as a dynamic reservation.
        const DYNAMIC_RESERVATION = 1 << 0;
    }
}

/// MAC address registration entries (10.12).
pub trait MmrpBridge: Bridge {
    /// Returns the ports actually programmed.
    fn register_mac(
        &mut self,
        mac: Eui48,
        vlan: Option<Vlan>,
        flags: MmrpRegistrationFlags,
        ports: &[&Port],
    ) -> BTreeSet<PortId>;

    /// Returns the ports actually deprogrammed.
    fn deregister_mac(
        &mut self,
        mac: Eui48,
        vlan: Option<Vlan>,
        ports: &[&Port],
    ) -> BTreeSet<PortId>;

    /// # Errors
    /// The platform's error.
    fn register_service_requirement(
        &mut self,
        requirement: MmrpServiceRequirement,
        ports: &[&Port],
    ) -> Result<(), Self::Error>;

    /// # Errors
    /// The platform's error.
    fn deregister_service_requirement(
        &mut self,
        requirement: MmrpServiceRequirement,
        ports: &[&Port],
    ) -> Result<(), Self::Error>;
}
