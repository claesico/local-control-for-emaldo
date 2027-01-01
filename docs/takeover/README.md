# Recovering and self-hosting your Emaldo Power Core — plain-language manual

This folder explains, step by step, how to make your Emaldo Power Core battery
run **without the Emaldo cloud**, under our own control. When you are done you
will have:

1. **SSH access** to the little computer inside the battery (so you can log in
   and manage it), and
2. **our driver installed and running in place of the vendor app**, so the
   battery is controlled locally.

You do **not** need to know programming to follow this. You do need to be
comfortable copying a few commands into a terminal and opening the battery.

> **These instructions are unofficial and community-made.** They are not
> endorsed by Emaldo (a trademark of Dinsafer Innovation Co., Ltd.). Anything
> you do to the unit is at your own risk. Read the whole guide before starting,
> and keep a way to undo your changes.

## The way in: the USB method

The supported route is the **USB method** ([USB.md](USB.md)). It works on every
vendor app version seen so far and does not depend on the vendor's servers
still being reachable.

| | **USB method** ([USB.md](USB.md)) |
|---|---|
| Physical access needed | Yes — open the case with a screwdriver |
| Works when the unit has never been online / is unresponsive | Yes |
| Tools on your computer | A USB-C **data** cable, Linux |
| How access is obtained | USB-C port exposes the unit's disk; you edit files to enable SSH, then boot normally |
| Difficulty | Moderate (hardware, Linux host) |
| Best for | First takeover and recovery |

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

## What you will need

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
  and a network connection.
- The rescue bootloader image
  ([`images/u-boot-2024.01-ums.imx`](images/u-boot-2024.01-ums.imx), checked into
  this tutorial, built per [USB.md](USB.md)).

## The finish line

The USB method gets you **SSH access** to the module. From there the last part
is written once in **[INSTALL.md](INSTALL.md)**: install and prove your SSH key,
stop the vendor app, install and verify our driver, then run **Step 5a** to
switch APT from Emaldo's mirror to official Debian sources and delete/disable
Emaldo's automatic updater, reverse SSH tunnel and diagnostic login paths
([issue #88](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/88)).

## Reading order

1. Follow [USB.md](USB.md) to get **SSH access**.
2. Follow [INSTALL.md](INSTALL.md) to install the driver and switch the battery
   over to it.

## If something goes wrong

- You cannot get in and the unit will not boot: see
  [../TAKEOVER_RUNBOOK.md](../TAKEOVER_RUNBOOK.md) and
  [../RECOVERY_HARDWARE.md](../RECOVERY_HARDWARE.md).
- You want the detailed engineering background: everything in [../](../)
  (start with [../ACCESS.md](../ACCESS.md) and [../DRIVER_OPERATION.md](../DRIVER_OPERATION.md)).
- You want to undo a change: every section names its reversal.
  [INSTALL.md](INSTALL.md) has an **optional (strongly recommended)** full rootfs
  backup step before the destructive lockout, and ends with Step 7 covering both
  simple role switching and full restoration from backup once vendor files have
  been deleted.
