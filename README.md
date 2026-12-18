# OpenSRP

OpenSRP is an implementation of the 802.1Q SRP suite of protocols: MMRP, MVRP and MSRP. They are used in AVB/TSN networks to coordinate stream reservations amongst Ethernet bridges.

OpenSRP supports bridging with the standard Linux kernel interfaces for forwarding entries and traffic control queueing.

OpenSRP is written in Rust. The earlier Swift implementation, which this one was ported from, is on the `swift` branch.

## How a stream reservation works

A stream reservation has four steps. The figure shows a talker, two bridges that run `mrpd`, a listener and one other station.

![Sequence diagram of a stream reservation through two bridges](docs/images/srp-reservation.svg)

1. **Join the SR VLAN (MVRP).** Each port declares the SR VLAN (VID 2 by default). `mrpd` registers the VLAN on the port that receives the declaration. Then it declares the VLAN on the other ports.
2. **Advertise the stream (MSRP).** The talker sends a Talker Advertise declaration. This declaration gives the stream ID, the SR class, the bandwidth and the accumulated latency. Each bridge makes sure that the egress port has sufficient bandwidth. Then it adds its own latency. MAP sends the declaration out of all the other ports, so the other station also receives it.
3. **Accept the stream.** The listener sends a Listener Ready declaration. This declaration goes back to the talker along the same path. The other station does not reply.
4. **Reserve the bandwidth.** A port that has a Talker Advertise and a Listener Ready makes a reservation. `mrpd` increases the CBS idle slope of the SR class on that egress port. It also adds an MDB entry for the stream destination address on that port. A Leave or a timeout removes the reservation.

If an egress port does not have sufficient bandwidth, the bridge does not send Talker Advertise on that port. It sends Talker Failed. This declaration contains a failure code and the ID of the bridge that failed the stream. The listener replies with Listener Asking Failed. No port makes a reservation.

![Sequence diagram of a failed reservation: Bridge B sends Talker Failed](docs/images/srp-reservation-failed.svg)

## Architecture

The Cargo workspace contains:

* `crates/mrp`: the protocol core, sans-IO: MRP state machines and MAP, the MMRP, MVRP and MSRP applications, and the bridge traits they drive. It has no Linux, socket or clock dependencies (it builds for `wasm32-unknown-unknown`).
* `crates/netlink`: hand-written rtnetlink, generic netlink (devlink) and nf_tables messages over `libc`
* `crates/pmc`: PTP management client (codec and non-blocking UNIX socket client)
* `crates/mstp`: client for the `mstpd` control socket
* `crates/mrp-linux`: the Linux platform: bridge and port model over netlink, `AF_PACKET` I/O, ethtool, an epoll event loop
* `crates/mrp-rest`: the read-only REST status API, sans-IO: HTTP request parsing, routing over the controller and JSON rendering (builds for `wasm32-unknown-unknown`); `mrp-linux` serves it from its event loop
* `mrpd`: the daemon: command line, logging and systemd notification

![Crate dependency graph](docs/images/crates.svg)

The figure shows the dependencies between the crates. `mrp` and `mrp-rest` do not use operating system interfaces. You can compile them for `wasm32-unknown-unknown`. In each of the other library crates, all `unsafe` code is in one file, `sys.rs`. The dashed arrow is optional: the `rest-api` feature enables it. `mrpd` also uses types from `mrp` directly. The figure does not show this dependency.

### Interfaces of `mrpd`

`mrpd` is not in the data path. The kernel bridge forwards the stream frames. `mrpd` sends and receives only the MRP control frames (MRPDUs). Then it changes the bridge configuration to agree with the reservations.

![mrpd and the components that it uses](docs/images/mrpd-context.svg)

`mrpd` uses these interfaces:

* rtnetlink, to monitor the ports and VLANs, and to write VLAN, FDB and MDB entries
* tc, to set the CBS idle slope for each SR class
* nftables, so that the bridge does not flood MVRP and MMRP frames (see [Configuring](#configuring))
* one `AF_PACKET` socket on each port, to send and receive MRPDUs
* the `ptp4l` management socket (PMC), to get the link delay and the asCapable state
* the `mstpd` control socket, to get the spanning-tree role of each port
* the REST status API, which is optional (dashed arrow)
* `sd_notify`, to tell systemd that `mrpd` is ready

The netlink port snapshot gives the per-port Forwarding *state* used to gate declarations (802.1Q 35.1.3.1), but not the spanning-tree *role*. For that `mrpd` polls `mstpd` over its control socket (the `mstp` crate is a non-blocking client that links no GPL code), and uses the role to drive MRP topology-change events: Flush! on a Root/Alternate→Designated transition (10.7.5.2) and Re-declare! on Designated→Root/Alternate (10.7.5.3). Bridges without `mstpd` simply never see a role change and skip this path.

MMRP, MVRP, and MSRP are "applications" of the generalized MRP protocol and state machine. Aplications are responsible for responding to MRP registrations (e.g. by adding a FDB entry) and also propagating MRP declarations to other bridge ports.

Note that whilst OpenSRP does have a platform abstraction layer, the initial platform is Linux, and we would prefer to push switch-specific functionality into the kernel rather than separate platform backends.

Note: `mrpd` is the sole MVRP entity on the bridge. Each port's statically configured VLANs — its tagged VLANs and its PVID (802.1Q 11.2.1.3), minus any passed with `--exclude-vlan` — are held as *Registration Fixed* (802.1Q 8.8.2, 10.7.2): the registration ignores peer Leaves, and MAP propagation declares the VLAN out the other bridge ports, so peers learn the bridge's membership without waiting for an inbound declaration (this matters when ingress filtering is enabled, and for interoperability). Configure the desired VLANs with `bridge vlan add` (static VLANs added or removed at runtime are picked up automatically), including the SR class VLAN — the SR_PVID named by the MSRP Domain declarations (both SR classes share the one SR_PVID, 802.1Q 35.2.1.4; override the default VID 2 with `--sr-p-vid`).

To distinguish an administrator's static VLAN from one `mrpd` itself added for a peer's dynamic registration, `mrpd` marks its own entries with the `BRIDGE_VLAN_INFO_DYNAMIC` flag (a small kernel patch; `bridge vlan` shows such entries as `dynamic`). Kernels **without** this flag silently ignore it; `mrpd` still tracks its own additions in-process, so behaviour is identical with one exception: after an `mrpd` restart, dynamic entries left in the kernel by the previous run cannot be told apart from static configuration and will be promoted to Registration Fixed (and thus survive the peer's Leave) until they are removed manually or the bridge is reconfigured. On patched kernels leftover dynamic entries are recognised and remain dynamic across restarts.

Because `mrpd` runs its own MVRP applicant/registrar and performs attribute propagation itself, do **not** also enable the Linux in-kernel MVRP applicant on a bridge port it manages (i.e. do not `ip link set dev <vlan-if> type vlan mvrp on` stacked over a managed port), and do not run a second MVRP daemon (such as [mvrpd](https://github.com/michael-dev/mvrpd)) against the same bridge. The kernel's 8021q MVRP applicant is still the correct way for a Linux *end station* to declare VLAN membership toward the bridge — that is a peer on the far end of a link, not a co-resident applicant. The pre-routing nftables drop rule (see below) is mandatory: it stops the bridge from flooding MVRP frames so that `mrpd` can propagate them itself.

(If you wish to send AVTP packets from a local end station you should create a VLAN interface and read [this](https://tsn.readthedocs.io/vlan.html) document on configuring `egress-qos-map`, but bear in mind that OpenSRP end-station support is incomplete at the time of writing.)

### Event loop

`mrpd` uses one thread and one epoll loop. It does not use an async runtime or locks.

![The mrpd event loop](docs/images/event-loop.svg)

Each input is a file descriptor. The next timer deadline of the controller sets the `epoll_wait` timeout. The controller changes the bridge only through the `Bridge` trait. The tests use this trait to replace the kernel with a mock bridge. On each pass, the loop reads a maximum of 64 frames from each socket. Then a flood on one port cannot block the other ports.

## Configuring

Configuration prior to running the `mrpd` daemon is left to the administrator, and can be performed with standard Linux tools such as `bridge` and `tc`. The `config-srp-*.sh` scripts in [configs](configs/) are a good starting point, but essentially the assumptions are as follows:

* A Linux bridge is configured with at least two network interfaces
* The `mqprio` qdisc is configured for class A and B streams according to the documentation [here](https://tsn.readthedocs.io/qdiscs.html).

Note that `mrpd` will adjust the Credit Based Shaper (CBS) parameters dynamically depending on stream reservations (if there are no reservations, the `cbs` qdisc will be replaced with the default `pfifo_fast` one).

By default `mrpd` installs a pre-routing nftables hook itself, dropping the customer-bridge MMRP/MVRP group addresses so the bridge does not flood them: `mrpd` snoops these frames over an ingress raw `AF_PACKET` socket (before the bridge consumes them) and propagates them itself. The table is owned by `mrpd`'s netlink socket, so the kernel removes it automatically when `mrpd` exits or crashes, leaving no stale rule behind. Pass `--no-configure-nft-drop` to disable this (for example to configure the rule out-of-band); the equivalent manual rule is:

```bash
nft add rule bridge nat PREROUTING meta ibrname ${BR} ether daddr 01:80:c2:00:00:21 drop
```

(The approach of dropping MVRP so a userspace daemon can propagate it is inspired by Michael Braun's [mvrpd](https://github.com/michael-dev/mvrpd).)

If you wish to use a parent qdisc handle other than 0x9000, you will need to pass this as an option to `mrpd` with `--q-disc-handle`.

Accurate reporting of the SRP accumulated latency requires a local PTP instance that can report the mean link delay over the PTP management interface. Currently only [LinuxPTP](https://linuxptp.nwtime.org) is supported, although any PTP server that supports PMC over a domain socket as well as the LinuxPTP `GET_PORT_DATA_SET_NP` and `GET_PORT_PROPERTIES_NP` extensions should work.

The management client sends transportSpecific (majorSdoId) 1, as 802.1AS has it, and accepts only replies that carry the same value. `ptp4l` silently drops a management request whose transportSpecific differs from its UDS port's. With LinuxPTP's `gPTP.cfg` this is 1 globally, which matches; a configuration that sets `transportSpecific` per port instead leaves the UDS port at 0, so pass `--pmc-transport-specific 0` to `mrpd`. ptp4l always replies with its UDS port's own value, even when `ignore_transport_specific` lets it accept any request (as linuxptp's CMLDS server configurations do, with `transportSpecific 2`), so set the option to the UDS port's value in that case too.

There are various parameters to `mrpd` which can be listed with the `--help` option.

## Running

Command-line usage of the `mrpd` daemon is as follows:

```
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
```

A typical invocation would look like:

```bash
mrpd -b br0 --enable-srp --configure-egress-queues
```

Note that the `trace` log level will log a _lot_ of messages. `--enable-srp` is a (hidden) synonym which will enable MVRP and MSRP, and disable MMRP. Timer intervals are decimal seconds (e.g. `0.2`). `-r`/`--rest-server-port` serves the read-only REST status API that `tools/mrp` queries, when `mrpd` is built with the `rest-api` cargo feature (see Building); without it the option is accepted and ignored with a warning.

Higher queue numbers have higher scheduling priority, so by default the SR classes take the two highest queues of the port (queues 4 and 3 on a four-queue switch, 8 and 7 on an eight-queue one). This is broken with the Intel i210 driver: with the recommended configuration, you will need to pass `--class-a-qdisc-handle 1 --class-b-qdisc-handle 2` when using this NIC.

## Building

`mrpd` builds with a stable Rust toolchain (edition 2024):

```bash
cargo build --release -p mrpd
cargo test --workspace
cargo check -p mrp --target wasm32-unknown-unknown   # the core stays OS-free
```

To cross-compile, add the target and install the matching GCC cross toolchain; the linkers are set in `.cargo/config.toml`:

```bash
rustup target add aarch64-unknown-linux-gnu armv7-unknown-linux-gnueabihf
cargo build --release -p mrpd --target aarch64-unknown-linux-gnu        # gcc-aarch64-linux-gnu
cargo build --release -p mrpd --target armv7-unknown-linux-gnueabihf    # gcc-arm-linux-gnueabihf
```

The REST status API (`-r`/`--rest-server-port`, queried by `tools/mrp`) is optional at compile time, as Swift's `RestAPI` trait was: it is off by default and enabled with the `rest-api` cargo feature, which adds no dependencies (a hand-written HTTP/1.1 server on the daemon's own epoll loop):

```bash
cargo build --release -p mrpd --features rest-api
```

The release binary is a single file of about 1 MB. Rust code and its standard library are linked statically; only glibc (2.34 or later) and `libgcc_s` are linked dynamically. There are no other runtime dependencies. [packaging/build-mrpd.sh](packaging/build-mrpd.sh) builds a Debian package. A fully static binary, with no dependency on glibc, can be built against musl: `cargo build --release -p mrpd --target aarch64-unknown-linux-musl` (the linker is set in `.cargo/config.toml`).

## Testing

The current test environments consist of:

* An x86\_64 server with two Intel i210 NICs with their SDP pins tied, using `ts2phc` and `ptp4l` in 802.1AS mode (no longer being tested)
* A Global Scale Technologies [MOCHAbin](https://globalscaletechnologies.com/product/MOCHAbin-copy/) with its stock 88E6141 switch chip replaced with a 88E6341, also using `ptp4l`
* A custom board (’XEBRA’) with a Raspberry Pi CM4 and a Marvell 88E6352

Kernel patches for the Marvell to support FQTSS and RMU are in the [rpi-6.18.y-xebros-rmu](https://github.com/PADL/linux/tree/rpi-6.18.y-xebros-rmu) branch. Packaging scripts for Ubuntu 24.04.4 can be found in [packaging](packaging/).

Endpoints we are testing include:

* MOTU Ultralite AVB (tested with i210, MOCHAbin)
* MOTU M64 (tested with MOCHAbin)
* MOTU 16A (2025) (tested with XEBRA, ESPRESSObin, MOCHAbin)
* macOS AVB stack (tested with i210)
* XMOS lib\_tsn (tested with XEBRA, ESPRESSObin, MOCHAbin)

Bridges have tested transitively (i.e. as upstream switches):

* Luminex Gigacore 10i
* Extreme x460-48p

Please reach out to myself (lukeh `at` lukktone `dot` com) for further information.
