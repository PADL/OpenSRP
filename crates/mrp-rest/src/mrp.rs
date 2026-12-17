// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! `/api/avb/mrp`: the controller's ports (Swift MRPHandler).

use ::mrp::model::Port as MrpPort;
use serde::Serialize;

use crate::{Body, Cx, Path, Ports, RestBridge, json};

/// MRPHandler.Port
#[derive(Debug, Serialize)]
struct Port<'a> {
    port_number: u32,
    port_name: &'a str,
    /// milliseconds, as Swift's `Int(leaveTime.milliseconds)`
    leave_time: u64,
}

fn leave_time<B: RestBridge>(cx: &Cx<'_, B>) -> u64 {
    let ms = cx.controller.timer_configuration().leave_time.as_millis();
    u64::try_from(ms).unwrap_or(u64::MAX)
}

impl<'a> Port<'a> {
    fn new<B: RestBridge>(cx: &Cx<'_, B>, port: &'a MrpPort) -> Self {
        Self {
            port_number: port.id.0,
            port_name: &port.name,
            leave_time: leave_time(cx),
        }
    }
}

fn ports<'a, B: RestBridge>(cx: &Cx<'a, B>) -> Vec<Port<'a>> {
    cx.controller
        .ports()
        .values()
        .map(|port| Port::new(cx, port))
        .collect()
}

pub(crate) fn route<B: RestBridge>(cx: &Cx<'_, B>, path: Path<'_>) -> Option<Body> {
    match path.key {
        [] => Some(json(&Ports { port: ports(cx) })),
        ["port"] => Some(json(&ports(cx))),
        ["port", _, rest @ ..] => {
            let port = cx.port(path.arg(1)?)?;
            match rest {
                [] => Some(json(&Port::new(cx, port))),
                ["leave_time"] => Some(json(&leave_time(cx))),
                ["port_number"] => Some(json(&port.id.0)),
                _ => None,
            }
        }
        _ => None,
    }
}
