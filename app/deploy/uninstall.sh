#!/bin/sh
# Take the bridge out of the data path and remove it.
#
#   uninstall.sh            vendor mode + stop/disable/remove the units and the
#                           bridge CA; state (config, users, certs, logs,
#                           backups) stays on disk. Handles both the current
#                           (lce) and the pre-0.6.0 (emaldo-local) unit names.
#   uninstall.sh --purge    also delete /root/emaldo-local.
#
# /root/db is never touched. Stops lce-driver first, then asks lce mode vendor
# to restore the vendor/bridge path; vendor supervisor unit files are not deleted.
# Refuses to run if vendor-lockout.sh deleted /root/bin/app until vendor files are
# restored from backup (protects against leaving neither controller running).
set -eu

BIN=/root/emaldo-local/lce
[ -x "$BIN" ] || BIN=/root/emaldo-local/emaldo-local
CONF=/root/emaldo-local/config.json
CA=/usr/local/share/ca-certificates/emaldo-local.crt

# Never uninstall/remove the driver while vendor-lockout.sh has deleted the
# vendor controller and left nothing to take over the battery; and never let
# --purge wipe the lockout backups needed for reversal.
if [ -f /root/emaldo-local/state/vendor-lockout ] && [ ! -e /root/bin/app ]; then
    echo "refusing uninstall: vendor lockout is active and /root/bin/app is deleted." >&2
    echo "First run vendor-lockout.sh restore --from <backup-dir> --yes --archive <device-rootfs.tar> and verify the vendor stack (or another controller) is running; see docs/takeover/INSTALL.md Step 7." >&2
    exit 1
fi

# Stop lce-driver BEFORE any mode vendor call: lce mode vendor restarts monitor
# units, and lce-driver's Conflicts= would otherwise race with them.
if [ -e /etc/systemd/system/lce-driver.service ] || [ -L /etc/systemd/system/lce-driver.service ]; then
    systemctl stop lce-driver.service >/dev/null 2>&1 || true
fi

if [ -x "$BIN" ]; then
    "$BIN" --config "$CONF" mode vendor || true
fi

for u in lce-driver.service lce.service emaldo-local-driver.service emaldo-local.service; do
    if [ -e "/etc/systemd/system/$u" ] || [ -L "/etc/systemd/system/$u" ]; then
        systemctl stop "$u" || true
        systemctl disable "$u" || true
        rm -f "/etc/systemd/system/$u"
    fi
done
systemctl daemon-reload

if [ -f "$CA" ]; then
    rm -f "$CA"
    update-ca-certificates >/dev/null 2>&1 || true
    echo "trust: bridge CA removed"
fi

if [ "${1:-}" = "--purge" ]; then
    rm -rf /root/emaldo-local
    echo "state: /root/emaldo-local removed"
else
    echo "state: kept in /root/emaldo-local (config, users, certs, logs, backups)"
fi

printf 'hosts pins left: %s\n' "$(grep -c 'api.emaldo.com' /etc/hosts || true)"
printf 'app:             %s\n' "$(systemctl is-active monitor.service 2>/dev/null || echo unknown)"
