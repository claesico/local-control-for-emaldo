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
| Where it is computed | On **the vendor cloud's backend servers** | **Locally on the battery gateway itself**, in the Go firmware (`bmt-go`, package `internal/prices/buyadditioncond` and related local schedule code) |
| What triggers computation | Server-side daily job around day-ahead price publication; result **cached server-side** and served to phone clients on request | Local price-data updates: vendor cloud pushes spot prices (`prices_data_v6`) to the gateway → firmware emits local `PricesUpdated` event → local planner recalculates time blocks (`buy_addi_cond_timeblocks_v2` in local LevelDB) and local schedules |
| What it outputs | Per-slot SoC target codes `hope_charge_discharges` (on the default `15`-minute table: `100`, `0`, `-15`) plus parallel metadata arrays (`plans`, `relative_price_norms`, `user_prices`, …) | Local `TimeBlocker` structures (`Allowance` charge/discharge permission, `AllowTimes` / `AllowTimesSerial` durations, `Reason` codes such as `NO_BLOCK`, `RANK_EXCLUDED`, `OFFSET_NOT_IN_BLOCK`, `ALLOW`) and downstream local schedule/override tables sent to the inverters |
| Inputs | Server-side regional spot price series, account/home/device identifiers, and internal planner parameters (`smart`, `s1`/`s2` settings family — phone default uses `smart = 0`) | Pushed spot prices **plus battery-local data**: measured SoC, battery reserve/settings, power limits, tech guidelines, reserve segments, PV/power forecast, IO state, local time unit, settings — see Section 2 (details pending full investigation) |
| Who uses it | **Displayed in the phone app** (bars and detail labels) | **Drives stock battery charge/discharge behavior** on the machine |
| Energy cycled (observed / simulated) | About **25 kWh/day charged and ~25 kWh/day discharged** on the reference ~15 kWh battery (~1.7 cycles/day equivalent) | Measured stock behavior cycled roughly **~12 kWh/day in and ~11 kWh/day out** in the observed window — about half the phone table's throughput |

**The phone plan never reaches the battery as an execution plan.**

- The phone app **only displays** this table. In the decompiled app (`r60.java`,
  `BmtDevice.java`, `impacts/a.java`, `impacts/b.java`, `impacts/c.java`), the app
  sends an HTTPS request for the table, receives `hope_charge_discharges` and
  companion arrays from the server, and renders them. It does **not** compute the
  table itself and does **not** forward `hope_charge_discharges` to the battery.
- The battery **is** sent electricity price data (`prices_data_v6`), **not** the
  phone's default `hope_charge_discharges` table. When prices arrive on the
  gateway, stock firmware recomputes its own local plan locally
  (`buyadditioncond` → `buy_addi_cond_timeblocks_v2`). This is why the phone table
  and stock battery execution diverge in both timing and daily energy volume.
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

> **Status: under investigation — intentionally left as a placeholder.**
>
> This section will be written once the disassembly and cross-checks of the local
> stock planner are complete and verified. It will not be filled with preliminary
> or unverified claims.
>
> Scope reserved for the completed investigation:
> - how pushed spot prices (`prices_data_v6` → `PricesUpdated`) and local settings
>   trigger local computation on the gateway (`internal/prices/buyadditioncond`,
>   `datasource`, `power`, `energycalculator`, `TimeBlockers`, and how this interacts
>   with local `athena` / `reserveScheduledAi` scheduling);
> - the complete, verified list of local inputs (SoC, capacity, reserve segments /
>   peak-shaving / `MaxSoc` guidelines, power limits, PV/power forecast, IO state,
>   price settings and time unit, location/timezone, cluster/master datasource);
> - exact algorithm and formulas producing `TimeBlocker` `Allowance` / `AllowTimes`
>   / `AllowTimesSerial` and `Reason` codes, cross-checked against real
>   `buy_addi_cond_timeblocks_v2` LevelDB records and logs;
> - how those local time blocks and schedules reach inverter actuation.
