// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! gPTP link state from ptp4l: asCapable and meanLinkDelay per bridge port, pushed by
//! SUBSCRIBE_EVENTS_NP where ptp4l supports it and polled otherwise. Nothing blocks:
//! queries answer from the cache; tracked ports are refreshed by requests sent from the loop.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use log::{debug, info};
use mrp::model::PortId;
use pmc::{CmldsInfoNp, DelayMechanism, Event, ManagementData, Notification, PmcClient, PmcEvent};

use crate::poller::{Poller, Token};

const DOMAIN: u8 = 0;
/// Renewed every third of this, which notices a restarted ptp4l within 20 s.
const SUBSCRIPTION_DURATION: u16 = 60;
/// Cadence at which tracked ports missing a value, or not pushed, are re-requested.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// A request the cache wants sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    DefaultDataSet,
    PortProperties(u16),
    /// `PORT_DATA_SET` to learn the delay mechanism before fetching pushed state.
    PushedPortDataSet(u16),
    PushedCmlds(u16),
    PolledAsCapable(u16),
    PolledPortDataSet(u16),
}

/// A cached value of a port changed, or became known: the consumer should re-read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtpChange {
    AsCapable(PortId),
    MeanLinkDelay(PortId),
}

#[derive(Debug, Clone, Copy, Default)]
struct Polled {
    as_capable: Option<bool>,
    mean_link_delay: Option<i64>,
}

/// The gPTP cache, free of I/O: tracking and refreshes queue requests, replies and events
/// update it, and queries only read it.
#[derive(Debug, Default)]
pub struct PtpCache {
    wants_events: bool,
    subscribed: bool,
    /// Bumped on every (un)subscription; a reply sent before the bump is discarded.
    generation: u64,
    /// Bridge ports whose gPTP state is kept, by interface name.
    tracked: BTreeMap<PortId, String>,
    port_numbers: BTreeMap<PortId, u16>,
    /// Tracked ports awaiting discovery.
    wanted: BTreeSet<PortId>,
    /// Pushed state, by PTP port number, kept current by notifications while subscribed.
    link_states: BTreeMap<u16, CmldsInfoNp>,
    /// Common_P2P ports take asCapable from CMLDS with no notification, so stay polled.
    polled_ports: BTreeSet<u16>,
    /// Polled values; none for a port with pushed state, so a lost push reads unknown.
    polled: BTreeMap<u16, Polled>,
    pending: BTreeMap<u16, (Query, u64)>,
    outbox: Vec<Query>,
    changes: Vec<PtpChange>,
}

impl PtpCache {
    fn in_flight(&self, query: Query) -> bool {
        self.outbox.contains(&query)
            || self
                .pending
                .values()
                .any(|&(q, g)| q == query && g == self.generation)
    }

    fn request(&mut self, query: Query) {
        if !self.in_flight(query) {
            self.outbox.push(query);
        }
    }

    fn discovering(&self) -> bool {
        let discovery = |q: &Query| matches!(q, Query::DefaultDataSet | Query::PortProperties(_));
        self.outbox.iter().any(discovery)
            || self
                .pending
                .values()
                .any(|(q, g)| *g == self.generation && discovery(q))
    }

    /// Whether a port has been tracked, which asks for the event subscription.
    #[must_use]
    pub fn wants_events(&self) -> bool {
        self.wants_events
    }

    #[must_use]
    pub fn is_tracking(&self) -> bool {
        !self.tracked.is_empty()
    }

    /// Keeps a port's gPTP state from now on, requesting whatever is missing.
    pub fn track(&mut self, port: PortId, name: &str) {
        self.wants_events = true;
        if self.tracked.get(&port).is_none_or(|n| n != name) {
            self.tracked.insert(port, name.to_owned());
            self.port_numbers.remove(&port);
        }
        self.refresh_port(port);
    }

    pub fn untrack(&mut self, port: PortId) {
        self.tracked.remove(&port);
        self.port_numbers.remove(&port);
        self.wanted.remove(&port);
    }

    /// Requests every tracked port's missing or polled values.
    pub fn refresh_all(&mut self) {
        let ports: Vec<PortId> = self.tracked.keys().copied().collect();
        for port in ports {
            self.refresh_port(port);
        }
    }

    fn refresh_port(&mut self, port: PortId) {
        if let Some(&n) = self.port_numbers.get(&port) {
            self.refresh(n);
        } else if self.tracked.contains_key(&port) {
            self.wanted.insert(port);
            if !self.discovering() {
                self.request(Query::DefaultDataSet);
            }
        }
    }

    fn pushed_state(&self, n: u16) -> Option<&CmldsInfoNp> {
        if !self.subscribed || self.polled_ports.contains(&n) {
            return None;
        }
        self.link_states.get(&n)
    }

    /// Pushed state, fetching it on a miss while subscribed.
    fn fetch_pushed(&mut self, n: u16) -> Option<CmldsInfoNp> {
        if !self.subscribed || self.polled_ports.contains(&n) {
            return None;
        }
        if let Some(&state) = self.link_states.get(&n) {
            return Some(state);
        }
        if !self.in_flight(Query::PushedCmlds(n)) {
            self.request(Query::PushedPortDataSet(n));
        }
        None
    }

    #[must_use]
    pub fn as_capable(&self, port: PortId) -> Option<bool> {
        let n = *self.port_numbers.get(&port)?;
        if let Some(state) = self.pushed_state(n) {
            return Some(state.as_capable != 0);
        }
        self.polled.get(&n)?.as_capable
    }

    /// meanLinkDelay as a PTP TimeInterval (ns scaled by 2^16).
    #[must_use]
    pub fn mean_link_delay(&self, port: PortId) -> Option<i64> {
        let n = *self.port_numbers.get(&port)?;
        if let Some(state) = self.pushed_state(n) {
            return Some(state.mean_link_delay);
        }
        self.polled.get(&n)?.mean_link_delay
    }

    #[must_use]
    pub fn notifies_as_capable(&self, port: PortId) -> bool {
        self.port_numbers
            .get(&port)
            .is_some_and(|&n| self.pushed_state(n).is_some())
    }

    pub fn take_outbox(&mut self) -> Vec<Query> {
        std::mem::take(&mut self.outbox)
    }

    pub fn take_changes(&mut self) -> Vec<PtpChange> {
        std::mem::take(&mut self.changes)
    }

    /// A queued query went out with this sequence ID.
    pub fn sent(&mut self, sequence_id: u16, query: Query) {
        self.pending.insert(sequence_id, (query, self.generation));
    }

    /// A queued query could not be sent.
    pub fn send_failed(&mut self, query: Query) {
        self.failed(query);
    }

    /// Queued queries ptp4l had no room for, to go out on a later turn.
    pub fn requeue(&mut self, queries: Vec<Query>) {
        for query in queries {
            self.request(query);
        }
    }

    /// A reply (or failure) to a request client sequence ID.
    pub fn handle_reply(&mut self, sequence_id: u16, reply: Option<ManagementData>) {
        let Some((query, generation)) = self.pending.remove(&sequence_id) else {
            return;
        };
        // it straddled a (un)subscription: ports may have been renumbered
        if generation != self.generation {
            return;
        }
        match reply {
            Some(data) => self.reply(query, data),
            None => self.failed(query),
        }
    }

    fn reply(&mut self, query: Query, data: ManagementData) {
        match (query, data) {
            (Query::DefaultDataSet, ManagementData::DefaultDataSet(dds)) => {
                for n in 1..=dds.number_ports {
                    self.request(Query::PortProperties(n));
                }
            }
            (Query::PortProperties(n), ManagementData::PortPropertiesNp(properties)) => {
                let interface = properties.interface.as_bytes();
                let found: Vec<PortId> = self
                    .wanted
                    .iter()
                    .copied()
                    .filter(|port| {
                        self.tracked
                            .get(port)
                            .is_some_and(|name| name.as_bytes() == interface)
                    })
                    .collect();
                for port in found {
                    self.wanted.remove(&port);
                    self.port_numbers.insert(port, n);
                    self.refresh(n);
                }
            }
            (Query::PushedPortDataSet(n), ManagementData::PortDataSet(pds)) => {
                if pds.delay_mechanism == DelayMechanism::CommonP2p {
                    self.polled_ports.insert(n);
                    self.poll(n);
                } else {
                    self.request(Query::PushedCmlds(n));
                }
            }
            (Query::PushedCmlds(n), ManagementData::CmldsInfoNp(info)) => {
                // a notification that arrived meanwhile is newer than this reply
                if let Entry::Vacant(slot) = self.link_states.entry(n) {
                    slot.insert(info);
                    self.polled.remove(&n);
                    self.changed(n, true, true);
                }
            }
            (Query::PolledAsCapable(n), ManagementData::PortDataSetNp(ds)) => {
                let value = Some(ds.as_capable != 0);
                let polled = self.polled.entry(n).or_default();
                if polled.as_capable != value {
                    polled.as_capable = value;
                    self.changed(n, true, false);
                }
            }
            (Query::PolledPortDataSet(n), ManagementData::PortDataSet(pds)) => {
                let value = Some(pds.mean_link_delay);
                let polled = self.polled.entry(n).or_default();
                if polled.mean_link_delay != value {
                    polled.mean_link_delay = value;
                    self.changed(n, false, true);
                }
            }
            (query, _) => debug!("PTP: unexpected reply to {query:?}"),
        }
    }

    fn failed(&mut self, query: Query) {
        // ptp4l without NOTIFY_CMLDS (< 4.3) lacks CMLDS_INFO_NP: poll instead
        if let Query::PushedPortDataSet(n) | Query::PushedCmlds(n) = query {
            self.poll(n);
        }
    }

    fn refresh(&mut self, n: u16) {
        if self.fetch_pushed(n).is_none() {
            self.poll(n);
        }
    }

    fn poll(&mut self, n: u16) {
        self.request(Query::PolledAsCapable(n));
        self.request(Query::PolledPortDataSet(n));
    }

    fn ports_numbered(&self, n: u16) -> impl Iterator<Item = PortId> + '_ {
        self.port_numbers
            .iter()
            .filter(move |(_, number)| **number == n)
            .map(|(&port, _)| port)
    }

    fn changed(&mut self, n: u16, as_capable: bool, mean_link_delay: bool) {
        let ports: Vec<PortId> = self.ports_numbered(n).collect();
        for port in ports {
            if as_capable {
                self.changes.push(PtpChange::AsCapable(port));
            }
            if mean_link_delay {
                self.changes.push(PtpChange::MeanLinkDelay(port));
            }
        }
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.link_states.clear();
        self.polled_ports.clear();
    }

    /// An event of the subscriber client.
    pub fn handle_event(&mut self, event: &PmcEvent) {
        match event {
            PmcEvent::Subscribed => {
                // ptp4l (re)started or forgot us: ports may be renumbered, pushed state is stale
                debug!("PTP: subscribed to gPTP events");
                let ports: Vec<PortId> = self.port_numbers.keys().copied().collect();
                self.port_numbers.clear();
                self.polled.clear();
                self.bump_generation();
                self.subscribed = true;
                self.changes
                    .extend(ports.into_iter().map(PtpChange::AsCapable));
                self.refresh_all();
            }
            PmcEvent::Unsubscribed | PmcEvent::SubscriptionRefused(_) => {
                if self.subscribed {
                    info!("PTP: gPTP event subscription lost, polling ptp4l");
                }
                self.subscribed = false;
                // unknown until a fresh poll, which then reports a change
                self.polled.clear();
                self.bump_generation();
                self.refresh_all();
            }
            PmcEvent::Notification(Notification::Cmlds {
                port_identity,
                info,
            }) => {
                let n = port_identity.port_number;
                if !self.subscribed || self.polled_ports.contains(&n) {
                    return;
                }
                let previous = self.link_states.insert(n, *info);
                self.polled.remove(&n);
                if previous.map(|p| p.as_capable) != Some(info.as_capable) {
                    self.changed(n, true, false);
                }
            }
            PmcEvent::Notification(Notification::PortState(pds)) => {
                // a port disabled or faulty resets asCapable without a CMLDS push: unknown
                // (the consumer keeps its last value) until the refresh answers
                let n = pds.port_identity.port_number;
                if self.link_states.remove(&n).is_some() {
                    self.refresh(n);
                }
            }
            PmcEvent::Notification(_) | PmcEvent::Response { .. } | PmcEvent::Failed { .. } => {}
        }
    }
}

/// The ptp4l clients: one for requests, one (opened on first use) for events.
pub struct Ptp {
    client: PmcClient,
    subscriber: Option<PmcClient>,
    events_started: bool,
    path: Option<PathBuf>,
    transport_specific: u8,
    next_refresh: Option<Duration>,
    pub cache: PtpCache,
}

impl Ptp {
    /// # Errors
    /// The request socket's error.
    pub fn new(path: Option<&Path>, transport_specific: u8) -> Result<Self, pmc::ClientError> {
        Ok(Self {
            client: PmcClient::open(path, transport_specific)?,
            subscriber: None,
            events_started: false,
            path: path.map(Path::to_path_buf),
            transport_specific,
            next_refresh: None,
            cache: PtpCache::default(),
        })
    }

    /// Keeps a port's gPTP state, refreshed now and every [`REFRESH_INTERVAL`].
    pub fn track(&mut self, now: Duration, port: PortId, name: &str) {
        self.cache.track(port, name);
        self.next_refresh.get_or_insert(now + REFRESH_INTERVAL);
    }

    pub fn untrack(&mut self, port: PortId) {
        self.cache.untrack(port);
    }

    pub fn register(&self, poller: &Poller) -> std::io::Result<()> {
        poller.add(self.client.as_fd(), Token::PMC)
    }

    /// Starts the subscription once wanted, then sends every queued request.
    pub fn flush(&mut self, now: Duration, poller: &Poller) {
        if self.cache.wants_events() && !self.events_started {
            self.events_started = true;
            self.start_events(now, poller);
        }
        // a failed send may queue a fallback; each query kind fails over at most once
        let mut busy = Vec::new();
        loop {
            let outbox = self.cache.take_outbox();
            if outbox.is_empty() {
                break;
            }
            for query in outbox {
                if !busy.is_empty() {
                    busy.push(query);
                    continue;
                }
                match self.send(now, query) {
                    Ok(sequence_id) => self.cache.sent(sequence_id, query),
                    Err(pmc::ClientError::Busy) => busy.push(query),
                    Err(e) => {
                        debug!("PTP: {query:?} not sent: {e}");
                        self.cache.send_failed(query);
                    }
                }
            }
        }
        if !busy.is_empty() {
            debug!(
                "PTP: ptp4l busy, {} requests wait for a later turn",
                busy.len()
            );
            self.cache.requeue(busy);
        }
    }

    fn start_events(&mut self, now: Duration, poller: &Poller) {
        let path = self.path.as_deref();
        let subscriber = PmcClient::open_subscriber(path, self.transport_specific)
            .map_err(|e| e.to_string())
            .and_then(|s| {
                poller
                    .add(s.as_fd(), Token::PMC_EVENTS)
                    .map(|()| s)
                    .map_err(|e| e.to_string())
            });
        match subscriber {
            Ok(mut s) => {
                s.subscribe(
                    now,
                    &[Event::PortState, Event::Cmlds],
                    SUBSCRIPTION_DURATION,
                    DOMAIN,
                );
                self.subscriber = Some(s);
            }
            Err(e) => info!("PTP: gPTP events unavailable, polling ptp4l: {e}"),
        }
    }

    fn send(&mut self, now: Duration, query: Query) -> Result<u16, pmc::ClientError> {
        let c = &mut self.client;
        let sequence_id = match query {
            Query::DefaultDataSet => c.request_default_data_set(now, DOMAIN),
            Query::PortProperties(n) => c.request_port_properties_np(now, DOMAIN, n),
            Query::PushedPortDataSet(n) | Query::PolledPortDataSet(n) => {
                c.request_port_data_set(now, DOMAIN, n)
            }
            Query::PushedCmlds(n) => c.request_cmlds_info_np(now, DOMAIN, n),
            Query::PolledAsCapable(n) => c.request_port_data_set_np(now, DOMAIN, n),
        }?;
        Ok(sequence_id.0)
    }

    fn handle_events(&mut self, events: Vec<PmcEvent>, from_subscriber: bool) {
        for event in events {
            match event {
                PmcEvent::Response { request, data } if !from_subscriber => {
                    self.cache.handle_reply(request.sequence_id.0, Some(data));
                }
                PmcEvent::Failed { request, error } if !from_subscriber => {
                    debug!("PTP: request {} failed: {error:?}", request.sequence_id);
                    self.cache.handle_reply(request.sequence_id.0, None);
                }
                event if from_subscriber => self.cache.handle_event(&event),
                _ => {}
            }
        }
    }

    pub fn handle_readable(&mut self, now: Duration, token: Token) {
        match token {
            Token::PMC => {
                let events = self.client.handle_readable(now);
                self.handle_events(events, false);
            }
            Token::PMC_EVENTS => {
                if let Some(subscriber) = self.subscriber.as_mut() {
                    let events = subscriber.handle_readable(now);
                    self.handle_events(events, true);
                }
            }
            _ => {}
        }
    }

    pub fn handle_timeout(&mut self, now: Duration) {
        if self.next_refresh.is_some_and(|deadline| deadline <= now) {
            self.cache.refresh_all();
            self.next_refresh = self.cache.is_tracking().then(|| now + REFRESH_INTERVAL);
        }
        let events = self.client.handle_timeout(now);
        self.handle_events(events, false);
        if let Some(s) = self.subscriber.as_mut() {
            let events = s.handle_timeout(now);
            self.handle_events(events, true);
        }
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        let subscriber = self.subscriber.as_ref().and_then(PmcClient::next_deadline);
        [self.client.next_deadline(), subscriber, self.next_refresh]
            .into_iter()
            .flatten()
            .min()
    }

    /// Asks ptp4l to drop the subscription (best effort).
    pub fn shutdown(&mut self, now: Duration) {
        if let Some(s) = self.subscriber.as_mut() {
            s.unsubscribe(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pmc::{
        ActionField, ClockIdentity, ClockQuality, DefaultDataSet, DefaultDataSetFlags,
        ManagementId, PortDataSet, PortDataSetNp, PortIdentity, PortPropertiesNp, PortState,
        PtpText, RequestInfo, SequenceId, Timestamping,
    };

    const LAN1: PortId = PortId(5);

    /// Sends the outbox with sequence IDs from `next`, returning what was asked.
    fn send_all(cache: &mut PtpCache, next: &mut u16) -> Vec<(u16, Query)> {
        let sent: Vec<(u16, Query)> = cache
            .take_outbox()
            .into_iter()
            .map(|q| {
                *next += 1;
                (*next, q)
            })
            .collect();
        for &(seq, q) in &sent {
            cache.sent(seq, q);
        }
        sent
    }

    fn seq_of(sent: &[(u16, Query)], query: Query) -> u16 {
        sent.iter()
            .find(|(_, q)| *q == query)
            .map(|(s, _)| *s)
            .unwrap()
    }

    fn properties(n: u16, name: &str) -> ManagementData {
        ManagementData::PortPropertiesNp(PortPropertiesNp {
            port_identity: PortIdentity::port(n),
            port_state: PortState::Slave,
            timestamping: Timestamping::Hardware,
            interface: PtpText(name.as_bytes().to_vec()),
        })
    }

    fn port_data_set(n: u16, mechanism: DelayMechanism, delay: i64) -> ManagementData {
        ManagementData::PortDataSet(PortDataSet {
            port_identity: PortIdentity::port(n),
            port_state: PortState::Slave,
            log_min_delay_req_interval: 0,
            mean_link_delay: delay,
            log_announce_interval: 1,
            announce_receipt_timeout: 3,
            log_sync_interval: -3,
            delay_mechanism: mechanism,
            log_min_pdelay_req_interval: 0,
            reserved_version_number: 2,
        })
    }

    fn port_state(n: u16) -> PmcEvent {
        let ManagementData::PortDataSet(pds) = port_data_set(n, DelayMechanism::P2p, 0) else {
            unreachable!()
        };
        PmcEvent::Notification(Notification::PortState(pds))
    }

    fn polled_reply(as_capable: i32) -> ManagementData {
        ManagementData::PortDataSetNp(PortDataSetNp {
            neighbor_prop_delay_thresh: 0,
            as_capable,
        })
    }

    fn cmlds(as_capable: u32) -> CmldsInfoNp {
        CmldsInfoNp {
            mean_link_delay: 0,
            scaled_neighbor_rate_ratio: 0,
            as_capable,
        }
    }

    /// Subscribed and resolved, polled at discovery (not asCapable), then pushed
    /// with `pushed`; changes taken.
    fn pushed_after_poll(cache: &mut PtpCache, next: &mut u16, pushed: u32) {
        cache.handle_event(&PmcEvent::Subscribed);
        resolve(cache, next);
        let sent = send_all(cache, next);
        let poll = seq_of(&sent, Query::PolledAsCapable(2));
        let pds = seq_of(&sent, Query::PushedPortDataSet(2));
        cache.handle_reply(poll, Some(polled_reply(0)));
        cache.handle_reply(pds, Some(port_data_set(2, DelayMechanism::P2p, 0)));
        let sent = send_all(cache, next);
        let fetch = seq_of(&sent, Query::PushedCmlds(2));
        cache.handle_reply(fetch, Some(ManagementData::CmldsInfoNp(cmlds(pushed))));
        let _ = cache.take_changes();
        assert_eq!(cache.as_capable(LAN1), Some(pushed != 0));
    }

    fn resolve(cache: &mut PtpCache, next: &mut u16) {
        cache.track(LAN1, "lan1");
        assert_eq!(cache.as_capable(LAN1), None);
        let sent = send_all(cache, next);
        assert_eq!(sent, vec![(*next, Query::DefaultDataSet)]);
        let dds = DefaultDataSet {
            flags: DefaultDataSetFlags::default(),
            number_ports: 2,
            priority1: 248,
            clock_quality: ClockQuality {
                clock_class: 248,
                clock_accuracy: 0xFE,
                offset_scaled_log_variance: 0xFFFF,
            },
            priority2: 248,
            clock_identity: ClockIdentity([0; 8]),
            domain_number: 0,
        };
        cache.handle_reply(*next, Some(ManagementData::DefaultDataSet(dds)));
        let sent = send_all(cache, next);
        assert_eq!(sent.len(), 2);
        cache.handle_reply(sent[0].0, Some(properties(1, "lan0")));
        cache.handle_reply(sent[1].0, Some(properties(2, "lan1")));
    }

    #[test]
    fn polled_as_capable_resolves_one_turn_later() {
        let mut cache = PtpCache::default();
        let mut next = 0;
        resolve(&mut cache, &mut next);
        // not subscribed: the discovered port is polled for both values
        let sent = send_all(&mut cache, &mut next);
        let seq = seq_of(&sent, Query::PolledAsCapable(2));
        let np = PortDataSetNp {
            neighbor_prop_delay_thresh: 0,
            as_capable: 1,
        };
        cache.handle_reply(seq, Some(ManagementData::PortDataSetNp(np)));
        assert_eq!(cache.take_changes(), vec![PtpChange::AsCapable(LAN1)]);
        assert_eq!(cache.as_capable(LAN1), Some(true));
        // the refresh polls again; the same value reports no change
        cache.refresh_all();
        let sent = send_all(&mut cache, &mut next);
        let seq = seq_of(&sent, Query::PolledAsCapable(2));
        cache.handle_reply(seq, Some(ManagementData::PortDataSetNp(np)));
        assert!(cache.take_changes().is_empty());
        assert!(!cache.notifies_as_capable(LAN1));
    }

    #[test]
    fn pushed_state_and_generation() {
        let mut cache = PtpCache::default();
        let mut next = 0;
        resolve(&mut cache, &mut next);
        let _ = send_all(&mut cache, &mut next);
        cache.handle_event(&PmcEvent::Subscribed);
        // the subscription renumbers: MSRP is told to resample, the port is rediscovered
        assert_eq!(cache.take_changes(), vec![PtpChange::AsCapable(LAN1)]);
        resolve(&mut cache, &mut next);
        let sent = send_all(&mut cache, &mut next);
        let poll = seq_of(&sent, Query::PolledAsCapable(2));
        let pds = seq_of(&sent, Query::PushedPortDataSet(2));
        cache.handle_reply(pds, Some(port_data_set(2, DelayMechanism::P2p, 0)));
        let sent = send_all(&mut cache, &mut next);
        let cmlds = seq_of(&sent, Query::PushedCmlds(2));

        // a notification overtakes the reply: the reply is older and is dropped
        let pushed = CmldsInfoNp {
            mean_link_delay: 500 << 16,
            scaled_neighbor_rate_ratio: 0,
            as_capable: 1,
        };
        cache.handle_event(&PmcEvent::Notification(Notification::Cmlds {
            port_identity: PortIdentity::port(2),
            info: pushed,
        }));
        assert_eq!(cache.take_changes(), vec![PtpChange::AsCapable(LAN1)]);
        let stale = CmldsInfoNp {
            as_capable: 0,
            ..pushed
        };
        cache.handle_reply(cmlds, Some(ManagementData::CmldsInfoNp(stale)));
        assert_eq!(cache.as_capable(LAN1), Some(true));
        assert_eq!(cache.mean_link_delay(LAN1), Some(500 << 16));
        assert!(cache.notifies_as_capable(LAN1));

        // a port state change resets the pushed state: unknown until refreshed
        cache.handle_event(&port_state(2));
        assert!(cache.take_changes().is_empty());
        assert_eq!(cache.as_capable(LAN1), None);
        assert!(!cache.notifies_as_capable(LAN1));

        // a reply that straddles an unsubscription is discarded
        cache.handle_event(&PmcEvent::Unsubscribed);
        let np = PortDataSetNp {
            neighbor_prop_delay_thresh: 0,
            as_capable: 1,
        };
        cache.handle_reply(poll, Some(ManagementData::PortDataSetNp(np)));
        assert!(cache.take_changes().is_empty());
        assert_eq!(cache.as_capable(LAN1), None);
        // and does not block a fresh request
        let sent = send_all(&mut cache, &mut next);
        assert!(sent.iter().any(|(_, q)| *q == Query::PolledAsCapable(2)));
    }

    #[test]
    fn common_p2p_and_missing_cmlds_fall_back_to_polling() {
        let mut cache = PtpCache::default();
        let mut next = 0;
        cache.handle_event(&PmcEvent::Subscribed);
        resolve(&mut cache, &mut next);
        // the pushed fetch and the polls go out together
        let sent = send_all(&mut cache, &mut next);
        let pds = seq_of(&sent, Query::PushedPortDataSet(2));
        cache.handle_reply(
            pds,
            Some(port_data_set(2, DelayMechanism::CommonP2p, 7 << 16)),
        );
        // a Common_P2P port stays polled: no pushed fetch again
        assert_eq!(cache.as_capable(LAN1), None);
        assert!(cache.take_outbox().is_empty());
        // and its pushed CMLDS is ignored
        cache.handle_event(&PmcEvent::Notification(Notification::Cmlds {
            port_identity: PortIdentity::port(2),
            info: CmldsInfoNp {
                mean_link_delay: 0,
                scaled_neighbor_rate_ratio: 0,
                as_capable: 1,
            },
        }));
        assert!(cache.take_changes().is_empty());
        let delay = seq_of(&sent, Query::PolledPortDataSet(2));
        cache.handle_reply(
            delay,
            Some(port_data_set(2, DelayMechanism::CommonP2p, 7 << 16)),
        );
        assert_eq!(cache.take_changes(), vec![PtpChange::MeanLinkDelay(LAN1)]);
        assert_eq!(cache.mean_link_delay(LAN1), Some(7 << 16));

        // a failed CMLDS_INFO_NP (old ptp4l) polls instead
        let mut cache = PtpCache::default();
        cache.handle_event(&PmcEvent::Subscribed);
        resolve(&mut cache, &mut next);
        let sent = send_all(&mut cache, &mut next);
        let np = PortDataSetNp {
            neighbor_prop_delay_thresh: 0,
            as_capable: 0,
        };
        let poll = seq_of(&sent, Query::PolledAsCapable(2));
        cache.handle_reply(poll, Some(ManagementData::PortDataSetNp(np)));
        let pds = seq_of(&sent, Query::PushedPortDataSet(2));
        cache.handle_reply(pds, Some(port_data_set(2, DelayMechanism::P2p, 0)));
        let sent = send_all(&mut cache, &mut next);
        cache.handle_reply(seq_of(&sent, Query::PushedCmlds(2)), None);
        let sent = send_all(&mut cache, &mut next);
        assert_eq!(sent, vec![(next, Query::PolledAsCapable(2))]);
        assert_eq!(cache.as_capable(LAN1), Some(false));
    }

    #[test]
    fn unsent_requests_do_not_wedge_discovery() {
        let mut cache = PtpCache::default();
        assert!(!cache.wants_events());
        cache.track(LAN1, "lan1");
        assert!(cache.wants_events());
        for q in cache.take_outbox() {
            cache.send_failed(q);
        }
        assert_eq!(cache.as_capable(LAN1), None);
        // the next refresh asks again
        assert!(cache.take_outbox().is_empty());
        cache.refresh_all();
        assert_eq!(cache.take_outbox(), vec![Query::DefaultDataSet]);
        // a reply to an unknown request is ignored
        let request = RequestInfo {
            sequence_id: SequenceId(99),
            action: ActionField::Get,
            management_id: ManagementId::PortDataSetNp,
            domain_number: 0,
            target: PortIdentity::new(ClockIdentity([0; 8]), 1),
        };
        cache.handle_reply(request.sequence_id.0, None);
        cache.untrack(LAN1);
        assert!(!cache.notifies_as_capable(LAN1));
        cache.refresh_all();
        assert!(cache.take_outbox().is_empty());
        assert!(!cache.is_tracking());
    }

    #[test]
    fn refresh_skips_pushed_ports_and_rediscovers_after_resubscription() {
        let mut cache = PtpCache::default();
        let mut next = 0;
        cache.handle_event(&PmcEvent::Subscribed);
        resolve(&mut cache, &mut next);
        let sent = send_all(&mut cache, &mut next);
        let pds = seq_of(&sent, Query::PushedPortDataSet(2));
        cache.handle_reply(pds, Some(port_data_set(2, DelayMechanism::P2p, 0)));
        let sent = send_all(&mut cache, &mut next);
        let info = CmldsInfoNp {
            mean_link_delay: -1,
            scaled_neighbor_rate_ratio: 0,
            as_capable: 0,
        };
        let cmlds = seq_of(&sent, Query::PushedCmlds(2));
        cache.handle_reply(cmlds, Some(ManagementData::CmldsInfoNp(info)));
        let changes = cache.take_changes();
        assert!(changes.contains(&PtpChange::AsCapable(LAN1)));
        assert!(changes.contains(&PtpChange::MeanLinkDelay(LAN1)));
        assert_eq!(cache.as_capable(LAN1), Some(false));
        assert_eq!(cache.mean_link_delay(LAN1), Some(-1));
        // pushed state is current: a refresh sends nothing
        cache.refresh_all();
        assert!(cache.take_outbox().is_empty());
        // re-tracking under the same name keeps the numbering
        cache.track(LAN1, "lan1");
        assert!(cache.take_outbox().is_empty());
        // a restarted ptp4l renumbers: the tracked port is rediscovered without a query
        cache.handle_event(&PmcEvent::Subscribed);
        assert_eq!(cache.as_capable(LAN1), None);
        assert_eq!(cache.take_outbox(), vec![Query::DefaultDataSet]);
        // a renamed port is rediscovered too
        let mut cache = PtpCache::default();
        resolve(&mut cache, &mut next);
        let _ = send_all(&mut cache, &mut next);
        cache.track(LAN1, "lan9");
        assert_eq!(cache.as_capable(LAN1), None);
        assert_eq!(cache.take_outbox(), vec![Query::DefaultDataSet]);
    }

    #[test]
    fn lost_push_reads_unknown_not_the_start_up_poll() {
        let mut cache = PtpCache::default();
        let mut next = 0;
        pushed_after_poll(&mut cache, &mut next, 0);
        cache.handle_event(&PmcEvent::Notification(Notification::Cmlds {
            port_identity: PortIdentity::port(2),
            info: cmlds(1),
        }));
        assert_eq!(cache.take_changes(), vec![PtpChange::AsCapable(LAN1)]);
        cache.refresh_all();
        assert!(cache.take_outbox().is_empty());
        // a BMCA port state change drops the push: the start-up poll is not served
        cache.handle_event(&port_state(2));
        assert!(cache.take_changes().is_empty());
        assert_eq!(cache.as_capable(LAN1), None);
        // the refresh answers: a fresh value is a change, even if it equals the old poll
        let sent = send_all(&mut cache, &mut next);
        let poll = seq_of(&sent, Query::PolledAsCapable(2));
        cache.handle_reply(poll, Some(polled_reply(1)));
        assert_eq!(cache.take_changes(), vec![PtpChange::AsCapable(LAN1)]);
        assert_eq!(cache.as_capable(LAN1), Some(true));
    }

    #[test]
    fn unsubscribed_poll_reports_a_change() {
        let mut cache = PtpCache::default();
        let mut next = 0;
        pushed_after_poll(&mut cache, &mut next, 1);
        cache.handle_event(&PmcEvent::Unsubscribed);
        // unknown, not the stale start-up poll, until ptp4l answers
        assert_eq!(cache.as_capable(LAN1), None);
        let sent = send_all(&mut cache, &mut next);
        let poll = seq_of(&sent, Query::PolledAsCapable(2));
        // the same value as the start-up poll still reaches the consumer
        cache.handle_reply(poll, Some(polled_reply(0)));
        assert_eq!(cache.take_changes(), vec![PtpChange::AsCapable(LAN1)]);
        assert_eq!(cache.as_capable(LAN1), Some(false));
    }

    #[test]
    fn polled_pushed_polled() {
        let mut cache = PtpCache::default();
        let mut next = 0;
        pushed_after_poll(&mut cache, &mut next, 1);
        // a late poll reply while pushed does not replace the pushed value
        cache.refresh_all();
        assert!(cache.take_outbox().is_empty());
        assert!(cache.notifies_as_capable(LAN1));
        // pushed -> polled
        cache.handle_event(&port_state(2));
        let sent = send_all(&mut cache, &mut next);
        let poll = seq_of(&sent, Query::PolledAsCapable(2));
        let pds = seq_of(&sent, Query::PushedPortDataSet(2));
        cache.handle_reply(poll, Some(polled_reply(1)));
        assert_eq!(cache.take_changes(), vec![PtpChange::AsCapable(LAN1)]);
        assert_eq!(cache.as_capable(LAN1), Some(true));
        assert!(!cache.notifies_as_capable(LAN1));
        // polled -> pushed again: the poll sample goes
        cache.handle_reply(pds, Some(port_data_set(2, DelayMechanism::P2p, 0)));
        let sent = send_all(&mut cache, &mut next);
        let fetch = seq_of(&sent, Query::PushedCmlds(2));
        cache.handle_reply(fetch, Some(ManagementData::CmldsInfoNp(cmlds(0))));
        assert!(cache.take_changes().contains(&PtpChange::AsCapable(LAN1)));
        assert_eq!(cache.as_capable(LAN1), Some(false));
        assert!(cache.polled.is_empty());
        // and the push goes again: unknown, not the poll before it
        cache.handle_event(&port_state(2));
        assert_eq!(cache.as_capable(LAN1), None);
    }

    #[test]
    fn requeued_queries_wait_for_the_next_flush() {
        let mut cache = PtpCache::default();
        cache.track(LAN1, "lan1");
        let outbox = cache.take_outbox();
        assert_eq!(outbox, vec![Query::DefaultDataSet]);
        // busy: no fallback, no failure; the query goes out again later
        cache.requeue(outbox);
        assert_eq!(cache.take_outbox(), vec![Query::DefaultDataSet]);
        assert!(cache.take_changes().is_empty());
    }

    #[test]
    fn busy_ptp4l_defers_without_failing_over() {
        use std::os::unix::net::UnixDatagram;
        let dir = std::env::temp_dir().join(format!("mrp-linux-ptp-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("ptp4l");
        // a ptp4l that never reads: its queue fills after a few datagrams
        let _server = UnixDatagram::bind(&path).unwrap();
        let mut ptp = Ptp::new(Some(&path), 0).unwrap();
        let poller = Poller::new().unwrap();
        let queries: Vec<Query> = (1..=5000).map(Query::PushedCmlds).collect();
        ptp.cache.requeue(queries.clone());
        ptp.flush(Duration::ZERO, &poller);
        let deferred = ptp.cache.take_outbox();
        assert!(!deferred.is_empty(), "the queue never filled");
        assert!(deferred.len() < queries.len());
        // what waits is the very query, not the polling fallback of a failed send
        assert!(deferred.iter().all(|q| matches!(q, Query::PushedCmlds(_))));
        assert_eq!(ptp.cache.pending.len() + deferred.len(), queries.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
