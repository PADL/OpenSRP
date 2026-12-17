// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! systemd integration without libsystemd: readiness notification and journal logging.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};

use log::{Level, LevelFilter, Log, Metadata, Record};

/// Whether stderr is the journal stream systemd named in `JOURNAL_STREAM`; a redirected
/// stderr (e.g. a shell started from the unit) inherits the variable but not the stream.
#[must_use]
pub fn is_journal() -> bool {
    let Some(stream) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let stderr = io::stderr().as_fd().try_clone_to_owned().map(File::from);
    stderr
        .and_then(|f| f.metadata())
        .is_ok_and(|m| is_journal_stream(stream.as_bytes(), m.dev(), m.ino()))
}

/// Whether `JOURNAL_STREAM` (`device:inode`, both decimal) names this file.
fn is_journal_stream(stream: &[u8], dev: u64, ino: u64) -> bool {
    let parse = |s: &[u8]| std::str::from_utf8(s).ok()?.parse::<u64>().ok();
    let mut fields = stream.splitn(2, |&b| b == b':');
    let (Some(d), Some(i)) = (fields.next().and_then(parse), fields.next().and_then(parse)) else {
        return false;
    };
    (d, i) == (dev, ino)
}

/// `sd_notify(3)`: sends `state` to `$NOTIFY_SOCKET`, if set.
pub fn notify(state: &str) {
    if let Some(target) = std::env::var_os("NOTIFY_SOCKET")
        && let Err(e) = notify_to(target.as_bytes(), state)
    {
        log::warn!("sd_notify {state}: {e}");
    }
}

/// `target` is a path, or `@` and an abstract name.
fn notify_to(target: &[u8], state: &str) -> io::Result<()> {
    let address = match target.strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None if target.first() == Some(&b'/') => {
            SocketAddr::from_pathname(std::ffi::OsStr::from_bytes(target))?
        }
        None => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
    };
    UnixDatagram::unbound()?
        .send_to_addr(state.as_bytes(), &address)
        .map(drop)
}

/// The syslog priority journald reads from a `<N>` line prefix.
#[must_use]
pub fn syslog_priority(level: Level) -> u8 {
    match level {
        Level::Error => 3,
        Level::Warn => 4,
        Level::Info => 6,
        Level::Debug | Level::Trace => 7,
    }
}

/// One line per record on stderr, prefixed for the journal when under systemd.
struct StderrLogger {
    journal: bool,
}

static PLAIN: StderrLogger = StderrLogger { journal: false };
static JOURNAL: StderrLogger = StderrLogger { journal: true };

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let prefix = if self.journal {
            format!("<{}>", syslog_priority(record.level()))
        } else {
            let level = match record.level() {
                Level::Error => "error",
                Level::Warn => "warning",
                Level::Info => "info",
                Level::Debug => "debug",
                Level::Trace => "trace",
            };
            format!("mrpd {level}: ")
        };
        let mut stderr = io::stderr().lock();
        let _ = write_record(&mut stderr, &prefix, &record.args().to_string());
    }

    fn flush(&self) {}
}

/// One line per line of `message`, each with `prefix`, so the journal keeps the priority.
fn write_record(out: &mut impl Write, prefix: &str, message: &str) -> io::Result<()> {
    for line in message.lines() {
        writeln!(out, "{prefix}{line}")?;
    }
    Ok(())
}

pub fn init_logging(level: LevelFilter, journal: bool) {
    let logger = if journal { &JOURNAL } else { &PLAIN };
    if log::set_logger(logger).is_ok() {
        log::set_max_level(level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priorities() {
        assert_eq!(syslog_priority(Level::Error), 3);
        assert_eq!(syslog_priority(Level::Warn), 4);
        assert_eq!(syslog_priority(Level::Info), 6);
        assert_eq!(syslog_priority(Level::Trace), 7);
    }

    #[test]
    fn journal_stream_must_name_stderr() {
        assert!(is_journal_stream(b"8:12345", 8, 12345));
        assert!(!is_journal_stream(b"8:12345", 8, 12346));
        assert!(!is_journal_stream(b"9:12345", 8, 12345));
        assert!(!is_journal_stream(b"8", 8, 0));
        assert!(!is_journal_stream(b"x:1", 0, 1));
        assert!(!is_journal_stream(b"", 0, 0));
    }

    #[test]
    fn every_line_keeps_the_prefix() {
        let mut out = Vec::new();
        write_record(&mut out, "<3>", "first\nsecond").unwrap();
        assert_eq!(out, b"<3>first\n<3>second\n");
        out.clear();
        write_record(&mut out, "mrpd info: ", "one").unwrap();
        assert_eq!(out, b"mrpd info: one\n");
    }

    #[test]
    fn notify_reaches_an_abstract_socket() {
        let name = format!("mrpd-notify-test-{}", std::process::id());
        let address = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let receiver = UnixDatagram::bind_addr(&address).unwrap();
        notify_to(format!("@{name}").as_bytes(), "READY=1").unwrap();
        assert!(notify_to(b"relative", "READY=1").is_err());
        let mut buf = [0; 16];
        let n = receiver.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
    }
}
