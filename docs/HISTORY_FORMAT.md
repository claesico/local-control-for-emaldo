# History format and importing data from another system

The driver records its own history on the unit and never uploads it. This page
documents the format so data exported from another system (the Home Assistant
Ellevio/Emaldo integration, the vendor app, a meter export) can be imported and
the learned forecasts can use it.

## Where it lives

`path in <state dir>` (default `/root/emaldo-local/state/`, see `paths.state_dir`):

| File | Content |
|---|---|
| `history-YYYYMMDD.jsonl` | **raw samples**, one JSON object per 5-minute slot, one file per UTC day |
| `history-daily.jsonl` | **daily roll-up**, one object per finished day that has left the raw window |
| `history.jsonl` | legacy single file; read on upgrade, split into day files, then left empty |

Retention is Setup → *Keep raw history (days)* (`history.raw_days`, default
30) and *Keep daily roll-up (days, 0 = forever)* (`history.rollup_days`).
Appends only touch today's file: the write cost does not grow with history, and
the raw window is what the learned load/PV models read.

Download the whole history from **History → Download full history (JSONL)**
(`GET /api/v1/history/export`): raw samples first (optionally carrying an
`ac_solar` annotation on rows recorded while external AC solar planning is
configured; the `Sample` fields themselves are untouched and imports ignore
the annotation), then the daily roll-ups, one JSON object per line, oldest
first. Handle it like any other user data — it contains only your own energy
readings.

## Raw sample (one line)

```json
{"t":1796617800,"soc":51.2,"bat":-1200.0,"grid":800.0,"pv":2400.0,"load":400.0,"price":0.1178,"keepon":0.0,"veh":0.0,"sp":-1200.0}
```

| Field | Unit | Meaning |
|---|---|---|
| `t` | UNIX seconds | slot start (5-minute boundary) |
| `soc` | % | battery state of charge |
| `bat` | W | battery power, **+ charge / − discharge** |
| `grid` | W | grid power, **+ import / − export** |
| `pv` | W | PV production |
| `load` | W | house load |
| `price` | EUR/kWh | spot price at the time (0 if unknown) |
| `keepon` | W | inverter line/backup output (optional) |
| `veh` | W | EV charging power (optional) |
| `sp` | W | setpoint the driver commanded (optional; +12 charge) |

Only `t` and `soc` are strictly required when importing; a missing power field
is treated as 0. The importer also accepts common aliases and timestamps, so a
row from another system usually works unchanged:

- `t` / `ts` / `timestamp` — UNIX seconds, UNIX **milliseconds** (divided by
  1000 automatically), or ISO-8601 (`2026-12-07T04:15:00Z`, with or without an
  offset);
- `soc` / `soc_percent` / `battery_soc`;
- `bat` / `battery_power_w` / `battery_power` / `bat_power`;
- `grid` / `grid_power_w` / `grid_power`;
- `pv` / `pv_power_w` / `pv_power` / `solar_power_w`;
- `load` / `load_power_w` / `load_power`;
- `price` / `price_eur_kwh` / `spot_eur_kwh`.

## Daily roll-up (one line)

Written by the driver when a day leaves the raw window; you can also supply
your own for a long import:

```json
{"t":1796515200,"n":288,"soc_mean":44.1,"soc_min":21.0,"soc_max":88.5,"bat_in_kwh":9.8,"bat_out_kwh":9.1,"grid_in_kwh":6.2,"grid_out_kwh":2.4,"pv_kwh":14.7,"load_kwh":12.9,"price_mean":0.098}
```

`t` is the UTC day start; `n` the number of raw samples folded in; the `*_kwh`
fields are energies over the day. Roll-up lines are identified by `n` (a raw
sample never has one), so the two kinds can share a file.

## Producing the file from another system

Anything that writes one JSON object per line to a file works. Example with a
Home Assistant export CSV (columns `ts,soc,battery_w,grid_w,pv_w,load_w`,
watts and % as-is):

```python
import csv, json
with open("emaldo-history.jsonl", "w") as out, open("export.csv") as f:
    for r in csv.DictReader(f):
        out.write(json.dumps({
            "t": int(float(r["ts"])),           # UNIX seconds (ms is accepted too)
            "soc": float(r["soc"]),
            "bat": float(r["battery_w"]),        # + charge / - discharge
            "grid": float(r["grid_w"]),          # + import / - export
            "pv": float(r["pv_w"]),
            "load": float(r["load_w"]),
        }) + "\n")
```

Two things to get right when importing:

1. **Signs** — `bat` positive is charging, `grid` positive is importing. If your
   source uses the opposite sign for battery power, negate that column.
2. **Power, not energy** — the fields are instantaneous watts; a per-slot energy
   export has to be divided by the slot length (`Wh / 0.0833 h` for 5-minute
   slots) to become watts.

## Importing

Place the `.jsonl` file under the state dir as `history-<YYYYMMDD>.jsonl` (raw,
one file per day) or append it to `history-daily.jsonl` (roll-ups). On the next
hourly housekeeping pass the driver reads it like its own data: the history
chart, the learned load profile, the PV calibration, the bleed estimate and the
backtest all use it. Restarting the service (`systemctl restart lce-driver`)
makes it visible immediately.

Keep imports inside the raw window you have configured if you want the learners
to use them; earlier days are folded into the roll-up and only feed the
long-term view.
