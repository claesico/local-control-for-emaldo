# Serial/register map — recovered from the vendor binary

The register map below was recovered by static analysis of the vendor
binary (emaldo_iot_fw v2.35.x, go1.24.1 ARM; Ghidra + pclntab tooling in
`scripts/`).

## Bus architecture on the live Power Core 2.0

The inverter is reached over **Modbus RTU**, not through the housekeeping
MCU. The vendor app holds these ports on the live unit:

- **Inverters (A/B/C)** — `/dev/ttyCH9344USB3` / `ttyCH9344USB0` /
  `ttyCH9344USB2`, 9600 8N1, Modbus RTU **slave 1** on each (one UART per
  inverter). Confirmed live: the vendor app holds those ports.
- **b-sensor / grid meter** — `/dev/ttyCH9344USB1`, 9600, slave 1.
- **EV gun** — `/dev/ttyCH9344USB4`. It answers its own compact frames with
  the checksum's bytes reversed, not standard Modbus RTU (`EV_PROTOCOL.md`).
- **Batteries** — the three packs sit behind the **CAN cabinet bus**
  (`can0`, 500 kbit), bridged by `/root/bin/cabinet` into the FIFOs
  `/run/cabinet/1/{1,2,3}/{in,out}`. Wire format: BAK TLV in DIN type-7
  pages (see "Battery BMS" below and `emulator/README.md`).
- **Housekeeping MCU** — `/dev/ttymxc2` is UART `21e8000`; on the live
  unit the vendor `mcu_driver.ko` owns it and exposes it as the
  message-oriented char device `/dev/mcu1` plus `/sys/class/mcu/mcu1/*`.
  This link carries MCU version/status/IO (Bmtp protocol below). It is
  **not** the inverter data path; on this unit its inverter telemetry is
  silent even for the vendor app (Solar 0 / Grid 0 on its own display).
  On the emulator the UART is a pty exposed as `/dev/ttymxc2`.

The driver's live read path uses the CAN/BMS bus (passive listener) and
the MCU sysfs; its Modbus RTU poll path targets the CH9344 inverter ports
on the bench and in a controlled write window. The `/dev/ttymxc2` /
`/dev/mcu1` links are single-master: stop the vendor app
(`systemctl stop monitor-dog.service monitor.service; pkill -x app`)
before opening them.

## Inverter drivers: there are TWO families

The vendor firmware dispatches per model (`rosetta/hardware/inverter`,
`IsHisolar`). **Our unit reports `inverter_factory = HS` → HiSolar.**

| family | package | telemetry block | control registers |
|---|---|---|---|
| **HiSolar** (ours) | `hermes/peripherals/inverters/hisolar` (+ `hisolar40`) | **0x0FA0 (4000)** | **0x0FD3..0x0FF6** |
| INVT (other models) | `hermes/peripherals/inverters/invt` | 0x3600, 0x61 regs | 0x3018/0x3021/0x3631 |

The `0x3600–0x3660` / `0x3018` / `0x3021` values belong to the INVT
driver (`invt.(*adaptation).RegisterStartAddress` = 0x3600,
`RegisterDataMaxLength` = 0x61; `cloudr.setInvtInverterType` references
0x3018/0x3021). They do **not** apply to our unit.

## HiSolar (our unit) — binary-verified

Read tiers (`hisolar.(*Inverter).readDataTiered`):

| block | address | count | cadence |
|---|---|---|---|
| slow/full | 0x0FA0 (4000) | 0x2B (43) | slow tier |
| fast/power | 0x0FAF (4015) | 0x12 (18) | fast tier |

**Live-verified** (`--rs485-probe`, vendor app stopped): all three
inverters answer **FC03** `0x0FA0 x43` on slave 1. The fast tier `0x0FAF x18`
answers **neither FC03 nor FC04** over RTU on this firmware — the driver
degrades to slow-block-only instead of failing the poll cycle. The vendor
RTU client only implements FC03/06/16 (see "Facts"), so FC03 is the family
the unit speaks.

Values are **big-endian u16/s16** per register (Modbus wire order; the
vendor parser uses CONCAT11(hi, lo)). Gauge map of the `0x0FA0 x43`
block (live-validated; names confirmed against the vendor
`parsePowerFromCache` power struct +0x14..+0x3c and the
`hermes/hal/inverter` getters `RetrieveOutputToLine` / `InputFromGrid`
/ `InputFromBattery`, plus live charge windows; model string
`PC1-BAK15-HS10` — from `/root/.model`):

| Reg | Byte | Meaning | Evidence |
|---|---|---|---|
| 0x0FB1 | 0x22 | u16 echo of the 0x0FD8 setpoint | 3 → 1500 right after FC16 |
| 0x0FB2 | 0x24 | **grid frequency ×1000 (mHz, u16; 50000 = 50.000 Hz)** — the vendor's FCR/balancing frequency input (as s16, 50000 reads −15536 ≈ −1550). Decoded into `InverterState.balancing_freq_hz` | `hisolar.ReadBalancingData` @ `0xc5b1ac` (iot v2.35.x); `GRID_REWARDS.md` |
| 0x0FB4 | 0x28 | battery voltage ×10 (0.1 V). Doubles as the **charge-path diagnostic**: with the pack connected it reads pack voltage (52–54 V); with the BAK charge MOS open it reads the charger open-circuit voltage ≈ 0x0FDA/10 (55.6–55.8 V at 560) while current stays 0 | 52.8 → 53.6 V while charging; 55.8 V at 0 A = open charge MOS |
| 0x0FB5 | 0x2A | battery current ×10 (0.1 A), **+ = charge** | −1.0 → +25.3 A at +1.5 kW |
| 0x0FB6 | 0x2C | battery power W, **+ = charge** (vendor negates internally: its struct field is + = discharge) | −53 → +1356 W ≈ V×I |
| 0x0FBD | 0x3A | grid frequency ×100 | 4999–5005 |
| 0x0FBE | 0x3C | temperature-ish 0–60, scale TODO(validate) | — |
| 0x0FBF | 0x3E | **line/backup ("keep-on") output W** = vendor KeepOn channel (`RetrieveOutputToLine`) | 0 on idle unit (no EPS load); vendor parser flags >0 |
| 0x0FC3..0x0FC8 | 0x46..0x50 | vendor slow-parse B-struct (+0x26..+0x30); do NOT track grid or battery power on this model (no reaction to ±1.5 kW; grid truth is the b-sensor). Their ×10 rescale is gated on model string `HS_2_0`, which this unit is not | charge window: 0x0FC3 566→554 while grid moved +1.5 kW |
| 0x0FA5..0x0FAD | 0x0A..0x1B | slow-parse A-struct sampled values (×100 scale arg) | names unknown |

Grid and PV power are **not** in this block on this model: grid comes
from the b-sensor (`meter.rs`), and there is no PV hardware on these
inverters.

RTU framing quirks on this firmware (all handled in `app/src/modbus.rs`):
a **one-register FC03 is structurally undecodable** — the 7-byte request
is framed as 8 bytes by the inverter (it swallows the first CRC byte and
answers shifted), so the driver refuses single-register reads for every
caller and reads aligned blocks instead. Verification of an FC16 relies
on its 8-byte echo (address + count), not on a follow-up read. Read
timeouts are measured from after TX (`control.inverter_timeout_ms`), and
repeated no-op writes are skipped (`control.skip_noop_writes`) because
the inverter sometimes does not acknowledge them.

Control (holding) registers — every one is written by a named vendor
function with validation:

| register | vendor function | value |
|---|---|---|
| 0x0FD3 (4051) | `ToggleAlternatingCurrent` | 0/1 AC output — **no observable effect on this unit**: echoes and reads back (FC16 only, FC06 times out), but the bleed continues and charge flows identically with AC "off" (live-tested 10 min on all three inverters) |
| 0x0FD8 (4056) | `SetMaximumPower` | s16, vendor-clamped to ±3600 |
| 0x0FD9 (4057) | `SetMPPTMaximumPower` | s16 |
| 0x0FDA (4058) | `UpdateBatteryChargingVoltage` | voltage |
| 0x0FDD (4061) | `SetBatteryMaximumPower` | s16, vendor-clamped to ±3600 |
| 0x0FE0 (4064) | `UpdateBatteryChargingVoltage` | voltage (2nd) |
| 0x0FF6 (4086) | `ToggleBoost` | 0/1, only when model string = "HS_1_5…" |

Writes go through `writeRegister` (single, big-endian value) /
`WriteRegisters` / `BatchSetPowers`. Vendor-side write validation:
`(u16)(value + 3600) <= 7200` for the power limits.

**Live-verified:** FC03 `0x0FD8 x6` answers on all three
inverters; the live block read `[0, 3600, 560, 3600, 0, 0]` (max_power,
mppt_max, charge_V=56.0 V, ?, ?, bat_max=0) confirms the power registers
are **plain watts**, so the setpoint is written unscaled. The old
`control.power_scale` field was removed (it used to divide the setpoint by 10,
which made a "Max charge 10000 W" command charge at 1000 W, issue #20, and is
now ignored if present in an old config file). The wider
span `0x0FD3 x14` does NOT read (0x0FD3 is the write-only AC toggle), so
the driver's pre-write snapshot covers `0x0FD8 x6` only and skips
unverifiable registers rather than restoring fabricated zeros. An FC16
write of `0x0FDD=300` round-tripped live (`read_after 300`, held, restored
to the pre-test value); battery current did not change during the hold —
0x0FDD is a limit, actual flow stays the inverter's decision.

**Steering register (live-verified):**
`0x0FD8` `SetMaximumPower` is **signed watts, + = charge**. FC16 block
writes starting at `0x0FD8` (x6, or x16 spanning 0x0FD8..0x0FE7) are
accepted; single FC16/FC06 writes inside the block are not. `+3000` on
one phase drove pack currents −1 A → **+10…+12 A**; `−1500` → −6…−8 A;
restores verified. The register applies with ~1 s delay after the FC16
echo. The `0x0FD8 x16` span reads (intermittently on first try — retry):
`[0, 3600, 560, 3600, 0, 3000, 0, 10003, 1, 0, 0, 0, 0, 0, 0, 1000]`.
The three ports are phases of one M3P3 system on one battery bank.
An early reading of the discharge test as "the bank discharges only up
to house load because grid export is off" was wrong — the 0x0FDD cap
was blocking discharge (see "Export / selling" below).

**Charge cap (live-verified):** `0x0FDD` is a **signed hard cap** on battery
power — the inverter clamps flow to the cap's direction and magnitude, so it
must mirror the setpoint's sign. `0x0FD8=+1500` with `0x0FDD=0` leaves
battery current at −1.0 A on every port — charging is blocked. A single FC16
with `0x0FD8=1500` AND `0x0FDD=3000` on the same port drives **+25.3 A /
1.36 kW** into the bank (b-sensor 504→2021 W, CAN battery +1.22 kW,
register echo `0x0FB1`→1500). Discharge is symmetric (live-verified):
`0x0FD8=−3000` with `0x0FDD=+3000` produced **no discharge at all**; the
same setpoint with `0x0FDD=−3000` **exported 2.66 kW** on the written phase
(b-sensor phase A 310 W import → 2659 W export, phase voltage 232.8→235.4 V,
~16 s hold, block restored after). The driver's write paths therefore set
0x0FDD = setpoint inside the same FC16 block on every setpoint write
(`bus::write_setpoint_all`, `control.rs` RMW). Charge current flows through
the *written* port's DC side — gauge registers on the other two ports barely
move (only bank voltage rises), so register experiments must sample the same
port they write.

**Protection derating on top of the setpoint:** the driver does not write
a raw planner value to `0x0FD8`/`0x0FDD`. Temperature, lowest cell voltage
and SOC clamp the magnitude first (and block the unsafe direction), and a
rated-power ceiling bounds it — `app/src/derate.rs`, applied in
`policy.rs` and `Controller::request_system_derated`. `0x0FDD` still
mirrors the (already derated) setpoint on every write; the derating is a
software limit in front of the register, not a second register.

**Export / selling (live-verified):** there is **no anti-reflux
lock** on this unit. The vendor binary has no HiSolar anti-reflux register
(`inverterbus.SetAntiRefluxSettings` returns "To be implemented"; the INVT
driver's anti-reflux registers do not apply); the vendor's M3P3 anti-reflux
is a software loop in `psyche` that simply never commands discharge beyond
house load, and its selling modes (`fullEffortLoadAndSell`, manual selling)
use the ordinary 0x0FD8/0x0FDD path with bigger discharge targets. The
"bank discharges only up to house load" seen in earlier windows was the
0x0FDD cap (0 or positive) blocking discharge — not export protection.
With the cap mirrored, a discharge setpoint larger than house load exports
the excess at the meter.

Model string: `ToggleBoost` gates on the inverter model starting with
`HS_1_5` — the hisolar driver reads a model string from the block (the
`parseSlowFromCache` 'H' check). Our unit is `PC1-BAK15-HS10`, so the
`HS_1_5` boost write and the `HS_2_0` ×10 rescales both do not apply.

## Undocumented 0x1000..0x10FF region (live sweep)

A read-only FC03 sweep of one inverter (16-register blocks, 0x0E00..0x1100)
found the register space answers at 0x0FA0..0x0FFF (the known map) **and**
at 0x1000..0x10FF — a region the vendor binary never references. Contents
(read from inverter A; semantics unknown):

| block | reads like |
|---|---|
| 0x1000..0x100F | config: 500, 5000, 30, **3600** (the max-power clamp), 2650, 1840, 1725, 515, 475, 6000, 20, 6000, 20, 8300 |
| 0x1010..0x101F | battery: **531** (53.1 V), −9, 2840, 4499, 150, 2, 1500, **5050/5300** (V×100 limits), 5, 4980, 2 |
| 0x1020..0x103F | power thresholds (6800, 1000, 2520, 2650, 2875, 2790), 30s, 1840, 1035/1100/1050; more 30s, 300/100/200/3000 |
| 0x1040..0x105F | voltage curves: 2530/1950, **4750..5600** (charge), **4400..4750** (discharge cutoffs), 140/240, 20, 5 |
| 0x1060..0x10CF | all zero |
| 0x10D0..0x10DF | repeated struct ×2: 259, 8192, 0, 1, 800 |
| 0x10E0..0x10FF | calibration/serial-looking data |

Nothing in it is documented anywhere (vendor binary, community, OEM).
It is the inverter's parameter space — the kind of region that in other
inverters holds grid-code and standby settings — but identifying any
register means write-and-observe experiments on live config, which is
**not** safe to do remotely (a wrong write can trip grid-code settings
or the inverter itself). Reads are safe; the region is recorded here for
a future controlled session with physical access.

## INVT (other models — reference only)

- Telemetry: input registers 0x3600..0x3660 (0x61 regs), self-documented
  in `invt/realtimecsv` (CSVHeaders: combined 32-bit values as register
  pairs, e.g. `0x3601+0x3602`).
- Writable policy: `invt.writeableAddressInfo` — map of register →
  {type tag "S32"/"U32", scale (double), width}, enforced by
  `WriteFilter`/`normalizeWriteFilterValue` ("register 0x%04x is not
  writable for battery type %v").
- Control: `SetBatteryMaximumPower` takes 3 per-phase s16 values (±15000,
  ×10, consistent sign enforced), `SetAntiRefluxSettings`,
  `SetPVPriorityFlag`, `Toggle`, `Restart`, `enableBattery`.
- `invt/upgrade` implements a locked OTA (requestUnlock/sendKey/eraseFlash)
  — do not touch.

## Battery BMS: our packs use BAK (CAN TLV), not BST ASCII

The vendor has both `battery/bak` and `battery/bst`. **The live packs are
BAK**: the passive CAN capture reassembles into type-7
messages whose body matches `bak.(*BAK).parseBatteryBasicData` byte for
byte (record types 1..11 below). BST remains the alternative for other
hardware:

- BST: `~` (0x7E) + ASCII-hex payload + CRC-16/MODBUS + CR.
- BAK record stream (from `parseBatteryBasicData`): repeated
  `[type u8][len_words u8][len_words*2 bytes]`, values **big-endian u16**.
  The CAN type-7 payload is a 4-byte header (`7c 00 01 7c`) followed by
  this stream; the reassembled live length is 130 bytes.
  | type | meaning | decode |
  |---|---|---|
  | 1 | cell voltages | `len` words, mV |
  | 2 | current | `(30000 - raw) * 10` mA, + = charge |
  | 3 | SOC | `raw / 100` % |
  | 4 | full charge | capacity in **10 mAh** (same unit family as the emd battery's 0x1008/9): ~9860 raw ≈ 98.6 Ah ≈ 5.1 kWh/pack at ~52 V. NOT Wh — treating it as Wh overstates the bank 2x (29.6 vs ~15.5 kWh); `can.rs::pack_capacity_wh` converts via measured pack voltage |
  | 5 | 6 temperatures | low byte of each word: `deciK = (b-50)*10+2731` |
  | 6 | state/error flags | vendor `checkBatteryStateAndErr`; byte[2] charge/discharge MOS, byte[3] current-limiting, byte[5] 0x10 = heat film heating (bit map in `emulator/README.md`; control in DRIVER_OPERATION.md "Battery heating") |
  | 7 | discharge count | raw |
  | 8 | pack voltage | `raw * 10` mV |
  | 9 | health | `raw / 100` % |
  | 10 | error protect | vendor error bits |
  | 11 | (ignored; tail after it is not parsed) | |
- Live values (can0): 3 packs, 16 cells each,
  3262–3272 mV cells, 52.27–52.29 V, −6.4/−7.3/−7.9 A, SOC
  56/75/67 % (mean 66 %; vendor display showed 70 % usable), cycles
  317/349/365, health 98–100 %, 15–27 °C. This is now decoded by
  `driver/src/can.rs` and shown in the driver UI.

## MCU sysfs

`/sys/class/mcu/mcu1/` on the live battery (read by the Rust driver every
poll cycle; values are raw — semantics of the flags still vendor-specific):

| node | live value | access | notes |
|---|---|---|---|
| `inverter_0..2` | `1` each | rw | all three read 1 |
| `mcu_status` | `1 1 1` | rw | three space-separated flags |
| `con_power` | `1` | rw | writes return success but the value never changes — the kernel driver forwards to the sidecar over the MCU link, which is silent on this unit (dmesg: "no user open driver"). The sidecar firmware (OTA type `sidecar`, v1.0.4, RT-Thread) has the matching `con_pwr_power_on/off` handlers, so the function exists but is unreachable |
| `temperature` | `-999.00` | r | -999 = unpopulated sensor |
| `hardware_version` | `2` | r | |
| `mcu_version` | `1.0.4` | r | |
| `inverter_factory` | `HS` | r | → HiSolar driver |
| `mcu_mode` | `release_app` | r | |
| `updata_mode` | `0` | rw | (sic) update mode flag |
| `ev_green`, `ev_red` | `0` | rw | EV status LEDs — do not write |
| `network_4g_power` | `0` | rw | do not write |
| `mcu_rst` | — | **write-only** | vendor recovery reset (pulse); do not use in normal operation. Pulsed once during MCU testing; no responses followed. |

## MCU protocol: Bmtp over the vendor "tower" serial codec

> **Scope:** Bmtp below is the **`BmtMcu` path** (`McuAddr`, default
> `/dev/ttymxc2`), which `app` uses only when `IotReader.Version() == 1` — on
> `HP5000` (`configs.InitModel` sets `McuAddr = "/dev/ttymxc2"` and
> `features.BmtMcu()` is `true`) or on hosts **without CH9344 ports** (such as
> the QEMU emulator, where `FileExists` fails for `/dev/ttyCH9344USB3/0/2` and
> `Version` resolves to `1`). On `PC1-BAK15-HS10` with CH9344 ports present,
> `Version == 2` and `features.Sidecar()` is `true` (`BmtMcu` is `false`), so
> `app` **does not use `/dev/ttymxc2` for Bmtp**: inverters use Modbus RTU on
> CH9344 (`ProvideHermes`) and the sidecar uses `sidecar.New` (sysfs/Din on
> `/dev/mcu1` via `mcu_driver.ko`, ymodem `updata_mode` for OTA). Details in
> `DRIVER_OPERATION.md` §"Why PC1 does not use Bmtp on UART3".

The `BmtMcu` endpoint speaks the Bmtp message protocol over `McuAddr`
(default `/dev/ttymxc2` on HP5000 / emulator `/dev/ttymxc2` pty); it acts as
a register bridge/IO controller. Evidence: `internal/mcuclient`, `bmtp/codec`,
`bmtp/xorsum`, `sockets/devfile` in the vendor binary, and the emulator
capture (`mcu_driver.ko` belongs to the separate Din/LoRa sidecar on UART2).
On our live PC1 unit the MCU/sidecar link does not carry inverter telemetry
(the live inverter path is Modbus RTU on the CH9344 ports). Where a Bmtp MCU
*is* present, the HiSolar 0x0FA0/0x0FDx map is also readable **through
command 0x1012** over Bmtp.

### Wire frame (little-endian)

```
00                    ProtocolVersion
tt                    Type: 00 request, 01 response, 02 error
01                    Platform (MCU)
LL LL                 Length u16 = 6 + len(Data)
ii ii                 Id / sequence (echoed by the response)
cc cc                 Command u16
vv                    CommandVersion
ee                    Encryption (00 in all observed traffic)
dd...                 Data (Length-6 bytes)
xx                    XOR of frame[3 .. len-1)
```

Length = 6 + data; total = Length + 6. The leading `00 00 01` is
ProtocolVersion/Type/Platform of a request, not a preamble. The codec is
`bmtp/codec` + `bmtp/xorsum`; `bmtp/encoding` writes fields sequentially
(no Go struct padding).

### Commands (read-only set; observed poll order)

| cmd | name | request data | response |
|---|---|---|---|
| 0x1000 | ReadGlobalErr | — | 13×u16 (inverter 7, ev, mppt, case accs, battery, overload, comm) |
| 0x1001 | ReadOutputPower | — | 12×u16: flag, LOut1..3, EvGunOut, LIn1..3, Batt1..3, BSensor |
| 0x1002 | ReadInputPower | — | 12×u16: flag, LIn1..3, Mppt1..3, EvGunIn, Batt1..3, BSensor |
| 0x1003 | ReadMcuInfo | — | len-prefixed model, version, barcode |
| 0x1004 | ReadInverterInfoByIndex | `[index]` | status, 7×u16 errors, model, version, fan |
| 0x1005 | ReadTotalBatteryInfo | — | 7×u16, SOC, i32 current, charges/times, count |
| 0x1006 | ReadBatteryInfoByIndex | `[index]` | status, 4 temps, voltage, i32 current, SOC, charge, cycles, health, strings, case/incase |
| 0x1007 | ReadGlobalLoadStatus | — | u8 |
| 0x1008 | ReadMpptStatus | — | u8 status + 3×u16 errors |
| 0x1009 | ReadLInMode | — | 3×u8 + mode (+ optional policy) |
| 0x100A | ReadEvGunStatus | — | op status, light, u16 error |
| 0x100C | ReadBatteryAccsStatusByIndex | `[index]` | u8 |
| 0x100D | ReadCaseAccsStatusByIndex | `[index]` | 4 bytes + version |
| 0x100E | ReadCaseInfo | — | u8 total cabinets |
| 0x100F | ReadSystemStatus | — | u8 |
| 0x1010 | ReadBootStatus | — | 14 bytes (Dc, Case, BMS106/pack presence) |
| 0x1011 | ReadHardwareVersion | — | len-prefixed version |
| **0x1012** | **ReadInverterRegister** | `[index, len, addr_lo, addr_hi]` | `2*len` bytes, **big-endian u16** |
| 0x1014 | ReadEvData | — | 14×i32 + flags + 2 strings |
| 0x1015 | ReadBSensorRegister | `[index, len, addr]` | raw |
| 0x1019 | ReadLInAdvancedData | — | raw |

`0x1013` is the write counterpart of 0x1012 (not sent by the driver).
Power fields in 0x1001/0x1002 are in **100 W units** (the vendor
`iostate` stores them directly; `display.format100W` renders them).
`ReadTotalBatteryInfo` voltage is mV and current mA. There is **no**
combined "ReadPowers" command on the MCU: 0x1000 is global errors.

### Does Modbus tunnel? No RTU frames; 0x1012 is the register bridge

A 0x1012 request with `index=0, len=43, addr=0x0FA0` returns the same
86 bytes the HiSolar Modbus block would contain, in Modbus register order
(big-endian u16). `len` is a u8 (max 255 registers). On this unit the
inverter's Modbus registers are also reachable directly over Modbus RTU on
the CH9344 ports (slave 1); 0x1012 over the MCU link is the equivalent
register bridge if you are talking to the MCU. The driver's live read path
uses the CAN/BMS bus, and its Modbus RTU poll targets the CH9344 inverter
ports.

### Live result on the MCU link

The link is **not dead**. The MCU is alive and answers kernel-driver
"Din" queries on UART2 at 115200. Bmtp cannot run over that link (the
kernel module sends every write as a LoRa packet), and an operational trap
made the link look dead. Full Din protocol detail and the trap list are in
[DRIVER_OPERATION.md](DRIVER_OPERATION.md) "The MCU link (sidecar)".
Summary:

- The mcu/sidecar link on live is **UART2** (`serial@21e8000`, alias `serial1`,
  compatible `fsl,lora-uart`) claimed by `mcu_driver.ko` — there is no
  `ttymxc1` node. `/dev/ttymxc2` is UART3: on PC1 it is the `McuAddr` default
  string for the `Version == 1` / HP5000 Bmtp MCU path, **which `app` does not
  use on PC1** when CH9344 ports exist (`Version == 2`, `features.Sidecar()`).
  Bmtp polls there get **no answers either**.
- **Bmtp gets no responses on either port on live PC1.** On `/dev/mcu1` the
  kernel module sends every write out as a LoRa packet rather than as an MCU
  command. On `/dev/ttymxc2` there is **no Bmtp endpoint on PC1**: raw read-only
  probes (no platform-byte filtering, vendor app not running) get **0 RX bytes**
  at every baud from 4800 to 460800 (including 57600, the vendor default baud
  when `McuAddr` has no `:BAUD`), on passive listens, and for read-only Din
  `0xF2`/`0xF4` or `\r\n` — even though pinmux (`uart3grp` on pins 41/42) and
  UART3 TX interrupts on `21ec000.serial` work. See `DRIVER_OPERATION.md`
  §"Why PC1 does not use Bmtp on UART3".
- Sysfs writes (`con_power` etc.) are silently dropped unless a process
  holds `/dev/mcu1` open (dmesg: `no user open driver`); while an opener
  holds `/dev/mcu1` open, writes reach the MCU and are ACKed.
- `mcu_rst` (GPIO pulse via the kernel driver) has **no observable
  effect** on this unit: Din answers continue uninterrupted through the
  pulse; no boot banner appears on the UART. The vendor's keepalive
  auto-reset fails the same way.
- The kernel driver consumes Din response frames itself (they never
  reach readers of `/dev/mcu1`); only received LoRa packets are delivered
  to userspace.

- `/dev/mcu1` write size quirk in normal mode: `write()` returns the wrapped
  Din `0xF0` packet size (20 bytes for a 12-byte payload), not the input byte
  count. `app/src/mcu.rs` uses a single-write loop that tolerates this.
- Consequence: the Bmtp read set is implemented and bench-validated for
  `Version == 1` / `BmtMcu` environments, but `hardware.mcu_protocol` stays
  **false** on PC1 live. The live read paths are the CAN/BMS bus, the
  b-sensor/meter, and CH9344 Modbus.

### Emulator validation of the MCU path

`emulator/ttymxc2-stub.py` logs the vendor app's requests in the emulator
(where absence of CH9344 nodes puts `app` in `Version == 1` Bmtp mode);
`emulator/fake_mcu.py` answers the read set with synthetic values. With it,
the vendor app accepted the frames (SOC moved from 0 to 74 %, no error
icon) and the Rust `--mcu-probe` decoded input/output powers, registers,
inverter info and battery info. The app's **power tiles** stayed 0 because
they are fed by the master/cloud state, while SOC/battery data is local.
The app version on the emulator is v2.35.3; live is v2.35.5 (same code
layout/pclntab).

| fact | what the firmware does |
|---|---|
| `row data(0x3600 --0x3660)LE` | Go packs string literals back to back. The string is `逆变器row data(0x3600 --0x3660)` (31 bytes, used in `invt/plugins/uploadinvertererror`). The `LE` is the start of the next string, `LE Create Connection (0x08\|0x000D)`, a BLE HCI command name — not a byte-order hint. |
| Byte order | **Big-endian**, standard Modbus: `reg = b[2i]<<8 \| b[2i+1]`. 32-bit values put the **high word at the lower address** (the register names say `_S32高16位` = "S32 high 16 bits"). |
| Read function | The RTU client (`socket/modbus.rtuClient`) only implements **FC03 ReadHoldingRegisters**, FC06 and FC16. Nothing uses FC04. |
| `/dev/ttymxc2` | UART3 = `McuAddr` for the `Version == 1` / HP5000 `BmtMcu` path (unused by `app` on PC1 with CH9344 present). On PC1 the sidecar is on `/dev/mcu1` (Din/sysfs) and the inverters are on the CH9344 USB-to-8×UART bridge. |
| SOC register | Not 0x3018 (that is the INVT **power on/off command/status** register). SOC comes from the battery BMS (see Battery) over CAN, or battery `emd` Modbus `0x102E`. |
| Slave ids | INVT inverter slave = **1** (each inverter has its own UART). Emaldo `emd` battery slave = **2** (Modbus); our live packs are BAK on CAN. 247 does not appear anywhere. |
| 0x3600 block | Belongs to the **INVT** inverter driver only (`invt.(*adaptation).RegisterStartAddress` = `0x3600`, `RegisterDataMaxLength` = `0x61`). HiSolar / HiSolar-40 start at **4000 (0xFA0)**, which is where `invS.GetData 4090/4062` comes from. BST starts at `0xFE06`. |

## Buses (CLI flag defaults from `configs/confparser.init`)

| flag | default | use |
|---|---|---|
| `--inv-a-addr` | `/dev/ttyCH9344USB3` | inverter phase A (`--inv-a`=`A`) |
| `--inv-b-addr` | `/dev/ttyCH9344USB0` | inverter phase B |
| `--inv-c-addr` | `/dev/ttyCH9344USB2` | inverter phase C |
| `--inv-bst-ac-addr` | `/dev/ttyCH9344USB7` | BST AC unit |
| `--b-sensor-addr` | `/dev/ttyCH9344USB1` | B-sensor (grid CT/meter) |
| `--ev-addr` | `/dev/ttyCH9344USB4` | EV charger |
| `--mcu` | `/dev/ttymxc2` | `McuAddr` (`toml:"mcu"`); vendor default string, optional `:BAUD` suffix (no `:BAUD` → **57600** default baud, not 9600). Opened for Bmtp only in `Version == 1` mode (HP5000 / emulator without CH9344). On live PC1 nothing answers there and `app` never opens it; the real sidecar link is `/dev/mcu1` via `mcu_driver.ko` on UART2 (`serial@21e8000`, 115200, Din protocol) — see DRIVER_OPERATION.md "The MCU link (sidecar)" |
| `--read-inv-data-quantity` | `0` | overrides the INVT read length (0 = use 0x61) |
| `--support-battery-type` | `bst,emd,bak` | battery protocols the resolver will accept |
| `--inv-battery-charging-voltage` | `56000` | written to INVT 0x3107 (mV) |

- [x] 0x3600 block layout: **resolved — wrong family.** Our unit is
      HiSolar: blocks 0x0FA0×43 / 0x0FAF×18 (binary-verified). Offsets
      *inside* the block: validated gauge map above
      (`poll.rs::parse_inverter_block` applies the battery/frequency
      fields; `hardware.map_unvalidated=true` enables that mapping on
      the bench, default off on live).
- [x] MCU protocol: Bmtp framing, command set and response structs
      recovered; register bridge 0x1012 documented above; bench-validated
      with `emulator/fake_mcu.py`. `/dev/mcu1` is housekeeping only
      (version/status/IO): the inverter is Modbus RTU slave 1 on
      `/dev/ttyCH9344USB3/0/2`, not on the MCU link.
- [~] SOC register: candidate byte 0x36 in the 0x0FA0 block, scale /10 —
      unconfirmed on live (the driver's live SOC comes from the BMS over
      CAN type 3; see below).
- [~] Slave ids: walk tooling done (`POST /api/v1/walk`, verified on the
      bench). Inverter slave = 1, b-sensor slave = 1.
- [x] BMS frame format: our packs are **BAK** (CAN type-7 TLV), decoded
      and live-validated; BST ASCII remains for other hardware.
- [ ] RS485 vs plain UART on the service port (the dongle decides).
      Driver does `TIOCSRS485` best-effort with plain-UART fallback.
- [x] CAN listener: passive SocketCAN + DIN page reassembly + BAK TLV
      decode; `emaldo-driver --can-probe` live-validated (3 packs,
      SOC/voltage/current/temps), and the driver's active CAN BMS poller
      (`hardware.can_poll`) reads SOC live.

Serial settings: **9600 baud** for inverters, B-sensor and EV
(`inverters.(*inverter).createSerial`, `ProvideHermes.func1`: `0x2580`),
with a 2 s read timeout. Several inverter types are supported, and the
model is detected by reading INVT `0x3021` (`inverterutils.GetINVTHardwareVersion`,
model strings `INVT10_1_0` / `INVT15_1_0`).

### CAN cabinet/BMS bus

Besides Modbus RTU the vendor firmware also drives a **CAN interface**
(`can0`, 500 kbit): it is the battery cabinet↔BMS bus and the faster power
setpoint/FCR path. Static evidence from the binary:

| evidence | where |
| --- | --- |
| `can0` interface handling, `can0 restart-ms`, `can0 is continuously bus-off for 10 minutes, setting can0 restart-ms back to 0` | netlink/`netmonitor` code |
| `socket.CanSetBaudRateSocket` (capability flag on the socket abstraction) | `hermes` socket layer |
| config keys `can_restart_ms`, `can_check_interval` | `configs/confparser` struct tags |

Frame format is established: DIN pages carrying type-7 messages whose body
is the BAK record stream (see "Battery BMS" and `emulator/README.md` "DIN CAN
wire format"). The driver's passive listener (`--can-probe`,
`hardware.can_listen`) and its active BMS poller (`hardware.can_poll`)
decode this live. Modbus RTU carries the polled inverter registers above.

## INVT (other models — reference only)

## BST (Power Store PS1-BAK10-HS10)

Model-string note: the `BAK15` / `BAK10` / `BAK5` number is the **nominal
energy of the product line** (Core 15 / Store 10 / Pulse 5 kWh ≈ 3 / 2 / 1
modules of ~5 kWh), not this unit's serial capacity; `HS10` is common to all
three. A Store cabinet hosts 3 slots, so a 3-module Store reads ~15 kWh while
still reporting the `BAK10` line string. Do not infer the
module count from the string — read it from the CAN bank (`Modules N`).

The Store runs the vendor's third inverter driver (`inverters/bst`), on the
same CH9344 ports as the Core (inverters 0/2/3, EV gun 4), at 9600 8N1, but
with its own register space and slave id. Reported live from a Store (iot
v2.36.8) and confirmed against the binary (disassembly of the
`inverters/bst` package, addresses in `bst_funcs` below):

| item | BST | HiSolar (our Core) |
|---|---|---|
| telemetry | FC03 `0xFE06` x24 | FC03 `0x0FA0` x43 (+ `0x0FAF` x18) |
| setpoint | **FC06** `0xFE1D`, s16, **sign-inverted** (vendor writes `-p`; `ReadControlData` negates the read-back) | **FC16** block `0x0FD8` (FC06 rejected), s16 as-written |
| setpoint bounds | +-3600 W per phase (arg check `p+3600` vs bound) | +-3600 W per phase |
| unsupported | MPPT max power, battery max power, AC toggle (error stubs `bst.(*Inverter).SetMPPTMaximumPower` @ 0xc53f54, `SetBatteryMaximumPower` @ 0xc53f7c, `ToggleAlternatingCurrent` @ 0xc53fa4) | all writable |
| slave id | **0xFF** (255) on every port | 1 on every port |
| keepalive | none required; the vendor re-writes 0 to `0xFE1D` on idle (`BatchSetPowers` zero path), the setpoint is latched | latched; driver dead-man zeroes `0x0FD8` |
| charge voltage | `0xA08D` u16 (`UpdateBatteryChargingVoltage` @ 0xc54c18, literal @ 0xc54d1c) | `0x0FDA` |
| grid-freq limit | `0xA04D` (0) / `0xA051` (limit) (`SetGridFrequencyUpperLimit` @ 0xc54f14) | n/a |

Function addresses (binary md5 94d351b8…, iot 2.35.x):
`RegisterStartAddress` 0xc53160 (literal `0xFE06` @ 0xc53170),
`RegisterDataMaxLength` 0xc53174 (instance u16 field at +0x24),
`ReadData` 0xc53184 (literal `0xFE06` @ 0xc53778),
`ReadControlData` 0xc53cf8 (reads `0xFE1D` x1, negates),
`SetMaximumPower` 0xc53eb4 (literal `0xFE1D` @ 0xc53f50, `rsb` negate),
`BatchSetPowers` 0xc54bb0 (zero path = the vendor's idle `0xFE1D=0` writes).

The vendor also ships a **BST AC unit** driver (`bst.(*AC)`, flag
`--inv-bst-ac-addr` default `/dev/ttyCH9344USB7`, slave 0x10): the AC unit
this driver can poll — `0xDF52` x6 = V1..V3 + frequency, **no active
power register known**. The vendor additionally polls `0xDF58` and
`0xDF5A` (`bst.(*AC).readRegisters` @ 0xc520bc, literals @ 0xc51f7c /
0xc51ff4 / 0xc5201c) and commands `0xA1`/`0xA2` on `0xDF5A`
(`bst.(*AC).Toggle` @ 0xc51fd0) — power/current is the likeliest content
of the `0xDF5x` area; dump `0xDF52..0xDF6F` on the live Store to map it.

Driver support: `hardware.inverter_family = "bst"` (UI: Base information →
Expert → Inverter register family; default **"auto"** probes both dialects
once at startup — 0x0FA0 on slave 1 vs 0xFE06 on slave 255 — and sticks to
the one that answers, so a Store needs no config edit), 
`hardware.inverter_slave_id = 255` (auto-detected: an explicit value wins).
Easiest is the **`powerstore` hardware profile** (`hardware.profile = "powerstore"`,
UI: Hardware profile → "Power Store (BST)"), which pins family `bst`, slave
0xFF, ports USB0/USB2/USB3, the b-sensor grid meter on, and CAN_BMS polling on
(the Store's battery truth is the CAN bus). Every field is still overridable.
The driver then polls the raw `0xFE06` block, steers via FC06 `0xFE1D`
(sign inversion handled by `regs::bst_encode/decode_setpoint`), zeroes it
at startup/dead-man **and on process exit** (`--zero-setpoint` is family-aware:
HiSolar FC16 `0x0FD8`, BST FC06 `0xFE1D` — needed because a latched `0xFE1D`
survives a stopped driver) and verifies by decoded read-back; writes wait until
the family is detected, and the pre-write snapshot/rollback cover 0xFE1D.
`0xFE1D` read-backs (snapshot, write verify, startup zero, `--zero-setpoint`)
read the aligned pair `0xFE1C x2` rather than the vendor's `0xFE1D x1`,
because our FC03 client refuses 1-register requests (7-byte framing) and
both `0xFE1C` and `0xFE1D` lie inside the `0xFE06 x24` block.
The 24-register field decode is partly mapped from live Store captures
(idle + a latched ±1000 W/phase setpoint): `0xFE11`
phase voltage x0.1, `0xFE13` grid frequency x0.01, `0xFE1D` the setpoint
echo (confirmed). The power-like fields `0xFE14`/`0xFE15` (opposite signs)
and `0xFE1A`/`0xFE1B` move with power, but on the discharge side `0xFE14`
read ~+999 for a +1000 W/phase setpoint while the pack only moved ~-7.98 A
(~415 W) on CAN — **confirmed as the commanded/target value, not measured
battery power**.
`poll::read_once_bst` therefore decodes only frequency + phase voltage into
named fields and leaves per-inverter power at 0 until a measured register is
confirmed with the pack charge-MOS closed; the pack truth is the CAN BMS, and
the grid-side truth is the b-sensor meter (`0x0061` on the meter port, slave 1).

### Contributor register dumps

`lce probe dump` (app must be stopped) is a model-agnostic, read-only snapshot
for mapping registers on models we do not own yet. It auto-probes each RS485
port's family and slave (HiSolar vs BST), reads that family's standard catalog
(HiSolar `0x0FA0`/`0x0FAF`/`0x0FD8`; BST `0xFE06` x24), reads the grid meter
(`0x0061`), and captures SocketCAN **in parallel** so pack current is logged
alongside the register windows — which is how measured-vs-commanded is settled
and which BMS modules actually enumerate on the bus. Optional `--rs485-read
"fc:addr:count,..."` appends extra regions (e.g. the AC unit `0xDF52` x16 on
slave 0x10) and `--can-seconds N` sets the CAN window. Output is one JSON
document (version, timestamp, per-port family/slave/blocks, meter, CAN summary).
The catalog is defined in `regs::{probe_table,inverter_catalog,meter_catalog}`,
so adding a model is one catalog entry.

## INVT inverter — holding registers 0x3600–0x366B (FC03, slave 1)

The table is `realtimecsv.parseINVTRegisterValues` plus the 108-name table at
`0x1dc6fb8`. Register address = `0x3600 + index` (`CSVHeaders` does
`add r2, r1, #0x3600`). The names in the firmware are Chinese and are
translated here. **Scale** means divide the raw value by this number. S32/U32
values span two registers, high word first.

The driver reads this range in pieces (`invt.(*inverter).readDataTiered`):
"hot" `0x3600 ×69` (0x3600–0x3644) every cycle, `0x363C ×7`, and "cold"
`0x3645 ×28` (0x3645–0x3660) on a slower timer. FCR balancing reads only
`0x360D ×1` (frequency), and control reads `0x362B ×13`.

| reg | name | type | scale | unit |
|---|---|---|---|---|
| 0x3600 | inverter working state | u16 | — | enum |
| 0x3601 / 0x3602 | main / sub alarm code | u16 | — | decoded as a pair |
| 0x3603 / 0x3604 | main / sub fault code | u16 | — | decoded as a pair |
| 0x3605 | inverter temperature | s16 | 10 | °C |
| 0x3606 | PV temperature | s16 | 10 | °C |
| 0x3607 | internal ambient temp | s16 | 10 | °C |
| 0x3608 / 0x3609 | LLC low-side / high-side temp | s16 | 10 | °C |
| 0x360A–0x360C | grid voltage R/S/T | u16 | 10 | V |
| **0x360D** | **grid frequency** | u16 | **1000** | Hz |
| 0x360E–0x3610 | inverter output voltage R/S/T | u16 | 10 | V |
| 0x3611–0x3613 | inverter output current R/S/T | u16 | 100 | A |
| **0x3614–15** | **active power (inverter AC)** | **S32** | 10 | W* |
| **0x3616** | **battery voltage (DSP)** | u16 | 10 | V |
| **0x3617** | **battery current** | s16 | 10 | A |
| **0x3618–19** | **battery power** | **S32** | 10 | W* |
| 0x361A / 0x361B | PV1 / PV2 voltage | u16 | 10 | V |
| 0x361C / 0x361D | PV1 / PV2 current | s16 | 100 | A |
| **0x361E–1F** | **PV1 power** | U32 | 10 | W* |
| **0x3620–21** | **PV2 power** | U32 | 10 | W* |
| 0x3622–0x3624 | EPS output voltage R/S/T | u16 | 10 | V |
| 0x3625–0x3627 | EPS output current R/S/T | u16 | 100 | A |
| 0x3628 | EPS frequency | u16 | 1000 | Hz |
| 0x3629–2A | EPS total power | S32 | 10 | W* |
| 0x362B–2C / 2D–2E / 2F–30 | AC-side realtime power R / S / T | S32 | 10 | W* |
| 0x3631–32 | battery realtime power (**also the write setpoint**, see below) | S32 | 10 | W* |
| 0x3633–34 / 0x3635–36 | PV1 / PV2 realtime power | U32 | 10 | W* |
| 0x3637 | EPS function enable | flag | — | |
| 0x3638 | EPS output voltage setting | u16 | 10 | V |
| 0x3639 | EPS output frequency setting | flag/enum | — | |
| 0x363A | battery relay | flag (writable) | — | |
| 0x363B | standby mode | flag | — | |
| 0x363C | PV surplus-energy flag | flag | — | |
| 0x363D–0x363F | inverter phase power R/S/T | s16 | 1 | W |
| 0x3640–0x3642 | EPS phase power R/S/T | u16 | 1 | W |
| 0x3643 | PV priority | flag (writable) | — | |
| 0x3644 | EPS relay enable | flag (writable) | — | |
| 0x3645–0x364C | system fault bits 0–7 | bitfield | — | |
| 0x364D | bus voltage 2 | u16 | 10 | V |
| 0x364E / 0x364F | PBUS / NBUS voltage | u16 | 10 | V |
| 0x3650 | LLC bus voltage | u16 | 10 | V |
| 0x3651 | buck-boost current | u16 | 100 | A |
| 0x3652–0x365D | BT-DSP / INV-DSP / ARM debug 1–4 | u16 | — | |
| 0x365E | BMS hardware fault | flag | — | |
| 0x365F | inverter restart | write 1 | — | |
| 0x3660 | reactive power | u16 | — | var |
| 0x3661 | anti-backflow (export limit) enable | flag (writable) | — | |
| **0x3662–63** | **meter total power (grid)** | **S32** | 10 | W* |
| 0x3664–65 / 66–67 / 68–69 | meter power R / S / T | S32 | 10 | W* |
| 0x366A | over-frequency derating enable | flag (writable) | — | |
| 0x366B | frequency-regulation enable | flag (writable) | — | |

\* The firmware divides by 10 and shows one decimal. The per-phase int16
powers at 0x363D–0x3642 are not scaled at all, which suggests 0.1 W
resolution for the S32/U32 values. Check this on hardware.

### Other INVT registers (from the adaptation methods)

| reg | function | notes |
|---|---|---|
| 0x3018 | power on/off | write `0x5555` = on, `0xAAAA` = off. `ReadPowerStatus` reads it back and rejects any other value. `Restart` = `0xAAAA` → `0x365F=1` → `0x5555`, with 100 ms gaps. |
| 0x3021 | model / inverter type | `readInvtModel`, `setInvtInverterType` |
| 0x3107 | battery charging voltage | `UpdateBatteryChargingVoltage` (default 56000) |
| 0x313D | activate battery / wake-up | `Read/SetActivateBattery`, `BatteryEnableWakeup` |
| 0x3802 ×5 | hardware/firmware version | `invt.(*inverter).HardwareVersion` |
| 0x3631 (write) | battery power setpoint | `SetBatteryMaximumPower`, clamped to `15000` (0x3A98) |

## Battery (Emaldo `emd` type, Modbus RTU slave 2)

`battery/emaldo.New` sets the RTU slave id to 2. `ReadData` reads
**`0x1000 ×47`** and `ReadInitialData` reads **`0x1040 ×46`**. Decoding is
from `emaldo.(*EmaldoBattery).ReadData` and `emaldo.ParseRealtimeBlock`
(CSV header table at `0x1dc6fa8`). All values are big-endian.

| reg | field | decode |
|---|---|---|
| 0x1000 | pack voltage | u16, mV |
| 0x1003–04 | current | S32. The firmware stores `-(raw)/100`, so the sign is flipped. CSV shows `-(raw)/100000` A. |
| 0x1005 | SOC (raw BMS value) | u16 / 10 % |
| 0x1006 | SOH | u16 / 10 % |
| 0x1007 | cycle count | u16 |
| 0x1008 / 0x1009 | remaining / full capacity | u16, 10 mAh |
| 0x100A–0x100F | TEMP1–4, ambient, MOS | s16, 0.1 °C (the firmware adds 2731 to get 0.1 K) |
| 0x1011–0x1020 | cell 1–16 voltage | u16 |
| 0x1021– / 0x1023– / 0x102C– | alarm / protection / fault flags | bitfields (`getErrText`) |
| 0x1025–26 | MOS/switch/fan/heater bits, power state | bit fields in bytes 0x4B–0x4D |
| **0x102E** | **displayed SOC (what the app uses)** | u16 / 10 % → stored in `Battery.SOC` (struct offset 0x28) |

The `bst` and `bak` battery types do **not** use Modbus. They use an
ASCII-hex framed protocol: SOI `0x7E`, EOI `0x0D`, a YD/T 1363-style header
with CID1 = `0x4A`, a LENGTH field with a nibble checksum
(`bst.calcInfoLENGTH`), and a 16-bit frame checksum (`bst.xorCheck`).
`resolver.ParseBatteryType` reads a 128-byte manufacturer-info frame to tell
the types apart. This is the source of `parse battery type, failed to
XorCheck`.

## TODO(validate) checklist — answers

- [x] **0x3600 block layout.** See the INVT table. For `reader.go` the
      candidates are: grid = meter total **0x3662–63** (S32/10), PV = 0x361E–1F
      plus 0x3620–21 (U32/10 each, or the realtime copies at 0x3633–36),
      battery = **0x3618–19** (S32/10), frequency = **0x360D /1000**, and
      inverter temperature = 0x3605 /10. Read 0x3600 with **FC03, qty 0x6C**
      (or 0x61 as the vendor does, plus a second read from 0x3661 for the
       meter registers). For our unit (HiSolar) the validated block map
       is the gauge table above.
- [x] **SOC register.** It is not 0x3018 (that is power on/off, `0x5555`/`0xAAAA`).
      SOC = battery slave 2, **0x102E /10** (display SOC) or 0x1005 /10 (raw).
      This only applies to the Emaldo (`emd`) battery type.
- [x] **Slave ids.** INVT = 1 on each per-phase UART. Emaldo battery = 2.
      Still worth a quick scan to confirm, but there is no need to walk
      240–250.
- [x] **BMS frames beyond Modbus.** `bst`/`bak`: `~`…`\r` ASCII-hex YD/T 1363-style
      frames. `emd`: plain Modbus RTU.
- [~] **RS485 vs UART on the service port.** The inverters, B-sensor and EV
      are on CH9344 USB-UART channels at 9600 8N1(?). The firmware cannot show
      whether a channel has an RS485 transceiver; check the PCB. ttymxc2 is
      the MCU and should not be used for polling. **Still open:** which tty the
      battery stack is on. Batteries are created per (caseIndex, inCaseIndex)
      through the hermes peripheral factory, not from a fixed path flag.

## Reproducing

Tools used: Python (stdlib) to parse the ELF and pclntab, and capstone (in
WSL) for disassembly. Useful entry points:
`realtimecsv.parseINVTRegisterValues`, `invt.(*inverter).readDataTiered`,
`invt.(*adaptation).Restart`/`ReadPowerStatus`,
`emaldo.(*EmaldoBattery).ReadData`, `configs/confparser.init`,
`socket/modbus.(*rtuClient).*`.
