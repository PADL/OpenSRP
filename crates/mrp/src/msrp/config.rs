// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::BTreeMap;

use crate::base::types::Vlan;

use super::bridge::SrClassQueues;
use super::types::{SR_PVID, SrClassId};

/// MSRP protocol and policy options. How a platform realises them (queue disciplines, filter
/// mechanisms) is configured on the platform, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent policy switches, as on the command line"
)]
pub struct MsrpConfig {
    /// Treat every port as AVB capable.
    pub force_avb_capable: bool,
    /// Program the SR class egress queues on each AVB port.
    pub configure_egress_queues: bool,
    /// Program the SR class ingress priority mapping on each AVB port.
    pub configure_ingress_queues: bool,
    /// Do not treat a port that is not asCapable as an SR domain boundary.
    pub ignore_as_capable: bool,
    /// Withhold Talker declarations from ports without an MMRP registration (35.2.4.3.4).
    pub talker_pruning: bool,
    /// Registrar leaves immediately on rLv! (ProAV Bridge 9.2).
    pub leave_immediate: bool,
    /// Disable 802.3x PAUSE on AVB ports at setup (802.1BA 6.4).
    pub disable_flow_control: bool,
    /// Also reserve a stream's destination on the bound Talker's ingress port.
    pub ingress_admission: bool,
    /// Restrict the SR classes on each port to reserved streams.
    pub admission_filtering: bool,
    /// Ports with a registered Listener before admission fails; 0 is unlimited.
    pub max_fan_in_ports: usize,
    /// SRclassVID declared in Domain attributes (35.2.2.9.4).
    pub sr_pvid: Vlan,
    /// The lowest SR class declared; every class from it to A is supported.
    pub max_sr_class: SrClassId,
    /// Explicit SR class to transmit queue assignments, overriding the derived ones.
    pub queues: SrClassQueues,
    /// Percent of the link reservable per SR class (34.3).
    pub delta_bandwidths: BTreeMap<SrClassId, u32>,
    /// Talker streams registered across all ports; 0 is unlimited (ProAV Bridge 9.3).
    pub max_talker_attributes: usize,
}

impl Default for MsrpConfig {
    fn default() -> Self {
        Self {
            force_avb_capable: false,
            configure_egress_queues: false,
            configure_ingress_queues: false,
            ignore_as_capable: false,
            talker_pruning: false,
            leave_immediate: true,
            disable_flow_control: true,
            ingress_admission: false,
            admission_filtering: false,
            max_fan_in_ports: 0,
            sr_pvid: SR_PVID,
            max_sr_class: SrClassId::B,
            queues: SrClassQueues::new(),
            delta_bandwidths: [(SrClassId::A, 75), (SrClassId::B, 0)].into(),
            max_talker_attributes: 150,
        }
    }
}

/// Four-queue layout, used when the transmit queue count is unknown.
const DEFAULT_QUEUES: [(SrClassId, u32); 2] = [(SrClassId::B, 3), (SrClassId::A, 4)];

impl MsrpConfig {
    /// The supported SR classes, lowest first (B then A by default).
    #[must_use]
    pub fn sr_classes(&self) -> Vec<SrClassId> {
        (u8::from(self.max_sr_class)..=u8::from(SrClassId::A))
            .filter_map(|id| SrClassId::try_from(id).ok())
            .collect()
    }

    /// SR classes take the highest queues (Table 8-5): with n queues A is n, B is n - 1.
    #[must_use]
    pub fn sr_class_queues(&self, tx_queue_count: Option<u32>) -> SrClassQueues {
        let mut queues: SrClassQueues = match tx_queue_count {
            Some(n) if n > 2 => [(SrClassId::A, n), (SrClassId::B, n - 1)].into(),
            _ => DEFAULT_QUEUES.into(),
        };
        queues.extend(&self.queues);
        queues
    }

    /// Percent of the link reservable for a class.
    #[must_use]
    pub fn delta_bandwidth(&self, sr_class_id: SrClassId) -> u32 {
        self.delta_bandwidths
            .get(&sr_class_id)
            .copied()
            .unwrap_or_default()
    }
}
