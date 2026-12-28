#!/bin/sh
# Rebuild the SDP/UMS rescue images for the Emaldo Power Core (i.MX6ULL).
#
# Usage:  ./build.sh <variant> [workdir]
#         variants:
#           2024.01-ums         Default takeover rescue image: vendor DCD +
#                               auto-starts `ums 0 mmc 1` (USB mass storage).
#           2024.01-acm         EXPERIMENTAL (not yet live-tested): 2024.01 with
#                               CDC-ACM USB console + UMS. Auto-starts UMS;
#                               Ctrl+C on /dev/ttyACM* drops to U-Boot prompt
#                               where `ums 0 mmc 1`, `dhcp`/`bootp`/`tftp` etc.
#                               can be run. Only one USB gadget is bound to
#                               the UDC at a time (console disconnects while
#                               UMS is active and re-enumerates on exit).
#           2021.04-vendordcd   DDR DCD comparison build (vendor DCD, no UMS).
#           2021.04-upstreamdcd DDR DCD comparison build (EVK DCD, no UMS).
#
# See README.md and docs/takeover/USB.md. The proven takeover image is
# `u-boot-2024.01-ums.imx` (copied to docs/takeover/images/ when released).

set -eu

VARIANT=${1:?usage: ./build.sh <variant> [workdir]}
WORK=${2:-${TMPDIR:-/tmp}/uboot-$VARIANT}
HERE=$(cd "$(dirname "$0")" && pwd)

case "$VARIANT" in
  2024.01-ums|2024.01-acm)
    TAG=v2024.01
    EXTRA=$HERE/0001-imx6ull-cdc-acm-console.patch
    DEFCONFIG_SRC=$HERE/${VARIANT}_defconfig
    ;;
  2021.04-vendordcd|2021.04-upstreamdcd)
    TAG=v2021.04
    EXTRA=          # 2021.04 does not use the 2024.01 source patch
    if [ "$VARIANT" = "2021.04-upstreamdcd" ]; then
      DEFCONFIG_SRC=$HERE/2021.04-vendordcd_defconfig
    else
      DEFCONFIG_SRC=$HERE/${VARIANT}_defconfig
    fi
    ;;
  *)
    echo "unknown variant: $VARIANT (see usage in build.sh / README.md)" >&2
    exit 2
    ;;
esac

[ -f "$DEFCONFIG_SRC" ] || { echo "missing defconfig: $DEFCONFIG_SRC" >&2; exit 1; }

if [ ! -d "$WORK/.git" ]; then
  git clone --depth 1 --branch "$TAG" \
    https://source.denx.de/u-boot/u-boot.git "$WORK"
fi

cd "$WORK"
git checkout -- . 2>/dev/null || true
# Clean any files the patch adds (and any manually copied DCD config) so a
# re-run over the same workdir starts clean and applies cleanly.
git clean -fdq -- arch/arm/dts/imx6ull-14x14-emaldo.dts \
  board/freescale/mx6ullevk/imximage-vendor-dcd.cfg \
  configs/mx6ull_14x14_evk_acm_defconfig 2>/dev/null || true

if [ -n "$EXTRA" ]; then
  git apply "$EXTRA"   # required for 2024.01 variants; fail loudly if it does not apply
else
  # 2021.04 defconfigs reference this IMX_CONFIG path; supply it from the
  # standalone file in this directory (byte-identical to the file in 0001).
  cp "$HERE/imximage-vendor-dcd.cfg" board/freescale/mx6ullevk/imximage-vendor-dcd.cfg
fi

DEFCONFIG="configs/emaldo_${VARIANT}_defconfig"
cp "$DEFCONFIG_SRC" "$DEFCONFIG"
if [ "$VARIANT" = "2021.04-upstreamdcd" ]; then
  # Upstream v2021.04 board/freescale/mx6ullevk/imximage.cfg is the EVK DCD.
  sed -i 's|imximage-vendor-dcd\.cfg|imximage.cfg|g' "$DEFCONFIG"
fi

# Pin the embedded timestamp so rebuilds are byte-for-byte reproducible (the
# hash is then stable and safe to compare against hashes.txt).
: "${SOURCE_DATE_EPOCH:=1735000000}"
: "${KBUILD_BUILD_TIMESTAMP:=2026-01-01 00:00:00}"
export SOURCE_DATE_EPOCH KBUILD_BUILD_TIMESTAMP

make CROSS_COMPILE=arm-linux-gnueabihf- "emaldo_${VARIANT}_defconfig"
make CROSS_COMPILE=arm-linux-gnueabihf- -j"$(nproc)"

OUT="$HERE/u-boot-$VARIANT.imx"
cp u-boot-dtb.imx "$OUT"
sha256sum "$OUT"
