# Open issues

Only problems that are **not yet resolved** are listed here. Resolved items are
deleted: their mechanics go into the current-state docs (`EV_PROTOCOL.md`,
`REGISTERS.md`, `FINDINGS.md`, `DRIVER_OPERATION.md`) and the change history into
`CHANGES.md`.

_Last reviewed 2026-12-17._

## 1. Unvalidated fields in the 0x0FA0 gauge block
- `0x0FB2` (constant ≈ −1550, purpose unknown), `0x0FBE` (temperature-ish,
  scale unconfirmed), `0x0FA5..0x0FAD` (names unknown), and the SOC candidate
  at byte `0x36` are still unvalidated (`REGISTERS.md` checklist). None feed
  live control; battery/grid truth is CAN + b-sensor. Low priority.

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
