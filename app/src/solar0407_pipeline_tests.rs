//! End-to-end synthetic history -> learning -> shared inputs -> real planners.
use super::*;

#[test]
fn solar0407_mixed_roofs_strong_export_single_count_all_planners() {
    let _g = crate::acsolar::test_guard();
    let _cache = crate::prices::local_cache_test_guard();
    let _clock = crate::telemetry::solar0407_tests::clock(crate::telemetry::now_unix());
    let now = start();
    // Independent triangular east/west profiles, 6.96 + 9.60 kWp.
    let rows: Vec<_> = (0..96)
        .map(|q| {
            let triangle =
                |center: f64, width: f64| (1.0 - ((q as f64 - center) / width).abs()).max(0.0);
            (
                600.0,
                6960.0 * triangle(40.0, 22.0) + 9600.0 * triangle(52.0, 24.0),
                false,
            )
        })
        .collect();
    let times: Vec<_> = (0..96).map(|q| now + q * 900).collect();
    let pv: Vec<_> = times.iter().zip(&rows).map(|(t, r)| (*t, r.1)).collect();
    let mut reference = std::collections::BTreeMap::new();
    let mut strong = 0;
    for mode in [Some(1.0), Some(0.0)] {
        let dir = Scratch::new("solar0407-roofs");
        // Establish forecast provenance before observations, then replace the
        // helper's history with actual derive_load-generated samples below.
        write_days(&dir.0, now, &rows, mode, false);
        let original = history::learning::records(&dir.0);
        let derived_dir = Scratch::new("solar0407-derived");
        // Copy only the already-generated forecast caches; no external I/O.
        for entry in std::fs::read_dir(&dir.0).unwrap().flatten() {
            if entry.path().extension().is_some_and(|x| x == "json") {
                std::fs::copy(entry.path(), derived_dir.0.join(entry.file_name())).unwrap();
            }
        }
        for record in original {
            let external = record.ac_solar.unwrap().power_w;
            let mut s = record.sample;
            if mode == Some(1.0) {
                let wall = crate::telemetry::now_unix();
                let bat = match (s.t / 300).rem_euclid(3) {
                    0 => -3000.0,
                    1 => 0.0,
                    _ => 3000.0,
                };
                let mut st = crate::telemetry::State::default();
                st.load.net_w = 600.0;
                st.load.derived = true;
                st.grid.net_w = 600.0 - external + bat;
                st.grid.updated_at = wall;
                st.battery.power_w = bat;
                st.battery.modules = 1;
                st.can.enabled = true;
                st.can.active_poll = true;
                st.can.expected_seats = vec![(1, 1)];
                st.can.batteries = vec![crate::telemetry::CanBattery {
                    cabinet: 1,
                    position: 1,
                    last_seen: wall,
                    ..Default::default()
                }];
                let c = crate::acsolar::current_config().unwrap();
                crate::acsolar::publish_checked(&c, Some(external), false);
                crate::telemetry::derive_load(&mut st);
                assert!((st.load.net_w - (600.0 - external)).abs() < 1e-8);
                if st.load.net_w < -2000.0 {
                    strong += 1;
                }
                s.load = st.load.net_w;
            }
            history::append_with_ac(&derived_dir.0, &s, Some((external, mode.unwrap())));
        }
        let records = history::learning::records(&derived_dir.0);
        assert_eq!(records.len(), 1152);
        for r in &records {
            assert!((r.corrected().unwrap().load - 600.0).abs() < 1e-8);
        }
        let f = forecast(&derived_dir.0);
        assert!(f.learned && f.ac.as_ref().unwrap().ready.iter().all(|x| *x));
        let (load, solar) = crate::loadforecast::ac_series(
            Some(&f),
            &times,
            rows[0].0,
            rows[0].0 - rows[0].1,
            1.0,
            &pv,
        )
        .unwrap();
        for q in 0..96 {
            assert!((load[q].1 - 600.0).abs() < 1e-8);
            assert!((solar[q].1 - rows[q].1).abs() < 1e-8);
            assert!((load[q].1 - solar[q].1 - (600.0 - rows[q].1)).abs() < 1e-8);
        }
        let cal = crate::solarcal::learn_dir(&derived_dir.0);
        let mut st = state(now, &rows);
        st.load.net_w = if mode == Some(1.0) {
            600.0 - rows[0].1
        } else {
            600.0
        };
        let ctx = PlannerContext {
            history_dir: Some(derived_dir.0.clone()),
            ..Default::default()
        };
        for id in test_planners() {
            let plan =
                preview_plan_with_inputs(&policy(), &st, id, Some(&f), Some(&cal), &ctx).unwrap();
            assert_plan_shape(id, &plan.slots);
            let powers: Vec<_> = plan.slots.iter().map(|s| s.power_w).collect();
            if let Some(net) = reference.insert(id, powers.clone()) {
                assert_eq!(net, powers, "{id}: net/gross mismatch");
            }
            assert_dispatch(
                id,
                &compute_plan(&policy(), &st, Some(&f), Some(&cal), Some(id), &ctx).1,
            );
        }
    }
    assert!(strong > 0);
    println!("solar0407 actual telemetry through {strong} strong-export history rows; net/gross parity across {} planners",test_planners().len());
}
