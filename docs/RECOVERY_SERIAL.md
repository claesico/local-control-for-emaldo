# Serial console on the Power Core 2.0

The SoC's only console is `ttymxc0`, configured on the kernel command line as
`console=ttymxc0,115200`. `serial-getty@.service` is enabled, so a login prompt
appears whenever the kernel reaches userspace. This is a full root shell and
the least invasive way to inspect a unit that will not come up on the network.

## Parameters

| | |
|---|---|
| Port | `ttymxc0` (UART1 on the i.MX6ULL EVK reference design) |
| Format | **115200 8N1**, no flow control |
| 3.3 V USB-TTL adapter | `picocom -b 115200 /dev/ttyUSB0` |
| Wiring | GND–GND, adapter RX ← board TX, adapter TX → board RX |

Leave the adapter's 3.3 V line disconnected; the board supplies its own power.
Cross the data lines — a straight-through connection produces silence, not
garbage.

## USB-C is not the console on stock or UMS-rescue images

The front USB-C port is the OTG data port, and a **charge-only cable gives no
enumeration** with a host. With stock images (and with our default UMS rescue
image `u-boot-2024.01-ums.imx`) **it carries no serial console**: the UMS rescue
image deliberately sets `# CONFIG_USB_FUNCTION_ACM is not set` so `ums 0 mmc 1`
owns the USB controller as pure mass storage. U-Boot can expose a CDC-ACM serial
console only in a build made for it (`sources/u-boot/` has an **experimental,
untested-on-hardware** `./build.sh 2024.01-acm` variant using `CONSOLE_USB` and
`USB_FUNCTION_ACM`); do not expect `/dev/ttyACM*` when following the standard
UMS takeover steps.

## Pads and test points

Several `TP*` test points exist on the carrier, and `J65` (three pads near
`VCC_MCU`/`VCC_SWDIO`) is the cabinet MCU's debug port — UART2, not the SoC
console. `VCC_3V3` and the `3V3/GND/TX2/RX2` column are likewise MCU-side.

Before trusting a silent capture, loop the adapter's own TX to its RX and send
a marker; if it does not come back at 115200, the fault is in the adapter or
its leads, not on the board.

## Boot stages visible on the console

| Stage | What appears |
|---|---|
| ROM | nothing (it prints only on a console it was built for) |
| u-boot | version banner, DDR init, then the prompt |
| kernel | `console=ttymxc0` lines from early boot |
| userspace | `serial-getty` login prompt |

A board that reaches the kernel prompt but not the login prompt has stopped in
early userspace — check the kernel line for `ro`/`rw` and the root filesystem
argument before assuming the image is bad.

## Seat check

`systemd` on this unit also runs `serial-getty@ttymxc0`, which the vendor
autologins on some images. Confirm with `systemctl is-enabled
serial-getty@ttymxc0` rather than assuming; an image without it gives you
u-boot and kernel output but no shell.
