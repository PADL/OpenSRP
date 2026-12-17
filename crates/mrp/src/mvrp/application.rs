// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use log::{debug, warn};

use crate::base::cursor::Cursor;
use crate::base::error::Result;
use crate::base::eui48::Eui48;
use crate::base::event::EventSource;
use crate::base::types::{
    AttributeSubtype, AttributeType, MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier,
    ProtocolVersion, Vlan,
};
use crate::base::value::ApplicationCodec;
use crate::model::{
    AdministrativeControl, Application, ApplicationHooks, Context, Env, Indication, IndicationKind,
    MrpError, MrpResult, ParticipantSet, Port, PortId, Propagation, StpPortState, is_forwarding,
};

use super::attributes::Mvrp;
use super::bridge::MvrpBridge;

/// MVRP (11.2): static VLANs are Registration Fixed, peer VLANs registered dynamically.
#[derive(Debug, Clone, Default)]
pub struct MvrpApplication {
    vlan_exclusions: BTreeSet<Vlan>,
    /// declare each port's PVID as a static registration (11.2.1.3)
    declare_pvid: bool,
    /// statically configured VIDs per port, Registration Fixed (8.8.2)
    static_vids: BTreeMap<PortId, BTreeSet<Vlan>>,
    /// VIDs registered for a peer this run, never promoted to static
    dynamic_vids: BTreeMap<PortId, BTreeSet<Vlan>>,
}

impl MvrpApplication {
    #[must_use]
    pub fn new(vlan_exclusions: BTreeSet<Vlan>, declare_pvid: bool) -> Self {
        Self {
            vlan_exclusions,
            declare_pvid,
            ..Self::default()
        }
    }

    /// The VIDs Registration Fixed on a port.
    #[must_use]
    pub fn static_vlans(&self, port: PortId) -> Option<&BTreeSet<Vlan>> {
        self.static_vids.get(&port)
    }

    /// The VIDs registered dynamically for peers on a port.
    #[must_use]
    pub fn dynamic_vlans(&self, port: PortId) -> Option<&BTreeSet<Vlan>> {
        self.dynamic_vids.get(&port)
    }

    /// Never add or remove a port's PVID, nor an operator-excluded VLAN.
    fn is_excluded(&self, vlan: Vlan, port: &Port) -> bool {
        self.vlan_exclusions.contains(&vlan) || port.pvid == Some(vlan.vid())
    }

    fn is_static(&self, vlan: Vlan, port: PortId) -> bool {
        self.static_vids
            .get(&port)
            .is_some_and(|vids| vids.contains(&vlan))
    }

    /// 11.2.3.1.7: a received VID 0 means the receiving port's PVID.
    fn translate_received_vid(vlan: Vlan, port: &Port) -> Option<Vlan> {
        if vlan.vid() == 0 {
            port.pvid.map(Vlan)
        } else {
            Some(vlan)
        }
    }

    /// Makes a port's static VLANs (and PVID if configured, less dynamic entries and
    /// exclusions) Registration Fixed, propagated by MAP; withdraws the rest. Idempotent.
    pub fn update_static_vlans(
        &mut self,
        participants: &mut ParticipantSet<Vlan>,
        env: &mut Env<'_>,
        port: &Port,
    ) {
        let dynamic = self.dynamic_vids.get(&port.id);
        let mut desired: BTreeSet<Vlan> = port
            .vlans
            .iter()
            .filter(|vlan| {
                !self.vlan_exclusions.contains(vlan)
                    && !port.dynamic_vlans.contains(vlan)
                    && !dynamic.is_some_and(|d| d.contains(vlan))
            })
            .copied()
            .collect();
        if self.declare_pvid
            && let Some(pvid) = port.pvid.map(Vlan)
            && !self.vlan_exclusions.contains(&pvid)
        {
            desired.insert(pvid);
        }
        let current = self.static_vids.get(&port.id).cloned().unwrap_or_default();
        let base = MAP_BASE_SPANNING_TREE_CONTEXT;
        let added: Vec<Vlan> = desired.difference(&current).copied().collect();
        for vlan in added {
            debug!("MVRP: statically registering VLAN {vlan} on {port}");
            if let Err(e) =
                participants.administratively_register(self, env, base, port.id, &vlan, false)
            {
                // not recorded as static, so a later call retries it
                debug!("MVRP: static VLAN {vlan} on {port}: {e}");
                desired.remove(&vlan);
            }
        }
        for vlan in current.difference(&desired) {
            debug!("MVRP: withdrawing static VLAN {vlan} on {port}");
            if let Err(e) = participants.administratively_deregister(self, env, base, port.id, vlan)
            {
                debug!("MVRP: static VLAN {vlan} on {port}: {e}");
            }
        }
        if desired.is_empty() {
            self.static_vids.remove(&port.id);
        } else {
            self.static_vids.insert(port.id, desired);
        }
    }
}

impl ApplicationCodec for MvrpApplication {
    type Value = Vlan;

    fn name(&self) -> &'static str {
        Mvrp.name()
    }

    fn group_address(&self) -> Eui48 {
        Mvrp.group_address()
    }

    fn ether_type(&self) -> u16 {
        Mvrp.ether_type()
    }

    fn protocol_version(&self) -> ProtocolVersion {
        Mvrp.protocol_version()
    }

    fn has_attribute_list_length(&self) -> bool {
        Mvrp.has_attribute_list_length()
    }

    fn valid_attribute_types(&self) -> RangeInclusive<AttributeType> {
        Mvrp.valid_attribute_types()
    }

    fn has_attribute_subtype(&self, attribute_type: AttributeType) -> bool {
        Mvrp.has_attribute_subtype(attribute_type)
    }

    fn make_null_value(&self, attribute_type: AttributeType) -> Result<Vlan> {
        Mvrp.make_null_value(attribute_type)
    }

    fn deserialize(&self, attribute_type: AttributeType, input: &mut Cursor<'_>) -> Result<Vlan> {
        Mvrp.deserialize(attribute_type, input)
    }
}

impl Application for MvrpApplication {
    /// Only the base spanning tree context, for now.
    fn non_base_contexts_supported(&self) -> bool {
        false
    }

    fn administrative_control(&self, _attribute_type: AttributeType) -> AdministrativeControl {
        AdministrativeControl::default()
    }

    fn registrar_leave_immediate(&self) -> bool {
        false
    }

    fn is_registration_allowed(
        &self,
        _participants: &ParticipantSet<Vlan>,
        _port: &Port,
        _subtype: Option<AttributeSubtype>,
        _value: &Vlan,
    ) -> bool {
        true
    }
}

impl<B: MvrpBridge, P> ApplicationHooks<B, P> for MvrpApplication {
    fn on_context_added(
        &mut self,
        participants: &mut ParticipantSet<Vlan>,
        cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        let table = cx.env.ports;
        let base = MAP_BASE_SPANNING_TREE_CONTEXT;
        // register each added port's static VLANs (8.8.2) and propagate them (10.3 a)
        for port in ports.iter().filter_map(|id| table.get(id)) {
            self.update_static_vlans(participants, &mut cx.env, port);
        }
        // a VLAN context on a known port needs no 10.3 d) re-propagation
        if context != base {
            return Ok(());
        }
        // 10.3 d): re-propagate the other ports' static registrations to the added ports
        let others: Vec<(PortId, Vec<Vlan>)> = self
            .static_vids
            .iter()
            .filter(|(id, _)| !ports.contains(id) && table.contains_key(id))
            .map(|(&id, vids)| (id, vids.iter().copied().collect()))
            .collect();
        for (id, vids) in others {
            for vlan in vids {
                let _ = participants.administratively_register(
                    self,
                    &mut cx.env,
                    base,
                    id,
                    &vlan,
                    false,
                );
            }
        }
        // 10.3 d) likewise for the other ports' dynamic registrations
        for &port in ports {
            if participants.get(base, port).is_none() {
                continue;
            }
            let vids: BTreeSet<Vlan> = self
                .dynamic_vids
                .iter()
                .filter(|(id, _)| **id != port)
                .flat_map(|(_, vids)| vids.iter().copied())
                .collect();
            for vlan in vids {
                let _ = participants.join(
                    self,
                    &mut cx.env,
                    base,
                    port,
                    None,
                    &vlan,
                    false,
                    EventSource::Map,
                );
            }
        }
        Ok(())
    }

    fn on_context_updated(
        &mut self,
        _participants: &mut ParticipantSet<Vlan>,
        _cx: &mut Context<'_, B, P>,
        _context: MapContextIdentifier,
        _ports: &[PortId],
    ) -> MrpResult<()> {
        Ok(())
    }

    fn on_context_removed(
        &mut self,
        _participants: &mut ParticipantSet<Vlan>,
        _cx: &mut Context<'_, B, P>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        // a VLAN leaving a port is handled by update_static_vlans; a re-added port starts afresh
        if context == MAP_BASE_SPANNING_TREE_CONTEXT {
            for port in ports {
                self.static_vids.remove(port);
                self.dynamic_vids.remove(port);
            }
        }
        Ok(())
    }

    /// 11.2.3.2: register the reception port in the Dynamic VLAN Registration Entry.
    fn on_join_indication(
        &mut self,
        participants: &mut ParticipantSet<Vlan>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<Vlan>,
    ) -> MrpResult<Propagation> {
        let IndicationKind::Join { is_new } = indication.kind else {
            return Ok(Propagation::Propagate);
        };
        let port = cx
            .env
            .ports
            .get(&indication.port)
            .ok_or(MrpError::PortNotFound)?;
        let Some(vlan) = Self::translate_received_vid(indication.value, port) else {
            return Ok(Propagation::Suppress);
        };
        if self.is_excluded(vlan, port) {
            return Ok(Propagation::Suppress);
        }
        // never demote a static VLAN to dynamic
        if self.is_static(vlan, port.id) {
            return Ok(Propagation::Propagate);
        }
        if !self.is_registration_allowed(participants, port, indication.subtype, &vlan) {
            return Ok(Propagation::Suppress);
        }
        debug!(
            "MVRP: join indication from {port} VID {vlan} is_new {is_new} source {}",
            indication.source
        );
        // 11.2.3.2.2: no room in the FDB fails the registration, unpropagated
        if let Err(e) = cx.bridge.register_vlan(vlan, port, false) {
            warn!("MVRP: VID {vlan} registration failed on {port}: {e}");
            return Ok(Propagation::Suppress);
        }
        self.dynamic_vids.entry(port.id).or_default().insert(vlan);
        // 11.2.5: a New flushes the VID's dynamic filtering entries on every context port
        if is_new {
            for participant in participants.in_context(indication.context) {
                if let Some(port) = cx.env.ports.get(&participant.port()) {
                    let _ = cx.bridge.flush_dynamic_fdb(vlan, port);
                }
            }
        }
        Ok(Propagation::Propagate)
    }

    /// 11.2.3.2: deregister the reception port, ignoring an entry that does not exist.
    fn on_leave_indication(
        &mut self,
        _participants: &mut ParticipantSet<Vlan>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<Vlan>,
    ) -> MrpResult<Propagation> {
        let port = cx
            .env
            .ports
            .get(&indication.port)
            .ok_or(MrpError::PortNotFound)?;
        let Some(vlan) = Self::translate_received_vid(indication.value, port) else {
            return Ok(Propagation::Suppress);
        };
        if self.is_excluded(vlan, port) {
            return Ok(Propagation::Suppress);
        }
        if self.is_static(vlan, port.id) {
            return Ok(Propagation::Propagate);
        }
        if !self
            .dynamic_vids
            .get_mut(&port.id)
            .is_some_and(|dynamic| dynamic.remove(&vlan))
        {
            return Ok(Propagation::Propagate);
        }
        debug!(
            "MVRP: leave indication from {port} VID {vlan} source {}",
            indication.source
        );
        cx.bridge
            .deregister_vlan(vlan, port)
            .map_err(MrpError::bridge)?;
        Ok(Propagation::Propagate)
    }

    fn forwarding_state_changed(
        &mut self,
        participants: &mut ParticipantSet<Vlan>,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        state: Option<StpPortState>,
        context: MapContextIdentifier,
    ) -> MrpResult<()> {
        participants.forwarding_state_change(self, &mut cx.env, context, port, is_forwarding(state))
    }

    fn indications_drained(
        &mut self,
        _participants: &mut ParticipantSet<Vlan>,
        _cx: &mut Context<'_, B, P>,
    ) {
    }

    fn periodic(
        &mut self,
        participants: &mut ParticipantSet<Vlan>,
        cx: &mut Context<'_, B, P>,
    ) -> MrpResult<()> {
        participants.periodic(self, &mut cx.env, None);
        Ok(())
    }

    fn shutdown(&mut self, _participants: &mut ParticipantSet<Vlan>, _cx: &mut Context<'_, B, P>) {}
}
