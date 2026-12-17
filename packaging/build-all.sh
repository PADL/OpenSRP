#!/usr/bin/env bash
# Build the switch-stack .deb packages, for arm64 and armhf unless told otherwise.
#
#   ./build-all.sh                 # mrpd, mstpd, linuxptp, iproute2 (fast)
#   ./build-all.sh kernel          # also build the kernel .deb (slow)
#   ./build-all.sh mrpd linuxptp   # build only the named components
#
#   DEB_ARCH=armhf ./build-all.sh          # one architecture only
#   DEB_ARCHS="arm64 armhf" ./build-all.sh # the default, spelt out
#
# Components: mrpd mstpd linuxptp iproute2 kernel  (or "all" for everything)
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"

# DEB_ARCHS lists the architectures; a lone DEB_ARCH still selects just one.
read -r -a archs <<<"${DEB_ARCHS:-${DEB_ARCH:-arm64 armhf}}"
[ "${#archs[@]}" -gt 0 ] || { echo "ERROR: no architecture in DEB_ARCHS" >&2; exit 1; }

# The toolchain overrides describe one architecture, so they cannot be passed
# through to several; common.sh derives them afresh for each one below.
per_arch=(CROSS_TRIPLE CROSS_COMPILE KERNEL_ARCH RUST_TARGET)
clear=()
if [ "${#archs[@]}" -gt 1 ]; then
  for v in "${per_arch[@]}"; do
    [ -z "${!v:-}" ] || {
      echo "ERROR: $v is set but ${#archs[@]} architectures were requested; set DEB_ARCH to pick one" >&2
      exit 1
    }
    clear+=(-u "$v")
  done
fi

# common.sh validates DEB_ARCH and provides the helpers and OUT_DIR.
export DEB_ARCH="${archs[0]}"
. "$here/common.sh"

components=("$@")
if [ "${#components[@]}" -eq 0 ]; then
  components=(mrpd mstpd linuxptp iproute2)
elif [ "${components[0]}" = all ]; then
  components=(mrpd mstpd linuxptp iproute2 kernel)
elif [ "${components[0]}" = kernel ] && [ "${#components[@]}" -eq 1 ]; then
  # "kernel" alone means the default set plus the kernel
  components=(mrpd mstpd linuxptp iproute2 kernel)
fi

for c in "${components[@]}"; do
  [ -x "$here/build-$c.sh" ] || die "unknown component '$c' (no $here/build-$c.sh)"
done

# Architectures go in the outer loop: the C components build in one shared
# checkout each, and clean it before every build.
for arch in "${archs[@]}"; do
  for c in "${components[@]}"; do
    msg "=== $c ($arch) ==="
    env "${clear[@]}" DEB_ARCH="$arch" "$here/build-$c.sh"
  done
done

msg "All requested packages built. Output in $OUT_DIR:"
ls -1 "$OUT_DIR"/*.deb 2>/dev/null || true
