// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! CIST port role and state from mstpd. A port's status is requested whenever its link
//! changes; once mstpd has answered, every port is also polled on a cadence, since a
//! role-only change has no netlink signal.

use std::collections::BTreeSet;
use std::os::fd::{AsFd, BorrowedFd};
use std::time::Duration;

use log::debug;
use mrp::model::{PortId, StpPortRole, StpPortState, StpPortStatus};
use mstp::{MstpClient, MstpEvent, PortRole, PortState};

#[must_use]
pub fn port_status(status: mstp::CistPortStatus) -> StpPortStatus {
    let role = match status.role {
        PortRole::Disabled => StpPortRole::Disabled,
        PortRole::Root => StpPortRole::Root,
        PortRole::Designated => StpPortRole::Designated,
        PortRole::Alternate => StpPortRole::Alternate,
        PortRole::Backup => StpPortRole::Backup,
        PortRole::Master => StpPortRole::Master,
    };
    let state = match status.state {
        PortState::Disabled => StpPortState::Disabled,
        PortState::Listening => StpPortState::Listening,
        PortState::Learning => StpPortState::Learning,
        PortState::Forwarding => StpPortState::Forwarding,
        PortState::Blocking => StpPortState::Blocking,
    };
    StpPortStatus { role, state }
}

pub struct StpMonitor {
    /// None if the client could not be created; mstpd itself may come and go.
    client: Option<MstpClient>,
    bridge_index: i32,
    interval: Duration,
    /// Set once mstpd has answered, cleared when no port is left to poll.
    next_poll: Option<Duration>,
    /// Ports with a request outstanding: each is cleared by its Status or Failed event.
    pending: BTreeSet<PortId>,
    /// Ports mstpd was too busy to take, asked again at `retry_at`.
    deferred: BTreeSet<PortId>,
    retry_at: Option<Duration>,
}

impl StpMonitor {
    #[must_use]
    pub fn new(bridge_index: u32, interval: Duration) -> Self {
        let client = MstpClient::new()
            .inspect_err(|e| debug!("STP: no mstpd client: {e}"))
            .ok();
        Self::with_client(client, bridge_index, interval)
    }

    fn with_client(client: Option<MstpClient>, bridge_index: u32, interval: Duration) -> Self {
        Self {
            client,
            bridge_index: i32::try_from(bridge_index).unwrap_or(i32::MAX),
            interval,
            next_poll: None,
            pending: BTreeSet::new(),
            deferred: BTreeSet::new(),
            retry_at: None,
        }
    }

    #[must_use]
    pub fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.client.as_ref().map(AsFd::as_fd)
    }

    /// Asks for a port's status unless a request is already outstanding.
    pub fn request(&mut self, now: Duration, port: PortId) {
        let Some(client) = self.client.as_mut() else {
            return;
        };
        let Ok(index) = i32::try_from(port.0) else {
            return;
        };
        if self.pending.contains(&port) {
            return;
        }
        match client.request_cist_port_status(now, self.bridge_index, index) {
            Ok(_) => {
                self.pending.insert(port);
                self.deferred.remove(&port);
            }
            Err(mstp::Error::Busy) => {
                self.deferred.insert(port);
                self.retry_at.get_or_insert(now + self.interval);
            }
            // other requests failed with the connection are reported as events
            Err(e) => debug!("STP: port {port} status not requested: {e}"),
        }
    }

    fn complete(&mut self, now: Duration, events: Vec<MstpEvent>) -> Vec<(PortId, StpPortStatus)> {
        let mut out = Vec::new();
        for event in events {
            match event {
                MstpEvent::Status {
                    port_index, status, ..
                } => {
                    let Ok(port) = u32::try_from(port_index).map(PortId) else {
                        continue;
                    };
                    self.pending.remove(&port);
                    // mstpd answered, so STP is present: keep polling roles
                    if self.next_poll.is_none() {
                        debug!("STP: starting port role poll");
                        self.next_poll = Some(now + self.interval);
                    }
                    out.push((port, port_status(status)));
                }
                MstpEvent::Failed {
                    port_index, error, ..
                } => {
                    if let Ok(index) = u32::try_from(port_index) {
                        self.pending.remove(&PortId(index));
                    }
                    debug!("STP: port {port_index} status failed: {error}");
                }
            }
        }
        out
    }

    pub fn handle_readable(&mut self, now: Duration) -> Vec<(PortId, StpPortStatus)> {
        let events = match self.client.as_mut() {
            Some(client) => client.handle_readable(now),
            None => return Vec::new(),
        };
        self.complete(now, events)
    }

    /// Expires requests, retries deferred ones and, when due, polls the `ports` given.
    pub fn handle_timeout(
        &mut self,
        now: Duration,
        ports: impl FnOnce() -> Vec<PortId>,
    ) -> Vec<(PortId, StpPortStatus)> {
        let events = match self.client.as_mut() {
            Some(client) => client.handle_timeout(now),
            None => return Vec::new(),
        };
        let out = self.complete(now, events);
        if self.retry_at.is_some_and(|at| at <= now) {
            self.retry_at = None;
            for port in std::mem::take(&mut self.deferred) {
                self.request(now, port);
            }
        }
        if self.next_poll.is_some_and(|at| at <= now) {
            let ports = ports();
            if ports.is_empty() {
                self.next_poll = None;
            } else {
                for port in ports {
                    self.request(now, port);
                }
                self.next_poll = Some(now + self.interval);
            }
        }
        out
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        let request = self.client.as_ref().and_then(MstpClient::next_deadline);
        [request, self.next_poll, self.retry_at]
            .into_iter()
            .flatten()
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping() {
        let status = port_status(mstp::CistPortStatus {
            role: PortRole::Designated,
            state: PortState::Learning,
        });
        assert_eq!(status.role, StpPortRole::Designated);
        assert_eq!(status.state, StpPortState::Learning);
    }

    #[test]
    fn no_poll_until_mstpd_answers() {
        let mut stp = StpMonitor::new(3, Duration::from_secs(1));
        // the abstract socket of mstpd is absent here, so requests fail and nothing polls
        stp.request(Duration::ZERO, PortId(5));
        assert!(
            stp.handle_timeout(Duration::from_secs(5), || vec![PortId(5)])
                .is_empty()
        );
        assert_eq!(stp.next_poll, None);
    }

    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    /// A stand-in mstpd on a unique abstract name.
    struct FakeMstpd {
        name: String,
        socket: UnixDatagram,
    }

    impl FakeMstpd {
        fn new(tag: &str) -> Self {
            let name = format!("mrp-linux-test-mstpd-{tag}-{}", std::process::id());
            let socket = Self::bind(&name);
            Self { name, socket }
        }

        /// The client pads abstract names to 107 octets, as mstpd binds them.
        fn bind(name: &str) -> UnixDatagram {
            let mut padded = name.as_bytes().to_vec();
            padded.resize(107, 0);
            let address = SocketAddr::from_abstract_name(padded).unwrap();
            let socket = UnixDatagram::bind_addr(&address).unwrap();
            socket.set_nonblocking(true).unwrap();
            socket
        }

        fn monitor(&self) -> StpMonitor {
            let client = MstpClient::with_server_name(&self.name).unwrap();
            StpMonitor::with_client(Some(client), 3, Duration::from_secs(1))
        }

        /// Takes every queued request without answering it.
        fn drain(&self) -> Vec<i32> {
            let mut asked = Vec::new();
            let mut buf = [0u8; 64];
            while let Ok((n, _)) = self.socket.recv_from(&mut buf) {
                assert_eq!(n, mstp::REQUEST_SIZE);
                asked.push(i32::from_ne_bytes(buf[24..28].try_into().unwrap()));
            }
            asked
        }

        /// Answers every queued request: `rejected` ports with an error result.
        fn answer(&self, rejected: &[i32]) -> Vec<i32> {
            let mut asked = Vec::new();
            let mut buf = [0u8; 64];
            while let Ok((n, from)) = self.socket.recv_from(&mut buf) {
                assert_eq!(n, mstp::REQUEST_SIZE);
                let port = i32::from_ne_bytes(buf[24..28].try_into().unwrap());
                let res = if rejected.contains(&port) { -1 } else { 0 };
                let mut reply: Vec<u8> = [105, 8, 136, 0, res]
                    .iter()
                    .flat_map(|v: &i32| v.to_ne_bytes())
                    .collect();
                let mut status = vec![0u8; mstp::CIST_PORT_STATUS_SIZE];
                let state = i32::from(PortState::Forwarding).to_ne_bytes();
                let role = i32::from(PortRole::Designated).to_ne_bytes();
                status[mstp::STATE_OFFSET..mstp::STATE_OFFSET + 4].copy_from_slice(&state);
                status[mstp::ROLE_OFFSET..mstp::ROLE_OFFSET + 4].copy_from_slice(&role);
                reply.extend_from_slice(&status);
                self.socket.send_to_addr(&reply, &from).unwrap();
                asked.push(port);
            }
            asked
        }
    }

    /// Reads replies until `n` statuses or failures have come back.
    fn collect(stp: &mut StpMonitor, n: usize) -> Vec<PortId> {
        let mut out = Vec::new();
        for _ in 0..1000 {
            out.extend(
                stp.handle_readable(Duration::ZERO)
                    .into_iter()
                    .map(|(p, _)| p),
            );
            if out.len() >= n || stp.pending.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        out
    }

    #[test]
    fn a_failed_send_frees_every_pending_port() {
        let mstpd = FakeMstpd::new("restart");
        let mut stp = mstpd.monitor();
        let t0 = Duration::ZERO;
        stp.request(t0, PortId(5));
        stp.request(t0, PortId(6));
        assert_eq!(stp.pending, [PortId(5), PortId(6)].into());
        // mstpd exits before answering; the next send fails and drops the connection
        let name = mstpd.name.clone();
        drop(mstpd);
        stp.request(t0, PortId(7));
        // the dropped requests come back as failures at once
        assert_eq!(stp.next_deadline(), Some(Duration::ZERO));
        assert!(stp.handle_timeout(t0, Vec::new).is_empty());
        assert!(stp.pending.is_empty());
        // mstpd returns: every port can be asked again
        let mstpd = FakeMstpd {
            socket: FakeMstpd::bind(&name),
            name,
        };
        for port in [5, 6, 7] {
            stp.request(t0, PortId(port));
        }
        assert_eq!(mstpd.answer(&[]), vec![5, 6, 7]);
        let answered = collect(&mut stp, 3);
        assert_eq!(answered, [PortId(5), PortId(6), PortId(7)]);
        // and, having answered, mstpd is polled
        assert!(stp.next_poll.is_some());
    }

    #[test]
    fn a_rejected_reply_fails_only_its_port() {
        let mstpd = FakeMstpd::new("reject");
        let mut stp = mstpd.monitor();
        for port in [5, 6, 7] {
            stp.request(Duration::ZERO, PortId(port));
        }
        assert_eq!(mstpd.answer(&[6]), vec![5, 6, 7]);
        let answered = collect(&mut stp, 2);
        assert_eq!(answered, [PortId(5), PortId(7)]);
        assert!(stp.pending.is_empty());
        // the rejected port is asked again on the next request
        stp.request(Duration::ZERO, PortId(6));
        assert_eq!(mstpd.answer(&[]), vec![6]);
    }

    #[test]
    fn a_busy_mstpd_is_asked_again_on_the_next_poll() {
        let mstpd = FakeMstpd::new("busy");
        let mut stp = mstpd.monitor();
        // fill mstpd's queue until a send would block
        let mut port = 1;
        while stp.deferred.is_empty() {
            stp.request(Duration::ZERO, PortId(port));
            port += 1;
            assert!(port < 100_000, "mstpd's queue never filled");
        }
        let busy = PortId(port - 1);
        assert!(!stp.pending.contains(&busy));
        let retry = stp.next_deadline().unwrap();
        assert!(retry > Duration::ZERO);
        // mstpd catches up (its replies could fill our own queue, so it sends none); the
        // deferred port goes out when its retry is due
        let asked = mstpd.drain();
        assert!(!asked.contains(&i32::try_from(busy.0).unwrap()));
        let _ = stp.handle_timeout(retry, Vec::new);
        assert!(stp.pending.contains(&busy));
        assert!(stp.deferred.is_empty());
        assert_eq!(mstpd.answer(&[]), vec![i32::try_from(busy.0).unwrap()]);
    }
}
