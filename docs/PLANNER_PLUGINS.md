# Proposal: Pluggable prediction / planning models

Status: **proposal** — for discussion (esp. with Martin Olesen, author of an
independent DP optimizer).
Audience: maintainers and third-party planner contributors.
Scope: how `local-control-for-emaldo` (lce) can host several battery-planning
models that live in their own repositories, some of which talk to their own
external APIs.

---

## 1. Goal

Let other people contribute alternative **prediction / planning models** (the
thing that decides when to charge and discharge the battery over the next
24–48 h), where:

- there will probably only be a handful — on the order of **5–10** models;
- they live in **their authors' own repositories**, not in this one;
- some of them need to **call external APIs** (weather, tariffs, forecasts, …)
  and keep their own learning/state;
- the integration must be **safe**: a third-party model must never be able to
  drive the battery into the reserve or take the control loop down;
- it should be **cheap to add** a model — ideally one dependency + one config
  value, with **`greedy` always available as the fallback**.

A concrete first candidate is Martin Olesen's DP optimizer (currently Python,
with the intent to port to a Rust crate under MIT). This proposal is shaped so
his optimizer — first in Python, later in Rust — can be adopted with as little
coupling as possible.

---

## 2. What a "model" is today

Today the planner is hardwired in `app/src/policy.rs`:

- `compute_plan()` builds all inputs once (prices, PV forecast, load forecast,
  SOC, limits, reserve, efficiency, wear, EV slots, forced-idle slots, …), then
- branches on `policy.optimizer.planner == "dp"`; otherwise runs the greedy
  planner in `app/src/optimizer.rs`.

Both planners already produce the **same output type**, `optimizer::Plan`
(`Vec<PlanSlot>` + current-slot action + reason), which the engine, the web
preview and the backtester all consume. That shared `Plan` is the natural seam.

So the design problem is narrow: **keep one `Plan` output, make "which planner"
extensible, and keep the greedy fallback.**

---

## 3. Proposed structure

### 3.1 A small public contract crate: `planner-api`

Extract the shared types into a tiny, stable, versioned library crate that both
lce and every third-party model depend on:

```
bridge/crates/
  planner-api/            NEW — the contract (GPL-3.0-only, semver'd)
    src/lib.rs            Plan, PlanSlot, Intent, PlannerInput, Planner, PlannerError
```

The contract is intentionally tiny — a model only ever **returns a `Plan`**:

```rust
pub trait Planner: Send + Sync {
    /// Stable id used in config and the API (e.g. "dp", "greedy", "martin").
    fn id(&self) -> &'static str;
    /// Human label for the UI (e.g. "Optimal (full)", "Quick", "Martin DP").
    fn label(&self) -> &'static str;
    /// What it does and when to choose it, for the Plan tab ("" by default).
    fn description(&self) -> &'static str { "" }
    /// Produce a 24–48 h plan from the given inputs. Pure: no side effects on
    /// the battery; the engine validates and applies the result.
    fn plan(&self, input: &PlannerInput) -> Result<Plan, PlannerError>;
    /// Settings the user may change for this model (none by default).
    fn settings(&self) -> Vec<SettingSpec> { Vec::new() }
}
```

`PlannerInput` generalises what `compute_plan()` already assembles today:

```rust
pub struct PlannerInput<'a> {
    // Prices: (start unix, import price EUR/kWh, export price EUR/kWh)
    pub prices: &'a [(i64, f64, f64)],
    pub pv:   &'a [(i64, f64)],   // (start, PV W), may be empty
    pub load: &'a [(i64, f64)],   // (start, load W), may be empty
    pub load_now_w: f64,

    pub soc: f64,
    pub capacity_wh: f64,
    pub reserve_percent: f64,
    pub reserve_margin_percent: f64,
    pub max_soc_percent: f64,
    pub charge_limit_w: f64,
    pub discharge_limit_w: f64,
    pub round_trip_eff: f64,
    pub min_spread: f64,
    pub wear_eur_per_kwh: f64,

    pub sell_from_battery: bool,
    pub forced_idle: &'a [i64],   // schedule-pinned idle slots
    pub ev_slots: &'a [i64],      // car charging → no discharge

    pub now: i64,
    pub slot_secs: i64,

    // Optional context a model may use (e.g. for learning).
    pub history: &'a [Sample],           // recent recorded samples
    pub state_dir: &'a std::path::Path,  // where the model may keep its own state
}
```

Notes:

- `Plan` is already `Serialize`, so the web preview (`/api/v1/preview`) and the
  backtester (`/api/v1/backtest`) keep working unchanged for every model.
- `state_dir` gives each model a private place to persist learned parameters —
  **models never touch lce's `history.jsonl` or config**.
- Models are **pure** (`input → Plan`): easy to unit-test, safe to run.
- **Model settings.** A model may declare settings (`SettingSpec`: key, label,
  help, kind `number`/`bool`/`choice`, default, unit, min/max/step, options,
  `advanced`). `GET /api/v1/planners` lists them with the model; Setup →
  Planner shows them when that model is selected (`advanced` ones only with the
  Advanced switch on); the values are stored under
  `policy.optimizer.planner_settings.<id>` and passed back in
  `PlannerInput::settings`, checked by `resolve_settings`: every declared key
  is present, a number is clamped to min/max, a wrong kind or unknown choice
  gives the default, and undeclared keys are dropped. Sidecars declare none
  yet.

### 3.2 Two ways to plug a model in

Pick whichever fits the model. Both return the same `Plan`.

#### Tier A — statically linked crate (recommended for most)

The author publishes `emaldo-plan-<name>` in **their own repo**, depending on
`planner-api`. lce consumes it as a git/path dependency behind a **feature** and
registers it in a plugin table:

```rust
// app/src/planners/mod.rs
use std::sync::Arc;
pub fn registry() -> Vec<Arc<dyn Planner>> {
    let mut v: Vec<Arc<dyn Planner>> = vec![
        Arc::new(crate::optimizer::GreedyPlanner::default()),
        Arc::new(crate::dp::DpPlanner::default()),
    ];
    #[cfg(feature = "planner-martin")]
    v.push(Arc::new(emaldo_plan_martin::Martin::default()));
    v
}
```

Config: `planner = "greedy" | "dp" | "martin" | …`. Unknown id → greedy.

Pros: one static binary, no runtime loading (important on the ARMv7 Power Core
module), deterministic, trivially testable.
Cons: each model needs a Rust crate and an lce build with that feature enabled.

#### Tier B — out-of-process "sidecar" over a trivial JSON protocol

For models that want lots of HTTP, their own database, or another language
(e.g. **Martin's Python optimizer as it exists today**), the model runs as a
small local service:

```
POST http://127.0.0.1:<port>/plan
  body: PlannerInput (JSON)
  200 : Plan (JSON)          # same shape as optimizer::Plan
```

lce gains a mode `planner = "http://127.0.0.1:<port>"`: it POSTs the input,
validates the returned `Plan`, and falls back to greedy on error/timeout.

Pros: zero compile coupling, works in any language, isolates crashes/timeouts,
lets an author iterate in their own stack first and port to Rust later.
Cons: one more moving process to supervise; a JSON request per planning tick.

### 3.3 What lives where

| Concern | Owner |
|---|---|
| `Plan`, `Intent`, `PlannerInput`, `Planner`, `PlannerError` | **contract** (`planner-api`) |
| Forecasts, HTTP clients, learned parameters, persistence | **the model** (its own repo, its own `state_dir`) |
| Building `PlannerInput`, cadence, validation, applying the plan | **lce** |
| Fallback to greedy, reserve defence, watchdog | **lce** (unchanged) |

The rule: **planners decide, lce applies.** Planners never drive hardware.

---

## 4. Safety rails (kept as the invariant layer)

These already exist in lce and must stay the final authority regardless of which
model produced the plan:

1. **Greedy is always the fallback** — on error, timeout, unknown model id, or an
   empty/invalid plan.
2. **Central plan validation** — before applying, lce clamps power to the
   configured limits and verifies the projected SOC trajectory never crosses the
   absolute-min floor; unknown intents are rejected. A buggy third-party model
   therefore cannot push the pack into the reserve.
3. **Per-tick defence** — the existing absolute-minimum protection and watchdog
   remain independent of the planner.
4. **License boundary** — `planner-api` is GPL-3.0-only; external planner crates
   may be MIT/Apache and are linked as dependencies (compatible). Tier B (HTTP)
   has no license coupling at all.

---

## 5. Build & release

- Plugins are registered behind **cargo features** (`planner-martin`), default
  **off**, so the base ARMv7 binary stays lean and the existing release workflow
  is unaffected.
- Adding a model = an optional dependency + a feature in `app/Cargo.toml`; build
  a variant with `cargo build --release --features planner-martin`.
- The Plan-page preview and the backtest already call
  `compute_plan(..., planner_override)`; route them through the registry so
  **any** registered model can be previewed and backtested
  (`POST /api/v1/preview {"planner":"martin"}`). This gives contributors a
  built-in evaluation harness for free.

---

## 6. Rollout order

1. **Extract `planner-api`** (types + trait) — mechanical, no behaviour change.
   Wrap the existing greedy and DP as `Planner` impls.
2. **Route `compute_plan` through the registry** with greedy fallback + the
   central plan validation.
3. **Add the HTTP sidecar adapter** (Tier B) — lets Martin (and others) ship an
   existing model immediately and validate the interface before porting.
4. **Adopt Rust crates as feature-gated `Planner`s** (Tier A) as they mature.

### Status (proof-of-concept branch)

Steps **1–3 are implemented** on the `planner-api` branch (not yet on `main`),
so the shape can be tried before we commit to it:

- `bridge/crates/planner-api` — the contract crate (`Planner`, `PlannerInput`,
  `Plan`, `validate`).
- `app/src/planners.rs` — registry (built-in `greedy` + `dp`), the greedy/DP
  `Planner` impls, the HTTP sidecar adapter, and greedy fallback on any
  error/invalid plan. Feature-gated third-party crates slot into `registry()`.
- `app/src/policy.rs` — `compute_plan` builds one `PlannerInput` and dispatches
  external ids (registered crates or `http://…` sidecars) through the contract;
  the built-in paths are unchanged.
- `GET /api/v1/planners` — lists the registered models for the UI.
- `examples/planner-sidecar/` — a dependency-free Python reference sidecar and
  README, so a model in any language can be tried immediately.

Step **4** (your Rust crate behind `#[cfg(feature = "planner-martin")]`) is the
one to do once we agree the contract fits your optimizer.

### How to try it

```toml
[policy.optimizer]
planner = "http://127.0.0.1:8099"   # your sidecar, or "greedy" / "dp"
```

```sh
python3 examples/planner-sidecar/sidecar.py   # reference server on :8099
```

The Plan tab marks one planner "(recommended)": `web.recommended_planner`
(default `"dp"`). A planner cannot set this itself; whoever builds or runs the
unit does, e.g. a build that includes a plugin:

```json
"web": { "recommended_planner": "veksel" }
```

An empty value, or an id that is not registered, marks none.

### Pendulum (compiled in by default)

[Pendulum](https://github.com/martinlykkeolesen/pendulum-planner) (GPL-3.0-only)
is such a crate: a DP over 15-min slots that plans the inverter sleep itself.
Distributed release binaries include it as a **default Cargo feature**, pinned
to the audited crates.io archive `pendulum-planner = "=0.1.1"` (`Cargo.lock` +
`--locked` in CI and `deploy.sh`). A normal build contains it:

```sh
cd app
cargo build --release --locked            # host binary
# Battery cross-build (requires armv7 target + gcc-arm-linux-gnueabihf):
cargo build --release --locked --target armv7-unknown-linux-gnueabihf
# Custom build omitting Pendulum:
cargo build --release --locked --no-default-features
```

and pick it on the Plan tab (`planner = "pendulum"`). Including it does not
select it: `greedy` stays the default for a new install and an existing
selection such as `dp` (**Optimal**) is unchanged.

### Host containment around external planners

External planner runs are serialised inside the driver (one plan at a time):
policy runs wait for the lock; concurrent web previews get an immediate HTTP
409 `busy` response and the Plan page retries briefly only while that preview
is still selected, so previews never stack solver CPU on the i.MX6. A panicking
planner is caught and the host falls back to greedy instead of killing the
policy thread. Unit tests cover panic fallback, single-flight execution and the
409 path; `scripts/pendulum_smoke.sh` exercises the real HTTP API offline
(planners list, sequential and concurrent previews, `min_slots = 10000`,
peak-RSS check).

### Pendulum caveats

Pendulum 0.1.1 is backtested and passes its host-contract tests, but it has not
been soak-tested on a battery's i.MX6 CPU yet (CI runs an offline preview smoke
test; hardware timings are measured separately before release). With
`sell_from_battery` on, unmarked plugin discharges keep their planned power
rather than following the house; plugin/sidecar PV routing
(`policy.optimizer.pv_routing`) is passed through since v0.38.0.

---

## 7. Questions for discussion with Martin

1. Does the `PlannerInput`/`Plan` split cover everything your optimizer needs
   from the host (forecasts, tariffs, history, learned state)? Anything missing,
   e.g. raw PV forecast series + inverter metadata, or multi-day history for
   training?
2. For the first iteration, would you rather ship a **JSON sidecar** (run your
   Python optimizer beside lce, unfixed) or go straight to a **Rust crate**
   feature?
3. How do you want to persist learned parameters (solar orientation/efficiency,
   standby loss, load profile)? We propose an opaque per-model `state_dir` — is
   that enough, or do you need a shared store?
4. Any constraints on sampling cadence / horizon length we should fix in the
   contract (we assume 15-minute slots and a 24–48 h horizon)?
5. Licensing: `planner-api` GPL-3.0-only + your crate MIT is compatible; do you
   plan to keep your crate MIT?

---

## 8. Summary

- **One tiny contract crate** (`planner-api`) defines `Plan` + `Planner`.
- **Models live in their own repos** and plug in either as a **feature-gated
  Rust crate** or as an **HTTP sidecar** (same JSON `Plan` either way).
- **`greedy` stays the default and the fallback**; lce validates every plan and
  keeps the reserve defence.
- **Preview and backtest work for any registered model**, giving contributors a
  ready-made evaluation harness.
- The rollout is incremental and non-breaking: extract the contract, then add
  models one at a time.
