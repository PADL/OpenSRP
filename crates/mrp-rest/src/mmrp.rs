// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! `/api/avb/mmrp`: MAC attributes per port (Swift MMRPHandler).

use ::mrp::MAP_BASE_SPANNING_TREE_CONTEXT as BASE;
use ::mrp::mmrp::{MmrpAttributeType, MmrpValue};
use ::mrp::model::{AttributeFilter, Participant};
use serde::Serialize;

use crate::{Body, Cx, Path, Ports, RestBridge, json, parse_mac};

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

pub(crate) fn route<B: RestBridge>(cx: &Cx<'_, B>, path: Path<'_>) -> Option<Body> {
    let app = cx.controller.mmrp()?;
    let ports = || -> Vec<Port<'_>> {
        app.participants
            .in_context(BASE)
            .map(|participant| Port::new(cx, participant))
            .collect()
    };
    match path.key {
        [] => Some(json(&Ports { port: ports() })),
        ["port"] => Some(json(&ports())),
        ["port", _, rest @ ..] => {
            let port = cx.port(path.arg(1)?)?;
            let participant = app.participants.get(BASE, port.id)?;
            match rest {
                [] => Some(json(&Port::new(cx, participant))),
                ["enabled"] => Some(json(&true)),
                ["port_number"] => Some(json(&port.id.0)),
                ["mac"] => Some(json(&macs(participant).collect::<Vec<_>>())),
                ["mac", _, rest @ ..] => {
                    let wanted = parse_mac(path.arg(3)?)?.to_string();
                    let mac = macs(participant).find(|mac| mac.mac == wanted)?;
                    match rest {
                        [] => Some(json(&mac)),
                        ["mac"] => Some(json(&mac.mac)),
                        ["registered"] => Some(json(&mac.registered)),
                        ["declared"] => Some(json(&mac.declared)),
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}
