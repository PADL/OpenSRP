// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! `/api/avb/mmrp`: MAC attributes per port (Swift MMRPHandler).

use ::mrp::MAP_BASE_SPANNING_TREE_CONTEXT as BASE;
use ::mrp::mmrp::{MmrpAttributeType, MmrpValue};
use ::mrp::model::{AttributeFilter, Participant};
use serde::Serialize;

use crate::{Body, Cx, Ports, RestBridge, json, matches, parse_mac};

/// MMRPHandler.MAC
#[derive(Debug, Serialize)]
struct Mac {
    mac: String,
    registered: bool,
    declared: bool,
}

/// MMRPHandler.Port; `enabled` was always true.
#[derive(Debug, Serialize)]
struct Port<'a> {
    port_number: u32,
    port_name: &'a str,
    enabled: bool,
    mac: Vec<Mac>,
}

impl<'a> Port<'a> {
    fn new<B: RestBridge>(cx: &Cx<'a, B>, participant: &Participant<MmrpValue>) -> Self {
        Self {
            port_number: participant.port().0,
            port_name: cx.port_name(participant.port()),
            enabled: true,
            mac: macs(participant).collect(),
        }
    }
}

/// MAC attributes; Service Requirements are not listed.
fn macs(participant: &Participant<MmrpValue>) -> impl Iterator<Item = Mac> {
    participant
        .attributes_matching(MmrpAttributeType::Mac.into(), &AttributeFilter::Any)
        .filter_map(|attribute| match attribute.value() {
            MmrpValue::Mac(mac) => Some(Mac {
                mac: mac.to_string(),
                registered: attribute.is_registered(),
                declared: attribute.is_declared(),
            }),
            MmrpValue::ServiceRequirement(_) => None,
        })
}

pub(crate) fn route<B: RestBridge>(cx: &Cx<'_, B>, path: &[&str]) -> Option<Body> {
    let app = cx.controller.mmrp()?;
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
    } else if is(&["port", "*", "mac"]) {
        return Some(json(&macs(participant).collect::<Vec<_>>()));
    }
    if !matches(path.get(..4)?, &["port", "*", "mac", "*"]) {
        return None;
    }
    let wanted = parse_mac(path.get(3)?)?.to_string();
    let mac = macs(participant).find(|mac| mac.mac == wanted)?;
    match path.get(4..)? {
        [] => Some(json(&mac)),
        [field] if field.eq_ignore_ascii_case("mac") => Some(json(&mac.mac)),
        [field] if field.eq_ignore_ascii_case("registered") => Some(json(&mac.registered)),
        [field] if field.eq_ignore_ascii_case("declared") => Some(json(&mac.declared)),
        _ => None,
    }
}
