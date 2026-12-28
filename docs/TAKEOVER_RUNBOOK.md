# Takeover runbook: recover or re-home a Power Core 2.0 with no vendor

The vendor is gone. These are the paths that work without them, in the order
they are worth trying. Everything here was verified on the live unit between
2026-11-25 and 2026-11-28; each step names what proves it worked.

## What you always have, independent of the network

| Surface | Port / name | Notes |
|---|---|---|
| SSH | `root@<lan-ip>:59282` | direct on the LAN, or through your own SSH jump host / tunnel |
| BLE | `<btm-id>` (`<mac>`) | plain JSON, AES-256-CBC, service `bcf25cee-…`, write `156df971-…`, notify `1c7d885f-…` |
| SDP (SoC ROM) | `15a2:0080` | `SW2` both poles ON; `imx_usb <image>` loads at `0x877ff000` |
| eMMC over UMS | `/dev/sdX`, 3.6 GiB | via `u-boot-2024.01-ums.imx`; the only way in when the OS will not boot |

## Path 1 - the system is up, just misconfigured

Signs: SSH or BLE answers, but no IP / no bridge.

    ssh root@<ip> -p 59282
    ip -4 addr; systemctl is-active netctl wpa_supplicant lce monitor

If `wlan0` is UP without an address, check the vendor network stack is present:

    ls /etc/hps/networking/          # netctl netctl-supervisor wpa-action common.sh
    ls /etc/network/interfaces.d/    # eth0 wlan0
    grep -c 'ssid=' /etc/wpa_supplicant/wpa_supplicant.conf

A factory reset deletes those directories. Restore them from a rootfs backup
(`device-rootfs.tar`) using `tar xOf` per file, because the files carry the
immutable attribute and a plain extract leaves them unreadable. Your laptop
works fine for this (a NAS or second computer is only useful for keeping an
off-box backup):

    tar xOf /path/to/device-rootfs.tar etc/hps/networking/netctl > netctl
    scp -P 59282 netctl root@<ip>:/root/netctl

Then `chmod 755`, `chown 0:0`, and make sure `/etc/hps` itself is 755 - a 640
directory breaks the launcher silently.

## Path 2 - it boots but nothing answers

Signs: LEDs, speaker, no network, no BLE.

1. `SW2` both OFF is eMMC boot; both ON is serial download. (Mixed positions
   behave like ON.) `SW1` (small slide switch above the USB-C port) selects
   battery power vs powering the board from the USB-C cable — set it to USB
   power to work on the module without the main supply on.
2. Serial download + UMS:

       SW2 both ON, power on, confirm 15a2:0080
       sudo imx_usb u-boot-2024.01-ums.imx
       lsblk                      # /dev/sdX = the unit's eMMC
       sudo mount -o ro /dev/sdX2 /mnt/emaldo-root   # read before writing

3. **Power-cycle between every load.** A failed jump leaves the ROM such that
   all further transfers fail with `do_command err=-7`.

## Path 3 - restore the vendor's state

`/root/db` is the app's leveldb: schedule, reserve, limits. /root/filedb is
small and static. Copy `/root/db` from the backup, then:

    chown -R 0:0 /root/db; chmod -R 700 /root/db
    find /root/db -name LOCK -delete

The identity files (`.device_id`, `.model`, `.regtoken`) matter more than the
db: with them intact the unit stays registered and needs no vendor call.

## Platform requirements: the repair step needs Linux

The failure mode this runbook was written for is platform-neutral - a bad unit
file on the device breaks networking regardless of the operator's OS. Recovery
is not:

| Step | Linux | macOS | Windows |
|---|---|---|---|
| `imx_usb` (SDP load) | in most distros | build from source (Xcode CLT) | build from source, or WSL2 + usbip |
| USB mass storage (`ums`) | native | native | native |
| reading the ext3 root | native | macFUSE ext4fuse, **read-only by default** | not natively; needs WSL/VM |
| `chown` / `chmod` | native | unreliable through fuse (root squash) | only in WSL/VM |
| **`chattr -i`** | native | **unavailable** | **unavailable** |

The vendor's `/etc/hps/networking/*` and friends carry the **immutable**
attribute; without `chattr` those files cannot be replaced at all - they read as
permission-denied even to root. So:

- **Booting the rescue u-boot and mounting the eMMC works from any OS.**
- **Repairing the filesystem contents needs Linux** - a VM or a live USB is
  enough. `chattr -i` first, then write, `chown 0:0`, `chmod 755`, and make
  sure `/etc/hps` itself is 755.

A macOS or Windows user could therefore diagnose the same fault and reach the
storage, but would need a Linux environment to finish the repair.

## Bootloader and hardware limits (checked against GPL source)

- **Takeover never replaces or downgrades the installed U-Boot.** Stock U-Boot
  on this unit is `2021.04-g99885ff3` (HP5000 release `1.0.3`, built from the
  now-published GPL U-Boot source, `.scmversion` `-g99885ff3`, `uboot_version=1.0.3`).
  Our rescue U-Boot is loaded into RAM only via SoC serial download
  (`15a2:0080`, `imx_usb`) for the takeover session.
- **Unmodified upstream U-Boot (e.g. upstream `v2024.01` EVK defconfig) hangs on
  DDR** because its default EVK DCD describes a 512 MiB / 15-row DDR part
  (`MDCTL` `0x84180000`), whereas this SoM has a 256 MiB, 14-row, 16-bit DDR part
  (`0x021B0000 = 0x83180000`). Giving v2024.01 the **vendor DCD** fixes it — that
  is what `u-boot-2024.01-ums.imx` does (live-proven for UMS takeover). We keep
  2024.01 for our rescue image; we do not install it to eMMC.
- **Why the default UMS rescue image has no USB console:** it sets
  `ums 0 mmc 1` as `bootcmd` and `# CONFIG_USB_FUNCTION_ACM is not set`, so it
  exposes the eMMC over USB-C as a block device immediately without a shell.
  An experimental CDC-ACM + UMS variant exists (`./build.sh 2024.01-acm` in
  `sources/u-boot/`, untested on hardware) — see `sources/u-boot/README.md`.
- **The UART1 console (`ttymxc0`) is not on a found header.** `console=ttymxc0,115200`
  is certain (`console=` in vendor U-Boot and verified `/proc/cmdline`); our
  test-pad sweep found no UART1 TX pad (DTS pad names are
  `MX6UL_PAD_UART1_TX_DATA` / `UART1_RX_DATA` if ever tracing SoC balls).
- **The eMMC is on the SoM** (`usdhc2`, `mmcblk1`, **4-bit bus** per
  `pinctrl_usdhc2` using `NAND_DATA00..03` only).
- **Firmware/OTA from the vendor** is out of scope and unsupported. Our GPL
  corresponding-source mirror for kernel/U-Boot/modules is at
  <https://github.com/local-control-for-emaldo/emaldo-power-core-gpl-sources>
  (see its `README.md` for `sdma-imx6q.bin` and AIC firmware notes).

## Verified facts

| Fact | Value |
|---|---|
| Vendor u-boot | `2021.04-g99885ff3`, `Board: MX6ULL 14x14 EVK`, env `console=ttymxc0`, `baudrate=115200` |
| Vendor DDR/DCD table | 60 DCD `DATA` writes total (26 IOMUXC + **34 MMDC**), big-endian; active writes in `board/freescale/mx6ullevk/imximage.cfg` (GPL source) match `sources/u-boot/imximage-vendor-dcd.cfg` 1:1; `MDCTL` `0x021B0000 = 0x83180000` (earlier "36 pairs @ 0x504" note superseded by source comparison) |
| Working UMS image | `2024.01` + vendor DDR DCD + `ci_udc` DM UDC + `usb_f_mass_storage`, `BOOTCOMMAND="ums 0 mmc 1"`; enumerates as `0525:a4a5` (no ACM console); sha256 `e0a9140f460061d81aa1db5d39421e82d0c77a7c39c1df2c0f7673a57f83eb3c` (rebuild verified identical) |
| eMMC layout | `mmcblk1` (USDHC2): p1 ~500 MB vfat (`mmc 1:1` — **`zImage`** + **`imx6ul-14x14-evk.dtb`**), p2 ~3.1 GB ext3 (`/dev/mmcblk1p2` root); `mmcblk1boot0` holds U-Boot (written at `bs=1024 seek=1` offset); env in `mmcblk1` user area at `0xE0000`, size `0x2000` |
| Live kernel build metadata | `5.4.70 (topeet@ubuntu)` Linaro GCC 6.5.0, `#2 SMP PREEMPT Tue Sep 10 16:27:35 CST 2024`, `/proc/version_kernel` `1.0.3`; `/proc/cmdline` = `console=ttymxc0,115200 root=/dev/mmcblk1p2 rootwait rw uboot_version=1.0.3 screen_version=SE0420NQN23` |
| Modules on live rootfs | AIC modules in `/lib/modules/5.4.70/` root: `aic8800_fdrv.ko` 6.5.1, `aic_load_fw.ko` 2.1, `aic_btusb.ko` 2.2.0 (loaded by `/usr/bin/modules_setup` via `aic8800_module_load.service`). `mcu_driver.ko` is **`/root/bin/mcu_driver.ko` v1.0.4** (`srcversion=AB5DBD3973A884A17442E4E`, loaded by `/etc/rc.local`) — note GPL drop's `mcu_driver` source is **1.0.5** (see `DRIVER_OPERATION.md`). |
| Bridge | `lce`, `:4443` UI, `/api/v1`, config `/root/emaldo-local/config.json` |
| Vendor-path pins | `/etc/hosts` block, `dhclient.conf` prepend 127.0.0.1, app `base_url` |
| DoH blocks | prohibit routes for 1.1.1.1, 8.8.8.8 and friends; set at runtime, not by a boot unit |

## Vendor U-Boot boot flow, `boot.scr` hook and `bootp`/`netboot` fallback

> **Scope — read first:** `netboot` is **not** a first-takeover method and is
> **not** a way to take over a sealed unit by plugging in a network cable. For a
> healthy unit — or even a factory-reset unit, which still has `zImage` on FAT p1
> — `zImage` loads from eMMC and U-Boot runs `mmcboot`. Network boot runs **only**
> if local `zImage` loading (or `mmc rescan`) already fails, or after you already
> have shell/console access to invoke it. Use [`takeover/USB.md`](takeover/USB.md)
> for takeover. `netboot` is useful only for (a) units whose local `zImage`/FAT is
> **already** broken, and (b) optional bench kernel tests where you already have
> shell access.

Derived from the published vendor U-Boot source (`include/configs/mx6ullevk.h`,
`.config`, `board/freescale/mx6ullevk/mx6ullevk.c`, `fs/fs.c`), with read-only
checks on the live battery (2026-12-28). **Source-verified; network boot itself
has not yet been live-tested on a Power Core bench unit.**

Stock `bootcmd` (`CONFIG_BOOTCOMMAND`):

```
run findfdt; run findtee; mmc dev ${mmcdev};
if mmc rescan; then
    if run loadbootscript; then run bootscript;
    else
        if run loadimage; then run mmcboot;
        else run netboot;
        fi;
    fi;
else run netboot; fi
```

Key values from vendor `.config` and `mx6ullevk.h`:

- `mmcdev=1` (USDHC2 = eMMC `mmc 1`), `mmcpart=1` (FAT p1), `image=zImage`.
- `loadaddr` = `0x80800000` (`CONFIG_LOADADDR` on i.MX6ULL), `fdt_addr` = `0x83000000`.
- `findfdt` sets `board_name=EVK`, `board_rev=14X14` (`mx6ullevk.c` `board_late_init`),
  so **`fdt_file=imx6ul-14x14-evk.dtb`** (that's why vendor kernel `build.sh` copies
  `hp5000.dtb` to `imx6ul-14x14-evk.dtb`). `findtee` runs but `board_late_init`
  sets `tee=no`, so `mmcboot` uses `bootz ${loadaddr} - ${fdt_addr}` (no TEE bootm).
- `mmcargs` sets `bootargs` = `console=ttymxc0,115200 root=/dev/mmcblk1p2 rootwait rw
  uboot_version=1.0.3 screen_version=SE0420NQN23` — verified live in `/proc/cmdline`.
- **U-Boot env storage:** `CONFIG_ENV_IS_IN_MMC=y`, `CONFIG_SYS_MMC_ENV_DEV=1`
  (`mmc 1` = eMMC **user area**, not `boot0`), **`CONFIG_ENV_OFFSET=0xE0000`**,
  **`CONFIG_ENV_SIZE=0x2000`** (8 KiB).
  - Live read-only check on the reference battery (2026-12-28): the 8192-byte
    block at `/dev/mmcblk1` offset `0xE0000` is **all zeros** (`0` bytes other
    than `00`/`FF`) — U-Boot `saveenv` was **never run**, so the unit boots with
    U-Boot's **compiled-in defaults** every time (any failed/corrupt env CRC
    also falls back to these same compiled defaults).
  - `fw_printenv` binary exists on the rootfs (`/usr/bin/fw_printenv`), **but
    `/etc/fw_env.config` does NOT exist by default** (live check 2026-12-28:
    `fw_printenv` fails with `Configuration file wrong or corrupted`). To use
    `fw_printenv`/`fw_setenv` (libubootenv), create `/etc/fw_env.config` with:
    ```
    /dev/mmcblk1 0xE0000 0x2000
    ```
    and verify with read-only `fw_printenv` before ever running `fw_setenv`.
  - Never `dd` `u-boot.imx` to offset 0 of `/dev/mmcblk1` (that overwrites the MBR
    partition table). Official U-Boot update writes `u-boot.imx` into
    `mmcblk1boot0` at 1 KiB offset (`dd if=u-boot.imx of=/dev/mmcblk1boot0 bs=1024
    seek=1 conv=fsync` with `force_ro` set 0 then restored to 1) — our USB/UMS
    takeover flow never needs to do this.

### `boot.scr` hook on FAT p1

`loadbootscript` is `fatload mmc ${mmcdev}:${mmcpart} ${loadaddr}` — no filename
argument, so U-Boot's `do_load` (`fs/fs.c`) falls back to **`env_get("bootfile")`**.
`bootfile` is **unset** on stock units (confirmed live: env block all zeros and
`CONFIG_BOOTFILE` not defined in compiled defaults), so `loadbootscript` prints
`** No boot file defined **` and falls through to `zImage`. If you set
`bootfile=boot.scr` (via `fw_setenv` after configuring `fw_env.config` and
verifying read-only `fw_printenv`), U-Boot loads `boot.scr` from FAT p1 into RAM
and runs **`source`** on it before normal `zImage` boot (and if that script
calls `bootz` itself it never returns to the normal `loadimage` path).

### Stock `netboot` (DHCP/`bootp` + TFTP + NFS root fallback)

If `zImage` is missing/unloadable on FAT p1 (or `mmc rescan` fails), stock U-Boot
runs `netboot`:

- `usb_net_cmd` is **empty** on i.MX6ULL (set only for i.MX6ULZ in `mx6ullevk.c`),
  so it uses **wired Ethernet `eth0` (`fec1`, RMII, Micrel PHY `CONFIG_PHY_MICREL=y` / `KSZ8XXX`)** —
  requires a LAN cable attached. Wi-Fi (`wlan0`) and USB-C are not used by U-Boot `netboot`.
- `ip_dyn=yes` (default) → `get_cmd=dhcp` → runs **`dhcp ${image}`** (U-Boot `dhcp`
  uses BOOTP/DHCP to get an IP and TFTP-downloads `zImage` — `CONFIG_CMD_DHCP=y`,
  `CONFIG_CMD_BOOTP=y`, `CONFIG_CMD_TFTPBOOT=y` all `y` in vendor `.config`), then
  downloads `${fdt_file}` (`imx6ul-14x14-evk.dtb`) to `0x83000000`, then `bootz`.
- `netargs` sets `bootargs` to
  `console=ttymxc0,115200 root=/dev/nfs ip=dhcp nfsroot=${serverip}:${nfsroot},v3,tcp`
  — a **diskless NFS-root** boot environment (kernel `CONFIG_ROOT_NFS=y`,
  `CONFIG_NFS_V3=y` verified in `hp5000_config`).
- **`nfsroot` variable is unset by default on stock units.** `mx6ullevk.h` has no
  `"nfsroot=..."` entry in `EXTRA_ENV_SETTINGS` and the live unit's env block is
  all zeros (compiled defaults in effect). Left unset, `${nfsroot}` expands to
  empty (`nfsroot=<serverip>:,v3,tcp`, which cannot mount). A working NFS test
  must explicitly set `nfsroot` (e.g. `setenv nfsroot <server>:/export` before
  `run netboot`) or override `bootargs` / set `bootfile` script. Also DHCP sets
  `serverip` from next-server/siaddr — verify it matches your TFTP/NFS server,
  and export NFS **v3 over TCP** (NFSv4-only exports won't mount with `,v3,tcp`).

**What it is actually good for (and not):**

1. **Units whose local `zImage` / FAT p1 is *already* broken:** these already fall
   into `netboot` on their own every power-on and already send DHCP/BOOTP on
   wired `eth0`. On wired LAN with DHCP + TFTP (`zImage`, `imx6ul-14x14-evk.dtb`)
   + NFSv3/TCP and `nfsroot` set, they can boot a rescue kernel/rootfs **without
   opening the case** (still needs a wired Ethernet cable and previously set
   `nfsroot`/bootargs — without `nfsroot` set, stock `netargs` still needs
   `nfsroot` supplied via DHCP root-path or pre-set env, so pure out-of-the-box
   rescue depends on what env variables DHCP populates — verify on bench; `dhcp`
   in U-Boot also sets `rootpath` from DHCP option 17, **not** `nfsroot`).
2. **Bench kernel testing once you already have shell access** (e.g. root SSH or
   a verified U-Boot console from `2024.01-acm`): load a newly built GPL `zImage`
   and DTB over TFTP and run `bootz` with a chosen `bootargs` (NFS root or
   initramfs) **without renaming or deleting `zImage` on FAT p1** — local eMMC
   `zImage` stays intact, so a failed network boot can simply be power-cycled to
   return to normal boot.
3. **Never use renaming/deleting `zImage` as a remote or unattended trigger.**
   Removing local `zImage` on a field or Wi-Fi-only unit removes its fallback
   and strands it (drops to unreachable U-Boot prompt or loops failed `netboot`)
   until someone physically opens it. Any deliberate `netboot`-branch trigger
   test belongs only on a physically attended bench unit with an immediate
   restore plan (`ISSUES.md` §10).

## Rules learned the hard way

1. **Never install a boot-order-critical unit on a device whose only access path
   is the network it configures.** The guard belongs in `ExecStartPre=` on
   `lce.service`, after `network-online.target`, never touching `ppp0`.
2. **Power-cycle twice before trusting any change.** A single success is not a
   result.
3. **Verify the tool before trusting a silent measurement** - the serial adapter
   was only believable after a TX/RX loopback returned its own marker.
4. **One image per ROM session**, and one reader per serial port.

## Expected state after a cold boot

A healthy unit reaches this within about 30 s of power-on, with no LTE modem
present and no cellular route to fall back on:

| Check | Expected |
|---|---|
| SSH on port 59282 | reachable |
| `wlan0` | has a LAN address |
| `lce`, `monitor`, `monitor-dog`, `netctl`, `wpa_supplicant` | active |
| LTE interfaces / `pppd` | none / not running |
| `api.emaldo.com` | resolves to the unit itself |
| prohibit routes | present |

## Keeping the cellular path off

With no SIM, the SIMCOM modem still enumerates on USB (`ttyUSB1/2`) but has no
subscriber identity, so it cannot authenticate to any network. That is the
cheapest form of vendor-proofing: it needs no configuration and an OTA cannot
undo it.
