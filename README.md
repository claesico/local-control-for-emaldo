# Local control for Emaldo

**Unofficial community project — not endorsed by or affiliated with Emaldo.
Emaldo is a registered trademark of Dinsafer Innovation Co., Ltd.**

The Emaldo **Power Core** is a home battery (i.MX6 ULL IoT module, Debian 11,
vendor app v2.35.x, ~236 MiB RAM) whose IoT module normally depends on
Emaldo's cloud for everything: telemetry, schedules, price optimisation, OTA.
When the vendor cloud goes away (the company's bankruptcy is the working
assumption), a stock unit becomes an unmanaged battery.

This repository ("Local control for Emaldo") is a community effort to keep
Power Core batteries **fully local**. One Rust binary, `lce`
(`local-control-for-emaldo`), does the work in one of **two
roles** — it either keeps the vendor app and takes over its cloud, or it
replaces the vendor app on the buses (telemetry, cost-optimal planning, Home
Assistant, e-ink display and the **built-in EV charger**) — plus shared
reverse-engineering and test bench tooling. The roles differ in what they keep
and what they give up.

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

## One binary, two roles

The two approaches are **one Rust package** (`app/`, binary
`lce`) with two roles selected by the leading command word:

| role | command | what it does |
|---|---|---|
| **bridge** | `lce run --config /root/emaldo-local/config.json` | keeps the **stock vendor app** as hardware controller and intercepts its cloud: vendor REST on `:443`, E2E relay `:1050/:1051`, local resolver `:53`, control socket `:1052`, operator UI `:4443`; `mode local` pins the vendor names in a managed `/etc/hosts` block, adds `prohibit` routes for vendor + public-DNS addresses, closes cellular; `mode vendor` undoes all of it. Details: [`app/BRIDGE.md`](app/BRIDGE.md), operations: [`app/OPERATIONS.md`](app/OPERATIONS.md) |
| **driver** | `lce driver --config /root/emaldo-local/config.json` | becomes the hardware controller itself: Modbus inverter, CAN BMS, b-sensor grid meter, MCU link, **built-in EV charger**, Nordpool prices + Open-Meteo PV forecast, on-box planner, web UI on `:4443`, MQTT/Home Assistant discovery. Bus writes are **on by default**; `--read-only` makes a run observe only |

Both roles ship in one artifact (`/root/emaldo-local/lce`) as two systemd
units. They are not designed to drive the same bus at once, so a box runs one
of them as the controller:

- **driver-led** (our current live unit): `lce-driver.service` owns the buses
  with control writes **on** — telemetry, planner, Home Assistant and the
  built-in EV charger; the vendor app is stopped.
- **vendor + bridge** (the stock-arrangement fallback): `lce.service` runs in
  front of the vendor app (`Before=monitor.service`, so it listens before the
  app dials), and `lce-driver.service` may run *read-only* beside it for
  telemetry. Bridge RSS 3.8 MB, driver RSS 3.1 MB.

### Vendor app version compatibility

- **bridge** — works with vendor app versions up to the **v2.35.x line**
  (v2.35.3 on the emulator, v2.35.5 on the live unit). **v2.35.7 does not
  work in bridge mode**: that release changed how the app reaches its
  gateway — a vendor-run DoH resolver bypasses `/etc/hosts` and the local
  resolver, and the HTTP/data host handling was reworked — which defeats
  exactly the pins the bridge installs (see
  [`docs/FINDINGS.md`](docs/FINDINGS.md) for the 2.35.7 diff). The current
  vendor release, **v2.36.8**, inherits that behaviour.
- **driver** — runs on all of these versions, and none of them block
  switching to the driver (`emaldo-mode driver`).

Which version a box carries is **not** an officially stated Emaldo policy;
this assessment comes from user feedback: batteries in **Denmark** report
**v2.31.1** in the phone app, while batteries in **Finland and Sweden** have
been upgraded — without their owners' consent — to **v2.36.8**. **But the
app-reported version is not the gateway version**: iot 2.36.8 is served as a
forced minimum — any app that logs in gets it swapped in place, without the
product release advancing. A live Danish unit examined 2026-12-21 reported
2.31.1 while running a byte-identical **2.36.8** gateway
([`docs/FINDINGS.md`](docs/FINDINGS.md) → "A live Danish production rootfs").
The consequence: **the bridge is currently only usable on boxes that still
carry a ≤ v2.35.x gateway** — in practice, owners who took a backup of the
vendor app before the forced update and restore that copy (the gateway swap
is unsigned, so a backed-up older `/root/bin/app` can be put back). Every
box that has been online with the vendor cloud otherwise runs the hardened
2.36.8 gateway regardless of what the app reports — **plan on the driver for
those**, and if a bridge install is still attempted, check `/root/bin/app`
itself, not the app version. A box that is still online with the vendor
cloud can also be OTA-moved off a bridge-compatible gateway at any time.

## Access & isolation

How to get **SSH access** to a Power Core module, **persist** it, and **shut
the vendor out** (cloud + its remote-access tunnel) — plus the safety and
reversal steps — is in [`docs/ACCESS.md`](docs/ACCESS.md). Read it before
changing anything on a live box.

### Status 

| | bridge role | driver role |
|---|---|---|
| On the live unit | **yes** — `mode local`: module logs in, E2E session live seconds after a restart, vendor egress closed (8 `prohibit` routes), cellular closed, operator UI with PBKDF2 + cookie session + CSRF header + LAN gate | **yes** — Modbus/CAN/meter telemetry, prices, solar forecast, planner in `optimize` mode, PWA UI, **built-in EV charger**; bus attached, control writes enabled and live-verified |
| Control writes | through the vendor app's own E2E commands (`0x1a` override write proven end-to-end in the emulator; the HA optimizer uses this path) | FC16 setpoint writes to `0x0FD8` behind the gates — live-verified end to end: the optimizer's setpoint physically charges/discharges the bank ([`docs/DRIVER_OPERATION.md`](docs/DRIVER_OPERATION.md)) |
| Home Assistant | no publisher of its own; the stock HA integration is repointed at the bridge through the bridge CA | built-in publisher: retained QoS 1 discovery configs, retained availability with a last will, re-published on every reconnect |
| Depends on the vendor app | yes | no (it parks the vendor app when it controls the hardware) |
| Vendor app version | up to the **v2.35.x line** (v2.35.5 verified) — v2.35.7 changed how the app reaches its gateway and breaks the bridge (v2.36.8 inherits that) | none — runs on every version seen (v2.31.1 … v2.36.8) |
| E-ink display | vendor app drives it | we own the panel (`display_backend=spidev`, busy-gated UC8276 driver, live on the unit) |
| Grid rewards / FCR | vendor app's own path preserved (needs vendor cloud for schedules) | **Implemented** (off by default, live-validated on hardware): mFRR Up/Down, fast-FCR lane + prequalification harness (gated behind `allow_fast_fcr`), SOC prep/LER, DP price+capacity co-optimisation, settlement CSV + webhook uplink — [`docs/GRID_REWARDS.md`](docs/GRID_REWARDS.md) |

They are not designed to drive the same bus at the same time (Modbus and the MCU
link are single-master): the driver's read-only mode coexists with the vendor
app, a full driver takeover and the bridge are mutually exclusive.

### Driver versus vendor app + bridge

"Vendor + bridge" is the stock arrangement: the vendor app owns the hardware and
the bridge stands in front of its cloud path, serving the REST/e2e API that the
Home Assistant integration speaks. Handing the hardware to the driver is
described in [`docs/DRIVER_OPERATION.md`](docs/DRIVER_OPERATION.md).

| Capability | Driver role | Vendor app + bridge |
|---|---|---|
| Per-pack SOC, current, 16 cell voltages, 6 temperatures, health, cycles | **yes** — read from the BMS broadcast on `can0` | summary only, on its own display |
| Grid and PV power | **yes** — B-Sensor over `/dev/ttyCH9344USB1`, needs `meter_enabled` (off by default on the live unit) | yes |
| Built-in EV charger | **yes** — start/stop/current over the gun's serial link (`/dev/ttyCH9344USB4`), main-fuse limiting, PV-excess / cheapest-hours / manual modes, web tab + MQTT; the gun is powered by the inverter AC output (`0x0FD3=1`), enabled automatically on wake ([`docs/EV_PROTOCOL.md`](docs/EV_PROTOCOL.md)) | the vendor app has its own (cloud-commanded) charger path |
| External OCPP car charger | **yes — live-tested start-to-finish (2026-12-21)** — OCPP 1.6J central system on `:8887` for a LAN wallbox (Zaptec Go/Go 2/Pro), validated on an overnight scheduled charge of a Volvo EX40 from ~60 % to 100 %: remote start/stop, per-phase current profiles, per-phase main-fuse cap with 0 A pause-instead-of-stop (falling back to stop if a 0 A pause is ignored), stalled-session recovery, front- or behind-the-meter wiring, manual / PV-excess / cheapest-hours / scheduled / direct modes, finished-session hold for preheating, dual-charger exclusion, web tab + MQTT ([`docs/EV_CHARGER.md`](docs/EV_CHARGER.md)) | not used by the vendor app |
| Load power | derived (`pv + grid − battery`) | yes |
| E-ink display | **yes** — userspace UC8276 backend (`display_backend=spidev`), busy-gated diffs + periodic full refreshes, live on the unit ([`docs/PANEL_UC8276.md`](docs/PANEL_UC8276.md)) | correct, vendor-rendered |
| MQTT + HA discovery | **yes** — retained QoS 1 discovery, retained availability with a last will, re-published on every CONNECT; sensors **and** controls (`number`/`select` writing to `cmd/#`) | bridge publishes; no controls |
| Setpoints (`set_mode`, reserve, charge/discharge, grid limit) | command handlers exist, exposed over MQTT and REST; the service-path FC16 write is **live-proven** (`written+verified` on all three inverters, battery follows physically) | through the vendor app's own E2E commands (`0x1a` override proven; the HA optimizer uses this) |
| HA-native REST/e2e API (`/bmt/*`) | **no** | **yes** — what the Emaldo integration needs |
| Internal optimizer (`policy::Engine`) | **yes** — runs in both roles; in the driver it writes Modbus registers through `RegisterActuator`, which is what it was written for | runs, but actuates through `E2eActuator` (`set_override`) |
| HA-side optimizer (automations using the integration) | **no** — it speaks the bridge's REST/e2e surface | **yes** |
| Vendor cloud egress | closed (8 `prohibit` routes) | closed by the bridge's pins |
| Cellular fallback | closeable (`lte off`) | closeable |
| Starts itself after a reboot | **yes** — `lce-driver.service` is `enabled`, so the box comes back as the driver (the vendor app is disabled). This is how our live unit is installed; the opposite (`lce-driver` disabled, vendor+bridge enabled) is the fallback arrangement | yes (the vendor app + bridge units are enabled) |

The driver is the stronger **observer**: it reads the battery from CAN, the
meter from the B-Sensor, and publishes everything to Home Assistant directly,
with no vendor process involved. It also runs the internal optimizer, which was
written for this mode and actuates by writing Modbus registers.

What it lacks is the **bridge's** surface, not an optimizer: the REST/e2e API
that the stock Home Assistant integration speaks, and therefore `set_override`.
So an automation in HA that steers the battery through that integration needs
the bridge; the driver's own planner does not — its register writes land,
verify, and move real power (charge/discharge cycles observed at the packs;
`docs/REGISTERS.md`). What remains open is listed in
[`docs/ISSUES.md`](docs/ISSUES.md): a few unvalidated gauge registers, a
first full overnight run of the EV auto modes, a stuck-pack recovery capture,
and an aggregator contract / TSO-witnessed prequalification for paid grid
rewards.

The architecture decisions (why one binary with two roles, etc.) are
recorded in [`docs/DECISIONS.md`](docs/DECISIONS.md).

## Repository layout

```
README.md            this file
app/                 the single Rust package (binary `lce`, two roles)
  README.md            driver role + the shared runtime (telemetry, web, MQTT)
  BRIDGE.md            bridge role design
  OPERATIONS.md        operating it on a battery: install, mode switch, rollback
  deploy/              deploy.sh, install.sh, uninstall.sh, lce.service
  src/  src/bridge/  src/web/  static/  Cargo.toml  build.rs  .cargo/
bridge/              now only `crates/lce-proto` (vendor wire codec), consumed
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
  the stock firmware against a fake cloud (DNS/DoH/API/E2E relay/BLE), used by
  both approaches to test protocol work without hardware.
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
> Neither approach *requires* flashing the vendor firmware, but both change
> how the module reaches its cloud. While Emaldo's servers still exist, the
> vendor app keeps your battery registered — including **grid-rewards / FCR
> programmes that may pay you** — and keeps OTA working. Changing its
> endpoints can cost you that and can brick remote manageability.
>
> - The **driver** role can run *alongside* the vendor app in read-only mode
>   (no bus writes, passive CAN). That is safe to run today.
> - The **bridge** role deliberately redirects the vendor app's cloud. It works
>   and is reversible in one command (`lce mode vendor`), but it
>   rewrites `/etc/hosts`, routes and the resolver — read
>   [`app/OPERATIONS.md`](app/OPERATIONS.md) before doing it on a live box.
>
> Treat any change to the vendor app's environment as potentially
> unrecoverable without hardware access (UART console). The original vendor
> IoT firmware (`6102ea751f963eea.bin`, md5 `94d351b8f1857c79cd710f2f95347cf2`,
> ~31 MB, *not* in this repo) is your rollback image — back it up offline.
> License: GPL-3.0-only (see `LICENSE`).

## Credits

The people and projects behind this work are listed in
[CREDITS.md](CREDITS.md).
