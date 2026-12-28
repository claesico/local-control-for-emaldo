#!/bin/sh
# Offline smoke/bench test for a Pendulum-enabled `lce` binary.
#
#   sh scripts/pendulum_smoke.sh /path/to/lce
#
# Starts the binary as a read-only simulated driver on loopback ports from a
# temporary config/state dir (no bus, no vendor cloud, no MQTT, no EV, no
# hardware), seeds a deterministic two-day price cache so no network is
# required, then exercises the real HTTP API:
#
#   * /api/v1/planners lists Pendulum,
#   * sequential Pendulum previews at option_step_bins 10 and 5,
#   * preview with policy.sleep.min_slots = 10000 (memory/cap edge),
#   * concurrent previews (409 busy responses are retried, never queued),
#   * peak child RSS / cgroup memory stays below the limit.
#
# Environment:
#   SMOKE_CONCURRENCY       concurrent preview clients (default 8)
#   SMOKE_PRICE_EXTEND_HOURS  policy.optimizer.price_extend_hours (default 24)
#   SMOKE_MAX_RSS_KIB       fail if child VmHWM exceeds this (default 57344)
#   SMOKE_WORKDIR           keep artifacts here instead of a fresh mktemp dir
#   SMOKE_KEEP=1            do not delete the work dir on exit
#
# Prints `SMOKE_RESULT key=value ...` and exits 0 only when every check pass.

set -eu

BIN=${1:?usage: pendulum_smoke.sh /path/to/lce}
[ -x "$BIN" ] || { echo "not executable: $BIN" >&2; exit 2; }

CONCURRENCY=${SMOKE_CONCURRENCY:-8}
EXTEND_HOURS=${SMOKE_PRICE_EXTEND_HOURS:-24}
MAX_RSS_KIB=${SMOKE_MAX_RSS_KIB:-57344}
# Cgroup memory is only meaningful when the whole smoke run lives in its own
# dedicated unit (on-device: systemd-run -p MemoryMax=64M ...). Set
# SMOKE_CGROUP_CHECK=1 there; plain CI/dev runs rely on the RSS peak check.
MAX_CGROUP_BYTES=67108864 # 64 MiB, the on-device MemoryMax

if [ -n "${SMOKE_WORKDIR:-}" ]; then
    WORK=$SMOKE_WORKDIR
    mkdir -p "$WORK"
else
    WORK=$(mktemp -d "${TMPDIR:-/tmp}/lce-pendulum-smoke.XXXXXX")
fi
STATE=$WORK/state
mkdir -p "$STATE"
KEEP=${SMOKE_KEEP:-0}
PID=
cleanup() {
    status=$?
    if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then
        kill "$PID" 2>/dev/null || true
        wait "$PID" 2>/dev/null || true
    fi
    if [ "$KEEP" != "1" ]; then
        rm -rf "$WORK"
    fi
    exit $status
}
trap cleanup EXIT INT TERM

# Free loopback ports: probe until connect fails.
base=$((20000 + ($$ % 20000)))
http_port=
tls_port=
i=0
while [ $i -lt 40 ]; do
    candidate=$((base + i * 2))
    if ! curl -s --max-time 1 -o /dev/null "http://127.0.0.1:$candidate/api/v1/role" 2>/dev/null; then
        http_port=$candidate
        tls_port=$((candidate + 1))
        break
    fi
    i=$((i + 1))
done
[ -n "$http_port" ] || { echo "no free loopback ports found" >&2; exit 2; }

# Two deterministic price days (96 quarter-hour slots each), TZ=UTC so the
# binary's local midnight is the UTC midnight we seed.
export TZ=UTC
today=$(date +%F)
tomorrow=$(date -d tomorrow +%F)
today_midnight=$(date -u -d "$today 00:00:00" +%s)
tomorrow_midnight=$(date -u -d "$tomorrow 00:00:00" +%s)
now_epoch=$(date +%s)
write_day() {
    day=$1
    midnight=$2
    path=$3
    {
        printf '{"delivery_area":"SE4","currency":"EUR","today":"%s","tomorrow":null,"version_today":null,"version_tomorrow":null,"fetched_at":%s,"slots":[' \
            "$day" "$now_epoch"
        q=0
        while [ $q -lt 96 ]; do
            start=$((midnight + q * 900))
            eur=$((40 + (q % 24) * 5)) # 40..155 EUR/MWh
            if [ $q -gt 0 ]; then printf ','; fi
            printf '{"start":%s,"eur_mwh":%s}' "$start" "$eur"
            q=$((q + 1))
        done
        printf ']}\n'
    } >"$path"
}
write_day "$today" "$today_midnight" "$STATE/prices-SE4-$today.json"
write_day "$tomorrow" "$tomorrow_midnight" "$STATE/prices-SE4-$tomorrow.json"

cat >"$WORK/config.json" <<EOF
{
  "paths": {"state_dir": "$STATE", "price_cache_days": 7},
  "mqtt": {"broker_url": ""},
  "web": {
    "listen_addr": "127.0.0.1:$tls_port",
    "http_listen_addr": "127.0.0.1:$http_port",
    "standard_ports": false,
    "lan_only": false,
    "live_without_login": true
  },
  "hardware": {
    "simulate": true,
    "bus_enabled": false,
    "can_listen": false,
    "can_poll": false,
    "meter_enabled": false,
    "ev_enabled": false,
    "display_enabled": false,
    "mcu_protocol": false
  },
  "control": {"writes_enabled": false},
  "prices": {"enabled": true, "area": "SE4", "currency": "EUR", "refresh_secs": 3600},
  "solar": {"enabled": false},
  "external_pv": {"enabled": false},
  "policy": {
    "enabled": true,
    "mode": "optimize",
    "sleep": {"enabled": true, "min_slots": 4},
    "optimizer": {
      "planner": "pendulum",
      "price_extend_hours": $EXTEND_HOURS
    }
  },
  "logging": {"otlp_url": ""},
  "vendor_cloud": {"enabled": false},
  "gridrewards": {"enabled": false}
}
EOF

"$BIN" driver --config "$WORK/config.json" --read-only \
    >"$WORK/driver-stdout.log" 2>"$WORK/driver-stderr.log" &
PID=$!

monitor_peak() {
    peak_rss=0
    peak_hwm=0
    cg_rel=$(awk -F: '$1 == "0" { print $3; exit }' /proc/self/cgroup 2>/dev/null || true)
    cg_mem=
    if [ -n "$cg_rel" ] && [ -r "/sys/fs/cgroup$cg_rel/memory.current" ]; then
        cg_mem="/sys/fs/cgroup$cg_rel/memory.current"
    fi
    peak_cgroup=0
    while kill -0 "$PID" 2>/dev/null; do
        rss=$(awk '/^VmRSS:/ { print $2; exit }' "/proc/$PID/status" 2>/dev/null || true)
        hwm=$(awk '/^VmHWM:/ { print $2; exit }' "/proc/$PID/status" 2>/dev/null || true)
        if [ -n "$rss" ] && [ "$rss" -gt "$peak_rss" ]; then peak_rss=$rss; fi
        if [ -n "$hwm" ] && [ "$hwm" -gt "$peak_hwm" ]; then peak_hwm=$hwm; fi
        if [ -n "$cg_mem" ]; then
            cur=$(cat "$cg_mem" 2>/dev/null || true)
            if [ -n "$cur" ] && [ "$cur" -gt "$peak_cgroup" ]; then peak_cgroup=$cur; fi
        fi
        printf '%s\n%s\n%s\n' "$peak_rss" "$peak_hwm" "$peak_cgroup" >"$WORK/peaks"
        sleep 0.05
    done
}
monitor_peak &
MONPID=$!
stop_monitor() {
    kill "$MONPID" 2>/dev/null || true
    wait "$MONPID" 2>/dev/null || true
}

fail() {
    echo "SMOKE_FAIL: $*" >&2
    echo "--- driver stderr (tail) ---" >&2
    tail -n 30 "$WORK/driver-stderr.log" >&2 || true
    stop_monitor
    exit 1
}

# Wait for the plain-HTTP API to answer.
tries=0
while :; do
    code=$(curl -s --max-time 2 -o /dev/null -w '%{http_code}' \
        "http://127.0.0.1:$http_port/api/v1/role" 2>/dev/null || true)
    if [ "$code" = "200" ]; then break; fi
    if ! kill -0 "$PID" 2>/dev/null; then
        fail "driver exited before serving HTTP"
    fi
    tries=$((tries + 1))
    if [ $tries -gt 150 ]; then
        fail "driver did not serve HTTP within 30 s"
    fi
    sleep 0.2
done

# Wait for simulated telemetry (SOC > 0) so the planner has real inputs.
tries=0
while :; do
    live=$(curl -s --max-time 2 "http://127.0.0.1:$http_port/api/v1/live" || true)
    case "$live" in
        *'"soc_percent":0'*|'') ;;
        *) break ;;
    esac
    kill -0 "$PID" 2>/dev/null || fail "driver exited during telemetry wait"
    tries=$((tries + 1))
    if [ $tries -gt 150 ]; then
        fail "simulated telemetry did not appear within 30 s"
    fi
    sleep 0.2
done

# First contact: set the operator password, then log in for a bearer token.
setup_code=$(curl -s --max-time 30 -o "$WORK/setup.json" -w '%{http_code}' \
    -X POST -H 'content-type: application/json' -H 'x-emaldo-local: 1' \
    -d '{"password":"smoke-password-123"}' \
    "http://127.0.0.1:$http_port/api/v1/setup" || true)
if [ "$setup_code" != "200" ]; then
    fail "setup returned $setup_code: $(cat "$WORK/setup.json" 2>/dev/null || true)"
fi
login_code=$(curl -s --max-time 30 -o "$WORK/login.json" -w '%{http_code}' \
    -X POST -H 'content-type: application/json' -H 'x-emaldo-local: 1' \
    -d '{"user":"","password":"smoke-password-123"}' \
    "http://127.0.0.1:$http_port/api/v1/login" || true)
if [ "$login_code" != "200" ]; then
    fail "login returned $login_code: $(cat "$WORK/login.json" 2>/dev/null || true)"
fi
TOKEN=$(sed -n 's/.*"token"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$WORK/login.json")
[ -n "$TOKEN" ] || fail "login reply carried no token"
AUTH="Authorization: Bearer $TOKEN"

planners=$(curl -s --max-time 5 -H "$AUTH" -H 'x-emaldo-local: 1' \
    "http://127.0.0.1:$http_port/api/v1/planners")
printf '%s' "$planners" | grep -q '"id":"pendulum"' || fail "planners list has no pendulum"
printf '%s' "$planners" | grep -q '"id":"dp"' || fail "planners list has no dp"

# preview PAYLOAD BODYFILE -> echoes "CODE TIME"; response body in BODYFILE.
# Concurrent clients must use distinct body files (they race otherwise).
preview_once() {
    payload=$1
    bodyfile=$2
    curl -s --max-time 60 -o "$bodyfile" -w '%{http_code} %{time_total}' \
        -X POST -H 'content-type: application/json' -H 'x-emaldo-local: 1' -H "$AUTH" \
        -d "$payload" \
        "http://127.0.0.1:$http_port/api/v1/preview"
}
check_pendulum_body() {
    bodyfile=$1
    grep -q '"plannable":true' "$bodyfile" || return 1
    grep -q '"plannable":false' "$bodyfile" && return 1
    grep -q 'pendulum dp:' "$bodyfile" || return 1
    grep -q '"power_w"' "$bodyfile" || return 1
    return 0
}

# Prices are published to telemetry slightly after the API answers; wait for
# a real DP preview to become plannable before timing Pendulum.
tries=0
while :; do
    res=$(preview_once '{"planner":"dp","mode":"optimize"}' "$WORK/preview-body.json")
    code=${res%% *}
    if [ "$code" = "200" ] && grep -q '"plannable":true' "$WORK/preview-body.json"; then
        break
    fi
    kill -0 "$PID" 2>/dev/null || fail "driver exited while waiting for prices"
    tries=$((tries + 1))
    if [ $tries -gt 120 ]; then
        fail "prices never became plannable for previews"
    fi
    sleep 0.5
done

# Warm-up + sequential timings (default step 10, then minimum step 5).
sequential_times()
{
    step=$1
    runs=$2
    n=0
    while [ $n -lt $runs ]; do
        attempt=0
        while :; do
            res=$(preview_once "{\"planner\":\"pendulum\",\"mode\":\"optimize\",\"settings\":{\"option_step_bins\":$step}}" "$WORK/preview-body.json")
            code=${res%% *}
            time_s=${res#* }
            if [ "$code" = "409" ]; then
                sleep 0.1
                attempt=$((attempt + 1))
                if [ $attempt -gt 100 ]; then fail "preview stayed busy (409) for 10 s"; fi
                continue
            fi
            break
        done
        if [ "$code" != "200" ]; then fail "preview returned $code"; fi
        check_pendulum_body "$WORK/preview-body.json" || fail "pendulum preview body invalid (step $step)"
        printf '%s\n' "$time_s"
        n=$((n + 1))
    done
}
times10=$(sequential_times 10 5 | sort -n)
times5=$(sequential_times 5 3 | sort -n)
summarize() {
    # stdin: sorted seconds; prints "min=… median=… max=…"
    awk 'NR==1 { min = $1 } { values[NR] = $1 } END {
        if (NR % 2 == 1) median = values[(NR + 1) / 2];
        else median = (values[NR / 2] + values[NR / 2 + 1]) / 2;
        printf "min=%.3f median=%.3f max=%.3f", min * 1000, median * 1000, values[NR] * 1000
    }'
}
stats10=$(printf '%s\n' "$times10" | summarize)
stats5=$(printf '%s\n' "$times5" | summarize)

# Extreme sleep-run memory/limit edge via the live config API.
cfg_code=$(curl -s --max-time 5 -o "$WORK/cfg-10000.json" -w '%{http_code}' \
    -X POST -H 'content-type: application/json' -H 'x-emaldo-local: 1' -H "$AUTH" \
    -d '{"policy.sleep.min_slots":10000}' \
    "http://127.0.0.1:$http_port/api/v1/config" || true)
if [ "$cfg_code" != "200" ]; then fail "config min_slots=10000 returned $cfg_code"; fi
res=$(preview_once '{"planner":"pendulum","mode":"optimize"}' "$WORK/preview-body.json")
code=${res%% *}
if [ "$code" = "409" ]; then
    sleep 0.2
    res=$(preview_once '{"planner":"pendulum","mode":"optimize"}')
    code=${res%% *}
fi
[ "$code" = "200" ] || fail "min_slots=10000 preview returned $code"
check_pendulum_body "$WORK/preview-body.json" || fail "min_slots=10000 preview body invalid"
slots_10000=$(grep -o '"start"' "$WORK/preview-body.json" | wc -l | tr -d ' ')
cfg_code=$(curl -s --max-time 5 -o /dev/null -w '%{http_code}' \
    -X POST -H 'content-type: application/json' -H 'x-emaldo-local: 1' -H "$AUTH" \
    -d '{"policy.sleep.min_slots":4}' \
    "http://127.0.0.1:$http_port/api/v1/config" || true)
[ "$cfg_code" = "200" ] || fail "config min_slots reset returned $cfg_code"

# Concurrent previews: each client retries 409 (coalesced) until it gets its
# own plan; nothing may queue behind the single-flight lock for the whole run.
# The smoke instance's policy loop is disabled first so the *preview* path is
# measured without the live policy tick re-planning Pendulum every second on
# the i.MX6 (the sequential timings above already ran under that worst-case
# contention; previews ignore `policy.enabled` and still plan explicitly).
cfg_code=$(curl -s --max-time 30 -o /dev/null -w '%{http_code}' \
    -X POST -H 'content-type: application/json' -H 'x-emaldo-local: 1' -H "$AUTH" \
    -d '{"policy.enabled":false}' \
    "http://127.0.0.1:$http_port/api/v1/config" || true)
[ "$cfg_code" = "200" ] || fail "config policy.enabled=false returned $cfg_code"
concurrency_started=$(date +%s%N)
conc_i=0
pids=
while [ $conc_i -lt "$CONCURRENCY" ]; do
    (
        n=0
        while :; do
            res=$(preview_once '{"planner":"pendulum","mode":"optimize"}' "$WORK/preview-body-$conc_i.json")
            code=${res%% *}
            time_s=${res#* }
            if [ "$code" = "409" ]; then
                sleep 0.1
                n=$((n + 1))
                if [ $n -gt 200 ]; then echo "BUSY_TIMEOUT" >"$WORK/conc-$conc_i.out"; exit 0; fi
                continue
            fi
            if [ "$code" != "200" ] || ! check_pendulum_body "$WORK/preview-body-$conc_i.json"; then
                echo "FAIL:$code" >"$WORK/conc-$conc_i.out"
                exit 0
            fi
            echo "OK:$time_s" >"$WORK/conc-$conc_i.out"
            exit 0
        done
    ) &
    pids="$pids $!"
    conc_i=$((conc_i + 1))
done
conc_i=0
for pid in $pids; do
    wait "$pid" || true
    out=$(cat "$WORK/conc-$conc_i.out" 2>/dev/null || true)
    case "$out" in
        OK:*) ;;
        BUSY_TIMEOUT) fail "concurrent preview $conc_i stayed busy" ;;
        *) fail "concurrent preview $conc_i failed: ${out:-no result}" ;;
    esac
    conc_i=$((conc_i + 1))
done
concurrency_wall_ms=$((($(date +%s%N) - concurrency_started) / 1000000))

kill -0 "$PID" 2>/dev/null || fail "driver exited during smoke"
stop_monitor
peak_rss=$(sed -n '1p' "$WORK/peaks" 2>/dev/null || echo 0)
peak_hwm=$(sed -n '2p' "$WORK/peaks" 2>/dev/null || echo 0)
peak_cgroup=$(sed -n '3p' "$WORK/peaks" 2>/dev/null || echo 0)
: "${peak_rss:=0}"; : "${peak_hwm:=0}"; : "${peak_cgroup:=0}"

if [ "$peak_hwm" -gt "$MAX_RSS_KIB" ]; then
    fail "peak child RSS ${peak_hwm} KiB exceeds limit ${MAX_RSS_KIB} KiB"
fi
if [ "${SMOKE_CGROUP_CHECK:-0}" = "1" ] && [ "$peak_cgroup" -gt "$MAX_CGROUP_BYTES" ]; then
    fail "peak cgroup memory ${peak_cgroup} B exceeds 64 MiB"
fi

echo "SMOKE_RESULT binary=$BIN"
echo "SMOKE_RESULT pendulum_step10_ms $stats10"
echo "SMOKE_RESULT pendulum_step5_ms $stats5"
echo "SMOKE_RESULT slots_min_slots_10000 $slots_10000"
echo "SMOKE_RESULT concurrency=$CONCURRENCY wall_ms=$concurrency_wall_ms"
echo "SMOKE_RESULT peak_vmrss_kib=$peak_rss peak_vmhwm_kib=$peak_hwm"
echo "SMOKE_RESULT peak_cgroup_bytes=$peak_cgroup limit_bytes=$MAX_CGROUP_BYTES"
echo "SMOKE_RESULT price_extend_hours=$EXTEND_HOURS"
echo "SMOKE_RESULT concurrency_policy_enabled=false"
echo "SMOKE_PASS"
