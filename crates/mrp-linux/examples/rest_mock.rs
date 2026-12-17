// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! Serves the REST API over a populated mock controller, for exercising `tools/mrp`
//! and measuring memory: `rest_mock [port] [streams] [--no-listen]`.

#[path = "../../mrp-rest/tests/fixture/mod.rs"]
mod fixture;

use std::time::Instant;

use mrp_linux::{Poller, RestServer};

fn memory() -> String {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("VmRSS") || line.starts_with("VmHWM"))
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join(", ")
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let port = args.first().and_then(|a| a.parse().ok()).unwrap_or(0);
    let streams = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(0);
    let h = if streams == 0 {
        fixture::populated()
    } else {
        fixture::scaled(streams)
    };
    eprintln!("controller ready: {}", memory());
    if args.iter().any(|a| a == "--no-listen") {
        std::thread::sleep(std::time::Duration::from_secs(3600));
        return Ok(());
    }
    let poller = Poller::new()?;
    let mut server = RestServer::bind(port)?;
    server.register(&poller)?;
    eprintln!("listening on {}: {}", server.local_addr()?, memory());
    let start = Instant::now();
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
    let mut ready = Vec::new();
    let mut closed = 0u64;
    loop {
        let now = h.now + start.elapsed();
        let timeout = mrp_linux::epoll_timeout(now, server.next_deadline());
        poller.wait(&mut events, timeout, &mut ready)?;
        let now = h.now + start.elapsed();
        for &token in &ready {
            let before = server.connection_count();
            server.handle_ready(&poller, token, now, &h.controller);
            closed += u64::from(server.connection_count() < before);
            if closed > 0 && closed.is_multiple_of(50) && server.connection_count() < before {
                eprintln!("{closed} closed: {}", memory());
            }
        }
        server.handle_timeout(&poller, now);
    }
}
