// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::ops::RangeInclusive;

use log::debug;

use crate::base::cursor::Cursor;
use crate::base::error::Result;
use crate::base::eui48::Eui48;
use crate::base::types::{AttributeSubtype, AttributeType, MapContextIdentifier, ProtocolVersion};
use crate::base::value::ApplicationCodec;
use crate::model::{
    AdministrativeControl, Application, ApplicationHooks, Context, Indication, MrpError, MrpResult,
    ParticipantSet, Port, PortId, PortLabel, Propagation, StpPortState, context_ports,
    is_forwarding,
};

use super::attributes::{Mmrp, MmrpValue};
use super::bridge::{MmrpBridge, MmrpRegistrationFlags};

/// MMRP (10.12): group MAC and service requirement registrations.
#[derive(Debug, Clone, Copy, Default)]
pub struct MmrpApplication;

impl ApplicationCodec for MmrpApplication {
    type Value = MmrpValue;

    fn name(&self) -> &'static str {
        Mmrp.name()
    }

    fn group_address(&self) -> Eui48 {
        Mmrp.group_address()
    }

    fn ether_type(&self) -> u16 {
        Mmrp.ether_type()
    }

    fn protocol_version(&self) -> ProtocolVersion {
        Mmrp.protocol_version()
    }

    fn has_attribute_list_length(&self) -> bool {
        Mmrp.has_attribute_list_length()
    }

    fn valid_attribute_types(&self) -> RangeInclusive<AttributeType> {
        Mmrp.valid_attribute_types()
    }

    fn has_attribute_subtype(&self, attribute_type: AttributeType) -> bool {
        Mmrp.has_attribute_subtype(attribute_type)
    }

    fn make_null_value(&self, attribute_type: AttributeType) -> Result<MmrpValue> {
        Mmrp.make_null_value(attribute_type)
    }

    fn deserialize(
        &self,
        attribute_type: AttributeType,
        input: &mut Cursor<'_>,
    ) -> Result<MmrpValue> {
        Mmrp.deserialize(attribute_type, input)
    }
}

impl Application for MmrpApplication {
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
        _participants: &ParticipantSet<MmrpValue>,
        _port: &Port,
        _subtype: Option<AttributeSubtype>,
        _value: &MmrpValue,
    ) -> bool {
        true
    }
}

impl<B: MmrpBridge, P> ApplicationHooks<B, P> for MmrpApplication {
    fn on_context_added(
        &mut self,
        _participants: &mut ParticipantSet<MmrpValue>,
        _cx: &mut Context<'_, B, P>,
        _context: MapContextIdentifier,
        _ports: &[PortId],
    ) -> MrpResult<()> {
        Ok(())
    }

    fn on_context_updated(
        &mut self,
        _participants: &mut ParticipantSet<MmrpValue>,
        _cx: &mut Context<'_, B, P>,
        _context: MapContextIdentifier,
        _ports: &[PortId],
    ) -> MrpResult<()> {
        Ok(())
    }

    fn on_context_removed(
        &mut self,
        _participants: &mut ParticipantSet<MmrpValue>,
        _cx: &mut Context<'_, B, P>,
        _context: MapContextIdentifier,
        _ports: &[PortId],
    ) -> MrpResult<()> {
        Ok(())
    }

    /// 10.12.2.3: the context's ports forward the registered address.
    fn on_join_indication(
        &mut self,
        _participants: &mut ParticipantSet<MmrpValue>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<MmrpValue>,
    ) -> MrpResult<Propagation> {
        let ports = context_ports(cx.env.ports, indication.context);
        match indication.value {
            MmrpValue::Mac(mac) => {
                debug!(
                    "MMRP: join indication from {} address {mac} source {}",
                    PortLabel(cx.env.ports, indication.port),
                    indication.source
                );
                cx.bridge
                    .register_mac(mac, None, MmrpRegistrationFlags::empty(), &ports);
            }
            MmrpValue::ServiceRequirement(requirement) => {
                cx.bridge
                    .register_service_requirement(requirement, &ports)
                    .map_err(MrpError::bridge)?;
            }
        }
        Ok(Propagation::Propagate)
    }

    /// 10.12.2.4: the context's ports stop forwarding the address.
    fn on_leave_indication(
        &mut self,
        _participants: &mut ParticipantSet<MmrpValue>,
        cx: &mut Context<'_, B, P>,
        indication: &Indication<MmrpValue>,
    ) -> MrpResult<Propagation> {
        let ports = context_ports(cx.env.ports, indication.context);
        match indication.value {
            MmrpValue::Mac(mac) => {
                debug!(
                    "MMRP: leave indication from {} address {mac} source {}",
                    PortLabel(cx.env.ports, indication.port),
                    indication.source
                );
                cx.bridge.deregister_mac(mac, None, &ports);
            }
            MmrpValue::ServiceRequirement(requirement) => {
                let _ = cx
                    .bridge
                    .deregister_service_requirement(requirement, &ports);
            }
        }
        Ok(Propagation::Propagate)
    }

    fn forwarding_state_changed(
        &mut self,
        participants: &mut ParticipantSet<MmrpValue>,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        state: Option<StpPortState>,
        context: MapContextIdentifier,
    ) -> MrpResult<()> {
        participants.forwarding_state_change(self, &mut cx.env, context, port, is_forwarding(state))
    }

    fn indications_drained(
        &mut self,
        _participants: &mut ParticipantSet<MmrpValue>,
        _cx: &mut Context<'_, B, P>,
    ) {
    }

    fn periodic(
        &mut self,
        participants: &mut ParticipantSet<MmrpValue>,
        cx: &mut Context<'_, B, P>,
    ) -> MrpResult<()> {
        participants.periodic(self, &mut cx.env, None);
        Ok(())
    }

    fn shutdown(
        &mut self,
        _participants: &mut ParticipantSet<MmrpValue>,
        _cx: &mut Context<'_, B, P>,
    ) {
    }
}
