// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Synchronous netlink for mrpd (rtnetlink, devlink, `nf_tables`); each request
//! has a pure `build_*` encoder, so encodings can be checked without a kernel.

#![allow(
    clippy::missing_errors_doc,
    reason = "fallible calls fail only with a kernel errno or socket error, see `Error`"
)]

mod error;
pub mod genl;
pub mod msg;
pub mod nftables;
pub mod rtnl;
pub mod socket;
mod sys;
mod types;

pub use error::{Error, Result};
pub use genl::{Devlink, DevlinkParamCmode, DevlinkPort};
pub use msg::{Attr, Attrs, Message, Messages, NlMsg, NlmFlags};
pub use nftables::NftDropTable;
pub use rtnl::bridge::{BridgeVlan, BridgeVlanFlags, MdbState, VlanDb};
pub use rtnl::dcb::{Dcb, DcbApp};
pub use rtnl::link::{BridgePortState, Link};
pub use rtnl::tc::{Cbs, Mqprio, MqprioMode, MqprioShaper, Qdisc};
pub use rtnl::{Notification, RtnlNotifier, RtnlSocket};
pub use socket::{NotifySocket, Reply, Socket};
pub use types::{IfIndex, MacAddr, TcHandle, Vid};

#[cfg(test)]
mod tests;
