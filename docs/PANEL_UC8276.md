# The e-ink panel: SE0420NQN23 / UC8276 on spi3.0

Reverse-engineering record started 2026-11-29 and **cross-checked on 2026-12-28
against Emaldo's published GPL kernel source** (`u-boot`/`linux-5.4.70-hp5000-1.0.3`,
repo: <https://github.com/local-control-for-emaldo/emaldo-power-core-gpl-sources>)
plus read-only checks on the live unit. This is the ground truth behind
`app/src/panel.rs`.

Earlier notes were made from `/dev/mem` kernel dumps, Capstone disassembly and
live GPIO polling. Where those disassembly notes disagreed with the now-published
C source or live runtime state, this document records the correction and keeps
the note on why the older text misled.

## Hardware / devicetree (confirmed in `hp5000.dts` and live DT)

- Panel: Pervasive Displays 4.2" 400x300 1 bpp, driver IC UltraChip
  **UC8276** (`SCREEN_VERSION` in U-Boot is `SE0420NQN23`). Framebuffer geometry:
  400x300, stride 50, 15000 bytes.
- DT node `uc_8276@0` on `&ecspi4` (`spi@2014000`, Linux `/dev/spidev3.0` — U-Boot
  calls its controller naming differently, Linux `&ecspi4` maps to bus 3).
  Live path: `/sys/firmware/devicetree/base/soc/aips-bus@2000000/spba-bus@2000000/spi@2014000/uc_8276@0`.
- DT properties in `hp5000.dts` (`arch/arm/boot/dts/hp5000.dts`):
  `compatible = "UltraChip,uc8276"`, `spi-max-frequency = <10000000>` (10 MHz,
  mode 0 — no `spi-cpol`/`spi-cpha`), `buswidth = <8>`, `bpp = <1>`,
  `txbuflen = <15000>` (`0x3a98`). All match the original DTB dump.
- Control pins (all `GPIO_ACTIVE_HIGH` in `hp5000.dts`):
  - `reset-gpios = <&gpio1 30 GPIO_ACTIVE_HIGH>` → **GPIO 30** (RES, active low
    electrically per panel wiring; driver drives it low to reset).
  - `dc-gpios = <&gpio2 14 GPIO_ACTIVE_HIGH>` → **GPIO 46** (`(2-1)*32 + 14`).
  - `rd-gpios = <&gpio1 31 GPIO_ACTIVE_HIGH>` → **GPIO 31** (the BUSY line —
    see polarity below). U-Boot's separate DT/driver call this same pin
    `busy-gpios` instead of `rd-gpios`.
- **Terminology note on flags:** in `dt-bindings/gpio/gpio.h`,
  `GPIO_ACTIVE_HIGH` is literally `0` and `GPIO_ACTIVE_LOW` is `1`. The earlier
  note "all flags 0, no active-low inversion at the gpiod layer" and
  `GPIO_ACTIVE_HIGH` in `hp5000.dts` describe the **same thing**.
- Kernel driver: built-in `CONFIG_FB_TFT_UC8276=y`
  (`drivers/staging/fbtft/fb_uc8276.c`, SPDX `GPL-2.0+`), part of vendor's patched
  fbtft staging set.
- U-Boot also has a UC8276 driver (`drivers/video/uc8276.c`,
  `CONFIG_DM_PANEL_UC8276=y`): vendor U-Boot initializes the panel at boot and
  draws a built-in logo (`logoHello`) with a global-clear LUT (`lut_GC`), which
  is why `fb_uc8276`'s `init_display()` has its reset+init block commented out
  (`//if uboot had initialize uc8276`). Kernel `write_vmem` re-inits via mode
  `0x20` and our `panel.rs` inits itself, so this only matters when switching
  backends.

## BUSY line polarity (confirmed in source)

Vendor source `EPD_refresh` loops on:

```c
while (gpiod_get_value_cansleep(par->gpio.rd) == 0) { ... }
```

Because `rd` is `GPIO_ACTIVE_HIGH` (flag 0), `gpiod_get_value_cansleep` reads
the raw GPIO level. Raw levels on gpio-31:

- **LOW (`0`) = busy** (controller processing: RAM write / waveform).
- **HIGH (`1`) = idle**, including while held in reset or just after reset.

`panel.rs` (`busy()` returns `gpio_read(GPIO_BUSY) == 0`) matches this exactly.

Additional fb0-path facts (from the original reverse engineering and the
published source; the mode table below is the authoritative version):

- Trigger: **fb_deferred_io page faults** on the mmap + a delayed worker
  (`fps=1` → ~1 s after the write). fsync/msync on the fd/mapping are not
  the trigger and do not change behavior; every dirty-page flush runs a
  whole update regardless of how little changed. The vendor app's log shows
  **392** `get busy signal timeout` occurrences over this unit's life — each
  one a dropped update and glass/framebuffer desync.
- `write_vmem(par, offset, len)` reads **fb[0] as a mode byte** selecting the
  waveform set for the whole update (per-mode table below). Names in vendor
  source: `0x00` = `lut_DU3` (our `LUT_DIFF`), `0x01` = `lut_DU` (our
  `LUT_FULL`), `0x02` = `lut_DU2` — and in source `lut_*_DU` and
  `lut_*_DU_old` are **byte-identical** (verified 5/5), so modes `0x01` and
  `0x02` program identical LUT bytes. `0x10` = `lut_GC`; vendor comments
  call `GC` the global refresh and `DU` a partial/direct update, so our
  `full` refresh runs reset+init + a partial (`DU`) waveform, not `GC`.
  `0xFF` = deep sleep (`epd_sleep`, `0x07 0xA5`); `0x20` = reset + init
  commands only, with the next deferred update drawing the frame.
- `/run/screen_state`: the driver reads one byte at update start and writes
  back `'0'` (success) or `'1'` (busy timeout). The vendor Go app polls it
  to decide whether a refresh happened. Our userspace driver maintains the
  same file for compatibility.

(The older "skips byte 0 / 14950 bytes" quirk note was corrected above: the
real bug is the +1 offset with an unadjusted 15000-byte length — an 8-pixel
shift plus a 1-byte overread. The ~2.7 s BUSY cap and the missing initial
BUSY-assert wait are covered in the `EPD_refresh` section above.)

## What vendor `fb_uc8276.c` actually does per mode byte (`fb[0]`)

From `write_vmem()` in `drivers/staging/fbtft/fb_uc8276.c` (cross-checked
2026-12-28; replaces the earlier disassembly-derived mode table where different):

| `fb[0]` byte | Vendor `write_vmem` action |
|---|---|
| `0x00` | `0x13` + frame stream, then **`lut_DU3`**, then `EPD_refresh` (`0x17 0xA5` + busy wait) |
| `0x01` | `0x13` + frame stream, then **`lut_DU`**, then `EPD_refresh` |
| `0x02` | `0x13` + frame stream, then **`lut_DU2`** (`lut_*_old` arrays), then `EPD_refresh` |
| `0x10` | `0x13` + frame stream, then **`lut_GC`** (global-clear LUTs), then `EPD_refresh` |
| `0x20` | **`reset()` + the 9 init commands, then `return 0`** — no `0x13` frame, no LUTs, no `0x17` activation inside that call (the next deferred update call sends a frame separately). |
| `0xFF` | **`epd_sleep()`** — sends **`0x07` with data `0xA5` (UC8276 deep sleep)** and returns immediately — **not** "border only", and no activation or busy wait. |
| anything else | `0x13` + frame stream + `EPD_refresh` **without** programming any LUT (no matching `if`) |

Corrections to earlier text:

- Earlier notes said `0xFF` was "border only" — source shows it is **deep sleep**
  (`epd_sleep`, `0x07 0xA5`).
- Earlier notes said `0x20` sent "HW reset + init + the `0x01`-style stream" — in
  source `0x20` **only resets and sends init commands and returns**. `panel.rs`'s
  recovery behaviour (reset + init + full frame + `lut_DU` + activation) is a
  deliberate combination of the vendor `0x20` reset/init with a full-class
  update stream, not a verbatim single-call `0x20`.
- Modes `0x01` and `0x02` call **different C functions** (`lut_DU` vs `lut_DU2`),
  but the `lut_*_DU` and `lut_*_DU_old` arrays are **byte-identical** in source
  (verified 5/5), so both modes program the same LUT bytes.
- `reset()` in vendor source pulses RES `1 ms` high / `1 ms` low / `1 ms` high
  (`mdelay(1)` — earlier notes said "≥10 ms"). `panel.rs` uses a 20 ms low pulse
  (datasheet-style, longer and safe).

### Vendor frame-offset bug in `write_vmem` (explains horizontal shift on fb0)

Source lines in `write_vmem`:

```c
EPD_WriteCMD(par, 0x13);
if (len > 15000)
    len = 15000;
fbtft_write_buf_dc(par, vmem8 + 1, len, 1);
```

And `fbtft-core.c` passes `len = (end_line - start_line + 1) * line_length` — for
a full screen `300 * 50 = 15000` (capping at 15000 does nothing). So vendor's fb0
driver sends **`fb[1]` through `fb[15000]` = 15,000 bytes starting at byte 1**:
it skips byte 0, **shifts the displayed image left by one byte (8 pixels)**, and
reads **one byte past** the 15,000-byte image (`fb[15000]`). Earlier notes said
"skips byte 0 (14950 bytes sent)" — the count 14950 was wrong; it sends 15,000
bytes from offset +1. Our `panel.rs` sends all 15,000 bytes starting at
`frame[0]`, avoiding the 8-pixel shift.

## `EPD_refresh`, BUSY wait and `/run/screen_state` (source exact)

1. `filp_open("/run/screen_state", O_CREAT | O_RDWR, 0644)`, reads 1 byte into
   `screen_now` (default `'2'` if empty/missing content).
2. Sends `0x17` then `0xA5` (DC=1).
3. Immediately enters `while (gpiod_get_value_cansleep(rd) == 0)` — **it never
   waits for BUSY to assert LOW after `0x17`**! If the controller has not pulled
   BUSY low yet at the first poll, the loop sees HIGH and exits immediately,
   reporting success while the waveform hasn't finished.
4. Timeout check: `ktime_get_coarse_real_ts64` comparing integer seconds
   `(after.tv_sec - before.tv_sec) > 2` — whole-second difference ≥ 3, i.e.
   **between ~2.0 s and ~3.0 s of real elapsed time (average ~2.5 s, ~2.7 s
   commonly observed)**. That integer-`tv_sec` rounding is the exact reason the
   log text says `">2s"` while our live polling measured "~2.7 s".
5. On timeout: writes `'1'` to `/run/screen_state` (only if previous byte
   wasn't already `'1'`) and logs `"Hardware exception, get busy signal timeout
   (>2s), screen refresh failed"`. On loop exit: writes `'0'` if previous byte
   wasn't already `'0'`.

`panel.rs` (`wait_complete`) deliberately fixes both flaws for its own
submissions: it waits for BUSY to assert LOW (`assert_cap` 600 ms) and then
release to HIGH (`done_cap` 8 s), and maintains `/run/screen_state` for vendor
compatibility.

## Waveform LUT tables (verified against source)

Vendor `lut_*` functions write registers in order **`0x20, 0x21, 0x24, 0x22,
0x23`** — note the swapped `0x24`/`0x22` order.

Array lengths in source `fb_uc8276.c`:

- `lut_R20_*` and `lut_R22_*` are declared **56 bytes**.
- `lut_R21_*`, `lut_R23_*` and `lut_R24_*` are declared **42 bytes** (in all four
  sets `GC`, `DU`, `DU_old`, `DU_3` — not just `0x10` as earlier notes said).

Yet every `lut_*()` function passes **`56`** to `fbtft_write_buf_dc` for **all
five** registers — a vendor C overread that sends each 42-byte array **plus 14
bytes from adjacent `.data` memory**. In the reference binary's `.data` layout,
42-byte arrays sit on a 44-byte stride (42 + 2 alignment pad), so the next array's
leading bytes start at payload offset `44` (with 2 pad bytes at `42..43`).

We verified programmatically (2026-12-28) that:

- `panel.rs` `LUT_DIFF` (5 × 56 bytes) matches source **`lut_DU3`** (mode `0x00`)
  on **all five 42-byte prefixes (5/5)**, and its full 56-byte wire payloads
  match the captured vendor wire stream (overlap included).
- `panel.rs` `LUT_FULL` (5 × 56 bytes) matches source **`lut_DU`** (mode `0x01`)
  on **all five 42-byte prefixes (5/5)**.

Keep the 56-byte `LUT_LEN` and `panel.rs` tables as they are: sending 42 clean
bytes would differ from what the vendor kernel actually clocks onto the wire.
(U-Boot's separate `drivers/video/uc8276.c` `lut_GC` sends 42 for R21 cleanly,
but Linux `fb_uc8276.c` sends 56.)

Measured durations (live polling): diff ≈ 0.7 s paper→paper, real content diffs
≈ 1–2.4 s, full-class ≈ 4.5 s.

## `spidev` — source and live check (earlier "patched 420-byte cap" note retracted)

Earlier notes claimed this kernel ships a patched `spidev.c` with
`SPI_IOC_WR_MODE` / `SPI_IOC_RD_MODE` removed and writes capped at **420** bytes
(`0x1a4` at `0x8123fb6c`), based on disassembly of `spidev_ioctl` and
`spidev_write` from a `/dev/mem` dump. Both the GPL source and live runtime state
show otherwise:

- GPL `drivers/spi/spidev.c` is standard upstream 5.4 spidev: it **implements
  `SPI_IOC_RD_MODE` (line 375) and `SPI_IOC_WR_MODE` (line 395)** and declares
  **`static unsigned bufsiz = 4096;`** (line 84). No `420` / `0x1a4` constant
  appears anywhere in `spidev.c` or `fbtft`.
- Live read-only check on the battery (2026-12-28):
  `/sys/module/spidev/parameters/bufsiz` = **`4096`**, and `/proc/cmdline` =
  `console=ttymxc0,115200 root=/dev/mmcblk1p2 rootwait rw uboot_version=1.0.3 screen_version=SE0420NQN23`
  (no `spidev.bufsiz` override).

So `spidev` accepts writes up to **4096 bytes** per `write()`/`SPI_IOC_MESSAGE`
(`EMSGSIZE` above `bufsiz`), and mode ioctls exist. The earlier 420/missing-ioctl
readings were a disassembly misread (GCC's sparse ARM ioctl switch and adjacent
data layout), not a vendor source patch.

We still do not set mode/speed via ioctl in `panel.rs` — DT already sets mode 0
and 10 MHz — and `SPIDEV_MAX_WRITE` remains **420** defensively: chunking is
live-verified on this panel and, because DC is a sideband GPIO (not a clocked 9th
bit), CS gaps between chunks do not change how UC8276 interprets bits.

## Userspace backend (`app/src/panel.rs`, `display_backend: "spidev"`)

- Bring-up is idempotent: `driver_override=spidev`, unbind `fb_uc8276`, bind
  `spidev`, export GPIOs 30/46/31. Requires root; `/dev/fb0` disappears while
  it runs — the bridge role must stay on the fb backend (the vendor app needs
  fb0).
- Default update stream (`PanelOptions::default()` — unchanged from before):
  - waits for BUSY HIGH before submitting;
  - `full` (or periodic `display_full_every`, default 900 s): HW reset + 9 init
    commands + full 15,000-byte `0x13` frame + `LUT_FULL` (`lut_DU`) + `0x17 0xA5`;
  - otherwise: `0x13` frame + `LUT_DIFF` (`lut_DU3`) + `0x17 0xA5`;
  - waits for BUSY LOW then BUSY HIGH (caps 600 ms / 8 s);
  - maintains `/run/screen_state` and resets on timeout.
- **`full` / `display_full_every` note:** our full-class path uses reset + init +
  `lut_DU` (vendor mode `0x01` table). Vendor `fb[0]` `0x20` mode does only
  reset+init on its own; `0x10` (global-clear `lut_GC`) is a separate vendor LUT
  set we do not currently embed in `panel.rs` (if heavy ghosting ever persists
  after `lut_DU` full refreshes, `lut_GC` is a candidate third table to test —
  its 42-byte R21 data is in source `fb_uc8276.c`).

### Optional experimental config flags (BOTH default `false`)

Added 2026-12-28, in `hardware` of `config.json` (driver sub-object, as other
`hardware.*` settings). **Neither has been tested on live panel glass yet — keep
both `false` until tested on a bench battery with physical panel recovery
possible.** Unit tests in `panel.rs` cover the plan logic and default-equivalence.

1. `hardware.display_deep_sleep` (`false` default):
   - When `true`, after each **successfully completed** update the backend calls
     `Panel::deep_sleep()` — vendor's `0x07` + `0xA5` deep-sleep sequence (the
     same command vendor `fb[0]==0xFF` uses) after confirming idle.
   - Tracks `asleep` in `Panel`; the **next** `update()` wakes with a hardware
     reset + full init and forces a **full-class** refresh (`LUT_FULL`) before
     resuming normal diff updates (and sleeps again after each success if still
     enabled).
   - Live-togglable from reloaded config (`display.rs` refreshes `deep_sleep`
     each loop pass). If a waveform times out, `deep_sleep` is **not** entered
     and the existing reset recovery path runs.
   - Purpose: reduce panel/controller idle draw and investigate standby power
     savings. Risk to check live: wake-from-deep-sleep timing, first-waveform
     ghosting, whether old-plane RAM is retained across deep sleep on this panel.
2. `hardware.display_old_plane_init` (`false` default):
   - When `true`, writes an all-`0xFF` white old-image plane once via `0x10` +
     15,000 bytes after panel bring-up/initial reset+init and **before** the
     first `0x13` frame stream — modelled on U-Boot's `PIC_display_clean` (which
     writes `0xFF` to both `0x10` and `0x13`).
   - Aligns the controller's old-image RAM baseline with clean white paper in
     case U-Boot logo or stale RAM content is sitting in old-plane RAM (vendor
     `write_vmem` never writes `0x10`).
   - Written once per `Panel` instance (`old_plane_done` set only after the SPI
     write succeeds, so an error retries on the next update).

- `lce panel-probe` is a standalone diagnostic (uses default `PanelOptions` —
  flags off): opens the panel (service stopped) and logs BUSY transitions
  across a full and two diff updates. To exercise experimental flags live, set
  them in `config.json` and run the driver on a test unit with the service
  observed over SSH (never toggle panel backend flags on a unit whose only
  access is the screen itself).
