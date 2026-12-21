#!/usr/bin/env python3
"""Read-only preflight, live monitor and evidence report for OCPP wallbox tests.

Runs from the workstation against the Emaldo module over SSH. It NEVER sends
OCPP commands, edits config.json, or restarts services: starting and stopping
the charge stays in the operator's hands (web UI or POST /api/v1/ocpp).

Usage:
  scripts/ocpp_field_test.py preflight [--target emaldo-battery]
  scripts/ocpp_field_test.py watch [--interval 5] [--duration 300]
  scripts/ocpp_field_test.py report [--since 2026-12-20T20:30:00Z]
"""
import argparse
import datetime as dt
import json
import re
import subprocess
import sys
import time

REPO_CARGO = "app/Cargo.toml"
LOG = "/root/emaldo-local/driver-stderr.log"
CONF = "/root/emaldo-local/config.json"
METER = "/root/emaldo-local/state/meter-counters.json"
TX = "/root/emaldo-local/ev_transactions.json"
NOMINAL_V = 230.0


def ssh(target, script):
    out = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", target, script],
        capture_output=True,
        text=True,
        check=True,
    )
    return out.stdout


def snapshot(target):
    """One SSH round-trip returning box clock, config, meter, tx and recent logs."""
    raw = ssh(
        target,
        f"""
date +%s
printf '\n---CONF---\n'; cat {CONF}
printf '\n---METER---\n'; cat {METER}
printf '\n---TX---\n'; cat {TX} 2>/dev/null || echo '{{}}'
printf '\n---VER---\n'; /root/emaldo-local/lce --version 2>/dev/null | tail -n 1
printf '\n---SVC---\n'; systemctl is-active lce-driver.service
printf '\n---SOCK---\n'; (ss -tlnp 2>/dev/null || netstat -tlnp 2>/dev/null) | grep lce || true
printf '\n---PEER---\n'; ss -tnp 2>/dev/null | grep ':8887 ' || true
printf '\n---OCPP---\n'; grep -E 'ocpp:' {LOG} | tail -n 400
""",
    )
    parts = re.split(r"^---([A-Z]+)---$", raw, flags=re.M)
    # parts[0] is the epoch seconds; then key, body pairs.
    data = {"now": int(parts[0].strip().splitlines()[-1])}
    for i in range(1, len(parts), 2):
        data[parts[i]] = parts[i + 1].strip()
    doc = json.loads(data.get("CONF", "{}"))
    # Mirror config::shared::Store::driver_table: the "driver" object wins.
    data["conf"] = doc.get("driver") or doc
    data["meter"] = json.loads(data.get("METER", "{}"))
    data["tx"] = json.loads(data.get("TX", "{}"))
    data["ocpp_lines"] = data.get("OCPP", "").splitlines()
    return data


def repo_version():
    try:
        text = open(REPO_CARGO, encoding="utf-8").read()
        return re.search(r'^version = "([^"]+)"', text, re.M).group(1)
    except (OSError, AttributeError):
        return "?"


def redacted_ocpp(conf):
    oc = dict(conf.get("policy", {}).get("ocpp_charger", {}))
    oc["ocpp_password"] = "<set>" if oc.get("ocpp_password") else "<EMPTY>"
    return oc


def phase_cap(limit_a, grid_a, grid_w, car_a, in_grid_meter):
    """Mirror of ev_control::phase_cap_a for the report."""
    caps = []
    for i in range(3):
        if grid_w[i] <= 0:
            house = 0.0
        elif not in_grid_meter:
            house = max(0.0, grid_a[i])
        else:
            house = max(0.0, grid_a[i] - (car_a[i] or 0.0))
        caps.append(limit_a - house)
    return max(0, int(min(caps)))


def preflight(target):
    s = snapshot(target)
    conf = s["conf"]
    oc = redacted_ocpp(conf)
    policy = conf.get("policy", {})
    fuse = policy.get("fuse_guard", {})
    writes = conf.get("control", {}).get("writes_enabled", False)
    reading = s["meter"].get("reading", {})
    meter_age = s["now"] - reading.get("at", 0)
    main_fuse = fuse.get("main_fuse_a", 0)
    pct = fuse.get("limit_percent", 80)
    limit_a = main_fuse * pct / 100.0 if main_fuse else 0.0
    grid_a = reading.get("current_a", [0.0, 0.0, 0.0])
    grid_w = reading.get("power_w", [0, 0, 0])
    cap = phase_cap(limit_a, grid_a, grid_w, [None] * 3, oc.get("in_grid_meter", True)) if limit_a else None
    port = oc.get("ocpp_port", 8887)
    listening = f":{port} " in s.get("SOCK", "")
    peer = s.get("PEER", "").strip()
    ver = s.get("VER", "?").replace("local-control-for-emaldo ", "")

    checks = [
        ("driver service active", s.get("SVC") == "active", s.get("SVC")),
        (f"OCPP listener on :{port}", listening, "listening" if listening else "NOT LISTENING"),
        ("wallbox WebSocket connected", bool(peer), peer or "no peer on 8887"),
        ("OCPP enabled in config", oc.get("enabled") is True, oc.get("enabled")),
        ("control writes enabled", writes is True, writes),
        ("fuse guard enabled", fuse.get("enabled") is True, f"{main_fuse} A @ {pct}% = {limit_a:.1f} A"),
        ("grid meter fresh (<15 s)", 0 <= meter_age < 15, f"{meter_age} s old"),
        (
            "transaction state readable",
            isinstance(s["tx"], dict) and ("last_issued" in s["tx"] or not s["tx"]),
            f"{s['tx']} ({'charging' if s['tx'].get('open') else 'idle'})" if s["tx"] else "none",
        ),
    ]
    print(f"OCPP field-test preflight — {target}  ({dt.datetime.now(dt.timezone.utc):%Y-%m-%d %H:%M:%S} UTC)")
    print(f"  live binary: {ver}   repo: {repo_version()}")
    failed = 0
    for name, ok, detail in checks:
        print(f"  [{'OK' if ok else 'FAIL'}] {name}: {detail}")
        failed += 0 if ok else 1

    print("\nCharger settings:")
    for k in (
        "charge_mode", "paused", "phases", "min_current_a", "max_current_a",
        "priority", "in_grid_meter", "charge_from_battery_discharge",
        "night_start", "night_end", "schedule_mode", "outside_mode",
        "ready_by", "target_kwh", "charge_now_hours",
    ):
        print(f"  {k:30} {oc.get(k)}")

    print("\nGrid meter right now:")
    for i, ph in enumerate(("L1", "L2", "L3")):
        room = limit_a - (grid_a[i] if grid_w[i] > 0 else 0.0) if limit_a else 0.0
        print(f"  {ph}: {reading.get('voltage_v', [0]*3)[i]:.1f} V  {grid_a[i]:.2f} A  {grid_w[i]:4d} W   room under {limit_a:.1f} A: {room:.2f} A")
    print(f"  total: {reading.get('total_w', 0)} W")
    if cap is not None:
        print(f"  -> starting per-phase cap on the car (idle house load): {cap} A "
              f"({cap * 3 * NOMINAL_V / 1000:.1f} kW on 3-phase)")

    decisions = [l for l in s["ocpp_lines"] if "action=" in l]
    if decisions:
        print(f"\nLatest decision:\n  {decisions[-1]}")
    warns = [l for l in s["ocpp_lines"] if "refused" in l or "rejected" in l or "overload" in l]
    if warns:
        print("\nRecent OCPP warnings/refusals:")
        for l in warns[-5:]:
            print(f"  {l}")
    if oc["ocpp_password"] != "<set>":
        print("\nWARN: OCPP Basic-auth password is empty — any LAN device can start/stop the charger.")
    if ver != repo_version():
        print(f"\nNOTE: live binary ({ver}) != repo ({repo_version()}). Deploy 0.32.2 for per-phase fuse cap and 0 A pause-instead-of-stop.")
    return 1 if failed else 0


def parse_meter_summary(line):
    m = re.search(r"t=(\S+)\s+(.*)$", line)
    if not m:
        return None
    vals = dict(re.findall(r"([\w.]+)=([\d.]+)([A-Za-z]*)", m.group(2)))
    return vals


def watch(target, interval, duration):
    print("Watching OCPP + grid meter (read-only). Ctrl-C to stop.")
    base_grid = None
    checked_wiring = False
    start = time.monotonic()
    seen_lines = 0
    while True:
        s = snapshot(target)
        conf = s["conf"]
        oc = redacted_ocpp(conf)
        fuse = conf.get("policy", {}).get("fuse_guard", {})
        limit_a = fuse.get("main_fuse_a", 0) * fuse.get("limit_percent", 80) / 100.0
        r = s["meter"].get("reading", {})
        grid_w = r.get("total_w", 0)
        if base_grid is None:
            base_grid = grid_w
        ga = r.get("current_a", [0, 0, 0])
        lines = s["ocpp_lines"]
        new = lines[seen_lines:] if len(lines) >= seen_lines else lines
        seen_lines = len(lines)
        car_w, offered, status, tx_id = 0.0, "?", "?", s["tx"].get("open", "-")
        for l in new:
            if "received " in l and "Heartbeat" not in l:
                print("  ocpp:", l)
            elif "sending command" in l or " result " in l or "fuse overload" in l or "restarting" in l:
                print("  ocpp:", l)
            if "MeterValues" in l and "received" in l:
                vals = parse_meter_summary(l)
                if vals:
                    def num(key):
                        m = re.search(rf"{re.escape(key)}=([\d.]+)", l)
                        return float(m.group(1)) if m else None
                    car_w = num("Power.Active.Import") or 0.0
                    off = num("Current.Offered")
                    if off is not None:
                        offered = f"{off:.0f}"
            if "action=" in l:
                m = re.search(r'connector=(\S*).*?charging=(\w+)', l)
                if m:
                    status = m.group(1) or "unknown"
        max_phase = max(ga) if ga else 0.0
        flag = "OVER!" if limit_a and max_phase > limit_a else "ok"
        ts = dt.datetime.now(dt.timezone.utc).strftime("%H:%M:%S")
        print(
            f"{ts}Z grid={grid_w:5d}W [{ga[0]:4.1f}/{ga[1]:4.1f}/{ga[2]:4.1f}A] "
            f"max={max_phase:4.1f}/{limit_a:.1f}A({flag}) car={car_w:6.0f}W offered={offered}A "
            f"tx={tx_id} conn={status} mode={oc.get('charge_mode')}"
        )
        if not checked_wiring and car_w >= 1000:
            checked_wiring = True
            delta = grid_w - base_grid
            print(f"  WIRING CHECK: car draws {car_w:.0f} W, grid meter changed by {delta:+d} W vs idle baseline {base_grid} W "
                  f"(config in_grid_meter={oc.get('in_grid_meter')})")
            if abs(delta) < 0.25 * car_w and not oc.get("in_grid_meter"):
                print("  -> matches front-of-meter wiring (grid meter does not see the car)")
            elif abs(delta - car_w) < 0.25 * car_w and oc.get("in_grid_meter"):
                print("  -> matches behind-the-meter wiring (grid meter sees the car)")
            else:
                print("  -> WARNING: does not match in_grid_meter setting! Check wiring / config.")
        if duration and time.monotonic() - start >= duration:
            break
        time.sleep(interval)


def report(target, since):
    s = snapshot(target)
    print(f"# OCPP field-test log ({target})\n")
    for l in s["ocpp_lines"]:
        if since and l[:20] < since:
            continue
        if "Heartbeat" in l or ("action=hold" in l and "reason=\"Manual mode" in l):
            continue
        print(f"    {l}")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--target", default="emaldo-battery", help="SSH alias of the Emaldo module")
    sub = p.add_subparsers(dest="cmd")
    sub.add_parser("preflight")
    w = sub.add_parser("watch")
    w.add_argument("--interval", type=float, default=5.0)
    w.add_argument("--duration", type=float, default=0.0, help="seconds to run; 0 = until Ctrl-C")
    r = sub.add_parser("report")
    r.add_argument("--since", default="", help="ISO UTC timestamp prefix, e.g. 2026-12-20T20:30")
    args = p.parse_args()
    try:
        if args.cmd == "watch":
            watch(args.target, args.interval, args.duration)
        elif args.cmd == "report":
            report(args.target, args.since)
        else:
            sys.exit(preflight(args.target))
    except KeyboardInterrupt:
        pass
    except subprocess.CalledProcessError as e:
        sys.exit(f"SSH failed: {e.stderr.strip()}")


if __name__ == "__main__":
    main()
