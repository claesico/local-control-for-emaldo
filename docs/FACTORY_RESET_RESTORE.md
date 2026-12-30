# What a vendor "factory reset" destroys, and how to put it back

Derived by diffing the unit's `/etc` and `/root` against
`emaldo-powercore-20261125-0826/device-rootfs.tar` after the reset of
2026-11-27. Method: hash every file on the unit, hash every file in the backup,
join on path, compare.

    ssh root@unit -p 59282 'cd /etc && find . -type f | while read f; do
        echo "$(sha256sum "$f" | cut -c1-16) $f"; done' > now.txt
    # same in the extracted backup -> bak.txt
    join -j2 <(sort -k2 now.txt) <(sort -k2 bak.txt) | awk '$2!=$3'

## What the reset actually deletes

It is a *partial* reset: it clears vendor state but leaves the OS intact.

| Path | Effect if missing |
|---|---|
| `/etc/hps/networking/{netctl,netctl-supervisor,wpa-action,common.sh}` | **no interface is ever brought up** - `netctl.service` runs and does nothing. Radio associates, no address. |
| `/etc/network/interfaces.d/{wlan0,eth0}` | no stanza to bring up |
| `/etc/network/if-post-down.d/wireless-tools` | wpa teardown hook missing; half-configured supplicant |
| `/etc/wpa_supplicant/wpa_supplicant.conf` | no credentials (networks scanned but never joined) |
| `/etc/dhcp/dhclient.conf` | default dhclient behaviour |
| `/etc/resolv.conf` | no resolver |
| `/etc/dhcp/debug` | dhclient debug target |
| **user `emaldodiag` (uid/gid 1000)** and `/home/emaldodiag` | vendor diagnostic identity gone |
| `/etc/sudoers.d/diagchan-emaldodiag` | its sudo rights |
| `/root/.reset_data` | written *by* the reset; while present the app treats the unit as unprovisioned and resets its legacy db on every start |

## What survives

`.device_id`, `.model`, `.regtoken`, `bin/app`, `filedb/baseinfo_v1`, the
`/root/db` tree, `/opt/emaldo/*`, `/etc/systemd/system/*`, SSH keys.

`/root` after the reset is a *superset* of the backup (33 entries vs 12): the
reset deletes nothing there, it only writes `.reset_data`.

**Field confirmation (2026-12-16, SE4 User's vendor-managed unit):** after an
IoT-button reset (3 beeps → reboot → 2 beeps) + recommissioning in the app,
`net-helper.service` (sshd on `:59282`), `authorized_keys`, and `/root`
(including all `lce` binaries) survived; `.regtoken` and `.reset_data` were
re-created around commissioning. This means a disk-logging `candump` started
before commissioning can capture the vendor recovery sequence even if the
interactive SSH session drops (see `ISSUES.md` §3).

## Restore procedure

1. Recreate the account first (uid/gid matter for file ownership):

       groupadd -g 1000 emaldodiag
       useradd -u 1000 -g 1000 -d /home/emaldodiag -s /bin/bash \
               -c diagchan_managed emaldodiag
       usermod -L emaldodiag

2. Pull each `/etc` file from your backup tarball (`device-rootfs.tar`) with
   `tar xOf` - **not** a directory extract: several carry the immutable
   attribute and extract unreadable. Run this on the machine holding the
   backup (your laptop is fine; a NAS or another computer is only needed if
   you want an off-box copy):

       tar xOf /path/to/device-rootfs.tar etc/hps/networking/netctl > netctl
       scp -P 59282 netctl root@<battery-ip>:/root/netctl

3. Install with `chown 0:0`, `chmod 755` for scripts, `644` for data. Make sure
   `/etc/hps` and `/etc/hps/networking` are **755** - a 640 directory breaks the
   launcher silently, and the file reads as permission-denied even to root.

4. Clear immutable flags on anything being replaced:

       chattr -i /etc/resolv.conf /etc/hosts /etc/network/interfaces

5. Remove `/root/.reset_data` (keep a copy) so the app stops resetting its
   legacy database on every start.

6. Reboot, then verify: `wlan0` has an address, `systemctl is-active netctl
   wpa_supplicant lce monitor monitor-dog` all active, and
   `getent hosts api.emaldo.com` points at the unit.

## Expected result

After restoring the list above, the unit comes up with `wlan0` addressed, five
units active, no LTE interface, and the vendor names resolving to the unit
itself. Boot to a usable SSH takes about 30 s.

## Not the cause (checked and excluded)

## Not the cause (checked and excluded)

`/root/.config` (empty in the backup too), `/opt/emaldo` (survived), the
`group-`/`passwd-` shadow copies (renames, not changes), and `/root/db` itself
(present, and a superset of the backup).
