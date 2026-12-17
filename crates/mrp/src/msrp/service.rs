// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The MSRP service primitives (35.2.3.1) and platform notifications, as operations on
//! the application; each runs the indications and stream recomputes it causes.

use super::{
    MsrpApplication, MsrpBridge, MsrpDeclarationType, MsrpPeers, MsrpStreamId, MsrpValue,
    SrClassId, SrClassPriorityMap,
};
use crate::model::{Context, MrpApplication, MrpError, MrpResult, PortId};

impl MrpApplication<MsrpApplication> {
    /// The platform learned a changed 802.1AS asCapable for a port.
    ///
    /// # Errors
    /// `PortNotFound`.
    pub fn as_capable_changed<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        port: PortId,
    ) -> MrpResult<()> {
        self.with(cx, |participants, logic, cx| {
            let port = cx.env.ports.get(&port).ok_or(MrpError::PortNotFound)?;
            logic.as_capable_changed(participants, cx.bridge, port);
            Ok(())
        })
    }

    /// The platform learned a changed link delay (802.1AS meanLinkDelay) for a port.
    ///
    /// # Errors
    /// None of its own; the signature matches the other notifications.
    pub fn port_latency_changed<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        port: PortId,
    ) -> MrpResult<()> {
        self.with(cx, |participants, logic, _| {
            logic.port_latency_changed(participants, port);
            Ok(())
        })
    }

    /// The platform learned a port's SR class priority map changed.
    ///
    /// # Errors
    /// None of its own; the signature matches the other notifications.
    pub fn sr_class_priority_map_changed<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        port: PortId,
        map: SrClassPriorityMap,
    ) -> MrpResult<()> {
        self.with(cx, |_, logic, _| {
            logic.set_sr_class_priority_map(port, map);
            Ok(())
        })
    }

    /// Whether a port is an SRP domain boundary port for a class; None while undetermined.
    #[must_use]
    pub fn is_srp_domain_boundary(
        &self,
        port: PortId,
        sr_class_id: SrClassId,
        is_end_station: bool,
    ) -> Option<bool> {
        self.logic
            .srp_domain_boundary(&self.participants, port, sr_class_id, is_end_station)
    }

    /// REGISTER_STREAM.request (35.2.3.1.2) with a Talker Advertise or Talker Failed.
    ///
    /// # Errors
    /// `InvalidAttributeValue`, or a participant error.
    pub fn register_stream<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        talker: &MsrpValue,
    ) -> MrpResult<()> {
        self.with(cx, |participants, logic, cx| {
            logic.register_stream(participants, &mut cx.env, talker)
        })
    }

    /// DEREGISTER_STREAM.request (35.2.3.1.3).
    ///
    /// # Errors
    /// `ParticipantNotFound` if no Talker was declared.
    pub fn deregister_stream<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        stream_id: MsrpStreamId,
    ) -> MrpResult<()> {
        self.with(cx, |participants, logic, cx| {
            logic.deregister_stream(participants, &mut cx.env, stream_id)
        })
    }

    /// REGISTER_ATTACH.request (35.2.3.1.6), on every port or one.
    ///
    /// # Errors
    /// `InvalidAttributeValue`, or a participant error.
    pub fn register_attach<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        stream_id: MsrpStreamId,
        declaration: MsrpDeclarationType,
        port: Option<PortId>,
    ) -> MrpResult<()> {
        self.with(cx, |participants, logic, cx| {
            logic.register_attach(participants, &mut cx.env, stream_id, declaration, port)
        })
    }

    /// DEREGISTER_ATTACH.request (35.2.3.1.7), on every port or one.
    ///
    /// # Errors
    /// None of its own; the signature matches the other primitives.
    pub fn deregister_attach<B: MsrpBridge, P: MsrpPeers>(
        &mut self,
        cx: &mut Context<'_, B, P>,
        stream_id: MsrpStreamId,
        port: Option<PortId>,
    ) -> MrpResult<()> {
        self.with(cx, |participants, logic, cx| {
            logic.deregister_attach(participants, &mut cx.env, stream_id, port);
            Ok(())
        })
    }
}
