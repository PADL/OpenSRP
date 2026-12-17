// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! `/api/avb/mrp`: the controller's ports (Swift MRPHandler).

use ::mrp::model::Port as MrpPort;
use serde::Serialize;

use crate::{Body, Cx, Ports, RestBridge, json, matches};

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

pub(crate) fn route<B: RestBridge>(cx: &Cx<'_, B>, path: &[&str]) -> Option<Body> {
    let is = |pattern: &[&str]| matches(path, pattern);
    if path.is_empty() {
        return Some(json(&Ports { port: ports(cx) }));
    }
    if is(&["port"]) {
        return Some(json(&ports(cx)));
    }
    let port = cx.port(path.get(1)?)?;
    if is(&["port", "*"]) {
        Some(json(&Port::new(cx, port)))
    } else if is(&["port", "*", "leave_time"]) {
        Some(json(&leave_time(cx)))
    } else if is(&["port", "*", "port_number"]) {
        Some(json(&port.id.0))
    } else {
        None
    }
}
