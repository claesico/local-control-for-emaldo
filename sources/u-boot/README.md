# Rescue bootloaders for the Emaldo Power Core (SDP / UMS)

The board is an i.MX6ULL that boots from eMMC (`mmc 1`, USDHC2). When eMMC
cannot boot — or `/etc` was wiped by a factory reset and networking is down —
the unit can still be started over USB-C from a Linux host using the SoC's
ROM **Serial Download Protocol (SDP, `15a2:0080`)**, which needs no SSH and no
working rootfs.

**These images are loaded into RAM only via `imx_usb`.** They do **not** write
U-Boot to `mmcblk1boot0`, do **not** replace or downgrade the installed vendor
U-Boot (`2021.04-g99885ff3`, HP5000 release `1.0.3`), and only touch eMMC via
USB mass storage if you mount/write the disk from your computer.

## Default takeover image (do not downgrade or replace)

**`2024.01-ums`** builds `u-boot-2024.01-ums.imx` — the live-proven takeover
image used by [`../../docs/takeover/USB.md`](../../docs/takeover/USB.md):

- U-Boot **v2024.01** (newer than stock `2021.04` — kept deliberately), vendor
  DDR DCD table, `ci_udc` DM UDC, USB mass-storage gadget (`0525:a4a5`).
- `CONFIG_BOOTCOMMAND="ums 0 mmc 1"`: **auto-starts USB mass storage** on boot
  and exposes the whole eMMC to your computer as a USB disk. That USB storage
  access is the core of the takeover and is never disabled.
- **`# CONFIG_USB_FUNCTION_ACM is not set` and `CONFIG_CONSOLE_USB` unset** in
  `2024.01-ums_defconfig`: it is a **pure UMS** image, so **it has no serial
  console on `/dev/ttyACM*`**. (Older text here and in `RECOVERY_SERIAL.md`
  wrongly claimed the UMS image gives a `/dev/ttyACM0` console — that was the
  CDC-ACM defconfig confusion, see below.)
- Reproducible: `build.sh` pins `SOURCE_DATE_EPOCH` and `KBUILD_BUILD_TIMESTAMP`.
  Verified on 2026-12-28 with Ubuntu cross GCC 15.3.0: `./build.sh 2024.01-ums`
  builds byte-identical to `hashes.txt` and `docs/takeover/images/SHA256SUMS`
  (`e0a9140f460061d81aa1db5d39421e82d0c77a7c39c1df2c0f7673a57f83eb3c`).

## Variants and `build.sh`

`./build.sh <variant> [workdir]` supports exactly these four variants (all
build-tested on 2026-12-28 on Ubuntu x86-64 with `arm-linux-gnueabihf-gcc`
15.3.0 and host OpenSSL — no `gcc-multilib` / `-m32` was needed for these):

| Variant | Base | Behaviour | Build status / status |
|---|---|---|---|
| `2024.01-ums` | v2024.01 | Auto `ums 0 mmc 1` (USB disk), **no console** | **Default, live-proven.** Pinned rebuild sha256 `e0a9140f…` matches checked-in image. |
| `2024.01-acm` | v2024.01 | **Experimental CDC-ACM console + UMS** (see below) | **Build-tested only** (`a4a734ee…` pinned build). **Not yet run on a battery.** |
| `2021.04-vendordcd` | v2021.04 | Vendor DCD comparison build; `# CONFIG_CMD_USB_MASS_STORAGE is not set`, stock `bootcmd` (UART console) | **Build-tested** (`1ed8ff91…` with pinned timestamps on GCC 15.3.0). **No UMS.** |
| `2021.04-upstreamdcd` | v2021.04 | Same but upstream EVK `imximage.cfg` DCD (for DCD diffing) | **Build-tested** (`1099bf1f…` with pinned timestamps on GCC 15.3.0). **No UMS.** |

```sh
./build.sh 2024.01-ums          # builds u-boot-2024.01-ums.imx here
```

(Hashes for `2021.04` pinned builds above depend on toolchain; `hashes.txt` is
kept as the historical record — its old `u-boot-2021.04-evk-*.imx` entries were
named/built differently and are not overwritten by `build.sh`.)

### Removed broken orphan `2021.04-ums_defconfig`

The repo previously had a `2021.04-ums_defconfig` reachable via `build.sh
2021.04-ums`. It **could never build**: it set `CONFIG_USB_GADGET=y` without
`CONFIG_USB=y`, so Kconfig silently dropped `USB_GADGET` and
`USB_GADGET_DOWNLOAD` (`# CONFIG_USB is not set`) while keeping
`CONFIG_CMD_USB_MASS_STORAGE=y`, failing at link with undefined `g_dnl_*` /
`usb_gadget_handle_interrupts` symbols. It also had no `ums` auto-boot command
and no hash in `hashes.txt`. It was removed rather than leaving a broken target
in `build.sh` — use `2024.01-ums` for unattended UMS takeover.

### DCD config fix (`imximage-vendor-dcd.cfg` now standalone)

Previously `2021.04-vendordcd` and `2021.04-upstreamdcd` failed in `build.sh`
because their defconfigs reference `board/freescale/mx6ullevk/imximage-vendor-dcd.cfg`
and that file only existed inside `0001-imx6ull-cdc-acm-console.patch` (applied
only for `2024.01`).

`imximage-vendor-dcd.cfg` is now a standalone file in this directory
(byte-identical to the file added by `0001`). `build.sh` copies it into place
for `2021.04-vendordcd` and derives `2021.04-upstreamdcd` from
`2021.04-vendordcd_defconfig` with `IMX_CONFIG` pointed at upstream's
`board/freescale/mx6ullevk/imximage.cfg` (the only difference between the
recorded `2021.04-vendordcd.config` and `2021.04-upstreamdcd.config`).

## Why the vendor DCD matters (now verified from GPL source)

The board's DDR is a single **256 MiB** part: 8 banks, 14 row bits, 16-bit bus
(`MDCTL` `0x021B0000 = 0x83180000`). Upstream v2024.01's default EVK DCD
describes a 512 MiB / 15-row DDR part (`0x84180000`), so a plain upstream EVK
build hangs before any console over `imx_usb`.

We cross-checked `imximage-vendor-dcd.cfg` against Emaldo's published GPL U-Boot
source (`u-boot-2021.04-hp5000-1.0.3` in
<https://github.com/local-control-for-emaldo/emaldo-power-core-gpl-sources>,
`board/freescale/mx6ullevk/imximage.cfg`):

- `imximage-vendor-dcd.cfg` has **60 `DATA` pairs** (26 IOMUXC + **34 MMDC**),
  starting with IOMUXC writes and `0x021B001C=0x00008000` as first MMDC pair.
- All **60 address/value pairs in exact sequence** match the active (non-OPTEE)
  `DATA` writes in vendor GPL `imximage.cfg` (`MDCTL` `0x021B0000 = 0x83180000`
  included). The only extra line in vendor `imximage.cfg` is
  `DATA 4 0x20e4024 0x00000001` inside `#ifdef CONFIG_IMX_OPTEE` — not built in
  this non-OPTEE configuration.
- License note: `imximage.cfg` in U-Boot is `GPL-2.0+` (compatible with GPL-3.0
  with attribution); `imximage-vendor-dcd.cfg` originates from our DCD work and
  is identical in values to that GPL source.

`ddr-region.bin` is a legacy 512-byte raw hex window dump kept only for
reference — **builds do not read it** (`build.sh` uses `imximage-vendor-dcd.cfg`).
Alignment check on 2026-12-28: its byte 0 is a preceding 4-byte word `0x00000030`
(leftover value from the last IOMUXC write before MMDC), the **34 MMDC pairs**
start at **byte offset 4** of the file (272 bytes), followed by 236 trailing
non-pair bytes — it is not a clean `{addr32,value32}` array from byte 0 (older
README notes claiming clean pairs from file offset `0x500` were inaccurate).

## Optional `2024.01-acm` variant — USB console AND storage via USB-C (untested on hardware)

Goal: keep **USB mass-storage access to eMMC** (default!) on U-Boot **2024.01**
while also making it possible to get an interactive U-Boot prompt to run
network commands (`dhcp`/`bootp`/`tftp`/`netboot`) or re-enter `ums` **without
flashing `boot0`**.

`2024.01-acm_defconfig` is `2024.01-ums_defconfig` plus:

- `CONFIG_USB_FUNCTION_ACM=y`
- `CONFIG_CONSOLE_USB=y` (from `0001-imx6ull-cdc-acm-console.patch`)

It keeps `CONFIG_BOOTCOMMAND="ums 0 mmc 1"` so that **by default it still
exposes the eMMC as a USB disk**, identical in startup behaviour to `2024.01-ums`.

**How the console and UMS share one USB-C port (important to understand
before testing):**

`0001` patches `ci_udc`, `f_acm` and `g_dnl` so the USB CDC-ACM console registers
via `drv_usbacm_init()` and only one gadget function binds to the ChipIdea UDC
at a time (`g_dnl.c` unbinds any already-registered gadget function first when
another registers, and `f_acm` guards stdio against NULL/unbound pointers):

1. On boot, `stdio_add_devices()` registers the ACM console, then U-Boot waits
   `bootdelay` = **2 seconds** (`CONFIG_BOOTDELAY=2` is inherited from
   `2024.01-ums.config`), then `bootcmd` runs `ums 0 mmc 1`, which **takes over
   the UDC as mass storage** — host sees `0525:a4a5` USB disk and **any
   `/dev/ttyACM*` node for the console disconnects while UMS runs**.
2. **Cleanest way to get a prompt:** have a terminal already open on the USB
   serial device at **115200 8N1** (`picocom -b 115200 /dev/ttyACM0` — exact
   node name may vary if a host `ttyACM` number shifted; watch `dmesg -w` while
   plugging in) and **press a key during the 2-second autoboot window** before
   `ums` starts (`autoboot` polls console `tstc()` — this is what `0001`'s
   `acm_stdio_tstc` change is for). That stops autoboot at the `=>` prompt
   **before UMS ever binds the UDC**, with no gadget switch needed to get a shell.
   From `=>` you can run:
   - `ums 0 mmc 1` — get USB disk access on demand (`Ctrl+C` over console to exit);
   - `dhcp` / `bootp` / `tftp` (e.g. `dhcp ${loadaddr} zImage` or `run netboot` —
     `2024.01-ums.config` has `CONFIG_CMD_BOOTP=y`, `CONFIG_CMD_DHCP=y`,
     `CONFIG_CMD_TFTPBOOT=y`, `CONFIG_FEC_MXC=y`) on **wired Ethernet `eth0`**
     (requires LAN cable; `netboot` uses `${image}`, `${fdt_file}`, NFS root
     args from env — check/set env values with `printenv`/`setenv` first:
     `netargs` needs `nfsroot` set explicitly (`setenv nfsroot <server>:/export`)
     because `nfsroot` is unset by default, and `netboot` uses wired `eth0` only
     (no Wi-Fi). This image's env offset is `0xC0000`, not stock `0xE0000`).
     This is for bench kernel testing only, never a replacement for local
     `zImage` on field units.
   Alternative: if it reaches UMS and binds `/dev/sdX`, sending **Ctrl+C**
   on the ACM console is meant to interrupt `ums` — but because the ACM
   interface is unbound during UMS on the single UDC, catching the prompt
   during the 2 s autoboot delay is the more plausible route to test first.
3. **Why we did not make this the default:** it has **not been run on live
   hardware yet**. Known things to verify on a bench battery with UART1/USB
   recovery backup available: whether USB serial enumerates in time and stays
   readable for the 2 s window on your Linux host (`cdc_acm` probe latency vs
   2 s `bootdelay`), whether `autoboot` sees keypresses over `f_acm` stdio,
   and whether running `ums` from `=>` and exiting with Ctrl+C cleanly returns
   to `usbacm`. The proven `2024.01-ums` flow in `docs/takeover/USB.md` stays
   unchanged.

## Build notes

Cross toolchain: `gcc-arm-linux-gnueabihf` (`arm-linux-gnueabihf-`). Host tools
build against host OpenSSL; `0001-imx6ull-cdc-acm-console.patch` carries the
OpenSSL 4 `ENGINE` stub fix (`OPENSSL_ENGINE_STUBS` in `lib/rsa/rsa-sign.c`).
`build.sh` pins `SOURCE_DATE_EPOCH` / `KBUILD_BUILD_TIMESTAMP`.

The build clones upstream U-Boot from `https://source.denx.de/u-boot/u-boot.git`
(tag `v2024.01` or `v2021.04`) into `[workdir]` (default `${TMPDIR:-/tmp}/uboot-<variant>`
— pass a workdir on a real disk if `/tmp` is a small tmpfs!). Output is written
to `sources/u-boot/u-boot-<variant>.imx`. `2024.01-ums` additionally ships
checked-in for end users at
[`../../docs/takeover/images/u-boot-2024.01-ums.imx`](../../docs/takeover/images/u-boot-2024.01-ums.imx).
