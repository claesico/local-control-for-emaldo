// SPDX-License-Identifier: GPL-3.0-only
//! Offline integration tests. Optional private CSV is read at runtime only.
use super::*;
use crate::history::{self, learning, Sample};
use std::path::{Path, PathBuf};

#[path = "solar0407_pipeline_tests.rs"]
mod solar0407_pipeline_tests;

struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "solar039-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn topology(mode: Option<f64>) {
    crate::acsolar::configure(&crate::config::ExternalPvConfig {
        enabled: true,
        host: "offline.invalid".into(),
        topology_confirmed: true,
        external_limit_w: 20000,
        planning: match mode {
            Some(1.0) => crate::config::AcPlanning::Net,
            Some(0.0) => crate::config::AcPlanning::Gross,
            _ => crate::config::AcPlanning::Off,
        },
        ..Default::default()
    });
}
fn sample(t: i64, load: f64, pv: f64) -> Sample {
    serde_json::from_value(serde_json::json!({"t":t,"soc":50.0,"bat":0.0,"grid":load-pv,"pv":pv,"load":load,"price":0.2})).unwrap()
}
fn start() -> i64 {
    let n = crate::telemetry::now_unix() as i64;
    n - n.rem_euclid(900)
}
fn forecast(dir: &Path) -> crate::loadforecast::LoadForecast {
    crate::loadforecast::from_dir_with(dir, &Default::default())
}
fn write_days(dir: &Path, now: i64, rows: &[(f64, f64, bool)], mode: Option<f64>, gaps: bool) {
    topology(mode);
    let mut cached = crate::solar::Forecast {
        fetched_at: now - 5 * 86400,
        ..Default::default()
    };
    for day in (1..=4).rev() {
        for (q, (gross, pv, _)) in rows.iter().enumerate() {
            let t = now - day * 86400 + q as i64 * 900;
            cached.hours.push(t);
            cached.power_w.push(*pv);
            let _ = gross;
        }
    }
    crate::solar::store_cached(dir, &cached);
    for day in (1..=4).rev() {
        for (q, &(gross, pv, assumed)) in rows.iter().enumerate() {
            for sub in 0..3 {
                let t = now - day * 86400 + q as i64 * 900 + sub * 300;
                let load = gross - if mode == Some(1.0) { pv } else { 0.0 };
                let s = sample(t, load, 0.0);
                history::append_with_ac(
                    dir,
                    &s,
                    mode.map(|m| (if gaps || assumed { -1.0 } else { pv }, m)),
                );
            }
        }
    }
}
fn local_midnight(ts: i64, add_days: i32) -> i64 {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_mday += add_days;
        tm.tm_hour = 0;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm) as i64
    }
}
fn state(now: i64, rows: &[(f64, f64, bool)]) -> crate::telemetry::State {
    let mut st = crate::telemetry::State::default();
    st.battery.soc_percent = 50.0;
    st.battery.capacity_wh = 15000.0;
    st.load.net_w = rows[0].0 - rows[0].1;
    // Cover yesterday midnight through local midnight day+2 so local
    // reference-mean windows (yesterday 13:30 onward) and both local two-day
    // planners (phone/vendor) find every slot they need in input.prices.
    let m_today = local_midnight(now, -1);
    let m_day2 = local_midnight(now, 2);
    let n_price_slots = ((m_day2 - m_today) / 900) as usize;
    let prices = [0.1, 0.12, 0.15, 0.18, 0.25, 0.3, 0.2, 0.15];
    st.prices.next_slots = (0..n_price_slots)
        .map(|q| crate::telemetry::PriceSlot {
            start: (m_today + q as i64 * 900) as u64,
            local_hhmm: String::new(),
            eur_kwh: prices[q % prices.len()],
            estimated: false,
        })
        .collect();
    st.solar.next_hours = rows
        .iter()
        .enumerate()
        .map(|(q, r)| crate::telemetry::SolarSlot {
            start: (now + q as i64 * 900) as u64,
            local_hhmm: String::new(),
            power_w: r.1,
        })
        .collect();
    st
}
fn policy() -> crate::config::PolicyConfig {
    crate::config::PolicyConfig {
        enabled: true,
        mode: "optimize".into(),
        charge_limit_w: 3000,
        discharge_limit_w: 3000,
        optimizer: crate::config::OptimizerConfig {
            price_extend_hours: 0,
            load_margin_percent: 0.0,
            sell_from_battery: true,
            ..Default::default()
        },
        ..Default::default()
    }
}
// Current registry built-ins (the retired "emaldo" cloud-table id is now a
// hidden alias for "phone" on main). Pendulum is feature-gated.
fn test_planners() -> Vec<&'static str> {
    let base = ["greedy", "dp", "simple", "patient", "phone", "vendor"];
    #[cfg(feature = "pendulum")]
    {
        base.into_iter()
            .chain(std::iter::once("pendulum"))
            .collect()
    }
    #[cfg(not(feature = "pendulum"))]
    {
        base.to_vec()
    }
}
fn assert_plan_shape(id: &str, slots: &[crate::optimizer::PlanSlot]) {
    assert!(slots.len() >= 48, "{id}: too few slots {}", slots.len());
    assert!(
        slots.windows(2).all(|w| w[0].start < w[1].start),
        "{id}: unordered slots"
    );
}

#[test]
fn solar039_raw_roundtrip_total_pv_gap_and_forecast_provenance() {
    let _guard = crate::acsolar::test_guard();
    topology(Some(1.0));
    let dir = Scratch::new("raw");
    let t = start() - 900;
    let mut f = crate::solar::Forecast {
        fetched_at: t - 3600,
        hours: vec![t],
        power_w: vec![1100.0],
        ..Default::default()
    };
    crate::solar::store_cached(&dir.0, &f);
    let raw = sample(t, -400.0, 100.0);
    history::append_with_ac(&dir.0, &raw, Some((1000.0, 1.0)));
    let r = learning::records(&dir.0).pop().unwrap();
    assert_eq!((r.sample.load, r.sample.pv), (-400.0, 100.0));
    let c = r.corrected().unwrap();
    assert_eq!((c.load, c.pv), (600.0, 1100.0));
    assert_eq!(r.signed_net().unwrap().load, -500.0);
    assert_eq!(r.ac_solar.unwrap().forecast, Some((t - 3600, 1100.0)));
    let export = history::export_jsonl(&dir.0, 30);
    assert!(export.contains("ac_solar"));
    history::append_with_ac(&dir.0, &raw, Some((-1.0, 1.0)));
    let gap = learning::records(&dir.0).remove(0);
    assert!(gap.corrected().is_none());
    let replay = learning::replay(&dir.0);
    assert_eq!((replay[0].load, replay[0].pv), (0.0, 500.0));
    f.fetched_at = t;
    crate::solar::store_cached(&dir.0, &f);
    assert!(learning::Observation::capture(&dir.0, t, 1000.0, 1.0)
        .forecast
        .is_none());
    f.fetched_at = t + 300;
    crate::solar::store_cached(&dir.0, &f);
    assert!(learning::Observation::capture(&dir.0, t, 1000.0, 1.0)
        .forecast
        .is_none());
    // Calibration cannot use a later cached forecast for an opt-in gap.
    assert_eq!(crate::solarcal::learn_dir(&dir.0).samples, 0);
    let rev = history::learning_revision();
    topology(None);
    history::append_with_ac(&dir.0, &raw, None);
    assert!(history::learning_revision() > rev);
    assert!(learning::records(&dir.0)[0].ac_solar.is_none());
    let gross_dir = Scratch::new("gross-raw");
    topology(Some(0.0));
    history::append_with_ac(
        &gross_dir.0,
        &sample(t + 300, 600.0, 100.0),
        Some((1000.0, 0.0)),
    );
    let gross = learning::records(&gross_dir.0)
        .pop()
        .unwrap()
        .corrected()
        .unwrap();
    topology(Some(1.0));
    assert_eq!((gross.load, gross.pv), (600.0, 1100.0));
}

#[test]
fn solar039_net_gross_off_gaps_and_all_dispatch_paths() {
    let _guard = crate::acsolar::test_guard();
    let _cache_guard = crate::prices::local_cache_test_guard();
    let now = start();
    let rows = vec![(600.0, 1100.0, false); 96];
    let mut reference = None;
    let mut plans = std::collections::BTreeMap::new();
    for mode in [Some(1.0), Some(0.0), None] {
        let dir = Scratch::new("modes");
        write_days(&dir.0, now, &rows, mode, false);
        let f = forecast(&dir.0);
        let times: Vec<_> = (0..96).map(|q| now + q * 900).collect();
        let pv: Vec<_> = times.iter().map(|t| (*t, 1100.0)).collect();
        if mode.is_none() {
            assert!(f.ac.is_none());
            assert!(
                crate::loadforecast::ac_series(Some(&f), &times, 600.0, 600.0, 1.0, &pv).is_none()
            );
            continue;
        }
        assert!(f.learned && f.ac.as_ref().unwrap().ready.iter().all(|x| *x));
        let series =
            crate::loadforecast::ac_series(Some(&f), &times, 600.0, -500.0, 1.0, &pv).unwrap();
        assert!(series.0.iter().all(|(_, w)| (*w - 600.0).abs() < 1e-8));
        assert!(series.1.iter().all(|(_, w)| (*w - 1100.0).abs() < 1e-8));
        if let Some(r) = &reference {
            assert_eq!(r, &series);
        } else {
            reference = Some(series);
        }
        let cal = crate::solarcal::learn_dir(&dir.0);
        assert!(cal.learned);
        assert_eq!(cal.global, 1.0);
        let mut st = state(now, &rows);
        st.load.net_w = if mode == Some(1.0) { -500.0 } else { 600.0 };
        let ctx = PlannerContext {
            history_dir: Some(dir.0.clone()),
            ..Default::default()
        };
        for id in test_planners() {
            let p =
                preview_plan_with_inputs(&policy(), &st, id, Some(&f), Some(&cal), &ctx).unwrap();
            assert_plan_shape(id, &p.slots);
            let powers = p.slots.iter().map(|s| s.power_w).collect::<Vec<_>>();
            if let Some(first) = plans.insert(id, powers.clone()) {
                assert_eq!(
                    first, powers,
                    "net/gross plan mismatch for {id} on complete history"
                );
            }
            assert_dispatch(
                id,
                &compute_plan(&policy(), &st, Some(&f), Some(&cal), Some(id), &ctx).1,
            );
        }
        // Force a real plugin failure: host fallback must use the same series.
        let fallback =
            preview_plan_with_inputs(&policy(), &st, "test-panic", Some(&f), Some(&cal), &ctx)
                .unwrap();
        let quick =
            preview_plan_with_inputs(&policy(), &st, "greedy", Some(&f), Some(&cal), &ctx).unwrap();
        assert_dispatch(
            "greedy-plugin",
            &compute_plan(
                &policy(),
                &st,
                Some(&f),
                Some(&cal),
                Some("test-panic"),
                &ctx,
            )
            .1,
        );
        assert_eq!(
            fallback.slots.iter().map(|s| s.power_w).collect::<Vec<_>>(),
            quick.slots.iter().map(|s| s.power_w).collect::<Vec<_>>()
        );
        let mut cfg = policy();
        cfg.optimizer.planner = "simple".into();
        let live = compute_optimized_with_load(&cfg, &st, Some(&f), Some(&cal), &ctx).2;
        let preview =
            preview_plan_with_inputs(&cfg, &st, "simple", Some(&f), Some(&cal), &ctx).unwrap();
        assert_eq!(
            live.slots.iter().map(|s| s.power_w).collect::<Vec<_>>(),
            preview.slots.iter().map(|s| s.power_w).collect::<Vec<_>>()
        );
    }
    let dir = Scratch::new("gaps");
    write_days(&dir.0, now, &rows, Some(1.0), true);
    let f = forecast(&dir.0);
    assert!(!f.learned);
    assert_eq!(crate::solarcal::learn_dir(&dir.0).samples, 0);
    let (load, pv) =
        crate::loadforecast::ac_series(Some(&f), &[now], -500.0, -500.0, 1.2, &[(now, 9999.0)])
            .unwrap();
    assert_eq!((load[0].1, pv[0].1), (0.0, 500.0));
    let before = PlanKey::new(&policy(), &state(now, &rows), now as u64, 0);
    history::append_with_ac(&dir.0, &sample(now - 300, -500.0, 0.0), Some((-1.0, 1.0)));
    let after = PlanKey::new(&policy(), &state(now, &rows), now as u64, 0);
    assert!(before != after);
    let report = crate::backtest::run_dir(&dir.0, &policy());
    assert!(report.no_battery.export_kwh > 0.0);
}

#[test]
fn solar039_no_future_surplus_from_cold_start() {
    let _guard = crate::acsolar::test_guard();
    topology(Some(1.0));
    let dir = Scratch::new("cold-start");
    let f = forecast(&dir.0);
    let now = start();
    let times = [now, now + 900, now + 12 * 3600, now + 86400];
    let (load, pv) =
        crate::loadforecast::ac_series(Some(&f), &times, -500.0, -500.0, 1.2, &[(now, 1100.0)])
            .unwrap();
    assert_eq!(
        pv,
        vec![
            (now, 500.0),
            (times[1], 0.0),
            (times[2], 0.0),
            (times[3], 0.0)
        ]
    );
    assert!(load.iter().all(|(_, w)| *w == 0.0));
    topology(None);
}

#[test]
#[ignore = "requires explicitly supplied local comparison CSV"]
fn solar039_comparison28_history_to_all_planners() {
    let _guard = crate::acsolar::test_guard();
    let _cache_guard = crate::prices::local_cache_test_guard();
    let path = std::env::var("SOLAR039_COMPARISON_CSV").expect("local CSV path");
    let text = std::fs::read_to_string(path).unwrap();
    let mut rows = Vec::new();
    let (mut sma, mut huawei) = (0.0, 0.0);
    for l in text.lines().skip(1) {
        let c: Vec<_> = l.split(',').collect();
        let n = |i: usize| c[i].parse::<f64>().unwrap();
        sma += n(1);
        huawei += n(2);
        assert!((n(1) + n(2) - n(3)).abs() < 0.02);
        assert!((n(5) - n(3) - n(4)).abs() < 0.02);
        rows.push((n(5) * 4.0, n(3) * 4.0, c[6].eq_ignore_ascii_case("true")));
    }
    assert_eq!(rows.len(), 96);
    assert!((sma - 1553.0).abs() < 0.01);
    assert!((huawei - 2990.0).abs() < 0.01);
    assert_eq!(rows.iter().filter(|r| r.2).count(), 1);
    let now = start();
    for mode in [1.0, 0.0] {
        let dir = Scratch::new("comparison");
        write_days(&dir.0, now, &rows, Some(mode), false);
        let records = learning::records(&dir.0);
        assert_eq!(records.len(), 4 * 96 * 3);
        assert_eq!(
            records.iter().filter(|r| r.corrected().is_some()).count(),
            4 * 95 * 3
        );
        for r in &records {
            if let Some(s) = r.corrected() {
                let rawnet = if mode == 1.0 {
                    r.sample.load
                } else {
                    r.sample.load - r.ac_solar.as_ref().unwrap().power_w
                };
                assert!((s.load - s.pv - rawnet).abs() < 0.001);
            }
        }
        let f = forecast(&dir.0);
        let cal = crate::solarcal::learn_dir(&dir.0);
        assert!(f.learned);
        assert!(cal.learned);
        let mut st = state(now, &rows);
        st.load.net_w = rows[0].0 - if mode == 1.0 { rows[0].1 } else { 0.0 };
        let ctx = PlannerContext {
            history_dir: Some(dir.0.clone()),
            ..Default::default()
        };
        for id in test_planners() {
            let p =
                preview_plan_with_inputs(&policy(), &st, id, Some(&f), Some(&cal), &ctx).unwrap();
            assert_plan_shape(id, &p.slots);
            assert_dispatch(
                id,
                &compute_plan(&policy(), &st, Some(&f), Some(&cal), Some(id), &ctx).1,
            );
            println!("comparison28 mode={mode} requested={id} active={id} slots={} corrected_rows={} calibration_pairs={}", p.slots.len(), 4*95*3, cal.samples);
        }
    }
}

// Dispatch identity belongs to the host tuple, not the plugin's plan.reason.
fn assert_dispatch(id: &str, reason: &str) {
    let prefix = match id {
        "greedy" => "optimize:".to_string(),
        "dp" => "dp:".to_string(),
        "greedy-plugin" => "[greedy]".to_string(),
        _ => format!("[{id}]"),
    };
    assert!(
        reason.starts_with(&prefix),
        "requested={id}, actual={reason}"
    );
}

#[test]
fn solar039_guard_fault_injection_and_configuration_boundary() {
    let _guard = crate::acsolar::test_guard();
    let _cache_guard = crate::prices::local_cache_test_guard();
    let t = start() - 900;
    topology(Some(1.0));
    let base = crate::acsolar::current_config().unwrap();
    for (name, cfg, raw, power) in [
        (
            "unconfirmed",
            crate::config::ExternalPvConfig {
                topology_confirmed: false,
                ..base.clone()
            },
            sample(t, 600.0, 0.0),
            1000.0,
        ),
        (
            "no-limit",
            crate::config::ExternalPvConfig {
                external_limit_w: 0,
                ..base.clone()
            },
            sample(t, 600.0, 0.0),
            1000.0,
        ),
        (
            "excess-limit",
            crate::config::ExternalPvConfig {
                external_limit_w: 1_000_001,
                ..base.clone()
            },
            sample(t, 600.0, 0.0),
            1000.0,
        ),
        ("over-limit", base.clone(), sample(t, 600.0, 0.0), 20001.0),
        ("overlap", base.clone(), sample(t, 600.0, 1000.0), 1010.0),
        (
            "impossible-net",
            base.clone(),
            sample(t, -2000.0, 0.0),
            1000.0,
        ),
        (
            "wrong-gross",
            crate::config::ExternalPvConfig {
                planning: crate::config::AcPlanning::Gross,
                ..base.clone()
            },
            sample(t, -100.0, 0.0),
            1000.0,
        ),
        ("nonfinite", base.clone(), sample(t, 600.0, 0.0), f64::NAN),
        ("collector", base.clone(), sample(t, 600.0, 0.0), -2.0),
    ] {
        let d = Scratch::new(name);
        crate::acsolar::configure(&cfg);
        let mode = if cfg.planning == crate::config::AcPlanning::Gross {
            0.0
        } else {
            1.0
        };
        history::append_with_ac(&d.0, &raw, Some((power, mode)));
        let r = learning::records(&d.0).pop().unwrap();
        assert!(r.ac_solar.as_ref().unwrap().rejected.is_some(), "{name}");
        assert!(
            r.corrected().is_none() && r.signed_net().is_none(),
            "{name}"
        );
        let cal = crate::solarcal::learn_dir(&d.0);
        assert_eq!(cal.samples, 0, "{name}");
        let f = forecast(&d.0);
        let (l, p) =
            crate::loadforecast::ac_series(Some(&f), &[t], 600.0, -500.0, 1.0, &[(t, 10000.0)])
                .unwrap();
        assert_eq!((l[0].1, p[0].1), (600.0, 0.0), "{name}");
        let ctx = PlannerContext {
            history_dir: Some(d.0.clone()),
            ..Default::default()
        };
        let st = state(start(), &vec![(600.0, 1000.0, false); 96]);
        for id in test_planners() {
            assert_dispatch(
                id,
                &compute_plan(&policy(), &st, Some(&f), Some(&cal), Some(id), &ctx).1,
            );
            let plan =
                preview_plan_with_inputs(&policy(), &st, id, Some(&f), Some(&cal), &ctx).unwrap();
            assert_plan_shape(id, &plan.slots);
        }
    }
    topology(Some(1.0));
    let d = Scratch::new("boundary");
    history::append_with_ac(&d.0, &sample(t, 600.0, 0.0), Some((1000.0, 1.0)));
    let previous = forecast(&d.0);
    let key = PlanKey::new(
        &policy(),
        &state(t, &vec![(600.0, 1000.0, false); 96]),
        t as u64,
        0,
    );
    let changed = crate::config::ExternalPvConfig {
        external_limit_w: 21000,
        ..base.clone()
    };
    crate::acsolar::configure(&changed);
    assert!(
        key != PlanKey::new(
            &policy(),
            &state(t, &vec![(600.0, 1000.0, false); 96]),
            t as u64,
            0
        )
    );
    assert!(learning::records(&d.0)[0].corrected().is_none());
    assert!(learning::records(&d.0)[0].signed_net().is_none());
    let (_, p) =
        crate::loadforecast::ac_series(Some(&previous), &[t], 600.0, -500.0, 1.0, &[(t, 9000.0)])
            .unwrap();
    assert_eq!(p[0].1, 0.0);
    history::append_with_ac(&d.0, &sample(t + 300, 600.0, 0.0), Some((1000.0, 1.0)));
    assert_eq!(
        learning::records(&d.0)
            .iter()
            .filter(|r| r.corrected().is_some())
            .count(),
        1
    );
    topology(Some(1.0));
    history::append_with_ac(&d.0, &sample(t + 600, 600.0, 0.0), Some((1000.0, 1.0)));
    assert_eq!(
        learning::records(&d.0)
            .iter()
            .filter(|r| r.corrected().is_some())
            .count(),
        1
    );
    // Old pre-guard metadata is never trusted even if it is otherwise valid.
    let old = Scratch::new("old-metadata");
    history::append_with_ac(&old.0, &sample(t, 600.0, 0.0), Some((1000.0, 1.0)));
    let p = std::fs::read_dir(&old.0)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .unwrap();
    let text = std::fs::read_to_string(&p).unwrap();
    let mut v: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    v["ac_solar"].as_object_mut().unwrap().remove("scope");
    std::fs::write(&p, format!("{}\n", v)).unwrap();
    assert!(learning::records(&old.0)[0].corrected().is_none());
    assert!(learning::records(&old.0)[0].signed_net().is_none());
}

#[test]
fn solar039_guard_epoch_persists_and_live_rejection_invalidates_plan() {
    let _guard = crate::acsolar::test_guard();
    let d = Scratch::new("saved-epoch");
    let store = crate::config::Store::load(&d.0.join("config.json")).unwrap();
    let mut cfg = store.get();
    cfg.external_pv = crate::config::ExternalPvConfig {
        enabled: true,
        host: "offline.invalid".into(),
        topology_confirmed: true,
        external_limit_w: 20000,
        planning: crate::config::AcPlanning::Net,
        ..Default::default()
    };
    store.save(&cfg).unwrap();
    let a = store.get().external_pv;
    assert!(!a.learning_epoch.is_empty());
    // A caller which omits/changes the private epoch cannot reset it.
    cfg.external_pv.learning_epoch = String::new();
    store.save(&cfg).unwrap();
    assert_eq!(store.get().external_pv.learning_epoch, a.learning_epoch);
    cfg.external_pv.external_limit_w = 21000;
    store.save(&cfg).unwrap();
    let b = store.get().external_pv;
    assert_ne!(a.learning_epoch, b.learning_epoch);
    cfg.external_pv.external_limit_w = 20000;
    store.save(&cfg).unwrap();
    let c = store.get().external_pv;
    assert_ne!(a.learning_epoch, c.learning_epoch);
    assert_eq!(
        crate::config::Store::load(&d.0.join("config.json"))
            .unwrap()
            .get()
            .external_pv
            .learning_epoch,
        c.learning_epoch
    );
    topology(Some(1.0));
    let active = crate::acsolar::current_config().unwrap();
    let now = start();
    let f_ac = forecast(&d.0);
    assert!(f_ac.ac.is_some());
    let st = state(now, &vec![(600.0, 1000.0, false); 96]);
    crate::acsolar::publish_checked(&active, Some(1000.0), false);
    let before = PlanKey::new(&policy(), &st, now as u64, 0);
    crate::acsolar::publish_checked(&active, None, true);
    let after = PlanKey::new(&policy(), &st, now as u64, 0);
    assert!(before != after);
    let (l, p) =
        crate::loadforecast::ac_series(Some(&f_ac), &[now], 600.0, -500.0, 1.0, &[(now, 10000.0)])
            .unwrap();
    assert_eq!((l[0].1, p[0].1), (600.0, 0.0));
    topology(None);
    assert!(crate::acsolar::snapshot().is_none());
    assert!(
        crate::loadforecast::ac_series(None, &[now], 600.0, -500.0, 1.0, &[(now, 10000.0)])
            .is_none()
    );
}

#[test]
fn solar039_off_replay_keeps_raw_values_and_archive() {
    let _guard = crate::acsolar::test_guard();
    topology(Some(1.0));
    let dir = Scratch::new("off-replay");
    let t = start() - 600;
    history::append_with_ac(&dir.0, &sample(t, 600.0, 0.0), Some((1000.0, 1.0)));
    assert_eq!(learning::replay(&dir.0)[0].load, 1600.0);
    topology(None);
    assert_eq!(learning::replay(&dir.0)[0].load, 600.0);
    history::append_with_ac(&dir.0, &sample(t + 300, 700.0, 0.0), None);
    let rows = learning::replay(&dir.0);
    assert_eq!(
        (rows[0].load, rows[0].pv, rows[1].load),
        (600.0, 0.0, 700.0)
    );
    assert!(learning::raw_records_window(&dir.0, 2)[0]
        .ac_solar
        .is_some());
}

#[test]
fn solar039_replay_keeps_legacy_and_rejected_rows_and_plays_offline_staged_rows() {
    let _guard = crate::acsolar::test_guard();
    topology(Some(1.0));
    let dir = Scratch::new("replay-legacy");
    let t0 = start() - 3 * 900;
    history::append(&dir.0, &sample(t0, 450.0, 120.0));
    history::append_with_ac(&dir.0, &sample(t0 + 900, 500.0, 100.0), Some((200.0, 1.0)));
    history::append_with_ac(
        &dir.0,
        &sample(t0 + 1800, 800.0, 50.0),
        Some((50_000.0, 1.0)),
    );

    let rows = learning::replay(&dir.0);
    assert_eq!(rows.len(), 3, "replay must not drop legacy/rejected rows");
    assert_eq!(
        rows.iter().map(|s| s.t).collect::<Vec<_>>(),
        vec![t0, t0 + 900, t0 + 1800]
    );
    assert_eq!((rows[0].load, rows[0].pv), (450.0, 120.0));
    assert_eq!((rows[1].load, rows[1].pv), (700.0, 300.0));
    assert_eq!((rows[2].load, rows[2].pv), (800.0, 50.0));
    assert_eq!(planner_history(&dir.0).len(), 3);

    // Staged offline rows (the exact shape written by scripts/ac_history.py:
    // power_w, add_back, offline_only and no live scope) must replay offline
    // but never train or correct through the live learner path.
    topology(None);
    let staged = Scratch::new("staged-offline");
    let t1 = start() - 2 * 900;
    history::append(&staged.0, &sample(t1, -200.0, 100.0));
    history::append(&staged.0, &sample(t1 + 300, -100.0, 100.0));
    let mut files: Vec<_> = std::fs::read_dir(&staged.0)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    assert_eq!(files.len(), 1);
    let p = files.pop().unwrap();
    let mut out = String::new();
    for line in std::fs::read_to_string(&p).unwrap().lines() {
        let mut v: serde_json::Value = serde_json::from_str(line).unwrap();
        let power = if v["t"].as_i64().unwrap() == t1 {
            600.0
        } else {
            500.0
        };
        v["ac_solar"] = serde_json::json!({
            "power_w": power,
            "add_back": 1,
            "offline_only": true
        });
        out.push_str(&format!("{v}\n"));
    }
    std::fs::write(&p, out).unwrap();

    topology(Some(1.0));
    let recs = learning::records(&staged.0);
    assert_eq!(recs.len(), 2);
    assert!(recs
        .iter()
        .all(|r| r.corrected().is_none() && r.signed_net().is_none()));
    assert!(!forecast(&staged.0).learned);
    assert_eq!(crate::solarcal::learn_dir(&staged.0).samples, 0);

    let replayed = learning::replay(&staged.0);
    assert_eq!(replayed.len(), 2);
    assert_eq!((replayed[0].load, replayed[0].pv), (400.0, 700.0));
    assert_eq!((replayed[1].load, replayed[1].pv), (400.0, 600.0));
    // Both rows fall in one 15-minute quarter, which backtest simulates.
    assert_eq!(
        crate::backtest::run_dir(&staged.0, &policy())
            .no_battery
            .slots,
        1
    );
}

#[test]
fn solar039_compute_plan_none_forecast_is_not_auto_loaded_from_disk() {
    let _guard = crate::acsolar::test_guard();
    let _ = crate::planners::take_recorded_plugin_input();
    topology(None);
    let now = start();
    let rows = vec![(5000.0, 0.0, false); 96];
    let dir = Scratch::new("no-autoload");
    // Four full weeks give >= 4 samples in every (dow, quarter) bucket
    // (MIN_BUCKET = 4); write directly to avoid per-row file rewrites.
    let mut lines = String::new();
    for day in 1..=28 {
        for q in 0..96 {
            let t = now - day * 86_400 + q * 900;
            lines.push_str(&format!(
                "{}\n",
                serde_json::to_string(&sample(t, 5000.0, 0.0)).unwrap()
            ));
        }
    }
    std::fs::write(dir.0.join("history.jsonl"), lines).unwrap();
    let f = forecast(&dir.0);
    let cal = crate::solarcal::learn_dir(&dir.0);
    assert!(f.learned && f.at(now) > 3000.0);

    let mut st = state(now, &rows);
    st.load.net_w = 100.0;
    let ctx = PlannerContext {
        history_dir: Some(dir.0.clone()),
        ..Default::default()
    };
    preview_plan_with_inputs(&policy(), &st, "test-recorder", None, None, &ctx).unwrap();
    let rec = crate::planners::take_recorded_plugin_input().unwrap();
    assert!(
        rec.load.is_empty(),
        "None forecast must not load disk history"
    );
    assert!(
        (rec.load_now_w - 100.0).abs() < 1.0,
        "load_now_w {}",
        rec.load_now_w
    );

    preview_plan_with_inputs(&policy(), &st, "test-recorder", Some(&f), Some(&cal), &ctx).unwrap();
    let rec = crate::planners::take_recorded_plugin_input().unwrap();
    assert!(
        !rec.load.is_empty(),
        "explicit forecast must supply load series"
    );
    topology(None);
}
