# Stuck battery module after interrupted vendor OTA — case file & recovery notes

**Status (2026-12-17):** open (`ISSUES.md` §3). One field case (SE4 User, BST
hardware, vendor app `2.35.7 → 2.36.8`, `lce` v0.29.x installed alongside the
vendor stack). The module was recovered by the **vendor's IoT-button reset +
app recommissioning**, not by `lce`. The CAN/MCU sequence that actually revived
the module was **not captured**, so no local `lce` recovery exists yet. This
document records everything known so the next occurrence can capture the
missing sequence and turn it into a local `lce` recovery.

Related releases: `v0.29.0` (`lce probe mcu-reset`), `v0.29.1`
(`lce probe can-reset`), `v0.29.2` (full reply capture + mid-OFF probe +
exit-code fixes). Wire formats: `BMTPSDK_WIRE_FORMAT.md` §8b–§8c.

## 1. System context & timeline

- **Hardware:** SE4 User's Emaldo unit (3 battery packs, cabinet 1 seats 1–3;
  inverters reporting factory **BST**, unlike our HiSolar `emaldo-battery`).
  Vendor stack (`app` / hermes + `cabinet` / canapp) was managing the battery;
  `lce-driver` was stopped/disabled for the local probes.
- **2026-12-11 15:47:** vendor app updated `2.35.7 → 2.36.8` (`/root/bin/app`
  mtime + app-log version transition). Suspected interrupted update window.
- **Before 2026-12-15:** module 2 stuck (details in §2); vendor cloud session
  could not be re-established.
- **2026-12-16 ~06:20 UTC:** `v0.29.0 lce probe mcu-reset 1` →
  `mcu command 0x000b: timeout` on `/dev/mcu1`. `lce probe mcu` also timed out
  on all Bmtp reads (`0x1000–0x1012`, `snapshot: null`), while the `lce` web UI
  showed live MCU sysfs data (`mcu_version 1.0.4`, `mcu_mode release_app`,
  `status 1 1 1`, `inverter_factory BST`, `con_power 1`).
- **2026-12-16 ~10:30 UTC:** `v0.29.1 lce probe can-reset 1 2` →
  `off_reply=[00]`, `on_reply=[01]`, `reporting_after=false`. Module 2 unchanged.
- **2026-12-16 (later, local time UTC+1):** SE4 User ran the front-panel IoT-button
  reset (3 beeps → reboot → 2 beeps) and recommissioned in the Emaldo app over
  **Ethernet**. The battery "chimed loudly" during commissioning and **all three
  modules came back**, module 2 fully healthy (`lce probe can-poke 1 2` returned
  full pack data; app/HA showed all three healthy).
  - `07:58:20` — boot after reset (CAN core + `can0` init in kernel)
  - `07:58:54` — hermes (`v2.36.8`) starts
  - `07:59:01` — `/root/emaldo-local/.../app.log` (zap log) stops writing
  - `08:09` — commissioning/registration completes (`.regtoken` + `.reset_data`
    written); module 2 restored somewhere in this window, unlogged in text logs.

## 2. Symptom signature of the stuck module

- Answers CAN **type-5 discovery** (cabinet seat mask still enumerates seat 2),
  so the seat/cabinet link and part of the BMS were alive.
- Emits a **constant, byte-identical `7C 80 0F 91 DC`** frame and no valid BAK
  basic-data report (`battery=null` on `7C 01` polls). Note `0x80` is not a
  normal unicast seat address (`0x12`) and the frame lacks a valid BAK report
  body — consistent with a BMS stuck in a broken intermediate/bootloader/OTA
  state rather than running its normal application loop.
- Packs 1 and 3 reported normally the entire time.
- Separately, the vendor cloud session was stuck (outbound TCP `SYN-SENT`,
  `app` restarting every ~25 min on stale registration). Reboot, "Konfigurera
  om", and WiFi selection restored local networking only.

## 3. What did not work, and why

| Attempt | Result | Why it cannot fix this state |
|---|---|---|
| `lce probe mcu-reset 1` (Bmtp `0x000b`, `[01 01]`) | `mcu command 0x000b: timeout`; `probe mcu` also times out on `0x1000–0x1012` | On live sidecars (`mcu_driver.ko` on UART2 + `/dev/mcu1`), the kernel driver speaks **Din** (`0xF0`/`0xF1`) for the sysfs MCU card and consumes Din replies itself. The sidecar's **Bmtp** application server is silent on both `/dev/mcu1` and `/dev/ttymxc2` (`REGISTERS.md` "Live result on the MCU link", `DRIVER_OPERATION.md` §"The MCU link (sidecar)"). `probe mcu-reset` uses the exact same `mcu_proto::Client` as `poll.rs`/`probe mcu` — no baud/handshake flag changes that. |
| `lce probe can-reset 1 2` (CAN type-2 seat power-cycle) | `off_reply=[00]`, `on_reply=[01]`, `reporting_after=false` | This path (`hermes.ResetModule` → `BatteryHub.RestartBattery` → `cabinet.toggleBattery` → `canapp dinSetBatteryStatus`) only toggles seat power: OFF `[00 40]` → 5 s → ON `[40 40]` to `0x85010010`, then waits 7 s and polls `7C 01`. In the vendor app, any reply byte `!= 0x01` returns `"cabinet operation fail"` (`0x1dc2750`); `canapp` forwards the cabinet MCU's payload verbatim. `[00]` on OFF is either a reject/interlock or a power-state echo — either way, no pack re-init or firmware repair happens, and module 2 did not resume valid reports. |
| Vendor reboot / "Konfigurera om" / WiFi re-select | Local network OK; cloud + module 2 still stuck | Does not re-run full commissioning. |

## 4. What worked, and what the IoT reset actually does

**What worked:** front-panel **IoT button** vendor reset (3 beeps → reboot →
2 beeps) + **recommissioning in the Emaldo app over Ethernet**.

**What the reset wipes vs preserves** (`FACTORY_RESET_RESTORE.md` + SE4 User's
post-recovery SSH check on `2026-12-16/17`):

- **Wiped/reset:** vendor provisioning state — `.reset_data` and `.regtoken`
  re-created at commissioning; legacy vendor db reset; `/etc/hps/networking`
  and `/etc/wpa_supplicant` credentials cleared on our earlier test unit.
- **Survived on SE4 User's unit (verified by live SSH login):**
  - `net-helper.service` (`sshd -D` on port **59282**) — `active` + `enabled`
  - `authorized_keys` (ed25519, installed 2026-12-10)
  - Everything under `/root`, including all `lce` versions (`0.29.2` included)
    and `net-helper`; `lce-driver` remained `inactive`/`disabled`, no blackhole
    routes — so the IoT reset is **not** a clean-device wipe and does not remove
    `/root` modifications.
- **Not in text logs:** `app.log` froze at `07:59:01` (fd 3 still open, nothing
  more written); journald held almost only kernel boot messages; syslog had
  only system init; `errtrack` and `/root/db/{slave,themis,balancing,errtrack,buf}`
  are binary RocksDB/leveldb shipped to the cloud. The module-revival mechanism
  therefore exists **only on the CAN/MCU wires** unless reverse-engineered from
  the vendor binaries.

> **Warning for `lce`-hardened units:** do **not** factory-reset an `lce`-managed
> unit as a diagnostic (`RECOVERY_HARDWARE.md`). On our own `emaldo-battery`,
> the IoT-button reset is intentionally disabled
> (`/root/bin/monitor.disabled`, `/root/bin/monitor-dog.disabled`, units in
> `/root/emaldo-local/backups/vendor-disabled/`; `DRIVER_OPERATION.md`
> §"The IoT button") because a vendor reset removed networking and
> hardware-control paths there.

## 5. Two open hypotheses for what revived module 2

1. **Pack (BMS) firmware OTA resumed or re-flashed.** Commissioning detected a
   pack in bootloader/OTA state (or version-mismatched after `2.36.8`) and
   pushed/completed the module firmware over CAN/ymodem.
2. **Deeper commissioning-time cabinet/CAN init sequence.** Recommissioning ran
   a cabinet-level re-enumeration / seat-reset / MOS-init sequence beyond a
   single CAN type-2 seat power-cycle.

### Reverse-engineering entry points for next time

Original vendor binaries (on a stock unit, or extracted with `tar xOf` from a
rootfs backup `device-rootfs.tar` kept on your laptop or backup storage;
whole-disk image `device-mmcblk1-full.img` also exists — `RECOVERY_HARDWARE.md`):

- **`/root/bin/monitor.disabled`** (4.1 MB, ARM Go, **not stripped**): handles
  `gpiochip0` line 27 long-press → 3 beeps → reboot → 2 beeps reset. Shows
  exactly which files/services it resets before recommissioning.
- **`/root/bin/cabinet`** (45 KB, ARM C, **symbols + DWARF intact**):
  - `dinSetBatteryStatus` (`0x12316`) — CAN type 2 seat power (already mapped).
  - `dinEnterYmodemMode` (`0x122c2`), `dinExitYmodemMode` (`0x122ec`),
    `dinAppProtocolCabinetUpdata` (`0x1285e`), `dinSendUpdateData` (`0x123be`),
    `receive_packet` / `send_data_packets` (`0x14a7a` / `0x15172`) — ymodem
    OTA framing onto CAN (types 1–5) and where firmware images come from
    (local file vs streamed from `app`/cloud).
- **`/root/bin/ota`** (8.3 MB, ARM Go, debug info intact) and
  **`/root/bin/networks`** (10 MB): vendor OTA CLI / update transport.
- **`/root/bin/app` (`emaldo_iot_fw`)**: `hermes.UpgradeBatteries(version,
  []index)`, `resolver.ParseBatteryType`, `staterunners` commissioning flow,
  and the e2e `cloudr` OTA routes (note: cloud OTA catalogue had `iot`, `mcu`,
  `inverter`, `cabinet`, `ev`, `screen`, `lora` — no `bms` entry seen so far,
  which makes a local/cabinet-bundled pack image or cabinet-relayed update
  worth checking first).

## 6. Next occurrence: capture the recovery before recommissioning

The catch-22 SE4 User hit — needing SSH *during* vendor recovery — is avoidable on a
unit configured like his: `net-helper.service` (sshd on `:59282`) and `/root`
survived the IoT reset. Even better, a **disk-logging** capture does not depend
on the SSH session or network staying up during commissioning.

`candump` (`/usr/sbin/candump`) is installed on both `emaldo-battery` and the
analysis workstation.

```sh
# 0. Safety: only on a unit still running the vendor stack (like SE4 User's), NOT
#    on an lce-hardened unit where factory reset breaks networking/control.
#    Check SSH survival path first:
systemctl is-active net-helper.service && ss -ltnp | grep 59282

# 1. Stop lce-driver so lce sends nothing on can0 during the vendor capture
#    (candump is passive and needs no exclusive lock):
systemctl stop lce-driver.service

# 2. Snapshot identity + provisioning state for before/after comparison:
mkdir -p /root/stuck-capture
cp -a /root/.device_id /root/.model /root/.regtoken /root/.reset_data \
      /root/filedb/baseinfo_v1 /root/stuck-capture/ 2>/dev/null || true
cp -a /root/bin/cabinet /root/bin/monitor* /root/stuck-capture/ 2>/dev/null || true

# 3. Start a disk-logging CAN capture in its own session (candump -l writes
#    candump-YYYY-MM-DD_HHMMSS.log in the current directory):
(cd /root/stuck-capture && setsid candump -t a -l can0 >/dev/null 2>&1 &)

# 4. Optional: if the sidecar UARTs are free, also log raw UART bytes:
#    lce --mcu-raw-dump 900 --mcu-port /dev/ttymxc2 > /root/stuck-capture/mcu3.bin &

# 5. Run the vendor IoT-button reset + app recommissioning (Ethernet).
#    Note the wall-clock time of the battery chime / module 2 returning.

# 6. After recovery, pull the capture:
#    scp -P 59282 root@<unit>:/root/stuck-capture/candump-*.log .
```

### What to look for in the capture

DIN CAN 29-bit ID layout: `EFF | type(4) | complete(1) | page(8) | src(8) | dst(8)`.

- `0x8501xxxx` / `0x8401xxxx` (**type 1–4**, `src=0x00`, `dst=0x10` or `0x12`):
  cabinet/seat control and OTA/ymodem commands. Especially any **type 3**
  (`0x86…`) / ymodem entry or data pages sent to seat `0x12`.
- `0x8701xxxx` / `0x0701xxxx` (**type 7 tunnel** to/from `0x12`):
  - `7C 00 01 00 00 0D` = `7C 01` basic-data poll; when does seat 2 first
    answer with a full BAK report instead of `7C 80 0F 91 DC`?
  - `7E 33 …` / `7E DC …` = pack identity/version reads.
  - `7E D3 01 05 …` / `7E D3 01 06 …` = charge-MOS close/open; any other
    `7E …` commands sent to seat 2 before it recovered.
- `0x85011000` (**type 2 reply** from cabinet 1): exact DLC and bytes of OFF/ON
  replies (settles whether `0x00` is a state echo or an error).
- `0x850100FF` (**type 5 discovery**) and `05 mask uuid(8)` replies: does
  recommissioning re-run discovery with a different cabinet/seat mask?

Once that sequence is captured, it can be implemented as a gated `lce probe`
recovery command and tested safely against `emulator/fake_bms.py` /
`emulator/fake_canapp.py` before touching live hardware.
