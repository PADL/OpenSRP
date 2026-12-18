// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The crate's only `unsafe` code: thin wrappers over the Linux syscalls it uses.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::Duration;

use crate::packet::SockFilter;

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

fn socklen<T>() -> libc::socklen_t {
    libc::socklen_t::try_from(size_of::<T>()).unwrap_or(libc::socklen_t::MAX)
}

fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    let fd = cvt(fd)?;
    // SAFETY: fd was just returned by the kernel and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn setsockopt<T>(fd: BorrowedFd<'_>, level: i32, name: i32, value: &T) -> io::Result<()> {
    let ptr = std::ptr::from_ref(value).cast::<libc::c_void>();
    // SAFETY: ptr addresses a live T of the stated length for the duration of the call.
    cvt(unsafe { libc::setsockopt(fd.as_raw_fd(), level, name, ptr, socklen::<T>()) }).map(drop)
}

/// A non-blocking `AF_PACKET`/`SOCK_RAW` socket with protocol 0: it captures nothing
/// until bound, so a filter can be attached first.
pub(crate) fn packet_socket() -> io::Result<OwnedFd> {
    let ty = libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: plain syscall with no pointer arguments.
    owned(unsafe { libc::socket(libc::AF_PACKET, ty, 0) })
}

/// An unprivileged socket for interface ioctls.
pub(crate) fn ioctl_socket() -> io::Result<OwnedFd> {
    let ty = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC;
    // SAFETY: plain syscall with no pointer arguments.
    owned(unsafe { libc::socket(libc::AF_UNIX, ty, 0) })
}

pub(crate) fn attach_filter(fd: BorrowedFd<'_>, program: &[SockFilter]) -> io::Result<()> {
    let mut filter: Vec<libc::sock_filter> = program
        .iter()
        .map(|i| libc::sock_filter {
            code: i.code,
            jt: i.jt,
            jf: i.jf,
            k: i.k,
        })
        .collect();
    let prog = libc::sock_fprog {
        len: u16::try_from(filter.len())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?,
        filter: filter.as_mut_ptr(),
    };
    setsockopt(fd, libc::SOL_SOCKET, libc::SO_ATTACH_FILTER, &prog)
}

pub(crate) fn bind_link_layer(fd: BorrowedFd<'_>, address: &libc::sockaddr_ll) -> io::Result<()> {
    let ptr = std::ptr::from_ref(address).cast::<libc::sockaddr>();
    // SAFETY: ptr addresses a live sockaddr_ll of the stated length.
    cvt(unsafe { libc::bind(fd.as_raw_fd(), ptr, socklen::<libc::sockaddr_ll>()) }).map(drop)
}

pub(crate) fn add_packet_membership(
    fd: BorrowedFd<'_>,
    mreq: &libc::packet_mreq,
) -> io::Result<()> {
    setsockopt(fd, libc::SOL_PACKET, libc::PACKET_ADD_MEMBERSHIP, mreq)
}

/// One datagram; `WouldBlock` when none is queued. `EINTR` is retried.
pub(crate) fn recv(fd: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: buf is writable for its length.
        let r = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if let Ok(n) = usize::try_from(r) {
            return Ok(n);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

pub(crate) fn send_to_link_layer(
    fd: BorrowedFd<'_>,
    buf: &[u8],
    address: &libc::sockaddr_ll,
) -> io::Result<()> {
    let addr = std::ptr::from_ref(address).cast::<libc::sockaddr>();
    loop {
        // SAFETY: buf and addr are live for the stated lengths.
        let r = unsafe {
            libc::sendto(
                fd.as_raw_fd(),
                buf.as_ptr().cast(),
                buf.len(),
                0,
                addr,
                socklen::<libc::sockaddr_ll>(),
            )
        };
        if r >= 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// The octets the kernel may write for the command at the head of `data`; None for a
/// command this crate does not issue.
fn ethtool_len(data: &[u8]) -> Option<usize> {
    use crate::ethtool::{
        CHANNELS_LEN, CMD_LEN, ETHTOOL_GCHANNELS, ETHTOOL_GLINKSETTINGS, ETHTOOL_GPAUSEPARAM,
        ETHTOOL_GSET, ETHTOOL_SPAUSEPARAM, LINK_SETTINGS_LEN, PAUSE_LEN,
    };
    let command = u32::from_ne_bytes(data.get(..4)?.try_into().ok()?);
    match command {
        ETHTOOL_GSET => Some(CMD_LEN),
        ETHTOOL_GPAUSEPARAM | ETHTOOL_SPAUSEPARAM => Some(PAUSE_LEN),
        ETHTOOL_GCHANNELS => Some(CHANNELS_LEN),
        // the header, then three masks of the caller's link_mode_masks_nwords
        ETHTOOL_GLINKSETTINGS => {
            let nwords = usize::from(data.get(15)?.cast_signed().max(0).cast_unsigned());
            Some(LINK_SETTINGS_LEN + 3 * 4 * nwords)
        }
        _ => None,
    }
}

/// The ethtool ioctl, typed as this libc's request argument (glibc and musl differ).
const SIOCETHTOOL: libc::Ioctl = 0x8946;

/// `SIOCETHTOOL` on interface `name` with `data` as the command structure; `EINVAL`
/// unless `data` holds all the kernel may write for its command.
pub(crate) fn ethtool(fd: BorrowedFd<'_>, name: &str, data: &mut [u8]) -> io::Result<()> {
    if ethtool_len(data).is_none_or(|len| data.len() < len) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // SAFETY: ifreq is plain old data, for which all-zero is valid.
    let mut ifr: libc::ifreq = unsafe { zeroed() };
    if name.len() >= ifr.ifr_name.len() {
        return Err(io::Error::from_raw_os_error(libc::ERANGE));
    }
    for (dst, src) in ifr.ifr_name.iter_mut().zip(name.bytes()) {
        *dst = libc::c_char::from_ne_bytes([src]);
    }
    ifr.ifr_ifru.ifru_data = data.as_mut_ptr().cast();
    // SAFETY: ifr is live; data holds the whole command structure (checked above).
    cvt(unsafe { libc::ioctl(fd.as_raw_fd(), SIOCETHTOOL, &raw mut ifr) }).map(drop)
}

pub(crate) fn epoll_create() -> io::Result<OwnedFd> {
    // SAFETY: plain syscall with no pointer arguments.
    owned(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })
}

pub(crate) fn epoll_add(epoll: BorrowedFd<'_>, fd: BorrowedFd<'_>, token: u64) -> io::Result<()> {
    let mut event = libc::epoll_event {
        events: u32::try_from(libc::EPOLLIN).unwrap_or_default(),
        u64: token,
    };
    // SAFETY: event is live for the duration of the call.
    let r = unsafe {
        libc::epoll_ctl(
            epoll.as_raw_fd(),
            libc::EPOLL_CTL_ADD,
            fd.as_raw_fd(),
            &raw mut event,
        )
    };
    cvt(r).map(drop)
}

/// Switches a registered fd between read and write readiness.
#[cfg(feature = "rest-api")]
pub(crate) fn epoll_modify(
    epoll: BorrowedFd<'_>,
    fd: BorrowedFd<'_>,
    token: u64,
    writable: bool,
) -> io::Result<()> {
    let interest = if writable {
        libc::EPOLLOUT
    } else {
        libc::EPOLLIN
    };
    let mut event = libc::epoll_event {
        events: u32::try_from(interest).unwrap_or_default(),
        u64: token,
    };
    // SAFETY: event is live for the duration of the call.
    let r = unsafe {
        libc::epoll_ctl(
            epoll.as_raw_fd(),
            libc::EPOLL_CTL_MOD,
            fd.as_raw_fd(),
            &raw mut event,
        )
    };
    cvt(r).map(drop)
}

pub(crate) fn epoll_delete(epoll: BorrowedFd<'_>, fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: EPOLL_CTL_DEL ignores the (null) event argument.
    let r = unsafe {
        libc::epoll_ctl(
            epoll.as_raw_fd(),
            libc::EPOLL_CTL_DEL,
            fd.as_raw_fd(),
            std::ptr::null_mut(),
        )
    };
    cvt(r).map(drop)
}

/// Waits for readiness; `EINTR` returns no events.
pub(crate) fn epoll_wait(
    epoll: BorrowedFd<'_>,
    events: &mut [libc::epoll_event],
    timeout_ms: i32,
) -> io::Result<usize> {
    let max = i32::try_from(events.len()).unwrap_or(i32::MAX);
    // SAFETY: events is writable for max entries.
    let r = unsafe { libc::epoll_wait(epoll.as_raw_fd(), events.as_mut_ptr(), max, timeout_ms) };
    if let Ok(n) = usize::try_from(r) {
        return Ok(n);
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::Interrupted {
        Ok(0)
    } else {
        Err(e)
    }
}

/// Blocks `signals` for the calling thread and returns a non-blocking signalfd for them.
pub(crate) fn signalfd(signals: &[i32]) -> io::Result<OwnedFd> {
    // SAFETY: sigset_t is plain old data; sigemptyset initialises it below.
    let mut set: libc::sigset_t = unsafe { zeroed() };
    // SAFETY: set is a live sigset_t.
    cvt(unsafe { libc::sigemptyset(&raw mut set) })?;
    for &signal in signals {
        // SAFETY: set is a live, initialised sigset_t.
        cvt(unsafe { libc::sigaddset(&raw mut set, signal) })?;
    }
    // SAFETY: set is initialised; the old mask is not wanted.
    let r = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut()) };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(r));
    }
    // SAFETY: set is initialised and outlives the call.
    owned(unsafe { libc::signalfd(-1, &raw const set, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) })
}

/// The next queued signal number, or None when none is pending.
pub(crate) fn read_signal(fd: BorrowedFd<'_>) -> io::Result<Option<u32>> {
    // SAFETY: signalfd_siginfo is plain old data, for which all-zero is valid.
    let mut info: libc::signalfd_siginfo = unsafe { zeroed() };
    let len = size_of::<libc::signalfd_siginfo>();
    // SAFETY: info is writable for len bytes.
    let r = unsafe { libc::read(fd.as_raw_fd(), (&raw mut info).cast(), len) };
    match usize::try_from(r) {
        Ok(n) if n == len => Ok(Some(info.ssi_signo)),
        Ok(_) => Ok(None),
        Err(_) => {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(e)
            }
        }
    }
}

/// `CLOCK_MONOTONIC` as a duration since an arbitrary epoch.
#[must_use]
pub(crate) fn monotonic_now() -> Duration {
    // SAFETY: timespec is plain old data, for which all-zero is valid.
    let mut ts: libc::timespec = unsafe { zeroed() };
    // SAFETY: ts is writable; CLOCK_MONOTONIC cannot fail with a valid pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    Duration::new(
        u64::try_from(ts.tv_sec).unwrap_or_default(),
        u32::try_from(ts.tv_nsec).unwrap_or_default(),
    )
}

/// Sets `SO_RCVBUF`, e.g. to provoke a notification overrun.
#[cfg(test)]
pub(crate) fn set_receive_buffer(fd: BorrowedFd<'_>, bytes: libc::c_int) -> io::Result<()> {
    setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, &bytes)
}

/// Points `target`'s descriptor at `source`'s file, e.g. to make a socket's requests fail.
#[cfg(test)]
pub(crate) fn replace_fd(target: BorrowedFd<'_>, source: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: both descriptors are open; dup2 only retargets `target`'s number.
    if unsafe { libc::dup2(source.as_raw_fd(), target.as_raw_fd()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Sends `signal` to the calling thread, where a signalfd may have blocked it.
#[cfg(test)]
pub(crate) fn signal_current_thread(signal: libc::c_int) -> io::Result<()> {
    // SAFETY: plain syscalls on the calling thread's own handle.
    let r = unsafe { libc::pthread_kill(libc::pthread_self(), signal) };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    #[test]
    fn ethtool_refuses_short_or_unknown_buffers() {
        let socket = ioctl_socket().unwrap();
        let command = |cmd: u32, len: usize| {
            let mut data = vec![0u8; len];
            data[..4].copy_from_slice(&cmd.to_ne_bytes());
            data
        };
        let einval = |data: &mut [u8]| {
            let e = ethtool(socket.as_fd(), "lo", data).unwrap_err();
            e.raw_os_error() == Some(libc::EINVAL)
        };
        assert!(einval(&mut command(0x3c, 35)));
        assert!(einval(&mut command(0x01, 43)));
        assert!(einval(&mut command(0x12, 15)));
        assert!(einval(&mut command(0x999, 4096)));
        assert!(einval(&mut [0u8; 2]));
        // link settings: the header, plus the masks the caller sized for
        let mut settings = command(0x4c, 48);
        assert_eq!(ethtool_len(&settings), Some(48));
        settings[15] = 2;
        assert_eq!(ethtool_len(&settings), Some(48 + 24));
        assert!(einval(&mut settings));
        settings[15] = 0xFE;
        assert_eq!(ethtool_len(&settings), Some(48));
        assert_eq!(ethtool_len(&command(0x3c, 36)), Some(36));
    }
}
