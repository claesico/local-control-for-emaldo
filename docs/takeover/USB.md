# Method 1 — Bring the battery under local control through the USB port

This method uses the **USB-C port inside the battery** to reach the small
computer module directly. It works even if the unit has never been online, has
lost its network settings, or will not boot its normal system — it is the most
reliable way in, and the only one that does not depend on the vendor's servers.

**How it works, in one sentence:** we load a small rescue bootloader over USB
that exposes the unit's internal disk to your computer as a normal USB drive;
you then edit the files on that disk to set up **SSH access**, put the disk
back, and boot the unit normally.

> **A note on serial console over USB-C:** the default rescue image in this
> guide (`u-boot-2024.01-ums.imx`) is built **without** USB serial gadget
> support (`# CONFIG_USB_FUNCTION_ACM is not set` in `sources/u-boot/2024.01-ums.config`)
> so that `ums 0 mmc 1` owns the USB controller exclusively and the eMMC comes
> up straight as a USB disk. Consequently **it has no serial console on
> `/dev/ttyACM*`** — do not expect a shell over the cable when using this image.
> Earlier notes said serial console "never worked on this unit"; the precise
> reason on this image is its UMS-only config (and there is no confirmed UART1
> header either — see [../RECOVERY_HARDWARE.md](../RECOVERY_HARDWARE.md)). An
> **experimental** `2024.01-acm` variant in `sources/u-boot/` builds with CDC-ACM
> console + UMS (`./build.sh 2024.01-acm`) and is **not live-tested yet**; do not
> substitute it into this runbook on a customer's unit until verified on a
> bench unit.

When you finish this page you will have **SSH access** to the module (by editing
its disk to add your key and enable SSH). Then continue to
[INSTALL.md](INSTALL.md) to install the driver.

> **Read all of this first.** Opening the cabinet and using the boot switch is
> low-risk when done carefully, but you are working around a battery. Follow
> the safety steps exactly.

## What you need

- A thin Phillips screwdriver to open the cabinet.
- A **USB-C to USB-C data cable** (not charge-only) long enough to reach your
  computer. A **USB-A to USB-C** cable is not enough: the module draws more
  current at power-up than an A port delivers, and the board's green power
  light stays off. (Reported by users setting up their units as well — this is
  a known trap, not a faulty board.) The USB-C to USB-C cable into a dock or a
  laptop port delivered it without complaint. If even a USB-C port cannot
  power the session on your setup, there is a
  [battery-powered alternative](#alternative-power-the-unit-from-its-own-supply-when-your-usb-port-is-not-enough)
  in step 3.
- A **Linux computer** (laptop, live USB, or VM). The tools used here
  (`imx_usb`, mounting ext3, `chattr`) are Linux-only.
- The modified **rescue bootloader** that exposes the eMMC as USB mass storage
  (UMS): [`images/u-boot-2024.01-ums.imx`](images/u-boot-2024.01-ums.imx)
  (sha256 in [`images/SHA256SUMS`](images/SHA256SUMS)). It is checked into this
  tutorial alongside the photos, so you do not need to build it. To rebuild it
  yourself: [../../sources/u-boot/README.md](../../sources/u-boot/README.md)
  (`./build.sh 2024.01-ums`).
- The `imx_usb` tool: `sudo apt-get install imx-usb-loader` (or build it from
  [github.com/boundarydevices/imx_usb](https://github.com/boundarydevices/imx_usb)).

> **Why a custom bootloader?** The stock u-boot cannot do this on this board:
> its memory table describes a different RAM chip. The images here carry the
> *vendor* memory table so they actually start, plus the USB mass-storage
> gadget that turns the eMMC into a removable drive. This was built and proven
> on the live unit.

## Safety first

1. **Power the inverter side down.** Follow the vendor's shutdown if you can;
   otherwise isolate the DC feed at its breaker and wait until the panel and all
   LEDs are dark.
2. Disconnect the mains. The battery cells stay as they are — nothing in this
   guide touches them.
3. Never hot-plug anything while the unit is powered.

> Note: this image loads and runs entirely in RAM via SoC serial download
> (`15a2:0080`) and does **not** write U-Boot to `mmcblk1boot0` or change the
> installed U-Boot version on the battery.

> The
> [battery-powered alternative](#alternative-power-the-unit-from-its-own-supply-when-your-usb-port-is-not-enough)
> in step 3 re-powers the unit from its own supply during the session (its
> shutdown notes cover the extra care that takes). Prefer the USB-powered
> flow here if your port can deliver it.

## Step 1 — Open the cabinet and find the module

Open the front cover. You will see the blue electronics. In the middle is the
small computer **module** (the board on stand-offs with a `WMU6UL…` label). You
can lift the clear plastic guard to reach it.

![The computer module sits in the middle of the blue board](images/01-module-overview.jpg)

## Step 2 — Find the USB-C port and the two switches

Along the edge of the module, next to the big grey inductor marked `132`
(`L1`), there are **two different switches**. Do not mix them up:

1. **`SW1` — the power switch.** A small **black slide switch** just above the
   USB-C port, beside the `POWER ON` silkscreen. This decides where the module
   gets its power: from the battery, or **from the USB-C port**.
2. **`SW2` — the boot switch.** A **two-position DIP block** (printed `2 / 1`)
   next to the `BOOT1` / `BOOT0` labels. This decides whether the module boots
   its normal system or waits in **serial-download** mode.

![USB-C port, the SW1 power switch above it, and the SW2 boot DIP beside BOOT0/BOOT1](images/02-usb-c-port-sw2.jpg)

The same edge from a little further back, with the USB-C socket, the `POWER ON`
label and both switches in view:

![USB-C socket, POWER ON label and the switches on the module edge](images/07-port-and-power.jpg)

The wide shot below is the best reference: the black `SW1` power switch sits
right above the plugged-in USB-C cable, and the smaller `SW2` boot DIP is the
dark block further down beside `BOOT0`/`BOOT1`.

![The module edge with the USB-C cable plugged in](images/05-usb-c-and-cables.jpg)

> **Go by location, not just the printed name**, because board silkscreens vary
> between revisions: `SW1` = the small black slide switch above the USB-C port;
> `SW2` = the 2-position DIP beside `BOOT0`/`BOOT1`.

### The SW2 boot switch (normal boot vs serial download)

| Setting | What it does |
|---|---|
| **Both positions OFF** | normal boot from the internal disk (eMMC) — the everyday setting |
| **Both positions ON** | USB **serial-download** mode — the module waits for a computer to load a small program (our rescue bootloader) over the USB-C port |

> If the two positions are mixed, the module behaves like **ON** (serial
> download). Set **both** clearly.

![Close-up of the two-position SW2 boot switch](images/04-sw2-boot-straps.jpg)

### The SW1 power switch (battery power vs USB power)

`SW1` lets you power **just the module board from the USB-C cable**, instead of
powering the whole battery. **You want this:** it is safer and you do not need
the battery's main supply on to work on the module. Set `SW1` to take power from
USB before you begin. (If your USB port cannot deliver enough power, leave
`SW1` at battery power and use the
[battery-powered alternative](#alternative-power-the-unit-from-its-own-supply-when-your-usb-port-is-not-enough)
below instead.)

## Step 3 — Put the module into serial-download mode, powered over USB

1. With the battery **powered down** (see safety above), move **both**
   positions of the **`SW2`** boot switch to **ON** (serial download).
2. Set **`SW1`** to power the board **from the USB-C port**.
3. Plug the **USB-C data cable** into the module's USB-C port and into your
   Linux computer. The module now powers up from the USB cable — you do **not**
   switch the whole battery back on.

   ![USB-C data cable plugged into the module, SW1 set to USB power](images/03-usb-cable-plugged.jpg)
   ![The cable routed up out of the cabinet](images/06-usb-cable-inside.jpg)

4. On your Linux computer, check that the chip appears:

   ```sh
   lsusb | grep -i freescale
   ```

   You should see `15a2:0080` (the i.MX6 ULL in serial-download mode).

   If it does not appear: use another cable (must be **data**, not charge-only),
   try another USB port, confirm **SW2** is both ON, and confirm **SW1** is set
   to USB power.

> If powering from USB does not bring the chip up on your setup, the fallback is
> to power the battery normally with **SW2** both ON and the USB cable connected;
> the serial-download behaviour is the same.

### Alternative: power the unit from its own supply (when your USB port is not enough)

The module alone normally runs fine from a laptop USB-C port, but that is not
guaranteed on every setup: on one Danish unit the laptop port could not supply
enough power for the session (reported 2026-12). The clean fallback
is to run the whole session with the battery powered **from its own supply**
(the unit's power cord), using the USB-C cable for data only. `SW1` stays in
its normal (battery) position — you only touch `SW2`.

1. Power the battery **down** with the unit's own **power button** — hold it in
   until it beeps.
2. Connect the USB-C data cable to the module and your computer (while the unit
   is off — never hot-plug).
3. Move **both** `SW2` positions to **ON** (serial download). Leave `SW1` alone.
4. Power the battery back on with the power button. **The e-ink display stays
   black and the battery modules blink — that is expected, not a fault**: the
   module sits in serial-download mode, the vendor app never starts, and
   nothing drives the panel. The chip is up and fully reachable; confirm with
   `lsusb | grep -i freescale` as in step 3 above, then continue with step 4.
5. Do the work (steps 4–5).
6. **Before shutting down**, flush and unmount the eMMC from the computer side
   (step 5d: `sync`, then `umount`) so the disk closes cleanly — the module is
   powered by the unit itself here, and a hard power cut would leave the
   filesystem dirty.
7. Hold the **power button** in **long** — until the whole unit shuts down.
8. Unplug the USB-C cable.
9. Set **both** `SW2` positions back to **OFF**.
10. Power the unit on normally, and power-cycle twice as in step 6.

> **Safety trade-off:** this route has the inverter side **live** while the
> cabinet is open — that is the price of not needing a strong USB port.
> Nothing in the procedure touches the power electronics, the vendor app does
> not run (the module waits in serial download), and you only handle the
> module edge — but keep hands and tools away from everything else, and
> connect/disconnect the USB-C cable only while the unit is off, in exactly
> the order above.

## Step 4 — Load the rescue bootloader (eMMC becomes a USB drive)

Download both the image
[`images/u-boot-2024.01-ums.imx`](images/u-boot-2024.01-ums.imx) and its
[`images/SHA256SUMS`](images/SHA256SUMS) into the **same folder** (they are in
this tutorial's `images/` directory), then run from that folder:

```sh
sha256sum -c SHA256SUMS   # optional: verify against images/SHA256SUMS
sudo imx_usb u-boot-2024.01-ums.imx
```

This loads our bootloader into the unit's RAM (nothing is written to the disk
yet) and starts it. The unit's internal disk now shows up on your Linux
computer as a **normal USB drive**, about 3.6 GB:

```sh
lsblk
```

Look for a new `sdX` with two partitions:

| Partition | Size | Contents (exact files U-Boot looks for) |
|---|---|---|
| `/dev/sdX1` | ~500 MB FAT | **`zImage`** (kernel) and **`imx6ul-14x14-evk.dtb`** (device tree blob — vendor U-Boot's `findfdt` asks for this exact filename even though the kernel source file is `hp5000.dtb`) |
| `/dev/sdX2` | ~3.1 GB ext3 | the Linux root filesystem (`/dev/mmcblk1p2`) — this is what we edit |

> **Leave `zImage` and `imx6ul-14x14-evk.dtb` alone during takeover.** Stock U-Boot
> loads those two files from `mmc 1:1` and boots `mmcboot` from eMMC — it never
> uses network boot when `zImage` loads (not even after a factory reset).
> Plugging a computer or DHCP server into Ethernet does **not** trigger network
> boot on a healthy unit. (The `netboot` fallback only exists for units that
> *already* cannot load `zImage` — see
> [../RECOVERY_HARDWARE.md](../RECOVERY_HARDWARE.md#1b-what-stock-u-boot-netboot-bootp--dhcp--tftp--nfs-actually-does).)

> **One load per power session.** If `imx_usb` prints `do_command err=-7` on a
> second attempt, the chip needs a power-cycle before it will accept an image
> again.

## Step 5 — Edit the disk to set up SSH

The unit is not booted, so there is no shell — instead you work on its files
from your Linux computer. This is exactly the "file transfer" route: change the
files on `sdX2`, and the running system picks them up on its next boot.

Mount the root partition (read-only first, to be safe):

```sh
sudo mkdir -p /mnt/emaldo-root
sudo mount -o ro /dev/sdX2 /mnt/emaldo-root
ls /mnt/emaldo-root/root
```

> **Confirm the device name with `lsblk` twice.** Writing to the wrong disk
> destroys your computer's data. `sdX2` means "the *second* partition of
> whichever disk appeared" — substitute the real letter, e.g. `sdb2`.

Now remount read-write and set up SSH:

```sh
sudo mount -o remount,rw /mnt/emaldo-root
```

**a. Install your SSH key.** Put your **public** key into root's
`authorized_keys` on the mounted disk (generate one first with
`ssh-keygen -t ed25519`):

```sh
sudo mkdir -p /mnt/emaldo-root/root/.ssh
sudo chmod 700 /mnt/emaldo-root/root/.ssh
key=$(cat ~youruser/.ssh/id_ed25519.pub)
grep -qxF "$key" /mnt/emaldo-root/root/.ssh/authorized_keys 2>/dev/null \
  || echo "$key" | sudo tee -a /mnt/emaldo-root/root/.ssh/authorized_keys >/dev/null
sudo chmod 600 /mnt/emaldo-root/root/.ssh/authorized_keys
sudo chown -R 0:0 /mnt/emaldo-root/root/.ssh
```

**b. Make sure SSH comes up at boot.** The stock system has `openssh-server`
installed — key-only, root login, port **59282** — but **not every unit starts
it**: some ship with `ssh.service` enabled at boot, others do not (reported on
a PS1-BAK10-HS10 running app v2.35.7, where `multi-user.target.wants` held
`monitor` and `monitor-dog` but no `ssh`), and the vendor stack has also been
seen to **stop the ssh service** after the fact. Make the boot deterministic
instead: fix the `sshd_config`, then install a second `sshd` under its own
unit name with `Restart=always` and enable *that* — after that it does not
matter whether the stock `ssh.service` is enabled, and stopping it does not
take SSH down.

Confirm the unit's `sshd_config` has these settings (create or edit the file
if a partial one exists). This form is safe to re-run: a line that is already
there is not added again (duplicated `Port` lines would make `sshd` listen on
the port twice):

```sh
cfg=/mnt/emaldo-root/etc/ssh/sshd_config
sudo touch "$cfg"
add_cfg() { grep -qxF "$1" "$cfg" 2>/dev/null || echo "$1" | sudo tee -a "$cfg" >/dev/null; }
add_cfg "Port 59282"
add_cfg "PermitRootLogin yes"
add_cfg "PubkeyAuthentication yes"
add_cfg "PasswordAuthentication no"
```

Then install the SSH watchdog — the same `net-helper.service`
[INSTALL.md](INSTALL.md#keep-ssh-alive--the-watchdog-service) installs from
the shell later — and make it the single owner of the port: enable it for
boot and disable the stock `ssh.service`, so the two cannot race for port
59282:

```sh
sudo tee /mnt/emaldo-root/etc/systemd/system/net-helper.service > /dev/null << 'EOF'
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
sudo ln -sf ../net-helper.service \
  /mnt/emaldo-root/etc/systemd/system/multi-user.target.wants/net-helper.service
sudo rm -f /mnt/emaldo-root/etc/systemd/system/multi-user.target.wants/ssh.service
```

> Host keys are part of the stock system (`/etc/ssh/ssh_host_*`), so the
> watchdog finds them even on units that never enabled `ssh.service`. If
> `sshd` ever logs missing host keys, generate them once from the shell with
> `ssh-keygen -A`.

**c. Mind the immutable attribute.** The vendor marks many files under `/etc`
as immutable, and on a mounted disk you will see "permission denied" even as
root until you clear it:

```sh
sudo chattr -i /mnt/emaldo-root/etc/ssh/sshd_config     # only if the file exists and is immutable
```

After any edit, set ownership and modes so `sshd` will accept the key:

```sh
sudo chown 0:0 /mnt/emaldo-root/etc/ssh/sshd_config
sudo chmod 644 /mnt/emaldo-root/etc/ssh/sshd_config
```

> The vendor stack has also been seen to **stop the ssh service** after the
> fact. The watchdog installed in step 5b already covers this: it is a second
> `sshd` under a different unit name with `Restart=always`, so stopping
> `ssh.service` does not take the port down. ([INSTALL.md](INSTALL.md#keep-ssh-alive--the-watchdog-service)
> installs the same unit from the shell if you are already logged in.)

> If you are unsure whether a file is immutable, run `lsattr` on it. A capital
> `i` in the attribute list means it is; clear it with `chattr -i` before
> editing.

**c2. Optional, strongly recommended: full rootfs backup to your laptop.**

Before you unmount (and before the destructive vendor lockout in
[INSTALL.md](INSTALL.md#step-5a-vendor-lockout-and-debian-apt-sources)), you can
save the whole root filesystem to your **laptop**. It is **optional**, but it is
what makes it possible to put deleted vendor files back later without
contacting Emaldo. Keep it private (`0600`) — it contains SSH host private keys
and tokens:

```sh
# on your Linux laptop, root partition still mounted at /mnt/emaldo-root
umask 077
mkdir -p ~/emaldo-backups
backup="$HOME/emaldo-backups/device-rootfs-$(date +%Y%m%d-%H%M%S).tar"
sudo tar --numeric-owner --acls --xattrs --one-file-system \
    -cpf "$backup" -C /mnt/emaldo-root .

sudo chmod 600 "$backup"
tar -tf "$backup" | grep -E '^\./(root/bin/app|etc/rc\.local)$'   # both must appear
sha256sum "$backup" > "$backup.sha256"
```

Store the `.tar` and `.sha256` somewhere safe off the battery (laptop/NAS), and
note their path — [INSTALL.md Step 7](INSTALL.md#step-7--how-to-switch-back-to-the-vendor-app-reversal)
takes that `.tar` as `--archive` if you ever switch back to vendor mode. (A plain
tar does not preserve `chattr +i` flags; for a bit-exact eMMC image see
[../RECOVERY_HARDWARE.md](../RECOVERY_HARDWARE.md#what-the-backups-contain).)

**d. Flush and unmount.**

```sh
sync
sudo umount /mnt/emaldo-root
```

## Step 6 — Return the unit to normal boot

(If you used the
[battery-powered alternative](#alternative-power-the-unit-from-its-own-supply-when-your-usb-port-is-not-enough)
in step 3, its shutdown order — unmount, hold the power button long, unplug
USB-C, `SW2` both OFF — replaces items 1–4 here.)

1. Power the module **off** (unplug the USB-C cable, or switch `SW1` back).
2. Set **`SW1`** back to take power **from the battery** (its normal setting).
3. Move **both** positions of the **`SW2`** boot switch back to **OFF** (normal
   eMMC boot).
4. **Optional: remove the SIM card now** if you want Emaldo to have no cellular
   backup uplink at all (strongest, boot-proof cellular block — the vendor app is
   deleted in [INSTALL.md Step 5a](INSTALL.md#step-5a-vendor-lockout-and-debian-apt-sources),
   which also stops it from dialing the modem). Only touch the modem with the
   module powered off, and never short adjacent contacts.
5. Unplug the USB-C cable, close the cabinet, and power the battery back on
   normally.

**Power-cycle twice** before trusting any change — one successful boot is not
proof. A healthy unit reaches its LAN address within about 30 seconds.

## Step 7 — Log in over SSH

Once the unit is back on your network, log in with the key you installed:

```sh
ssh -p 59282 root@<battery-lan-ip>
```

If your key and the `sshd_config` are right, you land in a root shell. If not,
see "If it does not work" below. You have now reached the shared finish line:
continue with **[INSTALL.md](INSTALL.md)** to install and verify our driver,
then run **Step 5a** to switch APT to official Debian sources and lock out
Emaldo's automatic updates and remote access paths.

## If it does not work

- `lsusb` never shows `15a2:0080` → cable is charge-only, switch is not both
  ON, the unit is still powered from the inverter side — or your USB port
  cannot supply enough current (use the
  [battery-powered alternative](#alternative-power-the-unit-from-its-own-supply-when-your-usb-port-is-not-enough)).
- `imx_usb` fails after one success → power-cycle, then load once.
- The USB drive appears but `sdX2` is not ext3 → you are looking at the FAT boot
  partition (p1). Use the partition that `lsblk` labels ~3.1 GB.
- SSH still refuses the key →
  - check `authorized_keys` is `0600`, `.ssh` is `700`, owner `0:0`;
  - check `sshd_config` really contains `Port 59282`, `PermitRootLogin yes`,
    `PubkeyAuthentication yes`;
  - make sure the file was not still immutable when you edited it (`lsattr`).
- Port 59282 gives "connection refused" after a normal boot (ping works) →
  this unit does not enable `ssh.service` at boot. Make sure step 5b was done
  completely: `net-helper.service` present in `/etc/systemd/system/` **and**
  symlinked from `/etc/systemd/system/multi-user.target.wants/`, and the
  stock `ssh.service` symlink removed from there. Re-do step 5 with the unit
  off and power-cycle twice.
- Unit will not boot normally afterwards → the boot switch is still ON. Power
  off, set both OFF, and retry. Broader recovery is in
  [../TAKEOVER_RUNBOOK.md](../TAKEOVER_RUNBOOK.md).
