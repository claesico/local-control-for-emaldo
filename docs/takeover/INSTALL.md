# Install the driver and switch the battery over to it

You have reached this page from the [USB method](USB.md). By now you should
have **SSH access** to the battery. This page turns that access into the end
state:

- your own SSH key is installed so access survives reboots, and
- **our driver (`lce`) is installed, enabled at boot, and running in place of
  the vendor app**, and
- Emaldo's automatic package updater, reverse SSH tunnel, vendor diagnostic
  login paths, and Emaldo-controlled APT repository **cannot take control back**
  ([Step 5a](#step-5a-vendor-lockout-and-debian-apt-sources), closing
  [issue #88](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/88)).

> **One owner at a time, and it must hold across reboots.** The vendor app
> (`monitor` + `monitor-dog`, binary `/root/bin/app`) and our driver both drive
> the same hardware (the MCU, the CAN bus, the display). They must never run
> together. `lce-driver.service` `Conflicts=` with both vendor units, but a
> conflict only stops what is *running* — if the vendor units stay **enabled**
> they come back at every boot and race the driver.

> **Issue #88 is why stopping the vendor app is not enough.** On stock firmware
> the vendor's automatic system update job (`/etc/cron.daily/rootfsd-upgrade`,
> run daily around 06:25 through `cron.service`) and vendor APT source
> (`/etc/apt/sources.list.d/emaldo.list` on `files.emaldo.com`) stay active even
> in Driver mode. Vendor packages (`iot-v2-release`, `iot-v2-monitor`,
> `iot-v2-mcu`, `iot-v2-setting`) have root install scripts that recreate the
> update job, replace vendor binaries and systemd unit files, **re-enable**
> `monitor.service` and `monitor-dog.service`, replace `/etc/rc.local` and udev
> rules, and replace the MCU kernel module on disk. Starting a monitor unit
> makes systemd stop `lce-driver.service` through `Conflicts=` — and because
> systemd stopped it, `Restart=on-failure` does **not** start it again.
> Step 2 stops the app for today; **Step 5a stops Emaldo from coming back.**

> **Two ways this guide differs from older revisions.**
> 1. **Step 5a deletes dangerous vendor files** instead of only masking units.
>    `systemctl mask` symlinks `monitor.service` to `/dev/null`, which is not a
>    regular file (`test -f` is false) and can trip the vendor monitor fallback
>    in `/etc/rc.local`. Deleting the vendor executables *and* neutralizing their
>    direct command lines in `rc.local` removes that fallback's target outright.
> 2. Once Step 5a has run, **`emaldo-mode vendor` and plain `systemctl start
>    monitor` cannot switch back** because the vendor binaries are gone. Going
>    back to the vendor app then means running **`vendor-lockout.sh restore`
>    from your full rootfs backup** ([Step 7](#step-7--how-to-switch-back-to-the-vendor-app-reversal)).
>    Making a full backup is an **optional** step below, but it is **strongly
>    recommended** before deleting anything.

> **Never touch the hardware watchdog or core networking.**
> `watchdog.service` feeds the hardware watchdog (~20 s reset line); stopping
> it can hard-reset the computer module. `netctl.service` (`networks`),
> `wpa_supplicant`, `dhclient`, `/etc/hps/networking/*`, the Wi-Fi AIC modules
> and `aic8800_module_load.service` bring up Ethernet and Wi-Fi. Keep them all.
> Likewise never hot-swap (`rmmod`/`insmod`) `mcu_driver.ko` on a live battery.

## Prerequisites

- SSH works: `ssh -p 59282 root@<battery-lan-ip>` (key auth only).
- The `lce` binary and deploy scripts are on the unit. The easy way from a
  checkout is our deploy script:

  ```sh
  # on your build machine, from the repo root
  app/deploy/deploy.sh emaldo-battery --install   # pushes binary + all deploy scripts, runs install.sh
  ```

  where `emaldo-battery` is an SSH alias for the unit (host, `Port 59282`,
  `User root`, your key). Without `--install`, `deploy.sh` pushes the files and
  you run `/root/emaldo-local/install.sh` yourself in Step 3.

  If you use a **pre-built release bundle** instead
  (`local-control-for-emaldo-armv7.tar.gz` from the
  [GitHub Releases](https://github.com/local-control-for-emaldo/local-control-for-emaldo/releases)
  page):

  ```sh
  # on your computer, in the directory where you downloaded the bundle
  tar -xzf local-control-for-emaldo-armv7.tar.gz
  (cd bundle-armv7 && sha256sum -c SHA256SUMS)     # must say lce: OK

  ssh -p 59282 root@<battery-lan-ip> mkdir -p /root/emaldo-local
  scp -P 59282 bundle-armv7/lce root@<battery-lan-ip>:/root/emaldo-local/lce.new
  scp -P 59282 \
      bundle-armv7/install.sh \
      bundle-armv7/uninstall.sh \
      bundle-armv7/vendor-lockout.sh \
      bundle-armv7/lce.service \
      bundle-armv7/lce-driver.service \
      root@<battery-lan-ip>:/root/emaldo-local/
  ssh -p 59282 root@<battery-lan-ip> 'chmod 700 /root/emaldo-local/lce.new /root/emaldo-local/*.sh'
  ```

  Then continue at Step 1. `install.sh` also copies `vendor-lockout.sh` next to
  itself into `/root/emaldo-local/` automatically when it is present.

  > **Already running the driver and only upgrading the binary through the web UI?**
  > The web-UI updater replaces `/root/emaldo-local/lce` only — it never runs
  > `install.sh` and never copies new deploy scripts. Version 0.40.5+ will show
  > a web warning banner about unclosed vendor update paths and MCU module
  > drift, but to get `vendor-lockout.sh` on the unit you must either unpack the
  > matching release bundle as above (copy at least `vendor-lockout.sh` to
  > `/root/emaldo-local/`) or run `deploy.sh` from a checkout. You do **not**
  > need to reinstall `lce` to run the lockout on an already-working Driver.

## Step 1 — Install and prove your own SSH key

This is the durable part: `/root/.ssh/authorized_keys` is on persistent storage
and is read on every connection. Do it **first** so you never depend on the
temporary access route again.

```sh
# on your computer: generate a key if you do not have one
ssh-keygen -t ed25519 -f ~/.ssh/emaldo_battery -C "you@example"
```

Install the **public** half on the unit. If you arrived via the USB method you
may have done this already on the mounted disk — this is the same step done from
the shell:

```sh
mkdir -p /root/.ssh && chmod 700 /root/.ssh
cat >> /root/.ssh/authorized_keys <<'EOF'
ssh-ed25519 AAAA... you@example
EOF
chmod 600 /root/.ssh/authorized_keys
```

Add a host alias to your `~/.ssh/config` (adapt host/port/key):

```sshconfig
Host emaldo-battery
    HostName <battery-lan-ip>
    Port 59282
    User root
    IdentityFile ~/.ssh/emaldo_battery
    IdentitiesOnly yes
    StrictHostKeyChecking accept-new
```

**Prove it in a brand-new session** before touching anything else (open a second
terminal window and keep both open):

```sh
ssh emaldo-battery uname -m
# armv7l
```

Now copy the **public** key file itself onto the unit (public keys are not
secret) — Step 5a uses it to prove it is keeping *your* key and not locking you
out:

```sh
# on your computer
scp ~/.ssh/emaldo_battery.pub emaldo-battery:/root/emaldo-local/owner.pub
```

If you use **more than one** root key that must survive lockout, install each in
`/root/.ssh/authorized_keys`, prove a fresh login for the main one, copy each
`.pub` file over (e.g. `owner2.pub`), and pass each with its own `--keep-pubkey`
flag in Step 5a.

### Keep SSH alive — the watchdog service

The vendor stack has been seen to **stop the ssh service** it knows about,
which locks you out even though the key and config are right. The robust fix
is a second `sshd` under a name the vendor does not know, with
`Restart=always`: while the stock sshd owns the port it fails to bind and
retries every 5 s; the moment the vendor's stops, it takes over. **The
installer creates this service for you** (`install.sh` writes, enables and
starts `net-helper.service`, idempotently). On a manual install, do it
yourself:

```sh
cat << 'EOF' > /etc/systemd/system/net-helper.service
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
EOF
systemctl enable --now net-helper.service
```

Keep `net-helper.service` even after locking out Emaldo — it is *your* SSH
safety net, not vendor code. (Reported by Hannes Westman, who hit the stopped-ssh
case on two units.)

## Optional full rootfs backup (strongly recommended)

**This step is optional — you can do the lockout without it — but it is strongly
recommended before Step 5a deletes vendor executables.** A complete backup of
the module's root filesystem is the only way to put stock vendor files back
without downloading anything from Emaldo. There are two ways to make one.

> **Keep the backup private and off the battery.** A full rootfs archive
> contains SSH host private keys, vendor tokens and account password hashes.
> Set `umask 077` before creating it, store it on your own computer or NAS
> (not public cloud shares), and do not rely on `/root/emaldo-local/backups/`
> surviving `uninstall.sh --purge` (the lockout script refuses `uninstall.sh`
> and `uninstall.sh --purge` while the vendor controller is deleted, but
> deleting that directory by hand after a purge is forever).

### Option A — Offline tar from the USB-mounted root disk (cleanest snapshot)

If you took over with [USB.md](USB.md), do this on your Linux laptop **while the
root partition is still mounted at `/mnt/emaldo-root`** (Step 5 of USB.md, unit
not booted). Nothing can change files mid-copy:

```sh
# on your Linux laptop, root partition mounted at /mnt/emaldo-root
umask 077
mkdir -p ~/emaldo-backups
backup="$HOME/emaldo-backups/device-rootfs-$(date +%Y%m%d-%H%M%S).tar"
sudo tar --numeric-owner --acls --xattrs --one-file-system \
    -cpf "$backup" -C /mnt/emaldo-root .

# verify it is readable and actually contains the vendor and boot files
sudo chmod 600 "$backup"
tar -tf "$backup" | grep -E '^\./(root/bin/app|etc/rc\.local)$'   # expect BOTH lines
sha256sum "$backup" > "$backup.sha256"
ls -lh "$backup"
```

Then finish USB.md (unmount cleanly, close the cabinet, boot) and come back to
Step 2. Option A can also be done right after Step 1 over SSH with the unit
booted — offline is simply cleaner.

### Option B — Live over SSH, streamed straight to your computer

Works on an already-taken-over unit without unmounting anything and needs **no
extra disk space on the battery** (the archive streams over SSH to your
computer). Because it is a live copy, rapidly changing log files may differ by
a second, which does not matter for restoring vendor programs and config:

```sh
# on your computer, using the alias proven in Step 1
umask 077
mkdir -p ~/emaldo-backups
backup="$HOME/emaldo-backups/device-rootfs-$(date +%Y%m%d-%H%M%S).tar"
ssh emaldo-battery 'tar --numeric-owner --acls --xattrs --one-file-system -cpf - -C / .' > "$backup"

# verify the archive before relying on it (~1.7 GB on a stock unit)
chmod 600 "$backup"
tar -tf "$backup" | grep -E '^(\./)?(root/bin/app|etc/rc\.local)$'   # expect BOTH lines
sha256sum "$backup" > "$backup.sha256"
ls -lh "$backup"
```

Notes on backups:

- `--one-file-system` backs up the root filesystem itself and skips `/proc`,
  `/sys`, `/dev`, `/run` and network mounts. Keep the exact filename; Step 7's
  restore takes it as `--archive`.
- Plain `tar` does not store ext4's `chattr +i` inode flag. The lockout script
  records and restores immutable flags for the config files it touches, and it
  clears immutable flags on its backup targets itself. If you also want a
  bit-exact block-level eMMC image (`device-mmcblk1-full.img`, which preserves
  every inode flag), see
  [../RECOVERY_HARDWARE.md](../RECOVERY_HARDWARE.md#what-the-backups-contain).
- Whether or not you make a full tar above, Step 5a always writes its own
  root-only `config-backup.tar` (apt sources, SSH config and keys, `passwd` and
  `shadow`, sudoers rules, `/etc/hosts`, `rc.local`, unit files and symlinks,
  `rootfsd` shell scripts, and original `dpkg` maintainer scripts). You can copy
  that small archive to your computer too after Step 5a for extra safety.

## Step 2 — Stop **and disable** the vendor app, in the right order

Stopping is not enough: the vendor units are normally `enabled`, so at the next
boot they start alongside our driver and fight over the Modbus/CAN/MCU buses —
and `monitor-dog` has `Restart=always`, so it resurrects the app within ~10 s.
**Disable them** so the driver owns the box across reboots.

On the unit:

```sh
systemctl disable --now monitor-dog.service   # FIRST: supervisor has Restart=always
systemctl disable --now monitor.service       # then the app (/root/bin/monitor, /root/bin/app)
pkill -x app 2>/dev/null || true              # exact process name only; never pkill -f
```

Verify nothing of the vendor stack is left running **or enabled**:

```sh
systemctl is-active  monitor.service monitor-dog.service   # both -> inactive
systemctl is-enabled monitor.service monitor-dog.service   # both -> disabled
pgrep -x app                                              # no output
```

> `deploy.sh --install` / `install.sh` in the **driver** role does this for you
> (`disable --now` both vendor units before enabling `lce-driver`), so if you
> already ran the installer you can verify instead of repeating. Do it by hand
> on a manual install or on a box where vendor units were re-enabled.

> On units where the vendor stack was **removed** (`systemctl is-enabled monitor`
> reports "No such file" / not-found), that is fine — there is nothing left to
> disable or race.

## Step 2a — Vendor tunnel and SIM card notes (what lockout also handles)

Two more OS-level vendor paths sit outside `monitor.service`: the reverse SSH
tunnel `emaldo-access.service` and the LTE modem. **Step 5a's lockout handles
both**, so this step is mainly for deciding two options before you run it.

### Turn off the vendor remote-access tunnel

`emaldo-access.service` is normally a reverse SSH tunnel (`ssh -N -R …
root@<vendor-host>`, `Restart=always`), which lets the vendor log in to this
box's sshd on port 59282 from outside. **Read its `ExecStart` before Step 5a:**

```sh
systemctl cat emaldo-access.service
```

- **Vendor destination (stock):** do nothing extra — Step 5a stops, disables
  and deletes `emaldo-access.service` (and its boot links) by default.
- **Your own jump host:** some people repurpose the name `emaldo-access.service`
  for *their own* tunnel. If `ExecStart` dials **your** server and you want to
  keep it, pass `--keep-access-tunnel` to Step 5a's `apply`. Otherwise leave the
  flag off.

### Close or remove the SIM card (cellular backup uplink)

The LTE modem (USB `1-1.3`, SIMCom A76XX, `1e0e:9011`, `ppp0`) is a backup uplink
that bypasses home-router DNS and firewall rules. Step 5a's online `apply`
closes it **at runtime** (`pkill -x pppd`, unbinds USB `1-1.3`, brings `ppp0`
down). Two things matter:

1. USB unbind alone does **not** survive a reboot — modem re-enumeration binds
   it again. In pure Driver mode with the vendor `/root/bin/app` deleted, nothing
   from the vendor app redials `pppd` (`pppd` is spawned detached by the app;
   there is no `pppd.service` unit). Deleting the app is therefore the main
   protection.
2. The **only** boot- and OTA-proof cellular block is **physically removing the
   SIM card**. If you still have the cabinet open from the USB method, this is
   the easiest moment to pull the SIM (with the unit powered off per USB.md).

To close the cellular data path manually before Step 5a:

```sh
echo 1-1.3 > /sys/bus/usb/drivers/usb/unbind 2>/dev/null || true
pkill -x pppd 2>/dev/null || true              # exact name, never pkill -f
ip link set ppp0 down 2>/dev/null || true
```

If you removed the SIM physically, power the unit off first and re-seat or omit
the SIM with the cabinet open. Never pulse USB reset GPIO4 or write MCU power
registers to cut the modem — those can reset Wi-Fi or power off the Linux module.

## Step 3 — Install the driver

If you used `deploy.sh --install`, this already ran `install.sh` and you can skip
to Step 4 (the script prints `role: driver … driver: active`). Otherwise run it
yourself on the unit:

```sh
chmod 700 /root/emaldo-local/install.sh /root/emaldo-local/vendor-lockout.sh
/root/emaldo-local/install.sh
```

A **fresh install defaults to the driver role**: it installs the binary and both
service units, disables the bridge unit, **enables and starts
`lce-driver.service`**, copies `vendor-lockout.sh` to `/root/emaldo-local/` if it
is next to `install.sh`, installs `net-helper.service`, and prints a status
block. If it prints a `warning:` about Emaldo app/update paths still being
present, that is expected until Step 5a.

> On an **update** the installer restarts whichever role was already running
> (driver or bridge). If it reports `role: bridge`, switch to the driver
> afterwards (Step 4).

## Step 4 — Switch to the driver (if not already there)

If the installer reported `role: bridge`, or you want to be explicit, flip it to
the driver:

```sh
systemctl disable --now monitor-dog.service   # stop + disable the vendor stack first
systemctl disable --now monitor.service
pkill -x app 2>/dev/null || true
systemctl disable --now lce.service           # bridge must not hold ports 443/4443
systemctl enable  --now lce-driver.service
```

If a hand-made `/usr/local/bin/emaldo-mode` script exists on your unit it can also
flip roles before lockout (`emaldo-mode driver`). It is **not** shipped by this
repository, and after Step 5a switching to vendor or bridge is **not** a valid
operation until you run `vendor-lockout.sh restore` (Step 7) first — the
`/root/bin/app` binary it would try to start no longer exists.

## Step 5 — Verify the handover

Do all of this **before** deleting vendor files in Step 5a:

```sh
systemctl is-active lce-driver                 # -> active
pgrep -x app                                   # -> nothing (vendor app gone)
pgrep -f "lce run"                             # -> nothing (bridge gone; never use -f to kill)
timeout 4 candump can0 | wc -l                 # -> >0 once the CAN poller is on
systemctl is-active net-helper.service         # -> active (or stock ssh.service active)
```

From your computer, open **another brand-new SSH session** using your alias and
confirm it logs in with your key:

```sh
ssh emaldo-battery 'echo fresh-ssh-ok && systemctl is-active lce-driver'
# fresh-ssh-ok
# active
```

Then open the web app from a browser on the same network:

```
http://<battery-lan-ip>:8080       plain HTTP, LAN only (if enabled)
https://<battery-lan-ip>:4443      HTTPS (self-signed)
```

On the very first visit you set the admin password and (optionally) the MQTT
broker in the setup wizard. After that, day-to-day operation — dashboard,
optimizer plan, schedule, settings — is described in the
**[user manual](../manual/README.md)**.

**What still needs your input after a fresh install** (nothing here is on by
default; the web app works without any of it, but the optimizer and MQTT do
not):

- **Prices** (Settings): enable and set your Nord Pool delivery area
  (e.g. `SE4`, `DK1`, `FI`) — without it there is no price-aware planning.
- **Solar forecast** (Settings): enable and add your strings (panels, Wp,
  tilt, azimuth) if you have PV.
- **MQTT** (Settings): broker URL plus username/password if your broker needs
  them. Note that if you set `mqtt.command_token`, Home Assistant's generated
  command buttons/selects do not carry that token and will be refused by design;
  protect the broker with ACLs or leave `command_token` empty on a trusted LAN.
- **EV charger present** (Setup → Battery / hardware): on by default; turn
  it off if you have no charger so the EV tab and polling stay away.
- **Planner** (Plan page): pick Quick, Optimal, Simple, Phone or Vendor and apply.

## Step 5a: Vendor lockout and Debian APT sources

This step closes the issue #88 package-update path and the vendor's remaining
OS/remote access paths, and switches APT to official Debian repositories.

### Before you run it

1. **Verify Step 5 and your fresh SSH login above.** Online `apply` **refuses to
   run** unless `lce-driver.service` is active, `lce.service` (bridge) is not
   active, `/usr/share/keyrings/debian-archive-keyring.gpg` exists, root has an
   existing `authorized_keys` file, your current `sshd` config passes `sshd -t`,
   and every `--keep-pubkey` key is valid **and already installed** in root's
   `authorized_keys`.
2. **Decide on `vendor_cloud`** (optional Emaldo server connection used for
   things like caching the server `C1..S2` price template):
   - Pure local Driver (`driver.vendor_cloud.enabled` is `false`, the default):
     run the default full lockout below. It pins Emaldo cloud and download host
     names in `/etc/hosts` and refuses to run if it sees `vendor_cloud` enabled
     in `config.json`.
   - You deliberately use `driver.vendor_cloud.enabled = true`: pass
     `--keep-vendor-cloud`. Then `api`/`dp`/`ems`/`mqtt1` and E2E endpoints are
     left reachable while vendor **package/download hosts** (`files.emaldo.com`,
     `files.oms.emaldo.com`, `files.digi.iot.emaldo.com`) and vendor DoH
     (`doh.emaldo.com`) are still pinned and all vendor updater/app binaries are
     deleted. Note that cloud-triggered commands still only do anything if
     you separately enable `commands.control` (default off); lockout does not
     change that.
3. **Decide on `emaldo-access.service`** from the `systemctl cat` check in
   Step 2a: stock vendor tunnel -> omit extra flag (it gets deleted); your own
   jump host -> pass `--keep-access-tunnel`.

### Run it

On the unit (keep your current SSH session open until all checks pass):

```sh
# 1. Show current exposure (expected to print FAIL lines before lockout, and exit 1)
/root/emaldo-local/vendor-lockout.sh status || true

# 2. Apply the full local-independence lockout (repeat --keep-pubkey for extra operator keys)
/root/emaldo-local/vendor-lockout.sh apply --yes \
    --keep-pubkey /root/emaldo-local/owner.pub

# 3. Re-check: must end with "vendor-lockout: status OK" and exit 0
/root/emaldo-local/vendor-lockout.sh status
```

Variants:

```sh
# Using driver.vendor_cloud.enabled = true (keep cloud API endpoints reachable):
/root/emaldo-local/vendor-lockout.sh apply --yes \
    --keep-pubkey /root/emaldo-local/owner.pub --keep-vendor-cloud

# Only after systemctl cat proved emaldo-access.service dials YOUR OWN jump host:
#   add --keep-access-tunnel to the apply command

# You already audited every line of /root/.ssh/authorized_keys and deliberately
# want to keep all of them instead of passing --keep-pubkey:
/root/emaldo-local/vendor-lockout.sh apply --yes --keep-all-root-keys
```

Options reference (`apply`):

| Flag | Meaning |
|---|---|
| `--yes` | Required confirmation for deleting vendor files. Without it nothing changes. |
| `--keep-pubkey FILE` | Keep only this proven root public key in `/root/.ssh/authorized_keys`. Repeatable. Must already be in that file or `apply` aborts before changes. |
| `--keep-all-root-keys` | Alternative to `--keep-pubkey` (mutually exclusive): do not filter root's key file. Use only after reviewing every key yourself. |
| `--keep-vendor-cloud` | Keep Emaldo cloud API/relay/MQTT endpoints reachable for `vendor_cloud`; still block package/OTA download hosts. Required when `vendor_cloud` is enabled. |
| `--keep-access-tunnel` | Leave `emaldo-access.service` installed and enabled/active. Only use if `systemctl cat` showed it belongs to **you**, not Emaldo. |
| `--skip-apt-update` | Skip the best-effort `apt-get update` metadata fetch at the end of `apply`. |
| `--root DIR` | Offline mode on a mounted rootfs: file changes only, no `systemctl`/`apt-mark`/`apt-get`/`sshd -t` and no online driver-active check. **Do not use this for first-time lockout before `lce-driver` has been booted and verified online** (it also skips `apt-mark hold`). Intended for tests and offline recovery. |

### Exactly what `vendor-lockout.sh apply` does

1. **Backs up before touching anything** into a fresh root-only directory
   `/root/emaldo-local/backups/vendor-lockout-YYYYMMDD-HHMMSS/` (mode `0700`):
   - `config-backup.tar` (mode `0600`) with the original `/etc/apt` sources and
     any Emaldo preference/auth files and named Emaldo `.gpg` keyrings,
     `/etc/ssh/sshd_config`, `/root/.ssh/authorized_keys`, `/etc/hosts`,
     `/etc/passwd`, `/etc/shadow`, `/etc/rc.local`, `/etc/crontab`, removed
     cron/sudoers/diag-key files, removed unit files and their `.wants` /
     `.requires` symlinks, the `rootfsd` shell scripts, `rootfs-manager`, and
     the original `dpkg` maintainer scripts and `.triggers` files it replaces.
   - `config-rels.txt` and `config-missing.txt` (so `restore` can also remove
     files `apply` created), `immutable.txt` (original `chattr +i` flags),
     `apt-held-before.txt` / `apt-held-added.txt`, `manifest.txt` (including
     `sha256` of `/root/bin/mcu_driver.ko` and `/etc/rc.local` before changes),
     and `deleted-files.txt` (the deleted vendor executables).
   - It prints and records this directory as `backup_dir` in
     `/root/emaldo-local/state/vendor-lockout`. Repeated `apply` runs keep the
     **original** `backup_dir` value in the state file. **Write down that
     original directory path** — later `apply` runs after tampering will have
     newer backup folders containing the newer state, not the pristine one.
2. **Hardens SSH first and proves it before deleting any vendor file:**
   - Filters `/root/.ssh/authorized_keys` to your `--keep-pubkey` keys (keeping
     original key lines and options such as `restrict`), unless you chose
     `--keep-all-root-keys`.
   - Moves `Include /etc/ssh/sshd_config.d/*.conf` to **line 1** of
     `/etc/ssh/sshd_config` (before any global `PermitRootLogin`/`Match` block
     so OpenSSH's first-match rules and `Match` scoping cannot neutralize it)
     and writes `00-lce-takeover.conf` with:
     `PermitRootLogin prohibit-password`, `PubkeyAuthentication yes`,
     `PasswordAuthentication no`, `ChallengeResponseAuthentication no`.
     Port 59282 is left unchanged.
   - Runs `sshd -t` **and** checks effective `sshd -T` values. If validation
     fails it restores the original `sshd_config` and `authorized_keys` from
     `config-backup.tar` and aborts **before touching vendor files**.
   - At the end reloads `ssh`/`sshd` and `net-helper` (SIGHUP reload keeps your
     current sessions open). Still test a brand-new SSH session yourself.
3. **Stops vendor units in safe order while `lce-driver` keeps running:**
   stops and disables `monitor-dog.service` **before** `monitor.service`, then
   (unless `--keep-access-tunnel`) `emaldo-access.service`, then any loaded
   `dc-*.service` diagchan units; kills leftover processes by **exact**
   `/proc/<pid>/exe` match against the vendor binaries (never `pkill -f`).
   If `rootfsd` scripts are running it freezes and terminates only those script
   processes, **never killing `dpkg` or `apt` mid-transaction** (it waits for
   `dpkg`/`apt` and refuses rather than interrupting a package write). It does
   **not** stop `cron.service`, so Debian's own daily jobs (logrotate, man-db,
   dpkg) keep running.
4. **Switches APT to generic official Debian sources and disables Emaldo's APT
   path:**
   - Replaces `/etc/apt/sources.list` with official Debian lines for the
     system's Debian codename (detected from `/etc/os-release`; `bullseye` on
     stock Power Core):

     ```text
     deb [signed-by=/usr/share/keyrings/debian-archive-keyring.gpg] http://deb.debian.org/debian bullseye main contrib non-free
     deb [signed-by=/usr/share/keyrings/debian-archive-keyring.gpg] http://deb.debian.org/debian bullseye-updates main contrib non-free
     deb [signed-by=/usr/share/keyrings/debian-archive-keyring.gpg] http://security.debian.org/debian-security bullseye-security main contrib non-free
     ```

     On Debian 12+ it also adds `non-free-firmware`. `signed-by=` means APT
     accepts signatures **only** from Debian's archive signing key for these
     repos, ignoring any vendor key that might still sit in a global keyring.
   - Removes all active `.list` and `.sources` files in
     `/etc/apt/sources.list.d/` (not just `emaldo.list`). That also disables any
     **other third-party APT repositories** you had configured there — they are
     backed up in `config-backup.tar` and can be re-added after review. Only
     non-active files such as READMEs stay.
   - Removes files mentioning `emaldo` in `/etc/apt/preferences.d/` and
     `/etc/apt/auth.conf.d/`, and Emaldo-named keyring files in
     `/etc/apt/trusted.gpg.d/`, `/etc/apt/keyrings/` and `/usr/share/keyrings/`
     (including `/usr/share/keyrings/emaldo.gpg`, all backed up for restore).
   - Runs `apt-mark hold` on installed `iot-v2-*` packages online (recording
     which were already held so `restore` only unholds the ones lockout added).
   - Checks `/etc/resolv.conf` permissions and restores standard Debian
     `0644` if it was root-only `0600` (field-verified on a Power Core: `0600`
     let root `getent` resolve while APT's unprivileged `_apt` worker failed
     with "Temporary failure resolving"; nameservers are never changed and
     original mode is restored by `restore`). Runs a best-effort
     `apt-get update` (skipping desktop icon indexes and translations to save
     bandwidth) against the official Debian sources. APT sometimes exits `0`
     even when it prints `Err:` / `Failed to fetch`, so the script checks both
     exit code and output and prints a `WARNING:` if any index failed — lockout
     itself still succeeds.
     **It never runs** `apt-get upgrade`, `dist-upgrade`, `autoremove`,
     `apt-get install -f`, `dpkg -i`, or package remove/purge, and never disables
     APT's signature or expiry checks.
5. **Stops `rootfsd` directly and deletes dangerous vendor executables and units
   — without `/dev/null` masks:**
   - Deletes `/etc/cron.daily/rootfsd-upgrade` (on stock it is a symlink to
     `/usr/bin/rootfsd-upgrade`), the standalone `iot-v2-release` `postinst`
     copies `/usr/bin/rootfsd-{check,downgrade,upgrade}` (and any
     `/usr/bin/rootfsd-common` — those copies are not in `dpkg -L`), all four
     `/opt/emaldo/release/rootfsd-{check,common,upgrade,downgrade}` scripts, any
     other cron files referencing `rootfsd-` or `files.emaldo.com` (and matching
     lines in `/etc/crontab`), and the legacy opkg rootfs updater
     `/usr/bin/rootfs-manager` and `/etc/opkg/opkg.conf`. Also deletes the old
     renamed supervisor binaries `/root/bin/monitor.disabled` and
     `/root/bin/monitor-dog.disabled` (backed up in `config-backup.tar` and
     restored from there by `restore`). All `rootfsd` and `.disabled` files
     are backed up in `config-backup.tar`, so `restore` restores them from
     there. Non-executable version and metadata files under `/opt/emaldo`
     (`info/`, `device_type`, `version_rootfs`, `release.info`, package
     manifests) are left alone; stock Debian `/etc/cron.daily/dpkg` and
     `logrotate` are kept.
   - Replaces every `iot-v2-*` package's (and any package owning a `rootfsd`
     script's) `dpkg` maintainer scripts — `.preinst`, `.postinst`, `.prerm`,
     `.postrm` in `/var/lib/dpkg/info/` — with a marked `#!/bin/sh … exit 0`
     no-op and empties `.triggers` files. That means even `dpkg --configure -a`
     or a package reconfigure cannot run the vendor `postinst` that recreates
     cron jobs and services. It **does not** run `dpkg --remove`/`--purge` and
     never deletes files by iterating package `.list` files, because package
     lists can include OS files such as `/etc/rc.local`.
   - Deletes `/root/bin/app` (vendor cloud/E2E app and `diagchan`), `/root/bin/monitor`
     (vendor GPIO-27 factory-reset/IoT monitor), `/root/bin/monitor-dog`
     (supervisor), and `/root/bin/ota` (MD5-only SDK OTA client), recording
     their exact paths in `deleted-files.txt` for `--archive` restore.
   - Deletes the vendor unit files (`monitor.service`, `monitor-dog.service`,
     `emaldo-access.service` unless kept, `dc-*.service`) and any other unit
     file whose `ExecStart*` lines invoke those deleted vendor executables or
     `rootfsd-` scripts, plus their `.wants`/`.requires` symlinks. It never
     deletes `lce.service`, `lce-driver.service` or `net-helper.service` (even
     though `lce-driver.service` mentions monitor units in `Conflicts=`), and
     runs `systemctl daemon-reload`. Deleting the unit files leaves no
     `Conflicts=` target for a package-started dummy service.
   - Handles `/etc/rc.local` safely: it backs it up, keeps `insmod
     /root/bin/mcu_driver.ko` and every non-target line verbatim, and replaces
     only non-comment, non-continuation command lines directly invoking
     `/root/bin/monitor*`, `/root/bin/app` or `/root/bin/ota` with a `true # …`
     no-op, checking `sh -n` on both old and new text. If the original already
     fails `sh -n` it leaves it alone — the target binaries are deleted anyway.
     Because both binaries and unit files are gone, no `-f` fallback can start
     vendor monitor code outside systemd.
   - Never touches `watchdog.service`, `netctl.service`, `networks`, Wi-Fi/AIC
     modules, `/etc/hps`, `/lib/modules`, `/root/bin/cabinet`, or
     `/root/bin/mcu_driver.ko`.
6. **Pins vendor download (and by default cloud) names and locks diag logins:**
   - Writes its own separate `/etc/hosts` block between
     `# >>> lce vendor-lockout >>>` and `# <<< lce vendor-lockout <<<`
     (`0.0.0.0` and `::`) for `files.emaldo.com`, `files.oms.emaldo.com`,
     `files.digi.iot.emaldo.com`, `doh.emaldo.com`, plus (unless
     `--keep-vendor-cloud`) `api`, `dp`, `e2e2`, `e2e`, `ems`, `mqtt1`, `uac`,
     `s` and `dou` `.emaldo.com`. It does not touch the bridge's
     `# >>> emaldo-local (managed) >>>` block and never pins
     `api.dinsafer.com` (which `networks` may probe to decide network health).
     It does not add `prohibit` routes or edit `dhclient.conf`.
   - If `/etc/resolv.conf` still has a leftover bridge `127.0.0.1` nameserver
     pin and nothing is listening on UDP port 53, it restores nameservers from
     `/root/emaldo-local/state/resolv.conf.bak` (if that backup has a non-loopback
     nameserver) and leaves the file writable so Nordpool, GitHub and Debian
     DNS resolve quickly again. Otherwise it leaves `/etc/resolv.conf` alone.
   - Finds all uid ≥ 1000 accounts that are `diagchan_managed`, named
     `emaldodiag`, or referenced by a `diagchan-<user>` sudoers rule: locks
     their password hash in `/etc/shadow` (prefixing `!` only if not already
     `!`/`*` locked), sets their shell to `/usr/sbin/nologin`, deletes
     `/etc/sudoers.d/diagchan-*`, and deletes their `authorized_keys`. Normal
     human accounts, `/root` and `/etc/sudoers` are not touched.
   - Runtime cellular cut online: `pkill -x pppd`, unbind USB `1-1.3` if present,
     `ip link set ppp0 down` (physical SIM removal is the persistent version).
   - Verifies `lce-driver.service` is still active and runs all `status` checks.

### What about Debian security updates on Debian 11 (`bullseye`)?

Being honest matters here: Power Core ships Debian 11 (`bullseye`, kernel
`5.4.70`). As of **2027-01-01** we verified read-only against the official
servers:

- `https://deb.debian.org/debian/dists/bullseye/Release` (`oldoldstable`, HTTP
  200, `armhf` in `Architectures`), `bullseye-updates/Release` (HTTP 200), and
  `https://security.debian.org/debian-security/dists/bullseye-security/Release`
  (HTTP 200, `armhf`, last dated 2026-09-12) all exist and carry **no
  `Valid-Until` header**, so standard `apt-get update` works without weakening
  APT's signature or expiry checks.
- An isolated `apt-get update` for `armhf` against those three suites passes
  Debian archive GPG signature verification, and the downloaded official
  package indexes contain **zero** `iot-v2-*` or Emaldo package names (`apt-cache
  policy iot-v2-release` etc. show no candidate).
- However, Debian 11's regular LTS security support window has **ended**. Those
  official suites contain what was already published to them, not continuing
  new Debian security fixes. This switch removes Emaldo's control channel; it
  does not turn Debian 11 into a newly-supported OS release.

Practical advice:

- **Do not run `apt-get upgrade`, `apt full-upgrade` or `apt-get dist-upgrade`
  on the battery as part of lockout or normal maintenance.** Major library,
  kernel, initramfs, udev or OpenSSH changes on this custom 5.4.70 / i.MX6
  embedded image can break hardware or Wi-Fi bring-up, and vendor packages were
  never meant to coexist with blind OS upgrades.
- If you review a specific published Debian package update and consciously
  choose to install it (`sudo apt-get install --only-upgrade <package>`), check
  what dependencies it pulls first and have physical/USB recovery access
  ready. `iot-v2-*` packages are held so `apt` will not touch them unless you
  explicitly unhold them.
- Moving the SoM to a newer supported Debian release is a separate engineering
  project (kernel, device tree, `mcu_driver.ko` build, CH9344 and Wi-Fi modules)
  that belongs on a bench unit, not a live battery.

### Verify lockout

Run all of these on the unit (and keep a known-good SSH session open):

```sh
/root/emaldo-local/vendor-lockout.sh status       # must end "status OK", exit 0
systemctl is-active lce-driver.service            # -> active
systemctl is-active monitor.service monitor-dog.service   # inactive (or could not be found)
systemctl is-active emaldo-access.service         # inactive (unless you passed --keep-access-tunnel)
pgrep -x app                                      # no output
ls /root/bin/app /root/bin/monitor /etc/cron.daily/rootfsd-upgrade 2>&1   # No such file
grep -c 'emaldo' /etc/apt/sources.list           # 0
apt-cache policy iot-v2-release iot-v2-monitor iot-v2-mcu iot-v2-setting  # only 100 /var/lib/dpkg/status lines, no repo URLs
getent ahostsv4 files.emaldo.com | head -1       # 0.0.0.0 ... (pinned locally, not a vendor IP)
```

Then **from your computer, open one more brand-new SSH session** with your alias:

```sh
ssh emaldo-battery 'systemctl is-active lce-driver && hostname'
```

`status` is also a drift/tamper check: it exits non-zero and prints `FAIL:` lines
if someone or a package re-creates an Emaldo apt source, re-adds a `rootfsd`
script or cron reference, puts vendor binaries or dangerous unit files back,
replaces a vendor dpkg maintainer script with an active one, re-creates
`diagchan` sudoers rules, or unlocks a diag account. The driver's web UI also
checks the core vendor files/enablement state every ~60 s and shows a warning
banner while vendor update/app files are present — after a clean lockout that
part of the banner clears by itself.

### Check the MCU kernel module before rebooting

Issue #88 §4 found a unit where `iot-v2-mcu` had **already** replaced the `.ko`
file on disk before lockout: kernel version `1.0.4` running in RAM, `1.0.5` on
disk (`modinfo` string), package `1.0.6`. Lockout **cannot un-replace a module
that was already overwritten**, and it deliberately never hot-swaps a kernel
module on a live battery. Instead `status` and the web banner warn you.

Check both now:

```sh
cat /sys/module/mcu_driver/version /sys/module/mcu_driver/srcversion
modinfo -F version /root/bin/mcu_driver.ko
modinfo -F srcversion /root/bin/mcu_driver.ko
modinfo -F vermagic /root/bin/mcu_driver.ko
```

(Note: `/sys/class/mcu/mcu1/mcu_version` is the **sidecar firmware** version,
not the kernel module version — do not compare that one.)

If the loaded version/`srcversion` differs from `/root/bin/mcu_driver.ko` on
disk, **rebooting will load the on-disk module** via `insmod` in `/etc/rc.local`.
Before trusting a reboot, restore the matching module file from your verified
pre-update rootfs backup on disk (no hot reload):

```sh
# Copy your full pre-update/pre-lockout tar to the unit (or mount it via NAS),
# list the exact member name first (./root/bin/... vs root/bin/...):
MEMBER=$(tar -tf /path/device-rootfs.tar | grep -E '^\./?root/bin/mcu_driver\.ko$' | head -1)
echo "archive member: $MEMBER"
mkdir -p /root/emaldo-local/mcu-verify
tar -xf /path/device-rootfs.tar -C /root/emaldo-local/mcu-verify "$MEMBER"
KO=$(find /root/emaldo-local/mcu-verify -name mcu_driver.ko | head -1)

# Inspect the candidate BEFORE replacing anything on disk:
modinfo -F version "$KO"
modinfo -F srcversion "$KO"
modinfo -F vermagic "$KO"
sha256sum "$KO"
```

For the reference Power Core stock kernel the known-good module is version
`1.0.4`, `srcversion` `AB5DBD3973A884A17442E4E`, `vermagic` `5.4.70` (see
[../DRIVER_OPERATION.md](../DRIVER_OPERATION.md) and
[../TAKEOVER_RUNBOOK.md](../TAKEOVER_RUNBOOK.md)). Use a `.ko` extracted **from
your own unit's matching backup** (other hardware revisions exist, and
`CONFIG_MODVERSIONS` CRCs must match). Once you have confirmed version,
`srcversion` and `vermagic` match the module you want loaded at next boot,
replace the **file on disk only**:

```sh
cp "$KO" /root/bin/mcu_driver.ko.staged
chmod 644 /root/bin/mcu_driver.ko.staged
# Clear immutable flag on the old file only if lsattr shows one; do NOT rmmod/insmod.
lsattr /root/bin/mcu_driver.ko
chattr -i /root/bin/mcu_driver.ko 2>/dev/null || true
mv -f /root/bin/mcu_driver.ko.staged /root/bin/mcu_driver.ko
```

`mv` replaces a directory entry on disk — the kernel keeps using the module
already loaded in RAM. Do not run `rmmod`, `insmod` or `depmod`. After your
planned reboot in Step 6, re-run the `cat /sys/module/...` check to confirm what
actually loaded.

## Step 6 — Make sure it survives a reboot

Five things must hold for the driver to own the box safely after a reboot:

1. **`lce-driver.service` is enabled** — it comes up at boot.
2. **Vendor control units cannot start** — after Step 5a their unit files and
   executables are deleted (or, without Step 5a, they are `disabled` and still
   subject to issue #88 package re-enablement).
3. **The bridge unit is not enabled** — `lce.service` would otherwise grab
   port 4443/443.
4. **The SSH watchdog is enabled** — `net-helper.service` (see Step 1), so
   anything stopping stock `ssh.service` cannot lock you out after a reboot.
5. **APT sources and `rootfsd` lockout hold and the on-disk `mcu_driver.ko` is
   the version you expect** — verified with `vendor-lockout.sh status` and the
   module check above.

Confirm before rebooting:

```sh
systemctl is-enabled lce-driver.service        # -> enabled
systemctl is-enabled lce.service               # -> disabled (or not-found)
systemctl is-enabled monitor.service monitor-dog.service  # -> not-found / disabled
systemctl is-enabled net-helper.service        # -> enabled
/root/emaldo-local/vendor-lockout.sh status    # -> status OK
```

Then reboot once and verify from a fresh SSH session:

```sh
reboot
# wait ~40 s, then from your computer:
ssh emaldo-battery 'systemctl is-active lce-driver net-helper && /root/emaldo-local/vendor-lockout.sh status'
ssh emaldo-battery 'pgrep -x app || echo "no vendor app"; cat /sys/module/mcu_driver/version'
```

**Power-cycle twice before trusting the change.** A single good boot is not
proof — especially with USB/LTE modem enumeration and MCU auto-on timing. After
the second reboot check the dashboard and CAN telemetry again. If you kept a
SIM card in, confirm `ip link show ppp0` is not carrying a vendor connection.

You are now at the intended end state: the battery is controlled locally by
`lce`, with Emaldo's app, updater scripts, package channel and support login
paths removed or disabled, and APT pointing only at official Debian suites.

## Step 7 — How to switch back to the vendor app (reversal)

There are two completely different cases. Pick by whether **Step 5a** was run.

### Case A — Step 5a was NOT run (vendor files still on disk)

Keep a second SSH session open. Stop the local driver **before** starting
vendor units so systemd's `Conflicts=` and `ExecStopPost` zeroing run cleanly:

```sh
# on the unit (allow up to ~120 s for setpoint zeroing on stop)
systemctl disable --now lce-driver.service
systemctl disable --now lce.service 2>/dev/null || true   # pure vendor mode, no bridge

# If the bridge was ever used in local mode, its cloud/DNS pins may still point
# vendor names at this box. Check and undo them deliberately:
grep -A4 'emaldo-local (managed)' /etc/hosts || true
ip route | grep prohibit || true
```

If you used bridge local mode pins and are going back to **pure stock vendor
cloud** (not bridge local mode), remove the bridge pins only when the bridge
is stopped — e.g. from the bridge config `mode vendor` flow, or by removing the
managed block in `/etc/hosts` (between `# >>> emaldo-local (managed) >>>` and
`# <<< emaldo-local (managed) <<<`) and running `lce --config
/root/emaldo-local/config.json mode vendor` **now that `lce-driver` is already
stopped and `lce.service` is stopped** — note that command restarts monitor
units and sets bridge passthrough mode. Never run `lce mode vendor` while
`lce-driver` is running (it restarts monitor units and triggers `Conflicts=`).

Then enable and start vendor units in the safe order (**`monitor` first, then
`monitor-dog`** — opposite of stopping, because `monitor-dog` is the chain
loader that expects `monitor`):

```sh
systemctl enable monitor.service monitor-dog.service
systemctl reset-failed monitor.service monitor-dog.service 2>/dev/null || true
systemctl start monitor.service
systemctl start monitor-dog.service

# Only if this is Emaldo's tunnel and you want vendor remote access back:
systemctl enable --now emaldo-access.service

# If you unbound the modem earlier:
echo 1-1.3 > /sys/bus/usb/drivers/usb/bind 2>/dev/null || true
```

Verify and repeat the power-cycle test in reverse (`monitor`/`monitor-dog`
active, `lce-driver` inactive/disabled, fresh SSH still working).

### Case B — Step 5a WAS run (vendor executables were deleted)

**`emaldo-mode vendor`, `systemctl start monitor`, and `uninstall.sh` cannot
hand the battery back by themselves.** They are intentionally blocked from
leaving a half-configured system (`uninstall.sh` refuses to run while lockout
is active and `/root/bin/app` is missing, which also protects
`/root/emaldo-local/backups` from `--purge`).

You need **both**:
1. the lockout's own backup directory (`config-backup.tar` and friends) — for
   configs, keys, accounts, unit files and `rootfsd` scripts — and
2. your **full pre-lockout rootfs archive** (`device-rootfs-….tar` from the
   optional backup step or an existing full backup, such as the pre-takeover
   `device-rootfs.tar` on your computer) — for the deleted vendor executables.

`restore` verifies the archive **before changing a single live file**: it
refuses unless every file recorded in `deleted-files.txt` is present and
extracts cleanly to staging. It also refuses to run online while
`lce-driver.service` is active.

#### Step 7B.1 — Stop `lce-driver` cleanly first

Keep **two** SSH sessions open. On the unit:

```sh
# Zeroes inverter setpoints on stop (ExecStopPost) and disables boot start.
systemctl disable --now lce-driver.service
systemctl is-active lce-driver.service      # must say inactive before continuing
```

Allow up to ~120 s for stop/zero-setpoint to finish. Do not SIGKILL the driver
during stop.

#### Step 7B.2 — Copy the full rootfs archive to the unit (if doing online restore)

Check free space first (`df -h /root /var/tmp`):

- The archive itself is about **1.7 GB**, so online `restore --archive
  /root/emaldo-local/device-rootfs-restore.tar` needs that much free space for
  the archive copy plus a small staging area (only the deleted vendor
  executables — tens of MB — are extracted, never the whole 1.7 GB).
- If the battery's eMMC does not have ~1.8 GB free, either mount a USB/NAS
  filesystem on the unit and point `--archive` at it, **or use the offline
  restore on your laptop** in Step 7B.3 below.

On your computer:

```sh
# verify the backup checksum you saved when making it
sha256sum -c ~/emaldo-backups/device-rootfs-YYYYMMDD-HHMMSS.tar.sha256 2>/dev/null \
  || shasum -a 256 ~/emaldo-backups/device-rootfs-YYYYMMDD-HHMMSS.tar

scp -P 59282 ~/emaldo-backups/device-rootfs-YYYYMMDD-HHMMSS.tar \
    root@<battery-lan-ip>:/root/emaldo-local/device-rootfs-restore.tar
```

#### Step 7B.3 — Run `restore` (online on the unit, or offline on your laptop)

**Online on the unit** (`lce-driver` already stopped and disabled):

```sh
# Find the ORIGINAL lockout backup directory (check state file or list dirs):
cat /root/emaldo-local/state/vendor-lockout   # look at backup_dir=...
ls -ld /root/emaldo-local/backups/vendor-lockout-*

BDIR=$(sed -n 's/^backup_dir=//p' /root/emaldo-local/state/vendor-lockout | head -1)
echo "restoring config from: $BDIR"

/root/emaldo-local/vendor-lockout.sh restore \
    --from "$BDIR" --yes \
    --archive /root/emaldo-local/device-rootfs-restore.tar

systemctl daemon-reload
```

If you deliberately ran `apply` a second time later and want the *first* clean
backup rather than a newer directory's backup, pass that first directory to
`--from` explicitly instead of reading the latest folder. (Full-archive
restore always restores the deleted vendor executables from `--archive`, and
`config-backup.tar` in the original `BDIR` has the clean pre-lockout configs.)

**Offline on your laptop** (preferred when eMMC space is tight or network is
unreliable — requires USB access to the disk again):

1. Power the unit off cleanly and attach the module via USB per
   [USB.md](USB.md), mounting the root partition at `/mnt/emaldo-root`.
2. Have `vendor-lockout.sh`, the lockout's `vendor-lockout-…` backup directory
   (copied off the unit after lockout, or read from the mounted disk at
   `/mnt/emaldo-root/root/emaldo-local/backups/…`), and your pre-lockout
   `device-rootfs.tar` on the laptop. Run the script from that backup copy or
   `/mnt/emaldo-root/root/emaldo-local/vendor-lockout.sh` via `sh`:

   ```sh
   # on your Linux laptop, unit NOT booted, root mounted at /mnt/emaldo-root
   BDIR=/mnt/emaldo-root/root/emaldo-local/backups/vendor-lockout-YYYYMMDD-HHMMSS
   sudo sh /path/to/vendor-lockout.sh restore \
       --root /mnt/emaldo-root \
       --from "$BDIR" --yes \
       --archive ~/emaldo-backups/device-rootfs-YYYYMMDD-HHMMSS.tar
   sync
   # Unmount cleanly before reassembling/booting (see USB.md):
   # sudo umount /mnt/emaldo-root
   ```

Offline `restore` runs no `systemctl` commands and, like online `restore`,
removes `lce-driver.service` boot `.wants`/`.requires` symlinks on the mounted
root while restoring vendor unit files from `config-backup.tar`. Whether vendor
units come up automatically at that boot depends on whether their enablement
links were enabled before lockout — so **right after booting, SSH in and run the
explicit handover commands below immediately**.

#### Step 7B.4 — What `restore` just changed (read this before starting vendor)

`restore` deliberately restores the **pre-lockout security/network state** for
everything in `config-backup.tar`:

- **Original apt sources** — including Emaldo's apt repository and Emaldo's
  `.gpg` key — are back. This intentionally re-opens Emaldo's package channel
  for vendor mode.
- **Original `/root/.ssh/authorized_keys`, `sshd_config` and drop-in state** are
  back. Your own key was already in `authorized_keys` before lockout, so it is
  still there, but if you added *new* operator keys *after* lockout you must
  re-add them now (or merge from your notes). Test a fresh SSH session before
  closing your current one.
- **Original diag accounts, `diagchan` sudoers rules and `rootfsd` maintainer
  scripts / `.triggers`** are restored from pre-lockout backups (so Emaldo
  updates would work in vendor mode again), and `restore` runs `apt-mark
  unhold` only on packages that lockout itself held.
- **Original unit files and pre-lockout `.wants`/`.requires` symlinks** are
  restored from `config-backup.tar`, and deleted vendor executables are copied
  back from `--archive`.
- **`lce-driver` boot autostart is disabled** (`lce-driver.service` symlinks in
  `.wants`/`.requires` are removed; unit file stays on disk so you can
  re-enable LCE later if you ever switch back). `restore` **never** starts
  vendor services by itself, so nothing races the battery buses.
- If `sshd -t` passes on the restored config, `sshd` and `net-helper` are
  reloaded without dropping existing sessions.

#### Step 7B.5 — Hand the hardware to the vendor stack explicitly

Choose **one** target:

**Pure stock vendor app, no bridge (recommended for a clean vendor handover):**

```sh
# on the unit
systemctl disable --now lce.service 2>/dev/null || true
systemctl daemon-reload

# Remove LCE lockout block is already handled by config restore; also check any
# older bridge local-mode blocks/routes if this box ran the bridge earlier:
grep -n 'emaldo-local (managed)' /etc/hosts || true

# Enable and start vendor in exact order: monitor FIRST, monitor-dog SECOND.
systemctl enable monitor.service monitor-dog.service
systemctl reset-failed monitor.service monitor-dog.service 2>/dev/null || true
systemctl start monitor.service
systemctl start monitor-dog.service

# Vendor reverse tunnel only if it is the stock vendor tunnel and you want it:
# (unit file and prior enable link were restored; check where ExecStart dials)
systemctl cat emaldo-access.service
# systemctl enable --now emaldo-access.service

# Cellular if you unbound it (and re-seat SIM with power off if removed):
echo 1-1.3 > /sys/bus/usb/drivers/usb/bind 2>/dev/null || true
```

**Vendor app + bridge local mode:** only use this if you intentionally want
`lce` bridge fronting the vendor app (to keep its REST/E2E pins local). The
bridge `lce.service` must be running and in `mode local` (holding 443 and
1050/1051 with its pins) **before** `monitor` starts. After Step 5a deleted
`/root/bin/app` and restored it, confirm `lce.service` and bridge `config.json`
`mode` are set for bridge local mode, start `lce.service`, verify it is active,
and only then start `monitor.service` then `monitor-dog.service` (do **not**
leave `lce-driver.service` enabled or running).

Verify after handover:

```sh
systemctl is-active lce-driver.service        # -> inactive
systemctl is-enabled lce-driver.service       # -> disabled (or not-found links removed)
systemctl is-active monitor.service monitor-dog.service  # both -> active
pgrep -x app                                  # non-empty (vendor app running)
ls -l /proc/$(pgrep -x app | head -1)/exe     # -> /root/bin/app
getent hosts api.emaldo.com                   # real vendor IP in pure vendor mode
systemctl is-active net-helper.service        # keep your own SSH path alive
```

Reboot **twice** and confirm SSH on port 59282 and the vendor app both return.
Only after the vendor stack is verified running and backed up should you remove
LCE with `uninstall.sh`. If you use `uninstall.sh --purge`, copy
`/root/emaldo-local/backups/` somewhere off the battery **first** — `--purge`
deletes all on-box backups under `/root/emaldo-local` (the script only refuses
`--purge` while `/root/bin/app` is missing; once vendor app is restored it will
purge normally).

## If something goes wrong

- **Driver exits immediately / "Address already in use" on 4443** → the bridge
  (`lce`) is still running. `systemctl disable --now lce.service`, then
  `systemctl restart lce-driver.service`.
- **`/root/bin/app` keeps coming back / `lce-driver` was stopped by systemd** →
  vendor update ran (issue #88). Check `journalctl -u lce-driver -n 50` and
  `/var/log/dpkg.log`; run `install.sh` (driver role) to get `lce-driver`
  running and zero setpoints again, then do **Step 5a** immediately.
- **`vendor-lockout.sh status` prints `FAIL:` after working before** → read the
  specific FAIL lines: something re-created a vendor apt source, binary, unit,
  `rootfsd` script, maintainer script or `diagchan` rule. Check
  `/var/log/dpkg.log` and `journalctl --since today` for package activity,
  remove unexpected packages manually from official sources, then re-run
  `apply` (idempotent) and investigate how the file returned. Check the
  original `backup_dir` from the state file if you need pre-lockout configs —
  a newer `apply` run makes its own new backup folder.
- **`vendor-lockout.sh apply` refuses on `vendor_cloud`** → you have
  `driver.vendor_cloud` enabled in `config.json`. Either turn it off in the
  web UI (Emaldo servers toggle) and re-run default lockout, or pass
  `--keep-vendor-cloud`.
- **Locked yourself out of new SSH sessions** → do **not** close your already
  open root shell. Open a second terminal and verify why; from your still-open
  session restore `/root/.ssh/authorized_keys` or `sshd_config` from
  `config-backup.tar` and run `sshd -t` then `systemctl reload ssh` /
  `systemctl reload net-helper`. With no open session left, repeat the USB
  disk edit in [USB.md](USB.md) to restore key access. Physical recovery:
  [../TAKEOVER_RUNBOOK.md](../TAKEOVER_RUNBOOK.md) and
  [../RECOVERY_HARDWARE.md](../RECOVERY_HARDWARE.md).
- **No telemetry in the web app** → check `hardware.*` settings live under the
  `driver` sub-object of `/root/emaldo-local/config.json` (a top-level block is
  ignored by the driver role). See [../DRIVER_OPERATION.md](../DRIVER_OPERATION.md).

Background:
[../DRIVER_OPERATION.md](../DRIVER_OPERATION.md) (exact stop order, capability
comparison), [../ACCESS.md](../ACCESS.md) (SSH access, vendor access paths and
manual bridge-mode isolation), [../../app/deploy/install.sh](../../app/deploy/install.sh),
[../../app/deploy/vendor-lockout.sh](../../app/deploy/vendor-lockout.sh).
