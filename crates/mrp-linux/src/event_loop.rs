// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The daemon's single thread: epoll over every fd, deadlines from the core and the
//! platform, platform events fed to the controller.

use std::os::fd::AsFd;
use std::time::Duration;

use log::{debug, error, info};
use mrp::MrpController;
use mrp::model::MrpResult;

use crate::bridge::{LinuxBridge, MsrpEvent, PlatformEvent, Received};
use crate::error::Result;
use crate::poller::{Signals, Token};
#[cfg(feature = "rest-api")]
use crate::rest::RestServer;
use crate::sys;

/// The MRP controller over the Linux bridge.
pub type Controller = MrpController<LinuxBridge>;

const MAX_EVENTS: usize = 64;
/// Frames read from one socket per wakeup; the rest wait for the next (level-triggered).
const MAX_FRAMES_PER_WAKEUP: usize = 64;
const FRAME_BUFFER_SIZE: usize = 16 * 1024;
const MAX_DISPATCH_ROUNDS: usize = 16;

/// The `epoll_wait` timeout reaching `deadline`, rounded up so a wakeup is never early.
#[must_use]
pub fn epoll_timeout(now: Duration, deadline: Option<Duration>) -> i32 {
    let Some(deadline) = deadline else {
        return -1;
    };
    let ms = deadline.saturating_sub(now).as_nanos().div_ceil(1_000_000);
    i32::try_from(ms).unwrap_or(i32::MAX)
}

/// The monotonic clock the controller's deadlines are expressed in.
#[must_use]
pub fn monotonic_now() -> Duration {
    sys::monotonic_now()
}

fn log_error(operation: &str, result: MrpResult<()>) {
    if let Err(e) = result {
        debug!("{operation}: {e}");
    }
}

/// A port the core could not add, update or remove fully is not operational.
fn log_port_error(operation: &str, port: &str, result: MrpResult<()>) {
    if let Err(e) = result {
        error!("{operation} {port}: {e}");
    }
}

/// What one turn of the loop decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Turn {
    Continue,
    Stop,
}

pub struct EventLoop {
    controller: Controller,
    signals: Signals,
    frame: Vec<u8>,
    #[cfg(feature = "rest-api")]
    rest: Option<RestServer>,
}

impl EventLoop {
    /// Reads the bridge's ports into the controller; enable the applications first, as
    /// their group addresses decide the sockets.
    ///
    /// # Errors
    /// A signal, socket or netlink error.
    pub fn new(mut controller: Controller) -> Result<Self> {
        let signals = Signals::termination()?;
        controller
            .bridge()
            .poller()
            .add(signals.as_fd(), Token::SIGNAL)?;
        // before any receive socket opens, so the bridge never floods MVRP/MMRP meanwhile
        controller.start();
        let gptp = controller.msrp().is_some();
        controller.bridge_mut().set_gptp_tracking(gptp);
        let now = monotonic_now();
        controller.bridge_mut().start(now)?;
        let mut this = Self {
            controller,
            signals,
            frame: vec![0; FRAME_BUFFER_SIZE],
            #[cfg(feature = "rest-api")]
            rest: None,
        };
        this.dispatch(now);
        Ok(this)
    }

    #[must_use]
    pub fn controller(&self) -> &Controller {
        &self.controller
    }

    pub fn controller_mut(&mut self) -> &mut Controller {
        &mut self.controller
    }

    /// Serves the REST status API on `port` from this loop.
    ///
    /// # Errors
    /// The socket error, e.g. the port is in use.
    #[cfg(feature = "rest-api")]
    pub fn serve_rest(&mut self, port: u16) -> Result<()> {
        let server = RestServer::bind(port)?;
        server.register(self.controller.bridge().poller())?;
        self.rest = Some(server);
        Ok(())
    }

    fn next_deadline(&self) -> Option<Duration> {
        let deadline = [
            self.controller.next_deadline(),
            self.controller.bridge().next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min();
        #[cfg(feature = "rest-api")]
        let deadline = deadline
            .into_iter()
            .chain(self.rest.as_ref().and_then(RestServer::next_deadline))
            .min();
        deadline
    }

    /// Runs until SIGTERM or SIGINT.
    ///
    /// # Errors
    /// A fatal platform error, e.g. the bridge device was removed.
    pub fn run(&mut self) -> Result<()> {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; MAX_EVENTS];
        let mut ready = Vec::with_capacity(MAX_EVENTS);
        while self.turn(&mut events, &mut ready, None)? == Turn::Continue {}
        Ok(())
    }

    /// Waits for and handles one batch of events, waiting at most `max_wait` if given.
    pub(crate) fn turn(
        &mut self,
        events: &mut [libc::epoll_event],
        ready: &mut Vec<Token>,
        max_wait: Option<Duration>,
    ) -> Result<Turn> {
        let now = monotonic_now();
        self.controller.bridge_mut().flush(now);
        self.dispatch(now);
        let deadline = self.next_deadline();
        let deadline = match max_wait {
            Some(wait) => deadline.into_iter().chain([now + wait]).min(),
            None => deadline,
        };
        let timeout = epoll_timeout(now, deadline);
        self.controller
            .bridge()
            .poller()
            .wait(events, timeout, ready)?;
        let now = monotonic_now();
        for &token in ready.iter() {
            match token {
                Token::SIGNAL => {
                    if let Some(signal) = self.signals.next()? {
                        info!("received signal {signal}, shutting down");
                        return Ok(Turn::Stop);
                    }
                }
                Token::NETLINK | Token::NETLINK_TC => {
                    self.controller.bridge_mut().handle_netlink(now)?;
                }
                Token::PMC | Token::PMC_EVENTS => {
                    self.controller.bridge_mut().handle_ptp_readable(now, token);
                }
                Token::MSTP => self.controller.bridge_mut().handle_stp_readable(now),
                #[cfg(feature = "rest-api")]
                token if self.rest.as_ref().is_some_and(|rest| rest.owns(token)) => {
                    if let Some(rest) = self.rest.as_mut() {
                        let poller = self.controller.bridge().poller();
                        rest.handle_ready(poller, token, now, &self.controller);
                    }
                }
                token => self.receive(now, token),
            }
            self.dispatch(now);
        }
        self.controller.bridge_mut().handle_timeout(now)?;
        self.dispatch(now);
        self.controller.handle_timeout(now);
        #[cfg(feature = "rest-api")]
        if let Some(rest) = self.rest.as_mut() {
            rest.handle_timeout(self.controller.bridge().poller(), now);
        }
        Ok(Turn::Continue)
    }

    fn receive(&mut self, now: Duration, token: Token) {
        for _ in 0..MAX_FRAMES_PER_WAKEUP {
            match self.controller.bridge().recv(token, &mut self.frame) {
                Received::Frame(port, n) => {
                    let frame = self.frame.get(..n).unwrap_or_default();
                    log_error("frame", self.controller.handle_frame(now, port, frame));
                }
                Received::Empty | Received::Closed => return,
            }
        }
    }

    /// Feeds platform events to the controller until none remain.
    fn dispatch(&mut self, now: Duration) {
        for _ in 0..MAX_DISPATCH_ROUNDS {
            let events = self.controller.bridge_mut().take_events();
            if events.is_empty() {
                return;
            }
            for event in events {
                self.apply(now, event);
            }
        }
    }

    fn apply(&mut self, now: Duration, event: PlatformEvent) {
        let c = &mut self.controller;
        match event {
            PlatformEvent::Port(port) => {
                let name = port.name.clone();
                let added = c.port(port.id).is_none();
                let operation = if added { "adding" } else { "updating" };
                log_port_error(operation, &name, c.port_updated(now, port));
            }
            PlatformEvent::PortRemoved(id) => {
                let name = c
                    .port(id)
                    .map_or_else(|| id.to_string(), |p| p.name.clone());
                log_port_error("removing", &name, c.port_removed(now, id));
                c.bridge_mut().port_removal_applied(id);
            }
            PlatformEvent::VlanRegistrationChanged(id) => {
                if c.mvrp().is_some() && c.port(id).is_some() {
                    log_error(
                        "VLAN registration",
                        c.with_mvrp(now, |mvrp, cx| mvrp.vlan_registration_changed(cx, id)),
                    );
                }
            }
            PlatformEvent::StpStatus(id, status) => c.stp_status_changed(now, id, status),
            PlatformEvent::Msrp(event) => msrp_event(c, now, event),
        }
    }

    /// Withdraws the applications' state and the gPTP subscription; dropping the result
    /// closes every socket and removes the nftables table.
    #[must_use]
    pub fn shutdown(mut self) -> Controller {
        let now = monotonic_now();
        #[cfg(feature = "rest-api")]
        if let Some(mut rest) = self.rest.take() {
            rest.shutdown(self.controller.bridge().poller());
        }
        self.controller.shutdown(now);
        self.controller.bridge_mut().shutdown(now);
        self.controller.bridge_mut().flush(now);
        self.controller
    }
}

/// Where gPTP and SR class changes reach MSRP; a removed mqprio reports its last map.
fn msrp_event(c: &mut Controller, now: Duration, event: MsrpEvent) {
    if c.msrp().is_none() {
        debug!("no MSRP application for {event:?}");
        return;
    }
    match event {
        MsrpEvent::AsCapableChanged(port) if c.port(port).is_some() => {
            log_error(
                "asCapable change",
                c.with_msrp(now, |msrp, cx| msrp.as_capable_changed(cx, port)),
            );
        }
        MsrpEvent::PortLatencyChanged(port) => {
            log_error(
                "link delay change",
                c.with_msrp(now, |msrp, cx| msrp.port_latency_changed(cx, port)),
            );
        }
        MsrpEvent::SrClassPriorityMapChanged { port, map, .. } => log_error(
            "SR class priority map change",
            c.with_msrp(now, |msrp, cx| {
                msrp.sr_class_priority_map_changed(cx, port, map)
            }),
        ),
        MsrpEvent::AsCapableChanged(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_rounds_up_and_saturates() {
        let ms = Duration::from_millis;
        assert_eq!(epoll_timeout(ms(10), None), -1);
        assert_eq!(epoll_timeout(ms(10), Some(ms(5))), 0);
        assert_eq!(epoll_timeout(ms(10), Some(ms(10))), 0);
        assert_eq!(epoll_timeout(ms(10), Some(ms(210))), 200);
        let now = Duration::from_nanos(1);
        assert_eq!(epoll_timeout(now, Some(Duration::from_nanos(2))), 1);
        assert_eq!(
            epoll_timeout(ms(0), Some(Duration::from_secs(u64::MAX))),
            i32::MAX
        );
    }

    #[test]
    fn clock_is_monotonic() {
        let a = monotonic_now();
        let b = monotonic_now();
        assert!(b >= a);
    }
}
