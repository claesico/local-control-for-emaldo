# External car charger over OCPP 1.6J

The driver can run one external OCPP 1.6J charge point (Zaptec Go, Go 2 or
Pro, or another OCPP 1.6J wallbox) as the charge point's *central system*:
the charger connects to the driver over the LAN instead of a cloud or a home
assistant. This is for a charger wired on the house side — it is not the
Emaldo's own EV charging gun (`ev.rs`, the serial Modbus gun).

Off by default (`policy.ocpp_charger.enabled = false`). While off, no OCPP
port is opened at all.

## Setup

1. In **Base information → General** tick **External car charger (OCPP 1.6J)**.
   The listener starts on port **8887** (change it in the **EV charger** tab;
   a driver restart is needed after a port change — the UI says so when it is
   pending). The **EV charging** and **EV charger** tabs appear whenever
   either the built-in gun or the external OCPP charger is enabled, and show
   the sections for the chargers that are on.
2. Point the charger's OCPP server at the driver: `ws://<driver-ip>:8887/<any-id>`,
   sub-protocol `ocpp1.6`.
3. Optional: set a password. The charger sends it as HTTP Basic auth (OCPP
   security profile 1). Without a password, any device on the LAN can start
   and stop charging.

With this the charger's charging control no longer needs its vendor cloud
or a home-assistant bridge: start, stop and the current limit all come
from the driver. Note that Zaptec keeps its cloud link alive even in OCPP
mode — for operational logging, support and firmware updates — so the
cloud leaves the control loop but the box still phones home unless you
block it at the firewall (which also stops Portal configuration and OTA).
Zaptec's own requirements (docs.zaptec.com, Nov 2026):

- **Enablement**: "Allow OCPP 1.6J" must be granted to the Zaptec Portal
  user group; the authentication type is switched per installation in
  Portal → Settings → Authentication, and that is where the central
  system URL goes: `ws://<driver-ip>:8887/ocpp` — Zaptec appends the
  serial itself, and the port can be given in the URL (defaults 80/443).
- **Firmware**: Go EU ≥ 2.4.2.4, Go UK ≥ 2.5.1.0, Go 2 ≥ 3.2.1.0, Pro
  (serials ZPR080000+ and ZPG) ≥ 7.5.4.0. Below that, a support ticket
  with the serial gets the OCPP-capable firmware released.
- In OCPP mode the Zaptec app and cloud-registered RFIDs are bypassed for
  charging: sessions run over the OCPP link (plug-in start and RemoteStart
  both work; the driver accepts any id tag).
- The boot notification identifies OCPP-mode boxes as
  `"chargePointModel": "Zaptec Go OCPP"`.
- Metering: the Go/Go2 and Pro report `Energy.Active.Import.Register`,
  `Power.Active.Import` and `Current.Offered` (not `Power.Offered`, not
  SoC). The Go's `MeterValueSampleInterval` defaults to 0 — silent — so
  the driver sets it to 10 s (with `MeterValuesSampledData`) once on every
  connection — even one that reconnects without a new `BootNotification` —
  and additionally sends `TriggerMessage(MeterValues)` each tick while a
  session runs. Charge points on native OCPP answer with `Current.Import`
  per phase when the sampled-data list requests it; if a model refuses the
  list, that refusal is written to the driver's event log. Charging profiles
  carry a `startSchedule` (Zaptec rejects profiles without one), and
  `SecurityEventNotification` is acknowledged so the box does not resend it.

## Is the charger behind the grid meter? (the important question)

The external wallbox can be wired two ways, and Settings asks which:
**"The charger's draw passes the grid meter"**
(`policy.ocpp_charger.in_grid_meter`, default: yes).

- **Behind the meter (default).** The meter already sees the car, so the
  shown grid and household figures include it automatically — nothing is
  added and nothing needs correcting. The fuse math removes the car's own
  power from the meter reading so the car does not count against itself.
- **In front of the meter** (a separate feed the grid meter does not see).
  The meter reading excludes the car, so the driver adds the charger's
  reported draw to the *display* figures — the grid and household
  consumption on the Overview and the grid/load lines of the history
  graphs — making them read exactly as with behind-the-meter wiring. After
  the setting, the wiring is invisible in every graph and number.

  Control paths keep the raw measured figures and add the car where their
  rules need it:
  - does not subtract the car's power when computing the raw house load
    (the car never makes the house look negative);
  - adds the charge point's reported per-phase currents to the fuse watch
    (meter + charger per phase must stay under the fuse limit); and
  - the PV-excess and fuse-room math for the car itself does not count the
    car against its own draw.

  Note: the fuse watch can only see the charger's current when the charge
  point reports `Current.Import` per phase; where it does not, the metered
  check plus the configured maximum current are the guards. The bought/sold
  ledgers — the quarter-hour table and the daily imported/exported
  counters — are **connection-point** figures: a front-of-meter wallbox's
  draw nets into them (against export first), so they show what the grid
  connection actually exchanged.

## What the driver does

Every 5 seconds it decides, from the main meter and the battery
(`ev_control.rs`):

- **Pause charging**: stops the running charge and holds the car until
  resumed (EV charging tab or `POST /api/v1/ocpp {"action":"resume"}`).
- **Charge mode** (`charge_mode`, matching the built-in gun's modes plus one
  of its own):
  - `schedule` (default): the night window and price rules below.
  - `cheapest`: charge in the cheapest hours of the next 24 h so
    `target_kwh` is delivered by `ready_by` (local time, `HH:MM`; empty
    ready-by = no deadline). Same greedy plan as the built-in gun's
    Cheapest hours mode.
  - `pv_excess`: charges only from export surplus (never buying grid power
    for the car), tracking surplus between the min and max current.
  - `manual`: waits for **Start** (with the per-phase current slider) or
    **Charge now** on the EV charging tab (`{"action":"start","current_a":N}`
    / `{"action":"stop"}`).
  - `direct`: charge whenever a car is plugged in, whatever the price. The
    charge point *pushes* its plug-in state (OCPP `StatusNotification`,
    `Preparing`); the driver remote-starts (`RemoteStartTransaction`) on its
    next 5 s tick, so charging begins seconds after plugging in. The fuse,
    fresh-meter and battery-discharge safeguards still apply. A house-side
    wallbox keeps its own grid power through inverter sleep, so plug-in and
    start also work while the battery sleeps. (The built-in gun has no
    equivalent: it is powered from the inverter rail and its serial link is
    polled, not pushed, so during sleep it reports nothing and a plugged-in
    car is picked up only once the inverters wake.)
- **Priority**: "Battery first" gives the car what the battery's grid
  charging leaves; "Car first" gives the car the room and the fuse guard
  cuts the battery back.
- **Max / min current**: the car's limit is the fuse room, capped at the
  configured max current (6 to 32 A, `TxDefaultProfile` in A) and at the room
  left on each phase the car actually uses (a single-phase car is limited by
  its own phase only; phases it does not use never limit it). A lower limit
  is sent at once; a higher limit is sent only when it is at least 2 A above
  the limit in force and 60 s have passed since the last profile, so house-
  load swings and passing clouds don't make the charger flicker. When the
  room falls below the configured min current (default 6 A), a running charge
  is **paused** (`SetChargingProfile` with a 0 A limit — the session stays
  open and resumes when room returns) instead of being stopped and restarted.
  If a charger refuses a 0 A limit (`Rejected` or `CallError`), it falls back
  to ending the session until the next reconnect. A passing cloud in
  `pv_excess` mode also pauses rather than stops a running charge.
- **Main fuse watch**: the car is limited to the room under the fuse
  guard's limit. A stale meter — or a phase over its fuse limit while the
  car's own phase currents are unknown — stops a running charge at once.
  With the car's phase currents known, an overload lowers the car's limit by
  exactly what the phase is over (or pauses at 0 A when that is below the
  min current). (Per-phase cap, pause-instead-of-stop, raise rate-limiting,
  restart dwell and stall recovery ported from `@klaparp`.)
- **After a stop & stalled-charger recovery**: a new start waits **2 minutes**
  after any stop so the car and charger can settle; a stop the charger
  accepted but has not carried out is repeated once a minute (not every 5 s).
  If a transaction is open, the car draws under 100 W, the charger reports
  `SuspendedEVSE` or `Current.Offered` 0 A, and a current > 0 A was sent for
  **15 minutes**, the session is restarted ("The charger offers no current:
  restarting the session") — 3 tries in a row, then once an hour; drawing
  power or unplugging resets the count. Deliberate 0 A pauses and
  `SuspendedEV` (car finished) are not treated as stalls.
- **OCPP log lines** (`driver-stderr.log`): all `ocpp:` lines start with the
  UTC time; `MeterValues` frames are logged as a one-line summary (latest
  power, per-phase current, offered current and energy); and a phase over its
  fuse limit logs `fuse overload: grid L1/L2/L3 …, limit …, car …, phase cap
  …, decision …` at most once every 10 s.
- **Charge from battery discharge** (off by default): while the battery is
  supplying the house beyond 0.2 A (~138 W — normal ~70 W idle drain does
  not count), the car waits unless ticked. With the charger wired outside
  the battery this is a policy choice, not a physical one — the car cannot
  drain the battery either way.
- **Night window and price rules** (`night_start`/`night_end`, local time,
  may cross midnight; equal start and end = no window):
  - Inside the window, `schedule_mode` is `cheap_only` (cheapest 30 % of the
    next 24 h of VAT-inclusive import prices), `avoid_high` (anything except
    the dearest 20 %), or `follow_schedule` (whenever the window is open).
  - Outside the window, `outside_mode` is `low`, `not_high`, or `off`.
- **Charge now**: the EV charging tab's *Charge now (N h)* button
  (`POST /api/v1/ocpp {"action":"charge_now"}` / `"cancel_charge_now"`)
  skips the night window and price rules for the configured duration
  (`charge_now_hours`, 1–24 h, default 4 h). It still obeys the main fuse,
  the fresh-meter check and the battery-discharge rule, and is kept in
  `ev_charge_now.json` beside the config across restarts.
- **No car connected**: when the charge point reports `Available`,
  `Faulted`, `Unavailable` or `Unknown`, the driver holds instead of
  re-sending a start every 60 s (which makes a Zaptec beep each time). A
  start refused by the charger (`Rejected` or a CallError) is shown as
  "start refused by the charger".
- **Open and finished transactions**: the open transaction id, id counter
  and "finished" mark are kept in `ev_transactions.json` beside the config
  and across reconnects, so a reconnect or driver restart never issues a
  duplicate start or loses the ability to stop the session. When the car
  reports `SuspendedEV` with under 100 W draw for 60 s, the charge counts as
  finished: the transaction stays open (skipping schedule, price and
  battery-discharge stops) so the car can ask for power later (e.g.
  preheating), still under the fuse and meter safeguards. Live power and
  current readings are cleared when the transaction actually ends.
- **Read-only mode**: with `control.writes_enabled = false` (or
  `--read-only`), no OCPP commands (settings, profiles, starts, stops or
  triggers) are sent to the charge point.

Below the min current a running charge pauses (0 A limit, session kept open)
until enough room returns.

## Running the built-in gun and an external charger together

When both chargers are enabled in **Base information → General**, the
**Allow both chargers at once** setting (`hardware.ev_allow_both`, default
**off**) controls whether they may charge simultaneously:

- **Off (default):** only one charger runs at a time. A running built-in
  session blocks new OCPP starts, and a running OCPP transaction blocks new
  built-in starts (an already-running built-in session is never stopped by
  OCPP activity). Pressing **Charge now** on the OCPP charger pauses a
  built-in *automatic* session until it ends; manual built-in sessions are
  never preempted.
- **On:** both chargers may charge at the same time, each capped by its own
  fuse limiter. If the household main fuse is unset or smaller than the two
  chargers' combined maximum current (e.g. 16 A fuse with two 16 A
  chargers), a warning is shown in the EV charger settings and next to the
  toggle there, and logged in Events.

The toggle itself (**Allow both chargers at once**, `hardware.ev_allow_both`,
default **off**) sits in the **EV charger** settings tab under *Charging with
both chargers*, shown once both chargers are enabled; it saves as soon as it
is ticked.

Shared settings across both chargers: the same price/schedule modes —
Manual / PV excess / Cheapest hours (`ev_ready_by` + `ev_target_kwh` on the
gun, `ready_by` + `target_kwh` on OCPP) / Scheduled (window and price rules) —
min current (`ev_min_current_a` 6–16 A on the built-in gun, `min_current_a`
6–32 A on OCPP), max current (`ev_max_current_a` up to 16 A on the built-in
gun, `max_current_a` up to 32 A on OCPP), phases, and a configurable
**Charge now** duration (`ev_charge_now_hours` / `charge_now_hours`, 1–24 h,
default 4 h). The built-in gun's Scheduled mode reuses its auto-start window
(`ev_window`, `HH:MM-HH:MM`) as the charge window, with the same price rules
as OCPP (`ev_sched_mode` inside, `ev_outside_mode` outside; an empty window
applies the inside rule all day). The gun also exposes `ev_window` for the
other auto modes as before.

The car's shown draw (`vehicle_w` on the overview and e-ink row, and the
figure the EV-from-battery rules work on) is **both chargers together**:
with single-charger-at-a-time the running charger's power *is* the car's
draw, and with "allow both" the two are summed. The wallbox's own draw is
included in the shown grid and household figures either way (see the
metering section above). Sleep is only
held off by the **built-in gun** (it is powered from the inverter rail);
the external wallbox keeps its own grid power through sleep, so its
charging neither needs the inverters nor blocks sleep.

## Limits

- The car is not balanced per phase. The room is the total under the fuse
  limit; a phase over its limit stops the car at the next meter reading (5 s).
- A charge point that does not report `Power.Active.Import` gives the car
  a power of 0 W, so the room is overestimated. Zaptec Go sends it.
- Charging profiles on Zaptec Go are documented for the Go 2 and by evcc;
  the documentation does not give the unit for the Go. Check the first charge.
- One charge point at a time; a second connection replaces the first.
- The wire is plain `ws://` on the LAN: no TLS, no charge-point whitelist.
  Set the password.

## Endpoints

`GET /api/v1/ocpp` — status, charge point, vehicle, settings.
`POST /api/v1/ocpp` — `{"action":"pause"|"resume"|"start"|"stop"|"charge_now"|"cancel_charge_now"}`
(`"start"` takes optional `"current_a"`) or
`{"settings":{enabled, charge_mode, ready_by, target_kwh, max_current_a, min_current_a, phases, priority,
charge_from_battery_discharge, in_grid_meter, night_start, night_end,
schedule_mode, outside_mode, charge_now_hours, ocpp_port, ocpp_password}}`.
Admin only. `GET /api/v1/config` shows the section with the password masked.

For bench or first-charge checks, `scripts/ocpp_field_test.py` runs a
read-only `preflight`, a live `watch` of grid phases vs OCPP `MeterValues`
(with an automatic front-/behind-the-meter wiring cross-check once the car
draws > 1 kW), and a Markdown `report` of the OCPP exchange over SSH.

## Provenance

Protocol, server, control and driver modules (`ocpp.rs`, `ocpp_server.rs`,
`ev_control.rs`, `ev_driver.rs`, `web/ocpp_api.rs`) were copied from
Hannes Westman's fork (github.com/klaparp/local-control-for-emaldo, the
OCPP commits of 2026-12-10) and adapted: config section renamed to
`policy.ocpp_charger`, endpoint `/api/v1/ocpp`, and the meter-inclusion
question (`in_grid_meter`) added to the control math, the fuse watch and
the UI.

## Hardware validation (2026-12-20 – 2026-12-21)

**Tested end-to-end on real hardware, including a full overnight charge from
~60 % to 100 % SoC** (`emaldo-battery`, SE4, v0.33.1) with a **Zaptec wallbox
(`GPN032403`, OCPP firmware)** wired **in front of the grid meter**
(`in_grid_meter = false`), a **16 A main fuse** (80 % guard = 12.8 A), and a
**Volvo EX40** (3-phase 11 kW onboard charger):

- **Overnight full-charge run (2026-12-20 → 2026-12-21):** `schedule` mode,
  window 23:00–06:00 local (`follow_schedule` inside, `off` outside). The
  driver started the session automatically at window open and delivered
  **25.49 kWh in 4 h 07 min** (10 A offered, ~6.5 kW at 9.4–9.6 A/phase) with
  zero overloads or interruptions, reaching 100 % at **03:20 local**. After
  60 s of `SuspendedEV` below 100 W, the transaction was marked `finished`
  (`ev_transactions.json`: `"finished": true`) and kept open at 0 W — even
  after the 06:00 window closed (`Charge complete: waiting for the car to
  draw power`) — so the car can draw power later for preheating.

- **Link & metering:** WebSocket connect to `ws://<driver>:8887/ocpp/<serial>`
  re-arms `MeterValueSampleInterval=10` and `MeterValuesSampledData`
  (`Energy.Active.Import.Register,Power.Active.Import,Current.Import,Current.Offered`)
  on every connect, with or without a new `BootNotification`; both answered
  `Accepted`. `TriggerMessage(MeterValues)` every 5 s while charging was
  accepted and answered within ~200 ms.
- **Zaptec profile unit (open question resolved):** `SetChargingProfile` with
  `chargingProfilePurpose: "TxDefaultProfile"`, `chargingProfileKind: "Absolute"`,
  `chargingRateUnit: "A"`, `startSchedule`, and `numberPhases: 3` is **amperes
  per phase**. A 6 A profile drew `5.9 A` per phase (~4.07 kW); a 10 A profile
  drew `9.5–9.6 A` per phase (~6.6 kW, normal EV regulation margin below the
  limit). `Current.Offered` reported the profile limit exactly (6.0 A / 10.0 A).
- **Volvo EX40 phase ramp:** on a fresh start the EX40 first draws ~0.5–5.9 A
  on a single phase (L3) for ~20 s while its onboard charger checks in, then
  engages L1 and L2 for full 3-phase charging.
- **Plug / unplug / `Finishing`:** plugging in pushes `StatusNotification:
  Preparing`; unplugging mid-charge pushes `SuspendedEV` →
  `StopTransaction(reason: "EVDisconnected")` → `Finishing`, and the driver
  clears the open transaction and live power/current while keeping the energy
  register. After a ~10 s unplug it reports `Available` (driver holds with "No
  car connected") then `Preparing`. A quick re-plug right as `StopTransaction`
  is processed can leave the box in `Finishing`; Zaptec accepts
  `RemoteStartTransaction` directly from `Finishing` as well as `Preparing`.
- **Fuse guard & dwell:** with a ~2 kW house load on L3 (8.8 A), an armed 6 A
  start held with "Not enough room under the main fuse for the minimal car
  current" and fired automatically once L3 freed up; while charging, the car
  was capped to 10 A by the busiest phase (12.8 − ~2.1 A). Pause, web Stop,
  unplug and schedule stops all start the 2-minute restart dwell.
- **Display & statistics:** front-of-meter draw is added to the Overview and
  history grid/load figures; Vehicle, Grid and House/Addition in `ampere` mode
  show true per-phase amps on both the web Overview and the e-ink panel.
- **0 A pause quirk (fixed in v0.33.1):** during an active transaction, Zaptec
  answers `Accepted` to a 0 A `TxDefaultProfile`, briefly reports
  `SuspendedEVSE`, then restores the previous `Current.Offered` within ~0.4 s
  and keeps charging. The driver verifies 10 s after sending a 0 A pause that
  offered current and draw actually dropped; if not, it marks the pause
  refused and stops the transaction with `RemoteStopTransaction` instead of
  holding while the car overloads a phase.
- **Known limits on Zaptec:** OCPP 1.6 does not report the car's SoC (charge
  completion is detected via `SuspendedEV` with < 100 W for 60 s, keeping the
  transaction open for preheating), and `BootNotification` vendor/model fields
  are only populated if the wallbox reboots while connected.
