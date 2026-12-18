# Install the driver and switch the battery over to it

You have reached this page from **both** methods ([USB.md](USB.md) and
[WIFI.md](WIFI.md)). By now you should have **SSH access** to the battery. This
page turns that access into the end state:

- your own SSH key is installed so access survives reboots, and
- **our driver (`lce`) is installed, enabled at boot, and running in place of
  the vendor app, with the vendor units stopped *and disabled*.**

> **One owner at a time, and it must hold across reboots.** The vendor app
> (`monitor` + `monitor-dog`, binary `/root/bin/app`) and our driver both drive
> the same hardware (the MCU, the CAN bus, the display). They must never run
> together. `lce-driver.service` `Conflicts=` with both vendor units, but a
> conflict only stops what is *running* — if the vendor units stay **enabled**
> they come back at every boot and race the driver. So the takeover
> **stops *and disables*** them (Steps 2 and 6); the installer does this
> automatically in the driver role. `monitor-dog` has `Restart=always`, so stop
> it before the app.

## Prerequisites

- SSH works: `ssh -p 59282 root@<battery-lan-ip>` (key auth only).
- The `lce` binary is built for ARMv7 and you can copy it to the unit. The easy
  way is from your build machine with our deploy script:

  ```sh
  # on your build machine, from the repo root
  app/deploy/deploy.sh emaldo-battery          # pushes the binary + scripts
  ```

  where `emaldo-battery` is an SSH alias for the unit (host, `Port 59282`,
  `User root`, your key). If you have no build machine, download the pre-built ARMv7 bundle
  (`local-control-for-emaldo-armv7.tar.gz`, the `lce` binary) from the
  [GitHub Releases](https://github.com/johanneswilm/local-control-for-emaldo/releases)
  page and `scp` `lce` to `/root/emaldo-local/lce.new`:

  ```sh
  # on your computer, in the directory you unpacked the bundle
  tar -xzf local-control-for-emaldo-armv7.tar.gz
  ssh -p 59282 root@<battery-lan-ip> mkdir -p /root/emaldo-local   # in case it does not exist yet
  scp -P 59282 lce root@<battery-lan-ip>:/root/emaldo-local/lce.new
  ```

  Then continue at Step 3 (`/root/emaldo-local/install.sh`).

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

**Prove it in a brand-new session** before touching anything else:

```sh
ssh emaldo-battery uname -a
# Linux ... armv7l GNU/Linux
```

Keep this working session open until you are finished with the whole page.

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

(Reported by Hannes Westman, who hit the stopped-ssh case on two units.)


## Step 2 — Stop **and disable** the vendor app, in the right order

Stopping is not enough: the vendor units are normally `enabled`, so at the next
boot they start alongside our driver and fight over the Modbus/CAN/MCU buses —
and `monitor-dog` has `Restart=always`, so it resurrects the app within ~10 s.
**Disable them** so the driver owns the box across reboots.

On the unit:

```sh
systemctl disable --now monitor-dog      # FIRST + disable: Restart=always, and enabled at boot
systemctl disable --now monitor          # stop + disable the vendor app /root/bin/app
pkill -x app                             # kill any orphan the supervisor left behind
```

Verify nothing of the vendor stack is left running **or enabled**:

```sh
systemctl is-active  monitor monitor-dog    # both -> "inactive"
systemctl is-enabled monitor monitor-dog    # both -> "disabled"
pgrep -x app                                # no output
```

> `deploy.sh --install` / `install.sh` in the **driver** role does this for you
> (`disable --now` both vendor units before enabling `lce-driver`), so if you used
> the installer you can skip the commands above. Do it by hand only on a manual
> install or to fix a box where the vendor units were re-enabled.

> On units where the vendor stack was **removed** (units moved out of `/etc`,
> binaries renamed to `*.disabled` — see
> [DRIVER_OPERATION.md](../DRIVER_OPERATION.md#the-iot-button-factory-reset--removed)),
> `systemctl is-enabled monitor` reports "No such file"; that is fine — there is
> nothing left to disable or race.

## Step 2a — Optional: two more vendor paths to close

The driver replaces the vendor *app*, but two paths the app could still use to
reach the unit sit on the OS side. Neither is required for the driver to work;
close them if you want the box fully independent of the vendor, and skip them if
you would rather keep the fallbacks.

### Turn off the vendor remote-access tunnel

`emaldo-access.service` is a reverse SSH tunnel (`ssh -N -R … root@<host>`,
`Restart=always`). **Read its `ExecStart` first** — on some units it points at
the vendor, on others at a jump host *you* set up. If it is the vendor's, disable
it; if it is your own out-of-LAN access, keep it.

```sh
systemctl cat emaldo-access.service       # look at ExecStart: where does it dial?
systemctl disable --now emaldo-access.service   # only if it dials the vendor
```

### Optional: close (or remove) the SIM card

The LTE modem (USB `1-1.3`, SIMCom A76XX, `ppp0`) is a backup uplink: with a
SIM in it, the module can still reach the vendor cloud even if the LAN is
blocked. Two levels, pick one:

```sh
# Soft: leave the SIM in, just close the data path (undo: bind again, see Step 7)
echo 1-1.3 > /sys/bus/usb/drivers/usb/unbind
systemctl stop pppd 2>/dev/null || true
ip link set ppp0 down 2>/dev/null || true
```

```sh
# Hard: physically remove the SIM card
#   Power the unit down, open the cabinet, pull the SIM from the modem slot,
#   close it up and power back on. No SIM = no cellular registration, and it
#   survives reboots and OTA attempts. Then confirm it is gone:
mmcli -L 2>/dev/null || true            # or:
ls /dev/ttyUSB* 2>/dev/null             # modem may still enumerate; that is fine
ip link show ppp0 2>/dev/null           # should not come up
```

With no SIM the modem still enumerates but cannot authenticate to any network,
so the cellular path is dead without any configuration — the cheapest form of
vendor-proofing.

> If the bridge (`lce`) was ever installed and is running, stop it too — the
> driver and the bridge both want port 4443: `systemctl stop lce`.

## Step 3 — Install the driver

If you used `deploy.sh --install`, this already ran `install.sh` and you can skip
to Step 4 (the script prints `role: driver … driver: active`). Otherwise run it
yourself on the unit:

```sh
/root/emaldo-local/install.sh
```

A **fresh install defaults to the driver role**: it installs the binary and both
service units, disables the bridge unit, **enables and starts
`lce-driver.service`**, and prints a short status block. That is the state we
want.

> On an **update** the installer restarts whichever role was already running. If
> it reports `role: bridge`, switch it to the driver afterwards (Step 4).

## Step 4 — Switch to the driver (if not already there)

If the installer reported `role: bridge`, or you want to be explicit, flip it to
the driver:

```sh
systemctl disable --now monitor-dog     # stop + disable the vendor stack (Step 2)
systemctl disable --now monitor
pkill -x app || true
systemctl disable --now lce.service     # the bridge must not hold 4443
systemctl enable  --now lce-driver.service
```

On units where the convenience script is present you can also just run:

```sh
emaldo-mode driver
```

(`emaldo-mode status` prints the enabled/active state of all the units;
`emaldo-mode vendor` flips back — see Step 7.)

## Step 5 — Verify the handover

```sh
systemctl is-active lce-driver          # -> active
pgrep -x app                            # -> nothing (vendor app gone)
pgrep -f "lce run"                      # -> nothing (bridge gone)
timeout 4 candump can0 | wc -l          # -> >0 once the CAN poller is on
```

Then open the web app from a browser on the same network:

```
http://<battery-lan-ip>:8080       plain HTTP, LAN only (no certificate warning)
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
  (e.g. `SE4`, `DK1`) — without it there is no price-aware planning.
- **Solar forecast** (Settings): enable and add your strings (panels, Wp,
  tilt, azimuth) if you have PV.
- **MQTT** (Settings): broker URL plus username/password if your broker needs
  them (both editable in the GUI; the password is stored masked).
- **EV charger present** (Setup → Battery / hardware): on by default; turn
  it off if you have no charger so the EV tab and polling stay away.
- **Planner** (Plan page): pick Quick, Optimal or Simple and apply.

You are done: the battery is now controlled by **our driver**, with no vendor
app and no vendor cloud, and you have durable SSH access.

## Step 6 — Make sure it survives a reboot

Three things must hold for the driver to own the box after a reboot, and the
installer sets all three in the **driver** role:

1. **`lce-driver.service` is enabled** — it comes up at boot.
2. **The vendor units are disabled** — `monitor.service` and
   `monitor-dog.service` are `disabled`, so they do not start at boot and cannot
   race (or resurrect `/root/bin/app`). See Step 2.
3. **The bridge unit is not enabled** — `lce.service` would otherwise grab port
   4443.
4. **The SSH watchdog is enabled** — `net-helper.service` (see Step 1), so a
   vendor stop of the stock ssh service cannot lock you out after a reboot.

Confirm the enabled/active state before rebooting:

```sh
systemctl is-enabled lce-driver             # -> enabled
systemctl is-enabled monitor monitor-dog    # -> disabled, disabled (or "No such file" if removed)
systemctl is-enabled lce                    # -> disabled
```

Then reboot once and verify:

```sh
reboot
# wait ~30 s, then from your computer:
ssh emaldo-battery systemctl is-active lce-driver      # -> active
ssh emaldo-battery systemctl is-active monitor monitor-dog  # -> inactive (or "could not be found")
ssh emaldo-battery pgrep -x app                         # -> nothing
ssh emaldo-battery systemctl is-active net-helper       # -> active (SSH watchdog, Step 1)
```

**Power-cycle twice before trusting the change.** A single good boot is not
proof.

## Step 7 — How to switch back to the vendor app (reversal)

Everything here is reversible. To hand the hardware back to the stock vendor
app:

```sh
# on the unit
systemctl stop     lce-driver
systemctl disable  lce-driver
systemctl enable   --now emaldo-access.service     # vendor tunnel back (only if you had disabled it)
echo 1-1.3 > /sys/bus/usb/drivers/usb/bind         # cellular back (only if you unbound it)
systemctl start    monitor                         # then the supervisor
systemctl start    monitor-dog
```

> If you **removed the SIM card** (Step 2a), re-seat it before expecting the
> cellular path to return; unbinding alone does nothing to bring data back
> without a SIM.

Or, if present, simply `emaldo-mode vendor`. Confirm the vendor app is back:

```sh
systemctl is-active monitor monitor-dog            # both active
```

> The vendor path only fully works if its cloud is reachable again. Restoring the
> vendor app does **not** undo the SSH key you installed, so you keep LAN access
> either way.

## If something goes wrong

- **Driver exits immediately / "Address already in use" on 4443** → the bridge
  (`lce`) is still running. `systemctl stop lce`, then restart the driver.
- **`/root/bin/app` keeps coming back** → you stopped `monitor` before
  `monitor-dog`. Stop `monitor-dog` first, then `monitor`, then `pkill -x app`.
- **No telemetry in the web app** → check `hardware.*` settings live under the
  `driver` sub-object of `/root/emaldo-local/config.json` (a top-level block is
  ignored by the driver role). See [../DRIVER_OPERATION.md](../DRIVER_OPERATION.md).
- **Lost SSH** → you still have the route you came in by: repeat
  [USB.md](USB.md) (file edit) or [WIFI.md](WIFI.md) (tunnel). Physical recovery:
  [../TAKEOVER_RUNBOOK.md](../TAKEOVER_RUNBOOK.md).

Background:
[../DRIVER_OPERATION.md](../DRIVER_OPERATION.md) (exact stop order, capability
comparison), [../ACCESS.md](../ACCESS.md) (SSH access, shutting the vendor out),
[../../app/deploy/install.sh](../../app/deploy/install.sh).
