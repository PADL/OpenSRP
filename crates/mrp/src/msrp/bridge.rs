// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use crate::base::packet::Pcp;
use crate::model::{Bridge, Port, PortId};

use super::cbs::CbsSlopes;
use super::types::{MsrpDataFrameParameters, MsrpSystemId, SrClassId, SrClassPriority};

/// The priority each SR class uses on a port (35.2.2.9.3).
pub type SrClassPriorityMap = BTreeMap<SrClassId, SrClassPriority>;

/// The transmit queue (1-based traffic class) serving each SR class.
pub type SrClassQueues = BTreeMap<SrClassId, u32>;

/// The SR class priorities a bridge configures by default: A at CA, B at EE.
#[must_use]
pub fn default_sr_class_priority_map() -> SrClassPriorityMap {
    [(SrClassId::A, Pcp::Ca), (SrClassId::B, Pcp::Ee)].into()
}

/// Which side of the bridge a stream reservation entry serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReservationRole {
    /// A Listener's egress port: forward the stream there (35.2.4.4.2).
    Egress,
    /// The bound Talker's ingress port: admit the stream only from it.
    IngressAdmission,
}

/// Why a port's worst-case per-hop latency (35.2.2.8.6) is unavailable.
#[derive(Debug)]
pub enum PortLatencyError<E> {
    /// Time synchronisation has not measured the link yet; a provisional value is used.
    NotReady,
    Failed(E),
}

impl<E: fmt::Display> fmt::Display for PortLatencyError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotReady => f.write_str("link delay not yet measured"),
            Self::Failed(e) => write!(f, "{e}"),
        }
    }
}

impl<E: Error + 'static> Error for PortLatencyError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::NotReady => None,
            Self::Failed(e) => Some(e),
        }
    }
}

/// What MSRP needs of a bridge (802.1Q 34-35, 802.1BA 6). Queries answer from the
/// platform's cache without blocking; the platform reports changes to the controller.
#[allow(
    clippy::missing_errors_doc,
    reason = "errors are the platform's own and are logged by MSRP"
)]
pub trait MsrpBridge: Bridge {
    /// Drops unreserved frames of the in-domain `filter` classes and regenerates the priority of
    /// the boundary `regenerate` classes (802.1BA 6, Table 6-5).
    fn configure_sr_class_filtering(
        &mut self,
        port: &Port,
        // admit a reserved stream only from its ingress admission entry's port
        require_ingress_reservation: bool,
        filter: &BTreeSet<SrClassId>,
        regenerate: &BTreeSet<SrClassId>,
    ) -> Result<(), Self::Error>;

    fn unconfigure_sr_class_filtering(&mut self, port: &Port) -> Result<(), Self::Error>;

    /// Assigns the SR class priorities to their transmit queues (34.5, Table 8-5).
    fn configure_egress_queues(
        &mut self,
        port: &Port,
        priorities: &SrClassPriorityMap,
        queues: &SrClassQueues,
        force_avb_capable: bool,
    ) -> Result<(), Self::Error>;

    fn unconfigure_egress_queues(&mut self, port: &Port) -> Result<(), Self::Error>;

    /// Maps received SR class priorities to their traffic classes.
    fn configure_ingress_queues(
        &mut self,
        port: &Port,
        priorities: &SrClassPriorityMap,
        queues: &SrClassQueues,
        force_avb_capable: bool,
    ) -> Result<(), Self::Error>;

    /// Takes the same arguments as the configuration it undoes.
    fn unconfigure_ingress_queues(
        &mut self,
        port: &Port,
        priorities: &SrClassPriorityMap,
        queues: &SrClassQueues,
        force_avb_capable: bool,
    ) -> Result<(), Self::Error>;

    /// Sets the credit-based shaper of a queue (34.3, Annex L); all-zero slopes remove it.
    fn set_credit_based_shaper(
        &mut self,
        port: &Port,
        queue: u32,
        slopes: &CbsSlopes,
    ) -> Result<(), Self::Error>;

    /// Installs a stream's destination as a reservation entry on ports, returning those
    /// actually programmed.
    fn reserve_stream(
        &mut self,
        destination: &MsrpDataFrameParameters,
        role: ReservationRole,
        ports: &[&Port],
    ) -> BTreeSet<PortId>;

    fn release_stream(&mut self, destination: &MsrpDataFrameParameters, ports: &[&Port]);

    /// 802.3 clause 31 PAUSE.
    fn set_flow_control(&mut self, port: &Port, enabled: bool) -> Result<(), Self::Error>;

    /// The SR class priorities in effect on a port, if readable.
    fn sr_class_priority_map(&self, port: &Port) -> Option<SrClassPriorityMap>;

    /// The lowest transmit queue count across the bridge's ports, if known.
    fn tx_queue_count(&self) -> Option<u32>;

    /// This bridge's SystemID, for FailureInformation (35.2.2.8.7).
    fn system_id(&self) -> MsrpSystemId;

    /// Whether the port can carry SR traffic (link, duplex, speed, queues).
    fn is_avb_capable(&self, port: &Port) -> bool;

    /// The last-known 802.1AS asCapable; None while unknown.
    fn as_capable(&self, port: &Port) -> Option<bool>;

    /// Whether the platform reports asCapable changes on this port as they happen.
    fn notifies_as_capable(&self, port: &Port) -> bool;

    /// The class-independent per-hop latency terms in nanoseconds (35.2.2.8.6 b-d).
    fn port_tc_max_latency(
        &self,
        port: &Port,
        priority: SrClassPriority,
    ) -> Result<i64, PortLatencyError<Self::Error>>;

    /// Priorities with priority-based flow control enabled (802.1Qbb).
    fn pfc_enabled_priorities(&self, port: &Port) -> BTreeSet<SrClassPriority>;
}
