// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Platform-only configuration: everything mrpd passes to Linux but not to MRP.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

/// Per-port AVB admission-control mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FilteringType {
    /// mv88e6xxx per-port AVB mode via the devlink `avb_cfg` port parameter.
    Marvell,
    /// clsact + flower drop and priority-regeneration rules.
    TcFlower,
}

impl FilteringType {
    pub const ALL: [Self; 2] = [Self::Marvell, Self::TcFlower];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Marvell => "marvell",
            Self::TcFlower => "tcflower",
        }
    }
}

impl fmt::Display for FilteringType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FilteringType {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        Self::ALL.into_iter().find(|t| t.as_str() == s).ok_or(())
    }
}

/// How the Linux platform is set up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxBridgeConfig {
    /// The bridge master interface, e.g. `br0`.
    pub bridge_name: String,
    /// Major number of the mqprio root qdisc the SR classes use.
    pub qdisc_handle: u16,
    pub filtering: Option<FilteringType>,
    /// None selects pmc's default socket for the effective uid.
    pub pmc_uds_path: Option<PathBuf>,
    pub pmc_transport_specific: u8,
    /// Ports with no frame I/O (MRP also ignores them).
    pub port_exclusions: BTreeSet<String>,
    /// Ports that are virtual links to an end station on this host: MRP runs on them, but
    /// they have no queues, shaper, filtering or gPTP port of their own.
    pub internal_ports: BTreeSet<String>,
    /// Install the nftables drop for MVRP/MMRP group addresses.
    pub configure_nft_drop: bool,
    /// Cadence of the mstpd port-role poll once mstpd has answered.
    pub stp_poll_interval: Duration,
}

impl LinuxBridgeConfig {
    pub const DEFAULT_QDISC_HANDLE: u16 = 0x9000;

    #[must_use]
    pub fn new(bridge_name: impl Into<String>) -> Self {
        Self {
            bridge_name: bridge_name.into(),
            qdisc_handle: Self::DEFAULT_QDISC_HANDLE,
            filtering: None,
            pmc_uds_path: None,
            pmc_transport_specific: pmc::DEFAULT_TRANSPORT_SPECIFIC,
            port_exclusions: BTreeSet::new(),
            internal_ports: BTreeSet::new(),
            configure_nft_drop: true,
            stp_poll_interval: Duration::from_secs(1),
        }
    }
}
