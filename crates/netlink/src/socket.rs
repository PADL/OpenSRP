// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Blocking request sockets and non-blocking notification sockets.

use crate::error::{Error, Result};
use crate::msg::{self, Messages, NLMSG_DONE, NLMSG_ERROR, NLMSG_NOOP, NlMsg, NlmFlags};
use crate::sys;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const NETLINK_ROUTE: i32 = 0;
pub const NETLINK_NETFILTER: i32 = 12;
pub const NETLINK_GENERIC: i32 = 16;

const SOL_NETLINK: i32 = 270;
const NETLINK_ADD_MEMBERSHIP: i32 = 1;
const NETLINK_EXT_ACK: i32 = 11;
/// libnl's default socket buffer size.
const BUFFER_SIZE: i32 = 32768;
/// Notification receive buffer: absorbs the echoes of a burst of our own kernel writes.
const NOTIFY_BUFFER_SIZE: i32 = 4 << 20;
/// Attempts of a dump that the kernel reports as interrupted or busy.
const DUMP_ATTEMPTS: usize = 5;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// A message received in reply to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub kind: u16,
    pub flags: NlmFlags,
    pub payload: Vec<u8>,
}

impl Reply {
    /// A borrowed view for the decoders (sequence and port id zeroed).
    #[must_use]
    pub fn as_msg(&self) -> NlMsg<'_> {
        NlMsg {
            kind: self.kind,
            flags: self.flags,
            seq: 0,
            pid: 0,
            payload: &self.payload,
        }
    }
}

/// A blocking netlink socket that sends one request at a time and reads
/// until its ACK, `NLMSG_DONE` or error, bounded by a receive timeout.
#[derive(Debug)]
pub struct Socket {
    fd: OwnedFd,
    port_id: u32,
    seq: u32,
    buf: Vec<u8>,
}

impl Socket {
    /// Opens and binds a socket for netlink `protocol`.
    pub fn new(protocol: i32) -> Result<Self> {
        let fd = sys::socket(protocol, false)?;
        sys::setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, BUFFER_SIZE)?;
        sys::setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, BUFFER_SIZE)?;
        // best effort: older kernels lack extended ACKs
        let _ = sys::setsockopt_int(fd.as_fd(), SOL_NETLINK, NETLINK_EXT_ACK, 1);
        sys::set_recv_timeout(fd.as_fd(), DEFAULT_TIMEOUT)?;
        let port_id = sys::bind(fd.as_fd())?;
        let seq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| u32::try_from(d.as_secs() & 0x7fff_ffff).unwrap_or(1));
        Ok(Self {
            fd,
            port_id,
            seq,
            buf: vec![0; 16384],
        })
    }

    /// Bounds how long a request waits for each reply datagram.
    pub fn set_timeout(&self, timeout: Duration) -> Result<()> {
        Ok(sys::set_recv_timeout(self.fd.as_fd(), timeout)?)
    }

    /// The kernel-assigned netlink port id.
    #[must_use]
    pub fn port_id(&self) -> u32 {
        self.port_id
    }

    fn next_seq(&mut self) -> u32 {
        self.seq = self.seq.wrapping_add(1).max(1);
        self.seq
    }

    /// Sends `message` (stamping its sequence number and port id) and
    /// collects the reply messages until an ACK or `NLMSG_DONE`.
    pub fn request(&mut self, mut message: Vec<u8>) -> Result<Vec<Reply>> {
        msg::check_lengths(&message)?;
        let seq = self.next_seq();
        msg::stamp(&mut message, seq, self.port_id);
        sys::send(self.fd.as_fd(), &message)?;
        let mut replies = Vec::new();
        let mut interrupted = false;
        let mut result: Option<Result<()>> = None;
        // an earlier, abandoned dump: read through it, or later dumps fail with EBUSY
        let mut stale = None;
        loop {
            if stale.is_none()
                && let Some(result) = result.take()
            {
                return result.map(|()| replies);
            }
            let n = sys::recv(self.fd.as_fd(), &mut self.buf)?;
            let datagram = self.buf.get(..n).unwrap_or_default();
            for m in Messages::new(datagram) {
                let m = m?;
                // a late reply to an earlier, timed-out request
                if m.seq != seq {
                    if m.flags.contains(NlmFlags::MULTI)
                        && !matches!(m.kind, NLMSG_DONE | NLMSG_ERROR)
                    {
                        stale = Some(m.seq);
                    } else if stale == Some(m.seq) {
                        stale = None;
                    }
                    continue;
                }
                if result.is_some() {
                    continue;
                }
                interrupted |= m.flags.contains(NlmFlags::DUMP_INTR);
                match m.kind {
                    NLMSG_NOOP => {}
                    NLMSG_ERROR => {
                        result = Some(match m.error()? {
                            (0, _) => Ok(()),
                            (errno, text) => Err(Error::from_errno(errno, text)),
                        });
                    }
                    NLMSG_DONE => result = Some(done(&m, interrupted)),
                    kind => replies.push(Reply {
                        kind,
                        flags: m.flags,
                        payload: m.payload.to_vec(),
                    }),
                }
            }
        }
    }

    /// [`Self::request`] for a dump, retried while interrupted or busy.
    pub(crate) fn dump(&mut self, message: &[u8]) -> Result<Vec<Reply>> {
        retry_dump(|| self.request(message.to_vec()))
    }
}

/// Calls `f` until it returns other than `DumpInterrupted` or `EBUSY`, at most `DUMP_ATTEMPTS` times.
pub(crate) fn retry_dump<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 1;
    loop {
        match f() {
            Err(e) if attempt < DUMP_ATTEMPTS && e.is_dump_retryable() => attempt += 1,
            result => return result,
        }
    }
}

impl Socket {
    /// Sends a pre-sequenced batch and waits for an ACK to each of `acks`.
    pub fn request_batch(&mut self, batch: &[u8], acks: &[u32]) -> Result<()> {
        msg::check_lengths(batch)?;
        sys::send(self.fd.as_fd(), batch)?;
        let mut pending = acks.to_vec();
        // errors may also name the batch begin/end messages around the objects
        let lo = acks.iter().min().map_or(0, |s| s.wrapping_sub(1));
        let hi = acks.iter().max().map_or(0, |s| s.wrapping_add(1));
        while !pending.is_empty() {
            let n = sys::recv(self.fd.as_fd(), &mut self.buf)?;
            let datagram = self.buf.get(..n).unwrap_or_default();
            for m in Messages::new(datagram) {
                let m = m?;
                if m.kind != NLMSG_ERROR {
                    continue;
                }
                let ours = (lo..=hi).contains(&m.seq);
                match m.error()? {
                    (0, _) => pending.retain(|&s| s != m.seq),
                    (errno, text) if ours => return Err(Error::from_errno(errno, text)),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

fn done(m: &NlMsg<'_>, interrupted: bool) -> Result<()> {
    match msg::read_i32(m.payload, 0) {
        Some(e) if e < 0 => Err(Error::from_errno(e.saturating_neg(), None)),
        _ if interrupted => Err(Error::DumpInterrupted),
        _ => Ok(()),
    }
}

impl AsFd for Socket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// A non-blocking netlink socket subscribed to multicast groups, for use
/// with an external poll loop.
#[derive(Debug)]
pub struct NotifySocket {
    fd: OwnedFd,
    buf: Vec<u8>,
}

impl NotifySocket {
    /// Opens a non-blocking socket for `protocol` joined to `groups`.
    pub fn new(protocol: i32, groups: &[u32]) -> Result<Self> {
        let fd = sys::socket(protocol, true)?;
        // SO_RCVBUFFORCE needs CAP_NET_ADMIN; SO_RCVBUF is capped by rmem_max
        let (level, size) = (libc::SOL_SOCKET, NOTIFY_BUFFER_SIZE);
        if sys::setsockopt_int(fd.as_fd(), level, libc::SO_RCVBUFFORCE, size).is_err() {
            let _ = sys::setsockopt_int(fd.as_fd(), level, libc::SO_RCVBUF, size);
        }
        sys::bind(fd.as_fd())?;
        let socket = Self {
            fd,
            buf: vec![0; 16384],
        };
        for &group in groups {
            socket.add_membership(group)?;
        }
        Ok(socket)
    }

    pub fn add_membership(&self, group: u32) -> Result<()> {
        let group = i32::try_from(group).map_err(|_| Error::InvalidArgument("group"))?;
        Ok(sys::setsockopt_int(
            self.fd.as_fd(),
            SOL_NETLINK,
            NETLINK_ADD_MEMBERSHIP,
            group,
        )?)
    }

    /// The effective receive buffer size, as the kernel reports it.
    #[cfg(test)]
    pub(crate) fn receive_buffer_size(&self) -> io::Result<i32> {
        sys::getsockopt_int(self.fd.as_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF)
    }

    /// Calls `f` for each queued message and returns once the queue is empty.
    /// On `ENOBUFS` it discards the rest of the queue, then returns the overrun.
    pub fn drain(&mut self, mut f: impl FnMut(&NlMsg<'_>)) -> Result<()> {
        let mut overrun = None;
        loop {
            let n = match sys::recv(self.fd.as_fd(), &mut self.buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return overrun.map_or(Ok(()), |e| Err(Error::Io(e)));
                }
                Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => {
                    overrun = Some(e);
                    continue;
                }
                Err(e) => return Err(Error::Io(e)),
            };
            // what predates the caller's resync is not delivered
            if overrun.is_some() {
                continue;
            }
            let datagram = self.buf.get(..n).unwrap_or_default();
            Messages::new(datagram)
                .map_while(Result::ok)
                .for_each(|m| f(&m));
        }
    }
}

impl AsFd for NotifySocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl AsRawFd for NotifySocket {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}
