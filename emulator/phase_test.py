#!/usr/bin/env python3
"""Uneven house load: does the controller cover each phase with its own inverter?

Run in the guest, with the vendor app or `lce driver` in charge of the
inverters and the plant model of tap_regs.example in /sandbox/tap_regs:

  python3 /sandbox/phase_test.py                    # 2000 / 400 / 170 W
  python3 /sandbox/phase_test.py 3000 0 500
  WAIT=120 TOL=60 python3 /sandbox/phase_test.py

The load is put behind the grid meter only (LINE=0, PV=0). After WAIT seconds
the last setpoint (0x0FD8) written to each inverter is read from the tap log
and the grid meter's phases are worked out as load + setpoint of the inverter
on that phase. PASS when every phase is within TOL watts of zero. A controller
that writes the same third to every inverter fails: its phase sum is zero, the
single phases are not.
"""
import os, re, subprocess, sys, time

SB = os.environ.get("SANDBOX", "/sandbox")
REGS = os.environ.get("TAP_REGS", SB + "/tap_regs")
LOG = os.environ.get("TAP_OUT", SB + "/tap.out")
WAIT = int(os.environ.get("WAIT", "90"))
TOL = int(os.environ.get("TOL", "50"))
loads = [int(a) for a in sys.argv[1:4]] or [2000, 400, 170]
if len(loads) != 3:
    sys.exit("usage: phase_test.py [LOAD1 LOAD2 LOAD3]")

# Which inverter port feeds which meter phase, from the model itself.
ports = [None] * 3
for line in open(REGS):
    m = re.match(r"USB1 0x006([789]) .*\+(USB\d):4017", line)
    if m:
        ports[int(m.group(1)) - 7] = m.group(2)
if None in ports:
    sys.exit("no per-phase meter lines (USB1 0x0067..0x0069) in " + REGS)

def s16(v):
    return v - 65536 if v > 32767 else v

def setpoints(since):
    sp = {}
    with open(LOG, "rb") as f:
        f.seek(since)
        for line in f.read().decode("latin1").splitlines():
            m = re.search(r"(USB\d) WRITE", line)
            if m:
                for v in re.findall(r"0x0fd8=(\d+)", line):
                    sp[m.group(1)] = s16(int(v))
    return sp

start = os.path.getsize(LOG)
args = ["LINE=0", "PV=0"] + ["LOAD%d=%d" % (i + 1, w) for i, w in enumerate(loads)]
subprocess.run([sys.executable, os.path.join(SB, "plant.py")] + args, stdout=subprocess.DEVNULL, check=True)
print("load per phase", loads, "W on", ports, "- waiting", WAIT, "s", flush=True)
grid = None
for _ in range(max(1, WAIT // 10)):
    time.sleep(10)
    sp = setpoints(start)
    if all(p in sp for p in ports):
        grid = [loads[i] + sp[ports[i]] for i in range(3)]
        print(time.strftime("%T"), "setpoints", [sp[p] for p in ports], "grid phases", grid, flush=True)
    else:
        print(time.strftime("%T"), "no setpoint written to every inverter yet", sp, flush=True)
if grid is None:
    sys.exit("FAIL: the controller wrote no setpoints")
worst = max(abs(g) for g in grid)
print("%s: grid phases %s W, sum %d W, worst phase %d W (limit %d)" % (
    "PASS" if worst <= TOL else "FAIL", grid, sum(grid), worst, TOL))
sys.exit(0 if worst <= TOL else 1)
