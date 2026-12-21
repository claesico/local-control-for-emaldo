# Bridge role — cloud takeover inside `lce`

The bridge role keeps the **stock vendor app** (`/root/bin/app`) as the
hardware controller and pins/redirects the endpoints that app talks to (its
cloud) back to the box, so the battery runs locally while the vendor app
believes it is online. It is one role of the single `lce` binary: it
serves the vendor REST API on `:443`, the E2E relay on `:1050/:1051`, a local
DNS resolver on `:53`, a control socket on `:1052`, and the operator UI on
`:4443`.

Status: **running on the live Power Core** (unit `lce.service`,
`mode local`). The module logs in, the E2E session comes up within seconds of a
restart, the optimizer's `set_override` path works, and vendor egress is closed
with `prohibit` routes.

Start it with the bridge command words — `run` (default), `mode`, `certs`,
`config`, `lte`, `version` — see [`OPERATIONS.md`](OPERATIONS.md).

## Vendor app version compatibility

The bridge is verified with vendor app **v2.35.3** (the emulator reference)
and **v2.35.5** (the live unit). **v2.35.7 does not work in bridge mode**:
that release changed how the app reaches its gateway — `netmonitor` gained
the vendor DoH resolver `doh.emaldo.com`, which bypasses `/etc/hosts` and
the local resolver, and the HTTP/data host handling was reworked
(`initHTTPURLs`, `resolve{HTTP,Data}Host`, persisted `RemoteValue`s) —
exactly what this role's pinning relies on; see
[`../docs/FINDINGS.md`](../docs/FINDINGS.md) for the full 2.35.7 diff. The
current vendor release, **v2.36.8**, inherits that behaviour.

The driver role has no version constraint (see
[`../docs/DRIVER_OPERATION.md`](../docs/DRIVER_OPERATION.md)). Earlier user
reports — not an officially stated Emaldo policy — put Danish units on
v2.31.1 (bridge usable) and Finnish/Swedish units on v2.36.8 (driver only).
**That reading is now known to be unreliable**: the phone app's product
version and the gateway are separate namespaces, and the gateway is kept at a
forced minimum (iot 2.36.8 is "served as the minimum version, so any app that
logs in is forced onto it"). A live Danish unit examined 2026-12-21 reported
**2.31.1** in the app while running a byte-identical **2.36.8** gateway — see
[`../docs/FINDINGS.md`](../docs/FINDINGS.md) ("A live Danish production
rootfs"). Assume a hardened gateway on any box that has been online,
regardless of the app number, and check `/root/bin/app` itself before
planning a bridge install. **The bridge is therefore currently only usable
on units that still carry a ≤ v2.35.x gateway** — owners who backed the
vendor app up before the forced-minimum update and restore that copy (the
swap is unsigned MD5-only, so an older `/root/bin/app` from a backup can be
put back).

## What it preserves vs. the driver role

Because the vendor app stays alive and only its cloud is redirected, the bridge
keeps everything the vendor firmware does locally: the e-ink display,
EV/accessory handling, the app's own schedule/optimizer writes, and OTA
capability via the manifest path. It depends on the vendor app continuing to
run, and it exposes the vendor REST/E2E surface locally (protected by the
bridge CA and LAN-only binding), unlike the driver role, which speaks the buses
directly.

The bridge role has no MQTT/Home Assistant publisher of its own yet; HA is
served either by repointing the stock integration through the bridge CA (see
OPERATIONS.md) or by the driver role's MQTT discovery.

## Layout

| path | role |
|---|---|
| `app/Cargo.toml` | the one package (workspace root); binary `lce` |
| `app/src/bridge/` | bridge role: REST front, E2E relay, DNS, mode switch, operator UI (`run.rs` holds the startup order) |
| `app/src/web/` | operator UI assets (embedded) |
| `app/deploy/` | `deploy.sh`, `install.sh`, `uninstall.sh`, `lce.service`, `lce-driver.service` |
| `../bridge/crates/lce-proto/` | vendor wire protocol: REST envelopes, MSCT/E2E frames, command codecs (path dependency, no sockets, no state) |
| `OPERATIONS.md` | operating the bridge on a battery: install, mode switch, backup, troubleshooting |

## Build

Cross-build for the module (i.MX6 ULL, ARMv7), from `app/`:

```sh
rustup target add armv7-unknown-linux-gnueabihf
cargo build --release --target armv7-unknown-linux-gnueabihf
# -> target/armv7-unknown-linux-gnueabihf/release/lce
```

The target has to be given explicitly: `app/.cargo/config.toml` only carries
linker flags for the ARMv7 triple, there is no `[build] target`, so a bare
`cargo build` produces a host binary.

`app/deploy/deploy.sh <ssh-target> --install` does build + push + install in one
step (see [`OPERATIONS.md`](OPERATIONS.md)).

## Configuration (`/root/emaldo-local/config.json`)

Written by `install.sh` (sane defaults) and edited through the operator UI or
`lce config k=v`. Key fields: `mode` (`local` | `vendor`),
binds/ports (`api_bind/api_port=443`, `relay_bind/relay_port=1050`,
`util_port=1051`, `ui_port=4443`, `control_port=1052`, `dns_port=53`),
`lan_only`/`lan_cidrs`, and the managed-block switches (`pin_dns`,
`block_vendor_egress`, `lte_off`) that `mode vendor` undoes. See
`src/bridge/config.rs`.

The optional `mqtt` block (same shape as the driver's `[mqtt]` TOML section:
`broker_url`, `username`, `password`, `topic_prefix`, `ha_discovery`,
`discovery_prefix`, `unique_prefix`, `tls_insecure`) makes the bridge publish
the plant over MQTT/Home Assistant discovery from the module's E2E reports —
see [README.md](README.md) (MQTT / Home Assistant). Empty `broker_url`, the
default, publishes nothing. Only one role should publish at a time: with the
bridge publishing, `lce-driver.service` must be stopped, or both write the
same topics.

### Cost-aware control in this role

The bridge role runs the same policy engine as the driver role, but its setpoint
reaches the module through the module's own schedule commands instead of a
register. Four sections of `config.json` carry it, with the same names and shapes
as the driver's TOML sections:

| section | what it does here |
| --- | --- |
| `policy` | `enabled`, `mode` (`optimize` / `charge` / `discharge` / `idle`), `reserve_percent`, `absolute_min_percent`, charge/discharge limits, and the `[policy.optimizer]` block the planner uses |
| `control` | `writes_enabled` - dry-run by default: the table is computed, journaled as `WOULD-WRITE` and never sent; `power_scale` is unused here (no register), `watchdog_secs` is not |
| `prices` | Nordpool feed the planner plans against (`area`, `currency`, `tz_offset_secs`); a failed fetch keeps the cached days in the state dir (`prices-<AREA>-<DATE>.json`) |
| `solar` | PV forecast feed (`enabled`, latitude/longitude, strings) |

Telemetry for it comes from the module: `bridge::telem` folds the E2E reports
into `telemetry::State` every 5 s, and the engine's output is pushed by
`bridge::actuate::E2eActuator` as the 96-slot quarter-hour table (the `0x1a`
write Home Assistant uses). The table names SOC targets, not watts: `1..=100`
charge up to, `0x81..=0xFF` discharge down to `256-value`, `0x00` forced idle,
`0x80` leave it to the module. So the module's own charge/discharge limits decide
the actual current, and confirmation is directional. `optimize` needs the
module's pack report (SOC/capacity); without it the engine holds at `warming up:
no battery data yet` rather than planning against SOC 0.

`/api/status` carries the result under `optimizer` (policy state, actuator
status including `write_count` and `last_result`, price and PV inputs).

`resolv_immutable` (default on) is why the DNS pin survives: the vendor network
stack keeps a dhclient alive and dhclient rewrites `/etc/resolv.conf`, so the
bridge writes its block and locks the file with `chattr +i` rather than re-arguing
with it every couple of seconds. `mode vendor` clears the attribute and restores
the file. Hand edits to `config.json` while the bridge runs are reported in the
log - the running copy is what gets written back, so restart to pick them up.

## How the takeover works (summary)

- The module's `base_url`/`data_url` (vendor config keys, or BLE
  `set_http_host`/`set_data_host`) point at the bridge; the bridge answers
  `e2e-bmt-login` with its own relay host and the captured credentials.
- `mode local` snapshots the vendor DB, pins the vendor names in a managed
  `/etc/hosts` block, closes cellular, adds `prohibit` routes for the vendor and
  public-DNS addresses, installs the local resolver, and restarts the app so it
  re-resolves. `mode vendor` undoes all of it.
- The bridge CA goes into the system trust store so the vendor app validates the
  bridge leaf for `api.emaldo.com` and friends.
- **Vendor-side behaviours to account for** (verified in the DK rootfs,
  2026-12-21 — see [`../docs/FINDINGS.md`](../docs/FINDINGS.md)): `networks`
  (`netctl.service`) can make `/etc/resolv.conf` immutable (`chattr +i`) and
  rewrite it, so a resolver override must clear/set that flag; and it
  reachability-probes `http://api.dinsafer.com/` — if that probe fails it can
  cycle connectivity, so the bridge should answer/allow it rather than
  blackhole everything. A dormant ZeroTier hook (`get_zt_state`,
  `cloudr.RebootZerotierCmd`) exists in `networks` on both units examined;
  it is not installed, but a hardware watchdog (`watchdog.service`, ~20 s)
  holds the reset line independently of the gateway and must stay fed in any
  takeover.

Wire details: [`../docs/PROTOCOL.md`](../docs/PROTOCOL.md) (E2E/MSCT) and
[`../docs/API.md`](../docs/API.md) (REST). Operating it on a battery:
[`OPERATIONS.md`](OPERATIONS.md).
