// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// The only unsafe code in this crate: socket creation, autobind and euid.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;

/// A non-blocking `AF_UNIX` datagram socket autobound to a unique abstract name.
pub(crate) fn autobound_datagram() -> io::Result<UnixDatagram> {
    let flags = libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: socket(2) takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a freshly created descriptor that nothing else owns.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // binding the address family alone requests autobind (unix(7))
    let family = libc::sa_family_t::try_from(libc::AF_UNIX).map_err(io::Error::other)?;
    let len =
        libc::socklen_t::try_from(size_of::<libc::sa_family_t>()).map_err(io::Error::other)?;
    // SAFETY: the address points at a live sa_family_t of exactly `len` bytes.
    let rc = unsafe {
        libc::bind(
            owned.as_raw_fd(),
            (&raw const family).cast::<libc::sockaddr>(),
            len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixDatagram::from(owned))
}

pub(crate) fn is_root() -> bool {
    // SAFETY: geteuid(2) has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}
