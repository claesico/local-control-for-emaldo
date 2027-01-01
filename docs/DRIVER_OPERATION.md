# Running the driver: what to stop, and what it can do

The driver and the vendor stack cannot share the hardware. This records the
conflict, the exact sequence for handing the machine over, and an honest
comparison of what each side can do.

## The rule: one owner at a time

`/dev/mcu1` is a single char device, and `can0` is polled by whoever holds the
bus. Two claimants run the module the same way, so they cannot coexist:

| Claimant | Units | Owns |
|---|---|---|
| vendor stack | `monitor.service`, `monitor-dog.service` (`/root/bin/app`) | MCU, CAN, display, cloud |
| our driver | `lce-driver.service` | MCU, CAN, display, MQTT |
| our bridge (developer build only) | `lce.service` | vendor REST/e2e front, DNS, web UI. **No hardware.** Not in release binaries. |

`lce-driver.service` declares `Conflicts=lce.service
monitor.service`, so starting it stops the other two automatically. That is
intended, but do not rely on it: `monitor-dog` has `Restart=always`, so if it is
still active it resurrects `/root/bin/app` within 10 s and the two processes
then fight over the device.

**Stop the supervisor first, then the app. Never the other way round.**

## Switching to the driver

    emaldo-mode driver

(on the box; `/usr/local/bin/emaldo-mode` stops the vendor side in the
right order, disables it at boot, and enables + starts the driver). The
manual sequence it replaces:

    systemctl stop  monitor-dog      # must be first: Restart=always
    systemctl stop  monitor          # stops the vendor app
    systemctl stop  lce     # stops the bridge (ports 443, 1050/1051)
    pkill -x app                     # any orphan the supervisor left behind
    systemctl start lce-driver

Verify:

    systemctl is-active lce-driver          # active
    pgrep -x app                                    # nothing
    pgrep -f "lce run"                     # nothing: bridge is down
    timeout 4 candump can0 | wc -l                  # >0 once can_poll is on

No vendor app version blocks this switch: the driver runs on every version
seen in the field (v2.31.1 through v2.36.8) and none of them prevent
switching to the driver. The version constraint is on the **bridge** role,
not here — see
[`../app/BRIDGE.md`](../app/BRIDGE.md#vendor-app-version-compatibility).

## Switching back to the vendor stack

> **If you ran `vendor-lockout.sh apply` (takeover Step 5a), vendor executables
> were deleted.** `emaldo-mode vendor`, `lce mode vendor` and plain
> `systemctl start monitor` cannot work until vendor files and config are
> restored from backup. Follow [takeover/INSTALL.md Step 7 Case B](takeover/INSTALL.md#step-7--how-to-switch-back-to-the-vendor-app-reversal)
> (`vendor-lockout.sh restore --from … --yes --archive …`) first.

If lockout was **not** run and `/root/bin/app` and the monitor units still exist:

1. **Stop and disable `lce-driver` first** (`systemctl disable --now lce-driver`).
   It runs `--zero-setpoint` on stop (`TimeoutStopSec=120`) so no nonzero
   setpoint stays latched. Never run `lce mode vendor` or `emaldo-mode vendor`
   while `lce-driver` is still active: those paths restart `monitor` units, and
   `lce-driver`'s `Conflicts=` would stop the driver mid-conflict.
2. Choose the target: pure stock vendor (keep `lce.service` disabled and remove
   bridge local-mode `/etc/hosts`/`/root/config.toml`/DNS pins deliberately), or
   vendor + bridge local mode (start `lce.service` bridge first so it holds
   ports 443/1050/1051 before vendor app login).

Pure stock vendor manual sequence after `lce-driver` is stopped/disabled:

    systemctl enable  monitor.service monitor-dog.service
    systemctl reset-failed monitor.service monitor-dog.service 2>/dev/null || true
    systemctl start   monitor.service          # app first ...
    systemctl start   monitor-dog.service      # ... then chain loader

On units with a hand-installed `/usr/local/bin/emaldo-mode` script, `emaldo-mode
status` prints the enabled/active state of the units (`emaldo-mode` itself is
not shipped in this repo's bundles).

`monitor-dog` is a chain loader: it re-reads `monitor` each cycle, so starting
`monitor` before `monitor-dog` avoids a race where the dog sees a dead chain.

## What must be stopped, in order

| Order | Unit | Why |
|---|---|---|
| 1 | `monitor-dog.service` | `Restart=always` resurrects the app within 10 s |
| 2 | `monitor.service` | supervises `/root/bin/app`, the MCU owner |
| 3 | `lce.service` | the bridge holds 443/1050/1051 and the web port 4443 |

The driver binds 4443 as well. If the bridge is left running the driver exits
with `web: bind 0.0.0.0:4443: Address already in use`, which looks like a crash
but is a port conflict.

## Boot behaviour

Enabled at boot: `emaldo-access`, `lce-driver`. The vendor
stack (`lce`, `monitor`, `monitor-dog`) is disabled; a reboot keeps the
driver in control. The driver comes up active from cold and re-asserts
`write max_power=0 … verified on 3 inverter(s)` on start. Flipping the
default is `emaldo-mode driver|vendor` on the box (rationale in
`DECISIONS.md` D4/D6). Recovery if the driver ever wedges at boot: the
box stays reachable via the bootp path regardless of which stack owns the
hardware. (The vendor-reset binaries are also renamed — see below — so
`emaldo-mode vendor` needs them restored first.)

## The IoT button: factory reset removed, reused for EV charging

The front-panel **IoT button** is a plain GPIO: **`gpiochip0` line 27**
(gpiochip0 base 0, so sysfs GPIO 27), active-high, idle low, pressed
high. It is *not* a Linux input device (the only `event0` key is
`KEY_POWER`) and it is *not* the Din IO-status the kernel driver consumes
— the vendor `monitor` read it with `github.com/warthog618/go-gpiocdev`
(libgpiod) on the same line. `gpioget gpiochip0 27` reads it fine
(verified live), so it is reachable from userspace exactly
like that.

The vendor **`/root/bin/monitor`** ("IoT Monitor Service", `btnservice`)
turned a **long press into a factory reset** that deletes state and the
hardware-control paths. On a box we have installed that is a foot-gun,
so the reset path was removed (reversibly):

    # units moved out of /etc (systemd can no longer start them)
    /root/emaldo-local/backups/vendor-disabled/monitor.service
    /root/emaldo-local/backups/vendor-disabled/monitor-dog.service
    # binaries renamed
    /root/bin/monitor.disabled
    /root/bin/monitor-dog.disabled

`systemctl status monitor` now says "unit not found". Our driver holds
its own `/dev/mcu1` gate fd, so nothing we need relied on `monitor`.
The `Conflicts=`/`Before=monitor.service` lines in our units are harmless
with the unit absent. To restore the vendor stack, move the two unit
files back into `/etc/systemd/system/`, rename the binaries back to
`monitor`/`monitor-dog`, `systemctl daemon-reload`, then `emaldo-mode
vendor` (or `systemctl start monitor.service` then `monitor-dog.service` after
stopping `lce-driver` first).

> **Warning (issue #88): that old `.disabled` / unit-move workaround is not
> protection against vendor package updates, and unit removal can trip
> `/etc/rc.local`.** `iot-v2-monitor` package maintainer scripts recreate the
> unit files and binaries and re-enable both units. And on firmware whose
> `/etc/rc.local` has a monitor fallback testing `-f` on a unit file path,
> removing or `/dev/null`-masking that unit file makes `test -f` false — so
> `rc.local` can start vendor monitor **directly outside systemd** (bypassing
> `lce-driver`'s `Conflicts=` and fighting over `/dev/mcu1`, CAN and GPIO 27,
> where long-press factory-reset collides with our EV-hold button). Do not rely
> on unit moves or `/dev/null` symlinks. Use the tested
> [`vendor-lockout.sh`](takeover/INSTALL.md#step-5a-vendor-lockout-and-debian-apt-sources)
> flow, which deletes the vendor binaries and surgically neutralizes direct
> vendor monitor/app command lines in `rc.local` (`sh -n` checked, `insmod
> mcu_driver.ko` preserved) while keeping `lce-driver` running.

**Reuse for the EV charger.** Because line 27 is free and readable, the
driver now listens on it (`app/src/iot_button.rs`, sysfs + `poll(2)`):
holding the button for `hardware.ev_iot_hold_s` (default 1 s) starts an
EV charging session (manual), the same as pressing Start in the web UI;
shorter taps are ignored. Off by default (`hardware.ev_iot_button =
"off"`); set it to `"charge"` on the **EV charging** tab of the web UI.

## Configuration the driver needs

`hardware.*` and `mqtt.*` are read from the **`driver` sub-object** of
`/root/emaldo-local/config.json`, not the top level. `driver_table()` in
`app/src/config.rs` falls back to the whole document when no `driver` key
exists, but on this unit the object exists, so the values must be nested:

    "driver": {
      "hardware": { "can_poll": true, "can_listen": true, "mcu_protocol": false, ... },
      "mqtt":     { "broker_url": "mqtt://<broker>:1883", ... }
    }

A top-level `hardware` block is ignored by the driver role: a config
with only top-level keys silently leaves MCU polling (and everything
else in that block) off.

## Remote logging (OpenTelemetry)

Every event the driver logs (the lines of `driver-stderr.log` and the web
UI's Events) can also be shipped to an OpenTelemetry collector over OTLP,
which adds what the local log lacks: timestamps, and search by level and
subsystem from anywhere. Any OpenTelemetry Collector works, as do the
backends that take OTLP directly (SigNoz, Grafana Alloy/Loki, Elastic, ...).
A self-hosted SigNoz (community edition, free) is a single Docker Compose
stack. Off by default; set it in the `driver` sub-object of `config.json`:

    "driver": {
      "logging": {
        "otlp_url": "http://collector.lan:4318",
        "otlp_headers": "Authorization=Basic <base64>",
        "otlp_resource_attributes": "deployment.environment=home",
        "otlp_min_level": "info"
      }
    }

- `otlp_url`: the collector's base URL (`http://` or `https://`, port,
  optional sub-path); logs go to `<otlp_url>/v1/logs` as OTLP/HTTP with JSON
  encoding. Empty = off.
- `otlp_headers`: extra request headers as `k=v,k2=v2`, the same form as
  `OTEL_EXPORTER_OTLP_HEADERS` (an `Authorization` header, an ingestion key).
  The config API masks the whole value.
- `otlp_resource_attributes`: resource attributes as `k=v,...`, added to the
  built-in `service.name = emaldo-lce`, `service.version` and `host.name`
  (the device name); a key given here replaces the built-in one.
- `otlp_min_level`: lowest level shipped: `debug`, `info` (default), `warn`
  or `error`.

The settings are re-read continuously, so a change takes effect without a
restart. Each log record has the time, `severityNumber`/`severityText`
(INFO 9, WARN 13, ERROR 17), the body `[source] message` (the same text as
the local log) and a `source` attribute (`control`, `sleep`, `can`, ...). In
SigNoz, filter on `service.name = emaldo-lce` and `source`.

Shipping never holds up the driver: `emit` is a non-blocking send into a
bounded queue (2000 lines); batches go out every 3 s or at 500 lines, and
while the collector is unreachable up to 5000 lines are kept and retried with
a backoff of 5 s doubling to 5 min, the oldest dropped first. A failed post
is reported once in the local log (`warn [otlp] post to … failed`) and again
when shipping resumes. Lines printed directly rather than through
`add_event` (the startup banner, `ev:`, `can listener:`) stay local only.

## Emaldo cloud and Grid rewards (one opt-in switch, off by default)

`app/src/vendor_cloud/` can hold the unit's presence at the **official
Emaldo servers** while the driver owns the hardware: the cloud keeps seeing
an online gateway, which is what the vendor's grid-rewards bookkeeping keys
on, and the official phone app treats the unit as reachable. It exists for
reward/participation reasons only — and it is meaningless if the vendor
cloud disappears, so it is built as a removable seam (like the Grid rewards
folder): delete `app/src/vendor_cloud/` plus the
`[vendor_cloud] seam`-marked lines in `main.rs`, `config.rs` and
`https.rs` and nothing else changes.

**One switch for both features.** Grid rewards and the vendor-cloud leg share
one setting, `driver.vendor_cloud.enabled` (default **false**). There is no
separate `gridrewards.enabled`, `gridrewards.ui_enabled`, CLI flag or env
override; the Grid rewards tab is shown exactly while this switch is on. The
web UI exposes it on the **Emaldo servers** tab (which also holds Grid
rewards) and works on the battery's own device token — **no account sign-in
required**. A plain **"Connect to Emaldo's servers"** checkbox for the same
switch also sits under **Base information → Integrations → Emaldo cloud**
(**off by default**; while unticked, E2E, MQTT watch, metrics and plan fetch
are all idle and send nothing to Emaldo).

- Press **Enable** (`POST /api/v1/emaldo/enable`). The driver reads `cloud_token`
  and `home_id` from the gateway's `/root/config.toml` (or the `vendor_cloud`
  config overrides) and sets `vendor_cloud.enabled`, `metrics` and
  **`vendor_cloud.mqtt_watch`** (the MQTT command watch on `iot/<id>/down/cmd`)
  on; `plan_fetch` is set to whether a UAC account is linked (off when none is).
  Plan and override capture on that watch stay passive: executing vendor
  schedule commands still requires `vendor_cloud.commands.control = true`
  (default off), plus `gridrewards.allow_fast_fcr = true` (default off) for fast
  FCR actuation. Daily planning
  stays on the configured planner (e.g. Pendulum), which uses `lce`'s own price
  data. Enabling without device identity and without a linked account is refused
  (400). Enabling through the config API is likewise accepted once a device
  identity or linked account is present.
- **Optional account link** (**Emaldo servers** tab → *Optional: link an Emaldo
  account*, `POST /api/v1/emaldo/connect` with **email and password**): the
  driver signs in through Emaldo's UAC endpoint
  (`/api/v1/auth/login-protected`), stores only the revocable OAuth refresh
  token in the 0600 state file `<state_dir>/vendor_cloud_uac.json`, and sets
  `vendor_cloud.enabled`, `plan_fetch` and `metrics` on together. This is only
  needed for the phone app's plan table (`plan_fetch`). The password is never
  stored or logged. **Use a separate Emaldo account from the one in the phone
  app**, invited to the same home: Emaldo allows one active app session per
  account, so the same account would log the phone app out; the invited-member
  account has been verified to fetch the plan.
- **Disable** turns the feature off without deleting the refresh token, so
  enabling again after an account link does not ask for the password a second
  time.

**What it does, in order of aggressiveness (all behind
`driver.vendor_cloud.enabled`, default false):**

- **Presence** (always, when enabled): gateway login (`e2e-bmt-login`),
  presence beacon (`iot-online`), relay keepalive (`alive`/`heartbeat`/
  `wake` every 7 s).
- **Diagnostics reads** (`vendor_cloud.commands.diagnostics`, default on):
  battery, cabinet, inverter, power-flow and override/reserve/reward state
  reads are answered **from the driver's own telemetry**, in the vendor's
  wire format; the power flow is also pushed periodically (`push_secs`)
  so the official app shows live values. The app's polling reads for
  global/view exceptions, inverter input/output, link signal, advance info,
  chip status, EV advance status, `get_mode_v2`, PV preference and feature
  flags are answered with neutral/valid values so its screens do not wait
  for timeouts. This is read-only — building an answer touches no hardware.
- **Cloud data freshness** (`vendor_cloud.telemetry`, default on, and
  `vendor_cloud.metrics`, set on by the one-time UI enable): the driver submits the
  gateway's own `submit-sync-24h` peripheral snapshot (every
  `sync24h_secs`, default 6 h) and, when `metrics` is enabled, the
  `submit-v2` metrics uplink on `dp.emaldo.com` (every `metrics_secs`,
  default 300 s). The metrics samples fill the vendor's `/bmt/stats/*`
  plane — the charts and the online/grid-rewards verdict in the official
  phone app come from there. Only values derived from the driver's own
  telemetry are sent (powers in the vendor's 100 W units, SoC, grid
  frequency, per-pack cycle/health/temperature aggregates); unverified
  arrays are neutral zeroes. The `submit-v2` envelope, schema and slot
  map were recovered from the v2.36.8 gateway binary and validated live
  against the cloud (see `bucket/vendor-cloud-re/RE-HANDOFF.md`).
- **Control writes** (`vendor_cloud.commands.control`, **default off**):
  - the vendor's 15-minute override table (`0x1A 0xA0`, and the clustering
    twin `0x91 0xA0` sent by the multi-device screen) is mapped to the
    driver's own `set_override` table — the same 96/192-slot scheduler the
    web UI, MQTT and HA use (honoured in every mode, including optimize,
    and keeping the unit awake while active). The app's AI schedule read
    (`get_custom_schedulemode_ai`, clustering `0x92 0xA0`) reports AI as
    enabled and the active override table; a save whose enable byte is 0
    but whose slots contain actions is treated as an override table, while
    an all-`0x80` table is a clear. The table uses the driver process's
    local timezone (`hardware.display_timezone`, e.g. Europe/Berlin; the
    same local clock as the Schedule tab), not the OS shell's UTC;
  - the app's Battery strategy selection (Scheduled Mode / Emaldo AI,
    `0x19 0xA0` / clustering `0x68 0xA0`) is recorded for the app display
    but pinned to **Emaldo AI**; it never changes the driver's own planner
    or mode;
  - emergency charge (`0x01 0xA0`, clustering `0x64 0xA0`; state read back
    on `0x02 0xA0` / `0x65 0xA0`) starts/stops the driver's manual "charge
    now" boost window (`boost.rs`): charging while active, with the
    previous planner/mode restored automatically when it turns off or
    expires. It never changes the selected planner setting;
  - the vendor FCR/mFRR schedule verbs (`set_fcr_schedule`,
    `set_complex_fcr_schedule`, `set_mfrr_schedule`, `set_mfrr_eam_schedule`,
    plus the `set_fcr_complex_schedule` alias and `del_fcr_tasks` for existing
    controllers — handled by the driver's Grid rewards engine) are dispatched
    from E2E `cloudr` or from MQTT `iot/<id>/down/cmd` (when `mqtt_watch` is on)
    into the Grid rewards engine. On MQTT `down/cmd` each of those verbs gets a
    stock-shaped QoS 1 ACK on `iot/<id>/up/resp/<verb>`
    (`{cmd, code, result: {bmt_id, task_ids}}`); when `commands.control` is off
    `lce` executes nothing and ACKs with non-zero `code: 65535`. Non-zero
    `testCase` / `test_case` waveforms are rejected explicitly rather than run
    as constant power, and `kind: 0` cancels only the given `id` (see
    `docs/GRID_REWARDS.md` §3.1).
  All of these go through the driver's own command funnel and safety gates
  (reserve/absolute-minimum, fuse guard, derate, hard limits, write-enable).
  A grid-rewards directive still overrides **every** planner and boost while
  fresh. VPP/selling-protection toggles are recorded and reported but never
  actuate hardware. EV and peak-shaving writes stay ignored even with
  control on.
- **Recorded Emaldo cloud plan** (`app/src/vendor_cloud/plan.rs`,
  `[vendor_cloud] seam`): incoming CloudConn server commands are captured
  passively (logged to `<state_dir>/vendor_cloud_server.jsonl`, destructive/
  remote commands omitted) and any payload carrying the vendor's
  `hope_charge_discharges` plan is normalised to
  `<state_dir>/planners/emaldo/vendor_cloud_plan.json` — it is **never**
  executed directly. The plan is offered as the selectable **"Emaldo
  cloud"** planner in the web UI; it converts charge-to/discharge-to slots
  into the driver's normal plan intents, still subject to reserve/limits/
  safety, and falls back to Quick when the plan is missing, stale or ended.
  Its planner setting **"Sleep inverters in quiet slots"** explicitly
  overlays the driver's sleep mode on long idle, PV-free runs (default off).
  The device cloud token cannot call the user-auth stats endpoint
  (`get-charging-discharging-plans-v2-minute` answers `Status -12`), so
  there are two user-session paths:
  - **Automatic** (`vendor_cloud.plan_fetch`, set on when enabling with a
    linked UAC account or by the optional account sign-in): the REST thread
    refreshes the UAC/OAuth2 refresh token from
    that interactive sign-in at `uac.emaldo.com` (`/api/v1/auth/refresh`)
    and polls the read-only plan endpoint on `dp.emaldo.com` with `gm=6` +
    JWE + `Authorization: Bearer` (issue #62), every `plan_refresh_secs`
    (clamped 300–86400 s, default 3600). The rotated refresh token/access
    expiry are kept in the same 0600 state file
    `<state_dir>/vendor_cloud_uac.json`. This is the only user-auth path and
    only ever calls that one read-only
    plan endpoint; it never calls `/home/e2e-login/` or
    `/bmt/e2e-user-login/`. There is no config-file token field: the refresh
    token exists only in the 0600 state file written by the web sign-in.
  - **Manual fallback**: `emaldo_re schedule --export plan.json` (phone/user
    session) → drop at `<state_dir>/vendor_cloud_plan_input.json`; the REST
    thread ingests it on modification.
- **OTA** (`vendor_cloud.commands.ack_ota`, default on): firmware/upgrade
  commands are acknowledged as installed and **nothing is installed** —
  no vendor firmware is ever downloaded, flashed or applied; our software
  cannot be replaced through this leg.

**Rails enforced by construction** (not by policy):

- REST calls are limited to a compile-time allowlist: the device-plane
  endpoints `/bmt/e2e-bmt-login/`, `/bmt/iot-online/`,
  `/bmt/submit-sync-24h/` and `/bmt/metrics/auth/submit-v2/` (the last on
  `dp.emaldo.com`), plus the UAC account calls `/api/v1/auth/login-protected`
  and `/api/v1/auth/refresh` on `uac.emaldo.com` and the single read-only
  plan endpoint `/bmt/stats/get-charging-discharging-plans-v2-minute/` on
  `dp.emaldo.com`. The OTA manifest endpoint (`get-latest-ver-url`), upgrade
  logs, the MQTT broker and the rest of the dp data plane are never touched.
- Destructive vendor commands (reboot/reset family) and the vendor's
  reverse-SSH diag channel (`dc_act`) are **never answered under any flag
  combination** — rebooting or resetting hardware under driver control
  cannot be triggered from the vendor side, and the diag channel has no
  answering path at all.
- Turning the feature off (`vendor_cloud.enabled = false`, the default)
  produces exactly zero vendor traffic; the two background threads idle.

Configuration lives in the `driver` sub-object of config.json; this is the
state written by a device-token enable from the web UI switch (linking a UAC
account also sets `plan_fetch` to `true`):

    "driver": {
      "vendor_cloud": {
        "enabled": true,
        "login_interval_secs": 600,
        "beacon_secs": 120,
        "keepalive_secs": 7,
        "push_secs": 10,
        "telemetry": true,
        "sync24h_secs": 21600,
        "metrics": true,
        "metrics_secs": 300,
        "plan_fetch": false,
        "plan_refresh_secs": 3600,
        "commands": { "diagnostics": true, "control": false, "ack_ota": true }
      }
    }

- The **identity** comes from the vendor gateway's own `/root/config.toml`
  (`cloud_token`, `home_id`; optional `device_id`/`model`), so an
  already-registered unit needs nothing else. `cloud_token`/`home_id`/
  `device_id`/`model` can be overridden in the `vendor_cloud` block instead
  (for units that lost their config.toml); the `cloud_token` override is
  masked like other secrets in the settings API. `base_url`/`data_url` in
  config.toml are deliberately ignored — on a takeover box they are pinned
  to the unit itself, and this leg always uses the real vendor hosts.
- **Cadences** are the values proven live (`bucket/driver-
  vendor-cloud.md`): re-login every `login_interval_secs` (600 s — every
  successful login rotates the vendor-side session identity, and the
  vendor's unbind threshold is ~20 min; raise to 3600 s if the official
  phone app is in active use and you prefer its session stability over
  login freshness), beacon every 120 s, relay keepalive every 7 s (the
  relay session TTL is ~30 s), sync-24h snapshot every `sync24h_secs`
  (clamped to 1–24 h), metrics every `metrics_secs` (clamped 60–3600 s;
  the cloud averages samples into 5-minute stats buckets). Cadences are
  clamped to safe ranges so a typo cannot become a login storm.
- **Restart behaviour:** the session secrets are persisted in
  `<state_dir>/vendor_cloud_session.json` (0600). A restarted driver
  resumes the stored session without a fresh login and only re-logins when
  the relay stays silent for ~90 s — vendor-side identity rotations happen
  only when they must.
- Failures back off 30 s doubling to 30 min and land in the event log
  (`vendor_cloud` source), including the vendor's rejection message.
  Answered/ignored command traffic is summarised every 10 min.

What this does **not** do: no direct hardware setpoint path exists outside
the driver's own funnel (even with `control` on, a vendor write is just
another external directive the same safety gates apply to), no OTA is
fetched, and the driver's own Nordpool/Open-Meteo feeds and local planner
are unaffected. If the vendor cloud ever disappears (the working assumption
of this project), the leg simply fails to log in and retries quietly in the
background; nothing local depends on it — and the seam can be cut out in
one commit.


## Capability: driver versus vendor app + bridge

"Vendor + bridge" is the shop configuration: the vendor app owns the hardware
and our bridge stands in front of its cloud path, serving the REST/e2e API the
Home Assistant integration expects.

| Capability | Our driver | Vendor app + bridge |
|---|---|---|
| Battery SOC per pack | **yes** (CAN, capacity-weighted average) | yes (own display only) |
| Pack current, 16 cell voltages, 6 temperatures | **yes** | display shows a summary |
| Health, cycle count | **yes** | internal only |
| Grid / PV / load power | grid: **yes** (b-sensor on `/dev/ttyCH9344USB1`, `meter_enabled`); battery: CAN (gauge fields `0x0FB4/5/6` in the `0x0FA0` block verified as cross-check, see docs/REGISTERS.md); no PV hardware on this unit; load derived | vendor display shows them |
| E-ink display | **yes** (`display_backend=spidev`: userspace UC8276 driver, busy-gated diffs + periodic full refreshes, see docs/PANEL_UC8276.md). Right column is live: KeepOn = summed inverter line/backup output (`0x0FBF`, row shown only when the web-UI "UPS / KeepOn installed" checkbox sets `hardware.display_ups_installed` — with no backup circuits the register only carries ~1 W standby noise, matching the vendor panel showing 0), Vehicle = EV-gun load (0: no gun answers on this unit), Addition = balance residual `PV+Grid−Battery−Vehicle−KeepOn`. Values are magnitudes; direction is shown by filled arrows on the Grid and Battery rows and beside the centre pack glyph: up = energy leaves the house (battery charging, grid selling), down = energy enters (discharging, import); none below 50 W. On the web Overview (both flow styles and the sign-in view), `hardware.display_ups_installed` also draws a Keep-On backup node fed from the hub (`keepon_w`, already part of house load), and `/api/v1/status` / `/api/v1/live` report `devices` (`solar`, `ev`, `keepon`) so Solar, EV and Keep-On symbols are hidden unless configured (`solar.enabled` or an active `external_pv`; `hardware.ev_enabled` or `policy.ocpp_charger.enabled`; `display_ups_installed`) | correct, vendor-rendered |
| MQTT + HA discovery | **yes** — sensors *and* controls | bridge could publish |
| HA-native REST/e2e API (`/bmt/*`) | **no** | **yes** — the Emaldo integration needs this |
| `set_override` / day schedule | **yes** — own 96-slot table (`/api/v1/schedule`, Schedule tab, MQTT `set_override`); hard constraints, honoured in every mode incl. optimize | **yes** — via the vendor e2e override table |
| Work mode / reserve / charge / discharge / grid limits | **yes** — the optimizer and the MQTT commands (`set_mode`, `set_charge_limit`, `set_reserve`, …) drive `0x0FD8`, `written+verified` on all three inverters | via vendor protocol |
| Vendor cloud | blocked | blocked (bridge pins it to the unit) — the driver has an **opt-in seam** (`driver.vendor_cloud.enabled`, default off): presence + diagnostics reads answered from its own telemetry + reward-state reporting + cloud freshness (sync-24h, optional `metrics` uplink filling `/bmt/stats/*`) + passive capture of the Emaldo cloud plan as a selectable planner (`Emaldo cloud`, explicit sleep overlay); control writes behind `commands.control` (default off: override table, emergency charge → manual boost, FCR/mFRR) go through the same safety funnel as every other command; OTA is acknowledged, never installed; removable as a unit (like gridrewards) — see [Vendor cloud presence](#emaldo-cloud-and-grid-rewards-one-opt-in-switch-off-by-default) |
| Survives reboot without a person | yes — enabled at boot | yes |
| Custom schedulers, price/solar forecast | **yes** — on-box optimizer with Nordpool prices + PV forecast | bridge side only |

### Reading of that table

The driver is the day-to-day **controller** on this unit: the optimizer
and the MQTT commands steer the battery, grid power comes from the
b-sensor, and the battery is read directly over CAN. What it does not
replace: the REST/e2e API that Home Assistant's Emaldo integration
speaks (that needs the bridge in front of the vendor app). There is
also no PV hardware on this unit.

The control loop is closed end to end: the optimizer's setpoint drives
`0x0FD8 max_power` (signed watts, + = charge) through the FC16 setpoint
block on the attached inverters (`written+verified` in
`state/writes.log`; on this `PC1-BAK15-HS10` unit the three HiSolar inverter
channels A/B/C sit on `/dev/ttyCH9344USB3` / `USB0` / `USB2` with the meter on
`USB1` and EV on `USB4`, and three BAK packs on `can0`; only **two of the
three PV MPPT strings** are wired to panels — MPPT #3's PV input has never
been populated, which is unrelated to the inverter Modbus UARTs),
and the battery physically follows — `mode=charge`
charges at the set power, `mode=discharge` reverses it, `mode=optimize`
returns to idle between slots. `0x0FDD` is a signed hard cap that must
mirror the setpoint's sign — see `REGISTERS.md`. Discharge setpoints
physically discharge, and excess over house load exports at the meter.
Because the inverter **latches** the setpoint register, a stopped
driver must not leave a live command behind: the unit runs
`lce --zero-setpoint` as `ExecStopPost=` (between crash
restarts too) and `ExecStartPre=`. With sleeping inverters every read
times out and each of the two takes about 71 s, so a restart needs
about 2.5 minutes; `TimeoutStopSec=120` and `TimeoutStartSec=120`
leave room for that (the updater's rollback window was raised to
360 s to match).

> **`hardware.inverter_ports` must list the actual inverter channels of the
> unit.** Before non-zero setpoint writes, `control.rs` (`ensure_startup_zero`,
> issue #23) requires every *configured* inverter port to be attached and
> verified at 0 W. Listing a genuinely unpopulated CH9344 header blocks all
> non-zero writes with `STOP_ZERO: configured inverter port(s) missing or
> duplicated: …` (logged once a minute in `driver-stderr.log` and in
> `state/writes.log`). A port that was switched off in Sleep (or slow to boot)
> at startup is retried on the 30 s re-probe, which bumps the bus generation
> and re-runs the zero check. **Do not confuse a failed startup probe with an
> unpopulated header:** before v0.33.7 `probe_port` gave HiSolar only one
> un-settled `0x0FD8` shot before trying two BST `0xFE06` requests that a
> HiSolar never answers, so whichever port sat at `inverter_ports[0]` failed
> startup probes (48 of 54 passes on this unit: `USB0` when listed first, then
> `USB2` after config was cut to `[USB2, USB3]`), and a brief `d934b99` doc
> note calling `USB0` "unpopulated" was a misdiagnosis — live FC03 `0x0FA0`
> and `0x0FD8` reads on `USB0` proved a working third inverter
> there (it had been left on a latched +200 W setpoint outside Driver fan-out
> after being removed from `inverter_ports`). Omitted channels are never
> attached or steered by the poller/fan-out — only configured ports get
> setpoints.

**Setpoints are system watts, split per phase.** The FC16
fan-out writes the same value to every phase inverter, so the bank
delivers *phases × register value*. Policy setpoints go through
`Controller::request_system` and are divided by the attached phase count
(journal: "N W/phase x 3"); `charge_limit_w`/`discharge_limit_w` mean
whole-bank watts. Raw `write_register` keeps per-register semantics.
An unchanged setpoint is re-sent only every `control.keepalive_secs`
(default 300), and the optimizer plan is recomputed per 15-min slot /
input change instead of every policy tick.

**Uneven split (`policy.phase_balance`, off by default).** With it on the
total is still what the policy asked for, but the three registers differ:
`phasebal.rs` shifts power between the inverters until the grid meter's
three phases read the same. `policy.phase_balance.inverter_phases` lists
the meter phase (0..2) each port in `hardware.inverter_ports` feeds; with
a wrong order the phases drift apart instead of levelling, bounded by the
total and the per-phase limit.

## Battery protection: derating and the dead-man

Whoever controls the inverter is responsible for not pushing the packs
outside their safe envelope. The two roles split that differently:

- **Vendor app + bridge:** the vendor app is the hardware controller and
  does the temperature/cell-voltage/SOC derating itself; our bridge only
  replaces its cloud path (the E2E override table), so the protection
  logic stays with the vendor process. The bridge adds nothing to it.
- **Driver:** the driver is the hardware controller and therefore owns
  the protection. It applies it in `app/src/derate.rs` as the last step
  before any setpoint is written (`policy.rs` for the policy/plan path,
  `Controller::request_system_derated` for a direct MQTT/REST setpoint):

  | input | effect |
  |---|---|
  | pack temperature (lowest/highest of the six channels) | charge/discharge derated in a band around the limits; blocked below `charge_temp_min_c` / above `charge_temp_max_c` (and the discharge equivalents) |
  | SOC | charge taper from `soc_taper_start_percent`, blocked at `soc_hard_stop_percent`; discharge taper to `soc_empty_percent` |
  | lowest cell voltage | discharge derated below `cell_derate_high_mv`, blocked at `cell_empty_mv` |
  | charge MOS open | charging blocked (the CAN poller re-closes the MOS) |
  | rated power | whole-bank `max_charge_w` / `max_discharge_w` ceiling |

  Each derated setpoint is announced in the event log and the applied
  level/reasons are published on MQTT (`derate/*`) and shown in the web
  UI, so an operator can see why the battery is capped. The defaults are
  conservative; they can be tightened in `policy.derate` in the config.
  The policy floors (`reserve_percent`, `absolute_min_percent`) are a
  separate, user-facing setting — the derating SOC taper is a protection
  floor and may sit below them.

  Every field of `policy.derate` and `control.deadman_secs` is editable in
  **Setup → Battery / hardware** (the derating and proactive-current
  rows; the band fields are under the advanced toggle), and there is a
  master checkbox for the whole derating block. A pack-local current cap
  runs alongside (see "Proactive current limiting" below).

The **setpoint dead-man** (`control.deadman_secs`, default 120 s) covers
the case the telemetry watchdog does not: the process is alive but its
setpoint decisions have stopped, while a non-zero value is latched in
`0x0FD8`. With writes enabled it zeroes the setpoint (journaled and
verified like any write). A process exit is still covered by the
systemd `ExecStopPost` `lce --zero-setpoint`, which also tries the
present `ttyCH9344USB*` nodes when the configured inverter ports have
been renumbered by a replug.

## Main fuse guard

The **main fuse guard** (`policy.fuse_guard`, on by default: 16 A fuse,
80 % limit) protects the facility's main fuses while the battery charges
(`app/src/fuse.rs`). It watches the grid meter's per-phase current and
lowers the charge setpoint so the fullest phase stays under the chosen
share of the fuse rating. Reductions are immediate (every 5 s meter
sample); increases ramp at 1 kW per 10 s so the battery cannot
overshoot while the meter and the inverters lag each other. Without a
fresh, plausible meter sample it does not charge at all. The planner
counts on a cautious figure from the recent headroom, so a house load
that has been leaving little room shortens the planned charge power
rather than missing the target SOC. It is a software aid that reacts
within seconds — not a replacement for the fuses or a certified load
balancer. Setup → **Main fuse guard**. The same `policy.fuse_guard` is the
single household-fuse setting for the battery charge guard, the built-in EV
charger and an external OCPP charger (the old duplicate `ev_grid_fuse_a`,
`ev_fuse_reserve_a`, `fuse_limit_a` and `fuse_margin_a` config fields were
removed).

## External solar inverter

A read-only Modbus TCP poller (`app/src/extpv.rs`, off by default) can
show a second, external PV inverter on the Overview — make, status, AC
power and lifetime energy. Only read function codes (FC03/FC04) are ever
sent. **Growatt** (input registers; the standard and TL-X maps are
auto-detected) and **SunSpec / SolarEdge** are supported today; further
brands plug in behind `ExternalPvKind`. Setup → **External solar
inverter** (`external_pv`: enabled, kind, host, port, unit id).

## Hard safety limits

`hardlimits.json` (next to the config, 0600) holds limits no settings
save, schedule, MQTT/REST command or software update can go past
(`app/src/hardlimits.rs`): minimum/maximum battery level, maximum main
fuse load, largest claimable main fuse and a whole-bank power ceiling
(default 10 000 W; `charge_limit_w`/`discharge_limit_w` are capped at the
same ceiling on load and save). Enforcement is double: the policy is
tightened before every plan, and the register controller gates every write
to the setpoint registers (a violating setpoint is lowered, never refused,
so nothing unsafe stays latched; every other register is locked, and a
broken limits file blocks all charging/discharging rather than falling
back to looser defaults). Changing a limit takes the admin password twice
plus a confirmation code (Setup → *Hard safety limits*); saves that
would loosen a limit are refused with the reason.

## Water in the battery cabinet

Every cabinet has a water sensor in its status answer on the CAN bus (type 9).
Dry units read about 717–724; **below 620** is water — the same limit the vendor
app uses for error `0400` (`Cabinet.ProcessWaterSensorStatus`, v2.35.3 and
v2.36.8).

### Prerequisites and defaults (what is actually protected)

- **Sensor reads need active CAN polling (`hardware.can_poll = true`).** Type-9
  polling runs inside the active CAN poller (`can_poll.rs`). Power Store
  (`profile = "powerstore"`) has `can_poll = true` by default; **Power Core 2
  (`powercore2`, the default profile) has `can_poll = false` by default**, so
  out of the box a default Power Core config does **not** poll water sensors.
  Enable `hardware.can_poll` in exclusive-CAN takeover mode to enable water
  sensing. `policy.water.enabled` (default `true`) can turn water monitoring
  off explicitly.
- **Writes honour `control.writes_enabled`.** In read-only mode
  (`writes_enabled = false`) the driver still raises and displays/logs the
  water alarm, but **never writes setpoints, inverter switches, EV stop frames
  or CAN pack control** and never claims the battery was stopped or switches
  switched off.
- **Startup warnings:** the driver logs loud startup warnings (stderr + event
  ring) when water monitoring is disabled, `can_poll` is off, read-only mode is
  on, Modbus bus writes are off (`bus_enabled = false` / `simulate`), or no MCU
  inverter switch nodes exist / BST family is configured.

### Three layers of water state (all timing monotonic)

All confirm, grace, freshness and dry timers use `std::time::Instant`
(monotonic), never wall-clock `now_unix`, so NTP/RTC jumps cannot skip the
switch-off grace or reset freshness. `water_since` (unix seconds) is only the
human/HA timestamp of a confirmed alarm (`0` = no alarm).

1. **Pre-alarm wet hold (`can.water_wet_hold`):** immediately when any
   non-ignored expected cabinet's last type-9 answer says water (`< 620`),
   before the 5 s alarm confirm. Blocks waking switches, blocks non-zero
   setpoints at `Controller` and holds 0 W, and stops/blocks EV charging.
2. **Confirmed water alarm (`can.water_since != 0`):** after **5 s** of
   continuous water (a cabinet that said "wet" and then fell silent still
   counts as wet until it answers dry itself).
   - **At once (including the first 10 s grace):** `can.water_hold()` makes
     `bank_ready` false and `policy` runs a water interlock branch **above
     `policy.enabled`** (so `policy.enabled = false` never disables it) that
     holds **verified family setpoint 0 W** (`0x0FD8` on HiSolar via FC16,
     `0xFE1D` on BST via FC06, both with read-back verify) using `safety`
     writes that bypass planner rate limits. `Controller::process` itself
     refuses all non-zero setpoints (including `value = 0` requests with
     non-zero `phase_offsets`) and, during a confirmed alarm, all non-setpoint
     writable registers (AC toggle `0x0FD3`, boost, voltages, caps) from every
     source (policy, REST, MQTT raw `write_register`, fast lanes). `rollback`
     is refused outright. Nothing calls `poke()`, and rejected or failed
     Controller writes never beat the setpoint dead-man (`worker` only beats
     on verified system setpoint writes).
   - **EV charger at once:** the built-in EV controller stops any active or
     waking session with a bounded stop (port-lock wait ≤ 800 ms, serial
     timeout ≤ 800 ms) and aborts `Waking` immediately. Water is checked
     before serial `read_once`, before `ev_enable_sysfs`, before active-session
     current changes and before draining non-urgent commands (200 ms loop
     slices in normal mode; bounded 32-command refusal batches during water,
     so even a command flood or a long `ev_poll_interval_secs` — clamped to
     `1..=30` — cannot delay the stop, including during the 20 s startup
     `settle_until`). `ev_enable_sysfs` never writes `inverter_* = 1` during
     any water hold and re-checks water immediately before `0x0FD3 = 1`; on
     BST it never sends `0x0FD3` at all. Sidecar `mcu_control` bursts that
     re-enable the EV gun are also paused during water holds.
   - **10 s monotonic grace later — physical switch-off where hardware allows:**
     `SleepController` drives `inverter_*` switches to `0` and **verifies by
     reading every node back as `0`**. Only then are `sleep.sleeping` and
     `can.water_switches_off` set `true`. The off state is re-asserted at
     `policy.sleep.reassert_secs` capped to **1..=5 s** (`WATER_REASSERT_MAX_SECS`)
     during water, comfortably below the MCU's ~15–20 s auto-on, and any switch
     reading non-zero is immediately re-driven. Nothing overrides this: not
     `sleep.enabled = false`, toggle cooldown, keep-awake `inhibit`, a car on
     the rail or policy silence (dead-man). `power_cycle` is non-blocking in
     the sleep tick (5 s off window handled by `tick`), refuses to start during
     water and re-checks water on fresh state right before driving switches on.
   - **0 W enforcement independent of `sleep.sleeping`:** while physical
     switch-off is not verified (pending grace, silent kernel write drop,
     failed read-back, missing nodes), `policy` keeps enforcing family-correct
     verified 0 W on every unverified write and periodic re-assert regardless
     of `sleep.sleeping`, and resumes immediately if verified switches revert
     on and fail re-assertion. Once switches ARE verified off, it stops spamming
     Modbus writes to powered-down inverters but never pokes dead-man.
   - **Dead-man stays armed:** `Controller::poke()` is a no-op during any water
     hold, so if policy/sleep callers wedge or keep failing, the setpoint
     dead-man still fires on its configured `deadman_secs` cadence and zeroes
     the family setpoint register (`0x0FD8` or `0xFE1D`).
3. **MCU open gate and poller yielding:** `poll.rs` holds `/dev/mcu1` open in
   `mcu_gate` for the whole water hold (not only when `inverter_switches` is
   true — also when Bmtp runs on a separate tty), so the kernel
   `mcu_driver` does not silently drop switch writes with `sport->users == 0`.
   Holding `/dev/mcu1` open has the same kernel keep-live watchdog side-effect
   as sleep switching (see [Open gate, concurrent-open bugs and keep-alive
   auto-reset watchdog](#open-gate-concurrent-open-bugs-and-keep-alive-auto-reset-watchdog)).
   `poll_mcu` skips `assert_inverters_on` during any water hold even if
   `sleep.sleeping` is still false. The active CAN poller also inhibits
   charge-MOS closing (`7E D3 01 05`), proactive current-limit changes and
   heat-film frames while `water_hold` is active.

### Dry clear and expected cabinet roster

- The alarm ends **only after 10 continuous minutes (`WATER_DRY = 600 s`) of
  fresh dry readings from every expected cabinet** (fresh = monotonic age
  ≤ `CABINET_FRESH = 25 s`, `>= 620`).
- **Any CAN blackout or expected-cabinet silence > 25 s resets `dry_since` to
  None** — a dry reading from before a blackout or one dry reply after it
  never counts unobserved time. One cabinet staying silent after a single dry
  reading never clears the alarm on other cabinets' dry answers. The vendor
  app's 10 s dry clear would toggle inverters near the threshold.
- **Expected water roster** (persistent, union — never shrunk by partial
  rediscovery):
  - nonzero cabinets from `hardware.expected_bak_seats` (also merged into the
    type-7 BMS `packs` poll targets);
  - every cabinet seen in type-5 discovery, including `mask == 0` cabinets;
  - non-fallback discovered pack cabinets (guessed fallback `(1,1..3)` probes
    are polled type-9 but only become *expected* once they actually answer
    type-9 or discovery, so a guessed address cannot deadlock startup);
  - every cabinet that has answered a valid requested type-9 status;
  - `expected_cabinets` persisted in `water_hold.json` from previous runs.
- **Reply filtering:** `push_cabinet_reply` filters `typ == 9`, `cabinet != 0`,
  seat nibble `src & 0x0F == 0`, `dst` in `{0x00, 0xFF}` and `src` cabinet in
  the current requested `poll_roster` **before** the assembler, in both the
  pack-poll window (type-9 replies heard during pack polling are cached, not
  dropped, and type-7 frames heard during cabinet polls are kept and shared
  assembler state preserved) and the dedicated type-9 poll window. Early exit
  counts only requested cabinets. Type-7 `position == 0` frames are never
  decoded as packs.
- **CAN socket errors:** `CanSocket::recv` retries on `EINTR`; receive errors
  propagate out of `run_loop` to `start`, which sleeps **5 s** before
  reopening the socket (and throttles reconnect error events to once/min).
  `can.active_poll` stays true across reconnects so `bank_ready` fails closed
  on stale/missing packs rather than turning optimistic on socket failure.
- **Permanently absent cabinet (`policy.water.allow_absent_cabinets`):**
  default is fail closed — silence alone never drops a cabinet. For a cabinet
  physically removed or permanently broken, the operator can list its ID(s)
  in `policy.water.allow_absent_cabinets` (JSON config `policy.water`). Those
  cabinets are then excluded from type-9 `poll_roster`, pruned from
  `can.cabinets` telemetry by `set_cabinets`, and excluded from wet and dry
  expectations. All remaining expected cabinets must still satisfy every
  wet/dry/startup rule. (Note `water_wet_hold` and `water_startup_hold` are
  computed from validated answers and ignore `allow_absent` cabinets; an old
  `last_answer` on an absent cabinet no longer drives the interlock.)

### Startup and restart interlock

- **Fail-closed startup hold (`can.water_startup_hold`):** on a `can_poll` unit
  with water monitoring enabled (and unless `policy.water.allow_unmonitored_wake`
  is set), `can_poll::init_water_boot` sets `water_startup_hold = true`
  synchronously at boot **before** sleep, CAN, Controller and policy threads
  start (and `can_poll::start` also calls it idempotently). While it is true:
  - `SleepController` never wakes switches that are off — **there is no 30 s
    blind-wake timeout** (it holds off indefinitely through CAN failure);
  - `policy` holds 0 W and `Controller` refuses non-zero setpoints from any
    source, even if MCU auto-turned switches ON during downtime and packs
    answer before water is known.
  - It releases only once every expected cabinet has reported fresh dry since
    startup (`startup_known` latches true once, so a later mid-run CAN drop
    does not re-latch the startup flag; an active alarm's dry timer still
    resets on silence). Operator overrides:
    `policy.water.allow_unmonitored_wake = true` (skip fail-closed startup
    gate explicitly) or `allow_absent_cabinets` for specific absent cabinets.
- **Persisted water hold (`water_hold.json`, next to `config.json`):** written
  atomically (temp + rename) on alarm raise, roster change and clear. On
  startup with water monitoring enabled, a persisted `active: true` hold
  restores `water_since` immediately with `water_switch_after` set to now
  (switch-off due **immediately**, because MCU auto-wakes switches 15–20 s
  after the driver's last off write during downtime) and still requires full
  10 min continuous fresh dry from every expected cabinet to clear. While the
  driver is stopped nobody holds switches off (they can come on at setpoint 0);
  the restored driver switches them off and holds 0 W again.
- **Software update deferral:** `Updater` holds telemetry and
  `Updater::install` refuses (before any network download, and again after
  downloads/test-run immediately before arming rollback and swapping the
  binary) whenever `can.water_hold()` is active — restarting the service
  mid-alarm would leave switches unheld while the MCU auto-wakes them.

### Power Store / BST stop strategy (no MCU switch isolation)

Power Store (`powerstore` profile, BST family) has `can_poll` on by default,
`inverter_switches` false and **no MCU `inverter_*` switch nodes** (`mcu_sysfs`
default is unused on that unit); BST also has no `0x0FD3` writable AC toggle in
its Gate 1 table (`BST_WRITABLE` is only `0xFE1D`). On BST or any unit without
MCU `inverter_*` nodes:

- `SleepController` does not claim switches off (`sleep.sleeping` and
  `water_switches_off` remain `false` unless switches genuinely read `0`),
  does not spam missing-node errors, and logs one clear note per water hold.
- The water stop is **continuous verified family setpoint `0xFE1D = 0`**
  (plus `Controller` refusing all non-zero setpoints from every source,
  `deadman` zeroing `0xFE1D` if policy wedges, and EV stop). `RegisterActuator`
  (`apply`, `apply_fast`, `apply_split`, `apply_safety`), API `write_register`
  derate routing, override-clear stop, benchmark and `rollback` all use the
  family setpoint register — nothing hardcodes `0x0FD8` for control on BST.
- **Limitation:** `0xFE1D = 0` is setpoint zero, **not galvanic/contactor power
  isolation**. This is stated in startup warnings and UI status.

### Status surfaces (UI, event log, MQTT / Home Assistant)

- **Web:** Overview battery "water" row shows the water alarm/hold with
  `can.water_status` detail (e.g. `"inverters switched off (all switch nodes
  read back 0)"`, `"switch-off NOT confirmed by read-back — retrying..."`,
  `"no MCU inverter switch nodes on this unit — family 0 W setpoint stop only..."`).
  Plan page summary (`policy.summary`) and `policy.reason` state the real
  state (`0 W setpoint written and verified`, read-only NOT sent, or switches
  verified off). Event log records water raise/clear, switch-off verified or
  failure (throttled), and software-update refusals.
- **MQTT / Home Assistant:**
  - `binary_sensor` **Water in the battery cabinet** (`can/water_since`,
    moisture device class) — `on` while the confirmed water alarm is active,
    `off` once 10 dry minutes complete. `can/water_since` is published on the
    fast state pass even if `can.cabinets` later becomes empty, and the entity
    stays announced while `water_since != 0`, so it can never stick stale.
  - `binary_sensor` **Water protection: inverters switched off**
    (`can/water_switches_off`) — `on` **only** when physical switch-off was
    verified by reading every switch node back `0`.
  - `sensor` **Water protection status** (`can/water_status`) — diagnostic
    text detail.
  - `sleep/sleeping` / **Inverter sleep** (`sleep.sleeping`) also reflects
    verified switch state during water and is `off` on failed/unverified
    switch-off and (when switches are on) in read-only mode. Other `can` water
    fields (`water_wet_hold`, `water_startup_hold`) are also in the 60 s
    `mqtt_snapshot` with auto-generated diagnostic entities.
  - Water discovery group announcement is bit 8 of `discovery_groups` (fan
    packs use bits 6–7).

For comparison, vendor app v2.35.3 in the emulator: 2 s of water does nothing,
lasting water has the inverters off after ~35 s, and back on 10 s after the
sensor is dry (the driver uses 5 s confirm, 10 s post-confirm switch-off grace
and 10 continuous observed-dry minutes to avoid contactor chatter near the
threshold). Protection with real water on hardware is still untested by the
driver authors — err on the side of fail-safe behavior.

Emulator support (`emulator/fake_bms.py`): `BMS_WATER` accepts one value
(`"600"`) or per-cabinet map (`"default:720,2:600"`), `BMS_WATER_SILENT` lists
cabinets silent on type-9 only (still answering type-5/type-7), and
`BMS_WATER_FILE` points at a JSON file (`{"default":720,"water":{"1":600},"silent":[3]}`)
re-read on every type-9 poll so mixed wet/dry/silent scenarios can be driven
live in the QEMU emulator without restarting `fake_bms`.

## Software update and accounts

Updates & Logs → *Software update* (`app/src/update.rs`) installs newer
releases of this repository's `lce` binary from GitHub: checksum-verified,
test-run before the swap, and a systemd timer rolls back to the kept
previous version after 6 minutes unless the new program reports itself
healthy (60 s uptime with live telemetry). A read-only GitHub token
(`update-token`, 0600) is stored on the device; the repository name is
fixed in the code. When a newer release is found, *Show changes* lists the
`CHANGES.md` sections between the installed and newest version. Automatic
update checks at sign-in (with an update banner) are **off by default**;
tick Setup → *Check for updates at sign-in* (`web.update_check_at_login`)
to enable them. Setup → *User accounts* (`app/src/accounts.rs`)
adds admin/viewer accounts in their own `users.json`; viewers can look at
everything but change nothing except their own password, and removing or
demoting a user takes effect at once. Both, like the hard limits, re-ask
for the password on every change. Units that ran the bridge role keep their
users in the shared config document's `users` table; on the first start
with this version those accounts are imported into `users.json` as admins
(their legacy password hashes still verify), unless a `users.json` already
exists. The legacy table is left in place so the bridge role and rollback
to older builds keep working. Old driver installs need nothing: the
built-in `admin` account reads the same password hash as before.

## Housekeeping bleed

The power electronics (three inverters, BMS, module) draw ~170–210 W
from the battery around the clock at setpoint 0 (~5 kWh/day) — measured
from CAN at idle, and the reason the battery sags whenever nothing is
scheduled. It is not register-controllable: the HiSolar writable set
0x0FD3..0x0FF6 has no sleep/standby. Battery heating is ruled out as a
contributor: the unit lives in a heated garage (pack temps 15–27 °C),
so the heat films never run and no cold-weather capacity derating
applies to planning. The policy engine tracks the bleed
as an EMA (`policy.self_consumption_w`, overridable via
`policy.optimizer.self_consumption_w`), and the optimizer's `Hold`
intent buys it from the grid in slots priced below cheapest/η (and in
PV-surplus slots) instead of round-tripping it through the battery —
see `docs/DECISIONS.md` D3. The planner also subtracts the expected
bleed between now and each future slot from that slot's discharge
budget, so it never schedules energy the pack will have bled away by
the time the slot arrives (conservative: bleed in hold/PV slots is
grid-paid, which only grows the real budget). And the floor itself is
defended: at/below `policy.absolute_min_percent` the engine holds the
battery at +bleed in every mode, so the bleed cannot drain the pack
through the configured minimum. Turning the inverters off does not help:
`0x0FD3` (AC output off) has no observable effect on this unit — it
echoes and reads back, but gates nothing: the bleed continues unchanged
(~178 W) and charge commands flow identically with AC "off". The
sidecar's converter-power switch (`con_power` sysfs) does work — the
MCU link is alive at the Din level — but it gates the battery-CAN-side
power, **not** the bleed: with `con_power=0` the house meter stays flat
at ~560 W while the remaining packs keep discharging ~1.6 A each. The
bleed is the always-on housekeeping of the power electronics, not
something a register or the sidecar can switch off.

The magnitude is a vendor-specified, industry-wide pattern, not a
defect of this unit: Emaldo's own help center states "approximately
**150 W** throughout the day" as normal self-consumption (plus up to
200 W per battery briefly for heat films in cold weather), and markets
the battery-side draw as transparency compared to brands that hide the
same draw on the grid side ([Emaldo help center](https://help.emaldo.com/hc/en-150/articles/23831086382876-What-is-the-self-consumption-of-the-Emaldo-unit)).
Comparable 3-phase all-in-one systems land in the same band: Sigenergy
owners measure ~60 W inverter + 35 W per 8 kWh module (~165–170 W for
inverter + 3 modules, i.e. the same as this unit's 166 W) and ~300 W on
a 20 kW stack ([Whirlpool thread](https://forums.whirlpool.net.au/archive/988lww5y));
FoxESS H3 owners report 150–200 W when running vs 18 W cold standby
([foxess_modbus discussion](https://github.com/nathanmarlor/foxess_modbus/discussions/627)).
Small single-phase hybrids are far lower (15–55 W typical, Victron ~18 W).

**The vendor firmware does have a low-power mode, and its switches work
on this unit.** The module's Go binary (present unchanged in iot
v2.35.3 and v2.35.7) contains a full controller at
`internal/inverter/lowpowermode`: a state machine
(`Activate`/`Deactivate`/`Run`, statuses pending/activated/deactivated)
whose `turnOffInv`/`turnOnInv` call
`hermes.ToggleInverters` → `peripherals/sidecar.(*Sidecar).ToggleInverter`
→ a per-inverter write to the housekeeping MCU. On the live box those
switches are exposed by the kernel driver as
**`/sys/class/mcu/mcu1/inverter_0`, `inverter_1`, `inverter_2`**
(1 = on; distinct from `con_power`, which gates pack-side comms power).
The vendor controller is gated by a per-product feature flag
(`product.(*features).LowPowerMode`) and the reserve mode, and its log
strings show the vendor's own preconditions ("need discharging",
"enough time for preparing, postpone") — it has never run here.

Live-verified behaviour of the switches:

- **The ~170–210 W bleed is 100 % the three inverters.** With all three
  `inverter_*` nodes at 0, every pack's CAN current reads exactly
  0.00 A and battery power is 0 W — held for over a minute. Nothing
  else draws from the packs.
- **The house does not lose power** with all inverters off; the loads
  are grid-fed straight through. (Backup/KeepOn output is dead while
  off — irrelevant on units without backup circuits.)
- **A single write auto-reverts after ~15–20 s** (something re-powers
  the inverters); keeping them off needs periodic re-writes — which is
  exactly why the vendor controller is a `Run` loop with timers. A
  3-second re-write cadence held them off indefinitely in the test.
- **Wake is clean**: back to 1, the inverters boot, answer Modbus again
  within ~15–25 s, and the driver re-asserts its setpoint by itself.
- While off, no charge/discharge is possible and the b-sensor still
  reports house load; the driver's Modbus polls simply show the
  inverters gone and recover on their own.

This makes a real driver sleep mode possible, and the driver implements
it (optimize mode, `policy.sleep`, on by default; Setup → **Sleep when
idle**). There are **two** mechanisms sharing `policy.sleep`, and they
behave differently — mixing them up is the main source of confusion when
reading logs (see the doze guide below):

- **Planned sleep slots (`Intent::Sleep` in the optimizer plan).** The
  planner marks quiet PV-less quarter-hours as `sleep` (dim blue bands in
  the Plan chart), combined into runs of at least `min_slots` (default 4 =
  one hour) so short naps don't pay an inverter boot for a few minutes of
  savings. **Only these planner runs are limited by `min_slots`** (and only
  they give the "1–3 off/on cycles per day" figure for a normal sleep night).
  They wake `prewake_secs` (default 60 s) before the next non-`Sleep` slot.
- **Dynamic doze (`DaylightGate` in `policy.rs`, logged with reason
  `doze: ...`).** Outside planned sleep runs (and sometimes overriding a
  planned daytime sleep), an idle optimize-mode unit is switched off after
  `doze_delay_secs` (default 300 s) of low PV, and woken again by work,
  pre-wake windows, PV above threshold, or hourly PV probes. **`min_slots`
  does not apply to doze** — a unit with PV `0 W` during the day and mostly
  `Idle` (non-`Sleep`) planner slots can doze and re-wake several times per
  hour without ever entering an `Intent::Sleep` planner run.

During any sleep the sleep controller (`sleep.rs`) writes the `inverter_*`
nodes to 0 and re-asserts them every `reassert_secs` (default 3 s) while it
holds the off state, because a single write auto-reverts after ~15–20 s.
Re-asserting an already-off switch does not cycle the relay (verified: the
packs sat at a flat 0.00 A through 66 s of 3-second re-writes).

**What keeps or brings the inverters back ON** (any of these can end a
sleep or block one from starting):

- `policy.sleep.enabled = false` (Setup → *Sleep when idle* off), or
  `control.writes_enabled = false` (read-only runs log a single
  `DRY-RUN: would switch inverters off (...)` notice per sleep request and
  leave switches untouched).
- Policy gates in `policy.rs`: mode ≠ `optimize`, an active schedule
  override, no battery modules/capacity known, manual "Charge now" boost,
  absolute-min emergency recharge or reserve-recharge active, an external
  balancing/override directive (`external_directive`), a planner work slot
  (`Intent != Sleep`), or the `prewake_secs` pre-wake window before the next
  non-`Sleep` planner slot. The absolute-min floor itself deliberately does
  **not** block sleep — a sleeping battery loses nothing, so sleep *is* the
  floor defence.
- `DaylightGate` PV/sun gates: PV at or above `wake_pv_w` (with the
  daylight hysteresis described below), sun-up when `daylight = "awake"`,
  or hourly PV probe windows when `daylight = "probe"`.
- Inside `SleepController::tick` (`sleep.rs`, runs every 1 s):
  - **Policy heartbeat dead-man:** `policy.set_desired` must arrive within
    `DEADMAN_SECS` (30 s) — if policy goes silent (including the stale
    telemetry watchdog path, which stops calling `set_desired`), sleep
    releases with `inverters on (policy silent (dead-man))`.
  - **External `inhibit(reason)` hold:** refreshed on a 30 s TTL (used by
    grid rewards preparation/activation; policy forwards `inhibit_sleep`
    from an external directive).
  - **Built-in EV gun rail hold (`ev_busy`):** while a built-in gun session
    is `charging`/`starting`/`waking`/`stopping`, gun `ready`, or policy
    `desired_current_a > 0` with gun `available` (because the gun is
    powered from the inverter AC rail — turning inverters off would power
    the gun controller down). An external OCPP wallbox on the house side
    does **not** hold sleep.

The `Controller` setpoint dead-man (`control.deadman_secs`, default 120 s)
is **poked on every sleep tick** (`self.act.poke()` in the `want_sleep`
branch of `policy.rs`), so it does not fight SleepController's off state.
Its own comment about "no setpoint writes while asleep" applies to the
**normal planner/policy setpoint path** — see the exact exceptions under
"Reads, writes and telemetry during sleep" below.

Expected saving at the measured ~170–210 W bleed: ~4–5 kWh/day in PV-less
months — **if** the unit gets long off periods rather than frequent
doze/wake cycling.

### Sleep settings reference (`driver.policy.sleep`)

Only two settings are exposed in the Setup UI (*Sleep when idle* →
`enabled`, *Daylight operation* → `daylight`). All other keys below live in
`config.json` under `driver.policy.sleep` and are preserved by UI saves.

| key | default | meaning |
|---|---:|---|
| `enabled` | `true` | Master switch; only takes effect in `optimize` mode. |
| `min_slots` | `4` | Minimum consecutive `Intent::Sleep` planner slots to form a planned sleep run. Does **not** limit dynamic doze cycles. |
| `reassert_secs` | `3` | While `SleepController` holds sleep, re-writes `0` to `inverter_*` at least this often (MCU auto-revert is ~15–20 s). |
| `mcu_dir` | `/sys/class/mcu/mcu1` | Sysfs dir containing `inverter_0..N` switch nodes (see the `/dev/mcu1` open-gate note below for writes to take effect). |
| `prewake_secs` | `60` | Lead time before a non-`Sleep` planner slot to start waking from planned sleep; for dynamic doze (since v0.33.8) only before a slot with non-zero work after hard limits. |
| `daylight` | `"probe"` | Daytime behaviour for PV-less sleep: `"probe"` (hourly PV probes), `"meter"` (external AC solar via live grid meter, no hourly probes), `"awake"` (no sleep while `sun_up`), `"sleep"` (follow plan on planned-sleep slots; dynamic doze still applies outside planned sleep). |
| `wake_pv_w` | `300` | PV power that latches the unit awake on a probe/surplus to store PV. |
| `probe_secs` | `120` | Length of an hourly PV probe window when asleep in daylight with `daylight = "probe"`. |
| `doze_pv_w` | `150` | Below this PV power an idle unit can enter doze / releases an awake-PV latch. Hysteresis band `doze_pv_w..wake_pv_w` (150–300 W) keeps state to avoid cloud-edge flapping. |
| `doze_delay_secs` | `300` | Continuous idle below `doze_pv_w` required before an awake unit enters dynamic doze. |

<a id="sleep-and-doze"></a>
### Doze mechanics, cycling, and behaviour (updated for v0.33.8)

`DaylightGate` (`policy.rs`) is a stateful thermostat with hysteresis:

- `sun_up` means solar zenith `< 85°` (sun more than ~5° above the horizon,
  computed from site latitude/longitude; when `daylight = "meter"`, MPPT
  probing is skipped and meter-export logic `export_wake` drives wakes).
- **Entering doze from awake:** when policy computes `idle_now`
  (effective setpoint `== 0` after previewing hard-limit, fuse-headroom and
  protection-derate clamps — pure preview via `doze_idle_watts` since
  v0.33.8 — and optimize mode with no boost/recharge/reserve/override/
  external directive) and `pv_w < doze_pv_w` (or night: `pv_w`
  pinned to `0` when `!sun_up`), `armed_since` starts. Once `doze_delay_secs`
  elapses continuously, it emits `Gate::Doze("doze: PV ... W under the
  inverters' overhead")` by day or `"doze: night idle, inverters off until
  there is work"` at night, setting policy `want_sleep = true` (unless an
  external directive forbids it). `armed_since` resets to `None` as soon
  as `pv_w >= doze_pv_w` (150 W), so doze requires an unbroken run of
  sub-`doze_pv_w` readings; once awake on PV (`on_pv` latch, set at
  `pv_w >= wake_pv_w` = 300 W) it holds until PV drops below `doze_pv_w`
  again (the 150–300 W hysteresis band prevents cloud-edge flapping).
- **While dozed (`self.off = true`):**
  - **Work / work pre-wake yield:** if `!ctx.idle` (post-clamp effective
    setpoint non-zero or forced work, so doze isn't allowed) or
    `ctx.wake_soon` (passed to `DaylightGate` as **work pre-wake** via
    `plan_work_prewake` since v0.33.8: an upcoming slot within
    `prewake_secs` whose planned power survives hard limits as non-zero),
    the gate resets its state to default (`*self = Self::default()`) and
    returns `Abstain`. For doze (outside planned `Sleep` slots) policy
    `want_sleep` is then `false` → `SleepController` drives switches to
    `1` on its next 1 s tick. Merely zero-watt `Idle` planner slot
    boundaries no longer wake a doze or reset its timer. (Broad
    non-`Sleep` `plan_prewake` is still used for planned `Intent::Sleep`
    slots and `export_wake` meter logic — unchanged.)
  - **Daylight hourly probe (`daylight = "probe"`):** while dozed by day,
    at the next **wall-clock hour change** (`now / 3600 != probe_hour`,
    i.e. top of the UTC hour, not 60 min after switching off) the gate
    opens a `probe_secs` (120 s) window (`probe: measuring PV`). During
    that window switches are on and PV is measured; if PV ≥ `wake_pv_w`
    (300 W) it latches `on_pv` (`wake: PV ... W, storing the surplus`)
    until PV drops below `doze_pv_w`; otherwise it returns to doze
    **immediately at probe end** without waiting another `doze_delay_secs`.
  - **At night (`!sun_up`):** no hourly probes — it stays dozed until
    work/pre-wake.
- **Planned-sleep interaction:** when the current planner slot *is*
  `Intent::Sleep` (`ctx.planned_sleep`), `DaylightGate` still probes hourly
  in `daylight = "probe"`, wakes the whole daylight period in `"awake"`,
  and leaves planned sleep to policy in `"sleep"`. `daylight = "awake"`
  also keeps an idle daytime unit out of dynamic doze.

**Doze quirks fixed in v0.33.8 ([#68](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/68)).**
These behaviours differ between v0.33.7 and v0.33.8 and are documented
here both for how v0.33.8 behaves and to help
interpret logs from older binaries:

1. **Charge held to 0 W by hard limits now counts as idle for doze.**
   On v0.33.7 `idle_now` checked `setpoint_w == 0` *before* hard limits, so
   a planner charge of ~165–170 W held to **0 W** by the SOC ceiling
   (SOC ~95.6 % against 95 % cap) kept `idle_now` false and blocked doze for
   22+ minutes while inverters sat idle burning standby bleed. Since
   v0.33.8 `doze_idle_watts` previews hard-limit, fuse-headroom and derate
   clamps purely (no mutation of the fuse-guard ramp state, which still
   runs once on the real setpoint) and `idle_now` uses that effective
   value — so charge that hard limits hold at 0 W lets doze arm normally.
2. **Zero-watt `Idle` slot pre-wakes no longer wake doze or reset its
   timer.** On v0.33.7 `DaylightGate` received broad `plan_prewake` (true
   for *any* non-`Sleep` slot, including zero-watt `Idle` slots), so on
   PV-less days with `Idle` slots every 15-minute boundary reset
   `armed_since` and forced another 300 s awake — live ~5 min on / ~10 min
   off cycling (~3 cycles/hour). Since v0.33.8 `DaylightGate` receives
   `plan_work_prewake` (only slots whose planned power survives hard
   limits as non-zero), so doze holds straight through consecutive
   zero-power `Idle` slot boundaries — and still pre-wakes `prewake_secs`
   ahead of an actual non-zero work slot or wakes immediately when
   `!ctx.idle` (post-clamp work target non-zero). A real work interval
   still re-arms `doze_delay_secs` from scratch once it ends (deliberate).
3. **Wake log lines now show the actual wake cause.** On v0.33.7
   `SleepController` logged `inverters on (slot ended)` for every wake.
   Since v0.33.8 `inverters on (...)` carries the reason:
   - `inverters on (probe: measuring PV)` / `inverters on (wake: PV ... W,
     storing the surplus)` for PV gate probes/wakes;
   - the current planner/policy reason (e.g. plan slot or `hard limit ...`
     reason) for policy wakes, falling back to `inverters on (planner idle)`
     when policy supplies no reason string;
   - `inverters on (EV charger rail active)` when the built-in EV gun rail
     hold (`ev_busy`) wakes switches while desired sleep is still set;
   - `inverters on (kept awake: ...)` on an external `inhibit` hold;
   - unchanged `inverters on (policy silent (dead-man))` and
     `inverters on (sleep disabled)`.
   Only `inverters on (slot ended)` on binaries **≤ v0.33.7** had the
   generic meaning; `s.sleep.reason` in `/api/v1/status` is still populated
   while sleeping and cleared on wake as before.

### Reads, writes and telemetry during sleep and wake (operator guide)

- **Switch writes need the `/dev/mcu1` open-gate — and are read-back verified.**
  The kernel `mcu_driver` drops `inverter_*` sysfs stores with
  `"no user open driver"` unless some process holds `/dev/mcu1` open
  (`sport->users > 0`). With the vendor app stopped, our driver holds that
  open gate fd (`mcu_gate` in `poll.rs`) when `hardware.inverter_switches =
  true` and `mcu_protocol` is off — **and also during any water hold**
  (`can.water_hold()`), even with `inverter_switches = false` (and on
  `/dev/mcu1` directly when Bmtp uses a separate tty). `SleepController::drive`
  reads every `inverter_*` node back after writing and only reports
  `sleep.sleeping = true` / `water_switches_off = true` when every node reads
  the requested value — silent kernel drops can no longer fake `sleeping`.
  For non-water sleep with `inverter_switches = false` and nothing else
  holding `/dev/mcu1` open, switch writes still do not reach the MCU and
  `drive` fails verification (so `sleep.sleeping` is not set true from a
  failed off write). Keep `inverter_switches = true` on a driver-controlled
  Power Core for planned sleep/doze and check `inverter_0..2` reads and pack
  CAN bleed (`0.00 A`) to confirm physical sleep.
  **Watchdog side-effect:** holding `mcu_gate` open also keeps the kernel
  keep-alive timer active, which schedules a hardware `mcu_rst()` pulse
  after >7 s of UART2 RX silence (`keep live failed mcu rst` in dmesg) —
  see "The MCU link (sidecar)" below.
- **Modbus `read cycle` timeouts during sleep are normal, not a dead
  driver or dead port.** The poller keeps reading attached UARTs on
  `poll_interval_secs` while `inverter_*` switches are held at `0`, so
  `driver-stderr.log` fills with `warn [hermes] read cycle: hisolar blocks:
  ... timeout` every few seconds for the whole sleep. The poller's
  `poll_mcu` deliberately skips `assert_inverters_on` while
  `telem.sleep.sleeping` is true so it does not fight SleepController's
  3 s off re-asserts. Ports that were silent at attach (e.g. driver started
  mid-doze) stay on the 30 s `REPROBE_INTERVAL` retry (`answers now` when
  they come back; since v0.33.7 `probe_port` retries HiSolar properly and
  still-silent re-probes log a summary at most every 10 min).
- **Check `sleep.sleeping`, not `inverters[].running` or `power_w`.**
  While all attached inverter reads fail during sleep, `read_once_hisolar`
  returns early with an error and leaves `s.inverters` holding the **last
  pre-sleep snapshot** (`running` and last `power_w` values are stale).
  Authoritative indicators: `sleep.sleeping` and `sleep.reason` in
  `/api/v1/status`, the web UI sleep banner, and MQTT
  `<topic_prefix>/sleep/sleeping` ("Inverter sleep" binary sensor).
  During sleep `s.sleep.reason` carries the doze/sleep reason
  (e.g. `sleep: doze: PV 0 W under the inverters' overhead`); on wake
  `sleep.reason` is cleared to `""` and `sleep.since` stays at the last
  sleep start timestamp.
- **Setpoint writes while asleep:** the normal policy path (`if want_sleep`)
  pokes the setpoint dead-man, clears `last_sent` (forcing a fresh send on
  the first awake tick) and **writes nothing**. Exceptions that run before
  or outside that branch can still enqueue a **0 W** write during sleep:
  the early hard-limit breach check (`apply_safety(0, "hard limit: battery
  level limit reached")`, runs when SOC exceeds the hard-limit cap before
  `want_sleep` is evaluated), manual-boost/external-directive end cleanup,
  and startup/CAN-bank or stale-telemetry watchdog zero paths (some of
  these check `!sleep.sleeping`, some don't). Against switched-off
  inverters such a 0 W write gets no FC16 echo and journals a timeout until
  wake — harmless, expected, and not a reason to restart the service.
  Non-zero policy requests do not get through while sleeping
  (`ensure_startup_zero` refuses `"inverters are sleeping"`).
- **Wake takes ~15–25 s; first write after wake often fails once and
  recovers.** Policy clears `last_sent` during sleep and immediately sends
  a setpoint on the tick `want_sleep` turns `false` — before the 1 s sleep
  thread has necessarily finished switching `inverter_*` to `1`, and
  while inverters are still in their ~15–25 s Modbus boot window. On v0.33.7
  (which labelled wakes `slot ended`) this looks
  like: `inverters on (slot ended)` → within ~10 s `write max_power=0
  partial: 1 ok, ["inv0: read block: timeout"]` (or 2 of 3) → ~10–15 s later
  `written+verified` / `verified on 3 inverter(s)` and `read cycle` clean
  (same sequence on v0.33.8+, with the wake line naming its real reason).
  Policy's unverified-write retry (`retry` every few policy ticks while
  `confirmed_w != reg`, rate-limited by `min_write_interval_ms`) clears
  this on its own. **Do not restart Driver for these brief post-wake
  timeouts.**
- **`STOP_ZERO` right after wake with all inverter channels configured.**
  With all three physical channels in `inverter_ports` (`USB3`/`USB0`/
  `USB2` on a 3-channel unit), non-zero setpoints are held by
  `ensure_startup_zero` until `sleep.sleeping` is false **and** every
  configured port is attached and verified at 0 W for the current wake
  (`sleep.since` + bus mapping). While one channel is still booting or off
  the bus, non-zero requests log `STOP_ZERO: configured inverter
  port(s) missing or duplicated: …` (rate-limited to once per minute in
  logs) or `STOP_ZERO: setpoint zeroing incomplete`; `0 W` requests are
  not blocked. Once every configured port re-attaches via the 30 s
  re-probe (or initial probe), the next non-zero request zeroes and
  verifies all attached ports and admits non-zero power for that wake.
  `STOP_ZERO` still failing minutes after all inverters are answering
  Modbus points to an attached-port or `inverter_ports` mismatch — check
  the port list named in the message against `/dev/ttyCH9344USB*` reality.
- **Restarting Driver wakes a sleeping/dozing unit and resets doze
  hysteresis.** `telem` and `DaylightGate`/`SleepController` state are
  in-memory: a new process starts with `s.sleep.sleeping = false` and
  `SleepController` `sleeping = false`, `desired.sleep = false`. With
  `hardware.inverter_switches = true`, the poller's first `poll_mcu` tick
  immediately calls `assert_inverters_on` and switches inverters back ON
  (or auto-revert also brings them back within ~15–20 s if no re-assert
  runs), and `DaylightGate` starts fresh (`off = false`, `armed_since =
  None`) so dynamic doze waits at least another `doze_delay_secs`
  (5 min) of continuous idle before re-entering — and forgets hourly probe
  phase. Example sequence: doze offs at ~12:50:02 and ~12:54:55
  were followed by Driver restarts at 12:50:29 and 12:58:11 that put
  switches straight back to `1 1 1`. If you only want to check status or
  logs during doze, don't restart the service; if you intentionally want
  to hold it awake, prefer a temporary schedule override or disabling
  *Sleep when idle* while working on it (and re-enable afterwards).

The bleed estimate itself is measured in two windows: at setpoint 0
(whatever the battery loses) and at hold-range setpoints (the setpoint
that would zero the battery is `h − power_w`, which self-corrects the
hold when low-power conversion losses make the true zero-crossing
higher than the setpoint-0 bleed; upward corrections weigh more so an
undersized hold heals within minutes).

Telemetry events are mirrored to stderr, appended by the unit file to
`/root/emaldo-local/driver-stderr.log`: probe results, `serial connected 3
port(s)`, snapshot and write events are readable there without the web
login.

## Charge path: the BAK charge MOS

The packs' BMS has separate charge and discharge MOSFETs, and **the
charge MOS does not survive a pack power cycle**: after a power cycle
the packs sit with the charge path open — discharge keeps working, but
every charge setpoint verifies while 0 W flows — until the vendor
canapp's close command `7E 00 D3 01 05 <chk> 0D` is sent (`D3 06` opens
it; frame format in `emulator/fake_bak.py`).

The driver handles this itself: the CAN poller decodes BAK state
block 6, publishes `battery/charge_blocked` to MQTT, raises an error
event per pack when the open state appears, and — when
`control.writes_enabled` is on — re-asserts `D3 05` to the affected
pack (rate-limited to once a minute) until the state clears. With
writes disabled it alarms but does not transmit.

Recognizing the open charge path:

- Setpoint +3000 W `written+verified`, but battery power reads exactly
  0 W (not even the bleed — the electronics run off the grid) and SOC
  stays flat through the whole charge window.
- Discharge setpoints work normally (the discharge MOS is separate).
- Inverter register `0x0FB4` (battery V ×10) reads the **charger
  open-circuit voltage ≈ 55.6–55.8 V** (charging-voltage register
  `0x0FDA` = 560) instead of the pack voltage (~52.4 V) — the charger
  sits at its set voltage behind an open switch. This register is the
  cheapest charge-path diagnostic; no CAN needed.
- CAN truth: BAK basic-data **block 6 (state), byte[2] = 0x10**
  ("ChargeMOS −1" in the app's decode; bit map in `emulator/README.md`).
  Protection block 10 stays clean, cells balanced, temps normal.

Manual recovery (for the writes-disabled case): send the tunnel frame
`7E 00 D3 01 05 FE 0D` (type-7 DIN, single page, src 0) to each pack
address (17/18/19). The packs answer with an echo, block 6 byte[2]
flips to 0x40 (charging), and charge current flows within seconds.
There is no `cansend` on the box; a small SocketCAN C program compiled
with the on-box gcc does the job.

## Proactive current limiting (BAK pack-local cap)

Besides the inverter power setpoint, the packs expose a pack-local
current cap: **`7E 00 D3 01 07 <chk> 0D`** switches each pack into
current-limiting mode (~20 A), **`7E 00 D3 03 02 02 04 <chk> 0D`**
releases it (CHK = xor ^ sum8 of the body, `0D` = CR; same frame layout
as the charge-MOS `D3` commands). The pack reports its state in BAK
state block 6 byte[3] (`1` = limiting on, `0` = off), which the CAN
poller decodes into `CanBattery.current_limiting` and the bank aggregate
`battery/current_limiting`.

The driver toggles it from the measured bank current with hysteresis
(`policy.derate.proactive_current_limit`, on by default): apply above
`current_limit_trip_a`, release below `current_limit_release_a` after
`current_limit_holdoff_s`, rate-limited to one toggle per ~5 s per run,
and only when `control.writes_enabled`. This is independent of the
  derating clamp — it makes the packs enforce their own cap rather than
  only relying on the inverter setpoint. Each transition is logged
  (`battery` events) and published as the "Proactive current limiting"
  binary sensor in Home Assistant.

## Battery heating (heat film / cell warming)

Each pack carries a resistive heat film for cell warming (Emaldo documents
up to ~200 W per battery "briefly … in cold weather"). The vendor app's
`temperatureBalancer` drives it: it sends **`7E 00 E3 01 01 <chk> 0D`**
(film on) and **`7E 00 E3 01 02 <chk> 0D`** (film off) — same type-7 DIN
layout as the charge-MOS `D3` commands — and the pack reports its state in
BAK state block 6 **byte[5] bit 0x10** (`HeatedFilmStatusHeatingUp`; mapped
against the vendor decode in `emulator/fake_bak.py`, `ST5_HEATING`). Under
the **driver** that app is stopped and nothing commanded the films, so an
outside battery in winter would never warm itself — LFP cells cannot be
charged below `derate.charge_temp_min_c` and degrade quickly underneath.
The driver now carries its own guard.

The **"Battery is outside"** switch (`policy.heat_film.battery_outdoors`,
default off — Setup → Battery) masters the temperature guard. An outside
installation is cold, so the guard is live: it turns the films on while the
coldest pack temperature is below `on_below_c` (default 5 °C) and releases
them above `off_above_c` (default 10 °C, hysteresis), rate-limited by
`min_interval_s`. An inside, heated installation stays warm, so the guard
idles and the films are never commanded automatically. `mode`
(`auto`/`on`/`off`) force-overrides for testing and maintenance; a manual
on/off responds immediately but is still gated by `control.writes_enabled`
(dry-run notes the intent without transmitting, like the current limiter).

The guard runs in the CAN poller **through sleep as well**: the films are
pack-side (DC), powered from the pack and commanded over CAN, which stays
alive while asleep — sleep only switches the inverters (AC side) through
the housekeeping MCU, never the BMS. So a battery warming itself in pause
mode is unaffected by sleep. Verified on live hardware: a
bounded `7E E3 01` pulse to pack 1:1 flipped state block 6 byte[5] 0x10 to
heating and back to idle on `7E E3 02`, and the pack warmed even at 16–21 °C
— a direct command is not temperature-gated inside the pack. (The pulse ran
while the unit was awake; the sleep-independence is the architectural
argument above plus the already-live-verified fact that pack CAN telemetry
continues at 0.00 A through a sleep run.) `lce probe heat-film CAB SEAT
[SECS]` runs that bounded pulse itself with a dead-man OFF.

Status is published as `battery/heat_film_active` (plus per-pack
`can/batteries/<n>/heat_film_heating` and the diagnostic snapshot leaves),
the mode as `battery/heat_film_mode`; Home Assistant gets a "Battery
heating (heat film)" running sensor and a "Battery heating mode" select.
The web app shows a "Heating" row in the device tree, a per-pack "heating"
tag, and a status line under the Battery heating settings.

## The MCU link (sidecar / LoRa-IO controller)

This section is based on Emaldo's published GPL `mcu_driver` source package
(`mcu_driver-1.0.5`, repo
<https://github.com/local-control-for-emaldo/emaldo-power-core-gpl-sources>,
files `my_uart/din.c`, `din.h`, `mcu_drv.c`, `mcu_drv.h`, `imx_uart.c`,
`imx_uart.h`) and read-only checks on live hardware.

**Module version difference — read this before applying source details:**
on our reference unit's rootfs the running kernel module is
**`/root/bin/mcu_driver.ko` version `1.0.4`** (`srcversion=AB5DBD3973A884A17442E4E`,
loaded by `/etc/rc.local` lines 21–22: `insmod /root/bin/mcu_driver.ko`), and
`/sys/class/mcu/mcu1/mcu_version` reads `1.0.4` (sidecar firmware version).
Emaldo's GPL source drop is **`mcu_driver` version `1.0.5`** (`DRV_VERSION
"1.0.5"`, `MODULE_VERSION(DRV_VERSION)`). Open-gate strings and IO semantics
match what we observed live on 1.0.4, but 1.0.5 source comments explicitly note
lifecycle cleanups ("Creating them in mcu_open() used to leak a workqueue … on
every open/close cycle" — workqueues are now created once in `mcu_probe` and
torn down in `mcu_remove`), and 1.0.5's RX work calls `wake_up_interruptible`
where our live 1.0.4 binary did not wake blocking readers. So **where 1.0.5
source and 1.0.4 live behaviour could differ, the version is noted below**.
Do not hot-swap `/root/bin/mcu_driver.ko` on a running battery casually:
removing/reloading it tears down UART2/Din state and resets the sidecar link.

A few details from the source check that the subsections below do not cover:

- **The sidecar itself** is an STM32F1-class MCU running RT-Thread (firmware
  `1.0.4` on this unit); the kernel module is its Din/LoRa + remote-IO
  interface. **On PC1 (`PC1-BAK15-HS10`) the vendor app does not use Bmtp on
  UART3 for the sidecar at all** — its sidecar path is `sidecar.New` (sysfs +
  ymodem on `/dev/mcu1` over UART2), and Bmtp (`BmtMcu` on `McuAddr` =
  `/dev/ttymxc2`) is the separate HP5000 / `IotReader.Version()==1`
  architecture (see §"Why PC1 does not use Bmtp on UART3" below). Read-only
  Bmtp probes on UART3 get no answers because nothing is supposed to run
  Bmtp there on PC1.
- **Din answer masks map to MCU pins.** The IO-status report prints
  `mask = N, status = X` per pin in dmesg: **188/189/190 = inverter 1/2/3**
  (sysfs `inverter_0..2`), **191 = `ev_red`**, **198 = `ev_green`**,
  **199 = `con_power`**, **201 = `network_4g_power`**, **204 = the module's
  own supply**, **181 = backup battery charging**, **183 = DC input present**.
- **Power-off report (`0xA3`) sends SIGPWR — and `lce` now handles it.** On Din
  `DIN_CMD_REPORT_POWER_OFF`, the module calls `send_signal_to_user()`:
  `send_sig(SIGPWR, task, 0)` to every `user_pid[]` opener of `/dev/mcu1`
  (`SIGPWR`'s default action terminates the process). Before the poll thread
  opens the node, `lce` installs a `SIGPWR` handler (`powerfail::install`) that
  only sets an atomic flag (async-signal-safe); the main thread notices within
  ~1 s, logs the reason, flushes the event log to flash
  (`EventLog::flush_now`) and exits with status `75` (`EX_TEMPFAIL`), so
  systemd zeroes the setpoint (`ExecStopPost`, `TimeoutStopSec=120` covers it)
  and restarts the driver (`Restart=on-failure`; `ExecStartPre` zeroing is
  covered by `TimeoutStartSec=120`). What makes the MCU send `0xA3` is not
  visible in the source, and it has not been seen live (the handler is
  exercised by a unit test that delivers `SIGPWR` to a worker thread and by a
  simulate-mode run).
- **`lce` refuses Bmtp on `/dev/mcu1`.** `mcu_proto::is_mcu_driver_node`
  identifies the node by its char-device class
  (`/sys/dev/char/<maj>:<min>/subsystem` canonicalizing to `…/class/mcu`;
  verified live: `/dev/mcu1` is `243:0` with `subsystem -> /sys/class/mcu`),
  and `Client::open` returns an error pointing to `/dev/ttymxc2`, so `probe
  mcu`, `probe mcu-reset`, `--mcu-send` and `mcu_protocol` cannot use that
  node (the emulator's FIFO/pty stand-in is not a char device of that class
  and still works). With `mcu_protocol` left on for that node, the poller
  logs `"mcu_protocol ignored on …"` once, counts Bmtp as off, and keeps the
  gate fd held so the inverter switch writes still work.


### Port, node naming and why the device is `/dev/mcu1` on UART2

- The platform driver `mcu_driver` matches DT **`compatible = "fsl,lora-uart"`**
  — `&uart2` (`serial@21e8000`, `serial1` in `imx6ul.dtsi` aliases). It claims
  the UART in kernel space, so there is **no `/dev/ttymxc1` node**.
- The node name comes from the **serial alias ID**, not the char minor:
  `sport->line = of_alias_get_id(np, "serial")` = `1`, and
  `device_create(..., "mcu%d", sport->line)` creates **`/dev/mcu1`** while the
  char minor is `find_first_zero_bit` (**minor 0**). Symlink seen live:
  `/sys/class/mcu/mcu1 -> ../../devices/soc0/soc/2100000.aips-bus/21e8000.serial/mcu/mcu1`.
- Baud is hardcoded **`115200`** (`UART_BAUND 115200` and `imx_uart_set_clk`).
  `/dev/ttymxc2` is **UART3** (`status = "okay"` in `hp5000.dts`) — a different
  UART from the kernel driver's UART2. It is the default `McuAddr` string for
  the Bmtp `McuAddr` path, which `app` opens for Bmtp only in `Version == 1` mode
  (HP5000 `BmtMcu` feature or hosts without CH9344 ports) — **not on PC1 live**.
  Raw read-only probes on `/dev/ttymxc2` on the reference unit get **0 RX bytes**
  across baud rates from 4800 to 460800 (including the vendor default 57600) —
  see §"Why PC1 does not use Bmtp on UART3"; `mcu-reset` via `/dev/ttymxc2` is
  untested on live hardware.

### Exact Din frame format and command/IO codes (`din.c`, `din.h`)

`Din_data_packing` builds frames with an ASCII `"Din"` header:

| Offset | Length | Field |
|---|---:|---|
| 0 | 3 | ASCII `"Din"` (`44 69 6e`) |
| 3 | 2 | **`total_len` u16 big-endian** = `8 + payload_len` (total bytes incl. XOR) |
| 5 | 1 | `cmd` |
| 6 | 1 | `data_len` (payload byte count, u8) |
| 7 | `data_len` | payload |
| last | 1 | XOR of **all preceding bytes** from offset 0 (`STR_Calcxor`) |

Our earlier doc's "16-bit length echo" description was imprecise — it is a
big-endian total packet length at bytes 3–4 (`result[3] = (index+1)>>8`,
`result[4] = (index+1)&0xff`, where `index` ends right after the last payload
byte). RX parser `Din_data_analysis` scans for `"Din"`, reads `(data[3]<<8) |
data[4]` as big-endian length, checks XOR over `data[0 .. len-2]`, and walks
repeated `(cmd, data_size, payload...)` triplets starting at offset 5.

Commands and IO constants from `din.h` (GPL-2.0-only headers — facts listed
here, not copied C code):

- Commands: `0xF0` `DIN_CMD_SEND_LORA`, `0xF1` `DIN_CMD_SET_IO`, `0xF2` version,
  `0xF3` `DIN_CMD_GOTO_UPDATA` (goto update), `0xF4` get status, **`0xF5`
  `DIN_CMD_SET_POWER_OFF`**, `0xF6` get IO status, `0xF7` get MCU mode,
  `0xF8` get temperature. Reports: `0xA0` `REC_LORA` … `0xA6` `REPORT_TEMPERATURE`.
- IO IDs (sysfs attribute name on the left):
  - `inverter_0` → **`MCU_INVERTER_1_IO` = `0xBC`** (PB12); `inverter_1` →
    **`0xBD`** (PB13); `inverter_2` → **`0xBE`** (PB14). (Sysfs names are
    zero-indexed relative to the `MCU_INVERTER_N_IO` macro names — source
    `DEVICE_ATTR(inverter_0, … show_inverter_1, set_inverter_1)` confirms.)
  - `con_power` → `0xC7` (PC7), `network_4g_power` → **`0xC9`** (PC9),
    `ev_red` → `0xBF` (PB15), `ev_green` → `0xC6` (PC6).
  - **Not in sysfs** (only raw Din `0xF1`): `MCU_IOT_PWREN_IO` = **`0xCC`**
    (PC12 — the Linux module's **own power rail**; switching it off powers
    down your own computer — never poke it), `MCU_BATT_CHRG_IO` `0xB5`,
    `MCU_DC_DET_IO` `0xB7`.
  - `network_4g_power` (`0xC9`) is an official way to **power-cycle the 4G
    modem's power rail via the MCU** (useful for a hung SIMCom A76XX — cleaner
    than USB unbind alone for some hangs). It obeys the open gate, drops 4G
    connectivity while off (expected — use wired/LAN or Wi-Fi access to manage
    it), and restores connectivity when set back to 1.

### Open gate, concurrent-open bugs and keep-alive auto-reset watchdog

- **The open gate (`sport->users`).** Sysfs stores for `inverter_*`, `con_power`,
  `network_4g_power`, `ev_red`, `ev_green`, `updata_mode`, `mcu_status` and
  `mcu_status` power-off checks `if (sport->users <= 0)` → prints
  `"no user open driver"` and **returns `len` (success to `write()`!)** without
  acting. `users` is incremented on `open()` and decremented on `release()`.
  So `echo 1 > inverter_0` can exit 0 while doing nothing unless a process
  holds `/dev/mcu1` open. Our driver holds `mcu_gate` in `poll.rs` while
  `inverter_switches` is on and `mcu_protocol` is off. For manual sysfs access:
  hold an fd open (`exec 8<>/dev/mcu1`) in a shell that stays alive, or better
  do it while `lce`'s gate is held — with the caveat below about concurrent opens.
- **`mcu_rst` is NOT open-gated.** `set_mcu_rst` checks only `buf[0] == '1'`
  and immediately calls `mcu_rst()` — **any process can reset the sidecar even
  when nobody holds `/dev/mcu1` open**.
- **Reset pulse details and polarity mismatch.** `mcu_rst()` drives `rst-gpio`
  (`of_get_named_gpio(..., "rst-gpio")` = `GPIO1_IO2` = `gpio-2`) to
  `MCU_RESET_LEVEL = 1` for **`usleep_range(100000, 500000)` = 100–500 ms**
  (earlier doc said 35–500 ms; minimum is 100 ms), then back to 0. DT declares
  `rst-gpio = <&gpio1 2 GPIO_ACTIVE_LOW>`, but the driver uses legacy
  `gpio_set_value` (which **ignores DT active-low flags**) with `MCU_RESET_LEVEL 1`.
  Live testing on 1.0.4 showed no observable reset of Din answers from this
  pulse — treat `mcu_rst` as unreliable on this unit (and never write `'1'` to
  it expecting a safe no-op).
- **Holding the gate open arms an automatic hardware MCU reset watchdog.**
  `imx_uart_keep_live_timeout` runs **every 1 s while `sport->users > 0`**
  (armed when first opener arrives, deleted when `users` returns to 0). While
  not in `updata_mode`:
  - on `hardware_version > 100` (`P2_MB_HARDWARE_VERSION_SRTAT` = 100, comment
    "IoT2.3 hardware starts at 101") it sends `Din_get_temperature()` every
    second as a heartbeat;
  - after **5 s without any UART2 RX** (`last_receive_time + 5*HZ`), on hardware
    `< 100` it also sends `Din_get_mcu_mode()`;
  - after **>7 s without any UART2 RX** (`last_receive_time + 7*HZ`) it calls
    `schedule_work(&rst_work)` and logs `"keep live failed mcu rst"`. `rst_work`
    re-checks `now > last_receive_time + 5*HZ`, updates `last_receive_time`,
    and calls **`mcu_rst()` (hardware reset pulse of 100–500 ms)**.

  **Operational consequence:** our `mcu_gate` keeping `/dev/mcu1` open to enable
  sleep-switch writes also keeps this watchdog running. On a unit where UART2
  Din replies stop arriving for >7 s (deep sleep silence, sidecar wedge, wrong
  port state), **the driver module itself will pulse the sidecar's reset pin
  every ~7–8 s**. It can revive a wedged sidecar, but if sidecar resets disrupt
  `inverter_*` or `con_power` state during sleep, check whether gate-holding is
  triggering repeated `rst_work` (`dmesg | grep -E "keep live failed mcu rst|rst_work"`).
  On `hardware_version` above 100 every open also sends periodic `0xF8`
  temperature queries once per second.

- **Avoid opening `/dev/mcu1` concurrently from a second process.** In 1.0.5
  `mcu_open` calls `kfifo_alloc(&sport->rx_fifo, …)` **on every open** (without
  freeing an existing kfifo when `users` was already > 0 — leaking the old one
  and resetting `rx_buflen = 0`), calls `uart_init_buffer(sport)` (resets ring
  buffer indices mid-stream) and sends 3 Din queries (`Din_get_version`,
  `Din_get_status`, `Din_get_IO_status(MCU_ALL_IO)`). It also rejects a 21st
  concurrent opener with `-ENOMEM` (`USERS_MAX = 20`). So running
  `exec 8<>/dev/mcu1` from a manual shell **while `lce` is already holding
  `mcu_gate`** resets the driver's RX fifo and buffers out from under it.
  Prefer inspecting sysfs from `/sys/class/mcu/mcu1/` (reads work without any
  extra open of `/dev/mcu1` beyond the existing gate fd) and only use manual
  `/dev/mcu1` opens when `lce` is stopped.

### RX path: LoRa records, NOT raw UART bytes — why `mcu_protocol` fails on `/dev/mcu1`

Our earlier note here was backwards; the C source is unambiguous:

- **Writes on `/dev/mcu1` in normal mode are wrapped in a LoRa-transmit Din
  frame, not passed raw to UART.** `mcu_write` does:
  - if `sport->updata_mode`: `uart_send(recv_buf, count)` (raw UART ring buffer,
    max 512 B queued while IRQs off);
  - else (`updata_mode == 0`): **`Din_send_lora(recv_buf, count)`**, which calls
    `Din_data_packing(DIN_CMD_SEND_LORA (0xF0), data, length, …)` — wrapping the
    bytes in a `"Din"` `0xF0` `SEND_LORA` command to send **as a LoRa radio
    packet** (or LoRa modem TX queue), not as raw bytes on UART2.

  So when `mcu_proto.rs` wrote Bmtp `00 00 01 …` frames to `/dev/mcu1`, they
  were **wrapped inside Din `0xF0` LoRa transmit frames** — not sent raw to a
  UART Bmtp endpoint. That is why Bmtp over `/dev/mcu1` got no answers.
- **In normal mode, `/dev/mcu1` readers only receive `0xA0` `REC_LORA` payloads
  in fixed 32-byte slots — non-Din UART bytes are never delivered.** In
  `irq_work`, `rx_fifo` is only filled by `Din_data_analysis` when
  `updata_mode == 0`. Non-Din bytes fail the `"Din"` header scan and are
  **discarded, never queued to `rx_fifo`**. The **only** RX branch that calls
  `kfifo_in` in normal mode is `case DIN_CMD_REC_LORA` (`0xA0`) →
  `Din_lora_packet_fifo_in(payload, size, rssi, snr)` (notice the radio
  `rssi` and `snr` parameters!):
  - Drops anything with `size <= 0` or **`size > DIN_PACKET_LENGTH - 3` = 29
    bytes** (silently ignored).
  - Builds a **fixed 32-byte record** (`DIN_PACKET_LENGTH = 32`) initialized to
    `0xFF`:
    - bytes `0 .. size` = payload (`size` ≤ 29 B);
    - byte `size` = `rssi` (signed byte);
    - byte `size+1` = `snr` (signed byte);
    - bytes `size+2` through `30` (all remaining bytes before byte 31) = `0xFF`
      padding (none when `size == 29`);
    - byte **31** = **`size`** (`(int8_t)size`, the payload length).

  Even if a Bmtp response arrived encapsulated in `0xA0` LoRa reports, readers
  would have to **unpack each 32-byte record** (`n = record[31]`; payload is
  `record[0..n]`, and `size` must be ≤ 29) — a raw byte-stream parser like
  `mcu_proto.rs` cannot parse `/dev/mcu1` RX directly.
- **`rx_fifo` and read/wake semantics:**
  - `rx_fifo` is **256 bytes** (`RX_FIFO_SIZE 256` — fits only 8 full 32-byte
    slots at a time); `Din_lora_packet_fifo_in` drops new packets when
    `rx_buflen >= RX_FIFO_SIZE` (full), logging `kfifo_in fail,fifo is full`.
  - 1.0.5 `irq_work` calls `wake_up_interruptible(&sport->waitqueue)` at the
    end of processing if `sport->rx_buflen > 0`. Our live **1.0.4** binary's
    empirical behaviour was that blocking reads are never woken (`mcu_read`
    `wait_event_interruptible` blocks) — consistent with a 1.0.4 vs 1.0.5 RX
    wake difference — so continue to **use non-blocking / poll-with-timeout
    reads** (`serial.rs` already opens with `poll()` + timeout and tolerates
    `ENOTTY`). Note `mcu_poll` sets `POLLOUT` whenever `buf_lock` is free (it
    does **not** check TX ring space), so never treat writable `poll()` as a
    guarantee `write()` won't short-write.
  - `mcu_write` returns `Din_send_lora`'s `char` return value in normal mode
    (`uart_send` byte count truncated to signed 8-bit `char` on ARM): for a
    packed frame length ≥ 128, that becomes **negative** and is returned as an
    error from the kernel `.write()` syscall. Another reason to write only
    small framed messages on `/dev/mcu1` in normal mode.
- **Bottom line for `mcu_protocol`:** keep **`mcu_protocol` `false` on live**.
  The sidecar's Bmtp app layer is silent on `/dev/ttymxc2` in our tests and
  `/dev/mcu1` is a **Din/LoRa + remote-IO kernel interface**, not a transparent
  UART to a Bmtp peer. Enabling `mcu_protocol` only logs connect/timeout pairs.

### `mcu_status` and `updata_mode` — safety landmines (never write casually)

1. **`mcu_status` (sysfs):**
   - **Read (`cat`) is safe** (when `users > 0` it sends `Din_get_status()` and
     sleeps ~100 ms to let the report update cache): returns
     **`charge dc_input pwr_status`** — three space-separated integers
     (`sport->mcu_batt_charge_status`, `mcu_batt_dc_input`, `mcu_pwr_status`
     from Din `0xA1` report fields 2–4; `din.c` `Din_recv_io_batt_status` maps
     `(batt_per, charge, dc_input, pwr_status, con_power_status)`). It is the
     sidecar's power-supply status summary, **not** an inverter switch bitmask
     — `mcu.rs` only stores it as a display string, which is fine.
   - **Write is dangerous:** `set_mcu_status` calls **`Din_poweroff()` (`0xF5`)**
     when `strncmp(buf, "power_off", strlen(power_off)-1) == 0` — with the
     `strlen-1` bug that compares **8 bytes**, so **any string starting with
     `"power_of"`** (e.g. `"power_off\n"`, `"power_of"`) triggers it (with an
     opener holding `/dev/mcu1` open). Other writes are ignored. Never write
     test strings to `mcu_status` on a real battery.
2. **`updata_mode` (sysfs or ioctl) — enters sidecar MCU firmware-update mode:**
   - Reading `updata_mode` (`show_updata_mode`) is pure and side-effect-free
     (returns `0` or `1` — safe in `mcu.rs` `EXTRA_NODES`).
   - Writing `'1'` (`set_updata_mode`) requires an open gate and sets
     `sport->updata_mode = 1` **and calls `Din_updata_mode()` (`0xF3` — tell
     sidecar MCU to enter update mode)**. While `updata_mode == 1`,
     `/dev/mcu1` switches to raw `uart_send` / raw `rx_fifo` passthrough and
     the keep-alive timer stops polling temperature and **stops scheduling
     auto-resets** (intended for MCU firmware upload over UART2).
   - **ioctl landmine (`MCU_SET_UPDATA_MODE`):** `mcu_ioctl` handles only
     `_IOW('t', 0, int)` = **`0x40047400`**. The macro declares a 4-byte `int`,
     but `mcu_ioctl` does `copy_from_user(&st8, pval, sizeof(uint8_t))` — it
     reads **only 1 byte** (`st8`) and checks `if (st8 == 1) Din_updata_mode();`
     and then `sport->updata_mode = st8`. And `ret` is initialized `-ENOTTY`
     and **never set to 0** on this branch — so **the ioctl always returns
     `ENOTTY` to userspace even when it succeeded and just commanded the MCU
     into update mode**. Do not call ioctl `0x40047400` to probe for raw mode.
   - Host-side exit from `updata_mode = 1` without sending `0xF3` to the MCU:
     writing a value starting with something other than `'1'` (e.g. `0`) to
     `updata_mode` sysfs (with an opener holding `/dev/mcu1` open) sets
     `sport->updata_mode = 0` on the host driver and returns without calling
     `Din_updata_mode()`. (Whether the sidecar MCU itself exited its update
     mode is a separate question if a `0xF3` was already sent — power-cycling
     is the reliable hardware reset for sidecar.)

### `con_power` semantics (live-tested, dead-man armed — unchanged warning)

`con_power` (`0xC7`) writes are ACKed by the MCU (`mask = 199, status = 0/1`), but
`con_power=0` drops the whole battery-side CAN bus (flexcan bus-off) while the
inverters stay reachable over Modbus and the house meter stays flat — it gates
pack-side comms/AUX power, not the converter bleed. It can also open pack 3's
contactor, and the BAK BMS does not reclose it on its own (a module reboot does
not either) — only a full physical power cycle does. Pack 3's contactor gates
the converter's DC feed: while it is open the bleed is zero on all packs, and
once it recloses the full ~165 W (3.0–3.1 A, matching the battery display's own
reading) flows **through pack 3 alone** (packs 1–2 idle). A flat multi-amp
per-pack current lasting tens of minutes is this bleed, not pack balancing.

### Sidecar firmware & OTA (and the `mcu_driver` 1.0.4 vs 1.0.5 gap)

- **`ymodem` is in the live 1.0.4 `.ko` binary, NOT in Emaldo's 1.0.5 GPL source
  package.** Our earlier symbol RE of `/root/bin/mcu_driver.ko` (1.0.4) found
  embedded `ymodem_send` / `ymodem_updata` symbols. Emaldo's GPL drop for
  `mcu_driver` **1.0.5** contains only `mcu_drv.o din.o imx_uart.o` in its
  `Makefile` (`$(PROJ)-objs := mcu_drv.o din.o imx_uart.o`) and **no `ymodem`
  functions appear anywhere in that source tree**. So the 1.0.5 GPL source
  corresponds to a 1.0.5 module built from those three translation units
  (simpler/different from the 1.0.4 binary shipped on this rootfs), and if you
  compiled and installed 1.0.5 from that source you would **lose the 1.0.4
  kernel-embedded ymodem sender** while `Din_updata_mode` (`0xF3`) is still
  present. Another strong reason **not to overwrite `/root/bin/mcu_driver.ko`**
  on a stock system with the 1.0.5 build.
- **Sidecar firmware update transport:** `/root/bin/ota` does **not** open
  a serial port itself — its `main.*` functions (`main.startUpgrade` `0x2d7da0`,
  `main.upgrade` `0x2d82ec`, `main.sdk` / `main.sdkAddr` globals) make it an
  **SDK client CLI** that submits upgrade requests to a daemon over an SDK
  address (it has no code references to `/dev/ttymxc2`). Sidecar firmware
  updates run inside `app` in
  `internal/hermes/peripherals/sidecar.(*Sidecar).UpgradeFirmware` (`0xc7a184`):
  it writes `"1"` to **`/sys/class/mcu/mcu1/updata_mode`** (switching UART2
  `/dev/mcu1` to raw passthrough and sending Din `0xF3`), exchanges **ymodem**
  frames (`ymodem.(*YModem).BytesWithHeader` / `Bytes` via `otaSend` →
  `devfile.Write`/`Read` on `/dev/mcu1`, logging `"ota send %d/%d"` and
  `"ota send EOT"`), and reads `updata_mode` back to verify. Sidecar OTA
  therefore runs as **ymodem on UART2 (`/dev/mcu1`)**, not over `/dev/ttymxc2`.
  The sidecar firmware carries a ymodem receiver (`ota_task`, `FLASHStatus`).
  Untested on live.
  ⚠ Recovery risk: a failed flash has **no remote recovery** — `mcu_rst` is
  unreliable on this unit, so the bootloader cannot be re-entered from Linux;
  a bricked sidecar also controls `iot_pwr` (`0xCC`, the module's own rail).
  Flashing anything requires a physical-access recovery plan (SWD notes in
  `RECOVERY_HARDWARE.md`).
- The published OTA `sidecar` artifact (1.0.4, `min_version` 1.0.3)
  is only an incremental/partial image (first ~36.6 KB; vector/const tables
  reference code up to `0x0800F525+`, ~25 KB missing — including the
  `communicate` frame callback and `lora` thread bodies and `con_pwr`/`iot_pwr`
  logic; whether a Bmtp server exists in this firmware is unconfirmed). The
  box caches no full images, and no Din/Bmtp/ymodem command offers flash
  readout. Live `/proc/mtd` is
  **empty** (no MTD flash devices registered — `hp5000.dts`'s `qspi`
  `n25q256a` node is not backed by an enabled QSPI controller driver in
  `hp5000_config`), so there is no on-board MTD NOR to harvest firmware from.
  Remaining route to a full image is physical SWD to the sidecar MCU (subject
  to RDP readout protection — see `RECOVERY_HARDWARE.md`).

### Why PC1 does not use Bmtp on UART3

Sources: `iot-v2.35.3-reference.bin` disassembly and Go type metadata,
`invdatatracker` DWARF, `mcu_driver-1.0.5` C source, `sidecar-1.0.4.bin` prefix
disassembly, and read-only raw serial probes on live PC1 hardware without
running the vendor app. Function addresses below are for v2.35.3 (the `57600`
baud default also holds in v2.36.8).

- **Product feature split: `BmtMcu` (Bmtp MCU) vs `Sidecar` (Din/LoRa sidecar).**
  In `internal/product`:
  - `(*features).BmtMcu` (`0x51a218`) returns `model == "HP5000"`.
  - `(*features).Sidecar` (`0x51a528`) returns `model != "HP5000"`.
  (`themis/master/foundation/techspecs.(*features).BmtMcu` at `0x8d0c58` also
  checks `"HP5000"`.) On `PC1-BAK15-HS10` (`/root/.model`), the product uses
  **`Sidecar`**, not `BmtMcu`.
- **`configs.InitModel` sets `McuAddr` for HP5000, not PC1.** In `invdatatracker`
  (`configs.InitModel` at `0x28c598`, `configs.Default` of type `configs.Conf`,
  `McuAddr` at offset `+0x120`), `McuAddr = "/dev/ttymxc2"` is written **only for
  `"HP5000"`**, whereas for `"PC1-BAK15-HS10"` (length 14) and `"VB1-BAK5-HS10"`
  (length 13) it writes the `/dev/ttyCH9344USB*` ports and leaves `McuAddr`
  untouched.
- **`app` only opens `McuAddr` (`/dev/ttymxc2`) for Bmtp in `Version == 1` mode.**
  In `iot.Start.func5`, the Bmtp `McuAddr` client block (`NewSerUdp` →
  `ProvideMcuConn` → `tower/connfork.New` → `ProvideMcuClient` → `ProvideMcu`,
  `0xe279a4`–`0xe27c90`) has **one external entry branch**: `beq 0xe279a4` at
  `0xe2749c` when `IotReader.Version() == 1`. When `Version != 1` it takes the
  `ProvideSpy` (`hermes_spy`) / `ProvideHermes` branch (`0xe274a0` onward) —
  peripherals over direct serial or Hermes rather than Bmtp through an MCU.
- **`IotReader.Version()` selects `Version = 2` whenever inverter serial ports
  or `HermesAddr` exist** (`rosetta/hardware/iot.(*manager).Resolve` at
  `0x519f34`; `Version()` returns the stored value):
  - `Version = 2` if `conf.HermesAddr` (`toml:"hermes_addr"`, flag default `""`)
    is non-empty, **or** `filesystem.FileExists` (`FileSystem` interface method
    `Fun[6]` at vtable `+36`) is true for a non-empty `conf.InvAAddr` / `InvBAddr`
    / `InvCAddr` (flags `inv-a-addr`/`inv-b-addr`/`inv-c-addr` defaulting to
    `/dev/ttyCH9344USB3`, `/dev/ttyCH9344USB0`, `/dev/ttyCH9344USB2`).
  - `Version = 1` only when `HermesAddr` is empty and none of those device files
    exist.
  - On PC1 with CH9344 present (`/root/config.toml` has no `mcu`, `hermes*` or
    `inv*` keys, and `monitor` passes `app` only `-ppid=<pid>` on the command
    line), `/dev/ttyCH9344USB0..3` exist → **`Version = 2`** → **`app` never
    opens `/dev/ttymxc2` for Bmtp**.
- **Why the vendor app emits Bmtp on `/dev/ttymxc2` in the QEMU emulator:** QEMU
  has no CH9344 USB bridge, so `/dev/ttyCH9344USB3/0/2` do not exist and
  `HermesAddr` is `""` → `Resolve` returns **`Version = 1`**. In that mode `app`
  uses the `McuAddr` Bmtp path (`/dev/ttymxc2`) and `ProvideSidecarModule`
  returns `sidecarm.Nop`. Emulator captures therefore show a mode PC1 does not
  enter on real hardware.
- **PC1's sidecar path in `app` is sysfs/Din + ymodem (`sidecar.New`), not Bmtp.**
  `ProvideSidecarModule` (`0xdc2c5c`) branches on `IotReader.Version()`: `== 1`
  returns `sidecarm.Nop`; `!= 1` calls `sidecar.New` (`0xc786b8`). `sidecar.New`
  opens `/sys/class/mcu/mcu1/{ev_red,ev_green,mcu_status,con_power,inverter_0..2}`
  (`Version()` does `os.ReadFile("/sys/class/mcu/mcu1/mcu_version")`) and opens
  `/dev/mcu1` only for `UpgradeFirmware` (ymodem in `updata_mode` over UART2).
  `app.log` having no Bmtp traffic and Din/sysfs working are both normal on PC1.
- **`McuAddr` baud rate when Bmtp is used (`Version == 1`):** `confparser` has no
  baud flag; `serudp.ParseAddr` (`0xd4592c`) splits a serial `McuAddr` on `":"`
  into `{Device, BaudRate}` (`BaudRate` at offset 8). Without a `:BAUD` suffix,
  `BaudRate = 0`, and `sockets/serial.buildOptions` replaces `0` with **`57600`**
  (`0x4db7e0`; v2.36.8 `serial.buildOptions` at file offset `0x5199f0`), opened
  8N1 (`Mode.Size = 8`). `serial.SetBaudRate` has no callers in `app`, and
  `monitor` launches `/root/bin/app` with only `-ppid=%d` (no `--mcu` flag). An
  explicit `"/dev/ttymxc2:9600"` in `--mcu` or `toml mcu = "/dev/ttymxc2:9600"`
  overrides the default. PTY-based serial captures do not reveal this baud
  because PTYs ignore termios speed settings, and `stty` on an unopened tty only
  reports the kernel's default termios (9600).
- **Live raw UART3 probe results on PC1 (vendor app not running, only
  `/dev/ttymxc2` opened):** a raw-termios reader with no platform-byte filtering
  records **0 RX bytes** for all of:
  - passive listens at 9600, 57600, 115200;
  - read-only Bmtp `Read*` frames (`0x1003`, `0x1005`, `0x1000`, `0x1011`,
    `0x1001`) at 4800, 9600, 19200, 38400, 57600, 115200, 230400, 460800;
  - read-only Din `GET_VERSION` (`0xF2`) / `GET_STATUS` (`0xF4`) at 9600, 57600,
    115200, and bare `\r\n` at 57600 and 115200.
  The i.MX6 side of UART3 works: live pinctrl maps `MX6UL_PAD_UART3_TX_DATA` and
  `MX6UL_PAD_UART3_RX_DATA` to `21ec000.serial` (`uart3grp`), and
  `/proc/interrupts` for `21ec000.serial` counts TX interrupts for outgoing
  frames. Nothing on the far end of UART3 answers on its RX line, consistent
  with PC1 not wiring UART3 to an active Bmtp/Din command endpoint.
- **Sidecar firmware UARTs (`sidecar-1.0.4.bin` prefix):** STM32 USART2
  (`0x40004400`, PA2/PA3) is initialized at `0x08004d5c` at 115200 8N1 with RXNE +
  IDLE interrupts enabled and a frame callback (`0x0800ce25`, in the missing
  tail) registered by the `communicate` thread init (`0x08004ca8`) — the UART2
  Din link. USART1 (`0x40013800`, PA9/PA10) has an init at `0x08008198` that
  enables `UE` only (no RX interrupt), and is otherwise written only by
  `0x08006438` (polling TX, `\n` → `\r\n`) from the `rt_kprintf` logger
  `0x0800668c` — a debug log console, used by `main` (`0x80009bc`) to print
  `"App        build time ..."` at boot. USART3 (`0x40004800`) is not referenced
  in the 36.6 KB prefix (any second-UART server code would be in the missing
  tail). `factorytest` `lora_test_tb` (`0x15f24`) confirms `/dev/mcu1` raw I/O
  is a LoRa radio channel: it writes the 16-byte `/root/.device_id` to
  `/dev/mcu1` and expects a 32-byte read back starting with that ID within 2 s.

## Decisions and traps (why the operation looks like this)

- **Vendor-app detection** compares `/proc/<pid>/exe` to `/root/bin/app`
  exactly — `pgrep -f /root/bin/app` matches any process that merely
  mentions the path (probes, scripts) and flips the role decision at
  random.
- **CH9344 node numbering is not stable.** The kernel can expose eight
  `ttyCH9344USB*` nodes for one 4-port chip. `HardwareConfig::resolve`
  maps the profile onto the *present* nodes by relative layout; a port
  is kept only if it answers Modbus. The liveness probe interleaves FC03
  `0x0FD8 x6` / `0x0FA0 x2` (HiSolar) with `0xFE06 x2` (BST on the configured
  slave and on `0xFF`) after a 60 ms post-open settle, using quiet-settled
  reads — single-register FC03 is refused by the framing quirk
  (`REGISTERS.md`), and a probe of `0x1012` is meaningless over RTU (it
  is an MCU Bmtp command, not a register). While the driver owns the
  ports, do NOT run anything else that opens them (`--state-dump`,
  `--rs485-probe`, an external Modbus tool): a second open of a live
  CH9344 node wedges the port, the driver's hot re-probe then times out
  and drops the inverter to "silent serial nodes ignored" — the bank
  shows 3→2 inverters; restarting the driver recovers all three.
- **Sleep/doze logs and counters need context (see the
  [Doze mechanics guide](#doze-mechanics-cycling-and-behaviour-updated-for-v0338)).** During Sleep,
  `read cycle: hisolar blocks ... timeout` warnings are expected and
  `inverters` telemetry retains last pre-sleep values — check
  `sleep.sleeping` (MQTT `sleep/sleeping`), not `inverters[].running`.
  On v0.33.8+ `inverters on (...)` names the real wake cause (on ≤ v0.33.7
  it always said `(slot ended)`). One `partial`/timeout setpoint
  write in the first ~20 s after wake is normal boot lag and self-heals.
  Restarting Driver mid-Sleep wakes the switches via `poll_mcu` and resets
  `DaylightGate` timers; `inverter_switches` must stay `true` so `mcu_gate`
  holds `/dev/mcu1` open (otherwise MCU switch writes drop silently and
  `sleep.sleeping = true` can be reported while inverters stay on).
- **`mcu_protocol` stays false on live.** Bmtp on `/dev/mcu1` fails by
  construction — writes become LoRa transmit frames and readers get only
  32-byte LoRa RX slots — and `lce` refuses to open that node for Bmtp at
  all (logs `"mcu_protocol ignored on …"` once and counts Bmtp as off,
  keeping the gate fd held). On PC1 live Bmtp on `/dev/ttymxc2` is also dead:
  vendor `app` itself never opens it (`Version == 2` when CH9344 ports exist),
  and raw-byte probes got **0 bytes at 57600 and 7 other bauds** as well as to
  read-only Din/CR-LF — so it is not a baud or `lce` framing mismatch. Din IO at
  115200 on UART2 answers. Enabling `mcu_protocol` on a genuinely Bmtp-capable
  port (HP5000 `BmtMcu` or `Version == 1` mode) still only makes sense in a
  controlled window (the MCU is single-master).
- **Never write MCU switch sysfs without an opener — and avoid a second
  opener while `lce` runs:** switch writes (`inverter_*`, `con_power`,
  `network_4g_power`, `ev_*`) drop silently with `no user open driver`
  unless a process holds `/dev/mcu1` open. However `mcu_open` resets the RX
  kfifo/buffers on **every** open, so opening `/dev/mcu1` manually from a
  shell while `lce` already holds `mcu_gate` resets the driver's buffers.
  Read sysfs freely (reads don't need the gate); for writes, use the
  driver's own controls or stop `lce` first before doing `exec 8<>/dev/mcu1`.
  **Never write to `mcu_status` (`power_of…` powers off via MCU `0xF5`),
  `updata_mode` (`1` triggers `0xF3` MCU update mode) or `mcu_rst`
  (not open-gated).**
- **`con_power=0` drops the battery CAN bus** (pack-side comms/AUX
  rail) and can open a pack contactor; it does not affect the inverter
  bleed. Always arm a dead-man restore and watch flexcan state.
- **Live observation without the web login:** telemetry events go to
  stderr (`/root/emaldo-local/driver-stderr.log`), and `--can-probe` /
  `--can-poll` coexist with the running service on SocketCAN. The full
  telemetry is also on the HA Mosquitto broker under
  `emaldo/powercore/#` — any MQTT client with the broker credentials
  (from the `mqtt` config section) can subscribe from another host, and
  `emaldo/powercore/cmd/#` accepts the command set in
  `app/src/commands.rs`.

## Reserve recharge (hysteresis around the reserve)

Holding the battery exactly at its reserve costs a trickle: on the reference
battery the standby drain plus fixed inverter losses are about 130 W, so a
setpoint below roughly 150 W puts almost nothing into the pack (measured: 48 W
no effect, 97 W net -12 W, 145 W net 0 W, 200 W net +68 W, 297 W net +168 W).

With `policy.reserve_recharge` (default on) the battery may sink below the
reserve and is then brought back in one go:

- below `reserve - start_percent` (1 %): charge in the cheapest quarter-hours
  within `window_minutes` (120), as many as the missing energy needs;
- below `reserve - band_percent` (2 %), with no prices, or when the window ends:
  charge at once;
- charge power `power_w` (500 W in total), capped by the charge limit; the
  cycle runs until the reserve is reached. Sleep is switched off while it runs.

The fuse guard and the hard limits still apply. The web UI shows the power in
watts (whole bank).

## Known faults

- **Battery silently stops charging after a pack power cycle** — the BAK
  charge MOS stays open until `7E D3 01 05` is sent. The driver detects
  and re-asserts this itself while `control.writes_enabled` is on (see
  "Charge path: the BAK charge MOS"); with writes off it only alarms.
  Diagnostic: `0x0FB4` reads ~55.8 V (charger open-circuit) instead of
  pack voltage, or `battery/charge_blocked` on MQTT.
- **`monitor` fails** if stopped directly rather than through `monitor-dog`;
  `systemctl reset-failed monitor` before starting it again.
- **`emaldo-access`** (the vendor's reverse SSH tunnel) restart-loops when its
  remote endpoint refuses the forward; the direct SSH path is unaffected.
