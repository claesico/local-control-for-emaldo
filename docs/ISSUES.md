# Open issues

Only problems that are **not yet resolved** are listed here. Resolved items are
deleted: their mechanics go into the current-state docs (`EV_PROTOCOL.md`,
`REGISTERS.md`, `FINDINGS.md`, `DRIVER_OPERATION.md`) and the change history into
`CHANGES.md`.

_Last reviewed 2026-12-29._

## 1. Unvalidated fields in the 0x0FA0 gauge block
- `0x0FBE` (temperature-ish, scale unconfirmed), `0x0FA5..0x0FAD` (names
  unknown), and the SOC candidate at byte `0x36` are still unvalidated
  (`REGISTERS.md` checklist). None feed live control; battery/grid truth is
  CAN + b-sensor. Low priority.

## 2. EV auto modes: not yet run through a full scheduled night
- The PV-excess and cheapest-hours-to-deadline EV modes are unit-tested and
  exercised briefly, but have not yet driven a car through a complete scheduled
  overnight session. Not a defect — just awaiting the first multi-hour live run.
  Charging itself (manual, all phases, fuse limiting) is confirmed working.

## 3. Stuck battery module after interrupted vendor OTA (no local `lce` cure yet)

**Full case file & next-occurrence capture runbook:**
[`STUCK_MODULE_RECOVERY.md`](STUCK_MODULE_RECOVERY.md).

- **Field case (SE4 User, 2026-12, BST hardware, vendor `2.35.7 → 2.36.8`):** pack 2
  answered CAN discovery but emitted a constant `7C 80 0F 91 DC` frame with no
  valid BAK report (`battery=null`); packs 1 and 3 stayed healthy.
- **Did not revive it:** `lce probe mcu-reset` (live sidecar Bmtp is silent) and
  `lce probe can-reset 1 2` (`off_reply=[00]`, `on_reply=[01]`,
  `reporting_after=false`). Vendor reboot / "Konfigurera om" fixed local
  networking only.
- **What revived it:** vendor IoT-button reset (3 beeps → reboot → 2 beeps) +
  app recommissioning over **Ethernet** — all three packs returned. On SE4 User's
  vendor-managed unit, `net-helper.service` (sshd `:59282`), `authorized_keys`,
  and `/root` (including `lce`) **survived** the reset.
- **Still unknown:** what commissioning sent on CAN/MCU to wake the pack
  (`app.log` stopped before recovery; binary RocksDB only). Either it completed
  an interrupted pack OTA or ran a deeper cabinet/CAN init sequence. Capture a
  disk-logging `candump` *before* the next vendor recommissioning (steps in
  `STUCK_MODULE_RECOVERY.md` §6). Do **not** factory-reset an `lce`-hardened
  unit to test this (`RECOVERY_HARDWARE.md`, `FACTORY_RESET_RESTORE.md`).

## 4. Grid rewards: aggregator contract & TSO prequalification (external)

**Current capabilities, usage, module layout & live validation:**
[`GRID_REWARDS.md`](GRID_REWARDS.md).

The local driver implementation is complete and live-validated; what remains
is external to `lce`:

- **Aggregator / BRP agreement & TSO-witnessed prequalification:** paid FCR or
  mFRR participation requires an operator contract with an aggregator /
  balance-responsible party (not Emaldo as such — Emaldo's cloud program is
  not reachable from `lce`) and a witnessed AC power-quality prequalification
  on the target installation. Neither Emaldo's vendor program (moving from
  CheckWatt to Bixia on 2027-01-01, payouts paused in transition per Bixia
  FAQ Nov 2026; runs in Emaldo's own cloud/firmware, not `lce`) nor
  CheckWatt's CM10 service (runs on CheckWatt's external CM10 box, takes
  over inverter control; no public Emaldo CM10 wiring guide and compatibility
  PDF of 2026-10-27 predates the Emaldo–CheckWatt split) integrates with
  `lce`'s webhook/task API. See `docs/GRID_REWARDS.md` §7.4. Because of
  this Grid rewards is off by default and shared with the Emaldo cloud switch
  (enabled together from the Emaldo servers tab on the battery's device token).
  `gridrewards.allow_fast_fcr` defaults to
  `false` until the operator enables it after `gridrewards_benchmark` and a
  live rehearsal. Downward balancing (charging) requires a fresh grid meter
  (`hardware.meter_enabled = true`) for the hard-limits fuse guard.
- **Optional MCU `0x0016 InverterFcr` offload (not implemented):** only needed
  for units whose RS485 latency cannot meet FCR-D slew over Modbus (the
  tested 2-inverter HiSolar unit measured 100–112 ms verified writes).
- **Bridge role limitation:** preserves the vendor app's FCR stack only when
  a vendor-cloud path exists (vendor app ≤ v2.35.x only).
- **Bixia / Emaldo vendor-program verification still open:** with MQTT `down/cmd`
  handling implemented behind `vendor_cloud.commands.control`
  (`docs/GRID_REWARDS.md` §3.1), two vendor-program items remain unresolved:
  (a) **live capture of a real Emaldo/Bixia MQTT dispatch on an active contract**
      to verify EAM verbs/codes end to end and the ACK topic (stock uses an
      MQTT v5 `Response Topic` property or fallback `iot/<id>/up/resp`; our
      MQTT 3.1.1 `mqtt_watch` session cannot read v5 properties and publishes
      to both bare `up/resp` and `up/resp/<verb>`), plus **Emaldo's high-frequency
      FCR log upload required for payout settlement (not implemented in `lce`)**;
  (b) **formal TSO/Bixia prequalification and FCR-D timing validation of `lce`'s
      Modbus actuation loop** (MCU `0x0016` offload not implemented — see bullet above).

## 5. EV ramp reservation: not yet verified against a real car

The fuse guard's reservation of the car's unmet ramp current (shipped in
v0.34.0) is unit-tested and simulated, but no car has been on the built-in
gun since: there was no car at the charger during the live tests of
2026-12-22/23. What is implemented:

- `hardware.ev_ramp_reserve_secs` (default 45 s) arms `EvState.ramp_until`
  when the gun reports the car active or the target current is raised;
  `fuse.rs` (`ev_unmet_a`) then holds back the *unmet* part of the target
  current per phase, and reserves the target from the start while a session
  is still waking (`ev.session == "waking"`).
- After the window the meter's reading carries the car;
  a plugged-in but full/unplugged car reserves nothing.
- The main fuse guard's `limit_percent` (default 80 %) remains the fixed
  margin below the main fuse.

To confirm on the first real EV session: the battery charge should give up
room only while the car ramps (not for a full car), and no phase should
exceed the fuse limit as the car starts. Failing that, set
`ev_ramp_reserve_secs: 0` to disable the window and fall back to the fuse
guard's percentage margin.

## 6. Inverter Modbus writes are serial across the three inverters

The fan-out setpoint block write/read-back runs one inverter after another
under the bus lock (about 0.6 s for all three on our unit). Joel Agrell's
fork parallelised reads and writes across the three ports (3 threads, about
0.2 s) and reported a faster 1 s follower loop as a result. Not adopted
here: the write path is a single lock-held block with per-inverter
read-back verification, and parallelising it needs bus-level changes and
bench time to prove the bus/timing behaviour — the current serial write
has not been a bottleneck at our follower settings (1 s tick, 5 s minimum
write interval). Consider it if the follower ever needs faster steps or the
RS485 bus gets slower.

## 7. EV plan-chart features and EV diagnostics from the klaparp fork (not yet ported)

Hannes Westman's v0.20.0/v0.21.0 added car-related features on top of his
EV model; the non-EV parts (96 h event log + viewer, `.local` mDNS name,
standard 443/80 ports, self-renewing certificate, plan-chart legend
toggles) are ported on `feature/klaparp-v021-port`. The EV parts are held
here for a dedicated round because they are built against his fork's EV
schedule model (`policy.ev`, `ev_control`), which differs from our built-in
gun (`ev_ctrl`/`ev_schedule`) and the OCPP charger config
(`policy.ocpp_charger`):

- **Plan chart: recorded car charging + "car may charge" strip**
  (`d987ca0`): a `GET /api/v1/ev/forecast` answering the schedule's
  (night window + price rules) per known price slot, drawn in the plan
  chart with recorded car power bars. Needs the forecast computed over our
  `policy.ocpp_charger` schedule and the built-in gun's schedule.
- **Manual car-charge plan** (`601ad7b`): pick quarter-hours up to 7 days
  ahead in the chart; while any planned quarter remains the car charges
  only in those (`POST /api/v1/ev {"action":"manual_plan","quarters":[…]}`),
  overriding night window/prices; Charge now, fuse, battery rule and meter
  check still apply.
- **Manual battery plan drawn in the chart → Schedule** (`76357bc`) — the
  non-EV sibling of the above (Charge/Discharge/Sleep pens filling the
  Schedule day table), listed here alongside because it shares the chart
  interaction work.
- **EV diagnostics and charge-point reset by flag file** (`983f748`):
  writes/reset an OCPP charge point by setting a flag file on the box.

## 8. Experimental spidev panel flags (`display_old_plane_init`, `display_deep_sleep`) — need physical glass tests

**Needs:** a bench battery with physical access (to open/observe panel and
recover over USB UMS if a flag leaves the screen wedged) and SSH over LAN.
Do **not** test on a unit whose only local interface is the screen.

- **What is implemented:** both flags in `hardware` (`driver.hardware` in
  `config.json`) default to `false`, with unit tests proving the default update
  plan/stream is unchanged. Logic is in `app/src/panel.rs` (`plan_update`,
  `Panel::deep_sleep`, `0x10` write) and wired in `app/src/display.rs`
  (`run_spidev`). Mechanics in [`PANEL_UC8276.md`](PANEL_UC8276.md#optional-experimental-config-flags-both-default-false).
- **How to test (bench only, driver role, `display_backend: "spidev"`):**
  keep the vendor app stopped (`lce-driver` active) and watch `driver-stderr.log`
  and `/run/screen_state` over SSH.
  - **Step 1 — baseline without new flags:** run spidev backend with both flags
    `false` through ≥20 diff updates and 2–3 full refreshes; confirm paper is
    white with no desync/black bars before toggling anything.
  - **Step 2 — `display_old_plane_init: true` (leave `deep_sleep: false`):**
    restart driver on bench so flag applies at bring-up. Look for clean white
    background, first-update ghosting (if U-Boot logo was in old-plane RAM) vs
    baseline, and whether subsequent `lut_DU3` diffs track the glass accurately.
  - **Step 3 — `display_deep_sleep: true` (after Step 1 baseline passes):**
    set `driver.hardware.display_deep_sleep: true` (can be toggled via reloaded
    config or restart). Verify each completed refresh is followed by deep sleep
    (`0x07 0xA5`) and the next state change wakes cleanly with reset+init and a
    full-class waveform (BUSY asserts LOW then releases HIGH within caps,
    `screen_state` returns `'0'`, no `[panel] waveform did not complete` spam).
    Run ≥100 sleep/wake cycles plus an overnight idle period.
  - **Measure whether power saving is real:** measure module-supply current or
    whole-unit standby draw delta vs baseline before keeping it — UC8276 idle
    draw may be small relative to the rest of the board, in which case wake risk
    isn't worth it. Also test forced waveform timeout (on bench with
    service restart/unplug-safe simulation) to confirm recovery path works and
    never sleeps a wedged controller.
- **Pass / close criteria:** both flags either graduate to documented optional
  settings with verified pass criteria, or are reverted/kept off permanently if
  deep-sleep wake fails or ghosting builds up. Optional follow-up **only if**
  physical panels still ghost after full-class `lut_DU` refreshes: test vendor's
  global-clear `lut_GC` table set (mode `0x10` in `fb_uc8276.c`, R21 is 42 bytes
  like other sets — replicate vendor 56-byte wire length if embedded, matching
  vendor overread or verify 42-byte send on glass). None of these LUT arrays are
  currently shipped in `panel.rs`.

## 9. Experimental `2024.01-acm` rescue U-Boot (USB console + UMS on one USB-C) — never run on hardware

**Needs:** physical cabinet access (`SW2` both ON, `SW1` USB power, USB-C data
cable) on a bench battery. Loads into **RAM only** via SDP — never flashes
`boot0` or `bootcmd` on eMMC. Keep `u-boot-2024.01-ums.imx` and a Linux host with
`imx_usb` ready on the bench so any failure is recovered by a simple power-cycle
and normal UMS load. Never test on a customer's unit.

- **What is built:** `sources/u-boot/2024.01-acm_defconfig` + `build.sh 2024.01-acm`
  compiled cleanly on 2026-12-28 (pinned-timestamp sha256
  `a4a734eea17b04178538c18a90da32f5edd68282c935b3e9628c12ae6e2fa630`). It is
  U-Boot **v2024.01** with vendor DCD, `CONSOLE_USB=y`, `USB_FUNCTION_ACM=y`,
  `BOOTCOMMAND="ums 0 mmc 1"` and `BOOTDELAY=2`. Details in
  [`../sources/u-boot/README.md`](../sources/u-boot/README.md).
- **Open question it could solve (if it works):** give an interactive U-Boot
  prompt over USB-C while retaining USB mass-storage access via `ums 0 mmc 1`,
  so `dhcp`/`bootp`/`tftp` tests or manual `ums` can be run from one rescue load.
  The default `2024.01-ums` image stays the supported takeover path regardless.
- **Test sequence (record timings and `dmesg -w` on the host):**
  1. Load via SDP (`sudo imx_usb u-boot-2024.01-acm.imx`). Watch host `dmesg` and
     `lsusb`/`ls /dev/ttyACM*` — measure **how long after `imx_usb` completes**
     `cdc_acm` finishes probing (`/dev/ttyACM*` appears) relative to the 2 s
     autoboot window. Note expected behavior: once `ums` takes the UDC, USB
     serial **disconnects** and USB disk `0525:a4a5` appears.
  2. **Autoboot abort test:** have `picocom -b 115200 /dev/ttyACM*` open and
     pressing keys repeatedly during the 2 s window. Does it drop to `=>` before
     `ums` starts? If `cdc_acm` probe latency eats most/all of the 2 s window,
     rebuild a **bench-only** copy with `CONFIG_BOOTDELAY=5` (or `=10`) in a
     temporary defconfig override — record what delay works; do not change
     `2024.01-ums`.
  3. From `=>`: `printenv` (`image`, `fdt_file`, `fdt_addr`, `loadaddr`,
     `bootfile`, `netargs`, `nfsroot`, `bootdelay`), run `ums 0 mmc 1` → verify
     host sees FAT `p1` (`zImage`, `imx6ul-14x14-evk.dtb`) and ext3 `p2`, mount
     **read-only** on host and compare checksums.
  4. Exit `ums` with `Ctrl+C` on console → verify UDC returns cleanly to ACM
     console (`/dev/ttyACM*` re-enumerates/reopens) and repeat console → `ums` →
     console **at least 3 cycles** without hanging UDC or crashing U-Boot
     (tests `0001` patch's `f_acm` unbind/NULL-guard logic on real `ci_udc`).
- **Pass / close criteria:** reliable, repeatable console access and on-demand
  `ums` without hanging, and host USB re-enumeration consistent enough to write
  a short optional bench procedure in `RECOVERY_HARDWARE.md`. If UDC switching
  or ACM input is unreliable, document that negative result in
  `sources/u-boot/README.md` (and remove this item once resolved),
  keeping `2024.01-ums` as the only supported rescue image.

## 10. Stock U-Boot `netboot` / `bootfile` (`boot.scr`) / `fw_env.config` — needs wired-LAN bench verification (NOT a takeover path)

**Needs:** a bench battery with physical access (UMS backup/restore on hand) plus
**wired Ethernet (`eth0` `fec1`)** on a bench LAN running DHCP, TFTP and NFSv3
over TCP. U-Boot has **no Wi-Fi driver** — this can never be tested over Wi-Fi.

- **Scope guardrail (confirmed from source and live):** `netboot` is **not** an
  initial-takeover mechanism. Any unit whose FAT `p1` still loads `zImage`
  (including factory-reset units) boots `mmcboot` from eMMC — a network server
  cannot trigger network boot on it. Only test `netboot` for (a) bench kernel
  testing *without touching local `zImage`*, and (b) confirming the fallback on
  local-failure paths. Do **not** rename/delete `zImage` on field or Wi-Fi-only
  units. See `RECOVERY_HARDWARE.md` §1b and `TAKEOVER_RUNBOOK.md`.
- **Live facts already established (2026-12-28, read-only):** `/etc/fw_env.config`
  is absent (`fw_printenv` errors); the env block on `/dev/mmcblk1` at `0xE0000`
  is **all zeros** (never saved → runs compiled-in defaults, so `bootfile` and
  `nfsroot` are unset; `netargs` references `${nfsroot}` which expands empty
  unless set).
- **Tests to run on bench:**
  1. **Normal boot makes zero U-Boot network traffic:** with `zImage` intact and
     wired `eth0` connected to a bench switch/host running `tcpdump`, power on
     and confirm U-Boot sends **no** DHCP/BOOTP or TFTP packets before Linux
     starts (kernel DHCP later is separate). Confirms network server cannot
     divert a healthy boot.
  2. **`fw_env.config` + `fw_printenv`/`fw_setenv`:** create temporary
     `/etc/fw_env.config` (`/dev/mmcblk1 0xE0000 0x2000`) on bench unit; verify
     `fw_printenv` (expect CRC warning on first read because block is all zeros —
     confirm it reports defaults without error or how libubootenv handles blank
     block; record exact behavior). If testing `fw_setenv`, make a backup dump of
     the 8 KiB env block first, set a harmless variable (e.g. `bootfile` on a
     test script only when ready), power-cycle to confirm eMMC still boots
     normally with valid env CRC, then **restore original env state** afterwards
     (leave test unit clean).
  3. **`bootfile` / `boot.scr` hook:** check U-Boot `source` format in this build
     (`mkimage -T script -C none` image vs plain text — verify on bench rather
     than assuming; `fs/fs.c` `source` path). Use a **benign** `boot.scr` on FAT
     p1 that either prints a marker via a LED/display or loads `zImage` and runs
     normal `bootz` with extra env marker, and explicitly includes fallback
     (`if tftp ...; then ...; else run mmcboot; fi`) if network loading is part
     of the script. Keep local `zImage` untouched. Unset `bootfile` and remove
     `boot.scr` after test, then verify **two clean cold boots from eMMC**
     (our power-cycle-twice rule).
  4. **`netboot` NFS-root boot (`netargs` validation):** on bench with local
     server ready, test reaching network Linux via `boot.scr` (preferred —
     local `zImage` untouched) that runs `setenv nfsroot <server>:/export` (or
     sets `bootargs` explicitly with working `root=/dev/nfs ... nfsroot=...`)
     and loads `zImage` + `imx6ul-14x14-evk.dtb` over TFTP and boots with NFS
     root. Record DHCP `serverip` assignment, TFTP file names loaded, NFS mount
     (`CONFIG_ROOT_NFS=y`, must use NFS **v3 TCP** as `,v3,tcp` requires), and
     reaching userspace over LAN. Separately, if `netboot`-branch fallback
     itself must be observed, rename `zImage` to `zImage.bak` **only on the
     physically attended bench unit** with UMS restore immediately available,
     then restore `zImage` right away and verify two normal eMMC cold boots.
- **Pass / close criteria:** docs in `TAKEOVER_RUNBOOK.md` and
  `RECOVERY_HARDWARE.md` updated with actual verified commands, `mkimage`
  script format, libubootenv behavior on an all-zero env block, and whether
  `nfsroot` must be pre-set or can be supplied via DHCP root-path. Remove item
  once verified (or document why NFS root fails and retract those doc claims).

## 11. MCU gate-holding auto-reset watchdog during Sleep and `network_4g_power` rail cycle — need physical bench runs

**Needs:** a physical bench unit (someone present for contactor clicks, LEDs and
unexpected reboots; physical power-cycle access on hand). Run against the
stock installed `/root/bin/mcu_driver.ko` (**v1.0.4**, loaded by `/etc/rc.local`)
— **do not** `rmmod`/`insmod` or replace `mcu_driver.ko` and do **not** write to
`mcu_status`, `updata_mode` or `mcu_rst` during any of these tests.

- **Background:** 1.0.5 GPL source shows `mcu_open` increments `sport->users` and
  the 1-second `keep_live_timer` runs whenever `users > 0` — so our `lce`
  `mcu_gate` (held whenever `inverter_switches=true` and `mcu_protocol=false`)
  keeps it active. In source, if `sport->hardware_version < 100` (`P2_MB_HARDWARE_VERSION_SRTAT` = 100), after **5 s of UART2 RX silence** it sends
  `Din_get_mcu_mode()` (`0xF7`) and after **>7 s silence** schedules `rst_work`
  → `mcu_rst()` (hardware reset pulse). Live read-only checks on our reference
  unit show `hardware_version` sysfs = **`2`** (< 100), `mcu_mode` = `release_app`
  (so sidecar *does* answer mode queries today) and `updata_mode` = `0` — but
  multi-hour Sleep behavior under `mcu_gate` has not been checked against the
  watchdog. Source also notes workqueue lifecycle changed between 1.0.4 and
  1.0.5. Details in `DRIVER_OPERATION.md` ("The MCU link").

### 11a. Extended Sleep / doze stability while `mcu_gate` is held

- **What to test (bench battery, normal `lce-driver` Sleep/doze schedule or
  scripted Sleep windows):** hold normal operating config (`inverter_switches =
  true`, `mcu_protocol = false` — so `mcu_gate` is held), run repeated day/sleep
  windows including an **overnight (≥8 h) Sleep window**, and log:
  - `dmesg` continuously (`dmesg -w` over SSH or periodic `dmesg -T` snapshots)
    watching for `keep live failed mcu rst` and `rst_work` lines (each indicates
    an attempted hardware reset pulse after >5 s RX silence);
  - `inverter_0`, `inverter_1`, `inverter_2`, `con_power` sysfs reads and actual
    inverter Modbus states / pack CAN traffic (`candump can0` to file) to detect
    any unexpected switch flips, contactor chatter or bus-off events;
  - `mcu_mode`, `mcu_version` and `temperature` sampled periodically to confirm
    sidecar stays responsive through Sleep and wake transitions.
- **Pass / close criteria:** zero unexpected `rst_work` / `keep live failed mcu rst`
  events across full Sleep cycles and switches stay in commanded states. If
  auto-resets **do** occur during Sleep silence, investigate opening the gate fd
  only around switch writes rather than holding continuously (note: `mcu_release`
  down to `users == 0` stops RX/timers and frees `rx_fifo`, so measure close/open
  side effects on the bench before changing `poll.rs` — do not blindly churn
  opens on live units). Close item once multi-hour Sleep is verified clean.

### 11b. `network_4g_power` (`0xC9`) 4G modem rail power-cycle recovery

- **What it could give us:** clean recovery of a hung SIMCom A76XX LTE modem
  (`1e0e:9011`) via its MCU-controlled power rail instead of only USB unbind
  (`echo 1-1.3 > .../unbind` in `takeover/INSTALL.md` Step 2a). It requires the
  `/dev/mcu1` open gate (otherwise the store prints `no user open driver` and
  silently does nothing).
- **Safety preconditions (strict):** bench unit with a SIM inserted in LTE modem;
  management access over **Wi-Fi (`wlan0`) or Ethernet (`eth0`) — never over
  `ppp0` / 4G itself**; physical access on hand; **dead-man restore armed before
  touching the switch** (e.g. background `(sleep 20; echo 1 > network_4g_power)`
  plus shell `trap` — verify `0` readback duration stays short).
- **Steps (with `/dev/mcu1` opener held — coordinate so `lce` doesn't conflict,
  or run with driver stopped and one deliberate gate holder):**
  1. Record baseline: `cat network_4g_power` (expect `1`), `lsusb`, `ip link`
     (`ppp0` state). Optionally verify the open gate with a **zero-change**
     write: with `lce` and all other openers stopped and nothing holding
     `/dev/mcu1` (check `fuser /dev/mcu1` is empty — only run this while `lce`
     is stopped on bench so sleep-switch logic isn't affected), write the
     **same** value `echo 1 > network_4g_power` — dmesg should log `no user open
     driver`, `network_4g_power` must stay `1`, and no USB disconnect should
     occur. Then restart the normal setup (or hold one known gate fd) before
     doing the real rail power-cycle below.
  2. Power off rail (`0`), hold **≤10 s** (dead-man restores at 20 s worst case),
     watch `/sys/bus/usb/devices/` for `1e0e:9011` disconnect and `dmesg` USB
     disconnect logs.
  3. Restore rail (`1`), verify `cat network_4g_power` reads `1`, confirm
     `1e0e:9011` re-enumerates on USB and measure time until modem responds on
     its AT ports. Check whether data path recovers on its own or needs vendor
     `netctl`/`pppd` (re)start (do not leave `ppp0` down or rail off — restore
     and verify connectivity before ending test).
  4. Repeat 3× and, if modem can be safely wedged on bench, compare recovery
     success against USB unbind/rebind.
- **Pass / close criteria:** reliable rail power-cycle and modem re-enumeration
  with a documented dead-man pattern, and a clear verdict on whether it belongs
  in `lce` recovery tooling (opt-in, guarded so it never cuts management access
  and always self-restores). Keep untouched: `iot_pwr` (`0xCC`, not in sysfs)
  powers our own Linux module — never test raw Din IO to `0xCC`.

## 12. Rebuilt GPL kernel and AIC `.ko` modules — need bench boot and load tests

**Needs:** a dedicated physical bench battery with full eMMC UMS backup taken
first (or verified `device-mmcblk1-full.img`), physical access for recovery, and
preferably wired `eth0` management or local scripted module swap so Wi-Fi module
reloads never cut your only session. **Never** test rebuilt kernels/modules on
field/customer batteries.

- **What is published:** <https://github.com/local-control-for-emaldo/emaldo-power-core-gpl-sources>
  (`linux-5.4.70-hp5000-1.0.3`, U-Boot `1.0.3`, AIC driver sources 6.5.1 / 2.1 /
  2.2.0). Live reference kernel is `5.4.70 (topeet@ubuntu)` Linaro GCC 6.5.0,
  `#2 SMP PREEMPT Tue Sep 10 16:27:35 CST 2024`, `/proc/version_kernel` `1.0.3`,
  with `CONFIG_MODVERSIONS=y`. Live AIC `srcversion` values recorded from
  `/lib/modules/5.4.70/*.ko`: `aic8800_fdrv` 6.5.1 = `259B2C75C8A4745B78F0ACB`,
  `aic_load_fw` 2.1 = `93CC2CE13D015E97FAE7777`, `aic_btusb` 2.2.0 =
  `E715EFD98FB21AB0D6162ED`.
- **Build notes:** follow `BUILD.md` with Linaro GCC 6.5.0 cross toolchain and
  local `sdma-imx6q.bin` (`scripts/make-emaldo-sdma.sh` in that repo generates
  Emaldo's exact local bytes for local testing — do not publish the patched
  binary). Build `aic_*` from the **separate AIC archive** for 6.5.1 / 2.1 /
  **2.2.0** (kernel tree contains older `aic_btusb` 2.1.0). Keep stock
  `/root/bin/mcu_driver.ko` v1.0.4 — do **not** replace it with GPL 1.0.5 (which
  lacks `ymodem` code).
- **Bench checks (non-booting first, then live on bench):**
  1. **Static comparison offline:** compare rebuilt `hp5000.dtb` against stock
     FAT p1 `imx6ul-14x14-evk.dtb` (`dtc -I dtb -O dts` diff — ignore only
     known build/version strings; pin map, GPIOs, `uart2` `rst-gpio` etc.
     should match). Check `modinfo -F vermagic` and `srcversion` of rebuilt AIC
     modules; try matching `KBUILD_BUILD_USER=topeet KBUILD_BUILD_HOST=ubuntu
     KBUILD_BUILD_VERSION=2 KBUILD_BUILD_TIMESTAMP="Tue Sep 10 16:27:35 CST 2024"`
     per `HP5000-BUILD.md` if attempting reproducible `zImage` comparison, and
     record how close hashes are.
  2. **Module load test on stock running kernel (bench only, scripted with
     automatic rollback):** on bench via wired `eth0` (or local on-box script so
     Wi-Fi disappearing doesn't kill the session), stop dependent users safely,
     swap `aic8800_fdrv.ko`, `aic_load_fw.ko`, `aic_btusb.ko` into a temporary
     directory loaded with `insmod` in stock order (`aic_load_fw`, then
     `aic8800_fdrv`, then `aic_btusb` — same order as `/usr/bin/modules_setup`)
     after `rmmod` of the stock ones, run via a dead-man script that restores
     stock modules on timeout/failure. Verify no `MODVERSIONS` CRC mismatch in
     `dmesg`, `wlan0` associates and `lce`/network works, and AIC BT HCI
     interface comes up (`hciconfig`/`bluetoothctl`/`btmgmt`). If `MODVERSIONS`
     CRCs disagree with running stock kernel, **do not force-load** — modules
     must be tested together with the matching GPL-built kernel below instead.
  3. **GPL-built kernel boot test on bench only:** restore FAT `p1` backups on
     hand. Copy rebuilt kernel and DTB to FAT `p1` with exact names U-Boot loads
     (`zImage`, **`imx6ul-14x14-evk.dtb`** — renaming `hp5000.dtb` to the DTB
     name U-Boot expects) while keeping `zImage.bak` and `imx6ul-14x14-evk.dtb.bak`
     on FAT `p1`, and run with stock `/lib/modules/5.4.70` first (stock AIC
     modules only load if `MODVERSIONS` CRCs match — otherwise also stage the
     matching rebuilt AIC `.ko`s from step 2, on bench only via local script).
     Verify boot (`/proc/version`, `/proc/version_kernel`), eMMC root mount,
     `can0` up and BMS CAN frames, panel (`fb` and/or `spidev`), UART2 sidecar
     (`mcu_driver` 1.0.4 loads and `/sys/class/mcu/mcu1/*` reads), AIC Wi-Fi/BT
     and `lce` driver basic telemetry — then restore stock `zImage`/DTB (and
     stock modules if changed) and verify **two normal cold boots**.
- **Pass / close criteria:** a documented, repeatable build-and-verify recipe
  (or documented incompatibility with specific module CRC / DTB differences if
  the GPL source differs from the live Sep-2024 binary kernel — valuable to
  know either way!). Update `emaldo-power-core-gpl-sources` README/docs with
  verified findings (publication notes only — do not publish any NXP `firmware-imx`
  or unlicensed AIC binary blobs).

## 13. ES8316 speaker audio output and `GPIO1_IO19` pin overlap — low priority, needs audible check on physical unit

**Needs:** physical presence at a bench unit to **hear** the speaker (plus SSH
for `dmesg`/`alsa` checks). Nice-to-have only (local audible alerts such as fault
or takeover-complete chime); nothing in `lce` depends on it.

- **Why it is open:** `hp5000.dts` enables `es8316@10` on `i2c1` + `sound-es8316`
  (`fsl,imx-audio-es8316`, SAI2, `CONFIG_SND_SOC_ES8316=y`) with
  `spk-ctl-gpios = <&gpio1 19 GPIO_ACTIVE_LOW>` and vendor comment
  `//T1.0 HIGH T2.0 T3.0 LOW` (board-revision polarity difference). But
  `pinctrl_hog_1` also lists `MX6UL_PAD_UART1_RTS_B__GPIO1_IO19` (`MUTE_PAD`).
  Both referencing GPIO 19 can cause a `gpio_request` `-EBUSY` conflict for the
  codec driver or leave mute state wrong.
- **Checks (bench unit, safe audio levels):**
  1. Over SSH (no ears needed yet): `dmesg | grep -i -E 'es8316|asoc|sai|sound'`
     for probe errors (`-16`/busy, `-517`/defer loops, SAI2 clock errors);
     `cat /proc/asound/cards`, `aplay -l` (install `alsa-utils` only on a spare
     bench rootfs or check via `/proc/asound` + OSS/ioctl if avoiding package
     changes — do not install packages on field units).
  2. **Physical hearing test:** with someone present, set mixer playback volume
     low (`amixer` if available) and play a short (~0.5 s) quiet tone/wav via
     `aplay` (test file prepared on bench). Confirm sound is audible, check
     whether `T1.0` vs `T2.0/T3.0` polarity matches (sound missing = mute
     polarity or pin conflict — do **not** manually `gpio_set` gpio-19 behind
     codec driver's back while driver claims it). Repeat with vendor app
     stopped so vendor power-button beeps aren't confused with `aplay` output.
- **Pass / close criteria:** record whether ES8316 probes and produces sound on
  the reference board revision and, if pin conflict blocks it, note that using
  sound alerts would require a bench-tested DT fix (kernel rebuild from GPL
  source — see item 12). Remove from `ISSUES.md` once answered and documented in
  `FINDINGS.md` (or add a small opt-in sound-alert feature if clean).

## 14. Obtaining Emaldo's plan without user login — and phone plan vs. battery behaviour

- **Question:** can `lce` obtain the charge/discharge plan Emaldo's servers
  produce for a battery **without** asking the owner to sign in with an Emaldo
  user account in our web UI? It may not be obtainable at all without user OAuth.
- **Owner reports that motivate this:** several battery owners report that
  their battery **does something entirely different from the plan shown in the
  phone app**. So even when we fetch the phone's plan table, that table is not
  proven to be what the battery actually executes.
- **What works with no user login (device `cloud_token` from
  `/root/config.toml`, `gm=2`, verified live 2026-12-29):**
  - E2E relay (`CloudConn`), MQTT `iot/<id>/down/cmd` passive watch, metrics
    uplink (`/bmt/metrics/auth/submit-v2/`) and telemetry snapshot
    (`/bmt/submit-sync-24h/` with `exte_info`).
  - `/bmt/get-electricity-price-percents-v2/` (requires `page` and `page_size`;
    returns `userPrices`, `percent` and `price_gap` — 15-minute slot spacing)
    and `/bmt/get-electricity-price-percents/` (24 hourly values).
  - `/bmt/get-default-price-percent/` (`PricesTemplate`: `c1..s2`,
    `smart_reserve`, `plenty_reserve`, `emergency_reserve`, `sub_template`),
    `/bmt/get_master_config/` (`reserve_mode`, `area`, `peak_shaving`),
    `/bmt/is-support-price-tracking/` and `/bmt/get-global-config/`.
  - `/bmt/get-config-info/` with `field_types: ["iot_config"]` returns the
    cloud's stored `iot_config`, including `srs` (reserve thresholds and
    24-hour `Weekdays`/`Weekends` charge-to/discharge-to curves) and `srsav2`
    (`HoursData`, 24 hours × 4 `Slice` values with per-hour `UpdateAt`, `-128`
    for unset slices) plus `sl` (timezone/area). **Caveat:** `iot_config` is
    only as fresh as the module's last `iot_config` upload — on our battery
    `srsav2` `UpdateAt` was `2026-11-24`, so it is a stored setting, not a
    freshly computed daily plan.
- **Blocked on `gm=2` (requires `gm=6` user OAuth + JWE + Bearer):**
  `https://dp.emaldo.com/bmt/stats/get-charging-discharging-plans-v2-minute/`
  (and `-v3`, `-v2`, and base `/get-charging-discharging-plans/`) answers
  `Status=-12` with device `gm=2`, and `404` on `api.emaldo.com`. That endpoint
  is what the phone app renders (`hope_charge_discharges`). Firmware 2.36.8 and
  latest 2.37.3 have identical `bhsdk` endpoint URLs (74 methods, 57 paths) and
  identical `cloudr` routes except `sync_telemetry_config`, so newer firmware
  does not add a device-plane plan URL.
- **What we have and have not seen on push channels:** on live `lce` capture
  (after `v0.39.1` fixes) Emaldo pushed only hourly `get_prices_setting`
  directives (answered once per probe; retransmissions stopped) and hourly
  `force-logout` notices (caused by our `login_interval_secs: 3600` session
  rotation). We have **never observed** a server push of plan content on either
  E2E or MQTT (`set_reserve_setting`, `set_clustering_reserve_setting`, `sd`,
  FCR/mFRR schedule verbs), while the module's local LevelDB holds
  `ReserveScheduledAi` `HoursData` and `srs` values, and `0x1A` override tables
  arrive from the phone app (`UserConn`). Hypotheses for phone plan ≠ battery
  behaviour to test: (a) the phone table is a cloud display/forecast artifact
  and the module executes its own local schedule/reserve logic or pendulum-like
  planner from prices + `PricesTemplate`; (b) plan delivery only happens when
  specific modes/contracts are active (grid rewards/Bixia, price-tracking mode,
  `reserve_mode`); (c) a different push route or MQTT topic carries it only
  after a trigger we have not reproduced (e.g. post-day-ahead-price publish
  window around 12:00–13:00 UTC, or `request_fetch_price` /
  `request_update_prices_setting` / `set_price`).
- **Next steps / close criteria:** on a stock or dual-captured module, correlate
  at the same timestamp: phone `get-charging-discharging-plans-v2-minute`
  (`hope_charge_discharges`), module LevelDB `HoursData`/`srs`, and
  `vendor_cloud_server.jsonl` / MQTT `down/cmd` traffic over at least a full
  day-ahead price publication cycle and any app schedule/mode changes. Either
  find a reproducible device-token source or push trigger for the executed plan,
  or establish and document that the phone plan table is display-only and does
  not drive the module — then remove this item from `ISSUES.md` and record the
  mechanism in `FINDINGS.md` / `MQTT_CHANNEL.md`.
