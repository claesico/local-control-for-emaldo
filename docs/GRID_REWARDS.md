# Grid rewards and frequency-regulation operation modes

Status: **implemented and live-validated on hardware** (2026-12-20), **off by
default**. Grid rewards shares the single Emaldo cloud switch
(`driver.vendor_cloud.enabled`) and is enabled together with it on the
**Emaldo servers** tab using the battery's device token (no account sign-in
needed; optional UAC link for the app plan table — see
[`DRIVER_OPERATION.md`](DRIVER_OPERATION.md#emaldo-cloud-and-grid-rewards-one-opt-in-switch-off-by-default)).
There is no separate `gridrewards.enabled`, `gridrewards.ui_enabled`,
`--grid-rewards-ui` flag or `LCE_GRID_REWARDS_UI` env switch. Fast FCR
actuation is gated behind `gridrewards.allow_fast_fcr` until validated on the
operator's own installation (`gridrewards_benchmark` + prequalification
rehearsal). Paid participation requires an external aggregator/balance-responsible
contract ([§6](#6-risks-and-safety-invariants),
[§7.4](#74-what-remains-external-or-optional); see [`ISSUES.md`](ISSUES.md) §4).

**Web UI visibility:** the Grid rewards tab is shown while that shared Emaldo
switch is on (`GET /api/v1/role` exposes it as `emaldo_enabled`, following
config changes without restart). Turning the switch off disables both the
cloud leg and Grid rewards.

Evidence comes from three places:

- **Current `lce` source** (`app/src/`, `bridge/crates/planner-api/`).
- **Vendor IoT firmware** (`app.bin`, md5 `94d351b8f1857c79cd710f2f95347cf2`,
  iot v2.35.x): Go type metadata read with `scripts/gotypes.py`, function
  boundaries from `pclntab_map.json` (`scripts/pclntab_dump.py`), ARM
  disassembly. Addresses below are VAs (`file offset + 0x10000`).
- **Decompiled Android app** (`Mcu.java`, `BmtCmd.java`,
  `FamilyBalanceContractInfoResponse.java`, `GridRewardsIncomeFragment.java`).

No installation-specific identifiers are included.

---

## 1. Executive summary

"Grid rewards" on the Emaldo Power Core is not a single mode. It is a stack of
**seven balancing products** (`FCR-N`, `FCR-D Up`, `FCR-D Down`,
`FCR-D Complex/Up+Down`, `mFRR Up`, `mFRR Down`, plus an `Off`/limp fallback),
wrapped in **SOC preparation**, **Limited Energy Reservoir (LER) management**,
**prequalification test runs**, and a **reward-mode switch** (`traditional` vs
`AI` / `grid reward`, with pause/resume) that arbitrates against the price
optimizer, EV charging, boost, peak shaving and grid-export modes.

Where `lce` stands today:

- **Driver role (`lce driver`):** `lce` implements the full local balancing
  stack in `app/src/gridrewards/` (off by default). It decodes HiSolar `0x0FB2`
  (mHz) grid frequency, schedules and persists FCR/mFRR tasks, prepares SOC
  and clamps power to LER endurance bounds, ramps and meters `mFRR Up/Down`,
  modulates `FCR-N` / `FCR-D Up/Down/Complex` through a real-time write lane in
  `control.rs`, co-optimises balancing capacity/energy revenue against spot
  arbitrage in the DP planner, settles each finished task to local JSONL/CSV,
  and can POST settlements and live telemetry to an operator-configured
  aggregator webhook. `policy::Engine` remains the **single bus writer**, so
  hard limits, fuse guard, protection derate, BAK freshness, startup-zero and
  the dead-man stay authoritative over every balancing command.
- **Bridge role (`lce run`):** the stock Go app still contains Emaldo's FCR/mFRR
  stack, and `lce` decodes its read-only E2E `0x45` state. However, Emaldo
  starts and stops balancing over **vendor MQTT** (`iot/<bmt_id>/down/cmd`),
  *not* E2E, and reports settlement/capability data back to the vendor cloud.
  In bridge local mode `lce` closes vendor egress, does not mirror
  logins/beacons (`app/src/bridge/vendor.rs`), does not relay vendor MQTT, and
  answers `get-home-fcr-*` REST calls with `Status: 0` (`app/src/bridge/api.rs`).
  Paid participation through the vendor app therefore requires
  restoring/relaying the vendor cloud path — which only works on vendor app
  **≤ v2.35.x** anyway (v2.35.7 / v2.36.8 DoH defeats the bridge's DNS pins).
  (That bridge-mode limitation is separate from standalone `lce`'s own
  `vendor_cloud.mqtt_watch` session on `iot/<id>/down/cmd`, see §3.1.)
- **Payouts:** software alone does not create revenue. TSO ancillary-service
  markets require a prequalified asset and an aggregator / balance-responsible
  party (BRP). `lce` provides the local control, measurement and webhook
  uplink; the operator supplies the aggregator agreement.

---

## 2. Inventory of operation modes

### 2.1 Balancing products (`fcrctrl` / `frr`)

The vendor firmware encodes product kinds as `frr/const.FcrKind` (cloud/task)
and `frr/const.MCUFcrKind` (Bmtp/MCU, both `uint16`). Disassembly of
`FcrKind.String` (`0x4bbe40`), `MCUFcrKind.String` (`0x4bc19c`),
`FcrKind.ToFcrState` (`0x4bbd4c`), `MCUFcrKind.IsBalencingKind` (`0x4bc08c`),
`MCUFcrKind.IsLimpKind` (`0x4bc164`) and APK `Mcu.java`
(`RegulateFrequencyStateType`) gives:

| Product / state | `FcrKind` / `MCUFcrKind` | E2E `0x45` state | Power behaviour | Activation & timing |
|---|---|---|---|---|
| **Off** | `0` (`off`) | `0` `Idle` | Balancing disabled; planner/manual mode owns the battery | Immediate |
| **Preparing / OnHold** | task flag `SOCPreparation` | `1` `OnHold` (UI: `pre_balancing`) | Charges or discharges toward `PreparationUpperLimit` / `PreparationLowerLimit` so the bank can sustain the upcoming bid (`updatePreFcrSoc` @ `0x7cf8c8`, `convertPreparationLimits` @ `0x7d57cc`) | Before task start (`preparednessDuration`); vendor logs `"need charging for fcr d up"`, `"soc fulfills for fcr n"`, `"preparation takes too long"` |
| **FCR-N** | `1` (`fcr-n`) | `2` `FcrN` | Symmetric, continuous proportional response to frequency deviation around nominal (`NFcrEntity.CalcPower` @ `0x5b647c`); random dither (`addRandomPower`) + endurance clamp | Continuous during `[start, start + minutes]`; `maxPower` in W |
| **FCR-D Down** | `2` (`fcr-d down`) | `3` / `4` (see caveat below) | One-directional activation when frequency leaves the deadband (`DDownFcrEntity.CalcPower` @ `0x5b4df4`) | Scheduled window; `maxPower` in W |
| **FCR-D Up** | `3` (`fcr-d up`) | `4` / `3` (see caveat below) | Opposite-direction activation (`DUpFcrEntity.CalcPower` @ `0x5b5934`) | Scheduled window; `maxPower` in W |
| **FCR-D Complex (Up+Down)** | `100` / `0x64` (`fcr-d complex`) | `5` `FcrDUpDown` | Simultaneous Up and Down capacity reservation; separate per-direction caps (`MaxDComplexPower map[MCUFcrKind]uint16`, `IsComplex=true`, shared `GroupId`) | `set_complex_fcr_schedule` with a sub-task list |
| **mFRR Up** | `11` / `0x0b` (`mfrr-up`) | `6` `MFRRUp` (manual/scheduled upward reserve) | Ramps to a target power, holds for the activation window, ramps back (`mfrrEntity.CalcPower` @ `0x5b9578`); optional curve edits (`AddMFRRCurve`) and PQ overlap | Quarter-hour aligned (`activation_time`, `start_time`, `end_time`, `ramp_up_duration_sec`, `ramp_down_duration_sec`, `log_extend_duration_sec`) |
| **mFRR Down** | `12` / `0x0c` (`mfrr-down`) | `7` `MFRRDown` | Same as mFRR Up with opposite sign | Same as mFRR Up |
| **Limp / fallback kinds** | `4`, `5` (`IsLimpKind` returns true for `0, 4, 5`) | `0` `Idle` | Local fallback power/frequency limiting (`internal/limpops`, `limpsubops.M2P2F1`, Bmtp `ReadLimp`/`WriteLimp`) | Autonomous / pushed by MCU state |

**Recovered frequency constants** (`frr/const.NewGridFreq` @ `0x4bbabc`):

- Mode `1`: nominal band **49.95 Hz – 50.05 Hz** (`0x4247cccd`, `0x42483333`).
- Other modes: base **50.10 Hz** with a **0.01 Hz** offset/hysteresis step,
  converted to integer **mHz** (`× 1000.0`) with up/down threshold pairs.
- `DUpFcrEntity.calcNormalActivatePower` (`0x5b59e8`) and
  `DDownFcrEntity.calcNormalActivatePower` (`0x5b4ea8`) scale the contracted
  capacity linearly across the activation band, clamp outside it, and switch
  between `calcPowerNonLER` and `calcPowerLER` when LER is active.
- In `lce` (`app/src/gridrewards/fcr.rs`), `FCR-N` uses a 49.90–50.10 Hz
  proportional band (49.95–50.05 Hz is inside the configurable deadband) with
  optional deterministic dither; `FCR-D Up/Down` start at 49.9 / 50.1 Hz with
  a 0.4 Hz slope to full capacity and a configurable activation hysteresis
  latch (`fcr_hysteresis_hz`, default 0.02 Hz).

**Caveat — Up/Down numbering mismatch in the vendor firmware:**
`FcrKind.String()` and `emulator/mqtt_pub.py` label `2 = fcr-d down`,
`3 = fcr-d up`, `11 = mfrr-up`, `12 = mfrr-down`, but `FcrKind.ToFcrState()`
maps `2 → 3 (FcrDUp)`, `3 → 4 (FcrDDown)`, `11 → 7 (MFRRDown)`,
`12 → 6 (MFRRUp)`, matching the APK enum names. `lce` follows the string-table
/ APK convention (`2` = FCR-D Down = charge, `3` = FCR-D Up = discharge,
`11` = mFRR Up = discharge, `12` = mFRR Down = charge), which was confirmed
against physical battery and meter power on live hardware.

**LER (Limited Energy Reservoir), NEM/AEM and prequalification:**

- `CommonFcrEntity` (`internal/frr/impl/fcr/internal/core`) tracks `FRef`,
  `NemCurrent`, NEM/AEM enablement, endurance (`calcEndurance`,
  `calcMaintained`, `GetMinPowerForCalcEndurance`) and SOC-derived thresholds
  (`internal/frr/impl/fcr/internal/ler`: `calcThresholdN`, `calcThresholdDUp`,
  `calcThresholdDDown`, `ReCalcThreshold`). Inverter LER events arrive via
  `ler.StatusFromInverterEventReq` (AEM/NEM).
- `balancingcapabilityprovider` computes and uploads the bank's available
  energy/power per product (`BalancingMaxEnergyForFcrN`,
  `BalancingMaxChargeEnergyForFcrDown`, `BalancingMaxDischargeEnergyForFcrUp`,
  `SystemMaxRatedForFcrN`, …).
- Prequalification / test runs (`internal/frr/impl/fcr/prequalification`,
  `hermes.new{Sine,Step,Ramp,LER}FCRReviewGridConditionProvider`) inject
  synthetic sine, step, ramp and LER frequency profiles (`FcrTestCase`,
  `FcrTestSineCycleTime`, `FcrTestSineTotalCycles`; `FcrTestCase` `5` and `6`
  are mFRR PQ tests per `ISMFRRPQ` @ `0x4bb9c0`).

### 2.2 Reward-program and reserve modes

| Mode | Vendor representation | Interaction with balancing |
|---|---|---|
| **Traditional FCR rewards** | `settings.FcrRewardsModeType` = `traditional`; contract signed (`/bmt/get-family-balance-contract-info/`, `signed`, `contract_status`, `revenue_type`) | Executes cloud MQTT FCR/mFRR schedules alongside spot-price reserve mode. `lce` equivalent: `gridrewards.reward_mode = "traditional"` — scheduled tasks run as configured; the price planner follows its normal plan outside active directives |
| **AI grid-rewards mode** | `FcrRewardsModeType` = AI / `grid reward` (`FcrRewardsReal`, `IsFcrRewardPause`; `UpdateFcrRewardsMode` polls every 24 h + push notices); reserve mode `3 = aiAdapter` (`set_reservemode_ai`, `get_aimode_settings`) | Cloud co-optimizes FCR capacity + spot arbitrage. `lce` equivalent: `gridrewards.reward_mode = "ai"` — scheduled tasks are exported as `BalancingWindow`s to the DP planner (SOC headroom reserved, mFRR blocks pinned, capacity + energy revenue weighed against arbitrage and wear), and upcoming windows also get a 1 h SOC-conditioning lead |
| **Paused rewards** | `SetFcrRewardPause` / `is_pause` in contract info; family-level pause (`"family still has other devices, skip pausing fcr reward"`) | `gridrewards_pause` / `gridrewards_resume` suspends actuation (including live prequalification) without deleting tasks |
| **Price tracking / scheduled / custom modes** | Reserve modes `1` / `2` / `0x1A` 96×15 min override table | In `lce`, `policy.mode` (`auto`, `optimize`, `idle`, `charge`, `discharge`, `manual_schedule`) and planners (`greedy`, `dp`, `simple`, `patient`) yield to any fresh balancing directive; `dp` and `greedy` also plan around upcoming balancing windows |

### 2.3 Adjacent grid-export, peak and safety modes that interact with rewards

These are not paid ancillary services by themselves (except where an aggregator
bundles peak/flexibility), but the vendor firmware couples them directly to
FCR eligibility and runtime arbitration:

| Mode | Vendor surface | Coupling to grid rewards |
|---|---|---|
| **Sell Back to Grid / VPP** | E2E `0x05` write (`[on, len, user_id]`) / `0x06` state | Master export switch; `"sell back to grid is disabled"` |
| **Manual Selling** | E2E `0x80` write (`[on, target_kwh u32le, expand]`) / `0x81` state | Target-kWh discharge session; `"manual selling master preempted by higher priority mode"` |
| **Selling Protection** | E2E `0x5E` write (`[on, threshold_kwh u32le]`) / `0x5F` state | Daily export cap; `"selling protection limit reached"` |
| **Peak Shaving** | E2E `0x57`/`0x58`/`0x5A`/`0x5C`; `fcrctrl/adapter/bmtp.peakShaving` | Lives *inside* the FCR adapter (`PeakShavingLimiter`, `"bmtp adapter peakShavingLimiter FcrIsExec:"`). Eligibility read `ReadFcrRewardsRequireInfoRsp` returns `PeakShavingEnabled`, `PeakShavingMinimum`, `PeakShavingFlexibleEnergy`, `Fuse`, `HasBSensor` |
| **Boost** | HiSolar `0x0FF6` (`ToggleBoost`) | Vendor explicitly rolls back boost before/after FCR (`"ToggleBoost: rollback disable FCR failed"`, `"rollback enable FCR failed"`). In `lce`, an active balancing directive beats boost |
| **EV charging (built-in + OCPP)** | EV controller / breaker | Built-in EV *auto* sessions yield while `gridrewards.preempt_ev` is set (manual sessions stay under driver control); OCPP main-fuse limiting remains authoritative |
| **Sleep / inverter power-down** | `policy.sleep` (MCU sysfs `inverter_*`) | Powered-down inverters cannot regulate. `SleepController::inhibit(reason)` keeps inverters awake during balancing and pre-wake; DP/greedy never schedule sleep inside or just before a balancing window |
| **Hard limits, derate, fuse guard, phase balance, emergency charge** | `hardlimits.rs`, `derate.rs`, `fuse.rs`, `phasebal.rs` | Remain authoritative on every balancing setpoint. Balancing directives force symmetric delivery (house-load `phase_balance` is bypassed while active). Non-fast setpoint refinements < 10 W (`WRITE_DEADBAND_W`) wait for keepalive so BMS current-share derate wobble cannot exhaust the planner write budget |
| **Protective grid-frequency limit** | BST `0xA04D` / `0xA051` (`SetGridFrequencyUpperLimit`); INVT/BST grid-code limits | Grid-code over-frequency protection, *not* paid FCR, but shares the frequency input |

---

## 3. Vendor architecture and wire surface

### 3.1 Cloud → module

**MQTT** (`iot/<bmt_id>/down/cmd`): verified by disassembly of 2.36.8
`internal/mqtt/handler.CmdDomain.Register` @ `0x84468c` (all VAs below are
2.36.8). `CmdDomain` is the **only** command domain registered on MQTT in
2.36.8: it subscribes on `iot/%s/down/cmd` (format string `0xefe28b`, length 15)
and registers **exactly four verbs**:

| Verb on `down/cmd` | Envelope struct (Go rtype VA) | `payload` struct (Go rtype VA) |
|---|---|---|
| `set_fcr_schedule` (key `0xeffcd4`, len 16) | `model.FcrScheduleCmd` (`0x1d513a0`) | `model.FcrTaskParams` (`0x1d99e38`) |
| `set_complex_fcr_schedule` (key `0xf0f746`, len 24) | `model.FcrComplexScheduleCmd` (`0x1d5141c`) | `model.FcrComplexScheduleTask` (`0x1d72fac`) |
| `set_mfrr_schedule` (key `0xf01d3e`, len 17) | `model.MfrrScheduleCmd` (`0x1d51498`) | `model.MfrrScheduleTask` (`0x1d99f74`) |
| `set_mfrr_eam_schedule` (key `0xf09696`, len 21) | `model.MfrrEamScheduleCmd` (`0x1d51514`) | `model.MfrrEamScheduleTask` (`0x1d8dd6c`) |

- Envelopes are **plain unencrypted JSON** unmarshaled by `types.Helper.Unmarshal`
  (`0x83f628`, `encoding/json/v2`) into structs with tags `json:"cmd"`,
  `json:"trace_id"`, `json:"ver"`, `json:"bmt_id"`, `json:"payload"` — i.e.
  `{"cmd": "<verb>", "trace_id": "…", "ver": "…", "bmt_id": "…", "payload": {…}}`.
- **`del_fcr_tasks` is NOT one of the four stock MQTT `down/cmd` verbs** in
  2.36.8. `del_fcr_tasks` exists as a `cloudr`/local route
  (`cloudr.DeleteFcrTasksCmdReq` `{type, params: [id…]}`, invalid param → error
  code 18 `"invalid delete fcr task param"`). On stock MQTT task stops use
  **`kind = 0`** with the task `id` in `payload.id`.
- **`kind` and `kind=0` stop semantics (verified in `fcrctrl`, 2.36.8):**
  - `FcrKind` values: `0` off, `1` FCR-N, `2` FCR-D Down, `3` FCR-D Up, `11`
    mFRR Up, `12` mFRR Down, `100` FCR-D complex (`FcrKind.String` `0x50bfa4`;
    `IsMFRR` `0x50bf40` is true for `{0, 11, 12}`).
  - `set_fcr_schedule` → `ctrl.SetSchedule` (`0x7db964`): accepts `kind` in
    `{0, 1, 2, 3, 11, 12, 100}`, anything else returns error code **4**
    (`"fcr kind is unknown"`). `Kind == 0` branches at `0x7dba84` to
    `(*ctrl).abort(ID)` at `0x7dbb38` **before** any power/duration checks.
  - `set_mfrr_schedule` → `ctrl.SetMfrrSchedule` (`0x7dc3ec`) and
    `set_mfrr_eam_schedule` → `ctrl.SetMfrrEamSchedule` (`0x7dce50`): `kind=0`
    calls `(*ctrl).abort(ID)` (`0x7dc660` / `0x7dd300`); non-zero `kind` must be
    **11 or 12**, otherwise code **4**. `abort` (`0x7dd398`) → `abortTask`
    (`0x7dd460`) calls task-store `Abort([]string{ID})` on that task id.
- **mFRR `activation_type`, `bidding_capacity` and `test_case` (verified):**
  - `activation_type` (`u8`) is copied to `InsertTaskParams.ActivationType`
    (`0x842d34` for mFRR, `0x843b5c` for EAM; field offset 177) and then to
    `Task.ActivationType` (`NewMfrrTaskFromParams` `0x7e4cb0..0x7e4cb4`, byte
    offset 161). A full-text scan finds **no read of `Task.ActivationType` in
    `fcrctrl` / `cmreserve` / `frr`**: it is persisted metadata, not a timing or
    direction switch. Charge/discharge direction comes from `kind` (11 =
    discharge Up, 12 = charge Down).
  - `bidding_capacity` (`i64`) does **not** override `max_power` / `maxPower`:
    `mfrrScheduleParams` (`0x842d44`) copies `max_power` into
    `InsertTaskParams.MaxPower` and `bidding_capacity` separately into
    `BiddingCapacity` (offset 80); `setCmSchedule` (`0x7dcd8c`) maps `MaxPower`
    to `SetCmScheduleParams.ReservedPower` and `NewMfrrTaskFromParams`
    (`0x7e4bc0`) maps `MaxPower` to `Task.MaxPower`. `BiddingCapacity` lands on
    `Task.BiddingCapacity` (offset 84) for pre-VPP/bid bookkeeping.
  - `test_case` / `testCase` selects prequalification waveforms when non-zero
    (`prequalification.newFCRGridProvider` `0x619d4c`: FCR-N `testCase` 2 =
    `NStepGridProvider`, 3 = `NSineGridProvider` using `testSineCycleTime` /
    `testSineTotalCycles`, 4 = `NLERGridProvider`; FCR-D cases 1/3/4).
    `FcrTestCase.ISMFRRPQ` (`0x50bb14`) marks **`testCase` 5 and 6** as mFRR PQ
    tests (`FcrTestCase.String` `0x50bb40`: `5 → "15"`, `6 → "30"`). In normal
    mFRR (`test_case == 0`), `SetMfrrSchedule` routes to `setCmSchedule`
    (`0x7dc854`) → `cmReserve.SetSchedule` (`0x7b092c`), which checks
    quarter-hour alignment (minutes `{15, 30, 45, 0}` → code **7**) and lead
    time (code **9** `"the start time is not 5 minutes earlier"`).
  - `pqFrequency` only sets `Task.PQFrequency` (`csvlogconst.CsvPQFrequency`,
    CSV logging cadence), never power.

```text
FcrTaskParams (json, model.FcrTaskParams @ 0x1d99e38):
  id, kind (u8), maxPower (int, W), bidding_capacity (i64),
  start (int64, unix), minutes (int64), force (bool),
  testCase (u16), testSineCycleTime (u16), testSineTotalCycles (u16),
  caption, exampleFile, remoteLogDir, dryRun (bool), pqFrequency (u8), logFormat (u8),
  postHighFreqDataCounter (i8),
  soc_preparation (bool), preparation_data_type (u8),
  preparation_upper_limit (f32), preparation_lower_limit (f32)

model.FcrComplexScheduleTask (json, @ 0x1d72fac — note `model.*`, not `cloudr.*`, on MQTT):
  id, start, minutes, dryRun, force, logFormat,
  tasks: [FcrTaskParams…], postHighFreqDataCounter

MfrrScheduleTask (json, model.MfrrScheduleTask @ 0x1d99f74):
  kind (u8), activation_type (u8), start_time, end_time, activation_time,
  minutes, max_power (int W, snake_case), bidding_capacity (i64), force (bool),
  test_case (u8), remote_log_dir, id, log_format, postHighFreqDataCounter,
  soc_preparation, preparation_data_type, preparation_upper_limit, preparation_lower_limit,
  ramp_up_duration_sec, ramp_down_duration_sec, log_extend_duration_sec

MfrrEamScheduleTask (json, model.MfrrEamScheduleTask @ 0x1d8dd6c — exact tag order):
  id, kind (u8), activation_type (u8), start_time (i64), end_time (i64),
  max_power (int W), force (bool), dry_run (bool — snake_case!),
  remote_log_dir, log_format (u8), postHighFreqDataCounter (i8),
  log_extend_duration_sec (i64), ramp_up_duration_sec (i64), ramp_down_duration_sec (i64)
  (NO `minutes`, NO `activation_time`, NO `bidding_capacity`, NO `soc_preparation`, NO `test_case`)
```

**EAM timing and dry-run (verified in 2.36.8):**
- `mfrrEamScheduleParams` (`0x8438c0`) builds `InsertTaskParams` with
  `MFRRActivationTime = start_time` (`0x843ba4`), `MFRREndTime = end_time`
  (`0x843bb0`) and `Duration = end_time - start_time`; `NewMfrrTaskFromParams`
  sets `Task.StartTime = MFRRActivationTime` and `Task.EndTime = MFRREndTime`.
  `SetMfrrEamSchedule` rejects non-positive duration (and ramp durations that
  do not fit) with code **16** (`"invalid task duration"`, `0x7dd0b4`) and maps
  late/invalid receive windows to code **9** (`0x7dd28c`).
- Unlike non-EAM mFRR (`setCmSchedule`), `SetMfrrEamSchedule` / `RefreshMFRREAM`
  (`0x7e8008`) do **not** apply the quarter-hour modulo check:
  `classifyMFRREAMReceiveTime` (`0x7e4144`) classifies `now < start_time` vs an
  already-started window (`start_time <= now < end_time`, which is accepted).
- EAM `dry_run` (`bool`) and FCR `dryRun` set `Task.DryRun` (offset 80), read by
  stock `updateFcr` / `updateMfrr` (`ldrb […, #80]` @ `0x7dea08`, `0x7df75c`) to
  suppress power actuation.

**MQTT responses / ACKs (`model.CmdAck` `0x1d25b98`, `model.FcrScheduleResult` `0x1d02534`):**
- JSON tags: `CmdAck` = `{"cmd,omitempty": string, "code": int, "result,omitempty": any}`;
  `result` = `{"bmt_id": string, "task_ids": []string}`.
- All handlers call `types.Helper.Publish` (`0x83f4d0`) on success, handler error
  and JSON unmarshal error; `Helper.Publish` hardcodes **QoS 1** (`mov r0, #1;
  strb [sp,#24]` at `0x83f514`) and publishes to `msg.GetResponseTopic()` (MQTT
  v5 response-topic property of the incoming message) when non-empty, falling
  back to `handler.fallbackAckTopic` = `fmt.Sprintf("iot/%s/up/resp", deviceID)`
  (`CmdDomain.Register` `0x84473c`, format string `iot/%s/up/resp` @ `0xefcc30`,
  length 14 — **no `<verb>` suffix in the stock fallback topic itself**; the
  `<verb>` suffix arrives via the MQTT v5 response topic or cloud convention).
- Verified values inside `CmdAck`:
  - `cmd` = envelope `cmd` string (`[envelope+0]`).
  - `code` = **0 on success** (zero-initialised struct on the success publish
    path `0x843760..0x843870` / `0x8410f4..`); on handler error
    `base/error.GetCodeByError` (`0x6248b8`) looks up a 19-entry map of
    `errors.errorString` globals and `uxth`-truncates the code to uint16. When
    unmapped (`ok == false`), `mvn r1, #0` + `uxth` yields **65535** (positive
    integer `65535` in JSON, not `-1`).
  - `result.bmt_id` = `handler.deviceID` (module's own device id, offset 28 of
    handler); stock `result.task_ids` is a 1-element slice `[]string{payload.ID}`.
  - The 19 `GetCodeByError` codes (mapped in non-address order to globals
    `0x1e671c0..0x1e67250`; verified from each error string):
    `1` task is busy, `2` task is overlaping, `3` task id exists, `4` fcr kind is
    unknown, `5` unknown complex task, `6` not supported, `7` activation time
    must be at quarter hour (0, 15, 30, 45 minutes), `8` task conflict,
    `9` the start time is not 5 minutes earlier, `10` task save failed,
    `11` not signed, `12` task is activated, `13` forced setting error,
    `14` invalid mfrr time config, `15` cm task is overlaping, `16` invalid task
    duration, `17` cm window conflict, `18` invalid delete fcr task param,
    `19` maximum bid capacity cannot be zero.

**What `lce` implements today (Phase 1) vs stock:**
- `lce` (standalone driver, not bridge mode) can hold the `iot/<id>/down/cmd`
  session with `vendor_cloud.mqtt_watch = true`. Enabling the **Emaldo servers**
  switch (`apply_emaldo_switch(true)`) now sets `mqtt_watch = true`
  automatically; it remains `false` by default in config.
- `mqtt_watch` logs every push and records plan-shaped payloads passively. For
  vendor schedule verbs — the four stock verbs plus `del_fcr_tasks` and the
  `set_fcr_complex_schedule` alias — it routes into the Grid rewards command
  funnel (`gridrewards/commands.rs`) **only when `vendor_cloud.commands.control`
  is `true` (default `false`)**, and publishes a QoS 1 `CmdAck` JSON on **both
  `iot/<id>/up/resp`** (stock's bare fallback topic) **and `iot/<id>/up/resp/<verb>`**
  (per-verb path): because `mqtt_watch` uses an MQTT 3.1.1 session, an EMQX broker
  strips MQTT v5 Response Topic properties on delivery, so exact v5
  `GetResponseTopic()` targeting cannot be honoured without a v5 client (see §7.4):
  - `code: 0`, `result: {bmt_id: <id>, task_ids: [affected task ids]}` on success
    (new/replaced task id on insert/complex; cancelled id(s) on `kind=0` stops
    and `del_fcr_tasks`).
  - non-zero `code` on rejection — mapped from `GetCodeByError` categories where
    identifiable (`2` overlap, `3` duplicate id, `4` bad kind, `5` bad complex
    sub-task, `6` unsupported/`testCase`, `7` quarter-hour, `9` lead time, `16`
    duration/time bounds, `18` missing/invalid stop or delete id, `14` ramp time
    config) and `65535` for unmapped errors — with `task_ids: []`.
  - `commands.control = false` (`Decision::Ignore`) also returns a non-zero ACK
    (`code: 65535`) and logs clearly that nothing was executed, rather than
    silently dropping.
- Supported task semantics in `lce`: `kind=0` cancels by non-empty `id` via
  `TaskStore::cancel` (idempotent `Ok` for an unknown non-empty id, empty `id`
  rejected; local prequal runs untouched); `del_fcr_tasks` accepts `id`,
  `params` and `task_ids`; `force=true` replaces same-id tasks and aborts
  overlapping unfinished tasks in one atomic store update (mirroring stock
  `tasks.refresh` delete-conflicts-then-insert at `0x7e7e70`); `max_power`
  governs power (`bidding_capacity` never overrides it); `activation_type` is
  metadata-only; EAM uses `start_time`/`end_time` without a quarter-hour check;
  `Task.dry_run` computes status only and never emits a bus directive or
  settlement record (fixed in `engine.rs` — previously `Task.dry_run` was not
  checked there).
- **Non-zero `testCase` / `test_case` is explicitly rejected by `lce`**
  (`Err("unsupported vendor testCase N …")`, MQTT `code: 6` "not supported") so
  stock prequalification waveforms never silently run as constant-power blocks.
  Use `lce`'s own reviewed `gridrewards_prequal_start` (`TestWaveform` +
  `PrequalRun`, dry-run by default) for prequalification rehearsals instead.
- **`emulator/mqtt_pub.py` and local controllers:** `lce`'s MQTT/REST command
  handler (`commands::dispatch` → `gridrewards::commands::dispatch`) still
  accepts the vendor verbs directly for bench/controllers (and E2E `cloudr`
  `set_*` schedule verbs route through the same funnel behind `control`).

`emulator/mqtt_pub.py` already crafts `set_fcr_schedule` and `set_mfrr_schedule`
frames for the QEMU bench. Note `get_prices_setting` is not a stock MQTT
`down/cmd` verb in 2.36.8 (its string reference is in `cloudr.init` @ `0xcfe144`,
i.e. E2E); `lce` also keeps its existing `get_prices_setting` reply on MQTT for
compatibility, which does not collide with any stock MQTT handler.

**Local / `cloudr` routes:** `get_fcr_state`, `get_fcr_tasks_info`,
`get_fcr_reward`, `get_fcrreward_requireinfo`, `read-fcr-reward-setting`,
`set-forced-fcr-error`.

**App REST endpoints** (proxied/stubbed by the bridge today):
`/bmt/get-family-balance-contract-info/`,
`/home/get-home-fcr-predict-revenue-summary/`,
`/home/get-home-fcr-predict-revenue-daily/`, `/bmt/stats/revenue-v2/day/`,
`/bmt/get-manual-selling-history/`.

### 3.2 Task engine and actuation inside the vendor app

- `internal/fcrctrl` (`ctrl.go`, `ctrl_fcr.go`, `ctrl_mfrr.go`,
  `ctrl_mfrr_pq_overlap.go`, `task_insert_util.go`, `status.go`) maintains a
  persisted task list (`bucket_fcr_tasks` / file DB, protobuf `tasks.Task` +
  `MFRRExpandTask`), resolves overlaps (including optional mFRR PQ overlap,
  `mfrr-pq-overlap-enabled`), checks work mode (`StartFCR - checkWorkMode -
  FR_N / FR_DD / FR_Complex`), runs SOC preparation, and drives the adapter
  state machine (`Off`, `Idle`, `Preparing`, `Activated`, `Busy`, error/abort).
- Hardware adapters (`internal/fcrctrl/adapter/`):
  - **`bmtp` (Power Core):** `base.ExecuteFcr` (`0xc3ca3c`) → `sendCommand`
    (`0xc3d564`) → `Mcu.InverterFcr` → Bmtp command **`0x0016`**
    (`bmtpsdk.(*bmtpSdk).InverterFcr` @ `0x607cb4`), with retry
    (`fcrRetryHandler`) and `InverterFcrRsp` status parsing (NEM/AEM toggles,
    `FcrValue`).
  - **`no_mcu`:** reduced stub (`"nomcu adapter does not support
    FCRLogAdapter"`, `"does not support UpdateLimpSubscribe"`).
  - **`psyche` (Power Sense):** switches grid-frequency data source and runs
    live/review balancing through `hermes`.

Recovered Bmtp `0x0016` payload structs (`scripts/gotypes.py`):

```text
bmtp.InverterFcrReq:
  InverterNotComplexFcrReq:
    Select (InverterSelection), MaxPower (u16), FcrKind (MCUFcrKind),
    OutputLimit (u16), InputLimit (u16), FcrTestCase (u16),
    FcrTestSineCycleTime (u16), FcrTestSineTotalCycles (u16)
  MaxDComplexPower (map[MCUFcrKind]u16), IsComplex (bool), GroupId (string)
  LogFormat, PQFrequency, StartTime (time.Time), EndTime (time.Time)
  MFRRLogExtendDuration, MFRRRampUpDuration, MFRRRampDownDuration (time.Duration)

bmtp.InverterFcrRsp (per inverter 1..3):
  Inv{1,2,3}NemToggle (Toggle16), Inv{1,2,3}AemToggle (Toggle16),
  Inv{1,2,3}FcrValue (u16), Inv{1,2,3}FcrTestCase (u16),
  Inv{1,2,3}FcrTestSineCycleTime (u16), Inv{1,2,3}FcrTestSineTotalCycles (u16)
```

### 3.3 Frequency sensing (`ReadBalancingGridFrequency` @ `0x63df4c`)

| Hardware | Vendor balancing read | Scale | In `lce` driver |
|---|---|---|---|
| **HiSolar** | FC03 **`0x0FB2`** ×1 (`hisolar.ReadBalancingData` @ `0xc5b1ac`) | u16 BE **× 0.001 Hz** (mHz; `50000` = 50.000 Hz; as s16 `50000` reads `-15536`) | Decoded from byte `0x24` of the `0x0FA0×43` block into `InverterState.balancing_freq_hz` (`State::grid_freq_hz` picks the best plausible 45–65 Hz source). During fast-FCR windows `poll.rs` reads `0x0FB2` alone each fast tick and runs a full sweep every 30 s |
| **B-sensor** | `BSensor.readBalancingData` + `startFCRLiveBalancingMode` (`0x5c2d34`) | `0x0077` × 0.01 Hz | Yes (`app/src/meter.rs`), 5 s default cadence (1 s during fast FCR / prequalification via `control.fast_meter_poll`) |
| **INVT** | `invt.readBalancingData` (`0xc70d14`): `0x360D` ×1 + `DoubleChecker` | u16 ÷ 1000 Hz | Not read by default (INVT is reference-only today) |
| **BST (Store)** | `bst.ReadBalancingData` (`0xc54af0`): `0xFE13` ×1, `(raw + 1)` | × 0.01 Hz | Yes (`regs::bst_field::GRID_FREQ` / 100.0) |

### 3.4 Settlement, metering and state reporting

- `internal/collector/balancingcollector`: samples grid/inverter/B-sensor power
  at high frequency during tasks (`PostHighFreqData`,
  `ProvideBalancingTargetPower`, `ProvideBalancingTaskID`), computes mFRR
  energy deltas by trapezoidal integration (`trapezoidWh`, `mfrrDeltas`,
  `mfrrMergedSample`, `balancingcollector_mfrr_pq_overlap.go`), and batches
  uploads (`postBatch`).
- `fcrctrl/csvdump`, `lokitracker`, `thortracker`: per-task CSV logs
  (`/var/log/thorfcr.csv`, `tasks/<id>/<task>.log.gz`) uploaded to the vendor
  cloud for verification/settlement.
- E2E `0x45` (`RegulateFrequencyStateType`, 2 or 4 bytes) pushes the current
  balancing state to the app/HA. `lce` parses this in
  `lce_proto::cmds::parse_fcr_state` and `app/src/bridge/relay.rs`.
- In `lce` driver, `gridrewards/metering.rs` integrates pack power by the
  trapezoidal rule, and `gridrewards/settlement.rs` appends each finished or
  aborted task once to `gridrewards_settlement.jsonl` (CSV export at
  `GET /api/v1/gridrewards/settlement.csv`).

---

## 4. Capability comparison: `lce` driver vs vendor app + bridge

| Capability | Driver role (`lce driver`) | Bridge role (`lce run`) |
|---|---|---|
| Frequency input | HiSolar `0x0FB2` (mHz) per inverter + `0x0FBD` (cHz) + B-sensor `0x0077` + BST `0xFE13`; lightweight 1-register frequency poll during fast FCR | Only what the vendor app exposes over E2E (no raw mHz frequency topic) |
| Fast setpoint actuation | Real-time write lane (`WriteRequest.fast`, `Actuator::apply_fast`) bypasses planner rate limits while keeping every safety gate; uses the cached `0x0FD8..0x0FDD` block template between periodic full read-modify-write verifications (`control.fast_verify_secs`, default 10 s). Measured **100–112 ms** verified round-trip on 2 HiSolar inverters at 9600 baud | No direct bus writes (`writes_enabled = false`); only E2E `0x1A` 15-min SOC-target override table |
| MCU `0x0016 InverterFcr` | Not implemented (`app/src/mcu_proto.rs` has no `0x0016`); Option A over Modbus meets 1 s FCR-D timing on tested hardware | Vendor app owns it, but cannot be triggered locally without vendor MQTT |
| Task scheduler & state machine | Persistent atomic 0600 `gridrewards_tasks.json`, `Off/Idle/Preparing/Activated/Busy/Error`, quarter-hour mFRR validation, overlap rejection, cancel/pause/resume | Vendor app has it, but `lce` cannot inject tasks locally |
| SOC preparation & LER | SOC preparation toward upper/lower limits ahead of tasks, LER SOC band (`reserve_percent`/`absolute_min_percent` + `soc_margin_percent`) and endurance power clamps (`min_endurance_minutes`) | Vendor app has it (driven by cloud tasks) |
| Reward-mode arbitration | `traditional` and `ai` modes; `policy::Engine` single-writer preemption over planner/schedule/boost/sleep; sleep inhibit; EV auto-yield; symmetric 3-phase delivery; fuse guard, hard limits and derate stay on top | Vendor app enforces it internally; `lce`'s own `policy::Engine` runs independently and could fight it |
| AI price + capacity co-optimisation | `BalancingWindow` in `lce-planner-api` (`PlannerInput.balancing`, `Plan.balancing_revenue_eur`, per-slot reserved W; serde-defaulted so older sidecars keep working). DP reserves SOC endurance headroom, pins mFRR blocks with pro-rata capacity + energy revenue, and forbids sleep in/pre-wake of windows; greedy pins mFRR blocks and skips sleep | Not applicable (vendor cloud optimises) |
| Export / VPP / manual selling / selling protection / peak shaving | No dedicated command handlers in `commands.rs` / web UI (encoder/decoder functions exist in `lce-proto::cmds`) | Encoders exist in `lce-proto::cmds` (`encode_vpp`, `encode_manual_selling`, `encode_selling_protection`), but not wired into a UI/MQTT command set |
| Settlement & capability telemetry | Per-task trapezoidal Wh, standby-corrected on-target availability, capacity/energy/wear EUR settlement in `gridrewards_settlement.jsonl`, JSON + CSV REST endpoints, web history card, optional Bearer-authenticated aggregator webhook | `api.rs` returns `Status: 0` for `get-home-fcr-*`, `revenue`, `manual-selling-history` |
| Cloud path for paid rewards | Operator-configured aggregator webhook only (no Emaldo cloud dependency) | Closed in `mode local`/`off`; capped at vendor app ≤ v2.35.x |

---

## 5. Actuation architecture: Option A vs Option B vs Option C

### Option A — SoC fast loop over Modbus RTU (**implemented in `lce`**)

`app/src/gridrewards/engine.rs` samples frequency at `fast_tick_ms` (default
1000 ms, clamped 200–5000 ms) while a fast-FCR window is active, computes
`P(freq)` in Rust, and publishes a `Directive` to `policy::Engine`, which writes
system watts through the real-time lane in `control.rs`.

- **Bus arbitration:** `policy::Engine` stays the single writer. Fast writes
  bypass Gate 3's 5 s / per-minute planner limits but keep Gate 1/2 bounds,
  Gate 4 `writes_enabled`, Gate 5 pre-write snapshot, startup-zero, BAK bank
  freshness, hard limits, fuse guard, protection derate and the dead-man.
- **Register preservation without pre-read:** after the initial full
  read-modify-write pass, fast writes reuse the verified 6-register
  `0x0FD8..0x0FDD` template so MPPT (`0x0FD9`) and charge voltage (`0x0FDA`)
  are never clobbered and no FC03 pre-read is needed. A full read-modify-write
  verification runs every `control.fast_verify_secs` (default 10 s).
- **Bus decontention:** `poll.rs` reads only `0x0FB2` each fast tick (full
  sweep every 30 s), `phase_balance` / `slot_balance` corrections are suspended
  while a directive is active, and the b-sensor meter samples at 1 s on its own
  UART during rehearsals.
- **Measured latency:** on a 2-inverter HiSolar PowerCore 2 at 9600 8N1, a
  forced on-wire 3-phase fast write takes **100.0 ms min / 110.3 ms median /
  112.3 ms p95**, leaving ample margin inside a 1 s FCR-D tick.

### Option B — Offload the fast loop to the sidecar MCU (Bmtp `0x0016`, not implemented)

Mirror the vendor's own split: `lce` runs the task scheduler, SOC preparation,
LER bounds and safety arbitration, and sends the task envelope
(`InverterFcrReq`) to the sidecar over `/dev/ttymxc2` (or via MCU bridge),
letting the MCU/inverter firmware execute the fast frequency loop autonomously
between `StartTime` and `EndTime`.

- **Required work:** capture a real `0x0016` request/response on the QEMU bench
  or a v2.35.x live unit to pin down the Go `time.Time`, `map` and string wire
  encoding inside `InverterFcrReq`; implement `CMD_INVERTER_FCR = 0x0016` in
  `mcu_proto.rs`; handle `fcrRetryHandler`-style ACKs and `InverterFcrRsp`
  NEM/AEM status.
- **Blockers/risks:** unknown exact `0x0016` byte layout until captured; some
  live sidecars have a silent Bmtp server; the driver currently parks the MCU
  Bmtp poller in favour of direct Modbus/CAN, so ownership of `/dev/ttymxc2`
  must be reintroduced cleanly.

### Option C — Bridge selective vendor-cloud FCR relay (not implemented)

Keep the vendor app as the FCR executor and relay only its FCR MQTT topics,
`balancingcollector` uploads and reward REST endpoints to Emaldo's cloud while
keeping the rest local.

- **Limitations:** preserves a hard dependency on Emaldo's cloud and aggregator
  (the exact dependency this project exists to remove); requires building an
  authenticated upstream MQTT client/relay and reopening egress; **does not
  work on v2.35.7 / v2.36.8** (Finland/Sweden units) because of the vendor DoH
  rework. Useful only as a transitional compatibility mode for ≤ v2.35.x units
  while their aggregator contract is still active.

---

## 6. Risks and safety invariants

- **Who pays without Emaldo's cloud?** TSO/DSO ancillary-service markets
  (FCR-N, FCR-D, mFRR in SE/FI/DK/NO) require a prequalified asset and an
  aggregator/balance-responsible party for settlement. Keeping the hardware
  local does not by itself create a revenue stream: the operator needs their
  own aggregator agreement and configures `gridrewards.uplink` to deliver
  telemetry/settlements to that aggregator.
- **Meter requirement for charging products:** `hardlimits::apply_to_policy`
  always enables the main-fuse guard, which holds charging at `0 W` without a
  fresh grid-meter sample. Any product that charges (`mFRR Down`,
  `FCR-D Down`, or the charging half of `FCR-N` / `FCR-D Complex`) therefore
  requires `hardware.meter_enabled = true` and a working meter.
- **Configured inverter ports must match hardware:** `ensure_startup_zero`
  (`control.rs`) blocks non-zero writes (`STOP_ZERO`) until every configured
  port in `hardware.inverter_ports` is attached and verified at 0 W. Listing
  an unpopulated CH9344 header blocks all non-zero writes; the error event and
  `writes.log` name the missing ports explicitly.
- **Real-time guarantees on 9600-baud RS485:** a single slow or missing
  inverter response can stall a multi-phase update. Units whose wiring or
  inverter count cannot meet their product's slew requirement should increase
  `fast_tick_ms`, run without fast FCR, or add Option B.
- **Battery wear and thermal limits:** FCR-N causes continuous micro-cycling;
  mFRR and preparation windows add throughput. `optimizer.wear_eur_per_kwh` is
  charged against balancing revenue in both the DP objective and settlement,
  and `derate.rs` temperature/voltage/current limits apply to balancing power.
- **DC vs AC measurement:** pack DC power includes inverter standby draw
  (~120 W on a 2-inverter PowerCore 2) and conversion loss (~15–20 % at
  partial load), and the BAK BMS filters current over ~5 s. Both task
  availability and live prequalification therefore subtract the standby
  baseline; prequalification additionally reports AC error/rise time on meter
  plateaus whose before/after idle baselines agree (no house-load step).
- **Safety invariants never relax:** `control.writes_enabled`, `--read-only`,
  startup zeroing, hard SOC/cell limits, BAK seat freshness (30 s per seat),
  charge-MOS protection checks and the setpoint dead-man remain authoritative
  over every balancing command.

---

## 7. Current implementation and usage

The feature is **off by default** (the shared
`driver.vendor_cloud.enabled = false` switch); when disabled it publishes no
MQTT topics, creates no Home Assistant entities, and leaves the price
planner's behaviour unchanged.

### 7.1 Folder boundary (removable as one unit)

Everything **only** relevant to grid rewards lives in
**`app/src/gridrewards/`**:

| file | responsibility |
|---|---|
| `mod.rs` | public exports + step-by-step removal guide |
| `types.rs` | `FcrKind`, `BalancingState`, `RewardMode`, `Preparation`, `Task`, `Directive`, `Status` |
| `config.rs` | `Config`, `LerConfig`, `PrequalConfig`, `PricingConfig`, `UplinkConfig` |
| `store.rs` | `TaskStore`: atomic 0600 `gridrewards_tasks.json` + `gridrewards_prequal.json`, directive slot, fast-tick request |
| `ler.rs` | SOC band, SOC preparation setpoints + LER endurance power bounds |
| `fcr.rs` | FCR-N / FCR-D Up / Down / Complex droop curves, activation hysteresis latch, dither, mFRR ramps, `TestWaveform` |
| `metering.rs` | Trapezoidal-Wh per-task metering, throughput and standby-corrected on-target availability |
| `prequal.rs` | Prequalification run recorder + RMSE / rise-time / steady-state / availability report (DC + clean-plateau AC) |
| `optimize.rs` | Converts scheduled tasks into `lce_planner_api::BalancingWindow`s with contract prices |
| `settlement.rs` | Append-only 0600 `gridrewards_settlement.jsonl` + CSV export |
| `uplink.rs` | Optional aggregator webhook poster (bounded queue, exponential backoff, shared TLS/HTTP helper) |
| `engine.rs` | Pure `evaluate()` / `evaluate_full()` scheduler/state machine + `Controller` thread |
| `commands.rs` | `gridrewards_*` and vendor schedule command handlers |

Shared modules carry **only general-purpose capabilities** plus small,
commented `[gridrewards]` seams:

- `regs.rs` / `poll.rs` / `telemetry.rs`: HiSolar `0x0FB2` mHz decode,
  `State::grid_freq_hz`, `ControlInfo.last_write_ms`, `ControlInfo.fast_meter_poll`
  (1 s meter sampling on its own UART during rehearsals), and a lightweight
  1-register frequency sweep during fast-FCR windows.
- `control.rs` / `bus.rs`: real-time write lane (`WriteRequest.fast`,
  `WriteRequest.force_bus`, `request_system_fast`,
  `request_system_fast_verified`, `Actuator::apply_fast`,
  `control.fast_verify_secs`) and explicit `STOP_ZERO` missing-port diagnostics.
- `sleep.rs`: `SleepController::inhibit(reason)` (30 s dead-man-guarded).
- `policy.rs`: `PolicySource::external_directive`, `fast_tick_ms` (adaptive
  policy loop; 5 s default), `balancing_windows` (fed to `dp`, `greedy` and
  `PlannerInput`, with a plan-cache fingerprint), and the 10 W non-fast write
  deadband (`WRITE_DEADBAND_W`).
- `bridge/crates/planner-api`: `BalancingWindow`, `PlannerInput.balancing`,
  `Plan.balancing_revenue_eur`, per-slot reserved W (all `#[serde(default)]`,
  wire-compatible with existing sidecars).
- `dp.rs` / `optimizer.rs`: balancing-aware planning — dynamic SOC endurance
  band, standby FCR capacity revenue + expected wear, pinned mFRR blocks with
  pro-rata capacity + energy revenue (never inventing energy), and no sleep
  inside or just before a balancing window.
- `logship.rs`: `Target` / `post` exposed `pub(crate)` for the uplink.
- `ev_ctrl.rs`, `main.rs`, `config.rs` (incl. uplink token masking),
  `commands.rs`, `discovery.rs`, `web.rs`, `web/index.html`, `web/app.js`.

To remove grid rewards entirely, delete `app/src/gridrewards/` and the
`// [gridrewards]` blocks listed in `app/src/gridrewards/mod.rs`.

### 7.2 Using it

1. **Prerequisites:** driver role owns the bus; for any product that **charges**
   the battery (`mFRR Down`, `FCR-D Down`, or the charging half of `FCR-N` /
   `FCR-D Complex`), a working grid meter (`hardware.meter_enabled = true`)
   is required — the hard-limits layer always enforces the main-fuse guard on
   charging, which fails safe to `0 W` without a fresh meter sample. Make sure
   `hardware.inverter_ports` lists only populated inverter ports.
2. **Enable & price:** open the **Grid rewards** tab, tick *Enable grid
   rewards*, choose `traditional` or `ai`, and enter your aggregator's
   capacity/energy prices (used by the DP planner and settlement log):
   ```json
   {"cmd": "gridrewards_configure", "args": {
     "enabled": true, "reward_mode": "ai",
     "fcr_capacity_eur_per_kw_h": 1.50, "mfrr_capacity_eur_per_kw_h": 2.00,
     "mfrr_energy_eur_per_kwh": 0.40, "prep_enabled": true
   }}
   ```
3. **Schedule a task** (web form, `gridrewards_task_add`, or the vendor verbs):
   ```json
   {"cmd": "set_mfrr_schedule", "args": {
     "id": "mfrr-1", "kind": 11, "max_power": 2000,
     "activation_time": 1797760800, "start_time": 1797760800, "minutes": 15,
     "ramp_up_duration_sec": 60, "ramp_down_duration_sec": 60,
     "soc_preparation": true, "preparation_upper_limit": 80, "preparation_lower_limit": 40
   }}
   ```
   - `kind`: `1` FCR-N, `2` FCR-D Down, `3` FCR-D Up, `100` FCR-D Complex
     (`set_complex_fcr_schedule` or its alias `set_fcr_complex_schedule` with
     `tasks: [{kind: 3, maxPower: …}, {kind: 2, maxPower: …}]`), `11` mFRR Up
     (discharge), `12` mFRR Down (charge). `kind: 0` on the vendor
     `set_*_schedule` verbs stops/cancels the task with that `id` (empty `id`
     is rejected).
   - Non-EAM mFRR activations must fall on a 15-minute boundary ≥ 6 minutes
     ahead (unless `force: true`). `set_mfrr_eam_schedule` uses `start_time`
     and `end_time` directly (no quarter-hour rule; `dry_run` supported and
     never actuates). Non-overlapping or `force: true` tasks are accepted;
     `force: false` rejects duplicate ids and overlaps.
   - Non-zero `testCase` / `test_case` is rejected explicitly (`unsupported
     vendor testCase N`) — never run as constant power (see §3.1).
   - `del_fcr_tasks` (accepts `id`, `params` or `task_ids`) /
     `gridrewards_task_cancel` aborts; `gridrewards_pause` /
     `gridrewards_resume` pauses actuation (including live prequalification).
4. **Validate & enable fast FCR:**
   - Switch Work mode to **Auto** or **Idle** (no schedule override / manual
     charge) and run the benchmark — it re-writes the current setpoint on the
     wire 8 times without changing battery power and reports min/median/p95/max ms:
     ```json
     {"cmd": "gridrewards_benchmark", "args": {"samples": 8}}
     ```
   - Rehearse a synthetic frequency profile (dry-run by default; live requires
     `allow_fast_fcr = true` and `control.writes_enabled = true`):
     ```json
     {"cmd": "gridrewards_prequal_start", "args": {
       "kind": "fcr-d-up", "max_power_w": 2000, "duration_secs": 120, "dry_run": true,
       "waveform": {"waveform": "step", "base_hz": 50.0, "step_hz": -0.4, "period_secs": 20, "duty_percent": 50}
     }}
     ```
     `gridrewards_prequal_stop` ends it and stores the report (RMSE, rise
     time, steady-state error, availability, PASS/FAIL).
   - **How prequalification is scored:** dry-runs validate the droop →
     hysteresis → LER setpoint pipeline as an explicit loopback (no bus
     writes). Live runs score **baseline-corrected pack DC power** (immune to
     house-load steps on a 16 A phase, which would otherwise swamp a 450 W
     test at the net meter), with tolerances covering inverter conversion
     loss and the BAK BMS's ~5 s current filter (`max_rise_secs` default 8 s).
     During rehearsals the b-sensor meter (on its own UART) samples at 1 s,
     and each activation plateau whose before/after idle meter baselines
     agree also reports true **AC steady-state error and AC rise time**.
   - Once p95 write latency and rise time fit your product's requirements,
     set `"allow_fast_fcr": true` (and tune `fast_tick_ms`, default 1000 ms).
5. **Settlement & uplink:**
   - Every finished/aborted task is settled once into
     `gridrewards_settlement.jsonl` (capacity € + energy € − wear €).
   - Read JSON at `GET /api/v1/gridrewards/settlement` or download CSV at
     `GET /api/v1/gridrewards/settlement.csv` (also linked in the web tab).
   - Optional webhook (`gridrewards_configure` with `uplink_enabled`,
     `uplink_url`, `uplink_bearer_token` — masked as `********` in config
     reads, `uplink_tls_insecure`, `uplink_interval_secs`,
     `uplink_send_on_complete`); `gridrewards_uplink_test` sends a test POST.

### 7.3 Live hardware validation (2026-12-20, `emaldo-battery`, SE4)

Validated over SSH/MQTT on a HiSolar PowerCore 2 (`PC1-BAK15-HS10`, 3 BAK
packs, b-sensor on `USB1`, 16 A main fuse). Note: at the time of this test
only two inverter ports (`USB2`/`USB3`) were attached because the third
channel (`USB0`, index 0 in `inverter_ports`) kept failing the old one-shot
liveness probe (fixed in v0.33.7; live reads confirmed a third working
inverter on `USB0`). Figures below are therefore from the 2 attached
inverters on `USB2`/`USB3`:

- **Grid frequency (`0x0FB2`):** live mHz tracking at `49.98–50.01 Hz`.
- **Bus latency (`gridrewards_benchmark`, forced on-wire):** min **100.0 ms**,
  median **110.3 ms**, p95 **112.3 ms** across 8 verified 3-phase writes on
  2 inverters — suitable for a 1 s FCR-D loop.
- **Live FCR-D Up prequalification (`-450 W` step, 1200 W cap):** **PASS**
  (100 % settled availability, 6.0 s DC rise time, 6.8 % DC steady-state
  error). On an undisturbed meter plateau the battery delivered **~456 W AC**
  for the `-450 W` command (**~1.4 % error**, **~1–2 s AC rise**); DC draw was
  ~540 W above the `-120 W` standby baseline (inverter conversion loss).
- **15-minute mFRR Up block (1000 W):** ramped up/down over 60 s, held
  −1000 W (exporting ~450 W at the meter), handed back to the planner at
  0 W, settled once into `gridrewards_settlement.jsonl` (280.9 Wh
  throughput), and delivered the settlement batch over the webhook.
- **Aggregator webhook:** Bearer-authenticated POST batches (`live` +
  `settlements`) and `gridrewards_uplink_test` verified against a local HTTP
  receiver (`2xx`).

### 7.4 What remains external or optional

- **Paid FCR activation:** `allow_fast_fcr` defaults to `false`; enable it
  only after running `gridrewards_benchmark` and a live prequalification
  rehearsal on your own installation. Formal TSO prequalification still
  requires an aggregator/BRP witness and an AC power-quality measurement.
- **Vendor MQTT `down/cmd` gates (`mqtt_watch`, `commands.control`):** enabling
  the Emaldo switch turns on `vendor_cloud.mqtt_watch` (`iot/<id>/down/cmd`), but
  executing vendor FCR/mFRR/complex/EAM schedule verbs still requires
  `vendor_cloud.commands.control = true` (default `false`). Without it, `lce`
  answers with `code: 65535` and executes nothing. Fast FCR droop actuation also
  requires `gridrewards.allow_fast_fcr = true`; non-zero `testCase` / `test_case`
  waveforms are rejected outright (§3.1).
- **MCU `0x0016` offload (Option B):** not required for Option A on tested
  hardware; units whose RS485 latency cannot meet sub-second FCR-D slew could
  add a Bmtp `0x0016` backend later (wire structs are in §3.2; sidecar Bmtp
  may be silent on some live units).
- **Aggregator contract:** software alone does not create a payout — the
  operator still needs a prequalified asset and an aggregator/balance-
  responsible agreement to receive the webhook and settle revenue.
  Contracting with **Emaldo** is not required, and neither Emaldo's vendor
  program nor CheckWatt's service talks to `lce`'s `gridrewards` interface
  (`gridrewards.uplink` webhook + our tasks):

  - **Emaldo Grid Rewards / Flexible Grid Rewards (vendor program):** runs
    in Emaldo's own firmware/cloud ("AI mode"), which `lce` replaces — its
    schedules reach the module over MQTT `iot/<id>/down/cmd` (and E2E `cloudr`),
    not `lce`'s local `gridrewards` HTTP API. With `mqtt_watch` on, `lce` can
    now observe and (behind `commands.control`) execute the four stock MQTT
    schedule verbs including `set_mfrr_eam_schedule` and ACK them (§3.1).
    **Still not covered by `lce` for vendor-program payout parity:** Emaldo's
    high-frequency FCR log upload to Emaldo's cloud for settlement verification
    (`lce` only writes its local settlement log and optional operator webhook),
    and any live dispatch on an active Bixia contract — live Bixia/Emaldo
    schedule dispatch has never yet been observed or verified end to end.
    Emaldo tried to acquire
    CheckWatt, was blocked by Swedish regulators, and signed a cooperation
    deal instead (2026-01-08); under that deal CheckWatt's platform settled
    Emaldo's program in the background without extra home hardware. Emaldo
    has since **ended the CheckWatt cooperation**: from **2027-01-01**
    Flexible Grid Rewards moves to **Bixia** (and other Emaldo-approved
    electricity retailers/BRPs). Per Bixia's official FAQ
    (`bixia.se/samarbete/emaldo`, updated Nov 2026) payouts are **temporarily
    paused during the transition**, batteries can be disconnected from
    energy markets meanwhile, and continuing may require an electricity
    contract with Bixia (or another approved retailer on the BRP network)
    plus re-registering via Emaldo.
  - **Direct CheckWatt contract (external CM10 gateway):** CheckWatt's
    software runs on their own DIN-rail **CM10** box (4G modem, LAN, RS485;
    Modbus RTU / TCP/IP / MQTT per `KP_installation_manual_CM10_en.pdf`,
    2026-07-03), mounted in the electrical cabinet — nothing replaces `lce`
    on the Emaldo unit, but CM10 takes over inverter control. `lce` cannot
    write competing power setpoints while CM10 is active (and two Modbus
    masters cannot share one RS485 bus); `lce` would have to stop or run
    read-only. CheckWatt's CM10 compatibility PDF (2026-10-27) still lists
    Emaldo Power Core 2.0, but that predates the Nov 2026 Emaldo–CheckWatt
    split announcements and CheckWatt's installation page publishes **no
    Emaldo CM10 wiring manual** — confirm current support and wiring with
    CheckWatt before relying on this route.

  For a residential owner without an operator that integrates with `lce`
  directly, the UI tab stays hidden.
