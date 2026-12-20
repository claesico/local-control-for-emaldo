// SPDX-License-Identifier: GPL-3.0-only
//
// Append-only local settlement log (`gridrewards_settlement.jsonl`, 0600)
// and CSV export. Every balancing task is settled exactly once when it
// finishes or is aborted, independently of the 7-day task-list pruning.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::gridrewards::config::PricingConfig;
use crate::gridrewards::types::{FcrKind, Task};

const FILE_NAME: &str = "gridrewards_settlement.jsonl";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SettlementRecord {
    pub task_id: String,
    pub kind: String,
    pub start_unix: i64,
    pub end_unix: i64,
    pub completed_unix: i64,
    pub aborted: bool,
    pub max_power_w: i32,
    /// Net measured battery energy during activation, Wh (+ = charged).
    pub measured_wh: f64,
    /// Net commanded balancing energy during activation, Wh (+ = charged).
    pub commanded_wh: f64,
    /// Gross |energy| throughput during activation, Wh.
    pub throughput_wh: f64,
    pub activated_secs: f64,
    pub availability_percent: Option<f64>,
    pub capacity_revenue_eur: f64,
    pub energy_revenue_eur: f64,
    pub gross_revenue_eur: f64,
    pub wear_cost_eur: f64,
    pub net_revenue_eur: f64,
}

impl SettlementRecord {
    pub fn from_task(
        task: &Task,
        completed_unix: i64,
        pricing: &PricingConfig,
        wear_eur_per_kwh: f64,
    ) -> Self {
        let m = &task.metering;
        let hours = (task.end_unix - task.effective_activation()).max(0) as f64 / 3600.0;
        let (cap_rate, energy_rate) = if task.kind.is_fcr() {
            (
                pricing.fcr_capacity_eur_per_kw_h,
                pricing.fcr_energy_eur_per_kwh,
            )
        } else {
            (
                pricing.mfrr_capacity_eur_per_kw_h,
                pricing.mfrr_energy_eur_per_kwh,
            )
        };
        let reserved_kw = match task.kind {
            FcrKind::FcrDComplex => {
                (task.max_power_w.max(task.down_power_w.unwrap_or(0)) as f64) / 1000.0
            }
            _ => task.max_power_w.max(0) as f64 / 1000.0,
        };
        let capacity_revenue_eur = if task.aborted {
            0.0
        } else {
            reserved_kw * hours * cap_rate
        };
        let delivered_kwh = match task.kind {
            FcrKind::FcrN | FcrKind::FcrDComplex => m.throughput_wh / 1000.0,
            _ => (m.measured_wh.abs()) / 1000.0,
        };
        let capacity_revenue_eur = capacity_revenue_eur.max(0.0);
        let energy_revenue_eur = (delivered_kwh * energy_rate).max(0.0);
        let gross = capacity_revenue_eur + energy_revenue_eur;
        let wear = (m.throughput_wh / 1000.0) * wear_eur_per_kwh.max(0.0);
        Self {
            task_id: task.id.clone(),
            kind: task.kind.label().into(),
            start_unix: task.effective_activation(),
            end_unix: task.end_unix,
            completed_unix,
            aborted: task.aborted,
            max_power_w: task.max_power_w,
            measured_wh: m.measured_wh,
            commanded_wh: m.commanded_wh,
            throughput_wh: m.throughput_wh,
            activated_secs: m.activated_secs,
            availability_percent: m.availability().map(|a| a * 100.0),
            capacity_revenue_eur,
            energy_revenue_eur,
            gross_revenue_eur: gross,
            wear_cost_eur: wear,
            net_revenue_eur: gross - wear,
        }
    }
}

#[derive(Clone)]
pub struct SettlementLog {
    path: PathBuf,
}

impl SettlementLog {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join(FILE_NAME),
        }
    }

    pub fn append(&self, rec: &SettlementRecord) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut line = serde_json::to_vec(rec).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("open {}: {e}", self.path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        f.write_all(&line)
            .map_err(|e| format!("append {}: {e}", self.path.display()))
    }

    pub fn load_all(&self) -> Vec<SettlementRecord> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    pub fn to_csv(records: &[SettlementRecord]) -> String {
        let mut out = String::from(
            "task_id,kind,start_unix,end_unix,completed_unix,aborted,max_power_w,measured_wh,commanded_wh,throughput_wh,activated_secs,availability_percent,capacity_revenue_eur,energy_revenue_eur,gross_revenue_eur,wear_cost_eur,net_revenue_eur\n",
        );
        for r in records {
            let id = r.task_id.replace(['"', ',', '\n', '\r'], "_");
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{:.2},{:.2},{:.2},{:.1},{},{:.4},{:.4},{:.4},{:.4},{:.4}\n",
                id,
                r.kind,
                r.start_unix,
                r.end_unix,
                r.completed_unix,
                r.aborted,
                r.max_power_w,
                r.measured_wh,
                r.commanded_wh,
                r.throughput_wh,
                r.activated_secs,
                r.availability_percent
                    .map(|a| format!("{a:.1}"))
                    .unwrap_or_default(),
                r.capacity_revenue_eur,
                r.energy_revenue_eur,
                r.gross_revenue_eur,
                r.wear_cost_eur,
                r.net_revenue_eur
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gridrewards::metering::TaskMetering;

    #[test]
    fn settlement_prices_mfrr_and_fcr_and_exports_csv() {
        let dir = std::env::temp_dir().join(format!("lce-gr-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = SettlementLog::new(&dir);
        let pricing = PricingConfig {
            mfrr_capacity_eur_per_kw_h: 2.0,
            mfrr_energy_eur_per_kwh: 0.50,
            ..Default::default()
        };
        let mut m = TaskMetering::default();
        for t in (100..=3700).step_by(60) {
            m.sample(t as f64, -2000.0, -2000.0, 100.0); // 1 h at -2000 W = -2000 Wh
        }
        let t = Task {
            id: "s1,quoted".into(),
            kind: FcrKind::MfrrUp,
            max_power_w: 2000,
            down_power_w: None,
            start_unix: 100,
            end_unix: 3700,
            activation_unix: 100,
            ramp_up_secs: 0,
            ramp_down_secs: 0,
            preparation: Default::default(),
            stop: false,
            dry_run: false,
            aborted: false,
            created_unix: 0,
            metering: m,
            settled: false,
            latch: Default::default(),
        };
        let rec = SettlementRecord::from_task(&t, 3700, &pricing, 0.10);
        // Capacity: 2 kW * 1 h * 2 EUR = 4 EUR; energy: 2 kWh * 0.5 = 1 EUR; wear: 2 kWh * 0.1 = 0.2 EUR.
        assert!((rec.capacity_revenue_eur - 4.0).abs() < 1e-6);
        assert!((rec.energy_revenue_eur - 1.0).abs() < 1e-6);
        assert!((rec.net_revenue_eur - 4.8).abs() < 1e-6);
        log.append(&rec).unwrap();
        let loaded = log.load_all();
        assert_eq!(loaded.len(), 1);
        let csv = SettlementLog::to_csv(&loaded);
        assert!(csv.contains("s1_quoted,mfrr-up"));
        assert_eq!(csv.lines().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
