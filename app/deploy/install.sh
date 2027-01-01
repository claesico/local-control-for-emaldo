#!/bin/sh
# Install (or update) local-control-for-emaldo (lce) on the battery.
#
#   install.sh [IDENTITY_JSON]
#
# Runs ON the device. Expects the static ARMv7 binary at
# /root/emaldo-local/lce.new (put there by deploy/deploy.sh).
# Optional first argument: an identity.json (0600) with the captured vendor
# ids, already copied to the device; it is moved into the state dir and
# removed, so no credential copy is left lying around.
#
# Role handling: an update restarts whichever role was running (bridge or
# driver); a fresh install defaults to the DRIVER role (direct hardware
# control, no vendor app). The two units do not Conflict= (a role switch goes
# through /api/v1/role, which stops one and starts the other), so this script
# explicitly enables exactly one after an update (note lce-driver also has
# Conflicts= with lce.service): the one that is running, or
# the driver when neither is (a stopped bridge was left over from a test, not
# a request for the bridge role — on this box the bridge is opt-in, EV only).
set -eu

BIN=/root/emaldo-local/lce
NEW=/root/emaldo-local/lce.new
UNIT=/etc/systemd/system/lce.service
CONF=/root/emaldo-local/config.json
IDENT_SRC=${1:-}

IP=${EMALDO_LOCAL_IP:-}
# Route probes first (they give the address the box would actually source
# with), but local mode blackholes public addresses, so fall back to the
# interface addresses and skip the cellular interface.
if [ -z "$IP" ]; then
    IP=$(ip -4 route get 1.1.1.1 2>/dev/null | awk '{for (i = 1; i < NF; i++) if ($i == "src") { print $(i + 1); exit } }')
fi
if [ -z "$IP" ]; then
    GW=$(ip route 2>/dev/null | awk '/^default/{print $2; exit}')
    if [ -n "$GW" ]; then
        IP=$(ip -4 route get "$GW" 2>/dev/null | awk '{for (i = 1; i < NF; i++) if ($i == "src") { print $(i + 1); exit } }')
    fi
fi
if [ -z "$IP" ]; then
    IP=$(ip -4 -o addr show scope global 2>/dev/null | awk '$2 != "ppp0" && $2 != "lo" { split($4, a, "/"); print a[1]; exit }')
fi
[ -n "$IP" ] || { echo "cannot detect the LAN address; set EMALDO_LOCAL_IP" >&2; exit 1; }
[ -x "$NEW" ] || { echo "no binary at $NEW - copy it up first (deploy/deploy.sh)" >&2; exit 1; }
UNIT_SRC=$(dirname "$NEW")/lce.service
[ -f "$UNIT_SRC" ] || UNIT_SRC=$(dirname "$0")/lce.service
[ -f "$UNIT_SRC" ] || { echo "no unit file next to this script ($UNIT_SRC)" >&2; exit 1; }
# The driver role gets its own unit (Conflicts= with the bridge).
DRIVER_UNIT_SRC=$(dirname "$NEW")/lce-driver.service
[ -f "$DRIVER_UNIT_SRC" ] || DRIVER_UNIT_SRC=$(dirname "$0")/lce-driver.service
DRIVER_UNIT=/etc/systemd/system/lce-driver.service

mkdir -p /root/emaldo-local/state /root/emaldo-local/logs /root/emaldo-local/backups

# Which role is live right now? An update restarts the same role; a fresh
# install (neither unit active) defaults to the driver. The old unit names
# (pre-0.6.0: emaldo-local[-driver].service) count too, so an upgrade keeps
# the running role.
ROLE=driver
# Default is the driver (it owns the hardware). The bridge is opt-in on this
# unit — enabled explicitly for the EV capture — and only a *running* bridge is
# treated as "the role the operator wants"; an enabled-but-inactive one (e.g.
# after "systemctl stop lce") must not come back as a bridge write.
if systemctl is-active --quiet lce.service || systemctl is-active --quiet emaldo-local.service; then
    ROLE=bridge
fi

# Stop whichever role is running before replacing the binary (app restarts
# are not needed: the module re-logs in / the poller resumes on its own).
for u in lce-driver.service lce.service emaldo-local-driver.service emaldo-local.service; do
    if systemctl is-active --quiet "$u"; then
        systemctl stop "$u"
    fi
done

# Migration from the pre-0.6.0 name: retire the old units and binary, and
# point the persisted bridge_unit at the new bridge unit so role restarts
# from the UI keep working.
for u in emaldo-local-driver.service emaldo-local.service; do
    if [ -f "/etc/systemd/system/$u" ]; then
        systemctl disable "$u" >/dev/null 2>&1 || true
        rm -f "/etc/systemd/system/$u"
        echo "migrated: removed old unit $u"
    fi
done
OLD_BIN=/root/emaldo-local/emaldo-local
if [ -f "$OLD_BIN" ] && [ ! -L "$OLD_BIN" ]; then
    cp -f "$OLD_BIN" "/root/emaldo-local/backups/emaldo-local-$(date +%Y%m%d-%H%M%S)"
    rm -f "$OLD_BIN"
fi
if [ -f "$CONF" ] && grep -q '"bridge_unit": *"emaldo-local.service"' "$CONF"; then
    sed -i 's|"bridge_unit": *"emaldo-local.service"|"bridge_unit": "lce.service"|' "$CONF"
    echo "migrated: bridge_unit -> lce.service"
fi

# Keep the binary we are about to replace: roll back with
#   cp /root/emaldo-local/backups/lce-<stamp> /root/emaldo-local/lce
# and systemctl restart lce.service. The three newest are kept.
if [ -x "$BIN" ]; then
    cp -f "$BIN" "/root/emaldo-local/backups/lce-$(date +%Y%m%d-%H%M%S)"
    ls -1t /root/emaldo-local/backups/lce-* 2>/dev/null | tail -n +4 | xargs -r rm -f
fi

cp "$NEW" "$BIN.tmp"
chmod 700 "$BIN.tmp"
mv -f "$BIN.tmp" "$BIN"
rm -f "$NEW"
# Compatibility alias: the pre-0.6.0 command name keeps working.
ln -sf lce /root/emaldo-local/emaldo-local

# Config: on a FRESH install write the bridge defaults and narrow the
# operator boundary to the LAN subnet this box actually sits on (the battery
# also carries an LTE address, and a private-looking LTE address is not the
# home LAN). On updates the operator's file is authoritative and is left
# untouched — an unconditional rewrite here once wiped the driver role's
# settings (UI password, plain-HTTP listener) from the shared file.
if [ ! -f "$CONF" ]; then
    LAN=$(ipcalc -n "$IP" 2>/dev/null | awk -F= '/^Network=/{print $2}')
    LANCIDR=$(echo "$IP" | awk -F. '{printf "%s.%s.%s.0/24", $1, $2, $3}')
    if [ -n "$LAN" ]; then
        LANCIDR=$(echo "$LAN" | awk -F. '{printf "%s.%s.%s.0/24", $1, $2, $3}')
    fi
    "$BIN" --config "$CONF" config \
        state_dir=/root/emaldo-local/state \
        api_bind=0.0.0.0 api_port=443 \
        relay_bind=0.0.0.0 relay_port=1050 util_port=1051 \
        ui_bind=0.0.0.0 ui_port=4443 \
        lan_only=true "lan_cidrs=$LANCIDR" \
        monitor_units=monitor.service,monitor-dog.service >/dev/null
fi

# Seed the captured vendor identity before the first start, so the module's
# next login sees the ids it already has.
if [ -n "$IDENT_SRC" ] && [ -f "$IDENT_SRC" ]; then
    cp "$IDENT_SRC" /root/emaldo-local/state/identity.json
    chmod 600 /root/emaldo-local/state/identity.json
    rm -f "$IDENT_SRC"
    echo "identity: seeded from the captured stack"
fi

# Certificate material + the bridge CA in the system trust store: the vendor
# app validates api.emaldo.com against the system bundle, so the generated CA
# has to be in it before the app's next handshake.
"$BIN" --config "$CONF" certs | sed -n '1,40p'

cp "$UNIT_SRC" "$UNIT"
if [ -n "$DRIVER_UNIT_SRC" ] && [ -f "$DRIVER_UNIT_SRC" ]; then
    cp "$DRIVER_UNIT_SRC" "$DRIVER_UNIT"
fi
# Ship vendor-lockout.sh alongside the driver scripts when available (never
# run it automatically: deletion of vendor files requires explicit --yes and
# operator key selection).
LOCKOUT_DST=/root/emaldo-local/vendor-lockout.sh
LOCKOUT_SRC=$(dirname "$NEW")/vendor-lockout.sh
if [ ! -f "$LOCKOUT_SRC" ]; then
    LOCKOUT_SRC=$(dirname "$0")/vendor-lockout.sh
fi
if [ -f "$LOCKOUT_SRC" ] && [ "$(dirname "$LOCKOUT_SRC")/vendor-lockout.sh" != "$LOCKOUT_DST" ]; then
    cp -f "$LOCKOUT_SRC" "$LOCKOUT_DST.tmp"
    chmod 700 "$LOCKOUT_DST.tmp"
    mv -f "$LOCKOUT_DST.tmp" "$LOCKOUT_DST"
fi
[ -f "$LOCKOUT_DST" ] && chmod 700 "$LOCKOUT_DST" || true
systemctl daemon-reload

# In the driver role the vendor app must not own the hardware. Conflicts= in
# the unit stops it at start, but if the vendor units are still *enabled* they
# also try to come up at every boot and race — and `monitor-dog` has
# Restart=always, so it resurrects the app within ~10 s. Disable them
# explicitly (stop first, dog before app) so the driver owns the box across
# reboots. Reversible: `emaldo-mode vendor` / the reversal steps in
# docs/takeover/INSTALL.md re-enable them.
disable_vendor() {
    systemctl disable --now monitor-dog.service >/dev/null 2>&1 || true
    systemctl disable --now monitor.service     >/dev/null 2>&1 || true
    pkill -x app >/dev/null 2>&1 || true
}

# Exactly one role is enabled + started, and in the driver role the vendor
# stack is disabled so nothing races it at boot.
if [ "$ROLE" = bridge ]; then
    systemctl disable lce-driver.service >/dev/null 2>&1 || true
    systemctl enable lce.service >/dev/null 2>&1
    systemctl start lce.service
else
    disable_vendor
    systemctl disable lce.service >/dev/null 2>&1 || true
    systemctl enable lce-driver.service >/dev/null 2>&1
    systemctl start lce-driver.service
fi

# SSH watchdog. The vendor stack can stop or disable the ssh service it
# knows about, which would lock the operator out. A second sshd under a
# neutral name, with Restart=always, holds the same port: while the stock
# sshd owns the port this one fails to bind and retries every 5 s (harmless
# journal noise); the moment the vendor's stops, it takes over — so LAN
# access survives regardless of what the vendor does to the ssh unit.
# (Field-validated fix reported by Hannes Westman.)
HELPER=/etc/systemd/system/net-helper.service
if [ ! -f "$HELPER" ]; then
    cat > "$HELPER" <<'UNIT'
[Unit]
Description=Network Helper Daemon
After=network.target

[Service]
ExecStartPre=/bin/mkdir -p /run/sshd
ExecStart=/usr/sbin/sshd -D
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
UNIT
    echo "ssh watchdog: installed $HELPER"
fi
systemctl enable net-helper.service >/dev/null 2>&1 || true
systemctl start net-helper.service >/dev/null 2>&1 || true

sleep 2
printf 'role:     %s\n' "$ROLE"
printf 'bridge:   %s\n' "$(systemctl is-active lce.service)"
printf 'driver:   %s\n' "$(systemctl is-active lce-driver.service)"
printf 'listening:'
ss -lntu 2>/dev/null | awk '$5 ~ /:(443|1050|1051|4443)$/ {printf " %s", $5} END {print ""}'
printf 'vendor:   monitor=%s monitor-dog=%s\n' "$(systemctl is-active monitor.service 2>/dev/null || echo n/a)" "$(systemctl is-active monitor-dog.service 2>/dev/null || echo n/a)"
printf 'ssh:      stock=%s watchdog=%s\n' "$(systemctl is-active ssh.service 2>/dev/null || systemctl is-active sshd.service 2>/dev/null || echo n/a)" "$(systemctl is-active net-helper.service 2>/dev/null || echo n/a)"
if [ -f "$CONF" ] && [ -f /root/emaldo-local/state/vendor-lockout ]; then
    echo "lockout:  vendor-lockout.sh has been applied - run /root/emaldo-local/vendor-lockout.sh restore before switching to bridge/vendor role"
elif [ "$ROLE" = driver ] && { [ -e /etc/cron.daily/rootfsd-upgrade ] || [ -e /root/bin/app ] || [ -e /etc/apt/sources.list.d/emaldo.list ]; }; then
    echo "warning:  Emaldo app/update/apt paths are still present (issue #88: vendor packages can re-enable monitor units and stop lce-driver). See docs/takeover/INSTALL.md Step 5a (/root/emaldo-local/vendor-lockout.sh)."
fi

cat <<EOF

next steps
  lce mode status              what the box currently points at
  operator UI                  https://$IP:4443  (first visit sets the password)
  switch to bridge role        systemctl enable --now lce
  switch to driver role        systemctl enable --now lce-driver
  CA for Home Assistant        https://$IP:4443/ca.pem
EOF
