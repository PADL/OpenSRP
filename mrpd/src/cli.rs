// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! The command line, option for option as the Swift mrpd's `ArgumentParser` accepted it.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use log::LevelFilter;
use mrp_linux::FilteringType;

pub const USAGE: &str = "Usage: mrpd --bridge-interface <bridge-interface> [<options>]\n  \
See 'mrpd --help' for more information.";

pub const HELP: &str = "\
USAGE: mrpd --bridge-interface <bridge-interface> [<options>]

OPTIONS:
  -b, --bridge-interface <bridge-interface>
                          Master bridge interface name
  -q, --q-disc-handle <q-disc-handle>
                          Qdisc handle (default: 36864)
  --force-avb-capable     Force ports to advertise as AVB capable
  --ignore-as-capable/--no-ignore-as-capable
                          Ignore gPTP asCapable, do not query PTP
                          (--no-ignore-as-capable enforces 35.2.1) (default:
                          --ignore-as-capable)
  --enable-talker-pruning Enable MSRP talker pruning
  --leave-immediate/--no-leave-immediate
                          MSRP immediate Registrar leave on received Leave
                          (default: --leave-immediate)
  --max-fan-in-ports <max-fan-in-ports>
                          Maximum number of MSRP fan-in ports (default: 0)
  --max-talker-attributes <max-talker-attributes>
                          Global MSRP Talker attribute limit (0 disables the
                          limit) (default: 150)
  --class-a-qdisc-handle <class-a-qdisc-handle>
                          MSRP SR class A Qdisc handle (queue), default
                          highest queue
  --class-b-qdisc-handle <class-b-qdisc-handle>
                          MSRP SR class B Qdisc handle (queue), default second
                          highest
  --class-a-delta-bandwidth <class-a-delta-bandwidth>
                          MSRP SR class A delta bandwidth percentage
  --class-b-delta-bandwidth <class-b-delta-bandwidth>
                          MSRP SR class B delta bandwidth percentage
  --configure-egress-queues
                          Automatically configure MQPRIO egress queues
  --configure-ingress-queues
                          Automatically configure DCBNL ingress queue (PCP)
                          mapping
  --configure-queues      Automatically configure both ingress and egress
                          queues
  --configure-ingress-mdb Install an MDB entry on the Talker's ingress port
                          (secure switch mode)
  --configure-nft-drop/--no-configure-nft-drop
                          Install an nftables drop for MMRP/MVRP frames so the
                          bridge does not flood them (default:
                          --configure-nft-drop)
  --configure-filtering <configure-filtering>
                          Per-port AVB admission-control mechanism (marvell,
                          tcflower)
  --sr-p-vid <sr-p-vid>   MSRP SR PVID (the VLAN both SR classes declare,
                          35.2.1.4) (default: 2)
  --exclude-iface <exclude-iface>
                          Exclude physical interface (may be specified
                          multiple times)
  --internal-iface <internal-iface>
                          Bridge port that is a virtual link to an end station
                          on this host: no queues, shaper or filtering are
                          configured for it (may be specified multiple times)
  --exclude-vlan <exclude-vlan>
                          Exclude VLAN From MVRP (may be specified multiple
                          times)
  -l, --log-level <log-level>
                          Log level (values: trace, debug, info, notice,
                          warning, error, critical; default: info)
  --enable-mmrp           Enable MMRP
  --enable-mvrp           Enable MVRP
  --declare-pvid/--no-declare-pvid
                          Declare each port's PVID over MVRP (11.2.1.3)
                          (default: --no-declare-pvid)
  --enable-msrp           Enable MSRP
  --pmc-uds-path <pmc-uds-path>
                          PTP management client domain socket path
  --pmc-transport-specific <pmc-transport-specific>
                          PTP management client transportSpecific, which must
                          match ptp4l's UDS port (0-15) (default: 1)
  --join-time <join-time> MRP Join time interval (default: 0.2 seconds)
  --leave-time <leave-time>
                          MRP Leave time interval (default: 5.0 seconds)
  --leave-all-time <leave-all-time>
                          MRP LeaveAll time interval (default: 10.0 seconds)
  --periodic-time <periodic-time>
                          MRP Periodic TX time interval (0 = disabled)
                          (default: 1.0 seconds)
  -r, --rest-server-port <rest-server-port>
                          REST HTTP server port (served only by a build with
                          the rest-api feature)
  --version               Show the version.
  -h, --help              Show help information.
";

/// `--log-level`, as swift-log names its levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Notice,
    Warning,
    Error,
    Critical,
}

impl LogLevel {
    /// The `log` crate has no notice or critical: they fold into info and error.
    #[must_use]
    pub fn filter(self) -> LevelFilter {
        match self {
            Self::Trace => LevelFilter::Trace,
            Self::Debug => LevelFilter::Debug,
            Self::Info | Self::Notice => LevelFilter::Info,
            Self::Warning => LevelFilter::Warn,
            Self::Error | Self::Critical => LevelFilter::Error,
        }
    }
}

impl FromStr for LogLevel {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        Ok(match s {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "info" => Self::Info,
            "notice" => Self::Notice,
            "warning" => Self::Warning,
            "error" => Self::Error,
            "critical" => Self::Critical,
            _ => return Err(()),
        })
    }
}

/// MSRP's options.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "one per command-line flag")]
pub struct MsrpOptions {
    pub force_avb_capable: bool,
    pub ignore_as_capable: bool,
    pub enable_talker_pruning: bool,
    pub leave_immediate: bool,
    pub max_fan_in_ports: usize,
    pub max_talker_attributes: usize,
    /// 1-based transmit queues
    pub class_a_qdisc_handle: Option<u32>,
    pub class_b_qdisc_handle: Option<u32>,
    /// percent of the link
    pub class_a_delta_bandwidth: Option<u32>,
    pub class_b_delta_bandwidth: Option<u32>,
    /// `--configure-egress-queues` or `--configure-queues`
    pub configure_egress_queues: bool,
    /// `--configure-ingress-queues` or `--configure-queues`
    pub configure_ingress_queues: bool,
    pub configure_ingress_mdb: bool,
    pub sr_pvid: u16,
}

impl Default for MsrpOptions {
    fn default() -> Self {
        Self {
            force_avb_capable: false,
            ignore_as_capable: true,
            enable_talker_pruning: false,
            leave_immediate: true,
            max_fan_in_ports: 0,
            max_talker_attributes: 150,
            class_a_qdisc_handle: None,
            class_b_qdisc_handle: None,
            class_a_delta_bandwidth: None,
            class_b_delta_bandwidth: None,
            configure_egress_queues: false,
            configure_ingress_queues: false,
            configure_ingress_mdb: false,
            sr_pvid: 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools, reason = "one per command-line flag")]
pub struct Options {
    pub bridge_interface: String,
    pub qdisc_handle: u16,
    pub exclude_iface: Vec<String>,
    pub internal_iface: Vec<String>,
    pub exclude_vlan: Vec<u16>,
    pub log_level: LogLevel,
    /// After `--enable-srp`, which selects MVRP and MSRP without MMRP.
    pub enable_mmrp: bool,
    pub enable_mvrp: bool,
    pub enable_msrp: bool,
    pub declare_pvid: bool,
    pub force_full_participant: bool,
    pub configure_nft_drop: bool,
    pub configure_filtering: Option<FilteringType>,
    pub pmc_uds_path: Option<PathBuf>,
    pub pmc_transport_specific: u8,
    pub join_time: Duration,
    pub leave_time: Duration,
    pub leave_all_time: Duration,
    pub periodic_time: Duration,
    /// The REST API's port; without the `rest-api` feature it is accepted and ignored.
    pub rest_server_port: Option<u16>,
    pub msrp: MsrpOptions,
}

impl Options {
    fn new(bridge_interface: String) -> Self {
        Self {
            bridge_interface,
            qdisc_handle: 0x9000,
            exclude_iface: Vec::new(),
            internal_iface: Vec::new(),
            exclude_vlan: Vec::new(),
            log_level: LogLevel::Info,
            enable_mmrp: false,
            enable_mvrp: false,
            enable_msrp: false,
            declare_pvid: false,
            force_full_participant: false,
            configure_nft_drop: true,
            configure_filtering: None,
            pmc_uds_path: None,
            pmc_transport_specific: 1,
            join_time: Duration::from_millis(200),
            leave_time: Duration::from_secs(5),
            leave_all_time: Duration::from_secs(10),
            periodic_time: Duration::from_secs(1),
            rest_server_port: None,
            msrp: MsrpOptions::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Run(Box<Options>),
    Help,
    Version,
}

/// A usage error (exit status 64).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError(String);

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CliError {}

fn error(message: impl Into<String>) -> CliError {
    CliError(message.into())
}

fn invalid(value: &str, name: &str) -> CliError {
    error(format!(
        "The value '{value}' is invalid for '--{name} <{name}>'"
    ))
}

fn parsed<T: FromStr>(value: &str, name: &str) -> Result<T, CliError> {
    value.parse().map_err(|_| invalid(value, name))
}

/// Non-negative decimal seconds, e.g. `0.2`; digits past nanoseconds are dropped.
fn decimal_seconds(value: &str) -> Option<Duration> {
    let value = value.strip_prefix('+').unwrap_or(value);
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() && fraction.is_empty() || !digits(whole) || !digits(fraction) {
        return None;
    }
    let secs = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let mut nanos = 0;
    for (i, b) in fraction.bytes().take(9).enumerate() {
        nanos += u32::from(b - b'0') * 10u32.pow(8 - u32::try_from(i).ok()?);
    }
    Some(Duration::new(secs, nanos))
}

/// Seconds as a decimal, without exponents.
fn seconds(value: &str, name: &str) -> Result<Duration, CliError> {
    decimal_seconds(value).ok_or_else(|| invalid(value, name))
}

const VALUE_OPTIONS: [&str; 21] = [
    "bridge-interface",
    "q-disc-handle",
    "max-fan-in-ports",
    "max-talker-attributes",
    "class-a-qdisc-handle",
    "class-b-qdisc-handle",
    "class-a-delta-bandwidth",
    "class-b-delta-bandwidth",
    "configure-filtering",
    "sr-p-vid",
    "exclude-iface",
    "internal-iface",
    "exclude-vlan",
    "log-level",
    "pmc-uds-path",
    "pmc-transport-specific",
    "join-time",
    "leave-time",
    "leave-all-time",
    "periodic-time",
    "rest-server-port",
];

fn long_name(short: &str) -> Option<&'static str> {
    Some(match short {
        "b" => "bridge-interface",
        "q" => "q-disc-handle",
        "l" => "log-level",
        "r" => "rest-server-port",
        "h" => "help",
        _ => return None,
    })
}

/// Applies a flag, or for `no-` names its inversion; false if `name` is not a flag.
fn apply_flag(options: &mut Options, srp: &mut bool, name: &str) -> bool {
    let (name, value) = match name.strip_prefix("no-") {
        Some(
            inverted @ ("ignore-as-capable" | "leave-immediate" | "configure-nft-drop"
            | "declare-pvid"),
        ) => (inverted, false),
        _ => (name, true),
    };
    let msrp = &mut options.msrp;
    let field = match name {
        "force-avb-capable" => &mut msrp.force_avb_capable,
        "ignore-as-capable" => &mut msrp.ignore_as_capable,
        "enable-talker-pruning" => &mut msrp.enable_talker_pruning,
        "leave-immediate" => &mut msrp.leave_immediate,
        "configure-egress-queues" => &mut msrp.configure_egress_queues,
        "configure-ingress-queues" => &mut msrp.configure_ingress_queues,
        "configure-queues" => {
            msrp.configure_egress_queues |= value;
            &mut msrp.configure_ingress_queues
        }
        "configure-ingress-mdb" => &mut msrp.configure_ingress_mdb,
        "configure-nft-drop" => &mut options.configure_nft_drop,
        "enable-mmrp" => &mut options.enable_mmrp,
        "enable-mvrp" => &mut options.enable_mvrp,
        "declare-pvid" => &mut options.declare_pvid,
        "enable-msrp" => &mut options.enable_msrp,
        "enable-srp" => srp,
        "force-full-participant" => &mut options.force_full_participant,
        _ => return false,
    };
    // --configure-queues ORs into both egress and ingress, alongside the specific flags
    if name == "configure-queues" {
        *field |= value;
    } else {
        *field = value;
    }
    true
}

fn apply_value(options: &mut Options, name: &str, value: &str) -> Result<(), CliError> {
    let msrp = &mut options.msrp;
    match name {
        "bridge-interface" => value.clone_into(&mut options.bridge_interface),
        "q-disc-handle" => options.qdisc_handle = parsed(value, name)?,
        "max-fan-in-ports" => msrp.max_fan_in_ports = parsed(value, name)?,
        "max-talker-attributes" => msrp.max_talker_attributes = parsed(value, name)?,
        "class-a-qdisc-handle" => msrp.class_a_qdisc_handle = Some(parsed(value, name)?),
        "class-b-qdisc-handle" => msrp.class_b_qdisc_handle = Some(parsed(value, name)?),
        "class-a-delta-bandwidth" => msrp.class_a_delta_bandwidth = Some(parsed(value, name)?),
        "class-b-delta-bandwidth" => msrp.class_b_delta_bandwidth = Some(parsed(value, name)?),
        "configure-filtering" => options.configure_filtering = Some(parsed(value, name)?),
        "sr-p-vid" => msrp.sr_pvid = parsed(value, name)?,
        "exclude-iface" => options.exclude_iface.push(value.to_owned()),
        "internal-iface" => options.internal_iface.push(value.to_owned()),
        "exclude-vlan" => options.exclude_vlan.push(parsed(value, name)?),
        "log-level" => options.log_level = parsed(value, name)?,
        "pmc-uds-path" => options.pmc_uds_path = Some(PathBuf::from(value)),
        "pmc-transport-specific" => options.pmc_transport_specific = parsed(value, name)?,
        "join-time" => options.join_time = seconds(value, name)?,
        "leave-time" => options.leave_time = seconds(value, name)?,
        "leave-all-time" => options.leave_all_time = seconds(value, name)?,
        "periodic-time" => options.periodic_time = seconds(value, name)?,
        "rest-server-port" => options.rest_server_port = Some(parsed(value, name)?),
        _ => return Err(error(format!("Unknown option '--{name}'"))),
    }
    Ok(())
}

/// Parses the arguments after the program name.
///
/// # Errors
/// The first usage error, as `ArgumentParser` would report it.
pub fn parse<I, S>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut options = Options::new(String::new());
    let mut bridge_given = false;
    let mut srp = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        let (name, inline) = if arg == "--" {
            match args.next() {
                Some(extra) => {
                    return Err(error(format!("Unexpected argument '{}'", extra.as_ref())));
                }
                None => break,
            }
        } else if let Some(long) = arg.strip_prefix("--") {
            match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            }
        } else if let Some(name) = arg.strip_prefix('-').and_then(long_name) {
            (name, None)
        } else if arg.starts_with('-') && arg.len() > 1 {
            return Err(error(format!("Unknown option '{arg}'")));
        } else {
            return Err(error(format!("Unexpected argument '{arg}'")));
        };
        let is_value_option = VALUE_OPTIONS.contains(&name);
        if !is_value_option {
            if inline.is_some() {
                return Err(error(format!("Option '--{name}' does not take a value")));
            }
            match name {
                "help" => return Ok(Command::Help),
                "version" => return Ok(Command::Version),
                _ if apply_flag(&mut options, &mut srp, name) => continue,
                _ => return Err(error(format!("Unknown option '{arg}'"))),
            }
        }
        let value = match inline {
            Some(value) => value.to_owned(),
            None => match args.next() {
                Some(value) => value.as_ref().to_owned(),
                None => return Err(error(format!("Missing value for '--{name} <{name}>'"))),
            },
        };
        apply_value(&mut options, name, &value)?;
        bridge_given |= name == "bridge-interface";
    }
    if !bridge_given {
        return Err(error(
            "Missing expected argument '--bridge-interface <bridge-interface>'",
        ));
    }
    if options.pmc_transport_specific > 0x0F {
        return Err(error("--pmc-transport-specific must be 0-15"));
    }
    if srp {
        options.enable_mmrp = false;
        options.enable_mvrp = true;
        options.enable_msrp = true;
    }
    Ok(Command::Run(Box::new(options)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Options {
        let mut all = vec!["-b", "br0"];
        all.extend_from_slice(args);
        match parse(all) {
            Ok(Command::Run(options)) => *options,
            other => panic!("{args:?}: {other:?}"),
        }
    }

    fn fails(args: &[&str]) -> String {
        match parse(args) {
            Err(e) => e.0,
            other => panic!("{args:?} should fail, got {other:?}"),
        }
    }

    #[test]
    fn defaults() {
        let o = run(&[]);
        let expected = Options::new("br0".into());
        assert_eq!(o, expected);
        assert_eq!(o.qdisc_handle, 0x9000);
        assert_eq!(o.log_level, LogLevel::Info);
        assert!(o.configure_nft_drop && !o.declare_pvid);
        assert!(!o.enable_mmrp && !o.enable_mvrp && !o.enable_msrp);
        assert_eq!(o.pmc_transport_specific, 1);
        assert_eq!(o.pmc_uds_path, None);
        assert_eq!(o.configure_filtering, None);
        assert_eq!(
            (o.join_time, o.leave_time, o.leave_all_time, o.periodic_time),
            (
                Duration::from_millis(200),
                Duration::from_secs(5),
                Duration::from_secs(10),
                Duration::from_secs(1)
            )
        );
        let m = o.msrp;
        assert!(m.ignore_as_capable && m.leave_immediate);
        assert!(!m.force_avb_capable && !m.enable_talker_pruning);
        assert_eq!((m.max_fan_in_ports, m.max_talker_attributes), (0, 150));
        assert_eq!(
            (m.class_a_qdisc_handle, m.class_b_qdisc_handle),
            (None, None)
        );
        assert_eq!(
            (m.class_a_delta_bandwidth, m.class_b_delta_bandwidth),
            (None, None)
        );
        assert!(!m.configure_egress_queues && !m.configure_ingress_queues);
        assert!(!m.configure_ingress_mdb);
        assert_eq!(m.sr_pvid, 2);
    }

    #[test]
    fn bridge_interface_forms() {
        for args in [
            ["-b", "br1"].as_slice(),
            &["--bridge-interface", "br1"],
            &["--bridge-interface=br1"],
            &["-b", "br0", "-b", "br1"],
        ] {
            match parse(args) {
                Ok(Command::Run(o)) => assert_eq!(o.bridge_interface, "br1", "{args:?}"),
                other => panic!("{args:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn every_flag() {
        type Check = fn(&Options) -> bool;
        let table: [(&str, Check); 15] = [
            ("--force-avb-capable", |o| o.msrp.force_avb_capable),
            ("--no-ignore-as-capable", |o| !o.msrp.ignore_as_capable),
            ("--enable-talker-pruning", |o| o.msrp.enable_talker_pruning),
            ("--no-leave-immediate", |o| !o.msrp.leave_immediate),
            ("--configure-egress-queues", |o| {
                o.msrp.configure_egress_queues && !o.msrp.configure_ingress_queues
            }),
            ("--configure-ingress-queues", |o| {
                o.msrp.configure_ingress_queues && !o.msrp.configure_egress_queues
            }),
            ("--configure-queues", |o| {
                o.msrp.configure_ingress_queues && o.msrp.configure_egress_queues
            }),
            ("--configure-ingress-mdb", |o| o.msrp.configure_ingress_mdb),
            ("--no-configure-nft-drop", |o| !o.configure_nft_drop),
            ("--enable-mmrp", |o| o.enable_mmrp),
            ("--enable-mvrp", |o| o.enable_mvrp),
            ("--declare-pvid", |o| o.declare_pvid),
            ("--enable-msrp", |o| o.enable_msrp),
            ("--force-full-participant", |o| o.force_full_participant),
            ("--enable-srp", |o| {
                !o.enable_mmrp && o.enable_mvrp && o.enable_msrp
            }),
        ];
        for (flag, check) in table {
            assert!(check(&run(&[flag])), "{flag}");
            // and nothing else differs from the defaults in its absence
            assert!(
                !check(&run(&[])) || flag == "--enable-srp",
                "{flag} default"
            );
        }
    }

    #[test]
    fn inversions_last_wins() {
        let o = run(&["--no-ignore-as-capable", "--ignore-as-capable"]);
        assert!(o.msrp.ignore_as_capable);
        let o = run(&["--leave-immediate", "--no-leave-immediate"]);
        assert!(!o.msrp.leave_immediate);
        let o = run(&["--no-configure-nft-drop", "--configure-nft-drop"]);
        assert!(o.configure_nft_drop);
        let o = run(&["--declare-pvid", "--no-declare-pvid"]);
        assert!(!o.declare_pvid);
        // --enable-srp overrides --enable-mmrp wherever it appears
        let o = run(&["--enable-srp", "--enable-mmrp"]);
        assert!(!o.enable_mmrp && o.enable_mvrp && o.enable_msrp);
    }

    #[test]
    fn every_value_option() {
        let o = run(&[
            "-q",
            "4096",
            "--max-fan-in-ports",
            "3",
            "--max-talker-attributes=0",
            "--class-a-qdisc-handle",
            "1",
            "--class-b-qdisc-handle",
            "2",
            "--class-a-delta-bandwidth",
            "80",
            "--class-b-delta-bandwidth",
            "5",
            "--configure-filtering",
            "tcflower",
            "--sr-p-vid",
            "3",
            "-l",
            "debug",
            "--pmc-uds-path",
            "/run/ptp4l",
            "--pmc-transport-specific",
            "15",
            "--join-time",
            "0.1",
            "--leave-time",
            "1",
            "--leave-all-time",
            "12.5",
            "--periodic-time",
            "0",
        ]);
        assert_eq!(o.qdisc_handle, 4096);
        assert_eq!(o.msrp.max_fan_in_ports, 3);
        assert_eq!(o.msrp.max_talker_attributes, 0);
        assert_eq!(o.msrp.class_a_qdisc_handle, Some(1));
        assert_eq!(o.msrp.class_b_qdisc_handle, Some(2));
        assert_eq!(o.msrp.class_a_delta_bandwidth, Some(80));
        assert_eq!(o.msrp.class_b_delta_bandwidth, Some(5));
        assert_eq!(o.configure_filtering, Some(FilteringType::TcFlower));
        assert_eq!(o.msrp.sr_pvid, 3);
        assert_eq!(o.log_level, LogLevel::Debug);
        assert_eq!(o.pmc_uds_path, Some(PathBuf::from("/run/ptp4l")));
        assert_eq!(o.pmc_transport_specific, 15);
        assert_eq!(o.join_time, Duration::from_millis(100));
        assert_eq!(o.leave_time, Duration::from_secs(1));
        assert_eq!(o.leave_all_time, Duration::from_millis(12_500));
        assert_eq!(o.periodic_time, Duration::ZERO);
        let o = run(&[
            "--configure-filtering",
            "marvell",
            "--log-level",
            "critical",
        ]);
        assert_eq!(o.configure_filtering, Some(FilteringType::Marvell));
        assert_eq!(o.log_level.filter(), LevelFilter::Error);
    }

    #[test]
    fn log_levels() {
        let table = [
            ("trace", LevelFilter::Trace),
            ("debug", LevelFilter::Debug),
            ("info", LevelFilter::Info),
            ("notice", LevelFilter::Info),
            ("warning", LevelFilter::Warn),
            ("error", LevelFilter::Error),
            ("critical", LevelFilter::Error),
        ];
        for (name, filter) in table {
            assert_eq!(run(&["-l", name]).log_level.filter(), filter, "{name}");
        }
    }

    #[test]
    fn decimal_seconds_forms() {
        let ms = Duration::from_millis;
        for (text, expected) in [
            ("0.2", Some(ms(200))),
            ("5", Some(ms(5000))),
            ("+1.5", Some(ms(1500))),
            (".25", Some(ms(250))),
            ("3.", Some(ms(3000))),
            ("0.0000000019", Some(Duration::from_nanos(1))),
            ("", None),
            (".", None),
            ("-1", None),
            ("1e3", None),
            ("nan", None),
            ("1.2.3", None),
        ] {
            assert_eq!(decimal_seconds(text), expected, "{text:?}");
        }
    }

    #[test]
    fn repeatable_options_accumulate() {
        let o = run(&[
            "--exclude-iface",
            "eth0",
            "--exclude-iface=eth1",
            "--internal-iface",
            "es0p",
            "--internal-iface=es1p",
            "--exclude-vlan",
            "1",
            "--exclude-vlan",
            "4094",
        ]);
        assert_eq!(o.exclude_iface, ["eth0", "eth1"]);
        assert_eq!(o.internal_iface, ["es0p", "es1p"]);
        assert_eq!(o.exclude_vlan, [1, 4094]);
        // a single-value option repeated keeps the last
        assert_eq!(run(&["-q", "1", "-q", "2"]).qdisc_handle, 2);
    }

    #[test]
    fn rest_server_port_is_accepted() {
        assert_eq!(run(&["-r", "81"]).rest_server_port, Some(81));
        assert_eq!(
            run(&["--rest-server-port", "80"]).rest_server_port,
            Some(80)
        );
        assert_eq!(
            run(&["--rest-server-port=8080"]).rest_server_port,
            Some(8080)
        );
        assert!(HELP.contains("--rest-server-port"));
    }

    #[test]
    fn help_and_version() {
        assert_eq!(parse(["--help"]), Ok(Command::Help));
        assert_eq!(parse(["-h"]), Ok(Command::Help));
        assert_eq!(parse(["--version"]), Ok(Command::Version));
        // help wins even without the required option
        assert_eq!(parse(["--enable-mvrp", "-h"]), Ok(Command::Help));
        assert!(HELP.contains("--sr-p-vid") && HELP.contains("--configure-nft-drop"));
    }

    #[test]
    fn errors() {
        let table: [(&[&str], &str); 15] = [
            (&[], "Missing expected argument '--bridge-interface"),
            (&["--enable-mvrp"], "Missing expected argument"),
            (&["-b"], "Missing value for '--bridge-interface"),
            (
                &["-b", "br0", "--frobnicate"],
                "Unknown option '--frobnicate'",
            ),
            (&["-b", "br0", "-x"], "Unknown option '-x'"),
            (&["-b", "br0", "extra"], "Unexpected argument 'extra'"),
            (&["-b", "br0", "--", "extra"], "Unexpected argument 'extra'"),
            (&["-b", "br0", "--enable-mmrp=yes"], "does not take a value"),
            (
                &["-b", "br0", "-q", "0x9000"],
                "invalid for '--q-disc-handle",
            ),
            (
                &["-b", "br0", "-q", "70000"],
                "invalid for '--q-disc-handle",
            ),
            (
                &["-b", "br0", "--exclude-vlan", "x"],
                "invalid for '--exclude-vlan",
            ),
            (&["-b", "br0", "-l", "verbose"], "invalid for '--log-level"),
            (
                &["-b", "br0", "--configure-filtering", "x"],
                "invalid for '--configure-filtering",
            ),
            (
                &["-b", "br0", "--join-time", "-1"],
                "invalid for '--join-time",
            ),
            (
                &["-b", "br0", "--pmc-transport-specific", "16"],
                "must be 0-15",
            ),
        ];
        for (args, message) in table {
            let e = fails(args);
            assert!(e.contains(message), "{args:?}: {e}");
        }
        assert!(fails(&["-b", "br0", "--rest-server-port=x"]).contains("invalid"));
        assert!(fails(&["-b", "br0", "-r", "65536"]).contains("invalid"));
        assert!(fails(&["-b", "br0", "--no-enable-mmrp"]).contains("Unknown option"));
        assert!(fails(&["-b", "br0", "--pmc-transport-specific", "256"]).contains("invalid"));
        // counts, queues and percentages are unsigned
        for option in [
            "--max-fan-in-ports",
            "--max-talker-attributes",
            "--class-a-qdisc-handle",
            "--class-b-delta-bandwidth",
        ] {
            assert!(
                fails(&["-b", "br0", option, "-1"]).contains("invalid"),
                "{option}"
            );
        }
        assert!(fails(&["-b", "br0", "--leave-time", "inf"]).contains("invalid"));
    }
}
