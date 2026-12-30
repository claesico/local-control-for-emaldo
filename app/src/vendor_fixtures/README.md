# Vendor on-battery logic golden fixtures (Unicorn ELF execution)

These golden fixtures were generated offline by executing the real 32-bit ARM
machine code of the stock IoT firmware binary (`iot-v2.36.8-unpacked.elf`,
`gitlab.sca.im/server/bmt-go`) in Unicorn 2.1.4 (ARM mode, VFP enabled, runtime
allocation/memory helpers hooked or running natively, interface calls served by
controlled Python callbacks on synthetic `itab` tables). They let offline local
runs verify the Rust translations bit-for-bit without Unicorn or the firmware
ELF.

**None of these binary fixtures are checked into this repository.** They are
kept only in our private off-git bucket, and the unit tests skip the large golden
passes unless the corresponding environment variable points to a local copy.
Every vector was cross-checked at generation time against an independent Python
reference model; all suites had zero mismatches. The core planner functions
targeted by these fixtures were re-checked in `iot-v2.37.3` and are unchanged
(see `docs/VENDOR_PLANS.md` §2.13).

## Files and binary layouts (all integers little-endian, floats IEEE-754 LE `f64`)

Environment variables for optional local golden runs:
`LCE_VENDOR_LINRULES_MATCH_FIXTURE`, `LCE_VENDOR_LINRULES_CALC_FIXTURE`,
`LCE_VENDOR_BAC_ENERGY_FIXTURE`, `LCE_VENDOR_BAC_BLOCKS_FIXTURE`,
`LCE_VENDOR_HYSTERESIS_FIXTURE`, `LCE_VENDOR_RELATIVE_FIXTURE`.

### `linrules_match.bin` — `linrules` `Rule1..Rule4.Match`
Source functions (VAs in the ELF):
- `Rule1.Match` `0xc97574`
- `Rule2.Match` `0xc97870`
- `Rule3.Match` `0xc97d94`
- `Rule4.Match` `0xc98370`

Layout:
- bytes `0..4`: magic `LRM1`
- bytes `4..8`: `u32` record count (`15933`)
- each record is **34 bytes**:
  - 10 bytes packed `FactorInputs` (see below)
  - four 6-byte rule results in order **Rule1, Rule2, Rule3, Rule4**, each:
    `score u8, mode u8, policy u8, flag u8, duration u16`

### `linrules_calc.bin` — `linpricetrack.(*handler).calc`
Source function: `0xc98980` (runs real `Match` via static itabs, real winner loop,
real fallback `WithFlag`, and real `policy.ensure*` functions `0xc0709c..0xc073b4`).

Layout:
- bytes `0..4`: magic `LRC1`
- bytes `4..8`: `u32` record count (`20000`)
- each record is **17 bytes**:
  - 10 bytes packed `FactorInputs` (see below)
  - 6 bytes final `Limp` after `ensure*`: `mode u8, policy u8, flag u8, pad u8, duration u16`
  - 1 byte `rule_code`: `0` = `Explain` nil (`Pull()==false`), `d` = `"default"`,
    `1`/`2`/`3`/`4` = `"rule1"`/`"rule2"`/`"rule3"`/`"rule4"`

### Packed 10-byte `FactorInputs`
- byte 0 (`buy_price` bits): `0x01 IsNegative`, `0x02 GreaterThanS1`,
  `0x04 GreaterThanS2`, `0x08 LessThanC1`, `0x10 LessThanC2`,
  `0x20 LessThanEqualS1`, `0x40 LessThanEqualS2`
- byte 1: `MpptEfficiency` (`u8`)
- bytes 2..4: `ReserveKind` (`u16`)
- bytes 4..6: `ReservePeakShavingKind` (`u16`)
- byte 6: `BuyAdditionCond` (`i8` raw byte)
- byte 7: `0x01 IsSellBackToGridEnabled`, `0x02 IsSellingProtectLimited`,
  `0x04 IsThirdPartyPv`, `0x08 IsSocAdditionalConditionSatisfied`,
  `0x10 IsSurplusAdditionalConditionSatisfied`, `0x20 IsEvCharging`,
  `0x40 IsPeakShavingTriggered`, `0x80 HasAdditionalLoad`
- byte 8: `0x01 IsActualSocAllowCharge`, `0x02 IsActualSocAllowDischarge`,
  `0x04 M2PVConditions`, `0x08 IsPvDistPreferLoad`, `0x10 IsPeakShavingEnabled`,
  `0x20 ShouldPeakShavingCapacityAlert`, `0x40 HasBSensor` (`ds.HasBSensor()`),
  `0x80 Support3` (`spt.Support(3)`)
- byte 9: `0x01 Pull` (`ds.Pull()`), `0x02 HasBuiltInPv` (`feat.BuiltInPv()`),
  `0x04 NegPriceAdditionalSupported`, `0x08 PvSupplyCustomizationSupported`

### `bac_energy.bin` — `calcEnergyChargeAllowTimes` / `calcEnergyDischargeAllowTimes`
Source functions: `0x80a1dc` (charge) and `0x80a4dc` (discharge). `bg.MaxSoc()`
served by an `itab` stub returning `max_soc_guideline` float32.

Layout:
- magic `BAC1`, `u32` count (`4000`), then **53-byte** packed records:
  `is_charge u8, threshold f64, power f64, soc f64, full_energy_wh f64,
   max_soc_guideline f64, time_unit_ns i64, expected_allow_times i32`.

### `bac_blocks.bin` — `buyadditioncond` `TimeBlockers.Update`, `GetByTimeOffset`, `TimeBlocker.calcAllowance`
Source functions: `Update` `0x80af58` (includes `appendTimeBlock` `0x80b338` and its
price-rank stable sort closures), `GetByTimeOffset` `0x80b694`, `calcAllowance`
`0x80ab80`. `EnergyDurationCalculator` `ChargeAllowTimes`/`DischargeAllowTimes`
served by `itab` stubs returning the vector's `charge_allow_times` /
`discharge_allow_times` integers; the stub records the `remaining` slice passed to
`DischargeAllowTimes` so `GetBlockerRemainingTimeUnitOffsetByNow` is verified too.
Zap logging methods and uncontended mutex lock/unlock functions were no-op hooked
(single-threaded emulation); all other instructions run native ELF machine code.

Ops run continuously against ONE `TimeBlockers` instance (so empty-price `Update`
early-returns test preservation of the previous `List`).

Layout:
- magic `BACB`, `u32` op count, then `op_count` ops:
  - tag `1` (`Update` + expected blocks):
    `c2_scaled i32` (`c2 = c2_scaled / 10000.0`), `s1_scaled i32`, `n_prices u32`,
    `n_prices` × `price_scaled i32` (`price = k / 10000.0`),
    `n_blocks u16`, then per block:
    `kind i8, n_at u16, n_at × i32 allow_times, n_ser u16, n_ser × i32 allow_times_serial`.
  - tag `2` (`GetByTimeOffset` + `calcAllowance` query):
    `time_offset i32, charge_allow_times i32, discharge_allow_times i32`,
    expected `allowance i8, reason i8, rem_called u8, n_rem u16, n_rem × i32 remaining`.

### Additional local-only checks (also not checked in)

Two additional checks were run offline during development but their fixture
binaries are intentionally **not** checked in:

- `relative_percent_nov25` — a raw day extracted from the stock device's
  persisted `prices_data_v6` (`Curr` day `2026-11-25`, SE4; `Absolute`
  userPrices SEK/kWh + cloud `Relative` percent). It is not redistributed here;
  the offline check verifies `round4(100 * tanh(Absolute / M - 1))` with
  `M ≈ 3.0527323692`, and the checked-in unit tests cover the formula and local
  reference window synthetically. Set `LCE_VENDOR_RELATIVE_FIXTURE` to a local
  `RPN1` file to run the optional fixture test.
- `hysteresis_ctrl` — synthetic `HysteresisCtrl[int8]` input/output vectors
  generated by executing the firmware ELF in Unicorn (magic `HYST`, 3,000
  sequences, 143,159 ops; no firmware code or data is stored in the fixture).
  Set `LCE_VENDOR_HYSTERESIS_FIXTURE` to a local copy to run the optional
  fixture test; the checked-in unit tests cover the state machine directly.

`app/src/vendor_prices.rs` also contains the two-segment local reference-window
helpers (`complete_window_mean`, preferred on complete pure-spot windows by
the local `Vendor` planner, and `local_reference_mean` as fallback); its window
is verified by a fixed-offset unit test (`[yesterday 13:30 local, today 24:00
local)`), and the offline persisted-day check (not checked in) anchors its exact `Relative` functional form. `app/src/vendor_planner.rs` unit tests cover the local
planner's trademark-safe UI strings, settings, negative/zero spot handling,
per-MWh host fallback scaling, pure-spot reference means, registration,
build/validate path, sub-condition helpers and schedule-hysteresis helper.

`rk_buf_expected_lcg.hex` holds **derived enum outputs only** from executing
stock 2.36.8 `ReserveKind` (`0x7d2410`) in Unicorn (no firmware code, no user or
correspondent data): for six `Original` reserve threshold configurations
(derived via real `UpdateReserveByMode` from raw `srt/ert` `(25,10)`, `(76,15)`,
`(56,56)`, `(70,30)`, `(27,10)` with `Template.Plenty=98`, and `(40,20)` with
`Plenty=80`), eight SoC input sequences each (cold start `currentBuffer` zero and
`cache.reserveKind = 0x800` per sequence, `ReserveKind(soc, 50)` with
`balancingValidate = 0`): ascending `0..=105`, descending `105..=0`, and six
200-tick LCG walks starting at SoC 50 with per-config LCG seed `12345 + ci*977`
(LCG `s = s*6364136223846793005 + 1442695040888963407 (mod 2^64)`, `next = s>>32`,
`range(n) = next % n`; per tick `r = range(10)`: `r < 4` → `+= range(5) - 2`,
`r < 8` → `+= [-6,-4,-3,3,4,6][range(6)]`, else `soc = range(106)`, clamped
`0..=105`). Each expected `uint16` is stored as 4 lowercase hex digits
(8,472 values total). `segment_buffer_matches_elf_reservekind_vectors`
regenerates the inputs and checks every output exactly.
