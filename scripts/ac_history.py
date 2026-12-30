#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Stage an offline Local history copy using SMA CSV3 / FusionSolar exports.

No network, credentials or live state updates. One file per physical inverter.
Inputs are cumulative counters. Five-minute interval averages are a proxy
for instantaneous power and should only be used for offline comparisons.
"""
import argparse
import csv
import json
import math
from datetime import datetime
from decimal import Decimal
from pathlib import Path
from zoneinfo import ZoneInfo


def counter(path, zone):
    values = {}

    def put(t, value):
        if t % 300 or t in values:
            raise ValueError("Duplicate or misaligned five-minute timestamp")
        n = Decimal(str(value))
        if not n.is_finite() or n < 0:
            raise ValueError("Invalid production counter")
        values[t] = n

    with path.open(encoding="utf-8-sig") as src:
        if path.suffix.lower() == ".csv":
            rows = csv.reader(src)
            header = next((row for row in rows if "Metering.TotWhOut" in row), None)
            if header is None:
                raise ValueError("Expected SMA Metering.TotWhOut column")
            k = header.index("Metering.TotWhOut")
            next(rows, None)
            unit_row = next(rows, None)
            if not unit_row or len(unit_row) <= k or unit_row[k] != "[Wh]":
                raise ValueError("Expected SMA TotWhOut in Wh")
            for row in rows:
                if not row or all(not cell.strip() for cell in row):
                    continue
                if len(row) <= k or not row[0].strip():
                    raise ValueError("Truncated SMA CSV row")
                dt = datetime.strptime(row[0], "%d.%m.%Y %H:%M:%S")
                a = dt.replace(tzinfo=zone, fold=0)
                b = dt.replace(tzinfo=zone, fold=1)
                if a.utcoffset() != b.utcoffset():
                    raise ValueError("Ambiguous or nonexistent local timestamp")
                put(int(a.timestamp()), row[k])
        else:
            obj = json.load(src, parse_float=Decimal)
            if not isinstance(obj, dict):
                raise ValueError("Expected FusionSolar JSON object")
            if "points" in obj and isinstance(obj["points"], dict):
                pairs = obj["points"].items()
            elif isinstance(obj.get("data"), list):
                pairs = ((r["collectTime"], r.get("dataItems")) for r in obj["data"])
            else:
                raise ValueError("Expected FusionSolar points or data list")
            dates = set()
            for ms, data in pairs:
                if int(ms) % 1000:
                    raise ValueError("Fractional timestamp")
                dates.add(datetime.fromtimestamp(int(ms) // 1000, zone).date())
                # Huawei exports can contain null dataItems for missing intervals;
                # skip them so the interval stays a gap rather than crashing.
                if isinstance(data, dict) and data.get("day_cap") is not None:
                    put(int(ms) // 1000, Decimal(str(data["day_cap"])) * 1000)
            if len(dates) != 1:
                raise ValueError("Use one local day per Huawei day_cap export")
    if not values:
        raise ValueError("Empty counter series")
    return values


def combine(sources):
    if not sources or len({tuple(sorted(x.items())) for x in sources}) != len(sources):
        raise ValueError("Missing or indistinguishable sources")
    # Two exports can be the same generation counter with different
    # lifetime offsets or different file boundaries. Never sum them blindly.
    for i, a in enumerate(sources):
        for b in sources[:i]:
            common = a.keys() & b.keys()
            deltas = [(a[t+300]-a[t], b[t+300]-b[t]) for t in common if t+300 in common]
            if deltas and any(x > 0 for x, _ in deltas) and all(x == y for x, y in deltas):
                raise ValueError("Identical production increments on shared intervals")
    result = {}
    for t in sorted(set().union(*sources)):
        if all(t in s and t + 300 in s and s[t+300] >= s[t] for s in sources):
            wh = sum(s[t+300] - s[t] for s in sources)
            watts = float(wh * 12)
            if not math.isfinite(watts):
                raise ValueError("Invalid power")
            result[t] = watts
    return result


def stage(rows, powers, mode, *, confirmed=False, limit_w=0):
    if mode not in ("net", "gross") or confirmed is not True:
        raise ValueError("Confirm the meter layout and choose net or gross")
    if type(limit_w) is not int or not 1 <= limit_w <= 1_000_000:
        raise ValueError("Specify a valid external AC limit in watts")
    seen = set()
    result = []
    for row in rows:
        if not isinstance(row, dict) or type(row.get("t")) is not int:
            raise ValueError("History row must be an object with integer t")
        t = row["t"]
        if t in seen or t % 300 or "ac_solar" in row:
            raise ValueError("Duplicate, misaligned or already annotated history")
        seen.add(t)
        ac = powers.get(t, -1.0)
        load, core = row.get("load"), row.get("pv")
        nums = (ac, load, core)
        if not all(isinstance(x, (int, float)) and not isinstance(x, bool) and math.isfinite(x) for x in nums) or core < 0:
            raise ValueError("Invalid power measurement")
        if t in powers and not 0 <= ac <= limit_w:
            raise ValueError("External power outside configured bounds")
        if min(core, ac) >= 100 and abs(ac-core) <= max(20, 0.03*max(ac, core)):
            raise ValueError("Suspected overlap with core solar production")
        if (mode == "gross" and load < 0) or (mode == "net" and ac >= 0 and load+ac < 0):
            raise ValueError("Negative household demand, check metering mode")
        # No live configuration stamp. Offline copies must never silently
        # become trusted input to the live learner.
        observation = dict(power_w=ac, add_back=int(mode == "net"), offline_only=True)
        result.append(dict(row, ac_solar=observation))
    if not seen.intersection(powers):
        raise ValueError("No matching observations")
    return result


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--zone", required=True, help="IANA zone or fixed +HH:MM for non-DST-change days")
    p.add_argument("--mode", required=True, choices=["net", "gross"])
    p.add_argument("--confirm-metering", required=True, action="store_true")
    p.add_argument("--external-limit-w", required=True, type=int)
    p.add_argument("history", type=Path, help="Copy of one day's Local JSONL")
    p.add_argument("output", type=Path, help="New offline file only")
    p.add_argument("exports", type=Path, nargs="+")
    args = p.parse_args()
    zone = (datetime.strptime(args.zone, "%z").tzinfo
            if args.zone.startswith(("+", "-")) else ZoneInfo(args.zone))
    sources = [counter(f, zone) for f in args.exports]
    with args.history.open(encoding="utf-8") as src:
        records = stage([json.loads(line) for line in src], combine(sources), args.mode,
                        confirmed=args.confirm_metering, limit_w=args.external_limit_w)
    payload = "".join(json.dumps(r, allow_nan=False) + "\n" for r in records)
    with args.output.open("x", encoding="utf-8") as dst:
        dst.write(payload)
    print(len(records), "records,", sum(r["ac_solar"]["power_w"] < 0 for r in records), "gaps")
