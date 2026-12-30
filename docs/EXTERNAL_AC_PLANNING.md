# External AC solar for planning

This opt-in experiment is disabled by default. It uses Local's own Modbus
reader, five-minute history, weather forecast and planner inputs. It does
not require an add-on, home automation server or inverter web credentials.

## Setup

Leave **Use in planning** off until you know the meter topology. The
existing external inverter setting defaults to display only. Configure the
forecast for the full array once, including all external panels. Do not
repeat a roof when adding a meter. Each physical external inverter must
appear exactly once. The reader also checks the connected peer, since
two names for the same host can evade checks on the configured names.

For each device enter its protocol, host, port and Modbus unit ID. The
primary enable switch controls the whole group of up to eight devices.
The host may be a gateway with several units. Local only reads registers.
Check available Modbus client capacity before using a device that already
has a controller. The Huawei device type in FusionSolar is not a unit ID.
The SMA option requires a supported SunSpec model (101 to 103).

| Reported load | Setting | Historical gross demand |
|---|---|---|
| Already reduced by all external PV | Net | Reported load plus external AC |
| Full household consumption | Gross | Reported load |
| Unknown, clipped at zero on export, or partially reduced | Off | Existing behaviour |

Both active modes assume core PV is separate from the external meters and
has already been accounted for in reported load. An installation where
core PV already includes the same external generation is unsupported.
Do not use the instantaneous grid exchange alone as household load.

Enter the combined external **AC** limit in whole watts (1 to 1000000).
Verify load with an independent measurement during production, including
an export period. Only then check **Metering verified**. The settings form
clears confirmation when an endpoint, mode or limit changes. A different
unit behind the same gateway may share an IP and port. The same IP, port
and unit reached via two names is a duplicate.

The overlap check is deliberately conservative. At 100 W or more on both
channels, agreement within 20 W or 3% of the larger value, whichever is
greater, is suspicious. Two independent systems may occasionally match.
The check cannot prove the absence of partial overlap, clipping, an
incorrectly labelled gross reading, or a duplicate through another gateway.
Inspect the inverter status and event log when observations are rejected.
Do not raise a limit or change the meter type simply to dismiss a warning.
When Local derives demand from core PV, grid and battery power, treat it
as net of external production. At 100 W or more of external production,
gross mode or an inconsistent derived reading triggers rejection.
Switching planning off restores raw observations for replay. Switching
back on starts a new learning period, even for the same devices.

## Data flow and limits

The worker publishes a complete group reading or an unavailable status.
Missing input is distinct from measured zero. The history sampler stores
the aggregate in optional `ac_solar` metadata alongside the raw load and PV.
It uses a power snapshot, not a billing-grade integration of counters.
Network operations run outside planning. No commands are sent to inverters.

For example, a net reading of -600 W with 1400 W external generation
represents 800 W consumption. A future 1000 W forecast against an 800 W
consumption estimate leaves 200 W surplus. Reusing the -600 W reading as
consumption and subtracting the forecast again would overstate surplus.

Learning uses covered observations and historical forecasts available
before the observed interval. During warm-up, signed net demand can be
split into load or surplus without a second solar deduction. This fallback
is a proxy, not a forecast of the weather. A fixed vendor plan retains its
recorded targets. Third-party planners that build their own forecasts need
separate validation. Changing the meter topology requires checking the
history before relying on learned profiles again.

## Reproduce both offline replay tests

From the repository root with Rust dependencies cached, use an unused
output path. The generator creates two artificial triangular generation
curves, a household load and a missing final boundary. It reads no meter
exports. Only the two daily energy totals match the test assertions.

```sh
export SOLAR039_COMPARISON_CSV="$PWD/synthetic-ac.csv"
python3 tests/make_ac_fixture.py "$SOLAR039_COMPARISON_CSV" &&
  TZ=UTC cargo test --manifest-path app/Cargo.toml --offline --locked solar039 -- --ignored --test-threads=1 --nocapture
```

Expect two passing tests, 96 input fixture slots, 4543 Wh and every built-in
planner path (`greedy`, `dp`, `simple`, `patient`, `phone`, `vendor`, plus
`pendulum` with the default feature) in both net and gross modes, with
`requested=` equal to `active=` on every planner. Plan slot counts follow
each planner's current horizon. Keep the generated CSV out of version control.

## Optional offline comparison

Run the following on **copies** of a single day's Local raw JSONL and
counter exports. The script creates a new file and refuses to replace
existing observations. It does not configure a live importer.

```sh
python3 scripts/ac_history.py --zone Europe/Stockholm --mode net \
  --external-limit-w 8000 --confirm-metering \
  input.jsonl staged.jsonl inverter.csv device.json
```

Supply one file per physical unit. Supported formats are SMA CSV3 with
Metering.TotWhOut in Wh and FusionSolar device history JSON with day_cap
in kWh. The latter must contain one local day. For Python installations
without time-zone data, a fixed offset such as +01:00 is suitable only on
a day with no offset change. Ambiguous local times are rejected. Missing
counter endpoints and decreases are gaps. Interval averages approximate
instantaneous readings. The example uses a hypothetical 8000 W AC limit.
The staged output has no verified live configuration identifier. Do not
use it for live control: its rows are marked `offline_only` and are ignored
by live learning (`corrected` / `learn_dir` / load-profile training) and
live collection guards. Offline replay (`learning::replay` and therefore
`backtest` history runs) applies their `power_w`/`add_back` values only while
external AC planning is switched on; as with live history, switching planning
off restores raw recorded samples for replay. Legacy rows from before the
current meter topology and rejected live rows are never silently dropped
from replay — they retain their raw recorded values. Duplicate production
deltas, including counters with different lifetime offsets, are rejected
when all shared increments match and at least one is positive.
