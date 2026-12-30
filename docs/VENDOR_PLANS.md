# Vendor plans: the phone-visible plan vs. the plan on the battery

> **Naming and trademark notice.** `Emaldo` is a registered trademark of its
> respective owner. This project and document are independent, are not affiliated
> with, endorsed by, or sponsored by the trademark holder. To respect the brand,
> the text below refers to **the vendor**, **the vendor cloud**, and **the phone
> app** rather than repeating brand names; technical identifiers such as URL host
> names, API paths, and config keys are quoted verbatim only where needed for
> interoperability. Nordpool is a trademark of Nord Pool; public Nordpool day-ahead
> market prices are used as the electricity price source.

This document describes what is currently known, measured, and mathematically
verified about the charge/discharge plans in the vendor system.

---

**The two plans at a glance — and why the phone plan never reaches the battery.**

A crucial finding from combining app decompilation, local firmware disassembly,
server API responses, and measured battery behavior is that **two different
charge/discharge plans exist**:

| | **Phone-visible plan** | **Plan used on the battery (local execution plan)** |
|---|---|---|
| Where it is computed | On **the vendor cloud's backend servers** | **Locally on the battery gateway itself**, by the stock Go firmware's **`internal/lin` ("L-In") mode arbiter**, which runs either **`linscheduled`** (schedule SoC-target hysteresis) or, by default fallback, **`linpricetrack`** (local price-track rule scoring) |
| What triggers computation | Server-side daily job around day-ahead price publication; result **cached server-side** and served to phone clients on request | Local control loop: **`"PullIOState"`** timer tick (**every ~2 s on IoT v2**, 5 s on IoT v1) → MCU state pull → bus **`"IO"`** → `lin.calcLimp` picks the highest-priority valid local mode. Separately, cloud price pushes update `prices_data_v6` (`PricesUpdated`) and price templates update `st_price_track` (`SegmentsUpdated`), refreshing inputs (and `buyadditioncond` blocks) used on those ticks |
| What it outputs | Per-slot SoC target codes `hope_charge_discharges` (on the default `15`-minute table: `100`, `0`, `-15`) plus parallel metadata arrays (`plans`, `relative_price_norms`, `user_prices`, …) | A **`limp.Limp`** mode/policy command (`Mode` 1–5: e.g. `Mode=2` charge, `Mode=3` discharge, `Mode=4` hold; `Policy`, `Flag`, `Duration`) pushed via BMTP **`LInControl`** to the MCU and via **Modbus `WriteLInModePolicy`** to the battery BMS |
| Inputs | Server-side regional spot price series, account/home/device identifiers, and internal planner parameters (`smart`, `s1`/`s2` settings family — phone default uses `smart = 0`) | Local spot price series (`Relative`/`Absolute`, `prices_data_v6`) and `PricesTemplate` (`C1/C2/S1/S2`, reserve thresholds, `st_price_track`) **plus battery-local data**: raw SoC, capacity (`FullEnergy`), `MaxBatteryCharging`, tech guidelines (`MaxSoc`, `NeedFullCharge`), reserve mode/segments & peak-shaving thresholds, PV/MPPT & power forecast (`ForecastDisChargePower`, discount coefficient), IO/load state, EV state, sell-back/selling-protection flags, surplus/SOC conditions, FCR/balancing state, location timezone, time unit, and cluster/master role (full table in §2.5) |
| Role of `buyadditioncond` (`buy_addi_cond_timeblocks_v2`) | Not used by the phone UI's rendering | Computes a **3-value `Allowance` permission gate** (`allow_charge` / `disallow` / `allow_discharge`) from price blocks and energy budgets. In ordinary non-scheduled operation (`linpricetrack`), it feeds `Rule2`/`Rule3` scoring; **`linscheduled` ignores it**, and it never directly emits machine power |
| Who uses it | **Displayed in the phone app** (bars and detail labels) | **Drives stock battery charge/discharge behavior** on the machine |
| Energy cycled (observed / simulated) | About **25 kWh/day charged and ~25 kWh/day discharged** on the reference ~15 kWh battery (~1.7 cycles/day equivalent) | Measured stock behavior cycled roughly **~12 kWh/day in and ~11 kWh/day out** in the observed window — about half the phone table's throughput |

**The phone plan never reaches the battery as an execution plan.**

- The phone app **only displays** this table. In the decompiled app (`r60.java`,
  `BmtDevice.java`, `impacts/a.java`, `impacts/b.java`, `impacts/c.java`), the app
  sends an HTTPS request for the table, receives `hope_charge_discharges` and
  companion arrays from the server, and renders them. It does **not** compute the
  table itself and does **not** forward `hope_charge_discharges` to the battery.
- The battery **is** sent electricity price data (`prices_data_v6`) and price
  templates (`st_price_track`), **not** the phone's default `hope_charge_discharges`
  table. On the gateway, stock firmware runs its own local `lin` planner loop every
  ~2 seconds (IoT v2) using local schedules, price-track rules and local inputs;
  `PricesUpdated` / `SegmentsUpdated` refresh `buyadditioncond` price blocks used
  as one input to price tracking. This is why the phone table and stock battery
  execution diverge in both timing and daily energy volume. (Distinct vendor
  `ReserveAiScheduled` schedule pushes and `0x1A` override tables, when sent, are
  separate formats covered in item 2 below and Section 2.)
- **Important nuance — do not confuse three separate vendor channels:**
  1. The **phone default plan table** (`get-charging-discharging-plans-v2-minute`
     with `is_master` omitted or `false`): phone display only, never sent to the
     battery for execution.
  2. **Vendor override / AI schedule pushes that *are* sent to the battery** when
     cloud connection and schedule control are active — e.g. E2E `0x1A` 96/192-slot
     `set_override` tables (`0x80` = follow smart) and `set_reserve_setting`
     (`ReserveAiScheduledSetting`, `sd` array) schedules. Those are separate
     mechanisms with their own payload format and time anchoring (not the phone
     `v2-minute` table). Our driver **passively records** some of these for
     inspection when connected, without executing them unless explicitly enabled.
  3. **Local stock planning on the battery** (`buyadditioncond` + local scheduler):
     what stock firmware actually computes on the machine from pushed prices and
     battery-local state. This is Section 2 (pending full investigation).

The local `"Phone"` planner in this software (Section 1.6) exists specifically to
reproduce the **phone-visible** plan locally from public spot prices — with no
vendor login and no cloud plan input — and make it available as an explicit,
honestly labeled choice on the Plan tab. It is **not** a model of stock firmware's
local execution plan.

---

## 1. The phone plan (plan visible on the phone)

### 1.1 Endpoint, transport, and request inputs

The phone's default 15-minute plan table comes from the vendor stats endpoint:

- **URL:** `POST https://dp.emaldo.com/bmt/stats/get-charging-discharging-plans-v2-minute/`
  (with the app's build-specific path suffix).
- **Transport / auth:** vendor app 3.0.1 UAC envelope — form-encoded
  `gm=6&json=<JWE>` (RSA-OAEP-256 key transport + AES-128-CBC-HMAC-SHA256 payload
  JWE, random 32-byte `resp_key` carried inside the JWE for decrypting `Result`)
  with `Authorization: Bearer <user OAuth access token>`. Obtaining that Bearer
  token requires a **user account login** (UAC OAuth2 + email/password + Turnstile
  flow) — which is why `lce` previously implemented user login. (As of the `Phone`
  planner change, `lce` no longer performs this login or fetches this endpoint.)
- **Request JSON body (from decompiled APK `r60.java`, lines 302–315):**
  ```json
  {
    "home_id": "<home id>",
    "id": "<device id>",
    "model": "<model / sub-category string, e.g. PC1-BAK15-HS10>",
    "is_master": false
  }
  ```
  - Verified live: **`is_master` omitted and `is_master: false` return the exact
    same plan** (byte-for-byte identical `hope_charge_discharges`, `plans`,
    `relative_price_norms`, etc.).
  - Verified live: **`offset` (and `day_offset`, `days`) is ignored** by this
    endpoint — requests with `offset` from `-14` to `+2` all returned the same
    current cached 48-hour plan (`start_time` unchanged).
  - **No price series is sent by the phone.** The server already knows the home's
    price region (`delivery_area`, e.g. `SE4`) and retrieves that region's
    day-ahead spot prices itself.

Related endpoints (kept distinct so they are not confused with the default plan):
- `get-charging-discharging-plans-v2-minute/` with **`is_master: true`**: the
  **cluster / parallel-group master variant** (see 1.5), *not* a cross-region
  master plan.
- `get-charging-discharging-plans-v3/` (APK `getChargingDischargingPlansV2`,
  `r60.java` 287–299): **hourly phone default plan** (`48` hourly slots,
  `smart = 0`, codes `{100, 0, -15}`, `plans` in `{0, 2}`). It also ignores
  `offset`. Verified to obey the **same** `rpn` and slope rules as `v2-minute`.
- `get-charging-discharging-plans/` (older hourly endpoint, `offset` parameter
  **is** honored here; on our pulls `smart = 76`, `c1 = c2 = -30`, `c3 = 0`,
  `s1 = s2 = -25`, codes `{100, 15, -15}` nested 24 per day): a **different
  parameterization** from the `smart = 0` phone default table. Its `hcd` was
  deterministic from its `electricity_price_percents` (`epp`) via
  `epp < c1 (-30) → 100`, `-30 ≤ epp ≤ c3 (0) → 15`, `epp > 0 → -15` (384/384
  slots matched on sampled rows), **without** the `-15` discharge / `0` idle
  mapping described below. The `"Phone"` planner in `lce` emulates the
  **`is_master: false` 15-minute default table**, not this `base` table.

### 1.2 Timing, caching, resolution, and region scope

- **Resolution and horizon:** `192` quarter-hour (`15`-minute) slots spanning
  **local midnight today → local midnight two days later** (`start_time` = local
  midnight today as UNIX seconds; `gap` = `15` minutes; `timezone` e.g.
  `"Europe/Stockholm"`). Day 1 (`i = 0..95`) is today; day 2 (`i = 96..191`) is
  tomorrow.
- **Server caching:** the server **caches one plan per day** rather than computing
  it fresh on each request. Two pulls 57 minutes apart returned identical
  `user_prices`, `relative_price_norms`, `plans`, `conditions`, `forecast_solars`,
  and `hope_charge_discharges` — only envelope `gmtime` changed to the current
  request time. The plan is generated once around day-ahead price publication
  (observed generation slots between **13:00 and 14:45 local time**).
- **Region scope (verified for SE4):** the phone default plan (`is_master: false`,
  `smart = 0`) is **region-wide, not home-specific** in `user_prices` and outputs:
  two different homes in SE4 with different battery models (Power Core vs Power
  Store) and different SoC and reserve settings received **identical**
  `v2-minute` default tables quarter-for-quarter on both Dec 29 and Dec 30.
  Cross-home identity has so far only been verified in SE4.

### 1.3 What throughput it calculates

`hope_charge_discharges` codes on `is_master: false` are **SoC target codes**:

| Code on reference default table | Meaning (target semantics) | Slots on reference 48h table | Equivalent hours |
|---|---|---|---|
| `100` | Charge toward target SoC `100 %` (clamped by battery `max_soc` cap) | 50 of 192 | 12.5 h |
| `0` | Idle — no charge nor discharge | 39 of 192 | 9.75 h |
| `-15` | Discharge toward target SoC `15 %` (`abs(code)`), subject to reserve floor | 103 of 192 | 25.75 h |

In the phone app UI (`impacts/a.java` method `h()` and `b.java` method `h3()`),
when no custom weekday schedule override is active, each slot's displayed label
is derived **purely from the sign of `hope_charge_discharges`**:
- `> 0` → charge label ("Charge with grid")
- `< 0` → discharge label ("Battery Discharge")
- `= 0` → idle label ("No charge nor discharge")

**Daily energy throughput (kWh/day):**
- How many kWh that produces depends on battery capacity, SoC cap, reserve floor,
  and efficiencies, because targets are expressed in percent SoC.
- Simulating the reference table's SoC-target mapping on a **15 kWh** pack with
  10 kW charge/discharge limits, round-trip efficiency `0.95`, and a 10% floor
  gave:
  - over 48 hours at 50% start SoC: **49.0 kWh charged and 51.7 kWh discharged**
    (starting SoCs 30% / 50% / 80% charged 52.1 / 49.0 / 44.4 kWh and discharged
    51.7 kWh in all three cases);
  - i.e. **≈ 24.5 kWh/day charged and ≈ 25.9 kWh/day discharged** at 50% start SoC —
    approximately **25 kWh/day of throughput per side**, or roughly **1.7 full
    cycles per day** on a 15 kWh battery.
- This heavy cycling (~25 kWh/day) is a characteristic of the phone-visible table,
  and is roughly **double** what stock local battery execution cycled (~12 kWh/day).
- Note on firmware code decoding: stock firmware passes raw SoC codes through its
  `athena.UnDecorateSOC` decorator before executing them (observed in firmware:
  `-15` can execute as `-17` or `-13`, `100` as `97` or `100`). `lce`'s slot mapping
  for the `"Phone"` planner interprets `100` as charge-toward-100% and `-15` as
  discharge-toward-15% (clamped by the driver's floor) directly.

### 1.4 Exact internal formulas inside the returned payload

All formulas in this subsection were verified against returned payload arrays to
**floating-point machine precision** (`~1e-16`–`1e-15`) on every sample tested.

Let `p[i]` be `user_prices[i]` (`i = 0..191`; `market_prices` is identical to
`user_prices` on tested default responses).

1. **`user_prices` (price array):**
   - Regional Nordpool day-ahead spot prices converted to **SEK/kWh** (rounded to
     4 decimals). On Dec 29, `user_prices` matched official Nordpool SEK spot
     `round_half_up(..., 4)` **192/192 exact**, and matched EUR spot × FX at
     `FX ≈ 11.2365 SEK/EUR`.
   - Linear currency conversion (any constant multiplier) cancels out of all
     ratios `p[i] / M` used below — which is why the price-only replica can work
     directly on EUR/kWh spot without knowing the FX rate.
2. **`norm_user_prices` (`nup`):**
   ```
   nup[i] = (p[i] - min(p)) / (max(p) - min(p))
   ```
   Simple global min–max normalization across the 192-slot array (max error
   `< 2e-16` across all tested windows).
3. **`abs_zero_ec_prices`:**
   ```
   abs_zero_ec_prices = tanh(-1) = -0.7615941559557649
   ```
   This is `rpn` evaluated at a zero spot price (`p / M - 1 = -1`), confirming
   the `tanh` relative-deviation construction.
4. **`relative_price_norms` (`rpn`):**
   ```
   rpn[i] = tanh(p[i] / M_seg - 1)
   ```
   That is the hyperbolic tangent of **relative price deviation from a reference
   mean** (`p/M − 1`), **not** a polynomial or linear min–max scaling (`tanh` fits
   to `~1e-16`; `erf`/`atan` fit ~100× worse).
   - `rpn` uses **two piecewise-constant reference means `M1` and `M2`**, split at
     one boundary slot index `k`:
     - `i < k` (before the generation boundary slot): `M_seg = M1`
     - `i >= k` (from generation boundary slot to end of array): `M_seg = M2`
   - **`M2` is exact and closed-form:**
     ```
     M2 = mean(p[k:])    (arithmetic mean of user_prices from k to the end of the array)
     ```
     Verified to `~1e-16` on every payload (`0.841935507246` on Dec 29 `v2-minute`
     where `k = 54`; `0.012506015038` on Dec 26 where `k = 59`; `0.835951428571` on
     `v3` hourly where `k = 13`).
   - **Split slot `k`:** the first 15-minute slot at/after the cached plan's
     generation timestamp (observed: `k = 54` = 13:30 local on Dec 29 `v2-minute`;
     `k = 59` = 14:45 local on Dec 26; `k = 13` hourly = 13:00 local hour bucket on
     `v3`). It is **not** the request's `gmtime` (it precedes `gmtime` by hours).
   - **`M1`:** also a positive reference mean price (an exact rational mean
     `S/N` on the price lattice — e.g. `46.4007 / 139` = `0.33381798561151088…`
     SEK/kWh on Dec 29, `53.3536 / 133` = `0.40115488721804503…` on Dec 26). It is
     **not** the mean of `p[0:k]` and **not** a slice or subset of the returned
     192 `user_prices` values (proved on Dec 26: even the 133 highest `user_prices`
     values sum to only `11.83 SEK`, whereas `M1 × 133 = 53.3536 SEK`). It comes
     from a reference price window covering hours **before `start_time`**
     (yesterday's prices), ending at local midnight tonight — see the 24h-shifted
     window proxy in 1.6, which reproduced `M1` to `0.0077%` on a held-out day.
5. **`plans` and `hope_charge_discharges` decision rule (exact for `smart = 0`):**
   Verified **240/240 exact across both `v2-minute` default (192/192) and `v3`
   hourly (48/48)** given `rpn`:
   ```
   plans[i] = 2  if (rpn[i] <= -0.30 and p[i+1] < p[i])
              0  otherwise

   hcd[i] = -15  if rpn[i] > -0.25                    (discharge)
            0    if plans[i] == 2                     (idle mask)
            100  if rpn[i] <= -0.30                   (charge)
            0    otherwise (-0.30 < rpn[i] <= -0.25)  (idle band)
   ```
   - `<` in `p[i+1] < p[i]` is **strict**: on flat slots where `p[i+1] == p[i]`,
     `plans` is `0` and cheap slots charge (`100`).
   - Because `plans[i] == 2` only ever fires inside `rpn[i] <= -0.30`, the `hcd`
     formula simplifies to a single **three-band `rpn` rule with a forward price
     slope test inside the cheapest band**:
     ```
     if      rpn[i] > -0.25:  hcd[i] = -15   (discharge)
     elif    rpn[i] > -0.30:  hcd[i] = 0     (idle band)
     else:                    hcd[i] = 0 if p[i+1] < p[i] else 100
     ```
     (That is: discharge above `rpn -0.25`, idle in the `-0.30…-0.25` band, and in
     the cheap band `rpn <= -0.30` **charge only on slots that are not falling
     into the next slot** — troughs and rising slots — and idle on falling cheap
     slots.)
   - **Threshold origin:** `-0.30` and `-0.25` match the vendor's `c1` / `s1`
     percent convention. The phone app (`b.java` lines 1858–1869) compares `rpn`
     against `c1/100`, `c2/100`, `c3/100` and `s1/100`, `s2/100`; on the `base`
     endpoint `c1 = -30` and `s1 = -25` were literally present in metadata. On the
     `smart = 0` `v2-minute` response the metadata fields `c1..s2` were returned
     as `0`, but the server-side `hcd` computation provably used `-0.30` and `-0.25`
     (verified 240/240; e.g. `-0.31` breaks exactness on `rpn = -0.3098` slot 92).
   - Inputs present in payload that are **not needed** for `hcd` or `plans` under
     `smart = 0`: `conditions`, `forecast_solars`, `sunrises`, `sunsets`. Removing
     them still gives 240/240 exact.

### 1.5 The `is_master: true` variant (cluster master — not a regional master plan)

Because `lce` previously requested `is_master: true` by mistake, this variant was
fully characterized as well:

- **What `is_master` means in the app:** in `BmtCmd.java` the `is_master: true`
  client command is literally **`get_clustering_charging_discharging_plans_v2_minute`**
  ("clustering"). The app requests it through `y70.isMasterBmtDevice(deviceId)`
  (`y70.java:501`):
  ```java
  return str.equals(q70.getInstance().getMasterDevice().getId())
      && eh3.getInstance().isParallelOpened();
  ```
  i.e. it is intended for the **master battery of a parallel-connected multi-battery
  group in one home** ("clustering"), alongside many `*_CLUSTERING_*` settings
  commands (fuse specs, peak shaving, PV distribution, FCR reward, VPP).
- **Not a cross-region master plan:** on our home its `user_prices`, `market_prices`,
  `norm_user_prices`, `relative_price_norms`, `conditions`, `forecast_solars`,
  `sunrises`, `sunsets`, `start_time`, `c1..s2`, `smart`, `emergency` are **all
  byte-identical** to `is_master: false`. Only `plans` and `hope_charge_discharges`
  differ. Whether `is_master: true` is identical across two different homes in the
  same area was **not** tested.
- **Same-day caching:** like default, master was identical slot-for-slot across
  two pulls ~1.2 h apart on the same day; it is regenerated with new daily prices.
- **Exact master rules on shared `rpn` (verified 192/192 each):**
  ```
  plans_master[i] = 1  if rpn[i] < -0.1   else 0
  hcd_master[i]   = -18 if rpn[i] > 0.1   else 0     (single rpn threshold; no plans mask)
  ```
- **Relation to default on the reference day (192 slots):**
  - Master never charges: its only codes were `0` (113 slots) and `-18` (79 slots).
  - All 79 master discharge (`-18`) slots are a **subset** of default's 103
    discharge (`-15`) slots; the other 24 default discharge slots are `0` on master.
  - Even from pure Nordpool spot, `rpn_hat > 0.1 → -18 else 0` matched master
    **192/192 (100%)** on the reference day.

### 1.6 Local price-only replica formula (`Phone` planner in `lce`)

The `"Phone"` planner (`planner id = "phone"`, label `"Phone"`) reproduces
`is_master: false` using **only `lce`'s own electricity price data** (local cached
Nordpool spot prices, with host future price estimates for not-yet-published
quarters) and local clock time — **no vendor account login, no token, no vendor
API calls, and no vendor plan files**.

Inputs needed for one evaluation:
- Public Nordpool 15-minute day-ahead spot prices (in EUR/kWh or SEK/kWh — scale
  cancels) covering:
  - **`[yesterday 13:30 local, tonight 24:00 local)`** — the `M1` reference window
    (all of it is already-published past/today prices; cached per-day spot files
    `prices-<area>-<date>.json` retain yesterday by default via `price_cache_days`).
  - **`[today 00:00 local, tomorrow 24:00 local)`** — the 192 output slots
    (`[start_time, start_time + 48h)` where `start_time` is local midnight today).

Formula:
1. Reference means:
   - `M2 = mean(spot)` over slots `[today 13:30 local, tomorrow 24:00 local)`
     (slots `k..n` — exact server window and exact formula).
   - `M1_hat = mean(spot)` over slots **`[yesterday 13:30 local, today 24:00 local)`**
     (`[t_1330 − 24h, m_tomorrow)` — the exact 24-hour back-shift of window 2 ending
     at local midnight tonight).
     If yesterday's spot cache is unavailable (e.g. `price_cache_days = 0`), fall
     back to `mean(spot)` over today's 24h `[today 00:00, tomorrow 00:00 local)`.
2. For each 15-minute output slot `i` (`s_i` = slot start unix, `p_i` = spot):
   ```
   ref[i] = M1_hat   if s_i < t_1330 else M2      (t_1330 = today 13:30 local)
   rpn_hat[i] = tanh(p_i / ref[i] - 1)
   p_next = spot at (s_i + 15 min)   (if i is the last slot of tomorrow and next
            slot is unknown/unpublished, use p_i so falling = false)

   plans_hat[i] = 2  if (rpn_hat[i] <= -0.30 and p_next < p_i) else 0

   hcd_hat[i] = -15  if rpn_hat[i] > -0.25
                0    if plans_hat[i] == 2
                100  if rpn_hat[i] <= -0.30
                0    otherwise
   ```
3. Mapping to driver slots (`lce` `PlanSlot`):
   - Codes map with target-SoC semantics: `100` → charge toward `min(100, max_soc)`
     percent, `-15` → discharge toward `max(15, floor)` percent, `0` → idle,
     using round-trip efficiency and charge/discharge power limits.
   - **Throughput slider (`throughput_kwh`, `3` to `25` kWh/day, default `25`):**
     - `scale = clamp(T / 25, 0, 1)`.
     - At `T = 25` (default, original phone app behavior), `scale = 1`: slot powers
       are computed exactly by the unscaled target-SoC mapping above, cycling
       about **25 kWh/day per side** on the reference 15 kWh pack.
     - For `T < 25`, every charge/discharge `power_w` is multiplied by `scale` and
       the simulated SoC (`stored`) is advanced by the **scaled** power, so daily
       energy throughput scales approximately linearly down toward `T` kWh/day
       while slot timing and direction are preserved.
   - Optional **`Sleep inverters in quiet slots`** checkbox (`sleep`, **off by
     default**): identical semantics to the retired cloud planner — when ticked
     **and** the driver's global Sleep switch (`policy.sleep.enabled`) is on, it
     overlays planned `Sleep` on quiet idle runs of at least `sleep.min_slots`
     (`pv_w < 50 W`). Without this opt-in `Phone` emits plain `Idle` on `0` slots.
   - Driver safety layers still apply on top: reserve/absolute-minimum SoC, fuse
     guard, derating, hard battery limits, EV no-discharge slots, forced overrides,
     and active grid-balancing directives.

#### Sleep behavior summary (applies to `Phone` and other planners)

- **Planned `Sleep` slots** switch inverters off only when global `policy.sleep.enabled`
  is on (master switch in sleep settings, default on, `min_slots` default 4) and the
  current plan slot has `Intent::Sleep`. Quick, Optimal, Simple, Patient and Pendulum
  generate `Sleep` from the global switch; `Phone` only generates `Sleep` when its
  opt-in checkbox above is also ticked.
- **Global dynamic doze (`DaylightGate`)** is separate and applies to all planners'
  `Idle` slots (including `Phone`'s `0` slots) when global sleep is enabled and the
  mode is `optimize`: if battery output after limits is 0 W, not
  charging/boosting/reserving/overridden, and PV stays below `doze_pv_w` (default
  150 W; night treated as PV 0) for `doze_delay_secs` (default 300 s), inverters can
  switch off and pre-wake before the next active non-zero slot. Hard safety guards,
  dead-man wake, cooldown, and EV/external holds always beat sleep.

### 1.7 Measured accuracy of the price-only replica

On the reference Dec 29–30 tables (inputs: pure public Nordpool spot prices only):

| Target | Exact `hcd` slots | Exact `plans` slots | Notes |
|---|---|---|---|
| `v2-minute` default (`is_master: false`) | **192 / 192 (100.00%)** | **192 / 192 (100.00%)** | Works with Nordpool EUR or official Nordpool SEK spot |
| `v3` hourly default (cross-resolution check) | **48 / 48 (100.00%)** | **48 / 48 (100.00%)** | Same thresholds unchanged |
| Master (`is_master: true`) via `rpn_hat > 0.1` | **192 / 192 (100.00%)** | — | Discharge-only master variant |

For comparison, before discovering the forward-slope mask rule:
- Zero-fit 3-band `rpn` rule without the `plans`/slope mask got **164/192 (85.42%)**
  exact codes (Cohen's κ `0.755`), with 28 extra `100` charges where phone had `0`
  idle (0 discharge errors, 0 missed charges). Folding in `p[i+1] < p[i]` removed
  27 of those 28 purely structurally, and the clock-based `M1` window removed the
  last one (`i = 29`, whose `rpn` belongs in the `-0.25` idle band).

**Out-of-sample evidence for `M1` (held-out day Dec 26):**
- Dec 26 was **never** used to choose the `M1` window formula. Using
  `M1_hat = mean(spot)` over `[yesterday 13:30 local, tonight 24:00 local)` on Dec 26:
  - Estimated `M1` differed from Emaldo's true server `M1` by only **`0.0077 %`**
    (`0.035730376` vs `0.035727633` EUR/kWh).
  - Segment-1 `rpn_hat` vs true `rpn` had **RMSE `0.000054`** and max abs error
    `0.000178`.
  - On Dec 29, `M1_hat` sits on a **wide plateau**: `M1` window lengths from **134
    to 139 quarter slots** (and end indices `95`, `96`, `97` nearby) all produce
    **192/192** exact `hcd` — so the result is not a razor-thin tuned constant.

### 1.8 Caveats and limitations (read before relying on the numbers)

1. **`M1` is estimated, not proven closed-form for all days.** `M2` is proven exact
   (`mean(p[k:])`). For `M1` we use the 24-hour-shifted reference window ending at
   local midnight tonight. It is validated on Dec 29–30 for `hcd` (100%) and on
   held-out Dec 26 at the `rpn` level (0.0077% `M1` error) — but **Dec 26's `hcd`
   could not be used as an independent `smart = 0` `hcd` test** because the Dec 26
   pull had `smart = 76` settings and followed different `hcd` rules.
2. **Full `hcd` verification so far covers one cached daily plan window.** All 192
   exact slots come from one daily cached generation (covering calendar Dec 29 and
   Dec 30) plus cross-checks on `v3` (same 48 h at hourly resolution) and master.
   `offset` is ignored by the endpoint, so past `smart = 0` daily plans cannot be
   back-fetched. **Multi-week daily logging is needed** to confirm 100% (or measure
   the true long-run percentage) across seasons and price shapes. The formula and
   thresholds are structural, not ML-fitted weights, which makes it far more robust
   than regression models we tested (all regression/tree models overfit and got
   worse out-of-fold results — κ 0.13–0.66 vs 0.755 for the zero-fit band rule).
3. **Split slot `k` depends on server generation time.** `k` is the slot boundary
   at/after the cached plan's generation timestamp: `54` (13:30 local) on Dec 29,
   `59` (14:45 local) on Dec 26. Our default assumes `t_1330` = 13:30 local
   (`k = 54` on normal days). On days when the vendor server generates its cached
   plan late (e.g. 14:45 local), using `t_1330` shifts which reference mean applies
   to the slots between 13:30 and true `k`. Segment 2 itself always uses exact `M2`
   once `i >= true k`.
4. **Last quarter of tomorrow (`i = 191`) boundary.** The `plans` slope test uses
   `p[i+1]`, so slot `191` (tomorrow 23:45–24:00) would ideally read spot at
   tomorrow 24:00 — i.e. **day-after-tomorrow's** first quarter, which is only
   published around **tomorrow ~13:00–13:30 local**. If unavailable, the planner
   uses `p_next = p` (non-falling). This affects at most that single slot, and only
   if it is in the cheap band and would otherwise fall.
5. **Before tomorrow's day-ahead prices are published.** Tomorrow's quarters are
   not yet public Nordpool prices before ~13:00 local. In that period the server
   itself also lacks published tomorrow spot prices (and fills/extrapolates), while
   `lce`'s local spot cache only has published slots. Our planner falls back to the
   host's own future price series (`input.prices`, including host price forecast /
   profile estimates) for missing future quarters and marks those `PlanSlot`s
   `estimated: true`. Exactness claims apply when tomorrow's Nordpool day-ahead
   prices are published (the normal post-publication window).
6. **Only verified for `smart = 0` phone default.** Other settings/parameterizations
   behave differently:
   - `base` hourly (`smart = 76` in our pulls) uses codes `{100, 15, -15}` with the
     `15` mid band and `epp` thresholds `-30` / `0`.
   - Battery `get_schedule` / Dec 26 `vendor_cloud_plan_input.json` (`smart = 76`,
     `s1 = s2 = 5`, `emergency = 15`) had different effective `rpn` thresholds.
   - Extreme days with tiny reference means (e.g. Dec 26 `M2 ≈ 0.0125` SEK/kWh near
     zero prices) make `tanh` saturate near `±1` — the `rpn` formula still holds
     exactly, but `M1`/`M2` estimation errors are more sensitive near steep parts
     of the `tanh` curve.
7. **Region scope:** cross-home identity of `is_master: false` default was verified
   only in **SE4** (two homes, two days). Other price areas (`SE1`–`SE3`, `FI`,
   `DK1`–`DK2`) should produce region-consistent tables by the same formula, but
   cross-home identity outside SE4 has not been empirically verified.
8. **Phone table is not stock execution.** Even a 100%-accurate phone-table replica
   is not a model of what stock firmware does on the machine, and it cycles energy
   **roughly twice as much** (~25 kWh/day vs ~12 kWh/day on the reference pack).
   Users who want lower cycling can use the throughput slider down toward
   3 kWh/day, or use `Optimal` / `Pendulum`.
9. **Throughput slider scaling is power-proportional.** Below 25 kWh/day, scaling
   power by `T/25` while tracking simulated SoC scales throughput monotonically
   downward and lands near `T` kWh/day on the reference pack, but on a different
   battery capacity (or tighter `max_soc` cap / higher reserve floor), actual
   kWh/day for a given slider position will differ because original throughput
   itself depends on pack size and SoC window. At `T = 25` there is no scaling
   (`scale = 1`) — it is the pure phone target mapping.
10. **Code-to-SoC interpretation differs from firmware decoration.** Stock firmware
    runs codes through `athena.UnDecorateSOC` (so `-15` may become `-17` or `-13`
    and `100` may become `97`/`100`). `lce`'s `Phone` planner uses direct percent
    targets (`100` → charge toward `min(100, max_soc)`, `-15` → discharge toward
    `max(15, floor)`), matching the earlier simulation of phone table behavior.

---

## 2. The plan on the battery (local execution plan)

### 2.1 Evidence basis, firmware target, and confidence labels

Everything in Section 2 was extracted from **the stock firmware binary itself**
(`iot-v2.36.8` unpacked ELF, ARM32 little-endian Go executable, package prefix
`gitlab.sca.im/server/bmt-go/`, ~41,886 functions in `.gopclntab`) and cross-checked
against real stock LevelDB leftovers from our battery's `/root/db/db`. The newer
`iot-v2.37.3` OTA binary was also unpacked and compared: both are Go 1.27.4
builds and the core planner is unchanged (see §2.13).

- **Methods used:**
  - Go `pclntab` symbol names and source file paths; `.go.type` Go reflect metadata
    (exact struct field names, offsets, types, JSON tags, and interface method lists).
  - Capstone ARM disassembly with interface-table (`itab`) method-slot resolution
    (`itab` method table at `+0x0c + 4*i`; 32-bit Go stack-based ABI).
  - Exact raw `.text` BL-encoding call-graph scan and literal-pool `ldr [pc]`
    reference scan (plain linear-sweep disassemblers truncate functions at embedded
    literal pools and can miss callers — these were rebuilt with exact byte masks).
  - **Unicorn ARM CPU emulation** directly executing ELF machine code for pure
    functions (`athena.UnDecorateSOC`, `DecorateSOC`, schedule `calcOriginalSocInt8`,
    `rsImportWeekValues`, `TraditionalData.Import`, `socRegulator.Regulate`, and
    the 35-entry `psyche` handler map literal).
  - **Offline LevelDB parsing** of a read-only copy of stock `/root/db/db` (SSTable
    `.ldb` blocks plus `.log` WriteBatch replay) to read real persisted planner
    inputs and `buy_addi_cond_timeblocks_v2` records. Battery was only read
    (`tar` streamed over SSH); no services were touched.
  - Independent spot-verification of key functions' raw instructions (e.g.
    `calcAllowance` loop, `calcEnergyChargeAllowTimes` ceiling division,
    `priceTracking.Validate` always-true 3 instructions, `Rule2`/`Rule3` callees).
- **Time context of LevelDB snapshot:** the stock DB's last writes date from before
  local takeover (entries dated `2026-11-25` / frozen around Dec 8). Values quoted
  in §2.8 are exact persisted snapshot values from that stock state, not live
  telemetry from today's `lce` run. Secrets (tokens, Wi-Fi credentials) were not
  read out.
- **Explicitly labeled limits** (§2.9): we give exact pseudocode for every function
  decompiled, and explicitly mark where a full branch-by-branch table was not
  exhaustively enumerated (notably every leaf of `linpricetrack` `Rule1`–`Rule4`
  scoring, and the `Validate()` bodies of special modes 0–21).

### 2.2 End-to-end data flow: which local planner drives the machine

The stock local planner kernel is **`internal/lin` ("L-In")**, orchestrated by
`lin.linSubscriber` (`RegisterHandlers` `0xca3f58`) and `lin.calcLimp` (`0xca4298`).
Its output is a **`limp.Limp`** value — a compact mode/policy command, not a
24-hour power schedule — sent to the MCU and battery BMS, which execute L-In
mode/policy in hardware:

```
CLOUD HTTP (bhsdk.BH, fetched by gateway)              CLOUD / APP ROUTES (usersr / cloudr / ww33r)
  | GetElecPricePercentsOfFlexTimeUnit (pages of 140)     | SetReserveMode -> ToggleReserveMode -> SetMode
  |   Relative[] ("percent") & Absolute[] ("userPrices") | SetReserveSetting -> ApplyReserveScheduledTraditional
  | GetPricesTemplate (PricesTemplate C1..S2, reserves)  | SetReserveAiScheduled -> ApplyReserveAiScheduledSetting
  v                                                      v
schedules.common.Run (0xbaed04):                       ReserveMode (DB st_reserve_mode, Mode/Flag)
  startup + 1h ticker (+jitter): "FetchPrices"           ReserveScheduledAi.Import -> DB st_reserve_scheduled_ai_v2
  startup + 24h ticker:          "FetchSegments"         ReserveScheduledTraditional.Import -> DB st_reserve_scheduled
  -> prices fetcher -> prices_data_v6 (Curr + Next)      -> refreshReserve: Segments.UpdateReserveByMode()
  -> bus.Publish("PricesUpdated")                      -> bus / local settings update
  -> segments fetcher -> st_price_track -> "SegmentsUpdated"
                                      |
                                      v
       buyAdditionCondSubscriber ("PricesUpdated" and "SegmentsUpdated" ONLY) -> buyAdditionCond.Update
         AllValues() -> [PriceValues.Relative], GetC2(), GetS1() -> TimeBlocks.Update
         -> persists DB buy_addi_cond_timeblocks_v2; updates ReserveScheduledAi time unit

TIMER / CADENCE SIDE (drives the L-In planner loop):
  schedules.(*configured).Run: bus "PullIOState" every ioInterval (2 s on IoT v2, 5 s on IoT v1; once ~1.6 s after boot)
  -> iostatepuller.Pull (reads MCU IO state, SoC offset drift adjustment)
  -> State.SetSoc: State.Soc (raw BMS SoC, uint16 @State+0x50) and Filtered.Soc (DecorateSOC)
  -> bus.Publish("IO", *iostate.State) -> lin.linSubscriber "IO" handler -> lin.calcLimp (0xca4298)
  -> reserve.reserveModes.SelectReserveMode: FIRST mode in 26-entry list with Validate() == true
     [modes 0..21 safety/manual/FCR/peak-shaving/test overrides]
     [22] *linscheduled.slaveScheduled (cluster slaves)
     [23] *linscheduled.scheduled        -> Schedule SoC-target hysteresis path (§2.3.1; ignores Allowance)
     [24] *linpricetrack.slavePriceTracking (cluster slaves)
     [25] *linpricetrack.priceTracking   -> Validate() == true ALWAYS (fallback); price-track rules (§2.3.2)
  -> chosen mode's SelectModePolicy() -> limp.Limp
  -> State.Limp updated; bus.Publish("UpdateLimp", limp) AND bus.Publish("LimpChanged", limp)

EXECUTION PATH A ("UpdateLimp") — to MCU / inverters:
  limpops (LimpOps.apply checks 1<=Mode<=5, Policy<=6, Flag<=3) -> limpctrl.PushLimp
    strategies [P5AdaptorStrategy, LegacyStrategy, DefaultStrategy]:
    - non-Hermes P5 adaptor path writes Limp.Int16() code to P5 inverter
    - DefaultStrategy.HandlePushLimp builds LInControlReq{Select:7, Role:1, Mode, &Policy}
      -> mcu.LInControl -> bmtpSdk.LInControl -> BMTP command bytes {6, 0} over BMTP to MCU -> hardware
    - sub-ops: M2P2F1 -> mcu.WriteM2p2ChargePower; flagDismissal -> flag reset over MCU

EXECUTION PATH B ("LimpChanged") — to battery BMS:
  batmanager/linmodepolicy.Subscriber -> hermes.BatteryController.WriteLInModePolicy
    -> batteryhub -> battery HAL -> EmaldoBattery.WriteLInModePolicy (0x52dc28)
    -> Modbus write of L-IN mode/policy to battery BMS holding registers
```

Also verified roles of related packages (avoiding common misconceptions):
- **`internal/athena` is not an AI planner.** It contains only three functions:
  `DecorateSOC`, `UnDecorateSOC`, and `(*socRegulator).Regulate` (the last has zero
  BL callers — dead leaf). `athena` is purely **SoC scale encoding/decoding**
  (exact formulas in §2.6).
- **AI optimization itself runs in the vendor cloud.** When the vendor cloud wants
  SoC-target schedule behavior on the machine, it pushes a
  `ReserveAiScheduledSetting` payload (`SchedulesData` of length `24*SlicePerHour`
  bytes with `-128` sentinel for "no target"); firmware stores it locally and
  executes it via **`linscheduled` SoC hysteresis**. When no fresh valid AI
  schedule exists, `lin` falls back to **`linpricetrack`** local price tracking.
- **`psyche` and `lin/policy`:** `lin/policy.SelectPolicy` (`0xc06fb8`) has
  zero BL callers, but the `ensure*` helpers are **not** dead: `linscheduled.calc`'s
  `deferwrap1` (`0xc08f00`) invokes them through global funcvals in order
  `[M2PV, M3P3, P1, P7, P6, P5]` with `IsScheduledMode=1` (only `ensureM2PV`
  changes `Mode`, turning M3/M4 into `M2P2F1` charge when `M2PVConditions` is
  true). Also note the stock log trap: `linpricetrack.priceTracking.Name()` is
  literally `"ai mode"` (`Kind 15`), while `linscheduled.scheduled.Name()` is
  `"scheduled"` (`Kind 4/16`) — a stock log saying `reserve mode: ai mode` means
  the local price-tracking fallback, not a cloud AI schedule.
  `psyche` (`internal/psyche`) is a power-flow allocation engine for Hermes /
  inverter-bus / FCR / virtual-MCU contexts (`LInControl` looks up `Limp` in a
  35-entry `map[limp.Limp]HandlerLimp` and calls
  `inverterBus.SetInputFromGridControlParameters`); it is not the global planner
  loop on standard MCU machines (`lin` + `DefaultStrategy` is).

### 2.3 The `lin` 26-mode priority arbiter

`reserve.reserveModes` (`list []reserve.Reserve` at struct offset `+0x18`, len 26)
is built by `providers.ProvideReserveModes` (`0xdc4654`). `SelectReserveMode`
(`0x7bfef0`) iterates the list in order and returns the **first** element whose
`Validate()` (`itab + 0x1c`, slot 4) returns `true`. `lin.calcLimp` then calls that
mode's `SelectModePolicy()` (`itab + 0x18`, slot 3) and publishes the result.

Exact verified list order and concrete types (`ProvideReserveModes` array stores
cross-checked by concrete `_type` and constructor return `itab`s):

| Index | Concrete Go type | Group |
|---:|---|---|
| 0 | `*linoffgrid.offGrid` | Off-grid safety/mode override |
| 1 | `*linbatfirstaid.batFirstAid` | Battery first-aid override |
| 2 | `*linexception.exceptionInduced` | Exception-induced mode |
| 3 | `*linlowbattery.lowBattery` | Low-battery protection mode |
| 4 | `*linemergencycharge.emergencyCharge` | Emergency charge mode |
| 5 | `*linnobattery.noBattery` | No-battery mode |
| 6 | `*linmanual.manual` | Manual user mode |
| 7 | `*linmanual.slaveManual` | Slave manual mode |
| 8 | `*linfcr.fcr` | FCR / balancing active mode |
| 9 | `*linmanualselling.slaveManualSelling` | Slave manual selling |
| 10 | `*linmanualselling.manualSelling` | Manual selling |
| 11 | `*linpeakshaving.slavePeakShaving` | Slave peak shaving |
| 12 | `*linpeakshaving.peakShaving` | Peak shaving |
| 13 | `*linupgrading.upgrading` | Firmware upgrade mode |
| 14 | `*linagingtest.agingTest` | Aging test |
| 15 | `*lincooperativeagingtest.agingTest` | Cooperative aging test |
| 16 | `*linselftest.selfTest` | Self test |
| 17 | `*linfactoryselftest.factorySelfTest` | Factory self test |
| 18 | `*linlowpower.lowPower` | Low-power mode |
| 19 | `*linprefcrv1.prefcr` or `*linprefcrv2.prefcr` | Pre-FCR (`v1` if constructor arg == 1 else `v2`; parameter identity labeled unresolved) |
| 20 | `*lindevtest.devTest` | Dev test mode |
| 21 | `*linnocontrollableslaves.slaveNoControllableSlaves` | Cluster slave fallback (no controllable slaves) |
| 22 | `*linscheduled.slaveScheduled` | Cluster-slave scheduled path |
| 23 | `*linscheduled.scheduled` | **Standalone/master scheduled path (AI schedule or traditional schedule)** |
| 24 | `*linpricetrack.slavePriceTracking` | Cluster-slave price tracking |
| 25 | `*linpricetrack.priceTracking` | **Standalone/master price tracking — `Validate()` always `true` (ultimate fallback)** |

In ordinary grid-connected, non-manual, non-FCR operation with no fresh schedule
push, modes 0–22 do not validate and control reaches index 23 (only if a valid
schedule applies) or index 25 (`priceTracking`).

#### 2.3.1 Path A — `linscheduled` (index 23): schedule SoC-target hysteresis

**When it validates (`CheckScheduledType` `0xc080a0`, `scheduled.Validate` `0xc086a0`):**

`settings.ReserveModeData` = `{Mode uint8, Flag uint8}` (persisted as
`st_reserve_mode`):
- `IsAiModeSupported()` = `(Flag & 1) != 0`.
- `IsAiMode()` = `(Flag & 1) != 0 && Mode != 1`.
- `IsScheduledMode()` = `Mode == 1` if AI supported (`Flag&1 != 0`), else `true`.
- `SetMode(0)` is ignored while AI supported; `SetSupportAiMode(false)` clears
  `Flag&1` and sets `Mode = 1`.

`CheckScheduledType` logic:
1. If `ReserveMode.IsScheduledMode()` is true → selects **Traditional** schedule
   (`scheduled.Validate` sets `scheduledType = 4` and returns `true`).
2. Else (requires `IsAiMode()` true to be in the AI branch) → calls
   `ReserveScheduledAi.GetByTime(loc.Now())` → `(target int8, invalid bool)`:
   - returns `invalid == false` → selects **AI schedule** (`scheduledType = 0x10`
     = 16, `true`); else returns `false` (does not validate).

**Schedule storage, freshness, and SoC target decoding:**

- **AI schedule (`ReserveScheduledAiData`, DB `st_reserve_scheduled_ai_v2`):**
  - Imported via cloud route chain `ReserveAiScheduledSettingHandler` →
    `ReserveAiScheduledUseCase.UpdateReserveAiScheduledSetting` →
    `applicator.ApplyReserveAiScheduledSetting` (`0xceb1fc`): builds
    `bmtp.ReserveAiScheduledReq` (16-byte header: `SmartReserveThreshold`,
    `EmergencyReserveThreshold`, `AiSettingStatus`, `SchedulesDataLength`, plus
    `SchedulesData []int8`), calls `ReserveMode.SetMode(2)` (AI mode, persisted
    `st_reserve_mode`), imports AI schedule, persists `st_reserve_scheduled_ai_v2`,
    and calls `refreshReserve` (`Segments.UpdateReserveByMode()` + cloud sync on
    cluster slaves).
  - `parseScheduledBmtpData` (`0x56a8a4`) requires exact byte length
    `24 * SlicePerHour` (`SlicePerHour` from `PricesTimeUnit` at struct offset
    `+0x30c`; typically 4 → 96 bytes). Splits into 24 hourly `Slice []int8` arrays
    (`HoursData[24]` at struct offset `+4`, each entry `{Slice []int8 @0, UpdateAt
    time.Time @0xc}`); sets `UpdateAt = time.Now()` for each hour that contains at
    least one non-`-128` byte.
  - `GetByTime(t)` (`0x569fd4`) returns `(int8, bool)` where **`bool = true` means
    `invalid`**:
    - indexes `HoursData[hourOfDay]`, computes sub-slot from `PricesTimeUnit` and
      minutes;
    - returns `(-128, true)` (invalid) if byte is `-128` (`0x80`) **or** if
      `time.Since(UpdateAt) > 24 h` (`86,400,000,000,000` ns) / `UpdateAt` zero
      (stale entries get reset to `-128`);
    - otherwise converts byte through `calcOriginalSocInt8` (§2.6) and returns
      `(convertedTarget, false)` (valid).
- **Traditional schedule (`ReserveScheduledTraditionalData`, DB `st_reserve_scheduled`):**
  - Imported from `bmtp.ReserveSettingReq` (`ReserveMode`, `IgnoreSetting`,
    `SmartReserveThreshold`, `EmergencyReserveThreshold`, `Weekdays [24]int8`,
    `Weekends [24]int8`, `IgnoreWeekendData`) via
    `ReserveSettingHandler` → `ApplyReserveScheduledTraditional` →
    `ReserveScheduledTraditional.Import` when `IgnoreSetting != 1` and
    `ReserveMode == 1` (after `switchReserveMode` with FCR-contract conflict check).
  - `Traditional.GetByTime(t)` (`0x56b31c`) returns `Weekdays[hour]` or
    `Weekends[hour]` (`Weekdays` forced when `IgnoreWeekendData == 1`, else
    `datetime.IsWeekend` selects); hour index `(absSec % 86400) / 3600`. Traditional
    schedule is **one target per hour** (not subdivided by `SlicePerHour`). The
    stored `Weekdays`/`Weekends` entries are already converted at import time by
    `rsImportWeekValues` / `calcOriginalSocInt8` (§2.6).

**Execution (`linscheduled.handler.calc` `0xc076a0`):**
1. `ds.Pull()` must return true (else early return); `factors.Calc` runs to compute
   `linfactors.Result` (for reserve/sell/EV/price flags — see below). Verified:
   **`linscheduled.calc` never reads `Result.BuyAdditionCond`** (the byte at stack
   `sp+0x138` is never loaded in `0xc076a0`–`0xc07ea4`). `buyadditioncond` has **no
   influence** on the `linscheduled` path.
2. Gets `target` (`int8`) via `GetByTime(loc.Now())` on the selected schedule.
3. Reads **raw BMS SoC**: `ds.Soc()` → `iostate.State.Soc` (`uint16` at
   `State+0x50`), truncates to `int8`, calls `hysteresis.Update(int8(soc))`.
4. Early overrides before core hysteresis:
   - `IsSellBackToGridEnabled && BuiltInPv` → sets raw `Policy = 1` (displays `"P2"`;
     default raw `Policy` is `0` = `"P1"`).
   - `IsEvCharging && BuyPriceKind.LessThanEqualS2() && ReserveKind == 4`
     (`emergency` bitmask) → early return with **`Mode = 4` (hold)**.
   - `ReservePeakShavingKind == 0x80` (`staticpeak`) `&& !IsPeakShavingTriggered &&
     BuyPriceKind.LessThanEqualS1()` → early return with **`Mode = 2` (charge)**.
5. Core SoC-target hysteresis (hysteresis controller with **margin `3`** — threshold
   band `Low = target, High = target + 3` for positive margin with state memory in
   `utils/hysteresis.HysteresisCtrl`, fields `value int8` and `thresholders` map):

   | Condition on `target` | Hysteresis test | Resulting `Limp.Mode` | Meaning |
   |---|---|---|---|
   | `target > 0` | `soc.IsLowerThan(target, 3)` true | **`Mode = 2`** (charge) | Charge toward target SoC `target` |
   | `target > 0` | `soc.IsLowerThan(target, 3)` false | **`Mode = 4`** (hold) | Hold once inside/above target band |
   | `target == 0` | — | **`Mode = 4`** (hold) | No charge nor discharge |
   | `target < 0` (`target = -R`) | `soc.IsHigherThan(R, 3)` true | **`Mode = 3`** (discharge) | Discharge down toward reserve `R` (`abs(target)`) |
   | `target < 0` | `soc.IsHigherThan(R, 3)` false | **`Mode = 4`** (hold) | Hold at/above floor band |

   This explains the negative SoC target codes seen in cloud schedules (`-15`,
   `-18`): a negative target `-R` is **discharge-toward-reserve-R**, not a power
   percentage.
6. `M3` discharge `Policy` refinement: when `target < 0` discharge is chosen and
   `HasBSensor` is true, raw `Policy` is set to `2` (displays `"P3"`) for `BuiltInPv
   == false` and/or `MpptEfficiency <= 2` (MPPT efficiency labels `"weak"`,
   `"normal"`, `"strong"`, `"unknown"` recorded in `ScheduledExplain`).

#### 2.3.2 Path B — `linpricetrack` (index 25): local price-tracking rule scorer (fallback)

- `priceTracking.Validate` (`0xc995b4`) is 3 instructions returning constant
  `true` — it always validates and is the ultimate fallback.
- `SelectModePolicy` calls `linpricetrack.handler.calc` (`0xc98980`):
  1. Computes `f := factors.Calc(ds)` (`linfactors.factors.Calc` `0x81187c`,
     `linfactors` caches its computed `Result` for ~500 ms).
  2. Evaluates 4 rules from `[]linrules.Rule` in fixed slice order
     **`[Rule3, Rule2, Rule1, Rule4]`** (built in `ProvideLInPriceTrack` `0xdc3998`).
     Each rule returns `{Score uint8, Limp limp.Limp}`. **Highest `Score` wins**;
     comparison uses strict greater-than replacement so **equal scores keep the
     earlier slice entry** → tie-break priority **`Rule3 > Rule2 > Rule1 > Rule4`**.
  3. If no rule scores above zero (`no rule got any score, use default setting: M3`),
     returns `{Mode: 3, Policy: 1, Flag: 0}` (`Limp.String` `"M3P2"`).

**Rules and where `Allowance` enters:**

| Rule | Default `Limp` `{Mode, Policy, Flag}` (display string) | Verified gates and role of `buyadditioncond` `Allowance` |
|---|---|---|
| `Rule3` (index 0) | `{3, 1, 0}` → `"M3P2"` | Outer gate `IsActualSocAllowDischarge`. **`Rule3.Match` (`0xc97d94`) is the only caller of `Allowance.AllowDischarge()` in the ELF** (calls at `0xc9805c`, `0xc981d4`). `AllowDischarge()` gates `Score = 3` branches combining `ReserveKind` values, `MpptEfficiency`, `BuyPriceKind.GreaterThanS1()` / `GreaterThanS2()`, surplus/SOC additional conditions, and a `HasBSensor && HasAdditionalLoad` branch that also sets raw `Policy = 2` (`"P3"`). |
| `Rule2` (index 1) | `{2, 1, 0}` → `"M2P2"` | Outer gate `IsActualSocAllowCharge`. **`Rule2.Match` (`0xc97870`) is the only caller of `Allowance.AllowCharge()` in the ELF** (call at `0xc97b10`). Gated by `ReserveKind`/`ReservePeakShavingKind`, `MpptEfficiency`, `IsSocAdditionalConditionSatisfied`, `BuyPriceKind.LessThanC1()` etc.; branch with `AllowCharge() == false` sets `Score = 2`, while `AllowCharge()` true with additional conditions reaches higher `Score = 3` branches (other branches set `Score = 0x67` or `2`). |
| `Rule1` (index 2) | `{1, 1, 0}` → `"M1P2"` | Scored rule not using `Allowance` (does not call `AllowCharge`/`AllowDischarge`). |
| `Rule4` (index 3) | `{4, 1, 0}` → `"M4P2"` | Scored hold-path rule (default `Mode = 4`, `Policy` raw `1` = `"P2"`). |

**Exact rule logic implemented and machine-verified (`app/src/linrules.rs`,
offline ELF fixtures: 15,933×4 rule vectors and 20,000 full `handler.calc`
vectors; fixtures are not checked in and run via optional env vars):**

- `Rule1` (`{1,1,0}`): requires `IsSellBackToGridEnabled && !IsNegative &&
  !IsSellingProtectLimited && MpptEfficiency == 3`; then `reserveKindMap >= 6`
  gives `Score=2`, and if `IsActualSocAllowDischarge` is true and mapped kind
  `>= 7`, raw `Policy=3` when `Support(3)` is false. Default/early `Score=0`.
- `Rule2` (`{2,1,0}`): requires `IsActualSocAllowCharge`. Score `103` if
  `ReservePeakShavingKind` maps to `staticpeak(11)`, `!IsPeakShavingTriggered`,
  and `LessThanEqualS1`. Score `2` if mapped `ReserveKind <= 4` and
  `LessThanEqualS2`. Otherwise requires `AllowCharge()` (raw `Allowance == 1`)
  and `IsSocAdditionalConditionSatisfied`; then Score `3` when
  `(mrk >= 6 && MpptEfficiency == 1 && LessThanC1)` or
  `(mrk == 5 && MpptEfficiency <= 2 && LessThanC2)`.
- `Rule3` (`{3,1,0}`): requires `IsActualSocAllowDischarge`. If `mrk <= 5 &&
  MpptEfficiency == 3`, Score `2` unconditionally. Otherwise:
  (A) `mrk >= 6 && eff <= 2 && IsSurplusAdditionalConditionSatisfied &&
  !IsSocAdditionalConditionSatisfied` → Score `3`; (B) `AllowDischarge()`
  (raw `Allowance == -1`) `&& mrk >= 6 && eff <= 2 && GreaterThanS1` → Score
  `3`; (C) `AllowDischarge() && mrk == 5 && eff <= 2 && GreaterThanS2` →
  Score `3`. On Score-3 branches raw `Policy=2` (`"P3"`) when
  `HasBSensor && HasAdditionalLoad`.
- `Rule4` (`{4,1,0}`): Score `104` for `IsEvCharging && LessThanEqualS2 &&
  mrk == 4`; Score `103` for `staticpeak && !triggered && GreaterThanS1`;
  Score `3` for `(mrk >= 6 && eff <= 2 && LessThanEqualS1)` or
  `(mrk == 5 && eff <= 2 && LessThanEqualS2)`; Score `2` for
  `mrk <= 4 && GreaterThanS2`. Else `0`.
- `BuyPriceKind.IsNegative` (`0x7cf594`) tests **`Absolute < 0`** (field `+8`),
  not `Relative`; the threshold comparisons use `Relative` (`+0`).
  `Mppt.CalcEfficiency` (`0x7cdcac`) returns Eff `1` when the three MPPT phase
  sums and max capacity are all `<= 0` (the no-PV/unknown branch).

**`linfactors.Result` inputs into those rules (`Calc` fields and sources):**

| Field (offset in `Result`) | Source / exact meaning |
|---|---|
| `BuyPriceKind` (interface `@+0`) | `Segments.BuyPriceKind(prcs)` wrapping current `prices.Prices.GetValues()` (`PriceValues.Relative` float64 vs `Segments.RelativePrice` `int8` thresholds: `LessThanC1` → `Relative < C1`, `GreaterThanS1` → `Relative > S1`, `GreaterThanS2` → `Relative > S2`, plus `LessThanC2`, `LessThanEqualS1`, `LessThanEqualS2`, `IsNegative`, etc.). `Relative` is cloud `"percent"` (relative price % deviation). |
| `MpptEfficiency` (`uint8` `@+8`) | `Mppt.CalcEfficiency` (`solar.Mppt`); labels 1=`weak`, 2=`normal`, 3=`strong` seen in `linscheduled`. |
| `ReserveKind` (`uint16` bitmask `@+0xa`) | `Segments.ReserveKind(uint8(ds.Soc()), uint8(ds.ActualSoc()))`. Verified bit flags from `ReserveKind.String` (`0x7cfb18`): `0x1` `protection`, `0x2` `warning`, `0x4` `emergency`, `0x8` `smart`, `0x10` `plentyenergy`, `0x20` `fullyenergy`, `0x40` `flexiblepeak`, `0x80` `staticpeak`, `0x100` `ups`, `0x200` `balancing-up`, `0x400` `balancing-down`. |
| `ReservePeakShavingKind` (`uint16` `@+0xc`) | `Segments.ReservePeakShavingKind(GetPeakShavingC(), GetPeakShavingUPS())` (includes `0x80` `staticpeak` etc.). |
| `ShouldPeakShavingCapacityAlert` (`@+0xe`) | `Segments.GetPeakShavingCapacityAlertInfo`. |
| `M2PVConditions` (`@+0xf`) | `isM2PVConditionsSatisfied` (uses `Mppt.GetCacheOutput` and `checkM2P2F1State`). |
| **`BuyAdditionCond` (`int8` `@+0x10`)** | **`buyadditioncond.GetAllowance()`** — `Allowance` `-1` / `0` / `1` (see §2.4). Only consumed downstream by `Rule2` and `Rule3` for power selection. |
| `IsSellBackToGridEnabled` / `IsSellingProtectLimited` (`@+0x11` / `@+0x12`) | `SellingProtect.IsLimit` calls (one complemented). |
| `IsThirdPartyPv` (`@+0x13`) | Feature/PV configuration flag. |
| `IsSocAdditionalConditionSatisfied` (`@+0x14`) | `socAdditionCond.IsSocAdditionalConditionSatisfied` (separate from `buyadditioncond`). |
| `IsSurplusAdditionalConditionSatisfied` (`@+0x15`) | `surplusAdditionCond.IsEnergySurplusConditionSatisfied` (separate from `buyadditioncond`; explains `get_surplus_cond_info` route). |
| `IsEvCharging` (`@+0x16`) | `EvState.GetAdvanceStatus` (`evctrl.EvState`). |
| `IsPvDistPreferLoad` (`@+0x17`) | Computed by `factors.isPvDistPreferLoad`. |
| `IsPeakShavingEnabled` / `IsPeakShavingTriggered` (`@+0x18` / `@+0x19`) | Peak-shaving settings and live `PeakShaving.IsPeakShavingTriggered`. |
| `IsActualSocAllowCharge` / `IsActualSocAllowDischarge` (`@+0x1a` / `@+0x1b`) | `Segments.GetActualSocConditions()` — **not** from `buyadditioncond`. Outside balancing reserve (`cache.balancingValidate == 0`), `calcActualSocConditions` (`0x7d1564`) sets **both to `true`** unconditionally (so outer gates open in normal non-balancing operation). During balancing (`balancingValidate == 1`), bounded by `cache.balanceBottom` and `cache.balanceTop` against `Soc`/`ActualSoc`. `balancingValidate` is set to 1 only at the end of `UpdateBalancingReserveByBalance` (`0x7d339c`) and reset to 0 at entry and in `NewSegments`. |
| `HasAdditionalLoad` (`@+0x1c`) | Additional-load flag from IO state. |

`ReserveThresholds` and `PeakShavingThresholds` used by these `Segments` methods
live in `SegmentsData` (DB `st_price_track`): `Template`/`Original`/`Filtered`/
`Balancing` structs with `Fully`, `Plenty`, `Smart`, `Emergency`, `LowBatteryNote`,
`LowBatteryWarn`, `LowBatteryProt` and `Point1`, `Point2`, `C`, `UPS`.

### 2.4 Where `buyadditioncond` fits — exact algorithm and inputs

`buyadditioncond` is a **local price-block + energy-duration permission gate**.
It does **not** emit machine power setpoints, `Limp` values, or a 24-hour schedule
to the inverters. Its only outputs consumed elsewhere are:

- **`GetAllowance()` → `Allowance` (`int8`)**:
  - `1` → `"allow_charge"` (`AllowCharge()` true)
  - `-1` → `"allow_discharge"` (`AllowDischarge()` true)
  - `0` → `"disallow"`
  - power consumer: `linfactors.Result.BuyAdditionCond` → `linpricetrack` `Rule2`
    (`AllowCharge()`) and `Rule3` (`AllowDischarge()`) only;
  - non-power consumers (telemetry/debug only): `IOStateSvc.storeIOState`,
    `collector.storeIoState`, `explain.PriceTrackExplain` (`BuyAdditionCond` string
    at `+0x28`), and cloud debug routes `get_buyadditionconds` /
    `get_buyadditionconds_theory` (returning `{"data":...}` / `{"theory":...}`).
- **`GetCurrBlocker()` → `TimeBlock`** (used by telemetry/IOState reporting and
  some reserve/battery query responses, not power selection rules).

Its struct (`buyAdditionCond`, size `0x48`) holds only interface references and
mutexes (no tuning config struct — `option` holds only `logger *zap.SugaredLogger`):
`cache` (`lastReasonAt time.Time` for 60 s log throttle), `blocks TimeBlocks` (`+0x14`
interface), `energyCalc EnergyDurationCalculator` (`+0x1c`), `pricesSegment
segments.PricesSegment` (`+0x24`), `pricesDataSrc prices.PricesDataSource` (`+0x2c`),
`loc settings.Location` (`+0x34`), `reserveScheduledAi settings.ReserveScheduledAi`
(`+0x3c`), `opt` (`+0x44`).

#### 2.4.1 Lifecycle, triggers, and block persistence

- Constructed by `providers.ProvideBuyAdditionCond` (`0xdc3428`) and wired into
  `linfactors.factors.BuyCond` (`+0xa8`) via `iot.Start.func4`; the
  `buyAdditionCondSubscriber` is placed at index 8 of the 10-element
  `staterunners.OperationCommon.subscribers` array, whose `Run` (`0xbb22a4`) calls
  `RegisterHandlers` (`0x80a828`).
- `RegisterHandlers` subscribes **only to `"PricesUpdated"` and
  `"SegmentsUpdated"`** — both invoke `BuyAdditionCondCtrl.Update()`.
  (`NewBuyAdditionCond` itself does not run `Update`.)
- Upstream price pipeline:
  - `schedules.common.Run` (`0xbaed04`) publishes `"FetchPrices"` on startup (after
    1 s) and on a **1-hour ticker with jitter**, and `"FetchSegments"` on startup
    and a **24-hour ticker**.
  - Price HTTP fetch (`updater/fetcher.NewPricesFetchFunc.func1` `0x7ba6ac`) calls
    cloud **`bhsdk.BH.GetElecPricePercentsOfFlexTimeUnit`** with pages of
    `PageSize = 140`, paging `1 .. ceil(Total/140)`. Each entry provides
    `Relative` (JSON **`"percent"`**) and `Absolute` (JSON **`"userPrices"`**) in
    `pricetypes.PriceValues{Relative float64 @0, Absolute float64 @8}`. Stored in
    `PricesData` (`Curr`, `Next`) and LevelDB **`prices_data_v6`**. On success
    publishes **`"PricesUpdated"`**.
  - Manual/cloud price overrides also publish `"PricesUpdated"`:
    `ww33r.RequestFetchPrice` publishes `"FetchPrices"`; `ww33r.SetPrice` calls
    `Prices.SetTodayPricesByTimeIndex` and publishes `"PricesUpdated"`.
  - `PricesTemplate` (`C1..S2 int8` thresholds, `Plenty`/`Smart`/`Emergency`
    reserves, `Name`) is fetched via `GetPricesTemplate` on `"FetchSegments"`
    (`segments.fetchPricesTemplate`) or via price-template use-case applicator
    (`ApplyPricesTemplate`), imported via `ImportPricesTemplate` (persists
    `st_price_track` and runs `UpdateReserveByMode()`), and publishes
    **`"SegmentsUpdated"`**.

#### 2.4.2 Block rebuild (`buyAdditionCond.Update` `0x809680`, `TimeBlockers.Update` `0x80af58`)

Startup (`NewTimeBlockersWithDB` `0x80bdc8`):
1. Deletes legacy DB key `"buy_addi_cond_timeblocks"` (`db.Del`).
2. Loads `"buy_addi_cond_timeblocks_v2"` via `db.GetVal` into `TimeBlockers`.
3. If loaded `List` is non-empty, **reuses persisted blocks** without rebuilding;
   if empty, rebuilds immediately from `AllValues()` `Relative` prices and
   `C2`/`S1` and saves to DB.

On `Update` (under `updateMu`):
1. `allVals := pricesDataSrc.AllValues()` = today's `Curr.Prices` followed by
   tomorrow's `Next.Prices` (`append(slices.Clone(Curr.Prices), Next.Prices...)`).
   Logs `Infof("update buy addition condition by prices: %v", allVals)`.
2. **If `len(allVals) == 0`: returns early without changing stored blocks.**
3. Extracts `prices[i] = float64(allVals[i].Relative)` (**only `Relative`, not
   `Absolute`**). `Relative` is the cloud relative price percent series
   (`percent` — our separate cloud-side measurement verified
   `percent = 100*(userPrice/mean(userPrices) - 1)` on `get-electricity-price-percents`,
   and real LevelDB `prices_data_v6` `Relative` ranges like `-24.78` to `35.00`
   match percent deviations around 0).
4. Reads `c2 = float64(pricesSegment.GetC2())` (`int8` `RelativePrice.C2` at
   `SegmentsData+0x99` → `int32`) and `s1 = float64(pricesSegment.GetS1())`
   (`int8` `RelativePrice.S1` at `+0x9b`). Note it uses **`C2` and `S1`**, not
   `C1`/`C3`/`S2` (`BuyPriceKind` in `linfactors` uses `C1`/`S1`/`S2`).
5. `TimeBlockers.Update(prices, c2, s1)` builds `List`:
   - Iterates `i = 0 .. len(prices)-1`:
     - if `prices[i] > S1`: `kind = -1` (discharge block);
     - else if `prices[i] < C2` (**strictly `< C2`**): `kind = 1` (charge block);
     - else (`C2 <= prices[i] <= S1`): **`continue`** — skips this slot index
       entirely **without ending the current segment** (so middle-band slots do
       not break blocks; same-kind runs on either side merge into one block with
       non-contiguous offsets in that middle gap).
     - When `kind` changes from previous non-zero kind, flushes previous segment
       via `appendTimeBlock` (no-op if segment empty).
6. `appendTimeBlock` for a segment's slot indices:
   - `AllowTimes`: **stable** sort of indices by `prices[index]` — **ascending
     price for charge (`kind == 1`, cheapest first)**, **descending price for
     discharge (`kind == -1`, highest price first)**.
   - `AllowTimesSerial`: numeric ascending sort of a clone of those indices
     (chronological slot offset order).
   - Block struct `TimeBlocker`: `type Allowance int8` (`json:"type"`),
     `AllowTimes []int` (`json:"allow_times"`), `AllowTimesSerial []int`
     (`json:"allow_times_serial"`). Indices are 0-based time-unit slots from
     local start of `Curr` (`start_time` today, typically local midnight for
     96-slot days; tomorrow slots start at `len(Curr.Prices)`).
7. Persisted as JSON `{"arr":[...]}` (serialized via `encoding/json/v2`) to LevelDB
   key **`buy_addi_cond_timeblocks_v2`**. Logs `Infof("buyadditioncond blocks
   published: prices_count=%d, C2=%g, S1=%g, blocks_count=%d", ...)`.
8. Finally `Update` calls `reserveScheduledAi.UpdatePricesTimeUnit(pricesDataSrc.GetCurrTimeUnit())`
   (syncs and persists `ReserveScheduledAi` time unit if changed; return bool
   ignored).

If a `TimeBlockers.Update` call itself receives `len(prices) == 0` directly, it
also leaves `List` unchanged.

#### 2.4.3 Per-query permission (`GetAllowance` `0x808e2c`, `calcAllowance` `0x80ab80`)

`GetAllowance()` is evaluated fresh on demand (no caching of the returned
`Allowance` inside `buyadditioncond`; `linfactors` caches its whole `Result` for
500 ms). Only **reason logging** is throttled (`logReason`: once per **60 s** via
`reasonMu` and `cache.lastReasonAt`, `Infof("buyadditioncond reason: %s", reason)`).

1. Current slot offset `x`:
   ```
   now := b.loc.Now()                       (settings.Location.Now — configured timezone)
   tu  := b.pricesDataSrc.GetCurrTimeUnit()  (PriceTimeUnit{TimeUnit Duration ns, SlicePerHour int})
   x   = now.Hour()*tu.SlicePerHour + now.Minute()/int(tu.TimeUnit.Minutes())
   ```
   - Typical `0..95` for 15-min slots (`SlicePerHour = 4`, `tu.Minutes() = 15`), `0..23`
     for 60-min.
   - Panics (`panicdivide`) if `int(tu.TimeUnit.Minutes()) == 0`.
   - Subtle timezone note: `now.Hour()`/`Minute()` use `loc` (`settings.Location`),
     whereas `PricesData.GetCurrTimeUnit` (`0x7b63c0`) indexes its hourly
     `Data[hour]` table using **`time.Now().Hour()` (system timezone)**.
2. Lookup `blk, ok := b.blocks.GetByTimeOffset(x)` (`TimeBlockers.GetByTimeOffset`
   linearly scans `List` and returns first block whose `Check(x)` =
   `slices.Contains(tb.AllowTimes, x)` is true):
   - **If `!ok`:** logs reason `NO_BLOCK` and returns **`Allowance = 0` (`disallow`)**.
3. If found (`*TimeBlocker`): `(allow, reason) = tb.calcAllowance(x, tu.TimeUnit, energyCalc)`
   then `logReason(now, reason)` and return `allow`.

**Exact `calcAllowance` pseudocode (verified instruction-by-instruction):**

```
remaining (discharge only) = AllowTimesSerial[lastIndexOf(AllowTimesSerial, x) : ]   (or empty non-nil slice if x not found)

if tb.Allowance == 1:            A = energyCalc.ChargeAllowTimes(tu)
else if tb.Allowance == -1:      A = energyCalc.DischargeAllowTimes(tu, x, remaining)
else:                            A = 0

if A <= 0:
    return (0, 2 /* ZERO_DURATION */)

count := 0
for i := 0; i < len(tb.AllowTimes); i++ {
    v := tb.AllowTimes[i]
    if x == v { return (tb.Allowance, 4 /* ALLOW */) }
    if x > v  { continue }
    // x < v:
    count++
    if A > count { continue }
    return (0, 3 /* RANK_EXCLUDED */)
}
return (0, 5 /* OFFSET_NOT_IN_BLOCK */)   // unreachable via normal GetAllowance since x ∈ AllowTimes
```

On `GetAllowance`'s normal path (`x ∈ AllowTimes`), before the loop reaches `x`,
`count` increments **exactly once per predecessor `AllowTimes[j]` (more
price-attractive) whose numeric offset value `v` is strictly greater than `x`**.
So `ALLOW` occurs iff fewer than `A` such higher-offset predecessors have already
pushed `count` to `A`. Because this compares numeric offset values inside a
price-ordered slice, it is **not** equivalent to a naive "top `A` cheapest slots"
count over all offsets — the exact loop above is authoritative (author's intent
for comparing offset values vs loop index cannot be known from the binary).

Enums (verified `String` methods and table pointers):

| `Reason` value | String | When produced |
|---:|---|---|
| `1` | `NO_BLOCK` | Current offset `x` is in no `TimeBlocker` (logged by `GetAllowance`) |
| `2` | `ZERO_DURATION` | `A <= 0` (energy budget allows 0 slots) |
| `3` | `RANK_EXCLUDED` | `count` reaches `A` on an offset `v > x` before reaching `x` |
| `4` | `ALLOW` | Reaches `x` in `AllowTimes` with `count < A` (returns block's `type` `1` or `-1` as `Allowance`) |
| `5` | `OFFSET_NOT_IN_BLOCK` | Loop ends without matching `x` (only via direct `CalcAllowance` call with `x ∉ AllowTimes`) |

#### 2.4.4 Energy budget `A` formulas (`energyDurationCalculator` / `powerDataSource`)

`energyDurationCalculator` fields (verified struct `0x1d5feac`):
`powerForecast powerforecast.PowerForecast` (`+0x0`), `reserveSegment
segments.ReserveSegment` (`+0x8`), `dataSource datasource.DataSource` (`+0x10`),
`batteryGuidelines techguidelines.BatteryTechGuidelines` (`+0x18`),
`powerDataSource buyadditioncond_power.PowerDataSource` (`+0x20`).

Shared helpers:
- `MaxSoc()` (`techguidelines.BatteryTechGuidelines.MaxSoc` → concrete `0x808a98`):
  `float32` **`100.0`** if `NeedFullCharge()` is true, else **`97.0`**.
- `getThresholds()` (`0x80a16c`) returns two `int8` values:
  `(int8(GetPeakShavingC()), int8(MaxSoc()))`:
  - `GetPeakShavingC()` (`segments.ReserveSegment` slot 10, `SegmentsData.GetPeakShavingC`
    `0x7d2d2c`): `int8` `C` from `PeakShavingThresholds` (`Original`/`Filtered`/
    `Balancing` chosen by `balancingValidate` and datasource peak-shaving state).
- SoC and capacity from `dataSource.GetIOStater()`:
  - Normal `datasource` (`datasource.go`, wrapping `iostatepuller` `StateGetter`
    `psyche.ShouldGetState`): `Soc()` = `State.Soc` (`uint16` at `state+0x50`),
    `FullEnergy()` = `State.FullEnergy` (`uint32` Wh at `state+0x6c`). If state
    unavailable (`ok == false`): default state with `Soc = 0`, `FullEnergy = 0`
    → energy `0` → `A = 0` (`disallow`).
  - Master `masterDatasource` (`master.go`, parallel cluster): calls
    `ioStateGetter.ShouldGetState(nil)` and wraps with `GetReserveResult()`;
    `Soc()` = `IOState.SlaveSummary.SOC` (`uint16` at `IOState+0x24`),
    `FullEnergy()` = `IOState.SlaveSummary.FullEnergy` (`uint32` at `IOState+0x70`)
    — cluster aggregate SoC and capacity. Same `0` fallback if unavailable.
  - `buyadditioncond` itself has no master flag check; selection between normal
    and `masterDatasource` is by upstream DI (`iot.Start.func4` standalone vs
    `master.BuildMasterDependencies` cluster master).

**Charge budget `ChargeAllowTimes(tu)` (`0x809d64` → `calcEnergyChargeAllowTimes` `0x80a1dc`):**
```
threshold  = float64(uint8(int8(MaxSoc())))         // 97 or 100
maxSocG    = float64(bg.MaxSoc())                   // same guideline float32 -> float64 (97 or 100)
power      = powerDataSource.ChargePower()          // = techSpecs.MaxBatteryCharging() (uint16 W tech spec, NOT PV)
soc        = float64(dataSource.GetIOStater().Soc())
fullEnergy = float64(dataSource.GetIOStater().FullEnergy())   // Wh

deltaSoc = threshold - soc
if deltaSoc <= 0 or power <= 0:
    hours = 0
else:
    energyWh = min(deltaSoc, maxSocG) * fullEnergy / 100.0
    hours    = energyWh / power

if tu > 0:
    durNs = int64(hours * 3.6e12)      // float64 -> int64 truncation (hours >= 0 here)
    A     = durNs / tu + (1 if durNs % tu != 0 else 0)    // ceiling division (non-negative)
else:
    A = 0
```
Logs `logger.Info(fmt.Sprintf("upper threshold charge duration: %.2fh, delta soc:
%.0f, full energy: %.0f, max battery charging: %.2f, timeunit: %v, allowTimesCounts:
%d", ...))`.

**Discharge budget `DischargeAllowTimes(tu, timeOffset, remaining)` (`0x809f1c` → `calcEnergyDischargeAllowTimes` `0x80a4dc`):**
```
thresholdC = float64(uint8(GetPeakShavingC()))      // ldrb (uint8 loaded) -> float64 in DischargeAllowTimes

// DisChargePower(tu, timeOffset, remaining) in powerDataSource (0x806fac):
if len(remaining) <= 0 or tu == 0:
    disPower = 0.0
else:
    sumEnergy = sum over off in remaining of ForecastDisChargePower(tu, off) * tu.Hours()
    deltaTime = (tu * time.Duration(len(remaining))).Hours()   // hours
    avgPower  = round_half_away_from_zero(sumEnergy / deltaTime * 100.0) / 100.0   // math.Round, 2 decimals
    if avgPower > 0:
        disPower = ForecastDiscountCoefficient() * avgPower
    else:
        disPower = 100.0     // W fallback when avgPower <= 0

// ForecastDisChargePower(tu, off) (0x5e4a68):
//   targetHour = datetime.Bod(powerForecast.location.Now()).Add(tu * off).Hour()
//   w = PowerForecastData.DisChargePower[targetHour]   ([24]uint64 W hourly forecast array)
//   if w == 0: w = 1000 if features.EV() else 0
// ForecastDiscountCoefficient() (0x5e4cc0): c = PowerForecastData.DiscountCoefficient;
//   if c == 0 or c > 1: c = 1.0; return c   (negative c passes through unmodified in code)

soc        = float64(Soc())
fullEnergy = float64(FullEnergy())
deltaSoc   = soc - thresholdC
if deltaSoc <= 0 or disPower <= 0:
    hours = 0
else:
    energyWh = min(deltaSoc, maxSocG) * fullEnergy / 100.0
    hours    = energyWh / disPower
// A = ceiling of duration in time units, same integer div+rem formula as charge when tu > 0 (else 0)
```
Note for `M1`/`smart` fallback nuance: `remaining` is the chronological suffix
`AllowTimesSerial[idx:]` of that block from `x` onward — it can contain **gaps**
(middle-price slots omitted during block construction), and forecast power is
looked up by each offset's **local hour of day** (`ForecastDisChargePower` indexes
`DisChargePower[hour]` for `hour` `0..23`, so several 15-min slots share the same
hourly forecast value). Logged string: `"lower threshold discharge duration: %.2fh,
delta soc: %.0f, full energy: %.0f, max battery discharging: %.2f, timeunit: %v,
allowTimesCounts: %d"`.

#### 2.4.5 Additional conditions, reserve-kind thresholds, and MPPT no-PV default

Exact formulas decoded from the disassembly (`socAdditionCond` `0x805f0c`,
`surplusAdditionCond` `0x806bf4`, `datasource` `0x5e99cc..0x5e9d60`,
`segments` readers/`ReserveKind` `0x7d2410`):

- `ceilTime(t, tu)` (`0x806b00`): floor `t` to `tu`; if already aligned return
  `t`, else return `floor + tu`.
- `firstPeakDeficitWindow(now, tu)` (`0x8066a8`): scan from `now.Truncate(tu)` in
  `tu` steps up to `now + 24 h` for the first contiguous run where the current
  price's `Relative > GetS1()`; returns `(start, end=ceilTime(first_non_peak))`
  or no window when no slot exceeds `S1`.
- `socAdditionalCondition.IsSocAdditionalConditionSatisfied(soc, fullEnergyWh)`
  (`0x805f0c`): returns false if `prices`/`location` nil or time unit is 0, or
  if no peak window is found. With `nowFloor = now.Truncate(1h)`:
  `startOffset = clamp((start - nowFloor)/1h, max(0), <=24)`;
  `endOffset = min(24, (ceilTime(end, 1h) - nowFloor)/1h)` (Go truncation toward
  zero); false when `endOffset <= startOffset`. Otherwise sums
  `max(0, loadHour[i] - solarHour[i])` over `[startOffset, endOffset)` from the
  24-hour item forecasts; `thresholdC = GetPeakShavingC()`;
  `dischargeable = max(0, trunc(float64(soc - thresholdC) / 100 * fullEnergyWh))`.
  If `dischargeable <= deficit` return **true**; else compute
  `x = max(0, trunc(float64(100 - soc) / 100 * fullEnergyWh))`,
  `surplus = ProvideNetEnergySurplusEnergy()`, and return **`x >= surplus`**
  (the verified line-79 comparison; there is no `ProvideCFullChargeEnergy` call
  in this function).
- `surplusAdditionCond.IsEnergySurplusConditionSatisfied(soc, fullEnergyWh)`
  (`0x806bf4`): `surplus = ProvideNetEnergySurplusEnergy()`,
  `deficit = ProvideNetEnergyDeficitEnergy()`,
  `threshold = uint8(GetSmartBatteryThreshold())`,
  `dischargeableSurplus = ProvideDischargeableSurplusEnergy(soc, int8(threshold),
  fullEnergyWh)`, `x = max(0, trunc(float32(100 - soc) / 100 * fullEnergyWh))`.
  Returns true iff `dischargeableSurplus > deficit && surplus >= deficit &&
  x < (surplus - deficit)`.
- `ProvideNetEnergySurplusEnergy` (`0x5e9acc`): sum over 24 hours of
  `max(0, solar[h] - load[h])`. `ProvideNetEnergyDeficitEnergy` (`0x5e9b9c`):
  sum of `max(0, load[h] - solar[h])` from hour 0 until the first non-deficit
  hour after at least one deficit hour (the verified loop break).
  `ProvideDischargeableSurplusEnergy` (`0x5e9c80`): `max(0, trunc(f32(soc -
  threshold)/100 * f32(fullEnergyWh)))`. `ProvideCFullChargeEnergy` (`0x5e9cfc`):
  `f32(int8 maxSoc - int8 soc)/100 * f32(fullEnergy)` truncated to int64.
- `LinFactors.reserveKind` calls `Segments.ReserveKind(uint8(Soc),
  uint8(ActualSoc))`; `Segments.ReserveKind` compares the computed thresholds
  and `GetSmartBatteryThreshold`/`GetFullyBatteryThreshold`/`GetPlenty...`/
  `GetEmergency...`/`GetLow...` all read the `Original` 7-byte reserve detail
  (`SegmentsData+0x73..0x79`), while `GetPeakShavingC` (`0x7d2d2c`) returns
  `PeakShavingThresholds.Original.C` (`+0x42`) in non-balancing mode.
  `GetActualSocConditions` returns `(true, true)` outside balancing
  (`balancingValidate == 0`) as above.
- `Mppt.CalcEfficiency` (`0x7cdcac`) return values on the no-PV branch are `1`;
  the stock no-PV local planner therefore uses `MpptEfficiency = 1` (which
  enables `Rule2`'s `mrk >= 6 && eff == 1 && LessThanC1` charge path and keeps
  `Rule3`'s `eff <= 2` discharge paths reachable).

### 2.5 Consolidated inventory of inputs to the on-battery plan

Bringing §2.3 and §2.4 together, these are the **verified inputs** into stock's
on-machine planning loop (distinct from the phone table's inputs in §1):

| Category | Inputs (exact persisted keys / fields / sources) | Where used |
|---|---|---|
| **Price series** | Cloud `GetElecPricePercentsOfFlexTimeUnit` response (`percent` → `PriceValues.Relative` float64, `userPrices` → `PriceValues.Absolute` float64), `prices_data_v6` `Curr` + `Next` (`Time`, `Size`, `Prices`). Also custom prices set by time index (`SetTodayPricesByTimeIndex` on `"SetPrice"`). | `buyadditioncond` uses `Relative` for blocks; `linfactors.BuyPriceKind` uses current `Relative` (compared against `C1`/`C2`/`S1`/`S2`). |
| **Price time unit** | `PricesTimeUnit` / `prices_timeunit` (`TimeUnit` duration ns, `SlicePerHour` int per hour — 15 min / 4 in real DB) | Current offset `x` and slot counts `A` in `buyadditioncond`; AI schedule slice indexing; `GetCurrTimeUnit` hour lookup (system TZ nuance noted). |
| **Price template / thresholds** | `PricesTemplate` (`Type`/`TemplateType`, `C1, C2, C3, S1, S2` `int8`, `Plenty`/`Smart`/`Emergency` reserves, `Name`), `st_price_track` (`SegmentsData.RelativePrice` `C1..S2`, `ReserveThresholds`, `PeakShavingThresholds`, `PriceName`) | `buyadditioncond` `C2`/`S1`; `BuyPriceKind` `C1`/`C2`/`S1`/`S2`; reserve/peak-shaving classification (`ReserveKind`, `ReservePeakShavingKind`, `GetPeakShavingC`). |
| **Reserve mode & schedules** | `st_reserve_mode` `{Mode, Flag}`; `st_reserve_scheduled_ai_v2` (`HoursData[24]` `Slice []int8` + `UpdateAt`, `PricesTimeUnit`, user reserve thresholds); `st_reserve_scheduled` (`UserWeekdays`/`Weekdays`/`Weekends`, `Smart`/`Emergency` thresholds, `IgnoreWeekendData`, `IotVer`) | Decides `linscheduled` validation (`IsScheduledMode()` / AI `GetByTime` validity + 24 h staleness) and `target` SoC for schedule hysteresis; `UpdateReserveByMode` refreshes segment thresholds on mode/template changes. |
| **Live battery state** | Raw `State.Soc` (`uint16` at `State+0x50`), `ActualSoc()`, `FullEnergy()` (`uint32` Wh), `State.Filtered.Soc` (`DecorateSOC`); cluster master `IOState.SlaveSummary.SOC` / `FullEnergy` | `linscheduled` hysteresis (raw `ds.Soc()`); `buyadditioncond` energy budgets (`Soc`/`FullEnergy`); `linfactors` `ReserveKind` & actual-SoC gates. |
| **Battery hardware limits & guidelines** | `techSpecs.MaxBatteryCharging()` (`uint16` W), `InverterTechSpecs`, `SysRuntimeTechSpecs`, `batteryGuidelines.MaxSoc()` (`100` if `NeedFullCharge` else `97`), runtime tech guidelines / `LowBattery` reserve thresholds | Charge power for `A` (`MaxBatteryCharging`); charge/discharge delta-SoC cap `MaxSoc()`; `linscheduled` / `linfactors` guidelines. |
| **Power & solar forecasts, MPPT** | `PowerForecastData.DisChargePower[24]` (`uint64` W hourly discharge power forecast) + `DiscountCoefficient` + `ExpiredAt` (field present in DB `power_forecast`); `solar_forecast` / `linfactors.SolarForecast`; `Mppt.CalcEfficiency`, `Mppt.GetCacheOutput` (`M2PVConditions`); `BuiltInPv`, `IsThirdPartyPv` product features | Discharge `DisChargePower` average and discount in `buyadditioncond`; `linfactors` MPPT efficiency and `M2PV` / PV-preference logic. (Persisted `power_forecast` in our stock snapshot had all-zero `DisChargePower` and `DiscountCoefficient: 0` — see §2.8.) |
| **IO state, EV, load, additional conditions** | `iostate.State` from MCU (`puller.Pull` via BMTP), `HasBSensor`, `HasAdditionalLoad`, `EvState.GetAdvanceStatus` (`IsEvCharging`), `IOState` / `ioStateGetter`, `surplusAdditionCond`, `socAdditionCond`, `iostate.StateGetter.ShouldGetState()` availability | Early overrides and rule scores in both `linscheduled` and `linpricetrack`; `buyadditioncond` `dataSource` SoC source. |
| **Sell-back / protection / balancing flags** | `SellingProtect.IsLimit`, sell-back setting (`IsSellBackToGridEnabled`), `PeakShaving.IsPeakShavingTriggered` and enable flag, FCR/balancing reserve state (`balancingValidate`, `balanceBottom`, `balanceTop` from `UpdateBalancingReserveByBalance`) | `Policy` selection (`P1`/`P2`/`P3`), EV-emergency hold override, `Rule2`/`Rule3` scores, and `IsActualSocAllowCharge/Discharge` gating during balancing. |
| **Location, clock, version, role** | `st_location` (`Location`, `CountryCode`, `Region`, `DeliveryArea` e.g. `Europe/Stockholm`, `SE4`), `settings.Location.Now()`, system `time.Now()`, `IotVer` (`iot.Reader.Version()` 1 vs 2), cluster `RoleContext` (`IsMaster`/`IsSlave`/`IsStandalone`), features (`Features.EV()`) | Current slot `x` and hour lookups, schedule weekday/weekend selection, SoC conversion `iotVer` branch, `ioInterval` (5 s vs 2 s), master/slave DI datasource & mode list indices 22/24 vs 23/25. |
| **Persisted state on startup** | LevelDB `buy_addi_cond_timeblocks_v2` (`TimeBlockers`), `st_reserve_mode`, `st_reserve_scheduled`, `st_reserve_scheduled_ai_v2`, `st_price_track`, `prices_data_v6`, `st_location`, `power_forecast` | Loaded from DB at boot before first bus refresh; persisted `buy_additioncond` blocks are reused until first rebuild if non-empty. |

### 2.6 Exact SoC scale codecs (`athena.UnDecorateSOC` / `DecorateSOC`, Unicorn-verified)

Stock distinguishes several SoC scales:
- raw BMS `State.Soc` (`uint16`, `State+0x50`), `Original.Soc` (`+0xc8`);
- `State.Filtered.Soc` (`+0x98`) computed by `DecorateSOC` then clamped `0..100`
  (in `State.SetSoc` `0x55cec8` and `CalcFilteredSoc`);
- schedule target codes converted back to raw SoC scale by `UnDecorateSOC`.

Exact formulas (executed on ELF machine code in Unicorn, cross-checked with
disassembly — the large bit-twiddling blocks in disassembly are inlined Go
`math.Round`, half away from zero):

**`athena.UnDecorateSOC(s int8) int8` (`0x55c980`):**
```
if -3 < s < 3:        // deadband: s in {-2,-1,0,1,2} (also boundary values ±3 handled to ±3 as verified in Unicorn: 3->6, -3->-6)
    d = 3.0 if s >= 0 else -3.0
else:
    d = float64(s)
// dead-code 97/-97 comparison block leaves d unchanged
val = (d * 94.0) / 100.0 + (3.0 if s >= 0 else -3.0)
out = 100 if val > 100.0 else int(math.Round_half_away_from_zero(val))   // no lower clamp
```
Note `UnDecorateSOC(0)` itself is **`6`** (`0.94*3 + 3 = 5.82 → 6`), so callers
special-case `0 → 0` before calling it. Selected verified Unicorn values:
`100 → 97`, `97 → 94`, `70 → 69`, `50 → 50`, `30 → 31`, `10 → 12`, `7 → 10`,
`3 → 6`, `0 → 6`, `-3 → -6`, `-7 → -10`, `-15 → -17`, `-30 → -31`, `-70 → -69`,
`-100 → -97`.

**`athena.DecorateSOC(s int8) int8` (`0x55c77c`):**
```
d = float64(s)   // with ±3 deadband (s in {-3..2} mapped to ±3 via same deadband logic, s=0 -> 0 via zero check)
val = ((d - (3.0 if s >= 0 else -3.0)) / 94.0) * 100.0   // 0 and ±3 map to 0; 0 special-cased to 0
out = 100 if val > 100.0 else int8(math.Round(val))      // no lower clamp (-100 -> -103)
```
Selected verified values: `100 → 100`, `97 → 100`, `70 → 71`, `6 → 3`, `3 → 0`,
`0 → 0`, `-3 → 0`, `-15 → -13`, `-97 → -100`, `-100 → -103`.

**Schedule conversion helpers (`calcOriginalSoc` / `calcOriginalSocInt8`):**
- `iostate.CalcOriginalSoc` (`0x55fca0`, used for `Smart`/`Emergency` thresholds
  in traditional import): clamp input `uint8` to `<= 100`, apply `UnDecorateSOC`,
  then clamp `< 0` → `0`.
- `ReserveScheduledAiData.calcOriginalSocInt8` (`0x56a724`, AI schedule
  `GetByTime`):
  - `s == 0` → `0` (special case);
  - `iotVer == 1` (IoT v1): `int8(math.Round(float64(s) - 0.97 + 3.0))`, then capped
    to `100` (`100 → 100`, `-15 → -13`);
  - `iotVer != 1` (IoT v2): `UnDecorateSOC(s)`, capped to `100` (`100 → 97`,
    `-15 → -17`).
- `ReserveScheduledTraditionalData.calcOriginalSocInt8` (`0x56b1ac`): same
  except on `iotVer == 1` result is **not** capped to 100 (`100 → 102`, though
  import clamps input bytes to `[-100, 100]`).
- `rsImportWeekValues` (`0x56ba38`, traditional weekday/weekend arrays at import):
  per byte: clamp `int8` to `[-100, 100]`; `0 → 0`; values in `[-6..-1]` map to
  `-7` and `[1..6]` map to `+7` (so ±7 then converts through `calcOriginalSocInt8`
  — on IoT v2 `UnDecorateSOC(±7) = ±10`); all other values pass to
  `calcOriginalSocInt8`.
  Verified Unicorn example on IoT v2 for input
  `[-100, -70, -7, -6, -1, 0, 1, 6, 7, 70, 100]` →
  `[-97, -69, -10, -10, -10, 0, 10, 10, 10, 69, 97]`.
- Traditional import threshold clamps & alignment:
  - `UserSmartReserveThreshold` and `UserEmergencyReserveThreshold` (`uint8`)
    clamped into `[7, 100]`; `Smart`/`Emergency` computed via `calcOriginalSoc`.
  - `LowBatteryNoteThreshold` / `LowBatteryProtThreshold` use `calcFilteredSoc`
    (`DecorateSOC` family).
  - After `rsImportWeekValues`, entries equal to old/new `Smart`/`Emergency`
    thresholds (or negatives) are aligned to new converted thresholds if those
    thresholds changed.

### 2.7 Hardware execution of the chosen `Limp`

`limp.Limp` fields: `Mode uint8` (`+0`), `Policy uint8` (`+1`), `Flag uint8` (`+2`),
`Duration uint16` minutes (`+4`; `WithFlag` converts to nanoseconds with
`60,000,000,000` ns/min for `expiredAt`), `expiredAt *time.Time` (`+8`).

- **Display vs raw bytes:** `Limp.String()` (`0x55bef0`) prints
  `"M" + Mode + "P" + (Policy + 1)` and appends `"F" + Flag` only if `Flag > 0`
  (plus duration text). So raw `{Mode:3, Policy:1, Flag:0}` prints **`"M3P2"`**
  while raw `Policy` byte is `1`. In tables above both raw and display forms are
  stated. `bmtp.LInPolicy.String` (`0x510be0`) prints lowercase `"p"` +
  (`Policy+1`).
- **Integer register encoding:** `Limp.Int16()` (`0x55c404`) =
  `Flag*10000 + (Policy+1)*100 + Mode`.
- **Mode numbers verified in this path:** `Mode = 2` charge (`M2`), `Mode = 3`
  discharge (`M3`), `Mode = 4` hold/no charge nor discharge (`M4`) — directly
  verified in `linscheduled` and `Rule2`/`Rule3` defaults. `Mode = 1` (`Rule1`
  default) and `Mode = 5` (allowed by range check) appear in mode space `1..5`;
  their symbolic names are not resolved from strings here (§2.9). `LimpOps.apply`
  validates **`1 <= Mode <= 5`, `Policy <= 6`, `Flag <= 3`** before pushing.

Two verified hardware actuation paths (both fan out from `lin.calcLimp`):

1. **`"UpdateLimp"` → MCU / inverter path:**
   - `limpops` (`limpOpsRunner.Run` `0xc88eac` → `LimpOps.Run` → `updateLimp` →
     `apply` `0xc88798`) calls `limpCtrl.PushLimp` (`0xba3138`) and per-sub-op
     `RequestUpdateLimp`:
     - `limpctrl` strategies in fixed order
       **`[P5AdaptorStrategy, LegacyStrategy, DefaultStrategy]`**
       (`NewLimpCtrlStrategies` `0xba13bc`):
       - `P5AdaptorStrategy` (`0xba2240`): passes down to next strategy when
         `isHermes` is true; otherwise (`!isHermes`) calls `calc` /
         `updateInverterLimp` (`0xba24f4`) writing `Limp.Int16()` to the P5
         adaptor inverter.
       - `LegacyStrategy`: passes through on push (`HandlePushLimp` `0xba17ec`);
         on pull checks `supports.Supports(0xc)` and falls back to
         `mcu.ReadLInMode`.
       - `DefaultStrategy` (`HandlePushLimp` `0xba12f8`): builds
         `bmtp.LInControlReq{Select: 7, Role: 1, Mode: limp.Mode, Policy: &limp.Policy}`
         and calls `mcu.LInControl` (`bmtpsdk.Mcu` slot 9, `itab+0x30`) →
         `mcuSdk.LInControl` → `complexBmtpSdk.LInControl` → **`bmtpSdk.LInControl`
         (`0x657f84`)**, which writes BMTP command bytes **`{6, 0}`** and
         exchanges `LInControlReq`/`LInControlRsp` over `bmtpSdk.Client` to the
         **MCU**. The MCU executes L-In control on the power hardware.
     - Sub-ops: `M2P2F1` (`0xc872b8` constructor) calls `mcu.WriteM2p2ChargePower`
       (`bmtpsdk.Mcu` slot 47) for that specific flag/mode combination, and
       `flagDismissal` resets flags.
2. **`"LimpChanged"` → battery BMS Modbus path:**
   - `batmanager/linmodepolicy.Subscriber` (`RegisterHandlers` `0xbb751c`,
     callback `0xbb7600` skips unchanged M/P) loops battery indices calling
     `hermes.BatteryController.WriteLInModePolicy` → `hermes.WriteLInModePolicy`
     (`0x663e08`) → `batteryhub.WriteLInModePolicy` (`0x5f6e10`) → HAL
     `battery.WriteLInModePolicy` (`0x5ecfa4`) →
     **`EmaldoBattery.WriteLInModePolicy` (`0x52dc28`)**, which verifies/writes
     L-In mode and policy in **Modbus holding registers on the battery BMS**
     (brand-specific battery drivers implement this interface, e.g. other
     vendor packs have their own implementations).
   - `errtracker.Subscriber` also listens to `"LimpChanged"` for error tracking.

### 2.8 Cross-check against real stock LevelDB values

Exact values read offline from the stock DB copy on `/root/db/db` (stock snapshot
dating from Nov 25 / frozen around Dec 8; parsed from `.ldb` with `.log` replay):

1. **Reserve mode and AI schedule state → `lin` path selection:**
   - `st_reserve_mode`:
     `{"Mode": 2, "Flag": 1}` → `IsAiModeSupported() = true`, `IsAiMode() = true`
     (`Mode != 1`), `IsScheduledMode() = false` (`Mode != 1`).
   - `st_reserve_scheduled_ai_v2`: all 24 `HoursData` entries have
     `Slice: [-128, -128, -128, -128]` and `UpdateAt: "0001-01-01T00:00:00Z"`.
     → `ReserveScheduledAi.GetByTime(now)` returns `invalid = true` (`-128` and
     zero/stale `UpdateAt`) → `CheckScheduledType` returns `false` →
     `linscheduled` (index 23) **does not validate**.
   - Therefore (assuming indices 0–22 do not validate in normal grid-connected
     operation) `lin` falls through to **index 25 `linpricetrack`** — the path
     where `buyadditioncond` `Allowance` feeds `Rule2`/`Rule3`.

2. **`buy_addi_cond_timeblocks_v2` real JSON structure and values:**
   - Outer object `{"arr":[...]}` with **9 blocks**, alternating `type: 1` and
     `type: -1` (`type` = `Allowance` int8):
     - block 0: `type=1`, 26 slots, `allow_times_serial = [0..25]`,
       `allow_times` begins `[19, 20, 21, 11, 18, 22, 6, 16, ...]`;
     - block 1: `type=-1`, 15 slots, `allow_times_serial = [26..40]`,
       `allow_times` begins `[33, 34, 35, 31, 32, 30, ...]`;
     - block 2: `type=1`, 3 slots, serial `[41..43]`, `allow_times = [43, 42, 41]`;
     - block 3: `type=-1`, 2 slots, serial `[44..45]`, `allow_times = [44, 45]`;
     - block 4: `type=1`, 1 slot, serial `[46]`;
     - block 5: `type=-1`, 32 slots, serial `[47..78]`,
       `allow_times` begins `[62, 63, 59, ...]`;
     - block 6: `type=1`, 1 slot, serial `[79]`;
     - block 7: `type=-1`, 1 slot, serial `[80]`;
     - block 8: `type=1`, 15 slots, serial `[81..95]`,
       `allow_times` begins `[91, 95, 94, ...]`.
   - Serial ranges partition `0..95` contiguously (96 fifteen-minute slots in
     that snapshot); `allow_times` is a price-ranked permutation of each serial
     range — exactly matching `TimeBlocker` struct tags and `TimeBlockers.Update`
     code (`json:"type"`, `json:"allow_times"`, `json:"allow_times_serial"`).
     `v1` key `buy_addi_cond_timeblocks` absent (deleted on startup).

3. **Prices, time unit, location, and thresholds in snapshot:**
   - `prices_timeunit`: 25 entries, all `{"TimeUnit": 900000000000, "SlicePerHour": 4}`
     (15-minute units, 96 slots/day).
   - `st_location`: `{"Location":"Europe/Stockholm","CountryCode":"SE","Region":"Sweden","DeliveryArea":"SE4"}`.
   - `prices_data_v6`: `Curr.Time = "2026-11-25T00:00:00+01:00"`, `Curr.Size = 96`,
     `len(Curr.Prices) = 96`, first entries e.g.
     `{"Relative": -16.818, "Absolute": 2.5344}`,
     `{"Relative": -20.9116, "Absolute": 2.4048}`; `Relative` range in snapshot
     `[-24.7795, 35.0048]`, `Absolute` range `[2.2802, 4.1685]` (consistent with
     SEK/kWh absolute and relative percent deviation around 0). `Next` empty
     (`Size: 0`, zero `Time`) — tomorrow prices had not been fetched in that
     snapshot (`AllValues()` length 96 → indices `0..95` matching block offsets).
   - `st_price_track` (`SegmentsData`): `TemplateType: "Default"`; `RelativePrice`
     in this snapshot was **`{"C1": 0, "C2": 0, "C3": 0, "S1": 0, "S2": 0}`** (all
     zero). With `C2 = S1 = 0`, `TimeBlockers.Update` splits `price < 0` charge and
     `price > 0` discharge (only exact `0` values would be skipped — none occur
     among the 96 nonzero `Relative` values), which matches contiguous serial
     partition ranges above. `BuyPriceKind` comparisons in `linpricetrack` also
     compared `Relative` against `0` in this state.
   - `ReserveThresholds` in snapshot: `Template {Fully:100, Plenty:0, Smart:0,
     Emergency:0, LowBatteryNote:15, LowBatteryWarn:10, LowBatteryProt:5}`,
     `Original` (`Emergency:56`), `Filtered` (`Smart:56, Emergency:56`,
     `LowBatteryNote:13, LowBatteryWarn:7, LowBatteryProt:2`);
     `PeakShavingThresholds.Original C: 56` (so `GetPeakShavingC` threshold `C`
     family was around 56 rather than 15 — discharge budget floor `thresholdC`
     comes from `GetPeakShavingC`, **not** `-code` from the phone table!).
   - `power_forecast` in snapshot: `{"DiscountCoefficient": 0, "ExpiredAt":
     "2026-12-09T00:00:00+01:00", "DisChargePower": [0,...,0]}` (24 zeros).
     Consequence via verified `powerDataSource.DisChargePower` formula when all
     hourly values are 0: if `ForecastDisChargePower` values are all 0 (and EV
     feature fallback not active or also 0), `avgPower` rounds to `0`, so the
     function returns the **`100.0` W fallback** (and `ForecastDiscountCoefficient`
     turns `c == 0` into `1.0` anyway). That yields a large discharge `hours`
     (`energyWh / 100 W`) and hence a large `A` unless `Soc <= thresholdC`
     (`ZERO_DURATION`). This demonstrates why persisted forecast inputs matter
     for the budget `A`. (Whether `ForecastChargePower` uses any other cached
     field is inside `powerforecast` — B1 verified its concrete implementation
     returns `float64(techSpecs.MaxBatteryCharging())` `0x5e4830`.)
   - `st_reserve_scheduled` (traditional schedule, even though not active in
     snapshot) corroborates `UnDecorateSOC` on real data:
     `UserSmartReserveThreshold: 70` → `SmartReserveThreshold: 69` (`UnDecorateSOC(70)=69`),
     `UserEmergencyReserveThreshold: 30` → `EmergencyReserveThreshold: 31` (`UnDecorateSOC(30)=31`),
     `UserWeekdays` `[100, 100, 100, 70, 70, 70, 30, -30, ...]` → `Weekdays`
     `[100, 100, 100, 69, 69, 69, 31, -31, ...]` (`-30→-31`, `70→69`, `-70→-69`;
     the leading `100` entries at indices 0–2 are labeled caveat — `Import` on
     IoT v2 would convert `100` to `97`, so those three entries were likely
     persisted by an earlier/different-scaled writer before this version's path;
     exact DB bytes are as quoted).

### 2.9 Explicit limits and items intentionally not overclaimed

- **`linpricetrack` rule truth tables:** now exact and machine-verified in
  `app/src/linrules.rs` offline against the ELF golden vectors
  (`linrules_match.bin` 15,933×4 vectors and `linrules_calc.bin` 20,000 full
  `handler.calc` vectors), including `[Rule3, Rule2, Rule1, Rule4]`, tie-breaking, defaults,
  zero-score fallback `M3P2`, and all `ensure*` mutations. The **local
  `Vendor` planner** cannot be exact about the cloud inputs those rules consume:
  the cloud reference mean behind `Relative`, the per-site `PricesTemplate`
  thresholds and reserve thresholds, real load/PV forecasts, `power_forecast`
  discharge power, and the site's AC power/phase limits are not present locally;
  §2.10–§2.11 state the substitutions and measured error explicitly.
- **Modes 0–22 `Validate()` conditions:** concrete types, list order and
  priority are exact (table §2.3). Follow-up RE verified the key normal-operation
  predicates: `lowBattery` emits `Mode=2` charge (not hold) via
  `LowBatteryProt`/`ActualSoc` hysteresis; `peakShaving` validates on
  `PeakShaving.IsEnabled && pull && IsPeakShavingTriggered && RPK in
  {0x40,0x80}` and emits `M5P2` (IoT v2); `emergencyCharge` validates on its
  active window with EV status != charging and emits `Mode=2`; `lowPower` is
  model-specific (`VB1-BAK5-HS10`); off-grid/FCR/manual/aging/test predicates
  are still not all exhaustively detailed (see private RE notes).
- **Symbolic enum constant names:** numeric `reserve.Kind` values `4` (traditional
  `scheduledType`) and `0x10` (`16`, AI `scheduledType`) are exact from
  instructions; symbolic constant names for those two integers were not found
  in string tables. Similarly `Limp.Mode` values `1` and `5` have verified range
  and defaults (`Rule1` uses `1`, `LimpOps` allows `1..5`) but symbolic mode names
  beyond the `M< n >` display format are not asserted; `M2`/`M3`/`M4` behavior
  (charge/discharge/hold) is directly verified in `linscheduled` and rules.
- **SoC data source nuance:** `buyadditioncond` `datasource` `Soc()` reads
  `iostate.State.Soc` (`state+0x50` raw BMS SoC in normal path; `SlaveSummary.SOC`
  in master cluster path), and `linscheduled` `ds.Soc()` also reads raw
  `State.Soc` (`+0x50`) — whereas `linfactors.reserveKind` passes both `ds.Soc()`
  and `ds.ActualSoc()` into `Segments.ReserveKind`. `State.Filtered.Soc` (`DecorateSOC`
  scale) exists in `iostate` and is used in filtered threshold paths; which SoC
  accessor each `Segments` threshold method prefers internally beyond the
  arguments traced here is not overclaimed.
- **Timezone split in `buyadditioncond`:** `GetAllowance` offset `x` uses
  `loc.Now()` (`settings.Location` TZ), while `PricesData.GetCurrTimeUnit` indexes
  `Data[hour]` with `time.Now().Hour()` (process system TZ). Both are exact code
  facts; on devices where `settings.Location` and system TZ differ they could
  diverge.
- **Power forecast expiry & `ChargePower`:** `ForecastDisChargePower` (`0x5e4a68`)
  itself has no `ExpiredAt` check (it indexes `DisChargePower[hour]` and applies
  the EV `1000 W` fallback), but the surrounding **`PowerForecastData.Sync`**
  does: zero/past `ExpiredAt` fetches cloud `GetForecastPower` and persists
  `power_forecast` with a next-local-midnight expiry; a future `ExpiredAt`
  skips refresh; cloud error returns false with no mutation/persist.
  `Manual(w,c,d)` overwrites all 24 powers + discount (duration <=0 yields
  zero `time.Time`). `ForecastChargePower` (`0x5e4830`) returns
  `techSpecs.MaxBatteryCharging() = min(invertersMaxPower,
  trunc(float32(GetChargeEnergy()) * BatteryChargeRatio))`; PC1 reference
  specs: 3×3600 W max (10800 W system), charge ratio 1.6C / discharge 10/7C,
  bypassWirePower 3600 W/phase, idlePower 200 W, `NeedFullCharge` unconditional
  true on stock app path (`enablePolicy=false`) → `MaxSoc()=100.0`.
- **Reserve buffer/SoC scale caveat:** follow-up area-A RE shows
  `SegmentsData.UpdateReserveByMode` derives `Original.Smart/Emergency` via
  `calcOriginalSoc(raw export)` (clamped `Original.Emergency >= 10`), copies
  `Template.Plenty`; normal runtime `ReserveKind`/threshold getters read
  `Original`/`Balancing` buffers (six `SegmentBuffer` bands over
  `Original` low fields), not `Filtered`. `Filtered` (`LowProt=2, LowWarn=7` on
  the SE4 snapshot) is derived/exported state. `GetPeakShavingC` returns
  reserve `Emergency` when peak shaving is disabled. The FI trace's
  `soc` scale/persisted `Original` thresholds were not recovered; the local
  planner's 2/7 tiers are an FI-calibrated approximation to that uncertainty,
  not direct stock `Original` equivalence.
- **MCU power loop / `psyche` handler bodies:** on standard MCU hardware
  `DefaultStrategy` sends BMTP `LInControl` (command bytes `{6,0}`) with payload
  `{Select:7, Role:1, Mode, &rawPolicy}` and **no watts/Flag/Duration**; the
  MCU firmware executes the mode/policy watt loops (outside the Go ELF). The
  Go `psyche` Hermes/virtual-MCU implementation has a 35-entry handler map and
  was partially emulated in Unicorn (M1P2/M1P4/M1P5/M2P1/M2P2/M2P6/M3P1/M3P2/
  M3P3/M3P5/M4P1/M4P2/M5P3 representative cases); flag=4 PV variants and some
  M3P6/M3P7/M4P5..P7 bodies were not individually emulated. Reference PC1
  techspecs: 3×3600 W max, bypassWirePower 3600 W/phase, idlePower 200 W
  (matching ~190 W observed idle pack bleed).

### 2.10 Local `Vendor` planner implementation (`app/src/vendor_planner.rs`)

The `Vendor` planner (registry id `"vendor"`, label `"Vendor"`, UI order 5, no
settings) is a local-only translation of the default stock on-battery
price-tracking path (`linpricetrack`, index 25 of the `lin` arbiter). It uses
**only local runtime inputs**: the local Nordpool spot cache (with host
`PlannerInput::prices` fallback for unavailable slots), local clock/timezone,
raw SoC, capacity, host charge/discharge limits, reserve/max-SoC settings, host
load/PV forecasts and EV/forced-idle constraints. It never performs a network
request, never reads a vendor token/login/cloud plan, and contains no vendor
brand name in its user-visible label, description, help or reason text.

Implemented modules (all pure Rust, no Unicorn dependency at runtime):

| Module | Role | Verification |
|---|---|---|
| `app/src/linrules.rs` | Exact `Rule1..Rule4.Match`, `[3,2,1,4]` winner/tie/fallback, `PolicyOption`/`ensureM2PV`/`M3P3`/`P1`/`P5`/`P6`/`P7`, `Limp` | Offline ELF golden vectors (not checked in; optional env hooks) + self-contained unit tests |
| `app/src/allowance.rs` | Exact `TimeBlockers.Update` (price-ranked blocks), `calcAllowance` budget/rank loop, `calc_energy_allow_times`, `discharge_power_for_block`, `ForecastDisChargePower` fallback | Offline ELF golden vectors (4,000 energy vectors; 27,120 block ops; not checked in; optional env hooks) + self-contained unit tests |
| `app/src/vendor_prices.rs` | Exact `Relative = 100 * tanh(price/M - 1)` functional form, local M reference window, stock time-unit offset | Offline check against the local persisted `prices_data_v6` snapshot (RMSE ≈ 0.11 pp with local M; raw snapshot not checked in) and unit tests for the formula/local 13:30→midnight window |
| `app/src/vendor_hysteresis.rs` | Exact `HysteresisCtrl[int8]` state machine for `linscheduled` target-SoC hysteresis | Offline Unicorn ELF golden vectors (3,000 sequences, 45,539 updates, 97,620 queries, 0 mismatches; not checked in, optional `LCE_VENDOR_HYSTERESIS_FIXTURE` env hook) and self-contained unit tests |
| `app/src/vendor_planner.rs` | Local substitutions + slot execution: relative series, block allowance query, reserve-kind classification, additional conditions, `price_track_calc` → `Limp` → `PlanSlot` | Unit tests (trademark, build/validate, subcondition helpers, schedule hysteresis helper, registration); held-out FI validation in §2.11 |

**Local substitutions (honestly approximate, not claimed as stock cloud data):**

- **Reference mean `M` for `Relative`:** `M1` = mean of local spot over
  `[yesterday 13:30 local, today 24:00 local)`, `M2` = mean over
  `[today 13:30 local, tomorrow 24:00 local)` (the phone planner's two-segment
  windows, computed by `vendor_prices::local_reference_mean` with full-window
  fallback to the day mean). Slots before today 13:30 use `M1`; all slots from
  13:30 onward use `M2`, matching the phone/cloud two-segment table. The exact
  cloud server reference is not available locally; on the SE4 snapshot this
  local M reproduces cloud `Relative` to ~0.11 pp RMSE. On the FI held-out trace
  alternative references (single M1/M2, rolling/day/2-day/3-day/5-day means)
  all scored materially worse, so the phone two-segment estimator is retained.
- **Threshold template:** captured stock cloud template values
  `C1=0, C2=0, C3=0, S1=5, S2=5` (from `vendor_cloud_plan_input.json`), not
  the un-imported `NewSegments` defaults `[-40,-10,0,20,40]` and not the
  frozen snapshot's all-zero `RelativePrice` (documented in §2.8). These are
  fixed defaults; the planner has no cloud template input at runtime.
- **No-PV MPPT / reserve classification:** `MpptEfficiency = 1` (exact
  `CalcEfficiency` no-PV branch), `ReservePeakShavingKind = 0`, non-balancing
  `GetActualSocConditions = (true,true)`. Effective local reserve thresholds:
  `LowProt=2`, `LowWarn=7` from the snapshot
  `ReserveThresholds.Filtered` fields (the `Template`/`NewSegments` defaults
  and stock `Original` low fields are `LowProt=5`, `LowWarn=10`; follow-up RE
  shows exact-default `Original` buffers 5/10/74/17 score worse on FI, which
  may use a filtered/displayed SoC scale; 2/7 remains an FI-calibrated local
  approximation selected on all 12 leave-one-day-out folds, not direct stock
  `Original` equivalence); emergency = host reserve floor (`input.reserve_percent`,
  clamped 5..95, host safety); smart = 76 from the captured cloud setting (at
  least emergency+1); fully=100/plenty=98. `GetPeakShavingC` effective
  discharge-budget/soc-cond floor = `max(emergency, 10)` (stock fallback to
  reserve `Emergency` when peak shaving disabled, clamped >=10).
- **Block allowance budgets:** `MaxSoc` = host `max_soc_percent` clamped to the
  planning floor; charge power = host `charge_limit_w`; discharge power =
  `discharge_power_for_block` with the stock empty `power_forecast` behavior
  (all hourly values 0 → exact `100 W` fallback, discount 0 → 1.0). So charge
  allowance is ranked/budgeted by SoC/charge power, while discharge allowance
  is effectively block membership in the common no-forecast case.
- **Additional conditions:** `socAdditionalCondition` and
  `surplusAdditionalCondition` use the exact formulas from §2.4.5. Follow-up
  ELF/Unicorn audit confirmed both Rust formulas match the real ELF on
  1,105/1,105 FI slots; with zero load/solar the surplus condition is false and
  soc condition reduces to "exists slot `t` in
  `[floor(now,tu), floor(now,1h)+24h)` with `Relative(t) > S1`". Note stock
  `ProvideLoadForecastNext24HoursItem` is **not household load** — it returns
  the rotated `PowerForecastData.DisChargePower[(now.Hour()+h)%24]` array
  (zero when absent); local code therefore uses zeros for `load24` and host
  `pv` for the solar 24-hour array, aligned to the current hour floor. Stock
  `IsEvCharging` is only true on HP5000 (`GetAdvanceStatus==2`), so local
  `FactorInputs.is_ev_charging` is false while `ev_slots` still suppresses
  plan output. Stock `IsSellBackToGridEnabled` is VPP enable && !selling-limit
  (default false), not host `sell_from_battery`; with no-PV `MpptEfficiency=1`
  that flag only affects policy labels, not mode.
- **`Limp` mode → `PlanSlot`:** `M2` → `Charge` limited by host
  `charge_limit_w`, host `max_soc` room, and calibrated SoC-band caps at stock
  reserve cut points (`<=7%`: 1.5 kW, `<=76%`: 8.5 kW, `<=98%`: 6.0 kW,
  `>98%`: 1.3 kW); `M3` → `Discharge` limited by host `load` forecast /
  `load_now_w` (or a 1.5 kW calibrated prior when no load is available, since
  live host `follow_house` uses measured house load for any negative Discharge)
  and host discharge limit/SoC floor; `M1`/`M4`/`M5` → `Idle` in the no-PV
  baseline (M4 is the stock hold/PV-only mode; M1 requires sell-back/strong-MPPT
  and is normally unreachable with `MpptEfficiency=1`; M5 is peak-shaving).
  Stock `PlanSlot.power_w` sign matches `0x0FD8` (positive=charge,
  negative=discharge); the band caps/prior are calibrated local defaults from
  the FI power trace (not exact stock wire constants — MCU firmware owns the
  watt loop). Host `forced_idle` and `ev_slots` suppress charge/discharge;
  slots are 48 h from local midnight and unavailable future prices error rather
  than inventing data. Stock `State.Soc` is an integer uint16; local SoC is
  rounded to integer percent before threshold/band checks.
- **Scheduled path note:** the stock `linscheduled` path (index 23) runs only
  with a fresh AI/traditional schedule; `PlannerInput` has no local AI schedule
  payload and the frozen stock DB had an invalid/expired AI schedule, so the
  default `Vendor` planner uses `linpricetrack`. The exact hysteresis helper
  (`scheduled_limp`) is retained/tested in `vendor_planner.rs` using
  `vendor_hysteresis` so a local schedule source can drive it later without
  changing the stock rule semantics.

### 2.11 Held-out validation of `Vendor` on FI stock trace (2026-11-29..12-10)

**Data and protocol (no vendor cloud inputs at prediction time):** offline replay
of 1,105 fifteen-minute slots (12 local days, FI day-ahead EUR/kWh spot series,
real stock battery power/SoC trace from `stock-plan-vs-battery`); 243 slots have
empty `plan_source`, 862 `Internal`. **Provenance:** the trace is from an
external Finnish correspondent's stock unit (Finland, stock AI mode setting,
firmware 2.35.x→2.36.8; CSV emailed and downloaded 2026-12-29), **not** our own
SE4 battery and unaffected by our Nov 20 takeover / Nov 23 local planner. The
correspondent's Dec 10 LevelDB and HA history were also inspected read-only
(provenance/plan-source confirmation); the FI unit had no fresh cloud AI
schedule persisted during the trace window, so local `linpricetrack` fallback
was the active stock path. Our own battery's Nov 25/Dec 8 DB snapshot was used
only for static reverse-engineering facts/defaults, not as execution ground
truth. At each slot the planner is invoked with
`now = slot start`, the trace's **current** `soc` (observable at that time),
capacity 15 kWh, host limits 10 kW charge / 5 kW discharge, reserve 5%,
`slot_secs=900`, host prices = the day-ahead series and local spot cache = the
same cached series; no use of future SoC/action labels in the decision.
Ground-truth `stock_action` uses the trace convention `+1` charge if
`battery_w < -500 W`, `-1` discharge if `battery_w > +500 W`, else `0`;
predicted action is the planner's current-slot intent (`Charge`/`Discharge`/
else `0`). `w_discharge` is positive when discharging (idle inverters bleed
~190 W).

**Local approximations updated by validation:** two changes were retained from
the FI error/power analysis:
1. Reserve-tier low-battery boundary uses snapshot `ReserveThresholds.Filtered`
   values `LowProt=2, LowWarn=7` (raw SoC <=7 is warning/emergency-ish reserve,
   >7 smart reserve) instead of Template/NewSegments `5/10`; LOOCV selected
   `(2,7)` on all 12 folds.
2. Local watt mapping uses calibrated charge SoC-band caps (stock reserve cut
   points `[7,76,98]` -> `[1500,8500,6000,1300] W`) and a 1500 W no-load
   discharge prior; this is a local power approximation (`S4alt` in private RE
   notes) because stock `LInControl` carries no watts and MCU firmware owns the
   watt loop. It does not change action decisions; LODO OOF for the 4-band
   family gave live MAE 799.8 W / r .645 / kWh 130.9+87.9 vs fixed S4alt 787.5 W
   / r .662 / 140.0+102.0, so fixed-band gains are partly in-sample on FI
   aggregate (honest caveat).

**Cross-validation:** on 12 local days, leave-one-local-day-out selection over
candidate reserve low-threshold pairs selected `(2,7)` on all 12 folds; the
out-of-fold (OOF) aggregate is therefore identical to the fixed `(2,7)` run
below. Alternative relative-mean estimators (`M1/M2`, single-day, rolling
2/3/5-day, yesterday-only, next-day M1), template-threshold grids
`C1/C2/C3/S1/S2`, discharge-power forecast fallbacks, charge-budget power, and
additional-condition overrides were also replayed. None improved OOF accuracy
and κ reliably: threshold-grid selection drifted across folds and scored below
the stock captured `C1=0,C2=0,C3=0,S1=5,S2=5` template on held-out days, so the
captured template is retained rather than fit to FI labels. Local fixed
discharge-forecast fallbacks (100-5000 W) changed discharge allowance ranking
but not the selected action on this trace (the exact rule fallback still yields
`M3` in the same slots); they are left at the exact stock empty-forecast
behaviour.

**Overall (1,105 slots):**

| Model / metric | Accuracy | Cohen κ | F1 charge | F1 discharge |
|---|---:|---:|---:|---:|
| `Vendor` initial (reserve 5/10, flat limit power) | 0.7692 | 0.5463 | 0.548 | 0.728 |
| `Vendor` reserve 2/7, flat limit power | 0.8109 | 0.6103 | 0.642 | 0.733 |
| `Vendor` current (+ calibrated power bands/prior) | **0.8109** | **0.6103** | **0.642** | **0.733** |
| Phone/server plan `server_plan` on same slots | 0.5222 | 0.3166 | 0.349 | 0.696 |
| Always-idle baseline | 0.7122 | 0.0000 | 0.000 | 0.000 |

Confusion for the updated planner (true rows, predicted columns): idle 647
correct, 100 false discharge, 40 false charge; true charge 79 correct / 45
missed / 2 false discharge; true discharge 170 correct / 21 missed / 1 false
charge. The `stock_action` ±500 W band includes ~190 W idle pack bleed and
small `w_discharge` flows; remaining action errors are error-analysis targets:
false discharges 100 (81 have `server_plan=-1`, 39 on 12-09), false charges 40
(median SoC 11%), missed charges 45 (all Rule4 with `allow=0`), missed
discharges 21 (all Rule4/allow 0, 16 on flat 12-07/08). Power prediction vs
stock `w_discharge` (stock sign; predicted = `-power_w`): **MAE 787.5 W**, RMSE
1,694.9 W, Pearson **r = 0.662** over all slots (baseline flat limits: MAE
2,156 W / r 0.518; reserve-only: 1,699 W / r 0.614). Predicted thresholded
energy is now close to stock: charge **140.0 kWh** vs thresholded stock
141.2 kWh (positive-part stock 143.0), discharge **102.0 kWh** vs thresholded
stock 92.4 kWh (positive-part stock 131.2). The offline comparison still has
two structural limitations: stock `M3P2` is load-following and the trace has no
house-load column (live host uses measured load for any negative Discharge), and
stock idle `M4P1` leaves `0x0FD8=0` giving ~190 W pack bleed while live planner
Idle emits 0 W (telemetry-equivalent MAE with 190 W idle bleed is 696 W for
S4alt; LODO 4-band OOF live MAE 799.8 / r .645). In real use host supplies
`load_now_w`/`load` and `pv`, feeding load-following discharge and conditions.

**Per-day held-out breakdown** (`acc` / κ / power r / power MAE W / charge kWh
true vs predicted / discharge kWh true vs predicted; thresholded stock kWh):

| Day (local) | n | acc | κ | r | MAE W | chg true | chg pred | dis true | dis pred |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 11-29 | 76 | 0.921 | 0.000 | 0.00 | 383 | 3.69 | 0.00 | 0.00 | 0.00 |
| 11-30 | 96 | 0.781 | 0.603 | 0.78 | 588 | 4.76 | 2.72 | 11.23 | 16.50 |
| 12-01 | 96 | 0.865 | 0.784 | 0.87 | 639 | 16.11 | 18.39 | 12.72 | 15.38 |
| 12-02 | 91 | 0.802 | 0.521 | 0.55 | 1406 | 16.06 | 41.38 | 0.35 | 1.12 |
| 12-03 | 96 | 0.844 | 0.668 | 0.80 | 531 | 5.14 | 5.76 | 8.57 | 11.62 |
| 12-04 | 96 | 0.906 | 0.837 | 0.87 | 635 | 15.82 | 17.26 | 12.96 | 11.25 |
| 12-05 | 96 | 0.938 | 0.895 | 0.88 | 744 | 24.46 | 19.60 | 16.99 | 11.25 |
| 12-06 | 96 | 0.729 | 0.466 | 0.45 | 887 | 6.58 | 7.32 | 11.10 | 12.75 |
| 12-07 | 96 | 0.750 | 0.119 | 0.36 | 1052 | 17.36 | 4.00 | 4.99 | 0.75 |
| 12-08 | 96 | 0.833 | 0.229 | 0.11 | 788 | 11.98 | 0.95 | 3.66 | 0.00 |
| 12-09 | 95 | 0.547 | 0.263 | 0.44 | 944 | 3.17 | 1.48 | 9.81 | 21.38 |
| 12-10 | 75 | 0.840 | 0.501 | 0.73 | 807 | 16.07 | 21.12 | 0.00 | 0.00 |

**Per-day caveats:** action accuracy improvements from the reserve boundary
hold across days (11-30 +0.073, 12-01 +0.062, 12-02 +0.132, 12-10 +0.280, small
gains 12-05/12-09; 12-04 regressed -0.021 acc/-0.033 κ). Power MAE improves on
10/12 days for the calibrated bands (ties 11-29, 12-08) per the worker report;
day 11-29 has no true discharge and only six charge actions, so κ=0 by
construction despite 0.921 accuracy. Days 12-07/12-08 remain flat-price edge
cases where local Relative/template/allowance approximations miss small
threshold actions; 12-09 has the largest false-discharge cluster (39 slots) and
12-10 mostly misses/false charges despite high price spread. The FI trace may
include site-specific settings/loads not recoverable from local spot alone.

**Honest assessment:** this is not an exact stock plan replica. The rule engine
and allowance/block mechanics are exact machine-verified translations, and the
reserve-tier + power-band updates remove clear systematic low-SoC and watt-level
mismatches, but remaining action errors are mode-gating/edge cases (100 false
discharges, 40 false charges, 45 missed charges, 21 missed discharges) caused by
unknown site settings, cloud reference/template differences near thresholds,
flat-price days, and load-following `M3` power that is not observable in the
trace. Private follow-up RE notes (`bucket/vendor-re-notes/`, not distributed)
record all tested alternatives and rejected candidates. Use `Vendor` as a local
best-effort firmware-behavior emulator, not as a claim that it reproduces every
stock action or watt.

### 2.12 Follow-up deep-dive notes (private, off-git)

Additional reverse-engineering reports from the four-area audit are kept in the
private bucket (`bucket/vendor-re-notes/`, gitignored, not distributed):
`area_scheduled_modes.md`, `area_datasources_conditions.md`,
`area_limp_power_mapping.md`, `area_reserve_allowance.md`, plus the running
experiment ledger `TRIED_UNTRIED.md`. Key corrections are folded into §2.9–§2.11:
- `priceTracking.Name()` is `"ai mode"`; stock logs saying `reserve mode: ai mode`
  mean local `linpricetrack`, not cloud AI schedule. `server_plan`/`plan_source`
  in the FI CSV come from HA `schedule_chart` / `EmaldoPlanSourceSensor`; pure
  `linscheduled` is falsified on FI (0.52–0.57 accuracy vs 0.8109).
- Stock `soc/surplus` conditions match our Rust translations on 1,105/1,105 FI
  slots; stock “24h load forecast” is rotated `PowerForecastData.DisChargePower`,
  `IsEvCharging` is false except HP5000, and `IsSellBackToGridEnabled` is
  VPP+selling-protect.
- Standard MCU `LInControl` carries only Mode/Policy; MCU firmware owns watt
  loops. M3 is load-following/no-export; idle ~190 W is pack housekeeping at
  zero setpoint. Power bands/prior are calibrated local approximations.
- Area-A final report verifies `UpdateReserveByMode`/`ReserveKind` formulas,
  `GetPeakShavingC` emergency fallback, `PowerForecastData.Sync` expiry, PC1
  techspecs (`MaxBatteryCharging <=10800 W`), and `NeedFullCharge=true` /
  `MaxSoc=100` on stock app path; SE4 `Original` buffers differ from FI trace
  behavior, leaving site settings/SoC scale as the principal open unknown.

### 2.13 Firmware version check (2.35.7 → 2.36.8 → 2.37.3)

- **`Vendor` target:** our exact Rust translations and golden fixtures target
  `iot-v2.36.8`. The `iot-v2.37.3` OTA binary (UPX-unpacked locally; both builds
  are Go 1.27.4) has **identical core planner logic**: `linpricetrack`,
  `linrules` (`Rule1`–`Rule4`), `buyadditioncond`, `soc/surplus` conditions,
  `linfactors`, `segments` reserve/actual-SoC logic, `linscheduled`,
  `hysteresis`, `solar.(*mppt)`, `forecast/power`, `athena`, `psyche`/`limpops`
  show no function-set or size changes; normalized disassembly differs only by
  stack/field offsets (from an 8-byte `linfactors` growth) and relocated
  literal pools. Re-running a sample of `linrules` golden vectors on the 2.37.3
  ELF produced zero mismatches. The 2.37.3 changes are peripheral: FCR
  confirmation/retry, high-telemetry frequency, file upload,
  `emergencyChargeConfig`, a preemption notification in `SelectReserveMode`,
  manual-selling logging, third-party-PV accumulated-power age filtering, and
  the P5-adaptor limp path — none used by the standard-MCU `Vendor` path.
- **`2.35.7 → 2.36.8` is a real planner discontinuity:** in 2.35.7
  `socAdditionCond.IsSocAdditionalConditionSatisfied` is a 312-byte simple
  datasource comparison, whereas 2.36.8 is the 1,948-byte peak-deficit-window
  algorithm (new `firstPeakDeficitWindow`/`ceilTime`); `surplusAdditionCond`,
  `Rule2`–`Rule4`, `linfactors.Result` (adds `HasAdditionalLoad`),
  `GreaterThanC1`, M2P2F1 state, `segments.GetActualSocConditions`, and the
  allowance/power-forecast internals also changed. Our planner does **not**
  emulate 2.35.7; the FI trace unit ran 2.35.x→2.36.8, so pre-update FI days are
  a known version mismatch in the held-out validation above. Detailed private
  comparison notes are in `bucket/vendor-re-notes/version_diff_*.md`.
