// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! mrpd: the IEEE 802.1Q MRP daemon (MVRP, MMRP, MSRP) for a Linux bridge.

mod cli;
mod service;

use std::collections::BTreeSet;
use std::fmt;
use std::process::ExitCode;

use log::{error, info};
use mrp::mmrp::MmrpApplication;
use mrp::model::{MrpError, MrpFlags, TimerConfiguration};
use mrp::msrp::{MsrpApplication, MsrpConfig, SrClassId, SrClassQueues};
use mrp::mvrp::MvrpApplication;
use mrp::{Applications, MrpController, Vlan};
use mrp_linux::{EventLoop, LinuxBridge, LinuxBridgeConfig};

use cli::{Command, Options};

/// `ArgumentParser`'s exit status for a usage error.
const EX_USAGE: u8 = 64;

#[derive(Debug)]
enum Error {
    Platform(mrp_linux::Error),
    Mrp(MrpError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Platform(e) => e.fmt(f),
            Self::Mrp(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<mrp_linux::Error> for Error {
    fn from(e: mrp_linux::Error) -> Self {
        Self::Platform(e)
    }
}

impl From<MrpError> for Error {
    fn from(e: MrpError) -> Self {
        Self::Mrp(e)
    }
}

fn timer_configuration(options: &Options) -> TimerConfiguration {
    TimerConfiguration::new(
        Some(options.join_time),
        Some(options.leave_time),
        Some(options.leave_all_time),
        Some(options.periodic_time),
    )
}

fn bridge_config(options: &Options, timers: &TimerConfiguration) -> LinuxBridgeConfig {
    LinuxBridgeConfig {
        bridge_name: options.bridge_interface.clone(),
        qdisc_handle: options.qdisc_handle,
        filtering: options.configure_filtering,
        pmc_uds_path: options.pmc_uds_path.clone(),
        pmc_transport_specific: options.pmc_transport_specific,
        port_exclusions: options.exclude_iface.iter().cloned().collect(),
        internal_ports: options.internal_iface.iter().cloned().collect(),
        configure_nft_drop: options.configure_nft_drop,
        stp_poll_interval: timers.leave_time / 5,
    }
}

/// MSRP's policy as main.swift built `MSRPApplication`'s flags and parameters; the
/// filtering mechanism itself is the platform's.
fn msrp_config(options: &Options) -> MsrpConfig {
    let msrp = &options.msrp;
    let defaults = MsrpConfig::default();
    let classes = |a: Option<u32>, b: Option<u32>| -> SrClassQueues {
        [(SrClassId::A, a), (SrClassId::B, b)]
            .into_iter()
            .filter_map(|(class, value)| value.map(|v| (class, v)))
            .collect()
    };
    // any delta bandwidth given replaces both defaults
    let delta_bandwidths = classes(msrp.class_a_delta_bandwidth, msrp.class_b_delta_bandwidth);
    MsrpConfig {
        force_avb_capable: msrp.force_avb_capable,
        configure_egress_queues: msrp.configure_egress_queues,
        configure_ingress_queues: msrp.configure_ingress_queues,
        ignore_as_capable: msrp.ignore_as_capable,
        talker_pruning: msrp.enable_talker_pruning,
        leave_immediate: msrp.leave_immediate,
        ingress_admission: msrp.configure_ingress_mdb,
        admission_filtering: options.configure_filtering.is_some(),
        max_fan_in_ports: msrp.max_fan_in_ports,
        sr_pvid: Vlan(msrp.sr_pvid),
        queues: classes(msrp.class_a_qdisc_handle, msrp.class_b_qdisc_handle),
        delta_bandwidths: if delta_bandwidths.is_empty() {
            defaults.delta_bandwidths.clone()
        } else {
            delta_bandwidths
        },
        max_talker_attributes: msrp.max_talker_attributes,
        ..defaults
    }
}

/// `LeaveAll` jitter seed: differs per start, so restarted peers do not align.
fn seed() -> u64 {
    let now = mrp_linux::monotonic_now();
    now.as_secs() ^ u64::from(now.subsec_nanos()) << 32 ^ u64::from(std::process::id())
}

fn run(options: &Options) -> Result<(), Error> {
    let timers = timer_configuration(options);
    let bridge = LinuxBridge::new(bridge_config(options, &timers))?;
    info!("starting MRP for bridge {}", bridge.name());
    let mut flags = MrpFlags::empty();
    flags.set(
        MrpFlags::FORCE_FULL_PARTICIPANT,
        options.force_full_participant,
    );
    let exclusions: BTreeSet<String> = options.exclude_iface.iter().cloned().collect();
    let mut controller = MrpController::new(
        bridge,
        timers,
        flags,
        exclusions,
        seed(),
        Applications::default(),
    );
    if options.enable_mmrp {
        controller.enable_mmrp(MmrpApplication)?;
    }
    if options.enable_mvrp {
        let vlans = options.exclude_vlan.iter().copied().map(Vlan).collect();
        controller.enable_mvrp(MvrpApplication::new(vlans, options.declare_pvid))?;
    }
    if options.enable_msrp {
        controller.enable_msrp(MsrpApplication::new(msrp_config(options)))?;
    }
    let mut event_loop = EventLoop::new(controller)?;
    #[cfg(feature = "rest-api")]
    if let Some(port) = options.rest_server_port {
        event_loop.serve_rest(port)?;
    }
    service::notify("READY=1");
    let result = event_loop.run();
    service::notify("STOPPING=1");
    info!(
        "stopping MRP for bridge {}",
        event_loop.controller().bridge().name()
    );
    drop(event_loop.shutdown());
    Ok(result?)
}

fn main() -> ExitCode {
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect();
    let Ok(args) = args else {
        eprintln!("Error: arguments must be UTF-8\n{}", cli::USAGE);
        return ExitCode::from(EX_USAGE);
    };
    let options = match cli::parse(args) {
        Ok(Command::Run(options)) => options,
        Ok(Command::Help) => {
            print!("{}", cli::HELP);
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("mrpd {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("Error: {e}\n{}", cli::USAGE);
            return ExitCode::from(EX_USAGE);
        }
    };
    service::init_logging(options.log_level.filter(), service::is_journal());
    #[cfg(not(feature = "rest-api"))]
    if options.rest_server_port.is_some() {
        log::warn!("REST API is not available in this build; ignoring --rest-server-port");
    }
    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn options_route_to_core_and_platform() {
        let args = [
            "-b",
            "br0",
            "--exclude-iface",
            "eth0",
            "--leave-time",
            "2",
            "--join-time",
            "5",
            "--configure-filtering",
            "marvell",
            "--no-configure-nft-drop",
            "-q",
            "4096",
        ];
        let Ok(Command::Run(options)) = cli::parse(args) else {
            panic!("parse");
        };
        let timers = timer_configuration(&options);
        // the core clamps the Join time
        assert_eq!(timers.join_time, Duration::from_millis(600));
        assert_eq!(timers.leave_time, Duration::from_secs(2));
        let config = bridge_config(&options, &timers);
        assert_eq!(config.bridge_name, "br0");
        assert_eq!(config.qdisc_handle, 4096);
        assert_eq!(config.filtering, Some(mrp_linux::FilteringType::Marvell));
        assert!(!config.configure_nft_drop);
        assert!(config.port_exclusions.contains("eth0"));
        assert_eq!(config.stp_poll_interval, Duration::from_millis(400));
    }

    fn options(args: &[&str]) -> Options {
        match cli::parse(args) {
            Ok(Command::Run(options)) => *options,
            other => panic!("{args:?}: {other:?}"),
        }
    }

    #[test]
    fn stock_unit_command_line() {
        let o = options(&[
            "--enable-srp",
            "-b",
            "br0",
            "--configure-egress-queues",
            "--configure-ingress-mdb",
            "--configure-filtering",
            "marvell",
        ]);
        assert!(!o.enable_mmrp && o.enable_mvrp && o.enable_msrp);
        let config = msrp_config(&o);
        let expected = MsrpConfig {
            configure_egress_queues: true,
            ignore_as_capable: true,
            ingress_admission: true,
            admission_filtering: true,
            ..MsrpConfig::default()
        };
        assert_eq!(config, expected);
        assert!(config.leave_immediate && config.disable_flow_control);
        assert_eq!(config.max_talker_attributes, 150);
        assert_eq!(config.delta_bandwidth(SrClassId::A), 75);
        let platform = bridge_config(&o, &timer_configuration(&o));
        assert_eq!(platform.filtering, Some(mrp_linux::FilteringType::Marvell));
        assert_eq!(platform.qdisc_handle, 0x9000);
        assert!(platform.configure_nft_drop);
    }

    #[test]
    fn each_msrp_option_maps_to_config() {
        type Check = fn(&MsrpConfig) -> bool;
        let table: [(&[&str], Check); 15] = [
            (&[], |c| {
                *c == MsrpConfig {
                    ignore_as_capable: true,
                    ..MsrpConfig::default()
                }
            }),
            (&["--force-avb-capable"], |c| c.force_avb_capable),
            (&["--no-ignore-as-capable"], |c| !c.ignore_as_capable),
            (&["--enable-talker-pruning"], |c| c.talker_pruning),
            (&["--no-leave-immediate"], |c| !c.leave_immediate),
            (&["--max-fan-in-ports", "4"], |c| c.max_fan_in_ports == 4),
            (&["--max-talker-attributes", "0"], |c| {
                c.max_talker_attributes == 0
            }),
            (
                &["--class-a-qdisc-handle", "1", "--class-b-qdisc-handle", "2"],
                |c| {
                    c.queues == [(SrClassId::A, 1), (SrClassId::B, 2)].into()
                        && c.sr_class_queues(Some(8)) == c.queues
                },
            ),
            (&["--class-b-qdisc-handle", "5"], |c| {
                c.queues == [(SrClassId::B, 5)].into()
                    && c.sr_class_queues(Some(8)).get(&SrClassId::A) == Some(&8)
            }),
            (&["--class-a-delta-bandwidth", "60"], |c| {
                c.delta_bandwidth(SrClassId::A) == 60 && c.delta_bandwidth(SrClassId::B) == 0
            }),
            // the whole default map is replaced, so class A then has none
            (&["--class-b-delta-bandwidth", "20"], |c| {
                c.delta_bandwidth(SrClassId::A) == 0 && c.delta_bandwidth(SrClassId::B) == 20
            }),
            (&["--configure-queues"], |c| {
                c.configure_egress_queues && c.configure_ingress_queues
            }),
            (&["--configure-ingress-queues"], |c| {
                c.configure_ingress_queues && !c.configure_egress_queues
            }),
            (&["--configure-filtering", "tcflower"], |c| {
                c.admission_filtering && !c.ingress_admission
            }),
            (&["--sr-p-vid", "3"], |c| c.sr_pvid == Vlan(3)),
        ];
        for (args, check) in table {
            let mut all = vec!["-b", "br0", "--enable-msrp"];
            all.extend_from_slice(args);
            assert!(check(&msrp_config(&options(&all))), "{args:?}");
        }
    }
}
