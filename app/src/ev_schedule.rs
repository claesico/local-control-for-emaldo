//! EV charge scheduling helpers: the PV-excess and cheapest-hours decisions.
//!
//! Pure functions over plain inputs (prices, time, config) so they are easy to
//! test; the controller calls them each poll to decide *whether* to charge and
//! *at what current*. They never touch hardware.

use serde::{Deserialize, Serialize};

use crate::telemetry::PriceSlot;

/// kWh delivered per hour at `amps`.
fn kwh_per_hour(amps: u8, watts_per_amp: f64) -> f64 {
    amps as f64 * watts_per_amp / 1000.0
}

/// Seconds until the next local `HH:MM` deadline. `now_local` is the current
/// local time in seconds-of-day; returns the span until the next occurrence
/// (today if still ahead, else tomorrow).
pub fn secs_until(now_local_secs: u32, hhmm: &str) -> Option<u32> {
    let (h, m) = hhmm.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    let target = h * 3600 + m * 60;
    let now = now_local_secs % 86_400;
    Some(if target > now {
        target - now
    } else {
        86_400 - now + target
    })
}

/// Does the cheapest-hours plan say "charge now"?
///
/// We need `target_kwh` delivered before the deadline. The slots before the
/// deadline (excluding the current one) are sorted by price; the cheapest are
/// greedily reserved until the target is met, and the highest price among the
/// reserved slots is the *threshold*: we charge whenever the current slot's
/// price is at or below it (i.e. the current slot is worth using). When the
/// deadline is close and the reserved slots can no longer cover the target,
/// the threshold rises so we charge regardless of price (we must finish).
///
/// `amps` is the current we would charge at; used to convert slots to kWh.
pub fn cheapest_should_charge(
    now_unix: u64,
    now_local_secs: u32,
    ready_by: &str,
    target_kwh: f64,
    amps: u8,
    slots: &[PriceSlot],
    watts_per_amp: f64,
) -> bool {
    if target_kwh <= 0.0 || slots.is_empty() {
        // No target: charge greedily in the cheapest time of the next 24 h
        // is ambiguous without a target; treat "no target" as "charge now".
        return true;
    }
    let deadline_secs = secs_until(now_local_secs, ready_by).unwrap_or(86_400);
    // Slot length from the data (15 min = 900 s typical); fall back to 900.
    let slot_len = if slots.len() >= 2 {
        slots[1].start.saturating_sub(slots[0].start).max(60)
    } else {
        900
    };
    let per_slot_kwh = kwh_per_hour(amps, watts_per_amp) * (slot_len as f64 / 3600.0);
    let deadline = now_unix + deadline_secs as u64;

    // Future slots before the deadline, excluding ones already past or now.
    let mut future: Vec<&PriceSlot> = slots
        .iter()
        .filter(|s| s.start > now_unix && s.start < deadline)
        .collect();
    future.sort_by(|a, b| {
        a.eur_kwh
            .partial_cmp(&b.eur_kwh)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // Reserve cheapest slots until the target is covered.
    let mut reserved = 0.0;
    let mut threshold = f64::NEG_INFINITY;
    for s in &future {
        if reserved >= target_kwh {
            break;
        }
        reserved += per_slot_kwh;
        threshold = threshold.max(s.eur_kwh);
    }
    if reserved < target_kwh {
        // Not enough future slots before the deadline even using them all:
        // charge whenever we can (must finish).
        return true;
    }

    // Current slot price (the slot whose start <= now < start+slot_len).
    let current_price = slots
        .iter()
        .filter(|s| s.start <= now_unix && now_unix < s.start + slot_len)
        .map(|s| s.eur_kwh)
        .next();
    match current_price {
        Some(p) => p <= threshold,
        None => false,
    }
}

// OCPP night window and price levels, judged from the local minute of the day
// and the import prices of the next 24 h (VAT included): "low" is the cheapest
// 30 %, "high" the dearest 20 %. Pure logic; the caller reads the clock.
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)

/// The cheapest this share of the next 24 h counts as low, percent.
const LOW_SHARE_PCT: usize = 30;
/// Prices from this percentile up count as high (the dearest 20 %), percent.
const HIGH_SHARE_PCT: usize = 80;

/// Inside the night window: which prices may charge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleMode {
    /// Only at low prices.
    CheapOnly,
    /// At any price except high.
    AvoidHigh,
    /// Whenever the window is open, whatever the price.
    FollowSchedule,
}

/// Outside the night window: the price level that still allows charging.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutsideMode {
    /// Only at low prices.
    Low,
    /// At any price except high.
    NotHigh,
    /// Never outside the window.
    Off,
}

/// Price level of one quarter-hour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Low,
    Normal,
    High,
    /// No price known for this time: the rules that need a price do not allow charging.
    Unknown,
}

/// The rules as the decision uses them, with the window in minutes of the day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub start_min: u32,
    pub end_min: u32,
    pub mode: ScheduleMode,
    pub outside: OutsideMode,
}

/// Why the schedule allows or stops charging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Inside the window, at a price the mode allows.
    InWindow,
    /// Outside the window, at a price the outside rule allows.
    OutsideAllowed,
    /// Inside the window, not a cheap price (cheap only).
    NotCheap,
    /// Inside the window, a high price (avoid high).
    HighPrice,
    /// Outside the window, and the outside rule is off.
    OutsideOff,
    /// Outside the window, and the price is not low (outside: low).
    OutsideNotLow,
    /// Outside the window, and the price is high (outside: not high).
    OutsideHigh,
}

impl Gate {
    pub fn allowed(self) -> bool {
        matches!(self, Gate::InWindow | Gate::OutsideAllowed)
    }

    /// Text for the web UI and the event log.
    pub fn text(self) -> &'static str {
        match self {
            Gate::InWindow => "Night window: charging allowed",
            Gate::OutsideAllowed => "Outside the night window: the price allows charging",
            Gate::NotCheap => "Night window: waiting for a cheap price",
            Gate::HighPrice => "Night window: price is high, waiting",
            Gate::OutsideOff => "Outside the night window: charging is off",
            Gate::OutsideNotLow => "Outside the night window: waiting for a low price",
            Gate::OutsideHigh => "Outside the night window: price is high, waiting",
        }
    }
}

/// Price cut-offs for a day, EUR/kWh import.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cutoffs {
    /// A price at or below this is low.
    pub low: f64,
    /// A price at or above this is high.
    pub high: f64,
}

/// Cut-offs from the prices of the next 24 h. None when there are no prices.
pub fn cutoffs(prices: &[f64]) -> Option<Cutoffs> {
    let mut sorted: Vec<f64> = prices.iter().copied().filter(|p| p.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = sorted.len();
    // The cheapest share: the price at the last position inside it.
    let low_index = (n * LOW_SHARE_PCT).div_ceil(100).clamp(1, n) - 1;
    let high_index = (n * HIGH_SHARE_PCT / 100).min(n - 1);
    Some(Cutoffs {
        low: sorted[low_index],
        high: sorted[high_index],
    })
}

/// Level of one price against the cut-offs.
pub fn level(price: f64, cutoffs: Option<Cutoffs>) -> Level {
    match cutoffs {
        None => Level::Unknown,
        // Checked first: when every price is equal, the day is cheap, not dear.
        Some(c) if price <= c.low => Level::Low,
        Some(c) if price >= c.high => Level::High,
        Some(_) => Level::Normal,
    }
}

/// Parse "HH:MM" (24-hour) into minutes of the day.
pub fn parse_hhmm(text: &str) -> Option<u32> {
    let (hours, minutes) = text.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let h: u32 = hours.parse().ok()?;
    let m: u32 = minutes.parse().ok()?;
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Whether `minute` is inside the window; the window may cross midnight.
pub fn in_window(minute: u32, start: u32, end: u32) -> bool {
    if start == end {
        false
    } else if start < end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    }
}

/// The schedule's answer for this minute and price level.
pub fn gate(schedule: &Schedule, minute: u32, level: Level) -> Gate {
    if in_window(minute, schedule.start_min, schedule.end_min) {
        match schedule.mode {
            ScheduleMode::CheapOnly if level == Level::Low => Gate::InWindow,
            ScheduleMode::CheapOnly => Gate::NotCheap,
            ScheduleMode::AvoidHigh if level == Level::High => Gate::HighPrice,
            ScheduleMode::AvoidHigh => Gate::InWindow,
            ScheduleMode::FollowSchedule => Gate::InWindow,
        }
    } else {
        match schedule.outside {
            OutsideMode::Off => Gate::OutsideOff,
            OutsideMode::Low if level == Level::Low => Gate::OutsideAllowed,
            OutsideMode::Low => Gate::OutsideNotLow,
            OutsideMode::NotHigh if level == Level::High => Gate::OutsideHigh,
            OutsideMode::NotHigh => Gate::OutsideAllowed,
        }
    }
}

/// `scheduled` mode for either charger kind: the window and price rules of
/// this minute, judged from the price slots ahead. `None` as the window means
/// the rules apply all day (the built-in gun's window is optional; the OCPP
/// charger always has one). Pure logic so both chargers decide identically.
pub fn scheduled_gate(
    window: Option<(u32, u32)>,
    mode: ScheduleMode,
    outside: OutsideMode,
    minute: u32,
    now_unix: u64,
    slots: &[PriceSlot],
) -> Gate {
    let (start_min, end_min) = window.unwrap_or((0, 24 * 60));
    // Slot length from the data (15 min = 900 s typical); fall back to 900.
    let slot_len = if slots.len() >= 2 {
        slots[1].start.saturating_sub(slots[0].start).max(60)
    } else {
        900
    };
    let cuts = cutoffs(&slots.iter().map(|s| s.eur_kwh).collect::<Vec<_>>());
    let lvl = slots
        .iter()
        .find(|s| s.start <= now_unix && now_unix < s.start + slot_len)
        .map_or(Level::Unknown, |s| level(s.eur_kwh, cuts));
    gate(
        &Schedule {
            start_min,
            end_min,
            mode,
            outside,
        },
        minute,
        lvl,
    )
}

/// Mode name to enum, for settings saved as text (the built-in gun stores its
/// settings as strings).
pub fn parse_schedule_mode(text: &str) -> Option<ScheduleMode> {
    match text.trim() {
        "cheap_only" => Some(ScheduleMode::CheapOnly),
        "avoid_high" => Some(ScheduleMode::AvoidHigh),
        "follow_schedule" => Some(ScheduleMode::FollowSchedule),
        _ => None,
    }
}

/// Outside-the-window rule name to enum.
pub fn parse_outside_mode(text: &str) -> Option<OutsideMode> {
    match text.trim() {
        "low" => Some(OutsideMode::Low),
        "not_high" => Some(OutsideMode::NotHigh),
        "off" => Some(OutsideMode::Off),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(start: u64, price: f64) -> PriceSlot {
        PriceSlot {
            start,
            local_hhmm: String::new(),
            eur_kwh: price,
            estimated: false,
        }
    }

    #[test]
    fn secs_until_wraps_to_tomorrow() {
        assert_eq!(secs_until(6 * 3600, "08:00"), Some(7200));
        assert_eq!(secs_until(9 * 3600, "08:00"), Some(86400 - 3600));
        assert_eq!(secs_until(0, "25:00"), None);
    }

    #[test]
    fn charges_in_cheapest_slots_until_target_met() {
        // 3-phase 230 V, 6 A => 4.14 kW => ~1.035 kWh / 15-min slot.
        let vpa = 690.0;
        let now = 1000u64;
        // Target 2 kWh ~ 2 slots. Cheapest two slots are at 400 and 700.
        let slots = vec![
            slot(now, 0.30),
            slot(1000 + 900, 0.20),  // 1900
            slot(1000 + 1800, 0.10), // 2800 cheapest
            slot(1000 + 2700, 0.15), // 3700 second cheapest
            slot(1000 + 3600, 0.40),
        ];
        // Deadline far away (23:00). Current slot at 0.30 > threshold(0.15) -> wait.
        let charge = cheapest_should_charge(now, 6 * 3600, "23:00", 2.0, 6, &slots, vpa);
        assert!(
            !charge,
            "current 0.30 is pricier than the 0.15 threshold -> wait"
        );
    }

    #[test]
    fn charges_when_current_slot_is_among_the_cheapest_needed() {
        let vpa = 690.0;
        let now = 1000u64;
        let slots = vec![
            slot(now, 0.05), // current, cheapest
            slot(1000 + 900, 0.30),
            slot(1000 + 1800, 0.32),
        ];
        assert!(cheapest_should_charge(
            now,
            6 * 3600,
            "23:00",
            1.0,
            6,
            &slots,
            vpa
        ));
    }

    #[test]
    fn charges_even_at_high_price_when_deadline_is_near() {
        let vpa = 690.0;
        let now = 1000u64;
        // Only 1 future slot, need 2 kWh but one slot gives ~1 kWh -> can't
        // finish -> charge now regardless of price.
        let slots = vec![slot(now, 0.9), slot(1000 + 900, 0.9)];
        assert!(cheapest_should_charge(
            now,
            21 * 3600,
            "22:00",
            5.0,
            6,
            &slots,
            vpa
        ));
    }

    #[test]
    fn no_target_charges_now() {
        let slots = vec![slot(1000, 0.5)];
        assert!(cheapest_should_charge(1000, 0, "", 0.0, 6, &slots, 690.0));
    }

    const NIGHT: (u32, u32) = (23 * 60, 6 * 60);

    fn schedule(mode: ScheduleMode, outside: OutsideMode) -> Schedule {
        Schedule {
            start_min: NIGHT.0,
            end_min: NIGHT.1,
            mode,
            outside,
        }
    }

    fn at(h: u32, m: u32) -> u32 {
        h * 60 + m
    }

    #[test]
    fn hhmm_is_checked() {
        assert_eq!(parse_hhmm("23:00"), Some(1380));
        assert_eq!(parse_hhmm("06:05"), Some(365));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("6:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("noon"), None);
    }

    #[test]
    fn window_wraps_midnight() {
        assert!(in_window(at(23, 0), NIGHT.0, NIGHT.1));
        assert!(in_window(at(0, 30), NIGHT.0, NIGHT.1));
        assert!(in_window(at(5, 59), NIGHT.0, NIGHT.1));
        assert!(!in_window(at(6, 0), NIGHT.0, NIGHT.1), "end is outside");
        assert!(!in_window(at(12, 0), NIGHT.0, NIGHT.1));
        // A window inside one day.
        assert!(in_window(at(1, 0), at(0, 30), at(2, 0)));
        assert!(!in_window(at(2, 0), at(0, 30), at(2, 0)));
        // Equal start and end: no window at all.
        assert!(!in_window(at(12, 0), at(12, 0), at(12, 0)));
    }

    #[test]
    fn cutoffs_are_the_cheapest_30_and_dearest_20_percent() {
        let prices: Vec<f64> = (1..=10).map(|v| v as f64).collect();
        let c = cutoffs(&prices).unwrap();
        assert_eq!(c.low, 3.0, "3 of 10 prices are at or below the low cut");
        assert_eq!(
            c.high, 9.0,
            "the dearest 2 of 10 are at or above the high cut"
        );
        assert_eq!(cutoffs(&[]), None);
    }

    #[test]
    fn levels_follow_the_cutoffs() {
        let c = Some(Cutoffs {
            low: 0.1,
            high: 0.3,
        });
        assert_eq!(level(0.05, c), Level::Low);
        assert_eq!(level(0.2, c), Level::Normal);
        assert_eq!(level(0.35, c), Level::High);
        assert_eq!(level(0.35, None), Level::Unknown);
        // A flat day is cheap, not dear.
        let flat = cutoffs(&[0.2, 0.2, 0.2]);
        assert_eq!(level(0.2, flat), Level::Low);
    }

    #[test]
    fn cheap_only_inside_the_window_needs_a_low_price() {
        let s = schedule(ScheduleMode::CheapOnly, OutsideMode::Off);
        assert_eq!(gate(&s, at(1, 0), Level::Low), Gate::InWindow);
        assert_eq!(gate(&s, at(1, 0), Level::Normal), Gate::NotCheap);
        assert_eq!(
            gate(&s, at(1, 0), Level::Unknown),
            Gate::NotCheap,
            "no price: no charge"
        );
    }

    #[test]
    fn avoid_high_blocks_only_high_prices_inside_the_window() {
        let s = schedule(ScheduleMode::AvoidHigh, OutsideMode::Off);
        assert_eq!(gate(&s, at(1, 0), Level::Normal), Gate::InWindow);
        assert_eq!(gate(&s, at(1, 0), Level::High), Gate::HighPrice);
        assert_eq!(gate(&s, at(1, 0), Level::Unknown), Gate::InWindow);
    }

    #[test]
    fn follow_schedule_ignores_the_price_inside_the_window() {
        let s = schedule(ScheduleMode::FollowSchedule, OutsideMode::Off);
        assert_eq!(gate(&s, at(1, 0), Level::High), Gate::InWindow);
    }

    #[test]
    fn outside_the_window_the_outside_rule_decides() {
        let day = |outside| schedule(ScheduleMode::FollowSchedule, outside);
        assert_eq!(
            gate(&day(OutsideMode::Off), at(12, 0), Level::Low),
            Gate::OutsideOff
        );
        assert_eq!(
            gate(&day(OutsideMode::Low), at(12, 0), Level::Low),
            Gate::OutsideAllowed
        );
        assert_eq!(
            gate(&day(OutsideMode::Low), at(12, 0), Level::Normal),
            Gate::OutsideNotLow
        );
        assert_eq!(
            gate(&day(OutsideMode::NotHigh), at(12, 0), Level::Normal),
            Gate::OutsideAllowed
        );
        assert_eq!(
            gate(&day(OutsideMode::NotHigh), at(12, 0), Level::High),
            Gate::OutsideHigh
        );
        assert_eq!(
            gate(&day(OutsideMode::NotHigh), at(12, 0), Level::Unknown),
            Gate::OutsideAllowed
        );
    }

    #[test]
    fn only_the_two_allowed_outcomes_allow_charging() {
        assert!(Gate::InWindow.allowed());
        assert!(Gate::OutsideAllowed.allowed());
        assert!(!Gate::NotCheap.allowed());
        assert!(!Gate::OutsideOff.allowed());
    }

    /// The same night window as `NIGHT`, slots starting at midnight local so
    /// a minute-of-day picks the slot by hour.
    fn day_slots() -> Vec<PriceSlot> {
        let day0 = 1_800_000_000u64 - (1_800_000_000u64 % 86_400);
        (0..96)
            .map(|i| slot(day0 + i * 900, if i < 48 { 0.10 } else { 0.50 }))
            .collect()
    }

    #[test]
    fn scheduled_gate_mirrors_the_window_and_price_rules() {
        let slots = day_slots();
        let day0 = slots[0].start;
        // 01:00 local (minute 60) is inside 23:00-06:00, cheap half of the day.
        let night_minute = 60u32;
        // 12:00 is outside the window, dear half of the day.
        let noon_minute = 12 * 60;
        let now_night = day0 + 60 * 60;
        let now_noon = day0 + 12 * 60 * 60;
        assert_eq!(
            scheduled_gate(
                Some(NIGHT),
                ScheduleMode::CheapOnly,
                OutsideMode::Off,
                night_minute,
                now_night,
                &slots
            ),
            Gate::InWindow
        );
        assert_eq!(
            scheduled_gate(
                Some(NIGHT),
                ScheduleMode::CheapOnly,
                OutsideMode::Off,
                noon_minute,
                now_noon,
                &slots
            ),
            Gate::OutsideOff
        );
        // Outside rule "low" still refuses the dear midday price.
        assert_eq!(
            scheduled_gate(
                Some(NIGHT),
                ScheduleMode::FollowSchedule,
                OutsideMode::Low,
                noon_minute,
                now_noon,
                &slots
            ),
            Gate::OutsideNotLow
        );
    }

    #[test]
    fn scheduled_gate_without_a_window_applies_the_rule_all_day() {
        let slots = day_slots();
        let day0 = slots[0].start;
        // Dear half of the day, minute in no explicit window: cheap_only waits.
        assert_eq!(
            scheduled_gate(
                None,
                ScheduleMode::CheapOnly,
                OutsideMode::Off,
                12 * 60,
                day0 + 12 * 60 * 60,
                &slots
            ),
            Gate::NotCheap
        );
        // Follow schedule without a window allows it whatever the price.
        assert_eq!(
            scheduled_gate(
                None,
                ScheduleMode::FollowSchedule,
                OutsideMode::Off,
                12 * 60,
                day0 + 12 * 60 * 60,
                &slots
            ),
            Gate::InWindow
        );
    }

    #[test]
    fn schedule_mode_names_round_trip() {
        assert_eq!(
            parse_schedule_mode("cheap_only"),
            Some(ScheduleMode::CheapOnly)
        );
        assert_eq!(
            parse_schedule_mode("avoid_high"),
            Some(ScheduleMode::AvoidHigh)
        );
        assert_eq!(
            parse_schedule_mode("follow_schedule"),
            Some(ScheduleMode::FollowSchedule)
        );
        assert_eq!(parse_schedule_mode("sometimes"), None);
        assert_eq!(parse_outside_mode("low"), Some(OutsideMode::Low));
        assert_eq!(parse_outside_mode("not_high"), Some(OutsideMode::NotHigh));
        assert_eq!(parse_outside_mode("off"), Some(OutsideMode::Off));
        assert_eq!(parse_outside_mode("never"), None);
    }
}
