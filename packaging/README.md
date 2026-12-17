# Switch-stack Debian packaging

Build scripts that produce Ubuntu **arm64** `.deb` packages for the AVB/TSN
switch stack, cross-compiled on this x86_64 Ubuntu host:

| Package      | Source                                          | Build system        |
|--------------|-------------------------------------------------|---------------------|
| `mrpd`       | this repo (`PADL/OpenSRP`), built in place      | Cargo (Rust)        |
| `mstpd`      | `github.com/mstpd/mstpd` (HEAD)                 | autotools (C)       |
| `linuxptp`   | `github.com/PADL/linuxptp` @ `inferno`          | make (C)            |
| `iproute2`   | `github.com/PADL/iproute2` @ `brport-filter-stream-reserved` | make (C) |
| `linux-image`/`linux-headers` | `github.com/PADL/linux` @ `rpi-6.18.y-xebros-rmu` | kernel `bindeb-pkg` |

Apart from `mrpd` (built from this repository), every component is **cloned
from git** (shallow) into `packaging/.work/`; nothing is read from local
working trees. The daemon packages install the systemd units from `../configs/`
and enable them on install, unless the admin disabled them. `mrpd` also
starts `ptp4l` and `avb.target` and restarts itself on install, and replacing
`mrpd-minimal` with `mrpd` (or the reverse) leaves the stack running. The kernel package is a native replacement for the
stock Ubuntu kernel (installs to `/boot`, runs `depmod` / initramfs
regeneration) and is configured with the Armada switch config kept in
`packaging/armada.config`.

## Prerequisites

- `aarch64-linux-gnu-` GCC cross toolchain (`gcc-aarch64-linux-gnu`).
- `dpkg-deb` (from `dpkg`, default on Ubuntu).
- For the kernel: kbuild deps `bc flex bison libssl-dev libelf-dev rsync kmod`
  plus the `.deb` packaging tools `debhelper libdw-dev` (the build passes
  `DPKG_FLAGS=-d` so noble's debhelper 13 satisfies the source's
  `debhelper-compat (= 12)`).
- For **mrpd** (Rust): a stable Rust toolchain with the cross targets
  `aarch64-unknown-linux-gnu` (arm64) and `armv7-unknown-linux-gnueabihf`
  (armhf), plus `gcc-arm-linux-gnueabihf` for armhf. The linkers are set in
  `../.cargo/config.toml`. No SDK or sysroot setup is needed.

### One-time setup for mrpd

```sh
rustup target add aarch64-unknown-linux-gnu armv7-unknown-linux-gnueabihf
```

### Building for armhf (32-bit ARM)

```sh
DEB_ARCH=armhf ./build-mrpd.sh
```

`build-mrpd.sh` runs `cargo build --release -p mrpd --target <triple>` for
`DEB_ARCH` (arm64 → `aarch64-unknown-linux-gnu`, armhf →
`armv7-unknown-linux-gnueabihf`; override with `RUST_TARGET`).
`BUILD_CONFIG=debug` builds the same optimised binary with debug info and
unstripped (version suffix `+debug`); `NOSTRIP=1` keeps a release build's
symbols. The binary requires glibc ≥ 2.34 on the target.

No `rpmbuild` / `mock` is involved — these are `.deb`s built by repackaging the
cross-compiled binaries (the cross toolchains do the compiling, `dpkg-deb`
just assembles the archive).

## Usage

```sh
cd packaging
./build-all.sh                 # mrpd, mstpd, linuxptp, iproute2  (fast)
./build-all.sh all             # + the kernel                    (slow)
./build-mrpd.sh                # one component at a time
./build-iproute2.sh
./build-kernel.sh
```

Finished packages land in `packaging/out/`. iproute2 fetches the arm64
`libmnl`/`libelf`/`libselinux` it links against automatically (from
ports.ubuntu.com); only mrpd needs the one-time setup above.

## Versioning

Each package version is a snapshot of a **base version** plus the component's
short git hash, e.g. `4.4+gitc2cd7cc`, which sorts just after the base release.

| Component | Base    | Override env             |
|-----------|---------|--------------------------|
| mrpd      | workspace `version` in `Cargo.toml` | `MRPD_BASE_VERSION` |
| mstpd     | `0.2.0` | `MSTPD_BASE_VERSION`     |
| linuxptp  | `4.4`   | `LINUXPTP_BASE_VERSION`  |
| iproute2  | `7.0.0` | `IPROUTE2_BASE_VERSION`  |

Override the whole version per build:

```sh
PKG_VERSION=1.4.0 ./build-mrpd.sh   # explicit version, used verbatim
PKG_USE_TAG=1     ./build-mrpd.sh   # from `git describe --tags`
```

## Overridable settings

Set as environment variables (see `common.sh` for the full list):

| Var               | Default                              | Meaning                       |
|-------------------|--------------------------------------|-------------------------------|
| `DEB_ARCH`        | `arm64`                              | target Debian architecture    |
| `CROSS_COMPILE`   | `aarch64-linux-gnu-`                 | cross toolchain prefix        |
| `RUST_TARGET`     | `aarch64-unknown-linux-gnu`          | cargo target for mrpd         |
| `MSTPD_GIT`       | `github.com/mstpd/mstpd.git`         | mstpd upstream                |
| `LINUXPTP_GIT` / `LINUXPTP_REF` | `PADL/linuxptp` / `inferno` | linuxptp repo + branch    |
| `IPROUTE2_GIT` / `IPROUTE2_REF` | `PADL/iproute2` / `brport-filter-stream-reserved` | iproute2 repo + branch |
| `LINUX_GIT` / `LINUX_REF` | `PADL/linux` / `rpi-6.18.y-xebros-rmu` | kernel repo + branch |
| `ARMADA_CONFIG`   | `packaging/armada.config`            | kernel config to build with   |
| `OUT_DIR`         | `packaging/out`                      | where `.deb`s are written     |

## Runtime configuration

The stack is parameterised by a single environment file, **`/etc/default/avb`**
(shipped by the `mrpd` package as a conffile):

```sh
BR=br0                                  # bridge mrpd operates on
INTERFACES="lan0 lan1 lan2 lan3"        # bridge member ports
GROUPS="91:e0:f0:01:00:00 ..."          # static SRP MDB groups
```

- `mrpd.service` sources it for `$BR`, `$INTERFACES`, `$GROUPS`.
- `ptp4l.service` sources it (optionally) and passes `$INTERFACES` to `ptp4l`
  via `-i`; `gPTP.cfg` (installed by `linuxptp`) carries only the `[global]`
  section. Add per-port `[ifname]` sections there only for overrides.
- **Creating the bridge and enslaving ports is left to the end-user** — the
  `.network`/`.netdev`/`.link` files in `../configs/` are intentionally *not*
  packaged.
- `avb.target` (shipped by `mrpd`) groups the daemons (`PartOf=`).

## Notes

- `mrpd` is a single ~0.9 MB binary: Rust code and std are linked statically,
  glibc and `libgcc_s` dynamically. Each build prints the binary's `NEEDED`
  shared libraries; adjust `Depends:` in `build-mrpd.sh` if the set changes.
- The `mrpd` package is built with the `rest-api` cargo feature (the REST
  status API) and ships `mrpd`, its man page, the
  systemd units, `/etc/default/avb` (with `--rest-server-port 80`), the `mrp`
  REST client with its man page, and the `atu-snapshot`/`vtu-snapshot` tools.
  It Conflicts/Replaces `mrpd-minimal`.
- `CONSTRAINED=1 ./build-mrpd.sh` builds `mrpd-minimal` instead: no `rest-api`
  feature, no `mrp` client, and an `/etc/default/avb` without a REST port. It
  Provides/Conflicts/Replaces `mrpd`, so only one of the two is installed.
- `/etc/gPTP.cfg` is shipped as a conffile so local edits survive upgrades.
