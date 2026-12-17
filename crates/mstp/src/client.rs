// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// Non-blocking mstpd control client, driven by an external event loop.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crate::Error;
use crate::sys;
use crate::wire::{
    CistPortStatus, MAX_REPLY_SIZE, SERVER_NAME, cist_port_status_request,
    parse_cist_port_status_reply,
};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(1);

/// `sizeof(sockaddr_un.sun_path)` on Linux.
const SUN_PATH_LEN: usize = 108;
const MAX_DATAGRAMS_PER_READ: usize = 256;

/// Identifies a request in the events that complete it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(pub u32);

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug)]
pub enum MstpEvent {
    Status {
        request: RequestId,
        bridge_index: i32,
        port_index: i32,
        status: CistPortStatus,
    },
    /// The request failed; unless mstpd answered it, the connection was dropped
    /// and reopens on demand.
    Failed {
        request: RequestId,
        bridge_index: i32,
        port_index: i32,
        error: Error,
    },
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    request: RequestId,
    bridge_index: i32,
    port_index: i32,
    deadline: Duration,
}

/// mstpd replies in request order and carries no tag, so requests are matched
/// first-in first-out; a failure that may desynchronise them drops the connection.
pub struct MstpClient {
    epoll: OwnedFd,
    socket: Option<UnixDatagram>,
    server_name: String,
    pending: VecDeque<Pending>,
    /// Failures not yet returned by `handle_readable`/`handle_timeout`.
    failed: Vec<MstpEvent>,
    next_request: u32,
    request_timeout: Duration,
}

/// Both ends address with the full `sockaddr_un`, so pad names with NULs.
fn abstract_addr(name: &str) -> io::Result<SocketAddr> {
    let mut padded = name.as_bytes().to_vec();
    if padded.len() >= SUN_PATH_LEN {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    padded.resize(SUN_PATH_LEN - 1, 0);
    SocketAddr::from_abstract_name(padded)
}

fn local_name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("mrpd-mstp-{}-{n}", std::process::id())
}

impl MstpClient {
    /// A client of the running mstpd; connects lazily on the first request.
    pub fn new() -> io::Result<Self> {
        Self::with_server_name(SERVER_NAME)
    }

    /// A client of the server bound to the given abstract name.
    pub fn with_server_name(server_name: &str) -> io::Result<Self> {
        Ok(Self {
            epoll: sys::epoll_create()?,
            socket: None,
            server_name: server_name.to_owned(),
            pending: VecDeque::new(),
            failed: Vec::new(),
            next_request: 0,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    pub fn set_request_timeout(&mut self, timeout: Duration) {
        self.request_timeout = timeout;
    }

    pub fn is_connected(&self) -> bool {
        self.socket.is_some()
    }

    pub fn pending_requests(&self) -> usize {
        self.pending.len()
    }

    fn connect(&mut self) -> io::Result<&UnixDatagram> {
        if self.socket.is_none() {
            // mstpd needs a bound client to have a reply address
            let socket = UnixDatagram::bind_addr(&abstract_addr(&local_name())?)?;
            socket.connect_addr(&abstract_addr(&self.server_name)?)?;
            socket.set_nonblocking(true)?;
            sys::epoll_add(&self.epoll, socket.as_fd())?;
            self.socket = Some(socket);
        }
        self.socket
            .as_ref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
    }

    /// Sends `CTL_GET_CIST_PORT_STATUS`; the reply arrives as an event. On `Err`
    /// no event follows for this request; [`Error::Busy`] means retry later.
    pub fn request_cist_port_status(
        &mut self,
        now: Duration,
        bridge_index: i32,
        port_index: i32,
    ) -> Result<RequestId, Error> {
        let request = cist_port_status_request(bridge_index, port_index);
        let sent = self.connect().and_then(|socket| socket.send(&request));
        match sent {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Err(Error::Busy),
            Err(e) => {
                // later replies could no longer be matched: start afresh
                let failed = self.drop_connection();
                self.failed.extend(failed);
                return Err(Error::Io(e));
            }
        }
        let id = RequestId(self.next_request);
        self.next_request = self.next_request.wrapping_add(1);
        self.pending.push_back(Pending {
            request: id,
            bridge_index,
            port_index,
            deadline: now + self.request_timeout,
        });
        Ok(id)
    }

    /// Closes the socket and fails every outstanding request.
    fn drop_connection(&mut self) -> Vec<MstpEvent> {
        self.socket = None;
        self.pending
            .drain(..)
            .map(|p| MstpEvent::Failed {
                request: p.request,
                bridge_index: p.bridge_index,
                port_index: p.port_index,
                error: Error::ConnectionDropped,
            })
            .collect()
    }

    fn fail_head(&mut self, error: Error, out: &mut Vec<MstpEvent>) {
        if let Some(p) = self.pending.pop_front() {
            out.push(MstpEvent::Failed {
                request: p.request,
                bridge_index: p.bridge_index,
                port_index: p.port_index,
                error,
            });
        }
        out.extend(self.drop_connection());
    }

    /// Zero while failures are queued, so the loop returns them at once.
    pub fn next_deadline(&self) -> Option<Duration> {
        if !self.failed.is_empty() {
            return Some(Duration::ZERO);
        }
        self.pending.front().map(|p| p.deadline)
    }

    pub fn handle_timeout(&mut self, now: Duration) -> Vec<MstpEvent> {
        let mut out = std::mem::take(&mut self.failed);
        if self.pending.front().is_some_and(|p| p.deadline <= now) {
            self.fail_head(Error::TimedOut, &mut out);
        }
        out
    }

    /// Drains replies; call when the fd is readable.
    pub fn handle_readable(&mut self, _now: Duration) -> Vec<MstpEvent> {
        let mut out = std::mem::take(&mut self.failed);
        let mut buf = [0u8; MAX_REPLY_SIZE];
        for _ in 0..MAX_DATAGRAMS_PER_READ {
            let Some(socket) = self.socket.as_ref() else {
                break;
            };
            let n = match socket.recv(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    self.fail_head(Error::Io(e), &mut out);
                    break;
                }
            };
            let Some(p) = self.pending.pop_front() else {
                continue; // unsolicited: nothing to match it to
            };
            match buf.get(..n).map(parse_cist_port_status_reply) {
                Some(Ok(status)) => out.push(MstpEvent::Status {
                    request: p.request,
                    bridge_index: p.bridge_index,
                    port_index: p.port_index,
                    status,
                }),
                // a whole reply: the stream is still in step
                Some(Err(
                    error @ (Error::Rejected(_) | Error::UnknownRole(_) | Error::UnknownState(_)),
                )) => out.push(MstpEvent::Failed {
                    request: p.request,
                    bridge_index: p.bridge_index,
                    port_index: p.port_index,
                    error,
                }),
                Some(Err(error)) => {
                    self.pending.push_front(p);
                    self.fail_head(error, &mut out);
                }
                None => {
                    self.pending.push_front(p);
                    self.fail_head(Error::Truncated, &mut out);
                }
            }
        }
        out
    }
}

/// The client's pollable fd: an epoll set holding the current socket.
impl AsRawFd for MstpClient {
    fn as_raw_fd(&self) -> RawFd {
        self.epoll.as_raw_fd()
    }
}

impl AsFd for MstpClient {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.epoll.as_fd()
    }
}
