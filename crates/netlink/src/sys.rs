// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The crate's only `unsafe` code: thin wrappers over libc netlink syscalls.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::Duration;

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

fn cvt_size(r: libc::ssize_t) -> io::Result<usize> {
    usize::try_from(r).map_err(|_| io::Error::last_os_error())
}

/// `socklen_t` for a fixed-size socket structure.
fn socklen<T>() -> libc::socklen_t {
    libc::socklen_t::try_from(size_of::<T>()).unwrap_or(libc::socklen_t::MAX)
}

/// Opens an `AF_NETLINK` raw socket for `protocol`.
pub(crate) fn socket(protocol: i32, nonblocking: bool) -> io::Result<OwnedFd> {
    let mut ty = libc::SOCK_RAW | libc::SOCK_CLOEXEC;
    if nonblocking {
        ty |= libc::SOCK_NONBLOCK;
    }
    // SAFETY: plain syscall with no pointer arguments.
    let fd = cvt(unsafe { libc::socket(libc::AF_NETLINK, ty, protocol) })?;
    // SAFETY: fd was just returned by socket() and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn sockaddr_nl() -> libc::sockaddr_nl {
    // SAFETY: sockaddr_nl is plain old data, for which all-zero is valid.
    let mut sa: libc::sockaddr_nl = unsafe { zeroed() };
    sa.nl_family = libc::sa_family_t::try_from(libc::AF_NETLINK).unwrap_or_default();
    sa
}

/// Binds with a kernel-assigned port id and returns that port id.
pub(crate) fn bind(fd: BorrowedFd<'_>) -> io::Result<u32> {
    let sa = sockaddr_nl();
    let ptr = std::ptr::from_ref(&sa).cast::<libc::sockaddr>();
    // SAFETY: ptr addresses a live sockaddr_nl of the stated length.
    cvt(unsafe { libc::bind(fd.as_raw_fd(), ptr, socklen::<libc::sockaddr_nl>()) })?;
    let mut out = sockaddr_nl();
    let mut len = socklen::<libc::sockaddr_nl>();
    let ptr = std::ptr::from_mut(&mut out).cast::<libc::sockaddr>();
    // SAFETY: ptr addresses writable storage of len bytes.
    cvt(unsafe { libc::getsockname(fd.as_raw_fd(), ptr, &raw mut len) })?;
    Ok(out.nl_pid)
}

pub(crate) fn setsockopt_int(
    fd: BorrowedFd<'_>,
    level: i32,
    name: i32,
    value: i32,
) -> io::Result<()> {
    let ptr = std::ptr::from_ref(&value).cast::<libc::c_void>();
    // SAFETY: ptr addresses a live c_int for the duration of the call.
    cvt(unsafe { libc::setsockopt(fd.as_raw_fd(), level, name, ptr, socklen::<i32>()) }).map(drop)
}

#[cfg(test)]
pub(crate) fn getsockopt_int(fd: BorrowedFd<'_>, level: i32, name: i32) -> io::Result<i32> {
    let mut value = 0i32;
    let mut len = socklen::<i32>();
    let ptr = std::ptr::from_mut(&mut value).cast::<libc::c_void>();
    // SAFETY: ptr addresses a writable c_int of len bytes for the duration of the call.
    cvt(unsafe { libc::getsockopt(fd.as_raw_fd(), level, name, ptr, &raw mut len) })?;
    Ok(value)
}

#[allow(
    clippy::unnecessary_fallible_conversions,
    clippy::useless_conversion,
    reason = "time_t and suseconds_t are 32-bit on armv7"
)]
pub(crate) fn set_recv_timeout(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<()> {
    // a zero timeval means "block forever"
    let timeout = timeout.max(Duration::from_micros(1));
    let tv = libc::timeval {
        // field types inferred: musl deprecates naming time_t and suseconds_t
        tv_sec: timeout.as_secs().try_into().unwrap_or(i32::MAX.into()),
        tv_usec: timeout.subsec_micros().try_into().unwrap_or_default(),
    };
    let ptr = std::ptr::from_ref(&tv).cast::<libc::c_void>();
    let len = socklen::<libc::timeval>();
    // SAFETY: ptr addresses a live timeval for the duration of the call.
    let r = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            ptr,
            len,
        )
    };
    cvt(r).map(drop)
}

/// Sends one datagram to the kernel (port 0).
pub(crate) fn send(fd: BorrowedFd<'_>, buf: &[u8]) -> io::Result<()> {
    let sa = sockaddr_nl();
    let addr = std::ptr::from_ref(&sa).cast::<libc::sockaddr>();
    loop {
        // SAFETY: buf and addr are live for the stated lengths.
        let r = unsafe {
            libc::sendto(
                fd.as_raw_fd(),
                buf.as_ptr().cast(),
                buf.len(),
                0,
                addr,
                socklen::<libc::sockaddr_nl>(),
            )
        };
        match cvt_size(r) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
            Ok(_) => return Ok(()),
        }
    }
}

/// Returns the datagram length (untruncated with `MSG_TRUNC`) and sender port.
fn recv_from(fd: BorrowedFd<'_>, buf: &mut [u8], flags: i32) -> io::Result<(usize, u32)> {
    loop {
        let mut sa = sockaddr_nl();
        let mut len = socklen::<libc::sockaddr_nl>();
        let addr = std::ptr::from_mut(&mut sa).cast::<libc::sockaddr>();
        // SAFETY: buf and addr are writable for the stated lengths.
        let r = unsafe {
            libc::recvfrom(
                fd.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                flags,
                addr,
                &raw mut len,
            )
        };
        match cvt_size(r) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
            Ok(n) => return Ok((n, sa.nl_pid)),
        }
    }
}

/// Receives one kernel datagram into `buf`, growing it as needed, and returns
/// its length. Datagrams from userspace senders are discarded.
pub(crate) fn recv(fd: BorrowedFd<'_>, buf: &mut Vec<u8>) -> io::Result<usize> {
    loop {
        // peek with MSG_TRUNC for the real size, as libnl does
        let (size, _) = recv_from(fd, buf, libc::MSG_PEEK | libc::MSG_TRUNC)?;
        if size > buf.len() {
            buf.resize(size, 0);
        }
        let (n, sender) = recv_from(fd, buf, 0)?;
        if sender == 0 {
            return Ok(n.min(buf.len()));
        }
    }
}
