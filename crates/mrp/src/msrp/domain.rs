// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! SRP domain declaration and boundary derivation (35.2.1.4, 35.2.2.9).

use std::collections::BTreeSet;

use log::{debug, error, info, warn};

use crate::base::event::EventSource;
use crate::base::types::{MAP_BASE_SPANNING_TREE_CONTEXT, Vlan};
use crate::model::{
    AttributeFilter, Context, Env, MrpError, MrpResult, Participant, ParticipantSet, PortId,
};

use super::application::MsrpApplication;
use super::attributes::MsrpAttributeType;
use super::attributes::{MsrpDomain, MsrpValue};
use super::bridge::MsrpBridge;
use super::display::PortName;
use super::port_state::MsrpPortState;
use super::types::{SrClassId, SrClassPriority};

const BASE: crate::base::types::MapContextIdentifier = MAP_BASE_SPANNING_TREE_CONTEXT;

fn domain_type() -> u8 {
    MsrpAttributeType::Domain.into()
}

/// The peer Domain priorities registered on a port for a class.
fn registered_domain_priorities(
    participant: &Participant<MsrpValue>,
    sr_class_id: SrClassId,
) -> BTreeSet<SrClassPriority> {
    let filter = AttributeFilter::Index(u64::from(u8::from(sr_class_id)));
    participant
        .registered(domain_type(), &filter)
        .filter_map(|attribute| match attribute.value() {
            MsrpValue::Domain(domain) => Some(domain.sr_class_priority),
            _ => None,
        })
        .collect()
}

/// Whether a port is an SRP domain boundary port for a class, derived live from its own
/// status and the peer Domain registrations; None while undetermined (no Domain seen).
#[must_use]
pub fn srp_domain_boundary(
    participant: &Participant<MsrpValue>,
    state: &MsrpPortState,
    sr_class_id: SrClassId,
    ignore_as_capable: bool,
    is_end_station: bool,
) -> Option<bool> {
    // own status first: not AVB capable (802.1BA 6.4), PFC (34.5), not asCapable (35.2.1)
    if !state.enabled {
        return Some(true);
    }
    let local = state.sr_class_priority_map.get(&sr_class_id).copied();
    if local.is_some_and(|priority| state.pfc_enabled_priorities.contains(&priority)) {
        return Some(true);
    }
    if !ignore_as_capable && state.as_capable == Some(false) {
        return Some(true);
    }
    let seen = state.domain_seen.then_some(true);
    let registered = registered_domain_priorities(participant, sr_class_id);
    // 35.2.1.4 h.3: the class is not supported here
    let Some(local) = local else {
        return seen;
    };
    if is_end_station {
        // 35.2.2.9: an end station adopts its neighbour's priority
        return if registered.contains(&local) {
            Some(false)
        } else {
            seen
        };
    }
    // h.1: no registration for the class; h.2: a different priority registered
    if registered.is_empty() {
        return seen;
    }
    Some(registered.iter().any(|priority| *priority != local))
}

/// The SR class sets a port's admission filtering is configured with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct PortFiltering {
    /// in-domain classes whose unreserved frames are dropped (802.1BA 6)
    pub filter: BTreeSet<SrClassId>,
    /// boundary classes whose priority is regenerated (802.1BA Table 6-5)
    pub regenerate: BTreeSet<SrClassId>,
}

impl MsrpApplication {
    /// The boundary state of a port for a class, as admission sees it.
    #[must_use]
    pub fn srp_domain_boundary(
        &self,
        participants: &ParticipantSet<MsrpValue>,
        port: PortId,
        sr_class_id: SrClassId,
        is_end_station: bool,
    ) -> Option<bool> {
        let participant = participants.get(BASE, port)?;
        let state = self.port_states.get(&port)?;
        srp_domain_boundary(
            participant,
            state,
            sr_class_id,
            self.config.ignore_as_capable,
            is_end_station,
        )
    }

    fn port_filtering(
        &self,
        participants: &ParticipantSet<MsrpValue>,
        port: PortId,
        is_end_station: bool,
    ) -> PortFiltering {
        let mut filtering = PortFiltering::default();
        let Some(state) = self.port_states.get(&port) else {
            return filtering;
        };
        for sr_class_id in self.config.sr_classes() {
            if !state.sr_class_priority_map.contains_key(&sr_class_id) {
                continue;
            }
            match self.srp_domain_boundary(participants, port, sr_class_id, is_end_station) {
                Some(false) => filtering.filter.insert(sr_class_id),
                Some(true) => filtering.regenerate.insert(sr_class_id),
                None => false,
            };
        }
        filtering
    }

    /// (Re)applies a port's admission filtering when its class sets changed.
    pub(crate) fn apply_port_filtering<B: MsrpBridge, P>(
        &mut self,
        participants: &ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        port: PortId,
    ) {
        // a removed port's filtering was reset; a late Domain Leave must not restore it
        if !self.config.admission_filtering
            || self.shut_down
            || !self.port_states.contains_key(&port)
        {
            return;
        }
        let Some(bridge_port) = cx.env.ports.get(&port) else {
            return;
        };
        let filtering = self.port_filtering(participants, port, cx.env.is_end_station());
        if self.filtering_applied.get(&port) == Some(&filtering) {
            return;
        }
        match cx.bridge.configure_sr_class_filtering(
            bridge_port,
            self.config.ingress_admission,
            &filtering.filter,
            &filtering.regenerate,
        ) {
            Ok(()) => {
                self.filtering_applied.insert(port, filtering);
            }
            Err(e) => error!("MSRP: failed to set admission control on port {bridge_port}: {e}"),
        }
    }

    /// Declares the port's Domain for each supported class, only where the value changed.
    pub(crate) fn declare_domains(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        port: PortId,
    ) -> MrpResult<()> {
        if participants.get(BASE, port).is_none() {
            return Err(MrpError::ParticipantNotFound);
        }
        for sr_class_id in self.config.sr_classes() {
            self.declare_domain(participants, env, port, sr_class_id)?;
        }
        Ok(())
    }

    fn declare_domain(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        port: PortId,
        sr_class_id: SrClassId,
    ) -> MrpResult<()> {
        let sr_pvid = self.config.sr_pvid;
        let state = self
            .port_states
            .get_mut(&port)
            .ok_or(MrpError::PortNotFound)?;
        let Some(domain) = state.domain(sr_class_id, sr_pvid) else {
            let name = PortName(env.ports, port);
            warn!("MSRP: {name} not declaring a class {sr_class_id} domain: no priority");
            return Ok(());
        };
        let previous = state.declared_domains.insert(sr_class_id, domain);
        if previous == Some(domain) {
            return Ok(());
        }
        // join() keys on identity, so withdraw a superseded value first (35.2.4)
        if let Some(previous) = previous {
            let _ = participants.leave(
                &*self,
                env,
                BASE,
                port,
                &MsrpValue::Domain(previous),
                EventSource::Application,
            );
        }
        info!(
            "MSRP: {} declaring domain {domain}",
            PortName(env.ports, port)
        );
        participants.join(
            &*self,
            env,
            BASE,
            port,
            None,
            &MsrpValue::Domain(domain),
            true,
            EventSource::Application,
        )
    }

    /// A peer Domain registered on a port (35.2.2.9, 35.2.1.4 h).
    pub(crate) fn domain_joined<B: MsrpBridge, P>(
        &mut self,
        participants: &mut ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        domain: MsrpDomain,
    ) -> MrpResult<()> {
        if cx.env.is_end_station() {
            // 35.2.2.9.3/.4: an end station adopts its neighbour's priority and VID
            let state = self
                .port_states
                .get_mut(&port)
                .ok_or(MrpError::PortNotFound)?;
            state.domain_seen = true;
            state
                .sr_class_priority_map
                .insert(domain.sr_class_id, domain.sr_class_priority);
            state
                .sr_class_vids
                .insert(domain.sr_class_id, Vlan(domain.sr_class_vid));
        } else {
            // a point-to-point peer re-declares a changed priority without a Leave
            if cx.env.ports.get(&port).is_some_and(|p| p.is_point_to_point) {
                self.supersede_stale_domains(participants, &mut cx.env, port, domain.sr_class_id);
            }
            self.port_states
                .get_mut(&port)
                .ok_or(MrpError::PortNotFound)?
                .domain_seen = true;
            self.apply_port_filtering(participants, cx, port);
        }
        // the boundary is now derivable: re-plan streams failed or bridged for it
        self.force_update_active_streams(participants);
        Ok(())
    }

    /// A peer Domain withdrawn; the boundary is derived live, so only filtering changes.
    pub(crate) fn domain_left<B: MsrpBridge, P>(
        &mut self,
        participants: &ParticipantSet<MsrpValue>,
        cx: &mut Context<'_, B, P>,
        port: PortId,
    ) {
        if !cx.env.is_end_station() {
            self.apply_port_filtering(participants, cx, port);
        }
    }

    /// Keeps only the newest registered Domain for a class, so two in-flight priorities
    /// cannot supersede each other.
    fn supersede_stale_domains(
        &self,
        participants: &mut ParticipantSet<MsrpValue>,
        env: &mut Env<'_>,
        port: PortId,
        sr_class_id: SrClassId,
    ) {
        let Some(participant) = participants.get(BASE, port) else {
            return;
        };
        let filter = AttributeFilter::Index(u64::from(u8::from(sr_class_id)));
        let Some(newest) = participant.newest_registered_value(domain_type(), &filter) else {
            return;
        };
        let stale: Vec<MsrpValue> = participant
            .registered(domain_type(), &filter)
            .map(|attribute| *attribute.value())
            .filter(|value| *value != newest)
            .collect();
        for value in stale {
            debug!(
                "MSRP: superseding stale {value} on {}",
                PortName(env.ports, port)
            );
            let _ = participants.deregister(self, env, BASE, port, &value, EventSource::Peer);
        }
    }
}
