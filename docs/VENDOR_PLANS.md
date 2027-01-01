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
  execution diverge in both timing and daily energy volume. (`themis` AI schedule
  pushes, cluster `[0x91,0xA0]` writes and E2E `0x1A` slot-table writes, when sent,
  all converge on one local AI schedule store covered in item 2 below and
  Section 2 — they are not the phone `v2-minute` display table.)
- **Important nuance — do not confuse three separate vendor channels:**
  1. The **phone default plan table** (`get-charging-discharging-plans-v2-minute`
     with `is_master` omitted or `false`): phone display only, never sent to the
     battery for execution.
  2. **AI schedule / SoC-target slot writes that *are* stored on the battery:**
     `themis` settings field `"reserve"` sub-field `a` (`ReserveAiScheduledSetting`
     `{srt, ert, ass, sdl, sd, ct}` JSON), cluster E2E `METHOD [0x91, 0xA0]`
     (`ClusterReserveAiScheduledReq`, binary) and user E2E `METHOD [0x1A, 0xA0]`
     (`ReserveAiScheduledReq`, binary — also called "override" tables when our
     driver or the phone app writes them). Despite the different transports and
     encodings, **all of these write the same `st_reserve_scheduled_ai_v2`
     `HoursData[24]` store** (read back by `0x1B` and cluster `[0x92,0xA0]`), set
     `st_reserve_mode` `Mode = 2`, and refresh `st_price_track` reserve
     thresholds. Each import **replaces all 24 local hours** (clock-indexed from
     local midnight: `sd[4*h+k]` = local hour `h` quarter `k` for 15-min units;
     `sdl` must be `96`, not 192). Slot byte `0x80` (`-128`) = no target / fall
     through to `linpricetrack`; **`0x00` (`0`) is a valid target `0` that holds
     (`Mode = 4`) in `linscheduled`**, not follow-smart. Note also that `cloudr`
     `set_reserve_setting` is a reserve-mode switch (FCR-guarded), **not** an `sd`
     schedule-table push. Our driver **passively records** some of these for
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
   - **Threshold origin (updated 2027-01-01 — cutoffs follow server template,
     NOT a fixed phone constant):** `-0.30` and `-0.25` match `c2/100` and `s1/100`
     of the vendor's server price template at the December observation time. The
     phone app (`b.java` lines 1858–1869) compares `rpn` against `c1/100`, `c2/100`,
     `c3/100` and `s1/100`, `s2/100`; on the `base` endpoint `c1 = -30` and `s1 = -25`
     were literally present in metadata in December. On `smart = 0` `v2-minute` and
     `v3` responses the metadata fields `c1..s2` are returned as `0`, but the
     server-side `hcd` computation used `-0.30` and `-0.25` in December (verified
     240/240; e.g. `-0.31` broke exactness on `rpn = -0.3098` slot 92).
   - **2027-01-01 live re-pull (cutoffs moved to `-0.10` / `0.0`):** after the
     battery `/bmt/get-default-price-percent/` template changed to
     `C1..S2 = [-10,-10,0,0,0]` on Dec 31 (`12:57–13:12 UTC`), fresh `2027-01-01`
     pulls (covering Jan 1–2) showed `smart = 0` `v2-minute` cutoffs at
     **`rpn <= -0.10` / `rpn > 0.0`** — **`192/192` `hcd` and `192/192` `plans`
     exact** (old `-0.30/-0.25` drops to `132/192` `hcd`, `170/192` `plans`), and
     `v3` hourly **`48/48` exact** with `-0.10/0.0` (vs `34/48` old). Exact
     feasible intervals: `r_c` in `[-0.100154, -0.098200]` (`-10` unique integer
     percent), `r_s` in `[-0.026410, +0.002500]` (contains `0.00`). Metadata
     `c1..s2` on `v2`/`v3` remained `[0,0,0,0,0]` (zeros again ≠ effective rule
     cutoffs). `base` (`smart = 76`) metadata moved to `[-10,-10,0,0,0]` (exactly
     matching battery `C1..S2`) with `epp` rule `lo = c2 = -10, hi = s1 = 0`
     matching `48/48`. Meanwhile `is_master: true` clustering still matched
     `rpn > 0.1 -> -18` at `192/192` — clustering cutoffs did NOT follow the
     template. Full cross-product analysis: `docs/VENDOR_PRICE_THRESHOLDS.md`.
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
  Re-verified unchanged on `2027-01-01` (`192/192` exact on `hcd_master`), even
  though default `smart = 0` cutoffs changed from `-0.30/-0.25` to `-0.10/0.0`
  the same day.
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

   plans_hat[i] = 2  if (rpn_hat[i] <= rc and p_next < p_i) else 0

   hcd_hat[i] = -15  if rpn_hat[i] > rs
                0    if plans_hat[i] == 2
                100  if rpn_hat[i] <= rc
                0    otherwise
   ```
   where `(rc, rs)` are the resolved `rpn` cutoffs from the `threshold_source`
   setting below (default follows cached server template `c2/100` and `s1/100`,
   falling back to `-0.30/-0.25` when no cached template exists). When fixed
   December reference cutoffs `rc = -0.30`, `rs = -0.25` are used, the golden
   reference-day fixture still reproduces `192/192` `hcd` exactly.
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
   - **Threshold source (`threshold_source`, default `"cached_template"`):**
     three user-selectable options, rendered as **radio buttons** in the web UI
     when `Phone` is selected:
     - `"cached_template"` (**Published by vendor (server template)** — default):
       reads `c2` and `s1` from the locally cached server price template file
       (`vendor_cloud_price_template.json` in the store dir, populated by the
       background `vendor_cloud` template fetcher — `Phone` itself makes **no**
       network calls and uses no tokens) and divides by `100` onto the `rpn`
       fraction scale (`rpn = Relative/100`, so percent cutoffs `-10/0` become
       `rpn <= -0.10` and `rpn > 0.0`). `c1`/`c2` and `s1`/`s2` are identical in
       all observed templates, so choosing `c2` and `s1` is not distinguishable
       from `c1`/`s2` yet. If no readable cached template exists (e.g. before
       first fetch or in driver role without cache), falls back to the manual
       cutoffs below — **`-30` / `-25` (`rpn -0.30 / -0.25`) by default**.
     - `"local_econ"` (**Calculated locally (optimal break-even + wear)**):
       computes break-even + battery-wear cutoffs from the `M2`-window slot
       prices and mean `m2`, round-trip efficiency (`round_trip_eff`, default
       `0.9`) and battery wear cost (`wear_eur_per_kwh`, default `0.013` EUR/kWh)
       using the exact same formula as `Vendor`'s `"local_econ"` mode
       (`20%` quantile charge ratio, discharge ratio = `r_c/eta + wear/m2`,
       mapped through `round(100*tanh(r - 1))`), then divides `C2`/`100` and
       `S1`/`100` onto `rpn`. Higher `wear_eur_per_kwh` raises the discharge
       cutoff `rs`. If unavailable (degenerate prices), falls back to manual.
     - `"settings"` (**Manual thresholds**): always uses the manual numbers
       `charge_threshold` (default `-30`, range `-100..100`, unit `%`) and
       `discharge_threshold` (default `-25`, range `-100..100`, unit `%`), which
       are divided by `100` to get `rc` and `rs`. These two manual numbers are
       `advanced` settings and also serve as the fallback in `"cached_template"`
       and `"local_econ"` modes.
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
- **AI optimization itself runs in the vendor cloud (or in an external HA
  controller pushing `0x1A`).** When the vendor cloud or an HA integration wants
  SoC-target schedule behavior on the machine, it pushes a
  `ReserveAiScheduledSetting` payload (`SchedulesData` of length `24*SlicePerHour`
  bytes, with `-128`/`0x80` sentinel for "no target in this quarter" and `0` as a
  valid target `0` hold); firmware stores it in `st_reserve_scheduled_ai_v2` and
  executes valid fresh quarters via **`linscheduled` SoC hysteresis**. Only when
  the current quarter's byte is `-128` or its hour is stale (> 24 h from
  `UpdateAt`) does `lin` fall back to **`linpricetrack`** local price tracking on
  that tick.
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
  One store shared by cloud/`themis` pushes, cluster `[0x91,0xA0]` writes and user
  `0x1A` writes (addresses below are 2.36.8 unless noted):
  - **Three verified import entry points (all converge on the same table):**
    1. `themis` settings field `"reserve"` (`a` sub-field, JSON
       `transmitter.ReserveAiScheduledSetting{srt, ert, ass, sdl, sd, ct}`) →
       `ReserveAiScheduledUseCase.UpdateReserveAiScheduledSetting` (`0xcf4844`)
       / `applicator.ApplyReserveAiScheduledSetting` (`0xceb1fc`):
       `ds.Settinger()` → `ReserveMode()` + `ReserveMode.SetMode(2)` (`itab+0x20`)
       → `ReserveScheduledAi()` + `Import` (`itab+0x18`) → `refreshReserve`
       (`Segments.UpdateReserveByMode()` + cloud sync on cluster slaves). The
       usecase also calls `themissettings.RecordAiScheduledSetting` (domain
       bookkeeping with `ct` `ChangeTimestamp`).
    2. Cluster/user tower **`METHOD [0x91, 0xA0]`** →
       `usersr.(*clusterHandler).ReserveAiScheduledSettingHandler` (`0xd564f4`):
       binds binary `bmtp.ClusterReserveAiScheduledReq` (same 4-byte wire header
       + `sdl` slot bytes), logs Debug `"cluster reserve ai scheduled setting
       req: %+v"`, calls `UpdateReserveAiScheduledSetting` (errors returned
       without applying), then async cluster fan-out and `ctx.Respond`. Read
       counterpart `[0x92, 0xA0]` (`ReadReserveAiScheduledSettingHandler`
       `0xd56740`).
    3. User E2E **`METHOD [0x1A, 0xA0]`** → `usersr.NewRouter.func31` (`0xd65f44`
       in 2.36.8, `0xd7682c` in 2.35.7), logs Debug (`level = -1`)
       `"reserve ai scheduled setting req: %+v"`: binds binary `bmtp.ReserveAiScheduledReq`,
       then synchronously calls `ReserveMode.SetMode(2)` →
       `ReserveScheduledAi.Import(req)` (via `reserveScheduledAiWithDB.Import`
       `0x56aac8` → `ReserveScheduledAiData.Import` `0x5696dc` → DB `SetVal`
       `st_reserve_scheduled_ai_v2`) → `Segments.UpdateReserveByMode()`
       (`itab+0x9c`, which persists `st_price_track` via
       `segmentsWithDB.UpdateReserveByMode` `0x7d4d58`), then evaluates
       `IsScheduledMode()` and spawns an async `Sync.UpdateReserveMode` goroutine
       and responds with empty `bmtp.ReserveAiScheduledRsp`. **No FCR guard in
       `func31`** (the FCR guard belongs to `cloudr` `set_reserve_setting`
       `func140`, a mode-switch route). Readback `[0x1B, 0xA0]` (`func32`
       `0xd65e60` → `Export()` `0x569dc0`) reads this **same** store without
       freshness filtering (`PROTOCOL.md` §7.2).
  - **Wire format (`bmtp.ReserveAiScheduledReq`):** Go struct is 16 bytes in
    memory (`SmartReserveThreshold uint8 @0`, `EmergencyReserveThreshold uint8
    @1`, `AiSettingStatus uint8 @2`, `SchedulesDataLength uint8 @3` with tag
    `len:"n"`, `SchedulesData []int8 @4` with tag `span:"n"`), encoded by
    `bmtp/encoding` as **4 packed header bytes + `sdl` slot bytes** (not a
    16-byte header and not JSON). JSON equivalents for `themis` use tags `srt`,
    `ert`, `ass`, `sdl`, `sd` (`ct` only on `transmitter` wrapper).
  - **`Import` and `parseScheduledBmtpData` (`0x56a8a4`):**
    - Length check compares the **`SchedulesDataLength` header byte (`sdl`)**
      against `24 * SlicePerHour` (`SlicePerHour` from `PricesTimeUnit` at struct
      offset `+0x30c`; `TimeUnit` int64 ns at `+0x304`; typically `SlicePerHour`
      4 → `sdl` must be **96**). Mismatch returns `fmt.Errorf("invalid data
      length: %d, should be: %d", ...)`; `Import` logs `"failed to import reserve
      ai scheduled setting, error: %s"` and returns early **without** touching
      `HoursData`, `SettingStatus` or user thresholds. On `0x1A`, `SetMode(2)`
      has already run and `func31` ignores the error, so `Mode = 2` still
      persists on bad-length imports.
    - Splits `sd` into 24 hourly `Slice []int8` arrays
      (`HoursData[24]` at struct offset `+4`, each 32-byte entry
      `{Slice []int8 @0, UpdateAt time.Time @0xc}`), and on success **replaces
      all 24** `HoursData` entries of the receiver (wiping any prior cloud AI
      schedule in that table).
    - Sets `HoursData[h].UpdateAt = time.Now()` **only** for hours containing at
      least one byte `!= 0x80`; hours where every byte is `-128` keep zero
      `UpdateAt` (`0001-01-01T00:00:00Z`) on the freshly allocated array.
    - Sets `SettingStatus` (4-byte integer field at struct offset `+0x310`,
      accessed by 32-bit `str`/`ldr`) = `ass` (`req.AiSettingStatus`) and calls
      `UpdateThresholds(srt, ert)` (`0x5698ac` — **Unicorn-verified on real 2.36.8
      machine code**):
      - Clamps `srt` and `ert` into **`[7, 100]`** before storing into
        `UserSmartReserveThreshold` (`+0`) and `UserEmergencyReserveThreshold`
        (`+1`) — not unclamped raw bytes (`srt=3, ert=120` stored as `7, 100`).
        (For Snapshot B `25`/`10` both are inside `[7,100]` → stored `25`/`10`.)
      - Also **re-aligns slice bytes that match old user thresholds**: before
        overwriting `UserSmart`/`UserEmergency`, it saves `oldUserSmart`/`oldUserEmergency`
        and scans every hour's `Slice` (skipping `-128`/`0x80` explicitly), replacing
        `byte == u8(-oldUserSmart)` → `-newUserSmart`, `byte == u8(-oldUserEmergency)`
        → `-newUserEmergency`, `byte == oldUserSmart` → `newUserSmart`,
        `byte == oldUserEmergency` → `newUserEmergency` (unsigned-byte compares).
        Verified in Unicorn: old `70/30` with slice `[70, -70, 30, -30]` and new
        clamped `7/100` becomes `[7, -7, 100, -100]`, while `[56,-56,0,-128]` and
        `[-10,5,0,-128]` stay unchanged. Consequently `Slice` after `Import` is
        `sd` **except** for slots that happened to equal old `±User` thresholds.
        On SE4 User's push, old `User` thresholds were non-zero and neither `0` nor
        `-10` matched them, so all his `0` and `-10` slot bytes stored verbatim —
        reproduced byte-for-byte on all 24 hours by running real ELF `Import` in
        Unicorn from a prior `User` `56/56` state with his reconstructed `sd` (all
        24 resulting `HoursData` slices matched his persisted DB exactly, and all
        24 `UpdateAt` values were set non-zero). Also verified in Unicorn: `Import`
        with `sdl = 192` (`len(sd) = 192`) returns without changing `User`,
        `SettingStatus`, any `Slice` or any `UpdateAt`.
    - Persisted JSON keys (`encoding/json` on exported fields): `UserSmartReserveThreshold`,
      `UserEmergencyReserveThreshold`, `HoursData` (`Slice`, `UpdateAt`),
      `PricesTimeUnit` (`TimeUnit` ns integer, `SlicePerHour`), `SettingStatus`
      (integer, e.g. `1`). (`iotVer` at `+0x314` and `logger` at `+0x318` are
      unexported and not serialized.)
  - **`GetByTime(t)` (`0x569fd4`)** returns `(int8, bool)` where **`bool = true`
    means `invalid`**:
    - indexes `HoursData[local_hour_of_day]` (hour from `time.Time.absSec()` with
      zone offset — local wall-clock hour), sub-slot from `PricesTimeUnit` and
      local minutes (`floor(minute / (60/SlicePerHour))`, e.g. 0/15/30/45 min →
      index 0/1/2/3); if `PricesTimeUnit` is desynchronized it logs `"seems
      timeunit is not synchronized, reset by %+v"` and returns `(-128, true)`.
    - Freshness check (Unicorn-verified): if `UpdateAt.IsZero()` it is treated as
      **fresh** (goes straight to slice lookup — zero `UpdateAt` is **not**
      rejected). Only non-zero `UpdateAt` with `time.Since(UpdateAt) > 24 h`
      (strict `>`: `86,400,000,000,000` ns is still fresh, `+1` ns is stale;
      negative `Since` is not stale) takes the stale path, which resets hour
      slice bytes to `-128` **in memory only** (`reserveScheduledAiWithDB.GetByTime`
      performs no `SetVal` DB write).
    - Returns `(-128, true)` (invalid) if the selected current-quarter byte is
      `-128` (`0x80`); otherwise converts via `calcOriginalSocInt8` (§2.6:
      `0 → 0`, non-zero on IoT v2 `min(100, UnDecorateSOC(s))`) and returns
      `(convertedTarget, false)` (valid). `0` is therefore a **valid target `0`**
      (`Mode = 4` hold) and does **not** fall through to `linpricetrack`; only
      `-128` or stale hours make `linscheduled` fail `Validate()` for that
      quarter (§2.3.1 `CheckScheduledType` tests `invalid`, and `lin` re-runs
      `SelectReserveMode` on every ~2 s `IO` tick).
  - **Interaction with cloud `PricesTemplate` (`ImportPricesTemplate`
    `0x7d3698`, `st_price_track`):** template import copies cloud template
    `C1/C2/S1/S2` (`+0x98/+0x99/+0x9b/+0x9c`) and `Template.Plenty/Smart/Emergency`
    into `SegmentsData` and sets `PriceName` and `TemplateUpdateAt`, and **only**
    calls `ReserveScheduledAi.UpdateThresholds(calcFilteredSoc(Template.Smart),
    calcFilteredSoc(Template.Emergency))` (overwriting `UserSmart`/`UserEmergency`
    and running the same `[7,100]` clamp and old-threshold slice realignment via
    `UpdateThresholds` above) when
    **`ReserveScheduledAi.GetSettingStatus() == 0`**. With `ass = 1`
    (`SettingStatus = 1`), user/HA `srt`/`ert` survive periodic `FetchSegments`
    template refreshes; `UpdateReserveByMode` then computes runtime `Original`
    from user thresholds (`UnDecorateSOC`) while `Template` retains cloud values.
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

Exact values read offline from two independent stock LevelDB copies, both
restricted strictly to **`/root/db/db`** (the main settings DB — sibling
subdirectories `master`, `themis`, `slave`, `balancing`, `buf`, etc. are separate
LevelDB instances with colliding key names and must never be mixed):

- **Snapshot A (our own SE4 unit, offline/frozen snapshot around Dec 8, prices
  last updated Nov 25):** re-parsed 2026-12-30 from `db/db/011650.ldb` plus
  `db/db/011648.log` WAL only, using 8-byte internal-key trailers
  (`tag = (seq << 8) | kind`, `kind = 1` value / `0` tombstone) and highest
  sequence number per key, applying WAL batches with per-entry sequence numbers.
  Items 2 and 3 below were re-verified directly against this directory and are
  unchanged; item 1's `st_reserve_scheduled_ai_v2` claim **had a cross-DB parsing
  mixup** and is corrected below.
- **Snapshot B (correspondent's unit, `"tredjepartsväxelriktare, SE4, firmware 2.35.7"`, firmware at last DB write Dec 5):** full eMMC image taken read-only
  from a copy on **2026-12-10** with battery off since **2026-12-05 16:17 local**;
  `/root/db/db` only (`009694.ldb` + `009692.log` WAL applied over it by highest
  sequence number per key, tombstones respected); values verbatim after removing
  the 4 leading `00` bytes before JSON; identifier/secret/serial keys omitted by
  the correspondent. Raw exports are intentionally **not** committed to git
  (attribution string above used per correspondent's request).

1. **Reserve mode and AI schedule state → `lin` path selection (Snapshot A,
   corrected):**
   - `st_reserve_mode` (seq `31696409` in `db/db/011650.ldb`):
     `{"Mode": 2, "Flag": 1}` → `IsAiModeSupported() = true` (`Flag&1 != 0`),
     `IsAiMode() = true` (`Flag&1 != 0 && Mode != 1`), `IsScheduledMode() = false`
     (`Flag&1 != 0` so `IsScheduledMode` returns `Mode == 1`, which is false for
     `Mode = 2`; if `Flag&1 == 0` it returns `true` unconditionally).
   - `st_reserve_scheduled_ai_v2` in real `/root/db/db` (seq `31696410` in
     `011650.ldb`) is **not** all `-128`:
     - `UserSmartReserveThreshold: 56, UserEmergencyReserveThreshold: 56`,
       `SettingStatus: 1`,
       `PricesTimeUnit: {"TimeUnit": 900000000000, "SlicePerHour": 4}`.
     - Hours `0..14` have `Slice: [-128, -128, -128, -128]` and zero `UpdateAt`
       (`"0001-01-01T00:00:00Z"`). Hours **15..23** have populated slices
       `h15: [-66,-65,-65,-64]`, `h16: [-64,-63,-63,-63]`,
       `h17: [-62,-62,-61,-61]`, `h18: [-61,-60,-60,-59]`,
       `h19: [-59,-58,-58,-58]`, `h20: [-57,-57,-56,0]`,
       `h21: [-56,0,0,0]`, `h22: [0,0,0,0]`, `h23: [56,0,0,0]` and all carry
       `UpdateAt` between `2026-12-08T15:03:30.665803Z` and
       `...15:03:30.665849Z` (`16:03:30` local UTC+1 — a cloud/template AI schedule
       import with `srt/ert = 56/56`).
     - Because `Flag&1 != 0` and `Mode != 1`, `CheckScheduledType` takes the **AI
       branch** and calls `ReserveScheduledAi.GetByTime(loc.Now())` each tick.
       Every quarter in local hours **15–23** has a non-`-128` byte (`0` bytes in
       `h20[3]`/`h21`/`h22`/`h23` are **valid target `0` holds**, not invalid) and
       `UpdateAt` age `< 24 h` (fresh until `2026-12-09T15:03:30Z`), so
       `GetByTime` returns `invalid = false` → `CheckScheduledType` returns
       `scheduledType = 0x10` (16) and `linscheduled` (index 23) **validates and
       preempts `linpricetrack` for local hours 15–23 while fresh** (negative
       targets discharge with `Mode = 3` / hold `Mode = 4` hysteresis, `0` slots
       hold `Mode = 4`). In local hours `0..14` (all `-128` bytes) `GetByTime`
       returns `invalid = true` → `linscheduled` fails `Validate()` and `lin`
       falls through to **index 25 `linpricetrack`** (where `buyadditioncond`
       `Allowance` feeds `Rule2`/`Rule3`). After `2026-12-09T15:03:30Z` the stale
       hours also fall through quarter by quarter.
     - File mtimes in the DB archive (`011650.ldb` = `2026-12-08 16:59:30 UTC`,
       `011648.log` = `2026-12-08 17:31:33 UTC` → local `17:59` and `18:31`, i.e.
       local hours 17 and 18) mean that **at archive time stock was in the
       `linscheduled` AI window**, not `linpricetrack`. What stock actually logged
       then was not separately captured, so the execution path here is derived
       from verified DB values + ELF `lin` logic.
   - **Provenance correction for earlier §2.8:** the previous claim of "all 24
     hours `-128`, zero `UpdateAt`" came from an offline parser that keyed values
     by short key name across all subdirectories of the DB tarball — it matched
     `/root/db/master` (`master/000002.ldb`, seq 3, user `srt/ert` 70/30) instead
     of `/root/db/db`. Zero `UpdateAt` alone would not even make `GetByTime`
     invalid (§2.3.1); `-128` slice bytes are what makes those `master` hours
     invalid. When our local `Vendor` planner uses `linpricetrack` by default, the
     real reason is that `Vendor` models `linpricetrack` only (it has no local AI
     schedule input — see §2.10), **not** that stock `linscheduled` was inactive
     on Snapshot A.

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
     `PeakShavingThresholds.Original C: 56` and `Original.Emergency: 56` (both
     were 56 here; `GetPeakShavingC` returns selected `PS.C` only when peak
     shaving `IsEnabled()` is true and otherwise returns `Original.Emergency`
     — `Balancing` variants when balancing). So discharge budget floor
     `thresholdC` comes from `GetPeakShavingC`, **not** `-code` from the phone
     table and not `PS.Original.C` when peak shaving is off!).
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
     exact DB bytes are as quoted). **Independently corroborated on Snapshot B:**
      the correspondent's `st_reserve_scheduled` parsed JSON is **identical** to
      Snapshot A (same `70/30 → 69/31`, same `UserWeekdays`/`Weekdays` including
      the `100` entries at indices 0–2 and same `Weekends` arrays, `IotVer: 2`) —
      proving those `100` bytes are genuine persisted stock data on two separate
      units, not a LevelDB parser artifact.

4. **Independent second unit (Snapshot B — `"tredjepartsväxelriktare, SE4, firmware 2.35.7"` at snapshot time; OTA to 2.36.8 on `2026-12-11 15:47 UTC`):**

   Data provenance: `/root/db/db` latest values (`.log` WAL applied over `.ldb` by
   highest sequence number, tombstones respected) plus the unit's `/var/log/app.log`
   text extract supplied verbatim by the correspondent. Raw exports are not
   committed; expected vectors from this cross-check are embedded as
   self-contained golden unit tests in `app/src/allowance.rs` and
   `app/src/linrules.rs` (derived expected arrays/counts only, with attribution,
   no identifiers or log dumps).

   **(a) `0x1A` → `HoursData` and expected `linscheduled` behavior on Dec 5:**
   - `st_reserve_mode` = `{"Mode": 2, "Flag": 1}` → `IsAiModeSupported() = true`,
     `IsAiMode() = true`, `IsScheduledMode() = false` (AI branch of
     `CheckScheduledType`).
   - `st_reserve_scheduled_ai_v2` = `UserSmartReserveThreshold: 25`,
     `UserEmergencyReserveThreshold: 10`, `SettingStatus: 1`,
     `PricesTimeUnit {TimeUnit: 900000000000, SlicePerHour: 4}`; **all 24**
     `HoursData` `UpdateAt` values lie in
     `2026-12-05T15:15:13.268155296Z`–`2026-12-05T15:15:13.268410589Z`
     (`16:15:13.268` local UTC+1; ~255 µs spread from per-hour `time.Now()` in one
     import loop). `HoursData[16].Slice = [0, -10, -10, 0]`; **all other 23**
     hours have `Slice = [0, 0, 0, 0]`.
   - This matches Home Assistant's `0x1A` push (`METHOD [0x1A, 0xA0]`,
     `usersr.NewRouter.func31`), confirmed by the correspondent as HA-origin (not
     a cloud push): header `srt = 25, ert = 10, ass = 1, sdl = 96` (`0x60`) and 96
     `sd` bytes with `0xF6` (`-10`) at indices **65** and **66** and `0x00`
     elsewhere. Slot indices `16*4+1 = 65` and `16*4+2 = 66` are local **16:15**
     and **16:30**, empirically pinning `sd[0]` to local **00:00**. `ass = 1`
     persisted as `SettingStatus = 1`.
   - Expected execution from verified DB state + ELF (labeled as derived, since
     no Dec 5 log exists): indices 0–22 (`offgrid`, FCR, peak shaving, manual
     selling, emergency charge, etc. — DB toggles for peak shaving, manual
     selling, emergency charge and FCR mode are all off: `st_peakshaving.enable
     = false`, `st_fcrrewardsmode.FcrRewardsMode = 0`,
     `st_manual_selling.enabled = false`, `st_emergency_charge.toggle = false`)
     are assumed inactive as in ordinary grid-connected operation. Then
     `linscheduled` (index 23, AI branch `scheduledType = 0x10`) **validates on
     every quarter for the next 24 h** (no `-128` anywhere and all 24 hours
     fresh until **`2026-12-06T15:15:13Z` = Dec 6 `16:15:13` local**):
     - Quarters **16:15 and 16:30** (`sd = -10`): `GetByTime` →
       `calcOriginalSocInt8(-10) = UnDecorateSOC(-10) = -12` → `target = -12`
       (raw SoC; `DecorateSOC(12) = 10` on the display scale). `linscheduled`
       discharges (`Mode = 3`) while raw SoC is above the margin-3 band and holds
       (`Mode = 4`) inside/below it.
     - **All other quarters** (`sd = 0`): `calcOriginalSocInt8(0) = 0` →
       `target = 0` → **`linscheduled` `Mode = 4` hold**, **not** fall-through to
       `linpricetrack`. `0x00` is a valid target `0`; only `0x80` (`-128`) or
       stale hours fall through (to `linpricetrack`, which logs name `"ai mode"`).
   - Caveat — no Dec 5 execution log exists on that image: battery shut down at
     `16:17` local (~2 min after the import), and `/var/log/app.log` contains no
     `2026-12-05` entries and no `lin/`, `linpricetrack/` or `buyadditioncond/`
     lines for Dec 5 (`app.log` only holds `2026-03-24` `01:58–04:14` UTC entries
     plus startup lines). So Dec 5 `linscheduled` selection is derived from DB +
     ELF, not directly read from a Dec 5 log. Also because `Import` overwrites
     all 24 hours, the table cannot show whether the cloud had also pushed an AI
     schedule earlier on Dec 5.

   **(b) `st_price_track` — `Template` vs `Original` vs `Filtered` and `RelativePrice`:**
   - `PriceName: "Sweden SE4"` (top-level) and `TemplateType: "Default"` (inside
     `ReserveThresholds`). Fields ordered `{Fully, Plenty, Smart, Emergency,
     LowBatteryNote, LowBatteryWarn, LowBatteryProt}`:
     - `Template`: `{100, 98, 76, 15, 15, 10, 5}` — cloud `PricesTemplate` values
       for `"Sweden SE4"` (`Template.Smart = 76` is a real cloud template reserve
       imported by `ImportPricesTemplate`).
     - `Original`: `{100, 98, 27, 12, 15, 10, 5}` — matches `UpdateReserveByMode`
       (`0x7d2e98`) exactly: `Original.Plenty = Template.Plenty` (`98`), AI branch
       (`cache.reserveMode = 2` from `IsScheduledMode() == false`) exports raw
       `User` `25`/`10` via `ReserveScheduledAi.Export()` and sets
       `Original.Smart = calcOriginalSoc(25) = 27` (`UnDecorateSOC(25)`),
       `Original.Emergency = calcOriginalSoc(10) = 12` (`UnDecorateSOC(10)`).
     - `Filtered`: `{100, 100, 25, 10, 13, 7, 2}` — also exact `UpdateReserveByMode`
       output: `Filtered.Smart/Emergency` = raw `25`/`10`, `Filtered.Plenty =
       calcFilteredSoc(98) = 100`, and `Filtered` low fields come from hardcoded
       globals `15/10/5` via `calcFilteredSoc` → `13/7/2` (while `Original` low
       fields remain `15/10/5`).
   - `SettingStatus = 1` explains why `Template` stayed `76/15` while `User`
     stayed `25/10`: `ImportPricesTemplate` only overwrites AI user thresholds
     from template when `GetSettingStatus() == 0` (§2.3.1).
   - Runtime getters read **`Original`** (non-balancing): `GetSmart()` = **27**
     (not `76` and not raw `25`), and with peak shaving **off**
     (`st_peakshaving.enable = false`, with `PS.Original.C = 23` also in DB)
     `GetPeakShavingC()` returns `Original.Emergency` = **12** — **not**
     `PS.Original.C` (`23`) and not raw `10`. `GetPeakShavingC` itself has no
     separate clamp (verified in 2.35.7 `0x72bca0` and 2.36.8 `0x7d2d2c`); the
     `>= 10` floor on `Original.Emergency` comes from `UpdateReserveByMode`
     (`if Original.Emergency < 10: = 10`).
   - `RelativePrice` = `{"C1": -18, "C2": -18, "C3": 0, "S1": -16, "S2": -16}`
     (`C1 == C2` and `S1 == S2` here). `buyPriceKind.String` (`0x7cf904`) format
     string is verbatim `"%0.2f in %d,%d,%d,%d,%d (%s)"` where arg 0 is a boxed
     `pricetypes.PriceValues` struct (`Relative float64 @0, Absolute float64 @8`,
     `0x1d0258c`; Go `fmt` applies `%0.2f` elementwise to structs, printing
     `{Relative Absolute}`) and the five `%d` args are returned in call order by
     interface slots `+0x10` (`GetC1`), `+0x14` (`GetC2`), `+0x18` (`GetC3`),
     `+0x20` (`GetS1`), `+0x24` (`GetS2`) with the `%s` from `+0x1c`
     (`GetPriceTemplateType`) — so `"{-2.01 0.82} in -8,-8,0,-3,10 (Default)"`
     in the pre-2.34.15 log means **`Relative = -2.01`, `Absolute = 0.82`,
     `C1 = -8, C2 = -8, C3 = 0, S1 = -3, S2 = 10`** (`S1`/`S2` are `-3` and `10`,
     not `10` and `-3`), `TemplateType` `"Default"` (a separate field from
     top-level `PriceName` `"Sweden SE4"`, so `(Default)` coexists with
     `PriceName: "Sweden SE4"`). Bonus cross-check: all 10 log variants satisfy
     `round2_half_away(M * (1 + atanh(Relative/100)), 2) == Absolute` for one
     shared `M` anywhere in the non-empty interval **`[0.833312, 0.833949]`
     SEK/kWh** — equivalent to `Relative = round(100*tanh(Absolute/M - 1), 2)`
     accounting for the log's 2-decimal `Absolute` rounding — independently
     confirming the `tanh` relation and `{Relative, Absolute}` field order on
     **pre-2.34.15** firmware too (all 10 points sit at `01:58–04:00` UTC, before
     any afternoon split). On-battery `RelativePrice` is dynamic over time/state
     and is **not** the phone settings `0,0,0,5,5` constant.

   **(c) `buy_addi_cond_timeblocks_v2` vs `allowance.rs` — exact match on all 8 blocks:**
   - Fed `TimeBlockers::update` (from `app/src/allowance.rs`, compiled standalone
     via `rustc --edition=2021 -O`) the 192 `Relative` values from
     `prices_data_v6` (`Curr` 96 + `Next` 96) with **`C2 = -18`, `S1 = -16`**
     (`Update(AllValues(), GetC2(), GetS1())` arguments). Output matched **all 8
     persisted blocks' `type`, full `allow_times` arrays (including all
     price-sort ties) and full `allow_times_serial` arrays** — 100% exact.
     Proves `TimeBlockers.Update` behavior is unchanged between 2.35.7 and
     2.36.8 despite binary size churn between those builds.
   - Real-world block properties confirmed here:
     - `Update` builds blocks over all `len(AllValues())` offsets — **192 slots
       `0..191`** when `Next` is populated (Snapshot A had 96 because `Next`
       was empty). Middle-band offsets (`c2 <= p <= s1`) are **skipped without
       flushing the current block**, so a single `TimeBlocker` spans middle-band
       gaps whenever charge/discharge `kind` does not flip across the gap.
     - Block layout (`type` = `Allowance` `-1` discharge / `1` charge):
       block 0 `type=1` n=59 serial `0..58` (`00:00`–`14:44:59` local;
       `allow_times` begins `[25,24,23,16,14,21]` = cheapest morning charge
       quarters); block 1 `type=-1` n=36 serial `59..94` (`14:45`–`23:29:59`
       local; `allow_times` begins `[67,65,66,71,63,70]` = highest-price
       evening quarters); block 2 `type=1` n=2 (`96..97`); block 3 `type=-1`
       n=3 (`98..100`); block 4 `type=1` n=3 (`101..103`); block 5 `type=-1`
       n=1 (`104`); block 6 `type=1` n=8 **non-contiguous serial
       `[107,108,109,110,111,112,113,122]`** (`allow_times` begins
       `[110,109,108,113,112,122]` price-sorted over those 8 offsets); block 7
       `type=-1` n=67 serial `125..191`. Sum of block slots = **179**.
     - **13 offsets belong to no block** (`NO_BLOCK` → `Allowance = 0`):
       `95, 105, 106, 114, 115, 116, 117, 118, 119, 120, 121, 123, 124`
       (`179 + 13 = 192`). Every one has `Relative` strictly inside `(-18, -16)`
       (e.g. `-16.5599`, `-16.3599`), confirming strict `< C2` charge and strict
       `> S1` discharge comparisons and that middle-band slots are excluded
       from every block while not breaking same-kind runs.
     - Relation to runtime queries (§2.4.3): stock `GetAllowance()` computes
       `x = now.Hour()*SlicePerHour + now.Minute()/int(tu.Minutes())` — an
       offset from local midnight today in **`0..95`** for 15-minute units — and
       looks up the first block containing `x` in `allow_times`. So at current
       `now` on this snapshot `x ∈ 0..58` selects charge block 0, `x ∈ 59..94`
       selects discharge block 1, and `x = 95` hits no block (`Allowance = 0`).
       Offsets `>= 96` (blocks 2–7) are never selected by `GetAllowance` while
       `now` is still today (they matter when `TimeBlocks` is rebuilt for a new
       midnight or as higher clock-time `v` competitors inside a block).

   **(d) Duration budgets and rule engine vs real app log — exact matches:**
   - **`calc_energy_allow_times` (`allowance.rs`) vs all 40 unique budget log
     variants (4,429 log lines):** exact match on **all 40** `allowTimesCounts`
     (`A`) values and all `%.2f` `duration` strings, including charge
     `max battery charging: 10800` W (`= 3 × 3600 W` `MaxBatteryCharging`) and
     discharge `max battery discharging` powers `301.92, 351.65, 395.53,
     1263.20, 1291.04` W. Covered by unit test
     `real_budget_log_vectors_match_energy_duration_allow_times`.
     - None of those discharge powers is `100 W`: `100 W` is only returned when
       `avgPower <= 0`, so this **proves `power_forecast` was populated with
       positive values when that log was produced**. Five discrete powers alone
       do not pin a unique `DiscountCoefficient`.
     - `FullEnergy` moved during that log (`15,808` / `16,112` / `16,416` Wh in
       `304` Wh steps) and changes `A`: at identical discharge `delta soc = 34`
       and `395.53 W`, `A` changes from **55** (`13.59` h at `15,808` Wh) to
       **56** (`13.85` h at `16,112` Wh). Runtime `FullEnergy` is not constant.
   - **`linrules.rs` vs `explain lin` and `ruleX scores Y` log lines — 4,088/4,088
     winners and every score bucket exact:** 10 unique `explain lin` variants
     (multiplicities summing to `4,088` ticks) parsed with exact
     `buy_price_kind` field order above and `reserve_kind: "smart"` (`mrk` bit
     `0x008`), `reserve_peakshaving_kind: "unknown"` (mapped to `mrk_ps = 0`),
     `pv_efficiency: "weak"` (`eff = 1`), `buy_addition_cond` (`allow_discharge`
     → `-1`, etc.) and JSON booleans (`is_sbtg_enabled: true`,
     `is_sellingprotect_limited: false`, `is_third_party_pv: true`,
     `is_soc_addition_cond: true`, `is_surplus_addition_cond: false`,
     `is_ev_charging: false`, `is_pv_prefer_load: false`, `has_bsensor: true`,
     `is_peakshaving_enabled: false`, `is_peakshaving_triggered: false`), plus
     non-balancing `is_actual_soc_allow_charge/discharge = true` and
     `pull = true` (not printed in `explain lin`, consistent with exact match):
     - Both **2.36.8 `app/src/linrules.rs`** and our **2.35.7 `linrules.rs` port**
       (`vendor-2357` branch) produce the exact `explain lin` winners —
       `rule2`: **900**, `rule3`: **1,837**, `rule4`: **1,351**
       (`900 + 1,837 + 1,351 = 4,088`) — and reproduce all **7** logged score
       buckets with zero unlogged buckets:
       `rule1 scores 0`: 4,088; `rule2 scores 0`: 3,188; `rule2 scores 3`: 900;
       `rule3 scores 0`: 2,251; `rule3 scores 3`: 1,837; `rule4 scores 0`: 1,837;
       `rule4 scores 3`: 2,251 (7 buckets summing to `4 × 4,088 = 16,352` score rows).
     - Tie-breaking proof on real data: `Rule4` scores 3 on `1,351 + 900 = 2,251`
       ticks, but the 900 ties go to **`Rule2`** because slice order is
       `[Rule3, Rule2, Rule1, Rule4]` with strict-greater replacement.
     - Real-world proof that `AllowDischarge` does not force discharge: 1,351
       ticks had `buy_addition_cond: "allow_discharge"` yet `Rule4` hold won
       (`rel <= S2 = 10` where `Rule3`'s discharge branch required `rel > S2`).
     - Scope/version caveats (explicit): all 10 variants sit in `mrk = 5`
       (`smart`), `eff = 1`, `soc_cond = true`, `surplus_cond = false` — outside
       branches that differ between 2.35.7 and 2.36.8 (`0x10`/`0x20` reserve
       kinds, `!soc_cond`, peak-shaving branches, balancing gates), so both rule
       versions matching is expected and does not version-date the log. The
       correspondent labels this log section firmware **pre-2.34.15** (`2.34.15`
       OTA on `2026-10-13` is the earliest upgrade in startup lines); its entry
       timestamps read `2026-03-24` `01:58–04:14` UTC in `/var/log/app.log`
       alongside Oct–Dec startup lines. Shared-branch math matching on
       pre-2.34.15 output is still strong evidence of rule/budget stability.
     - Covered by unit test
       `real_explain_lin_variants_match_scores_winners_and_counts` in
       `app/src/linrules.rs`.

   **(e) Settings flags on Dec 5 (contrasting with the pre-2.34.15 log):**
   - `st_pv` = `{"Type": 1, "IsSaved": true, "DistPreferences": {"ai": 2},
     "Status": 2, ...}`: `Settings.Pv.GetType() == 1` is **`IsThirdPartyPv`** →
     `is_third_party_pv = true` (matches `is_third_party_pv: true` in the other
     log too). `DistPreferences["ai"] = 2` → `PvDistPreferences.GetAiMode()`
     returns mode `2` (`v == 2` → mode 2, `v == 3` → mode 3, else mode 1) →
     `isPvDistPreferLoad` returns **`true` immediately** for mode 2 (Unicorn-
     verified branch `0x8126c0`) → `is_pv_prefer_load = true` on Dec 5 (the
     other log had `is_pv_prefer_load: false`, so prefs/branch conditions
     differed then). `IsPvDistPreferLoad` affects `Policy` labels, not
     `Rule1..4` scores.
   - `st_virtual_power_plant.toggle = false` → `IsSellBackToGridEnabled =
     VPP.IsEnabled() && !SellingProtect.IsLimit()` = **`false`** for
     `is_sbtg_enabled` on Dec 5 (unlike `true` in the pre-2.34.15 log — do not
     mix settings across the two dates).
   - `st_sellingprotection` `{"IsEnabled": false, "Threshold": 205, ...}` →
     `SellingProtect.IsLimit() = false` → `is_sellingprotect_limited = false`.
   - `st_manual_selling.enabled = false`; `st_peakshaving` `enable = false` →
     `is_peakshaving_enabled = false`.

   **(f) `power_forecast`, `solar_forecast` and what `Allowance` budgets do with them:**
   - `power_forecast` = `{"DiscountCoefficient": 0.85, "ExpiredAt":
     "2026-12-06T00:00:00+01:00", "DisChargePower": [...24 hourly values...]}` —
     all 24 `DisChargePower` values **nonzero** (`uint64` hourly values: min
     `482`, max `2567`, mean `1,206.83` ≈ `28.96 kWh/day` sum; hourly Wh treated
     as W power over each 1 h bin), coefficient **`0.85`** and expiry tomorrow
     midnight local (valid on Dec 5 — unlike Snapshot A's all-zero array with
     coefficient `0`). Stock `load24` for conditions is
     `DisChargePower[(H + j) % 24]` (modulo-24 wrap).
   - `solar_forecast` = `StartTime: "2026-12-05T00:00:00+01:00"`, `Items` = **49**
     hourly Wh entries (`[49]uint32` flat array, **not** `(index, value)` pairs)
     with only four nonzeros: `Items[13] = 632`, `Items[14] = 294`,
     `Items[37] = 537` (`24 + 13`, tomorrow hour 13), `Items[38] = 265`
     (tomorrow hour 14). Today sum `Items[0:24]` = **926 Wh**; tomorrow window
     `Items[24:48]` sum = **802 Wh**. Confirms midnight-normalized `StartTime`,
     `[49]` hourly layout and day-2 indexing `24 + h` (`solar24[j] = Items[H+j]`,
     no modulo-24 wrap on `solar24`).
   - `ProvideNetEnergySurplusEnergy()` (`sum_j max(0, solar24[j] - load24[j])`)
     is **identically `0` for every local current hour `H`** on this snapshot:
     the only solar-bearing hour-of-day indices are 13 and 14, where `solar` is
     `632`/`537` Wh vs `load` `DisChargePower[13] = 674` Wh (negative by `-42`
     and `-137` Wh) and `solar` is `294`/`265` Wh vs `load`
     `DisChargePower[14] = 1017` Wh (`-723` and `-752` Wh); all other `Items`
     are `0`. Per verified `socAdditionalCondition` logic, `surplus == 0` makes
     `soc_cond` independent of SoC, `thresholdC` and load (`ok && endOffset >
     startOffset` form of the `rel > S1` price-window existence test — §2.4.5).
   - Discharge `Allowance` budget selectivity — computed by running real
     `allowance.rs` (`discharge_power_for_block` with exact
     `targetHour = (Bod(now) + tu*off).Hour()` = `(off/4) % 24`,
     `calc_energy_allow_times` and `get_allowance`) on the 8 persisted blocks
     with `tu = 15 min`, `thresholdC = GetPeakShavingC = 12`, `MaxSoc = 100`
     (`NeedFullCharge = true`) and `FullEnergy` **illustratively** `15,808 Wh`
     (Dec 5 `FullEnergy` was not read out; `15,808` comes from his other log and
     is labeled illustrative). Of `192` offsets, **107** are discharge-block
     slots (`36` today `<96` in block 1 + `71` tomorrow `>=96` in blocks 3, 5, 7):

     | Evaluated SoC (%) | `allow_discharge` w/ real `power_forecast` × 0.85: today / tomorrow (total) | w/ `100 W` fallback: today / tomorrow (total) |
     |---:|---:|---:|
     | 20 | 29 / 32 (61) | 36 / 60 (96) |
     | 30 | 34 / 34 (68) | 36 / 71 (107) |
     | 50 | 36 / 37 (73) | 36 / 71 (107) |
     | 70 | 36 / 41 (77) | 36 / 71 (107) |
     | 85 | 36 / 56 (92) | 36 / 71 (107) |

     (Each row evaluates `get_allowance(x)` at a fixed `soc` across all 107
     discharge-block `x` values as a sensitivity sweep; stock runtime queries
     only the single current `now` offset `x ∈ 0..95` per tick, where on this
     snapshot only block 1's 36 slots `59..94` are discharge slots.)
     With a populated `power_forecast`, `AllowDischarge` is genuinely selective
     when energy above `thresholdC` is limited or blocks are long (at SoC 20%
     today's 36 discharge-block slots drop to 29 allowed; tomorrow's 71
     discharge-block offsets drop from 71 allowed under 100 W to 37 allowed at
     SoC 50%), whereas the 100 W fallback allows all 36 today slots at every
     listed SoC. Also recall `calcAllowance` (§2.4.3) iterates `allow_times` in
     price-priority order, skips offsets `v` with `x > v` (past slots), and
     allows `x` iff reached before `count` reaches `A` — i.e. `x` must rank
     within the **top `A` best-price offsets among those with `v >= x`** in that
     block. And on Dec 5 itself `linscheduled` (not `linpricetrack`) was expected
     active and ignores `Allowance` entirely.

   **(g) What this shows for recreating the stock planner (`Vendor`):**
   - On real third-party-inverter SE4 setups, `linscheduled` AI schedule execution
     (`0x1A`/cloud AI `HoursData` SoC hysteresis) is an active path that `Vendor`
     does not currently model (`Vendor` runs `linpricetrack` only).
   - When `linpricetrack` *is* the active path, stock inputs differ materially
     from `Vendor`'s fixed local constants: `RelativePrice` (`-18,-18,0,-16,-16`
     here vs `0,0,0,5,5` in `Vendor`), `Original.Smart`/`Original.Emergency`
     (`27`/`12` from `srt/ert` here vs `smart = 76` and host `reserve_percent`
     in `Vendor`) with stateful `SegmentBuffer` `ReserveKind` vs `Vendor`'s
     stateless tier function, populated `power_forecast` × `DiscountCoefficient`
     (`0.85`) vs `100 W` discharge fallback, `is_third_party_pv = true` and
     `is_sbtg_enabled = false` (from real `st_pv`/`st_virtual_power_plant`) vs
     `Vendor`'s `is_third_party_pv = false` and `input.sell_from_battery`, runtime
     `FullEnergy` (`15,808–16,416` Wh drift) vs fixed host capacity, and server
     `Relative` reference windows (`M` split at `14:45` here — §2.10 `M` bullet).


5. **Window B longitudinal telemetry cross-check (`"tredjepartsväxelriktare, SE4, firmware 2.36.8"` for B1 and `"tredjepartsväxelriktare, SE4, firmware 2.37.3"` for B2; derived
   metrics only, no raw CSV rows committed):**

   Data supplied by SE4 User on 2026-12-30 in three CSVs per sub-window (with his
   `LASMIG.md` description). Timezone `Europe/Stockholm` (`+01:00` throughout).
   Per his attribution rule: publish **only derived values**, designation
   `"tredjepartsväxelriktare, SE4"` (with version `2.36.8` or `2.37.3` matching the
   sub-window), and **no name**. Our cross-check scripts ran offline in scratch
   directories (not committed); core hysteresis used the repo's real
   `app/src/vendor_hysteresis.rs` compiled standalone via `rustc`.

   **Versions and sub-window contents:**
   - Firmware history from startup lines: `v2.36.8` at `2026-12-11 15:47:59Z`,
     `v2.37.3` at `2026-12-23 02:13:21Z` (`03:13:21` local). On `2026-12-28 06:25Z`
     (`07:25` local) the daily rootfs package update changed `iot-v2-release`
     `1.2.1 → 1.3.1`, `iot-v2-monitor` `1.2.1 → 1.2.2`, `iot-v2-setting`
     `1.2.1 → 1.2.2` and installed `iot-v2-mcu 1.0.6` (`mcu_driver.ko`). SE4 User
     reports no new app version line on Dec 28 (app version stays 2.37.3; whether
     `bmt-go` restarted at package update is not confirmed).
   - Core planner code is unchanged between 2.36.8 and 2.37.3 (§2.13 — `linrules`,
     `buyadditioncond`, `linscheduled`, `hysteresis`, `segments`, conditions).
   - **B1 (app 2.36.8):** `matdata` `2026-12-18 08:00`–`2026-12-23 02:45` local
     (**460** rows, **2** with `data_valid=false` — those exact 2 also have `None`
     numeric fields), **467** `pushar` rows, **49** `lage` rows. No valid hands-off
     Window A exists on 2.36.8: Dec 11–18 HA-off period had battery fault SoC stuck
     at 73% and a missing battery module until restored Dec 17–19.
   - **B2 (app 2.37.3):** `matdata` `2026-12-23 03:30`–`2026-12-29 23:45` local
     (**658** rows, **3** with `data_valid=false` — also the 3 `None` rows),
     **678** `pushar` rows, **79** `lage` rows. Window B1 ended `03:00` Dec 23
     before the 03:30 B2 start, cleanly separated around the 03:13 OTA.
   - **No live stock decision logs:** SE4 User reports `/var/log/app.log` has not
     been written at all since app start on 2.37.3 (mtime `2026-12-23 02:13Z`) and
     still contains only the old `2026-03-24` block plus startup lines; syslog has
     no `explain lin`, `reserve mode`, `buyadditioncond` or `update reserve by mode`
     lines at current log level. Validation below therefore uses battery-reported
     SoC change and `lage` plan-source signals, not stock `Limp` logs.

   **Column semantics and caveats (from `LASMIG.md`, quantitatively checked):**
   - `matdata` `ts_local` strings are all exact local quarter marks (`HH:MM:00`),
     but SE4 User states values were read **shortly after the quarter boundary**.
     `soc_pct` is battery-reported integer SoC (`"90.0"` etc.); `battery_w`
     (**positive = discharge**) and `house_load_w` are **HA-derived** from
     meter-based flows, **instantaneous point samples, not 15-min means**;
     `battery_w` is not raw unit battery power; `grid_w` (**positive = import**)
     has 100 W resolution and comes from P1 meter; **PV power is not logged**.
     `house_load_w` has physically impossible negative values (min `-7,635 W` in
     B1), confirming derived-flow/sensor-timing artifacts; `battery_w` spans
     `-8,192` to `+3,266` W (B1). High house loads ~7–8 kW with `battery_w` near 0
     are EV charging, during which HA holds the battery idle. Because point
     `battery_w` is noisy and sampled near transitions, **`ΔSoC` over the following
     15 min from integer `soc_pct` is used as the primary direction ground truth**
     (cleaner than point `battery_w`), while `battery_w`/`grid_w` are used only for
     context (e.g. spotting grid import ~8.5 kW during charge episodes).
   - `pushar` columns: `ts_local`, `source` (all `HL`), `slot_index_now`, `sd_96_int8`
     (96 space-separated signed ints). Checked on all rows: `slot_index_now` equals
     `hour*4 + min/15` of `ts_local` on **every row** (0 mismatches); median push
     spacing `900` s, max push gap `1,803` s (B1) and `2,679` s (B2) — far below 24 h
     hour-expiry, so fresh non-`-128` hours stay fresh between pushes. Non-zero
     slots occur **only** at `sidx` or `sidx+1` (`0` outside `(sidx, sidx+1)` count
     = 0 on all rows); row patterns relative to `sidx`: `()` all-zero (341 B1 / 487
     B2), `(0, 1)` current+next (109 B1 / 168 B2), `(0,)` current-only (17 B1 / 23
     B2); zero all-`-128` rows inside `pushar`.
   - **Reconstruction caveat (important):** `sd` lists are **reconstructed
     deterministically by HA's builder** from the decision log's current-slot
     value: current slot `sidx` = value `v`; next slot `sidx+1` = `v` for hold
     (`0`) and discharge (negative `v`), `0` for charge; all other slots `0`.
     They are **not** a raw packet capture and **ACKs are not logged**. The most
     common target codes are `-13` (108 B1 / 163 B2 quarters) and `95` (17 B1 / 21
     B2 quarters) with a few rare negative targets (`-85`, `-83`, `-76`, `-22`,
     `-18` — 1–2 quarters each). On IoT v2 these codes round-trip through the SoC
     codecs as **display-scale SoC targets**: `calcOriginalSocInt8(-13) =
     UnDecorateSOC(-13) = -15` raw target (`DecorateSOC(-15) = -13` back), and
     `calcOriginalSocInt8(95) = UnDecorateSOC(95) = 92` raw target
     (`DecorateSOC(92) = 95` back).
   - **`srt`/`ert`/`ass` echoed by integration, not set by planner:** integration
     echoes battery's last reported values (`sdl` always 96), so they are not
     logged per push and `ass` varies only if battery's reported value varies.
     The `ass = 1` in Dec 5 DB is therefore battery's own reported value echoed
     back. Note field-for-field correspondence with `0x1B`
     `ReadReserveAiScheduledRsp` (`srt/ert/ass/sdl/sd` exported from
     `UserSmart`/`UserEmergency`/`SettingStatus`): this is consistent with a
     `0x1B`-read → modify `sd` → `0x1A`-write read-modify-write loop (labeled
     inference — explains why echoed `ass` preserves battery `SettingStatus = 1`).
   - **Unlogged `0x80` fallback/error branches:** HA sends all 96 slots `-128`
     when HA control is turned off (not logged in `pushar`, visible in `lage`), and
     can also send all `-128` in a few error branches (e.g. planner timeout) that
     are **not** in `pushar` and only show as `Internal` in `lage`.

   **`linscheduled` validation vs `0`/`-128` — Unicorn machine-code checks and `lage` events:**
   - **Real 2.36.8 ELF in Unicorn (machine-executed, not inferred from pseudocode):**
     - `GetByTime` (`0x569fd4`) run on the post-`Import` struct from SE4 User's
       `0x1A` values: `0` slice bytes return **`target = 0, invalid = 0`** at
       15:45, 16:00, 16:14, 16:45, 17:00, 18:30 (including all-`0` hour slices);
       `-10` bytes return **`target = -12, invalid = 0`** at 16:15, 16:30, 16:44.
     - Package `CheckScheduledType` (`0xc080a0`) run with real
       `ReserveModeData.IsScheduledMode` (`0x5690a8`) and real `GetByTime`
       (`0x569fd4`) on `st_reserve_mode` `{Mode: 2, Flag: 1}` (`IsScheduledMode =
       false` → AI branch): `HoursData[16]` all `0` → **`ok = 1`**;
       `[0, -10, -10, 0]` at local 16:20 → **`ok = 1`**; all `-128` → **`ok = 0`**.
     - Therefore on real stock code, `0` slots **do** make `linscheduled` validate
       and hold (core `M4`), and only `-128`/stale slots fail validation.
   - **Observed `Override` ↔ `Internal` transitions match that gate:**
     - HA `off` at `2026-12-23 11:23:35` → battery reports `Internal` at `11:23:40`
       (~5 s later — consistent with HA sending all `-128` on turn-off → `linscheduled`
       invalid).
     - HA `on` at `11:45:37` → battery stays `Internal` until the next scheduled
       quarter `0x1A` push at `12:00:06` and reports `Override` at `12:00:10`
       (~4 s after push). Consistent with `battery_reported_plan_source` tracking
       override vs internal schedule control (label read by HA integration, so
       exact mapping to `lin` arbiter index is integration-defined).
     - `ha_control_enabled` in `lage` is `off` only once (that Dec 23
       `11:23:35–11:45:37` interval); multiple `ha_control_enabled on` rows also
       appear without preceding `off` rows (re-assertions/reconnections) — so
       `battery_reported_plan_source` (`Override` vs `Internal`, carrying forward
       last known across `unknown`/`unavailable` blips of ~1–7 s) is the cleaner
       regime signal. `Internal` intervals in `lage`: two ~14 min dips in B1
       (`2026-12-20 10:31:11–10:45:16` and `13:31:13–13:45:14`, HA still on — the
       suspected error-branch `0x80` sends per `LASMIG`), and in B2 short dips
       (`10:50:07–10:59:57` ~9.8 min, `11:23:40` onward HA-off dip, `2026-12-28
       13:49:44–13:50:45` ~1 min).

   **Core `linscheduled` hysteresis simulation on pure `Override` quarters:**
   - Protocol (labeled offline approximation): 10 s simulation ticks; active
     `HoursData` slice array = latest `pushar` `sd` with `push.ts <= t` (exact for
     current-quarter slot `q(t)`; next-slot `q(t)` after quarter rollover uses
     reconstructed `0`/copy values which match builder rule); non-`Override` ticks
     (`plan_source != Override`, carrying forward last known across
     `unknown`/`unavailable` gaps) or `b == -128` marked inactive; `target =
     calcOriginalSocInt8(b)`; SoC linearly interpolated between integer `matdata`
     `soc_pct` samples; persistent single repo `HysteresisCtrl[int8]` updated per
     tick with core `scheduled_limp` formula (`target > 0`: `is_lower_than(target,
     3)` → `M2` else `M4`; `target == 0` → `M4`; `target < 0`: `is_higher_than(
     -target, 3)` → `M3` else `M4`). Pre-rolled 1 h before first `matdata`
     timestamp. Scored quarters = all ticks active (`n = 450` in B1, `n = 644` in
     B2) with valid SoC at both endpoints. Predicted class = majority tick mode
     (`M2`/`M3`/`M4`); observed class from `ΔSoC = soc[t+15m] - soc[t]` against
     threshold `±thr`.
   - **Mean observed `ΔSoC` and direction counts by predicted majority mode:**

     | Predicted mode | B1 2.36.8: n, mean `ΔSoC`, SoC fell/flat/rose (±0.5%) | B2 2.37.3: n, mean `ΔSoC`, SoC fell/flat/rose (±0.5%) |
     |---|---|---|
     | `M2` charge | 15, `+9.27%` (0 / 0 / 15) | 21, `+9.81%` (0 / 0 / 21) |
     | `M3` discharge | 104, `-1.89%` (102 / 2 / 0) | 162, `-1.38%` (143 / 11 / 8) |
     | `M4` hold | 331, `-0.06%` (45 / 274 / 12) | 461, `+0.11%` (70 / 372 / 19) |

   - **3-class accuracy / Cohen κ (obs `+1` = SoC rise ≥ `thr`, `-1` = SoC fall ≤ `-thr`):**
     - B1 (`2.36.8`): `thr = 1%` → core acc **86.9%**, κ **0.722**; `thr = 2%` → acc
       **90.4%**, κ **0.753**.
     - B2 (`2.37.3`): `thr = 1%` → core acc **83.2%**, κ **0.657**; `thr = 2%` → acc
       **81.4%**, κ **0.511**.
     - **Honest baseline comparison:** naive slot-byte sign (`sd[sidx]` from
       same-quarter push `>0`/`0`/`<0`) scores almost the same (B1 `87.8%` / `90.4%`,
       B2 `84.0%` / `81.5%`) because HA's targets sit near extremes (`95` or `-13`)
       where SoC rarely sits inside the 3-point hysteresis band. Sensitivity to
       excluding quarters with extra mid-quarter pushes changes accuracy by
       `< 1` pp. SoC offset sensitivity (`soc ± 2/3/5`) also changes core accuracy
       by only a few points. Hysteresis reset at Dec 28 `07:25` package update
       changes B2 accuracy/κ by `0.00` pp.
   - **What is strongly supported vs what remains open in B1/B2:**
     - Strongly supported on both 2.36.8 and 2.37.3:
       - Predicted `M2` charge (`target > 0` above hysteresis band) is followed by
         real SoC increases in **36/36** quarters (zero counter-direction moves).
       - Predicted `M3` discharge is followed by SoC decreases in most quarters
         (`102/104` in B1, `143/162` in B2; mean drops `-1.89%` / `-1.38%` ≈ modest
         per-quarter discharge consistent with load-following MCU policies rather
         than max-power export — power policy comes from MCU outside Go ELF per
         §2.7). Direction inversions on discharge are rare (`0%` B1, ~5% B2).
       - Quarters with `target = 0` (`M4` hold prediction) have near-zero mean net
         SoC change (`-0.06%` / `+0.11%`) and mostly tiny `|ΔSoC|` (mean `0.26%` /
         `0.45%`). Together with `lage` `Override`/`Internal` switch timing and
         Unicorn `CheckScheduledType` (`0` → `ok = 1`, `-128` → `ok = 0`), this
         empirically confirms **`0` slots act as real schedule holds rather than
         price-tracking fallback on stock 2.36.8 and 2.37.3** (contradicting any
         assumption that HA must write `-128` to hold). This also independently
         validates the `vendor_hysteresis` + `calcOriginalSocInt8` + `GetByTime`
         core semantics on real hardware over ~1,100 quarters.
     - Open/residual effects (do not overclaim causes without wire capture/logs):
       - A small minority of `M4`-majority quarters charge ≥ +3% (`6` in B1, `16`
         in B2). In B2 several occur at low/negative Nordpool SEK spot prices
         (e.g. `-0.08` to `-0.02` SEK/kWh around Dec 27 `06:45–08:45` with P1 grid
         import ~8.5–8.6 kW, i.e. grid charging at price troughs) or adjacent to
         `Internal` transition windows. Plausible causes (unproven which): HA's
         unlogged `0x80` error-branch sends making `linscheduled` invalid →
         `linpricetrack` grid charging; reconstructed pushes that were not ACKed
         or not sent on wire; or higher-priority `lin` modes 0–22.
       - Daylight PV charging during some `-13`/`0` quarters (`grid_w ≈ 0`, SoC
         rising from PV) is consistent with `linscheduled`'s deferred
         `ensureM2PV` (`M2PVConditions` → `M2P2F1` `Mode = 2` — on third-party PV
         (`Pv.GetType() == 1`, true here), `M2PVConditions` `allFive` includes
         `HasBSensor && Dual > 0` PV AC feed-in, `Soc <= 97` and `BattV < 55.5`,
         which our simulation did not model because PV/`Dual`/voltage are not
         logged) and/or `M4` PV-only behavior in MCU/BMS. Core `scheduled_limp`
         alone omits `ensureM2PV` — a known limit also relevant to `Vendor`'s
         `m2pv_conditions: false` approximation on third-party PV machines.
       - Discharge depth per quarter is smaller in B2 (`-1.38%` mean) than B1
         (`-1.89%`). Nordpool SE4 spot price regime differed (`mean ~0.62 SEK/kWh`
         in B2 vs `~1.91` in B1 over `matdata` rows) and core planner logic is
         unchanged between 2.36.8 and 2.37.3 (§2.13) — so we attribute this to
         site/price/load conditions rather than a firmware rule change.
     - **Almost no hands-off `linpricetrack` ground truth in Window B:** `matdata`
       quarters overlapping `Internal`/HA-off for even 1 simulated tick number
       only **4 in B1** (2 with ≥7.5 min) and **6 in B2** (3 with ≥7.5 min).
       Window B therefore cannot validate `linpricetrack` (`Vendor`) with
       statistical meaning; a dedicated multi-day hands-off Window A on 2.37.3 is
       still needed for `Vendor` validation.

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

The `Vendor` planner (registry id `"vendor"`, label `"Vendor"`, UI order 5,
twelve opt-in **advanced** settings — `c1`, `c2`, `s1`, `s2` (`Number`, default
`0/0/5/5`), `smart_reserve` (`Number`, default `76`), `reserve_hysteresis`
(`Bool`, default `false`) for exact stock `SegmentBuffer` hysteresis bands,
`has_additional_load` (`Bool`, default `true`), `has_built_in_pv` (`Bool`,
default `true`), `local_power_forecast` (`Bool`, default `true`),
`threshold_source` (`Choice`, default `"cached_template"`, see §2.14),
`template_kind` (`Choice`, default `"main"`, see §2.14) and `debug_logging`
(`Bool`, default `false`, see §2.14)) is a local-only
translation of the stock on-battery AI price-tracking path (`linpricetrack`,
index 25 of the `lin` arbiter). **Intentional scope:** it models `linpricetrack`
for units run in AI mode; it does **not** emulate `linscheduled` phone-app /
`0x1A` schedule blocks (lce drives batteries over MQTT/HA in AI mode instead of
scheduling stock blocks). It uses
**only local runtime inputs**: the local Nordpool spot cache (with host
`PlannerInput::prices` fallback for unavailable slots), local clock/timezone,
raw SoC, capacity, host charge/discharge limits, reserve/max-SoC settings, host
load/PV forecasts, EV/forced-idle constraints and (when `threshold_source` is
`"cached_template"`) a read-only local JSON cache file. It never performs a network
request, never reads a vendor token/login/cloud plan, and contains no vendor
brand name in its user-visible label, description, help or reason text.

Implemented modules (all pure Rust, no Unicorn dependency at runtime):

| Module | Role | Verification |
|---|---|---|
| `app/src/linrules.rs` | Exact `Rule1..Rule4.Match`, `[3,2,1,4]` winner/tie/fallback, `PolicyOption`/`ensureM2PV`/`M3P3`/`P1`/`P5`/`P6`/`P7`, `Limp` | Offline ELF golden vectors (not checked in; optional env hooks) + self-contained unit tests, incl. real-app-log golden vectors (10 variants / 4,088 ticks: exact scores, winners, tie-breaks and all 7 `ruleX scores` log counts — §2.8 item 4(d)) |
| `app/src/allowance.rs` | Exact `TimeBlockers.Update` (price-ranked blocks), `calcAllowance` budget/rank loop, `calc_energy_allow_times`, `discharge_power_for_block`, `ForecastDisChargePower` fallback | Offline ELF golden vectors (4,000 energy vectors; 27,120 block ops; not checked in; optional env hooks) + self-contained unit tests, incl. real LevelDB/log golden vectors (192-slot 8-block table exact and 40 budget variants / 4,429 log lines exact — §2.8 item 4(c)/(d)) |
| `app/src/vendor_prices.rs` | Exact `Relative = 100 * tanh(price/M - 1)` functional form, local M reference window, stock time-unit offset | Offline check against persisted `prices_data_v6` snapshots (Snapshot A Nov 25 single `M` 96/96 exact to `round4`; Snapshot B Dec 5 two-segment `k = 59` split 192/192 exact to half-away-from-zero `round4`; local-M `13:30` estimator RMSE ≈ 0.11 pp on Snapshot A — raw snapshots not checked in) + unit tests for formula/window |
| `app/src/vendor_hysteresis.rs` | Exact `HysteresisCtrl[int8]` state machine for `linscheduled` target-SoC hysteresis | Offline Unicorn ELF golden vectors (3,000 sequences, 45,539 updates, 97,620 queries, 0 mismatches; not checked in, optional `LCE_VENDOR_HYSTERESIS_FIXTURE` env hook) and self-contained unit tests |
| `app/src/vendor_planner.rs` | Local substitutions + slot execution: relative series, block allowance query, reserve-kind classification, additional conditions, `price_track_calc` → `Limp` → `PlanSlot` | Unit tests (trademark, build/validate, subcondition helpers, schedule hysteresis helper, registration); held-out FI validation in §2.11 |

**Local substitutions (honestly approximate, not claimed as stock cloud data):**

- **Reference mean `M` for `Relative` (local estimator in `Vendor`, compared
  with newly verified server behavior):**
  - **Current `Vendor` code (post-fix):** target windows `M1` = mean over
    `[yesterday 13:30 local, today 24:00 local)` and `M2` = mean over
    `[today 13:30 local, tomorrow 24:00 local)`, with `reference = M1` for slots
    before `t_1330` (`13:30` local, slot index `54` on non-DST 15-min days) and
    `M2` at/after `t_1330`. Each reference mean first uses
    `vendor_prices::complete_window_mean(&spot_sorted, …)` (**pure local spot
    only, requiring every quarter slot present** so tariff-inclusive host
    prices are never averaged into `M`); only on an incomplete spot window does
    it fall back to `local_reference_mean` on `combined` (spot-preferred with
    host fallback on the `m_today` lattice, else 24 h day mean). Two related
    fixes in the same code:
    - `spot_sorted` now keeps **all finite spot prices including `<= 0`**
      (previously `p > 0.0` dropped negative spot prices into host fallback).
    - Host `input.prices` import prices (`EUR/kWh` per `PlannerInput` contract)
      are scaled **×1000 to `EUR/MWh`** before use as host fallback alongside
      cached `eur_mwh` spot — previously host fallback mixed per-kWh values
      (~0.1) with per-MWh spot (~100), which pinned `tanh` `Relative` at ~`-100`
      on any host-fallback slot. Per-slot host fallback is still used only when
      local spot lacks a slot.
    - `prices::refresh_keep` now also fetches **yesterday's delivery day once**
      into the per-day cache when that day file is not already cached on disk
      (steady state = zero extra HTTP requests; cached past days are never
      re-fetched; failure is best-effort and never fails today's refresh).
      This closes the fresh-install / cache-gap path that triggered the `m1`
      today-mean fallback cliff (61.5% action flips on narrow bands below).
    On Snapshot A's Nov 25 prices the two-segment local `M` estimator
    reproduces `Relative` to ~0.11 pp RMSE. On the FI held-out trace alternative
    references (single `M1`/`M2`, rolling/day/2-day/3-day/5-day means) all scored
    materially worse, so the two-segment estimator was retained; the hardcoded
    `13:30` local split vs server-varying `k` remains a residual approximation
    (not changed because observed server `k` varied across days: `59` on Dec 5
    and Dec 26, `54` on phone Dec 29).
  - **Proven server provenance of `prices_data_v6` (`Relative` and `Absolute`):**
    in 2.36.8 ELF the battery fetches `/bmt/get-electricity-price-percents-v2`
    via `bhsdk.(*bh).GetElecPricePercentsOfFlexTimeUnit` (`0x5c52c8`; HTTP POST
    path string `/bmt/get-electricity-price-percents-v2`, request
    `GetElecPricePercentsV2Req` `{Day, DeviceID, Model, Month, Year, Page,
    PageSize}` — `PageSize` `0x8c` = 140 in `updater/fetcher.NewPricesFetchFunc.func1`
    `0x7ba6ac`, paginated `math.Ceil(Total/PageSize)` pages). The response struct
    `GetElecPricePercentsV2Rsp` (`0x1d3d4f8`, 32 B) is `{Total int, PriceGap int,
    Relative []float64 @8, Absolute []float64 @20}`. The fetcher concatenates
    the two parallel `[]float64` slices across pages and `updater.fetchAndSetTodayData`
    (`0x7b4c84`) / `fetchAndSetTomorrowData` pair them verbatim into
    `pricetypes.PriceValues{Relative: rel[i], Absolute: abs[i]}` (16-byte struct
    `0x1d0258c` — pure `vldr`/`vstr` copies at the same index `i`, **no
    arithmetic**) → `PricesData.SetTodayData` (`0x7b716c`, `Daily{Prices,
    Size, Time}`) → LevelDB `prices_data_v6` (`Curr`, `Next`). There is **no
    Go `math.Tanh` in the `bmt-go` symbol table** (only `modernc.org/libc.Xtanh`
    from SQLite's C library). **Conclusion: `Relative`, its `M1`/`M2` reference
    means and its segment split slot `k` are computed server-side and stored
    verbatim on the gateway** — `k` is not computed on the battery from a fixed
    13:30 clock rule.
  - **Snapshot B (`prices_data_v6`, Dec 5, 192 slots — exact fit):**
    - `Relative[i]` equals **`round4_half_away_from_zero(100 * tanh(Absolute[i] /
      M_seg - 1))`** for **192/192 slots exactly** (`M_seg` piecewise constant).
    - Split slot is **`k = 59` (`14:45` local today)** — slots `i < 59` use `M1`,
      slots `i >= 59` (through tomorrow 23:45, end of the 192-slot `Curr`+`Next`
      array) use `M2` — **not** `k = 54` (`13:30`). Verified in self-contained
      unit test `real_dec5_relative_uses_tanh_with_1445_split_not_1330` in
      `app/src/vendor_prices.rs`.
    - **Vivid real-world impact of the `k` boundary on slot sign:** slot 58
      (`14:30` local) has `Absolute = 3.13` SEK/kWh and true `Relative =
      -19.5152` (`< C2 = -18` → last slot of charge block 0); slot 59 (`14:45`
      local) has `Absolute = 3.2211` SEK/kWh — only 2.9% higher price — yet true
      `Relative = +8.5259` (`> S1 = -16` → discharge block 1). That 28.04 pp jump
      in `Relative` across a nearly flat price boundary is caused by `M`
      dropping from `M1 = 3.9012` to `M2 = 2.9675` at `k = 59`. Conversely,
      evaluating slot 58 with `M2` would give `Relative = +5.4713` (above
      `S1 = -16`, discharge side instead of charge `< C2`) and evaluating slot
      59 with `M1` would give `Relative = -17.2591` (inside the `[-18, -16]`
      skipped middle band → `NO_BLOCK` `Allowance = 0` instead of discharge) —
      so applying the wrong segment mean changes slot classifications
      completely.
    - `M2` = **`mean(Absolute[59:192])`** = `mean(A[k:])` over `[today 14:45,
      tomorrow 24:00 local)` = **`2.967478947368` SEK/kWh**, inside its
      rounding-consistent interval `[2.967478944320, 2.967479049033]` — exact
      match to the phone `rpn` closed form `M2 = mean(p[k:])`. (Not
      tomorrow-only mean `mean(A[96:192]) = 2.901580`.)
    - `M1` consistent interval from slots `0..58` is
      **`[3.901223595353, 3.901223749193]` SEK/kWh** (midpoint `3.901223672`);
      `M1` midpoint together with `M2 = mean(A[59:])` gives **192/192** exact
      `round4` values. Cross-checking against public Nordpool SE4 SEK day-ahead
      spot for Dec 4 (fetched keyless offline for this analysis, not committed):
      on Dec 5 SE4 User's `Absolute` equals Nordpool SEK spot SEK/kWh to within
      **max `0.00014` SEK/kWh** (`mean diff ~5e-5`), and the **139-slot window
      `[yesterday 13:15 local, today 24:00 local)`** (43 yesterday slots
      `s = 53..95` + all 96 today slots, `N = 139`) has mean `3.9012214` — within
      `2.2e-6` SEK (`0.00006%`) of true `M1` (consistent with 4-decimal spot
      rounding), matching the `/139` rational denominator observed for phone
      `rpn` `M1` on Dec 29. (A simple `[yesterday 14:45, today 24:00)` 133-slot
      window gave mean `3.7751`, `-3.2%` below true `M1`, so the 139-slot /
      `13:15` window fits better here; exact universal `s(k)` formula across
      days still not proven — phone Dec 26 had `/133` denominator at `k = 59`.)
    - By analogy with phone `rpn` (where `k` tracked cached-plan generation
      boundary and varied across days: `k = 54` on Dec 29, `k = 59` on Dec 26),
      `k = 59` on Dec 5 and `k = 59` on phone Dec 26 suggest server generation /
      segment timing varies by day rather than being fixed at 13:30. Caveat:
      `prices_data_v6` `Daily` has only `{Prices, Size, Time}` (no generation
      timestamp field), so linking `prices_data_v6`'s `k` directly to generation
      time is **inferred by analogy**, not proven from a timestamp field.
  - **Snapshot A (`prices_data_v6`, Nov 25 `Curr` only, `Next` empty):** all 96
    `Curr` slots (`0..95`) share **one single constant `M`** (interval
    `[3.052732331206, 3.052732407264]` SEK/kWh, midpoint `3.052732369`; ~1.06%
    above `mean(A[0:96]) = 3.02082` — not today's mean, so not `M2 = mean(A[k:])`
    over a suffix starting within `Curr` where `M` equaled today's mean).
    Consistent with all slots receiving `M1` when only one day's prices were
    present (`Next` empty) or a single-segment server response for that partial
    window; exact server branch cannot be proven from client ELF because `M` is
    computed server-side. Even there `tanh` with constant `M` matches 96/96 to
    `round4` (interval width `7.6e-8` SEK).
  - **Offline error decomposition of `Vendor`'s fixed-`13:30` local `M` on Dec 5
    prices** (on SE4 User's Dec 5 `Absolute` values = Nordpool SEK spot to
    `~0.00014`):
    - With `Vendor`'s **normal 13:30 `M1` window `[yesterday 13:30, today 24:00)`
      on Nordpool spot with yesterday cached**: `m1 = 3.8811` (only **`-0.52%`**
      from true `M1 = 3.9012`), `m2` fixed-`13:30` window = `2.9670`: **RMSE
      3.78 pp** and **5/192** mismatches on `Relative` threshold flags — all 5 in
      slots `54..58` (`13:30`–`14:45`), **0** in slots `0..53` (same as with exact
      true `M1` + `k=54`). With `m1` on the same window but moving split to true
      `k = 59` (`m2 = mean(A[59:])`): **RMSE drops to 0.19 pp and band flips to
      0/192**. So when yesterday's spot is cached, `m1` window is already close;
      the main residual is the hardcoded `13:30` vs server `k = 59` split.
    - With **`m1` fallback** to today's 24 h mean (`2.939511` when yesterday
      prices are missing from `combined`, vs true `M1 ≈ 3.901224` — ~25%
      underestimate of `M1`): **RMSE 12.67 pp** and **59/192 slots flip at least
      one `C1/C2/S1/S2` threshold comparison** (54 in slots `0..53` from `m1`
      fallback, 5 in slots `54..58`). Mechanism: smaller `m1` (`2.94` vs `3.90`)
      makes `p/M1` closer to 1, so morning `tanh` `Relative` collapses from
      ~`-28` (true charge `< -18`) toward ~`-5` (middle band → hold). Through
      exact `linrules` `price_track_calc` this `m1`-fallback-only change flips
      the current Charge/Discharge/Hold action on **61.5%** of `(slot, SoC)`
      grid states on the `-18/-16` template (see measured ablation below), vs
      **8.0%** action flips for local `M` alone when yesterday's spot is cached.
    - Practical interpretation: narrow bands like Snapshot B's `[-18, -16]`
      (2 pp span) amplify multi-pp `Relative` shifts. Ensuring yesterday's public
      spot is always cached (prefetching public Nordpool days back 2–3 days on
      demand rather than relying on existing cache files) avoids the severe
      `m1`-fallback cliff; the remaining normal-cache `M` error is mainly the
      fixed `13:30` vs varying server `k` split.
- **Threshold template (`C1/C2/C3/S1/S2`):** defaults `STOCK_C1 = 0`,
  `STOCK_C2 = 0`, `STOCK_C3 = 0`, `STOCK_S1 = 5`, `STOCK_S2 = 5` (originally from
  phone/cloud settings input `vendor_cloud_plan_input.json`; defaults kept so
  unconfigured plans and §2.11 FI calibration are unchanged), overridable via
  the advanced `c1`/`c2`/`s1`/`s2` planner settings (`C3` is unused by
  `price_track_calc` and stays `0`), used for both `TimeBlockers.update`
  (`C2`, `S1`) and `FactorInputs.buy_price` flags — not
  the un-imported `NewSegments` defaults `[-40,-10,0,20,40]`. Real on-battery
  `st_price_track.RelativePrice` values observed in stock snapshots/logs differ
  from these and from each other: Snapshot A had all-zero `0,0,0,0,0`
  (`PriceName: ""`, §2.8 item 3), Snapshot B had `-18,-18,0,-16,-16`
  (`PriceName: "Sweden SE4"`, `TemplateType: "Default"`, §2.8 item 4(b)), and the
  pre-2.34.15 `explain lin` log had `-8,-8,0,-3,10` (`Default`). `TimeBlockers.update`
  puts `p < c2` into charge blocks and `p > s1` into discharge blocks, skipping
  the inclusive band `c2 <= p <= s1` (`allowance.rs` — strict `<` and `>` at
  boundaries, though Snapshot B's 13 skipped values all happened to lie
  strictly inside `(-18, -16)`). Under `Vendor`'s `C2=0, S1=5` the skipped band
  is `[0, 5]` (5 pp wide) and splits sit at `0`/`5` instead of `-18`/`-16`
  (2 pp band `[-18, -16]`), producing different block partitions. `Vendor`
  does not automatically read `st_price_track` at runtime; users matching a
  specific unit enter its measured `RelativePrice` in the `c1..s2` settings.
- **No-PV MPPT / reserve classification:** `MpptEfficiency = 1` (exact
  `CalcEfficiency` no-PV branch), `ReservePeakShavingKind = 0`, non-balancing
  `GetActualSocConditions = (true,true)`. Effective local reserve thresholds:
  `LowProt=2`, `LowWarn=7` from the snapshot
  `ReserveThresholds.Filtered` fields (the `Template`/`NewSegments` defaults
  and stock `Original` low fields are `LowProt=5`, `LowWarn=10`; follow-up RE
  shows exact-default `Original` buffers 5/10/74/17 score worse on FI, which
  may use a filtered/displayed SoC scale; 2/7 remains an FI-calibrated local
  approximation selected on all 12 leave-one-day-out folds, not direct stock
  `Original` equivalence — in opt-in `reserve_hysteresis` mode exact
  `SegmentBuffer` bands with `LW=10, LP=5` replace this stateless tier table,
  see below); emergency = host reserve floor (`input.reserve_percent`,
  clamped 5..95, host safety); `smart` = `max(smart_reserve setting (default
  STOCK_SMART_DEFAULT=76), emergency + 1)`;
  local `plenty` cut point `98`. Local `reserve_kind` (`vendor_planner.rs`) is a
  **stateless** pure function of `(soc.round(), emergency, smart)` returning
  `0x800`/`0x001`/`0x002`/`0x004`/`0x008`/`0x010`/`0x020` tiers. Stock instead
  computes `ReserveKind` from **`Original` (or `Balancing`) `ReserveThresholds`**
  via **stateful `SegmentBuffer` comparer buffers** (`initReserveBuffers`,
  `SegmentBuffer` upper/lower threshold history across ticks) where `GetSmart`/
  `GetEmergency` read `Original.Smart`/`Original.Emergency`. On Snapshot B
  `Original.Smart/Emergency` = `27`/`12` (`srt`/`ert` `25`/`10` via
  `UnDecorateSOC`/`calcOriginalSoc`, with `UpdateReserveByMode` clamps
  `Original.Emergency >= 10` and `Original.Smart <= Original.Plenty`), whereas
  `Template.Smart = 76` is only the un-overridden cloud template reserve — so
  `Vendor`'s `smart = 76` keeps SoC values in `(12, 76]` in tier `0x008` (`smart`)
  that stock classifies against `Original.Smart = 27`. `GetPeakShavingC`
  discharge-budget/soc-cond floor in `Vendor` is `max(emergency,
  STOCK_PEAK_SHAVING_C=10)` on host `reserve_percent`; stock `GetPeakShavingC`
  with peak shaving disabled returns `Original.Emergency` itself (`12` on
  Snapshot B, not raw user `ert` `10` and not `PS.C` `23`).
- **Block allowance budgets:** `MaxSoc` = host `max_soc_percent` clamped to the
  planning floor; charge power = host `charge_limit_w`; discharge power =
  `discharge_power_for_block` over the remaining block offsets. When
  `local_power_forecast` is on (default) and `input.history` covers all 7 prior
  local days in every hour-of-day bucket, `Vendor` computes stock-like
  `PowerForecastData.DisChargePower[24]` locally as the mean `Sample.load` per
  local hour-of-day over `[today 00:00 − 7×86400, today 00:00)` and passes
  `ForecastDisChargePower` hour indexing `(off / slice_per_hour) % 24` with
  `DiscountCoefficient = 0.85` (observed `0.85` in both SE4 and FI persisted
  `power_forecast` values). When history is incomplete or the setting is off,
  it falls back to stock's exact `100 W` behavior (zero forecast values). With
  the `100 W` fallback discharge `A` is large and discharge allowance is mostly
  block membership; with populated `power_forecast` `A` is smaller and rations
  discharge slots by price rank (and now gates which slots become `M3P3`
  physical discharges under the `Limp` policy mapping below — §2.10.1, §2.11).
  Snapshot B shows a populated stock `power_forecast` (`DisChargePower` mean
  `1,206.83`, `DiscountCoefficient = 0.85`) makes `A` small enough to ration
  discharge slots by price rank (§2.8 item 4(f) table: 29/36 today slots allowed
  at SoC 20% vs 36/36 under 100 W). Also note a structural evaluation difference:
  stock `GetAllowance()` queries only the **current** `now` offset `x ∈ 0..95`
  on each tick, whereas `Vendor` builds a 48 h `PlanSlot` table and calls
  `calc_allowance_with_budgets` for **each future slot `i`** with `offset = i`
  (`0..191`) and simulated SoC — inherent to turning a reactive per-tick gate
  into a forward plan, but distinct from stock's tick-by-tick behavior.
- **Additional conditions and PV/VPP factor flags:** `socAdditionalCondition`
  and `surplusAdditionalCondition` use the exact formulas from §2.4.5 (both
  boolean-exact vs ELF on 1,105/1,105 FI slots for the given inputs). Stock
  `load24` is `PowerForecastData.DisChargePower[(H+h)%24]` (rotated with modulo
  24) and stock `solar24` is `solar_forecast.Items[H+j]` (no modulo wrap on
  `Items`); `Vendor` passes **`load24 = []` (all zeros)** together with **host
  `input.pv`** as `solar24` — mixing zero load with nonzero PV can overstate
  `ProvideNetEnergySurplusEnergy` and `surplusAdditionalCondition` compared
  with stock where `power_forecast.DisChargePower` (household load proxy, e.g.
  `674`/`1,017 Wh` at hours 13/14 on Snapshot B) offsets solar. On Snapshot B
  specifically, stock `ProvideNetEnergySurplusEnergy() == 0` for all hours,
  which reduces `socAdditionalCondition` to its `rel > S1` price-window form.
  Other factor flags in `Vendor` are fixed or host-derived rather than stock
  settings: `is_third_party_pv: false` hardcoded (stock `IsThirdPartyPv` =
  `Pv.GetType() == 1` — **true** on Snapshot B and in the correspondent's log,
  and third-party PV gates `Rule` branches and `M2PVConditions`),
  `m2pv_conditions: false`, `is_pv_prefer_load: false` (stock true when
  `DistPreferences["ai"] == 2`, as on Snapshot B), `is_selling_protect_limited:
  false`, and `is_sell_back_to_grid_enabled: input.sell_from_battery` (stock is
  `VirtualPowerPlant.IsEnabled() && !SellingProtect.IsLimit()` — false on
  Snapshot B where VPP `toggle` is false; with `MpptEfficiency=1` its main
  `Vendor` effect is limited, while on third-party PV / strong-MPPT machines
  stock `is_third_party_pv`/`is_sbtg_enabled` also steer rule/policy branches).
  `IsEvCharging` is false in `FactorInputs` (stock HP5000-only
  `GetAdvanceStatus == 2`) while `ev_slots` still suppresses output locally.
- **`Limp` `(mode, policy)` → `PlanSlot` (post-0.40.1 `psyche`-aware mapping):**
  `M2` (`mode == 2`, `psyche` `chargeBattery...` handlers) → `Charge` limited by
  host `charge_limit_w`, host `max_soc` room, and calibrated SoC-band caps at
  stock reserve cut points (`<=7%`: 1.5 kW, `<=76%`: 8.5 kW, `<=98%`: 6.0 kW,
  `>98%`: 1.3 kW); **`M3` (`mode == 3`) discharges only when post-`ensure*`
  `Limp.policy == 2` (`M3P3` label)** (`psyche` `fullEffortLoadWithoutSell`
  handler) and otherwise maps to `Idle` (battery `0 W` hold on non-backup houses,
  where `ensureLoadPower` = 0); discharge watts are limited by host `load` /
  `load_now_w` (or a 1.5 kW calibrated prior when no load is available) and host
  discharge limit/SoC floor; `M1`/`M4`/`M5` → `Idle` in the no-PV baseline.
  Pre-0.40.1 `Vendor` mapped every `M3` to `Discharge` regardless of `policy`,
  which our independent Unicorn runs of 2.36.8 `psyche` handlers showed is
  **wrong** for `M3P1`/`M3P2` on houses with `ensureLoadPower == 0` (§2.10.1).
  `PlanSlot.power_w` sign is positive=charge, negative=discharge; all
  `Vendor` `Discharge` slots carry `sell_w = Some(0.0)` so the host's
  house-following zero-export dispatch runs even when host
  `sell_from_battery` is `true` (stock M3P3 `fullEffortLoadWithoutSell`
  follows load and never exports battery power to grid). The band caps
  and discharge power mapping remain calibrated local approximations (stock
  `LInControl` carries mode/policy while `psyche` or HP5000 MCU maps them to
  power setpoints). Host `forced_idle` and `ev_slots` suppress charge/discharge;
  slots are 48 h from local midnight and unavailable future prices error rather
  than inventing data. Stock `State.Soc` is an integer uint16; local SoC is
  rounded to integer percent before threshold/band checks.
- **Scheduled path note (why `Vendor` runs `linpricetrack` even when stock runs
  `linscheduled`):** stock `linscheduled` (index 23) preempts `linpricetrack` on
  every tick where the active schedule (`Traditional` when `IsScheduledMode()`,
  else AI `ReserveScheduledAi.GetByTime`) validates (`scheduledType` 4 or 16).
  Both real DB snapshots examined here actually had valid AI schedules active
  in part of the day: Snapshot A's real `/root/db/db` had fresh non-`-128` AI
  hours 15–23 covering archive time (~`17:59`–`18:31` local, §2.8 item 1), and
  Snapshot B had a fresh 24 h AI schedule imported by `0x1A` at 16:15 local
  covering 100% of quarters until next-day 16:15 (`0` hold quarters and `-10`
  discharge quarters, §2.8 item 4(a)). `Vendor` nevertheless plans only with
  `linpricetrack` because `PlannerInput` carries no local AI/traditional schedule
  table or `st_reserve_mode` and `Vendor` is scoped to emulating `linpricetrack`
  — a documented scope boundary, **not** because stock `linscheduled` was invalid
  in those snapshots. The exact hysteresis helper (`scheduled_limp`) is
  retained and unit-tested in `vendor_planner.rs` using `vendor_hysteresis` so a
  local schedule source can drive `linscheduled` SoC hysteresis later without
  changing stock rule semantics. (Any such future integration must also model
  `CheckScheduledType` mode gating, per-quarter `-128` vs `0` distinction, 24 h
  `UpdateAt` freshness and quarter-by-quarter interleaving with `linpricetrack`
  on `-128`/stale slots, and `linscheduled` ignoring `Allowance`). Per project
  decision, `linscheduled` schedule-block emulation is intentionally **not**
  planned for `Vendor` (lce steers AI-mode units via MQTT/HA directly).

- **Measured offline ablation of shipped `Vendor` current actions (Dec 5 SE4 inputs
  and Window B rolling runs; scratch harness outside repo, no runtime change):**
  - Method: real `build_vendor_plan` from `vendor_planner.rs` (its current-slot
    `now_intent` verified to match a tick-level replica using the exact same
    `FactorInputs` and `price_track_calc` on **4,416/4,416** grid points) compared
    against a stock-like `linpricetrack` reference that calls the **same** exact
    `linrules::price_track_calc` (`allowance` and `vendor_prices` repo functions
    likewise) but is fed stock-like runtime inputs instead of `Vendor`'s local
    substitutions. Grid: `96` today quarter offsets `x` × `SoC` `5..95` step 2 =
    **4,416 states**, `capacity_wh = 15,808` (illustrative), `max_soc = 100`,
    charge power `10,800 W`, `reserve_percent = 10` on `Vendor`, action class
    `Charge` / `Discharge` / `Hold` (`Limp` mode `2`/`3`/other, or `now_intent`).
    Stock-like reference inputs from Snapshot B Dec 5 LevelDB: true
    `prices_data_v6` `Relative` and `Absolute` (`Absolute` verified = Nordpool
    SEK spot within `0.00014`), `RelativePrice` from `st_price_track` (two
    scenarios: Dec 5 `-18,-18,0,-16,-16` and pre-2.34.15 log `-8,-8,0,-3,10`),
    stateless band classifier on `Original` reserve thresholds `27/12`
    (`Plenty` 98, `LowProt/Warn` `5/10` — **labeled stateless approximation** of
    stock's stateful `SegmentBuffer` `ReserveKind`), `GetPeakShavingC = 12`,
    `Allowance` with real `power_forecast` × `0.85`, `st_pv`/`VPP` flags
    (`is_third_party_pv = true`, `is_pv_dist_prefer_load = true`,
    `is_sbtg_enabled = false`) and stock `load24`/`solar24` in conditions with
    stock `S1` (`M2PVConditions` held `false` since `Dual`/voltage unknown).
  - **Overall current-action agreement of `Vendor` vs this stock-like reference:**
    - Dec 5 template (`-18,-18,0,-16,-16`): **81.7%** (18.3% of states differ).
    - Other-log template (`-8,-8,0,-3,10`): **87.3%** (12.7% differ).
  - **Errors are asymmetric (conservative hold bias, virtually no direction inversions):**
    - Dec 5 template confusion (rows = reference action, cols = `Vendor` action,
      columns `Hold / Charge / Discharge`):
      - Ref Hold (1,933): `1,749` hold, `160` charge, `24` dis.
      - Ref Charge (971): `75` hold, `853` charge, `43` dis.
      - Ref Discharge (1,512): **`504` hold, `0` charge, `1,008` dis** — `Vendor`
        turns **33% of reference discharge states into Hold**, and **0% into
        Charge** (no discharge→charge inversions).
    - Other-log template: Ref Hold (2,213) → `2,016 / 124 / 73`; Ref Charge
      (1,047) → `108 / 889 / 50`; Ref Discharge (1,156) → `204 / 0 / 952`
      (`Vendor` misses ~18% of reference discharges into Hold, 0 to Charge).
  - **Single-substitution ablations (flip fraction vs stock-like reference on
    4,416 states, Dec 5 template / other-log template):**
    - Only `C1..S2` set to `Vendor` `0,0,5,5` (and `tb` `C2/S1`): **12.5% / 6.5%**.
    - Only `Relative` set to `Vendor` local `13:30` `M` on Nordpool spot (yesterday
      cached): **8.0% / 7.6%**. (Pure `m1` today-mean fallback on identical
      `Absolute` prices with yesterday missing: **61.5%** action flips on the
      `-18/-16` template.)
    - Only reserve/`psc`/`rk` set to `Vendor` host reserve (`10%` → `psc=10`) and
      `smart = 76` stateless tiers instead of `Original` bands: **1.6% / 8.7%**.
    - Only `Allowance` discharge budget set to `Vendor` `100 W` fallback instead
      of real `power_forecast` budget: **0.0% / 0.0% current-action flips** on
      this grid — even though `AllowDischarge` counts changed in §2.8 item 4(f).
      `linrules` scoring/policy output absorbs budget shifts into score/label
      changes without changing `Limp.Mode` action class on these states — an
      empirical correction of our earlier expectation that `power_forecast`
      fallback would flip many modes.
    - Only PV/VPP flags (`is_third_party_pv`, `is_pv_prefer_load`) switched to
      `Vendor` values, or only `soc/surplus` condition inputs (`load=[]`,
      `solar=[]`, `S1=5`) switched: **0.0% / 0.0%** current-action flips alone
      on this grid (they can still affect policy labels/powers or other branch
      combinations not present here).
  - **Code defects surfaced and subsequently fixed in `build_vendor_plan`:**
    (1) `spot_sorted` filtered spot prices with `p > 0.0`, so negative published
    spot prices were treated as missing and fell back to `input.prices` host
    import or errored `"Vendor: missing price at slot"`. In Window B B2,
    **69/658 quarters (10.5%)** have Nordpool SEK spot `<= 0` (133/658 `< 0.05`),
    and feeding `input.prices` a `0.4 SEK/kWh` host markup on fallback changed
    pre-fix `Vendor` B2 `now_intent` class counts (`256/211/184` → `311/162/178`).
    **Fixed:** filter is now `p.is_finite()` (negative/zero spot kept).
    (2) Found while fixing (1): host `input.prices` import prices are `EUR/kWh`
    (`~0.1`) while cached `spot` slots are per-MWh (`~100`), and host fallback
    previously used raw `imp` unscaled — a latent **1000× scale mismatch** on
    partial-spot fallback. **Fixed:** host import scaled `×1000` to per-MWh.
    (3) `m1`/`m2` could mix host tariff prices with spot in `combined`; now
    complete-window **pure-spot** `complete_window_mean` is used first, and
    `prices::refresh_keep` caches missing yesterday once to avoid `m1` today-mean
    fallback. Unit tests cover each of these regressions.
  - **Rolling `Vendor` on Window B quarters (Nordpool SEK spot, real `soc_pct`,
    real `house_load_w` in `input.load`, `capacity_wh = 15,808` illustrative,
    `reserve_percent = 10` primary and `13` sensitivity, host spot markup `0` and
    `0.4` sensitivity):**
    - During `Override` (HA-scheduled) quarters, stock mostly held/discharged
      modestly per HA slots, whereas `Vendor` planned active `Charge` or
      `Discharge` on ~49% of B1 quarters (`hold/charge/dis` = `228/113/114` out of
      451) and ~60% of B2 quarters (`256/211/184` out of 645). Agreement of
      `Vendor` current action with observed `ΔSoC` 3-class direction was only
      **~49–61%** (60.1% B1 at ±1% markup 0, 49.1% B2 at ±1% markup 0 — rising to
      ~52.7% at markup 0.4). Expected because `Vendor` models `linpricetrack`
      while stock was in `linscheduled` AI schedule mode — i.e. **`Vendor` is not
      a drop-in prediction of stock execution whenever AI/HA schedules drive the
      battery**, and running `Vendor` alongside an active HA `0x1A` controller
      would also conflict with HA's schedule.
    - On the few quarters overlapping `Internal` / HA-off (`n` tiny: 5 quarters
      with ≥7.5 min non-Override across B1+B2), `Vendor` matched observed SoC
      direction on at most ~1: e.g. B1 `2026-12-20 10:30` (`Internal` ~13.5 min,
      observed `ΔSoC = -3%`) `Vendor` planned `Charge` (`~4 kW`); B1 `13:30`
      (`Internal` ~13.5 min, `ΔSoC = -1%`) `Vendor` `Idle` (closest match); B2
      `2026-12-23 10:45` (`ΔSoC = 0%` at SoC 4%) `Vendor` `Charge` (`1.5 kW`);
      and B2 `2026-12-23 11:30` (full-quarter HA-off `Internal`, spot
      `1.83 SEK/kWh` = 66th percentile of that day's Nordpool spot, stock grid-
      imported ~8.4 kW and charged `+9%` SoC) `Vendor` planned `Idle` (`0 W`).
      Caveat: `battery_reported_plan_source == "Internal"` is the integration's
      label, **not a proven `linpricetrack` label** — grid-charging at the 66th
      percentile spot price suggests traditional schedule or another internal
      mechanism rather than cheap-price `Rule2` `linpricetrack` charging.
  - **Post-fix re-measurement on the same Dec 5 4,416-state grid** (identical
    reference definition; `spot` passed in per-MWh units, `input.prices` per-kWh;
    `Vendor` code with the negative-spot, MWh-scaling, pure-spot `M` and setting
    changes applied):
    - **Default settings (`c1..s2` = `0/0/5/5`, `smart_reserve` = `76`):**
      unchanged agreement **81.75%** (`-18` template) and **87.34%** (`-8`
      template) with identical confusion matrices — defaults were deliberately
      preserved so existing behavior and §2.11 FI calibration do not shift.
    - **Advanced settings set to the measured template `C1/C2/S1/S2`, default
      `smart_reserve=76`, host `reserve_percent=10`:**
      - `-18,-18,-16,-16` → agreement **90.51%** (from 81.75%); reference
        discharge row becomes **`0 hold / 0 charge / 1,512 discharge`** —
        **missed discharges (ref discharge → hold) drop from `504` (33.3%) to
        `0` (0%)**! Residual is then charge-side (`ref hold → V charge = 124`,
        `ref charge → V charge/dis = 712/215` confusions in rows hold/charge).
      - `-8,-8,-3,10` with `smart_reserve=76` → **83.79%** (worse than `0/5`
        default on this template because `smart=76` mismatches `rk` on wide
        `-3`/`10` bands — showing `smart_reserve` must also be set when
        thresholds come from a unit with `smart` ≠ 76). Adding
        **`smart_reserve=27`** (`Original.Smart` scale) → **90.85%**, with
        reference discharge row **`0 hold / 0 charge / 1,156 discharge`**
        (missed discharges **`204` → `0`**).
    - **Settings + host `reserve_percent` matched to unit `Original.Emergency`
      (`12%` → `peak_shaving_c = 12`, matching `GetPeakShavingC`):**
      - `-18` settings (`-18/-18/-16/-16`, `smart=27`, `reserve=12`): agreement
        **91.98%** (`4,062/4,416`), reference discharge row **`0 / 0 / 1,512`**
        (0 missed discharges), reference hold row `1,809 / 124 / 0` (**0 false
        discharges from hold**).
      - `-8` settings (`-8/-8/-3/10`, `smart=27`, `reserve=12`): agreement
        **92.44%** (`4,082/4,416`), reference discharge row **`0 / 0 / 1,156`**
        (0 missed discharges), reference hold row `2,089 / 124 / 0` (**0 false
        discharges from hold**).
      - **Decomposition of that remaining ~7.6–8.0% divergence — it is 100%
        the `k` split, not reserve tiers or budget:** re-running real
        `build_vendor_plan` with only the local `M` split moved from fixed
        `t_1330` (`k = 54`, `13:30`) to Dec 5's true server split `k = 59`
        (`14:45`) on the same 4,416-state grid (same measured `C1/C2/S1/S2`
        settings, same `smart=27`/`reserve=12`, same pure-spot `M1` window):
        agreement becomes **100.00% (`4,416/4,416`, confusion matrix identity
        diagonal)** on **both** `-18` and `-8` templates (whether `m1` window
        stays `[yesterday 13:30, today 24:00)` or uses `[yesterday 13:15, ...)`).
        Mechanism: slots `54..58` (`13:30`–`14:45`) are `< k = 59` in stock so
        stock scores them with `M1` (`≈ 3.90`), whereas fixed `13:30` `Vendor`
        scores them with `M2` (`≈ 2.97`); the lower `M2` raises `p/M - 1` and
        shifts `Relative` sharply upward on narrow `[-18, -16]` bands (all 5/192
        band flips live in `54..58`, zero outside). The remaining `k` error is
        therefore **server cached-plan generation timing**, not local reserve,
        budget or PV-flag inputs on these states.
  - **Why `k` varies (server generation time, matching late next-day price
    availability):** on phone `rpn` cached plans, `k` was already verified to be
    **the first time-unit slot at/after the server cached plan's generation
    timestamp** (`k = 54` = `13:30` local on Dec 29 `v2-minute`, `k = 59` =
    `14:45` on Dec 26, `k = 13` hourly `13:00` bucket on `v3` — §1.7). Dec 5
    on-battery `prices_data_v6` has `k = 59` (`14:45`) as well. Consistent with
    delayed Nordpool day-ahead publication or delayed vendor server fetch /
    plan-build: on days tomorrow's prices reach the vendor server late, its
    cached plan generation slips from ~`13:30` to e.g. `14:45` and `Relative`
    switches from `M1` to `M2 = mean(p[k:])` at that later slot. Implications:
    - Past days' exact `k` cannot be reconstructed from public Nordpool prices
      alone (it depends on vendor server generation timing), though `M1`/`M2`
      functional form is exact (`tanh(p/M - 1)`).
    - Fetching spot directly from Nordpool means **our own** prices are never
      delayed by vendor server plan generation, but stock's `Relative` band
      edges on a late-generation day remain anchored to that day's server `k`
      (not to `13:30` and not to when lce fetched spot). Fixed `13:30` differs
      from stock only inside `[13:30, k)` on late-generation days (5 quarters
      on Dec 5, `0.95%` max state error even with imperfect `m1` window start).
  - **Why `LowProt/LowWarn` `2/7` vs `5/10` tiers alone change `linrules`
    actions by 0 — and what `SegmentBuffer` actually does:**
    `reserveKindMap` (`reserve_kind_map` in `linrules.rs`) maps
    `0x001 → 1` (protection), `0x002 → 2` (warning), `0x004 → 4` (emergency),
    `0x008 → 5` (smart), `0x010 → 6` (plenty), `0x020 → 7` (fully). With
    `Vendor`'s fixed flags (`mppt_efficiency = 1`, `is_ev_charging = false`) all
    `linrules` `mrk` predicates reduce to **`mrk <= 4` vs `mrk == 5` vs
    `mrk >= 6`** (`< 6`, `<= 5` and `< 7` coincide with these for non-zero
    mapped codes; `mrk == 4` only appears under `is_ev_charging`, and `Rule1`'s
    `mrk` checks sit behind `mppt_efficiency == 3`). Codes `1`, `2` and `4`
    are therefore **one indistinguishable class `mrk <= 4`** to `linrules`, so
    moving `LowProt/LowWarn` inside that class never flips `Limp.Mode` — this
    is structural, not an artifact of the Dec 5 grid.
  - **What DOES cross rule boundaries is hysteresis on `Original` buffer
    edges — now ported exactly as opt-in `reserve_hysteresis` (`false` by
    default):** stock `initReserveBuffers` (`0x7d0220`) builds six bands from
    `Original` `[F, P, Sm, E, Note, LW, LP]`:
    `0x001 (up=LP+2, lo=0)`, `0x002 (up=LW+3, lo=LP)`, `0x004 (up=E+3, lo=LW)`,
    `0x008 (up=Sm, lo=E)`, `0x010 (up=P, lo=Sm-3)`, `0x020 (up=F, lo=P-6)`,
    with `desc` = reverse band order, and `FindCurrentBuffer` (`0x7bbfd8`)
    keeps `currentBuffer` while `curLo <= soc <= curUp` (stateful hysteresis
    with 3 pp overlap zones `E..E+3` and `Sm-3..Sm` between the `≤4`/`5`/`≥6`
    classes: SoC `14` can be `0x004` emergency (`mrk=4`) when rising from below
    vs `0x008` smart (`mrk=5`) when falling from above). `ReserveKind`
    (`0x7d2410`) updates `cache.reserveKind` only when `current.Kind` is the
    concrete `ReserveKind` type (cold-start `soc=0` returns initial `0x800`).
    `SegmentBufferReserve` in `vendor_planner.rs` implements this exact
    machine (`int8` wrapping band math included) plus exact
    `iostate.CalcOriginalSoc` v2 (`0x55fca0`, full 101-entry Unicorn-extracted
    table) and `UpdateReserveByMode` `Original` derivation:
    `Original.Smart = min(calcOriginalSoc(raw srt), Plenty=98)`,
    `Original.Emergency = max(calcOriginalSoc(raw ert), 10)`, `F=100, LW=10,
    LP=5`. In hysteresis mode `smart_reserve` is raw `srt` (e.g. `25` → `Sm=27`)
    and host `input.reserve_percent` is raw `ert` (e.g. `10` → `E=12`), and
    `GetPeakShavingC` (`Original.Emergency` when PS off = `12`) and
    `surplus_additional_condition` (`Original.Smart`) use those exact values.
    Live comparer state persists across ticks via
    `state_dir/segment_buffer_reserve_v1.txt` (atomic temp+rename; validated
    against current bands; continues only within 1 h and not from future
    timestamps; stores both pre- and post-update states so repeated calls at
    the same `now` are idempotent; `state_dir = None` or missing/corrupt/stale
    file → deterministic cold start at current SoC). Default `false` preserves
    FI-calibrated `2/7` stateless behavior and §2.11 results.
    - **Verification:** unit test
      `segment_buffer_matches_elf_reservekind_vectors` replays **8,472 real
      2.36.8 ELF `ReserveKind` (`0x7d2410`) outputs** across 6 `Original`
      configs (including SE4 `27/12` and overlapping `Sm = E = 56`) × 8 SoC
      sequences (ramps + LCG walks) with **0 mismatches** (checked-in
      `rk_buf_expected_lcg.hex` holds derived `uint16` enum values only). Offline
      sweeps also verified 14,628 additional ELF vectors with **0 mismatches**
      (23,100 ELF calls total) and all band tables byte-identical to
      `initReserveBuffers`.
    - **Rolling trajectory check on Dec 5 prices (9 initial SoCs × 96 quarter
      ticks = 864 ticks, reference `linpricetrack` `rk` driven by persistent
      `SegmentBuffer`):** persistent stateless `Original` reference vs
      `SegmentBuffer` reference differed on only **0–1 tick per 96** (1 tick in
      864 total); `Vendor` with `reserve_hysteresis = true` (`smart_reserve=25`,
      `reserve=10`, state persisted in `state_dir`) and `k=59` matched the
      `SegmentBuffer` reference on **864/864 ticks (100.0%)**, whereas
      stateless `Vendor` differed on that 1 hysteresis-boundary tick. (The
      static 4,416-state grid above used a stateless `Original` reference `rk`
      because a single static `(slot, soc)` point has no trajectory history.)
  - **Summary verdict after local fixes (pre-`psyche` mapping; superseded for
    `M3` by §2.10.1):** the `~92%` and `100.00%` Dec 5 counterfactual numbers in
    the preceding bullets were measured with `Vendor` still mapping all `M3`
    to discharge and a `Limp.Mode`-class reference, on the `0/5` default or
    measured `C1..S2` settings with legacy `has_additional_load=false` flags
    (`has_built_in_pv=false` restores legacy mode-only discharge via
    `ensureM3P3` as proven below). For the current `psyche`-aware `M3` mapping
    and new defaults see §2.10.1 and §2.11: on Dec 5 counterfactual grid vs a
    `psyche`-physical reference (`mode==3` counts as discharge only when
    `Limp.policy == 2`) with true `Relative`, matched `C1..S2` settings and
    real `pf` budget, legacy mode-only behavior scored `89.97%` and current
    default behavior scores **`91.98%`** (and **100.00%** when reference is fed
    identical local `M` and `pf`).

### 2.10.1 Post-0.40.1 ELF and correspondent cross-checks (`psyche`, `BuiltInPv`, `power_forecast`, `ImportPricesTemplate`)

Triggered by three emails and two attachments from the Finnish correspondent on
2026-12-30 (LevelDB extract of `/root/db/db` copied 2026-12-10 17:13 UTC on
firmware 2.36.8, highest sequence per key plus all retained `st_price_track`
versions, and a 15-min external-meter house load / PV / grid / battery / SoC
CSV for 2026-11-29..12-10). Raw extracts/CSV are **not committed**; derived
metrics and derived block golden vectors only. All ELF facts below were
independently re-checked in `iot-v2.36.8-unpacked.elf` via disassembly and
Unicorn execution (not merely taken from correspondence).

1. **`psyche` policy handlers and physical battery output (Unicorn-verified):**
   - `psyche.LInControl` (`0x86ca74`) and `refreshCurrentModePolicy`
     (`0x86d430`) look up `(Mode, Policy, Flag)` in global
     `map[limp.Limp]psyche.HandlerLimp` at `0x1e7b270` (built by
     `internal/psyche.map.init.0` at `0x84ac98`, 35 `mapassign` entries).
     `limp.Limp` layout is `{Mode u8 @0, Policy u8 @1, Flag u8 @2, Duration
     @4, expiredAt *time.Time @8}` (12 bytes); `Limp.String()` prints `P(Policy+1)`
     (`policy_display = policy + 1`), matching `linrules.rs` raw `policy` field.
     `HandlerLimp` signature is `func(limp.Limp, psyche.MPRunDat,
     *zap.SugaredLogger) psyche.MPProcDat` (`MPRunDat` 152 B, `MPProcDat` 40 B;
     final processed battery power per phase is `MPProcDat.procBat1..3Power`
     `int16` at `+0x18/+0x1a/+0x1c`, negative = discharge).
   - Executing the real ELF handler functions in Unicorn (bump-allocator
     `mallocgc` ABI0 hook, `zap.log` and `DebugInfo` hooked) over meter-field
     sweeps and `MPRunDat` sensitivities gave:
     - `M3P3` (`Mode=3, Policy raw=2`, key `03 02 00`, handler
       `fullEffortLoadWithoutSell` `0x8563b8`): battery discharge tracks
       `dualPower` (+`ensureLoadPower` when nonzero). For `dualPower = +1000`
       W/phase and `ensureLoad = 0` it outputs `procBat = -989 W` per phase
       (exact number reported by the correspondent); `dualPower = 500/1500/3000`
       gives `-494/-1483/-2968 W` (≈`0.989×`), and `dualPower <= 0` gives `0 W`.
     - `M3P1` (`Policy raw=0`, handler `fullEffortEnsureLoadWithoutSell`
       `0x855270`) and `M3P2` (`Policy raw=1`, handler `fullEffortLoad`
       `0x855b34`) output `procBat` proportional to **`ensureLoadPower` only**
       (`ensureLoad=0` → `0 W` even when `dualPower = 2000 W` and `bsensor =
       2000 W`; `ensureLoad=1500` → `procBat = -1500 W` with `inv1 = -1500`).
     - Every other `Mode=3` entry in the map (`Policy raw` `4, 5, 6` = labels
       `M3P5/M3P6/M3P7`, and `Flag = 4` `PV` variants of all `M3` policies) also
       outputs **`0 W` `procBat` at `ensureLoad = 0`** (both `dualPower =
       ±1000 W`).
   - Therefore on a non-backup house (`ensureLoadPower == 0`, `lce`'s modeled
     case) **only `M3P3` physically discharges battery to house load** — and
     `Vendor` now gates `M3` discharge on `pt.limp.policy == 2` (non-`M3P3` `M3`
     → `Idle`).
   - `M3` policy production in `linpricetrack` (`price_track_calc` `0xc98980`):
     - `rule3_match` sets raw `policy = 2` (`M3P3`) on its score-3 branches iff
       `has_bsensor && has_additional_load`, else leaves `policy = 1`
       (returning score 3 with `M3P2` pre-ensure `Limp`).
     - `ensure_m3p3` (`0xc07150`, mirrored in `linrules.rs`) upgrades non-`P3`
       `M3` (`policy != 2`) to `policy = 2` only when `!is_scheduled_mode &&
       is_actual_soc_allow_discharge && !has_built_in_pv && has_bsensor &&
       has_additional_load`. Consequence: on `Rule3` winners (which already have
       `policy = 2` when flags hold) `ensure_m3p3` never changes anything; its
       real effect is on **fallback** (`"default"` `Limp{3,1,0}`, score 0), which
       becomes `M3P3` (discharge) iff `!has_built_in_pv` and `has_bsensor` and
       `has_additional_load`. Otherwise `ensure_p1` (`0xc071f0`) converts
       `policy=1` → `policy=0` (`M3P2` → `M3P1`) unless
       `is_sell_back_to_grid_enabled && !is_buy_price_negative &&
       has_built_in_pv` (keeps `M3P2`) — both hold on non-backup house.
     - Thus **`policy_aware` mapping is identical to legacy mode-only mapping
       whenever `has_additional_load=true, has_built_in_pv=false`** (`ensureM3P3`
       upgrades every `M3` to `policy=2`); settings `has_additional_load=true,
       has_built_in_pv=false, local_power_forecast=false` on current code
       reproduce pre-change `Vendor` exactly (verified `0.8109` / κ `0.6103`
       on FI trace). Also none of the `ensure*` functions except `ensureM2PV`
       modify `Limp.mode`, so `Limp.Mode` and rule scores/winners are unchanged
       by `has_additional_load`/`has_built_in_pv` — they only affect `policy`
       (which is why changing those flags alone changed 0 actions in our
       earlier `Mode` ablations!).
2. **Hardware/product flags in ELF (disassembly-verified):**
   - `product.(*features).BuiltInPv` (`0x54d5b0`) compares model string length
     and bytes: returns **`false` iff model is `"VB1-BAK5-HS10"` (len 13) or
     `"PS1-BAK10-HS10"` (len 14)**, and **`true` for every other model string**
     (`PC1-BAK15-HS10`, `PC3`, etc.) — a product model capability flag, not
     current PV presence. `Vendor` `has_built_in_pv` setting default `true`
     matches Power Core PC models.
   - `product.(*features).BmtMcu` (`0x54d3b4`) compares 6 bytes `'H','P','5','0','0','0'`:
     returns **`true` iff model string == `"HP5000"`**, `false` for all other
     models (`PC1`/`PC3` Power Core have `BmtMcu == false`). This answers the
     correspondent's open question whether PC1 uses `psyche` software handlers
     vs MCU offload: Power Core PC1 is not the HP5000 MCU-offload model.
     (`mcuAdapter.LInControl` `0xccf230` calls `bmtpsdk.Mcu.LInControl` at
     `itab+0x30`; `hermesAdapter.LInControl` `0xccab08` calls `hermes.Hermes.LInControl`.)
   - `linfactors` `HasAdditionalLoad` (`Result` `+0x1c` in `linfactors.Calc`
     `0x81187c`): computed from `ds.Original().Dual` (`iostate.Powers` first
     field `Dual int16` `+0`, fetched via `lin` datasource interface method
     `Original` `itab+0x24`) with `HasAdditionalLoad = (Dual < 0)` — matching
     `iostate.Powers.GetAdditionalLoad` (`0x55fa7c`, returns `min(Dual, 0)`).
     `Phase.GetDualPower` (`0x55fa04`) computes `PowerLIn - PowerBSensor`
     (`+0x16` minus `+0x1c`) when `HasBSensor` (`+0x1e`) is true, else `0` — so
     negative `Dual` indicates additional non-inverter load measured via
     BSensor. `PolicyOption.HasBSensor` is `datasource.HasBSensor()` and
     `PolicyOption.HasBuiltInPv` is `product.Features.BuiltInPv()` (resolved via
     `linpricetrack.handler` struct fields `+0x8`/`+0x0` and `PolicyOption` type
     offsets in `linpricetrack.calc` `0xc98980`).
   - `linfactors.isPvDistPreferLoad` (`0x8125ac`): reads
     `PvDistPreferences["ai"]` byte; `2` → `true`, `3` → `false`, else consults
     `SolarForecast`. FI Dec 10 `st_pv` has `DistPreferences {"ai": 2,
     "scheduled": 3}` and `Type: 0` (`IsThirdPartyPv = (Pv.GetType() == 1)` →
     `false` on FI `Type=0`). `Vendor` keeps `is_pv_dist_prefer_load: false` and
     `is_third_party_pv: false`; setting `is_pv_dist_prefer_load=true` in the FI
     replay changed **0** actions (`0.8380` both in ablation).
3. **`PowerForecastData.DisChargePower` = 7-day hourly house-load mean
   (DB + external meter verified):**
   - FI Dec 10 stored `power_forecast` has `DiscountCoefficient = 0.85`,
     `ExpiredAt = 2026-12-11T00:00:00+02:00`, `DisChargePower[24]` values
     `[2871, 3162, 3636, ...]`. Computing the mean of the correspondent's
     external-meter `house_load_w` per local hour-of-day over the **previous 7
     complete local days** (`Dec 3..Dec 9`, 28 quarter values per hour) gives
     **mean absolute difference 13.18 W** from stored `DisChargePower`
     (independently reproducing his `~13 W` figure). This shows Emaldo's
     `power_forecast` is local 7-day historical load usage per hour of day, not
     an unavailable cloud AI forecast — and is computable locally in `lce`
     from `PlannerInput.history` (`history.jsonl` raw retention default
     `DEFAULT_RAW_DAYS = 30` days, `Sample.load` house net load + EV load).
   - Why `power_forecast` appeared to have `0%` action effect in earlier
     ablations: with legacy mode-only discharge mapping `Limp.Mode` was
     unchanged by budget on those grids (and `allow` budget alone changed `0`
     actions on FI — reproduced `0.8109` both ways in our harness). Once
     `M3` discharge is gated on `M3P3` (`policy == 2`) and `Rule3` only emits
     `M3P3` on slots passing `Allowance` (`allow_discharge`) while fallback
     `M3` holds on `has_built_in_pv=true` units, **`power_forecast` budget
     directly rations physical discharge slots**: `Rule3` matches → `M3P3`
     discharge; `Allowance` denies → no rule scores → fallback `M3` stays
     `M3P2`/`M3P1` → hold. That is why all three (`has_additional_load=true`,
     `has_built_in_pv=true`, `policy`-aware mapping, plus populated
     `power_forecast`) are needed together — each alone changes 0 or negative
     amounts (ablation table in §2.11).
4. **Price template `C1..S2` provenance and `Non-PV` selection (answers the
   correspondent's `C1..S2` question):**
   - Battery fetches **`POST /bmt/get-default-price-percent`**
     (`bhsdk.(*bh).GetPricesTemplate` `0x5c538c` loads literal path
     `"/bmt/get-default-price-percent"`, request struct
     `GetPricesTemplateReq{HomeID string @0, DeviceID string @8, IsMaster bool
     @0x10}` — **no day or area parameters in request**). Response struct
     `GetPricesTemplateRsp{PricesTemplate PricesTemplate @0, SubTemplates
     []PricesTemplate @0x18}`; `bhsdk.PricesTemplate` (24 B) is `{Type string @0,
     C1, C2, C3, S1, S2, PlentyReserve, SmartReserve, EmergencyReserve int8
     @+8..+15, Name string @16}`.
   - `ImportPricesTemplate` (`0x7d3698`) selection (instruction-verified):
     - Calls interface `IsActive()` at `this+0x24` (`itab+0x14`). If **true**
       (`mppt` active): imports main `rsp.PricesTemplate` and writes
       `TemplateType = "Default"` (length 7 literal) at `SegmentsData +0x5c/+0x60`.
     - If **false**: iterates `rsp.SubTemplates` slice (`+0x18` ptr, `+0x1c` len,
       stride `24` B via `3*i*8`) and compares `elem.Type` string to length 6
       and bytes `'N','o','n','-','P','V'` (`0x4e, 0x6f, 0x6e, 0x2d, 0x50, 0x56`)
       — selects first `SubTemplates[i]` with `Type == "Non-PV"` and sets
       `TemplateType = "Non-PV"`.
     - Copies `C1, C2, S1, S2` from selected template bytes `+8, +9, +11, +12`
       into `RelativePrice` `+0x98, +0x99, +0x9b, +0x9c` (skipping `C3`
       `+0x9a`), `Plenty/Smart/Emergency` into `Template` `+0x6d..+0x6f`,
       `Name` into `PriceName` (`+0xa0`), sets `TemplateUpdateAt =
       time.Now().Unix()` (**local battery time at import**, not a server
       timestamp; on the FI correspondent's extract three retained `st_price_track`
       versions all have `TemplateType "Non-PV"` and `RelativePrice`
       `35/35/0/40/40` with `TemplateUpdateAt` local times Dec 10
       `13:04:23`, `19:02:19`, `19:02:19` and `19:04:22` — three imports on
       Dec 10), and updates `Original` reserves via `UpdateReserveByMode`
       (`srt/ert` export `50/7` on FI → `Original` `Smart 50, Emergency 10`,
       `Filtered` `50/7`, `Original` low `10/5` and `Filtered` low `7/2` — note
       `calcFilteredSoc(5)=2`, `calcFilteredSoc(10)=7`, so `Vendor`'s `2/7`
       low tiers are exactly `Filtered` scale `5/10`, explaining why `2/7` fits
       the correspondent's displayed-SoC CSV; his measured `displayed ≈ 3 +
       0.94 × raw` SoC scale also explains FI low-SoC offsets).
   - So the **values** `C1..S2` are chosen **server-side** in the
     `/bmt/get-default-price-percent` response (`PricesTemplate` and
     `SubTemplates` entries for `PriceName` `"Finland"`), and the **choice of
     template type on battery** (`Default` vs `Non-PV` `SubTemplates` entry)
     depends on **`mppt.IsActive()`** at import time (not on day-of-week
     computed locally). That explains why the FI correspondent's Dec 10 `TemplateType` is
     `"Non-PV"` (`mppt.IsActive()` false on Dec 10 despite PV on built-in MPPT,
     with `Template` reserves `81/15` and `Original` `50/10` — `ImportPricesTemplate`
     only updates `Template` reserve fields and AI `User` thresholds when
     `GetSettingStatus() == 0`; FI `SettingStatus` is `1`, so user `50/7`
     thresholds are protected from template `81/15`). We cannot know server
     daily `C1..S2` offline without reading `st_price_track` or querying vendor
     servers — so defaults stay `0/5` and measured values can be set via the
     `c1..s2` planner settings.
5. **FI Dec 10 `prices_data_v6` and `TimeBlockers` cross-check:**
   - `prices_data_v6` `Curr` starts `2026-12-10T00:00:00+02:00` (96 `Prices` +
     `Next` 96): `Absolute` equals public Nordpool FI EUR day-ahead spot/1000
     within `0.00005` EUR/kWh max (`mean ~1.7e-5`, consistent with 4-decimal
     `Absolute` rounding). `Relative` fits `round4(100*tanh(A/M - 1))` at
     **split `k = 52` (`13:00` local)** — only `k=52` gives non-empty consistent
     `M` intervals (`M2` interval width `8.75e-10` EUR/kWh and
     `mean(A[52:192]) = 0.094009286` inside `[0.094009285, 0.094009286]`). This
     adds a third observed server `k` (`52` = `13:00` FI Dec 10 alongside `54` =
     `13:30` phone Dec 29 and `59` = `14:45` Dec 5/Dec 26), reinforcing
     generation-time-dependent `k`.
   - `M1` consistent interval is `[0.075523569, 0.075523582]` EUR/kWh; exact
     rational `10.5733 / 140` (`N = 140` slots) lies inside it and the 140-slot
     window **`[yesterday 13:00 local, today 24:00 local)`** (24 h back-shift of
     `M2` start `t_k` for `k = 52`) has Nordpool `round4` spot sum `10.5732`
     vs `10.5733` (off by one `0.0001` sum unit across 140 values, mean within
     `7e-6` EUR/kWh — another near-match to `[t_k − 24h, m_tomorrow)` `M1`
     window).
   - Persisted `buy_addi_cond_timeblocks_v2` has **15 blocks** (`type` `1`/`-1`,
     `allow_times` ranked, `allow_times_serial` sorted): repo
     `TimeBlockers::update(rel, 35.0, 40.0)` reproduces **15/15 blocks exactly**
     (`type`, `allow_times` and `allow_times_serial` all identical) with
     **148 charge / 34 discharge / 10 skipped** slots (`C2` interval
     `(34.8465, 35.7775]`, `S1` interval `[39.8782, 40.5914)`). Added derived
     golden test `allowance::tests::real_fi_192_slot_blocks_match_timeblockers_update`.
   - Short price-spike block splitting: the correspondent verified in the 2.36.8
     emulator and on `Vendor` that one quarter above `S1` ends a charge block
     without re-ranking pre-spike and post-spike cheap slots — on his Dec 2
     `22:45` spike sample `22:15` is allowed only because of the next expensive
     period, and **`Vendor` already reproduces that behavior identically** (our
     `TimeBlockers` translation is unchanged and exact).
6. **Load-following cross-check on external meters:** on the trace's 192
   ground-truth discharge slots (`stock_action == -1`), `|grid_w| <= 300 W`
   holds in **175/192 slots (`91.15%`)** — independently verifying the
   correspondent's `91%` figure and confirming discharge is house-load-following
   (grid kept near zero) on `M3P3` slots rather than fixed-watt discharge.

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
two structural limitations (note: the first assumption below was corrected after
`psyche` handler analysis — `M3P3`, not `M3P2`, is the house-load-following policy;
`M3P2` follows backup `ensureLoadPower` — see §2.10.1 and post-fix table below):
earlier assumption that `M3` `P2` was house-load-following and the trace has no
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

**Post-0.40.1 re-validation with `psyche`-aware `M3` mapping, stock-default
`PolicyOption` flags and local 7-day `power_forecast` (2026-12-30 data):**

The original FI replay table above (`0.8109` / κ `0.6103`) is the pre-`psyche`
baseline; unmodified `build_vendor_plan` from `v0.40.1` still reproduces it to
four decimals (`0.8109`, κ `0.6103`, per-firmware `0.8345 / 0.8279 / 0.7368`,
Dec 9 `0.547`), as do legacy-equivalent settings on current code
(`has_additional_load=true, has_built_in_pv=false, local_power_forecast=false`
— because `ensureM3P3` then upgrades every `M3` to `policy=2` so the new
`policy == 2` gate passes on all `M3` slots). Segmenting by the firmware start
lines reported by the correspondent (UTC app start lines Dec 2 `03:23` and
Dec 8 `07:27`; first affected quarter slots `2026-12-02T03:30:00Z` and
`2026-12-08T07:30:00Z`, giving segment sizes 290 / 587 / 228 summing to 1,105):

- Firmware `2.35.5` (slots `< 2026-12-02T03:30Z`, n=290)
- Firmware `2.35.7` (slots `< 2026-12-08T07:30Z` from Dec 2 `03:30`, n=587)
- Firmware `2.36.8` (slots `>= 2026-12-08T07:30Z`, n=228 — only 20.6% of trace,
  where legacy baseline fit worst at `0.7368`).

Metrics below use `ok = all 1,105 slots` and `false_dis` = predicted Discharge
where `stock_action != -1`, `false_chg` = predicted Charge where
`stock_action != +1` (same convention as the `exp_final` scorer and the
correspondent's counts `fd=102, fc=41`, `dH/dM` = true-discharge hit/miss):

| Run (`build_vendor_plan` current repo code unless noted) | acc | Cohen κ | false dis | false chg | dH / dM |
|---|---:|---:|---:|---:|---:|
| Pre-change baseline (`v0.40.1` or legacy-equivalent settings) | 0.8109 | 0.6103 | 102 | 41 | 170 / 22 |
| Only `power_forecast` budget set to causal 7d load mean (legacy `M3` mapping, `hal` false) | 0.8109 | 0.6103 | 102 | 41 | 170 / 22 |
| Only `has_additional_load=true` (legacy mode-only mapping) | 0.8109 | 0.6103 | 102 | 41 | 170 / 22 |
| Only `M3P3` policy gate with `has_additional_load=false` (ablation extreme) | 0.7475 | 0.2842 | 0 | 41 | 0 / 192 |
| Current defaults WITHOUT `input.history` (`M3P3` gate, `hal=true`, `hbip=true`, 100W fallback budget) | 0.8127 | 0.6093 | 95 | 41 | 165 / 27 |
| **Current defaults WITH causal `input.history` 7d `power_forecast`** (15-min external CSV samples `t < now`, slots lacking full 7 prior days fall back to 100 W) | **0.8271** | **0.6218** | **64** | 41 | 150 / 42 |
| Same flags with complete 7-day load `pf` for every trace day (causal prior-7-day load mean with available-day fill early; independently matches correspondent's reported result) | **0.8489** | **0.6503** | **26** | 41 | 137 / 55 |

Per-firmware accuracy and confusion (`current defaults WITH causal input.history`
vs pre-change baseline):
- `2.35.5`: acc `0.8345 → 0.8379` (κ `0.6778 → 0.6814`), false dis `28 → 26`
- `2.35.7`: acc `0.8279 → 0.8313` (κ `0.6468 → 0.6490`), false dis `35 → 30`
- `2.36.8`: acc `0.7368 → 0.8026` (+6.6 pp; false dis **`39 → 8`**), but κ dips
  `0.4096 → 0.3303` because discharges become rarer and hits on that small
  discharge count drop (`dH/dM` `18/1 → 2/17` — i.e. on this 228-slot segment
  accuracy gains mostly come from avoiding false discharges by holding more,
  at the cost of missing many of the 19 true discharges). Discharge recall
  trade-off is real overall too: with full 7-day `pf` every day `dH/dM` goes
  `170/22 → 137/55` (`false_dis` halves `102 → 26` while missed discharges rise
  `22 → 55`).

Full-history subset check (the 362 slots where `input.history` CSV actually had
full 7 prior days for every hour, `local pf 24h` in plan reason): identical-slot
baseline vs current default gives acc **`0.7376 → 0.7790`**, `false_dis`
**`40 → 8`** (`false_chg` `15 → 15`), with `dH/dM` `19/16 → 2/33` on that subset
(subset κ `0.3077 → 0.2242`). So on FI trace `power_forecast` + `M3P3` mapping
mainly **suppresses false discharges strongly**, slightly raising overall
accuracy/κ, at the cost of lower discharge recall. For live `lce` with 30-day
`history.jsonl` at 5-min sampling, `input.history` reaches full 7-day coverage
after the first 7 days (steady state uses the complete 7-day mean).

Threshold template (`C1..S2`) sensitivity under the new mapping: fixed
`35/35/40/40` (the Dec 10 `Non-PV` stored values) gives lower overall accuracy
than default `0/5` on this trace (e.g. with current defaults and `local pf`
it does not beat `0/5` overall; fixed `35/40` without policy-aware mapping gave
`0.781` with `2.36.8` improving to `0.798` while 2.35.7 worsened — matching the
correspondent's observation that one fixed template pair does not fit the whole
trace, and per-day oracle template selection is needed for that which is not
knowable locally without `st_price_track`). Defaults `0/5` retained; measured
templates can be entered via `c1..s2` settings.

**Correspondent's short-spike and power-forecast questions answered from ELF:**
`power_forecast` really is computed from historical usage (7-day hourly house
load mean, §2.10.1 item 3) — his correction was right. His short price-spike
`TimeBlockers` behavior is already reproduced exactly by `Vendor` (he
independently verified `Vendor` charges at `22:15` like stock's 2.36.8 block
code). His emulator-only caveat on `psyche` vs real unit is partially addressed
by `BmtMcu` being HP5000-only in ELF and by his PC1 trace's allowance-conditioned
discharge fractions (`~84%` on allowance-pass vs `~30%` on allowance-fail
fallback) matching the `M3P3` vs `M3P2/M3P1` handler model; still no live bus
trace of single-tick `LInControl` commands was captured, so treat single-slot
`psyche` equivalence on PC1 as strongly supported but not bus-captured proof.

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

### 2.14 Cached server price-template bridge, periodic fetch and planner debug logging

> Living public brainstorm and formula-testing log for server `C1..S2` (components, general invariants, specific formula fits, falsification criteria and scoreboard): [VENDOR_PRICE_THRESHOLDS.md](VENDOR_PRICE_THRESHOLDS.md).

Goal: replace guessed `C1..S2` constants with the **exact** `C1..S2` values the
vendor server currently serves for this unit — without putting network calls
or credential access inside `Vendor` — and collect a dated series of `C1..S2`
values so we can test how they relate to **multi-day** prior price statistics
(unweighted and recency-weighted averages/quantiles over the prior 3/7/14 days,
not just one prior day).

#### Division of labor (`vendor_cloud` fetches/persists; `Vendor` only reads a local file)

- **Fetcher (device token, no user OAuth login):** `vendor_cloud` already calls
  `POST /bmt/get-default-price-percent/` with the module `cloud_token` via
  `mqtt_watch::fetch_price_template`. Previously that fetch only ran reactively
  on `get_prices_setting` probes (or once per MQTT session) and kept the result
  only in RAM (`SHARED_TEMPLATE`).
- **Now persisted to disk on every successful fresh fetch:**
  `mqtt_watch::store_fresh_template` updates `SHARED_TEMPLATE` and atomically
  writes `<config dir>/vendor_cloud_price_template.json` (temp file + `rename`):
  ```json
  {"fetched_at": 1798..., "template": { "c1": ..., "c2": ..., "c3": ..., "s1": ..., "s2": ..., "sub_template": [ ... ] }}
  ```
  Responses that decode to `{}` or lack finite `c1/c2/s1/s2` (the `gm=2` decoder
  maps an empty `Result` string to `{}`) are rejected and **never** overwrite a
  valid cache file or `SHARED_TEMPLATE`.
- **Background 15-minute refresh:** `run_rest` (`vendor-rest` thread) now also
  triggers `trigger_periodic_template_fetch` immediately after identity is
  available on enable and then every `PRICE_TEMPLATE_REFRESH_SECS = 900 s`
  (15 min), on a detached single-flight worker (`vc-tpl-fetch`) so HTTPS latency
  never blocks the REST tick loop. This runs **regardless of which planner is
  selected** (so even a unit left on `greedy` collects its own server
  `C1..S2` series). Gated by the existing `vendor_cloud.enabled` switch (off by
  default in stock lce).
- **History JSONL:** every background fetch appends one line to
  `<config dir>/vendor_cloud_price_template_history.jsonl` (rotated at
  `PRICE_DATA_LOG_MAX_BYTES` = 2 MiB like `vendor_cloud_price_data.jsonl`):
  `{"ts": ..., "kind": "price_template", "ok": true, "data": <full template JSON>}`
  or `ok: false` with a short `error`. Fixed 15-minute sampling plus change
  `info` events preserves both equal-weight and recency-weighted time series.
- **Event-log lines:**
  - `debug` event on every refresh with `fetched_at` and
    `price_template_summary` (`main` and each sub-template's
    `C1/C2/C3/S1/S2` + `smart/plenty/emerg`, no IDs or tokens; well under the
    400-char event message limit).
  - `info` event on the first fetch after process start and whenever the
    template summary **changes** (`server price template thresholds changed:
    ...`), so threshold changes are visible without turning on debug filtering.
  - `mqtt_watch` session-start and `get_prices_setting`-probe fetches also
    persist the latest JSON file via `fetch_and_cache_price_template(ident, dir)`.

#### `Vendor` settings (`threshold_source`, `template_kind`, `debug_logging`)

- `threshold_source` (`Choice`, advanced, default `"cached_template"`):
  - `"cached_template"` (UI label "Published by vendor (cached server
    template)"): reads `vendor_cloud_price_template.json` from the template
    cache directory registered by `main` as `store.dir()` (same directory
    `vendor_cloud` writes to; `v0.40.2`/`v0.40.3` mistakenly used
    `prices::local_cache_dir()` which is `state/` in driver role — fixed).
    No
    network, no tokens). If missing, unreadable, non-JSON or incomplete in
    `c1,c2,s1,s2`, falls back to the `c1/c2/s1/s2` `Number` settings (`0/0/5/5`
    by default) and records `"manual settings (no readable cached template)"`
    in `plan.reason`.
  - `"local_econ"` (UI label "Calculated locally (break-even + wear)"):
    computes `C1..S2` locally each run from economics (formula and offline
    validation in §2.14.1 below); never reads the server template cache file.
  - `"settings"`: never reads any cache file; always uses the `c1/c2/s1/s2`
    settings.
  - Staleness (`cached_template` mode): like stock `st_price_track` (which keeps
    using the last imported template until the next import), a cached file is
    not expired on a short TTL; its `fetched_at` age in seconds is reported in
    `plan.reason` and the debug line so staleness is always visible.
- `template_kind` (`Choice`, advanced, default `"main"`):
  - `"main"`: top-level `PricesTemplate` (`TemplateType "Default"` in stock
    `ImportPricesTemplate` when `mppt.IsActive()` is true).
  - `"non_pv"`: first entry of `sub_template` with `type == "Non-PV"` (stock's
    branch when `mppt.IsActive()` is false); falls back to main with an explicit
    note if no complete `Non-PV` entry exists. Explicit choice rather than a
    guessed `mppt.IsActive()` proxy because FI Dec 10 had `mppt.IsActive() ==
    false` despite built-in PV generation.
- `debug_logging` (`Bool`, advanced, default `false`): on each
  `build_vendor_plan` run, emits one `debug` event-log entry (`source =
  "vendor"`, persisted by `EventLog` to `state/eventlog` and queryable via the
  log API/UI with debug level selected; `Arc<EventLog>` registered via
  `vendor_planner::set_event_log` in `main`) **and** one `eprintln!` line
  (journal / `driver-stderr.log`). Includes `now`, `C1/C2/S1/S2` used, source +
  cache age, `M1`/`M2`, split timestamp and local `HH:MM`, `smart`/`emerg`,
  hysteresis flag, `pf` hours, SoC and current intent/power. All strings stay
  free of vendor brand words.

#### New dated server `C1..S2` sample (own SE4 unit, 2026-12-31)

One read-only live fetch of `/bmt/get-default-price-percent/` for our own SE4
battery (`c1..s2` fields verified against the live response) returned:

| Date (local) | Source | Type | `C1/C2/C3/S1/S2` | `smart/plenty/emerg` reserve |
|---|---|---|---|---|
| 2026-03-24 | SE4 log `buy_price_kind` | `Default` | `-8/-8/0/-3/10` | (from earlier log) |
| 2026-12-05 | SE4 DB `st_price_track` | `Default` | `-18/-18/0/-16/-16` | `76/98/15` |
| 2026-12-10 | FI correspondent DB | `Non-PV` | `35/35/0/40/40` | `81/98/15` |
| 2026-12-31 | Own SE4 unit live `/bmt/get-default-price-percent/` | `Default` (main) and `Non-PV` sub | `-30/-30/0/-25/-25` (both main and `Non-PV` today) | main `76/98/15`, `Non-PV` `81/98/15` |

Observations relevant to future formula fitting once ~15–20 dated points exist:
- Both main and `Non-PV` shared `-30/-25` on 2026-12-31, whereas on FI Dec 10
  `Non-PV` had `35/40` — `TemplateType` and thresholds can vary independently.
- Prior parameter-free tests ruled out fixed percentiles of the day's own
  `Relative` distribution, prior `1/3/7/14`-day raw spot quantiles mapped via
  `tanh`, and prior-day `mean ± k·std` bands. **Not yet tested** (awaiting the
  collected daily series): recency-weighted multi-day features (linear or
  exponential decay weights over the last `N` days) of spread, volatility,
  quantiles or daily-relative score distributions, and weighted averages of
  per-day threshold-like quantities. The new history JSONL + debug logs supply
  the dated target series for exactly that analysis.

#### Prior-price API note for retrospective analysis

Nordpool's keyless `dataportal-api` endpoint returns `401` for delivery dates
older than ~3 months (observed for 2026-03-08..25 when queried in Dec 2026).
For March 2026 SE4 spot cross-checks we used `elprisetjustnu.se` daily JSON
(`SEK_per_kWh`), which matched SE4 `Absolute` on 2026-12-05 to within
`0.00031 SEK/kWh` (rounding). Nordpool `updatedAt` on `version: 3` curves is
last-revision time, not first-publication time, so it cannot reconstruct past
publication timestamps.

#### 2.14.1 Local economic `C1..S2` calculation (`local_econ`) and offline validation (2026-12-31)

User-facing choice on `Vendor`: follow **vendor-published** thresholds (cached
server template from the local file) or **our own local economic calculation**,
selected with `threshold_source = "local_econ"`. Manual `c1..s2` settings remain
available under `"settings"` and as fallback.

**Inputs (all local, zero network/tokens in `Vendor`):**
- Reference mean `M2` (`complete_window_mean` over `[today 13:30, tomorrow 24:00)`)
  and the horizon slot price series (`abs_prices` for `ts >= t_1330`, in per-MWh
  scale — spot-preferred with host-price fallback as elsewhere in `Vendor`).
- `eta_rt = PlannerInput.round_trip_eff` (host `policy.optimizer.round_trip_eff`,
  default `0.90` on our battery), clamped to `0.3..=1.0`.
- `wear = PlannerInput.wear_eur_per_kwh` (host **existing battery wear cost**
  setting `policy.optimizer.wear_eur_per_kwh`, default `0.013` EUR/kWh; user can
  edit it to shift results). Assumes EUR-denominated spot (`prices.currency`
  default `"EUR"`): wear converted to per-MWh via `wear * 1000.0` so
  `wear_mwh / M2` is unit-free.

**Exact formula (`local_econ_thresholds`):**
1. Ratios `r_i = p_i / M2` over all `ts >= t_1330` window slots; require at least
   10 finite slots and `M2 > 0` (otherwise return `None` -> manual `c1..s2`
   settings fallback with `"manual settings (local econ reference mean not positive)"`).
2. `r_c` = linear-interpolated quantile `ECON_CHARGE_QUANTILE = 0.20` (20th
   percentile) of sorted `r_i`.
3. `r_s = r_c / eta_rt + (wear_kwh * 1000.0) / M2` (round-trip break-even plus
   throughput wear ratio; no extra arbitrary margin multiplier).
4. `c = clamp(round(100*tanh(r_c - 1)), -95, 95)`, `s = clamp(round(100*tanh(r_s - 1)), -95, 95)`;
   returns `[c, c, s, s]` (`C1=C2`, `S1=S2` rounded integers matching observed
   integer server templates). `reason` records
   `local econ (q0.20, eta=..., wear=.../kWh)` and `debug_logging` logs the same
   parameters plus chosen values.

**Live server-template observation during testing (2026-12-31, own SE4 unit):**
Nordpool published tomorrow's (`2027-01-01`) day-ahead curve at `version: 1`,
`updatedAt = 12:08:44 UTC` (`13:08:44` local CET). Background template checks at
`12:12:21`, `12:27:22`, `12:42:22`, `12:57:23 UTC` (and all 31 checks since
`07:06 UTC`) stayed at `-30,-30,0,-25,-25` with **0** threshold-change events
(>52 min after Nordpool publication). SE4 server `C1..S2` on this day was **not**
recomputed at Nordpool day-ahead publication time.

**Offline validation of economic formulas (run in `/tmp` harness using exact
repo `vendor_planner` code; harness sanity check `Fixed 0/5` on FI reproduced
`0.8271` / k `0.6218` / `fd=64` exactly):**

1. *Goal A — Mimicking server actions* on FI stock ground-truth trace (1,105
   slots, 12 local days, formula updated daily at `13:30` causal on forward
   prices):
   - Fixed `0/5`: `acc=0.8271, k=0.6218, fd=64` (held-out 2nd-half `acc=0.7960`).
   - Fixed FI Dec 10 `Non-PV` `35/40` constant across all 12 days: `0.7855`,
     lowest `fd=26` (best on its specific Dec 10 segment, over-conservative
     elsewhere); fixed SE4 Dec 5 `-18/-16`: `0.7548`; fixed SE4 today `-30/-25`:
     `0.6914` (`fd=224`). Cross-area fixed templates do not transfer.
   - Fixed Mar 24 SE4 `-8,-8,0,-3,10`: `0.8416 / k 0.6632` (best fixed on this
     trace; both halves ~`0.840`/`0.843` — single-trace observation, not proof
     of general cross-unit transfer).
   - Best `Econ` variant overall (`q0.50, eta0.90, w0.013`): `0.7882 / k 0.4855`
     (below `0/5`). `q0.20, eta0.90, w0.013`: `0.7403`.
   - **Wear matters for avoiding runaway discharge:** `q0.20, eta0.90` with
     `w=0` collapses to `acc=0.6100` with **`fd=308`** false discharges vs
     `fd=86` with `w=0.013` (narrow spread makes far too many discharge
     candidates without wear penalty).
   - Plain quantile control `Quant q0.25/q0.75` selected on 1st half scored
     `0.8235` overall and **`0.7888` on held-out 2nd half vs `0/5` `0.7960`**
     (out-of-sample worse than fixed `0/5`).
   - Formula `(C2,S1)` vs observed: SE4 Dec 31 `-33/-27` (`w=0`, anchor D 13:30)
     vs observed `-30/-25` (close, ~3 pts); SE4 Dec 5 `-15/-1` (`w0.013` anchor
     D 13:30) or `-28/-17` (prev-day anchor) vs observed `-18/-16`; FI Dec 10
     `-37/-18` (`w0.013` D 13:30) vs observed `+35/+40` (misses `Non-PV` regime
     by ~80 points on `C2` — spot-ratio break-even formulas do not explain the
     `Non-PV` `35/40` preset).

2. *Goal B — SE4 electricity bill savings* (closed-loop physical simulation
   on our own SE4 recorded house load/PV and real Nordpool EUR spot):
   - Continuous 22 days (`2026-12-09..12-30`; Dec 8 excluded with only 64/96
     recorded slots), no daily SoC reset (identical start SoC `22.7%`, carried
     across days), `15.8 kWh` capacity, floor `15%`, max SoC `95%`, `3 kW` limits,
     `rt_eff=0.90`, `sell_from_battery=true` with `v0.40.3` `sell_w` (all
     `Vendor` runs exported `0.000 kWh` to grid), SE tariff
     `imp=(spot+0.0525+0.05*spot)*1.25`, `exp=max(0, spot-0.01)`, mean import
     `0.245 EUR/kWh`, re-plans at `00:00` and `13:30` local (2/day). Because end
     SoC differed (start `22.7%` vs end `60–92%`), comparison used
     terminal-energy-adjusted bill crediting stored energy at
     `eta_d * mean import = 0.233 EUR` per stored kWh.
   - Adjusted bill (`EUR/day`): `Idle` (battery off) `4.212` (actual recorded
     battery grid bill on same days `4.21`); `Vendor` fixed `0/5` `3.804`;
     `Vendor` fixed `-30/-25` `3.800` (`8.5 kWh/d` throughput);
     `Vendor` fixed `-18/-16` `3.713`; break-even `q0.20, eta0.90, w0.013`
     `3.687` (`15.3 kWh/d` throughput); break-even `q0.20, eta0.90, w0`
     `3.675` (`18.1 kWh/d`); `pendulum` (with adapter `sell_w`) `3.983`
     (`2.7 kWh/d` throughput, ended `76.4%` SoC).
   - Out-of-sample pick on 1st half (`Econ q0.20 eta0.90 w0`) beat `0/5` on
     held-out 2nd half adjusted bill (`2.655` vs `2.769 EUR/d`, `Idle` `3.019`).
   - **Cost is higher battery cycling**: economic thresholds cycle ~`15–18
     kWh/day` (~1–1.1 full cycles/day) vs `~12.8` for `0/5`, `~8.5` for `-30/-25`
     and `~2.7` for `pendulum`; deducting wear cash cost (`~0.013 EUR/kWh` =
     `~0.20–0.23 EUR/day`) narrows or erases their net monetary advantage.
   - 2027 export-fee sensitivity: all `Vendor` house-covering variants exported
     `0.000 kWh`, so per-kWh export fees (`0.01..0.20 EUR/kWh`, with zero floor
     or uncapped `spot-fee`) changed their simulated bills by **`0.00 EUR`**;
     `pendulum` exported `3.72 kWh` over 22 days (bill change `+0.34` to `+0.71`
     EUR at `0.10..0.20` fee). Unmarked fixed-power export (`22.6 kWh`/22d) was
     already worse than house-covering before fees (`85.90` vs `83.60 EUR`) and
     worsens with export fees.

**Conclusion and default policy:** economic break-even + wear thresholds are a
reasonable **local economic mode** (modestly competitive electricity bills in
the offline backtest, directly tunable via the existing battery wear cost
setting) and a clean experiment platform while collecting data — **not** a
proven predictor of vendor server presets. Therefore `threshold_source`
default stays `"cached_template"` (published server template when locally
cached, manual `0/5` fallback); `"local_econ"` is strictly opt-in.


#### 2.14.2 Live threshold-change capture on own SE4 unit and `cached_template` path fix (2026-12-31)

- **First live change caught by our 15-min template logger:** on `2026-12-31`,
  SE4 server `/bmt/get-default-price-percent` kept `-30,-30,0,-25,-25` through
  `12:57:23 UTC` and served **`-10,-10,0,0,0`** (both main and `Non-PV`) from
  `13:12:23 UTC` onward (`12:57:23` -> `13:12:23 UTC`, 15-min cadence). Reserves
  did **not** change (`smart/plenty/emerg = 76/98/15` main, `81/98/15` `Non-PV`).
  An `info` event `server price template thresholds changed: ...` was emitted
  and persisted in `state/eventlog` at `13:12:23 UTC`.
  - Timing vs Nordpool day-ahead publication: tomorrow's curve first appeared
    as `version: 1` with `updatedAt = 2026-12-31T12:08:44Z` (`13:08:44` local CET).
    The template change occurred **49–64 min after** Nordpool publication —
    neither instantaneous on Nordpool publication nor tied to local `13:30`.
  - Arithmetic curiosity: `C2 = -10` corresponds to price ratio `1 + atanh(-0.10) =
    0.8997` (~`0.90`) and `S1 = 0` to ratio `1.00` — ratio spread `1.00/0.90 =
    1.11`, matching an `~0.90` round-trip efficiency factor (`0/5` had `~0.95`
    implied break-even efficiency). Consistent with one sample; more days will
    tell whether `-10/0` repeats or varies.
- **`cached_template` directory bug fix:** `prices::start(state_dir, ...)` in the
  common startup path overwrote `LOCAL_CACHE_CTX` with `state_dir`, so
  `prices::local_cache_dir()` returned `.../state` in driver role while
  `vendor_cloud` persisted `vendor_cloud_price_template.json` to `store.dir()`
  (config dir). `v0.40.2`/`v0.40.3` `Vendor` therefore looked in `state/` and
  silently used manual fallback settings. Fixed via dedicated
  `vendor_planner::set_template_cache_dir(store.dir())` called in `main` next to
  `vendor_cloud::start` (with spot dir only as fallback when unregistered; pure
  precedence unit test).
