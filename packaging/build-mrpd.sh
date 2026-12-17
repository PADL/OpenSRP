#!/usr/bin/env bash
# Build the mrpd .deb (Rust, cross-compiled for DEB_ARCH with cargo), or with
# CONSTRAINED=1 the mrpd-minimal .deb without the REST API.
# Rust code and std are linked statically; only glibc is dynamic.
set -euo pipefail
. "$(dirname "$0")/common.sh"

cd "$SWIFTMRP_DIR"
command -v cargo >/dev/null || die "cargo not found"
msg "cargo: $(command -v cargo) — $(cargo --version)"

# Build configuration: "release" (default) or "debug". Both use the size-first
# release profile; "debug" adds debug info and skips stripping, for perf on the
# target. NOSTRIP=1 keeps the symbol table of a release build only.
BUILD_CONFIG="${BUILD_CONFIG:-release}"
case "$BUILD_CONFIG" in
  release) ;;
  debug) export CARGO_PROFILE_RELEASE_DEBUG=true CARGO_PROFILE_RELEASE_STRIP=false ;;
  *) die "BUILD_CONFIG must be 'release' or 'debug', not '$BUILD_CONFIG'" ;;
esac
[ -n "${NOSTRIP:-}" ] && export CARGO_PROFILE_RELEASE_STRIP=false

# Base version: the workspace version in Cargo.toml, unless overridden.
cargo_version="$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)"
[ -n "$cargo_version" ] || die "no [workspace.package] version in Cargo.toml"
VER="$(resolve_version "$SWIFTMRP_DIR" "${MRPD_BASE_VERSION:-$cargo_version}")"
# Tag non-release builds so their .deb does not clobber the release artifact.
[ "$BUILD_CONFIG" = release ] || VER="${VER}+${BUILD_CONFIG}"

# Default: mrpd with the rest-api feature and the mrp client. CONSTRAINED=1: the
# separate mrpd-minimal without them; each Conflicts/Replaces the other, so dpkg
# swaps them "in favour of" one another and the stack keeps running.
PKG=mrpd
features=(--features rest-api)
export DEB_CONFLICTS=mrpd-minimal DEB_REPLACES=mrpd-minimal
if [ -n "${CONSTRAINED:-}" ]; then
  PKG=mrpd-minimal
  features=()
  export DEB_PROVIDES=mrpd DEB_CONFLICTS=mrpd DEB_REPLACES=mrpd
fi
msg "Building $PKG (Rust / $DEB_ARCH / $RUST_TARGET / $BUILD_CONFIG${features:+ / rest-api}) version $VER"

# Cross linkers for each target are set in .cargo/config.toml.
cargo build --release --locked -p mrpd --target "$RUST_TARGET" "${features[@]}"
BIN="${CARGO_TARGET_DIR:-$SWIFTMRP_DIR/target}/$RUST_TARGET/release"

stage="$WORK_DIR/mrpd"
rm -rf "$stage"; mkdir -p "$stage"
install -D -m0755 "$BIN/mrpd" "$stage/usr/sbin/mrpd"
# atu-snapshot/vtu-snapshot: Python tools to snapshot/decode the mv88e6xxx
# switch ATU/VTU via devlink (only python3 + devlink/iproute2, in Depends).
install -D -m0755 "$SWIFTMRP_DIR/tools/atu-snapshot.py" "$stage/usr/bin/atu-snapshot"
install -D -m0755 "$SWIFTMRP_DIR/tools/vtu-snapshot.py" "$stage/usr/bin/vtu-snapshot"
# mrp: Python CLI that interrogates the mrpd REST API. The minimal build serves
# no REST API, so it ships neither mrp nor its man page.
if [ -z "${CONSTRAINED:-}" ]; then
  install -D -m0755 "$SWIFTMRP_DIR/tools/mrp" "$stage/usr/bin/mrp"
  gzip -9 -n -c "$SWIFTMRP_DIR/packaging/mrp.8" > "$WORK_DIR/mrp.8.gz"
  install -D -m0644 "$WORK_DIR/mrp.8.gz" "$stage/usr/share/man/man8/mrp.8.gz"
fi

# Manual page — install gzipped so `man mrpd` finds it in section 8.
gzip -9 -n -c "$SWIFTMRP_DIR/packaging/mrpd.8" \
  > "$WORK_DIR/mrpd.8.gz"
install -D -m0644 "$WORK_DIR/mrpd.8.gz" \
  "$stage/usr/share/man/man8/mrpd.8.gz"
install -D -m0644 "$SWIFTMRP_DIR/configs/mrpd.service" \
  "$stage/lib/systemd/system/mrpd.service"
# avb.target groups the stack; referenced (PartOf=) by mrpd and ptp4l.
install -D -m0644 "$SWIFTMRP_DIR/configs/avb.target" \
  "$stage/lib/systemd/system/avb.target"
# Selects the ATU hash before networkd builds the bridge (the mv88e6xxx devlink
# ATU_hash set is refused once the user ports are up and bridged). Self-gates on
# an 88E6341 being present, so it is harmless on other boards.
install -D -m0644 "$SWIFTMRP_DIR/configs/mv88e6341-atu-hash.service" \
  "$stage/lib/systemd/system/mv88e6341-atu-hash.service"
# Shared bridge/interface configuration sourced by mrpd.service and ptp4l.service.
install -D -m0644 "$SWIFTMRP_DIR/configs/avb.default" "$stage/etc/default/avb"
# The minimal mrpd only warns about --rest-server-port; ship it without one.
if [ -n "${CONSTRAINED:-}" ]; then
  sed -i \
    -e 's|^MRPD_OPTS=.*|# REST API not compiled into the minimal build; leave empty.\nMRPD_OPTS=""|' \
    "$stage/etc/default/avb"
fi

# /etc/default/avb is configuration — preserve local edits across upgrades.
install -d "$stage/DEBIAN"
echo /etc/default/avb > "$stage/DEBIAN/conffiles"

msg "mrpd shared-library dependencies (NEEDED) — verify these exist on target:"
"${CROSS_COMPILE}objdump" -p "$BIN/mrpd" | awk '/NEEDED/{print "    "$2}'

# mrpd needs glibc >= 2.34 and libgcc_s (std's unwinder); iproute2 provides
# bridge (ExecStartPre) and devlink, python3 runs the snapshot tools.
# python3-requests is for the mrp CLI, which only the full package ships.
deps="libc6 (>= 2.34), libgcc-s1, iproute2, python3"
[ -n "${CONSTRAINED:-}" ] || deps="$deps, python3-requests"
# On configure, run the new mrpd and bring back the stack a replaced package's
# prerm stopped (avb.target, and ptp4l through its PartOf=); each only if enabled.
# The ATU hash unit runs at boot only: changing the hash on a live switch would
# misplace the ATU entries already learned.
export DEB_START_UNITS="ptp4l.service avb.target" DEB_RESTART_UNITS=mrpd.service
summary="OpenSRP MRP/MVRP/MSRP daemon (mrpd) with REST API and mrp client"
[ -z "${CONSTRAINED:-}" ] || summary="OpenSRP MRP/MVRP/MSRP daemon (mrpd), minimal: no REST API"
build_deb "$PKG" "$VER" "$stage" "$deps" "$summary" \
  mrpd.service avb.target mv88e6341-atu-hash.service
