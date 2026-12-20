// SPDX-License-Identifier: GPL-3.0-only
//
// Grid rewards (FCR / mFRR balancing, SOC preparation, LER bounds, task
// scheduling and settlement metering).
//
// ============================================================================
// REMOVAL GUIDE — this entire feature lives behind this directory.
// ============================================================================
// Everything specific to grid rewards is in `app/src/gridrewards/`. The shared
// modules only carry small, generic capabilities that are also useful without
// grid rewards (mHz grid-frequency telemetry, `SleepController::inhibit`,
// `PolicySource::external_directive` / `fast_tick_ms` / `balancing_windows`,
// the `control.rs` fast write lane, `control.fast_meter_poll` (1 s meter
// sampling on its own UART), `planner_api::BalancingWindow`, the shared
// `logship` HTTP helper, and EV auto-yield on a telemetry flag).
//
// To remove grid rewards completely:
//   1. Delete `app/src/gridrewards/` and `mod gridrewards;` in `main.rs`
//      (plus the one `gridrewards::Controller::start(...)` line in `main.rs`).
//   2. Delete the `// [gridrewards]` blocks in:
//      - `app/src/config.rs` (`Config.gridrewards`, `Store.gridrewards`,
//        `Store::gridrewards()`, `PolicySource::external_directive`,
//        `PolicySource::fast_tick_ms`, `PolicySource::balancing_windows`,
//        `Store::masked` / `Store::merge_secrets` uplink token lines)
//      - `app/src/telemetry.rs` (`State.gridrewards`, `ControlInfo.fast_meter_poll`)
//      - `app/src/poll.rs` (`fast_only` / `read_freq_only_hisolar` blocks)
//      - `app/src/meter.rs` (the `fast_meter_poll` 1 s pace block)
//      - `app/src/commands.rs` (the `gridrewards` / vendor schedule arm)
//      - `app/src/discovery.rs` (the `gridrewards` publish/discovery blocks)
//      - `app/src/ev_ctrl.rs` (the two `st.gridrewards.preempt_ev` checks)
//      - `app/src/web.rs` (`/api/v1/gridrewards*` routes)
//      - `app/src/web/index.html` and `app/src/web/app.js` (`[gridrewards]` blocks)
//   3. Optionally delete `gridrewards_*.json*` in the state directory.
//   All other changes (0x0FB2 mHz decode, `State::grid_freq_hz`,
//   `SleepController::inhibit`, `ExternalDirective`) are general-purpose and
//   can stay.
// ============================================================================

pub mod commands;
pub mod config;
pub mod engine;
pub mod fcr;
pub mod ler;
pub mod metering;
pub mod optimize;
pub mod prequal;
pub mod settlement;
pub mod store;
pub mod types;
pub mod uplink;

pub use config::Config;
pub use engine::Controller;
pub use store::TaskStore;
pub use types::Status;
