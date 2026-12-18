# Recovering and self-hosting your Emaldo Power Core — plain-language manual

This folder explains, step by step, how to make your Emaldo Power Core battery
run **without the Emaldo cloud**, under our own control. When you are done you
will have:

1. **SSH access** to the little computer inside the battery (so you can log in
   and manage it), and
2. **our driver installed and running in place of the vendor app**, so the
   battery is controlled locally.

You do **not** need to know programming to follow this. You do need to be
comfortable copying a few commands into a terminal, and — for one of the two
methods — comfortable opening the battery.

> **These instructions are unofficial and community-made.** They are not
> endorsed by Emaldo (a trademark of Dinsafer Innovation Co., Ltd.). Anything
> you do to the unit is at your own risk. Read the whole guide for your chosen
> method before starting, and keep a way to undo your changes.

## The two ways in

There are two ways to bring a battery under local control. **Pick the one that fits your
situation.** Both end in the same place: SSH access plus our driver installed.

| | **USB method** ([USB.md](USB.md)) | **Wi-Fi method** ([WIFI.md](WIFI.md)) |
|---|---|---|
| Physical access needed | Yes — open the case with a screwdriver | No — done over the network |
| Works when the unit has never been online / is unresponsive | Yes | No — needs the unit online and its cloud session |
| Tools on your computer | A USB-C **data** cable, Linux | Your computer + an SSH jump host you control + the unit's cloud credentials |
| How access is obtained | USB-C port exposes the unit's disk; you edit files to enable SSH, then boot normally | The vendor's own `dc_act` remote-support signal opens a reverse SSH tunnel |
| Difficulty | Moderate (hardware, Linux host) | Moderate (network/credentials) |
| Best for | First takeover, units that will not boot, dead-cloud recovery | Units already online whose owner has the captured cloud identity |
| Vendor app version | Any seen so far (v2.31.1 … v2.36.8) | **Up to the v2.35.x line** — v2.35.7+ broke the `dc_act` command, and Finnish/Swedish units currently run v2.35.7+ |

If you are unsure, **start with the USB method** — it is the one that always
works, regardless of the vendor app version, and does not depend on the
vendor's servers still being reachable.

## What is inside the battery (so the photos make sense)

The battery cabinet holds a blue main board with the power electronics and, in
the middle, a small removable computer module (the "SoM", a Freescale
i.MX6 ULL running Debian). Everything we do happens on that small module.

![Module overview inside the cabinet](images/01-module-overview.jpg)

The module has, along one edge:

- a **USB-C port** (the OTG/data port we use in the USB method),
- **`SW1`** — a small black slide switch above the USB-C port that selects
  whether the module is powered from the battery or **from the USB-C cable**,
- **`SW2`** — a two-position DIP block (boot mode: normal boot vs
  serial-download),
- a red-glued **RECOVERY** button, and
- a **USER** / **SMS** push-button pair.

![USB-C port and the two switches on the module edge](images/02-usb-c-port-sw2.jpg)

> **Never** connect the USB-C port to a charger. It is a data port. Use a real
> **data** USB-C cable — a charge-only cable will not be seen by your computer.

## What you will need for both methods

- A computer running **Linux** (a live USB stick or a virtual machine is fine).
  macOS and Windows can *diagnose* but cannot finish the job because the files
  on the unit carry the "immutable" attribute and only Linux's `chattr` can
  clear it.
- Our `lce` program, built for the battery. You build it once on any Linux
  machine (see [app/deploy/deploy.sh](../../app/deploy/deploy.sh)) or download
  the pre-built ARMv7 bundle from the
  [GitHub Releases](https://github.com/johanneswilm/local-control-for-emaldo/releases)
  page.
- The battery's **LAN address** (for logging in over SSH once access is set up)
  and a network cable, or the unit's Wi-Fi.

The **USB method** additionally needs the rescue bootloader image
([`images/u-boot-2024.01-ums.imx`](images/u-boot-2024.01-ums.imx), checked into
this tutorial, built per [USB.md](USB.md)); the **Wi-Fi method**
additionally needs the unit's cloud credentials and a jump host you control.

## The shared finish line

Both methods get you **SSH access** to the module. From there the last part is
identical — install your SSH key for good, stop the vendor app, install and
start our driver. That common part is written once in
**[INSTALL.md](INSTALL.md)** so the two method guides stay short.

## Reading order

1. Pick your method above.
2. Follow [USB.md](USB.md) **or** [WIFI.md](WIFI.md) to get **SSH access**.
3. Follow [INSTALL.md](INSTALL.md) to install the driver and switch the battery
   over to it.

## If something goes wrong

- You cannot get in and the unit will not boot: see
  [../TAKEOVER_RUNBOOK.md](../TAKEOVER_RUNBOOK.md) and
  [../RECOVERY_HARDWARE.md](../RECOVERY_HARDWARE.md).
- You want the detailed engineering background: everything in [../](../)
  (start with [../ACCESS.md](../ACCESS.md) and [../DRIVER_OPERATION.md](../DRIVER_OPERATION.md)).
- You want to undo a change: every section below names its reversal, and
  [INSTALL.md](INSTALL.md) ends with "switching back to the vendor app".
