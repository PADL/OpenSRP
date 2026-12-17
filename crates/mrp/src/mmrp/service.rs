// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The MMRP service primitives (10.12.2), as operations on the application; each runs
//! the indications it causes before returning.

use super::{MmrpApplication, MmrpBridge, MmrpServiceRequirement, MmrpValue};
use crate::base::eui48::Eui48;
use crate::base::types::MAP_BASE_SPANNING_TREE_CONTEXT as BASE;
use crate::model::{Context, MrpApplication, MrpResult};

impl MrpApplication<MmrpApplication> {
    /// REGISTER_MAC_ADDRESS (10.12.2.1): declares a group MAC on every port.
    ///
    /// # Errors
    /// A participant error.
    pub fn register_mac_address<B: MmrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        mac: Eui48,
    ) -> MrpResult<()> {
        self.join(cx, BASE, None, &MmrpValue::Mac(mac), false)
    }

    /// DEREGISTER_MAC_ADDRESS (10.12.2.2).
    ///
    /// # Errors
    /// A participant error.
    pub fn deregister_mac_address<B: MmrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        mac: Eui48,
    ) -> MrpResult<()> {
        self.leave(cx, BASE, &MmrpValue::Mac(mac))
    }

    /// REGISTER_SERVICE_REQUIREMENT (10.12.2.3).
    ///
    /// # Errors
    /// A participant error.
    pub fn register_service_requirement<B: MmrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        requirement: MmrpServiceRequirement,
    ) -> MrpResult<()> {
        self.join(
            cx,
            BASE,
            None,
            &MmrpValue::ServiceRequirement(requirement),
            false,
        )
    }

    /// DEREGISTER_SERVICE_REQUIREMENT (10.12.2.4).
    ///
    /// # Errors
    /// A participant error.
    pub fn deregister_service_requirement<B: MmrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        requirement: MmrpServiceRequirement,
    ) -> MrpResult<()> {
        self.leave(cx, BASE, &MmrpValue::ServiceRequirement(requirement))
    }
}
