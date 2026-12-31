// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// "Simple" planner: charge whenever the price is low, use the battery only when
// the price is high enough above that, and otherwise keep what is stored. It is
// for those who want the battery charged, for example as backup power, more
// than they want the last cent of arbitrage.
//
//   low      = per day: price of the dearest of the cheapest quarter-hours needed
//              to fill the battery (never above that day's cheapest 30 %)
//   use from = from the lowest "low" in the whole horizon:
//              (low + wear) / round-trip efficiency + wear + minimum spread
//
// Charging does not depend on a profitable use being in sight. The floor, the
// fuse guard and the hard limits apply as for every planner.

use lce_planner_api as api;
use lce_planner_api::{Intent, Plan, PlanSlot};

const DAY_SECS: i64 = 24 * 3600;
/// Below this a slot is treated as no action.
const MIN_ACTION_W: f64 = 100.0;
/// "Low" never means more than this share of the day. Slow charging would
/// otherwise call ordinary prices low, and then nothing is high enough to use.
const LOW_SHARE_PERCENT: usize = 30;

/// A battery that is not full keeps charging a little above "low": up to this
/// share of the gap between "low" and "use from", scaled by how empty it is
/// (full: none). A stored kWh is worth more than a few öre, and an empty
/// battery is the worst outcome for someone who wants backup power.
const CHARGE_TOLERANCE_SHARE: f64 = 0.5;

/// Share of the charge limit the plan counts on when it sizes the charge window.
/// The fuse guard, the house load and the inverters often allow less than the
/// limit, so a window sized for 100 % picks only the very cheapest quarter-hours
/// and the battery is not full in the morning.
const PLANNED_CHARGE_SHARE: f64 = 0.7;
/// Quarter-hours added to the charge window as slack for slots that charge less
/// than planned (a slot lost to a fuse limit, a price that moved).
const EXTRA_FILL_SLOTS: usize = 4;

/// Catch-up: if the battery would not be full when the first expensive period
/// starts, the charge tolerance is raised through these shares of the gap
/// between "low" and "use from" (always below it, so charging never undoes a
/// discharge). The first share is the normal one, `CHARGE_TOLERANCE_SHARE`.
const CATCH_UP_SHARES: [f64; 4] = [CHARGE_TOLERANCE_SHARE, 0.75, 0.9, 0.99];
/// Short of full by more than this share of the capacity counts as not full.
const FULL_MARGIN_SHARE: f64 = 0.03;

/// The Simple planner and its **Patient** variant. Both use exactly the same
/// rules; with `hold_for_later` a sale is held back while a later price in the
/// horizon beats it by more than the wear and the minimum spread, so the stored
/// energy is still in the battery when that higher price comes. The plain
/// planner (`hold_for_later: false`) is unchanged.
///
/// The Patient variant is ported from Hannes Westman's klaparp fork, where it
/// is the `simple_forecast` planner shown as "History based predict". We call
/// it **Patient** (id `patient`) to fit our Quick / Simple / Optimal naming;
/// keep this mapping in mind when comparing with his repository.
#[derive(Clone, Copy)]
pub struct SimplePlanner {
    pub hold_for_later: bool,
}

#[derive(Clone, Copy)]
struct Levels {
    /// Charge at or below this buying price.
    low: f64,
    /// Discharge at or above this buying price.
    high: f64,
}

/// The charge level for one day's `prices`: the price of the last quarter-hour
/// needed to charge from the floor to full, never above the day's cheapest 30 %.
fn low_level(prices: &[f64], slots_to_fill: usize) -> f64 {
    let mut sorted = prices.to_vec();
    sorted.sort_by(f64::total_cmp);
    let last = sorted.len() - 1;
    let cheap_share = sorted[last * LOW_SHARE_PERCENT / 100];
    sorted[slots_to_fill.clamp(1, sorted.len()) - 1].min(cheap_share)
}

/// Buying price from which to discharge, when the battery was charged at `low`.
/// Round-trip losses and wear are paid on the charge, so they are added to the
/// price that has to be beaten, together with the minimum spread.
fn use_from(low: f64, input: &api::PlannerInput) -> f64 {
    let wear = input.wear_eur_per_kwh.max(0.0);
    let efficiency = input.round_trip_eff.clamp(0.5, 1.0);
    (low + wear) / efficiency + wear + input.min_spread.max(0.0)
}

/// Price a sale must beat when the stored energy has cost `average` per kWh stored.
/// That average already holds the charging loss and wear; the discharge loss and
/// the discharge wear and minimum spread are added here.
fn sell_from(average: f64, input: &api::PlannerInput) -> f64 {
    let wear = input.wear_eur_per_kwh.max(0.0);
    let one_way = input.round_trip_eff.clamp(0.5, 1.0).sqrt();
    average / one_way + wear + input.min_spread.max(0.0)
}

/// The cost left after removing `removed_wh` from a battery holding `stored_wh`,
/// worth `cost` EUR. Energy leaves at the average price, so the average stays put.
fn withdraw(stored_wh: f64, cost: f64, removed_wh: f64) -> f64 {
    if stored_wh <= 0.0 || removed_wh <= 0.0 {
        return cost;
    }
    cost * (1.0 - (removed_wh / stored_wh).clamp(0.0, 1.0))
}

/// Highest buying price at which to charge with `stored` Wh in the battery: "low" plus
/// `share` of the gap to "use from", scaled by how empty the battery is.
fn charge_ceiling(level: Levels, stored: f64, floor_wh: f64, full_wh: f64, share: f64) -> f64 {
    let span = (full_wh - floor_wh).max(1.0);
    let emptiness = 1.0 - ((stored - floor_wh) / span).clamp(0.0, 1.0);
    level.low + share * emptiness * (level.high - level.low)
}

/// Quarter-hours to plan for filling `usable_wh`: counted at a share of the charge
/// limit, plus slack, so one slot lost to a fuse limit does not leave it short.
fn fill_slots(usable_wh: f64, one_way: f64, charge_limit_w: f64, slot_h: f64) -> usize {
    let planned_w = charge_limit_w * PLANNED_CHARGE_SHARE;
    (usable_wh / one_way / (planned_w * slot_h)).ceil() as usize + EXTRA_FILL_SLOTS
}

/// The result of one pass over the horizon.
struct Pass {
    slots: Vec<PlanSlot>,
    /// Energy stored at the start of each slot.
    stored_at: Vec<f64>,
    now_average: f64,
    now_breakeven: f64,
}

/// The sample covering `t`, else `default`.
fn value_at(series: &[(i64, f64)], t: i64, default: f64) -> f64 {
    series
        .iter()
        .rfind(|(start, _)| *start <= t && t - *start < 3600)
        .map_or(default, |(_, v)| *v)
}

/// Long quiet runs become sleep, as the user's sleep setting asks. A sleeping
/// inverter leaves the house on the grid and the battery idle, so slots that are
/// dear enough to use the battery (`awake`) are never put to sleep.
fn mark_sleep(slots: &mut [PlanSlot], min_slots: usize, awake: impl Fn(&PlanSlot) -> bool) {
    if min_slots == 0 {
        return;
    }
    let quiet = |s: &PlanSlot| s.intent == Intent::Idle && s.pv_w < 50.0 && !awake(s);
    for run in slots.chunk_by_mut(|a, b| quiet(a) == quiet(b)) {
        if run.len() >= min_slots && quiet(&run[0]) {
            run.iter_mut().for_each(|s| s.intent = Intent::Sleep);
        }
    }
}

impl api::Planner for SimplePlanner {
    fn id(&self) -> &'static str {
        if self.hold_for_later {
            "patient"
        } else {
            "simple"
        }
    }

    fn label(&self) -> &'static str {
        if self.hold_for_later {
            "Patient"
        } else {
            "Simple"
        }
    }

    fn description(&self) -> &'static str {
        if self.hold_for_later {
            "Like Simple, but patient about selling: a sale is held back while a higher price comes later in the horizon, so the battery keeps its energy for that peak. Runs the house from the grid in the held quarters instead of draining the battery."
        } else {
            "Charges whenever the price is low and uses the battery only when the price is high enough above that; otherwise it keeps the charge, for backup power."
        }
    }

    fn plan(&self, input: &api::PlannerInput) -> Result<Plan, api::PlannerError> {
        let mut future: Vec<(i64, f64)> = input
            .prices
            .iter()
            .filter(|(start, _, _)| start + input.slot_secs > input.now)
            .map(|&(start, buy, _)| (start, buy))
            .collect();
        future.sort_by_key(|&(start, _)| start);
        let slot_h = input.slot_secs as f64 / 3600.0;
        if future.is_empty() || input.capacity_wh <= 0.0 || input.charge_limit_w <= 0.0 {
            return Err("simple: no prices, capacity or charge power".into());
        }

        let efficiency = input.round_trip_eff.clamp(0.5, 1.0);
        let one_way = efficiency.sqrt();
        let floor = crate::optimizer::planner_floor_percent(
            input.reserve_percent,
            input.reserve_margin_percent,
        );
        let floor_wh = input.capacity_wh * floor / 100.0;
        let full_wh = input.capacity_wh * input.max_soc_percent.clamp(floor, 100.0) / 100.0;
        let slots_to_fill = fill_slots(full_wh - floor_wh, one_way, input.charge_limit_w, slot_h);

        // Charging is judged per day ahead: tomorrow is charged in tomorrow's cheap hours.
        // The use price is not per day. If it were, an expensive day's own cheap hours
        // would set the bar, and its peak could never clear it (12 Dec: the cheapest
        // 30 % were 0.285 EUR/kWh, the peak 0.358, so nothing was discharged).
        let first = future[0].0;
        let day_of = |start: i64| (start - first) / DAY_SECS;
        let mut lows: Vec<f64> = Vec::new();
        for day in future.chunk_by(|a, b| day_of(a.0) == day_of(b.0)) {
            let prices: Vec<f64> = day.iter().map(|&(_, p)| p).collect();
            // A few hours at the end of the horizon say nothing about "low".
            let short = day.len() < (DAY_SECS / input.slot_secs / 2) as usize;
            let low = match lows.last() {
                Some(&previous) if short => previous,
                _ => low_level(&prices, slots_to_fill),
            };
            lows.resize(day_of(day[0].0) as usize + 1, low);
        }
        // Each day's charge level, with the use price that goes with it (used for
        // the charge tolerance only; selling is decided from the stored energy's cost).
        let by_day: Vec<Levels> = lows
            .iter()
            .map(|&low| Levels {
                low,
                high: use_from(low, input).max(low),
            })
            .collect();
        // Energy already in the battery is assumed to have cost the cheapest charge
        // level of the plan: its real price is not known.
        let horizon_low = lows.iter().copied().fold(f64::INFINITY, f64::min);
        let wear = input.wear_eur_per_kwh.max(0.0);
        let one_way = input.round_trip_eff.clamp(0.5, 1.0).sqrt();
        // The highest price strictly after each slot. Patient (`hold_for_later`)
        // holds a sale back while a later price beats this slot's by more than the
        // wear and the minimum spread: the energy is still in the battery then.
        let mut later_best = vec![f64::NEG_INFINITY; future.len()];
        for k in (0..future.len().saturating_sub(1)).rev() {
            later_best[k] = later_best[k + 1].max(future[k + 1].1);
        }
        let hold_for_later = self.hold_for_later;
        let min_spread = input.min_spread.max(0.0);

        // One pass over the horizon with charge tolerance `share`.
        let simulate = |share: f64| -> Pass {
            let mut stored = (input.capacity_wh * input.soc / 100.0).max(0.0);
            // EUR paid for the stored energy, grid price plus wear per kWh taken in. Its
            // average per kWh stored is the price a sale has to beat. PV surplus is free.
            let mut stored_cost = stored / 1000.0 * (horizon_low + wear) / one_way;
            let mut slots = Vec::with_capacity(future.len());
            let mut stored_at = Vec::with_capacity(future.len());
            let mut now_average = horizon_low;
            let mut now_breakeven = 0.0;
            for (k, &(start, price)) in future.iter().enumerate() {
                let level = by_day[day_of(start) as usize];
                let pv = value_at(&input.pv, start, 0.0).max(0.0);
                let load = value_at(&input.load, start, input.load_now_w).max(0.0);
                let before_drain = stored;
                stored =
                    (stored - input.self_consumption_w.max(0.0) * slot_h).max(stored.min(floor_wh));
                stored_cost = withdraw(before_drain, stored_cost, before_drain - stored);
                stored_at.push(stored);
                let room_w = (full_wh - stored).max(0.0) / one_way / slot_h;
                let available_w = (stored - floor_wh).max(0.0) * one_way / slot_h;
                let average = if stored > 0.0 {
                    stored_cost / (stored / 1000.0)
                } else {
                    horizon_low
                };
                let breakeven = sell_from(average, input);
                if slots.is_empty() {
                    now_average = average;
                    now_breakeven = breakeven;
                }

                let holding = hold_for_later && later_best[k] - wear > price + min_spread;
                let mut intent = Intent::Idle;
                let mut power = 0.0;
                let forced = input
                    .forced
                    .iter()
                    .find(|(t, _)| *t == start)
                    .map(|&(_, c)| c);
                if let Some(c @ 1..=100) = forced {
                    // The schedule charges to c % here at full power.
                    let target = input.capacity_wh * c as f64 / 100.0;
                    if stored < target {
                        intent = Intent::Charge;
                        power = input
                            .charge_limit_w
                            .min((target - stored) / one_way / slot_h);
                    }
                } else if let Some(c @ 129..=255) = forced {
                    // ... or discharges to (256 - c) %, never below the floor.
                    let target =
                        (input.capacity_wh * (256 - c as u32) as f64 / 100.0).max(floor_wh);
                    if stored > target {
                        intent = Intent::Discharge;
                        power = -input
                            .discharge_limit_w
                            .min((stored - target) * one_way / slot_h);
                    }
                } else if input.forced_idle.contains(&start) {
                    // The schedule pins this quarter-hour.
                } else if price <= charge_ceiling(level, stored, floor_wh, full_wh, share)
                    && room_w >= MIN_ACTION_W
                {
                    intent = Intent::Charge;
                    power = input.charge_limit_w.min(room_w);
                } else if pv > load && room_w >= MIN_ACTION_W {
                    intent = Intent::SelfUse;
                    power = (pv - load).min(input.charge_limit_w).min(room_w);
                } else if price >= breakeven && !input.ev_slots.contains(&start) && holding {
                    // A higher price comes later: the grid carries the house and the
                    // battery keeps its energy for that price (Hold, not Idle, which
                    // would run the house from the battery).
                    intent = Intent::Hold;
                    power = input.self_consumption_w.max(0.0);
                } else if price >= breakeven && !input.ev_slots.contains(&start) {
                    let wanted = if input.sell_from_battery {
                        input.discharge_limit_w
                    } else {
                        (load - pv).max(0.0).min(input.discharge_limit_w)
                    };
                    let out = wanted.min(available_w);
                    if out >= MIN_ACTION_W {
                        intent = Intent::Discharge;
                        power = -out;
                    }
                }
                let before_flow = stored;
                stored += if power > 0.0 {
                    power * slot_h * one_way
                } else {
                    power * slot_h / one_way
                };
                if intent == Intent::Charge {
                    stored_cost += power * slot_h / 1000.0 * (price + wear);
                } else if power < 0.0 {
                    stored_cost = withdraw(before_flow, stored_cost, before_flow - stored);
                }
                // A Patient idle slot still runs the house from the battery: the house
                // draws what PV does not cover, and that energy must not be promised to
                // a sale. (Plain Simple keeps its old model, which does not count it.)
                if hold_for_later && intent == Intent::Idle {
                    let house_wh = (load - pv).max(0.0) * slot_h / one_way;
                    let after = (stored - house_wh).max(stored.min(floor_wh));
                    stored_cost = withdraw(stored, stored_cost, stored - after);
                    stored = after;
                }
                let beyond = -power - (load - pv).max(0.0);
                let sell_w = if intent == Intent::Discharge && beyond > 50.0 {
                    Some(beyond)
                } else {
                    Some(0.0)
                };
                slots.push(PlanSlot {
                    start,
                    price,
                    pv_w: pv,
                    intent,
                    power_w: power.trunc(),
                    estimated: input.estimated_from.is_some_and(|from| start >= from),
                    reserved_up_w: None,
                    reserved_down_w: None,
                    balancing_revenue_eur: 0.0,
                    sell_w,
                });
            }
            Pass {
                slots,
                stored_at,
                now_average,
                now_breakeven,
            }
        };

        // Catch-up: the first period dear enough to use the battery needs it full. If
        // the normal pass leaves it short (a throttled night), raise the charge
        // tolerance step by step and keep the pass that gets fullest by then.
        let peak = future
            .iter()
            .position(|&(start, price)| price >= by_day[day_of(start) as usize].high)
            .filter(|&k| k > 0);
        let short_of_full = |pass: &Pass| {
            peak.is_some_and(|k| {
                pass.stored_at[k] < full_wh - FULL_MARGIN_SHARE * input.capacity_wh
            })
        };
        let mut best = simulate(CATCH_UP_SHARES[0]);
        for &share in &CATCH_UP_SHARES[1..] {
            if !short_of_full(&best) {
                break;
            }
            let next = simulate(share);
            if next.stored_at[peak.unwrap_or(0)] > best.stored_at[peak.unwrap_or(0)] {
                best = next;
            }
        }
        let Pass {
            mut slots,
            now_average,
            now_breakeven,
            ..
        } = best;
        mark_sleep(&mut slots, input.sleep_min_slots as usize, |s| {
            s.price >= by_day[day_of(s.start) as usize].high
        });

        let now = &slots[0];
        let today = by_day[0];
        Ok(Plan {
            now_power_w: now.power_w as i32,
            now_intent: now.intent,
            reason: format!(
                "simple: charge at or below {:.3} EUR/kWh; stored energy averages {:.3}, sells from {:.3} EUR/kWh; now {:.3} EUR/kWh, soc={:.0}%",
                today.low, now_average, now_breakeven, now.price, input.soc
            ),
            balancing_revenue_eur: 0.0,
            est_saving_eur: 0.0,
            slots,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::Planner;

    const PLAIN: SimplePlanner = SimplePlanner {
        hold_for_later: false,
    };
    const PATIENT: SimplePlanner = SimplePlanner {
        hold_for_later: true,
    };

    /// A day of quarter-hours: eight hours at each of three prices.
    fn input(prices: [f64; 3], soc: f64) -> api::PlannerInput {
        let mut input: api::PlannerInput = serde_json::from_value(serde_json::json!({
            "prices": [], "pv": [], "load": [], "load_now_w": 3000.0, "soc": soc,
            "capacity_wh": 15000.0, "reserve_percent": 15.0, "reserve_margin_percent": 0.0,
            "max_soc_percent": 95.0, "charge_limit_w": 2000.0, "discharge_limit_w": 4000.0,
            "round_trip_eff": 0.9, "min_spread": 0.03, "wear_eur_per_kwh": 0.013,
            "self_consumption_w": 0.0, "sell_from_battery": false, "forced_idle": [],
            "ev_slots": [], "now": 0, "slot_secs": 900, "sleep_min_slots": 0,
        }))
        .unwrap();
        input.prices = (0..96)
            .map(|k| {
                let price = prices[k as usize / 32];
                (k * 900, price, price)
            })
            .collect();
        input
    }

    fn intents(plan: &Plan, block: usize) -> Vec<Intent> {
        plan.slots[block * 32..(block + 1) * 32]
            .iter()
            .map(|s| s.intent)
            .collect()
    }

    #[test]
    fn charges_when_low_holds_in_between_and_uses_the_top() {
        let plan = PLAIN.plan(&input([0.26, 0.31, 0.40], 15.0)).unwrap();
        assert_eq!(plan.now_intent, Intent::Charge);
        assert_eq!(plan.now_power_w, 2000);
        assert!(
            intents(&plan, 1).iter().all(|i| *i == Intent::Idle),
            "0.31 is neither low nor high"
        );
        assert_eq!(intents(&plan, 2)[0], Intent::Discharge);
    }

    #[test]
    fn a_half_empty_battery_charges_a_little_above_low_a_full_one_does_not() {
        // low 0.26, use from about 0.346: tolerance reaches 0.26 + 0.5 x 0.086 x emptiness.
        let level = Levels {
            low: 0.26,
            high: 0.346,
        };
        let (floor, full) = (2250.0, 14250.0);
        assert!(
            (charge_ceiling(level, floor, floor, full, CHARGE_TOLERANCE_SHARE) - 0.303).abs()
                < 1e-9
        );
        let half = charge_ceiling(level, 8250.0, floor, full, CHARGE_TOLERANCE_SHARE);
        assert!(half > 0.26 && half < 0.303, "{half}");
        assert_eq!(
            charge_ceiling(level, full, floor, full, CHARGE_TOLERANCE_SHARE),
            0.26
        );
        // Never reaches the use price, so charging never undoes a discharge.
        assert!(charge_ceiling(level, 0.0, floor, full, CHARGE_TOLERANCE_SHARE) < level.high);
    }

    #[test]
    fn slow_charging_does_not_stretch_what_counts_as_low() {
        // At 500 W a full charge would take the whole day.
        let mut slow = input([0.26, 0.31, 0.40], 90.0);
        slow.charge_limit_w = 500.0;
        let plan = PLAIN.plan(&slow).unwrap();
        assert!(
            intents(&plan, 1).iter().all(|i| *i != Intent::Charge),
            "0.31 is not low"
        );
        assert!(
            intents(&plan, 2).contains(&Intent::Discharge),
            "the top must still be used"
        );
    }

    #[test]
    fn stays_charged_when_the_difference_is_too_small() {
        let plan = PLAIN.plan(&input([0.26, 0.28, 0.30], 15.0)).unwrap();
        assert_eq!(
            plan.now_intent,
            Intent::Charge,
            "low is charged whatever follows"
        );
        assert!(plan.slots.iter().all(|s| s.intent != Intent::Discharge));
    }

    #[test]
    fn a_flat_day_fills_the_battery_and_leaves_it_full() {
        let plan = PLAIN.plan(&input([0.30, 0.30, 0.30], 15.0)).unwrap();
        let charged: f64 = plan.slots.iter().map(|s| s.power_w.max(0.0) * 0.25).sum();
        assert!(charged > 11_000.0, "{charged}");
        assert!(plan.slots.iter().all(|s| s.power_w >= 0.0));
    }

    #[test]
    fn never_discharges_below_the_floor_nor_overfills() {
        let plan = PLAIN.plan(&input([0.40, 0.26, 0.40], 50.0)).unwrap();
        let mut soc = 50.0;
        for s in &plan.slots {
            let wh = s.power_w * 0.25;
            soc += if wh > 0.0 {
                wh * 0.9_f64.sqrt()
            } else {
                wh / 0.9_f64.sqrt()
            } / 150.0;
            assert!((14.9..=95.1).contains(&soc), "{soc}");
        }
    }

    #[test]
    fn the_sleep_setting_and_the_schedule_are_followed() {
        let mut quiet = input([0.26, 0.31, 0.40], 15.0);
        quiet.sleep_min_slots = 4;
        quiet.forced_idle = vec![0];
        let plan = PLAIN.plan(&quiet).unwrap();
        assert_eq!(plan.slots[0].power_w, 0.0);
        assert!(intents(&plan, 1).iter().all(|i| *i == Intent::Sleep));
    }

    #[test]
    fn dear_slots_are_never_put_to_sleep() {
        // Sleep is on, the house draws nothing and the battery is full: the cheap
        // band may sleep, but the top price must keep the inverters awake.
        let mut day = input([0.26, 0.45, 0.60], 100.0);
        day.sleep_min_slots = 4;
        let plan = PLAIN.plan(&day).unwrap();
        assert!(
            intents(&plan, 2).iter().all(|i| *i != Intent::Sleep),
            "top price slept"
        );
        assert!(
            intents(&plan, 0).contains(&Intent::Sleep),
            "cheap band should sleep"
        );
    }

    #[test]
    fn patient_variant_keeps_a_middle_sale_for_the_evening_peak() {
        // Full battery; the middle band clears the sell level but the peak is higher.
        // Selling from the battery is on, and the house draws nothing.
        let mut day = input([0.26, 0.45, 0.60], 95.0);
        day.sell_from_battery = true;
        day.load = (0..96).map(|k| (k * 900, 0.0)).collect();
        let sold = |plan: &Plan, block: usize| {
            intents(plan, block)
                .iter()
                .filter(|i| **i == Intent::Discharge)
                .count()
        };
        let plain = PLAIN.plan(&day).unwrap();
        assert!(sold(&plain, 1) > 0, "plain Simple sells in the middle band");
        let patient = PATIENT.plan(&day).unwrap();
        assert_eq!(sold(&patient, 1), 0, "Patient holds the middle sale back");
        assert!(sold(&patient, 2) > 0, "and sells at the peak instead");
        assert_eq!(PATIENT.id(), "patient");
        assert_eq!(PLAIN.id(), "simple");
    }

    #[test]
    fn patient_runs_the_house_from_the_battery_at_the_top_price_without_export() {
        // Export off (the site's setting): the battery only carries the house. A full
        // battery, a 1.5 kW house all day and a 4 h top price must run the house from the
        // battery for the whole top period. Plain Simple is not checked here: it runs the
        // house from the battery in the middle band too, so the battery is empty by then.
        let mut day = input([0.26, 0.45, 0.60], 100.0);
        day.sell_from_battery = false;
        day.load = (0..96).map(|k| (k * 900, 1500.0)).collect();
        let plan = PATIENT.plan(&day).unwrap();
        let peak = intents(&plan, 2)
            .iter()
            .filter(|i| **i == Intent::Discharge)
            .count();
        assert!(peak >= 28, "{peak} of 32 peak slots run from the battery");
    }

    #[test]
    fn patient_holds_the_middle_band_on_grid_power() {
        // The middle band is held for the peak. The grid carries the house there, so
        // the battery keeps its energy: no Idle (battery-run) slots and the peak still sells.
        let mut day = input([0.26, 0.45, 0.60], 95.0);
        day.sell_from_battery = true;
        day.load = (0..96).map(|k| (k * 900, 1000.0)).collect();
        let plan = PATIENT.plan(&day).unwrap();
        let middle = intents(&plan, 1);
        assert!(
            middle.iter().all(|i| *i == Intent::Hold),
            "middle band is held on grid power"
        );
        let sold_at_peak = intents(&plan, 2)
            .iter()
            .filter(|i| **i == Intent::Discharge)
            .count();
        assert!(sold_at_peak >= 8, "peak sells: {sold_at_peak}");
    }

    #[test]
    fn forced_slots_are_simulated_and_planned_around() {
        // Mid price all day, so Simple would only hold.
        let mut day = input([0.31, 0.31, 0.31], 50.0);
        // Discharge to 20 % in the first two slots; charge to 100 % at slot
        // 40, above the 95 % Simple fills to by itself.
        day.forced = vec![(0, 236), (900, 236), (40 * 900, 100)];
        let plan = PLAIN.plan(&day).unwrap();
        assert_eq!(plan.slots[0].intent, Intent::Discharge);
        assert!(
            plan.slots[0].power_w <= -3999.0,
            "{}",
            plan.slots[0].power_w
        );
        assert_eq!(plan.slots[40].intent, Intent::Charge);
        // Unforced, a 50 % pack at a flat price is never discharged.
        let plain = PLAIN.plan(&input([0.31, 0.31, 0.31], 50.0)).unwrap();
        assert_ne!(plain.slots[0].intent, Intent::Discharge);
    }

    #[test]
    fn refuses_unusable_input() {
        let mut empty = input([0.3; 3], 50.0);
        empty.prices.clear();
        assert!(PLAIN.plan(&empty).is_err());
    }

    #[test]
    fn an_expensive_day_discharges_at_its_peak_when_charged_on_the_cheaper_day() {
        // Day 0 is cheap, day 1 is expensive all day. Day 1's own use price would be
        // about 0.372, above its 0.358 peak; from day 0's level (0.23) it is about 0.31.
        let mut two_days = input([0.23, 0.26, 0.27], 80.0);
        two_days.prices.extend((96..192i64).map(|k| {
            let price = [0.285, 0.31, 0.358][(k as usize - 96) / 32];
            (k * 900, price, price)
        }));
        let plan = PLAIN.plan(&two_days).unwrap();
        let peak_day_one = &plan.slots[96 + 64..192];
        assert!(
            peak_day_one.iter().any(|s| s.intent == Intent::Discharge),
            "the 0.358 peak must be used when the battery was filled on day 0"
        );
    }

    #[test]
    fn stored_energy_is_sold_only_above_what_it_cost() {
        // Charged at 0.30 on day 0, so selling needs about 0.377 (not the 0.30 low).
        let mut two_days = input([0.30, 0.30, 0.30], 15.0);
        two_days.prices.extend((96..192i64).map(|k| {
            let price = [0.31, 0.33, 0.40][(k as usize - 96) / 32];
            (k * 900, price, price)
        }));
        let plan = PLAIN.plan(&two_days).unwrap();
        let day_one = &plan.slots[96..192];
        assert!(
            !day_one[..64].iter().any(|s| s.intent == Intent::Discharge),
            "0.31 and 0.33 lose money"
        );
        assert!(
            day_one[64..].iter().any(|s| s.intent == Intent::Discharge),
            "0.40 clears the cost"
        );
    }

    #[test]
    fn the_charge_window_is_sized_for_less_than_full_power_plus_slack() {
        // 12 kWh usable at 10 kW: 5 slots at full power, 7 at 70 %, plus the slack.
        let slots = fill_slots(12_000.0, 1.0, 10_000.0, 0.25);
        assert_eq!(slots, 7 + EXTRA_FILL_SLOTS);
        assert!(
            slots > 5 + 2,
            "must leave real slack over the full-power count"
        );
    }

    /// One day, 15 min slots: `cheap` quarter-hours at 0.26, then `mid` at `mid_price`,
    /// then the peak at 0.45. Slow charging (1 kW) so the cheap hours do not fill it.
    fn behind_schedule(cheap: usize, mid: usize, mid_price: f64) -> api::PlannerInput {
        let mut day = input([0.26, 0.26, 0.26], 15.0);
        day.charge_limit_w = 1000.0;
        day.prices = (0..96)
            .map(|k| {
                let price = match k {
                    k if k < cheap => 0.26,
                    k if k < cheap + mid => mid_price,
                    _ => 0.45,
                };
                (k as i64 * 900, price, price)
            })
            .collect();
        day
    }

    #[test]
    fn charges_a_little_dearer_when_the_cheap_hours_will_not_fill_it() {
        // 30 cheap quarters at 1 kW leave it about 60 % full; 0.285 is above the normal
        // tolerance but still under the use price (about 0.346), so it is used to catch up.
        let plan = PLAIN.plan(&behind_schedule(30, 10, 0.285)).unwrap();
        assert!(
            plan.slots[30..40]
                .iter()
                .any(|s| s.intent == Intent::Charge),
            "must top up before the peak"
        );
    }

    #[test]
    fn catching_up_never_charges_at_the_use_price() {
        let plan = PLAIN.plan(&behind_schedule(30, 10, 0.40)).unwrap();
        assert!(
            plan.slots[30..40]
                .iter()
                .all(|s| s.intent != Intent::Charge),
            "0.40 is above what discharging pays, so charging then would be a loss"
        );
    }

    #[test]
    fn no_catching_up_when_nothing_dear_follows() {
        // No peak to be ready for: the 0.285 quarters are not worth charging at.
        let mut day = behind_schedule(30, 66, 0.285);
        day.prices.iter_mut().for_each(|p| p.1 = p.1.min(0.285));
        let plan = PLAIN.plan(&day).unwrap();
        assert!(plan.slots[30..].iter().all(|s| s.intent != Intent::Charge));
    }
}
