// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Cost-optimal battery planner (dynamic programming) — the alternate planner
// selected by `[optimizer] planner = "dp"`. Pure, deterministic, unit-testable.
//
// Where the greedy planner (`optimizer.rs`) uses price bars and funding rules,
// this one treats the horizon as a shortest-path problem over pack energy:
//
//   state  = pack energy after slot k, discretised to GRID_WH steps
//   action = buy from grid / sell to grid / rest
//   cost   = price * grid energy (signed) + wear * throughput
//            + min_spread * energy charged (once per cycle)
//
// The house's net load (load minus PV) is charged to the grid whatever the
// battery does, so it is a constant of the plan and does not influence the
// choice; what matters is the grid energy the battery buys or sells. The DP
// finds the plan with the minimum total cost over the whole horizon, so a
// cheap slot can fund a peak two days out and the reserve floor / SOC cap are
// genuine state limits rather than heuristics. Output shape mirrors the greedy
// planner's (`optimizer::Plan`) so the policy engine can use either. The
// caller falls back to greedy when this returns `None` (no prices, bad input).

use crate::optimizer::{Intent, Plan, PlanSlot};

/// Discretisation of the pack-energy state, Wh. 100 Wh keeps the terminal
/// rounding error a small fraction of a 15 kWh pack and the state grid
/// tractable for a 48 h horizon (~192 slots).
pub const GRID_WH: f64 = 20.0;

pub struct Inputs<'a> {
    /// (start unix, import price EUR/kWh, export price EUR/kWh). Import is
    /// what the house pays to buy a kWh (spot + tariff + VAT); export is what
    /// it receives for selling one.
    pub prices: &'a [(i64, f64, f64)],
    /// (start unix, PV W) — may be empty.
    pub pv: &'a [(i64, f64)],
    /// (start unix, load W) — may be empty (falls back to `load_w`).
    pub load: &'a [(i64, f64)],
    /// Current load (W) used when the forecast is empty.
    pub load_w: f64,
    pub soc: f64,
    pub capacity_wh: f64,
    pub reserve_percent: f64,
    pub reserve_margin_percent: f64,
    pub max_soc_percent: f64,
    pub charge_limit_w: f64,
    pub discharge_limit_w: f64,
    pub round_trip_eff: f64,
    /// Minimum profit (EUR/kWh) a cycle must clear on top of wear and losses.
    /// Charged once per cycle, on the energy going in.
    pub min_spread: f64,
    /// Wear cost EUR/kWh per unit of grid energy moved (applied per cycle).
    pub wear_eur_per_kwh: f64,
    /// Housekeeping bleed, W (battery loses this at rest). The caller
    /// passes its measured value only once the estimate has settled; until
    /// then it passes 0 and `idle_cost_w` stands in (see below).
    pub self_consumption_w: f64,
    /// Slots the schedule pins to idle (hard constraint).
    pub forced_idle: &'a [i64],
    /// Slots the schedule pins to "charge to N %" (byte 1..=100) or
    /// "discharge to N %" (byte 129..=255): the host runs them at full power
    /// until the target, so the plan simulates exactly that and plans the
    /// other slots around it.
    pub forced: &'a [(i64, u8)],
    /// Slots where the car is charging and the battery must not discharge
    /// (the grid may still charge the battery from surplus PV).
    pub ev_slots: &'a [i64],
    /// Reserved balancing windows (FCR / mFRR): the DP keeps enough SOC
    /// headroom for the contracted endurance, never sleeps the inverters in
    /// or just before a window, pins scheduled mFRR blocks, and credits
    /// capacity + energy revenue against battery wear.
    pub balancing: &'a [lce_planner_api::BalancingWindow],
    /// Allow the battery to export energy to the grid for profit. Off by
    /// default: discharge serves the house only, and any surplus is not sold.
    pub sell_from_battery: bool,
    /// Slots at/after this start carry estimated prices (flagged in output).
    pub estimated_from: Option<i64>,
    pub now: i64,
    pub slot_secs: i64,
    /// Run length (slots) of battery-idle, PV-free slots that the solver marks
    /// as Sleep (inverters off). 0 disables sleep — same condition the greedy
    /// planner uses.
    pub sleep_min_slots: u32,
    /// The inverters' standby draw (W) while they run: a slot that cannot be
    /// slept burns this for nothing, valued at the slot's import price. What
    /// makes micro-arbitrage below the awake cost, and pointless 0-action
    /// slots, lose to Sleep on the DP's own account. The caller passes the
    /// doze threshold (`sleep.doze_pv_w`), which is exactly the PV level at
    /// which running the inverters stops paying for itself. It applies only
    /// until the caller has a settled bleed measurement (`self_consumption_w`
    /// > 0); the measured draw then replaces it.
    pub idle_cost_w: f64,
    /// The setpoint (W) the current slot is already running on, from the
    /// previous plan of the same slot; None at a slot boundary or on the
    /// first plan. A replan inside the slot keeps that kind of action
    /// (charge, discharge or rest) unless another is better by more than
    /// `KEEP_MARGIN_EUR`: late in the day's peak the choice of which quarter
    /// to skip is close to a tie, and a tie flipped the running quarter to
    /// idle and back within five minutes.
    pub running_w: Option<i32>,
}

/// What a different action in the running slot must gain over the whole plan
/// before a replan inside the slot switches to it.
pub const KEEP_MARGIN_EUR: f64 = 0.05;

/// Value of the sample covering `t`: the latest one starting at or before `t`
/// within the hour, so hourly and 15-min series both line up; failing that,
/// the closest sample within an hour.
fn nearest(series: &[(i64, f64)], t: i64, default: f64) -> f64 {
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

/// Build the DP-optimal plan. Returns `None` when the input is unusable, so
/// the caller can fall back to the greedy planner.
/// Test hook: the floor formula `plan()` uses, so a test can assert both
/// planners agree.
#[cfg(test)]
pub fn plan_floor_for_test(reserve: f64, margin: f64) -> f64 {
    crate::optimizer::planner_floor_percent(reserve, margin)
}

pub fn plan(inp: &Inputs) -> Option<Plan> {
    // `round_trip_eff` is the whole cycle; each leg (grid -> pack, pack ->
    // house) loses its square root, as in the greedy planner's `cheapest/eta`.
    let eta = inp.round_trip_eff.clamp(0.5, 1.0).sqrt();
    // Same floor as the greedy planner (the host passes the absolute minimum
    // in reserve_percent before a guest planner sees it).
    let floor =
        crate::optimizer::planner_floor_percent(inp.reserve_percent, inp.reserve_margin_percent);
    let cap = inp.max_soc_percent.clamp(floor, 100.0);
    let cap_wh = if inp.capacity_wh > 0.0 {
        inp.capacity_wh
    } else {
        return None;
    };
    let slot_h = inp.slot_secs as f64 / 3600.0;
    if slot_h <= 0.0 {
        return None;
    }

    let mut future: Vec<(i64, f64, f64)> = inp
        .prices
        .iter()
        .copied()
        .filter(|(s, _, _)| *s + inp.slot_secs > inp.now)
        .collect();
    future.sort_by_key(|(s, _, _)| *s);
    if future.is_empty() {
        return None;
    }

    let n = future.len();
    let starts: Vec<i64> = future.iter().map(|(s, _, _)| *s).collect();
    let import: Vec<f64> = future.iter().map(|(_, i, _)| *i).collect();
    let export: Vec<f64> = future.iter().map(|(_, _, e)| *e).collect();
    let pv: Vec<f64> = starts
        .iter()
        .map(|&t| nearest(inp.pv, t, 0.0).max(0.0))
        .collect();
    let load: Vec<f64> = starts
        .iter()
        .map(|&t| nearest(inp.load, t, inp.load_w).max(0.0))
        .collect();
    let forced: Vec<bool> = starts.iter().map(|s| inp.forced_idle.contains(s)).collect();
    let forced_code: Vec<Option<u8>> = starts
        .iter()
        .map(|s| inp.forced.iter().find(|(t, _)| t == s).map(|(_, c)| *c))
        .collect();
    let ev: Vec<bool> = starts.iter().map(|s| inp.ev_slots.contains(s)).collect();
    let slot_windows: Vec<Vec<&lce_planner_api::BalancingWindow>> = starts
        .iter()
        .map(|&t| {
            inp.balancing
                .iter()
                .filter(|w| t < w.end && w.start < t + inp.slot_secs)
                .collect()
        })
        .collect();
    // Pack-energy state bands: index j in [0, S] is floor_wh_const + j*band Wh.
    let floor_wh_const = cap_wh * floor / 100.0;
    let cap_wh_full = cap_wh * cap / 100.0;
    let span = (cap_wh_full - floor_wh_const).max(0.0);
    if span <= 0.0 {
        return None;
    }

    // Per-slot balancing economics + SOC band required for endurance.
    struct SlotBal {
        floor_wh: f64,
        cap_wh: f64,
        fixed_w: Option<i32>,
        rev_eur: f64,
        fcr_wear_wh: f64,
        energy_rate: f64,
    }
    let slot_bal: Vec<SlotBal> = starts
        .iter()
        .enumerate()
        .map(|(k, &t)| {
            let mut band_floor_wh = f64::NEG_INFINITY;
            let mut band_cap_wh = f64::INFINITY;
            let mut fixed_w = None;
            let mut rev_eur = 0.0;
            let mut fcr_wear_wh = 0.0;
            let mut energy_rate: f64 = 0.0;
            for w in &slot_windows[k] {
                let overlap = (w.end.min(t + inp.slot_secs) - w.start.max(t)).max(0) as f64;
                let hrs = overlap / 3600.0;
                let end_h = (w.endurance_minutes.max(1) as f64 / 60.0).max(0.25);
                let w_floor =
                    (cap_wh * w.min_soc_percent / 100.0).clamp(floor_wh_const, cap_wh_full);
                let w_cap = (cap_wh * w.max_soc_percent / 100.0).clamp(floor_wh_const, cap_wh_full);
                let up_need = (w.up_power_w.max(0.0) * end_h).min(span);
                let down_need = (w.down_power_w.max(0.0) * end_h).min(span);
                let up_floor = (floor_wh_const + up_need).max(w_floor);
                let down_cap = (cap_wh_full - down_need).min(w_cap);
                // Never let two large reservations invert the feasible band:
                // share the usable span proportionally if they exceed it.
                let need = (up_floor - floor_wh_const) + (cap_wh_full - down_cap);
                if need > span && need > 0.0 {
                    let scale = span / need;
                    band_floor_wh =
                        band_floor_wh.max(floor_wh_const + (up_floor - floor_wh_const) * scale);
                    band_cap_wh = band_cap_wh.min(cap_wh_full - (cap_wh_full - down_cap) * scale);
                } else {
                    band_floor_wh = band_floor_wh.max(up_floor);
                    band_cap_wh = band_cap_wh.min(down_cap);
                }
                if let Some(fw) = w.fixed_power_w {
                    if fixed_w.map(|cur: i32| fw.abs() > cur.abs()).unwrap_or(true) {
                        fixed_w = Some(fw);
                    }
                }
                let res_kw = w.up_power_w.max(w.down_power_w).max(0.0) / 1000.0;
                rev_eur += res_kw * hrs * w.capacity_eur_per_kw_h.max(0.0);
                fcr_wear_wh += w.expected_throughput_w.max(0.0) * hrs;
                energy_rate = energy_rate.max(w.energy_eur_per_kwh.max(0.0));
            }
            if !band_floor_wh.is_finite() {
                band_floor_wh = floor_wh_const;
            }
            if !band_cap_wh.is_finite() {
                band_cap_wh = cap_wh_full;
            }
            if band_cap_wh < band_floor_wh + 1.0 {
                let mid = 0.5 * (band_cap_wh + band_floor_wh);
                band_floor_wh = (mid - 1.0).max(floor_wh_const);
                band_cap_wh = (mid + 1.0).min(cap_wh_full);
            }
            SlotBal {
                floor_wh: band_floor_wh,
                cap_wh: band_cap_wh,
                fixed_w,
                rev_eur,
                fcr_wear_wh,
                energy_rate,
            }
        })
        .collect();
    // Slots that end up with the inverters off: the sleep pass below
    // re-labels every run of at least `sleep_min_slots` idle-eligible
    // (PV-free, unforced) slots as Sleep, so an idle slot inside such a run
    // costs nothing to keep. Everything else is awake and burns the
    // standby draw.
    let can_sleep: Vec<bool> = {
        let mut v = vec![false; n];
        if inp.sleep_min_slots > 0 {
            let eligible = |k: usize| {
                !forced[k]
                    && forced_code[k].is_none()
                    && pv[k] < 50.0
                    && slot_bal[k].fixed_w.is_none()
                    && slot_windows[k].is_empty()
                    && !crate::optimizer::balancing_soon(inp.balancing, starts[k], inp.slot_secs)
            };
            let mut k = 0;
            while k < n {
                if !eligible(k) {
                    k += 1;
                    continue;
                }
                let mut e = k;
                while e < n && eligible(e) {
                    e += 1;
                }
                if e - k >= inp.sleep_min_slots as usize {
                    for s in v.iter_mut().take(e).skip(k) {
                        *s = true;
                    }
                }
                k = e;
            }
        }
        v
    };
    let bleed_wh = inp.self_consumption_w.max(0.0) * slot_h;
    // Awake cost of slot k: the inverters' own draw, bought at the import
    // price of the hour. Charged for every action slot and for idle slots
    // outside sleep runs, so no plan slips past it by idling at a token
    // wattage. A measured draw (`self_consumption_w`) already leaves the pack
    // as bleed in those slots, so only the part that did not (`drained_wh`
    // short of it: an empty pack, or a rest rounded to its state band) is
    // bought. `idle_cost_w` stands in until a settled draw is measured.
    let awake_eur = |k: usize, drained_wh: f64| -> f64 {
        let bought_wh = if bleed_wh > 0.0 {
            (bleed_wh - drained_wh).max(0.0)
        } else {
            inp.idle_cost_w.max(0.0) * slot_h
        };
        bought_wh / 1000.0 * import[k]
    };

    let steps = (span / GRID_WH).ceil().max(1.0) as usize;
    let band = span / steps as f64;
    let energy_of = |j: usize| -> f64 { floor_wh_const + j as f64 * band };
    let index_of = |e: f64| -> usize {
        if band <= 0.0 {
            return 0;
        }
        (((e - floor_wh_const) / band)
            .round()
            .clamp(0.0, steps as f64)) as usize
    };

    let start_idx = index_of(cap_wh * inp.soc / 100.0);
    // Wear is paid on every kWh moved, either way. The minimum spread is a
    // hurdle for a whole cycle, so only charging pays it: on both legs it
    // would count twice, and stored energy is already bought and past it.
    // (Spread-once fix ported from Hannes Westman's fork.)
    let wear = inp.wear_eur_per_kwh.max(0.0);
    let min_spread = inp.min_spread.max(0.0);

    // Backwards value iteration: value_next[j] = min cost from slot k+1 to the
    // end at state j. arg[k][j] = (next_state, battery power W) for the chosen
    // action, so the forward pass can reconstruct the plan.
    let inf = f64::INFINITY;
    // Energy left above the floor at the end of the horizon is not worthless:
    // it saves an import after the horizon. Credit it at the horizon's mean
    // import price after the discharge loss, so the plan neither dumps the
    // pack in the last slots nor ignores a refill that the next day needs.
    let mean_import = import.iter().sum::<f64>() / n as f64;
    let terminal =
        |j: usize| -> f64 { -(energy_of(j) - floor_wh_const) / 1000.0 * eta * mean_import };
    let mut value_next: Vec<f64> = (0..=steps).map(terminal).collect();
    let mut arg: Vec<Vec<(u16, i32)>> = vec![vec![(0, 0); steps + 1]; n];

    // Cost-to-go from the start of slot 1, kept for the sell/keep prices.
    let mut value_after_now: Vec<f64> = value_next.clone();
    for k in (0..n).rev() {
        if k == 0 {
            value_after_now.clone_from(&value_next);
        }
        let imp = import[k];
        let exp = export[k];
        // House net demand (W, + = import needed). This is served from the
        // battery first; whatever is left is grid import, and any battery
        // surplus beyond it is grid export.
        let house_w = (load[k] - pv[k]).max(0.0);
        // PV the house does not use (W). Storing it only costs the export it
        // forgoes; whatever is not stored is exported.
        let surplus_w = (pv[k] - load[k]).max(0.0);
        // Cost of moving the pack from `e_base` to state `target_j` in this
        // slot (grid import/export, wear, spread hurdle), or None when it
        // would export battery energy without selling allowed.
        let bal = &slot_bal[k];
        let step_cost = |e_base: f64, target_j: usize, allow_export: bool| -> Option<f64> {
            let delta = energy_of(target_j) - e_base;
            let grid_e = if delta >= 0.0 {
                delta / eta
            } else {
                delta * eta
            };
            let dis_wh = (-grid_e).max(0.0);
            let to_house_wh = dis_wh.min(house_w * slot_h);
            let to_grid_wh = dis_wh - to_house_wh;
            if to_grid_wh > 1.0 && !inp.sell_from_battery && !allow_export {
                return None;
            }
            let in_wh = grid_e.max(0.0);
            let from_pv_wh = in_wh.min(surplus_w * slot_h);
            let cost = from_pv_wh / 1000.0 * exp + (in_wh - from_pv_wh) / 1000.0 * imp
                - to_house_wh / 1000.0 * imp
                - to_grid_wh / 1000.0 * exp;
            // Standby FCR earns capacity revenue for keeping headroom and
            // inverters available; scheduled (fixed) blocks earn theirs on
            // delivered power in the fixed_w branch below.
            let standby_rev = if bal.fixed_w.is_some() {
                0.0
            } else {
                bal.rev_eur
            };
            Some(
                cost + grid_e.abs() / 1000.0 * wear + in_wh / 1000.0 * min_spread - standby_rev
                    + bal.fcr_wear_wh / 1000.0 * wear,
            )
        };
        let mut value_cur = vec![inf; steps + 1];
        for j in 0..=steps {
            let e_now = energy_of(j);
            if forced[k] {
                let j2 = index_of((e_now - bleed_wh).max(floor_wh_const));
                value_cur[j] = value_next[j2] + awake_eur(k, e_now - energy_of(j2));
                arg[k][j] = (j2 as u16, 0);
                continue;
            }
            if let Some(code) = forced_code[k] {
                // The host's override: full power towards the target, then 0 W.
                let e_base = (e_now - bleed_wh).max(floor_wh_const);
                let (target_j, w) = if (1..=100).contains(&code) {
                    let goal =
                        (cap_wh * f64::from(code) / 100.0).clamp(floor_wh_const, cap_wh_full);
                    let to = (e_base + inp.charge_limit_w * slot_h * eta).min(goal);
                    if to > e_base + 0.5 {
                        let jt = index_of(to);
                        (jt, (energy_of(jt) - e_base).max(0.0) / eta / slot_h)
                    } else {
                        (index_of(e_base), 0.0)
                    }
                } else {
                    let goal =
                        (cap_wh * f64::from(256 - u32::from(code)) / 100.0).max(floor_wh_const);
                    let to = (e_base - inp.discharge_limit_w * slot_h / eta).max(goal);
                    if to < e_base - 0.5 {
                        let jt = index_of(to);
                        (jt, -(e_base - energy_of(jt)).max(0.0) * eta / slot_h)
                    } else {
                        (index_of(e_base), 0.0)
                    }
                };
                let c = step_cost(e_base, target_j, true).unwrap_or(0.0);
                value_cur[j] = c + awake_eur(k, e_now - e_base) + value_next[target_j];
                arg[k][j] = (target_j as u16, w as i32);
                continue;
            }
            // Scheduled balancing block (e.g. mFRR): deliver the contracted
            // power inside the balancing SOC band, earning energy + capacity
            // revenue while the DP optimises every other slot around it.
            if let Some(fw) = bal.fixed_w {
                // Never clamp e_base up to the balancing floor: energy above
                // the floor must have been charged in earlier slots.
                let e_base = (e_now - bleed_wh).max(floor_wh_const);
                let (target_j, w) = if fw > 0 {
                    let to = (e_base + f64::from(fw) * slot_h * eta).min(bal.cap_wh);
                    if to > e_base + 0.5 {
                        let jt = index_of(to);
                        let pw = (energy_of(jt) - e_base) / eta / slot_h;
                        (jt, pw as i32)
                    } else {
                        (index_of(e_base), 0)
                    }
                } else if fw < 0 {
                    let to = (e_base - f64::from(-fw) * slot_h / eta).max(bal.floor_wh);
                    if to < e_base - 0.5 {
                        let jt = index_of(to);
                        let pw = -(e_base - energy_of(jt)) * eta / slot_h;
                        (jt, pw as i32)
                    } else {
                        (index_of(e_base), 0)
                    }
                } else {
                    (index_of(e_base), 0)
                };
                let base_cost = step_cost(e_base, target_j, true).unwrap_or(0.0);
                // Credit activated energy and pro-rata capacity revenue only
                // for power actually delivered — 0 W delivery earns nothing,
                // so the DP charges ahead to meet the contracted block.
                let delivered_frac = if fw != 0 {
                    (f64::from(w.abs()) / f64::from(fw.abs())).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let cap_rev = bal.rev_eur * delivered_frac;
                let energy_rev = f64::from(w.abs()) * slot_h / 1000.0 * bal.energy_rate;
                value_cur[j] = base_cost - cap_rev - energy_rev
                    + awake_eur(k, e_now - e_base)
                    + value_next[target_j];
                arg[k][j] = (target_j as u16, w);
                continue;
            }
            // The bleed drains the pack in every slot, whatever the setpoint;
            // each action starts from what is left after it. During an FCR
            // reservation, rest returns the pack into the required endurance
            // band [bal.floor_wh, bal.cap_wh].
            let e_base = (e_now - bleed_wh).max(floor_wh_const);
            let rest_e = if slot_windows[k].is_empty() {
                e_base
            } else {
                e_base.clamp(bal.floor_wh, bal.cap_wh)
            };
            // Resting inside a sleep run has the inverters off, and a
            // powered-down inverter loses nothing: billing the (awake) bleed
            // there made holding a night charge until the evening look like
            // a loss, and a 160 W bleed once erased the whole night charge.
            let j_rest = if can_sleep[k] { j } else { index_of(rest_e) };
            let rest_cost = if slot_windows[k].is_empty() || j_rest == index_of(e_base) {
                if can_sleep[k] {
                    0.0
                } else {
                    awake_eur(k, e_now - energy_of(j_rest))
                }
            } else {
                // Steering back into the balancing reserve band is a real move.
                step_cost(e_base, j_rest, true).unwrap_or(0.0) + awake_eur(k, e_now - e_base)
            };
            let mut best = value_next[j_rest] + rest_cost;
            let mut best_to = j_rest as u16;
            let mut best_w = if can_sleep[k] || j_rest == index_of(e_base) {
                0
            } else {
                ((energy_of(j_rest) - e_base) / slot_h) as i32
            };
            // In the running slot the action already under way wins unless
            // another is clearly better (see `running_w`). Only the choice is
            // biased; the values stay the true costs.
            let keep = |w: i32| -> f64 {
                if k == 0 && inp.running_w.is_some_and(|r| r.signum() == w.signum()) {
                    KEEP_MARGIN_EUR
                } else {
                    0.0
                }
            };
            let mut best_cmp = best - keep(best_w);
            let mut consider = |target_j: usize, net_w: f64| {
                // Discharge serves the house first; export beyond it only
                // when selling is enabled (step_cost returns None otherwise).
                let Some(cost) = step_cost(e_base, target_j, false) else {
                    return;
                };
                let c = cost + awake_eur(k, e_now - e_base) + value_next[target_j];
                let cmp = c - keep(net_w as i32);
                if cmp < best_cmp {
                    best_cmp = cmp;
                    best = c;
                    best_to = target_j as u16;
                    best_w = net_w as i32;
                }
            };
            // Charge at full power (capped by room, power limit and balancing band).
            let room_in = (bal.cap_wh - e_base).max(0.0) / eta;
            let step_in = (inp.charge_limit_w * slot_h).min(room_in + band);
            consider(
                index_of((e_base + step_in * eta).min(bal.cap_wh)),
                step_in / slot_h,
            );
            // Store only the PV surplus (self-use), with no grid import. The
            // target state is rounded down so the plan never counts on more
            // than the surplus delivers.
            if surplus_w > 0.0 {
                let step_pv = (surplus_w.min(inp.charge_limit_w) * slot_h).min(room_in);
                let tgt = (e_base + step_pv * eta).min(bal.cap_wh);
                let jt = (((tgt - floor_wh_const) / band)
                    .floor()
                    .clamp(0.0, steps as f64)) as usize;
                if energy_of(jt) > e_base + 0.5 && energy_of(jt) <= bal.cap_wh + 0.5 {
                    let in_wh = (energy_of(jt) - e_base) / eta;
                    consider(jt, in_wh / slot_h);
                }
            }
            // Discharge at full power (capped by available energy, limit and band).
            // In an EV-charging slot the battery must not discharge: the car's
            // pack dwarfs the house pack and dumping house energy into it is
            // not worth it. Charging from surplus PV is still allowed above.
            if !ev[k] {
                let avail_out = (e_base - bal.floor_wh).max(0.0) * eta;
                let full_out = (inp.discharge_limit_w * slot_h).min(avail_out);
                // A discharge sized to the house is always an option. With
                // selling on, full power (the rest exported) is a second one;
                // without the first, selling forced every discharge to full
                // power, so the plan sold the pack instead of covering an
                // evening at a higher import price.
                let house_out = full_out.min(house_w * slot_h);
                let mut outs = [house_out, house_out];
                if inp.sell_from_battery {
                    outs[1] = full_out;
                }
                for step_out in outs {
                    // Round the target state up, not to the nearest band: the
                    // energy delivered then never exceeds `step_out`, so a
                    // house-only discharge is never mistaken for an export.
                    // The setpoint is what the state change delivers.
                    let tgt = (e_base - step_out / eta).max(bal.floor_wh);
                    let jt = (((tgt - floor_wh_const) / band)
                        .ceil()
                        .clamp(0.0, steps as f64)) as usize;
                    if energy_of(jt) < e_base - 0.5 && energy_of(jt) >= bal.floor_wh - 0.5 {
                        let out_wh = (e_base - energy_of(jt)) * eta;
                        consider(jt, -out_wh / slot_h);
                    }
                }
            }
            value_cur[j] = best;
            arg[k][j] = (best_to, best_w);
        }
        value_next = value_cur;
    }

    // Forward replay from the current state.
    let mut slots: Vec<PlanSlot> = Vec::with_capacity(n);
    let mut j = start_idx;
    for k in 0..n {
        let (to, w) = arg[k][j];
        let to = to as usize;
        let pv_k = pv[k];
        let load_k = load[k];
        let intent = if forced[k] {
            Intent::Idle
        } else if forced_code[k].is_some() {
            if w > 1 {
                Intent::Charge
            } else if w < -1 {
                Intent::Discharge
            } else {
                Intent::Idle
            }
        } else if w > 1 && f64::from(w) <= pv_k - load_k + 1.0 {
            // SelfUse is PV only. A charge that also takes grid power is a
            // Charge: the host fills SelfUse from the measured surplus.
            Intent::SelfUse
        } else if w > 1 {
            Intent::Charge
        } else if w < -1 {
            Intent::Discharge
        } else if pv_k > 0.0 {
            Intent::SelfUse
        } else {
            Intent::Idle
        };
        // A discharge beyond the house's own demand is a planned sale.
        // House-sized targets are rounded so they never exceed it.
        let beyond = -f64::from(w) - (load_k - pv_k).max(0.0);
        slots.push(PlanSlot {
            start: starts[k],
            price: import[k],
            pv_w: pv_k,
            intent,
            power_w: w as f64,
            estimated: inp.estimated_from.is_some_and(|f| starts[k] >= f),
            sell_w: Some(if w < 0 && beyond > 50.0 { beyond } else { 0.0 }),
            soc_end: Some(energy_of(to) / cap_wh * 100.0),
            reserved_up_w: None,
            reserved_down_w: None,
            balancing_revenue_eur: 0.0,
        });
        j = to;
    }
    crate::optimizer::annotate_balancing(&mut slots, inp.balancing, inp.slot_secs);
    // Sell or keep, for the current slot: what a stored kWh is worth to the
    // rest of the plan (the slope of the cost-to-go over 1 kWh either side
    // of where slot 0 leaves the pack), turned into the export price a sale
    // now has to beat.
    let keep_eur_kwh = {
        let j1 = arg[0][start_idx].0 as usize;
        let m = (1000.0 / band).round().max(1.0) as usize;
        let (lo, hi) = (j1.saturating_sub(m), (j1 + m).min(steps));
        if hi > lo && eta > 0.0 {
            let per_stored_kwh =
                (value_after_now[lo] - value_after_now[hi]) / ((hi - lo) as f64 * band / 1000.0);
            (per_stored_kwh / eta + wear).max(0.0)
        } else {
            0.0
        }
    };
    let sell_eur_kwh = export[0];
    // Reported cost: the slots only, without the end-of-horizon credit.
    let plan_cost = value_next[start_idx] - terminal(j);

    // Sleep pass: long runs of battery-idle, PV-free slots are marked Sleep
    // (inverters off), the same condition the greedy planner uses. DP does not
    // model the standby draw, so this only re-labels idle runs; the energy plan
    // is unchanged (sleep slots carry 0 W).
    if inp.sleep_min_slots > 0 {
        let eligible = |s: &PlanSlot| {
            matches!(s.intent, Intent::Idle)
                && s.pv_w < 50.0
                && !inp.forced_idle.contains(&s.start)
                && s.reserved_up_w.is_none()
                && s.reserved_down_w.is_none()
                && !crate::optimizer::balancing_soon(inp.balancing, s.start, inp.slot_secs)
        };
        let mut i = 0;
        while i < slots.len() {
            if !eligible(&slots[i]) {
                i += 1;
                continue;
            }
            let mut j2 = i;
            while j2 < slots.len() && eligible(&slots[j2]) {
                j2 += 1;
            }
            if j2 - i >= inp.sleep_min_slots as usize {
                for s in slots.iter_mut().take(j2).skip(i) {
                    s.intent = Intent::Sleep;
                    s.power_w = 0.0;
                }
            }
            i = j2;
        }
    }

    let now = inp.now;
    let cur = slots
        .iter()
        .find(|s| s.start <= now && s.start + inp.slot_secs > now)
        .or_else(|| slots.first());
    let (now_power, now_intent) = match cur {
        Some(s) => (s.power_w as i32, s.intent),
        None => (0, Intent::Idle),
    };
    let charged: f64 = slots
        .iter()
        .filter(|s| s.power_w > 0.0)
        .map(|s| s.power_w * slot_h)
        .sum();
    let discharged: f64 = slots
        .iter()
        .filter(|s| s.power_w < 0.0)
        .map(|s| -s.power_w * slot_h)
        .sum();
    let reason = format!(
        "dp: soc={:.0}% floor={:.0}% cap={:.0}%, {} slots, charge {:.2} kWh, discharge {:.2} kWh, cost {:.3} EUR",
        inp.soc,
        floor,
        cap,
        slots.len(),
        charged / 1000.0,
        discharged / 1000.0,
        plan_cost
    );
    let balancing_revenue_eur = slots.iter().map(|s| s.balancing_revenue_eur).sum();
    Some(Plan {
        slots,
        now_power_w: now_power,
        now_intent,
        reason,
        est_saving_eur: -plan_cost.max(0.0),
        balancing_revenue_eur,
        sell_eur_kwh,
        keep_eur_kwh,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(now: i64) -> Vec<(i64, f64, f64)> {
        (0..96)
            .map(|i| {
                let p = if i < 32 {
                    0.10
                } else if i < 64 {
                    0.40
                } else {
                    0.15
                };
                (now + i * 900, p, p)
            })
            .collect()
    }

    fn inp<'a>(now: i64, prices: &'a [(i64, f64, f64)], pv: &'a [(i64, f64)]) -> Inputs<'a> {
        Inputs {
            prices,
            pv,
            load: &[],
            load_w: 500.0,
            soc: 50.0,
            capacity_wh: 15000.0,
            reserve_percent: 10.0,
            reserve_margin_percent: 2.0,
            max_soc_percent: 100.0,
            charge_limit_w: 3000.0,
            discharge_limit_w: 3000.0,
            round_trip_eff: 0.9,
            min_spread: 0.0,
            wear_eur_per_kwh: 0.0,
            self_consumption_w: 0.0,
            forced_idle: &[],
            forced: &[],
            ev_slots: &[],
            balancing: &[],
            sell_from_battery: false,
            estimated_from: None,
            now,
            slot_secs: 900,
            sleep_min_slots: 0,
            idle_cost_w: 0.0,
            running_w: None,
        }
    }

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
    fn dpp_charges_cheap_discharges_expensive() {
        let now = 1_000_000;
        let prices = base(now);
        let mut i = inp(now, &prices, &[]);
        i.sell_from_battery = true; // arbitrage discharges beyond house load
        let p = plan(&i).expect("plan");
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Charge),
            "{}",
            p.reason
        );
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Discharge),
            "{}",
            p.reason
        );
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
    }

    #[test]
    fn dpp_selling_still_covers_the_house() {
        // Selling on, a full pack, a 2.5 kW house. Export pays 0.20 for one
        // hour, then the evening imports at 0.40 with export at 0.10. Covering
        // the evening beats selling, so every discharge stays at the house
        // load. Before, selling left full power as the only discharge, and the
        // plan sold the pack in the first hour.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let (imp, exp) = if i < 4 {
                    (0.30, 0.20)
                } else if i < 24 {
                    (0.40, 0.10)
                } else {
                    (0.10, 0.05)
                };
                (now + i * 900, imp, exp)
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.sell_from_battery = true;
        i.soc = 90.0;
        i.load_w = 2500.0;
        i.discharge_limit_w = 10000.0;
        let p = plan(&i).expect("plan");
        let dis: Vec<f64> = p
            .slots
            .iter()
            .filter(|s| s.power_w < -1.0)
            .map(|s| -s.power_w)
            .collect();
        assert!(
            dis.iter().all(|&w| w <= 2501.0),
            "a discharge exports: {dis:?}"
        );
        assert!(dis.len() >= 15, "the evening is not covered: {dis:?}");
    }

    #[test]
    fn dpp_rest_slot_is_zero_watts_with_a_bleed() {
        // No house load, no PV, flat prices: nothing to do, so every slot
        // rests. With a 170 W bleed a rest slot used to carry -170 W and the
        // Discharge label, and in a PV-surplus slot with selling off it was
        // not allowed at all (the bleed counted as an export).
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96).map(|i| (now + i * 900, 0.20, 0.05)).collect();
        let mut i = inp(now, &prices, &[]);
        i.load_w = 0.0;
        i.self_consumption_w = 170.0;
        let p = plan(&i).expect("plan");
        assert!(p.slots.iter().all(|s| s.power_w == 0.0), "{}", p.reason);
        assert!(
            !p.slots.iter().any(|s| s.intent == Intent::Discharge),
            "{}",
            p.reason
        );
        // PV surplus all day, pack full: resting (exporting the PV) is valid.
        let pv: Vec<(i64, f64)> = (0..96).map(|k| (now + k * 900, 2000.0)).collect();
        let mut i = inp(now, &prices, &pv);
        i.self_consumption_w = 170.0;
        i.soc = 100.0;
        let p = plan(&i).expect("plan");
        assert!(p.slots.iter().all(|s| s.power_w >= 0.0), "{}", p.reason);
    }

    #[test]
    fn dpp_sleep_runs_do_not_bleed() {
        // Live 2026-12-12: at the floor at 21:15, cheap night ahead, dearer
        // day and evening. The measured bleed (awake) rose to 160 W and the
        // plan dropped the whole night charge: it billed that bleed in every
        // slot of the hold, though the hold slots sleep and lose nothing.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|k| {
                let p = match k {
                    0..=7 => 0.13,
                    8..=31 => 0.113,
                    32..=67 => 0.18,
                    _ => 0.23,
                };
                (now + k * 900, p, 0.0)
            })
            .collect();
        let load: Vec<(i64, f64)> = (0..96)
            .map(|k| (now + k * 900, if k < 32 { 300.0 } else { 3000.0 }))
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.load = &load;
        i.soc = 6.0;
        i.reserve_percent = 7.0;
        i.reserve_margin_percent = 0.0;
        i.max_soc_percent = 95.0;
        i.charge_limit_w = 10000.0;
        i.min_spread = 0.03;
        i.wear_eur_per_kwh = 0.013;
        i.sleep_min_slots = 4;
        i.idle_cost_w = 150.0;
        i.self_consumption_w = 160.0;
        let p = plan(&i).expect("plan");
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Charge),
            "{}",
            p.reason
        );
    }

    type Prices = Vec<(i64, f64, f64)>;
    type Load = Vec<(i64, f64)>;

    /// A clearly profitable day: cheap night, dearer day, dear evening, with
    /// a house load that takes everything the pack holds. Charging at night
    /// pays several times over the losses, wear and minimum spread, so no
    /// realistic setting may talk the planner out of it.
    fn profitable_day(now: i64) -> (Prices, Load) {
        let prices = (0..96)
            .map(|k| {
                let p = match k {
                    0..=31 => 0.08,
                    32..=67 => 0.18,
                    _ => 0.25,
                };
                (now + k * 900, p, 0.0)
            })
            .collect();
        let load = (0..96)
            .map(|k| (now + k * 900, if k < 32 { 300.0 } else { 2500.0 }))
            .collect();
        (prices, load)
    }

    fn profitable_inp<'a>(
        now: i64,
        prices: &'a [(i64, f64, f64)],
        load: &'a [(i64, f64)],
    ) -> Inputs<'a> {
        let mut i = inp(now, prices, &[]);
        i.load = load;
        i.soc = 7.0;
        i.reserve_percent = 7.0;
        i.reserve_margin_percent = 0.0;
        i.max_soc_percent = 95.0;
        i.charge_limit_w = 10000.0;
        i.min_spread = 0.03;
        i.wear_eur_per_kwh = 0.013;
        i.sleep_min_slots = 4;
        i.idle_cost_w = 150.0;
        i.self_consumption_w = 160.0;
        i
    }

    fn charged_kwh(p: &Plan) -> f64 {
        p.slots
            .iter()
            .filter(|s| s.power_w > 0.0)
            .map(|s| s.power_w * 0.25)
            .sum::<f64>()
            / 1000.0
    }

    fn discharged_kwh(p: &Plan) -> f64 {
        p.slots
            .iter()
            .filter(|s| s.power_w < 0.0)
            .map(|s| -s.power_w * 0.25)
            .sum::<f64>()
            / 1000.0
    }

    /// A peak longer than the pack lasts, the running quarter a hair cheaper
    /// than the rest: which quarter to skip is a near tie.
    fn near_tie_peak(now: i64, first: f64) -> Vec<(i64, f64, f64)> {
        (0..48)
            .map(|i| {
                let p = if i == 0 {
                    first
                } else if i < 40 {
                    0.351
                } else {
                    0.10
                };
                (now + i * 900, p, 0.0)
            })
            .collect()
    }

    #[test]
    fn dpp_replan_inside_a_slot_keeps_the_running_action_on_a_near_tie() {
        // Seen live: the 15:30 quarter discharged for a minute, a replan
        // flipped it to idle, five minutes later the next flipped it back.
        let now = 1_800_000_000;
        let prices = near_tie_peak(now, 0.350);
        let mut i = inp(now, &prices, &[]);
        i.load_w = 4000.0;
        i.soc = 95.0;
        i.discharge_limit_w = 10000.0;
        let free = plan(&i).unwrap();
        assert_eq!(free.now_power_w, 0, "{}", free.reason);

        i.running_w = Some(-4000);
        let kept = plan(&i).unwrap();
        assert!(
            kept.now_power_w < -3000,
            "running discharge kept: {} W, {}",
            kept.now_power_w,
            kept.reason
        );

        // The reverse: a slot running at rest is not flipped to a discharge
        // that is only a hair better.
        let prices = near_tie_peak(now, 0.352);
        let mut i = inp(now, &prices, &[]);
        i.load_w = 4000.0;
        i.soc = 95.0;
        i.discharge_limit_w = 10000.0;
        assert!(plan(&i).unwrap().now_power_w < -3000);
        i.running_w = Some(0);
        assert_eq!(plan(&i).unwrap().now_power_w, 0);
    }

    #[test]
    fn dpp_replan_inside_a_slot_still_switches_when_clearly_better() {
        // The running quarter turns out cheap (0.10 against a 0.351 peak the
        // pack cannot cover): a running discharge stops (here the plan even
        // tops the pack up in it).
        let now = 1_800_000_000;
        let prices = near_tie_peak(now, 0.10);
        let mut i = inp(now, &prices, &[]);
        i.load_w = 4000.0;
        i.soc = 95.0;
        i.discharge_limit_w = 10000.0;
        i.running_w = Some(-4000);
        let p = plan(&i).unwrap();
        assert!(p.now_power_w >= 0, "{} W, {}", p.now_power_w, p.reason);
        // And the keep rule never changes what the plan reports as its cost
        // by more than the margin.
        let cost = |p: &Plan| -> f64 {
            p.reason
                .rsplit("cost ")
                .next()
                .unwrap()
                .trim_end_matches(" EUR")
                .parse()
                .unwrap()
        };
        let prices = near_tie_peak(now, 0.350);
        let mut i = inp(now, &prices, &[]);
        i.load_w = 4000.0;
        i.soc = 95.0;
        i.discharge_limit_w = 10000.0;
        let free = cost(&plan(&i).unwrap());
        i.running_w = Some(-4000);
        let kept = cost(&plan(&i).unwrap());
        assert!(
            kept >= free - 1e-9 && kept - free <= KEEP_MARGIN_EUR,
            "free {free}, kept {kept}"
        );
    }

    #[test]
    fn dpp_slots_carry_the_level_the_planner_expects() {
        // A dear evening the pack covers down to its floor. The level at the
        // end of each discharge slot drops by more than the energy delivered
        // (discharge loss), and the last one sits at the floor: a chart that
        // only subtracts the delivered energy would stop about 3 % higher.
        let now = 1_800_000_000;
        let evening: Vec<(i64, f64, f64)> = (0..48)
            .map(|i| {
                if i < 8 {
                    (now + i * 900, 0.45, 0.10)
                } else {
                    (now + i * 900, 0.15, 0.05)
                }
            })
            .collect();
        let mut i = inp(now, &evening, &[]);
        i.load_w = 3000.0;
        i.soc = 34.0;
        let p = plan(&i).unwrap();
        let cap = i.capacity_wh;
        let floor =
            crate::optimizer::planner_floor_percent(i.reserve_percent, i.reserve_margin_percent);
        let mut level = i.soc;
        let mut delivered_wh = 0.0;
        for s in &p.slots {
            let end = s.soc_end.expect("the DP planner states the level");
            if s.power_w < 0.0 {
                let out_wh = -s.power_w * 0.25;
                delivered_wh += out_wh;
                assert!(
                    (level - end) * cap / 100.0 > out_wh,
                    "slot {}: level {level:.2} -> {end:.2} for {out_wh:.0} Wh out",
                    s.start
                );
            }
            level = end;
        }
        assert!(delivered_wh > 1000.0, "{}", p.reason);
        let lowest = p
            .slots
            .iter()
            .filter_map(|s| s.soc_end)
            .fold(f64::INFINITY, f64::min);
        assert!(
            lowest >= floor - 0.01 && lowest < floor + 1.5,
            "ends at the floor ({floor}): {lowest:.2}"
        );
    }

    #[test]
    fn dpp_marks_house_sized_and_selling_discharges_and_prices_the_choice() {
        // An evening the pack cannot cover (seen live: 9 kWh left, the house
        // at 4 kW, spot 36 c, import 45 c): every discharge is sized to the
        // house, and keeping a kWh is worth more than selling it.
        let now = 1_800_000_000;
        let evening: Vec<(i64, f64, f64)> = (0..48)
            .map(|i| {
                if i < 20 {
                    (now + i * 900, 0.45, 0.36)
                } else {
                    (now + i * 900, 0.15, 0.10)
                }
            })
            .collect();
        let mut i = inp(now, &evening, &[]);
        i.sell_from_battery = true;
        i.load_w = 4000.0;
        i.soc = 66.0;
        i.discharge_limit_w = 10000.0;
        let p = plan(&i).unwrap();
        let out: Vec<&PlanSlot> = p.slots.iter().filter(|s| s.power_w < 0.0).collect();
        assert!(!out.is_empty(), "{}", p.reason);
        assert!(
            out.iter().all(|s| s.sell_w == Some(0.0)),
            "house-sized only: {:?}",
            out
        );
        assert!((p.sell_eur_kwh - 0.36).abs() < 1e-9);
        assert!(
            p.keep_eur_kwh > 0.40,
            "a kept kWh avoids a 45 c import: {}",
            p.keep_eur_kwh
        );

        // The same pack with a house that barely uses anything, and the
        // best export price right now: the surplus is sold in this slot.
        let mut rich = evening.clone();
        rich[0].2 = 0.40;
        let mut i = inp(now, &rich, &[]);
        i.sell_from_battery = true;
        i.load_w = 300.0;
        i.soc = 66.0;
        i.discharge_limit_w = 10000.0;
        let p = plan(&i).unwrap();
        assert!(
            p.slots[0].sell_w.is_some_and(|w| w > 1000.0),
            "{:?} {}",
            p.slots[0],
            p.reason
        );
        assert!(
            p.sell_eur_kwh > p.keep_eur_kwh,
            "sell {} keep {}",
            p.sell_eur_kwh,
            p.keep_eur_kwh
        );

        // Selling off: nothing is ever marked as a sale.
        i.sell_from_battery = false;
        let p = plan(&i).unwrap();
        assert!(p.slots.iter().all(|s| s.sell_w == Some(0.0)));
    }

    #[test]
    fn dpp_profitable_day_is_planned_across_realistic_settings() {
        // Sweep the measured and configured values a real unit can have. The
        // 2026-12-12 failure was one cell of this grid (bleed 160 W, sleep
        // on, pack at its floor): the plan was empty.
        let now = 1_000_000;
        let (prices, load) = profitable_day(now);
        for bleed in [0.0, 50.0, 160.0, 300.0] {
            for idle in [0.0, 150.0, 300.0] {
                for sleep in [0u32, 4] {
                    for charge_w in [3000.0, 5000.0, 10000.0] {
                        for soc in [5.0, 7.0, 20.0, 50.0, 95.0] {
                            let mut i = profitable_inp(now, &prices, &load);
                            i.self_consumption_w = bleed;
                            i.idle_cost_w = idle;
                            i.sleep_min_slots = sleep;
                            i.charge_limit_w = charge_w;
                            i.soc = soc;
                            let p = plan(&i).expect("plan");
                            let case = format!(
                                "bleed {bleed} W, idle {idle} W, sleep {sleep}, charge {charge_w} W, soc {soc}%: {}",
                                p.reason
                            );
                            // Room for at least 6 kWh below the cap: the
                            // night must fill a good part of it.
                            if soc <= 50.0 {
                                assert!(charged_kwh(&p) >= 4.0, "no night charge: {case}");
                            }
                            // Whatever the start, the dear hours are served
                            // from the pack.
                            assert!(discharged_kwh(&p) >= 4.0, "no discharge: {case}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn dpp_small_input_changes_do_not_collapse_the_plan() {
        // Far from break-even, a nudge to one input may move a slot or two
        // but not the plan. A plan that vanishes on a 10 W or 1 % change is
        // a modelling fault, not an economic decision.
        let now = 1_000_000;
        let (prices, load) = profitable_day(now);
        let base = charged_kwh(&plan(&profitable_inp(now, &prices, &load)).expect("plan"));
        assert!(base >= 4.0, "baseline charges {base} kWh");
        let check = |name: &str, i: &Inputs| {
            let p = plan(i).expect("plan");
            let got = charged_kwh(&p);
            assert!(
                (got - base).abs() <= base * 0.2,
                "{name}: charge {got:.2} kWh against {base:.2} kWh ({})",
                p.reason
            );
        };
        for bleed in [0.0, 3.0, 150.0, 170.0, 200.0] {
            let mut i = profitable_inp(now, &prices, &load);
            i.self_consumption_w = bleed;
            check(&format!("bleed {bleed} W"), &i);
        }
        for idle in [100.0, 140.0, 160.0, 200.0] {
            let mut i = profitable_inp(now, &prices, &load);
            i.idle_cost_w = idle;
            check(&format!("idle {idle} W"), &i);
        }
        for scale in [0.99, 1.01, 0.95, 1.05] {
            let scaled: Vec<(i64, f64, f64)> =
                prices.iter().map(|&(t, p, e)| (t, p * scale, e)).collect();
            let i = profitable_inp(now, &scaled, &load);
            check(&format!("prices x{scale}"), &i);
        }
        for scale in [0.95, 1.05] {
            let scaled: Vec<(i64, f64)> = load.iter().map(|&(t, w)| (t, w * scale)).collect();
            let i = profitable_inp(now, &prices, &scaled);
            check(&format!("load x{scale}"), &i);
        }
    }

    /// Closed loop: replan `per_slot` times a quarter on the forecast, then
    /// run the current slot against the load the house really has, the way
    /// the host does (`follow_house`: a Discharge slot covers the house up
    /// to the discharge limit; other slots keep the planned power). Returns
    /// the pack energy (Wh) at each slot start and the grid cost (EUR).
    fn closed_loop(base: &Inputs, actual: &[(i64, f64)], per_slot: i64) -> (Vec<f64>, f64) {
        let eta = base.round_trip_eff.sqrt();
        let floor_wh = base.capacity_wh * base.reserve_percent / 100.0;
        let cap_wh = base.capacity_wh * base.max_soc_percent / 100.0;
        let dt_h = 0.25 / per_slot as f64;
        let mut wh = base.capacity_wh * base.soc / 100.0;
        let mut cost = 0.0;
        let mut at_start = Vec::new();
        for (k, &(start, import, _)) in base.prices.iter().enumerate() {
            at_start.push(wh);
            let house_w = actual[k].1;
            for sub in 0..per_slot {
                let mut i = Inputs { ..*base };
                i.now = start + sub * 900 / per_slot;
                i.soc = wh * 100.0 / base.capacity_wh;
                let p = plan(&i).expect("plan");
                let mut grid_w = house_w;
                if p.now_intent == Intent::Discharge && p.now_power_w < 0 {
                    let avail_w = (wh - floor_wh).max(0.0) * eta / dt_h;
                    let out_w = house_w.min(base.discharge_limit_w).min(avail_w);
                    wh -= out_w * dt_h / eta;
                    grid_w -= out_w;
                } else if p.now_power_w > 0 {
                    let room_w = (cap_wh - wh).max(0.0) / eta / dt_h;
                    let in_w = f64::from(p.now_power_w).min(room_w);
                    wh += in_w * dt_h * eta;
                    grid_w += in_w;
                }
                cost += grid_w.max(0.0) * dt_h / 1000.0 * import;
            }
        }
        (at_start, cost)
    }

    #[test]
    fn dpp_unforecast_car_charge_does_not_empty_the_pack_before_the_peak() {
        // 12:00-18:00 at 0.20, 18:00-22:00 at 0.30, then a cheap night. The
        // forecast evening needs about half the pack, so the plan spends the
        // other half in the afternoon. A car then draws 11 kW from 15:00 to
        // 17:00 as plain house load, which no forecast knows. A Discharge
        // slot covers the house, so the car pulls up to the discharge limit;
        // the replans must notice the pack falling and stop in time, or the
        // 0.30 evening is bought from the grid.
        let now = 1_000_000 - 1_000_000 % 900;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|k| {
                let p = match k {
                    0..=23 => 0.20,
                    24..=39 => 0.30,
                    _ => 0.06,
                };
                (now + k * 900, p, 0.0)
            })
            .collect();
        let forecast: Vec<(i64, f64)> = (0..96)
            .map(|k| {
                (
                    now + k * 900,
                    if (24..40).contains(&k) {
                        1500.0
                    } else {
                        1000.0
                    },
                )
            })
            .collect();
        let actual: Vec<(i64, f64)> = forecast
            .iter()
            .enumerate()
            .map(|(k, &(t, w))| {
                (
                    t,
                    if (12..20).contains(&k) {
                        w + 11000.0
                    } else {
                        w
                    },
                )
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.load = &forecast;
        i.soc = 95.0;
        i.reserve_percent = 7.0;
        i.reserve_margin_percent = 0.0;
        i.max_soc_percent = 95.0;
        i.charge_limit_w = 10000.0;
        i.discharge_limit_w = 10000.0;
        i.min_spread = 0.03;
        i.wear_eur_per_kwh = 0.013;
        // The host replans about once a minute; five times a quarter is a
        // coarser, harder case.
        let (quiet, _) = closed_loop(&i, &forecast, 5);
        let (car, _) = closed_loop(&i, &actual, 5);
        // The afternoon does spend part of the pack (else this proves nothing).
        assert!(
            quiet[24] < quiet[0] - 3000.0,
            "no afternoon discharge: {quiet:?}"
        );
        // At 18:00 the pack holds what the evening needs, give or take one
        // replan interval at full power.
        assert!(
            car[24] >= quiet[24] - 1000.0,
            "the car emptied the pack: {:.0} Wh at 18:00 against {:.0} Wh without it",
            car[24],
            quiet[24]
        );
    }

    #[test]
    fn dpp_respects_reserve() {
        let now = 1_000_000;
        let prices = base(now);
        let mut i = inp(now, &prices, &[]);
        i.soc = 11.0;
        let p = plan(&i).expect("plan");
        let t = trajectory(&p, i.soc, i.capacity_wh);
        assert!(t.iter().all(|&x| x >= 12.0 - 2.0), "floor crossed: {t:?}");
    }

    #[test]
    fn dpp_flat_prices_rest() {
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96).map(|i| (now + i * 900, 0.20, 0.20)).collect();
        let p = plan(&inp(now, &prices, &[])).expect("plan");
        assert_eq!(p.now_intent, Intent::Idle, "{}", p.reason);
    }

    #[test]
    fn dpp_forced_idle_is_respected() {
        let now = 1_000_000;
        let prices = base(now);
        let idle: Vec<i64> = (0..96).map(|i| now + i * 900).collect();
        let mut i = inp(now, &prices, &[]);
        i.forced_idle = &idle;
        let p = plan(&i).expect("plan");
        assert!(p.slots.iter().all(|s| s.intent == Intent::Idle));
    }

    #[test]
    fn dpp_plans_around_forced_charge_and_discharge() {
        let now = 1_000_000;
        let prices = base(now);
        // A discharge to 20 % in the cheap block (the plan would never do it)
        // and a charge to 100 % in the dear block (the pack only covers the
        // house there, so it is below 100 %).
        let forced: Vec<(i64, u8)> = vec![(now, 236), (now + 900, 236), (now + 40 * 900, 100)];
        let mut i = inp(now, &prices, &[]);
        i.forced = &forced;
        let p = plan(&i).expect("plan");
        assert_eq!(p.slots[0].intent, Intent::Discharge);
        assert!(
            p.slots[0].power_w <= -2900.0,
            "full power: {}",
            p.slots[0].power_w
        );
        assert_eq!(p.slots[1].intent, Intent::Discharge);
        assert_eq!(p.slots[40].intent, Intent::Charge);
        assert!(p.slots[40].power_w > 2900.0);
        // The energy the override took out is bought back in the cheap block
        // before the dear one, so the dear block is still served from the pack.
        let free = plan(&inp(now, &prices, &[])).expect("plan");
        let bought = |q: &Plan| {
            q.slots[2..32]
                .iter()
                .map(|s| s.power_w.max(0.0))
                .sum::<f64>()
        };
        assert!(
            bought(&p) > bought(&free),
            "{} vs {}",
            bought(&p),
            bought(&free)
        );
    }

    #[test]
    fn dpp_picks_the_pricier_block_when_budget_is_scarce() {
        // Full pack, a cheap-ish morning peak and a pricier evening peak. The
        // optimal plan must spend the budget on the evening peak.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = match i {
                    20..=35 => 0.60,
                    60..=75 => 0.75,
                    _ => 0.55,
                };
                (now + i as i64 * 900, p, p)
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 60.0;
        // Keep the budget scarce: at 0.70 a refill at 0.55 costs 0.786 per
        // kWh delivered, more than the 0.75 peak pays.
        i.round_trip_eff = 0.70;
        i.sell_from_battery = true;
        let p = plan(&i).expect("plan");
        let discharged: Vec<f64> = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .map(|s| s.price)
            .collect();
        assert!(!discharged.is_empty(), "no discharge: {}", p.reason);
        assert!(
            discharged.iter().all(|&pr| pr >= 0.75),
            "budget leaked: {discharged:?} ({})",
            p.reason
        );
    }

    #[test]
    fn dpp_honors_the_reserve_with_only_a_sliver_above_it() {
        // Production observation 2026-12-13: the pack sat 0.67% above the
        // reserve and the plan discharged that sliver in the cheapest
        // quarter of the horizon. That is cent-optimal, not a defect: the
        // inverters' own standby draw scales with the import price, so
        // waking in an expensive quarter to arbitrage ~0.05 kWh nets less
        // than waking in a cheap one. What the plan must never do is cross
        // the reserve itself.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = match i {
                    0..=7 => 0.2553,  // now: cheapest of the whole horizon
                    32..=43 => 0.341, // the day's price peak, 8-11 h in
                    _ => 0.25,
                };
                (now + i as i64 * 900, p, p)
            })
            .collect();
        let pv: Vec<(i64, f64)> = (0..96).map(|i| (now + i as i64 * 900, 0.0)).collect();
        let mut i = inp(now, &prices, &pv);
        i.load_w = 200.0;
        i.soc = 15.65; // reserve (15%) plus a ~97 Wh sliver
        i.reserve_percent = 15.0;
        i.reserve_margin_percent = 0.0; // planner floor = the reserve itself
        i.sleep_min_slots = 4;
        i.idle_cost_w = 100.0;
        i.min_spread = 0.1;
        let p = plan(&i).expect("plan");
        let traj = trajectory(&p, i.soc, i.capacity_wh);
        assert!(
            traj.iter().all(|&soc| soc >= 15.0 - 1e-6),
            "reserve crossed: {traj:?} ({})",
            p.reason
        );
        let spent = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .map(|s| -s.power_w * 0.25)
            .sum::<f64>();
        // Everything discharged must come from the sliver, never the reserve.
        assert!(
            spent <= i.capacity_wh * (i.soc - 15.0) / 100.0 + 1.0,
            "discharged {spent} Wh from a {} Wh sliver ({})",
            i.capacity_wh * (i.soc - 15.0) / 100.0,
            p.reason
        );
    }

    #[test]
    fn dpp_no_prices_is_none() {
        let now = 1_000_000;
        assert!(plan(&inp(now, &[], &[])).is_none());
    }

    #[test]
    fn dpp_marks_long_idle_pv_free_runs_as_sleep() {
        // Flat, low house load and no PV: the optimal plan simply rests, so a
        // long idle run must be labelled Sleep once sleep is enabled.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| (now + i as i64 * 900, 0.20, 0.20))
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 50.0;
        i.load_w = 100.0; // small, flat load; nothing to arbitrage
        i.sleep_min_slots = 4;
        let p = plan(&i).expect("plan");
        let sleeps = p.slots.iter().filter(|s| s.intent == Intent::Sleep).count();
        assert!(
            sleeps >= 32,
            "expected sleep runs, got {sleeps} ({})",
            p.reason
        );
        // Sleep slots carry no power.
        assert!(p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Sleep)
            .all(|s| s.power_w == 0.0));
    }

    #[test]
    fn dpp_no_sleep_when_disabled() {
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| (now + i as i64 * 900, 0.20, 0.20))
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 50.0;
        i.load_w = 100.0;
        i.sleep_min_slots = 0;
        let p = plan(&i).expect("plan");
        assert!(p.slots.iter().all(|s| s.intent != Intent::Sleep));
    }

    #[test]
    fn dpp_awake_slots_are_valued_at_the_standby_draw() {
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| (now + i as i64 * 900, 0.20, 0.20))
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 50.0;
        i.load_w = 0.0; // nothing to serve, nothing to arbitrage
        i.sleep_min_slots = 0; // never sleeps: every slot burns standby
        i.idle_cost_w = 150.0;
        let p = plan(&i).expect("plan");
        assert!(
            p.slots.iter().all(|s| s.power_w == 0.0),
            "flat prices and no load: the plan idles ({})",
            p.reason
        );
        // Nothing to arbitrage on a flat day, so the plan idles through;
        // the reported cost is exactly the standby draw of 96 awake quarters.
        let expected = 96.0 * 0.150 * 0.25 * 0.20;
        assert!(
            (p.est_saving_eur + expected).abs() < 0.01,
            "est_saving {} vs expected -{} ({})",
            p.est_saving_eur,
            expected,
            p.reason
        );
    }

    #[test]
    fn dpp_idle_cost_makes_micro_discharge_lose_to_sleep() {
        let now = 1_000_000;
        // Flat night prices with one expensive quarter in the middle.
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                (
                    now + i as i64 * 900,
                    if i == 48 { 0.40 } else { 0.20 },
                    0.20,
                )
            })
            .collect();
        // With the standby draw unpriced, a token discharge into the
        // expensive quarter is free profit (no wear, no spread hurdle).
        let mut i = inp(now, &prices, &[]);
        i.soc = 50.0;
        i.load_w = 100.0;
        i.sleep_min_slots = 4;
        i.idle_cost_w = 0.0;
        let p = plan(&i).expect("plan");
        assert_eq!(
            p.slots[48].intent,
            Intent::Discharge,
            "unpriced standby: discharge at the peak ({})",
            p.reason
        );
        // Priced at the doze threshold, breaking the sleep run costs more
        // than the token discharge earns: the night sleeps through.
        let mut i = inp(now, &prices, &[]);
        i.soc = 50.0;
        i.load_w = 100.0;
        i.sleep_min_slots = 4;
        i.idle_cost_w = 150.0;
        let p = plan(&i).expect("plan");
        assert_eq!(
            p.slots[48].intent,
            Intent::Sleep,
            "priced standby: sleep at the peak ({})",
            p.reason
        );
    }

    #[test]
    fn dpp_measured_bleed_is_bought_only_when_the_pack_is_empty() {
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| (now + i as i64 * 900, 0.20, 0.20))
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.load_w = 0.0;
        i.sleep_min_slots = 0; // never sleeps: every slot burns standby
        i.idle_cost_w = 150.0;
        // Half full: the pack supplies the whole day's draw, nothing is
        // bought or moved. The trajectory is the assertion: every slot
        // rests at 0 W while the pack only slides down by the bleed
        // (160 W x 24 h = 25.6 %), never charging, ending above the floor.
        i.self_consumption_w = 160.0; // two state bands per slot
        i.soc = 50.0;
        let p = plan(&i).expect("plan");
        assert!(
            p.slots.iter().all(|s| s.power_w == 0.0),
            "full: a slot moved power ({})",
            p.reason
        );
        let ends: Vec<f64> = p.slots.iter().filter_map(|s| s.soc_end).collect();
        let floor =
            crate::optimizer::planner_floor_percent(i.reserve_percent, i.reserve_margin_percent);
        let drained = 160.0 * 24.0 * 100.0 / 15000.0;
        assert!(
            !ends.is_empty()
                && ends.windows(2).all(|w| w[1] <= w[0] + 0.01)
                && (*ends.first().expect("ends") - 50.0).abs() < 0.5
                && (*ends.last().expect("ends") - (50.0 - drained)).abs() < 0.5
                && *ends.last().expect("ends") > floor,
            "full: pack should just bleed down to {:.1} (floor {floor}), \
             ends {:.1} -> {:?} ({})",
            50.0 - drained,
            ends.first().unwrap_or(&50.0),
            ends.last(),
            p.reason
        );
        assert!(p.est_saving_eur.abs() < 0.01, "full: {}", p.est_saving_eur);
        // At the floor the grid supplies all of the measured draw, and a draw
        // between two bands is no reason to charge the pack first: every slot
        // rests while only the bleed is bought.
        i.self_consumption_w = 200.0;
        i.soc = 8.0;
        let p = plan(&i).expect("plan");
        assert!(
            p.slots.iter().all(|s| s.power_w == 0.0),
            "empty: a slot moved power ({})",
            p.reason
        );
        let expected = 96.0 * 0.200 * 0.25 * 0.20;
        assert!(
            (p.est_saving_eur + expected).abs() < 0.01,
            "empty: {} vs expected -{}",
            p.est_saving_eur,
            expected
        );
    }

    #[test]
    fn dpp_standby_is_not_counted_twice_when_waking_for_a_discharge() {
        // One dearer quarter in a flat night. Serving the house there earns
        // more than the awake quarter drains from the pack, but less than
        // that drain plus the same draw billed again at the import price.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i == 48 { 0.30 } else { 0.20 };
                (now + i as i64 * 900, p, 0.20)
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.load_w = 800.0;
        i.sleep_min_slots = 4;
        i.self_consumption_w = 200.0;
        i.idle_cost_w = 150.0;
        let p = plan(&i).expect("plan");
        assert_eq!(p.slots[48].intent, Intent::Discharge, "{}", p.reason);
        assert_eq!(p.slots[20].intent, Intent::Sleep, "{}", p.reason);
        // A drain dearer than what the quarter earns still sleeps through.
        i.self_consumption_w = 600.0;
        let p = plan(&i).expect("plan");
        assert_eq!(p.slots[48].intent, Intent::Sleep, "{}", p.reason);
    }

    #[test]
    fn dpp_wear_cost_suppresses_thin_arbitrage() {
        let now = 1_000_000;
        // A small spread (0.10 -> 0.14) that round-trip losses already eat.
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i < 48 { 0.10 } else { 0.14 };
                (now + i as i64 * 900, p, p)
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.sell_from_battery = true;
        i.soc = 10.0;
        // No wear: the DP still cycles for the thin spread.
        i.wear_eur_per_kwh = 0.0;
        let p0 = plan(&i).expect("plan");
        let cycles0 = p0
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .count();
        // Heavy wear: the same spread no longer pays, so no cycling.
        i.wear_eur_per_kwh = 0.50;
        let p1 = plan(&i).expect("plan");
        let cycles1 = p1
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .count();
        assert!(
            cycles0 > 0,
            "expected arbitrage without wear: {}",
            p0.reason
        );
        assert_eq!(
            cycles1, 0,
            "wear did not suppress thin arbitrage: {}",
            p1.reason
        );
    }

    /// Does the plan buy in the cheap half to use in the dear half, with no
    /// losses or wear so that only the minimum spread is in the way?
    fn cycles_for(difference: f64) -> bool {
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..8)
            .map(|k| {
                let p = if k < 4 { 0.10 } else { 0.10 + difference };
                (now + k * 900, p, p)
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 10.0;
        i.reserve_margin_percent = 0.0;
        i.load_w = 3000.0;
        i.round_trip_eff = 1.0;
        i.min_spread = 0.03;
        let p = plan(&i).expect("plan");
        p.slots.iter().any(|s| s.intent == Intent::Charge)
            && p.slots.iter().any(|s| s.intent == Intent::Discharge)
    }

    #[test]
    fn dpp_min_spread_counts_once_per_cycle() {
        assert!(cycles_for(0.04), "a difference above the spread must pay");
        assert!(!cycles_for(0.02), "a difference below the spread must not");
    }

    #[test]
    fn dpp_export_gated_by_sell_flag() {
        // Cheap night, an expensive block with house load served from the pack,
        // and a huge pack so the discharge far exceeds the house demand. With
        // selling off, the plan must not discharge more than the house uses.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i < 32 { 0.05 } else { 0.90 };
                (now + i as i64 * 900, p, 0.05)
            })
            .collect();
        let load: Vec<(i64, f64)> = (0..96).map(|i| (now + i as i64 * 900, 400.0)).collect();
        let mut i = inp(now, &prices, &[]);
        i.load = &load;
        i.soc = 10.0;
        i.capacity_wh = 60000.0; // big pack, plenty to dump
        i.charge_limit_w = 3000.0;
        i.discharge_limit_w = 3000.0;

        // Selling off: total discharge energy ≤ house need in the expensive block.
        i.sell_from_battery = false;
        let p = plan(&i).expect("plan");
        let dis_wh: f64 = p
            .slots
            .iter()
            .filter(|s| s.power_w < 0.0)
            .map(|s| -s.power_w * 0.25)
            .sum();
        // House need over the expensive half (64 slots x 400 W x 0.25 h) plus
        // the tail; the pack must not export meaningfully beyond ~house use.
        let house_wh = 400.0 * 0.25 * 96.0;
        assert!(
            dis_wh <= house_wh + 200.0,
            "exported with selling off: {dis_wh} Wh ({})",
            p.reason
        );

        // Selling on, with an export price worth selling at (above what the
        // energy is worth kept for after the horizon): the plan may now
        // discharge far more than the house uses.
        let prices2: Vec<(i64, f64, f64)> = prices.iter().map(|&(t, p, _)| (t, p, p)).collect();
        i.prices = &prices2;
        i.sell_from_battery = true;
        let p2 = plan(&i).expect("plan");
        let dis_wh2: f64 = p2
            .slots
            .iter()
            .filter(|s| s.power_w < 0.0)
            .map(|s| -s.power_w * 0.25)
            .sum();
        assert!(
            dis_wh2 > house_wh + 500.0,
            "selling on did not export: {dis_wh2} Wh ({})",
            p2.reason
        );
    }

    #[test]
    fn dpp_discharges_into_the_house_with_selling_off() {
        // The default configuration: selling off, export worth less than
        // import. An expensive evening must be covered from the pack, and the
        // discharge must stay within the house load.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i < 32 { 0.10 } else { 0.60 };
                (now + i as i64 * 900, p, 0.05)
            })
            .collect();
        let load: Vec<(i64, f64)> = (0..96).map(|i| (now + i as i64 * 900, 1000.0)).collect();
        let mut i = inp(now, &prices, &[]);
        i.load = &load;
        i.soc = 80.0;
        let p = plan(&i).expect("plan");
        let dis: Vec<f64> = p
            .slots
            .iter()
            .filter(|s| s.power_w < 0.0)
            .map(|s| -s.power_w)
            .collect();
        assert!(
            !dis.is_empty(),
            "no discharge with selling off: {}",
            p.reason
        );
        assert!(
            dis.iter().all(|&w| w <= 1000.0 + 1.0),
            "discharge above house load: {dis:?}"
        );
    }

    #[test]
    fn dpp_round_trip_eff_is_counted_once() {
        // Buy at 0.100, sell at 0.115: pays at a 0.90 round trip
        // (0.100 / 0.90 = 0.111), not at 0.90 per leg (0.100 / 0.81 = 0.123).
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i < 48 { 0.100 } else { 0.115 };
                (now + i as i64 * 900, p, p)
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.sell_from_battery = true;
        i.soc = 12.0;
        let p = plan(&i).expect("plan");
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Charge),
            "{}",
            p.reason
        );
        assert!(
            p.slots.iter().any(|s| s.intent == Intent::Discharge),
            "{}",
            p.reason
        );
    }

    #[test]
    fn dpp_keeps_stored_energy_at_the_horizon_end() {
        // Flat import 0.30, export 0.25, selling on. Selling the pack at 0.25
        // only looks profitable if the energy left at the end is worth zero.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| (now + i as i64 * 900, 0.30, 0.25))
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.load_w = 0.0;
        i.sell_from_battery = true;
        i.soc = 80.0;
        let p = plan(&i).expect("plan");
        assert!(
            p.slots.iter().all(|s| s.power_w >= -1.0),
            "dumped the pack: {}",
            p.reason
        );
    }

    #[test]
    fn dpp_stores_pv_surplus_instead_of_exporting_it() {
        // Flat import 0.30, export 0.05, 3 kW of surplus PV around midday and
        // 1 kW of house load in the evening. Buying from the grid never pays
        // here, but storing the surplus (worth 0.05) to cover the evening
        // (worth 0.30) does.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| (now + i as i64 * 900, 0.30, 0.05))
            .collect();
        let pv: Vec<(i64, f64)> = (0..96)
            .map(|i| {
                (
                    now + i as i64 * 900,
                    if (40..56).contains(&i) { 3500.0 } else { 0.0 },
                )
            })
            .collect();
        let load: Vec<(i64, f64)> = (0..96)
            .map(|i| (now + i as i64 * 900, if i >= 64 { 1000.0 } else { 500.0 }))
            .collect();
        let mut i = inp(now, &prices, &pv);
        i.load = &load;
        i.soc = 20.0;
        let p = plan(&i).expect("plan");
        let stored: f64 = p
            .slots
            .iter()
            .filter(|s| s.intent == Intent::SelfUse)
            .map(|s| s.power_w.max(0.0) * 0.25)
            .sum();
        assert!(
            stored > 5000.0,
            "surplus not stored ({stored} Wh): {}",
            p.reason
        );
        // Never more than the surplus, and no grid charging anywhere.
        assert!(
            p.slots.iter().all(|s| s.power_w <= 3000.0 + 1.0),
            "{}",
            p.reason
        );
        assert!(
            p.slots.iter().all(|s| s.intent != Intent::Charge),
            "grid charge: {}",
            p.reason
        );
    }

    #[test]
    fn dpp_grid_top_up_in_a_sunny_slot_is_a_charge() {
        // 500 W of surplus PV in slots priced 0.05, an evening at 0.60. The
        // plan charges at the limit there, mostly from the grid: that is a
        // Charge, not SelfUse.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                (
                    now + i as i64 * 900,
                    if (40..48).contains(&i) { 0.05 } else { 0.60 },
                    0.01,
                )
            })
            .collect();
        let pv: Vec<(i64, f64)> = (0..96)
            .map(|i| {
                (
                    now + i as i64 * 900,
                    if (40..48).contains(&i) { 1000.0 } else { 0.0 },
                )
            })
            .collect();
        let mut i = inp(now, &prices, &pv);
        i.soc = 12.0;
        let p = plan(&i).expect("plan");
        let sunny: Vec<&PlanSlot> = p.slots.iter().filter(|s| s.pv_w > 0.0).collect();
        assert!(sunny.iter().any(|s| s.power_w > 2000.0), "{}", p.reason);
        for s in sunny {
            if s.power_w > 500.0 + 1.0 {
                assert_eq!(s.intent, Intent::Charge, "{s:?}");
            } else if s.power_w > 1.0 {
                assert_eq!(s.intent, Intent::SelfUse, "{s:?}");
            }
        }
    }

    #[test]
    fn nearest_picks_the_sample_covering_the_slot() {
        // A 15-min series must not lag: each slot gets its own value.
        let q: Vec<(i64, f64)> = (0..8).map(|i| (i * 900, i as f64)).collect();
        for i in 0..8 {
            assert_eq!(nearest(&q, i * 900, -1.0), i as f64);
        }
        // An hourly series covers its four quarters.
        let h: Vec<(i64, f64)> = vec![(0, 1.0), (3600, 2.0)];
        assert_eq!(nearest(&h, 2700, -1.0), 1.0);
        assert_eq!(nearest(&h, 3600, -1.0), 2.0);
        // Before the series starts, the closest sample within the hour.
        assert_eq!(nearest(&h[1..], 2700, -1.0), 2.0);
        assert_eq!(nearest(&h, 9000, -1.0), -1.0);
    }

    #[test]
    fn dpp_does_not_discharge_in_ev_slots() {
        // Expensive slots during which the car charges: the battery must not
        // discharge there, but may still charge (here charging is cheap early).
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i < 32 { 0.10 } else { 0.60 };
                (now + i as i64 * 900, p, p)
            })
            .collect();
        let ev: Vec<i64> = (32..64).map(|i| now + i as i64 * 900).collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 80.0;
        i.ev_slots = &ev;
        let p = plan(&i).expect("plan");
        for s in &p.slots {
            if ev.contains(&s.start) {
                assert!(
                    s.power_w >= -1.0,
                    "discharged in EV slot at {:.3}: {}",
                    s.price,
                    p.reason
                );
            }
        }
    }

    #[test]
    fn dpp_pins_mfrr_up_block_and_earns_revenue() {
        let now = 1_000_000;
        let prices = base(now);
        let windows = [lce_planner_api::BalancingWindow {
            id: "mfrr-1".into(),
            start: now + 8 * 900,
            end: now + 12 * 900,
            kind: "mfrr-up".into(),
            up_power_w: 2000.0,
            down_power_w: 0.0,
            fixed_power_w: Some(-2000),
            capacity_eur_per_kw_h: 1.0,
            energy_eur_per_kwh: 0.40,
            min_soc_percent: 15.0,
            max_soc_percent: 95.0,
            endurance_minutes: 60,
            expected_throughput_w: 0.0,
        }];
        let mut i = inp(now, &prices, &[]);
        i.soc = 20.0;
        i.sell_from_battery = true;
        i.balancing = &windows;
        let p = plan(&i).expect("plan");
        for s in p
            .slots
            .iter()
            .filter(|s| s.start >= now + 8 * 900 && s.start < now + 12 * 900)
        {
            assert!(
                s.power_w < -100.0,
                "mFRR Up not delivered at {}: {}",
                s.start,
                p.reason
            );
            assert_eq!(s.intent, Intent::Discharge);
            assert!(s.reserved_up_w.unwrap_or(0.0) >= 2000.0);
        }
        // 1 h * 2 kW * 1.0 EUR/kW/h + ~2 kWh * 0.40 EUR/kWh ≈ 2.8 EUR.
        assert!(
            p.balancing_revenue_eur > 2.0,
            "revenue {}",
            p.balancing_revenue_eur
        );
        // It charged ahead of the window to fund the delivery.
        let pre_kwh: f64 = p.slots[..8]
            .iter()
            .filter(|s| s.power_w > 0.0)
            .map(|s| s.power_w * 0.25 / 1000.0)
            .sum();
        assert!(pre_kwh > 1.0, "did not charge ahead of mFRR Up: {pre_kwh}");
    }

    #[test]
    fn dpp_keeps_fcr_d_up_endurance_headroom() {
        let now = 1_000_000;
        // Tempting 0.80 EUR peak right at the start of the FCR-D Up window.
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|k| {
                let p = if k == 0 {
                    0.05
                } else if (4..8).contains(&k) {
                    0.80
                } else {
                    0.20
                };
                (now + k as i64 * 900, p, p)
            })
            .collect();
        let windows = [lce_planner_api::BalancingWindow {
            id: "fcrd".into(),
            start: now + 4 * 900,
            end: now + 8 * 900,
            kind: "fcr-d up".into(),
            up_power_w: 3000.0,
            down_power_w: 0.0,
            fixed_power_w: None,
            capacity_eur_per_kw_h: 0.5,
            energy_eur_per_kwh: 0.0,
            min_soc_percent: 12.0,
            max_soc_percent: 95.0,
            endurance_minutes: 60,
            expected_throughput_w: 200.0,
        }];
        let mut i = inp(now, &prices, &[]);
        i.soc = 60.0;
        i.sell_from_battery = true;
        i.balancing = &windows;
        let p = plan(&i).expect("plan");
        // 3000 W * 1 h = 3000 Wh = 20 % of 15 kWh above the 12 % floor -> ≥ 32 %.
        for s in p
            .slots
            .iter()
            .filter(|s| s.start >= now + 4 * 900 && s.start < now + 8 * 900)
        {
            let end_soc = s.soc_end.unwrap_or(0.0);
            assert!(
                end_soc >= 31.5,
                "FCR-D headroom violated at {}: {end_soc:.1}%",
                s.start
            );
        }
    }

    #[test]
    fn dpp_never_sleeps_in_or_before_balancing_window() {
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..48)
            .map(|k| (now + k as i64 * 900, 0.15, 0.15))
            .collect();
        let windows = [lce_planner_api::BalancingWindow {
            id: "night".into(),
            start: now + 10 * 900,
            end: now + 14 * 900,
            kind: "fcr-n".into(),
            up_power_w: 1500.0,
            down_power_w: 1500.0,
            fixed_power_w: None,
            capacity_eur_per_kw_h: 0.2,
            energy_eur_per_kwh: 0.0,
            min_soc_percent: 15.0,
            max_soc_percent: 90.0,
            endurance_minutes: 60,
            expected_throughput_w: 200.0,
        }];
        let mut i = inp(now, &prices, &[]);
        i.soc = 50.0;
        i.sleep_min_slots = 2;
        i.idle_cost_w = 180.0;
        i.balancing = &windows;
        let p = plan(&i).expect("plan");
        for s in p
            .slots
            .iter()
            .filter(|s| s.start >= now + 9 * 900 && s.start < now + 14 * 900)
        {
            assert_ne!(
                s.intent,
                Intent::Sleep,
                "slept in/pre-wake balancing slot {}",
                s.start
            );
        }
        // Outside the window the DP still sleeps the long idle night.
        assert!(p.slots.iter().any(|s| s.intent == Intent::Sleep));
    }

    #[test]
    fn dpp_sleep_rest_does_not_order_standby_compensation() {
        // d934b99 kept the sleeping energy band but emitted the awake bleed
        // as a charge command. Exercise long and short horizons, including
        // runs shorter than the minimum and zero standby consumption.
        let now = 1_800_000_000;
        for slots in [1, 2, 3, 4, 8, 48] {
            let prices: Vec<_> = (0..slots).map(|k| (now + k * 900, 0.20, 0.05)).collect();
            for bleed in [0.0, 200.0] {
                let mut i = inp(now, &prices, &[]);
                i.load_w = 0.0;
                i.self_consumption_w = bleed;
                i.idle_cost_w = bleed;
                i.sleep_min_slots = 4;
                let p = plan(&i).expect("plan");
                assert!(
                    p.slots.iter().all(|s| s.power_w == 0.0),
                    "slots={slots}, bleed={bleed}: {:?}",
                    p.slots
                );
                assert_eq!(
                    p.slots.iter().filter(|s| s.intent == Intent::Sleep).count(),
                    if slots >= 4 { slots as usize } else { 0 }
                );
            }
        }
    }

    #[test]
    fn dpp_sleep_rest_zero_watt_with_balancing_commitments_elsewhere() {
        // A commitment anywhere in the horizon must not bring the standby
        // compensation back in sleep runs far away from it: can_sleep slots
        // are window-free by construction, so their rest is zero-watt. The
        // window slots themselves keep the reserve annotation (no Sleep).
        let now = 1_800_000_000;
        let prices: Vec<_> = (0..48).map(|k| (now + k * 900, 0.20, 0.05)).collect();
        let windows = [lce_planner_api::BalancingWindow {
            id: "fcr-1".into(),
            start: now + 20 * 900,
            end: now + 24 * 900,
            kind: "fcr-d up".into(),
            up_power_w: 2000.0,
            down_power_w: 0.0,
            fixed_power_w: None,
            capacity_eur_per_kw_h: 1.0,
            energy_eur_per_kwh: 0.0,
            min_soc_percent: 15.0,
            max_soc_percent: 95.0,
            endurance_minutes: 60,
            expected_throughput_w: 0.0,
        }];
        let mut i = inp(now, &prices, &[]);
        i.load_w = 0.0;
        i.self_consumption_w = 200.0;
        i.idle_cost_w = 200.0;
        i.sleep_min_slots = 4;
        i.balancing = &windows;
        let p = plan(&i).expect("plan");
        assert!(
            p.slots.iter().any(|s| s.reserved_up_w.is_some()),
            "window not annotated: {:?}",
            p.slots
        );
        for s in p.slots.iter().take(16) {
            assert!(
                s.intent == Intent::Sleep && s.power_w == 0.0,
                "slot@+{}s intent={:?} w={}",
                s.start - now,
                s.intent,
                s.power_w
            );
        }
    }
}
