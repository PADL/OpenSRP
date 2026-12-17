// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The MRP stack: the generic controller composed with the concrete applications.

use std::time::Duration;

use log::error;

use crate::base::eui48::Eui48;
use crate::base::packet::Ieee802Packet;
use crate::base::types::{MAP_BASE_SPANNING_TREE_CONTEXT, MapContextIdentifier, Vlan};
use crate::base::value::{ApplicationCodec, AttributeValue};
use crate::mmrp::{
    MMRP_ETHER_TYPE, MmrpApplication, MmrpAttributeType, MmrpBridge, MmrpServiceRequirement,
    MmrpValue,
};
use crate::model::{
    ApplicationSet, AttributeFilter, Context, Controller, MrpApplication, MrpError, MrpResult,
    ParticipantSet, PortId, Shared, StpPortState,
};
use crate::msrp::{
    MSRP_ETHER_TYPE, MsrpApplication, MsrpBridge, MsrpDeclarationType, MsrpPeers, MsrpStreamId,
    MsrpValue, SrClassId, SrClassPriorityMap,
};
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

impl<B: MvrpBridge + MmrpBridge + MsrpBridge> MrpController<B> {
    /// Registers MMRP; enable applications before adding ports.
    ///
    /// # Errors
    /// `ApplicationAlreadyRegistered`, or the bridge's group-address error.
    pub fn enable_mmrp(&mut self, logic: MmrpApplication) -> MrpResult<()> {
        if self.applications().mmrp.is_some() {
            return Err(MrpError::ApplicationAlreadyRegistered);
        }
        self.bridge_mut()
            .register_group_address(logic.group_address(), logic.ether_type())
            .map_err(MrpError::bridge)?;
        let (applications, _) = self.split(Duration::ZERO);
        applications.mmrp = Some(MrpApplication::new(logic));
        Ok(())
    }

    /// # Errors
    /// `UnknownApplication` if MMRP is not registered.
    pub fn disable_mmrp(&mut self) -> MrpResult<MrpApplication<MmrpApplication>> {
        let (applications, shared) = self.split(Duration::ZERO);
        let app = applications
            .mmrp
            .take()
            .ok_or(MrpError::UnknownApplication)?;
        let _ = shared
            .bridge
            .deregister_group_address(app.logic.group_address(), app.logic.ether_type());
        Ok(app)
    }

    /// Registers MVRP; enable applications before adding ports.
    ///
    /// # Errors
    /// `ApplicationAlreadyRegistered`, or the bridge's group-address error.
    pub fn enable_mvrp(&mut self, logic: MvrpApplication) -> MrpResult<()> {
        if self.applications().mvrp.is_some() {
            return Err(MrpError::ApplicationAlreadyRegistered);
        }
        self.bridge_mut()
            .register_group_address(logic.group_address(), logic.ether_type())
            .map_err(MrpError::bridge)?;
        let (applications, _) = self.split(Duration::ZERO);
        applications.mvrp = Some(MrpApplication::new(logic));
        Ok(())
    }

    /// # Errors
    /// `UnknownApplication` if MVRP is not registered.
    pub fn disable_mvrp(&mut self) -> MrpResult<MrpApplication<MvrpApplication>> {
        let (applications, shared) = self.split(Duration::ZERO);
        let app = applications
            .mvrp
            .take()
            .ok_or(MrpError::UnknownApplication)?;
        let _ = shared
            .bridge
            .deregister_group_address(app.logic.group_address(), app.logic.ether_type());
        Ok(app)
    }

    #[must_use]
    pub fn mmrp(&self) -> Option<&MrpApplication<MmrpApplication>> {
        self.applications().mmrp.as_ref()
    }

    #[must_use]
    pub fn mvrp(&self) -> Option<&MrpApplication<MvrpApplication>> {
        self.applications().mvrp.as_ref()
    }

    /// Runs an operation on MMRP, then its indications.
    ///
    /// # Errors
    /// `UnknownApplication`, or the operation's error.
    pub fn with_mmrp<T>(
        &mut self,
        now: Duration,
        operation: impl FnOnce(
            &mut ParticipantSet<MmrpValue>,
            &mut MmrpApplication,
            &mut Context<'_, B, Peers<'_>>,
        ) -> MrpResult<T>,
    ) -> MrpResult<T> {
        let (applications, mut shared) = self.split(now);
        let (app, peers) = applications
            .mmrp_with_peers()
            .ok_or(MrpError::UnknownApplication)?;
        app.with(&mut shared.context(peers), operation)
    }

    /// Runs an operation on MVRP, then its indications.
    ///
    /// # Errors
    /// `UnknownApplication`, or the operation's error.
    pub fn with_mvrp<T>(
        &mut self,
        now: Duration,
        operation: impl FnOnce(
            &mut ParticipantSet<Vlan>,
            &mut MvrpApplication,
            &mut Context<'_, B, Peers<'_>>,
        ) -> MrpResult<T>,
    ) -> MrpResult<T> {
        let (applications, mut shared) = self.split(now);
        let (app, peers) = applications
            .mvrp_with_peers()
            .ok_or(MrpError::UnknownApplication)?;
        app.with(&mut shared.context(peers), operation)
    }

    /// ES_REGISTER_VLAN_MEMBER (11.2.3.3): MAD_Join.request on every port.
    ///
    /// # Errors
    /// `UnknownApplication`, or a participant error.
    pub fn register_vlan_member(&mut self, now: Duration, vlan: Vlan) -> MrpResult<()> {
        self.with_mvrp(now, |participants, logic, cx| {
            participants.join_all(
                logic,
                &mut cx.env,
                MAP_BASE_SPANNING_TREE_CONTEXT,
                None,
                &vlan,
                false,
            )
        })
    }

    /// ES_DEREGISTER_VLAN_MEMBER (11.2.3.3): MAD_Leave.request on every port.
    ///
    /// # Errors
    /// `UnknownApplication`, or a participant error.
    pub fn deregister_vlan_member(&mut self, now: Duration, vlan: Vlan) -> MrpResult<()> {
        self.with_mvrp(now, |participants, logic, cx| {
            participants.leave_all_participants(
                logic,
                &mut cx.env,
                MAP_BASE_SPANNING_TREE_CONTEXT,
                &vlan,
            )
        })
    }

    /// A port's static VLAN membership changed; the port must already be updated.
    ///
    /// # Errors
    /// `UnknownApplication` or `PortNotFound`.
    pub fn vlan_registration_changed(&mut self, now: Duration, port: PortId) -> MrpResult<()> {
        self.with_mvrp(now, |participants, logic, cx| {
            let ports = cx.env.ports;
            let port = ports.get(&port).ok_or(MrpError::PortNotFound)?;
            logic.update_static_vlans(participants, &mut cx.env, port);
            Ok(())
        })
    }

    /// Declares a group MAC on every port (10.12.2.1).
    ///
    /// # Errors
    /// `UnknownApplication`, or a participant error.
    pub fn register_mac_address(&mut self, now: Duration, mac: Eui48) -> MrpResult<()> {
        self.mmrp_join(now, MmrpValue::Mac(mac))
    }

    /// # Errors
    /// `UnknownApplication`, or a participant error.
    pub fn deregister_mac_address(&mut self, now: Duration, mac: Eui48) -> MrpResult<()> {
        self.mmrp_leave(now, MmrpValue::Mac(mac))
    }

    /// # Errors
    /// `UnknownApplication`, or a participant error.
    pub fn register_service_requirement(
        &mut self,
        now: Duration,
        requirement: MmrpServiceRequirement,
    ) -> MrpResult<()> {
        self.mmrp_join(now, MmrpValue::ServiceRequirement(requirement))
    }

    /// # Errors
    /// `UnknownApplication`, or a participant error.
    pub fn deregister_service_requirement(
        &mut self,
        now: Duration,
        requirement: MmrpServiceRequirement,
    ) -> MrpResult<()> {
        self.mmrp_leave(now, MmrpValue::ServiceRequirement(requirement))
    }

    fn mmrp_join(&mut self, now: Duration, value: MmrpValue) -> MrpResult<()> {
        self.with_mmrp(now, |participants, logic, cx| {
            participants.join_all(
                logic,
                &mut cx.env,
                MAP_BASE_SPANNING_TREE_CONTEXT,
                None,
                &value,
                false,
            )
        })
    }

    fn mmrp_leave(&mut self, now: Duration, value: MmrpValue) -> MrpResult<()> {
        self.with_mmrp(now, |participants, logic, cx| {
            participants.leave_all_participants(
                logic,
                &mut cx.env,
                MAP_BASE_SPANNING_TREE_CONTEXT,
                &value,
            )
        })
    }

    /// Registers MSRP; enable MMRP first if talker pruning is wanted, and every application
    /// before adding ports.
    ///
    /// # Errors
    /// `ApplicationAlreadyRegistered`, or the bridge's group-address error.
    pub fn enable_msrp(&mut self, logic: MsrpApplication) -> MrpResult<()> {
        if self.applications().msrp.is_some() {
            return Err(MrpError::ApplicationAlreadyRegistered);
        }
        self.bridge_mut()
            .register_group_address(logic.group_address(), logic.ether_type())
            .map_err(MrpError::bridge)?;
        let (applications, _) = self.split(Duration::ZERO);
        applications.msrp = Some(MrpApplication::new(logic));
        Ok(())
    }

    /// # Errors
    /// `UnknownApplication` if MSRP is not registered.
    pub fn disable_msrp(&mut self) -> MrpResult<MrpApplication<MsrpApplication>> {
        let (applications, shared) = self.split(Duration::ZERO);
        let app = applications
            .msrp
            .take()
            .ok_or(MrpError::UnknownApplication)?;
        let _ = shared
            .bridge
            .deregister_group_address(app.logic.group_address(), app.logic.ether_type());
        Ok(app)
    }

    #[must_use]
    pub fn msrp(&self) -> Option<&MrpApplication<MsrpApplication>> {
        self.applications().msrp.as_ref()
    }

    /// Runs an operation on MSRP, then its indications and stream recomputes.
    ///
    /// # Errors
    /// `UnknownApplication`, or the operation's error.
    pub fn with_msrp<T>(
        &mut self,
        now: Duration,
        operation: impl FnOnce(
            &mut ParticipantSet<MsrpValue>,
            &mut MsrpApplication,
            &mut Context<'_, B, Peers<'_>>,
        ) -> MrpResult<T>,
    ) -> MrpResult<T> {
        let (applications, mut shared) = self.split(now);
        let (app, peers) = applications
            .msrp_with_peers()
            .ok_or(MrpError::UnknownApplication)?;
        app.with(&mut shared.context(peers), operation)
    }

    /// The platform learned a changed 802.1AS asCapable for a port.
    ///
    /// # Errors
    /// `UnknownApplication`, or `PortNotFound`.
    pub fn as_capable_changed(&mut self, now: Duration, port: PortId) -> MrpResult<()> {
        self.with_msrp(now, |participants, logic, cx| {
            let port = cx.env.ports.get(&port).ok_or(MrpError::PortNotFound)?;
            logic.as_capable_changed(participants, cx.bridge, port);
            Ok(())
        })
    }

    /// The platform learned a changed link delay (802.1AS meanLinkDelay) for a port.
    ///
    /// # Errors
    /// `UnknownApplication`.
    pub fn port_latency_changed(&mut self, now: Duration, port: PortId) -> MrpResult<()> {
        self.with_msrp(now, |participants, logic, _| {
            logic.port_latency_changed(participants, port);
            Ok(())
        })
    }

    /// The platform learned a port's SR class priority map changed.
    ///
    /// # Errors
    /// `UnknownApplication`.
    pub fn sr_class_priority_map_changed(
        &mut self,
        now: Duration,
        port: PortId,
        map: SrClassPriorityMap,
    ) -> MrpResult<()> {
        self.with_msrp(now, |_, logic, _| {
            logic.set_sr_class_priority_map(port, map);
            Ok(())
        })
    }

    /// Whether a port is an SRP domain boundary port for a class; None while undetermined.
    #[must_use]
    pub fn is_srp_domain_boundary(&self, port: PortId, sr_class_id: SrClassId) -> Option<bool> {
        let app = self.msrp()?;
        app.logic
            .srp_domain_boundary(&app.participants, port, sr_class_id, self.is_end_station())
    }

    /// REGISTER_STREAM.request (35.2.3.1.2) with a Talker Advertise or Talker Failed.
    ///
    /// # Errors
    /// `UnknownApplication`, `InvalidAttributeValue`, or a participant error.
    pub fn register_stream(&mut self, now: Duration, talker: MsrpValue) -> MrpResult<()> {
        self.with_msrp(now, |participants, logic, cx| {
            logic.register_stream(participants, &mut cx.env, &talker)
        })
    }

    /// DEREGISTER_STREAM.request (35.2.3.1.3).
    ///
    /// # Errors
    /// `UnknownApplication`, or `ParticipantNotFound` if no Talker was declared.
    pub fn deregister_stream(&mut self, now: Duration, stream_id: MsrpStreamId) -> MrpResult<()> {
        self.with_msrp(now, |participants, logic, cx| {
            logic.deregister_stream(participants, &mut cx.env, stream_id)
        })
    }

    /// REGISTER_ATTACH.request (35.2.3.1.6), on every port or one.
    ///
    /// # Errors
    /// `UnknownApplication`, `InvalidAttributeValue`, or a participant error.
    pub fn register_attach(
        &mut self,
        now: Duration,
        stream_id: MsrpStreamId,
        declaration: MsrpDeclarationType,
        port: Option<PortId>,
    ) -> MrpResult<()> {
        self.with_msrp(now, |participants, logic, cx| {
            logic.register_attach(participants, &mut cx.env, stream_id, declaration, port)
        })
    }

    /// DEREGISTER_ATTACH.request (35.2.3.1.7), on every port or one.
    ///
    /// # Errors
    /// `UnknownApplication`.
    pub fn deregister_attach(
        &mut self,
        now: Duration,
        stream_id: MsrpStreamId,
        port: Option<PortId>,
    ) -> MrpResult<()> {
        self.with_msrp(now, |participants, logic, cx| {
            logic.deregister_attach(participants, &mut cx.env, stream_id, port);
            Ok(())
        })
    }
}
