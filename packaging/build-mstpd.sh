#!/usr/bin/env bash
# Build the mstpd .deb (Multiple Spanning Tree Protocol daemon), cross-compiled
# for the target arch (DEB_ARCH; arm64 or armhf). Source is cloned from upstream HEAD.
set -euo pipefail
. "$(dirname "$0")/common.sh"

src="$(git_checkout mstpd "$MSTPD_GIT" "$MSTPD_REF")"

VER="$(resolve_version "$src" "${MSTPD_BASE_VERSION:-0.2.0}")"
msg "Building mstpd ($DEB_ARCH) version $VER"

# mstpd links libmnl; supply the target-arch library from ports.ubuntu.com.
overlay="$WORK_DIR/mstpd-sysroot"
rm -rf "$overlay"; mkdir -p "$overlay"
fetch_ports_debs "$overlay" libmnl0 libmnl-dev
INCDIR="$overlay/usr/include"
LIBDIR="$overlay/usr/lib/$CROSS_TRIPLE"

# Always regenerate configure: a stale one from an older checkout can fail.
( cd "$src"
  ./autogen.sh
  ./configure --host="$CROSS_TRIPLE" CC="${CROSS_COMPILE}gcc" \
    LIBMNL_CFLAGS="-I$INCDIR" LIBMNL_LIBS="-L$LIBDIR -lmnl"
  make clean >/dev/null 2>&1 || true
  make -j"$(nproc)"
)

stage="$WORK_DIR/mstpd"
rm -rf "$stage"; mkdir -p "$stage"
install -D -m0755 "$src/mstpd"   "$stage/usr/sbin/mstpd"
install -D -m0755 "$src/mstpctl" "$stage/usr/sbin/mstpctl"
[ -f "$src/bridge-stp" ] && \
  install -D -m0755 "$src/bridge-stp" "$stage/usr/sbin/bridge-stp"
install -D -m0644 "$SWIFTMRP_DIR/configs/mstpd.service" \
  "$stage/lib/systemd/system/mstpd.service"

build_deb mstpd "$VER" "$stage" "libc6, libmnl0" \
  "Multiple Spanning Tree Protocol daemon (mstpd) and mstpctl" \
  mstpd.service
