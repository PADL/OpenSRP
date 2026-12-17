// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The MVRP service primitives (11.2.3.3) and platform notifications, as operations on
//! the application; each runs the indications it causes before returning.

use super::{MvrpApplication, MvrpBridge};
use crate::base::types::{MAP_BASE_SPANNING_TREE_CONTEXT as BASE, Vlan};
use crate::model::{Context, MrpApplication, MrpError, MrpResult, PortId};

impl MrpApplication<MvrpApplication> {
    /// ES_REGISTER_VLAN_MEMBER: MAD_Join.request on every port.
    ///
    /// # Errors
    /// A participant error.
    pub fn register_vlan_member<B: MvrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        vlan: Vlan,
    ) -> MrpResult<()> {
        self.join(cx, BASE, None, &vlan, false)
    }

    /// ES_DEREGISTER_VLAN_MEMBER: MAD_Leave.request on every port.
    ///
    /// # Errors
    /// A participant error.
    pub fn deregister_vlan_member<B: MvrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        vlan: Vlan,
    ) -> MrpResult<()> {
        self.leave(cx, BASE, &vlan)
    }

    /// A port's static VLAN membership changed; the port must already be updated.
    ///
    /// # Errors
    /// `PortNotFound`.
    pub fn vlan_registration_changed<B: MvrpBridge, P>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        port: PortId,
    ) -> MrpResult<()> {
        self.with(cx, |participants, logic, cx| {
            let ports = cx.env.ports;
            let port = ports.get(&port).ok_or(MrpError::PortNotFound)?;
            logic.update_static_vlans(participants, &mut cx.env, port);
            Ok(())
        })
    }
}
