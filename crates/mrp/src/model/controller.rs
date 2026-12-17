// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use log::{debug, error, warn};

use crate::base::cursor::Cursor;
use crate::base::eui48::{Eui48, INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS};
use crate::base::packet::Ieee802Packet;
use crate::base::types::{MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier};

use super::application::Context;
use super::bridge::Bridge;
use super::env::{Env, MrpFlags};
use super::error::MrpResult;
use super::port::{Port, PortId, PortLabel, PortTable, StpPortRole, StpPortState, StpPortStatus};
use super::timer::{Rng, Timer, TimerConfiguration, earliest};

/// The controller state an application set needs for one input.
#[derive(Debug)]
pub struct Shared<'a, B> {
    pub env: Env<'a>,
    pub bridge: &'a mut B,
}

impl<B> Shared<'_, B> {
    /// A hook context for one application, with the peer view the caller chooses.
    pub fn context<P>(&mut self, peers: P) -> Context<'_, B, P> {
        Context {
            env: Env {
                now: self.env.now,
                timers: self.env.timers,
                rng: &mut *self.env.rng,
                ports: self.env.ports,
                flags: self.env.flags,
            },
            bridge: &mut *self.bridge,
            peers,
        }
    }
}

/// The concrete applications a controller drives, implemented by the type composing them.
#[allow(
    clippy::missing_errors_doc,
    reason = "errors are the composed applications' own"
)]
pub trait ApplicationSet<B: Bridge> {
    /// Group address and EtherType of each registered application.
    fn addresses(&self) -> Vec<(Eui48, u16)>;

    /// In application order; the first error aborts, leaving the caller to undo.
    fn context_added(
        &mut self,
        shared: &mut Shared<'_, B>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>;

    /// Every application runs; the first error is returned.
    fn context_updated(
        &mut self,
        shared: &mut Shared<'_, B>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>;

    /// Every application runs; the first error is returned.
    fn context_removed(
        &mut self,
        shared: &mut Shared<'_, B>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()>;

    /// Errors are logged per application.
    fn forwarding_state_changed(
        &mut self,
        shared: &mut Shared<'_, B>,
        port: PortId,
        state: Option<StpPortState>,
    );

    /// Flush! on the base context of a port, for every application.
    fn flush(&mut self, shared: &mut Shared<'_, B>, port: PortId);

    /// Re-declare! on the base context of a port, for every application.
    fn redeclare(&mut self, shared: &mut Shared<'_, B>, port: PortId);

    /// Dispatches a frame by EtherType; frames for no application are ignored.
    fn rx(
        &mut self,
        shared: &mut Shared<'_, B>,
        port: PortId,
        packet: &Ieee802Packet,
    ) -> MrpResult<()>;

    fn periodic(&mut self, shared: &mut Shared<'_, B>);

    fn handle_timeout(&mut self, shared: &mut Shared<'_, B>);

    fn next_deadline(&self) -> Option<Duration>;

    fn shutdown(&mut self, shared: &mut Shared<'_, B>);
}

/// Generic MRP controller: the bridge, the port table, the periodic timer and an application
/// set. Every input carries `now`; the caller runs `handle_timeout` once `next_deadline` passes.
#[derive(Debug)]
pub struct Controller<B, S> {
    bridge: B,
    timers: TimerConfiguration,
    flags: MrpFlags,
    port_exclusions: BTreeSet<String>,
    rng: Rng,
    ports: PortTable,
    stp_status: BTreeMap<PortId, StpPortStatus>,
    periodic_timer: Timer,
    applications: S,
}

/// Logs a failed context operation, keeping the first error.
fn note_failure<B>(
    first: &mut MrpResult<()>,
    result: MrpResult<()>,
    operation: &str,
    context: MapContextIdentifier,
    shared: &Shared<'_, B>,
    port: PortId,
) {
    if let Err(e) = result {
        let port = PortLabel(shared.env.ports, port);
        warn!("{operation} context {} on {port} failed: {e}", context.0);
        if first.is_ok() {
            *first = Err(e);
        }
    }
}

/// Bounds the timeout loop should deadlines keep landing at `now`.
const MAX_TIMEOUT_ROUNDS: usize = 1024;

impl<B: Bridge, S: ApplicationSet<B>> Controller<B, S> {
    #[must_use]
    pub fn new(
        bridge: B,
        timers: TimerConfiguration,
        flags: MrpFlags,
        port_exclusions: BTreeSet<String>,
        seed: u64,
        applications: S,
    ) -> Self {
        Self {
            bridge,
            timers,
            flags,
            port_exclusions,
            rng: Rng::new(seed),
            ports: PortTable::new(),
            stp_status: BTreeMap::new(),
            periodic_timer: Timer::default(),
            applications,
        }
    }

    #[must_use]
    pub fn bridge(&self) -> &B {
        &self.bridge
    }

    pub fn bridge_mut(&mut self) -> &mut B {
        &mut self.bridge
    }

    #[must_use]
    pub fn applications(&self) -> &S {
        &self.applications
    }

    #[must_use]
    pub fn timer_configuration(&self) -> &TimerConfiguration {
        &self.timers
    }

    #[must_use]
    pub fn flags(&self) -> MrpFlags {
        self.flags
    }

    #[must_use]
    pub fn ports(&self) -> &PortTable {
        &self.ports
    }

    #[must_use]
    pub fn port(&self, id: PortId) -> Option<&Port> {
        self.ports.get(&id)
    }

    /// The STP status last fed in for a port.
    #[must_use]
    pub fn stp_status(&self, id: PortId) -> Option<StpPortStatus> {
        self.stp_status.get(&id).copied()
    }

    /// Fewer than two ports, or configured as an end station.
    #[must_use]
    pub fn is_end_station(&self) -> bool {
        self.flags.contains(MrpFlags::END_STATION) || self.ports.len() < 2
    }

    /// The application set with the shared state, for operations a composing type adds.
    pub fn split(&mut self, now: Duration) -> (&mut S, Shared<'_, B>) {
        (
            &mut self.applications,
            Shared {
                env: Env {
                    now,
                    timers: &self.timers,
                    rng: &mut self.rng,
                    ports: &self.ports,
                    flags: self.flags,
                },
                bridge: &mut self.bridge,
            },
        )
    }

    /// Asks the bridge not to forward the applications' group addresses itself; call once
    /// the applications are registered. MSRP's individual-LAN-scope address is excluded.
    pub fn start(&mut self) {
        let groups: Vec<Eui48> = self
            .applications
            .addresses()
            .into_iter()
            .map(|(group, _)| group)
            .filter(|group| *group != INDIVIDUAL_LAN_SCOPE_GROUP_ADDRESS)
            .collect();
        self.bridge.suppress_group_forwarding(&groups);
    }

    /// A port appeared; a known port is treated as updated. A failed add is undone, so the
    /// platform's next report of the port retries it.
    ///
    /// # Errors
    /// An application's context error.
    pub fn port_added(&mut self, now: Duration, port: Port) -> MrpResult<()> {
        if self.port_exclusions.contains(&port.name) {
            return Ok(());
        }
        if self.ports.contains_key(&port.id) {
            return self.update_port(now, port);
        }
        debug!("added port {port}");
        if !self.timers.periodic_time.is_zero() && !self.periodic_timer.is_running() {
            self.periodic_timer.start(now, self.timers.periodic_time);
        }
        let id = port.id;
        let added = port.context_identifiers();
        self.ports.insert(id, port);
        // the base context first, so its participants exist when VLAN contexts are observed
        let (applications, mut shared) = self.split(now);
        let result = std::iter::once(MAP_BASE_SPANNING_TREE_CONTEXT)
            .chain(added)
            .try_for_each(|context| applications.context_added(&mut shared, context, &[id]));
        if let Err(e) = result {
            warn!("adding {} failed, undoing: {e}", PortLabel(&self.ports, id));
            if let Err(e) = self.port_removed(now, id) {
                debug!("undoing the add of port {id}: {e}");
            }
            return Err(e);
        }
        Ok(())
    }

    /// A port changed; changes MRP does not react to are absorbed. An unknown port is added.
    ///
    /// # Errors
    /// The first application context error; every context is still processed.
    pub fn port_updated(&mut self, now: Duration, port: Port) -> MrpResult<()> {
        if self.port_exclusions.contains(&port.name) {
            return Ok(());
        }
        if self.ports.contains_key(&port.id) {
            self.update_port(now, port)
        } else {
            self.port_added(now, port)
        }
    }

    fn update_port(&mut self, now: Duration, port: Port) -> MrpResult<()> {
        let id = port.id;
        let Some(previous) = self.ports.insert(id, port) else {
            return Ok(());
        };
        let Some(current) = self.ports.get(&id) else {
            return Ok(());
        };
        if previous.is_mrp_equivalent(current) {
            return Ok(());
        }
        debug!("updated port {current}");
        let state = current.stp_port_state;
        let entered_or_left = previous.is_forwarding() != current.is_forwarding();
        let previous_contexts = previous.context_identifiers();
        let current_contexts = current.context_identifiers();

        let (applications, mut shared) = self.split(now);
        // 10.3: the port entered or left the Forwarding set
        if entered_or_left {
            applications.forwarding_state_changed(&mut shared, id, state);
        }
        // the snapshot is already stored, so every context is processed even after a failure
        let mut first = Ok(());
        for &context in previous_contexts.difference(&current_contexts) {
            let result = applications.context_removed(&mut shared, context, &[id]);
            note_failure(&mut first, result, "removing", context, &shared, id);
        }
        let updated = previous_contexts.intersection(&current_contexts);
        for &context in std::iter::once(&MAP_BASE_SPANNING_TREE_CONTEXT).chain(updated) {
            let result = applications.context_updated(&mut shared, context, &[id]);
            note_failure(&mut first, result, "updating", context, &shared, id);
        }
        for &context in current_contexts.difference(&previous_contexts) {
            let result = applications.context_added(&mut shared, context, &[id]);
            note_failure(&mut first, result, "adding", context, &shared, id);
        }
        first
    }

    /// A port disappeared.
    ///
    /// # Errors
    /// An application's context error; the port is removed regardless.
    pub fn port_removed(&mut self, now: Duration, id: PortId) -> MrpResult<()> {
        let Some(port) = self.ports.get(&id) else {
            return Ok(());
        };
        debug!("removed port {port}");
        let was_forwarding = port.is_forwarding();
        let contexts = port.context_identifiers();
        let (applications, mut shared) = self.split(now);
        // 10.3: removal is also removal from the Forwarding set
        if was_forwarding {
            applications.forwarding_state_changed(&mut shared, id, Some(StpPortState::Disabled));
        }
        // VLAN contexts ascending, then the base context last, mirroring the add order
        let mut result = Ok(());
        for context in contexts.into_iter().chain([MAP_BASE_SPANNING_TREE_CONTEXT]) {
            let removed = applications.context_removed(&mut shared, context, &[id]);
            result = result.and(removed);
        }
        self.ports.remove(&id);
        self.stp_status.remove(&id);
        if self.ports.is_empty() {
            self.periodic_timer.stop();
        }
        result
    }

    /// The STP status of a port, whenever learned. Root/Alternate -> Designated is Flush!
    /// (10.7.5.2); Designated -> Root/Alternate is Re-declare! (10.7.5.3).
    pub fn stp_status_changed(&mut self, now: Duration, id: PortId, status: StpPortStatus) {
        if !self.ports.contains_key(&id) {
            return;
        }
        let previous = self.stp_status.insert(id, status).map(|s| s.role);
        let into_designated = status.role == StpPortRole::Designated
            && matches!(previous, Some(StpPortRole::Root | StpPortRole::Alternate));
        let out_of_designated = previous == Some(StpPortRole::Designated)
            && matches!(status.role, StpPortRole::Root | StpPortRole::Alternate);
        if into_designated {
            debug!(
                "{} became STP Designated; flushing",
                PortLabel(&self.ports, id)
            );
            let (applications, mut shared) = self.split(now);
            applications.flush(&mut shared, id);
        } else if out_of_designated {
            debug!(
                "{} left STP Designated for {}; redeclaring",
                PortLabel(&self.ports, id),
                status.role
            );
            let (applications, mut shared) = self.split(now);
            applications.redeclare(&mut shared, id);
        }
    }

    /// A received frame; frames on unknown ports are ignored.
    ///
    /// # Errors
    /// Decoding or participant errors.
    pub fn handle_packet(
        &mut self,
        now: Duration,
        id: PortId,
        packet: &Ieee802Packet,
    ) -> MrpResult<()> {
        if !self.ports.contains_key(&id) {
            debug!("port {id} not found, skipping frame");
            return Ok(());
        }
        let (applications, mut shared) = self.split(now);
        applications.rx(&mut shared, id, packet)
    }

    /// A received frame, undecoded.
    ///
    /// # Errors
    /// A truncated header, or as `handle_packet`.
    pub fn handle_frame(&mut self, now: Duration, id: PortId, frame: &[u8]) -> MrpResult<()> {
        let packet = Ieee802Packet::parse(&mut Cursor::new(frame))?;
        self.handle_packet(now, id, &packet)
    }

    /// Fires every timer due at `now`, including deadlines those firings set at `now`.
    pub fn handle_timeout(&mut self, now: Duration) {
        for _ in 0..MAX_TIMEOUT_ROUNDS {
            if self.next_deadline().is_none_or(|deadline| deadline > now) {
                return;
            }
            let periodic = self.periodic_timer.fire(now);
            let (applications, mut shared) = self.split(now);
            if periodic {
                applications.periodic(&mut shared);
            }
            applications.handle_timeout(&mut shared);
            if periodic {
                self.periodic_timer.start(now, self.timers.periodic_time);
            }
        }
        warn!("timers still due after {MAX_TIMEOUT_ROUNDS} rounds at {now:?}");
    }

    /// The earliest pending deadline; it may be early, never late.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        earliest(
            self.periodic_timer.deadline(),
            self.applications.next_deadline(),
        )
    }

    /// Lets applications withdraw hardware state, then removes every port.
    pub fn shutdown(&mut self, now: Duration) {
        let (applications, mut shared) = self.split(now);
        applications.shutdown(&mut shared);
        let ids: Vec<PortId> = self.ports.keys().copied().collect();
        for id in ids {
            let name = PortLabel(&self.ports, id).to_string();
            if let Err(e) = self.port_removed(now, id) {
                error!("removing {name} at shutdown: {e}");
            }
        }
    }
}
