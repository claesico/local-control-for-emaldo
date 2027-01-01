#!/bin/sh
# Lock a Power Core running Local Driver against Emaldo package updates and
# vendor remote/hardware control, and switch APT to official Debian sources.
#
# Destructive by design: after deleting vendor executables, a full rootfs backup
# is the way back to stock vendor files (see docs/takeover/INSTALL.md).
#
#   vendor-lockout.sh apply --yes \
#       (--keep-pubkey /path/owner.pub [--keep-pubkey ...] | --keep-all-root-keys) \
#       [--keep-vendor-cloud] [--keep-access-tunnel] [--skip-apt-update]
#   vendor-lockout.sh status
#   vendor-lockout.sh restore --from BACKUP_DIR --yes [--archive device-rootfs.tar]
#
# All commands accept --root DIR to operate on an offline mounted rootfs (or for
# tests). With --root other than / no systemctl/apt/apt-mark/sshd/usermod or
# network commands are run on the host.

set -eu

PROG=${0##*/}
MARK_BEGIN='# >>> lce vendor-lockout >>>'
MARK_END='# <<< lce vendor-lockout <<<'
SSHD_DROPIN=/etc/ssh/sshd_config.d/00-lce-takeover.conf
STATE_FILE=/root/emaldo-local/state/vendor-lockout
NOOP_MARK='# lce vendor-lockout: disabled maintainer script'

VENDOR_BINS="/root/bin/app /root/bin/monitor /root/bin/monitor-dog /root/bin/ota"
# iot-v2-release postinst installs standalone copies into /usr/bin outside dpkg
# .list manifests and links cron.daily/rootfsd-upgrade -> /usr/bin/rootfsd-upgrade.
ROOTFSD_FILES="/etc/cron.daily/rootfsd-upgrade /usr/bin/rootfsd-upgrade /usr/bin/rootfsd-downgrade /usr/bin/rootfsd-check /usr/bin/rootfsd-common /opt/emaldo/release/rootfsd-upgrade /opt/emaldo/release/rootfsd-downgrade /opt/emaldo/release/rootfsd-check /opt/emaldo/release/rootfsd-common /usr/bin/rootfs-manager /etc/opkg/opkg.conf"
# Older local takeovers renamed (rather than deleted) vendor supervisor
# binaries to *.disabled; still executable files that must not come back.
# Backed up in config-backup.tar (not deleted-files.txt, since a pre-takeover
# full rootfs archive contains monitor, not monitor.disabled).
STAGED_VENDOR_FILES="/root/bin/monitor.disabled /root/bin/monitor-dog.disabled"

# OTA/package download names: safe to pin even when vendor_cloud stays enabled
# (vendor_cloud uses api/dp/ems/mqtt1 and E2E relay, never files.*).
DOWNLOAD_HOSTS="files.emaldo.com files.oms.emaldo.com files.digi.iot.emaldo.com doh.emaldo.com"
CLOUD_HOSTS="api.emaldo.com dp.emaldo.com e2e2.emaldo.com e2e.emaldo.com ems.emaldo.com mqtt1.emaldo.com uac.emaldo.com s.emaldo.com dou.emaldo.com"

# Never listed here on purpose: networks/netctl, mcu_driver.ko, watchdog.service,
# cabinet, Wi-Fi/AIC modules, /etc/hps, /opt/emaldo/info, resolv.conf (unless
# repairing a dead 127.0.0.1 bridge resolver pin), api.dinsafer.com.

usage() {
    cat >&2 <<EOF
Usage:
  $PROG apply --yes (--keep-pubkey FILE [--keep-pubkey ...] | --keep-all-root-keys)
                [--keep-vendor-cloud] [--keep-access-tunnel] [--skip-apt-update] [--root DIR]
  $PROG status [--root DIR]
  $PROG restore --from BACKUP_DIR --yes [--archive device-rootfs.tar] [--root DIR]
EOF
    exit 2
}

ROOT=/
OFFLINE=0
ASSUME_YES=0
KEEP_ALL_ROOT_KEYS=0
KEEP_PUBKEYS=""
KEEP_VENDOR_CLOUD=0
KEEP_ACCESS_TUNNEL=0
SKIP_APT_UPDATE=0
RESTORE_FROM=""
RESTORE_ARCHIVE=""

ACTION=""
if [ "${VENDOR_LOCKOUT_LIB_ONLY:-0}" != "1" ]; then
    [ $# -gt 0 ] || usage
    ACTION=$1
    shift
    case "$ACTION" in apply|status|restore) ;; *) usage ;; esac

    while [ $# -gt 0 ]; do
        case "$1" in
            --yes) ASSUME_YES=1 ;;
            --root)
                [ $# -ge 2 ] || usage
                ROOT=$2
                shift
                ;;
            --keep-pubkey)
                [ $# -ge 2 ] || usage
                if [ -z "$KEEP_PUBKEYS" ]; then
                    KEEP_PUBKEYS=$2
                else
                    KEEP_PUBKEYS="$KEEP_PUBKEYS
$2"
                fi
                shift
                ;;
            --keep-all-root-keys) KEEP_ALL_ROOT_KEYS=1 ;;
            --keep-vendor-cloud) KEEP_VENDOR_CLOUD=1 ;;
            --keep-access-tunnel) KEEP_ACCESS_TUNNEL=1 ;;
            --skip-apt-update) SKIP_APT_UPDATE=1 ;;
            --from)
                [ $# -ge 2 ] || usage
                RESTORE_FROM=$2
                shift
                ;;
            --archive)
                [ $# -ge 2 ] || usage
                RESTORE_ARCHIVE=$2
                shift
                ;;
            *) usage ;;
        esac
        shift
    done
fi

ROOT=${ROOT%/}
[ -n "$ROOT" ] || ROOT=/
if [ "$ROOT" = "/" ]; then OFFLINE=0; else OFFLINE=1; fi
# Procfs mount point (override only used by tests of process-matching helpers).
PROC_ROOT=${PROC_ROOT:-/proc}

target() {
    case "$1" in /*) ;; *) echo "internal non-absolute path: $1" >&2; return 1 ;; esac
    if [ "$ROOT" = "/" ]; then
        printf '%s' "$1"
    else
        printf '%s%s' "$ROOT" "$1"
    fi
}

# Strip the root prefix from a path produced by target().
under_root_to_abs() {
    # Strip the root prefix from a path produced by target().
    if [ "$ROOT" = "/" ]; then
        printf '%s\n' "$1"
    else
        printf '/%s\n' "${1#"$ROOT"/}"
    fi
}


BACKUP_DIR=""
TMP_WORK=$(mktemp -d "${TMPDIR:-/tmp}/lce-lockout.XXXXXX")
STAGE_DIR=""
STAGE_PAYLOAD=""

cleanup() {
    if [ -n "$STAGE_DIR" ] && [ -d "$STAGE_DIR" ]; then rm -rf "$STAGE_DIR" || true; fi
    if [ -n "$STAGE_PAYLOAD" ] && [ -d "$STAGE_PAYLOAD" ]; then rm -rf "$STAGE_PAYLOAD" || true; fi
    if [ -n "$TMP_WORK" ] && [ -d "$TMP_WORK" ]; then rm -rf "$TMP_WORK" || true; fi
    return 0
}
trap cleanup 0
trap 'exit 1' 1 2 15

die() {
    echo "ERROR: $*" >&2
    exit 1
}

note() {
    printf '%s\n' "$*"
}

# lsattr works on non-symlinks (files and directories). Missing lsattr => treat
# as not immutable rather than failing normal temp/test filesystems.
is_immutable() {
    local flags
    [ -e "$1" ] || return 1
    [ ! -L "$1" ] || return 1
    command -v lsattr >/dev/null 2>&1 || return 1
    flags=$(lsattr -d "$1" 2>/dev/null | awk 'NR==1 {print $1}') || return 1
    case "$flags" in *i*) return 0 ;; esac
    return 1
}

# Clear immutable flag and remember the root-absolute path so the end of apply
# (and restore) can put it back if the object still exists.
clear_immutable() {
    local abs full
    abs=$1
    full=$(target "$abs")
    if is_immutable "$full"; then
        if [ -n "$BACKUP_DIR" ] && [ -f "$BACKUP_DIR/immutable.txt" ]; then
            grep -Fxq "$abs" "$BACKUP_DIR/immutable.txt" 2>/dev/null \
                || printf '%s\n' "$abs" >> "$BACKUP_DIR/immutable.txt"
        fi
        chattr -i "$full" >/dev/null 2>&1 || die "could not clear immutable flag on $abs"
        is_immutable "$full" && die "immutable flag still set on $abs"
    fi
    return 0
}

reapply_immutable() {
    local IFS full
    [ -n "$BACKUP_DIR" ] && [ -f "$BACKUP_DIR/immutable.txt" ] || return 0
    while IFS= read -r abs; do
        [ -n "$abs" ] || continue
        full=$(target "$abs")
        [ -e "$full" ] || continue
        if ! is_immutable "$full"; then
            chattr +i "$full" >/dev/null 2>&1 \
                || echo "WARNING: could not re-apply immutable flag on $abs" >&2
        fi
    done < "$BACKUP_DIR/immutable.txt"
}

# Write $1 (source temp file) into root-absolute $2 without replacing its
# inode (preserves owner/mode on existing files; chmod sets requested mode).
write_in_place() {
    local src abs mode full
    src=$1
    abs=$2
    mode=$3
    full=$(target "$abs")
    [ ! -L "$full" ] || die "refusing to write through symlink $abs"
    mkdir -p "$(dirname "$full")"
    clear_immutable "$abs"
    cat "$src" > "$full"
    chmod "$mode" "$full"
}

unlink_abs() {
    local abs full parent_abs
    abs=$1
    full=$(target "$abs")
    if [ -e "$full" ] || [ -L "$full" ]; then
        parent_abs=$(dirname "$abs")
        clear_immutable "$parent_abs"
        clear_immutable "$abs"
        rm -f "$full"
        { [ ! -e "$full" ] && [ ! -L "$full" ]; } \
            || die "could not delete $abs"
    fi
}

is_safe_user() {
    printf '%s\n' "$1" | grep -Eq '^[a-z_][a-z0-9_-]*$'
}

# Print usernames that look like vendor diagnostic access accounts:
# GECOS diagchan_managed, name emaldodiag, or a diagchan-<user> sudoers file.
# Only uid >= 1000 accounts qualify (never root or system accounts).
diag_users_from() {
    local pw sd b IFS u f
    pw=$(target /etc/passwd)
    sd=$(target /etc/sudoers.d)
    [ -f "$pw" ] || return 0
    awk -F: '$3+0 >= 1000 && ($5 == "diagchan_managed" || $1 == "emaldodiag") {print $1}' "$pw"
    if [ -d "$sd" ]; then
        for f in "$sd"/diagchan-*; do
            [ -f "$f" ] || continue
            b=${f##*/diagchan-}
            printf '%s\n' "$b"
        done
    fi | while IFS= read -r u; do
        if is_safe_user "$u"; then
            awk -F: -v u="$u" '$1 == u && $3+0 >= 1000 {found=1} END {exit !found}' "$pw" \
                && printf '%s\n' "$u"
        fi
    done | sort -u
}

# Key material lines ("type base64") extracted from a pubkey or authorized_keys
# file. Handles authorized_keys options before key type.
key_type_blob_lines() {
    awk '
        /^[ \t]*(#|$)/ { next }
        {
            for (i = 1; i < NF; i++) {
                if ($i ~ /^(ssh-|ecdsa-|sk-)/ && $(i+1) ~ /^[A-Za-z0-9+\/=]+$/ && length($(i+1)) > 20) {
                    print $i " " $(i+1)
                    break
                }
            }
        }
    ' "$1"
}

validate_pubkey_file() {
    local f IFS
    f=$1
    [ -f "$f" ] || die "public key file not found: $f"
    key_type_blob_lines "$f" > "$TMP_WORK/pub-lines.$$"
    [ -s "$TMP_WORK/pub-lines.$$" ] || die "no SSH public key found in $f"
    while IFS= read -r line; do
        printf '%s\n' "$line" | ssh-keygen -lf - >/dev/null 2>&1 \
            || die "invalid SSH public key in $f"
    done < "$TMP_WORK/pub-lines.$$"
}

# Unit files we delete: explicit vendor unit names (except optional kept tunnel),
# dc-* diagchan units, and units with ExecStart lines running deleted vendor
# executables or rootfsd scripts. Never lce* or net-helper.
unit_is_dangerous_vendor() {
    local base rel found
    base=${1##*/}
    rel=${1#*/systemd/system/}
    case "$rel" in */*) return 1 ;; esac   # immediate unit files only
    case "$base" in
        lce.service|lce-driver.service|net-helper.service) return 1 ;;
        monitor.service|monitor-dog.service) return 0 ;;
        emaldo-access.service) [ "$KEEP_ACCESS_TUNNEL" = 0 ] && return 0 || return 1 ;;
        dc-*.service) return 0 ;;
    esac
    [ -f "$1" ] || return 1
    awk '
        /^Exec(Start|StartPre|StartPost)=/ {
            if (index($0, "/root/bin/app") || index($0, "/root/bin/monitor") ||
                index($0, "/root/bin/ota") || index($0, "rootfsd-")) found=1
        }
        END { exit !found }
    ' "$1"
}

collect_unit_files() {
    local d IFS sub
    for sub in etc/systemd/system lib/systemd/system usr/lib/systemd/system run/systemd/system; do
        d=$(target "/$sub")
        [ -d "$d" ] || continue
        find "$d" -mindepth 1 -maxdepth 1 \( -type f -o -type l \) \
            \( -name '*.service' -o -name '*.timer' -o -name '*.socket' \) 2>/dev/null
    done | while IFS= read -r f; do
        if unit_is_dangerous_vendor "$f"; then
            under_root_to_abs "$f"
        fi
    done | sort -u
}

# Dpkg maintainer scripts for iot-v2-* packages and for any package that owns
# the rootfsd cron job or rootfsd scripts (handles multiarch pkg:arch names).
maintainer_scripts() {
    local info prefixes b p IFS f lst ext
    info=$(target /var/lib/dpkg/info)
    [ -d "$info" ] || return 0
    prefixes=$TMP_WORK/dpkg-prefixes.txt
    : > "$prefixes"
    for f in "$info"/*.postinst "$info"/*.preinst "$info"/*.prerm "$info"/*.postrm "$info"/*.triggers; do
        [ -e "$f" ] || continue
        b=${f##*/}
        p=${b%.*}
        case "$p" in iot-v2-*) printf '%s\n' "$p" >> "$prefixes" ;; esac
    done
    for lst in "$info"/*.list; do
        [ -f "$lst" ] || continue
        if grep -qE '^(/etc/cron\.daily/rootfsd-upgrade|/opt/emaldo/release/rootfsd-[^/]+)$' "$lst" 2>/dev/null; then
            b=${lst##*/}
            printf '%s\n' "${b%.list}" >> "$prefixes"
        fi
    done
    sort -u "$prefixes" | while IFS= read -r p; do
        case "$p" in *[!A-Za-z0-9.+:_-]*) continue ;; esac
        for ext in preinst postinst prerm postrm triggers; do
            f="$info/$p.$ext"
            if [ -e "$f" ] && [ ! -L "$f" ]; then
                printf '%s\n' "$f"
            fi
        done
    done
}

collect_extra_cron_files() {
    local d sub f
    for sub in etc/cron.d etc/cron.hourly etc/cron.weekly etc/cron.monthly; do
        d=$(target "/$sub")
        [ -d "$d" ] || continue
        for f in "$d"/*; do
            [ -f "$f" ] || continue
            [ ! -L "$f" ] || continue
            if grep -qiE 'rootfsd-|files\.emaldo\.com' "$f" 2>/dev/null; then
                under_root_to_abs "$f"
            fi
        done
    done | sort -u
}

# Minimal marker strings cannot parse arbitrary JSON with grep; this small
# character-level scanner tracks strings/braces and looks inside any
# "vendor_cloud" object for an "enabled": true field at that object's level.
vendor_cloud_enabled() {
    local conf
    conf=$(target /root/emaldo-local/config.json)
    [ -f "$conf" ] || return 1
    awk '
    {
        s = s $0 "\n"
    }
    END {
        depth = 0; instr = 0; esc = 0; vcd = 0
        for (i = 1; i <= length(s); i++) {
            c = substr(s, i, 1)
            if (instr) {
                if (esc) { esc = 0 }
                else if (c == "\\") { esc = 1 }
                else if (c == "\"") { instr = 0 }
                continue
            }
            if (c == "\"") {
                j = i + 1
                esc2 = 0
                while (j <= length(s)) {
                    ch = substr(s, j, 1)
                    if (esc2) { esc2 = 0 }
                    else if (ch == "\\") { esc2 = 1 }
                    else if (ch == "\"") { break }
                    j++
                }
                tok = substr(s, i, j - i + 1)
                k = j + 1
                while (k <= length(s) && substr(s, k, 1) ~ /[ \t\r\n]/) { k++ }
                has_colon = (substr(s, k, 1) == ":")
                if (tok == "\"vendor_cloud\"" && has_colon) {
                    m = k + 1
                    while (m <= length(s) && substr(s, m, 1) ~ /[ \t\r\n]/) { m++ }
                    if (substr(s, m, 1) == "{") {
                        i = m
                        depth++
                        if (vcd == 0) vcd = depth
                        continue
                    }
                }
                if (vcd > 0 && depth == vcd && tok == "\"enabled\"" && has_colon) {
                    rest = substr(s, k + 1)
                    if (rest ~ /^[ \t\r\n]*true([^A-Za-z0-9_]|$)/) { found = 1 }
                }
                instr = 1
                continue
            }
            if (c == "{") { depth++ }
            else if (c == "}") {
                if (depth == vcd) vcd = 0
                depth--
            }
        }
        exit !found
    }' "$conf"
}

# Standard Debian /etc/resolv.conf is 0644. A 0600 root-only file breaks DNS for
# non-root clients — including APT's _apt HTTP worker (field-verified on a Power
# Core where root getent worked while apt-get failed to resolve). Permission
# bits only; nameservers are not changed, original mode is in config backup.
ensure_resolv_conf_readable() {
    local rc mode other_digit
    rc=$(target /etc/resolv.conf)
    [ -f "$rc" ] || return 0
    [ ! -L "$rc" ] || return 0
    mode=$(stat -c '%a' "$rc" 2>/dev/null || echo 644)
    other_digit=$(printf '%s' "$mode" | tail -c 1)
    case "$other_digit" in
        4|5|6|7) return 0 ;;
    esac
    clear_immutable /etc/resolv.conf
    chmod 0644 "$rc"
    note "network: restored 0644 permissions on /etc/resolv.conf (was mode $mode, unreadable by APT _apt/non-root DNS clients); nameservers unchanged"
}

# Stale bridge local-mode leftover: /etc/resolv.conf points at 127.0.0.1 but no
# resolver listens on :53, which breaks Nordpool/Debian/GitHub DNS. Only repair
# from LCE's own saved state/resolv.conf.bak (or clear a pure managed block) and
# never touch a working resolver configuration. Never touches api.dinsafer.com.
repair_stale_loopback_resolver() {
    local rc first_ns ss_out bak bak_ns
    RESOLV_REPAIRED=0
    rc=$(target /etc/resolv.conf)
    [ -f "$rc" ] || return 0
    first_ns=$(awk '/^[ \t]*nameserver[ \t]+/ {print $2; exit}' "$rc" 2>/dev/null || true)
    case "$first_ns" in 127.*|::1) ;; *) return 0 ;; esac
    if [ "$OFFLINE" = 0 ]; then
        # Only act when ss ran and confirmed no socket listens on UDP port 53.
        ss_out=$(ss -lun 2>/dev/null) || return 0
        if printf '%s\n' "$ss_out" | awk '$5 ~ /:53$/ {found=1} END {exit !found}'; then
            return 0
        fi
    fi
    bak=$(target /root/emaldo-local/state/resolv.conf.bak)
    [ -f "$bak" ] || {
        echo "WARNING: /etc/resolv.conf points at 127.0.0.1 with no local DNS listener; restore your router/DHCP nameserver manually (state/resolv.conf.bak missing)." >&2
        return 0
    }
    bak_ns=$(awk '/^[ \t]*nameserver[ \t]+/ && $2 !~ /^127\./ && $2 != "::1" {print $2; exit}' "$bak" 2>/dev/null || true)
    [ -n "$bak_ns" ] || return 0
    clear_immutable /etc/resolv.conf
    cat "$bak" > "$rc"
    # Leave writable so DHCP/networks can maintain it again.
    chattr -i "$rc" >/dev/null 2>&1 || true
    RESOLV_REPAIRED=1
    note "network: restored working nameservers from state/resolv.conf.bak (removed dead 127.0.0.1 resolver pin)"
}

add_candidate() {
    local abs
    abs=$1
    printf '%s\n' "${abs#/}" >> "$TMP_WORK/candidate-rels-raw.txt"
}

fixed_created_candidates() {
    printf '%s\n' \
        /etc/apt/sources.list \
        /etc/hosts \
        /etc/ssh/sshd_config \
        "$SSHD_DROPIN" \
        "$STATE_FILE"
}

# Build config-backup.tar BEFORE making any changes. Everything here is small
# config/script/symlink material; large vendor executables come from the full
# rootfs archive on restore (their paths go to deleted-files.txt).
build_config_backup() {
    local d b IFS unit_names home u abs full sub f pat wd
    : > "$TMP_WORK/candidate-rels-raw.txt"
    for abs in \
        /etc/apt/sources.list /etc/hosts /etc/crontab /etc/resolv.conf /etc/rc.local \
        /etc/passwd /etc/shadow /root/.ssh/authorized_keys \
        /etc/ssh/sshd_config "$SSHD_DROPIN" "$STATE_FILE" \
        $ROOTFSD_FILES $STAGED_VENDOR_FILES
    do
        add_candidate "$abs"
    done

    for sub in etc/apt/sources.list.d etc/apt/preferences.d etc/apt/auth.conf.d etc/apt/trusted.gpg.d etc/apt/keyrings usr/share/keyrings etc/sudoers.d; do
        d=$(target "/$sub")
        [ -d "$d" ] || continue
        for f in "$d"/*; do
            { [ -f "$f" ] || [ -L "$f" ]; } || continue
            b=${f##*/}
            case "$sub:$b" in
                etc/apt/sources.list.d:*.list|etc/apt/sources.list.d:*.sources) add_candidate "/$sub/$b" ;;
                etc/apt/preferences.d:*|etc/apt/auth.conf.d:*)
                    grep -qi emaldo "$f" 2>/dev/null && add_candidate "/$sub/$b" || true
                    ;;
                *)
                    # Emaldo signing keys and diagchan sudoers rules.
                    printf '%s' "$b" | grep -qi emaldo \
                        && add_candidate "/$sub/$b" || true
                    case "$b" in diagchan-*) add_candidate "/$sub/$b" ;; esac
                    ;;
            esac
        done
    done

    # Extra cron scripts and all unit files/symlinks we plan to remove.
    while IFS= read -r abs; do add_candidate "$abs"; done < "$TMP_WORK/extra-cron-abs.txt"
    while IFS= read -r abs; do add_candidate "$abs"; done < "$TMP_WORK/unit-abs.txt"

    # Unit enablement symlinks for removed vendor units.
    unit_names="monitor.service monitor-dog.service"
    [ "$KEEP_ACCESS_TUNNEL" = 0 ] && unit_names="$unit_names emaldo-access.service"
    while IFS= read -r abs; do
        [ -n "$abs" ] && unit_names="$unit_names ${abs##*/}"
    done < "$TMP_WORK/unit-abs.txt"
    unit_names=$(printf '%s\n' $unit_names | sort -u)
    for sub in etc/systemd/system lib/systemd/system usr/lib/systemd/system run/systemd/system; do
        for pat in '*.wants' '*.requires'; do
            d=$(target "/$sub")
            [ -d "$d" ] || continue
            for wd in "$d"/$pat; do
                [ -d "$wd" ] || continue
                for u in $unit_names; do
                    [ -n "$u" ] || continue
                    if [ -L "$wd/$u" ]; then
                        add_candidate "$sub/${wd##*/}/$u"
                    fi
                done
            done
        done
    done

    # Diag account authorized_keys files.
    while IFS= read -r u; do
        [ -n "$u" ] || continue
        home=$(awk -F: -v u="$u" '$1 == u {print $6; exit}' "$(target /etc/passwd)")
        case "$home" in /home/?*) case "$home" in *..*) continue ;; esac ;; *) continue ;; esac
        add_candidate "$home/.ssh/authorized_keys"
    done < "$TMP_WORK/diag-users.txt"

    # Dpkg maintainer scripts (full target paths converted to root-relative).
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        abs=$(under_root_to_abs "$f")
        add_candidate "$abs"
    done < "$TMP_WORK/maint-abs.txt"

    sort -u "$TMP_WORK/candidate-rels-raw.txt" > "$TMP_WORK/all-rels.txt"
    : > "$BACKUP_DIR/config-rels.txt"
    : > "$BACKUP_DIR/config-missing.txt"
    while IFS= read -r rel; do
        [ -n "$rel" ] || continue
        full=$(target "/$rel")
        if [ -e "$full" ] || [ -L "$full" ]; then
            [ -d "$full" ] && continue
            printf '%s\n' "$rel" >> "$BACKUP_DIR/config-rels.txt"
            if is_immutable "$full"; then
                printf '/%s\n' "$rel" >> "$BACKUP_DIR/immutable.txt"
            fi
        fi
    done < "$TMP_WORK/all-rels.txt"

    fixed_created_candidates | sort -u | while IFS= read -r abs; do
        full=$(target "$abs")
        if [ ! -e "$full" ] && [ ! -L "$full" ]; then
            printf '%s\n' "${abs#/}" >> "$BACKUP_DIR/config-missing.txt"
        fi
    done

    chmod 600 "$BACKUP_DIR/config-rels.txt" "$BACKUP_DIR/config-missing.txt"
    if [ -s "$BACKUP_DIR/config-rels.txt" ]; then
        (cd "$ROOT" && tar --numeric-owner --no-recursion \
            -cpf "$BACKUP_DIR/config-backup.tar" \
            --files-from="$BACKUP_DIR/config-rels.txt")
    else
        tar -cf "$BACKUP_DIR/config-backup.tar" --files-from=/dev/null
    fi
    chmod 600 "$BACKUP_DIR/config-backup.tar"
}

# Internal helper used by restore and by the pre-destruction sshd rollback.
restore_config_backup() {
    local dir IFS full rel parent_abs
    dir=$1
    [ -f "$dir/config-backup.tar" ] || die "missing $dir/config-backup.tar"
    [ -f "$dir/config-rels.txt" ] || die "missing $dir/config-rels.txt"
    mkdir -p "$(target /var/tmp)"
    STAGE_DIR=$(mktemp -d "$(target /var/tmp)/lce-config-restore.XXXXXX")
    tar -xf "$dir/config-backup.tar" -C "$STAGE_DIR"
    while IFS= read -r rel; do
        [ -n "$rel" ] || continue
        { [ -e "$STAGE_DIR/$rel" ] || [ -L "$STAGE_DIR/$rel" ]; } \
            || die "backup archive is missing member $rel; live files left unchanged"
    done < "$dir/config-rels.txt"
    while IFS= read -r rel; do
        [ -n "$rel" ] || continue
        parent_abs=$(dirname "/$rel")
        full=$(target "/$rel")
        mkdir -p "$(dirname "$full")"
        clear_immutable "$parent_abs"
        clear_immutable "/$rel"
        rm -f "$full"
        cp -a "$STAGE_DIR/$rel" "$full"
    done < "$dir/config-rels.txt"
    if [ -f "$dir/config-missing.txt" ]; then
        while IFS= read -r rel; do
            [ -n "$rel" ] || continue
            parent_abs=$(dirname "/$rel")
            clear_immutable "$parent_abs"
            clear_immutable "/$rel"
            rm -f "$(target "/$rel")"
        done < "$dir/config-missing.txt"
    fi
    rm -rf "$STAGE_DIR"
    STAGE_DIR=""
}

make_official_sources() {
    local comps major ka
    comps="main contrib non-free"
    major=$(sed -n 's/^\([0-9][0-9]*\).*/\1/p' "$(target /etc/debian_version)" 2>/dev/null | head -1)
    case "$major" in ''|*[!0-9]*) major=11 ;; esac
    if [ "$major" -ge 12 ]; then comps="$comps non-free-firmware"; fi
    ka=/usr/share/keyrings/debian-archive-keyring.gpg
    cat <<EOF
deb [signed-by=$ka] http://deb.debian.org/debian $CODENAME $comps
deb [signed-by=$ka] http://deb.debian.org/debian $CODENAME-updates $comps
deb [signed-by=$ka] http://security.debian.org/debian-security $CODENAME-security $comps
EOF
}

hosts_block() {
    local all disable h
    all="$DOWNLOAD_HOSTS"
    [ "$KEEP_VENDOR_CLOUD" = 0 ] && all="$all $CLOUD_HOSTS"
    # shellcheck disable=SC2086
    printf '%s\n' "$MARK_BEGIN"
    # shellcheck disable=SC2086
    for h in $all; do printf '0.0.0.0 %s\n:: %s\n' "$h" "$h"; done
    # shellcheck disable=SC2086
    printf '%s\n' "$MARK_END"
}

update_hosts_file() {
    local hosts b e
    hosts=$(target /etc/hosts)
    [ -f "$hosts" ] || : > "$hosts"
    awk -v b="$MARK_BEGIN" -v e="$MARK_END" '
        $0 == b {skip=1; next}
        $0 == e {skip=0; next}
        !skip {print}
    ' "$hosts" > "$TMP_WORK/hosts.body"
    hosts_block > "$TMP_WORK/hosts.full"
    cat "$TMP_WORK/hosts.body" "$TMP_WORK/hosts.full" > "$TMP_WORK/hosts.new"
    write_in_place "$TMP_WORK/hosts.new" /etc/hosts 644
}

neutralize_rc_local() {
    local rc mode
    rc=$(target /etc/rc.local)
    [ -f "$rc" ] || return 0
    if ! sh -n "$rc" 2>/dev/null; then
        echo "WARNING: /etc/rc.local already fails sh -n; leaving it untouched (vendor monitor binaries are deleted anyway)" >&2
        return 0
    fi
    awk '
        /^[ \t]*#/ {print; next}
        /\\/ {print; next}   # never split a backslash continuation line
        /mcu_driver|insmod|lce/ {print; next}
        {
            line = $0
            if (line ~ /\/root\/bin\/(app|monitor|ota)([- \t;"'"'"'|&)<>]|$)/) {
                match(line, /^[ \t]*/)
                indent = substr(line, 1, RLENGTH)
                sub(/^[ \t]+/, "", line)
                print indent "true # lce vendor-lockout disabled: " line
            } else {
                print
            }
        }
    ' "$rc" > "$TMP_WORK/rc.local.new"
    if cmp -s "$rc" "$TMP_WORK/rc.local.new"; then
        return 0
    fi
    if sh -n "$TMP_WORK/rc.local.new" 2>/dev/null; then
        mode=$(stat -c '%a' "$rc" 2>/dev/null || echo 755)
        write_in_place "$TMP_WORK/rc.local.new" /etc/rc.local "${mode:-755}"
        note "rc.local: neutralized direct vendor monitor/app command lines (insmod mcu_driver.ko and all other lines kept)"
    else
        echo "WARNING: edited /etc/rc.local failed sh -n; left original untouched (vendor monitor binaries are deleted anyway)" >&2
    fi
}

# /proc helpers: never use pkill -f or pgrep -f.
apt_dpkg_busy() {
    local p name
    for p in "$PROC_ROOT"/[0-9]*/comm; do
        [ -r "$p" ] || continue
        name=$(cat "$p" 2>/dev/null || true)
        case "$name" in dpkg|apt|apt-get) return 0 ;; esac
    done
    return 1
}

stop_running_rootfsd() {
    local i d pid args
    [ "$OFFLINE" = 0 ] || return 0
    i=0
    while apt_dpkg_busy; do
        i=$((i + 1))
        [ "$i" -le 30 ] || die "dpkg/apt is still running after 60 s; refusing to kill package tools mid-transaction (retry shortly)"
        sleep 2
    done
    : > "$TMP_WORK/rootfsd-pids"
    for d in "$PROC_ROOT"/[0-9]*; do
        pid=${d#"$PROC_ROOT"/}
        [ "$pid" = "$$" ] && continue
        [ -r "$d/cmdline" ] || continue
        args=$(tr '\000' ' ' < "$d/cmdline" 2>/dev/null || true)
        case "$args" in
            *"/opt/emaldo/release/rootfsd-"*|*"/usr/bin/rootfsd-"*|*rootfsd-upgrade*|*rootfsd-downgrade*)
                printf '%s\n' "$pid" >> "$TMP_WORK/rootfsd-pids"
                ;;
        esac
    done
    [ -s "$TMP_WORK/rootfsd-pids" ] || return 0
    # Freeze script interpreters first so they cannot spawn dpkg while checked.
    while IFS= read -r pid; do kill -STOP "$pid" 2>/dev/null || true; done < "$TMP_WORK/rootfsd-pids"
    sleep 1
    if apt_dpkg_busy; then
        while IFS= read -r pid; do kill -CONT "$pid" 2>/dev/null || true; done < "$TMP_WORK/rootfsd-pids"
        die "a package transaction started while stopping rootfsd; resumed updater, nothing deleted"
    fi
    while IFS= read -r pid; do kill -KILL "$pid" 2>/dev/null || true; done < "$TMP_WORK/rootfsd-pids"
    return 0
}

kill_vendor_binary_processes() {
    local sig d pid exe
    [ "$OFFLINE" = 0 ] || return 0
    pkill -x app >/dev/null 2>&1 || true
    for sig in TERM KILL; do
        for d in "$PROC_ROOT"/[0-9]*; do
            pid=${d#"$PROC_ROOT"/}
            [ "$pid" = "$$" ] && continue
            exe=$(readlink "$d/exe" 2>/dev/null || true)
            exe=${exe%" (deleted)"}
            case "$exe" in
                /root/bin/app|/root/bin/monitor|/root/bin/monitor-dog|/root/bin/ota)
                    kill "-$sig" "$pid" 2>/dev/null || true
                    ;;
            esac
        done
        if [ "$sig" = TERM ]; then sleep 1; fi
    done
    return 0
}

stop_vendor_units_online() {
    local dc_units u
    [ "$OFFLINE" = 0 ] || return 0
    # Exact order: dog first, then monitor (never start monitor before dog on restore).
    for u in monitor-dog.service monitor.service; do
        systemctl stop "$u" >/dev/null 2>&1 || true
        systemctl disable "$u" >/dev/null 2>&1 || true
    done
    if [ "$KEEP_ACCESS_TUNNEL" = 0 ]; then
        systemctl stop emaldo-access.service >/dev/null 2>&1 || true
        systemctl disable emaldo-access.service >/dev/null 2>&1 || true
    fi
    dc_units=$(systemctl list-units --type=service --all --no-legend --no-pager 'dc-*.service' 2>/dev/null \
        | awk '{print $1}' | grep -E '^dc-[A-Za-z0-9_.@-]+\.service$' || true)
    for u in $dc_units; do
        systemctl stop "$u" >/dev/null 2>&1 || true
        systemctl disable "$u" >/dev/null 2>&1 || true
    done
}

neutralize_maintainer_scripts() {
    local IFS abs
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        abs=$(under_root_to_abs "$f")
        case "$abs" in *.triggers) continue ;; esac
        printf '#!/bin/sh\n%s\nexit 0\n' "$NOOP_MARK" > "$TMP_WORK/noop.sh"
        write_in_place "$TMP_WORK/noop.sh" "$abs" 755
    done < "$TMP_WORK/maint-abs.txt"
    # Empty trigger interest files (also removes trigger registrations).
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        case "$f" in *.triggers)
            abs=$(under_root_to_abs "$f")
            : > "$TMP_WORK/empty.trig"
            write_in_place "$TMP_WORK/empty.trig" "$abs" 644
            ;;
        esac
    done < "$TMP_WORK/maint-abs.txt"
}

installed_iot_packages() {
    local st RS FS pkg status
    st=$(target /var/lib/dpkg/status)
    [ -f "$st" ] || return 0
    awk '
        BEGIN { RS="" ; FS="\n" }
        {
            pkg=""; status=""
            for (i=1; i<=NF; i++) {
                if ($i ~ /^Package: /) pkg=substr($i, 10)
                if ($i ~ /^Status: /) status=substr($i, 9)
            }
            if (status == "install ok installed" && pkg ~ /^iot-v2-[A-Za-z0-9.+_-]+(:[A-Za-z0-9-]+)?$/) print pkg
        }
    ' "$st"
}

hold_vendor_packages_online() {
    local pkgs disable p
    [ "$OFFLINE" = 0 ] || return 0
    pkgs=$(installed_iot_packages)
    [ -n "$pkgs" ] || return 0
    # shellcheck disable=SC2086
    apt-mark hold $pkgs >/dev/null 2>&1 || {
        echo "WARNING: apt-mark hold failed for vendor packages" >&2
        return 0
    }
    for p in $pkgs; do
        if ! grep -Fxq "$p" "$BACKUP_DIR/apt-held-before.txt" 2>/dev/null; then
            printf '%s\n' "$p" >> "$BACKUP_DIR/apt-held-added.txt"
        fi
    done
}

write_state_file() {
    local orig_backup
    orig_backup=$(read_state_value backup_dir 2>/dev/null || true)
    {
        echo "keep_vendor_cloud=$KEEP_VENDOR_CLOUD"
        echo "keep_access_tunnel=$KEEP_ACCESS_TUNNEL"
        echo "backup_dir=${orig_backup:-$BACKUP_DIR}"
        date -u '+applied_utc=%Y-%m-%dT%H:%M:%SZ'
    } > "$TMP_WORK/state"
    write_in_place "$TMP_WORK/state" "$STATE_FILE" 644
}

read_state_value() {
    local sf
    sf=$(target "$STATE_FILE")
    [ -f "$sf" ] || return 0
    sed -n "s/^$1=//p" "$sf" | head -1
}

restore_apt_holds_online() {
    local current IFS
    [ "$OFFLINE" = 0 ] || return 0
    [ -n "$RESTORE_FROM" ] || return 0
    [ -f "$RESTORE_FROM/apt-held-added.txt" ] || return 0
    [ -f "$RESTORE_FROM/apt-held-before.txt" ] || return 0
    current=$(apt-mark showhold 2>/dev/null || true)
    while IFS= read -r p; do
        [ -n "$p" ] || continue
        grep -Fxq "$p" "$RESTORE_FROM/apt-held-before.txt" && continue
        if printf '%s\n' "$current" | grep -Fxq "$p"; then
            apt-mark unhold "$p" >/dev/null 2>&1 || true
        fi
    done < "$RESTORE_FROM/apt-held-added.txt"
}

# --- status checks -------------------------------------------------------

FAILURES=0
ok_line() { note "OK:   $1"; }
bad_line() { note "FAIL: $1"; FAILURES=$((FAILURES + 1)); }

check_status() {
    local sl cod emaldo_src d upd_found full extra_cron bins_gone kvt KA units_left f
    local links active_vendor ak drop sshd_bin kvc KV hosts hpins check_hosts sd dsudo
    local pw sh diag_ok IFS shell u hash maint_ok rel sub n wd h
    FAILURES=0
    # 1. APT sources contain official Debian with Debian keyring and no Emaldo.
    sl=$(target /etc/apt/sources.list)
    cod=$(detect_codename 2>/dev/null || true)
    if [ -f "$sl" ] && [ -n "$cod" ] \
        && grep -Eq "^deb \[signed-by=/usr/share/keyrings/debian-archive-keyring\.gpg\] https?://deb\.debian\.org/debian $cod " "$sl" \
        && grep -Eq "^deb \[signed-by=/usr/share/keyrings/debian-archive-keyring\.gpg\] https?://security\.debian\.org/debian-security $cod-security " "$sl"; then
        ok_line "official Debian apt sources for $cod with Debian archive keyring"
    else
        bad_line "official Debian apt sources missing or incomplete in /etc/apt/sources.list"
    fi
    emaldo_src=0
    if grep -qi emaldo "$sl" 2>/dev/null; then emaldo_src=1; fi
    d=$(target /etc/apt/sources.list.d)
    if [ -d "$d" ]; then
        for f in "$d"/*.list "$d"/*.sources; do
            [ -f "$f" ] || continue
            if grep -qi emaldo "$f" 2>/dev/null; then emaldo_src=1; fi
        done
    fi
    [ "$emaldo_src" = 0 ] && ok_line "no active Emaldo apt source" || bad_line "an active apt source still references Emaldo"

    # 2. Updater scripts and cron entries gone.
    upd_found=0
    for rel in $ROOTFSD_FILES $STAGED_VENDOR_FILES; do
        full=$(target "$rel")
        if [ -e "$full" ] || [ -L "$full" ]; then upd_found=1; fi
    done
    extra_cron=$(collect_extra_cron_files)
    if [ -n "$extra_cron" ]; then upd_found=1; fi
    if grep -qiE 'rootfsd-|files\.emaldo\.com' "$(target /etc/crontab)" 2>/dev/null; then
        upd_found=1
    fi
    [ "$upd_found" = 0 ] && ok_line "rootfsd scripts and vendor cron update job removed" \
        || bad_line "rootfsd/updater script or cron reference still present"

    # 3. Vendor executables and dangerous unit files gone.
    bins_gone=1
    for rel in $VENDOR_BINS; do
        if [ -e "$(target "$rel")" ] || [ -L "$(target "$rel")" ]; then bins_gone=0; fi
    done
    [ "$bins_gone" = 1 ] && ok_line "vendor app/monitor/monitor-dog/ota executables deleted" \
        || bad_line "one or more vendor executables still exist"

    kvt=$(read_state_value keep_access_tunnel)
    case "$kvt" in ''|0) KA=0 ;; 1) KA=1 ;; *) KA=$KEEP_ACCESS_TUNNEL ;; esac
    KEEP_ACCESS_TUNNEL=$KA
    units_left=$(collect_unit_files)
    # collect_unit_files honours current KEEP_ACCESS_TUNNEL; check explicitly too.
    if [ "$KA" = 0 ]; then
        for sub in etc/systemd/system lib/systemd/system usr/lib/systemd/system run/systemd/system; do
            for n in monitor.service monitor-dog.service emaldo-access.service; do
                f=$(target "/$sub/$n")
                if [ -e "$f" ] || [ -L "$f" ]; then units_left="$units_left\n/$sub/$n"; fi
            done
        done
    fi
    [ -z "$units_left" ] && ok_line "vendor monitor/tunnel unit files and unit ExecStart links removed" \
        || bad_line "dangerous vendor unit files still present: $units_left"

    # 4. Enablement links and (online) active processes/units.
    links=0
    for sub in etc/systemd/system lib/systemd/system usr/lib/systemd/system run/systemd/system; do
        d=$(target "/$sub")
        [ -d "$d" ] || continue
        for wd in "$d"/*.wants "$d"/*.requires; do
            [ -d "$wd" ] || continue
            for n in monitor.service monitor-dog.service; do
                if [ -L "$wd/$n" ]; then links=$((links + 1)); fi
            done
            if [ "$KA" = 0 ] && [ -L "$wd/emaldo-access.service" ]; then links=$((links + 1)); fi
        done
    done
    [ "$links" = 0 ] || bad_line "stale enablement symlinks for vendor units remain ($links)"
    if [ "$OFFLINE" = 0 ]; then
        active_vendor=0
        for u in monitor.service monitor-dog.service; do
            systemctl is-active --quiet "$u" && active_vendor=1
        done
        if [ "$KA" = 0 ] && systemctl is-active --quiet emaldo-access.service; then active_vendor=1; fi
        [ "$active_vendor" = 0 ] || bad_line "a vendor systemd unit is still active"
        systemctl is-active --quiet lce-driver.service \
            && ok_line "lce-driver.service is active" \
            || bad_line "lce-driver.service is NOT active"
    fi

    # 5. SSH root key policy and sshd syntax/effective settings.
    ak=$(target /root/.ssh/authorized_keys)
    key_type_blob_lines "$ak" 2>/dev/null | awk 'NF==2 {n++} END {exit !(n>0)}' \
        && ok_line "root authorized_keys has at least one valid public key" \
        || bad_line "root authorized_keys missing or has no valid public keys"
    drop=$(target "$SSHD_DROPIN")
    sshd_main=$(target /etc/ssh/sshd_config)
    inc_ok=0
    [ -f "$sshd_main" ] && head -n 1 "$sshd_main" | grep -qE '^Include[ \t]+/etc/ssh/sshd_config\.d/\*\.conf$' && inc_ok=1
    if [ -f "$drop" ] && [ "$inc_ok" = 1 ] \
        && grep -q '^PermitRootLogin prohibit-password' "$drop" \
        && grep -q '^PasswordAuthentication no' "$drop"; then
        ok_line "sshd drop-in active at top-level Include and enforces root pubkey-only / no password login"
    else
        bad_line "sshd lockout drop-in missing/altered or Include not at top of sshd_config"
    fi
    if [ "$OFFLINE" = 0 ]; then
        sshd_bin=$(command -v sshd 2>/dev/null || echo /usr/sbin/sshd)
        if "$sshd_bin" -t 2>/dev/null; then
            ok_line "sshd configuration passes sshd -t"
        else
            bad_line "sshd -t fails"
        fi
    fi

    # 6. /etc/hosts download-host pins (and cloud pins unless opted out).
    kvc=$(read_state_value keep_vendor_cloud)
    case "$kvc" in ''|0) KV=0 ;; 1) KV=1 ;; *) KV=$KEEP_VENDOR_CLOUD ;; esac
    KEEP_VENDOR_CLOUD=$KV
    hosts=$(target /etc/hosts)
    hpins=1
    check_hosts="files.emaldo.com files.oms.emaldo.com files.digi.iot.emaldo.com doh.emaldo.com"
    [ "$KV" = 0 ] && check_hosts="$check_hosts $CLOUD_HOSTS"
    for h in $check_hosts; do
        grep -Fq "0.0.0.0 $h" "$hosts" 2>/dev/null || hpins=0
    done
    [ "$hpins" = 1 ] && ok_line "/etc/hosts pins Emaldo package/cloud download hosts to blackhole" \
        || bad_line "/etc/hosts vendor lockout block incomplete"

    # 7. Diag accounts and sudoers.
    sd=$(target /etc/sudoers.d)
    dsudo=0
    for f in "$sd"/diagchan-*; do if [ -f "$f" ]; then dsudo=1; fi; done
    [ "$dsudo" = 0 ] || bad_line "diagchan-* sudoers files still present"
    pw=$(target /etc/passwd)
    sh=$(target /etc/shadow)
    diag_ok=1
    diag_users_from | while IFS= read -r u; do
        shell=$(awk -F: -v u="$u" '$1==u {print $7}' "$pw")
        hash=$(awk -F: -v u="$u" '$1==u {print $2}' "$sh")
        case "$shell" in */nologin) ;; *) echo bad >> "$TMP_WORK/diag-bad" ;; esac
        case "$hash" in '!'*|'*') ;; *) echo bad >> "$TMP_WORK/diag-bad" ;; esac
    done
    if [ -f "$TMP_WORK/diag-bad" ]; then rm -f "$TMP_WORK/diag-bad"; diag_ok=0; fi
    [ "$diag_ok" = 1 ] || bad_line "one or more diag accounts not locked/nologin"
    if [ "$dsudo" = 0 ] && [ "$diag_ok" = 1 ]; then
        ok_line "diagchan accounts locked to nologin with no diagchan sudoers rules"
    fi

    # 8. Dpkg maintainer scripts no-op'd.
    maint_ok=1
    for f in $(maintainer_scripts); do
        case "$f" in *.triggers) continue ;; esac
        grep -Fq "$NOOP_MARK" "$f" 2>/dev/null || maint_ok=0
    done
    [ "$maint_ok" = 1 ] && ok_line "vendor package maintainer scripts are no-ops" \
        || bad_line "a vendor package maintainer script is active again"

    # Informational MCU kernel module comparison (never changes module state).
    mcu_mod_status
    return "$FAILURES"
}

detect_codename() {
    local osr cod idv dv
    osr=$(target /etc/os-release)
    cod=""
    if [ -f "$osr" ]; then
        cod=$(sed -n 's/^VERSION_CODENAME=//p' "$osr" | head -1 | tr -d '"' | tr -d "'")
        idv=$(sed -n 's/^ID=//p' "$osr" | head -1 | tr -d '"' | tr -d "'")
        [ "$idv" = debian ] || return 1
    fi
    if [ -z "$cod" ] && [ -f "$(target /etc/debian_version)" ]; then
        dv=$(cat "$(target /etc/debian_version)")
        case "$dv" in 11.*) cod=bullseye ;; 12.*) cod=bookworm ;; *) return 1 ;; esac
    fi
    printf '%s' "$cod" | grep -Eq '^[a-z][a-z0-9-]*$' || return 1
    printf '%s\n' "$cod"
}

mcu_mod_status() {
    local lv lsv dv dsv ko version srcversion mismatch
    lv=""
    lsv=""
    dv=""
    dsv=""
    [ -f "$(target /sys/module/mcu_driver/version)" ] && lv=$(cat "$(target /sys/module/mcu_driver/version)" 2>/dev/null || true)
    [ -f "$(target /sys/module/mcu_driver/srcversion)" ] && lsv=$(cat "$(target /sys/module/mcu_driver/srcversion)" 2>/dev/null || true)
    ko=$(target /root/bin/mcu_driver.ko)
    if [ -f "$ko" ] && command -v modinfo >/dev/null 2>&1; then
        dv=$(modinfo -F version "$ko" 2>/dev/null || true)
        dsv=$(modinfo -F srcversion "$ko" 2>/dev/null || true)
    fi
    note "INFO: mcu_driver loaded version=${lv:-unknown} srcversion=${lsv:-unknown}; disk version=${dv:-unknown} srcversion=${dsv:-unknown}"
    mismatch=0
    if [ -n "$lv" ] && [ -n "$dv" ] && [ "$lv" != "$dv" ]; then mismatch=1; fi
    if [ -n "$lsv" ] && [ -n "$dsv" ] && [ "$lsv" != "$dsv" ]; then mismatch=1; fi
    if [ "$mismatch" = 1 ]; then
        echo "WARNING: /root/bin/mcu_driver.ko on disk differs from the loaded kernel module. /etc/rc.local will insmod the DISK module on next reboot! Verify/restore the known-good module from your verified backup before rebooting (never hot-swap it live)." >&2
    fi
    # Also remind to keep dpkg .ko untouched; never touch /lib/modules here.
}

do_apply() {
    local CODENAME pw shadow SSHD_BIN OLDIFS IFS b BACKUPS_PARENT BASE n sshd_cfg
    local apt_rc
    local sshd_mode
    local ok_sshd eff k r apt_d abs d explicit_units OFS pw_mode sh_mode home u pub f
    local sub rel wd
    [ "$ASSUME_YES" = 1 ] || die "destructive lockout requires --yes (and a verified backup is strongly recommended; see docs/takeover/INSTALL.md)"
    [ "$KEEP_ALL_ROOT_KEYS" = 1 ] || [ -n "$KEEP_PUBKEYS" ] \
        || die "pass --keep-pubkey /path/owner.pub for your proven root key(s), or --keep-all-root-keys after auditing root authorized_keys yourself"
    if [ "$KEEP_ALL_ROOT_KEYS" = 1 ] && [ -n "$KEEP_PUBKEYS" ]; then
        die "--keep-pubkey and --keep-all-root-keys are mutually exclusive"
    fi
    if [ "$OFFLINE" = 0 ] && [ "$(id -u)" != 0 ]; then
        die "online apply must run as root"
    fi

    CODENAME=$(detect_codename) || die "cannot identify a supported Debian codename in $ROOT/etc/os-release"
    [ -s "$(target /usr/share/keyrings/debian-archive-keyring.gpg)" ] \
        || die "debian-archive-keyring.gpg is missing; refusing to remove vendor apt sources before Debian key verification works"

    pw=$(target /etc/passwd)
    shadow=$(target /etc/shadow)
    [ -f "$pw" ] && [ -f "$shadow" ] || die "/etc/passwd or /etc/shadow missing"
    [ -f "$(target /root/.ssh/authorized_keys)" ] || die "install your SSH key in /root/.ssh/authorized_keys first"

    if [ "$OFFLINE" = 0 ]; then
        systemctl is-active --quiet lce-driver.service \
            || die "lce-driver.service must be active and verified BEFORE deleting the vendor app (never leave the battery with neither controller running)"
        if systemctl is-active --quiet lce.service; then
            die "bridge lce.service is active; switch to driver role first"
        fi
        command -v ssh-keygen >/dev/null 2>&1 || die "ssh-keygen is required to validate keys"
        SSHD_BIN=$(command -v sshd 2>/dev/null || echo /usr/sbin/sshd)
        [ -x "$SSHD_BIN" ] || die "sshd not found; cannot verify sshd config before changes"
        "$SSHD_BIN" -t || die "current sshd configuration fails sshd -t; fix it before lockout"
    else
        command -v ssh-keygen >/dev/null 2>&1 || die "ssh-keygen is required on the laptop for --root key validation"
    fi

    # Validate keep-pubkey files and require each to already be installed.
    : > "$TMP_WORK/keep-blobs.txt"
    if [ -n "$KEEP_PUBKEYS" ]; then
        OLDIFS=$IFS
        IFS='
'
        for pub in $KEEP_PUBKEYS; do
            [ -n "$pub" ] || continue
            validate_pubkey_file "$pub"
            key_type_blob_lines "$pub" | awk '{print $2}' >> "$TMP_WORK/keep-blobs.txt"
        done
        IFS=$OLDIFS
        sort -u "$TMP_WORK/keep-blobs.txt" -o "$TMP_WORK/keep-blobs.txt"
        [ -s "$TMP_WORK/keep-blobs.txt" ] || die "no usable keys in --keep-pubkey arguments"
        while IFS= read -r blob; do
            key_type_blob_lines "$(target /root/.ssh/authorized_keys)" | awk -v b="$blob" '$2 == b {found=1} END {exit !found}' \
                || die "a --keep-pubkey key is NOT present in /root/.ssh/authorized_keys; refusing to risk locking you out"
        done < "$TMP_WORK/keep-blobs.txt"
    fi

    if [ "$KEEP_VENDOR_CLOUD" = 0 ] && vendor_cloud_enabled; then
        die "driver.vendor_cloud appears enabled in config.json; full cloud DNS pins would break it. Either disable vendor_cloud or rerun with --keep-vendor-cloud (package/download hosts are still pinned)."
    fi

    # Capture pre-lockout file lists once so backup and deletion match exactly.
    collect_unit_files > "$TMP_WORK/unit-abs.txt"
    maintainer_scripts > "$TMP_WORK/maint-abs.txt"
    collect_extra_cron_files > "$TMP_WORK/extra-cron-abs.txt"
    diag_users_from > "$TMP_WORK/diag-users.txt"

    BACKUPS_PARENT=$(target /root/emaldo-local/backups)
    mkdir -p "$BACKUPS_PARENT"
    chmod 700 "$BACKUPS_PARENT"
    BASE="$BACKUPS_PARENT/vendor-lockout-$(date +%Y%m%d-%H%M%S)"
    BACKUP_DIR=$BASE
    n=0
    while [ -e "$BACKUP_DIR" ]; do
        n=$((n + 1))
        BACKUP_DIR="$BASE-$n"
    done
    mkdir -m 700 "$BACKUP_DIR"
    : > "$BACKUP_DIR/immutable.txt"
    : > "$BACKUP_DIR/deleted-files.txt"
    : > "$BACKUP_DIR/apt-held-added.txt"
    chmod 600 "$BACKUP_DIR/immutable.txt" "$BACKUP_DIR/deleted-files.txt" "$BACKUP_DIR/apt-held-added.txt"

    build_config_backup
    note "backup: configuration archive written to $BACKUP_DIR/config-backup.tar (mode 0600; NOT a full rootfs backup)"

    if [ "$OFFLINE" = 0 ]; then
        apt-mark showhold > "$BACKUP_DIR/apt-held-before.txt" 2>/dev/null || : > "$BACKUP_DIR/apt-held-before.txt"
        chmod 600 "$BACKUP_DIR/apt-held-before.txt"
    fi

    # Record manifest metadata (hashes of module and rc.local before any change).
    {
        echo "root=$ROOT"
        echo "codename=$CODENAME"
        sha256sum "$(target /root/bin/mcu_driver.ko)" "$(target /etc/rc.local)" 2>/dev/null || true
    } > "$BACKUP_DIR/manifest.txt"
    chmod 600 "$BACKUP_DIR/manifest.txt"

    # Phase 1: SSH keys + sshd config (validated BEFORE deleting vendor files).
    if [ "$KEEP_ALL_ROOT_KEYS" = 0 ]; then
        awk '
            NR == FNR { want[$1] = 1; next }
            {
                for (i = 1; i < NF; i++) {
                    if ($i ~ /^(ssh-|ecdsa-|sk-)/ && $(i+1) ~ /^[A-Za-z0-9+\/=]+$/ && length($(i+1)) > 20) {
                        if ($(i+1) in want) print
                        break
                    }
                }
            }
        ' "$TMP_WORK/keep-blobs.txt" "$(target /root/.ssh/authorized_keys)" > "$TMP_WORK/authorized_keys.new"
        [ -s "$TMP_WORK/authorized_keys.new" ] || die "internal error: filtered authorized_keys is empty"
        write_in_place "$TMP_WORK/authorized_keys.new" /root/.ssh/authorized_keys 600
        note "ssh: /root/.ssh/authorized_keys now contains only your selected proven public key(s)"
    fi

    # Put Include at line 1 (never inside a trailing Match block, and before
    # any global PermitRootLogin/PasswordAuthentication that would win on
    # OpenSSH first-match semantics). Drop duplicate Include lines below.
    sshd_cfg=$(target /etc/ssh/sshd_config)
    {
        echo 'Include /etc/ssh/sshd_config.d/*.conf'
        if [ -f "$sshd_cfg" ]; then
            grep -viE '^[ \t]*Include[ \t]+/etc/ssh/sshd_config\.d/\*\.conf[ \t]*$' "$sshd_cfg" || true
        fi
    } > "$TMP_WORK/sshd_config.new"
    sshd_mode=$(stat -c '%a' "$sshd_cfg" 2>/dev/null || echo 644)
    write_in_place "$TMP_WORK/sshd_config.new" /etc/ssh/sshd_config "${sshd_mode:-644}"
    cat > "$TMP_WORK/sshd-dropin" <<'EOF'
# Managed by lce vendor-lockout (restore with vendor-lockout.sh restore).
PermitRootLogin prohibit-password
PubkeyAuthentication yes
PasswordAuthentication no
ChallengeResponseAuthentication no
EOF
    write_in_place "$TMP_WORK/sshd-dropin" "$SSHD_DROPIN" 644

    if [ "$OFFLINE" = 0 ]; then
        ok_sshd=1
        "$SSHD_BIN" -t || ok_sshd=0
        if [ "$ok_sshd" = 1 ]; then
            eff=$("$SSHD_BIN" -T 2>/dev/null || true)
            printf '%s\n' "$eff" | awk '$1 == "passwordauthentication" {p=$2} $1 == "pubkeyauthentication" {k=$2} $1 == "permitrootlogin" {r=$2} END {exit !(p=="no" && k=="yes" && (r=="without-password" || r=="prohibit-password"))}' || ok_sshd=0
        fi
        if [ "$ok_sshd" = 0 ]; then
            restore_config_backup "$BACKUP_DIR"
            reapply_immutable
            die "sshd validation failed; original SSH config and authorized_keys restored from backup. Nothing vendor-related was deleted."
        fi
    fi

    # Phase 2: stop vendor processes/units cleanly while lce-driver keeps running.
    stop_vendor_units_online
    kill_vendor_binary_processes
    stop_running_rootfsd
    neutralize_rc_local

    # Phase 3: Debian official sources only; remove Emaldo apt sources and keys.
    apt_d=$(target /etc/apt/sources.list.d)
    if [ -d "$apt_d" ]; then
        for f in "$apt_d"/*.list "$apt_d"/*.sources; do
            { [ -f "$f" ] || [ -L "$f" ]; } || continue
            abs=$(under_root_to_abs "$f")
            unlink_abs "$abs"
        done
    fi
    for sub in etc/apt/preferences.d etc/apt/auth.conf.d; do
        d=$(target "/$sub")
        [ -d "$d" ] || continue
        for f in "$d"/*; do
            [ -f "$f" ] || continue
            if grep -qi emaldo "$f" 2>/dev/null; then
                unlink_abs "/$sub/${f##*/}"
            fi
        done
    done
    for sub in etc/apt/trusted.gpg.d etc/apt/keyrings usr/share/keyrings; do
        d=$(target "/$sub")
        [ -d "$d" ] || continue
        for f in "$d"/*; do
            { [ -f "$f" ] || [ -L "$f" ]; } || continue
            b=${f##*/}
            if printf '%s' "$b" | grep -qi emaldo; then
                unlink_abs "/$sub/$b"
            fi
        done
    done
    make_official_sources > "$TMP_WORK/sources.list.new"
    write_in_place "$TMP_WORK/sources.list.new" /etc/apt/sources.list 644
    note "apt: switched to official Debian $CODENAME sources signed only by debian-archive-keyring.gpg; removed Emaldo sources and Emaldo signing keys"

    # Phase 4: rootfsd scripts, extra vendor cron, unit files and symlinks.
    for rel in $ROOTFSD_FILES $STAGED_VENDOR_FILES $(cat "$TMP_WORK/extra-cron-abs.txt"); do
        [ -n "$rel" ] || continue
        unlink_abs "$rel"
    done
    if [ -f "$(target /etc/crontab)" ]; then
        if grep -qiE 'rootfsd-|files\.emaldo\.com' "$(target /etc/crontab)"; then
            awk '!/rootfsd-/ && !/files\.emaldo\.com/' "$(target /etc/crontab)" > "$TMP_WORK/crontab.new"
            write_in_place "$TMP_WORK/crontab.new" /etc/crontab 644
        fi
    fi
    while IFS= read -r abs; do
        [ -n "$abs" ] || continue
        unlink_abs "$abs"
        b=${abs##*/}
        # Remove enablement symlinks with this unit name only (never regular files).
        for sub in etc/systemd/system lib/systemd/system usr/lib/systemd/system run/systemd/system; do
            d=$(target "/$sub")
            [ -d "$d" ] || continue
            for wd in "$d"/*.wants "$d"/*.requires; do
                [ -d "$wd" ] || continue
                if [ -L "$wd/$b" ]; then
                    unlink_abs "/$sub/${wd##*/}/$b"
                fi
            done
        done
    done < "$TMP_WORK/unit-abs.txt"
    # Also remove wants/requires links for explicit vendor units even when the
    # unit file itself was in /lib or absent.
    explicit_units="monitor.service monitor-dog.service"
    [ "$KEEP_ACCESS_TUNNEL" = 0 ] && explicit_units="$explicit_units emaldo-access.service"
    for sub in etc/systemd/system lib/systemd/system usr/lib/systemd/system run/systemd/system; do
        d=$(target "/$sub")
        [ -d "$d" ] || continue
        for wd in "$d"/*.wants "$d"/*.requires; do
            [ -d "$wd" ] || continue
            for u in $explicit_units; do
                if [ -L "$wd/$u" ]; then unlink_abs "/$sub/${wd##*/}/$u"; fi
            done
        done
    done

    # Phase 5: neutralize package maintainer scripts and hold vendor packages.
    neutralize_maintainer_scripts
    hold_vendor_packages_online

    # Phase 6: delete vendor executables (restorable from full rootfs archive).
    for rel in $VENDOR_BINS; do
        unlink_abs "$rel"
        printf '%s\n' "$rel" >> "$BACKUP_DIR/deleted-files.txt"
    done
    chmod 600 "$BACKUP_DIR/deleted-files.txt"
    note "vendor: deleted $VENDOR_BINS (no mask symlinks; rc.local fallback has no vendor binaries left to run)"

    # Phase 7: /etc/hosts pins and diag account lockout.
    update_hosts_file
    if [ -d "$(target /etc/sudoers.d)" ]; then
        for f in "$(target /etc/sudoers.d)"/diagchan-*; do
            [ -f "$f" ] || continue
            b=${f##*/}
            unlink_abs "/etc/sudoers.d/$b"
        done
    fi
    if [ -s "$TMP_WORK/diag-users.txt" ]; then
        awk -F: -v OFS=: '
            NR == FNR { lock[$1]=1; next }
            ($1 in lock) { $7="/usr/sbin/nologin" }
            { print }
        ' "$TMP_WORK/diag-users.txt" "$pw" > "$TMP_WORK/passwd.new"
        pw_mode=$(stat -c '%a' "$pw" 2>/dev/null || echo 644)
        write_in_place "$TMP_WORK/passwd.new" /etc/passwd "${pw_mode:-644}"
        awk -F: -v OFS=: '
            NR == FNR { lock[$1]=1; next }
            ($1 in lock) {
                if ($2 !~ /^[!*]/) $2 = "!" $2
            }
            { print }
        ' "$TMP_WORK/diag-users.txt" "$shadow" > "$TMP_WORK/shadow.new"
        sh_mode=$(stat -c '%a' "$shadow" 2>/dev/null || echo 640)
        write_in_place "$TMP_WORK/shadow.new" /etc/shadow "${sh_mode:-640}"
        while IFS= read -r u; do
            [ -n "$u" ] || continue
            home=$(awk -F: -v u="$u" '$1==u {print $6; exit}' "$pw")
            case "$home" in /home/?*) case "$home" in *..*) continue ;; esac ;; *) continue ;; esac
            unlink_abs "$home/.ssh/authorized_keys"
        done < "$TMP_WORK/diag-users.txt"
        note "accounts: locked password hashes, set /usr/sbin/nologin and removed SSH keys/sudoers for diagchan/emaldodiag accounts (uid >= 1000)"
    fi

    write_state_file

    # Preserve original immutable flags before daemon-reload/status reporting.
    reapply_immutable

    if [ "$OFFLINE" = 0 ]; then
        systemctl daemon-reload
        systemctl reset-failed monitor.service monitor-dog.service emaldo-access.service >/dev/null 2>&1 || true
        # Reload existing sshd daemons so effective config applies without dropping sessions.
        if systemctl is-active --quiet ssh.service; then
            systemctl reload ssh.service >/dev/null 2>&1 || true
        elif systemctl is-active --quiet sshd.service; then
            systemctl reload sshd.service >/dev/null 2>&1 || true
        fi
        systemctl is-active --quiet net-helper.service \
            && systemctl reload net-helper.service >/dev/null 2>&1 || true

        # Runtime cellular cut: pppd is spawned detached (no pppd.service unit).
        # Exact comm kill only—never pkill -f. USB unbind is runtime-only; docs
        # recommend physical SIM removal for a boot-persistent cellular cut.
        pkill -x pppd >/dev/null 2>&1 || true
        if [ -e /sys/bus/usb/devices/1-1.3 ]; then
            echo 1-1.3 > /sys/bus/usb/drivers/usb/unbind 2>/dev/null || true
        fi
        ip link set ppp0 down >/dev/null 2>&1 || true
    fi

    repair_stale_loopback_resolver
    ensure_resolv_conf_readable

    note ""
    if check_status; then
        note "vendor-lockout: lockout checks PASSED"
    else
        die "lockout post-check found problems (see FAIL lines above); inspect before continuing"
    fi

    if [ "$OFFLINE" = 0 ] && [ "$SKIP_APT_UPDATE" = 0 ]; then
        note "apt: running apt-get update against official Debian sources (never upgrade)"
        apt_rc=0
        if command -v timeout >/dev/null 2>&1; then
            timeout 120 apt-get -o Acquire::Retries=1 -o Acquire::http::Timeout=20 \
                -o Acquire::Languages=none -o 'Acquire::IndexTargets::deb::Icons::DefaultEnabled=false' \
                update > "$TMP_WORK/apt-update.out" 2>&1 || apt_rc=$?
        else
            apt-get -o Acquire::Retries=1 -o Acquire::http::Timeout=20 \
                -o Acquire::Languages=none -o 'Acquire::IndexTargets::deb::Icons::DefaultEnabled=false' \
                update > "$TMP_WORK/apt-update.out" 2>&1 || apt_rc=$?
        fi
        cat "$TMP_WORK/apt-update.out"
        # apt-get can exit 0 while reporting "Err:" / "Failed to fetch" and
        # ignoring missing indexes; treat both non-zero rc and fetch errors as
        # a failed fetch so a warning is never silently skipped.
        if [ "$apt_rc" != 0 ] || grep -Eq '^Err:|Failed to fetch' "$TMP_WORK/apt-update.out"; then
            echo "WARNING: apt-get update did not fetch all official Debian indexes (rc=$apt_rc); sources and lockout are still applied—fix DNS/network and run 'apt-get update' manually." >&2
        fi
        apt_out_clean=1
    fi

    note ""
    note "Next recommended steps:"
    note "  - Physically remove the SIM card (with battery powered off) if you want a boot-persistent cellular block."
    note "  - Reboot twice and re-check SSH on port 59282 and driver operation."
    note "  - Keep the full rootfs backup OFF the battery. Note: uninstall.sh --purge deletes /root/emaldo-local/backups."
    note "  - Check MCU kernel module loaded-vs-disk versions above before rebooting."
}

do_restore() {
    local MAP_FILE IFS rel full sshd_bin parent_abs ld_dir wd
    [ "$ASSUME_YES" = 1 ] || die "restore requires --yes (it restores original apt sources, SSH keys/config, accounts and maintainer scripts)"
    if [ "$OFFLINE" = 0 ] && systemctl is-active --quiet lce-driver.service; then
        die "lce-driver.service is still active; run 'systemctl disable --now lce-driver.service' first (it zeroes setpoints on stop) before restoring vendor files"
    fi
    [ -n "$RESTORE_FROM" ] || die "restore requires --from BACKUP_DIR"
    [ -d "$RESTORE_FROM" ] || die "backup dir not found: $RESTORE_FROM"
    if [ -n "$RESTORE_ARCHIVE" ]; then
        [ -f "$RESTORE_ARCHIVE" ] || die "rootfs archive not found: $RESTORE_ARCHIVE"
    fi

    # Pre-extract archive members BEFORE touching live files so a bad archive
    # cannot leave a half-restored system.
    STAGE_PAYLOAD=""
    MAP_FILE="$TMP_WORK/archive-map.tsv"
    : > "$MAP_FILE"
    if [ -n "$RESTORE_ARCHIVE" ]; then
        [ -f "$RESTORE_FROM/deleted-files.txt" ] || die "missing deleted-files.txt in $RESTORE_FROM"
        tar -tf "$RESTORE_ARCHIVE" > "$TMP_WORK/archive-members.txt" \
            || die "cannot read tar archive $RESTORE_ARCHIVE"
        mkdir -p "$(target /var/tmp)"
        STAGE_PAYLOAD=$(mktemp -d "$(target /var/tmp)/lce-payload-restore.XXXXXX")
        awk '
            NR == FNR {
                p = $0; sub(/^\//, "", p); want[p] = $0; next
            }
            {
                m = $0
                norm = m; sub(/^\.\//, "", norm); sub(/\/$/, "", norm)
                if (norm in want) {
                    printf "%s\t%s\n", m, want[norm]
                }
            }
        ' "$RESTORE_FROM/deleted-files.txt" "$TMP_WORK/archive-members.txt" > "$MAP_FILE"
        if [ -s "$MAP_FILE" ]; then
            cut -f1 "$MAP_FILE" > "$TMP_WORK/archive-extract.txt"
            tar --no-wildcards -xf "$RESTORE_ARCHIVE" -C "$STAGE_PAYLOAD" \
                --files-from="$TMP_WORK/archive-extract.txt" \
                || die "extracting vendor payloads to staging failed; live system untouched"
        fi
        # Every recorded deleted file must exist in the archive; a partial
        # archive is refused BEFORE any live file is changed.
        awk -F'\t' '
            NR == FNR { want[$0]=1; total++; next }
            { have[$2]=1 }
            END {
                for (k in want) if (!(k in have)) missing++
                exit (missing == 0) ? 0 : 1
            }
        ' "$RESTORE_FROM/deleted-files.txt" "$MAP_FILE" || die "archive $RESTORE_ARCHIVE does not contain all recorded deleted vendor files; restore aborted, live system untouched (use your complete pre-lockout rootfs backup)"
        # Verify every mapped payload is present in staging before applying.
        while IFS="$(printf '\t')" read -r member abs; do
            [ -n "$abs" ] || continue
            rel=${abs#/}
            { [ -e "$STAGE_PAYLOAD/$rel" ] || [ -L "$STAGE_PAYLOAD/$rel" ]; } \
                || die "archive member $member did not extract to expected path; live system untouched"
        done < "$MAP_FILE"
    fi

    # Apply config restore first (unit files, scripts, keys, accounts, apt).
    BACKUP_DIR=$RESTORE_FROM
    [ -f "$BACKUP_DIR/immutable.txt" ] || : > "$BACKUP_DIR/immutable.txt"
    restore_config_backup "$RESTORE_FROM"

    # Copy staged vendor payloads back to their exact original paths.
    if [ -n "$RESTORE_ARCHIVE" ]; then
        while IFS="$(printf '\t')" read -r member abs; do
            [ -n "$abs" ] || continue
            rel=${abs#/}
            full=$(target "$abs")
            parent_abs=$(dirname "$abs")
            mkdir -p "$(dirname "$full")"
            clear_immutable "$parent_abs"
            clear_immutable "$abs"
            rm -f "$full"
            cp -a "$STAGE_PAYLOAD/$rel" "$full"
        done < "$MAP_FILE"
    fi
    if [ -n "$STAGE_PAYLOAD" ] && [ -d "$STAGE_PAYLOAD" ]; then
        rm -rf "$STAGE_PAYLOAD"
    fi
    STAGE_PAYLOAD=""

    # Handover safety: never leave lce-driver enabled at boot next to restored,
    # potentially enabled vendor units. Unit file stays on disk; only boot
    # enablement symlinks are removed (re-enable explicitly if choosing LCE).
    ld_dir=$(target /etc/systemd/system)
    for wd in "$ld_dir"/*.wants "$ld_dir"/*.requires; do
        [ -d "$wd" ] || continue
        if [ -L "$wd/lce-driver.service" ]; then
            rm -f "$wd/lce-driver.service"
        fi
    done

    # Re-apply immutable flags recorded by clear_immutable/restore.
    reapply_immutable
    restore_apt_holds_online

    if [ "$OFFLINE" = 0 ]; then
        systemctl daemon-reload
        systemctl reset-failed monitor.service monitor-dog.service emaldo-access.service >/dev/null 2>&1 || true
        sshd_bin=$(command -v sshd 2>/dev/null || echo /usr/sbin/sshd)
        if "$sshd_bin" -t >/dev/null 2>&1; then
            if systemctl is-active --quiet ssh.service; then systemctl reload ssh.service >/dev/null 2>&1 || true; fi
            if systemctl is-active --quiet net-helper.service; then systemctl reload net-helper.service >/dev/null 2>&1 || true; fi
        else
            echo "WARNING: restored sshd config fails sshd -t; sshd NOT reloaded (current sessions still work)" >&2
        fi
    fi

    note "restore: original configuration restored from $RESTORE_FROM"
    note "lce-driver boot autostart disabled for handover (unit file kept; driver is not started)."
    if [ -z "$RESTORE_ARCHIVE" ]; then
        note "NOTE: --archive was not given, so deleted vendor executables ($VENDOR_BINS) were NOT restored."
        note "      Re-run with --archive /path/device-rootfs.tar (from your full rootfs backup) before starting the vendor app."
    else
        note "Restored deleted vendor executables from the rootfs archive."
        note "Restored Emaldo apt sources/keys too (this deliberately re-opens the Emaldo package channel)."
    fi
    note "To hand the battery back to the vendor stack (pure vendor mode, no bridge):"
    note "  # (lce-driver is already stopped and disabled for handover)"
    note "  systemctl disable --now lce.service 2>/dev/null || true"
    note "  systemctl enable monitor.service monitor-dog.service"
    note "  systemctl start monitor.service && systemctl start monitor-dog.service"
    note "  # Then verify: systemctl is-active monitor monitor-dog; pgrep -x app"
    note "  # Only AFTER restore is complete and verified should uninstall.sh --purge be considered."
}

if [ "${VENDOR_LOCKOUT_LIB_ONLY:-0}" != "1" ]; then
    case "$ACTION" in
        apply) do_apply ;;
        restore) do_restore ;;
        status)
            mcu_mod_status
            if check_status; then
                note "vendor-lockout: status OK"
                exit 0
            else
                note "vendor-lockout: status FAILED ($FAILURES check(s) failed)" >&2
                exit 1
            fi
            ;;
    esac
fi
