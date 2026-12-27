# lce-planner-api

`lce-planner-api` is the small Rust contract between the
[`local-control-for-emaldo`](https://github.com/local-control-for-emaldo/local-control-for-emaldo)
battery driver (`lce`) and pluggable cost-optimizer models.

A planner receives a `PlannerInput` (prices including resolved import/export
tariffs, PV and load forecasts, SOC and power limits, reserve floors,
balancing windows, sleep and forced-slot constraints) and returns a `Plan` of
`PlanSlot`s. It proposes a plan only: the host validates it with `validate`,
applies its own safety rails, and falls back to its built-in greedy planner on
error, timeout or invalid output.

The crate contains only pure types, serde serialisation, planner settings
descriptors and plan validation — no hardware access, networking or async
runtime. `serde` is the only normal dependency.

## Implementing a planner

```rust
use lce_planner_api::{Plan, Planner, PlannerError, PlannerInput, PlanSlot};

struct HoldPlanner;

impl Planner for HoldPlanner {
    fn id(&self) -> &'static str { "hold-example" }
    fn label(&self) -> &'static str { "Hold example" }

    fn plan(&self, input: &PlannerInput) -> Result<Plan, PlannerError> {
        // Pure input -> plan. Keep power within limits and slots time-ordered.
        if input.prices.is_empty() {
            return Err(PlannerError("no prices for the horizon".into()));
        }
        let slots = input.prices.iter()
            .map(|(start, import, _)| PlanSlot {
                start: *start,
                price: *import,
                ..Default::default() // power_w = 0 (idle)
            })
            .collect();
        Ok(Plan {
            slots,
            now_power_w: 0,
            reason: "idle example".into(),
            ..Default::default()
        })
    }
}
```

Models can also run out of process over HTTP ("sidecars") using the JSON form
of `PlannerInput` and `Plan`. See
[`docs/PLANNER_PLUGINS.md`](https://github.com/local-control-for-emaldo/local-control-for-emaldo/blob/main/docs/PLANNER_PLUGINS.md)
in the main repository for the full integration guide.

## Versioning

The crate follows Cargo's semver rules for `0.x` versions: `0.14.0` is the
initial crates.io release of the contract. Breaking trait/type changes bump
the `0.minor` version (`0.15.0`); backward-compatible additions bump the patch
version (`0.14.1`) so `version = "0.14"` keeps working.

## License

GPL-3.0-only. See the
[LICENSE](https://github.com/local-control-for-emaldo/local-control-for-emaldo/blob/main/LICENSE)
in the main repository.
