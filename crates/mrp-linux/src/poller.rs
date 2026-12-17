// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Level-triggered epoll over the daemon's file descriptors.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use crate::sys;

/// Identifies a registered fd in readiness events; never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Token(pub u64);

impl Token {
    pub const NETLINK: Self = Self(1);
    pub const SIGNAL: Self = Self(2);
    pub const PMC: Self = Self(3);
    pub const PMC_EVENTS: Self = Self(4);
    pub const MSTP: Self = Self(5);
    pub const REST: Self = Self(6);
    pub const NETLINK_TC: Self = Self(7);
    /// REST connections count up from here, clear of the receive sockets.
    pub const FIRST_REST_CONNECTION: Self = Self(1 << 48);
    /// Receive sockets count up from here.
    pub const FIRST_RX: Self = Self(1 << 32);
}

#[derive(Debug)]
pub struct Poller {
    epoll: OwnedFd,
}

impl Poller {
    /// # Errors
    /// The `epoll_create1` error.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            epoll: sys::epoll_create()?,
        })
    }

    /// # Errors
    /// The `epoll_ctl` error.
    pub fn add(&self, fd: BorrowedFd<'_>, token: Token) -> io::Result<()> {
        sys::epoll_add(self.epoll.as_fd(), fd, token.0)
    }

    /// Waits on a registered fd for writability instead of readability, or back.
    ///
    /// # Errors
    /// The `epoll_ctl` error.
    #[cfg(feature = "rest-api")]
    pub fn set_writable(&self, fd: BorrowedFd<'_>, token: Token, writable: bool) -> io::Result<()> {
        sys::epoll_modify(self.epoll.as_fd(), fd, token.0, writable)
    }

    /// # Errors
    /// The `epoll_ctl` error.
    pub fn delete(&self, fd: BorrowedFd<'_>) -> io::Result<()> {
        sys::epoll_delete(self.epoll.as_fd(), fd)
    }

    /// Fills `ready` with the tokens of readable fds; a negative timeout waits forever.
    ///
    /// # Errors
    /// The `epoll_wait` error.
    pub fn wait(
        &self,
        events: &mut [libc::epoll_event],
        timeout_ms: i32,
        ready: &mut Vec<Token>,
    ) -> io::Result<()> {
        ready.clear();
        let n = sys::epoll_wait(self.epoll.as_fd(), events, timeout_ms)?;
        ready.extend(events.iter().take(n).map(|e| Token(e.u64)));
        Ok(())
    }
}

/// SIGTERM and SIGINT, blocked and delivered through a signalfd.
#[derive(Debug)]
pub struct Signals {
    fd: OwnedFd,
}

impl Signals {
    pub fn termination() -> io::Result<Self> {
        Ok(Self {
            fd: sys::signalfd(&[libc::SIGTERM, libc::SIGINT])?,
        })
    }

    /// The next pending signal, if any.
    pub fn next(&self) -> io::Result<Option<u32>> {
        sys::read_signal(self.fd.as_fd())
    }
}

impl AsFd for Signals {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn poller_reports_readable_tokens() {
        let poller = Poller::new().unwrap();
        let (a, b) = UnixDatagram::pair().unwrap();
        poller.add(b.as_fd(), Token(42)).unwrap();
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 4];
        let mut ready = Vec::new();
        poller.wait(&mut events, 0, &mut ready).unwrap();
        assert!(ready.is_empty());
        a.send(b"x").unwrap();
        poller.wait(&mut events, 1000, &mut ready).unwrap();
        assert_eq!(ready, vec![Token(42)]);
        poller.delete(b.as_fd()).unwrap();
        poller.wait(&mut events, 0, &mut ready).unwrap();
        assert!(ready.is_empty());
    }
}
