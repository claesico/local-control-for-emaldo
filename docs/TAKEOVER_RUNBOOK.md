# Takeover runbook: recover or re-home a Power Core 2.0 with no vendor

The vendor is gone. These are the paths that work without them, in the order
they are worth trying. Everything here was verified on the live unit between
2026-11-25 and 2026-11-28; each step names what proves it worked.

## What you always have, independent of the network

| Surface | Port / name | Notes |
|---|---|---|
| SSH | `root@<lan-ip>:59282` | direct on the LAN, or through your own SSH jump host / tunnel |
| BLE | `<btm-id>` (`<mac>`) | plain JSON, AES-256-CBC, service `bcf25cee-…`, write `156df971-…`, notify `1c7d885f-…` |
| SDP (SoC ROM) | `15a2:0080` | `SW2` both poles ON; `imx_usb <image>` loads at `0x877ff000` |
| eMMC over UMS | `/dev/sdX`, 3.6 GiB | via `u-boot-2024.01-ums.imx`; the only way in when the OS will not boot |

## Path 1 - the system is up, just misconfigured

Signs: SSH or BLE answers, but no IP / no bridge.

    ssh root@<ip> -p 59282
    ip -4 addr; systemctl is-active netctl wpa_supplicant lce monitor

If `wlan0` is UP without an address, check the vendor network stack is present:

    ls /etc/hps/networking/          # netctl netctl-supervisor wpa-action common.sh
    ls /etc/network/interfaces.d/    # eth0 wlan0
    grep -c 'ssid=' /etc/wpa_supplicant/wpa_supplicant.conf

A factory reset deletes those directories. Restore them from a rootfs backup
(`device-rootfs.tar`) using `tar xOf` per file, because the files carry the
immutable attribute and a plain extract leaves them unreadable. Your laptop
works fine for this (a NAS or second computer is only useful for keeping an
off-box backup):

    tar xOf /path/to/device-rootfs.tar etc/hps/networking/netctl > netctl
    scp -P 59282 netctl root@<ip>:/root/netctl

Then `chmod 755`, `chown 0:0`, and make sure `/etc/hps` itself is 755 - a 640
directory breaks the launcher silently.

## Path 2 - it boots but nothing answers

Signs: LEDs, speaker, no network, no BLE.

1. `SW2` both OFF is eMMC boot; both ON is serial download. (Mixed positions
   behave like ON.) `SW1` (small slide switch above the USB-C port) selects
   battery power vs powering the board from the USB-C cable — set it to USB
   power to work on the module without the main supply on.
2. Serial download + UMS:

       SW2 both ON, power on, confirm 15a2:0080
       sudo imx_usb u-boot-2024.01-ums.imx
       lsblk                      # /dev/sdX = the unit's eMMC
       sudo mount -o ro /dev/sdX2 /mnt/emaldo-root   # read before writing

3. **Power-cycle between every load.** A failed jump leaves the ROM such that
   all further transfers fail with `do_command err=-7`.

## Path 3 - restore the vendor's state

`/root/db` is the app's leveldb: schedule, reserve, limits. /root/filedb is
small and static. Copy `/root/db` from the backup, then:

    chown -R 0:0 /root/db; chmod -R 700 /root/db
    find /root/db -name LOCK -delete

The identity files (`.device_id`, `.model`, `.regtoken`) matter more than the
db: with them intact the unit stays registered and needs no vendor call.

## Platform requirements: the repair step needs Linux

The failure mode this runbook was written for is platform-neutral - a bad unit
file on the device breaks networking regardless of the operator's OS. Recovery
is not:

| Step | Linux | macOS | Windows |
|---|---|---|---|
| `imx_usb` (SDP load) | in most distros | build from source (Xcode CLT) | build from source, or WSL2 + usbip |
| USB mass storage (`ums`) | native | native | native |
| reading the ext3 root | native | macFUSE ext4fuse, **read-only by default** | not natively; needs WSL/VM |
| `chown` / `chmod` | native | unreliable through fuse (root squash) | only in WSL/VM |
| **`chattr -i`** | native | **unavailable** | **unavailable** |

The vendor's `/etc/hps/networking/*` and friends carry the **immutable**
attribute; without `chattr` those files cannot be replaced at all - they read as
permission-denied even to root. So:

- **Booting the rescue u-boot and mounting the eMMC works from any OS.**
- **Repairing the filesystem contents needs Linux** - a VM or a live USB is
  enough. `chattr -i` first, then write, `chown 0:0`, `chmod 755`, and make
  sure `/etc/hps` itself is 755.

A macOS or Windows user could therefore diagnose the same fault and reach the
storage, but would need a Linux environment to finish the repair.

## What cannot be done without the vendor

- **A u-boot newer than the vendor's 2021.04 build does not run here.** Stock
  v2024.01 dies because its DDR table assumes the EVK's 4 Gbit part (MDCTL 15
  row bits, `0x84180000`); this SoM has a 2 Gbit NT5CC128M16 (14 rows,
  `0x83180000`). Fixing that makes u-boot run - `u-boot-2024.01-ums.imx` proves
  it - but the `ci_udc` USB console still needs a driver port.
- **The UART console is not broken out.** `console=ttymxc0,115200` is certain;
  no probeable pad carries its traffic. Do not spend time hunting it blind.
- **The eMMC is on the SoM**, under the module, not on the carrier board.
- **Firmware/OTA** is out of scope and unsupported.

## Verified facts

| Fact | Value |
|---|---|
| Vendor u-boot | `2021.04-g99885ff3`, `Board: MX6ULL 14x14 EVK`, env `console=ttymxc0`, `baudrate=115200` |
| Vendor DDR writes | 36 MMDC pairs, big-endian, at `boot0-vendor.img` offset 0x504 |
| Working UMS image | vendor DDR table + `ci_udc` DM UDC + `usb_f_mass_storage`; success = `0525:a4a5` |
| eMMC layout | p1 500 MB vfat (boot), p2 3.1 GB ext3 (root) |
| Bridge | `lce`, `:4443` UI, `/api/v1`, config `/root/emaldo-local/config.json` |
| Vendor-path pins | `/etc/hosts` block, `dhclient.conf` prepend 127.0.0.1, app `base_url` |
| DoH blocks | prohibit routes for 1.1.1.1, 8.8.8.8 and friends; set at runtime, not by a boot unit |

## Rules learned the hard way

1. **Never install a boot-order-critical unit on a device whose only access path
   is the network it configures.** The guard belongs in `ExecStartPre=` on
   `lce.service`, after `network-online.target`, never touching `ppp0`.
2. **Power-cycle twice before trusting any change.** A single success is not a
   result.
3. **Verify the tool before trusting a silent measurement** - the serial adapter
   was only believable after a TX/RX loopback returned its own marker.
4. **One image per ROM session**, and one reader per serial port.

## Expected state after a cold boot

A healthy unit reaches this within about 30 s of power-on, with no LTE modem
present and no cellular route to fall back on:

| Check | Expected |
|---|---|
| SSH on port 59282 | reachable |
| `wlan0` | has a LAN address |
| `lce`, `monitor`, `monitor-dog`, `netctl`, `wpa_supplicant` | active |
| LTE interfaces / `pppd` | none / not running |
| `api.emaldo.com` | resolves to the unit itself |
| prohibit routes | present |

## Keeping the cellular path off

With no SIM, the SIMCOM modem still enumerates on USB (`ttyUSB1/2`) but has no
subscriber identity, so it cannot authenticate to any network. That is the
cheapest form of vendor-proofing: it needs no configuration and an OTA cannot
undo it.
