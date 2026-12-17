// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! OpenSRP mrp-linux: the Linux platform under the sans-IO MRP core.
//!
//! [`LinuxBridge`] implements the core's bridge traits over rtnetlink, devlink and
//! nf_tables (`netlink`), `AF_PACKET` sockets, ethtool ioctls, mstpd (`mstp`) and ptp4l
//! (`pmc`); [`EventLoop`] drives the controller from one epoll thread. Nothing above this
//! crate sees a Linux type.

#![allow(
    clippy::doc_markdown,
    reason = "kernel and 802.1Q names (asCapable, meanLinkDelay, ...) are prose, not code"
)]

mod avb;
mod bridge;
mod config;
mod error;
mod ethtool;
mod event_loop;
#[cfg(test)]
mod netns_tests;
mod packet;
mod poller;
mod ports;
mod ptp;
#[cfg(feature = "rest-api")]
mod rest;
mod stp;
mod sys;

pub use avb::{
    IngressPlan, LegacyQueues, MarvellAvbMode, MarvellAvbPortConfig, flower_drop_priority,
    flower_regen_priority, ieee_priority_map, ingress_dcb_apps, legacy_queues, mqprio,
    plan_ingress, sr_class_priority_map, traffic_class,
};
pub use bridge::{LinuxBridge, MsrpEvent, PlatformEvent, Received};
pub use config::{FilteringType, LinuxBridgeConfig};
pub use error::{Error, Result};
pub use event_loop::{Controller, EventLoop, epoll_timeout, monotonic_now};
pub use poller::{Poller, Token};
#[cfg(feature = "rest-api")]
pub use rest::{
    ACCEPT_PAUSE, LINGER_TIMEOUT, MAX_CONNECTIONS, MAX_REQUEST_SIZE, REQUEST_TIMEOUT,
    RESPONSE_TIMEOUT, RestServer,
};
