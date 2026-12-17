// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Non-blocking ptp4l management client, driven by an external event loop.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crate::Error;
use crate::datasets::{Event, ManagementData, SubscribeEventsNp};
use crate::events::{Notification, Step, SubscriptionState, Transition};
use crate::message::{ManagementMessage, ManagementTlv};
use crate::sys;
use crate::types::{ActionField, ClockIdentity, ManagementErrorId, ManagementId, PortIdentity};

pub const DEFAULT_UDS_PATH: &str = "/var/run/ptp/ptp4l";
/// ptp4l serves the read-write socket to root only.
pub const DEFAULT_UDS_RO_PATH: &str = "/var/run/ptp/ptp4lro";
/// 802.1AS; ptp4l drops management messages with another transportSpecific.
pub const DEFAULT_TRANSPORT_SPECIFIC: u8 = 1;
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(100);
pub const DEFAULT_SUBSCRIPTION_DURATION: u16 = 30;

const RECEIVE_BUFFER_SIZE: usize = 2048;
const MAX_DATAGRAMS_PER_READ: usize = 1024;
/// How soon a subscription renewal that found ptp4l busy is tried again.
const BUSY_RETRY: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    Codec(Error),
    /// ptp4l's receive queue is full; nothing was sent, so retry later.
    Busy,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Codec(e) => write!(f, "{e}"),
            Self::Busy => f.write_str("ptp4l is busy"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Error> for ClientError {
    fn from(e: Error) -> Self {
        Self::Codec(e)
    }
}

/// A request's PTP sequence ID, unique per client until it wraps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SequenceId(pub u16);

impl std::fmt::Display for SequenceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What was asked, returned with every response or failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestInfo {
    pub sequence_id: SequenceId,
    pub action: ActionField,
    pub management_id: ManagementId,
    pub domain_number: u8,
    pub target: PortIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    /// ptp4l answered with a `MANAGEMENT_ERROR_STATUS` TLV.
    Management(ManagementErrorId),
    TimedOut,
    /// The reply carried an action other than RESPONSE or ACKNOWLEDGE.
    UnexpectedAction(ActionField),
    Malformed(Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PmcEvent {
    Response {
        request: RequestInfo,
        data: ManagementData,
    },
    Failed {
        request: RequestInfo,
        error: RequestError,
    },
    Notification(Notification),
    /// ptp4l now holds the subscription (first time, or again after loss).
    Subscribed,
    /// ptp4l missed two renewals in a row; no events until the next Subscribed.
    Unsubscribed,
    /// ptp4l refused the subscription (e.g. on the read-only socket); it is dropped.
    SubscriptionRefused(ManagementErrorId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    User,
    Probe,
    Set { was_held: bool },
    Discard,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    info: RequestInfo,
    deadline: Duration,
    owner: Owner,
}

#[derive(Debug, Clone, Copy)]
struct Subscription {
    state: SubscriptionState,
    request: SubscribeEventsNp,
    domain_number: u8,
    /// None while a probe or SET is in flight.
    next_renewal: Option<Duration>,
}

pub struct PmcClient {
    socket: UnixDatagram,
    path: PathBuf,
    transport_specific: u8,
    source_port_identity: PortIdentity,
    next_sequence_id: u16,
    request_timeout: Duration,
    pending: Vec<Pending>,
    subscription: Option<Subscription>,
}

static NEXT_SUBSCRIBER: AtomicU32 = AtomicU32::new(0);

/// 1...255 in turn: index 0 is every request client's identity.
fn allocate_subscriber() -> u8 {
    let n = NEXT_SUBSCRIBER.fetch_add(1, Ordering::Relaxed);
    u8::try_from(n % u32::from(u8::MAX)).unwrap_or(0) + 1
}

/// ptp4l keys subscriptions on source port identity; pmc derives it from the pid.
fn make_source_port_identity(subscriber: u8) -> PortIdentity {
    let pid = std::process::id();
    let p = pid.to_be_bytes();
    PortIdentity::new(
        ClockIdentity([0, 0, 0, 0, 0, subscriber, p[0], p[1]]),
        u16::from_be_bytes([p[2], p[3]]),
    )
}

impl PmcClient {
    /// The socket path used when none is given: depends on the effective uid.
    pub fn default_path() -> &'static str {
        if sys::is_root() {
            DEFAULT_UDS_PATH
        } else {
            DEFAULT_UDS_RO_PATH
        }
    }

    /// A request client; ptp4l never notifies it.
    pub fn open(path: Option<&Path>, transport_specific: u8) -> Result<Self, ClientError> {
        Self::open_as(path, transport_specific, 0)
    }

    /// An event subscriber, with a source port identity of its own.
    pub fn open_subscriber(
        path: Option<&Path>,
        transport_specific: u8,
    ) -> Result<Self, ClientError> {
        Self::open_as(path, transport_specific, allocate_subscriber())
    }

    fn open_as(
        path: Option<&Path>,
        transport_specific: u8,
        subscriber: u8,
    ) -> Result<Self, ClientError> {
        if transport_specific > 0x0F {
            return Err(Error::ValueTooLarge.into());
        }
        let path = path.map_or_else(|| PathBuf::from(Self::default_path()), Path::to_path_buf);
        Ok(Self {
            socket: sys::autobound_datagram()?,
            path,
            transport_specific,
            source_port_identity: make_source_port_identity(subscriber),
            next_sequence_id: 1,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            pending: Vec::new(),
            subscription: None,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn transport_specific(&self) -> u8 {
        self.transport_specific
    }

    pub fn source_port_identity(&self) -> PortIdentity {
        self.source_port_identity
    }

    /// The kernel-assigned abstract name (without the leading NUL).
    pub fn local_abstract_name(&self) -> Option<Vec<u8>> {
        let addr = self.socket.local_addr().ok()?;
        addr.as_abstract_name().map(<[u8]>::to_vec)
    }

    pub fn set_request_timeout(&mut self, timeout: Duration) {
        self.request_timeout = timeout;
    }

    pub fn pending_requests(&self) -> usize {
        self.pending
            .iter()
            .filter(|p| p.owner == Owner::User)
            .count()
    }

    /// Forgets a request; a late reply to it is then dropped.
    pub fn cancel(&mut self, sequence_id: SequenceId) -> bool {
        let before = self.pending.len();
        self.pending
            .retain(|p| !(p.owner == Owner::User && p.info.sequence_id == sequence_id));
        before != self.pending.len()
    }

    fn allocate_sequence_id(&mut self) -> SequenceId {
        if self.next_sequence_id == 0 {
            self.next_sequence_id = 1;
        }
        let id = self.next_sequence_id;
        self.next_sequence_id = self.next_sequence_id.wrapping_add(1);
        SequenceId(id)
    }

    fn send(
        &mut self,
        now: Duration,
        action: ActionField,
        domain_number: u8,
        target: PortIdentity,
        tlv: ManagementTlv,
        owner: Owner,
    ) -> Result<SequenceId, ClientError> {
        let ManagementTlv::Management { id, .. } = tlv else {
            return Err(Error::InvalidManagementTlvType.into());
        };
        let sequence_id = self.allocate_sequence_id();
        let message = ManagementMessage::request(
            self.transport_specific,
            domain_number,
            self.source_port_identity,
            target,
            sequence_id.0,
            action,
            tlv,
        );
        let bytes = message.to_bytes()?;
        loop {
            match self.socket.send_to(&bytes, &self.path) {
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Err(ClientError::Busy),
                Err(e) => return Err(e.into()),
            }
        }
        // a wrapped sequence ID supersedes whatever still waits on it
        self.pending.retain(|p| p.info.sequence_id != sequence_id);
        self.pending.push(Pending {
            info: RequestInfo {
                sequence_id,
                action,
                management_id: id,
                domain_number,
                target,
            },
            deadline: now + self.request_timeout,
            owner,
        });
        Ok(sequence_id)
    }

    /// Sends a request with the given TLV and returns its sequence ID; on `Err`
    /// nothing is pending, and [`ClientError::Busy`] means retry later.
    pub fn request(
        &mut self,
        now: Duration,
        action: ActionField,
        domain_number: u8,
        target: PortIdentity,
        tlv: ManagementTlv,
    ) -> Result<SequenceId, ClientError> {
        self.send(now, action, domain_number, target, tlv, Owner::User)
    }

    pub fn request_get(
        &mut self,
        now: Duration,
        domain_number: u8,
        target: PortIdentity,
        id: ManagementId,
    ) -> Result<SequenceId, ClientError> {
        self.request(
            now,
            ActionField::Get,
            domain_number,
            target,
            ManagementTlv::empty(id),
        )
    }

    pub fn request_set(
        &mut self,
        now: Duration,
        domain_number: u8,
        target: PortIdentity,
        data: &ManagementData,
    ) -> Result<SequenceId, ClientError> {
        let tlv = ManagementTlv::with_data(data)?;
        self.request(now, ActionField::Set, domain_number, target, tlv)
    }

    pub fn request_command(
        &mut self,
        now: Duration,
        domain_number: u8,
        target: PortIdentity,
        id: ManagementId,
    ) -> Result<SequenceId, ClientError> {
        self.request(
            now,
            ActionField::Command,
            domain_number,
            target,
            ManagementTlv::empty(id),
        )
    }

    fn get_clock(
        &mut self,
        now: Duration,
        domain: u8,
        id: ManagementId,
    ) -> Result<SequenceId, ClientError> {
        self.request_get(now, domain, PortIdentity::WILDCARD, id)
    }

    fn get_port(
        &mut self,
        now: Duration,
        domain: u8,
        port_number: u16,
        id: ManagementId,
    ) -> Result<SequenceId, ClientError> {
        self.request_get(now, domain, PortIdentity::port(port_number), id)
    }

    pub fn request_null(&mut self, now: Duration, domain: u8) -> Result<SequenceId, ClientError> {
        self.get_clock(now, domain, ManagementId::NullPtpManagement)
    }

    pub fn request_default_data_set(
        &mut self,
        now: Duration,
        domain: u8,
    ) -> Result<SequenceId, ClientError> {
        self.get_clock(now, domain, ManagementId::DefaultDataSet)
    }

    pub fn request_current_data_set(
        &mut self,
        now: Duration,
        domain: u8,
    ) -> Result<SequenceId, ClientError> {
        self.get_clock(now, domain, ManagementId::CurrentDataSet)
    }

    pub fn request_parent_data_set(
        &mut self,
        now: Duration,
        domain: u8,
    ) -> Result<SequenceId, ClientError> {
        self.get_clock(now, domain, ManagementId::ParentDataSet)
    }

    pub fn request_priority1(
        &mut self,
        now: Duration,
        domain: u8,
    ) -> Result<SequenceId, ClientError> {
        self.get_clock(now, domain, ManagementId::Priority1)
    }

    pub fn request_time_status_np(
        &mut self,
        now: Duration,
        domain: u8,
    ) -> Result<SequenceId, ClientError> {
        self.get_clock(now, domain, ManagementId::TimeStatusNp)
    }

    pub fn request_subscribe_events_np(
        &mut self,
        now: Duration,
        domain: u8,
    ) -> Result<SequenceId, ClientError> {
        self.get_clock(now, domain, ManagementId::SubscribeEventsNp)
    }

    pub fn request_port_data_set(
        &mut self,
        now: Duration,
        domain: u8,
        port_number: u16,
    ) -> Result<SequenceId, ClientError> {
        self.get_port(now, domain, port_number, ManagementId::PortDataSet)
    }

    pub fn request_port_data_set_np(
        &mut self,
        now: Duration,
        domain: u8,
        port_number: u16,
    ) -> Result<SequenceId, ClientError> {
        self.get_port(now, domain, port_number, ManagementId::PortDataSetNp)
    }

    pub fn request_port_properties_np(
        &mut self,
        now: Duration,
        domain: u8,
        port_number: u16,
    ) -> Result<SequenceId, ClientError> {
        self.get_port(now, domain, port_number, ManagementId::PortPropertiesNp)
    }

    pub fn request_cmlds_info_np(
        &mut self,
        now: Duration,
        domain: u8,
        port_number: u16,
    ) -> Result<SequenceId, ClientError> {
        self.get_port(now, domain, port_number, ManagementId::CmldsInfoNp)
    }

    /// Starts (or restarts) keeping `events` subscribed; the first attempt
    /// runs from the next `handle_timeout(now)`.
    pub fn subscribe(&mut self, now: Duration, events: &[Event], duration: u16, domain: u8) {
        self.drop_internal_requests();
        let state = SubscriptionState::new(duration);
        self.subscription = Some(Subscription {
            state,
            request: SubscribeEventsNp::new(state.duration(), events),
            domain_number: domain,
            next_renewal: Some(now),
        });
    }

    /// Stops renewing and asks ptp4l (best effort) to drop the subscription.
    pub fn unsubscribe(&mut self, now: Duration) {
        let Some(sub) = self.subscription.take() else {
            return;
        };
        self.drop_internal_requests();
        let data = ManagementData::SubscribeEventsNp(SubscribeEventsNp::new(0, &[]));
        if let Ok(tlv) = ManagementTlv::with_data(&data) {
            let target = PortIdentity::WILDCARD;
            let action = ActionField::Set;
            let _ = self.send(now, action, sub.domain_number, target, tlv, Owner::Discard);
        }
    }

    /// Whether ptp4l is known to hold the subscription.
    pub fn is_subscribed(&self) -> bool {
        self.subscription.is_some_and(|s| s.state.is_subscribed())
    }

    fn drop_internal_requests(&mut self) {
        self.pending.retain(|p| p.owner == Owner::User);
    }

    /// The earliest time `handle_timeout` has work to do.
    pub fn next_deadline(&self) -> Option<Duration> {
        let renewal = self.subscription.and_then(|s| s.next_renewal);
        self.pending.iter().map(|p| p.deadline).chain(renewal).min()
    }

    pub fn handle_timeout(&mut self, now: Duration) -> Vec<PmcEvent> {
        let mut out = Vec::new();
        let (expired, live): (Vec<_>, Vec<_>) =
            self.pending.drain(..).partition(|p| p.deadline <= now);
        self.pending = live;
        for p in expired {
            self.complete(now, p, Err(RequestError::TimedOut), &mut out);
        }
        if self
            .subscription
            .and_then(|s| s.next_renewal)
            .is_some_and(|at| at <= now)
        {
            self.renew(now, &mut out);
        }
        out
    }

    /// Drains the socket; call when the fd is readable.
    pub fn handle_readable(&mut self, now: Duration) -> Vec<PmcEvent> {
        let mut out = Vec::new();
        let mut buf = [0u8; RECEIVE_BUFFER_SIZE];
        for _ in 0..MAX_DATAGRAMS_PER_READ {
            match self.socket.recv(&mut buf) {
                Ok(n) => self.receive(now, &buf[..n], &mut out),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        out
    }

    fn take_pending(
        &mut self,
        sequence_id: SequenceId,
        id: Option<ManagementId>,
    ) -> Option<Pending> {
        // an unsolicited response carries ptp4l's own sequence IDs, so match the ID too
        let index = self.pending.iter().position(|p| {
            p.info.sequence_id == sequence_id && id.is_none_or(|id| id == p.info.management_id)
        })?;
        Some(self.pending.remove(index))
    }

    // a datagram that cannot be attributed to a request is dropped
    fn receive(&mut self, now: Duration, bytes: &[u8], out: &mut Vec<PmcEvent>) {
        let Ok(message) = ManagementMessage::parse(bytes) else {
            return;
        };
        let header = &message.header;
        if header.major_sdo_id != self.transport_specific {
            return;
        }
        match &message.tlv {
            ManagementTlv::Error { error, .. } => {
                if let Some(p) = self.take_pending(SequenceId(header.sequence_id), None) {
                    self.complete(now, p, Err(RequestError::Management(*error)), out);
                }
            }
            ManagementTlv::Management { id, .. } => {
                if let Some(p) = self.take_pending(SequenceId(header.sequence_id), Some(*id)) {
                    let result = match message.action {
                        ActionField::Response | ActionField::Acknowledge => {
                            message.tlv.data().map_err(RequestError::Malformed)
                        }
                        action => Err(RequestError::UnexpectedAction(action)),
                    };
                    self.complete(now, p, result, out);
                } else if self.subscription.is_some()
                    && let Ok(Some(n)) = Notification::from_message(&message)
                {
                    out.push(PmcEvent::Notification(n));
                }
            }
        }
    }

    fn complete(
        &mut self,
        now: Duration,
        pending: Pending,
        result: Result<ManagementData, RequestError>,
        out: &mut Vec<PmcEvent>,
    ) {
        let request = pending.info;
        match pending.owner {
            Owner::User => out.push(match result {
                Ok(data) => PmcEvent::Response { request, data },
                Err(error) => PmcEvent::Failed { request, error },
            }),
            Owner::Discard => {}
            Owner::Probe => match result {
                Ok(ManagementData::SubscribeEventsNp(reply)) => {
                    let Some(sub) = self.subscription else { return };
                    let was_held = reply.holds(&sub.request);
                    if let Err(e) = self.send_subscription_set(now, was_held) {
                        self.subscription_send_failed(now, &e, out);
                    }
                }
                Err(RequestError::Management(e)) => self.subscription_refused(e, out),
                _ => self.subscription_failed(now, out),
            },
            Owner::Set { was_held } => match result {
                Ok(_) => {
                    if let Some(sub) = self.subscription.as_mut() {
                        let step = sub.state.renewed(was_held);
                        self.apply_step(now, step, out);
                    }
                }
                Err(RequestError::Management(e)) => self.subscription_refused(e, out),
                Err(_) => self.subscription_failed(now, out),
            },
        }
    }

    fn send_subscription_set(
        &mut self,
        now: Duration,
        was_held: bool,
    ) -> Result<SequenceId, ClientError> {
        let Some(sub) = self.subscription else {
            return Err(Error::InvalidManagementTlvType.into());
        };
        let tlv = ManagementTlv::with_data(&ManagementData::SubscribeEventsNp(sub.request))?;
        let owner = Owner::Set { was_held };
        let target = PortIdentity::WILDCARD;
        self.send(now, ActionField::Set, sub.domain_number, target, tlv, owner)
    }

    fn renew(&mut self, now: Duration, out: &mut Vec<PmcEvent>) {
        let Some(sub) = self.subscription.as_mut() else {
            return;
        };
        sub.next_renewal = None;
        let (domain, probe) = (sub.domain_number, sub.state.needs_probe());
        let sent = if probe {
            let tlv = ManagementTlv::empty(ManagementId::SubscribeEventsNp);
            let target = PortIdentity::WILDCARD;
            self.send(now, ActionField::Get, domain, target, tlv, Owner::Probe)
        } else {
            self.send_subscription_set(now, false)
        };
        if let Err(e) = sent {
            self.subscription_send_failed(now, &e, out);
        }
    }

    /// A busy ptp4l is no sign that it is gone: renew again shortly.
    fn subscription_send_failed(
        &mut self,
        now: Duration,
        e: &ClientError,
        out: &mut Vec<PmcEvent>,
    ) {
        match (e, self.subscription.as_mut()) {
            (ClientError::Busy, Some(sub)) => sub.next_renewal = Some(now + BUSY_RETRY),
            _ => self.subscription_failed(now, out),
        }
    }

    fn subscription_failed(&mut self, now: Duration, out: &mut Vec<PmcEvent>) {
        if let Some(sub) = self.subscription.as_mut() {
            let step = sub.state.failed();
            self.apply_step(now, step, out);
        }
    }

    fn subscription_refused(&mut self, error: ManagementErrorId, out: &mut Vec<PmcEvent>) {
        if self.subscription.take().is_some() {
            self.drop_internal_requests();
            out.push(PmcEvent::SubscriptionRefused(error));
        }
    }

    fn apply_step(&mut self, now: Duration, step: Step, out: &mut Vec<PmcEvent>) {
        if let Some(sub) = self.subscription.as_mut() {
            sub.next_renewal = Some(now + step.delay);
        }
        match step.transition {
            Some(Transition::Subscribed) => out.push(PmcEvent::Subscribed),
            Some(Transition::Unsubscribed) => out.push(PmcEvent::Unsubscribed),
            None => {}
        }
    }
}

impl AsRawFd for PmcClient {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

impl AsFd for PmcClient {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}
