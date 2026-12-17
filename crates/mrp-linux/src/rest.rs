// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! The REST status server on the daemon's epoll loop: one listener and a few bounded,
//! non-blocking connections, each answering one request then closing.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::time::Duration;

use log::{debug, info, warn};
use mrp::MrpController;
use mrp_rest::{ParseError, RestBridge, Status};

use crate::poller::{Poller, Token};

/// Connections served at once; further ones are closed on accept.
pub const MAX_CONNECTIONS: usize = 4;
/// Request head plus body; larger requests get 431 or 413.
pub const MAX_REQUEST_SIZE: usize = 8 * 1024;
/// From accept to a complete request.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// To send the whole response.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// After the response, for the client to close first, so no reset discards it.
pub const LINGER_TIMEOUT: Duration = Duration::from_secs(1);

const READ_CHUNK: usize = 2048;
/// Connections accepted per listener wakeup.
const MAX_ACCEPTS_PER_WAKEUP: usize = 16;
/// Reads discarded per wakeup while draining, so a chatty client cannot hold the loop.
const MAX_DRAIN_READS: usize = 16;
/// Listening pauses this long after an accept error such as `EMFILE`, which would
/// otherwise leave the listener readable and the loop spinning.
pub const ACCEPT_PAUSE: Duration = Duration::from_secs(1);

#[derive(Debug)]
enum State {
    Reading(Vec<u8>),
    /// head then body, written without joining them
    Writing {
        head: Vec<u8>,
        body: Vec<u8>,
        sent: usize,
    },
    /// write side shut down; reading until the peer closes
    Draining,
}

#[derive(Debug)]
struct Connection {
    token: Token,
    stream: TcpStream,
    state: State,
    deadline: Duration,
}

/// What a connection wants next from the loop.
enum Progress {
    Open,
    Close,
}

impl Connection {
    /// Advances as far as the socket allows without blocking.
    fn progress<B: RestBridge>(
        &mut self,
        poller: &Poller,
        now: Duration,
        controller: &MrpController<B>,
    ) -> io::Result<Progress> {
        loop {
            match &mut self.state {
                State::Reading(request) => {
                    let Some(response) = read_request(&mut self.stream, request, now, controller)?
                    else {
                        return Ok(Progress::Open);
                    };
                    self.state = State::Writing {
                        head: response.head(),
                        body: response.body.unwrap_or_default(),
                        sent: 0,
                    };
                    self.deadline = now + RESPONSE_TIMEOUT;
                    poller.set_writable(self.stream.as_fd(), self.token, true)?;
                }
                State::Writing { head, body, sent } => {
                    while let Some(rest) = unsent(head, body, *sent) {
                        match self.stream.write(rest) {
                            Ok(0) => return Ok(Progress::Close),
                            Ok(n) => *sent += n,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                return Ok(Progress::Open);
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                            Err(e) => return Err(e),
                        }
                    }
                    self.stream.shutdown(Shutdown::Write)?;
                    self.state = State::Draining;
                    self.deadline = now + LINGER_TIMEOUT;
                    poller.set_writable(self.stream.as_fd(), self.token, false)?;
                }
                State::Draining => {
                    let mut discard = [0u8; READ_CHUNK];
                    for _ in 0..MAX_DRAIN_READS {
                        match self.stream.read(&mut discard) {
                            Ok(0) => return Ok(Progress::Close),
                            Ok(_) => {}
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                return Ok(Progress::Open);
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                            Err(e) => return Err(e),
                        }
                    }
                    // more is queued: level-triggered epoll returns here
                    return Ok(Progress::Open);
                }
            }
        }
    }
}

/// The part of head-then-body after `sent` octets, None once all is sent.
fn unsent<'a>(head: &'a [u8], body: &'a [u8], sent: usize) -> Option<&'a [u8]> {
    match sent.checked_sub(head.len()) {
        None => head.get(sent..),
        Some(offset) => body.get(offset..),
    }
    .filter(|rest| !rest.is_empty())
}

/// Reads what is available; the response once the request is complete or unacceptable,
/// None while more is due.
fn read_request<B: RestBridge>(
    stream: &mut TcpStream,
    request: &mut Vec<u8>,
    now: Duration,
    controller: &MrpController<B>,
) -> io::Result<Option<mrp_rest::Response>> {
    let mut chunk = [0u8; READ_CHUNK];
    loop {
        let room = MAX_REQUEST_SIZE.saturating_sub(request.len());
        let n = match stream.read(chunk.get_mut(..room.min(READ_CHUNK)).unwrap_or_default()) {
            Ok(0) if room > 0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "closed before a complete request",
                ));
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        request.extend_from_slice(chunk.get(..n).unwrap_or_default());
        let response = match mrp_rest::parse_request(request) {
            Ok(parsed) if parsed.length() > MAX_REQUEST_SIZE => {
                mrp_rest::Response::empty(Status::ContentTooLarge)
            }
            // the body (unused) has not all arrived
            Ok(parsed) if parsed.length() > request.len() => continue,
            Ok(parsed) => mrp_rest::handle(&parsed.request, controller, now),
            Err(ParseError::Incomplete) if request.len() >= MAX_REQUEST_SIZE => {
                mrp_rest::Response::empty(Status::RequestHeaderFieldsTooLarge)
            }
            Err(ParseError::Incomplete) => continue,
            Err(e) => {
                debug!("REST: {e}");
                mrp_rest::Response::empty(e.status().unwrap_or(Status::BadRequest))
            }
        };
        return Ok(Some(response));
    }
}

/// The REST server; its idle cost is the listening socket.
#[derive(Debug)]
pub struct RestServer {
    listener: TcpListener,
    connections: Vec<Connection>,
    next_token: u64,
    /// Set while the listener is out of the poller after an accept error.
    paused_until: Option<Duration>,
}

impl RestServer {
    /// Listens on every address on `port`: IPv6 and, dual stack, IPv4 (as FlyingFox
    /// bound `::`), or IPv4 alone where the kernel has no IPv6.
    ///
    /// # Errors
    /// The socket error, e.g. the port is in use.
    pub fn bind(port: u16) -> io::Result<Self> {
        match Self::bind_address(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port))) {
            Err(e) if e.raw_os_error() == Some(libc::EAFNOSUPPORT) => {
                Self::bind_address(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
            }
            result => result,
        }
    }

    /// # Errors
    /// The socket error.
    pub fn bind_address(address: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        info!("REST API listening on {}", listener.local_addr()?);
        Ok(Self {
            listener,
            connections: Vec::new(),
            next_token: Token::FIRST_REST_CONNECTION.0,
            paused_until: None,
        })
    }

    /// # Errors
    /// The socket error.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// # Errors
    /// The epoll error.
    pub fn register(&self, poller: &Poller) -> io::Result<()> {
        poller.add(self.listener.as_fd(), Token::REST)
    }

    #[must_use]
    pub fn owns(&self, token: Token) -> bool {
        token == Token::REST || self.connections.iter().any(|c| c.token == token)
    }

    #[must_use]
    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    /// Accepts on the listener's token, otherwise advances that connection.
    pub fn handle_ready<B: RestBridge>(
        &mut self,
        poller: &Poller,
        token: Token,
        now: Duration,
        controller: &MrpController<B>,
    ) {
        if token == Token::REST {
            self.accept(poller, now, controller);
            return;
        }
        let Some(index) = self.connections.iter().position(|c| c.token == token) else {
            return;
        };
        self.advance(poller, index, now, controller);
    }

    fn advance<B: RestBridge>(
        &mut self,
        poller: &Poller,
        index: usize,
        now: Duration,
        controller: &MrpController<B>,
    ) {
        let Some(connection) = self.connections.get_mut(index) else {
            return;
        };
        match connection.progress(poller, now, controller) {
            Ok(Progress::Open) => {}
            Ok(Progress::Close) => self.close(poller, index),
            Err(e) => {
                debug!("REST connection: {e}");
                self.close(poller, index);
            }
        }
    }

    fn accept<B: RestBridge>(
        &mut self,
        poller: &Poller,
        now: Duration,
        controller: &MrpController<B>,
    ) {
        for _ in 0..MAX_ACCEPTS_PER_WAKEUP {
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    warn!("REST accept: {e}; pausing for {ACCEPT_PAUSE:?}");
                    if poller.delete(self.listener.as_fd()).is_ok() {
                        self.paused_until = Some(now + ACCEPT_PAUSE);
                    }
                    return;
                }
            };
            if self.connections.len() >= MAX_CONNECTIONS {
                debug!("REST: connection limit reached, closing a new connection");
                continue;
            }
            let token = Token(self.next_token);
            self.next_token += 1;
            let registered = stream
                .set_nonblocking(true)
                .and_then(|()| poller.add(stream.as_fd(), token));
            if let Err(e) = registered {
                debug!("REST accept: {e}");
                continue;
            }
            self.connections.push(Connection {
                token,
                stream,
                state: State::Reading(Vec::new()),
                deadline: now + REQUEST_TIMEOUT,
            });
            // the request has often arrived with the connection
            self.advance(poller, self.connections.len() - 1, now, controller);
        }
    }

    fn close(&mut self, poller: &Poller, index: usize) {
        if index < self.connections.len() {
            let connection = self.connections.swap_remove(index);
            let _ = poller.delete(connection.stream.as_fd());
        }
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        let connections = self.connections.iter().map(|c| c.deadline);
        connections.chain(self.paused_until).min()
    }

    /// Whether listening is paused after an accept error.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused_until.is_some()
    }

    /// Closes connections past their deadline and resumes a paused listener.
    pub fn handle_timeout(&mut self, poller: &Poller, now: Duration) {
        if self.paused_until.is_some_and(|until| until <= now) {
            match self.register(poller) {
                Ok(()) => self.paused_until = None,
                Err(e) => {
                    warn!("REST: cannot resume listening: {e}");
                    self.paused_until = Some(now + ACCEPT_PAUSE);
                }
            }
        }
        while let Some(index) = self.connections.iter().position(|c| c.deadline <= now) {
            debug!("REST: connection timed out");
            self.close(poller, index);
        }
    }

    /// Stops listening and closes every connection.
    pub fn shutdown(&mut self, poller: &Poller) {
        while !self.connections.is_empty() {
            self.close(poller, 0);
        }
        if self.paused_until.take().is_none() {
            let _ = poller.delete(self.listener.as_fd());
        }
    }
}
