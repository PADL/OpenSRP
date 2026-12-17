// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! `/api/avb/mvrp`: VLAN attributes per port (Swift MVRPHandler).

use ::mrp::MAP_BASE_SPANNING_TREE_CONTEXT as BASE;
use ::mrp::model::{Attribute, AttributeFilter, Participant};
use ::mrp::mvrp::{MVRP_VID_ATTRIBUTE_TYPE, MvrpValue};
use serde::Serialize;

use crate::{Body, Cx, Ports, RestBridge, json, matches};

/// MVRPHandler.VLAN
#[derive(Debug, Serialize)]
struct Vlan {
    vid: u16,
    registered: bool,
    declared: bool,
}

impl From<&Attribute<MvrpValue>> for Vlan {
    fn from(attribute: &Attribute<MvrpValue>) -> Self {
        Self {
            vid: attribute.value().vid(),
            registered: attribute.is_registered(),
            declared: attribute.is_declared(),
        }
    }
}

/// MVRPHandler.Port; `enabled` was always true.
#[derive(Debug, Serialize)]
struct Port<'a> {
    port_number: u32,
    port_name: &'a str,
    enabled: bool,
    vlan: Vec<Vlan>,
}

impl<'a> Port<'a> {
    fn new<B: RestBridge>(cx: &Cx<'a, B>, participant: &Participant<MvrpValue>) -> Self {
        Self {
            port_number: participant.port().0,
            port_name: cx.port_name(participant.port()),
            enabled: true,
            vlan: vlans(participant).collect(),
        }
    }
}

fn vlans(participant: &Participant<MvrpValue>) -> impl Iterator<Item = Vlan> {
    participant
        .attributes_matching(MVRP_VID_ATTRIBUTE_TYPE, &AttributeFilter::Any)
        .map(Vlan::from)
}

pub(crate) fn route<B: RestBridge>(cx: &Cx<'_, B>, path: &[&str]) -> Option<Body> {
    let app = cx.controller.mvrp()?;
    let is = |pattern: &[&str]| matches(path, pattern);
    let ports = || -> Vec<Port<'_>> {
        app.participants
            .in_context(BASE)
            .map(|participant| Port::new(cx, participant))
            .collect()
    };
    if path.is_empty() {
        return Some(json(&Ports { port: ports() }));
    }
    if is(&["port"]) {
        return Some(json(&ports()));
    }
    let port = cx.port(path.get(1)?)?;
    let participant = app.participants.get(BASE, port.id)?;
    if is(&["port", "*"]) {
        return Some(json(&Port::new(cx, participant)));
    } else if is(&["port", "*", "enabled"]) {
        return Some(json(&true));
    } else if is(&["port", "*", "port_number"]) {
        return Some(json(&port.id.0));
    } else if is(&["port", "*", "vlan"]) {
        return Some(json(&vlans(participant).collect::<Vec<_>>()));
    }
    if !matches(path.get(..4)?, &["port", "*", "vlan", "*"]) {
        return None;
    }
    let vid: u16 = path.get(3)?.parse().ok()?;
    let vlan = vlans(participant).find(|vlan| vlan.vid == vid)?;
    match path.get(4..)? {
        [] => Some(json(&vlan)),
        [field] if field.eq_ignore_ascii_case("vid") => Some(json(&vlan.vid)),
        [field] if field.eq_ignore_ascii_case("registered") => Some(json(&vlan.registered)),
        [field] if field.eq_ignore_ascii_case("declared") => Some(json(&vlan.declared)),
        _ => None,
    }
}
