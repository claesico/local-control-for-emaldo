# Local control for Emaldo

**Unofficial community project — not endorsed by or affiliated with Emaldo.
Emaldo is a registered trademark of Dinsafer Innovation Co., Ltd.**

The Emaldo **Power Core** is a home battery (i.MX6 ULL IoT module, Debian 11,
vendor app v2.36.x, ~236 MiB RAM) whose IoT module normally depends on
Emaldo's cloud for everything: telemetry, schedules, price optimisation, OTA.
When the vendor cloud goes away (the company's bankruptcy is the working
assumption), a stock unit becomes an unmanaged battery.

This repository ("Local control for Emaldo") is a community effort to keep
Power Core batteries **fully local**. One Rust binary, `lce`
(`local-control-for-emaldo`), replaces the vendor app on the buses — telemetry,
cost-optimal planning, Home Assistant, e-ink display and the **built-in EV
charger** — plus shared reverse-engineering and test bench tooling. The
**driver** runs on the box itself and works **independently of Emaldo's
servers**: it takes over the hardware directly and does locally what the
vendor cloud used to do. An optional, off-by-default connection can
additionally keep the unit visible to the official Emaldo servers while those
are still up (see below).

## Documentation & screenshots

How to gain access to and take control of your Emaldo battery: **[https://local-control-for-emaldo.github.io/local-control-for-emaldo/takeover/](https://local-control-for-emaldo.github.io/local-control-for-emaldo/takeover/)**

Curious what this looks like before installing anything? The
**[user manual](https://local-control-for-emaldo.github.io/local-control-for-emaldo/manual/)** walks
through the web app with screenshots — the live dashboard, the cost
optimizer's plan, the day schedule and the settings. 

The full documentation
(installation, access, protocol internals, recovery) is published at
**[local-control-for-emaldo.github.io/local-control-for-emaldo](https://local-control-for-emaldo.github.io/local-control-for-emaldo/)**
and lives in the [`docs/`](docs/) folder of this repository.

## The driver

`lce driver` (unit `lce-driver.service`) becomes the hardware controller
itself and needs no cloud, no account and no vendor app:

- **Telemetry** — per-pack SOC, current, 16 cell voltages, 6 temperatures,
  health and cycles read from the BMS broadcast on `can0`; inverter registers
  over Modbus; grid and PV power from the B-Sensor grid meter; the MCU link.
- **Planning** — Nordpool day-ahead prices and an Open-Meteo PV forecast feed
  an on-box cost optimizer (96 × 15-minute slots). The plan is applied by
  writing the inverter setpoints, which is live-proven: the optimizer's
  setpoints physically charge and discharge the bank
  ([`docs/DRIVER_OPERATION.md`](docs/DRIVER_OPERATION.md),
  [`docs/REGISTERS.md`](docs/REGISTERS.md)).
- **Home Assistant** — built-in MQTT publisher: retained QoS 1 discovery
  configs, retained availability with a last will, re-published on every
  reconnect; sensors **and** controls.
- **EV charging** — the **built-in charger**: start/stop/current over the
  gun's serial link, main-fuse limiting, PV-excess / cheapest-hours / manual
  modes, web tab + MQTT ([`docs/EV_PROTOCOL.md`](docs/EV_PROTOCOL.md)); and
  **external OCPP wallboxes**: OCPP 1.6J central system on `:8887`,
  live-tested start-to-finish on an overnight scheduled charge
  ([`docs/EV_CHARGER.md`](docs/EV_CHARGER.md)).
- **E-ink display** — we own the front panel (`display_backend=spidev`,
  busy-gated UC8276 driver, live on the unit,
  [`docs/PANEL_UC8276.md`](docs/PANEL_UC8276.md)).
- **Grid rewards** (off by default) — mFRR Up/Down, a fast-FCR lane +
  prequalification harness, SOC prep/LER, DP price+capacity co-optimisation,
  settlement CSV + webhook uplink
  ([`docs/GRID_REWARDS.md`](docs/GRID_REWARDS.md)).
- **History** — raw 5-minute samples and daily roll-ups kept on the box,
  charted in the web UI and exportable; imports from other systems can feed
  the learned forecasts ([`docs/HISTORY_FORMAT.md`](docs/HISTORY_FORMAT.md)).

Bus writes are **on by default** (the driver owns the bus); `--read-only`
makes a run observe only. The driver and the vendor app cannot control the
hardware at the same time (Modbus and the MCU link are single-master); a
read-only driver run can observe beside the vendor app. After a reboot the box
comes back as the driver: `lce-driver.service` is enabled and the vendor app
is disabled. Operation, safety systems (fuse guard, derating, hard limits,
dead-man) and the capability comparison against the vendor app are in
[`docs/DRIVER_OPERATION.md`](docs/DRIVER_OPERATION.md).

What is still open is listed in [`docs/ISSUES.md`](docs/ISSUES.md): a few
unvalidated gauge registers, a first full overnight run of the EV auto modes,
a stuck-pack recovery capture, and an aggregator contract / TSO-witnessed
prequalification for paid grid rewards.

## Installing it (USB takeover)

The supported route is the **USB method** in
[`docs/takeover/`](docs/takeover/README.md): it gets you SSH access, installs
the driver and hands the hardware over (`emaldo-mode driver`). How to
**persist** SSH access and **shut the vendor out** (cloud + its remote-access
tunnel) — plus the safety and reversal steps — is in
[`docs/ACCESS.md`](docs/ACCESS.md). Read it before changing anything on a live
box.

### Vendor app versions

The driver runs on every vendor app version seen in the field
(v2.31.1 … v2.36.8), and none of them block switching to the driver. Note
that the version the phone app reports is not necessarily the gateway
version: a live Danish unit examined 2026-12-21 reported 2.31.1 while running
a byte-identical **2.36.8** gateway ([`docs/FINDINGS.md`](docs/FINDINGS.md) →
"A live Danish production rootfs"). For the driver the distinction does not
matter — it runs on all of them.

## Staying connected to Emaldo's servers (optional)

The driver does not need Emaldo's servers. While those servers are still up —
and as long as Emaldo does not block it — the driver can **additionally** hold
the unit's presence there: the cloud keeps seeing an online gateway, the
official phone app keeps working, and the vendor's grid-rewards bookkeeping
keeps counting. It is **off by default** and enabled in the web UI (**Emaldo
servers** tab) with the battery's own device token from `/root/config.toml` —
no account login is needed. Linking an Emaldo account is optional and only
needed for pulling the phone app's plan table (`plan_fetch`); if linked, the
driver stores only a revocable OAuth refresh token, never the password.

Treat it as opportunistic: it can stop working the moment Emaldo changes or
closes their side, and it is meaningless once their servers disappear.
Everything the driver does locally keeps working without it. The exact
behaviour per sub-feature (presence, app reads, telemetry uplink, Emaldo-cloud
plan import) is in [`docs/DRIVER_OPERATION.md`](docs/DRIVER_OPERATION.md) →
"Emaldo cloud and Grid rewards".

## Status

Live-verified on a real unit, not only on the emulator:

| area | status |
|---|---|
| On the live unit | Modbus/CAN/meter telemetry, prices, solar forecast, planner in `optimize` mode, PWA web UI, **built-in EV charger**; bus attached, control writes enabled and live-verified |
| Control writes | FC16 setpoint writes to `0x0FD8` behind the safety gates — live-verified end to end: the optimizer's setpoint physically charges/discharges the bank ([`docs/DRIVER_OPERATION.md`](docs/DRIVER_OPERATION.md)) |
| Home Assistant | built-in publisher: retained QoS 1 discovery configs, retained availability with a last will, re-published on every reconnect |
| E-ink display | we own the panel (`display_backend=spidev`, busy-gated UC8276 driver) |
| Grid rewards / FCR | implemented (off by default, live-validated on hardware): mFRR Up/Down, fast-FCR lane + prequalification harness (gated behind `allow_fast_fcr`), SOC prep/LER, DP price+capacity co-optimisation, settlement CSV + webhook uplink — [`docs/GRID_REWARDS.md`](docs/GRID_REWARDS.md) |

The architecture decisions are recorded in
[`docs/DECISIONS.md`](docs/DECISIONS.md).

## Repository layout

```
README.md            this file
app/                 the single Rust package (binary `lce`)
  README.md            the driver + the shared runtime (telemetry, web, MQTT)
  OPERATIONS.md        operating it on a battery: install, mode switch, rollback
  deploy/              deploy.sh, install.sh, uninstall.sh, systemd units
  src/  src/web/  static/  Cargo.toml  build.rs  .cargo/
bridge/              `crates/lce-proto` — the vendor wire codec, consumed
                     by app/ as a path dependency
docs/                shared docs — index in docs/README.md
  EV_PROTOCOL.md  REGISTERS.md  DRIVER_OPERATION.md  PANEL_UC8276.md  ISSUES.md  DECISIONS.md
  PROTOCOL.md  API.md  BMTPSDK_WIRE_FORMAT.md  BLE-GATT.md  FINDINGS.md
  VENDOR-CONFIG.md  EMALDO_STATE_GATE.md  EMULATOR_BENCH.md  ACCESS.md
  NETWORK_BOOT_FAULTS.md  FACTORY_RESET_RESTORE.md  TAKEOVER_RUNBOOK.md
  RECOVERY_HARDWARE.md  RECOVERY_SERIAL.md
emulator/            shared QEMU bench (runs the stock firmware + fake cloud)
sources/             vendored build recipes for third-party sources
  u-boot/            SDP/UMS rescue bootloader (CDC-ACM console patch, configs)
scripts/             shared RE + bench helpers (pclntab, ghidra, e2e tools, …)
emaldo_re/           shared Python E2E/RE library
learn/               learning-server helper
CHANGES.md           dated changelog
LICENSE              GPL-3.0-only
```

## Shared tooling

- **Emulator bench** — [`emulator/README.md`](emulator/README.md) +
  [`docs/EMULATOR_BENCH.md`](docs/EMULATOR_BENCH.md): a QEMU ARM VM that boots
  the stock firmware against a fake cloud (DNS/DoH/API/E2E relay/BLE), used to
  test protocol work without hardware.
- **Reverse-engineering notes** — `docs/REGISTERS.md` (Modbus/CAN/MCU register
  and frame maps), `docs/PROTOCOL.md` (E2E/MSCT wire format),
  `docs/API.md` (vendor REST), `docs/EV_PROTOCOL.md` (built-in EV charger),
  `docs/FINDINGS.md` (RE findings),
  `docs/BLE-GATT.md`, `docs/VENDOR-CONFIG.md`, `docs/EMALDO_STATE_GATE.md`.
- **History, keeping it long-term and importing it** — `docs/HISTORY_FORMAT.md`
  (file layout, the raw sample and daily roll-up formats, and how to convert an
  export from another system so the learned forecasts can use it).
- **Tooling** — `scripts/` (pclntab/Ghidra/callgraph, e2e relay, ARP relay),
  `emaldo_re/` (Python E2E client + crypto), `learn/`.
- Firmware RE artifacts live **outside** this repo at
  `~/src/homeassistant/emaldo-capture/firmware`.

## What belongs in this repository

Product-wide protocol constants (e.g. the vendor's public `AppID`/`AppSecret`
used by the REST envelope — identical in every install) are fine. Anything
specific to one installation — the E2E identity (`end_id`, `end_secret`,
`chat_secret`, `group_id`), `device_id`/`home_id`, LAN/BLE MACs, home
addresses — does **not** belong in git. On a battery they live in
`/root/emaldo-local/state/` (0600); on a workstation under
`~/.config/lce/` (`EMALDO_LEARN_CREDS`). Test fixtures use
documentation address ranges only.

> ## ⚠ Safety Notice
>
> Installing the driver does not require flashing the vendor firmware, but it
> does change how the module relates to its cloud. While Emaldo's servers
> still exist, the vendor app keeps your battery registered — including
> **grid-rewards / FCR programmes that may pay you** — and keeps OTA working.
> Handing the hardware to the driver parks the vendor app; if you depend on
> paid grid rewards, read
> [`docs/DRIVER_OPERATION.md`](docs/DRIVER_OPERATION.md) ("Emaldo cloud and
> Grid rewards") and the optional cloud connection above first.
>
> The driver can run *alongside* the vendor app in read-only mode (no bus
> writes, passive CAN). That is safe to run today.
>
> Treat any change to the vendor app's environment as potentially
> unrecoverable without hardware access (UART console). The original vendor
> IoT firmware (`6102ea751f963eea.bin`, md5 `94d351b8f1857c79cd710f2f95347cf2`,
> ~31 MB, *not* in this repo) is your rollback image — back it up offline.
> License: GPL-3.0-only (see `LICENSE`).

## Credits

The people and projects behind this work are listed in
[CREDITS.md](CREDITS.md).
