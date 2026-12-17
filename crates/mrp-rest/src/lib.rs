// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! The read-only REST status API of mrpd, sans I/O: HTTP request parsing, routing over
//! a borrowed controller, and JSON rendering with the Swift daemon's fields.

#![allow(
    clippy::doc_markdown,
    reason = "802.1Q and Swift names (MaxFrameSize, JSONEncoder, ...) are prose, not code"
)]

pub mod http;
mod mmrp;
mod mrp;
mod msrp;
mod mvrp;

use std::time::Duration;

use serde::Serialize;

use ::mrp::mmrp::MmrpBridge;
use ::mrp::model::{Port, PortId};
use ::mrp::msrp::MsrpBridge;
use ::mrp::mvrp::MvrpBridge;
use ::mrp::{Eui48, MrpController};

pub use http::{ParseError, Parsed, Request, Response, Status, parse_request};

/// The bridge capabilities a full MRP controller needs.
pub trait RestBridge: MvrpBridge + MmrpBridge + MsrpBridge {}

impl<B: MvrpBridge + MmrpBridge + MsrpBridge> RestBridge for B {}

/// Answers one request from the controller's state; `now` is the controller's clock.
#[must_use]
pub fn handle<B: RestBridge>(
    request: &Request<'_>,
    controller: &MrpController<B>,
    now: Duration,
) -> Response {
    // FlyingFox routed GET only; anything else fell through to 404
    if request.method != "GET" {
        return Response::empty(Status::NotFound);
    }
    let Some(segments) = http::path_segments(request.target) else {
        return Response::empty(Status::NotFound);
    };
    let raw: Vec<&str> = segments.iter().map(String::as_str).collect();
    let folded: Vec<String> = segments.iter().map(|s| s.to_ascii_lowercase()).collect();
    let key: Vec<&str> = folded.iter().map(String::as_str).collect();
    let path = Path {
        key: &key,
        raw: &raw,
    };
    let cx = Cx { controller, now };
    match route(&cx, path) {
        Some(Ok(body)) => Response::json(body),
        Some(Err(_)) => Response::empty(Status::InternalServerError),
        None => Response::empty(Status::NotFound),
    }
}

fn route<B: RestBridge>(cx: &Cx<'_, B>, path: Path<'_>) -> Option<Body> {
    match path.key {
        ["api", "device", "api_version"] => Some(json("0.0.0")),
        ["api", "avb", "mrp", ..] => mrp::route(cx, path.skip(3)?),
        ["api", "avb", "mvrp", ..] => mvrp::route(cx, path.skip(3)?),
        ["api", "avb", "mmrp", ..] => mmrp::route(cx, path.skip(3)?),
        ["api", "avb", "msrp", ..] => msrp::route(cx, path.skip(3)?),
        _ => None,
    }
}

/// Path segments as sent, and ASCII lower-cased so literals in `key` patterns match
/// without case; names, numbers and IDs are read from `raw`.
#[derive(Debug, Clone, Copy)]
struct Path<'p> {
    key: &'p [&'p str],
    raw: &'p [&'p str],
}

impl<'p> Path<'p> {
    /// Segment `index` as sent.
    fn arg(self, index: usize) -> Option<&'p str> {
        self.raw.get(index).copied()
    }

    /// The path after its first `count` segments.
    fn skip(self, count: usize) -> Option<Self> {
        Some(Self {
            key: self.key.get(count..)?,
            raw: self.raw.get(count..)?,
        })
    }
}

/// What a handler reads: the controller and the clock its deadlines use.
struct Cx<'a, B> {
    controller: &'a MrpController<B>,
    now: Duration,
}

impl<'a, B: RestBridge> Cx<'a, B> {
    /// A port by number or name, as Swift's `_getPortByStringID` matched it.
    fn port(&self, id: &str) -> Option<&Port> {
        self.controller
            .ports()
            .values()
            .find(|port| port.id.to_string() == id || port.name == id)
    }

    fn port_name(&self, id: PortId) -> &'a str {
        self.controller
            .port(id)
            .map_or("", |port| port.name.as_str())
    }
}

/// A rendered JSON document, or why it could not be rendered.
type Body = serde_json::Result<Vec<u8>>;

fn json<T: Serialize + ?Sized>(value: &T) -> Body {
    serde_json::to_vec_pretty(value)
}

/// An application's status: its ports.
#[derive(Debug, Serialize)]
struct Ports<T> {
    port: Vec<T>,
}

/// Swift's `_stringToMacAddress`: six colon-separated two-digit hex octets.
fn parse_mac(s: &str) -> Option<Eui48> {
    let mut octets = [0u8; 6];
    let mut parts = s.split(':').filter(|part| !part.is_empty());
    for octet in &mut octets {
        let part = parts.next()?;
        if part.len() != 2 {
            return None;
        }
        *octet = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(Eui48(octets))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_addresses_parse_as_swift_did() {
        assert_eq!(
            parse_mac("91:e0:F0:00:fe:01"),
            Some(Eui48([0x91, 0xE0, 0xF0, 0x00, 0xFE, 0x01]))
        );
        for bad in [
            "91:e0:f0:00:fe",
            "91:e0:f0:00:fe:01:02",
            "91-e0-f0-00-fe-01",
            "9:e0:f0:00:fe:01",
            "zz:e0:f0:00:fe:01",
            "",
        ] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }
}
