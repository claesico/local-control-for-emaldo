// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Cost-aware battery optimizer (pure, deterministic, unit-testable).
//
// Inputs: 15-minute price series, PV forecast series, current SOC, limits.
// Output: a per-slot intent (charge / discharge / idle / self-use) and the
// actions for the *current* slot, which the policy engine turns into a
// setpoint.
//
// Strategy (greedy, robust, explainable):
//   1. Build 15-min slots for the planning horizon (next N hours).
//   2. Reserve floor = reserve% + margin; cap = max_soc%.
//   3. Sale blocks: contiguous runs of slots whose price clearly beats
//      buying (>= the median/replacement-cost bar and above the cheap
//      bar). Blocks are funded in DESCENDING price order, so when the
//      energy budget is scarce the day's best prices win it, not the
//      first block that clears the bar. Each block's demand is covered
//      by the CHEAPEST charge slots before it (PV-surplus slots first —
//      they are free), so a capped battery fills in the genuinely cheap
//      window rather than the first mediocre one, and discharges are
//      funded by planned charges, not just the current SOC — a cheap
//      night buys tomorrow's peak even when the battery starts empty.
//   4. A chronological walk applies the assignments with a projected pack
//      energy (the bleed drains every slot, conservatively), adds
//      PV-surplus charging and a half-room cheap top-up after the last
//      sale block, and never crosses floor or cap.
//   5. Remaining slots: hold the bleed from the grid where that is
//      cheapest, self-use in PV slots, and sleep (inverters off) in
//      eligible idle/hold runs.
//
// This is intentionally a heuristic, not an LP: it is easy to reason about,
// respects reserve/max SOC, and avoids cycles whose spread does not beat
// round-trip losses (`min_spread`).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    #[default]
    Idle,
    Charge,
    Discharge,
    SelfUse,
    /// Buy the housekeeping bleed directly from the grid (small positive
    /// setpoint ≈ battery net 0) instead of letting the battery drain and
    /// replacing the energy later at round-trip loss. Used in cheap slots.
    Hold,
    /// Switch the inverters off for the slot (policy.sleep): the bleed
    /// drops to zero, so this beats both Idle and Hold wherever no PV is
    /// expected. Only assigned in runs of at least `sleep_min_slots`.
    Sleep,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlanSlot {
    /// Slot start (UNIX s).
    pub start: i64,
    /// EUR/kWh.
    pub price: f64,
    /// Forecast PV power for this slot, W.
    pub pv_w: f64,
    /// Planned intent.
    pub intent: Intent,
    /// Planned battery power for the slot, W (+ = charge).
    pub power_w: f64,
    /// Price is an estimate (tomorrow extrapolated from today), not a
    /// published day-ahead price.
    #[serde(default)]
    pub estimated: bool,
    /// Part of a planned discharge that is export beyond the house load, W.
    /// Some(0) = the discharge is sized to the house, so the host follows the
    /// measured house load; Some(x > 0) = a planned sale at the planned
    /// power. None = the planner does not say (the host then follows the
    /// house only with `sell_from_battery` off, as before).
    #[serde(default)]
    pub sell_w: Option<f64>,
    /// Battery level the planner expects at the end of the slot, percent of
    /// capacity, with its own losses and standby draw counted. None = the
    /// planner does not say (the plan chart then estimates it from the slot
    /// powers).
    #[serde(default)]
    pub soc_end: Option<f64>,
    /// Reserved balancing discharge / charge capacity in this slot, W.
    #[serde(default)]
    pub reserved_up_w: Option<f64>,
    #[serde(default)]
    pub reserved_down_w: Option<f64>,
    /// Expected balancing capacity + energy revenue in this slot, EUR.
    #[serde(default)]
    pub balancing_revenue_eur: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Plan {
    pub slots: Vec<PlanSlot>,
    /// Current-slot action for the engine.
    pub now_power_w: i32,
    pub now_intent: Intent,
    pub reason: String,
    /// Expected EUR saved vs. doing nothing (rough).
    pub est_saving_eur: f64,
    /// Expected balancing capacity + energy revenue over the horizon, EUR.
    #[serde(default)]
    pub balancing_revenue_eur: f64,
    /// What a kWh sold from the battery earns in the current slot (the
    /// export price), EUR/kWh. 0 when the planner does not compute it.
    pub sell_eur_kwh: f64,
    /// The export price above which selling a kWh now beats keeping it:
    /// what the plan would otherwise get out of that kWh later (avoided
    /// import or a later sale, after the discharge loss), plus wear. 0 when
    /// the planner does not compute it.
    pub keep_eur_kwh: f64,
}

pub struct Inputs<'a> {
    /// (start unix, price EUR/kWh)
    pub prices: &'a [(i64, f64)],
    /// (start unix, PV W) — may be empty.
    pub pv: &'a [(i64, f64)],
    /// (start unix, house load W) forecast — may be empty (falls back to
    /// `load_w` for every slot).
    pub load: &'a [(i64, f64)],
    /// Current load (W, + = consumption at the house/grid). 0 if unknown.
    pub load_w: f64,
    pub soc: f64,
    pub capacity_wh: f64,
    pub reserve_percent: f64,
    pub reserve_margin_percent: f64,
    pub max_soc_percent: f64,
    pub charge_limit_w: f64,
    pub discharge_limit_w: f64,
    pub round_trip_eff: f64,
    pub min_spread: f64,
    /// Housekeeping bleed of the power electronics, W (measured live or
    /// configured; 0 = unknown → no hold slots). The battery loses this
    /// much at setpoint 0 no matter what; the only choice is whether the
    /// grid pays it directly (hold) or the battery pays and is recharged
    /// later at round-trip loss.
    pub self_consumption_w: f64,
    /// Slot starts (UNIX s) the schedule override pins to idle: the
    /// planner must not charge, discharge or hold there — those windows
    /// belong to the user's fixed schedule, not to price arbitrage.
    pub forced_idle: &'a [i64],
    /// Slot starts the schedule pins to "charge to N %" (byte 1..=100) or
    /// "discharge to N %" (129..=255). The host runs them at full power up to
    /// the target; the plan simulates that and plans the other slots around it.
    pub forced: &'a [(i64, u8)],
    /// Reserved balancing windows (FCR / mFRR) the plan must keep headroom
    /// and inverter availability for. Empty = no balancing reservations.
    pub balancing: &'a [lce_planner_api::BalancingWindow],
    /// Slots at/after this start carry estimated prices (tomorrow
    /// extrapolated from today because the day-ahead auction is not yet
    /// published). They are planned normally but flagged in the output.
    pub estimated_from: Option<i64>,
    /// Convert eligible idle/hold runs to sleep slots (inverters off) when
    /// at least this many consecutive slots qualify; 0 disables sleep
    /// planning entirely.
    pub sleep_min_slots: u32,
    /// Allow battery-to-grid export. Off: a discharge only covers the
    /// house's forecast net load, and the plan sizes its sale blocks by it.
    pub sell_from_battery: bool,
    pub now: i64,
    pub slot_secs: i64,
}

/// Value of a forecast series at `t`: the latest sample starting at or
/// before `t` within the hour, so 15-min and hourly series both line up;
/// failing that the closest within an hour; else `default`.
fn series_at(series: &[(i64, f64)], t: i64, default: f64) -> f64 {
    series
        .iter()
        .filter(|(s, _)| *s <= t && t - *s < 3600)
        .max_by_key(|(s, _)| *s)
        .or_else(|| {
            series
                .iter()
                .filter(|(s, _)| (*s - t).abs() < 3600)
                .min_by_key(|(s, _)| (*s - t).abs())
        })
        .map(|(_, v)| *v)
        .unwrap_or(default)
}

fn pv_at(pv: &[(i64, f64)], t: i64) -> f64 {
    // Keep quarter-hour AC surplus aligned with its corresponding load.
    series_at(pv, t, 0.0)
}

/// Build a plan. Only slots at/after `now` are planned.
///
/// A planned charge below this power (W) is dropped: at 15 min per slot it
/// moves less than 25 Wh, which no real charge acceptance near a full pack
/// will even deliver — keeping it would only block the hold/sleep passes.
const MIN_CHARGE_W: f64 = 100.0;

/// The planning floor both planners use: the reserve, or the absolute minimum
/// minus the configured gap, whichever is higher. The host hands each planner
/// that absolute minimum as `reserve` (the driver's `floor_percent` is
/// `max(reserve, absolute_min − margin)`, and an external planner's contract
/// only carries one floor), so this is `reserve − max(0, margin)` — one
/// formula for all of them, but only with a *positive* margin. A margin of 0
/// leaves the floor at the reserve (no plan may cross the defense line). A
/// negative margin was historically used to plan 5% *into* the defense band;
/// it is no longer honoured — the defense wins.
pub fn planner_floor_percent(reserve: f64, margin: f64) -> f64 {
    (reserve - margin.max(0.0)).clamp(0.0, 100.0)
}

pub fn plan(inp: &Inputs) -> Plan {
    let eta = inp.round_trip_eff.clamp(0.5, 1.0);
    let floor = planner_floor_percent(inp.reserve_percent, inp.reserve_margin_percent);
    let cap = inp.max_soc_percent.clamp(floor, 100.0);
    let cap_wh = if inp.capacity_wh > 0.0 {
        inp.capacity_wh
    } else {
        1.0
    };
    let slot_h = inp.slot_secs as f64 / 3600.0;

    let soc_wh = cap_wh * inp.soc / 100.0;
    let floor_wh = cap_wh * floor / 100.0;
    let cap_wh_full = cap_wh * cap / 100.0;

    // Future slots (strictly current or later), sorted by time.
    let mut future: Vec<(i64, f64)> = inp
        .prices
        .iter()
        .copied()
        .filter(|(s, _)| *s + inp.slot_secs > inp.now)
        .collect();
    future.sort_by_key(|(s, _)| *s);
    if future.is_empty() {
        return Plan {
            now_power_w: 0,
            now_intent: Intent::Idle,
            reason: "optimize: no price data".into(),
            ..Default::default()
        };
    }

    let mut slots: Vec<PlanSlot> = future
        .iter()
        .map(|(s, p)| PlanSlot {
            start: *s,
            price: *p,
            pv_w: pv_at(inp.pv, *s),
            intent: Intent::Idle,
            power_w: 0.0,
            estimated: inp.estimated_from.is_some_and(|f| *s >= f),
            sell_w: None,
            soc_end: None,
            reserved_up_w: None,
            reserved_down_w: None,
            balancing_revenue_eur: 0.0,
        })
        .collect();
    annotate_balancing(&mut slots, inp.balancing, inp.slot_secs);

    // ---- 1+2. chronological trajectory ------------------------------------
    // Walk the horizon in time order with a projected pack energy: cheap or
    // PV-surplus slots charge (up to cap), expensive slots discharge (down to
    // the floor). Because the projection carries energy forward, a cheap
    // block tonight buys tomorrow's discharge budget — planning discharges
    // from the *current* SOC alone would show nothing beyond the next charge
    // block whenever the battery starts empty.
    let mut prices_sorted: Vec<f64> = slots.iter().map(|s| s.price).collect();
    prices_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let cheapest = *prices_sorted.first().unwrap_or(&0.0);
    let median = prices_sorted
        .get(prices_sorted.len() / 2)
        .copied()
        .unwrap_or(cheapest);
    let replace_cost = cheapest / eta + inp.min_spread;
    let discharge_bar = median.max(replace_cost);
    let day_mean = prices_sorted.iter().sum::<f64>() / prices_sorted.len().max(1) as f64;
    let cheap_bar = (day_mean - inp.min_spread).max(0.0);

    let bleed_w = inp.self_consumption_w.max(0.0);
    // Pack energy a forced slot aims at: up for a charge (to N %), down for
    // a discharge (to N %, never below the floor).
    let forced_target = |t: i64| -> Option<(bool, f64)> {
        let c = inp.forced.iter().find(|(s, _)| *s == t)?.1;
        match c {
            1..=100 => Some((true, cap_wh * c as f64 / 100.0)),
            129..=255 => Some((
                false,
                (cap_wh * (256 - c as u32) as f64 / 100.0).max(floor_wh),
            )),
            _ => None,
        }
    };
    // What a forced slot does to the pack energy `w` (None: not forced).
    let forced_step = |w: f64, t: i64| -> Option<f64> {
        forced_target(t).map(|(up, target)| {
            if up && w < target {
                (w + inp.charge_limit_w.max(0.0) * slot_h).min(target)
            } else if !up && w > target {
                (w - inp.discharge_limit_w.max(0.0) * slot_h).max(target)
            } else {
                w
            }
        })
    };
    let forced = |t: i64| inp.forced_idle.contains(&t) || forced_target(t).is_some();
    let load_at = |t: i64| series_at(inp.load, t, inp.load_w).max(0.0);
    // PV beyond the slot's forecast house load (W).
    let surplus_w = |s: &PlanSlot| {
        if inp.pv.is_empty() {
            0.0
        } else {
            (s.pv_w - load_at(s.start)).max(0.0)
        }
    };
    let surplus = |s: &PlanSlot| surplus_w(s) > 0.0;
    // Most a sale slot can discharge: the limit when selling is on, else the
    // house's forecast net load (a discharge beyond it would be an export).
    let sale_cap = |s: &PlanSlot| {
        if inp.sell_from_battery {
            inp.discharge_limit_w
        } else {
            inp.discharge_limit_w
                .min((load_at(s.start) - s.pv_w).max(0.0))
        }
    };
    // A slot may sell only when it clearly beats buying: at/above the
    // discharge bar AND strictly above the charge bar, so energy bought in
    // one slot is never re-sold at the same price in the next (that would
    // just pay the round-trip loss).
    let sells = |s: &PlanSlot| s.price >= discharge_bar && s.price > cheap_bar && !surplus(s);
    let bleed_slot = bleed_w * slot_h;
    let n = slots.len();

    // Sale blocks first: contiguous runs of sellable slots, funded in
    // DESCENDING price order so a scarce budget serves the day's best
    // prices, not just the first block that clears the bar. Each block's
    // demand is covered by the CHEAPEST charge slots before it (PV surplus
    // first — free), so a capped battery fills at 0.16 in the night window
    // instead of 0.31 in the afternoon, and only as early as the cheapest
    // available slots allow.
    let mut assign = vec![0.0f64; n]; // planned charge W per slot
    let mut sale_p = vec![0.0f64; n]; // planned discharge W per slot

    // Projected pack energy at slot `end` (exclusive), replaying everything
    // booked so far in time order: charges clamp at the cap, discharges at
    // empty, and the bleed drains every slot (conservative — the hold/sleep
    // passes refund it later, which only grows the real budget).
    let starts: Vec<i64> = slots.iter().map(|s| s.start).collect();
    let replay = |end: usize, assign: &[f64], sale_p: &[f64]| -> f64 {
        let mut w = soc_wh;
        for m in 0..end {
            w = (w - bleed_slot).max(0.0);
            if let Some(next) = forced_step(w, starts[m]) {
                w = next;
                continue;
            }
            if assign[m] > 0.0 {
                w = (w + assign[m] * slot_h).min(cap_wh_full);
            }
            if sale_p[m] > 0.0 {
                w = (w - sale_p[m] * slot_h).max(0.0);
            }
        }
        w
    };

    let mut blocks: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < n {
        if !(sells(&slots[i]) && !forced(slots[i].start)) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n && sells(&slots[j]) && !forced(slots[j].start) {
            j += 1;
        }
        blocks.push((i, j));
        i = j;
    }
    let block_min =
        |&(i, j): &(usize, usize)| (i..j).map(|k| slots[k].price).fold(f64::MAX, f64::min);
    let block_mean =
        |&(i, j): &(usize, usize)| (i..j).map(|k| slots[k].price).sum::<f64>() / (j - i) as f64;
    // Highest-valued block first; ties stay chronological. Ranked by MEAN
    // price: one marginal slot at a block's tail (e.g. the median slot that
    // defines the bar) must not demote a run of otherwise-top prices below
    // a uniformly cheaper block. (max_buy below still uses the min, so
    // charge funding stays conservative.)
    blocks.sort_by(|a, b| {
        block_mean(b)
            .partial_cmp(&block_mean(a))
            .unwrap()
            .then(a.0.cmp(&b.0))
    });

    // Energy above the floor not yet spent on any block. Kept global (not
    // per-block) because blocks are funded out of time order: without it a
    // cheap early block processed late would double-spend energy a pricier
    // later block already reserved, and the chronological final walk would
    // then starve the pricier block.
    let mut budget_wh = (soc_wh - floor_wh).max(0.0);
    for &(i, j) in &blocks {
        let demand: f64 = (i..j).map(|k| sale_cap(&slots[k])).sum::<f64>() * slot_h;
        // Charge only where buying clearly beats this block's worst sale.
        let max_buy = (block_min(&(i, j)) - inp.min_spread) * eta;
        // What this block may draw on: energy physically present at its
        // start (replay) that no higher-priced block has reserved (budget).
        let avail = (replay(i, &assign, &sale_p) - floor_wh)
            .max(0.0)
            .min(budget_wh);
        let mut need = (demand - avail).max(0.0);
        let mut cands: Vec<usize> = (0..i)
            .filter(|&k| {
                assign[k] == 0.0
                    && sale_p[k] == 0.0
                    && !forced(slots[k].start)
                    && (surplus(&slots[k])
                        || (slots[k].price <= cheap_bar && slots[k].price <= max_buy))
            })
            .collect();
        cands.sort_by(|a, b| {
            let sa = if surplus(&slots[*a]) { 0 } else { 1 };
            let sb = if surplus(&slots[*b]) { 0 } else { 1 };
            sa.cmp(&sb)
                .then(slots[*a].price.partial_cmp(&slots[*b].price).unwrap())
        });
        let mut added = 0.0f64;
        for k in cands {
            if need <= 1.0 {
                break;
            }
            // A cheaper charge already booked LATER in the same charge
            // segment (no sale in between) owns the room: booking k would
            // chronologically displace it, and the final walk would keep
            // the dearer slot. Skip k instead.
            let seg_end = ((k + 1)..n).find(|&m| sale_p[m] > 0.0).unwrap_or(n);
            if assign[k + 1..seg_end].iter().any(|a| *a > 0.0) {
                continue;
            }
            // Cap room at the candidate's own time, not at this block's
            // start: a pack that is full now only gains room where earlier
            // sale blocks actually discharge, so replay everything booked so
            // far in time order. Without this, later blocks double-book
            // night charging the full pack cannot take, and the final
            // walk's cap clamp then dumps the token remainder into the
            // earliest assigned slot — gluing a phantom "charge" onto the
            // current slot on every replan and starving the sleep plan.
            let room = (cap_wh_full - replay(k + 1, &assign, &sale_p)).max(0.0);
            // A PV slot that is not also cheap stores its surplus only: more
            // would be a grid charge at that slot's price.
            let cheap = slots[k].price <= cheap_bar && slots[k].price <= max_buy;
            let lim = if surplus(&slots[k]) && !cheap {
                surplus_w(&slots[k]).min(inp.charge_limit_w)
            } else {
                inp.charge_limit_w
            };
            let p = lim.min(need / slot_h).min(room / slot_h);
            if p > 0.0 {
                assign[k] = p;
                added += p * slot_h;
                need -= p * slot_h;
            }
        }
        budget_wh += added;
        // Discharge amounts within the block, best price first (ties stay
        // chronological), capped by both the energy present at the block
        // and the unreserved budget.
        let mut avail = (replay(i, &assign, &sale_p) - floor_wh)
            .max(0.0)
            .min(budget_wh);
        let mut order: Vec<usize> = (i..j).collect();
        order.sort_by(|&a, &b| {
            slots[b]
                .price
                .partial_cmp(&slots[a].price)
                .unwrap()
                .then(a.cmp(&b))
        });
        let mut alloc = 0.0f64;
        for k in order {
            let p = sale_cap(&slots[k]).min(avail / slot_h);
            if p > 1.0 {
                sale_p[k] = p;
                avail -= p * slot_h;
                alloc += p * slot_h;
            }
        }
        budget_wh = (budget_wh - alloc).max(0.0);
    }

    // Final walk in time order: apply the assignments, add PV-surplus
    // charging (free energy, up to cap) and the half-room cheap top-up for
    // the time after the last sale block, and keep the projection honest.
    // The housekeeping bleed drains the pack between slots no matter what
    // is planned (conservative: the hold/sleep passes below refund it,
    // which only grows the real budget).
    let mut later_sale = vec![false; n];
    let mut seen = false;
    for k in (0..n).rev() {
        later_sale[k] = seen;
        if sale_p[k] > 0.0 {
            seen = true;
        }
    }
    let mut topup_left = (cap_wh_full - soc_wh).max(0.0) * 0.5;
    let mut proj_wh = soc_wh; // the final walk re-derives the projection slot by slot
    for k in 0..n {
        if k > 0 {
            proj_wh = (proj_wh - bleed_slot).max(0.0);
        }
        if let Some(next) = forced_step(proj_wh, slots[k].start) {
            let p = (next - proj_wh) / slot_h;
            if p.abs() > 1.0 {
                slots[k].intent = if p > 0.0 {
                    Intent::Charge
                } else {
                    Intent::Discharge
                };
                slots[k].power_w = p;
            }
            proj_wh = next;
            continue;
        }
        if let Some(fw) = balancing_fixed_at(inp.balancing, slots[k].start, inp.slot_secs) {
            // Scheduled balancing block (e.g. mFRR): pin the slot's delivery.
            if fw > 0 {
                let p = (fw as f64)
                    .min(inp.charge_limit_w)
                    .min((cap_wh_full - proj_wh).max(0.0) / slot_h);
                slots[k].intent = if p > 1.0 {
                    Intent::Charge
                } else {
                    Intent::Idle
                };
                slots[k].power_w = p.max(0.0);
                proj_wh += p * slot_h * eta;
            } else if fw < 0 {
                let p = (-fw as f64)
                    .min(inp.discharge_limit_w)
                    .min((proj_wh - floor_wh).max(0.0) / slot_h);
                slots[k].intent = if p > 1.0 {
                    Intent::Discharge
                } else {
                    Intent::Idle
                };
                slots[k].power_w = -p.max(0.0);
                proj_wh -= p * slot_h / eta;
            }
            continue;
        }
        if forced(slots[k].start) {
            continue;
        }
        if sale_p[k] > 0.0 {
            let p = sale_p[k].min((proj_wh - floor_wh).max(0.0) / slot_h);
            if p > 1.0 {
                slots[k].intent = Intent::Discharge;
                slots[k].power_w = -p;
                proj_wh -= p * slot_h;
            }
            continue;
        }
        let mut p = assign[k];
        if p == 0.0 && surplus(&slots[k]) {
            p = surplus_w(&slots[k])
                .min(inp.charge_limit_w)
                .min((cap_wh_full - proj_wh).max(0.0) / slot_h);
        }
        if p == 0.0 && !later_sale[k] && slots[k].price <= cheap_bar && topup_left > 1.0 {
            p = inp
                .charge_limit_w
                .min(topup_left / slot_h)
                .min((cap_wh_full - proj_wh).max(0.0) / slot_h);
            if p > 0.0 {
                topup_left -= p * slot_h;
            }
        }
        // A "charge" no bigger than the bleed is just the hold replacing
        // what the electronics consume — leave the slot Idle so the hold
        // pass below labels it Hold (net-zero from the grid).
        if p > 0.0 && (bleed_w <= 0.0 || p > bleed_w) {
            let p = p.min((cap_wh_full - proj_wh).max(0.0) / slot_h);
            // A charge the cap clamp shrank below a meaningful power is a
            // phantom: the pack is effectively full, and labelling the slot
            // "charge" for a token trickle keeps it out of the sleep pass.
            if p >= MIN_CHARGE_W {
                // Storing no more than the forecast surplus is self-use: the
                // host follows the measured surplus there.
                slots[k].intent = if p <= surplus_w(&slots[k]) + 1.0 {
                    Intent::SelfUse
                } else {
                    Intent::Charge
                };
                slots[k].power_w = p;
                proj_wh += p * slot_h;
            }
        }
    }

    // ---- 3. everything else: hold the battery in cheap slots, self-use
    // otherwise ----------------------------------------------------------
    // The bleed (self_consumption_w) drains the battery in every slot no
    // matter what. In a slot priced below cheapest/eta, buying that energy
    // directly from the grid is cheaper than letting the battery pay it and
    // recharging later at round-trip loss — so hold the battery at net ~0
    // with a small positive setpoint. In expensive slots the battery pays
    // (the energy is already stored); PV-surplus slots hold for free.
    let bleed = inp
        .self_consumption_w
        .clamp(0.0, inp.charge_limit_w.max(0.0));
    let hold_bar = cheapest / eta;
    for s in slots.iter_mut() {
        if s.intent != Intent::Idle || forced(s.start) {
            continue;
        }
        let surplus = surplus(s);
        if bleed > 0.0 && (surplus || s.price <= hold_bar) {
            s.intent = Intent::Hold;
            s.power_w = bleed;
        } else {
            s.intent = if s.pv_w > 0.0 {
                Intent::SelfUse
            } else {
                Intent::Idle
            };
        }
    }

    // ---- 4. sleep: with the inverters off the bleed is zero, which beats
    // both idling (battery pays the bleed) and holding (grid pays it) in
    // every slot that needs no energy flow. Eligible: idle or hold slots
    // with no PV to harvest (a sleeping inverter cannot run its MPPT), not
    // pinned by the schedule. Only runs of >= sleep_min_slots convert —
    // each wake costs an inverter boot (~25 s at full draw), so single-slot
    // naps are not worth it.
    if inp.sleep_min_slots > 0 {
        let eligible = |s: &PlanSlot| {
            matches!(s.intent, Intent::Idle | Intent::Hold)
                && s.pv_w < 50.0
                && !forced(s.start)
                && s.reserved_up_w.is_none()
                && s.reserved_down_w.is_none()
                && !balancing_soon(inp.balancing, s.start, inp.slot_secs)
        };
        let mut i = 0;
        while i < slots.len() {
            if !eligible(&slots[i]) {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < slots.len() && eligible(&slots[j]) {
                j += 1;
            }
            if j - i >= inp.sleep_min_slots as usize {
                for s in slots.iter_mut().take(j).skip(i) {
                    s.intent = Intent::Sleep;
                    s.power_w = 0.0;
                }
            }
            i = j;
        }
    }

    // ---- current slot action + rough saving ------------------------------
    let cur = slots
        .iter()
        .find(|s| s.start <= inp.now && s.start + inp.slot_secs > inp.now)
        .or_else(|| slots.first());
    let (now_power, now_intent) = match cur {
        Some(s) => (s.power_w as i32, s.intent),
        None => (0, Intent::Idle),
    };
    let saving: f64 = slots
        .iter()
        .filter(|s| s.intent == Intent::Discharge)
        .map(|s| (s.price - median) * (-s.power_w) * slot_h / 1000.0)
        .sum();
    let charged: f64 = slots
        .iter()
        .filter(|s| matches!(s.intent, Intent::Charge | Intent::SelfUse))
        .map(|s| s.power_w * slot_h)
        .sum();
    let reason = format!(
        "optimize: soc={:.0}% floor={:.0}% cap={:.0}%, {} slots, charge {:.2} kWh, discharge {:.2} kWh, bar {:.3} EUR/kWh, hold {}x{:.0}W, sleep {}",
        inp.soc, floor, cap, slots.len(), charged / 1000.0,
        slots.iter().filter(|s| s.intent == Intent::Discharge).map(|s| -s.power_w * slot_h).sum::<f64>() / 1000.0,
        discharge_bar,
        slots.iter().filter(|s| s.intent == Intent::Hold).count(),
        bleed,
        slots.iter().filter(|s| s.intent == Intent::Sleep).count(),
    );
    let balancing_revenue_eur = slots.iter().map(|s| s.balancing_revenue_eur).sum();
    Plan {
        slots,
        now_power_w: now_power,
        now_intent,
        reason,
        est_saving_eur: saving,
        balancing_revenue_eur,
        sell_eur_kwh: 0.0,
        keep_eur_kwh: 0.0,
    }
}

/// Fixed balancing delivery (+ = charge, − = discharge) covering slot `t`,
/// if any scheduled block (e.g. mFRR) overlaps it.
pub(crate) fn balancing_fixed_at(
    windows: &[lce_planner_api::BalancingWindow],
    t: i64,
    slot_secs: i64,
) -> Option<i32> {
    windows
        .iter()
        .filter(|w| t < w.end && w.start < t + slot_secs)
        .filter_map(|w| w.fixed_power_w)
        .max_by_key(|w| w.abs())
}

/// Whether a balancing window starts within the next slot (pre-wake).
pub(crate) fn balancing_soon(
    windows: &[lce_planner_api::BalancingWindow],
    t: i64,
    slot_secs: i64,
) -> bool {
    windows
        .iter()
        .any(|w| w.start >= t && w.start < t + 2 * slot_secs && w.end > t)
}

/// Fill reserved capacity and expected revenue on slots overlapping balancing
/// windows.
pub(crate) fn annotate_balancing(
    slots: &mut [PlanSlot],
    windows: &[lce_planner_api::BalancingWindow],
    slot_secs: i64,
) {
    if windows.is_empty() {
        return;
    }
    for s in slots.iter_mut() {
        let mut up = 0.0f64;
        let mut down = 0.0f64;
        let mut rev = 0.0;
        let mut any = false;
        for w in windows
            .iter()
            .filter(|w| s.start < w.end && w.start < s.start + slot_secs)
        {
            any = true;
            up = up.max(w.up_power_w);
            down = down.max(w.down_power_w);
            let overlap = (w.end.min(s.start + slot_secs) - w.start.max(s.start)).max(0) as f64;
            let hrs = overlap / 3600.0;
            let res_kw = w.up_power_w.max(w.down_power_w) / 1000.0;
            rev += res_kw * hrs * w.capacity_eur_per_kw_h.max(0.0);
            if let Some(fw) = w.fixed_power_w {
                rev += (fw.abs() as f64) * hrs / 1000.0 * w.energy_eur_per_kwh.max(0.0);
            }
        }
        if any {
            s.reserved_up_w = Some(up);
            s.reserved_down_w = Some(down);
            s.balancing_revenue_eur = rev;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_solar_quarters_do_not_lag() {
        let pv = [(0, 0.0), (900, 600.0), (1800, 200.0), (2700, 0.0)];
        for (t, expected) in pv {
            assert_eq!(pv_at(&pv, t), expected);
        }
        assert_eq!(pv_at(&[(0, 123.0), (3600, 456.0)], 2700), 123.0);
    }

    fn base(now: i64) -> Inputs<'static> {
        // Leak-free static slices are inconvenient; build owned then leak for test.
        let prices: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| {
                    (
                        now + i as i64 * 900,
                        if i < 32 {
                            0.10
                        } else if i < 64 {
                            0.30
                        } else {
                            0.15
                        },
                    )
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let pv: &'static [(i64, f64)] = &[];
        Inputs {
            prices,
            pv,
            load: &[],
            load_w: 500.0,
            soc: 50.0,
            capacity_wh: 15000.0,
            // The host passes the absolute minimum as `reserve` and the gap as
            // the margin: 10 + 2 was the old "reserve + margin" floor (12%).
            reserve_percent: 12.0,
            reserve_margin_percent: 0.0,
            max_soc_percent: 100.0,
            charge_limit_w: 3000.0,
            discharge_limit_w: 3000.0,
            round_trip_eff: 0.9,
            min_spread: 0.03,
            self_consumption_w: 0.0,
            forced_idle: &[],
            forced: &[],
            balancing: &[],
            estimated_from: None,
            sleep_min_slots: 0,
            sell_from_battery: true,
            now,
            slot_secs: 900,
        }
    }

    #[test]
    fn forced_slots_are_simulated_and_planned_around() {
        let now = 1_000_000;
        let charged = |p: &Plan| -> f64 {
            p.slots[2..32]
                .iter()
                .filter(|s| s.intent == Intent::Charge)
                .map(|s| s.power_w)
                .sum()
        };
        let plain = plan(&base(now));
        // Discharge to 20 % in the first two slots; charge to 100 % at slot 40.
        let forced: &'static [(i64, u8)] =
            Box::leak(vec![(now, 236), (now + 900, 236), (now + 40 * 900, 100)].into_boxed_slice());
        let mut inp = base(now);
        inp.forced = forced;
        let p = plan(&inp);
        assert_eq!(p.slots[0].intent, Intent::Discharge, "{}", p.reason);
        assert!(
            (p.slots[0].power_w + 3000.0).abs() < 1.0,
            "{}",
            p.slots[0].power_w
        );
        assert_eq!(p.slots[1].intent, Intent::Discharge);
        assert_eq!(p.slots[40].intent, Intent::Charge, "{}", p.reason);
        // The 1.5 kWh discharged up front is bought back in the cheap block.
        assert!(
            charged(&p) > charged(&plain) + 1000.0,
            "{} vs {}",
            charged(&p),
            charged(&plain)
        );
    }

    #[test]
    fn sleep_converts_long_idle_runs_only() {
        let now = 1_000_000;
        let mut inp = base(now);
        inp.sleep_min_slots = 2;
        let p = plan(&inp);
        // No PV in this fixture: every idle slot belongs to a long run and
        // must convert; no hold slots exist (bleed 0).
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Sleep),
            "no sleep slots: {}",
            p.reason
        );
        assert!(
            !p.slots.iter().any(|s| s.intent == Intent::Idle),
            "idle left over: {}",
            p.reason
        );
        assert!(p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Sleep)
            .all(|s| s.power_w == 0.0));
        // Sleep beats hold: with a bleed configured, cheap non-charge slots
        // become sleep slots, not hold slots.
        let mut inp2 = base(now);
        inp2.sleep_min_slots = 2;
        inp2.self_consumption_w = 180.0;
        let p2 = plan(&inp2);
        assert!(p2.slots.iter().any(|s| s.intent == Intent::Sleep));
        // PV slots must never sleep (a sleeping inverter cannot run MPPT).
        let pv: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| (now + i as i64 * 900, if i < 48 { 0.0 } else { 800.0 }))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp3 = base(now);
        inp3.sleep_min_slots = 2;
        inp3.pv = pv;
        let p3 = plan(&inp3);
        assert!(p3
            .slots
            .iter()
            .filter(|s| s.pv_w >= 50.0)
            .all(|s| s.intent != Intent::Sleep));
        // min_slots 0 disables sleep planning.
        let p4 = plan(&base(now));
        assert!(!p4.slots.iter().any(|s| s.intent == Intent::Sleep));
        // Schedule-pinned idle slots stay awake.
        let pin: &'static [i64] = Box::leak(
            (0..96)
                .map(|i| now + i * 900)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp5 = base(now);
        inp5.sleep_min_slots = 2;
        inp5.forced_idle = pin;
        let p5 = plan(&inp5);
        assert!(!p5.slots.iter().any(|s| s.intent == Intent::Sleep));
    }

    /// Live repro (2026-12-04): a nearly full pack (99% of 16.5 kWh, cap
    /// 100%) leaves ~165 Wh of room. Later sale blocks used to book their
    /// recharge into cheap night slots before the first discharge block
    /// without checking the room at those slots' own time; the final walk's
    /// cap clamp then dumped the token remainder into the earliest assigned
    /// slot — the current one — on every replan, so the planned sleep never
    /// engaged and the pack trickle-charged at a price that was not even
    /// the cheapest.
    fn full_pack_inputs(now: i64, soc: f64) -> Inputs<'static> {
        // 20 cheap night slots (cheapest at index 5, slot 0 deliberately
        // NOT the cheapest), a 16-slot morning peak, 34 midday slots, an
        // 8-slot evening peak, then flat.
        let prices: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| {
                    let p = match i {
                        0 => 0.280,
                        1..=4 => 0.270 - 0.002 * i as f64,
                        5 => 0.240,
                        6..=19 => 0.285,
                        20..=35 => 0.650,
                        36..=69 => 0.300,
                        70..=77 => 0.620,
                        _ => 0.400,
                    };
                    (now + i as i64 * 900, p)
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp = base(now);
        inp.prices = prices;
        inp.soc = soc;
        inp.capacity_wh = 16543.0;
        inp.reserve_percent = 25.0;
        inp.reserve_margin_percent = 3.0;
        inp.sleep_min_slots = 4;
        inp
    }

    #[test]
    fn full_pack_phantom_charge_does_not_pin_the_current_slot() {
        let now = 1_000_000;
        let inp = full_pack_inputs(now, 99.0);
        let p = plan(&inp);
        assert_ne!(
            p.slots[0].intent,
            Intent::Charge,
            "the current slot must not be glued to a phantom charge: {}",
            p.reason
        );
        assert_eq!(
            p.slots[0].intent,
            Intent::Sleep,
            "night run should sleep: {}",
            p.reason
        );
        // Everything charged before the first discharge must fit the real
        // room (~165 Wh), and no slot may carry a sub-threshold trickle.
        let first_discharge = p
            .slots
            .iter()
            .position(|s| s.intent == Intent::Discharge)
            .unwrap();
        let pre_wh: f64 = p.slots[..first_discharge]
            .iter()
            .filter(|s| s.intent == Intent::Charge)
            .map(|s| s.power_w * 0.25)
            .sum();
        assert!(
            pre_wh <= 170.0,
            "pre-discharge charge {pre_wh} Wh exceeds the real room"
        );
        assert!(
            p.slots
                .iter()
                .all(|s| s.intent != Intent::Charge || s.power_w >= MIN_CHARGE_W),
            "token charge slot left in the plan: {}",
            p.reason
        );
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Discharge),
            "peak sale missing"
        );
    }

    #[test]
    fn token_topup_below_min_charge_is_dropped() {
        let now = 1_000_000;
        // Single evening peak; 99.9% of 16.5 kWh leaves ~17 Wh of room, so
        // the top-up the peak's need asks for is a ~66 W trickle, which
        // must not become a Charge slot.
        let prices: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| {
                    (
                        now + i as i64 * 900,
                        if (20..36).contains(&i) { 0.650 } else { 0.300 },
                    )
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp = full_pack_inputs(now, 99.9);
        inp.prices = prices;
        let p = plan(&inp);
        assert!(
            !p.slots.iter().any(|s| s.intent == Intent::Charge),
            "phantom top-up planned: {}",
            p.reason
        );
    }

    #[test]
    fn scarce_budget_serves_the_priciest_block() {
        // Live scenario (2026-12-04): full pack, a morning peak and a
        // pricier evening peak, no cheap slots in between. Chronological
        // funding spent the whole budget on the morning and left the
        // evening peak — the day's best prices — sleeping. The budget must
        // go to the pricier block first.
        let now = 1_000_000;
        let prices: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| {
                    let p = match i {
                        20..=35 => 0.60, // morning peak
                        60..=75 => 0.75, // evening peak (best prices)
                        _ => 0.55,       // flat, too dear to arbitrage the morning
                    };
                    (now + i as i64 * 900, p)
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp = base(now);
        inp.prices = prices;
        inp.soc = 60.0; // 9 kWh of 15, 7.2 kWh above the 12% floor
        let p = plan(&inp);
        let discharged: Vec<f64> = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .map(|s| s.price)
            .collect();
        assert!(!discharged.is_empty(), "no discharge at all: {}", p.reason);
        assert!(
            discharged.iter().all(|&pr| pr >= 0.75),
            "budget leaked to the cheaper block: {discharged:?} ({})",
            p.reason
        );
    }

    #[test]
    fn lower_priced_block_is_still_funded_by_cheap_charges() {
        // The pricier evening block reserves the whole starting budget;
        // the cheaper morning block must then be funded by the cheap night
        // slots before it, not starve.
        let now = 1_000_000;
        let prices: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| {
                    let p = match i {
                        0..=15 => 0.10,  // cheap night
                        16..=31 => 0.60, // morning peak
                        64..=79 => 0.75, // evening peak
                        _ => 0.35,
                    };
                    (now + i as i64 * 900, p)
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp = base(now);
        inp.prices = prices;
        inp.soc = 20.0; // only 1.2 kWh above the floor
        let p = plan(&inp);
        let evening = &p.slots[64..80];
        assert!(
            evening.iter().all(|s| s.intent == Intent::Discharge),
            "evening peak not fully served: {}",
            p.reason
        );
        assert!(
            p.slots[16..32]
                .iter()
                .any(|s| s.intent == Intent::Discharge),
            "morning block starved although cheap night slots could fund it: {}",
            p.reason
        );
        // The morning discharge must be funded by night charges, and the
        // trajectory must respect floor and cap throughout.
        assert!(p.slots[..16].iter().any(|s| s.intent == Intent::Charge));
        let t = trajectory(&p, inp.soc, inp.capacity_wh);
        assert!(
            t.iter().all(|&x| (12.0 - 1e-6..=100.0 + 1e-6).contains(&x)),
            "{t:?}"
        );
    }

    #[test]
    fn estimated_slots_are_flagged() {
        let now = 1_000_000;
        let mut inp = base(now);
        inp.estimated_from = Some(now + 32 * 900);
        let p = plan(&inp);
        assert!(p.slots[..32].iter().all(|s| !s.estimated));
        assert!(p.slots[32..].iter().all(|s| s.estimated));
    }

    /// Live repro (2026-12-04, SE4): full pack, a morning block and a
    /// pricier evening block whose tail slot sits exactly ON the median
    /// discharge bar. Ranking blocks by their minimum let that one marginal
    /// slot demote the whole evening run below the morning, so the budget
    /// was spent at 0.63-0.71 and the 0.70-0.75 evening top slept. Blocks
    /// are ranked by mean price and allocated best-slot-first instead.
    #[test]
    fn median_tail_slot_does_not_demote_the_evening_block() {
        let now = 1796364649;
        let prices: &'static [(i64, f64)] = Box::leak(
            vec![
                (1796364000, 0.4205),
                (1796364900, 0.54492),
                (1796365800, 0.65043),
                (1796366700, 0.68681),
                (1796367600, 0.66985),
                (1796368500, 0.65774),
                (1796369400, 0.65653),
                (1796370300, 0.62932),
                (1796371200, 0.64761),
                (1796372100, 0.63523),
                (1796373000, 0.65859),
                (1796373900, 0.71061),
                (1796374800, 0.64825),
                (1796375700, 0.69062),
                (1796376600, 0.63292),
                (1796377500, 0.63654),
                (1796378400, 0.60333),
                (1796379300, 0.59548),
                (1796380200, 0.57414),
                (1796381100, 0.55842),
                (1796382000, 0.53062),
                (1796382900, 0.53493),
                (1796383800, 0.54605),
                (1796384700, 0.57566),
                (1796385600, 0.60011),
                (1796386500, 0.59464),
                (1796387400, 0.579),
                (1796388300, 0.58526),
                (1796389200, 0.57376),
                (1796390100, 0.59549),
                (1796391000, 0.64976),
                (1796391900, 0.67804),
                (1796392800, 0.64282),
                (1796393700, 0.67754),
                (1796394600, 0.69561),
                (1796395500, 0.72192),
                (1796396400, 0.71551),
                (1796397300, 0.73593),
                (1796398200, 0.69016),
                (1796399100, 0.7458),
                (1796400000, 0.71056),
                (1796400900, 0.71531),
                (1796401800, 0.69437),
                (1796402700, 0.70003),
                (1796403600, 0.69185),
                (1796404500, 0.65003),
                (1796405400, 0.6719),
                (1796406300, 0.64852),
                (1796407200, 0.66634),
                (1796408100, 0.60388),
                (1796409000, 0.59187),
                (1796409900, 0.51652),
                (1796410800, 0.53859),
                (1796411700, 0.46574),
                (1796412600, 0.40158),
                (1796413500, 0.36012),
                (1796414400, 0.36825),
                (1796415300, 0.34706),
                (1796416200, 0.33005),
                (1796417100, 0.30626),
                (1796418000, 0.32622),
                (1796418900, 0.30573),
                (1796419800, 0.30361),
                (1796420700, 0.28106),
                (1796421600, 0.2895),
                (1796422500, 0.269),
                (1796423400, 0.26517),
                (1796424300, 0.25608),
            ]
            .into_boxed_slice(),
        );
        let mut inp = base(now);
        inp.prices = prices;
        inp.soc = 99.0;
        inp.capacity_wh = 15938.0;
        inp.reserve_percent = 25.0;
        inp.reserve_margin_percent = 3.0;
        inp.max_soc_percent = 95.0;
        let p = plan(&inp);
        let dis: Vec<&PlanSlot> = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .collect();
        assert!(!dis.is_empty(), "no discharge: {}", p.reason);
        // The whole budget goes to the evening run: nothing before 14:30,
        // and every discharged slot beats the morning block's 0.629 floor.
        assert!(
            dis.iter().all(|s| s.start >= 1796391000),
            "morning discharged: {}",
            p.reason
        );
        assert!(
            dis.iter().all(|s| s.price > 0.64),
            "cheap slot discharged: {}",
            p.reason
        );
        // The day's best slot (0.7458) sells at full power.
        let top = p
            .slots
            .iter()
            .find(|s| (s.price - 0.7458).abs() < 1e-9)
            .unwrap();
        assert_eq!(top.intent, Intent::Discharge);
        assert!((top.power_w + 3000.0).abs() < 1.0);
    }

    #[test]
    fn charges_cheap_discharges_expensive() {
        let now = 1_000_000;
        let p = plan(&base(now));
        assert!(p.slots.iter().any(|s| s.intent == Intent::Charge));
        assert!(p.slots.iter().any(|s| s.intent == Intent::Discharge));
        // Charge slots must be cheaper than discharge slots.
        let max_charge = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Charge)
            .map(|s| s.price)
            .fold(0.0, f64::max);
        let min_disch = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .map(|s| s.price)
            .fold(f64::MAX, f64::min);
        assert!(
            max_charge < min_disch,
            "charge {max_charge} disc {min_disch}"
        );
        assert!(p.est_saving_eur > 0.0);
    }

    /// Projected pack trajectory (%) over the plan, from the slot powers.
    fn trajectory(p: &Plan, soc: f64, capacity_wh: f64) -> Vec<f64> {
        let mut wh = capacity_wh * soc / 100.0;
        p.slots
            .iter()
            .map(|s| {
                wh += s.power_w * 0.25;
                wh * 100.0 / capacity_wh
            })
            .collect()
    }

    #[test]
    fn greedy_and_dp_share_the_planning_floor() {
        // The two planners must agree on the floor for every margin sign;
        // floor = max(reserve, absolute_min − margin) with the absolute
        // minimum passed in `reserve` (a positive margin plans further up,
        // a negative one cannot plan below the defense line).
        for r in [0.0, 10.0, 15.0, 25.0] {
            for m in [0.0, 3.0, 5.0, -5.0] {
                let f = planner_floor_percent(r, m);
                let want = (r - m.max(0.0)).clamp(0.0, 100.0);
                assert!((f - want).abs() < 1e-9, "r={r} m={m} -> {f}");
                assert_eq!(f, crate::dp::plan_floor_for_test(r, m));
            }
        }
    }

    #[test]
    fn respects_reserve() {
        let now = 1_000_000;
        let mut inp = base(now);
        inp.soc = 11.0; // below the 12% floor: nothing to sell yet
        let p = plan(&inp);
        // The trajectory may charge cheap and sell later, but it must never
        // dip below the floor.
        let t = trajectory(&p, inp.soc, inp.capacity_wh);
        assert!(t.iter().all(|&x| x >= 12.0 - 1e-6), "floor crossed: {t:?}");
        // And the first action can only be a charge (or nothing).
        let first = p.slots.iter().find(|s| {
            s.intent != Intent::Idle && s.intent != Intent::Hold && s.intent != Intent::Sleep
        });
        assert!(first.map(|s| s.intent) != Some(Intent::Discharge));
    }

    #[test]
    fn charges_in_the_cheapest_slots_first() {
        let now = 1_000_000;
        // Early mediocre-cheap slots (0.15), then a genuinely cheap window
        // (0.10), then an expensive sale block. With a capped battery the
        // planner must fill from the 0.10 window, not greedily from 0.15.
        let prices: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| {
                    (
                        now + i as i64 * 900,
                        if i < 16 {
                            0.15
                        } else if i < 32 {
                            0.10
                        } else {
                            0.50
                        },
                    )
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp = base(now);
        inp.prices = prices;
        let p = plan(&inp);
        let charges: Vec<f64> = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Charge)
            .map(|s| s.price)
            .collect();
        assert!(!charges.is_empty(), "no charge: {}", p.reason);
        assert!(
            charges.iter().all(|&c| c <= 0.10 + 1e-9),
            "charged above the cheapest window: {charges:?}"
        );
        assert!(p.slots.iter().any(|s| s.intent == Intent::Discharge));
    }

    #[test]
    fn cheap_night_charge_buys_tomorrows_discharge() {
        // The scenario that motivated trajectory planning: battery nearly
        // empty now, cheap slots first, expensive slots later. The plan must
        // show BOTH the night charge and the next-day discharge.
        let now = 1_000_000;
        let mut inp = base(now);
        inp.soc = 15.0; // just above the 12% floor
        let p = plan(&inp);
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Charge),
            "no charge: {}",
            p.reason
        );
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Discharge),
            "no discharge: {}",
            p.reason
        );
        // Every discharge comes after a charge (no time travel), and the
        // trajectory stays inside [floor, cap].
        let t = trajectory(&p, inp.soc, inp.capacity_wh);
        assert!(
            t.iter().all(|&x| (12.0 - 1e-6..=100.0 + 1e-6).contains(&x)),
            "{t:?}"
        );
        let first_dis = p
            .slots
            .iter()
            .position(|s| s.intent == Intent::Discharge)
            .unwrap();
        assert!(p.slots[..first_dis]
            .iter()
            .any(|s| s.intent == Intent::Charge));
    }

    #[test]
    fn no_action_when_flat_prices() {
        let now = 1_000_000;
        let prices: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| (now + i * 900, 0.20))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp = base(now);
        inp.prices = prices;
        let p = plan(&inp);
        assert_eq!(p.now_intent, Intent::Idle);
    }

    #[test]
    fn pv_surplus_prefers_charge() {
        let now = 1_000_000;
        // Trailing prices this test: expensive everywhere so grid charge is
        // unattractive, but a big PV surplus should still trigger charge.
        let prices: &'static [(i64, f64)] = Box::leak(
            (0..96)
                .map(|i| (now + i * 900, 0.40))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let pv: &'static [(i64, f64)] = Box::leak(
            (0..48)
                .map(|i| (now + i * 1800, 4000.0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut inp = base(now);
        inp.prices = prices;
        inp.pv = pv;
        inp.load_w = 200.0;
        let p = plan(&inp);
        // Stored as self-use: the surplus, capped at the charge limit.
        assert!(p
            .slots
            .iter()
            .any(|s| s.intent == Intent::SelfUse && s.power_w > 0.0));
        assert!(p.slots.iter().all(|s| s.power_w <= 3000.0));
    }

    #[test]
    fn selling_off_discharges_only_the_house_load() {
        let now = 1_000_000;
        let mut inp = base(now);
        inp.sell_from_battery = false;
        inp.load_w = 500.0;
        let p = plan(&inp);
        let dis: Vec<&PlanSlot> = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .collect();
        assert!(!dis.is_empty(), "{}", p.reason);
        assert!(
            dis.iter().all(|s| s.power_w >= -500.0 - 1e-6),
            "{}",
            p.reason
        );
        // The same energy spread over more of the dear block than with
        // selling on, which sizes each slot at the 3 kW limit.
        inp.sell_from_battery = true;
        let sold = plan(&inp)
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .count();
        assert!(dis.len() > sold, "{} vs {sold}", dis.len());
    }

    #[test]
    fn surplus_uses_the_slot_load_forecast() {
        let now = 1_000_000;
        let mut inp = base(now);
        inp.sell_from_battery = false;
        let pv: &'static [(i64, f64)] = Box::leak(vec![(now, 1500.0)].into_boxed_slice());
        // The house draws 2 kW in the first slot: 1.5 kW of PV is no surplus
        // there, although the current load (500 W) alone would say so.
        let load: &'static [(i64, f64)] = Box::leak(vec![(now, 2000.0)].into_boxed_slice());
        inp.pv = pv;
        inp.load = load;
        let p = plan(&inp);
        assert!(
            p.slots[0].intent != Intent::SelfUse || p.slots[0].power_w == 0.0,
            "{:?}",
            p.slots[0]
        );
    }

    #[test]
    fn empty_prices_is_idle() {
        let inp = Inputs {
            prices: &[],
            pv: &[],
            load: &[],
            load_w: 0.0,
            soc: 50.0,
            capacity_wh: 1000.0,
            reserve_percent: 10.0,
            reserve_margin_percent: 0.0,
            max_soc_percent: 100.0,
            charge_limit_w: 1000.0,
            discharge_limit_w: 1000.0,
            round_trip_eff: 0.9,
            min_spread: 0.03,
            self_consumption_w: 0.0,
            forced_idle: &[],
            forced: &[],
            balancing: &[],
            estimated_from: None,
            sleep_min_slots: 0,
            sell_from_battery: false,
            now: 0,
            slot_secs: 900,
        };
        let p = plan(&inp);
        assert_eq!(p.now_power_w, 0);
    }

    #[test]
    fn cheap_slots_hold_the_bleed() {
        let now = 1_000_000;
        let mut inp = base(now);
        inp.self_consumption_w = 200.0;
        let p = plan(&inp);
        // Cheapest slots (0.10 EUR, first 8h) must hold at +200 W, not idle.
        let holds: Vec<_> = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Hold)
            .collect();
        assert!(!holds.is_empty(), "no hold slots: {}", p.reason);
        assert!(holds.iter().all(|s| (s.power_w - 200.0).abs() < 1.0));
        assert!(holds.iter().all(|s| s.price <= 0.10 / 0.9 + 1e-9));
        // Expensive slots (0.30) must NOT hold: the battery pays the bleed.
        assert!(!p
            .slots
            .iter()
            .any(|s| s.intent == Intent::Hold && s.price > 0.20));
        // A hold slot active now yields a small positive setpoint.
        let now_slot = p
            .slots
            .iter()
            .find(|s| s.start <= now && s.start + 900 > now)
            .unwrap();
        if now_slot.intent == Intent::Hold {
            assert!(p.now_power_w > 0 && p.now_power_w <= 200);
        }
    }

    #[test]
    fn no_bleed_no_hold() {
        let now = 1_000_000;
        let p = plan(&base(now)); // self_consumption_w = 0
        assert!(!p.slots.iter().any(|s| s.intent == Intent::Hold));
    }

    #[test]
    fn bleed_shrinks_the_discharge_budget() {
        let now = 1_000_000;
        // 30% of 15 kWh with a 12% floor. The expensive window starts 8 h
        // out; a 500 W bleed eats 4 kWh by then. The trajectory planner
        // charges in the cheap window either way, so discharge still
        // happens — but the bleed must shrink the total sold energy, and
        // the projected pack level must never cross the floor.
        let d = |pl: &Plan| {
            pl.slots
                .iter()
                .filter(|s| s.intent == Intent::Discharge)
                .map(|s| -s.power_w * 0.25)
                .sum::<f64>()
        };
        let mut inp = base(now);
        inp.soc = 30.0;
        inp.self_consumption_w = 500.0;
        let p = plan(&inp);
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Discharge),
            "no discharge: {}",
            p.reason
        );
        let t = trajectory(&p, inp.soc, inp.capacity_wh);
        assert!(t.iter().all(|&x| x >= 12.0 - 1e-6), "floor crossed: {t:?}");
        let mut inp2 = base(now);
        inp2.soc = 30.0;
        let p2 = plan(&inp2);
        assert!(d(&p) < d(&p2), "bled {} vs full {}", d(&p), d(&p2));
    }

    #[test]
    fn forced_idle_slots_are_left_alone() {
        let now = 1_000_000;
        // Pin the cheapest 8 h (the normal charge window) AND the most
        // expensive 8 h (the normal discharge window) to schedule-idle:
        // the planner must not touch any of them.
        let idle: Vec<i64> = (0..32).chain(32..64).map(|i| now + i * 900).collect();
        let mut inp = base(now);
        inp.forced_idle = &idle;
        let p = plan(&inp);
        for s in &p.slots {
            if idle.contains(&s.start) {
                assert_eq!(
                    s.intent,
                    Intent::Idle,
                    "slot {} planned {:?}",
                    s.start,
                    s.intent
                );
                assert_eq!(s.power_w, 0.0);
            }
        }
        // The unconstrained tail (0.15 EUR) is still planned normally.
        assert!(p.slots.iter().any(|s| s.intent != Intent::Idle));
    }
}
