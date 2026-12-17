// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The MRP stack: the generic controller composed with the concrete applications.

use std::time::Duration;

use log::error;

use crate::base::eui48::Eui48;
use crate::base::packet::Ieee802Packet;
use crate::base::types::{MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier};
use crate::base::value::{ApplicationCodec, AttributeValue};
use crate::mmrp::{MMRP_ETHER_TYPE, MmrpApplication, MmrpAttributeType, MmrpBridge, MmrpValue};
use crate::model::{
    Application, ApplicationSet, AttributeFilter, Context, Controller, MrpApplication, MrpError,
    MrpResult, PortId, Shared, StpPortState,
};
use crate::msrp::{MSRP_ETHER_TYPE, MsrpApplication, MsrpBridge, MsrpPeers};
use crate::mvrp::{MVRP_ETHER_TYPE, MvrpApplication, MvrpBridge};

/// Read-only views of the other applications, handed to an application's hooks.
#[derive(Debug, Clone, Copy, Default)]
pub struct Peers<'a> {
    pub mmrp: Option<&'a MrpApplication<MmrpApplication>>,
    pub mvrp: Option<&'a MrpApplication<MvrpApplication>>,
}

impl MsrpPeers for Peers<'_> {
    fn mmrp_registers_mac(&self, port: PortId, mac: Eui48) -> Option<bool> {
        let participant = self
            .mmrp?
            .participants
            .get(MAP_BASE_SPANNING_TREE_CONTEXT, port)?;
        let filter = AttributeFilter::Index(MmrpValue::Mac(mac).index());
        Some(participant.is_registered(MmrpAttributeType::Mac.into(), &filter))
    }
}

/// The applications a stack runs, each optional.
#[derive(Debug, Clone, Default)]
pub struct Applications {
    pub mmrp: Option<MrpApplication<MmrpApplication>>,
    pub mvrp: Option<MrpApplication<MvrpApplication>>,
    pub msrp: Option<MrpApplication<MsrpApplication>>,
}

/// The MRP controller over a bridge supporting every application.
pub type MrpController<B> = Controller<B, Applications>;

/// An enabled application, with the views of the others it may read.
type WithPeers<'a, A> = Option<(&'a mut MrpApplication<A>, Peers<'a>)>;

impl Applications {
    fn mmrp_with_peers(&mut self) -> WithPeers<'_, MmrpApplication> {
        let Self { mmrp, mvrp, .. } = self;
        let peers = Peers {
            mmrp: None,
            mvrp: mvrp.as_ref(),
        };
        Some((mmrp.as_mut()?, peers))
    }

    fn mvrp_with_peers(&mut self) -> WithPeers<'_, MvrpApplication> {
        let Self { mmrp, mvrp, .. } = self;
        let peers = Peers {
            mmrp: mmrp.as_ref(),
            mvrp: None,
        };
        Some((mvrp.as_mut()?, peers))
    }

    fn msrp_with_peers(&mut self) -> WithPeers<'_, MsrpApplication> {
        let Self { mmrp, mvrp, msrp } = self;
        let peers = Peers {
            mmrp: mmrp.as_ref(),
            mvrp: mvrp.as_ref(),
        };
        Some((msrp.as_mut()?, peers))
    }
}

/// Runs `$body` for each enabled application; they differ in type, hence a macro.
macro_rules! each_application {
    ($apps:expr, $shared:expr, |$app:ident, $cx:ident| $body:expr) => {{
        if let Some(($app, peers)) = $apps.mmrp_with_peers() {
            let mut $cx = $shared.context(peers);
            $body;
        }
        if let Some(($app, peers)) = $apps.mvrp_with_peers() {
            let mut $cx = $shared.context(peers);
            $body;
        }
        if let Some(($app, peers)) = $apps.msrp_with_peers() {
            let mut $cx = $shared.context(peers);
            $body;
        }
    }};
}

/// The group address and EtherType an application receives on.
fn address(logic: &impl ApplicationCodec) -> (Eui48, u16) {
    (logic.group_address(), logic.ether_type())
}

fn log_error(name: &str, operation: &str, result: MrpResult<()>) {
    if let Err(e) = result {
        error!("{name}: {operation} failed: {e}");
    }
}

impl<B: MvrpBridge + MmrpBridge + MsrpBridge> ApplicationSet<B> for Applications {
    fn addresses(&self) -> Vec<(Eui48, u16)> {
        [
            self.mmrp.as_ref().map(|app| address(&app.logic)),
            self.mvrp.as_ref().map(|app| address(&app.logic)),
            self.msrp.as_ref().map(|app| address(&app.logic)),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn context_added(
        &mut self,
        shared: &mut Shared<'_, B>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        each_application!(self, shared, |app, cx| app
            .context_added(&mut cx, context, ports)?);
        Ok(())
    }

    fn context_updated(
        &mut self,
        shared: &mut Shared<'_, B>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        let mut first = Ok(());
        each_application!(self, shared, |app, cx| first =
            first.and(app.context_updated(&mut cx, context, ports)));
        first
    }

    fn context_removed(
        &mut self,
        shared: &mut Shared<'_, B>,
        context: MapContextIdentifier,
        ports: &[PortId],
    ) -> MrpResult<()> {
        let mut first = Ok(());
        each_application!(self, shared, |app, cx| first =
            first.and(app.context_removed(&mut cx, context, ports)));
        first
    }

    fn forwarding_state_changed(
        &mut self,
        shared: &mut Shared<'_, B>,
        port: PortId,
        state: Option<StpPortState>,
    ) {
        each_application!(self, shared, |app, cx| log_error(
            app.logic.name(),
            "forwarding state change",
            app.forwarding_state_changed(&mut cx, port, state)
        ));
    }

    fn flush(&mut self, shared: &mut Shared<'_, B>, port: PortId) {
        each_application!(self, shared, |app, cx| log_error(
            app.logic.name(),
            "flush",
            app.flush(&mut cx, MAP_BASE_SPANNING_TREE_CONTEXT, port)
        ));
    }

    fn redeclare(&mut self, shared: &mut Shared<'_, B>, port: PortId) {
        each_application!(self, shared, |app, cx| log_error(
            app.logic.name(),
            "redeclare",
            app.redeclare(&mut cx, MAP_BASE_SPANNING_TREE_CONTEXT, port)
        ));
    }

    fn rx(
        &mut self,
        shared: &mut Shared<'_, B>,
        port: PortId,
        packet: &Ieee802Packet,
    ) -> MrpResult<()> {
        // a frame for an application that is not enabled is dropped
        match packet.ether_type {
            MMRP_ETHER_TYPE => self.mmrp_with_peers().map_or(Ok(()), |(app, peers)| {
                app.rx(&mut shared.context(peers), port, packet)
            }),
            MVRP_ETHER_TYPE => self.mvrp_with_peers().map_or(Ok(()), |(app, peers)| {
                app.rx(&mut shared.context(peers), port, packet)
            }),
            MSRP_ETHER_TYPE => self.msrp_with_peers().map_or(Ok(()), |(app, peers)| {
                app.rx(&mut shared.context(peers), port, packet)
            }),
            _ => Ok(()),
        }
    }

    /// Every application gets the tick: MVRP/MMRP re-transmit (10.7.10).
    fn periodic(&mut self, shared: &mut Shared<'_, B>) {
        each_application!(self, shared, |app, cx| log_error(
            app.logic.name(),
            "periodic",
            app.periodic(&mut cx)
        ));
    }

    fn handle_timeout(&mut self, shared: &mut Shared<'_, B>) {
        each_application!(self, shared, |app, cx| app.handle_timeout(&mut cx));
    }

    fn next_deadline(&self) -> Option<Duration> {
        [
            self.mmrp
                .as_ref()
                .and_then(|a| a.participants.next_deadline()),
            self.mvrp
                .as_ref()
                .and_then(|a| a.participants.next_deadline()),
            self.msrp
                .as_ref()
                .and_then(|a| a.participants.next_deadline()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn shutdown(&mut self, shared: &mut Shared<'_, B>) {
        each_application!(self, shared, |app, cx| app.shutdown(&mut cx));
    }
}

/// One application's place in the set.
type Slot<A> = fn(&mut Applications) -> &mut Option<MrpApplication<A>>;

impl<B: MvrpBridge + MmrpBridge + MsrpBridge> MrpController<B> {
    fn enable<A: Application>(&mut self, slot: Slot<A>, logic: A) -> MrpResult<()> {
        let (applications, shared) = self.split(Duration::ZERO);
        let slot = slot(applications);
        if slot.is_some() {
            return Err(MrpError::ApplicationAlreadyRegistered);
        }
        shared
            .bridge
            .register_group_address(logic.group_address(), logic.ether_type())
            .map_err(MrpError::bridge)?;
        *slot = Some(MrpApplication::new(logic));
        Ok(())
    }

    fn disable<A: Application>(&mut self, slot: Slot<A>) -> MrpResult<MrpApplication<A>> {
        let (applications, shared) = self.split(Duration::ZERO);
        let app = slot(applications)
            .take()
            .ok_or(MrpError::UnknownApplication)?;
        let _ = shared
            .bridge
            .deregister_group_address(app.logic.group_address(), app.logic.ether_type());
        Ok(app)
    }

    fn with<A: Application, T>(
        &mut self,
        now: Duration,
        select: for<'a> fn(&'a mut Applications) -> WithPeers<'a, A>,
        operation: impl FnOnce(&mut MrpApplication<A>, &mut Context<'_, B, Peers<'_>>) -> MrpResult<T>,
    ) -> MrpResult<T> {
        let (applications, mut shared) = self.split(now);
        let (app, peers) = select(applications).ok_or(MrpError::UnknownApplication)?;
        operation(app, &mut shared.context(peers))
    }

    /// Registers MMRP; enable applications before adding ports.
    ///
    /// # Errors
    /// `ApplicationAlreadyRegistered`, or the bridge's group-address error.
    pub fn enable_mmrp(&mut self, logic: MmrpApplication) -> MrpResult<()> {
        self.enable(|applications| &mut applications.mmrp, logic)
    }

    /// Registers MVRP; enable applications before adding ports.
    ///
    /// # Errors
    /// `ApplicationAlreadyRegistered`, or the bridge's group-address error.
    pub fn enable_mvrp(&mut self, logic: MvrpApplication) -> MrpResult<()> {
        self.enable(|applications| &mut applications.mvrp, logic)
    }

    /// Registers MSRP; enable MMRP first if talker pruning is wanted, and every application
    /// before adding ports.
    ///
    /// # Errors
    /// `ApplicationAlreadyRegistered`, or the bridge's group-address error.
    pub fn enable_msrp(&mut self, logic: MsrpApplication) -> MrpResult<()> {
        self.enable(|applications| &mut applications.msrp, logic)
    }

    /// # Errors
    /// `UnknownApplication` if MMRP is not registered.
    pub fn disable_mmrp(&mut self) -> MrpResult<MrpApplication<MmrpApplication>> {
        self.disable(|applications| &mut applications.mmrp)
    }

    /// # Errors
    /// `UnknownApplication` if MVRP is not registered.
    pub fn disable_mvrp(&mut self) -> MrpResult<MrpApplication<MvrpApplication>> {
        self.disable(|applications| &mut applications.mvrp)
    }

    /// # Errors
    /// `UnknownApplication` if MSRP is not registered.
    pub fn disable_msrp(&mut self) -> MrpResult<MrpApplication<MsrpApplication>> {
        self.disable(|applications| &mut applications.msrp)
    }

    #[must_use]
    pub fn mmrp(&self) -> Option<&MrpApplication<MmrpApplication>> {
        self.applications().mmrp.as_ref()
    }

    #[must_use]
    pub fn mvrp(&self) -> Option<&MrpApplication<MvrpApplication>> {
        self.applications().mvrp.as_ref()
    }

    #[must_use]
    pub fn msrp(&self) -> Option<&MrpApplication<MsrpApplication>> {
        self.applications().msrp.as_ref()
    }

    /// Runs an operation on MMRP with its context; see its service operations in `mmrp`.
    ///
    /// # Errors
    /// `UnknownApplication`, or the operation's error.
    pub fn with_mmrp<T>(
        &mut self,
        now: Duration,
        operation: impl FnOnce(
            &mut MrpApplication<MmrpApplication>,
            &mut Context<'_, B, Peers<'_>>,
        ) -> MrpResult<T>,
    ) -> MrpResult<T> {
        self.with(now, Applications::mmrp_with_peers, operation)
    }

    /// Runs an operation on MVRP with its context; see its service operations in `mvrp`.
    ///
    /// # Errors
    /// `UnknownApplication`, or the operation's error.
    pub fn with_mvrp<T>(
        &mut self,
        now: Duration,
        operation: impl FnOnce(
            &mut MrpApplication<MvrpApplication>,
            &mut Context<'_, B, Peers<'_>>,
        ) -> MrpResult<T>,
    ) -> MrpResult<T> {
        self.with(now, Applications::mvrp_with_peers, operation)
    }

    /// Runs an operation on MSRP with its context; see its service operations in `msrp`.
    ///
    /// # Errors
    /// `UnknownApplication`, or the operation's error.
    pub fn with_msrp<T>(
        &mut self,
        now: Duration,
        operation: impl FnOnce(
            &mut MrpApplication<MsrpApplication>,
            &mut Context<'_, B, Peers<'_>>,
        ) -> MrpResult<T>,
    ) -> MrpResult<T> {
        self.with(now, Applications::msrp_with_peers, operation)
    }
}
