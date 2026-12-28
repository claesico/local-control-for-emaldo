# Physical recovery checklist — Power Core 2.0 (i.MX6 ULL 14x14 EVK)

Service documentation for the hardware. Read the safety section first.

## Safety, in this order

1. **Power down the inverter side before opening anything.** The unit carries
   battery voltage. Follow the vendor's own shutdown sequence if it is
   documented on the cabinet; if not, isolate the DC feed at its breaker and
   wait for the panel and LEDs to go dark.
2. eMMC work is safe once the board is unpowered. Nothing here touches the
   battery cells.
3. Do not hot-plug the eMMC or jumper anything while power is applied.

## What is on the board

Console: `ttymxc0` at **115200 8N1**; panel SE0420NQN23; kernel 5.4.70.

| Part | Detail |
|---|---|
| SoC | Freescale i.MX6 ULL, "i.MX6 ULL 14x14 EVK" |
| RAM | 236 MiB + 256 MiB swap |
| eMMC | 4 GB "4FTE4R" (`mmcblk1`), 7,634,944 × 512 B |
| boot areas | `mmcblk1boot0` / `boot1`, 4 MiB each — u-boot 1.0.3 lives here |
| partitions | p1 500 MiB FAT (kernel/DTB), p2 3.1 GiB ext3 root |

The module board is labelled **PC1_MB-V1.1** ("WWGD-20250215-00002"). On
its edges: **SW1 = power-source slide switch** (small black switch just above
the USB-C port, next to `POWER ON`: battery power vs power the board from the
USB-C cable), **SW2 = BOOT0/BOOT1 two-position DIP** (the boot-strap for the
i.MX6 USB serial-download recovery below; both ON = SDP, both OFF = eMMC
boot), SW3 = USER KEY, SW4 = SMS KEY, a
red-glued **RECOVERY** pushbutton, **POWER ON**, and a TP1–TP12 test-pad
row plus `GND`/`VC` pads. The front side carries the i.MX6 SoM
("WMU6UL20230614-V2"), DDR, NAND, Wi-Fi and LTE modules; the back side
has a **de-marked 100-pin LQFP (U40)** next to a PCB antenna, and a
5-pin unpopulated header at the bottom-left corner labelled
**VCC_LORA** (LoRa-radio power — the kernel DT names the housekeeping
MCU's UART `fsl,lora-uart`).

## Sidecar MCU (housekeeping) — SWD dump plan

The complete sidecar firmware exists only in the MCU's flash (the OTA
artifact is a delta prefix, see `DRIVER_OPERATION.md` "The MCU link
(sidecar)"), and no protocol offers a readout. U40 — the sanded-off
100-pin LQFP by the antenna — is the sidecar candidate (Bmtp/Din/LoRa
housekeeping MCU, STM32F1-class). To dump it:

1. Power the unit down as in the safety section; the module board
   unplugs on ribbon cables once the housing is open.
2. Attach a 3.3 V SWD debugger (ST-LINK etc.): SWDIO = PA13, SWCLK =
   PA14, GND, VTref, optionally NRST. No SWD header is silkscreened —
   the VCC_LORA 5-pin header is the LoRa radio's, not the MCU's — so
   plan on probing the pins or finding test pads near U40.
3. STM32CubeProgrammer → SWD connect → read the RDP option byte first.
   RDP0 = full flash dump possible (the goal). RDP1 = reads return
   zeros (do NOT downgrade to unprotect; it mass-erases). RDP2 = debug
   port dead, close the box.
4. A successful dump gives the full sidecar image (the missing ~25 KB:
   Bmtp server, `con_pwr`/`iot_pwr` logic) and, with SWD attached, a
   safe restore path for any future firmware experiment — the
   "no remote recovery" blocker in `DECISIONS.md` D5-era reasoning
   does not apply at the bench.

## Try in this order — cheapest and least destructive first

### 0. Serial console — three wires, no storage work (BEST FIRST TRY)

*Status on this unit: the header could not be found.* A
multimeter sweep of the TP1–TP12 row and the `GND`/`VC` pads found no
obvious UART1 TX, and the board has no silkscreened `UART`/`DEBUG`
header. Do not burn an evening on the hunt — go straight to §1, which
is the route that actually worked here.

The kernel command line is `console=ttymxc0,115200` and
`serial-getty@.service` is **enabled**, so a working login prompt appears on
the debug UART as long as the board boots. This is a full root shell with no
eMMC operation at all.

- Look for a 3- or 4-pin header near the SoC, usually labelled `UART1` /
  `DEBUG` / `CONSOLE`. In `hp5000.dts` (`pinctrl_uart1`) UART1 is muxed on the
  SoC's **`MX6UL_PAD_UART1_TX_DATA` (`UART1_DCE_TX`) and `MX6UL_PAD_UART1_RX_DATA`
  (`UART1_DCE_RX`)** pads — those exact pad names (rather than generic test
  points) are the right target when tracing continuity from the SoM if probing
  again. Live `/proc/cmdline` confirmed `console=ttymxc0,115200` on this unit.
- Connect a 3.3 V USB-TTL adapter: **GND–GND, RX–TX, TX–RX. Do not connect
  the 3.3 V line** unless you have confirmed the header's pinout; power comes
  from the unit itself.
- Open it at **115200 8N1** (e.g. `picocom -b 115200 /dev/ttyUSB0`), power the
  unit, and watch u-boot and the kernel boot.

Once you have a login prompt:

    systemctl disable --now emaldo-netguard 2>/dev/null
    rm -f /etc/systemd/system/emaldo-netguard.service \
          /etc/systemd/system/multi-user.target.wants/emaldo-netguard.service
    systemctl daemon-reload
    systemctl restart netctl wpa_supplicant
    ip -4 addr show

If the vendor app is stopped after the reset, start the hardware controller
again (its units are `monitor.service` and `monitor-dog.service`):

    systemctl start monitor-dog monitor

Then confirm from the console that `get_wifi_ip` behaviour matches
`ip -4 addr`.

### 1. USB recovery mode (no disassembly beyond a cable)

The 14x14 EVK exposes serial-download (SDP) recovery through its micro-USB OTG
port when the board is booted with the **BOOT_MODE / boot-select jumper set to
USB serial download**. Look for a small header or DIP near the USB OTG port;
the EVK reference design labels it `BOOT_MODE`.

With the board in SDP mode and connected to a Linux host over a
**USB-C to USB-C** cable (a USB-A to USB-C cable may not deliver enough
current at power-up — the board's green light stays off; see the cable note
in `docs/takeover/USB.md`):

    lsusb | grep -i freescale      # expect 15a2:0080 (i.MX6 ULL)
    # the vendor u-boot and kernel are in the backup:
    #   device-boot-p1.img (FAT with kernel + DTB)

If the board enumerates, it can be booted from `imx_usb_loader` into the
vendored u-boot and the image re-flashed without opening the storage.

This is the **proven recovery route on this unit**: with no console
header found (§0), the working approach was SW2 both on (SDP), with SW1 set to
USB power, then `imx_usb` loading a custom U-Boot **into RAM only** (nothing
is flashed to `mmcblk1boot0`, and installed U-Boot version stays the stock
`2021.04-g99885ff3` release `1.0.3`).

Two distinct rescue images in `sources/u-boot/` (do not confuse them):

- **`u-boot-2024.01-ums.imx` (default, live-proven, sha256 `e0a9140f…`):**
  auto-runs **`ums 0 mmc 1`** and exposes the eMMC over USB-C as a USB mass
  storage disk (`0525:a4a5`). It has **`CONFIG_USB_FUNCTION_ACM` disabled**
  (`# CONFIG_USB_FUNCTION_ACM is not set` in `2024.01-ums.config`), so there is
  **no serial console on `/dev/ttyACM*`** from this image and no interactive
  U-Boot prompt. That is why `docs/takeover/USB.md` edits files directly on
  the UMS-mounted disk rather than typing U-Boot commands. (Earlier notes
  saying this image both gave a `/dev/ttyACM0` console and had no console
  contradicted each other — this is the exact config explanation.)
- **`u-boot-2024.01-acm.imx` (`./build.sh 2024.01-acm` — EXPERIMENTAL, NOT
  live-tested on hardware):** builds from U-Boot **2024.01** (same version
  lineage and vendor DDR DCD, not a downgrade) with `0001-imx6ull-cdc-acm-console.patch`
  and `CONFIG_CONSOLE_USB=y` + `CONFIG_USB_FUNCTION_ACM=y`, and still defaults
  to `BOOTCOMMAND="ums 0 mmc 1"` for USB disk access and inherits `bootdelay=2`
  (2 s autoboot window). In theory, pressing a key on the USB CDC-ACM serial
  port (`/dev/ttyACM*`, 115200 8N1) during that 2 s window stops autoboot at a
  `=>` U-Boot prompt **before `ums` starts**, where you can run `ums 0 mmc 1`
  for USB storage access on demand or `dhcp`/`bootp`/`tftp`/`netboot`. (Sending
  Ctrl+C during UMS is the other intended way back, but see the single-gadget
  note below.) **Only one USB gadget function is bound
  to the ChipIdea UDC at a time** (per the patch's `g_dnl.c`/`f_acm.c` design):
  while `ums` is active the `/dev/ttyACM*` node disconnects on the host and
  re-enumerates when UMS exits. Test on a bench battery before ever using it
  on a customer unit — never replace the proven UMS image with it blindly.

<a id="network-boot-fallback-bootp--tftp--nfs"></a>
### 1b. What stock U-Boot `netboot` (`bootp` / DHCP + TFTP + NFS) actually does

Values below are from published vendor U-Boot source (`mx6ullevk.h`, `.config`)
and live read-only checks; network boot itself is **not yet live-tested** on a
Power Core (tracked in `ISSUES.md` §10).

- **Not a takeover method.** For any unit that still loads `zImage` from FAT p1
  (including factory-reset units — factory reset does not delete `zImage`),
  stock `bootcmd` runs `mmcboot` and boots eMMC Linux. Plugging an Ethernet
  cable into a DHCP/TFTP server and rebooting **cannot** force a healthy unit
  to boot from network. Takeover still needs USB/UMS (`docs/takeover/USB.md`)
  or existing root SSH.
- **Where it runs by itself:** `bootcmd` runs `else run netboot` **only** when
  `mmc rescan` fails or `zImage` cannot be loaded from FAT p1. So a unit with an
  already-corrupted/missing `zImage` or broken FAT boot partition is already
  broadcasting DHCP/BOOTP on wired `eth0` on every power-on — and on **wired
  LAN only** (`usb_net_cmd` is empty on i.MX6ULL, `fec1` Micrel PHY; U-Boot has
  no Wi-Fi driver, so Wi-Fi-only units cannot use this even when triggered).
- **Env details that matter for `netboot` (verified live 2026-12-28):**
  - Env lives in eMMC user area `/dev/mmcblk1` at `0xE0000` (size `0x2000`), **not**
    `boot0`. On the reference unit that 8192-byte block is **all zeros** (env
    never saved → runs U-Boot's compiled-in defaults, `bootfile` unset).
  - `fw_printenv` is installed (`/usr/bin/fw_printenv`) but **`/etc/fw_env.config`
    does not exist** (`Configuration file wrong or corrupted`). To use it, create
    `/etc/fw_env.config` containing `/dev/mmcblk1 0xE0000 0x2000` and verify
    read-only `fw_printenv` before any `fw_setenv` (bench first — see `ISSUES.md`).
  - `netargs` sets `bootargs` to `console=ttymxc0,115200 root=/dev/nfs ip=dhcp
    nfsroot=${serverip}:${nfsroot},v3,tcp` — **`nfsroot` variable is unset by
    default** (`mx6ullevk.h` has no `nfsroot=` entry and DHCP sets `rootpath`,
    not `nfsroot`), so `${nfsroot}` expands empty unless `nfsroot` is set
    explicitly (e.g. `setenv nfsroot <server>:/export`) or `bootargs` is
    supplied directly. Kernel config does support NFSv3 root
    (`CONFIG_ROOT_NFS=y`, `CONFIG_NFS_V3=y`), and the server must export NFS
    **v3 over TCP** (`,v3,tcp`), not NFSv4-only.
- **Practical safe uses (once you already have access):**
  - **Bench kernel test without touching `zImage`:** from root SSH set
    `bootfile=boot.scr` to a `boot.scr` script that TFTP-loads a test kernel/DTB
    (or supplies its own `bootargs` + initrd/NFS root) and runs `bootz` — keeping
    stock `zImage` on FAT p1 untouched so a failed network boot can just be
    power-cycled back to local boot (or script falls back to `run mmcboot` on
    failed `dhcp`/`tftp` — `if tftp ...; then bootz ...; else run mmcboot; fi`).
  - **Already-broken-`zImage` rescue on wired LAN:** a unit that *already* cannot
    load local `zImage` will keep trying DHCP/TFTP on its own; provide `nfsroot`
    via persistent env (`fw_setenv nfsroot ...` — note writing env turns the
    all-zero env block into a saved env, verify `fw_printenv` after first write)
    or DHCP/TFTP scripts to serve a rescue kernel + rootfs.
- **Do NOT rename/delete `zImage` to force network boot remotely** on field or
  Wi-Fi-only units — if LAN/TFTP/NFS isn't reachable you strand the box into an
  unreachable U-Boot prompt until physical access. Any deliberate rename test
  belongs on a **physically attended bench unit** (immediate UMS restore of
  `zImage` on hand, followed by two clean cold boots).
- **U-Boot binary flashing (official `HP5000-BUILD.md` method, destructive if
  wrong):** `u-boot.imx` goes into `/dev/mmcblk1boot0` at **1 KiB offset** (`dd
  if=u-boot.imx of=/dev/mmcblk1boot0 bs=1024 seek=1 conv=fsync` with
  `/sys/block/mmcblk1boot0/force_ro` toggled 0 → 1). **Never** `dd` `u-boot.imx`
  to offset 0 of `/dev/mmcblk1` (that wipes the partition table). Our normal
  takeover never writes `boot0`.

Exact FAT p1 filenames U-Boot expects remain **`zImage`** and
**`imx6ul-14x14-evk.dtb`**: when building from GPL kernel source, rename the
built `arch/arm/boot/dts/hp5000.dtb` to `imx6ul-14x14-evk.dtb` on FAT p1 (or set
`fdt_file` explicitly), otherwise U-Boot looks for the wrong DTB filename.

### 2. eMMC image restore (fastest certain route)

A full eMMC image restores every partition and both boot areas at once, which
is the only route that also repairs u-boot.

- `device-mmcblk1-full.img` is the **complete** eMMC (3.64 GiB).
  sha256 `111eddd8468147e4558b44c5c81f379882c74216693cc3cbe08030f2e78994a7`.
- Restore with the eMMC connected as a block device on a Linux host:

      sudo dd if=device-mmcblk1-full.img of=/dev/mmcblkN bs=4M conv=fsync
      sync

  `N` is whichever device the eMMC appears as — verify twice with `lsblk`
  before writing. Writing to the wrong disk destroys the host's data.

- If you can only extract the storage, mount p2 and copy `device-rootfs.tar`
  back, then restore `boot0`/`boot1` from their images; u-boot in `boot0` is
  what makes the board bootable at all.

### 3. Minimal fix, if the image can be mounted read-write

If the eMMC can be mounted on a host instead of re-flashed, the networking
fault is diagnosable in place:

    mount /dev/mmcblkNp2 /mnt
    cat /mnt/etc/hps/networking/netctl        # vendor bring-up script
    ls  /mnt/etc/systemd/system/              # check for emaldo-netguard.service
    rm -f /mnt/etc/systemd/system/emaldo-netguard.service \
          /mnt/etc/systemd/system/multi-user.target.wants/emaldo-netguard.service

`emaldo-netguard.service` must not be enabled on the unit. Its removal is safe;
every other protection lives in `/etc/hosts`, `/etc/dhcp/dhclient.conf` and
`/etc/resolv.conf` and can stay.

## Verify before it goes back into service

1. Power on with the LAN cable attached to a host running a DHCP server.
2. Expect a lease; then `ssh root@<addr> -p 59282`.
3. Check the box's own view:

       ip -4 addr            # wlan0 or eth0 has an address
       systemctl status netctl wpa_supplicant
       tail -50 /root/emaldo-local/logs/bridge.log   # if the bridge is installed

4. **Power cycle twice** and confirm it comes back both times before trusting
   any change made to it.

## Do not

- Do not install anything ordered before `network.target` on this unit again.
  The guard belongs in `lce.service` as `ExecStartPre=` after
  `network-online.target`, and must never stop `pppd`.
- Do not factory reset again as a diagnostic; it removed the hardware control
  the unit had.

## What the backups contain

| File | Use |
|---|---|
| `device-mmcblk1-full.img` | whole-disk restore |
| `device-rootfs.tar` | rootfs only (1.7 GB, 31 240 entries) |
| `device-boot-p1.img` | kernel + DTB (FAT) |
| `device-mmcblk1boot0/1-bootarea.img` | u-boot |
| `device-mmcblk1-first1M.img` | partition table |
| `metadata/metadata.txt` | full hardware/packages/units inventory |

Verify each with `SHA256SUMS` in the same directory before use.

## Hardware details verified from `hp5000.dts`, `.config` and live rootfs (2026-12-28)

Cross-checked against published GPL source in
<https://github.com/local-control-for-emaldo/emaldo-power-core-gpl-sources>
and read-only inspection of the live battery:

- **QSPI NOR `n25q256a` (32 MB) in DT, but no MTD device live:** `hp5000.dts` has
  `&qspi` with `flash0: n25q256a@0` (`micron,n25q256a`), but live `cat /proc/mtd`
  is **empty** (`dev: size erasesize name`, zero devices) and `hp5000_config`
  has no QSPI controller driver enabled (only `CONFIG_MTD_SPI_NOR=y`, which is
  the flash chip layer, not the SoC QSPI controller). So there is **no
  `/dev/mtd0` flash to read or dump** — do not hunt for sidecar firmware in
  MTD. (The eMMC module was physically what you saw; `usdhc1` is `disabled`.)
- **Serial / controller mapping from DTS:**
  - `uart1` → `ttymxc0` console (115200); `uart2` (`serial1`, `0x21e8000`,
    `fsl,lora-uart`, `rst-gpio` `GPIO1_IO2`) → claimed by `mcu_driver.ko`
    (`/dev/mcu1`); `uart3` (`0x21f0000`, `/dev/ttymxc2`) → standard `imx_uart`
    (`status = "okay"`).
  - Only **FlexCAN1** (`&can1`) is `okay` (`can0` on Linux, muxed on
    `UART3_RTS_B`/`UART3_CTS_B` pads); `can2` is `disabled` (`UART2_RTS/CTS_B`).
    DTS has commented-out `WKUP to BMS`/`WAKUP from BMS` GPIOs on those same
    UART3 CTS/RTS pads (GPIO 26/27) — BMS wake lines and CAN1 share those pads.
  - Ethernet: only **`fec1`** (`eth0`, RMII, Micrel PHY at MDIO address `2`,
    `KSZ8xxx` family) is enabled; `fec2` (`ethphy1` addr `1`) is `disabled`.
  - eMMC runs on **`usdhc2` in 4-bit mode** (`pinctrl_usdhc2` has `DATA00..03`
    only — `usdhc2_8bit` pinctrl groups exist in DT but are not referenced).
- **Wi-Fi/BT and LTE modules on USB:**
  - Wi-Fi/BT is **AIC8800D80 USB** (`a69c:8d81`), using modules in
    `/lib/modules/5.4.70/` root: `aic8800_fdrv.ko` (**6.5.1**), `aic_load_fw.ko`
    (**2.1**), `aic_btusb.ko` (**2.2.0**) — loaded by `/usr/bin/modules_setup`
    from `aic8800_module_load.service`. Kernel-tree `aic_btusb` 2.1.0 is an
    older in-tree variant; match versions when replacing modules (and AIC
    device firmware blobs live in `/lib/firmware/aic8800D80/` — proprietary,
    see `emaldo-power-core-gpl-sources/docs/WIRELESS_FIRMWARE.md`).
  - Realtek modules (`rtk_btusb`, `rtl8723du`) exist in kernel `.config` but
    are **not loaded** and have **no firmware files on rootfs** — not needed
    on this board.
  - LTE is SIMCom A76XX (`1e0e:9011`) — internal flash, no rootfs firmware.
- **`mcu_driver` on rootfs is v1.0.4, loaded by `/etc/rc.local`, not `/lib/modules`:**
  `/root/bin/mcu_driver.ko` version **1.0.4** (`srcversion=AB5DBD3973A884A17442E4E`),
  `insmod`ed by `/etc/rc.local`. The GPL drop's `mcu_driver` source is **1.0.5**
  (and lacks the 1.0.4 binary's `ymodem_*` functions — 1.0.5 builds only
  `mcu_drv.o din.o imx_uart.o`). See `DRIVER_OPERATION.md` "The MCU link" before
  touching it.
- **`spidev` `bufsiz` is 4096 (not 420):** `/sys/module/spidev/parameters/bufsiz`
  is `4096` on the live unit and `/proc/cmdline` has no override — matching GPL
  `spidev.c`. (The earlier 420-byte cap note came from a disassembly misread.)
- **GPIOs in `pinctrl_hog_1` and related hardware:**
  - **`GPIO1_IO04` (gpio-4) — `/* HUB RESET */`**: USB hub reset line. Pulsing it
    resets the USB hub that carries **Wi-Fi/BT (`wlan0`/`hci0`), LTE modem and
    USB-serial adapters** — it will **kill Wi-Fi/LTE connectivity**. **Never**
    pulse gpio-4 from an SSH session over Wi-Fi or LTE without a wired `eth0`
    connection or an automatic timed local restore script on the box (you
    will lock yourself out). Last-resort local hardware recovery lever only.
  - `GPIO1_IO09` (gpio-9) — `/* soft reset input */` (`0xf080` input pull config).
  - `GPIO1_IO05` (gpio-5) — `/* BMS RESET INPUT */` (`0xf080`).
  - `GPIO1_IO19` (gpio-19) — listed as `MUTE_PAD` in `pinctrl_hog_1` **and** used
    as `spk-ctl-gpios = <&gpio1 19 GPIO_ACTIVE_LOW>` on the **`es8316` audio codec**
    (`i2c1` on `UART4_TX/RX` pads at 100 kHz, SAI2 audio, `CONFIG_SND_SOC_ES8316=y`,
    `sound-es8316` speaker routing `HPOL/HPOR` → `Ext Spk`). Vendor comment on
    that GPIO: `//T1.0 HIGH T2.0 T3.0 LOW` (board-revision polarity note), and
    having GPIO 19 in both `pinctrl_hog_1` and `es8316` `spk-ctl-gpios` is a DT
    pin-request overlap to keep in mind if speaker audio misbehaves. This codec
    is what the power-button "beeps" go through (ALSA audio, not a simple buzzer
    GPIO — if you ever want audible alerts from `lce`, use ALSA playback on
    ES8316, not gpio-19 toggling directly while codec driver owns it).
  - Backlight PWM (`pwm1`, `GPIO1_IO08` `PWM1_OUT`, 20 kHz, `brightness-levels`
    gamma curve of 101 entries, `default-brightness-level = 50`) is documented
    in `app/src/backlight.rs`.
