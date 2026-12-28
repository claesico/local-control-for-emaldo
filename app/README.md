# lce (Rust) — driver first; developer bridge feature

`lce` runs on the Power Core module. The released role is the **driver**:

| role | how you start it | what it is |
|---|---|---|
| **driver** (released) | `lce driver [--config PATH]` (unit `lce-driver.service`) | this driver: Modbus/CAN/MCU/meter telemetry, TLS web UI `:4443`, MQTT/Home Assistant discovery; the vendor app and its supervisor are parked when it controls the hardware |
| **bridge** (developer-only build) | build with `cargo build --features bridge`, then `lce run --config /root/emaldo-local/config.json` (unit `lce.service`, `Before=monitor.service`) | developer/research role: the vendor front on `:443`, E2E relay `:1050/:1051`, local resolver `:53`, control socket `:1052`, operator UI `:4443`; the vendor Go app stays the hardware controller with no cloud egress. Details: [`BRIDGE.md`](BRIDGE.md), operations: [`OPERATIONS.md`](OPERATIONS.md). **Not compiled into release binaries.** |

Release builds are driver-only: the bridge modules and its command words are
behind the off-by-default `bridge` Cargo feature. With that feature enabled,
the leading word chooses the role — `run|mode|certs|config|lte|version` go to
the bridge, `driver` (or any driver flag) to the driver — before any TLS
provider is installed. Both roles share one `/root/emaldo-local/config.json`
(the driver's settings live in its `driver` sub-object), one web document, and
the `telemetry::State` model; the decision behind the single-package layout is
recorded in [`../docs/DECISIONS.md`](../docs/DECISIONS.md).

The rest of this file documents the driver role.

A lean Rust driver that replaces the vendor's Go module application
(`/root/bin/app`) as the hardware controller of an Emaldo Power Core 2.0.
Phase 1 (read-only telemetry, display, MQTT/HA, TLS web UI) is validated
on the emulator and live. Phase 2 (policy engine + control writes) is
implemented and bench-validated; **bus writes are ON by default in the driver
role** (it owns the bus) and OFF in the bridge role (the vendor app controls).
`--read-only` or `control.writes_enabled=false` turns every command into a
validated, journaled dry-run instead. No OTA; the optional Emaldo cloud /
Grid rewards integration is off by default (see
[`../docs/DRIVER_OPERATION.md`](../docs/DRIVER_OPERATION.md)); the vendor app
and identity files are untouched.

Context and constraints: register map and live-hardware operation are in
[`../docs/REGISTERS.md`](../docs/REGISTERS.md) and
[`../docs/DRIVER_OPERATION.md`](../docs/DRIVER_OPERATION.md); open problems
in [`../docs/ISSUES.md`](../docs/ISSUES.md). SSH access to the box, persisting
it, and isolating the vendor (cloud + remote tunnel), with rollback, is in
[`../docs/ACCESS.md`](../docs/ACCESS.md).

## Layout

| file | role |
|---|---|
| `src/main.rs` | wiring, CLI (`--rollback`, `--mcu-probe`, `--can-probe`, `--prices-probe`, …) |
| `src/bus.rs` | shared Modbus bus (poller + controller, single-master) |
| `src/poll.rs` | Modbus polling loop: HiSolar `0x0FA0`×43 + `0x0FAF`×18 blocks, backoff; never panics |
| `src/regs.rs` | register map constants recovered from the vendor binary (HiSolar blocks/control regs) |
| `src/modbus.rs` | Modbus RTU CRC16, fc 0x03/0x04 reads, exception/CRC/timeout, slave walk |
| `src/serial.rs` | raw tty (termios 8N1), best-effort RS485 (`TIOCSRS485`), plain-UART fallback |
| `src/rs485.rs` | read-only CH9344 discovery probe (writes nothing) |
| `src/can.rs` | passive SocketCAN listener: DIN page reassembly + BAK TLV decode |
| `src/can_poll.rs` | active CAN BMS poller (enumerate packs, poll SOC/voltages…) |
| `src/bms.rs` | BMS XOR-frame checksum + stream extractor (alt. BST ASCII path) |
| `src/mcu.rs` | `/sys/class/mcu/mcu1/*` sysfs reader (safe next to the vendor app) |
| `src/mcu_proto.rs` | housekeeping-MCU Bmtp protocol (bench-validated) |
| `src/meter.rs` | b-sensor grid/load meter on `/dev/ttyCH9344USB1` + energy counters |
| `src/prices.rs` | Nordpool day-ahead prices (keyless) + on-disk cache |
| `src/solar.rs` | Open-Meteo PV forecast (own string model) |
| `src/optimizer.rs` | deterministic cost-aware planner (prices × PV × SOC → 96×15-min slots, plus `Hold` slots that buy the measured housekeeping bleed from the grid when cheap) |
| `src/policy.rs` | policy engine (modes/reserve/limits/override/grid/watchdog) |
| `src/control.rs` | write controller: gates, journal, snapshot/rollback (FC16 setpoints) |
| `src/commands.rs` | shared REST/MQTT command dispatch |
| `src/history.rs` | segmented history: raw 5-min `history-YYYYMMDD.jsonl` (30 days default), daily roll-up kept forever; feeds the chart, learned forecasts and `GET /api/v1/history/export` |
| `src/config.rs` | the shared `/root/emaldo-local/config.json`: the bridge's keys at the top, this role's structs under `driver` (a standalone TOML is folded in once on first start, kept as `*.pre-merge`), atomic writes, masked secrets |
| `src/telemetry.rs` | state store, event ring (200), subscriber fan-out, derived load |
| `src/mqtt.rs` | MQTT 3.1.1 client (QoS 0/1, TLS, reconnect), single I/O thread |
| `src/discovery.rs` | HA discovery + state topics |
| `src/dns.rs` | tiny UDP DNS resolver (static glibc cannot use NSS) |
| `src/tls.rs` | rustls server/client config; self-signed cert auto-generated + persisted |
| `src/web.rs` + `src/history.rs` | HTTP/1.1 server: auth, REST, SSE, PWA/UI, history chart + export |
| `src/display.rs` + `src/font.rs` | e-ink `/dev/fb0` renderer: shadow-buffer diff, 8x8 font, SOC glyph, `msync` refresh |
| `src/backlight.rs` | front-panel backlight (`/sys/class/backlight/backlight-display`): brightness level, idle power-off/on; `lce backlight [N\|off\|on]` |
| `src/timectl.rs` | minimal civil-time helpers (local delivery dates for prices) |
| `src/sim.rs` | synthetic telemetry (`hardware.simulate = true`) |
| `src/ptytest.rs` | PTY end-to-end Modbus test harness (host tests) |
| `static/` | embedded web UI (no CDN): `index.html`, PWA manifest, service worker, icon |

## Build

Host prerequisites (Debian/Ubuntu):

```bash
rustup target add armv7-unknown-linux-gnueabihf
sudo apt-get install gcc-arm-linux-gnueabihf
```

```bash
cd app
cargo test                                            # unit + PTY fake-slave tests (host)
cargo build --release --target armv7-unknown-linux-gnueabihf
# -> target/armv7-unknown-linux-gnueabihf/release/local-control-for-emaldo
#    static ARMv7 ELF; driver-only, the bridge role is not compiled in

# developer/research only: include the bridge role and its tests
cargo test --release --features bridge
cargo build --release --features bridge --target armv7-unknown-linux-gnueabihf
```

The binary is fully static (glibc `crt-static`); it runs on the Debian 11
module and on the emulator guest unchanged. Hostname resolution uses the
built-in DNS client (`src/dns.rs`); static glibc's NSS is only a fallback,
so prefer IP literals for the MQTT broker.

## Run and command-line options

```bash
lce driver [--config /root/emaldo-local/config.json]   # default path shown
lce --help                                             # the same options, printed
```

Production/driver options are deliberately small:

| option | purpose |
|---|---|
| `--config PATH` | config file (default `/root/emaldo-local/config.json`) |
| `--read-only` | observe only; every write is journaled as `WOULD-WRITE` |
| `--rollback` | restore the last setpoint snapshot and exit |
| `--zero-setpoint` | write 0 to the battery setpoint(s) and exit (fail-safe) |
| `--reset-web-password` | clear the web admin password (service stopped) |
| `--help`, `--version` | usage / version |

The remaining flags are maintenance and manufacturing probes (keep the driver
stopped; they are not needed for normal operation): `lce probe
mcu|mcu-reset|can|can-reset|rs485|prices|solar|switches|state|dump|ev`,
`lce ev start|stop|probe|ac-enable|set-current N`, `lce cmd <name> [json]`,
`lce backlight [N|on|off]`, plus the legacy `--mcu-probe`, `--mcu-raw-dump`,
`--can-probe`, `--rs485-probe`, `--prices-probe`, `--solar-probe`,
`--switches-probe`, `--state-dump`, `--write-probe`, `--heat-film-test`,
`--ev-*` flags they normalise. `--grid-rewards-ui` and the bridge command
words (`run`, `mode`, `certs`, `config`, `lte`) are not part of release
binaries; bridge commands exist only in the developer build.

```bash
# read-only diagnostics (never write setpoints; safe to run while the
# vendor app owns the MCU only if the port is free):
lce --mcu-probe --mcu-port /dev/ttymxc2 [--mcu-timeout-ms N]
lce --mcu-raw-dump SECS [--mcu-port /dev/mcu1]
lce --can-probe [--can-iface can0] [--can-seconds N]
lce [--config PATH] --prices-probe
```

`--mcu-probe` sends the vendor app's read-only Bmtp set (0x1000/1001/1002/
1003/1004/1005/1006/1007/1008/1009/100A/100E/100F/1011) and reads the
HiSolar 0x0FA0×43 / 0x0FAF×18 blocks through 0x1012, then prints JSON.
It refuses `/dev/mcu1` on live: that is the kernel module's node, where every
write is sent as a LoRa packet. `--mcu-raw-dump` opens the device and prints
what arrives, on `/dev/mcu1` the received LoRa packets (it sends no user
frames). `--can-probe` passively reassembles DIN
pages and decodes the BAK battery TLV.

**Recovering a stuck battery module (`lce probe mcu-reset`):** a pack that
enumerates on CAN but never reports basic data (flagged as `stuck` by the CAN
poller) can be soft-reset through the housekeeping MCU with the vendor's
`0x000b ResetModule` (`docs/BMTPSDK_WIRE_FORMAT.md` §8b):

```bash
# INDEX: 0-based Bmtp pack index, CAN seat 1..3 -> 0..2
lce probe mcu-reset <INDEX> --mcu-port /dev/ttymxc2
# the housekeeping MCU itself ([0x00, 0x00])
lce probe mcu-reset mcu --mcu-port /dev/ttymxc2
```

It sends `[0x01, INDEX]` and waits for the empty `ResetModuleRsp` ACK (a single
`0x00` status byte is also accepted; anything else fails). It refuses to run
while the vendor app or `lce-driver.service` owns the MCU UART — stop the owner
first (`systemctl stop monitor-dog.service monitor.service`, or
`systemctl stop lce-driver.service`), run the reset, then start it again.

**Non-Bmtp seat recovery (`lce probe can-reset`):** on live sidecars where the
Bmtp server is silent (`probe mcu` times out on `0x1000–0x1012`), `mcu-reset`
cannot get an ACK. The vendor's other reset path power-cycles the cabinet seat
directly over CAN type 2 (`dinSetBatteryStatus`):

```bash
lce probe can-reset 1 2   # cabinet 1, seat 2 (1-based): OFF 5 s → ON 7 s → 7C 01 poll
```

It checks type-5 discovery first (refusing to power-cycle an absent seat),
sends `[0x00, mask]` then `[mask, mask]` (`mask = 0x80 >> (seat-1)`) to
`0x85010010`, verifies the cabinet's `[0x01]` ACKs, and polls `7C 01` to report
whether the pack actually resumed reporting (`reporting_after`). Requires
`control.writes_enabled` (honors `--read-only`) and refuses to run while the
vendor app, `/root/bin/cabinet` (`canapp`), or `lce-driver.service` is running.
Note that packs open their charge MOS on power cycle (re-closed automatically
by the driver when writes are armed), and seat power cuts can leave pack
contactors open on some hardware (`docs/BMTPSDK_WIRE_FORMAT.md` §8c).

First boot: open `https://<device-ip>:4443/`, set the admin password and
MQTT broker in the setup wizard. The TLS cert is self-generated on first
start and persisted next to the config (`web-cert.pem` / `web-key.pem`,
0600) — replace via `web.tls_cert`/`web.tls_key` if you have your own.

### Configuration (`/root/emaldo-local/config.json`, `driver` section)

Deliberately **not** `/root/config.toml` — that file belongs to the vendor
app and stays untouched. One JSON document for both roles: the bridge's keys
at the top level, this role's sections under `driver` (`device`, `mqtt`,
`web`, `hardware`, `admin`, `policy` + `policy.optimizer`, `control`,
`prices`, `solar`). The exhaustive, always-current field list is
`app/src/config.rs`.

**Comments are allowed.** `//` to end of line anywhere between values, so a
hand edit can explain itself; `//` inside a string is left alone. Comments are
ignored on read and *kept* on save: a save rewrites only the values of the
keys that role owns, byte for byte around them. A minimal live (read-only)
example:

```jsonc
{
  // one file for both roles: bridge keys here, driver's under "driver"
  "mode": "off",

  "driver": {
    "device": { "name": "Power Core" },

    "mqtt": {
      "broker_url": "",                 // mqtt://host:1883, empty = off
      "topic_prefix": "emaldo/powercore",
      "ha_discovery": true
    },

    "web": { "listen_addr": "0.0.0.0:4443",     // same port in both roles
             "http_listen_addr": "" },          // optional plain-HTTP port for the LAN
                                                // (always refuses non-LAN peers; "" = off)

    "hardware": {
      "simulate": false,                // synthetic telemetry; never on a real install
      "bus_enabled": false,             // false = no Modbus/MCU UARTs (live next to the vendor app)
      "can_poll": true,                 // active CAN BMS poller (packs are responders)
      "meter_enabled": true,            // b-sensor grid meter
      "meter_port": "/dev/ttyCH9344USB1",
      "ev_enabled": false,             // EV charger client; never tested on hardware (docs/EV_PROTOCOL.md)
      "ev_port": "/dev/ttyCH9344USB4",
      "ev_charge_mode": "manual",      // manual | pv_excess | cheapest; docs/EV_PROTOCOL.md
    },

    "prices": { "enabled": true, "area": "SE4", "currency": "EUR" },   // Nordpool, keyless
    "solar":  { "enabled": true, "latitude": 55.7, "longitude": 13.2 }, // Open-Meteo, keyless

    "policy": {
      "enabled": true,
      "mode": "optimize",               // auto | idle | charge | discharge | optimize
      "reserve_percent": 15,            // never discharge below this SOC
      "absolute_min_percent": 10,       // defended under ALL circumstances: at/below it
                                        // discharge is clamped AND the bleed is bought
                                        // from the grid (hold) so the battery stops draining.
                                        // The optimizer plans down to
                                        // max(reserve, absolute_min − reserve_margin_percent),
                                        // so keep absolute min well below the reserve.
      // charge_limit_w / discharge_limit_w are WHOLE-BANK watts; the
      // controller splits them per phase inverter (3 phases -> /3).
      "optimizer": {
        "self_consumption_w": 0,         // 0 = measure the housekeeping bleed
                                         // live; >0 = fixed override (hold slots)
        "planner": "greedy",             // "greedy" (default), "dp", "pendulum" (shipped; greedy stays default)
        "wear_eur_per_kwh": 0,           // throughput cost so DP does not cycle for pennies
        "ev_no_discharge": true,         // don't discharge the battery into the car
        "sell_from_battery": false,      // simplest battery→grid sale on/off
        "pv_routing": false,             // a 0 W self-use slot exports PV (untested on PV hardware)
        "tariff": {
          "enabled": false,              // off: import == export == spot
          "preset": "custom",            // dk | se | fi | custom (seeds defaults only)
          "import_markup_eur_kwh": 0,    // spot + this (netselskab + tax + retail)
          "import_markup_spot_share": 0, // fraction of spot added to import (0.05 = 5 %)
          "export_markup_spot_share": 0, // fraction of spot added to export revenue
          "vat_rate": 0, "vat_on_import": true,
          "export_fee_eur_kwh": 0, "export_floor_eur_kwh": 0, "vat_on_export": false,
          "hourly_grid_eur": [],         // 24 hourly values; set by the DK fetch
          "hourly_extra_eur_kwh": 0      // with hourly_grid_eur: system +
                                         // transmission tariff, elafgift, retail
        }
      },
      "override_slots": []              // 96x15min, e2e semantics (PROTOCOL.md §8)
    }
  }
}
```

### Tariffs (buy/sell prices, keyless)

- **Denmark** is the only country with an open hourly grid-tariff feed
  (Energi Data Service). With a DK price area, the Setup → Tariffs card can
  fetch it by netselskab name; it is stored as the hourly `hourly_grid_eur`
  overlay and only applies while the area stays `DK*` (it is cleared when you
  switch to another area).
- **Sweden / Finland** have no equivalent open national feed; the `se`/`fi`
  presets only pre-fill rough flat values. Enter your own netselskab/retailer
  numbers in Settings or the config file — otherwise those values are
  estimates. Spot-linked retailer markups can be entered as percentages in
  `import_markup_spot_share` / `export_markup_spot_share` (stored as fractions,
  −1..=1; export defaults to 0). Export price is `(spot * (1 + share) - fee)`
  raised to `export_floor`, with optional VAT. Tariff API writes reject blank,
  non-finite or out-of-range numbers (per-kWh amounts ±5 EUR/kWh, VAT 0..=1).
- The keyless upstreams (Energi Data Service, Nominatim, MET Norway,
  Open-Meteo) are rate-limited in the web API; repeated calls return HTTP 429
  with a `retry_after` hint.

Other `[hardware]` keys (Modbus poll, MCU, CAN listener, meter timing),
`[policy.optimizer]` and `[solar.strings]` are documented inline in
`driver/src/config.rs`. Writes are atomic (tmp + rename) with one `.bak`.
Secrets are masked in API responses (`********` round-trips as "keep
existing").

## Running next to the vendor app (live battery)

Modbus RTU is **single-master**. On the live battery the vendor app owns the
Modbus devices (CH9344 inverter/b-sensor ports) and the MCU link, so a second
bus master would collide. Two supported modes:

1. **`bus_enabled = false`** (default for live use): the driver never opens
   the Modbus/MCU UARTs. Telemetry comes from the MCU sysfs
   (`/sys/class/mcu/mcu1/*`), the passive **CAN/BMS** listener (`can0`,
   `can_listen=true`) or the **active CAN poller** (`can_poll=true`), and the
   **b-sensor** meter (`meter_enabled=true`, `/dev/ttyCH9344USB1`, which is
   quiet enough to share). Display, web, MQTT, prices, PV forecast and the
   planner all work. This is the deployed live mode.
2. **Exclusive Modbus/MCU window** (only in a controlled window, reversible):
   `systemctl stop monitor-dog.service monitor.service; pkill -x app`
   (verify `ps -C app` is empty), run `--mcu-probe` or a driver with
   `bus_enabled = true`, then
   `systemctl start monitor.service monitor-dog.service`. The driver itself
   never touches the vendor binary, its databases, or the identity files.

The vendor identity (`/root/.device_id`) is read (read-only) for a stable
device id; it is never regenerated or overwritten.

## Web API (one surface for both roles; TLS on `:4443`)

Both roles serve the same page (`src/web/index.html`) and the same routes;
a route that needs the hardware the other role owns answers 404/409 there,
never with a second URL. Session cookie `emaldo_sid`, CSRF header
`x-emaldo-local` on every POST, LAN gate `web.lan_only`/`web.lan_cidrs`
(bridge: `lan_only`/`lan_cidrs`).

| route | what | role |
|---|---|---|
| `GET /` | the UI (panes marked `data-pane=bridge|driver`) | both |
| `GET /api/v1/role` | `{role, authed, setup_required}` — unauthenticated | both |
| `POST /api/v1/setup` | first boot only: operator password | both |
| `POST /api/v1/login` | → `emaldo_sid` cookie | both |
| `GET /api/v1/status` | state with a `role` and `version` tag | both |
| `GET /api/v1/stream` | SSE state stream (15 s keepalive) | both |
| `GET /api/v1/history` | `{samples}` raw window (`history.raw_days`) | both |
| `GET /api/v1/history/export` | whole history as JSONL (raw + daily roll-up), a file download | driver |
| `GET /api/v1/events` | event ring | both |
| `GET|POST /api/v1/config` | masked config / whole-document save | both (different schema) |
| `POST /api/v1/password` | change the operator password (PBKDF2, 100k) | both |
| `POST /api/v1/role` | hand over to the other systemd unit | both |
| `POST /api/v1/walk` | read-only slave walk 1–10, 240–250 (result in `raw.slave_walk`) | driver |
| `POST /api/v1/cmd` | Phase-2 commands: `set_mode`, `set_charge_limit`, `set_discharge_limit`, `set_reserve`, `set_grid_limit`, `set_override`, `set_override_default`, `write_register` (gated), `read_register` (read-only), `rollback`, `walk` | driver |
| `/api/v1/schedule`, `/api/v1/settings/*`, `/api/v1/mode`, `/api/v1/lte`, `/api/v1/backups`, `/api/v1/restart`, `/api/v1/refresh`, `/api/v1/logs`, `/api/v1/relay` | vendor-front verb (see `BRIDGE.md`) | bridge |

All writes pass the controller gates: writable table (HiSolar
0x0FD3..0x0FF6), range, rate limits, `writes_enabled`, pre-write
snapshot, read-back verify. Journal: `writes.log` (JSON lines) next to
the config. Rollback: `POST /api/v1/cmd {"cmd":"rollback"}` or
`lce driver --rollback`.

## MQTT / Home Assistant

State topics under `<topic_prefix>/...` (`grid/net_w`,
`battery/soc_percent`, `pv/power_w`, `load/net_w`, `inverter/N/...`,
`mcu/...`, and - once the policy engine has ticked - `policy/mode`
(**retained**, and one of `auto`, `quick`, `optimal`, `idle`, `charge`,
`discharge`: the two Cost-optimizer planners are `quick` (greedy) and
`optimal` (DP), so a controller can tell when the box plans for itself),
`policy/setpoint_w`, `policy/reason`, `policy/status` (plan summary as entity
attributes), `policy/override_default`, `control/writes_enabled`,
`control/write_count`, `control/last_result`), availability
`<topic_prefix>/status`, discovery configs under
`homeassistant/sensor/<device-id>/<object>/config`. Both the availability flag
and the configs are published **retained, QoS 1**: without retain, Home
Assistant never received them (it subscribes after the publish and a non-retained
QoS 1 publish is not replayed), which is why the device used to appear in HA with
no entities. `<prefix>/status` also carries a retained last will (`offline`), so
HA marks the device unavailable if the process dies, and discovery is
re-published after **every** CONNACK — a broker or HA restart re-registers the
device without restarting the driver. Unique ids are
`<unique_prefix>:<device-id>:<object>` (`mqtt.unique_prefix`, default
`lce`); HA tombstones deleted entity ids, so the namespace is a config
value rather than a bare constant — bump it after deleting entities in the HA UI
and the entities come back. Both roles publish the same topic set: the driver
from the Modbus/CAN bus, the bridge role from the module's E2E reports
(`src/bridge/mqtt_pub.rs`), so Home Assistant does not need to know which one is
running — but only one of them should be publishing at a time.

**External control.** `<prefix>/cmd/<command>` accepts the same commands as
the REST API (`set_mode`, `set_reserve`, `set_charge_limit`,
`set_discharge_limit`, `set_grid_limit`, `set_override`, ...); the payload is
the command's JSON object (or the bare scalar for the number/select
entities). Every command answers on **`<prefix>/resp/<command>`** (QoS 1,
not retained) with `{"ok": true, "result": ...}` or `{"ok": false,
"error": ...}`. With `mqtt.command_token` set (empty by default), every
command must also carry `"token": "<secret>"` in its payload or it is
refused — an app-level gate for brokers without ACLs; with an open broker
and no token, anyone who can publish can steer the battery. For safe
external steering:

- `<prefix>/role` (retained) says which role is publishing (`driver` /
  `bridge`); the discovery device carries `sw_version`. The availability
  last will takes both offline with the publisher.
- The settings and the override table are readable at
  `<prefix>/policy/reserve_percent`, `.../charge_limit_w`,
  `.../discharge_limit_w`, `.../grid_limit_w` and `<prefix>/policy/override`
  (JSON: `slots`, `repeat`, `until`, `high`, `low`).
- `set_override` accepts an absolute deadline for a one-shot table:
  `"until": <unix>` or `"expires_in": <seconds>` (default: 24 h), so a
  table written mid-quarter cannot re-run that quarter tomorrow when the
  controller is gone.
- Clearing the table (`"slots": []`) in `auto` mode also writes one gated
  0 W setpoint, so a clear is a safe hand-back, not "last slot keeps
  running". The same applies when a one-shot table expires: past `until`,
  in `auto` with `override_default = 0x80`, the engine writes the same gated
  0 W so the last slot's setpoint does not keep running.
- `override_default` (`<prefix>/policy/override_default`, set with
  `set_override_default` or `set_override`'s `"default"` field) chooses what an
  **empty** table or a **`0x80`** quarter means in `auto` mode: `0x80` = idle
  (hands-off, default) or `101` = cover the house. A controller can therefore
  hand back to "cover the house" with `override_default = 101` instead of
  writing a daily 96×101 table.
- Slot value **101** is a local extension (outside the vendor's
  1..=100/129..=255 space): "cover the house" — the setpoint targets the
  *house's own demand*, `battery.power_w − grid.net_w` (grid net already
  includes the battery, so using it directly made the loop oscillate), i.e.
  discharge what the house imports and store a PV surplus.
- `set_override` that only extends `until` (identical table/repeat/high/low/
  default) is applied in RAM only — no config save — so frequent renewals do
  not rewrite the config file every few minutes.
- Every reply echoes an optional correlation id: send `"id": ...` with a
  command and the `resp/<command>` payload carries it back as `"id"`, so a
  controller can match a reply to its own request.
- Slot indices follow local wall-clock quarters (`localtime`, the same
  clock Home Assistant schedules use): on DST days the skipped hour's slots
  do not run and the repeated hour's slots run twice.

## Emulator bench

The driver is validated on the emulator guest with:

- `emulator/fake_modbus_slave.py` — pty-backed fake Modbus slave
  (static pattern) and `emulator/fake_inverter_stateful.py` (stateful HiSolar model: 0x0FA0/0x0FAF blocks, writable 0x0FD3..0x0FF6, SOC integration)
- `emulator/fake_mqtt_broker.py` — minimal MQTT sink that logs publishes
- `emulator/drvprobe.py` — web API probe (setup/login/state/events/walk/SSE)

Deploy: `scp` the ARMv7 binary + scripts to `root@127.0.0.1:/sandbox/`
(port 10022), point `hardware.serial_port` at the fake slave's pty symlink
and `hardware.framebuffer` at a scratch 15001-byte file (never the vendor
app's `/dev/fb0`), then run. See `../docs/EMULATOR_BENCH.md` for the bench
rules (single vendor-app instance, containment, etc.) — the driver does not
interfere with them.

## Live-hardware status (2026-11-25)

**Read-only on the live battery** (`bus_enabled=false`, writes dry-run,
passive CAN), serving the PWA web UI on `:4443`. Validated live:

- **CAN/BMS** — active BMS polling of the 3 packs (`hardware.can_poll`) gives
  SOC, cell voltages, pack voltage/current, temps, cycles, health. Live:
  3 packs, 16 cells, 3.26 V cells, 52.3 V, −6…−8 A, SOC 56/75/67 %,
  15–27 °C, 317–365 cycles, 98–100 % health.
- **b-sensor grid meter** (`/dev/ttyCH9344USB1`) — grid power, and load
  derived as `load = PV + grid − battery_charge` on every CAN/grid update.
- **Nordpool** day-ahead prices (keyless) and **Open-Meteo** PV forecast.
- **On-box planner/optimizer** (mode `optimize`) over 96×15-min slots.
- **MQTT / HA discovery** (code complete; broker off by default).

**Writes (FC16 setpoints)** pass the controller gates and are **live-verified
end to end**: optimizer setpoint → `0x0FD8` on all three inverters → the
battery physically charges/discharges (`../docs/DRIVER_OPERATION.md`).

**E-ink display**: userspace UC8276 backend (`display_backend=spidev`) with
busy-gated submissions, live on the unit (`../docs/PANEL_UC8276.md`).
**Backlight**: the panel's front light (pwm-backlight, `backlight-display`) is
set to `hardware.display_brightness` (0-100, default 50) and switched off after
`display_backlight_timeout_secs` idle (default 60 s, 0 = always on), back on the
moment the screen has something new — both settings live in Settings; verified
live (level and on/off via the class files).

The housekeeping MCU (`/dev/mcu1`) Bmtp read set is recovered and
bench-validated, but its inverter telemetry is silent on this unit; the live
inverter path is Modbus RTU on the CH9344 ports (see
`../docs/REGISTERS.md`). Restore-after-window:
`systemctl start monitor.service monitor-dog.service`.

## Limitations / known unknowns

- **Register block addresses are binary-verified** (HiSolar 0x0FA0/0x0FAF) and
  the gauge fields (battery V/A/W, setpoint echo, frequency, keep-on output)
  are validated against live windows; a few fields remain unmapped
  (checklist in `../docs/REGISTERS.md`). There is no PV hardware on this
  unit's inverters — grid truth is the b-sensor; the Open-Meteo forecast
  feeds the planner only.
- Cabinet / b-sensor / EV-gun slave ids: inverter and b-sensor are slave 1;
  the EV gun is slave 1 as well but answers only its own compact frames with
  the checksum's bytes reversed, so the standard slave walk does not reach it
  (`docs/EV_PROTOCOL.md`).
- RS485 vs plain UART on the service port is untested (dongle decides);
  `TIOCSRS485` is best-effort. On the CH9344 ports it does nothing: that
  driver (V2.0) has no such ioctl, the chip handles the direction itself.
- History is local only: raw 5-minute samples for `history.raw_days` (default
  30), then one roll-up line per day kept for `history.rollup_days` (0 =
  forever, a year is a few hundred KiB). See `docs/HISTORY_FORMAT.md` for the
  format and for importing data from another system. MQTT retain + HA history
  remain the way to share it further, if you choose to.
