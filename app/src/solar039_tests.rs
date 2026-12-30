// SPDX-License-Identifier: GPL-3.0-only
//! Offline integration tests. Optional private CSV is read at runtime only.
use super::*;
use crate::history::{self, learning, Sample};
use std::path::{Path, PathBuf};

struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!("solar039-{name}-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}
fn topology(mode: Option<f64>) {
    crate::acsolar::configure(&crate::config::ExternalPvConfig {
        enabled: true, host: "offline.invalid".into(), topology_confirmed: true,
        external_limit_w: 20000,
        planning: match mode { Some(1.0) => crate::config::AcPlanning::Net, Some(0.0) => crate::config::AcPlanning::Gross, _ => crate::config::AcPlanning::Off },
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
    let mut cached = crate::solar::Forecast { fetched_at: now - 5 * 86400, ..Default::default() };
    for day in (1..=4).rev() {
        for (q, (gross, pv, _)) in rows.iter().enumerate() {
            let t = now - day * 86400 + q as i64 * 900;
            cached.hours.push(t); cached.power_w.push(*pv);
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
                history::append_with_ac(dir, &s, mode.map(|m| (if gaps || assumed { -1.0 } else { pv }, m)));
            }
        }
    }
}
fn state(now: i64, rows: &[(f64, f64, bool)]) -> crate::telemetry::State {
    let mut st = crate::telemetry::State::default();
    st.battery.soc_percent = 50.0; st.battery.capacity_wh = 15000.0;
    st.load.net_w = rows[0].0 - rows[0].1;
    st.prices.next_slots = (0..96).map(|q| crate::telemetry::PriceSlot {
        start: (now + q * 900) as u64, local_hhmm: String::new(),
        eur_kwh: if q < 32 {0.1} else if q < 64 {0.4} else {0.15}, estimated: false,
    }).collect();
    st.solar.next_hours = rows.iter().enumerate().map(|(q, r)| crate::telemetry::SolarSlot {
        start: (now + q as i64 * 900) as u64, local_hhmm: String::new(), power_w: r.1,
    }).collect();
    st
}
fn policy() -> crate::config::PolicyConfig {
    let mut p = crate::config::PolicyConfig::default();
    p.enabled = true; p.mode = "optimize".into();
    p.charge_limit_w = 3000; p.discharge_limit_w = 3000;
    p.optimizer.price_extend_hours = 0;
    p.optimizer.load_margin_percent = 0.0;
    p.optimizer.sell_from_battery = true;
    p
}
fn cloud(dir: &Path, now: i64) {
    let p = dir.join("planners/emaldo"); std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("vendor_cloud_plan.json"), serde_json::json!({
        "recorded_at":now,"source":"local synthetic test","start_time":now,"gap_secs":900,"slots":vec![0;96]
    }).to_string()).unwrap();
}

#[test]
fn solar039_raw_roundtrip_total_pv_gap_and_forecast_provenance() {
    topology(Some(1.0));
    let dir = Scratch::new("raw"); let t = start() - 900;
    let mut f = crate::solar::Forecast { fetched_at: t - 3600, hours: vec![t], power_w: vec![1100.0], ..Default::default() };
    crate::solar::store_cached(&dir.0, &f);
    let raw = sample(t, -400.0, 100.0);
    history::append_with_ac(&dir.0, &raw, Some((1000.0, 1.0)));
    let r = learning::records(&dir.0).pop().unwrap();
    assert_eq!((r.sample.load, r.sample.pv), (-400.0, 100.0));
    let c = r.corrected().unwrap(); assert_eq!((c.load, c.pv), (600.0, 1100.0));
    assert_eq!(r.signed_net().unwrap().load, -500.0);
    assert_eq!(r.ac_solar.unwrap().forecast, Some((t - 3600, 1100.0)));
    let export = history::export_jsonl(&dir.0, 30);
    assert!(export.contains("ac_solar"));
    history::append_with_ac(&dir.0, &raw, Some((-1.0, 1.0)));
    let gap = learning::records(&dir.0).remove(0); assert!(gap.corrected().is_none());
    let replay = learning::replay(&dir.0);
    assert_eq!((replay[0].load, replay[0].pv), (0.0, 500.0));
    f.fetched_at = t;
    crate::solar::store_cached(&dir.0, &f);
    assert!(learning::Observation::capture(&dir.0, t, 1000.0, 1.0).forecast.is_none());
    f.fetched_at = t + 300;
    crate::solar::store_cached(&dir.0, &f);
    assert!(learning::Observation::capture(&dir.0, t, 1000.0, 1.0).forecast.is_none());
    // Calibration cannot use a later cached forecast for an opt-in gap.
    assert_eq!(crate::solarcal::learn_dir(&dir.0).samples, 0);
    let rev = history::learning_revision();
    topology(None);
    history::append_with_ac(&dir.0, &raw, None);
    assert!(history::learning_revision() > rev);
    assert!(learning::records(&dir.0)[0].ac_solar.is_none());
    let gross_dir = Scratch::new("gross-raw");
    topology(Some(0.0));
    history::append_with_ac(&gross_dir.0, &sample(t+300, 600.0, 100.0), Some((1000.0, 0.0)));
    let gross = learning::records(&gross_dir.0).pop().unwrap().corrected().unwrap();
    topology(Some(1.0));
    assert_eq!((gross.load, gross.pv), (600.0, 1100.0));
}

#[test]
fn solar039_net_gross_off_gaps_and_all_dispatch_paths() {
    let now = start();
    let rows = vec![(600.0, 1100.0, false); 96];
    let mut reference = None;
    let mut plans = std::collections::BTreeMap::new();
    for mode in [Some(1.0), Some(0.0), None] {
        let dir = Scratch::new("modes"); write_days(&dir.0, now, &rows, mode, false);
        let f = forecast(&dir.0);
        let times: Vec<_> = (0..96).map(|q| now+q*900).collect();
        let pv: Vec<_> = times.iter().map(|t| (*t,1100.0)).collect();
        if mode.is_none() {
            assert!(f.ac.is_none());
            assert!(crate::loadforecast::ac_series(Some(&f), &times, 600.0, 600.0, 1.0, &pv).is_none());
            continue;
        }
        assert!(f.learned && f.ac.as_ref().unwrap().ready.iter().all(|x|*x));
        let series = crate::loadforecast::ac_series(Some(&f), &times, 600.0, -500.0, 1.0, &pv).unwrap();
        assert!(series.0.iter().all(|(_,w)| (*w-600.0).abs()<1e-8));
        assert!(series.1.iter().all(|(_,w)| (*w-1100.0).abs()<1e-8));
        if let Some(r) = &reference { assert_eq!(r, &series); } else { reference=Some(series); }
        let cal = crate::solarcal::learn_dir(&dir.0); assert!(cal.learned); assert_eq!(cal.global,1.0);
        let mut st = state(now, &rows); st.load.net_w=if mode==Some(1.0){-500.0}else{600.0};
        let ctx = PlannerContext { history_dir:Some(dir.0.clone()), ..Default::default() };
        cloud(&dir.0, now);
        for id in ["greedy","dp","simple","patient","pendulum","emaldo"] {
            let p = preview_plan_with_inputs(&policy(), &st, id, None, None, &ctx).unwrap();
            assert_eq!(p.slots.len(),96,"{id}: {}",p.reason);
            let powers = p.slots.iter().map(|s| s.power_w).collect::<Vec<_>>();
            if let Some(first) = plans.insert(id, powers.clone()) {
                assert_eq!(first, powers, "net/gross plan mismatch for {id} on complete history");
            }
            assert_dispatch(id, &compute_plan(&policy(), &st, None, None, Some(id), &ctx).1);
        }
        // Force a real plugin failure: host fallback must use the same series.
        let fallback = preview_plan_with_inputs(&policy(), &st, "test-panic", Some(&f), Some(&cal), &ctx).unwrap();
        let quick = preview_plan_with_inputs(&policy(), &st, "greedy", Some(&f), Some(&cal), &ctx).unwrap();
        assert_dispatch("greedy-plugin", &compute_plan(&policy(), &st, Some(&f), Some(&cal), Some("test-panic"), &ctx).1);
        assert_eq!(fallback.slots.iter().map(|s|s.power_w).collect::<Vec<_>>(),quick.slots.iter().map(|s|s.power_w).collect::<Vec<_>>());
        let mut cfg=policy(); cfg.optimizer.planner="simple".into();
        let live=compute_optimized_with_load(&cfg,&st,None,None,&ctx).2;
        let preview=preview_plan_with_inputs(&cfg,&st,"simple",None,None,&ctx).unwrap();
        assert_eq!(live.slots.iter().map(|s|s.power_w).collect::<Vec<_>>(),preview.slots.iter().map(|s|s.power_w).collect::<Vec<_>>());
    }
    let dir = Scratch::new("gaps"); write_days(&dir.0, now, &rows, Some(1.0), true);
    let f=forecast(&dir.0); assert!(!f.learned); assert_eq!(crate::solarcal::learn_dir(&dir.0).samples,0);
    let (load,pv)=crate::loadforecast::ac_series(Some(&f),&[now],-500.0,-500.0,1.2,&[(now,9999.0)]).unwrap();
    assert_eq!((load[0].1,pv[0].1),(0.0,500.0));
    let before=PlanKey::new(&policy(),&state(now,&rows),now as u64,0);
    history::append_with_ac(&dir.0,&sample(now-300,-500.0,0.0),Some((-1.0,1.0)));
    let after=PlanKey::new(&policy(),&state(now,&rows),now as u64,0);
    assert!(before != after);
    let report=crate::backtest::run_dir(&dir.0,&policy());
    assert!(report.no_battery.export_kwh>0.0);
}

#[test]
fn solar039_no_future_surplus_from_cold_start() {
    topology(Some(1.0));
    let dir = Scratch::new("cold-start");
    let f = forecast(&dir.0);
    let now = start();
    let times = [now, now+900, now+12*3600, now+86400];
    let (load, pv) = crate::loadforecast::ac_series(
        Some(&f), &times, -500.0, -500.0, 1.2, &[(now, 1100.0)]
    ).unwrap();
    assert_eq!(pv, vec![(now,500.0),(times[1],0.0),(times[2],0.0),(times[3],0.0)]);
    assert!(load.iter().all(|(_,w)| *w == 0.0));
    topology(None);
}

#[test]
#[ignore = "requires explicitly supplied local comparison CSV"]
fn solar039_comparison28_history_to_six_planners() {
    let path=std::env::var("SOLAR039_COMPARISON_CSV").expect("local CSV path");
    let text=std::fs::read_to_string(path).unwrap();
    let mut rows=Vec::new(); let(mut sma,mut huawei)=(0.0,0.0);
    for l in text.lines().skip(1) {
        let c:Vec<_>=l.split(',').collect();
        let n=|i:usize|c[i].parse::<f64>().unwrap();
        sma+=n(1);huawei+=n(2);
        assert!((n(1)+n(2)-n(3)).abs()<0.02);
        assert!((n(5)-n(3)-n(4)).abs()<0.02);
        rows.push((n(5)*4.0,n(3)*4.0,c[6].eq_ignore_ascii_case("true")));
    }
    assert_eq!(rows.len(),96); assert!((sma-1553.0).abs()<0.01);assert!((huawei-2990.0).abs()<0.01);
    assert_eq!(rows.iter().filter(|r|r.2).count(),1);
    let now=start();
    for mode in [1.0,0.0] {
        let dir=Scratch::new("comparison");write_days(&dir.0,now,&rows,Some(mode),false);cloud(&dir.0,now);
        let records=learning::records(&dir.0);
        assert_eq!(records.len(),4*96*3);
        assert_eq!(records.iter().filter(|r|r.corrected().is_some()).count(),4*95*3);
        for r in &records {
            if let Some(s)=r.corrected(){
                let rawnet=if mode==1.0{r.sample.load}else{r.sample.load-r.ac_solar.as_ref().unwrap().power_w};
                assert!((s.load-s.pv-rawnet).abs()<0.001);
            }
        }
        let f=forecast(&dir.0);let cal=crate::solarcal::learn_dir(&dir.0);assert!(f.learned);assert!(cal.learned);
        let mut st=state(now,&rows);st.load.net_w=rows[0].0-if mode==1.0{rows[0].1}else{0.0};
        let ctx=PlannerContext{history_dir:Some(dir.0.clone()),..Default::default()};
        for id in ["greedy","dp","simple","patient","pendulum","emaldo"] {
            let p=preview_plan_with_inputs(&policy(),&st,id,Some(&f),Some(&cal),&ctx).unwrap();
            assert_eq!(p.slots.len(),96,"{id}: {}",p.reason);
            assert_dispatch(id, &compute_plan(&policy(), &st, Some(&f), Some(&cal), Some(id), &ctx).1);
            println!("comparison28 mode={mode} requested={id} active={} slots={} corrected_rows={} calibration_pairs={}",if id=="dp"{"dp"}else{id},p.slots.len(),4*95*3,cal.samples);
        }
    }
}

// Dispatch identity belongs to the host tuple, not the plugin's plan.reason.
fn assert_dispatch(id: &str, reason: &str) {
    let prefix = match id { "greedy" => "optimize:".to_string(), "dp" => "dp:".to_string(), "greedy-plugin" => "[greedy]".to_string(), _ => format!("[{id}]") };
    assert!(reason.starts_with(&prefix), "requested={id}, actual={reason}");
}

#[test]
fn solar039_guard_fault_injection_and_configuration_boundary() {
    let t = start() - 900;
    topology(Some(1.0));
    let base = crate::acsolar::current_config().unwrap();
    for (name, cfg, raw, power) in [
        ("unconfirmed", crate::config::ExternalPvConfig { topology_confirmed: false, ..base.clone() }, sample(t,600.0,0.0),1000.0),
        ("no-limit", crate::config::ExternalPvConfig { external_limit_w: 0, ..base.clone() }, sample(t,600.0,0.0),1000.0),
        ("excess-limit", crate::config::ExternalPvConfig { external_limit_w: 1_000_001, ..base.clone() }, sample(t,600.0,0.0),1000.0),
        ("over-limit", base.clone(), sample(t,600.0,0.0),20001.0),
        ("overlap", base.clone(), sample(t,600.0,1000.0),1010.0),
        ("impossible-net", base.clone(), sample(t,-2000.0,0.0),1000.0),
        ("wrong-gross", crate::config::ExternalPvConfig { planning: crate::config::AcPlanning::Gross, ..base.clone() }, sample(t,-100.0,0.0),1000.0),
        ("nonfinite", base.clone(), sample(t,600.0,0.0),f64::NAN),
        ("collector", base.clone(), sample(t,600.0,0.0),-2.0),
    ] {
        let d = Scratch::new(name);
        crate::acsolar::configure(&cfg);
        let mode = if cfg.planning == crate::config::AcPlanning::Gross {0.0} else {1.0};
        history::append_with_ac(&d.0,&raw,Some((power,mode)));
        let r = learning::records(&d.0).pop().unwrap();
        assert!(r.ac_solar.as_ref().unwrap().rejected.is_some(),"{name}");
        assert!(r.corrected().is_none() && r.signed_net().is_none(),"{name}");
        assert_eq!(crate::solarcal::learn_dir(&d.0).samples,0,"{name}");
        let f=forecast(&d.0);
        let (l,p)=crate::loadforecast::ac_series(Some(&f),&[t],600.0,-500.0,1.0,&[(t,10000.0)]).unwrap();
        assert_eq!((l[0].1,p[0].1),(600.0,0.0),"{name}");
        let ctx=PlannerContext{history_dir:Some(d.0.clone()),..Default::default()};
        let st=state(start(),&vec![(600.0,1000.0,false);96]);cloud(&d.0,start());
        for id in ["greedy","dp","simple","patient","pendulum","emaldo"] {
            assert_dispatch(id,&compute_plan(&policy(),&st,None,None,Some(id),&ctx).1);
            assert_eq!(preview_plan_with_inputs(&policy(),&st,id,None,None,&ctx).unwrap().slots.len(),96);
        }
    }
    topology(Some(1.0));
    let d=Scratch::new("boundary");
    history::append_with_ac(&d.0,&sample(t,600.0,0.0),Some((1000.0,1.0)));
    let previous=forecast(&d.0);
    let key=PlanKey::new(&policy(),&state(t,&vec![(600.0,1000.0,false);96]),t as u64,0);
    let changed=crate::config::ExternalPvConfig{external_limit_w:21000,..base.clone()};
    crate::acsolar::configure(&changed);
    assert!(key!=PlanKey::new(&policy(),&state(t,&vec![(600.0,1000.0,false);96]),t as u64,0));
    assert!(learning::records(&d.0)[0].corrected().is_none());
    assert!(learning::records(&d.0)[0].signed_net().is_none());
    let (_,p)=crate::loadforecast::ac_series(Some(&previous),&[t],600.0,-500.0,1.0,&[(t,9000.0)]).unwrap();assert_eq!(p[0].1,0.0);
    history::append_with_ac(&d.0,&sample(t+300,600.0,0.0),Some((1000.0,1.0)));
    assert_eq!(learning::records(&d.0).iter().filter(|r|r.corrected().is_some()).count(),1);
    topology(Some(1.0));
    history::append_with_ac(&d.0,&sample(t+600,600.0,0.0),Some((1000.0,1.0)));
    assert_eq!(learning::records(&d.0).iter().filter(|r|r.corrected().is_some()).count(),1);
    // Old pre-guard metadata is never trusted even if it is otherwise valid.
    let old=Scratch::new("old-metadata");
    history::append_with_ac(&old.0,&sample(t,600.0,0.0),Some((1000.0,1.0)));
    let p=std::fs::read_dir(&old.0).unwrap().map(|e|e.unwrap().path()).find(|p|p.extension().is_some_and(|x|x=="jsonl")).unwrap();
    let text=std::fs::read_to_string(&p).unwrap();
    let mut v:serde_json::Value=serde_json::from_str(text.trim()).unwrap();
    v["ac_solar"].as_object_mut().unwrap().remove("scope");
    std::fs::write(&p,format!("{}\n",v)).unwrap();
    assert!(learning::records(&old.0)[0].corrected().is_none());
    assert!(learning::records(&old.0)[0].signed_net().is_none());
}

#[test]
fn solar039_guard_epoch_persists_and_live_rejection_invalidates_plan() {
    let d=Scratch::new("saved-epoch");
    let store=crate::config::Store::load(&d.0.join("config.json")).unwrap();
    let mut cfg=store.get();
    cfg.external_pv=crate::config::ExternalPvConfig{enabled:true,host:"offline.invalid".into(),topology_confirmed:true,external_limit_w:20000,planning:crate::config::AcPlanning::Net,..Default::default()};
    store.save(&cfg).unwrap();
    let a=store.get().external_pv;
    assert!(!a.learning_epoch.is_empty());
    // A caller which omits/changes the private epoch cannot reset it.
    cfg.external_pv.learning_epoch=String::new();store.save(&cfg).unwrap();
    assert_eq!(store.get().external_pv.learning_epoch,a.learning_epoch);
    cfg.external_pv.external_limit_w=21000;store.save(&cfg).unwrap();
    let b=store.get().external_pv;
    assert_ne!(a.learning_epoch,b.learning_epoch);
    cfg.external_pv.external_limit_w=20000;store.save(&cfg).unwrap();
    let c=store.get().external_pv;
    assert_ne!(a.learning_epoch,c.learning_epoch);
    assert_eq!(crate::config::Store::load(&d.0.join("config.json")).unwrap().get().external_pv.learning_epoch,c.learning_epoch);
    topology(Some(1.0));
    let active=crate::acsolar::current_config().unwrap();
    let now=start();let st=state(now,&vec![(600.0,1000.0,false);96]);
    crate::acsolar::publish_checked(&active,Some(1000.0),false);
    let before=PlanKey::new(&policy(),&st,now as u64,0);
    crate::acsolar::publish_checked(&active,None,true);
    let after=PlanKey::new(&policy(),&st,now as u64,0);
    assert!(before!=after);
    let (l,p)=crate::loadforecast::ac_series(None,&[now],600.0,-500.0,1.0,&[(now,10000.0)]).unwrap();
    assert_eq!((l[0].1,p[0].1),(600.0,0.0));
    topology(None);
    assert!(crate::acsolar::snapshot().is_none());
    assert!(crate::loadforecast::ac_series(None,&[now],600.0,-500.0,1.0,&[(now,10000.0)]).is_none());
}

#[test]
fn solar039_off_replay_keeps_raw_values_and_archive() {
    topology(Some(1.0));
    let dir = Scratch::new("off-replay");
    let t = start() - 600;
    history::append_with_ac(&dir.0, &sample(t, 600.0, 0.0), Some((1000.0, 1.0)));
    assert_eq!(learning::replay(&dir.0)[0].load, 1600.0);
    topology(None);
    assert_eq!(learning::replay(&dir.0)[0].load, 600.0);
    history::append_with_ac(&dir.0, &sample(t+300, 700.0, 0.0), None);
    let rows = learning::replay(&dir.0);
    assert_eq!((rows[0].load, rows[0].pv, rows[1].load), (600.0, 0.0, 700.0));
    assert!(learning::raw_records_window(&dir.0, 2)[0].ac_solar.is_some());
}
