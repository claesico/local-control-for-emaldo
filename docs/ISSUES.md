# Open issues

Only problems that are **not yet resolved** are listed here. Resolved items are
deleted: their mechanics go into the current-state docs (`EV_PROTOCOL.md`,
`REGISTERS.md`, `FINDINGS.md`, `DRIVER_OPERATION.md`) and the change history into
`CHANGES.md`.

_Last reviewed 2026-12-23._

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

- **Field case (Leif, 2026-12, BST hardware, vendor `2.35.7 → 2.36.8`):** pack 2
  answered CAN discovery but emitted a constant `7C 80 0F 91 DC` frame with no
  valid BAK report (`battery=null`); packs 1 and 3 stayed healthy.
- **Did not revive it:** `lce probe mcu-reset` (live sidecar Bmtp is silent) and
  `lce probe can-reset 1 2` (`off_reply=[00]`, `on_reply=[01]`,
  `reporting_after=false`). Vendor reboot / "Konfigurera om" fixed local
  networking only.
- **What revived it:** vendor IoT-button reset (3 beeps → reboot → 2 beeps) +
  app recommissioning over **Ethernet** — all three packs returned. On Leif's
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
  balance-responsible party and a witnessed AC power-quality prequalification
  on the target installation. `gridrewards.allow_fast_fcr` defaults to
  `false` until the operator enables it after `gridrewards_benchmark` and a
  live rehearsal. Downward balancing (charging) requires a fresh grid meter
  (`hardware.meter_enabled = true`) for the hard-limits fuse guard.
- **Optional MCU `0x0016 InverterFcr` offload (not implemented):** only needed
  for units whose RS485 latency cannot meet FCR-D slew over Modbus (the
  tested 2-inverter HiSolar unit measured 100–112 ms verified writes).
- **Bridge role limitation:** preserves the vendor app's FCR stack only when
  a vendor-cloud path exists (vendor app ≤ v2.35.x only).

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
- The fixed `ev_fuse_reserve_a` (default 2 A) remains as before.

To confirm on the first real EV session: the battery charge should give up
room only while the car ramps (not for a full car), and no phase should
exceed the fuse limit as the car starts. Failing that, set
`ev_ramp_reserve_secs: 0` to disable the window and fall back to the fixed
reserve.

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
