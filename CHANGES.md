## Unreleased

- **`Phone` planner threshold source is now adjustable (three options, radio buttons in web UI).**
  Live phone-table pulls on Jan 1 showed that the phone `smart=0` `rpn` cutoffs
  moved from `-0.30/-0.25` to `-0.10/0.0` alongside the server price template
  (`c2`/`s1`), rather than being fixed constants (old fixed `-0.30/-0.25` matches
  only `132/192` slots on the new phone table vs `192/192` at `-0.10/0.0`).
  `Phone` settings gain:
  - `threshold_source` (default `cached_template`), shown as **radio buttons**
    when `Phone` is selected in the planner settings UI:
    - `cached_template` — follows cached server template `c2/100` and `s1/100`
      from local disk (no network or token use by `Phone`), falling back to the
      manual cutoffs (`-30` / `-25` by default) if no cached template is available.
    - `local_econ` — break-even + battery-wear cutoffs using `round_trip_eff` and
      `wear_eur_per_kwh` (same shared formula as `Vendor` `local_econ`), divided
      by 100 onto the `rpn` scale.
    - `settings` — manual cutoffs `charge_threshold` (default `-30`) and
      `discharge_threshold` (default `-25`) in relative-score percent.
  - Theories and formula-testing log `docs/VENDOR_PRICE_THRESHOLDS.md` updated
    with the cross-product phone-table linkage evidence (phone `smart=0` and
    `base` metadata `c1..s2` track server template `c2`/`s1`, while `is_master`
    clustering stays at `+10`).

- **Water in the battery cabinet switches the inverters off (PR #87, with safety review hardening).**
  When any expected cabinet's water sensor reads below 620 for 5 seconds (the
  vendor app's error-0400 limit), the driver raises a water alarm: it holds a
  verified family-correct 0 W setpoint (`0x0FD8` on HiSolar, `0xFE1D` on BST) and
  refuses non-zero setpoints from every source (including `rollback`), stops
  and blocks starts on the built-in EV charger, and 10 monotonic seconds later
  switches the inverters off over the MCU and keeps them off — only reporting
  them off after switch-node read-back confirms every switch reads `0`. While
  switch-off is unverified (or unavailable, e.g. no MCU switch nodes on Power
  Store/BST), family-correct verified 0 W is kept enforced independently of
  `sleep.sleeping` and nothing beats the setpoint dead-man.
  - **Dry clear and roster:** the alarm ends only after 10 continuous minutes of
    fresh dry answers from every expected cabinet (configured
    `expected_bak_seats`, type-5 discovery including `mask == 0`, non-fallback
    discovered packs, and every cabinet that ever answered type-9). Silence or a
    CAN blackout resets the dry timer; a cabinet that last said "wet" and went
    silent still counts as wet. A persistent polling roster keeps asking cabinets
    that dropped out of rediscovery. Explicit operator overrides for a
    permanently absent cabinet or unmonitored wake live in `policy.water`
    (`allow_absent_cabinets`, `allow_unmonitored_wake`). Configured
    `expected_bak_seats` are also merged into type-7 BMS `packs` poll targets
    as their config doc promises.
  - **Startup and restart:** with active CAN polling on (`hardware.can_poll`,
    required to read sensors; default on for Power Store, off for Power Core),
    waking switches that were off at startup and writing non-zero setpoints are
    held fail-closed until every expected cabinet has reported fresh dry (no
    30 s blind-wake timeout). An active water alarm is persisted in
    `water_hold.json` and restored across restarts with switch-off due
    immediately (switches can auto-wake during downtime). Software updates via
    `Updater::install` are refused while a water hold is active, checked again
    after download/test-run right before arming rollback and swapping the binary.
  - **EV, power-cycle, CAN poller and dead-man hardening:** EV `ev_enable_sysfs`
    never writes switches `1` or `0x0FD3=1` during a water/wet/startup hold,
    aborts `Waking` immediately on water, gates active-session current changes,
    checks water before serial reads and non-urgent command floods (bounded
    command-loop slices and bounded water-stop serial/lock timeouts), and never
    sends `0x0FD3` on BST. Power-cycling is non-blocking in the sleep tick and
    re-checks water before turning switches back on. During water the CAN poller
    inhibits charge-MOS closing, current-limit changes and heat-film ON, and the
    MCU poller yields `assert_inverters_on` and sidecar control bursts while
    holding the `/dev/mcu1` gate open when possible. Rejected or failed
    Controller writes no longer beat the setpoint dead-man; `rollback` enforces
    `writes_enabled` and water/sleep/bank gates and updates controller caches.
  - **Coverage, read-only and UI/HA honesty:** water protection needs
    `hardware.can_poll` for sensor reads; loud startup warnings state when
    `can_poll` is off (Power Core default), read-only mode is active, Modbus bus
    writes are off, or MCU inverter switches are unavailable (Power Store/BST
    stops via verified `0xFE1D = 0` setpoint only, not physical switch
    isolation). `sleep.sleeping` during water, `can.water_switches_off`,
    `can.water_status`, `policy.summary` and the web page report verified state
    (never claiming switches off in read-only or on failed/unverified switch
    writes). Home Assistant gets "Water in the battery cabinet" plus diagnostic
    water switch-off/status entities. Emulator `fake_bms.py` supports per-cabinet
    `BMS_WATER` maps and `BMS_WATER_SILENT` for mixed wet/dry/silent testing.
- **New living public doc `docs/VENDOR_PRICE_THRESHOLDS.md`:** brainstorm,
  components inventory and formula-testing log for Emaldo server `C1..S2`
  thresholds — general invariants tested on all samples seen (`C3=0`, `C1=C2`,
  range `-30..+40`, divisibility-by-5 and `S1==S2` already falsified as universal),
  9 hypothesis/formula families (`F1`–`F9` including break-even/wear, quantiles,
  affine/ridge fits, discrete presets, recency-weighted multi-day fits, clean-ratio
  targets, weekday schedule and Danish manual/preset curation `F9a`/`F9b`) with
  script-computed MAE/CV and strict pre-`O7` forward tests on the new `2027-01-01`
  non-change observation, price-change sensitivity squeeze checks, falsification
  criteria, master scoreboard and a tested stdlib-only Python checker script for
  contributors. Cross-linked from `docs/VENDOR_PLANS.md` §2.14.

## v0.40.7 — 2027-01-01

Patch release superseding `v0.40.6` (published shortly earlier; its driver
binary Rust code is identical to `v0.40.7`, but its bundled
`vendor-lockout.sh` had a shell `set -e` status bug that aborted online
`apply` early — use `v0.40.7` for the lockout script). Everything in the
`v0.40.5`/`v0.40.6` notes below is included on `main` in `v0.40.7` (merged
PRs **#84, #85, #86** with review fixes, issue #88 vendor lockout and takeover
guide, protection banner, `files.emaldo.com` host list, missing-slot 0 W hold;
**PR #87 NOT merged**). `v0.40.5` was never published as a GitHub release.

- **Lockout online `set -e` abort fixed and tested on real hardware:**
  - `kill_vendor_binary_processes` ended its `for sig in TERM KILL` loop with
    `[ "$sig" = TERM ] && sleep 1`, which returns status `1` on the `KILL`
    iteration; as the function's last command under `set -e`, it aborted
    `apply` during Phase 2 — **after** writing the filtered root key and
    validated sshd drop-in, and **before** stopping vendor units or deleting
    any vendor files. Replaced that and all other loop-final `[ ] &&`
    assignments/unlinks (`check_status` enablement-link counters, extra cron
    checks, `bins_gone`, `cleanup`, restore staging removal) with `if` blocks
    that return `0`, and made `cleanup` explicitly `return 0`.
  - Test coverage gap closed: previous online tests stubbed out the process
    functions and/or called `do_apply`/`check_status` in contexts where `set -e`
    behavior differed. Added `PROC_ROOT` (default `/proc`) so tests run the
    **real, unstubbed** `apt_dpkg_busy`, `stop_running_rootfsd` and
    `kill_vendor_binary_processes` against synthetic process entries with the
    shell `kill` builtin shadowed by a logging-only function (zero real
    signals possible), and run `do_apply`/`check_status` directly under
    `set -e` via `sh -s`. All 15 lockout tests pass.
  - **Verified on a live Power Core:** applying this exact script completed
    lockout and `vendor-lockout.sh status` returned `OK` with zero deleted
    vendor remnants, `emaldo-access.service` removed, all 8 installed
    `iot-v2-*` packages held and maintainer scripts no-op'd, while the
    running `lce-driver` PID and a long-running `tail`/`awk`/`grep` logging
    pipeline all kept their original PIDs and never stopped.
- **APT `_apt` DNS and soft-failure reporting:**
  - A root-only `0600` `/etc/resolv.conf` (left over from earlier bridge setup)
    let root `getent` resolve while APT's unprivileged `_apt` worker failed
    with `Temporary failure resolving`. `apply` now restores standard Debian
    `0644` permissions when world-read is missing (nameservers unchanged;
    original mode saved in `config-backup.tar` and restored by `restore`).
  - `apt-get update` can exit `0` while printing `Err:` / `Failed to fetch` and
    ignoring missing indexes; script now checks both exit status and output
    and prints a clear `WARNING:` on either. With `resolv.conf` at `0644`,
    normal unmodified `apt-get update` with default `_apt` sandbox passed on
    the live unit, and `apt-cache policy` showed `iot-v2-*` with only
    `/var/lib/dpkg/status` versions. Docs corrected accordingly.

## v0.40.6 — 2027-01-01

Patch release superseding `v0.40.5` (whose tag was pushed minutes earlier, had
its release workflow **cancelled before any GitHub Release or asset was
published**, and had its unreleased tag removed so the corrected lockout script
is never distributed under the old tag). Everything in the `v0.40.5` notes
below (merged PRs **#84, #85, #86** with review fixes, issue #88 vendor-lockout
script and docs, web/driver protection banner, `files.emaldo.com` host list,
0 W missing-slot hold; **PR #87 NOT merged**) is part of `v0.40.6` on `main`.

- **Live-unit fixes to `vendor-lockout.sh` (found by read-only inspection of a
  real Power Core before applying the lockout on it):**
  - `iot-v2-release` `postinst` installs standalone copies
    `/usr/bin/rootfsd-upgrade`, `/usr/bin/rootfsd-downgrade` and
    `/usr/bin/rootfsd-check` **outside `dpkg -L` manifests**, and creates
    `/etc/cron.daily/rootfsd-upgrade` as a symlink to `/usr/bin/rootfsd-upgrade`.
    These `/usr/bin` script copies (and `/usr/bin/rootfsd-common` if present)
    are now included in `config-backup.tar`, deleted by `apply` and verified
    absent by `status`, and restored from `config-backup.tar` by `restore`
    (they are small scripts in config backup, not `deleted-files.txt` ELF
    payloads required from a full rootfs archive).
  - Older takeovers that used the rename workaround still leave executable
    `/root/bin/monitor.disabled` and `/root/bin/monitor-dog.disabled` files;
    these are now backed up in `config-backup.tar` and deleted by `apply` (and
    restored by `restore` from config backup), while `deleted-files.txt` still
    tracks only the four `/root/bin` ELF payloads expected in a pre-takeover
    rootfs archive (so pre-rename archives still pass completeness checks).
  - `stop_running_rootfsd` also matches running `/usr/bin/rootfsd-*` and
    relative `rootfsd-upgrade`/`rootfsd-downgrade` invocations (never signals
    dpkg/apt mid-transaction).
  - `restore_config_backup` (and `config-missing` removal) now clears immutable
    flags on **parent directories** as well as target files before unlinking
    (needed when `/root/bin` itself has `chattr +i`), re-applying original
    flags afterwards.
  - New tests mirror the symlinked cron entry and `.disabled` binaries, verify
    stock `dpkg`/`logrotate` cron jobs survive, test immutable parent dirs in
    `restore`, and verify restore from NAS-style tar member names
    (`root/bin/...` without `./` or `/` prefix, even with only the four
    deleted executables present).

## v0.40.5 — 2027-01-01

Patch release: merges reviewed PRs **#84** (Finland/Baltics local hour after
midnight + running-quarter history price), **#85** (real module, water and fan
values for vendor cloud, with review fixes) and **#86** (Home Assistant MQTT
entities no longer stuck `unknown`, with command and state review fixes);
adds explicit, reversible **vendor lockout + official Debian APT sources**
tooling and takeover instructions for [issue #88] plus driver/web warnings
for open vendor-update paths and MCU kernel-module version drift.

**PR #87 (water-leak switch-off) is intentionally NOT in this release.** Its
CAN wire decode and `< 620` threshold are correct, but safety review found
reachable interlock failures (unverified switch-off suppressing both 0 W
retries and the setpoint deadman, wrong HiSolar register on BST/Power Store,
EV `Waking`/`power_cycle` re-energizing switches, partial-silence/blackout dry
clear, `rollback` and `policy.enabled=false` bypasses). It stays open with a
detailed `CHANGES_REQUESTED` review rather than shipping an unsafe guard.

- **Security: vendor lockout, official Debian APT sources and takeover guide
  (issue #88, PR-level follow-up work):**
  - New `app/deploy/vendor-lockout.sh` ships in both release tarballs and is
    pushed by `deploy.sh` and copied alongside `install.sh`. It is **never run
    automatically**: `apply` requires `--yes`, explicit `--keep-pubkey` (each
    proven key must already be in `/root/.ssh/authorized_keys`) or
    `--keep-all-root-keys`, an active `lce-driver.service`, bridge role stopped,
    and `debian-archive-keyring.gpg` present.
  - APT switch: writes official Debian `<codename>` and `<codename>-updates`
    on `deb.debian.org` plus `<codename>-security` on `security.debian.org`,
    each pinned with `signed-by=/usr/share/keyrings/debian-archive-keyring.gpg`
    (`main contrib non-free`, plus `non-free-firmware` on Debian ≥12), removes
    active Emaldo `.list`/`.sources` and all other `.list`/`.sources` files in
    `sources.list.d` (all backed up for restore), removes Emaldo keyring/
    preference/auth files, and `apt-mark hold`s installed `iot-v2-*` packages.
    Best-effort `apt-get update` never runs upgrade/autoremove/`install -f`/
    `dpkg -i` and never relaxes signature or expiry checks. Honest docs note
    Debian 11 bullseye is past active LTS support (frozen official Release
    files verified for armhf with no `Valid-Until` and zero `iot-v2`/Emaldo
    packages; ongoing new Debian security fixes are not implied).
  - Stops Emaldo `rootfsd-upgrade` **directly**: deletes `/etc/cron.daily/
    rootfsd-upgrade` and `/opt/emaldo/release/rootfsd-{check,common,upgrade,
    downgrade}` (plus rootfsd cron references and legacy opkg rootfs-manager/
    config), replaces `iot-v2-*` and rootfsd-owning packages' `dpkg` maintainer
    scripts with marked `exit 0` no-ops and clears `.triggers` (never runs
    `dpkg --remove`/`--purge` or iterates `.list` to delete files).
  - Deletes `/root/bin/{app,monitor,monitor-dog,ota}`, vendor monitor/tunnel
    unit files and matching unit `ExecStart` units plus `.wants`/`.requires`
    links, and default `emaldo-access.service` (`--keep-access-tunnel` opt-out
    after inspecting `ExecStart`). Uses **no `/dev/null` masks**; `/etc/rc.local`
    is surgically stripped only of direct vendor monitor/app/ota command lines
    (`sh -n` verified both sides, `insmod /root/bin/mcu_driver.ko` and all other
    lines kept verbatim, original backed up), removing the `-f` fallback
    target. Never touches `watchdog.service`, `netctl`, Wi-Fi/AIC modules,
    `/etc/hps` or `/root/bin/mcu_driver.ko`.
  - SSH and accounts: validates `sshd -t` and effective `sshd -T` **before**
    destructive deletion and rolls back original keys/config on failure;
    top-of-file `Include` plus `00-lce-takeover.conf` enforces
    `PermitRootLogin prohibit-password`, pubkey-only auth and no password/
    challenge-response auth without changing port 59282. Locks uid ≥ 1000
    `diagchan`/`emaldodiag` accounts (`!` hash, `/usr/sbin/nologin`, no
    `diagchan-*` sudoers or `authorized_keys`).
  - Network/hosts and `vendor_cloud`: separate managed `/etc/hosts` block pins
    `files.emaldo.com`, `files.oms.emaldo.com`, `files.digi.iot.emaldo.com`,
    `doh.emaldo.com` and (by default) Emaldo cloud API/relay/MQTT hosts to
    `0.0.0.0`/`::`, never touching `api.dinsafer.com`, bridge host blocks or
    `dhclient.conf`. Refuses if `vendor_cloud` is enabled unless
    `--keep-vendor-cloud` is given (which keeps cloud API endpoints and only
    blocks package/OTA download hosts). Runtime cellular cut uses `pkill -x
    pppd` and USB `1-1.3` unbind; docs state USB unbind is runtime-only and
    physical SIM removal is the persistent cellular cut. Repairs a dead
    leftover `127.0.0.1` bridge resolver pin only when no UDP :53 listener is
    running and `state/resolv.conf.bak` has a non-loopback nameserver.
  - Reversible and tamper-checked: small config/unit/script/maintainer-script
    state saved in a root-only `config-backup.tar` (immutable flags recorded);
    `vendor-lockout.sh status` checks all lockout invariants and exits non-zero
    on tamper/drift and warns about loaded-vs-disk `mcu_driver` versions;
    `restore --from DIR --yes [--archive ROOTFS_TAR]` restores configs/scripts/
    units from `config-backup.tar` and deleted vendor executables from the
    full rootfs archive after pre-extracting and verifying **all** recorded
    deleted files exist. Online `restore` requires `lce-driver` already stopped
    and disables `lce-driver` boot autostart for handover without starting any
    vendor service itself.
  - `install.sh` and `uninstall.sh`: `install.sh` copies `vendor-lockout.sh` if
    shipped and prints an issue #88 warning when vendor app/update paths are
    still present in driver role (or a lockout-restore notice once locked).
    `uninstall.sh` refuses to run while lockout deleted `/root/bin/app` (also
    protecting backups from `--purge`), stops `lce-driver` before any
    `mode vendor` call, and handles unit symlinks safely.
  - Takeover docs (`docs/takeover/INSTALL.md`, `USB.md`, `README.md`) add an
    **optional, strongly recommended full rootfs backup** step (offline
    mounted-root tar or SSH-streamed tar with verification and privacy
    warnings), required post-driver-verification Step 5a lockout procedure,
    official Debian/bullseye reality notes, MCU `.ko` on-disk mismatch restore
    steps (never hot-swap), and two-case Step 7 reversal including full
    archive restore and offline mounted-root restore. `ACCESS.md` and
    `DRIVER_OPERATION.md` updated for `files.emaldo.com`, safe stop/start
    ordering and why old `.disabled` unit moves or `/dev/null` masks are unsafe
    with `rc.local` `-f` fallbacks and `iot-v2` packages. Fixed a broken
    netboot recovery link in `USB.md`.
- **Driver/web issue #88 warning banner:** `vendor_protection` read-only
  checker (pure `std::fs`, no subprocesses under the driver's memory/task
  limits, 60 s cache) inspects Emaldo APT sources, `rootfsd-upgrade` presence,
  `/root/bin/app`, monitor unit enablement symlinks and loaded `/sys/module/
  mcu_driver/{version,srcversion}` vs `.modinfo` in `/root/bin/mcu_driver.ko`.
  Exposed on `GET /api/v1/role` **for authenticated sessions only** (`null`
  pre-login) and rendered as a driver-only web warning banner linking to Step
  5a instructions; module mismatch warns about what loads on next reboot.
- **Bridge vendor host list includes `files.emaldo.com`:** added to
  `VENDOR_API_HOSTS`, and `bridge::Config` merges it into persisted `dns_hosts`
  and `vendor_hosts` on load (preserving custom hosts and avoiding duplicates),
  so bridge local DNS and TLS SANs cover the APT host on existing configs too.
- **Price and planner fixes (PR #84 + review hardening):**
  - Finland/Baltics: local `00:00–01:00` slots from the previous CET delivery
    day are kept in `Prices.slots`, so the running quarter has a real price at
    local midnight and planners no longer hand out 01:00's action at 00:xx.
    Tomorrow's estimated slots start after the last published slot without
    overlap, `range` fills a missing local-midnight head hour from the prior
    delivery day, and local daily mean covers all 96 local quarters (100/92
    on DST days via per-slot offsets).
  - History `price` now uses the running quarter's `spot_now` instead of the
    next quarter (`now + 900`), fixing savings/backtest pricing by 15 minutes;
    already-recorded samples are unchanged.
  - Additional hardening from review: `policy::current_action` now holds
    **0 W** (and resets `HouseFollower`) whenever no plan slot covers `now`,
    instead of executing `plan.now_power_w`/`slots[0]` early for any residual
    price gap. Also fixed `day_summary` (`price_now_eur_kwh` on `/api/v1/day`)
    which used the same `now + 900` last-slot lookup and returned the next
    quarter's price.
- **Vendor cloud real module/water/fan records (PR #85 + review fixes):**
  - `0x06` records use switch bits (`bit0` discharge switch ON, `bit1` charge
    switch ON), real `0.01 Ah` charge scaled by voltage in `lce-proto` to Wh,
    stock temperature order `[4, 0, 1]`, and unique seat barcode labels
    (`"cab-pos"`, no pack serial numbers). Fan bytes carry real fan state
    (`0`/`1`, `0xFF` unknown when unread/other; absent inverter returns no
    record). Cabinet water (`0x0D`) comes from periodic read-only CAN type-9
    `dinAskStatus` polling, reporting `0`/`1` or `0xFF` unknown when older
    than 120 s, future-dated (`last_seen > now`) or absent.
  - Review fixes on #85:
    - `push_cabinet_reply` filters type-9 replies by requested nonzero cabinet
      ID, `src` seat nibble 0, and `dst` in `{0, 0xFF}` **before** assembler
      reassembly; early exit counts only requested cabinets. Dedicated
      `known_cabinets` roster merges configured `expected_bak_seats` and all
      discovered cabinet IDs (even `mask == 0` discovery replies) and never
      drops a previously seen cabinet from type-9 polling on partial
      rediscovery, without altering BMS type-7 `packs` targets. Type-7 frames
      seen during `poll_cabinets` are preserved into pack processing and
      `collect` rejects `position == 0`.
    - Freshness gating: `live_packs` requires fresh `last_seen` within
      `PACK_STALE_SECS` and `last_seen <= now`, so stale packs are never
      reported as live modules; one canonical fresh cabinet roster drives
      `0x0E`/`0x0D`/`0x06` so fresh water is reported even when that cabinet's
      BAK packs are silent. Removed the no-pack synthetic `03 00` `"1-1"`
      fallback module that could poison initial HA module discovery to one
      fake module. Missing BAK MOS state byte never claims switches closed;
      SOH clamped to ≤100 %; added `state_byte2` (`#[serde(skip)]`) and raw
      BAK `0x20` discharge-MOS byte tests on active and passive decode paths.
    - Absent `0x0D` cabinets get a stock-shaped NUL-version reply (echoed
      index, water byte `0`) that official/Python/Rust phantom guards reject
      immediately without multi-second probe timeouts. Python
      `parse_cabinet_state` also rejects all-NUL version strings, matching
      `lce-proto`.
    - Python `emaldo_re/e2e.py` now accepts switch flags `0..3` (`BATTERY_
      SWITCH_FLAGS`), computes Wh as `(raw * voltage_mv + 50000) // 100000`
      (`0.01 Ah` units; exact half-up ties matching Rust), exposes switch
      booleans, accepts `0xFF` unknown water in `0x0D` probes immediately,
      and maps fan `0xFF` to unknown; `emaldo_re/cli.py` updated to match.
    - Cross-language golden vectors (`tests/fixtures/battery_0x06_vectors.json`)
      are asserted byte-for-byte against Rust `battery_info_payload` in Rust
      tests and decoded with Python `parse_battery_data` in
      `tests/test_protocol_parity.py` (flags 3/1/2/0, non-50 V Wh math, tail
      bytes, `0x0D` water and phantom vectors).
  - `lce-proto::BatteryInfo` field renames: `discharging`/`charging` are now
    `discharge_switch_on`/`charge_switch_on` (they always were switch bits on
    the wire; bridge JSON `battery.items` keys change accordingly so healthy
    packs no longer report both current directions true).
  - Documented residual **external `ha-emaldo` client limitations** in
    `docs/PROTOCOL.md` §7.12: upstream `ha-emaldo` still checks strict `03 00`
    on `0x06` and `p[0] in (0,1)` on water probes, so external HA can drop
    open-MOS flag values and `0xFF` water until updated (it may retain cached
    module values when it drops open-MOS frames). Wire flags are never faked
    to `03 00` on open MOS. `docs/PROTOCOL.md` field-order/unit/fan/NUL-version
    docs corrected with CRLF preserved.
- **Home Assistant MQTT fixes (PR #86 + review bug and safety fixes):**
  - Original PR #86 fixed discovery templates for `true`/`false` vs `ON`/`OFF`,
    JSON-quoted strings, numeric `ev/state` vs full record, charge/discharge
    `max` (`MAX_BATTERY_POWER_W` = 10,000 W bank ceiling rather than per-inverter
    3,400 W), charger current display `min` 0 and 255-char text cap, with
    unchanged topics and payloads for other MQTT readers.
  - Review fixes before merging:
    - **Bare string commands actually work now:** MQTT ingress used
      `serde_json::from_slice(...).unwrap_or(Null)`, so HA `cmd_t` payloads
      without `cmd_tpl` (`start`, `stop`, `auto`, `manual`, `on`, `off` for
      EV switch, EV mode, heat-film and work-mode selects) became `Null` and
      failed — making PR #86's `ev_charging` switch look repaired while
      **even EV stop failed**. New `commands::parse_mqtt_args` tries JSON
      first (so `"true"`/`"false"` stay booleans for `gridrewards_pause`) and
      falls back to trimmed non-empty UTF-8 strings; empty/non-UTF-8 still
      maps to `Null`. Raw-byte tests cover all HA command payload shapes.
      (`mqtt.command_token` auth is unchanged and intentionally not bypassed.)
    - **Charge/discharge limit commands respect hard limits:** `set_charge_
      limit`/`set_discharge_limit` now accept only `0..=MAX_BATTERY_POWER_W`
      and enforce `HardLimits::new_violation` (refuse like web settings)
      instead of silently clamping/storing limits above the admin hard
      ceiling and reporting success. HA number names state `(0 = no limit)`;
      backend `0` semantics unchanged.
    - **No stuck-`on` generated binary sensors:** `mqtt_snapshot::leaves`
      explicitly includes `gridrewards` `enabled`/`paused`/`preempt_ev`/
      `fast`/`fast_active` and `uplink/enabled` (when `uplink` is `Some`)
      even when `false` (bypassing `skip_serializing_if` omission), and all
      generated discovery configs set `expire_after: 180` s so vanished
      `Option` leaves or disappearing values become `unavailable` instead of
      sticking forever. `ON_OFF` template is 3-way: `true`/`on` → `on`,
      `false`/`off` → `off`, anything unrecognized → `None` (HA unknown),
      trimming outer whitespace/quotes and case.
    - **Other #86 bugs fixed:** shared `UNQUOTE` decodes `value_json` when it
      is a string (handles embedded quotes/backslashes/newlines/unicode
      escapes, falls back to raw `value` for bare strings); shared `TEXT`
      uses `value_json` + `[:255]` and now also covers hand-written
      `derate_limit` so long protection summaries do not exceed HA's
      255-character state limit. Fixed `ev_mode` select reading simplified
      `ev/auto_mode` (`auto`/`manual`) while command `auto` mapped to
      `pv_excess`: select now reads `{base}/ev/mode` with options
      `manual`/`pv_excess`/`cheapest`/`scheduled` (published on fast state
      too; `ev/auto_mode` still published for existing MQTT consumers; old
      retained diagnostic sensor on `ev/mode` kept covered so it is not
      orphaned). Fixed `ev_charging` switch showing `off` during `waking`
      (now `waking`/`starting`/`charging` → `charging`, `stopping`/`idle` →
      `idle`). Removed unnecessary `ev_set_current` `amps == 0` pre-check so
      HA `min: 0` idle value `0` works via `ev_ctrl`'s safe existing behavior
      (sets default current for next session, never starts idle charging;
      `1..5` A still refused).
    - **MQTT command logging panic fixed:** `commands::truncate` sliced bytes
      at byte 120 and panicked mid-UTF-8-character, killing the MQTT thread
      (dropping retained `online` will status and all HA MQTT entities until
      process restart). Now slices by characters with regression tests.
- **Scope/history note:** existing pre-driver `rootfsd` cron/apt leftovers and
  optional bridge mode are documented; this release does not auto-delete
  anything on web-UI binary upgrade. Users updating only through the web UI
  get the warning banner, and must unpack `vendor-lockout.sh` from the release
  bundle (or run `deploy.sh`) to apply Step 5a.

[issue #88]: https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/88

## v0.40.4 — 2026-12-31

Patch release: add `local_econ` locally calculated thresholds to `Vendor`
(tunable via existing battery wear and round-trip settings) and fix cached
server-template lookup directory mismatch from `v0.40.2`.


- **Fix `cached_template` lookup directory mismatch from `v0.40.2`:** `vendor_cloud`
  writes `vendor_cloud_price_template.json` into `store.dir()` (config-file parent,
  e.g. `/root/emaldo-local`), whereas in driver role `prices::local_cache_dir()`
  points at `state_dir` (`.../state`, where spot files live), so `"cached_template"`
  mode in `v0.40.2`/`v0.40.3` looked in `state/` and silently fell back to manual
  `0/5`. `Vendor` now resolves the template cache dir via a dedicated
  `set_template_cache_dir(store.dir())` registered in `main` (pure precedence unit
  test included).
- **New live server-template sample (own SE4 unit):** server changed `C1..S2` from
  `-30,-30,0,-25,-25` to **`-10,-10,0,0,0`** between `12:57:23` and `13:12:23 UTC`
  (caught at the `13:12:23 UTC` 15-min poll with an `info` thresholds-changed event;
  reserves unchanged at `76/98/15` main and `81/98/15` `Non-PV` — same threshold
  tuple on both main and `Non-PV` this time). That is **~49–64 min after** Nordpool
  published tomorrow's curve at `12:08:44 UTC` (`version: 1`), showing server
  `C1..S2` updates lag Nordpool publication (not instantaneous, and not daily-fixed).

- **`Vendor` threshold source choice adds locally calculated `local_econ`
  (`break-even + wear`):** `threshold_source` (`Choice`, advanced) now offers
  three options:
  - `"cached_template"` (default, label "Published by vendor (cached server
    template)"): unchanged — uses the local on-disk server template cache file,
    falling back to manual `c1..s2` settings when absent/corrupt.
  - `"local_econ"` (label "Calculated locally (break-even + wear)"): computes
    `C1=C2` and `S1=S2` locally on every run from the `M2`-window slot price
    ratios (`r_i = p_i/M2`): charge reference ratio `r_c` is the fixed 20th
    percentile (`ECON_CHARGE_QUANTILE = 0.20`), and discharge ratio is
    `r_s = r_c/eta_rt + (wear*1000)/M2` (per-MWh scale so ratios are unit-free),
    converted via `round(100*tanh(r - 1))` clamped to `[-95, 95]`. Efficiency
    `eta_rt` comes from `PlannerInput.round_trip_eff` (`round_trip_eff` host
    setting, clamped `0.3..=1.0`) and wear from `PlannerInput.wear_eur_per_kwh`
    (`wear_eur_per_kwh` battery wear cost setting, EUR/kWh, default `0.013`) —
    so **modifying the existing battery wear cost setting directly shifts the
    calculated discharge thresholds (`S1`/`S2`), leaving `C2` unchanged**.
    Completely offline (no network or tokens); falls back to manual `c1..s2`
    settings if reference mean `M2 <= 0` or fewer than 10 horizon prices.
  - `"settings"`: manual `c1/c2/s1/s2` numbers (unchanged).
  Still twelve advanced settings total (`debug_logging` also logs the `local_econ`
  parameters used via `thresholds_source_desc`).
  - Honest offline validation recorded in `docs/VENDOR_PLANS.md` §2.14.1: on
    the 1,105-slot FI stock trace, fixed `0/5` (`0.8271` acc / k `0.6218`) and
    fixed `-8/-8/-3/10` (`0.8416` / `0.6632`) beat `local_econ` variants for
    *mimicking* server actions, and 1st-half parameter selection did not beat
    `0/5` out-of-sample; on a 22-day continuous SE4 bill simulation
    (terminal-energy-adjusted), `local_econ`-style break-even thresholds
    lowered electricity-only bill (`~3.69 EUR/d` vs `3.80` for `0/5` and `3.98`
    for `pendulum`) at higher cycling throughput (`~15–18` vs `~12.8 kWh/d`),
    which is why `local_econ` is an opt-in choice rather than a changed default.

## v0.40.3 — 2026-12-31

Patch release: fix unintended battery export to the grid during house-covering
discharge slots from `api::Planner` planners (`pendulum` and `Vendor`) when
`policy.optimizer.sell_from_battery` is `true`.

- **Root cause:** `policy.rs` only runs its measured-house-load following +
  zero-grid-export feedback (`follow_house` + `zero_aim_range`) on a planned
  `Discharge` slot when `covers_house` is true, which with `sell_from_battery`
  `true` requires `PlanSlot.sell_w == Some(0)`. The plugin planner API type
  `lce_planner_api::PlanSlot` had no `sell_w` field and `planners::from_api_plan`
  hardcoded `sell_w: None`, so every `pendulum` discharge ran as fixed planned
  setpoint power with no load following and no grid-zero feedback, exporting
  surplus battery power above real house load to the grid.
- **Fix:**
  - Added optional `sell_w: Option<f64>` (`#[serde(default)]`) to
    `lce_planner_api::PlanSlot` and mapped it in `planners::to_api_plan` and
    `planners::from_api_plan` (previously hardcoded `None`). Semantics match
    built-in `dp.rs`: `Some(0.0)` = house-covering, `Some(w > 0)` = intentional
    grid sale, `None` = legacy unmarked behavior.
  - Added host `PendulumAdapter` wrapping `pendulum-planner` that fills
    `sell_w` from `pendulum`'s own optimal-path per-slot grid `export_wh`
    (divided by slot hours, with the same `50 W` sale deadband as `dp.rs`), and
    replicates `lce::annotate` balancing fields. All other plan fields are
    identical to upstream `PendulumPlanner` (covered by test).
  - `Vendor` marks every `Discharge` slot `sell_w = Some(0.0)` because stock
    `M3P3` (`fullEffortLoadWithoutSell`) follows load and never sells to grid.
  - `Simple` marks slots with the `dp.rs` `beyond > 50 W` formula; `Phone`
    keeps `sell_w: None` (unchanged pre-existing schedule semantics).
  - `sell_from_battery: true` itself is left unchanged on live configs:
    genuine planned sales from `pendulum` (`export_w > 50 W`) still export as
    planned, while house-covering slots no longer spill to grid.
- **Verification on own battery (SE4, 2026-12-31 morning):** reconstructed the
  exact `PlannerInput` at `08:45/09:00/09:15/09:30 UTC` (slot counts `249/248/
  247/246` match `writes.log` exactly; setpoints `-552/-496/-505` W match
  logged writes) and executed `pendulum-planner 0.1.1`: every morning
  discharge slot had internal `export_wh == 0` (`any export > 1 Wh = 0` across
  2 h and all capacity/bleed variants), proving `pendulum` planned house-
  covering discharge while live battery exported `~0.21 kWh` to grid in that
  window purely due to the missing `sell_w` marker. Live config `sell_from_battery`
  and planner `pendulum` are untouched by `install.sh` updates.

## v0.40.2 — 2026-12-31

Patch release: persist server `C1..S2` price templates to disk and feed them
to `Vendor` via an offline local cache bridge (plus planner debug logging),
and ship the `psyche`-verified `M3P3` discharge gating, policy flag defaults
and local 7-day load power forecast changes already on `main`.


- **Server `C1..S2` price-template persistence, offline `Vendor` cached-template
  bridge and opt-in planner debug logging:**
  - `vendor_cloud` (when `vendor_cloud.enabled` is on; device token only, no
    user OAuth login) now refreshes `/bmt/get-default-price-percent/` every
    15 minutes on a background worker in addition to on-demand probes, instead
    of keeping the result only in RAM until a `get_prices_setting` probe. Every
    fresh, validated fetch updates the shared cache, atomically writes
    `vendor_cloud_price_template.json` (`{"fetched_at", "template"}`) to the
    config/local-cache directory and appends to
    `vendor_cloud_price_template_history.jsonl` (size-rotated). Empty/invalid
    responses never overwrite a valid cache. Emits a `debug` event per refresh
    and an `info` event on first fetch and whenever template thresholds change.
  - Three new `Vendor` advanced settings (twelve advanced settings total):
    `threshold_source` (`Choice`, default `"cached_template"` — reads only that
    local JSON file and uses server `c1/c2/s1/s2`, falling back to the
    `c1..s2` number settings if missing/corrupt; `"settings"` forces pure manual
    settings), `template_kind` (`Choice`, default `"main"`; `"non_pv"` selects
    the `sub_template` `type == "Non-PV"` entry with main fallback, mirroring
    stock `ImportPricesTemplate`'s two template types), and `debug_logging`
    (`Bool`, default `false` — logs one `debug` event-log line in category
    `vendor` plus one stderr line per planner run with `C1/C2/S1/S2` and source
    + cache age, `M1`/`M2` and split time, reserve values, `pf` hours and
    intent). `Vendor` itself still performs zero network I/O and never reads
    tokens. See `docs/VENDOR_PLANS.md` §2.14.
  - New dated sample from our own SE4 unit's live device-token template fetch on
    2026-12-31: main and `Non-PV` both `-30/-30/0/-25/-25` (`smart/plenty/emerg`
    `76/98/15` main, `81/98/15` `Non-PV`). `prices::local_cache_dir` helper added.
- **`Vendor` planner: `psyche`-verified `M3` policy dispatch, local 7-day
  `power_forecast` allowance budget and stock-default policy flags** (prompted
  by follow-up data and analysis from a Finnish correspondent; independently
  re-verified in 2.36.8 ELF via disassembly and Unicorn execution):
  - Stock `psyche` (`map[limp.Limp]psyche.HandlerLimp`, `HandlerLimp` functions
    executed in Unicorn) shows that among `Mode=3` policies **only `M3P3`**
    (`Limp.policy` raw byte `2`, `fullEffortLoadWithoutSell`) discharges the
    battery to follow house load on a non-backup house (`ensureLoadPower == 0`);
    `M3P1`/`M3P2` and other `M3` policies output `0 W` battery there (they cover
    backup-port `ensureLoadPower`). `build_vendor_plan` now maps `M3` to
    `Intent::Discharge` only when post-`ensure*` `pt.limp.policy == 2` and to
    `Idle` otherwise (previously all `M3` discharged).
  - Stock `product.Features.BuiltInPv()` (`0x54d5b0`) is `false` only for models
    `PS1-BAK10-HS10` and `VB1-BAK5-HS10` (`true` on Power Core `PC1`/`PC3`), and
    `Rule3`/`ensureM3P3` require `has_additional_load` for `M3P3`. `Vendor` now
    passes `has_additional_load = true` and `has_built_in_pv = true` defaults
    into `FactorInputs` (previously both hardcoded `false`, which prevented
    `M3P3` from ever being emitted). `product.Features.BmtMcu()` (`0x54d3b4`)
    is true only for model `HP5000` (false on `PC1`/`PC3`).
  - Local `power_forecast` (`DisChargePower[24]`) for `Allowance` discharge
    budgets is computed from `PlannerInput.history` as the mean house load per
    local hour-of-day over the previous 7 complete local days (verified against
    the FI correspondent's stored `power_forecast` with 13.18 W mean abs error
    vs external meters; `DiscountCoefficient = 0.85`), used only when all 7
    prior local days are present in every hour bucket and falling back to
    stock's exact `100 W` fallback otherwise.
  - Three new advanced planner settings (all `Bool`): `has_additional_load`
    (default `true`), `has_built_in_pv` (default `true`), `local_power_forecast`
    (default `true`) — nine advanced settings before the threshold-source
    additions above (twelve total in this release). Setting
    `has_built_in_pv=false` and `local_power_forecast=false` (with
    `has_additional_load=true`) reproduces pre-change `M3` discharge behavior.
  - Measured on the FI stock trace (1,105 slots): current defaults with causal
    `input.history` raise overall accuracy `0.8109 → 0.8271` and κ `0.6103 →
    0.6218` and cut false discharges `102 → 64` (firmware `2.36.8` segment acc
    `0.7368 → 0.8026`, false discharges `39 → 8`), at the cost of lower discharge
    recall (true-discharge hits `170 → 150` overall and lower on 2.36.8; full-7-day-`pf`
    run gives `0.8489` / κ `0.6503` with discharge hits `170 → 137` and false
    discharges `102 → 26`). On Dec 5
    SE4 counterfactual grid vs a `psyche`-physical reference with true
    `Relative` and matched settings, agreement improves `89.97% → 91.98%` and
    reaches `100.00%` at identical local `M` and `pf`. Honest trade-offs and
    provenance documented in `docs/VENDOR_PLANS.md` §2.10.1 and §2.11.
- **Price template source documented + FI block golden test:**
  - ELF `ImportPricesTemplate` and `bhsdk.GetPricesTemplate` show `C1..S2` come
    from `/bmt/get-default-price-percent` (`{HomeID, DeviceID, IsMaster}` →
    `PricesTemplate` + `SubTemplates[]`): `TemplateType` is `"Default"` from
    main template when `mppt.IsActive()`, else a `SubTemplates` entry with
    `Type == "Non-PV"`; `TemplateUpdateAt` is local battery import time.
  - FI Dec 10 `prices_data_v6` verified `k = 52` (`13:00`) `tanh` split with
    `M2 = mean(A[52:])` exact; FI `buy_addi_cond_timeblocks_v2` 15 blocks
    (148 charge / 34 discharge / 10 skipped) match `TimeBlockers::update`
    at `C2/S1 = 35/40` **15/15 exact** — added derived golden test
    `real_fi_192_slot_blocks_match_timeblockers_update` in `allowance.rs`.

## v0.40.1 — 2026-12-30

Patch release: `Vendor` planner local spot-price and reference-mean fixes,
advanced template and opt-in stock `SegmentBuffer` reserve-hysteresis
settings, and on-battery planner protocol documentation corrections with
real-data golden tests.

- **On-battery planner documentation corrections and real-data golden tests (no
  runtime behavior change):**
  Corrected E2E `0x1A`/`0x1B` and cluster `0x91`/`0x92` payload layouts and field
  names (`ReserveAiScheduledReq` / `ReadReserveAiScheduledRsp` via `bmtp/encoding`,
  4-byte header + `sdl` slot bytes), showing that `0x1A` writes the same
  `st_reserve_scheduled_ai_v2` AI schedule table as `themis` `"reserve"` (`a`) and
  `0x91` pushes rather than a separate override store; documented slot semantics
  (`0` = valid target hold, `-128` = fall through to `linpricetrack`, clock-indexed
  from local midnight, 24 h per-hour freshness with zero `UpdateAt` not rejected),
  `SettingStatus` template-overwrite gating, and `st_price_track` `Template` vs
  `Original` vs `Filtered` (`GetPeakShavingC` = `Original.Emergency` when peak
  shaving is off). Fixed a cross-DB LevelDB key-name collision in earlier snapshot
  notes. Added self-contained golden unit tests from an independent correspondent's
  real stock LevelDB and app log (`tredjepartsväxelriktare, SE4, firmware 2.35.7`
  plus older pre-2.34.15 log variants) verifying 192-slot `TimeBlockers::update`
  blocks, all 40 energy-duration budget variants (4,429 log lines) and rule scores /
  winners / tie-break counts (16,352 score rows) in `allowance.rs` and `linrules.rs`,
  plus a `vendor_prices.rs` golden test pinning Dec 5 `Relative` to the `14:45` (`k = 59`)
  `M1`/`M2` split (so `Relative` segment splits are not assumed fixed at 13:30).
  Also documents derived-only Window B cross-check metrics on `tredjepartsväxelriktare, SE4`
  (firmware `2.36.8` and `2.37.3` respectively, no personal name) and standardizes
  correspondent attribution strings to `"tredjepartsväxelriktare, SE4"`. Also records
  offline current-action ablations of shipped `Vendor` vs stock-like `linpricetrack`
  on SE4 inputs (engine inputs exact; pre-fix local substitutions changed ~13–18% of
  current action classes and missed ~18–33% of reference discharge slots) and notes
  negative spot prices being filtered by `Vendor` cache handling (fixed below).
- **`Vendor` planner local input fixes and advanced template settings:**
  - `build_vendor_plan` now keeps zero and negative spot prices (previously
    `p > 0.0` dropped them to host fallback), converts host `PlannerInput.prices`
    import prices from `EUR/kWh` to the per-MWh scale of cached spot (`×1000`)
    so partial-spot host fallback no longer mixes per-kWh values into per-MWh
    `tanh`/`M` (a 1000× scale mismatch), and computes `M1`/`M2` from complete
    pure-spot windows (`vendor_prices::complete_window_mean`) before falling
    back to mixed `combined` so tariff-inclusive host prices do not skew `M`.
  - `prices::refresh_keep` fetches yesterday's public Nordpool day once into
    the per-day cache when not already cached (zero extra requests once cached;
    best-effort failure handling), preventing fresh-install/cache-gap `M1`
    fallback to today's mean (which alone flipped 61.5% of counterfactual
    current actions on narrow `-18/-16` bands).
  - Adds six advanced settings (`c1`, `c2`, `s1`, `s2` default `0/0/5/5`,
    `smart_reserve` default `76`, `reserve_hysteresis` default `false`; all
    default values unchanged from previous behavior): slots above/below
    `s1`/`c2` feed `TimeBlockers` and rule flags, `s1` feeds
    `soc_additional_condition`'s peak window, and `smart_reserve` feeds
    reserve-kind tiers and surplus conditions. Re-running the Dec 5 4,416-state
    counterfactual grid with measured `C1/C2/S1/S2` and matching
    `smart_reserve`/reserve floor raises current-action agreement with the
    stock-input `linpricetrack` reference from 81.7% / 87.3% to **92.0% / 92.4%**,
    with missed reference discharges (discharge → hold) dropping from 33.3% /
    17.6% to **0%** and zero hold → discharge false triggers. Moving only the
    `M` split from fixed `13:30` (`k = 54`) to Dec 5's true server `k = 59`
    (`14:45`) raises both templates to **100.00% (4,416/4,416)** — the entire
    remaining ~8% was server cached-plan generation timing (`k` = first slot
    at/after server plan generation, linked to when next-day prices reached the
    vendor server), not local reserve/budget inputs.
  - `reserve_hysteresis` (`Bool`, off by default) enables an exact port of stock
    `SegmentBuffer` reserve hysteresis (`initReserveBuffers` `0x7d0220` +
    `FindCurrentBuffer` `0x7bbfd8` + `ReserveKind` `0x7d2410` cache semantics)
    and exact `CalcOriginalSoc` (`0x55fca0`) `Original` threshold derivation
    (`Original.Smart = min(calcOriginalSoc(srt), 98)`, `Original.Emergency =
    max(calcOriginalSoc(ert), 10)`, low `10/5`, `Fully` 100), also using
    `Original.Emergency` as `GetPeakShavingC` and `Original.Smart` in surplus
    conditions. In this mode `smart_reserve` is raw `srt` (`25` → `27`) and
    driver reserve floor is raw `ert` (`10` → `12`). Live comparer state
    persists idempotently per tick in `state_dir`. Verified 8,472/8,472 exact
    against real 2.36.8 ELF `ReserveKind` calls in unit tests (plus 14,628
    offline vectors = 23,100 total, 0 mismatches). On rolling Dec 5 trajectories
    against a `SegmentBuffer` reference at matched `k`, buffered `Vendor`
    matches 864/864 ticks. `Vendor` remains scoped to AI-mode `linpricetrack`
    (`linscheduled` phone-app / `0x1A` schedule blocks intentionally not
    implemented). Details and caveats in `docs/VENDOR_PLANS.md` §2.10.
- **Deterministic planner tests across timezones (no runtime change):**
  phone/vendor planner tests are timezone-independent and serialized on global
  local spot-cache state.

## v0.40.0 — 2026-12-30

Minor release: new local **Phone** and **Vendor** planners, opt-in external AC
solar in planning, and broader vendor MQTT schedule parity.

- **New `Phone` planner — local, login-free emulation of the phone app's default
  plan** (`app/src/phone_planner.rs`, planner id `phone`, label **Phone**).
  Computed entirely from our own Nordpool spot-price cache (with host-price
  fallback for unpublished quarters) plus local clock and battery state — never
  contacts vendor servers, reads tokens or uses cloud plan files. Adds a
  **Daily throughput** slider (3–25 kWh/day, default 25 kWh/day = unscaled phone
  behavior; lower values scale charge/discharge power and simulated SoC
  linearly) and an opt-in **Sleep inverters in quiet slots** setting (default
  off; also requires global Sleep). Bounded numeric planner settings now render
  as sliders with a live readout. Formula, caveats and reference-vector
  validation (192/192 slots exact) are documented in `docs/VENDOR_PLANS.md`.
- **New `Vendor` planner — local approximation of the stock on-battery
  price-tracking planner** (`app/src/vendor_planner.rs`, planner id `vendor`,
  label **Vendor**). Translates stock `linpricetrack` (`linrules` scoring),
  ranked `buyadditioncond` allowance engine, relative-price template segments
  and `linscheduled` SoC hysteresis, plus local power/reserve calibration, using
  only local spot prices (with host-price fallback), clock, SoC, battery limits
  and host load/PV forecasts. Never contacts vendor servers or reads vendor
  tokens/cloud plans. Rule and allowance engines were machine-verified against
  stock `bmt-go` 2.36.8 ELF (core logic verified unchanged in 2.37.3); power
  levels, low-battery reserve tiers and runtime inputs are documented local
  approximations. `Vendor` is an explicit opt-in choice — `greedy` stays the
  fresh-install default and existing planner selections are kept.
- **Retired the cloud-table `Emaldo cloud` planner and UAC account login:**
  legacy `planner = "emaldo"` now aliases to `phone`. Removed
  `vendor_cloud/uac.rs`, `POST /api/v1/emaldo/connect`, the "link an Emaldo
  account" UI and the `plan_fetch` UAC polling loop; `vendor_cloud.plan_fetch`
  and `plan_refresh_secs` remain only as legacy no-op config fields so existing
  config files still parse. Passive vendor plan/directive capture continues for
  inspection and diagnostics only (never executed by a planner). The **Emaldo
  servers** switch still runs on the device token alone and stays off by default.
- **Opt-in external AC solar in shared planner inputs (PR #82, plus review follow-ups):**
  display-only external solar remains separate by default; optional `net`/`gross`
  meter modes (`external_pv.planning`) feed corrected load and total PV into load/PV
  forecasts, history replay and planner `PlannerInput` across built-in planners,
  preview and backtest. Supports SunSpec (`huawei` added), Growatt and up to 8 distinct
  Modbus TCP sources (`external_pv.additional`) with host/port/unit normalization,
  connected-peer alias checks, strict MBAP/byte-count/unit-ID response checks, combined
  AC limit and metering-topology confirmation, overlap/derived-load/negative-demand
  guards, per-topology `learning_epoch` persisted in config, and offline staging of SMA
  CSV3 / FusionSolar JSON exports via `scripts/ac_history.py`. Review follow-ups:
  `cargo fmt` and `clippy -D warnings` clean; legacy and rejected rows are preserved
  (never silently dropped) by replay/plugin history; `offline_only` staged rows replay
  offline without entering live learning; feature-off paths use the exact stock
  `history::load` / `build` / `build_with` / `learn` paths without extra metadata JSON
  parsing; `compute_plan` honors caller-supplied `None` forecast/calibration instead of
  implicitly loading from `ctx.history_dir`; display-only mode accepts signed standby
  power (e.g. Huawei negative night draw) while planning mode rejects negatives;
  tests touching global AC state are serialized with state cleanup so default parallel
  `cargo test` and `--no-default-features` suites pass deterministically. Added end-to-end
  CLI Python tests (including `dataItems: null` gap handling and refusing overwrite).
- **`Vendor` planner reference-mean alignment fix (surfaced by PR #82 replay tests):**
  `build_vendor_plan` built its `combined` price series stepping from unaligned
  `input.now`, while `local_reference_mean` looked up exact quarter timestamps on the
  local-midnight/13:30 lattice. On any tick where `now` was not an exact 900 s multiple
  (almost all live ticks), `local_reference_mean` found zero matching entries and the
  `Vendor` planner failed with `Vendor: no prices available for reference mean` and
  fell back to greedy. `combined` now steps on the `m_today` lattice; regression test
  covers sub-quarter offsets of `input.now` with host-only prices.
- **Documentation links (PR #83, plus more):** fixed broken internal links in
  `docs/ACCESS.md` (now points to `app/OPERATIONS.md`), `docs/DRIVER_OPERATION.md`
  (cloud/grid-rewards anchor and doze-mechanics anchor) and `docs/takeover/INSTALL.md`;
  linked `docs/VENDOR_PLANS.md` and `docs/EXTERNAL_AC_PLANNING.md` from
  `docs/README.md` and `docs/index.html`.

- **Passive `0x1A` plan recording (`record_override_plan`): 96-slot time wrap fixed**
  (`app/src/vendor_cloud/plan.rs`). Verified in stock `bmt-go` 2.36.8
  `ReserveScheduledAiData.parseScheduledBmtpData` (`0x56a8a4`) and `GetByTime`
  (`0x569fd4`): `SchedulesData` maps directly into `HoursData[i]` by clock
  hour (no import-time rotation), and hours with non-`0x80` bytes are stamped
  `UpdateAt = time.Now()` and expire after **24 h** (`time.Since > 86400 s`
  resets them to `0x80`). Clock slots before the current quarter therefore run
  **tomorrow**, inside the 24 h window — which `lce`'s live `set_override` /
  `override_slots` path already did correctly. The passive recorder had
  stamped 96-slot tables at `local_midnight` unrotated, placing those
  tomorrow-morning slots in the past in the saved snapshot; it now rotates
  96-slot tables by the current local quarter slot with
  `start_time` aligned to that quarter (192-slot recording left unchanged).
  Documented that `0x80` normalizes to `0` only inside the full-plan
  `VendorPlan` snapshot format (live `set_override` keeps raw `0x80` bytes and
  policy treats them as no-override, distinct from `0x00` idle).

- **Vendor MQTT schedule parity (Phase 1) — watch enabled with Emaldo switch, actuation still strictly opt-in:**
  - `apply_emaldo_switch(true)` (the **Emaldo servers** Enable button / `POST /api/v1/emaldo/enable`) now also sets `vendor_cloud.mqtt_watch = true`, opening the module's `iot/<id>/down/cmd` MQTT session. Enabling never turns on `vendor_cloud.commands.control` or `gridrewards.allow_fast_fcr` — both stay at their existing values (default `false`). Plan/override capture remains passive.
  - Verified against `bmt-go` 2.36.8 disassembly (`internal/mqtt/handler.CmdDomain.Register` @ `0x84468c`): stock registers exactly four verbs on `iot/<id>/down/cmd` — `set_fcr_schedule`, `set_complex_fcr_schedule`, `set_mfrr_schedule`, and **`set_mfrr_eam_schedule`** (`del_fcr_tasks` is a `cloudr`/local route, not a stock `down/cmd` verb). `lce` now handles all four stock verbs plus `del_fcr_tasks` (kept for existing controllers/E2E) and the `set_fcr_complex_schedule` alias.
  - **Stock-shaped MQTT ACKs:** handled vendor schedule verbs receive a QoS 1 reply on both stock's fallback `iot/<id>/up/resp` and per-verb `iot/<id>/up/resp/<verb>` with body `{"cmd":"<verb>","code":<int>,"result":{"bmt_id":"<id>","task_ids":[...]}}` (`model.CmdAck` / `model.FcrScheduleResult` layout verified at `0x1d25b98` / `0x1d02534`; dual-published because stock normally replies to an MQTT v5 `Response Topic` property and falls back to bare `iot/<id>/up/resp`, while our MQTT 3.1.1 session cannot read v5 Response Topic properties). Success uses `code: 0` and the affected task IDs; rejections and `control`-off ignores use stock `GetCodeByError` codes (`1..19`, verified from the 19 error globals at `0x1e671c0..`) where the error category matches and stock's unmapped fallback `65535` otherwise, with `code: 65535` specifically when `commands.control` is off so the cloud never mistakes an unexecuted command for success.
  - **EAM schedule (`set_mfrr_eam_schedule`):** parses the exact `model.MfrrEamScheduleTask` tags (`id`, `kind`, `activation_type`, `start_time`, `end_time`, `max_power`, `force`, `dry_run`, `ramp_up_duration_sec`, `ramp_down_duration_sec`, …; no `minutes`/`soc_preparation`). Verified firmware mapping: `kind` 11 = mFRR Up / 12 = mFRR Down, `activation` = `start_time`, `end` = `end_time` (positive duration required), `activation_type` is metadata-only (direction comes from `kind`), and `dry_run` sets `Task.dry_run`.
  - **`Task.dry_run` now actually prevents actuation:** `gridrewards/engine.rs` previously never checked `Task.dry_run` (so dry-run mFRR tasks would still emit directives). Dry-run tasks now compute status/journaling only, emit **no** policy directive and write **no** settlement/uplink payout records.
  - **Lifecycle parity (`gridrewards/commands.rs`):**
    - `kind = 0` (`FcrKind::Off`) on `set_fcr_schedule`, `set_mfrr_schedule`, `set_mfrr_eam_schedule` cancels the task with `id` via `TaskStore::cancel` before power/duration checks (matching stock `(*ctrl).abort(ID)` on `Kind == 0`); an empty/missing `id` is an explicit error and never cancels other tasks. Local prequalification runs are untouched.
    - `del_fcr_tasks` and cancel helpers also accept `task_ids: [...]` (alongside `id` and `params`).
    - `force = true` replaces an existing same-id task and aborts other overlapping unfinished tasks in one atomic persist (mirroring stock's delete-conflicting-before-insert behaviour); `force = false` keeps the existing duplicate-id and overlap rejection.
    - `bidding_capacity` does not override `max_power` (verified: stock sets `Task.MaxPower` / `SetCmScheduleParams.ReservedPower` from `maxPower`/`max_power` and stores `BiddingCapacity` separately); `activation_type` does not change direction (`kind` does). Positive power `1..=MAX_BATTERY_POWER_W` is enforced everywhere.
    - **Prequalification waveforms are never silently mis-run:** non-zero `testCase` / `test_case` (stock FCR synthetic step/sine/LER profiles and mFRR PQ cases 5/6 per `newFCRGridProvider` `0x619d4c` and `FcrTestCase.ISMFRRPQ` `0x50bb14`) is **explicitly rejected** (`unsupported vendor testCase N`, MQTT `code: 6` "not supported") rather than running a constant-power block. `pqFrequency` only sets CSV logging cadence and does not affect power.
  - Added `set_mfrr_eam_schedule` (and the `set_fcr_complex_schedule` alias) to `server_decision` (`Decision::Dispatch` behind `commands.control`), so E2E `cloudr` `set_mfrr_eam_schedule` routes through the same command funnel too.
  - **Remaining differences / gates (documented in `docs/GRID_REWARDS.md` §3.1, §7.4 and `docs/MQTT_CHANNEL.md`):** `commands.control` (default `false`) and `gridrewards.allow_fast_fcr` (default `false` for fast FCR) remain opt-in; `lce` drives FCR from userspace over Modbus (`policy::Engine`) rather than stock's Bmtp `0x0016` MCU offload; Emaldo's high-frequency FCR log upload used for payout settlement is not implemented in `lce`; live Bixia/Emaldo schedule dispatch on an active contract has not yet been observed.

## v0.39.2 — 2026-12-29

- **Settings checkbox for connecting to Emaldo (off by default)**: `Base
  information → Integrations → Emaldo cloud` now has a plain `Connect to
  Emaldo's servers` checkbox bound to `vendor_cloud.enabled`. It defaults to
  off (`VendorCloudConfig::default().enabled == false`, `#[serde(default)]` on
  `Config::vendor_cloud`), and while off every vendor-cloud subsystem — E2E
  relay, REST/metrics/plan fetch and MQTT `down/cmd` watch — stays idle and
  sends nothing to Emaldo. Toggling and pressing **Save settings** sends only
  the `vendor_cloud.enabled` dotted patch and updates the Emaldo tab state.

- **Emaldo servers / Grid rewards switch works on the device token alone — no
  account login required** (`app/src/web.rs`, `app/src/web/{index.html,app.js}`,
  `app/src/vendor_cloud/mod.rs`). The E2E relay, MQTT passive watch, metrics
  uplink (`submit-v2`), telemetry snapshot (`submit-sync-24h`) and passive plan
  capture all already authenticate with the module's `cloud_token` from
  `/root/config.toml` (`gm=2`). Previously the UI switch, `POST
  /api/v1/emaldo/enable` and the config-API gate refused to enable
  `vendor_cloud.enabled` until a UAC email/password sign-in had stored a
  refresh token, and forced `plan_fetch = true` with it. Now **Enable** (and
  enabling via the config API) works as soon as `load_identity` finds a device
  `cloud_token`/`home_id` (or a UAC account is linked), turns on
  `vendor_cloud.enabled` and `metrics`, and sets `plan_fetch` only when a UAC
  account is linked (`uac::has_credentials` is also checked in the REST loop so
  a hand-set `plan_fetch: true` without credentials never spams refresh
  errors). Daily planning stays on the selected planner (`pendulum`), which
  already uses `lce`'s own price data. Account sign-in moves into an optional
  collapsible "link an Emaldo account" section (`POST /api/v1/emaldo/connect`)
  that only adds the UAC `get-charging-discharging-plans-v2-minute` pull
  (`uac:plan`), with the separate-account warning kept (one active app session
  per account). `GET /api/v1/emaldo` also reports `device_ready`.
- **Docs:** added `docs/ISSUES.md` #14 on obtaining Emaldo's plan without user
  login and the field reports that the battery behaves differently from the
  phone app's plan, with the live-verified `gm=2` vs `gm=6` endpoint matrix and
  `iot_config` staleness caveat. Corrected `get-electricity-price-percents-v2`
  availability notes (works on `gm=2` with `page`/`page_size`, returns
  `price_gap`) and recorded the gateway 2.36.8 vs 2.37.3 `bhsdk`/`cloudr` diff.

## v0.39.1 — 2026-12-29

- **Emaldo cloud: handle and answer CloudConn ASCII magic directives on E2E**
  (`app/src/vendor_cloud/`). Frames from `A0="SERVER"` whose `METHOD` is a
  string (`get_prices_setting`, `set_reserve_setting`, …) instead of a 2-byte
  `[type, mode]` opcode previously fell into `Rx::Other`: only hex-logged to
  `vendor_cloud_directives.jsonl`, never ACKed (so the backend/relay sent each
  one 3 times, 1 s apart), never run through plan capture and never answered.
  They now classify as `Rx::ServerPush` and are decrypted and parsed as JSON
  (or msgpack), logged to `vendor_cloud_server.jsonl`, checked by the plan
  recorders (`record_plan_payload` / `record_reserve_settings`, which also
  looks for `sd` inside wrappers) and transport-ACKed. `get_prices_setting`
  gets one stock-shaped response frame (`STATUS=0`, echoed msgid/method, JSON
  body) carrying the 13 price-template fields plus `update_at` (reported `0`
  rather than `now` so a timestamp-comparing backend does not skip updates).
- **Price-data fetch on `get_prices_setting`** (opt-in `vendor_cloud`, off the
  E2E thread, at most once per 5 min): pulls read-only device-plane endpoints
  with the module `cloud_token` (`get-electricity-price-percents`,
  `get-elec-prices`, `get-global-config`, `is-support-price-tracking` and the
  price template) and writes full responses/errors to
  `vendor_cloud_price_data.jsonl`. MQTT `down/cmd` handling also parses msgpack
  payloads (previously UTF-8 JSON only). REST allowlist extended accordingly
  with read-only price/config endpoints only.
- **Passive `0x1A` plan capture**: `record_override_plan` no longer drops
  tables solely because byte 2 (`range_override`) is `0`. The app sends byte 2
  `= 0` ("AI range") on real 96/192-slot tables with non-`0x80` slots, which
  `override_write_args` already applied while the plan recorder skipped them.
  All-`0x80` tables, non-96/192 counts and truncated tables are still skipped.

## v0.39.0 — 2026-12-28

- **DP counts inverter standby draw once** (PR #73 by @martinlykkeolesen).
  When measured housekeeping bleed is available, the DP costs rest slots at
  that measured draw instead of adding `idle_cost_w` on top of the pack
  drain. Measured bleed is used only once the estimate has settled (15 min);
  until then the `idle_cost_w` micro-discharge hurdle still applies, and the
  two states are tracked in telemetry and the plan cache key.
- **Tariff spot markups for import and export are editable in Settings**
  (PR #74 by @claesico, with post-review fixes). Country presets, custom
  positive or negative spot shares and negative export fees save through the
  real dotted-key config patch; Solar/EV saves neither fail on nor overwrite
  hidden tariff fields; save status only reports success when the saves
  succeeded. Blank, non-finite and out-of-range tariff numbers are refused by
  both the form and the server, price calculations stay finite, and percent ↔
  fraction conversions no longer create rounding-only patches.
- **A power-off report from the MCU no longer kills the driver silently**
  (PR #80). The vendor's `mcu_driver.ko` sends SIGPWR to every process holding
  `/dev/mcu1` open when the MCU reports a power-off, and the driver holds that
  node for the inverter switches. It now logs the reason, writes the event log
  to flash and exits with status 75; systemd zeroes the setpoint and restarts
  it, as before.
- **Bmtp is refused on `/dev/mcu1`** (PR #80). The kernel module sends every
  write there as a LoRa packet, so `probe mcu`, `probe mcu-reset`,
  `--mcu-send` and `mcu_protocol` could never reach the MCU and transmitted
  instead. The probes now say so (use `--mcu-port /dev/ttymxc2`). With
  `mcu_protocol` on, the driver logs it once and carries on as if it were off,
  and keeps `/dev/mcu1` open so the inverter switches still work.
- **Emaldo cloud: battery, house load and car no longer run backwards in the
  phone app** (PR #76 by @pylenius). Live power now uses the vendor's signs
  (battery discharge, solar and grid import positive; loads and the car
  negative) and carries the `dual_power` field. In the 5-minute statistics,
  battery charge and discharge were swapped. Checked against a real unit's
  frames and uploads.
- **Emaldo cloud: no statistics before the first battery reading**, so a
  restart no longer puts a 0 % state of charge into the app's chart (PR #76).
- **Emaldo cloud: the phone app shows the battery level again.** In AI mode the
  app draws the battery tile only after `get_custom_schedulemode` (`0x46`) has
  been answered, and the driver never answered it (PR #76).
- **Stopping the driver no longer cuts the zeroing short** (PR #79).
  `TimeoutStopSec` and `TimeoutStartSec` in `lce-driver.service` go from
  15/90 to 120 s each — the same `lce --zero-setpoint` runs as `ExecStopPost`
  and `ExecStartPre`, and it needs about 21 s for three awake inverters and
  71 s while they sleep, so systemd killed it before the last inverter was
  zeroed (and a start could fail the same way). The updater now waits 360 s
  instead of 180 s before it restores the previous version, to leave room
  for this.
- Docs: the MCU link, the e-ink modes and the CH9344 RS485 note corrected from
  Emaldo's GPL source release (PR #80).

## v0.38.0 — 2026-12-28

- **Pendulum planner ships in every release binary** (default Cargo feature,
  `planner = "pendulum"`, label **Pendulum (DP + sleep)**). Pinned to the
  audited crates.io archive `pendulum-planner = "=0.1.1"` (checksum in
  `Cargo.lock`, `--locked` in CI/`deploy.sh`); custom builds can omit it with
  `--no-default-features`. Including it does not select it: `greedy` stays the
  default and an existing planner choice (e.g. **Optimal**) is kept. Added by
  @martinlykkeolesen in PR #75; its host-contract fixes (forced-idle/schedule
  slots, fixed balancing blocks, sleep runs/PV guard, bounded memory) are
  covered by its own tests plus a CI preview smoke test
  (`scripts/pendulum_smoke.sh`).
- **External planners are contained** (this release): one planner run at a
  time inside the driver (policy waits, concurrent web previews get HTTP 409
  `busy` and the Plan page retries while still selected — no stacked solver CPU
  on the i.MX6), and a panicking planner falls back to greedy instead of
  killing the policy thread. Unit tests cover panic fallback, single-flight
  execution, the 409 path and preview retry behaviour
  (`tests/plan-preview.test.cjs`).
- **Plugins and sidecars now receive the configured `pv_routing`**
  (`policy.optimizer.pv_routing`) instead of a hard-coded `false`, so a
  planner's `SelfUse` model matches what `follow_house` executes. Sale/house
  marking was deliberately **not** guessed from power magnitude: unmarked
  plugin discharges keep `power_w` with selling on, as documented. By
  @martinlykkeolesen in PR #72 (sale marking moves to explicit planner-side
  marks in a later `lce-planner-api` change).

## v0.37.4 — 2026-12-27

- **Vendor MQTT push observer (opt-in `driver.vendor_cloud.mqtt_watch`)**:
  the driver now holds the module's native MQTT session — EMQX access token
  from `/bmt/access/auth` (dp plane) fetched with the module's own
  `cloud_token`, no user login; broker discovered via the `ems.emaldo.com`
  middle layer — and captures every cloud push on `iot/<id>/down/cmd` into
  `vendor_cloud_directives.jsonl`. Grid-rewards FCR/mFRR schedule verbs
  arriving there are routed into the gridrewards funnel (behind
  `commands.control`, like the E2E verbs); AI-schedule pushes
  (`set_reserve_setting` carrying the `sd` slot table, 24 × SlicePerHour
  int8 anchored at local midnight) and app-plane plan payloads are recorded
  as the "Emaldo cloud" planner's plan; `get_prices_setting` requests are
  answered stock-style (13-field price-template reply, template fetched
  device-authenticated from `get-default-price-percent`). The ~1 h access
  token refreshes ahead of expiry. Channel protocol:
  `docs/MQTT_CHANNEL.md`.
- **Passive directive capture**: unknown E2E commands, undecryptable frames
  and MQTT deliveries land in `vendor_cloud_directives.jsonl`; `0x1A`
  override tables and AI-schedule pushes are recorded as plan candidates.
  Unknown opcodes announce once in the eventlog.
- **Docs**: `docs/MQTT_CHANNEL.md` (push channel + credentials),
  `docs/FINDINGS.md` §AI plan delivery (the plan is pushed over E2E —
  `set_reserve_setting` / app `0xA01A` — never fetched via module REST; the
  module executes slots directly).

## v0.37.3 — 2026-12-27

- **Web: settings saves work again.** Saving Base information threw
  `ReferenceError: readPlannerSettings is not defined`, so nothing could be
  saved from the web UI; Solar and EV charger saves hit the same error. The
  stale call to the helper removed in v0.37.0 is gone. Planner drafts keep
  living on the Plan page (`planSettings()` collects them, **Apply policy**
  persists them), and a general Settings save leaves the selected planner and
  its settings unchanged. Fixed by @claesico in PR #71, which also adds
  dependency-free Node regression tests
  (`node --test tests/settings-save.test.cjs`).

## v0.37.2 — 2026-12-26

- **Emaldo servers tab now states that the login must use a second Emaldo
  account**, invited to the same home as the phone app's account. Emaldo allows
  one active app session per account, so using the phone account logs the app
  out with “abnormal account”; an invited-member account was verified live to
  fetch and refresh the plan.

## v0.37.1 — 2026-12-26

- **Emaldo servers login and switch now live on the Emaldo servers tab
  together with Grid rewards.** The tab (formerly labelled Grid rewards) is
  always reachable in the driver role: its top card holds the Emaldo email/
  password sign-in and the single on/off switch for both the Emaldo servers
  connection and Grid rewards, with the Grid rewards status/settings cards
  below it shown while enabled. The tab now sits in the **Settings** navigation
  category, and the duplicate block under Base information → Integrations was
  removed.

## v0.37.0 — 2026-12-26

- **Settings cleanup: one place for each thing.**
  - **Planner options live only on the Plan tab** now; the duplicate planner
    selector and options block in Base information → Battery and planner (and
    its hidden `cfg_planner` control) were removed.
  - **One time zone setting:** `hardware.display_timezone` (editable under
    Base information → Location and prices; `UTC` default) now drives prices,
    schedule and EV windows, the plan and panel clock, and log timestamps.
    The duplicate `prices.tz_auto` / `prices.tz_offset_secs` fields, their
    Expert rows and the fixed-offset warning were removed.
  - **One main fuse setting:** `policy.fuse_guard` (`main_fuse_a` +
    `limit_percent`) now protects battery charging, the built-in EV charger,
    an external OCPP charger and the EV transient battery assist. The
    duplicate `hardware.ev_grid_fuse_a`, `hardware.ev_fuse_reserve_a`,
    `policy.fuse_limit_a` and `policy.fuse_margin_a` fields and the duplicate
    Household fuse rows on the EV charger tab were removed; that tab now shows
    the shared fuse limit read-only with a link to the guard.
  - **One Emaldo credential store:** the config-file
    `vendor_cloud.plan_refresh_token` bootstrap field was removed; the OAuth
    refresh token exists only in the 0600 `vendor_cloud_uac.json` state file
    written by the web sign-in.
  - **Removed dead/ignored settings:** `policy.optimizer.prefer_solar`,
    `hardware.display_flash_every` and `control.power_scale` (old config files
    carrying them still load; the fields are ignored).

- **Driver-only release binaries; the bridge role is now a developer-only
  compile-time feature.** The `bridge` Cargo feature is off by default, so the
  bridge modules, its command words and its web/role plumbing are not compiled
  into the binaries shipped in GitHub releases. Developers build it explicitly
  with `cargo build --release --features bridge`; the bridge docs and
  `DECISIONS.md` now frame it as a research/developer tool. The driver's
  command-line surface was reviewed and documented: `lce --help` / `-h` prints
  the production flags (`--config`, `--read-only`, `--rollback`,
  `--zero-setpoint`, `--reset-web-password`, `--version`) and the maintenance
  probes separately; the obsolete `--grid-rewards-ui` flag and
  `LCE_GRID_REWARDS_UI` environment override are gone. Shared HTTPS/LAN helpers
  moved out of the bridge folder into `https.rs` / `util.rs` so driver builds
  no longer depend on bridge modules.

- **Emaldo cloud and Grid rewards share one opt-in switch, enabled by a
  one-time UAC sign-in.** `driver.vendor_cloud.enabled` is now the single
  setting for both features; the separate `gridrewards.enabled`,
  `gridrewards.ui_enabled` and runtime UI flags were removed, and the Grid
  rewards tab follows the same switch (`GET /api/v1/role` → `emaldo_enabled`).
  Under **Base information → Integrations → Emaldo cloud, official app and
  Grid rewards**, enter the Emaldo email and password once and press **Connect
  and enable**: the driver signs in at `uac.emaldo.com/api/v1/auth/login-protected`,
  stores only the revocable OAuth refresh token in the 0600 state file
  `vendor_cloud_uac.json` (never the password), and turns on the cloud leg,
  metrics uplink and automatic Emaldo-cloud plan fetch together. Enabling via
  the config API without an account sign-in is refused; **Disable** turns both
  features off without deleting the token.

- **Planner-specific options are editable and previewable on the Plan tab.**
  Options declared by the selected planner (for example the **Emaldo cloud**
  planner's *Sleep inverters in quiet slots*) now appear under the Plan page
  Mode selector. Changing them redraws the preview immediately, and
  `/api/v1/preview` accepts the unsaved option values so the effect is visible
  before **Apply policy** saves the planner and its options together.

- **Takeover documentation is USB-only.** The Wi-Fi/network `dc_act` takeover
  route is not currently working, so its guide was removed and the takeover
  manual, index and install instructions now only describe the USB method;
  `ACCESS.md` marks the old `dc_act` bootstrap as historical.

- **The vendor-cloud leg is a removable seam and now answers diagnostics
  and reward commands.** Like the Grid rewards folder, everything lives in
  `app/src/vendor_cloud/`; every touch point outside it (the `mod` line and
  `start()` call in main.rs, the config field + token masking, the
  `https_post_headers` helper) is marked `// [vendor_cloud] seam`, so the
  whole feature can be cut out in one commit when Emaldo is gone. Beyond
  presence, the leg now: answers diagnostic/state reads (battery, cabinet,
  inverter, power flow — also pushed every `push_secs` — override/reserve/
  reward state) from the driver's own telemetry in the vendor's wire
  format; dispatches vendor control (override table 0x1A, the vendor
  FCR/mFRR schedule verbs) into the driver's own command funnel behind
  `vendor_cloud.commands.control` (**default off**; the same derating,
  hard-limit and write-enable gates apply as to every other command);
  records-but-never-actuates VPP/selling-protection toggles; and
  acknowledges firmware/upgrade commands as installed (`ack_ota`, default
  on) while **never downloading or flashing anything**. Unchanged rails:
  compile-time REST allowlist, no MQTT/general dp-plane polling, and
  reboot/reset/`dc_act` are never answered under any flag. 8 new policy/round-trip tests (all
  payload encoders are validated through the lce-proto parsers the vendor
  clients use) + the fake-relay end-to-end test now proves a read gets a
  real data reply.

- **Opt-in vendor-cloud presence leg** (`driver.vendor_cloud.enabled`, in
  the `driver` sub-object of config.json; **off by default**, no web UI
  switch). When enabled, the driver holds the unit's presence at the
  official Emaldo servers — the gateway login (`e2e-bmt-login`), the
  presence beacon (`iot-online`) and the E2E relay keepalive
  (`alive`/`heartbeat`/`wake` every 7 s) — which is what vendor-side grid
  rewards bookkeeping keys on. Only those two REST endpoints exist in the
  module (no OTA manifest, no upgrade logs, no MQTT, no dp polling). The
  identity is read from the vendor gateway's own `/root/config.toml`
  (`cloud_token`, `home_id`), with per-key overrides in the config block
  (`cloud_token` is masked in the settings API like other secrets).
  Session secrets are persisted 0600 next to config.json; a restart
  resumes without a login, and a relay silent for ~90 s triggers one
  (paced: 30 s minimum spacing, 30 s→30 min backoff, re-login cadence
  default 600 s). Cadences are clamped so a config typo cannot cause a
  login storm. See `docs/DRIVER_OPERATION.md` → "Vendor cloud presence"
  for the config keys and the reasoning; the investigation behind the
  wire format and
  the proven 2026-11 cadences is `bucket/driver-vendor-cloud.md`
  (untracked).

## v0.36.2 — 2026-12-25

- **The Optimal (DP) planner ordered a standby-compensation charge (typically
  ~200 W) in every planned Sleep run**, silently disabling the Sleep feature
  on Optimal mode since v0.32.0 (`d934b99`). A sleeping rest keeps its energy
  band while the awake standby bleed lowers `e_base`, and the plan turned that
  difference into a charge command — PV-free nights then imported at
  ~`self_consumption_w` around the clock instead of sleeping, with the
  inverters never off. Rest inside a sleep run is now zero-watt. This also
  holds in plans that carry Grid rewards commitments elsewhere in the horizon
  (PR #70 fixed only the commitment-free case); steering into a balancing
  reserve band during a window keeps its compensation command.

## v0.36.1 — 2026-12-25

- **The Grid rewards tab and its controls are hidden in the web UI by
  default.** Paid balancing needs an aggregator/balance-responsible contract
  and TSO prequalification; without one the controls are inert. Show the tab
  with any of: config `gridrewards.ui_enabled: true` (independent of `gridrewards.enabled`), CLI flag `--grid-rewards-ui`, or environment
  `LCE_GRID_REWARDS_UI=1`. Visibility is passed to the page in
  `GET /api/v1/role` (`grid_rewards_ui`) and follows config changes live;
  only visibility is affected — Grid rewards itself is unchanged.

## v0.36.0 — 2026-12-25

Everything between v0.35.0 and this release: the persistent 96-hour event
log with its viewer, the `.local` mDNS name, standard web ports (443/80),
the web certificate that follows the device name, and plan-chart legend
toggles. All ported from Hannes Westman's fork (v0.20.0/v0.21.0 commits
`dd30b93`, `3848386`, `afaea4c`, `7a1a555`, `6d80722`, `cd198ac`) and
live-tested on a Power Core.

- **96-hour event log with a viewer** (Settings → Updates & Logs, admin
  only): the 200-line in-memory ring is replaced by a persistent log
  (categories, sequence numbers, levels, OCPP frames captured through the
  same `logt!` lines with card numbers masked and long payloads cut),
  byte-capped rings (10 MB each), identical consecutive lines folded with
  a repeat count, stored to `eventlog/events-YYYYMMDD.jsonl` in the state
  dir (flushed at most every 15 min, immediately on errors / STOP_ZERO /
  failed logins; loaded back at start). New admin-only `GET /api/v1/log`
  with filtering and `after=`/`before=` paging; `GET /api/v1/events`
  keeps its fields and gains `seq`/`cat`. The Logs tab on the driver
  shows category chips with counts, level filter, OCPP-frame toggle,
  search, pause, load older, download, copy and clear.
- **`<name>.local` via mDNS**: the driver answers A queries for the
  device name written as a host name (e.g. `remaldo.local`) on every
  IPv4 address it has.
- **Standard web ports** (`web.standard_ports`, default on): HTTPS also
  on 443 (same UI) and HTTP on 80 redirecting to HTTPS, so
  `https://<name>.local` works without a port; a port already in use is
  logged and skipped; the LAN boundary applies to both.
- **Plan chart: click a legend entry to hide or show that part** (PV, price,
  charge, discharge, sleep, self-use, idle, override, battery %), kept per
  browser. (Hannes Westman's `cd198ac`.)
- **The generated web certificate follows the device name**: re-issued
  within ~10 s of a name change (no restart; the listener asks a
  swappable slot per handshake), listing the device name, `.local` name
  and the device's IPv4 addresses; the previous pair is kept as `*.bak`;
  a configured `web.tls_cert`/`tls_key` is never touched.

## v0.35.0 — 2026-12-23

- **Wake robustness**: after a wake 45 s in, if the answering bank is
  still smaller than the configured one (or zero), the switches get one
  power-cycle (off 5 s, on) before the driver settles for the degraded
  bank; all ports dead while awake gets a cycle after 75 s (at most every
  4 min); the controller reads the sysfs switch state on restart instead
  of assuming on. Skipped while the EV rail is held.
- **Anti-pendling cooldown** (`policy.sleep.min_toggle_cooldown_secs`,
  default 30): minimum time between sleep/wake toggles; bypassed by the
  dead-man, the EV rail and an absolute-minimum battery; 0 = off.
- **`mqtt.overrides`**: Home Assistant topics steer individual config
  fields (JSON pointers), latest-change-wins vs the web UI, typed coercion
  and validation, refuse-list for sensitive sections, everything logged.
  Empty by default (config file only).
- **Overview Today card**: today's kWh breakdown — house, grid in/out,
  battery in/out, solar — from the raw history for the running day
  (`/api/v1/history/rollups` now includes a `today` record).

## 2026-12-23 — Wake robustness (branch `feature/wake-robustness`)

Port of Joel Agrell's wake-retry commits (`49bc5fd`, `6b5d637`, `60c5770`),
adapted to our sleep controller:

- **One power-cycle when a wake comes up with a partly or wholly silent
  bank.** After the switches come on, if 45 s later the answering inverter
  count is still below the configured bank (or zero), the switches are
  cycled once (off, 5 s, on) before the driver settles for the degraded
  bank; the retry window closes 120 s after the wake, and the latch clears
  only when the whole bank answers — never a cycle loop. Skipped while the
  EV rail is held (the gun rides the inverter rail) and while writes are
  disabled. Live incidents: two of three inverters silent for 10+ minutes
  after a wake on Joel Agrell's install; our own notes record the same
  "first post-wake setpoint fails / partial bank" family.
- **Anti-pendling cooldown** (`policy.sleep.min_toggle_cooldown_secs`,
  default 30): minimum time between sleep/wake toggles so a flapping
  request cannot churn the contactors. The dead-man, the EV rail and a
  battery at the absolute-minimum SoC bypass it; 0 = off. (His Fas 5.4
  taper-end and auto top-balance items are not ported: charging tops out
  at the 95 % ceiling here, and our telemetry has no per-pack SoC spread
  to key a top-balance window on.)
- **All inverter ports dead while the bank should be awake: one switch
  cycle after 75 s of total silence**, at most every 4 minutes (seen live
  on his install: 10 minutes of silence until a manual toggle).
- **Startup switch-state sync**: on restart the controller reads the sysfs
  switches instead of assuming on — a restart while asleep no longer
  writes a spurious wake, and the UI reports the true state.

## v0.34.0 — 2026-12-23

Everything below shipped between v0.33.8 and this release. Verified live on
a Power Core 2.0 with a house-sitter generating natural load steps.

- **The house-following control loop is rebuilt (follower v2)** — sample-and-hold
  with per-inverter-count tuning (`policy.follow.inverters_3/_2/_1`: tick,
  gain, settle, plant model), a plant model that discounts the undelivered
  part of its own last step, the derate no longer feeding back into the
  loop, fresh-meter 1 s ticks, and `policy.follow.enabled: false` to return
  to the previous damped loop. Live A/B against the old loop over the same
  kind of slots: mean grid error 56 W vs 479 W, rms 85 W vs 532 W, no
  sample over 500 W (old loop: half of them). Port of Joel Agrell's
  follower.
- **Per-phase fuse guard.** With the phase split on, the fuse guard limits
  each meter phase by its own room instead of letting the fullest phase
  limit everything; the cap drops only on a real overload (no sawing);
  ramp 1 kW per 3 s. Live-tested: forced 3 kW charge under a skewed load
  held every phase under the limit with unequal caps per phase.
- **Phase split on by default ("cover your own phase")** — discharge covers
  each phase's own load, charge takes equal thirds within the per-phase
  room; stands down for external directives, a silent inverter, and while
  the battery exports beyond the house. `policy.phase_balance.gain` is an
  Advanced-only Settings row, and changing the split now asks for the
  signed-in user's password again (like the hard limits).
- **EV ramp reservation** (`hardware.ev_ramp_reserve_secs`, default 45) —
  the fuse guard reserves only the car's unmet current while it ramps.
  Code + simulation verified; not yet observed against a real car.
- **Web: settings saves send only the changed fields** (dotted-key patches),
  so a stale open page can no longer revert schedule/EV edits made
  elsewhere; "saved" messages clear themselves after five seconds.
- **EV gun: `ev_max_current_a` caps every current path** (manual start,
  wake start, Charge now, running tick), not just the auto-mode decision.
- Plus: the follower's plant model, loop profiles and anti-windup details,
  an opt-in update changelog, and assorted hardening. Full details in the
  dated entries below.

## 2026-12-23 — Follower v2: the house-following loop rebuilt (branch `feature/follower-v2`)

Port of Joel Agrell's follower (his commits `56e6384`, `444c693`, `8dff48f`,
`b817d62`):

- **The house-following control loop is rebuilt as a sample-and-hold loop.**
  When the plan says "discharge to N %" or "cover the house", the setpoint
  now starts at 88 % of the house estimate, waits for the inverters to
  deliver (3 s with a full bank, 6 s with one), and then corrects the
  remaining grid error — instead of the previous integrator nudging the
  setpoint every 5 s tick. On his HIL bench and live install: 3–16 W rms
  grid error after load steps (previous loop: 471–696 W), and with one
  inverter silent it follows again (< 100 W after ~20 s) where the previous
  loop gave up.
- **Tuned per number of answering inverters** (`policy.follow.inverters_3/
  _2/_1`: tick, gain, settle, optional plant model). The loop slows at once
  when an inverter goes silent and returns to the fast setting after the
  bank has been complete for three ticks. The policy tick now runs right
  after each fresh meter sample (1 s with a full bank), steers on the
  meter's own fast average, and write retry/keepalive are counted in
  seconds instead of 5 s ticks.
- **Plant model**: with `lag_delay_ms`/`lag_tau_ms` set (default 1200/900
  for 3 inverters, measured live), the loop discounts the part of its own
  last step the inverters have not delivered yet, so a short load pulse is
  not corrected twice.
- **The derate no longer feeds back into the loop.** A derate *factor* is a
  gain on the setpoint; feeding the scaled value back shrank the setpoint
  by the factor again on every tick (seen live: a 2 % low-cell derate
  sawtoothed the discharge). Blocks and absolute caps still feed back.
- **`policy.follow.enabled: false`** switches back to the previous damped
  loop (fixed 5 s tick, gain 0.3) if this one misbehaves on a given install.

## 2026-12-22 — Per-phase fuse guard, phase split on by default, EV ramp reservation

Feature branch `feature/per-phase-fuse-guard` (ports of Joel Agrell's fork
work; bench-verify before merging to main):

- **Per-phase fuse guard.** With the phase split on, the fuse guard no
  longer limits charging by the fullest phase: each meter phase gets its
  own cap — what its fuse share leaves above the currents it already
  carries (house, the battery's own draw, and the car's unmet ramp
  current) — so a heavy L3 limits only itself instead of the whole
  charge. Without a split the behaviour is unchanged.
- **Phase split on by default, "cover your own phase" method.** In
  discharge each inverter covers its own phase: the share follows each
  phase's demand (its import plus what its inverter already delivers
  there), re-evaluated once per meter sample after a 2 s wait. In charge
  the thirds are spread within the per-phase room the guard leaves. The
  split still stands down for external balancing directives, when an
  inverter is silent (equal split over the answering ones), and while
  the battery exports beyond the house (selling at full power): there
  the meter's phase readings are dominated by the export and the split
  would chase its own lagging writes — seen live on 2026-12-22, where
  gain 1.0 banged two phases between 0 and ~15 A export; the equal
  split is stable at any power. Existing configs keep their stored
  setting; new installs get `policy.phase_balance.enabled = true`,
  `gain: 0.5`.
- **The fuse cap drops only on a real overload.** With a split, the
  allowed figure leans on the battery's own lagging DC reading and reads
  low while a charge ramps up; the cap is now lowered only when a phase
  is actually above the limit. Before, it sawed up and down by about
  1 kW in a live 10.8 kW charge test on Joel Agrell's install.
- **EV ramp reservation (`hardware.ev_ramp_reserve_secs`, default 45).**
  After a start or a raised target the guard reserves only the car's
  unmet current, and only while the gun reports the car active and
  inside the window; a full or unplugged car reserves nothing, and a
  session still waking the inverters reserves its target from the start.
  After the window the meter's own reading holds the car. The gun's
  per-phase voltages/currents now reach telemetry (`ev.current_a`).
- **Charge ramp is 1 kW per 3 s** (was per 10 s), so full headroom is
  reached within one meter sample on a fast day.

## 2026-12-22 — Web saves send only what changed; save messages clear themselves; EV max-current cap applies everywhere

- **Web: settings saves send only the changed fields.** Settings, the EV
  charger tab, "allow both chargers at once", the setup guide and the
  Plan page's Apply used to POST the whole config document, so a page
  that had been open for hours silently reverted schedule, EV-mode and
  marker edits made elsewhere in the meantime — a lost update seen live
  on Joel Agrell's fork. Each save now diffs its document against the
  one it was loaded from and sends only the changed leaves as
  dotted-key patches, which the server already merges; a save with no
  changes only reads the document back. (Ported from his `275e8af`,
  adapted.)
- **"Saved" messages clear themselves.** Success and informational
  messages next to buttons disappear after five seconds, so saving a
  second time is visibly acknowledged again. Warnings and failures stay
  until the next message replaces them.
- **EV gun: `ev_max_current_a` caps every current path.** The absolute
  max-current setting was honoured only in the auto modes' start
  decision; a manual start or set-current, the start after an inverter
  wake, "Charge now" and the running session's tick were limited by the
  fuse headroom alone and ignored it. All paths now share one
  `amps_ceiling` (fuse headroom and user cap, whichever is lower, never
  below the car's minimum current). The throttle journal line reads
  "current limit (fuse headroom or max cap)". (Ported from Joel
  Agrell's fork, with his regression test.)

## v0.33.8 — 2026-12-22

- **Sleep/doze fixes from #68 (`policy.rs`, `sleep.rs`, closes
  [#68](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/68)):**
  - **Clamped-to-zero charge now counts as idle for doze.**
    `idle_now` used the raw planner `setpoint_w` before hard limits, fuse
    guard and protection derate, so a charge held to `0 W` by the SOC
    ceiling (live: 165–170 W held to `0 W` at SOC 95.6% vs 95% cap) kept
    doze from arming for 22+ minutes while inverters burned standby bleed.
    New pure `doze_idle_watts` preview (hard-limit `gate`, fuse
    `headroom_w` and `policy_derate` — no extra mutation of `fuse_guard`
    ramp state) computes doze idleness from what will actually be written.
  - **Doze holds across zero-power `Idle` slot pre-wakes.** `DaylightGate`
    now receives `work_wake_soon` from `plan_work_prewake` (upcoming slots
    within `prewake_secs` with non-zero planned power after hard limits)
    instead of broad `plan_prewake` (any non-`Sleep` slot). Consecutive
    zero-watt `Idle` slots therefore no longer wake a doze every 15 minutes
    and reset `armed_since` (~3 cycles/hour on PV-less days). Doze still
    pre-wakes `prewake_secs` ahead of an actual non-zero work slot, wakes
    immediately on non-zero work, and wakes on PV probes/surplus as before.
    Planned `Intent::Sleep` prewake and `export_wake` meter logic still use
    broad `plan_prewake` unchanged.
  - **Wake logs carry the actual reason instead of generic `slot ended`.**
    `SleepController` wake events now print the policy's wake reason (e.g.
    `inverters on (probe: measuring PV)` / plan reason, fallback `planner
    idle`), `inverters on (EV charger rail active)` for the EV rail hold,
    `inverters on (kept awake: ...)` for external `inhibit`, and keep
    `policy silent (dead-man)` / `sleep disabled` labels unchanged.
  - Regression tests: `doze_idle_watts` clamp preview, `plan_work_prewake`
    zero/clamped-slot filtering, a 50-minute `DaylightGate` hold across
    zero-watt `Idle` boundaries, and two `Engine`/`SleepController`
    integration tests (`engine_doze_holds_through_idle_prewake_but_prewakes_real_work`,
    `wake_log_reports_actual_wake_reason`) — integration tests verified to
    fail on pre-fix wiring and pass on the fix. Docs and manual updated to
    match (superseding the "current behaviour" notes from the earlier
    docs-only entry below, which described v0.33.7).

## 2026-12-22 — Sleep/doze operator documentation and known quirks

Docs-only (no binary change): `docs/DRIVER_OPERATION.md` and
`docs/manual/README.md` now document `policy.sleep` / dynamic **doze** in
detail after live tracing on our Power Core on 2026-12-22:

- Planned `Intent::Sleep` runs (`min_slots`-limited, 1–3 cycles/day) vs
  `DaylightGate` dynamic **doze** (`min_slots` does not apply; `idle` +
  PV below `doze_pv_w` for `doze_delay_secs`, daylight hysteresis and
  hourly wall-clock PV probes in `daylight = "probe"`).
- Complete list of awake overrides (policy planner/boost/recharge/
  external directives, EV gun rail hold, `inhibit` TTL hold, 30 s policy
  heartbeat dead-man, stale-telemetry heartbeat starvation) and a full
  `policy.sleep.*` setting table marking which keys are in the Setup UI
  vs `config.json` only.
- How to read the logs and telemetry without being misled: `inverters on
  (slot ended)` is a generic wake label for every wake type; `read cycle`
  Modbus timeouts during sleep are normal; `inverters` telemetry keeps
  the last pre-sleep snapshot so consumers must check `sleep.sleeping` /
  `sleep.reason` (or MQTT `sleep/sleeping`); early safety/watchdog 0 W
  write exceptions can still time out while inverters are switched off;
  first post-wake setpoint often fails once (`partial`) during the 15–25 s
  inverter boot and self-heals; `STOP_ZERO` gating with all 3 inverter
  channels configured on wake; restarting Driver during Sleep/doze wakes
  switches via `poll_mcu` and resets doze timers; `inverter_switches` and
  the `/dev/mcu1` open-gate pitfall where `sleep` can report `sleeping =
  true` while MCU switch writes silently drop.
- Three live-verified doze logic quirks documented as current behaviour
  and tracked for a code decision in
  [#68](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/68):
  `idle_now` evaluated before hard-limit/fuse clamps to 0 (kept unit
  awake for 22+ min at 0 W order on 2026-12-22), doze `armed_since` timer
  reset on every yield (~5 min on / ~10 min off cycling with non-`Sleep`
  `Idle` slots), and hardcoded `"slot ended"` wake reason.

## v0.33.7 — 2026-12-22

- **`probe_port` retries HiSolar instead of giving up after one un-settled frame (`poll.rs`, #66 follow-up).**
  Port liveness probing opened a tty and sent a single FC03 `0x0FD8 x6` with
  no post-open delay (`settle = false`); on timeout it then only tried BST
  `0xFE06 x2` on the configured slave and `0xFF`, which a HiSolar inverter
  never answers. One dropped or slow first frame after `open()` (or while an
  inverter was still in its ~15–25 s post-Sleep boot) therefore marked a
  working HiSolar port "silent", and the 30 s silent-port re-probes repeated
  the same 1-shot-then-BST pattern while swallowing failures without logging
  them. On our own `PC1-BAK15-HS10` unit this had a strictly **positional**
  signature across 54 logged startups: whichever port sat at
  `inverter_ports[0]` failed (`USB0` 28/29 times under `[USB0, USB2, USB3]`,
  then `USB2` 20/20 times in the last 20 startups after config was cut to
  `[USB2, USB3]`), while indices 1 and 2 never failed in any pass. Cutting
  `USB0` on Dec 20 had merely moved the failure to `USB2`; `d934b99` then
  mislabelled `USB0` "unpopulated". Direct FC03 reads on `USB0` proved a third
  grid-synchronized inverter (50.01 Hz grid freq, 50.011 Hz balancing freq)
  running with a **latched +200 W setpoint** outside Driver fan-out (this unit
  has 3 packs on CAN, 3 switch nodes, and 3 inverter UARTs; only PV string #3
  on MPPT #3 is unwired).
  `probe_port` now:
  - sleeps 60 ms after `open()` and uses quiet-settled `read_registers_quiet`;
  - interleaves **3 HiSolar attempts** (`0x0FD8 x6` and `0x0FA0 x2` windows)
    with **2 BST `0xFE06 x2` attempts** (configured slave and `0xFF`), still
    accepting a Modbus exception as proof a slave is present;
  - bounds per-probe timeout to **300–500 ms** (~10× typical RTT) so a truly
    silent port fails in ~2.5 s rather than three 1.5 s timeouts, reducing
    how long `poll_loop` re-probes hold up reads on already-attached ports;
  - reports ongoing still-silent re-probe failures at most once every
    10 minutes (initial silent list is still logged at startup; attach events
    log `answers now` as before).

  Verified on the live Power Core before tagging with `inverter_ports`
  restored to vendor A/B/C order `["/dev/ttyCH9344USB3", "/dev/ttyCH9344USB0",
  "/dev/ttyCH9344USB2"]`: **`serial connected 3 port(s)` immediately at
  startup with 0 probe timeouts**, all three inverter ttys held open by
  Driver, 1 auto-probe detection, **fan-out `verified on 3 inverter(s)`**
  (bringing the previously uncontrolled `USB0` channel under Driver
  fan-out), **0 `STOP_ZERO` lines** and **0 `read cycle` warnings** over 75 s,
  and `update-healthy` = `0.33.7`. Regression test
  `probe_port_retries_hisolar_after_first_frame_is_lost` fails on the old
  probe order and passes now. `DRIVER_OPERATION.md` and `GRID_REWARDS.md`
  corrected so MPPT #3 being unwired is no longer conflated with `USB0` being
  an unpopulated UART.

## v0.33.6 — 2026-12-22

- **Non-fanout read-back waits for the inverter's post-write RS485 turnaround
  (`control.rs`, [#67](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/67)).**
  Live frame trace of v0.33.5 on the Power Core pinpointed why the post-write
  block read-back still timed out: `note_frame` timestamps TX drain rather
  than the last RX byte (and is thread-local), so `idle_for` in
  `read_registers_quiet` could exceed the 30 ms gap while the FC16 echo had
  only just finished arriving — the FC03 request went out within ~1 ms of the
  echo and the inverter was not yet listening. In the frame trace the
  identical `0x0FD8 x6` read answered before every FC16 write and timed out
  after every one; setpoint FC16 itself was acknowledged every time. Now the
  post-write verification sleeps `max(frame_gap, 60 ms)` after the write
  before reading the 6-register block back. Verified on the live Power Core
  (single attached port) before tagging: every policy setpoint write journals
  `written+verified`, with 0 `bad response length`, 0 verification failures
  and 0 write-budget rate-limit messages.

## v0.33.5 — 2026-12-22

- **Post-write block read-back settles the RS485 line (`control.rs`,
  [#67](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/67) live follow-up).**
  Live validation of v0.33.4 on the single-port-attached Power Core confirmed
  the client-side `bad response length` error and `global budget` rate-limit
  exhaustion were gone, and the FC16 setpoint writes themselves succeeded —
  but the new post-write FC03 `0x0FD8 x6` read-back timed out. Unlike the
  proven startup-zero read-back, it used `read_holding` (no line-quiet settle)
  microseconds after the FC16 echo, before the inverter's RS485 turnaround
  finished. It now uses `read_holding_at` (quiet-settled `read_registers_quiet`),
  the same call `ensure_startup_zero` already verifies with on live hardware.
  (Interim step — superseded by v0.33.6's explicit post-RX turnaround gap.)

## v0.33.4 — 2026-12-22

- **Single-port and BST setpoint writes verify correctly (`control.rs`,
  `main.rs`, `modbus.rs`, [#67](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/67)).**
  `modbus::read_registers` refuses `count <= 1` client-side (`bad response
  length`, because a 1-register FC03 is a 7-byte frame on an 8-byte-framed
  line), but several write paths still requested a 1-register read-back:
  - **Non-fanout HiSolar writes** (only one port attached, so `fanout` is
    false) read `req.register` with `count = 1` after a successful FC16
    write and so *always* failed verification even though the write landed.
    Policy and safety then retried and burned the 8 writes/min global
    budget (`global budget 8/min exhausted`). `in_block` writes now read
    back the 6-register `0x0FD8` block and compare the target word;
    out-of-block FC06 writes are confirmed by the validated FC06
    address+value echo (same rule as `rollback()`, since `0x0FD3` is
    write-only to FC03).
  - **BST (Power Store) setpoints were blocked on three stacked bugs in the
    same write path:**
    - `hard_limited` matched only HiSolar `0x0FD8`, so every BST `0xFE1D`
      write was refused at Gate 2b with `register is locked by the hard
      limits`. It now uses the family-aware setpoint register.
    - `ensure_snapshot`, the BST write read-back and the BST startup-zero
      read-back all read `0xFE1D` with `count = 1`; all three now read the
      aligned pair `0xFE1C x2` (inside the FC03-readable `0xFE06 x24` block)
      and take its second word.
    - The `--zero-setpoint` exit/boot fail-safe (`zero_bst_setpoint`)
      likewise read `0xFE1D x1` and, when that returned no value, printed
      `setpoint unreadable, skipping` **without writing 0 at all**. It now
      reads the `0xFE1C` pair, zeroes and verifies.
  New PTY regression tests cover the single-port block write (and that a
  real read-back mismatch still fails), a full BST controller write through
  snapshot, startup-zero, write verify and rollback, and the
  `zero_bst_setpoint` exit helper (all fail on the old code).

## v0.33.3 — 2026-12-22

- **HiSolar family selection and auto-probe stall fixed (`config.rs`,
  `poll.rs`, reported with a reproduction harness by @claesico in
  [#66](https://github.com/local-control-for-emaldo/local-control-for-emaldo/issues/66)).**
  Two bugs made HiSolar inverters acknowledge setpoints while the status API
  kept returning an empty `inverters` array:
  - `HardwareConfig::resolve` only allowed `bst` and `auto`, so a saved
    `hardware.inverter_family = "hisolar"` loaded as `auto` on Driver
    restart (the web/API save itself accepted and wrote it). The allowlist
    now accepts `hisolar` as well; unknown values still fall back to `auto`.
  - In `auto` mode `Poller::read_once` matched on `*self.family.lock()`
    directly, which keeps the `MutexGuard` alive for the whole `match`
    expression. The cache-miss arm then locked the same non-reentrant mutex
    again to store the detected family, deadlocking the `poll` thread right
    right after logging `inverter family detected: hisolar (auto-probe)`,
    so no periodic inverter reads followed even though setpoint writes on
    the bus could still be acknowledged. The cached `Option` is now copied
    out of the mutex before matching so the guard drops first.
  Explicit HiSolar now bypasses auto-probe; auto mode probes once, caches the
  family and polls periodically; ports that were silent at startup keep
  their existing 30 s re-probe retry. Regression tests cover the saved-JSON
  load/save round trip, the auto-probe read loop (fails by timeout on the old
  code) and explicit HiSolar skipping the probe; the reporter's 26-instance
  PTY sleep/wake and late-attach harness passes, and both `auto` and
  `hisolar` were verified on the live Power Core.

## v0.33.2 — 2026-12-21

- **House/Load ampere readout no longer copies Grid (`telemetry.rs`,
  `display.rs`, `web/app.js`).** In `flow_unit = "ampere"`, House/Addition was
  computed as `grid connection − car`, which only holds while solar and the
  battery are idle. With an idle car and the battery charging, Load showed the
  exact same amps as Grid (double-counting the battery's share when checking
  `Load + Battery + EV = Solar + Grid`); with solar or battery discharge
  supplying the house at 0 W grid import, Load read `0 A`. Household current
  is now `grid connection − car + solar − battery charging` per phase on both
  the web Overview (simple and illustrated, plus the sign-in view) and the
  e-ink panel, and the e-ink calculation also subtracts the built-in EV gun
  (previously only the OCPP wallbox).

## 2026-12-21 (morning) — Danish production rootfs compared against the Swedish unit; the app-reported version is not the gateway version

- A Danish owner (Martin) shared a full sanitised rootfs dump of an
  in-service DK Power Core 2.0 (pulled over the i.MX6 serial-download port
  on 2026-12-20) plus the standalone firmware blobs. Compared against our
  Swedish unit live over SSH and the OTA captures: **byte-identical
  everywhere it matters** — all five firmware blobs (gateway 2.36.8,
  inverter V115, inverter V5012, cabinet 1.1.11, sidecar 1.0.4), rootfs
  release 1.2.1 / Debian 11.6 / kernel 5.4.70, all 402 dpkg packages,
  3,400/3,400 common binaries and libraries, 365/368 common `/etc` files,
  `/opt/emaldo` rootfsd scripts + package manifests (same provisioning
  batch, upgrade timestamps ~30 min apart). Full notes:
  `emaldo-capture/danish/COMPARISON_NOTES.md`.
- **The phone app's product version and the gateway are separate
  namespaces.** The DK unit reports **2.31.1** in the app while running a
  byte-identical **2.36.8** gateway — the vendor changelog's "served as the
  minimum version, so any app that logs in is forced onto it" confirmed
  against a real unit. The old "Danish = 2.31.1 = bridge-compatible"
  assumption is dead: the bridge is now only realistic on units that still
  carry a ≤ v2.35.x gateway restored from a pre-update backup. README and
  BRIDGE.md version-compatibility sections corrected.
- **Firmware pinning / recovery surface** verified from the scripts and
  binaries (FINDINGS.md): `rootfsd-downgrade --package` installs tarball
  debs with plain `dpkg -i` (no repo, no signature check) and rewrites the
  version files; the `ota` binary applies lz4 packages **MD5-only,
  unsigned** via a local SDK on `127.0.0.1:9332`; no A/B slots. The DK image
  additionally keeps a legacy opkg rootfs-update stack (`/usr/bin/opkg`,
  `rootfs-manager`, `/etc/opkg` → `files.emaldo.com/opkg-repo/iot`, now
  404) that the newer factory flash behind our Swedish unit never had.
- **`networks` (`netctl.service`) behaviours verified in its strings**:
  `chattr +i/-i` (can lock and rewrite `/etc/resolv.conf`), a
  reachability probe of `http://api.dinsafer.com/` (flaps connectivity when
  it fails — a bridge must answer it, not blackhole it), and a dormant
  ZeroTier hook (`get_zt_state`, `cloudr.RebootZerotierCmd`). On-device
  balancing task stores confirmed (`/root/filedb/fcr_tasks_v1` on our unit;
  `mfrr_cm_tasks_v1`/`themisbalancing` on enrolled units); the SIMCom
  modem's APN is `teal`.
- **V5012 correction**: the DK share's `FIRMWARE_MANIFEST` labels
  `INV_V5012` as the inverter's "2nd MCU"; our OTA-manifest probes
  (`firmware/ota/ver-all-models-20261203.json`) show it is the
  **PS1-BAK10-HS10 (Power Store 2.0)** image (min 5003/latest 5012), while
  PC1-BAK15-HS10 is served only V115. Both blobs live on the open
  dinsafer CDN, which is why the assembled set contains both. The driver's
  HiSolar/BST family autodetection is version-agnostic — no driver work.
- Only genuine vendor binary difference found: `factorytest` (DK 103 KB,
  2024-10 vs SE 139 KB, 2025-06 — SE newer). Everything else DK-only is
  stock-age leftovers: `/home` factory-test files, a Wi-Fi driver backup
  dir, `monitor`/`monitor-dog` units enabled (stock), and a
  `/etc/app_normal_shutdown_marker` from the imaging day.

## v0.33.1 — 2026-12-20

Critical OCPP fuse-safety patch found by the 23:00 scheduled-charge check on
the live Zaptec + Volvo EX40:

- **0 A pause accepted but ignored by the wallbox (`ev_control.rs`,
  `ev_driver.rs`, `ocpp_server.rs`).** Zaptec answers `Accepted` to a
  `SetChargingProfile` with a 0 A `TxDefaultProfile` during an active
  transaction, briefly reports `SuspendedEVSE`, then restores the previous
  `Current.Offered` (10 A) within ~0.4 s and keeps charging. Because
  `in_force = sent_a.or(offered_a)` trusted the remembered `Some(0)` over the
  wallbox's reported `Some(10)`, the controller decided `Hold` ("already
  paused") on every subsequent tick while the car kept drawing 9.5 A/phase on
  top of an 8.7 A house load (18.2 A on a 16 A fuse). The controller now:
  - never treats `sent_a = 0` as paused while the charge point still offers
    > 0 A or draws >= 100 W;
  - verifies after a 10 s grace period (`PAUSE_VERIFY_S`) whether a 0 A pause
    actually took effect; if the wallbox still offers/delivers current, it
    marks the pause refused (`Link::mark_pause_refused`), logs a warning, and
    immediately ends the session with `RemoteStopTransaction`.
- **Stop decided while disconnected (`ev_driver.rs`).** `stop_commands` armed
  the 60 s `STOP_RETRY` timer even when the charge point was offline and
  nothing was sent, suppressing the actual stop for a full minute after a
  reconnect. Stops, pauses and current changes now return without touching
  `Memory` while disconnected, so a reconnect sends the stop on the next tick.
- **Tests.** 846 app tests, including an end-to-end reproduction of the
  ignored 0 A Zaptec pause under a single-phase overload and the
  offline-stop/reconnect race.
- **Full overnight validation (2026-12-21, v0.33.1 on `emaldo-battery`).**
  Scheduled 23:00–06:00 window charged the Volvo EX40 from ~60 % to 100 % SoC:
  25.49 kWh delivered in 4 h 07 min (10 A offered, ~6.5 kW), zero overloads or
  interruptions, `SuspendedEV` completion detected at 03:20 local
  (`finished: true`), and the finished session held open at 0 W past the
  06:00 window close for preheating. Also renamed the `ocpp_field_test.py`
  preflight transaction check so an active charge reads `OK (charging)`.

## v0.33.0 — 2026-12-20

Minor release merging PRs #63 and #64 from `@claesico` (plus the v0.32.3 OCPP
hardware-validation fixes below):

- **Power-write confirmation invalidation (PR #63).** `WorkerStatus` now tracks
  `pending_power` and a `confirmed` context (`ZeroCheck` + watts) separately
  from the dead-man's historical register map. Queueing any `MAX_POWER` write
  immediately clears `confirmed_w`; a verified result is published only when no
  other power requests remain, the write is `written+verified` (and not a zero
  total with nonzero phase offsets), and the wake cycle, port mapping
  generation, configured paths, inverter family and slave still match. Fixes a
  stale `Some(0)` after a partial charge/stop or a failed post-wake zero, which
  had delayed retries for a full 300 s keepalive instead of 10 s. Merge
  follow-up: the grid-rewards fast-lane paths (`request_system_fast` and
  `request_system_fast_verified`) also enqueue through the invalidation hook.
- **Opt-in meter-based daylight surplus charging (PR #64).** New
  `policy.sleep.daylight = "meter"` mode (default remains `"probe"`) for
  AC-coupled solar sites with a live whole-site grid meter: instead of hourly
  MPPT probes, Optimal (DP) qualifies 60 s of sustained daytime net export
  (`>= sleep.wake_pv_w`, gaps > 10 s break continuity), wakes at 0 W from Idle
  or Sleep when storing beats selling after losses, wear and spread, and tracks
  net AC export around the acknowledged setpoint. Respects planned sales,
  SelfUse, overrides, boost, reserve recharge, prewake and protection derates,
  yields to PV-excess chargers and front-of-meter OCPP wallboxes, requires a
  confirmed zero before returning to Sleep, and backs off after weak output or
  meter loss. Also selectable in **Settings → Daylight operation**. Merge
  follow-up: adapted the new test fixture to the grid-rewards `PlanKey`
  fingerprint and `StaticSource` fields.
- **Tests.** 843 app tests (including stale-zero reproduction across three
  virtual serial ports, port reattachment, and daylight-meter wake/trim/meter-loss
  scenarios), 29 bridge tests, clippy `-D warnings` and rustfmt clean.

## v0.32.3 — 2026-12-20

Patch release fixing the OCPP deadlock found on first real-hardware charge and
making the ampere flow unit show true per-phase currents:

- **OCPP control-loop self-deadlock (`ev_driver.rs`).** `EvHub::tick` locked
  `self.link()` to send the decided commands and then called `self.link()`
  again for `TriggerMessage(MeterValues)` while the first `MutexGuard` was
  still in scope. As soon as a `StartTransaction` arrived (`charging = true`),
  the next 5 s tick locked the non-reentrant `Mutex<Link>` twice on the same
  thread, freezing `ev-control`, every `ocpp-session` thread, and the web OCPP
  endpoints while the wallbox kept charging on its `TxDefaultProfile`. The
  tick now reuses the single guard; regression test
  `a_charging_tick_sends_meter_trigger_without_deadlocking` runs a full tick
  with an open transaction and writes enabled.
- **Restart dwell after any stop (`ev_driver.rs`).** `track_stop` starts the
  2-minute settle dwell whenever an open transaction ends — web Stop/Pause,
  schedule/stall stop, or EV-side disconnect — and clears the last start and
  sent limit so the UI no longer shows a stale `sent` current after a stop.
- **True per-phase ampere readouts (e-ink panel + web Overview).** In
  `flow_unit = "ampere"`, Vehicle now uses the wallbox's measured per-phase
  `Current.Import` (or `W / (230 V × phases)`), Grid shows the busiest phase at
  the connection (meter ± front-of-meter wallbox draw), and House / Addition
  shows the busiest household phase (connection minus car). Solar, Battery and
  Keep-On fall back to `W / 690 V` instead of `W / 230 V`, which had shown 3×
  the real per-phase current on 3-phase flows (e.g. `18 A` for a 6 A 3-phase
  car and `31 A` on a 16 A fuse).
- **Live hardware validation (`emaldo-battery`, SE4).** Tested end-to-end with
  a Zaptec (`GPN032403`, front-of-meter wiring, 16 A main fuse at 80% guard)
  and a Volvo EX40: WebSocket auth/config (`MeterValueSampleInterval=10`,
  `MeterValuesSampledData`, 5 s `TriggerMessage`), plug-in / unplug /
  re-plug, per-phase fuse-cap hold when L3 had < 6 A room, manual starts at
  6 A (~4.07 kW) and 10 A (~6.6 kW), `SetChargingProfile` unit check
  (amps per phase), RemoteStop, Pause/Resume, Charge now / cancel, restart
  dwell, driver-restart recovery with an open transaction, and the
  23:00–06:00 scheduled night window. 828 app tests pass.

## v0.32.2 — 2026-12-20

Patch release fixing the remaining release-CI test failure:

- **Keep the PTY master open until the slave has read the reply**
  (`bus::tests::fast_setpoint_write_preserves_template_and_skips_preread`).
  The fake-slave thread returned immediately after `write_all`, dropping the
  master fd before the main thread was scheduled to read on a 4-vCPU runner.
  On Linux, closing the last PTY master discards unread slave input
  (`POLLHUP` / EOF), which surfaced as `fast write: timeout` or
  `tx drain stalled`. Returning `master` in the `JoinHandle` keeps it open
  until after `join()` (the same pattern `mcu_proto.rs` already used).
  Verified with 100/100 single-test runs and 5/5 full-suite runs pinned to
  4 CPUs (`taskset -c 0-3`), plus both release builds and packaging.

## v0.32.1 — 2026-12-20

Patch release hardening PTY test helpers:

- **Thread-safe PTY creation in tests (`ptytest::open_pty`).** `open_pty`
  used `libc::ptsname()`, which returns a pointer to a shared static buffer
  that concurrent callers can overwrite before copying it. It now queries
  the PTY number directly from the kernel (`TIOCGPTN`), and the duplicate
  `ptsname()` helpers in `modbus.rs` and `ev.rs` tests use the same helper.
  Added an 8-thread concurrent PTY regression test.

## v0.32.0 — 2026-12-20

OCPP car charger (ported from `@klaparp` `53a53a7`):

- **Pause instead of stop on low room / PV dips, per-phase fuse cap, and
  stalled-charger recovery.** An overload with known car phase currents now
  lowers the car's limit by exactly what the phase is over (respecting phases
  the car does not use, and front-of-meter wiring); below the min current (or
  on a passing cloud in `pv_excess` mode) a running charge is paused with a
  0 A `SetChargingProfile` instead of stopped, keeping the session open.
  Chargers that refuse a 0 A limit fall back to stop until reconnect. Current
  cuts are sent at once; raises require ≥ 2 A and 60 s since the last profile;
  a start waits 2 min after a stop; unconfirmed stops repeat once a minute;
  and a session offering 0 A (`SuspendedEVSE` / `Current.Offered` 0 A with
  < 100 W draw) for 15 min is restarted (3 tries, then hourly). `ocpp:` log
  lines carry UTC timestamps, `MeterValues` logs a one-line summary, and fuse
  overloads log a rate-limited summary with grid/car amps, phase cap and decision.
- **Dual-charger setting moved.** The *Charging with both chargers* card
  (*Allow both chargers at once*) moved from the EV charging tab to the
  **EV charger** settings tab.

Grid rewards (FCR / mFRR) for the driver role, built so the feature can be
removed as one folder (`app/src/gridrewards/`) if it never goes to production.
Off by default (`driver.gridrewards.enabled = false`), and live-validated on a
2-inverter HiSolar PowerCore 2 (`emaldo-battery`, SE4).

- **Task engine, SOC preparation & LER (`app/src/gridrewards/`).** Persistent
  balancing task store (`gridrewards_tasks.json`, atomic 0600), scheduler and
  state machine (`Off / Idle / Preparing / Activated / Busy / Error`), SOC
  preparation windows, Limited Energy Reservoir (LER) endurance clamps,
  `mFRR Up/Down` ramp/hold curves, and FCR-N / FCR-D Up / Down / Complex droop
  curves with activation hysteresis and optional deterministic dither.
- **Real-time write lane (`control.rs` / `bus.rs`).** `WriteRequest.fast` and
  `Actuator::apply_fast` bypass the planner rate limits while keeping every
  safety gate (bounds, `writes_enabled`, pre-write snapshot, startup-zero,
  hard limits, BAK freshness, fuse guard, derate and dead-man). Between
  periodic full verifications (`control.fast_verify_secs`, default 10 s) fast
  writes use the cached `0x0FD8..0x0FDD` block template so MPPT and
  charge-voltage registers are never clobbered and no FC03 pre-read is needed.
  While fast FCR is active, the policy loop ticks at `gridrewards.fast_tick_ms`
  (default 1000 ms, down to 200 ms) and the Modbus poller reads only the
  `0x0FB2` mHz frequency register (full sweep every 30 s).
- **Benchmark & prequalification harness.** `gridrewards_benchmark` measures
  real 3-phase round-trip latency by re-writing the current setpoint on the
  wire in Auto/Idle mode (`WriteRequest.force_bus`). `gridrewards_prequal_start`
  / `gridrewards_prequal_stop` run sine/step/ramp rehearsals (dry-run setpoint
  loopback by default; live requires `allow_fast_fcr` and writes enabled).
  Live runs score baseline-corrected pack DC power (immune to house-load
  steps, conversion-loss aware) and report true AC error/rise on meter
  plateaus with a stable before/after baseline, while the meter samples at
  1 s on its own UART (`control.fast_meter_poll`).
- **AI co-optimisation (`planner-api` / `dp.rs` / `optimizer.rs`).**
  Backward-compatible `BalancingWindow` contract (`PlannerInput.balancing`,
  `Plan.balancing_revenue_eur`, per-slot reserved W; serde-defaulted): the DP
  planner reserves SOC endurance headroom for FCR/mFRR windows, never sleeps
  in or just before a window, pins mFRR delivery blocks, and weighs contract
  capacity + energy prices against spot arbitrage, PV, EV and battery wear.
  Greedy also honours mFRR blocks and balancing no-sleep windows.
- **Settlement & aggregator uplink.** Every finished/aborted task is settled
  once into `gridrewards_settlement.jsonl` (capacity + energy − wear) with
  `GET /api/v1/gridrewards/settlement` and `.csv` export, plus an optional
  background webhook uplink (bearer token masked in config API, bounded queue
  and exponential backoff, `gridrewards_uplink_test`). Per-task availability
  subtracts the inverter standby draw latched at activation start.
- **Shared, general-purpose hooks (kept outside `gridrewards/`).** HiSolar
  `0x0FB2` mHz grid-frequency decode (`InverterState.balancing_freq_hz` and
  `State::grid_freq_hz`), a dead-man-guarded `SleepController::inhibit`, a
  generic `PolicySource::external_directive` hook so `policy::Engine` stays
  the single bus writer (external directives still pass through the fuse
  guard, hard limits and protection derate, force symmetric 3-phase delivery,
  and zero the setpoint on release in hands-off `auto` mode), a 10 W non-fast
  write deadband (`WRITE_DEADBAND_W`) so BMS current-share derate wobble
  cannot exhaust the planner write budget, and built-in EV *auto* sessions
  yielding while balancing is active.
- **Safety diagnostics (`control.rs`).** `ensure_startup_zero` names
  unpopulated/missing/duplicated configured inverter ports in `writes.log`
  and emits a rate-limited `error` event instead of silently blocking all
  non-zero writes (`STOP_ZERO`) when e.g. `USB0` is listed on a 2-inverter unit.
- **Operator surface.** Driver-only "Grid rewards" web tab, authenticated
  `GET /api/v1/gridrewards*`, MQTT/HA entities (state, pause switch, grid
  frequency — only when enabled), and `gridrewards_*` commands alongside the
  vendor's `set_fcr_schedule`, `set_complex_fcr_schedule`, `set_mfrr_schedule`
  and `del_fcr_tasks` verbs over MQTT/REST. Downward balancing charges the
  battery, so the hard-limits fuse guard requires `meter_enabled = true`.
- **Live hardware validation (`emaldo-battery`, SE4).** `0x0FB2` tracked
  49.98–50.01 Hz; forced on-wire 3-phase writes took 100.0 ms min / 110.3 ms
  median / 112.3 ms p95; a live `fcr-d-up` −450 W prequalification passed
  (100 % availability, ~456 W AC on the clean meter plateau); a real 15 min
  1000 W `mFRR Up` window ramped up/down cleanly, exported ~450 W at the
  meter, handed back to the planner at 0 W, settled once (280.9 Wh), and
  POSTed the settlement batch over the authenticated webhook.
- **Tests.** 827 app tests (including OCPP phase-cap / pause / stall recovery,
  3-phase PTY fast-lane no-preread, forced-bus benchmark writes,
  prequalification DC/AC scoring, standby-aware availability, write deadband,
  DP headroom/mFRR/no-sleep, uplink HTTP and settlement CSV) + 39 `bridge`
  crate tests; clippy `-D warnings`, rustfmt, JS syntax check and ARMv7
  cross-check all pass.

## v0.31.2 — 2026-12-19

Patch release: two driver-mode safety fixes around active BAK polling — the
driver no longer sends power setpoints while battery packs are missing or
stale, and no longer re-closes a pack's charge switch blindly when its
protection data is tripped or absent.

- **Hold zero on missing or stale active BAK seats (#60).** A live meter or
  UI update used to keep the shared telemetry timestamp fresh even when one
  or all battery packs had gone silent for over 30 s. Active polling now
  tracks every discovered or reporting seat (plus optional
  `hardware.expected_bak_seats` at startup) and checks each seat's 30 s
  freshness individually. While any known seat is missing or stale, the
  policy holds 0 W through the safety path (retrying unverified stops and
  keeping the Sleep heartbeat alive), and the setpoint write path rejects
  non-zero requests while still allowing 0 W.
- **Check BAK protection data before charge-MOS reassertion (#61).** Packs
  open their charge MOS on power cycles, but also on protection events. The
  automatic `D3 05` re-assert now requires an explicitly present, all-zero
  protection block (BAK block 10) from every known seat in the current poll,
  plus valid current/SOC/state data, positive pack and cell voltages, charge
  temperatures within limits and SOC below the hard stop on the target.
  Faulted reports still feed telemetry, a veto does not consume the 60 s
  retry interval, and passive listening and read-only mode never transmit.
- **Automated tests.** Added end-to-end coverage of the policy bank
  watchdog (with fake MCU switch files and a recording actuator), the
  charge-MOS dispatch loop (rate limit, veto/retry, read-only and Sleep),
  and protection-block decoding.

## v0.31.1 — 2026-12-18

Patch release: an external OCPP charger that reports no car connected is no
longer asked to start every minute — a Zaptec answered each of those
requests with a StatusNotification and an audio alert.

- **No start requests without a car.** When the charge point reports a state
  no car can charge in (`Available`, `Faulted`, `Unavailable`, `Unknown`),
  the controller holds with the reason "No car connected" instead of
  sending `SetChargingProfile` + `RemoteStartTransaction` every 60 s for
  as long as there is fuse room (no transaction begins while no car is
  there, so the start retry never stopped). A charge point that has not
  reported any state is trusted as before, and a running transaction is
  managed as before.
- **Timestamped OCPP log.** The lines for commands sent, messages received
  and connect/disconnect now carry an RFC3339 timestamp, the sent frame
  and the received payload (MeterValues cut to 300 chars), and each
  decision change is logged, so an alert at the wall box can be correlated
  with what was on the wire.

## v0.31.0 — 2026-12-18

Minor release: an external car charger over OCPP 1.6J (off by default),
driver-controlled battery heat-film warming behind a "Battery is outside"
switch, and the EV/OCPP settings gathered into their own tab.

- **External car charger over OCPP 1.6J (off by default).** The driver can
  act as an OCPP central system on the LAN: an external wall box (Zaptec
  Go/Go2/Pro and other OCPP 1.6J charge points) connects to it, and the
  driver starts and stops it and sets its current from the grid meter, the
  main fuse and the battery. Off by default (`policy.ocpp_charger.enabled`)
  and not yet field-tested on real hardware. Ported from klaparp's OCPP
  commits and adapted: an `/api/v1/ocpp` admin API, an Overview status card,
  a charge-point password, charge speed (A per phase) and phase settings, a
  "who gets fuse room first" priority (battery or car), and an option for
  whether the charger's draw passes the grid meter the battery reads.
  Protocol fixes from Zaptec's OCPP documentation — ChangeConfiguration at
  boot (the Go defaults MeterValueSampleInterval to 0), TriggerMessage during
  sessions, connector-0 status kept apart, refused calls logged, RemoteStop
  rate-limited, a WebSocket close frame on disconnect, and the charge point's
  request path (its serial) logged at handshake.
- **OCPP: an unmetered charger is still counted, and the settings stick.**
  When the wall box is on a separate metering point the grid meter cannot
  see, its own reported current joins the fuse watch and its power is added
  to the shown grid and house figures, so the totals and the fuse limit stay
  truthful. The settings save now posts the charger block before the form is
  re-read, so un-ticking "draw passes the grid meter" — and typing a new
  charge-point password — is no longer reverted.
- **Battery heating (heat film) with a "Battery is outside" switch.** Under
  the driver nothing commanded the packs' heat films (the vendor app's
  temperature balancer is stopped), so an outside battery in winter would
  never warm itself — LFP cells cannot be charged below 0 °C. The driver now
  runs its own guard: it warms the films while the coldest pack is below a
  threshold and releases them once warm (hysteresis + rate limit), through
  sleep as well. The switch defaults to on for an outside installation — the
  guard only heats when the packs are genuinely cold, so it stays idle inside
  — with a manual on/off mode and a bounded `probe heat-film` test.
- **EV settings get their own tab.** The EV charger settings (main fuse,
  fuse margin, phases, charge mode and the external OCPP box) move out of
  Base information into a dedicated "EV charger" tab structured like Solar,
  with its own Save button and a `/settings/ev-charger/` deep link; "EV
  charger present" moves to Base information → General, and the tab hides
  while no charger is configured.

## v0.30.0 — 2026-12-17

Minor release: safety hardening of inverter control and battery CAN
telemetry, price and SOC accuracy fixes, an optional price forecast for
Finland, and a plan chart that matches the planner.

- **Control: verified zero before non-zero setpoints.** At startup, after
  Sleep and on inverter reattachment, every configured inverter port must
  read back zero before the first non-zero request is admitted; an
  incomplete check blocks the request with `STOP_ZERO` and retries next
  cycle, so a silent port can no longer miss a command its neighbours act
  on.
- **Fuse: the charge ramp restarts after a charge-MOS veto.** When a pack's
  open charge MOS zeroes the request through derating, the fuse ceiling is
  cleared, so charging resumes with a fresh bounded ramp on the next new
  meter sample instead of jumping back to the pre-interruption level.
- **CAN: framed BAK basic reports are validated before use.** Length,
  XOR/sum checksum, CR terminator and a sane SOC (≤ 10000 hundredths) are
  now required on both the passive and polling paths; damaged replies are
  rejected instead of becoming battery samples.
- **CAN: battery bank SOC keeps its hundredths.** Packs aggregate at
  hundredths-of-a-percent instead of whole percent, so the weighted bank
  mean no longer loses fraction (about 55 Wh on a nominal 15 kWh bank),
  and reserve-threshold cycling reacts to the real deficit.
- **CAN: silent seats are tracked through empty polls.** A seat missing
  from discovery keeps its `can.stuck` evidence, the diagnostic snapshot
  updates on empty passes, and recovery is announced only when that
  cabinet and seat actually report again.
- **`probe mcu-reset` honours the read-only master switch.** With
  `--read-only` or `writes_enabled=false` it now refuses before opening
  the port and exits `2` (`WOULD-WRITE`), like `probe can-reset`.
- **extpv: SunSpec reads follow declared model lengths.** The register
  map is walked model by model with checked addresses and a bounded
  number of reads, so devices whose layout differs from the stock
  SolarEdge map (e.g. SMA Tripower) are read correctly without
  out-of-range requests.
- **prices: cached days are validated and follow clock changes.** A cached
  day file is reused only when its delivery area, date and market currency
  all match, so one market's numbers can no longer pass for another's, and
  the refresher picks up DST/clock changes while it is running.
- **The plan chart's dashed battery line now matches the planner.** It
  subtracted only the energy delivered, without the discharge loss or the
  standby draw, so a plan that empties the pack to a 7 % reserve was drawn
  ending near 10 % (and a planned charge was drawn too full). The DP plan now
  states the level it expects at the end of each slot (`soc_end`) and the
  chart draws that. For planners that do not say, the chart applies the
  configured round-trip loss, split evenly over charge and discharge.
- **Zoom on the plan chart.** A "Zoom 24 h" button next to the day buttons
  shows 24 hours (6 back, 18 ahead) on a chart twice as tall. Dragging and
  clicking a time work as before; a day button leaves the zoom.
- **Idle and self-use bands run the full height of the plan chart**, like
  the sleep band. At half height they stopped in mid-air on the taller chart.
- **Optional price forecast for Finland (off by default).** For the quarters
  Nord Pool has not published yet the planner assumes the median of the last
  days, which lags a change in the weather by about a week. With
  `prices.forecast` set to `nordpool-predict-fi` (Settings, Spot prices,
  "Price forecast"; area FI only) those quarters take the open
  [nordpool-predict-fi](https://github.com/vividfog/nordpool-predict-fi)
  forecast instead, which is built on wind, temperature, nuclear outages and
  import capacity. Its hourly prices are read without their 25.5 % VAT and
  go through the tariff like any spot price. The forecast also carries the
  horizon past the day after tomorrow, up to `price_extend_hours`. Measured
  on 24 Nov - 18 Dec 2026: hourly error for the day after tomorrow 3.5 c/kWh
  against 7.6 c/kWh for the median, better on 20 of 23 days. The battery
  downloads one file from GitHub every 3 hours, keeps the last one across a
  restart, and goes back to the median when the file cannot be fetched or is
  older than 36 hours. Other areas and the default are unchanged.

## v0.29.2 — 2026-12-16

Patch release: clearer diagnostics and exit codes for `lce probe can-reset`
after a live run returned `off_ack: 0, on_ack: 1` on a stuck seat.

- **Full seat-power replies + mid-OFF liveness probe.** `can-reset` now
  records the full CAN type-2 reply payloads (`off_reply`, `on_reply`)
  alongside `off_ack`/`on_ack`, and polls `7C 01` midway through the 5 s OFF
  window (`off_probe_reported`). If the seat still answers while supposedly
  off, OFF was definitively rejected/ignored; if it stays silent, the report
  states explicitly that silence is inconclusive on an already-stuck seat
  (`0x00` can be either a cabinet reject/interlock or a power-state echo) and
  recommends capturing raw CAN (`candump`) to inspect the reply DLC/bytes.
- **Exit codes.** `--read-only` / `writes_enabled=false` now exits `2`
  (`WOULD-WRITE`, nothing sent) instead of `0`, and any OFF or ON reply whose
  first byte is not `0x01` (the vendor's `"cabinet operation fail"` condition)
  exits `1` with a specific stderr diagnostic.
- **Emulator.** `fake_bms.py` gains `BMS_REJECT_OFF` to simulate `[00]` OFF
  replies on selected seats; both the accepted-OFF and rejected-OFF paths
  (stuck and healthy seats) are verified on the ARM QEMU bench.

## v0.29.1 — 2026-12-16

Patch release: non-Bmtp battery-seat recovery (`lce probe can-reset`) for live
units whose sidecar Bmtp server is silent, plus emulator support and hardware
notes.

- **`lce probe can-reset CAB SEAT`: power-cycle a stuck cabinet seat over CAN
  type 2.** On live sidecars (`mcu_driver.ko` on UART2 + `/dev/mcu1`), the
  Bmtp server is silent (`probe mcu` times out on `0x1000–0x1012`), so
  `probe mcu-reset` (`0x000b`) cannot get an ACK. This implements the vendor's
  other recovery path (`hermes.ResetModule` → `BatteryHub.RestartBattery` →
  `cabinet.toggleBattery`, confirmed against `/root/bin/cabinet`'s
  `dinSetBatteryStatus`): CAN type 2 to `cab<<4` (`0x85010010` for cabinet 1),
  DLC 2, payload `[0x00, mask]` off → 5 s → `[mask, mask]` on (always sent) →
  7 s settle while polling `7C 01`, with `mask = 0x80 >> (seat-1)`. It checks
  the cabinet's `[0x01]` ACKs and reports `off_ack`, `on_ack`,
  `reporting_after`, and `battery_after` as JSON. It refuses to power-cycle a
  seat that did not answer type-5 discovery, requires `control.writes_enabled`
  (honors `--read-only`), and refuses to run while the vendor app,
  `/root/bin/cabinet` (`canapp`), or `lce-driver.service` is active. Note that
  packs open their charge MOS on power cycle (re-closed by the driver when
  writes are armed) and seat power cuts can leave pack contactors open on some
  hardware.
- **Emulator & docs.** `fake_bms.py` answers CAN type-2 seat power commands
  with `[01]` ACKs and models seat power plus `BMS_STUCK_SEATS` (enumerates on
  discovery, silent on `7C 01` until power-cycled), verified end-to-end on the
  ARM QEMU bench. `docs/BMTPSDK_WIRE_FORMAT.md` adds §8c for the CAN type-2
  wire format and expands §8b with the live sidecar sysfs/Din vs Bmtp caveat.

## v0.29.0 — 2026-12-16

Minor release: gated battery-module recovery (`lce probe mcu-reset`) using the
vendor's Bmtp `ResetModule` (`0x000b`) command, reverse-engineered from the
vendor app's `cloudr` routes and verified live in the emulator.

- **`lce probe mcu-reset INDEX|mcu`: soft-reset a stuck battery module through
  the housekeeping MCU.** A pack that enumerates on CAN but stops reporting
  basic data (flagged as `stuck` by the CAN poller) can now be reset with the
  exact vendor command: Bmtp `0x000b ResetModule` with the 2-byte payload
  `[Module, Index]` (`01 <idx>` for a battery pack, `00 00` for the MCU),
  expecting the empty `ResetModuleRsp` ACK (a bare `0x00` status byte is also
  tolerated). `INDEX` is the 0-based Bmtp pack index (`0..=2` for CAN seats
  1..3, so CAN seat 2 → `lce probe mcu-reset 1`). The command is gated: it
  refuses to run while the vendor app or `lce-driver.service` owns the MCU
  UART, keeping the single-outstanding-request link free of interleaved
  frames. The stuck-seat CAN warning now prints the exact recovery command.
- **Protocol & emulator updates.** `mcu_proto` gains `CMD_RESET_MODULE`
  (`0x000B`), payload/response helpers, and PTY end-to-end tests against the
  captured frames; `docs/BMTPSDK_WIRE_FORMAT.md` §8b documents the confirmed
  wire format, `cloudr` call chain, and index mapping; `fake_mcu.py`
  acknowledges `0x000b` with the empty `ResetModuleRsp` payload, and the
  emulator sandbox serves the global-config list and MQTT broker-auth
  endpoints.

## v0.28.1 — 2026-12-15

Patch: raw CAN frame capture in the diagnostics, so an addressable-but-silent
battery module can be told apart as alive-but-stuck versus genuinely dead.

- **Raw CAN frame capture in `probe dump` and `probe can-poke`.** A seat that
  only answers addressing/discovery (a module stuck in a bootloader, or one the
  cabinet bridge answers for) looks identical to a live one in the summary —
  both can report `answered: true` yet `battery: null`. `can-poke` now returns a
  bounded sample of raw frames (`id:payload` hex) so a non-reporting module's
  payload decides whether it is alive-but-stuck or genuinely dead, and
  `probe dump --section can` now buckets up to six raw frames per source.

## v0.28.0 — 2026-12-15

Minor release: Store diagnostics and safety (a `powerstore` profile, a
family-aware `--zero-setpoint`, `probe dump` and `probe can-poke`), plus the
policy sell-or-keep / damped house-following work from #47 and the current-limit
hold-off fix from #48.

- **A `powerstore` hardware profile.** Setting `hardware.profile = "powerstore"`
  now supplies the BST Power Store layout in one switch — inverters on
  USB0/USB2/USB3 at slave 0xFF, the register family pinned to `bst`, the b-sensor
  grid meter enabled, and CAN_BMS polling enabled (the Store's battery truth is
  the CAN bus, and closing the charge-MOS so charging actually flows depends on
  it). Without it a Store owner had to set family, slave, ports, `can_poll` and
  the meter by hand. Any explicit field still overrides the profile, and the
  default `powercore2` Core profile is unchanged. The three inverter ports are
  listed positionally (port i drives phase i), matching the Core convention; the
  Store's physical phase wiring is not yet confirmed on a live unit, so a phase
  mismatch is corrected with `policy.phase_balance.inverter_phases`.
- **`--zero-setpoint` is now family-aware.** The systemd `ExecStopPost`/
  `ExecStartPre` fail-safe only ever wrote the HiSolar `0x0FD8` block, so on a
  Store a stopped or crashed driver left a latched `0xFE1D` steering the
  inverters — a BST `0xFE1D` holds its value across a driver restart (confirmed
  on a live Store). The fail-safe now zeroes the correct register per family
  (HiSolar FC16 `0x0FD8`, BST FC06 `0xFE1D`), matching the in-process dead-man
  and the startup zero-verify, which were already family-aware.
- **`lce probe dump`: a model-agnostic register + CAN snapshot.** Auto-probes
  each port's family/slave, reads that family's standard register catalog, reads
  the grid meter, and captures SocketCAN in parallel so pack current is logged
  alongside the register windows. Replaces the per-owner `--rs485-read` recipe
  with one reproducible artifact (JSON) for mapping registers on models we do
  not own, and surfaces which BMS modules actually enumerate on the bus. The
  catalog lives in `regs::{probe_table,inverter_catalog,meter_catalog}`; a new
  model is one entry. The CAN capture now also reports every raw CAN id seen
  (`can::Summary.by_id`), not just reassembled DIN messages — so a module that
  has dropped off the bus entirely is distinguishable from one that is present
  but not sending cell reports.
- **Unbounded power limit is flagged at startup.** With `charge_limit_w`/
  `discharge_limit_w` at 0 (no limit) the effective cap is the 10 kW hardware
  ceiling, which is near a full-C rate on a small Store; a default-config test
  would otherwise push full power silently. The driver now logs a warning when
  writes are live and a limit is unbounded. Semantics are unchanged (0 is still
  a legitimate "no limit" for a large bank).
- **`lce probe can-poke CAB SEAT`: active, read-only BMS seat probe.** Sends the
  type-5 discovery broadcast and a `7C 01` basic-data request aimed at one
  cabinet/seat (tunnel address `(cab<<4)|seat`), then reports whether that seat
  answers and which source addresses did. Diagnoses a dropped module — addressable
  on the bus vs fully silent — without a power cycle. Sends no control frames (no
  charge-MOS, no current-limit), so it cannot change battery state. Diagnostic
  only; driver/app must be stopped.
- **With selling on, a discharge sized to the house follows the house.**
  The DP planner now marks each discharge slot as house-sized or as a sale
  (`sell_w` in the plan). Only a planned sale keeps its planned power; a
  house-sized slot follows the measured house load, as it does with selling
  off. Before, every discharge slot held the forecast power with selling on
  and exported what the house did not use (seen live: 1.6-2.3 kW sold at
  spot in quarters planned to cover the house). Planners that do not mark
  their slots behave as before.
- **Sell or keep, per quarter.** The DP plan carries what a kWh sold now
  earns (`sell_eur_kwh`) and the export price a sale has to beat
  (`keep_eur_kwh`: what the plan otherwise gets out of that kWh later, plus
  wear). `policy.sell` in the state holds the comparison and a sentence for
  the running quarter, fixed at the quarter's first plan.
- **House-following is damped.** A slot that covers the house (Discharge
  with selling off, SelfUse) set "grid minus battery reading" outright on
  every tick. The battery reading is DC power and trails the meter, so each
  correction overshot: live, successive setpoints of -2651, 0, -3626, 0,
  -3880 W and the grid swinging between 1.7 kW import and 3.7 kW export.
  The estimate is now only the starting point; after that each tick moves
  the last setpoint by 30 % of what the meter still shows. Tested against a
  model of the unit with late readings and slow inverters.
- **A running quarter is not flipped by a near tie.** Late in a peak the
  pack cannot cover, which quarter to skip is close to a tie, and a replan
  inside the 15:30 quarter stopped a discharge after one minute and the next
  replan restarted it five minutes later. The DP planner now gets the
  setpoint the slot already runs on and keeps that kind of action (charge,
  discharge, rest) unless another is better by more than 0.05 EUR over the
  plan. A replan at a slot boundary is unaffected.
- **The bleed estimate waits for the battery to settle.** The inverters'
  start-up draw (150-300 W for the first seconds after a wake-up) and the
  ramp after a setpoint change were sampled as standing bleed: the estimate
  went from 78 W to 150 W in one wake-up, which is what tipped the plan
  above (and the 160 W of 12 Dec). Samples are now skipped for 60 s after a
  wake-up and 30 s after a setpoint step.
- **Low-cell discharge derating starts at 3100 mV, not 3300 mV** (new
  default; a stored `derate.cell_derate_high_mv` is kept). LFP cells read
  3.20-3.25 V under a few kW of load even when nearly full, so every
  discharge was cut (seen live: to 88 % at 92 % SoC). The taper to zero at
  `cell_empty_mv` (2900 mV) is unchanged.

## v0.27.0 — 2026-12-14

- **BST (Power Store) driver now reads and steers the inverters.** On a Store
  the port-attach probe still only tried the HiSolar setpoint block `0x0FD8`,
  which a BST unit never answers — so no inverter port attached, the family
  auto-probe and the BST write path had nothing to fan out to, and a policy
  charge wrote nowhere (the technical panel showed "inverters: –"). The
  attach probe is now family-agnostic: it tries the HiSolar block **and** the
  BST telemetry block `0xFE06`, keeping any port where a Modbus slave answers
  (even with an exception), so a Store attaches exactly like a Core.
  `poll::read_once_bst` also now decodes the `0xFE06` block into named
  per-inverter fields — grid frequency (`0xFE13` x0.01) and phase voltage
  (`0xFE11` x0.1) — instead of only flagging the inverters running; the
  power-like registers (`0xFE14`/`0xFE15`/`0xFE1A`/`0xFE1B`) read close to the
  *commanded* setpoint on the discharge side and stay at 0 until a measured
  register is confirmed, so the pack truth remains the CAN BMS. Field offsets
  live in `regs::bst_field`, documented in docs/REGISTERS.md "BST". Also
  corrected REGISTERS.md: the BST AC unit on the vendor's AC port (slave 0x10)
  is V1..V3 + frequency only, **not** the grid CT — the grid meter is the
  usual b-sensor on the meter port.

- **New "Patient" planner (ported from Hannes Westman's klaparp fork).** A
  forecaster-based Simple variant that keeps the battery's energy for the
  most expensive hours: when a higher price comes later in the horizon, it
  holds a sale back and runs the house from the grid in the meantime
  (`Intent::Hold`), and it counts the house load an idle battery-run slot
  draws so it never sells energy the house is about to use. As part of the
  same port, a dear slot is never put to sleep in the Simple/Patient
  planner — a sleeping inverter leaves the house on the grid and strands the
  battery through the peak. In Westman's repository this is the
  **`simple_forecast`** planner, labelled **"History based predict"**; we
  renamed it **Patient** (`patient` in config, MQTT `policy/mode` and the
  web/HA selectors) to fit our Quick / Simple / Optimal naming. Plain Simple
  and every other planner are unchanged. See CREDITS.md for the mapping.

- **Sleep phases are visible in the plan chart's history.** History
  samples now record the policy's sleep state (`"sleep": true` while the
  inverters are off), and the Plan page shades recorded sleep spans with
  the same band the plan uses — so the zero lines and the missing PV in
  a quiet-hours stretch read as intentional, not as lost data. Recorded
  from this build forward; older samples predate the flag.

- **A power limit of 0 means "no limit" everywhere, in both directions.**
  0 is the default for `charge_limit_w` and `discharge_limit_w`. With hard
  limits (driver role) it already became the 10 kW ceiling. Without them the
  planners read 0 as 3000 W while the code that runs a slot read it as 0 W,
  so a planned discharge covered nothing and a self-use slot stored nothing;
  a manual charge used 3000 W. All readers now go through
  `PolicyConfig::charge_limit()` / `discharge_limit()` (0 = the 10 kW
  hardware maximum). The backtest and `--plan` follow.

- **DP planner: no bleed while the inverters sleep** — the planner billed the
  measured standby bleed in every slot, also in the sleep runs where the
  inverters are off and the pack loses nothing. With a 160 W bleed the cost
  of holding a cheap night charge until the evening wiped out its gain, and
  a unit at its floor planned no charge at all. Resting in a sleep run now
  keeps the pack's energy.

## v0.26.0 — 2026-12-13

- **BST inverter family (Power Store) — dual-family driver with
  auto-detection.** The vendor's `inverters/bst` package was disassembled
  (SE4 User's Store report + our app binary): telemetry FC03 `0xFE06` x24,
  setpoint FC06 `0xFE1D` s16 sign-inverted, +-3600 W/phase, slave 0xFF,
  MPPT/battery-max unsupported. `hardware.inverter_family` defaults to
  **"auto"**: one read-only probe at startup (0x0FA0 on slave 1 vs
  0xFE06 on slave 255) picks the dialect — a Core keeps running HiSolar,
  a Store runs BST with no config edit — and the choice sticks for the
  process lifetime; an explicit family pins it. Writes wait until the
  family is detected, then go through the BST path (FC06 + decoded
  read-back verify, startup/dead-man zero, BST-shaped snapshot/
  rollback). HiSolar behavior is unchanged. The 24-register field decode
  is still TODO(live dumps). Layout documented in docs/REGISTERS.md
  "BST".

## v0.25.0 — 2026-12-13

- **The settings split continues; the setup guide stops leaking into the
  page.** The settings form is now **Base information**
  (`/settings/base/`), and the password and user accounts are
  **Authentication** (`/settings/authentication/`) — both new entries in
  the nav's Settings group, next to Setup and Solar. All EV settings are
  consolidated in the form's **EV charging** section (charger presence,
  fuse and phases are always there; the charge mode below them appears
  once a charger is configured), and the section tab in the form
  highlights while active. Latitude and longitude moved from Solar to
  **Location and prices**, next to the address lookup that fills them in.
  The role-pane pass
  no longer wipes the initial `hidden` of cards that manage their own
  visibility, so the setup guide (which read as "price area DK1" at the
  top of `/settings/setup/` even on an SE4 installation) now appears only
  when opened from its button, and then pre-filled with the current price
  area.
- **The grid company field explains what it asks for.** The owner of the
  grid you are connected to (nätägare / netselskab) — not the company that
  sells you the electricity; the help text under Base information →
  Location and prices and in the setup guide says so per country now.
- **Ports from Hannes Westman's fork (klaparp), 0.16.x:**
  - *MQTT:* `policy/mode` is a bare label from one writer (the retained label
    and the snapshot), not three writers with different encodings — HA's
    work-mode select stops erroring. "Quick" is the **greedy** model only;
    the simple planner reports as **"simple"** (new select option, settable
    via `set_mode`).
  - *Grid:* the meter's measured per-phase currents reach the UI
    (`grid_phase_a` on the live feed, alongside per-phase watts) — apparent
    current instead of W/230 V, which read a third low on inductive loads.
  - *Simple planner:* sells against what the stored energy cost (average
    grid price + wear per kWh taken in, PV surplus free) instead of the
    day's cheapest charge level, so an expensive day discharges when the
    battery was filled on a cheaper one; and the cheap-hours window is
    sized for 70% of the charge limit plus slack, with stepped catch-up
    tolerance (never at the use price) when the battery would otherwise
    not be full by the first expensive period.
- **The Plan tab shows what the planner actually plans.** The chart window
  extends past the published day-ahead into the plan's estimated tail
  (capped at the third day's midnight), a **3 days** toggle joins the span
  buttons, and the graph can be dragged toward the future as well as the
  past — as far as the planner's estimates reach. Self-use and idle slots
  now render as labelled bands instead of being invisible, so a plan of
  mostly non-power slots still reads as a plan. Defaults unchanged.
- **Setup → Solar is its own page.** `Settings → Solar` (`/settings/solar/`)
  holds coordinates, panels, MPPT inputs and the forecast model; the rest of
  the settings stays at `/settings/setup/`. Both are SPA routes with
  back/forward support, the nav sidebar has a Solar entry, and the strings
  table shows the installed kWp. The battery's MPPT inputs are now editable.
- **The setup guide remembers the address.** The address is stored with the
  coordinates (`solar.address`, written on geocode and on Apply) and
  pre-fills the guide, the location fields and the PV page on later visits —
  no more empty fields on an already-configured battery.
- **dp.rs regression test**: a plan may spend the sliver above the reserve
  but must never cross the reserve floor (documents the 2026-12-13
  production observation and the standby-draw economics behind it).
- `docs/API.md`: the firmware's `/bmt/*` cloud API uses AES-256-CBC with the
  product `app_secret` and a per-request `iv` (the phone app's RC4 scheme is
  a different generation); login exchange, endpoint inventory and base-URL
  drift documented. (Committed separately as
  "document battery to server communication".)
  bought, ten times the electricity tax plus a typical transfer fee. As a
  flat per-kWh cost it inflated each round-trip loss tenfold, so the
  planners saw no profit in ordinary arbitrage (e.g. 5 c at night against
  14 c the next evening) and planned no charging at all. Installs that
  picked the preset keep their stored value: check *Import markup* under
  Setup → Tariff.

- **Plan chart readable in the light theme** — the battery-level (SoC) line,
  its 0/50/100 % labels and the hour gridlines were drawn in the dark
  theme's fixed near-white and vanished on the light background; they now
  use the theme's text colour (`--fg`).

## v0.24.1 — 2026-12-12

- **The DP planner sees a price picture beyond the published day-ahead** —
  two new `optimizer` settings, both on by default. `price_profile_days`
  (7) builds a median spot-price profile per quarter of the local day from
  the last complete published delivery days in the price cache; the
  horizon's not-yet-published quarters (today's curve mirrored +24 h until
  Nordpool publishes) are filled from that profile instead of the mirror,
  and `price_extend_hours` (24) plans the same profile, level-adjusted so
  its mean equals the known horizon's mean, past the last known price — so
  the planner can hold a charge for a cheaper day after tomorrow instead of
  only valuing stored energy at the end-of-horizon mean. Validated in a
  shadow comparison over 48 winter days by SE4 User against his
  planning model built around exactly this longer price horizon: with
  identical inputs the algorithms match, and the whole measured difference
  came from the price picture. The profile needs at least three cached days
  (`price_cache_days` retention is always ≥ 31); below that the planner
  falls back to the mirrored curve. The greedy planner is unchanged.
  Extended prices are flagged `estimated` in the plan like the mirrored
  tail already was.

## v0.24.0 — 2026-12-11

- **Grouped navigation, icons and flow detail popups** — the nav is grouped
  into **Energy**, **System** and **Settings**, each entry with an icon, and
  clicking a node in the flow diagram (illustrated or simple) opens a live
  detail card for that component: battery, grid, load, solar or EV. The
  System page is renamed **Updates & Logs** and the Settings page **Setup**,
  so no group repeats one of its page names; the bridge-only Configuration
  card on the Updates & Logs page stays out of the driver view. Adapted
  from the klaparp fork's UI.
- **Dark and light themes for the web UI** — the page now follows the OS
  (`prefers-color-scheme`) by default and can be forced dark or light with the
  new `web.theme` config key (`"system"` is the default; Setup → General →
  Theme). The stylesheet's colours are CSS custom properties with a light
  palette override keyed on `data-theme` on the root element, so the sign-in
  page follows the theme too (ported from Hannes Westman's fork).

- **The whole state on MQTT once a minute** — a slow schedule publishes every
  measurable value in the telemetry state as `<prefix>/<path>` (arrays of up
  to 32 scalars split per element: per-pack cell voltages, per-phase meter
  values, per-inverter detail), and Home Assistant gets auto-generated
  `diagnostic` entities for everything the hand-written entities do not
  already read. The realtime schedule is unchanged; the snapshot is the slow
  layer for values that change slowly or that no dashboard needs at 1 s rate
  (ported from Hannes Westman's fork).

- **MQTT commands can require a token** — `mqtt.command_token`: when set,
  every command on `<prefix>/cmd/#` must carry `"token": "<secret>"` in its
  payload or it is refused on `resp/<cmd>` (and logged to Events) without
  reaching the command handlers. Empty (the default) keeps the previous
  open behaviour. Without it, on a broker without ACLs, anyone who can
  publish can steer the battery — set a token or lock the broker down.
- **Phase split follows a re-attached inverter** — the balancer's
  `inverter_phases` is defined in `hardware.inverter_ports` order, but a
  port re-attached by the 30 s re-probe lands at the end of the bus list,
  so the split could drive the phases apart until a restart. The map is
  now re-keyed by port path before every split write
  (`phasebal::resolve_phase_map`); ports the configured list does not name
  keep their attach index.
- **Chunked HTTP bodies are de-chunked on bytes** — `https_get` converted
  the response to UTF-8 before cutting the chunk framing by byte offsets;
  an invalid byte inside the body shifted every later offset, so a slice
  could land mid-character and panic the driver (seen as a flaky
  grid-owner test against the live Energi Data Service). The framing is
  now cut on the raw bytes and UTF-8 is decoded once, after.
- **Grid energy per quarter-hour, and ending each one at zero** — where the
  bill nets bought against sold inside the settlement period (Finland: per
  quarter-hour), only the net of each quarter-hour costs anything. The
  5-minute history averages hide what happens inside one, so the driver now
  keeps a 48-hour table from every meter sample (`grid-slots.json`,
  `GET /api/v1/grid/slots`): energy bought, energy sold, the net, and the
  share of the quarter-hour in which the battery was following the house.
  History shows it with a summary of how the quarter-hours that aimed at
  zero came out. New opt-in `policy.slot_balance` (Setup → "End each
  quarter-hour at zero"): while the battery covers the house or stores the
  PV surplus, the setpoint gets an offset of `-net so far / time left`, so
  what a load step imported before the battery caught up is exported again
  before the quarter-hour ends (and the other way round). It acts from
  `start_after_secs` (300) into the quarter-hour until `stop_before_secs`
  (30) before the end, limited to `max_correction_w` (1000). Charging,
  selling, idle and sleep slots are left alone; the discharge and charge
  limits, the reserve and the fuse guard still hold. Status carries
  `meter.slot_*`, `policy.zero_aim` and `policy.slot_balance_w`.
- **Battery power shared by the load on each phase** — new opt-in
  `policy.phase_balance` (Setup → "Battery power per phase"). The three
  inverters are one per phase and until now always got the same third of
  the setpoint, so with an uneven house load the battery exported on the
  light phases what the house imported on the loaded one: the phase sum was
  zero, but a meter that counts each phase by itself (the driver's own
  daily counters among them) saw export and import at once. With it on,
  the policy still decides the total, and a slow loop on the grid meter's
  per-phase power moves it between the inverters until all three phases
  read the same (`offset -= gain * (phase - mean)` per meter sample). No
  inverter is run against the direction of the total, the per-phase
  register limit holds, and without a fresh meter or with fewer than three
  inverters attached the equal split is written as before.
  `inverter_phases` tells which meter phase each inverter port feeds.
  Status carries `policy.phase_setpoints_w`; the journal line of a split
  write reads `(a / b / c W on the phases)`.
- **Load forecast follows the outdoor temperature** — new
  `policy.optimizer.load_temp` (`enabled`, `w_per_degree`, `below_c`; off by
  default, *Settings → Planner*). With it on, the driver keeps an hourly
  outdoor temperature series for the configured location (Open-Meteo, past
  days and forecast in one request, cached as `outdoor-temp.json`), removes
  the heating share from the recorded load before learning the weekday
  profile, and adds the heating share of the forecast temperature to each
  planned quarter-hour. A cold snap raises tomorrow's planned load, a mild
  spell lowers it. Samples without a known temperature are left out; with no
  usable temperatures the plain profile is used.
- **Plan tab: expected house consumption** — a line under the status shows
  the kWh the plan counts on for the rest of today and for tomorrow
  (`policy.load_forecast` in the telemetry), the forecast outdoor temperature
  when the heating term is in use, and whether the figure is learned or the
  current load held flat.
- **Takeover docs: the SSH watchdog is installed offline, and the Wi-Fi
  route carries a version warning** — USB.md step 5b now writes
  `net-helper.service` onto the disk (enabled via symlink, the stock
  `ssh.service` symlink removed): some units ship without `ssh.service`
  enabled at boot, so SSH was down after the first reboot and the cabinet
  had to be opened twice. The Wi-Fi (`dc_act`) route is documented as
  working only up to the 2.35.x line — app v2.35.7 changed the gateway
  path and breaks it, and Finnish/Swedish units currently run v2.35.7+.

## v0.23.0 — 2026-12-10

- **Flow diagram numbers: watts, amps or cost per hour** — `web.flow_unit`
  (default `"watt"`) restyles every flow figure from one setting:
  `"ampere"` reads them at 230 V (`600W` → `2.61 A`), `"cost"` reads what
  the flow costs per hour at the current quarter-hour price in the shown
  currency (`1.45kr/h`, or `€/h` when prices are shown in euros). The
  sign-in page, the Overview and the e-ink panel all follow it; the panel
  font gained `/` and `€`.
- **The sign-in diagram draws the car** — `/api/v1/live` now carries
  `ev_w`/`ev_enabled` and the current slot's price, so the EV node appears
  there too; until now the car's watts sat invisibly inside `load_w`,
  inflating the house number.
- **New switch: `web.live_without_login`** — set to false and
  `/api/v1/live` answers nothing before a login, so the sign-in page shows
  no diagram at all: whether the figures may be seen before logging in is
  now one general choice instead of a per-figure judgement.

## v0.22.0 — 2026-12-10

- **Overview: illustrated power-flow diagram** — the energy-movement view is
  now a diagram with images for grid, solar, battery, house and EV
  (`web.flow_style: "illustrated"`, the default). Set it to `"simple"` to
  keep the previous line-icon style.
- **Plan tab: plugin planners appear in the Mode list** — a build with a
  plugin planner applied (`policy.optimizer.planner`) no longer leaves the
  selector with no matching option and an empty chart; every planner from
  `/api/v1/planners` is offered, and plan messages use the planner's own
  label.
- **Plan tab: Auto and the manual modes keep the recorded chart** — the
  chart is no longer cleared for modes that make no plan; it now draws the
  recorded part (prices, battery power, PV, SoC) and says that nothing
  right of "now" is predicted.
- **Plugin planners describe themselves** — `Planner::description()` in
  lce-planner-api (empty by default, not breaking); `/api/v1/planners`
  carries it and the Plan tab adds one line per plugin planner under the
  built-in explanations, in the planner's own words.
- **Plan tab: the right apply label** — the apply message named every
  planner but dp "quick plan"; it now uses the planner's label (Simple
  plan, a plugin's label).
- **The host chooses which planner the Plan tab recommends** —
  `web.recommended_planner` (a planner id, default `"dp"`; configs saved
  before the field load as `"dp"`). `/api/v1/planners` also returns
  `"recommended"`, and the Mode list and the explanations mark that
  planner. Empty, or an id that is not registered, marks none. See
  `docs/PLANNER_PLUGINS.md`.

## v0.21.0 — 2026-12-10

- **Flow graphic: watts below 1 kW** — the energy-movement diagram labels
  now show `626 W` instead of `0.6 kW` whenever a value is under 1 kW
  (same rounding as before at and above 1 kW).
- **Flow graphic: the EV node stays hidden** — `hidden` is not an IDL
  attribute on SVG elements, so the EV node never unhid once hidden; it now
  toggles the `hidden` content attribute and appears when EV charging is
  enabled and active.
- **Night idle doze** (daylight gate): after dark an awake unit with nothing
  to do — no plan action, no override, no forced charge — no longer idles at
  the inverters' ~170 W standby until the next planned sleep slot; the gate
  dozes it (`doze: night idle …`) after `doze_delay_secs` and wakes it for
  work, a schedule override, or the pre-wake window of the next non-sleep
  slot. Probing is skipped at night (PV is zero by definition). Found live:
  the battery burned ~164 W for hours every night in 0-action plan slots.
- **The DP planner now prices the inverters' standby draw** (`idle_cost_w`,
  passed from `sleep.doze_pv_w`): every awake slot — acting or idling —
  costs its overhead at the slot's import price, while slots in a sleep run
  (≥ `sleep_min_slots` idle, PV-free) cost nothing. Micro-arbitrage that
  only breaks even against the standby, and pointless 0-action slots, lose
  to Sleep on the planner's own account instead of keeping the inverters
  awake all night to earn single-digit cents. Also exposed to external
  planners as `PlannerInput.idle_cost_w` (serde default 0 = legacy
  behaviour).
- **Reserve recharge: no more setpoint flip-flop.** The pack SoC reading
  jumps in coarse steps (the bank average of per-pack integer percentages —
  13.667/14.000/14.333 …), and at a step boundary it can flap with the
  charge current. The depth change altered how many cheap quarter-hours the
  cycle wanted, flipping the charge decision every tick (live-observed
  +500 W/0 W limit cycle for a whole quarter). The cycle now pins its
  `wanted` count once, at cycle start.
- **Planner vs. reserve reconciliation**: when the reserve recharge is
  enabled, the planners' discharge floor no longer dips `reserve_margin`
  below the user reserve. Previously the DP sold energy down to
  reserve − margin at expensive quarters while the reserve recharge bought
  it back up — energy churn for nothing. (Disable the reserve recharge to
  get the dipping behaviour back.)

## v0.20.1 — 2026-12-09

- **Lower CPU load** (ported from Hannes Westman's fork): MQTT state topics
  are now deduplicated per topic — an unchanged value is resent only after
  60 s (so late subscribers still get it) — and the publish loop coalesces
  the several-updates-a-second telemetry to one publish a second of the
  newest state (his measurement: 2550 → 161 publishes/minute). Telemetry
  also no longer clones the whole state for a caller that only applies an
  update. The web TLS server now issues session tickets so a returning
  browser skips the costliest part of the handshake on the 1-core CPU.
- **Daylight gate: one PV thermostat for the inverter switches.** The two
  mirrored halves — waking a planned sleep onto strong PV (`PvWake`) and the
  new dynamic PV-underrun doze — are now a single `DaylightGate`: above
  `wake_pv_w` (300 W) the PV is worth running the inverters for, below
  `doze_pv_w` (150 W, under their ~170 W overhead) an idle unit only pays
  the toll for nothing, and in between the gate keeps its state so clouds
  and dawn/dusk do not flap the contactors. While the inverters are off the
  MPPTs cannot measure, so the gate samples hourly probes (`probe_secs`,
  storing any surplus it finds); any plan activity, a schedule override, the
  pre-wake window of the next non-sleep slot, or `daylight = "awake"`
  keeps/puts the unit awake. Doze arming needs `doze_delay_secs` (5 min) of
  continuous underrun.
- **Dead-man no longer cuts a steady setpoint** (found live on the battery):
  the policy re-sends an unchanged setpoint only every `keepalive_secs`
  (300 s default) while the setpoint dead-man fires after `deadman_secs`
  (120 s default) — so any constant-power phase (reserve recharge,
  emergency recharge, manual boost) was zeroed every ~2 minutes and then
  re-commanded, pulse-charging the pack. The dead-man now watches
  *decisions*, not writes: the policy pokes the liveness heart every tick,
  and only a genuinely silent caller is zeroed.

## v0.20.0 — 2026-12-09

- **`doh.emaldo.com` is now pinned with the other vendor names** (user
  report via ACCESS.md): the vendor-run DNS-over-HTTPS server the firmware
  resolves through was neither in the `/etc/hosts` pin nor in
  `vendor_block_addrs`. In bridge local mode it never resolved anyway (the
  pinned resolver forwards nothing else), and any DoH answer for the vendor
  names still pointed at the blackholed vendor IPs — but the name is now
  pinned too (`VENDOR_API_HOSTS`), the bridge TLS cert covers it so a DoH
  attempt is answered locally, and the standalone takeover steps in
  ACCESS.md pin it as well. Its own Cloudflare IPs are deliberately not
  blocked (shared anycast).
- **Reserve recharge** (ported from Hannes Westman's fork): instead of
  holding the battery exactly at its reserve with a trickle that the
  inverters' fixed losses mostly eat, the pack may sink below the reserve
  and is brought back in one go — in the cheapest quarter-hours within a
  wait window, or at once past a deeper band, without prices, or when the
  window ends. Configurable under `policy.reserve_recharge` (on by
  default, 500 W, 1 %/2 % bands, 120 min window); the fuse guard and hard
  limits still apply and sleep is off while a cycle runs.
- **Branding** (ported from Hannes Westman's fork): the project logo and
  name now show on every page — large on the sign-in and first-run setup
  cards, small in the header elsewhere — and the name is editable in
  Settings (`web.brand_name`, served without login on `/api/v1/role` so
  the sign-in page can render it). Default: "Local Control for Emaldo"
  with the project icon; the name is rendered as text, never as markup.

## v0.19.1 — 2026-12-09

- **Startup setpoint zero-verify** (issue #23): `0x0FD8` stays latched in
  the inverters across a driver restart, and a cold boot can expose a
  latched value before any host has spoken Modbus. Before the first
  non-zero setpoint of a process reaches the hardware, the driver now
  zeroes the register on every inverter (FC16 block write) and verifies
  the block reads back 0; the result is logged per boot. Failures are
  logged loudly without stopping the requested write, which replaces the
  latched value anyway.

## v0.19.0 — 2026-12-09

Ports the additions from Hannes Westman's fork
(github.com/klaparp/local-control-for-emaldo — see CREDITS.md), plus web UI
fixes and this project's move to the local-control-for-emaldo organization.

- **Main fuse guard for battery charging** (ported from the
  `klaparp/local-control-for-emaldo` fork). A new `policy.fuse_guard` section
  lowers the charge setpoint so no grid phase exceeds a chosen share of the
  main fuse (default on: 16 A fuse, 80 % limit). It reacts within seconds —
  reductions are immediate, increases ramp at 1 kW / 10 s — and stops
  charging entirely without fresh meter data. The planner counts on a
  cautious recent-headroom figure, so plans reserve enough quarter-hours
  (`fuse.rs`). Settings → *Main fuse guard*.
- **DP planner: minimum spread counted once per cycle.** The minimum-spread
  hurdle used to be added to both charging and discharging, doubling it; it
  is now charged once, on the energy going in (`dp.rs`).
- **"Simple" planner** (ported from the same fork): charges whenever the
  price is low — the cheapest quarter-hours needed to fill the battery,
  never above the cheapest 30 % of a day — uses the battery only when the
  price clears `low + wear`, spread and losses, and otherwise keeps what is
  stored. For backup-power-first setups that don't chase the last cent of
  arbitrage (`simple.rs`). Selectable on the Plan page and in Settings.
- **External solar inverter reader** (ported from the same fork): a
  read-only Modbus TCP poller shows a second PV system on the Overview
  (`external_pv` in config, **off by default**). Growatt (input registers,
  both map variants auto-detected) and SunSpec/SolarEdge are supported; new
  brands plug in behind `ExternalPvKind` (`extpv.rs`, `extpv/growatt.rs`).
  Settings → *External solar inverter*.
- **Hardware tab (advanced).** A new *Hardware* tab, visible only with the
  *Advanced* toggle, shows everything the unit reports about itself:
  processor/memory/temperature/storage/network/processes (live, 5 s
  refresh), plus battery, packs, inverters, MCU, meter and CAN from the
  telemetry the driver already collects, and a cached software/packages
  report (`hardware/`). Read-only (`/proc`, `/sys`, a few query commands).
  Works in both roles; in bridge mode it is the machine part only. (Ported
  from the same fork.)
- **USB takeover guide: no more duplicated config lines.** The
  `sshd_config` and `authorized_keys` append steps are now idempotent, so
  re-running them — or running them against a unit that already has the
  settings — no longer duplicates entries (a duplicated `Port` line made
  sshd listen twice). Reported by Hannes Westman.
- **SSH watchdog.** The vendor stack has been seen to stop the ssh service,
  locking the operator out. `install.sh` now installs, enables and starts a
  second `sshd` under a neutral name (`net-helper.service`,
  `Restart=always`) that takes over the port whenever the stock one goes
  away; the takeover docs describe the same unit for manual installs and
  check it in the reboot verification. (Fix reported by Hannes Westman.)
- **MQTT username/password in the web UI.** The config and client supported
  them all along, but only the broker URL was editable; the first-run setup
  wizard and Settings → MQTT now have username and password fields (the
  password stays masked over the API).
- **VAT applied to the spot price (calculation fix).** Nord Pool day-ahead
  prices are wholesale and *exclude* VAT, but the tariff model treated them
  as VAT-inclusive — which netted out to no VAT at all on the energy
  component (import prices ~20-25 % low on the spot part; 20 % shaved off
  the spot when VAT-on-import was off). The model now adds VAT to
  `spot + markups` alike (`import = (spot + markup + spot_share) · (1 +
  VAT)`). Hour rankings are unchanged (the transform is monotonic), but
  absolute prices, savings estimates and EUR thresholds now match the bill.
  (Fix ported from Hannes Westman's fork.)
- **Plan graph: history, "now" marker, click/drag, spans, SEK prices**
  (ported from the same fork). The Plan tab's chart now shows recorded data
  (actual prices, battery power, SOC and PV) to the left of a red "now"
  line and the plan to the right; click the graph to read the price, power
  and battery level at a time, drag it to move along the time line (a "Back
  to now" button returns), and 48 h / 4 / 7 / 30-day span buttons widen the
  window. Recorded prices come from a new authenticated
  `GET /api/v1/prices/range` endpoint (per-day cache, up to 31 days back,
  tariff-adjusted "buying price"). Prices can be shown in SEK using Nord
  Pool's own EUR→SEK rate per delivery day (Settings → Prices → *Show
  prices in*; automatic for SE areas). Fullscreen toggle moved off the plan
  chart (it conflicted with click-to-select).
- **Emergency recharge fixes + timed emergency charge** (ported from the
  same fork). The absolute-min emergency recharge now latches: once it
  starts at or below the floor it runs to the target (floor + margin)
  instead of stopping at the floor, a larger charge the plan already asked
  for is kept, the step includes the housekeeping bleed so the target is
  actually reached, and a recharge keeps the inverters awake in planned
  sleep slots. The Overview's new *Emergency charge* card charges at the
  charge limit for 15 min – 5 h, overriding mode/plan/schedule without
  changing any of them; the fuse guard and hard limits still apply, and the
  setpoint is written back to 0 when it ends (`boost.rs`).
- **User accounts** (ported from the same fork). Extra accounts with
  admin/viewer roles live in their own `users.json` (0600, never touched by
  the settings API, ignored by older builds so rollback keeps working).
  Viewers can look at every page but change nothing except their own
  password; the per-route gate refuses everything else by default
  (`accounts.rs`, `web/auth.rs`, `web/accounts_api.rs`). The sign-in page
  always has a user field; the header shows who is signed in; Settings →
  *User accounts* manages users (every change needs the admin's password).
  it — like the hard limits, re-ask for the password on every change.
  On a unit that ran the bridge role, the accounts from the shared config's
  legacy `users` table are imported into `users.json` on the first start
  (their passwords keep working; a `users.json` that already exists wins).
  The old single admin password of driver installs is the built-in `admin`
  account and needs no migration.
- **Hard safety limits** (ported from the same fork). `hardlimits.json`
  next to the config holds min/max battery level, maximum fuse load,
  largest claimable main fuse and a whole-bank power ceiling (default
  10 000 W). It is enforced twice: the policy is tightened before planning
  and every register write passes a gate in the controller (the setpoint is
  lowered rather than refused, so nothing dangerous stays latched; a
  broken/unreadable file blocks all charging and discharging rather than
  falling back to looser defaults). Settings saves that would loosen a
  limit are refused. Changing a limit needs the password twice plus a
  confirmation code (Settings → *Hard safety limits*). Charge/discharge
  limits are now also capped at 10 000 W on load and save
  (`hardlimits.rs`, `web/safety_api.rs`).
- **Software update** (ported from the same fork, repointed at this
  repository). Settings → *Software update* checks this project's GitHub
  releases and installs a newer `lce` after a SHA256 check and a test run;
  only the program file is replaced. A systemd timer outside the service
  restores the previous version after 3 minutes unless the new one reports
  itself healthy (60 s uptime with live telemetry). A read-only
  fine-grained GitHub token is stored on the device (`update-token`,
  0600); the repository name is fixed in the code. The release workflow
  now publishes the `lce` binary and `SHA256SUMS` as release assets for
  the updater and remaps build paths out of the binary.
- **Realtime power on the sign-in page** (ported from the same fork): a
  new unauthenticated `GET /api/v1/live` (only while `web.lan_only` is on
  and a password is set) feeds the flow diagram under the login form, and
  a CSS fix keeps `hidden` elements hidden when display rules would
  override the attribute.
- **Batteries tab (advanced, driver role).** A new *Batteries* tab, visible
  only with the *Advanced* toggle, shows one card per pack: SOC, health,
  voltage/current, capacity, cycles, cell min/avg/max and per-cell voltage
  tiles (highest/lowest highlighted), per-sensor temperatures, charge-path
  state and reading age — plus a Balance card with the charge/voltage/
  current spread between packs, the largest cell difference, and when the
  periodic full charge (the balancing opportunity) runs. The CAN decoders
  now keep every cell voltage and temperature sensor from the pack reports
  (`CanBattery.cells_mv` / `temps_c`). (Ported from the same fork.)
- **Takeover guide completion.** The pre-built-bundle path now spells out
  the full `scp` command (including creating the target directory first),
  and a new post-install list says exactly what still needs configuring
  (price area, solar strings, MQTT, EV presence, planner).
- **Meter samples every 5 s** (was the configured window, default longer).
  The fuse guard needs fresh per-phase readings; the counter file still
  keeps the configured pace to spare the flash.

## v0.18.0 — 2026-12-09

- **EV current slider no longer starts charging.** Moving the "Charging
  current" slider when nothing is charging now only records the current to use
  on the next start (shown as the idle target); it does not begin a session.
  While a session is active it still adjusts the live current. (Previously
  `SetCurrent` fell through into the start path.)
- **EV session label shows plain text.** The status row wrapped the session in
  `<b>…</b>` that the `kv()` helper escaped, so it rendered as literal markup;
  removed the wrapper (`kv` already bolds the value).

- **"EV charger present" is an explicit setting (default on), not
  auto-detected.** The gun cannot be seen over RS485 until the inverter rail
  is up, so detection was unreliable ("tab vanishes with no cable"). Settings →
  Battery/hardware now has an **EV charger present** toggle (`hardware.
  ev_enabled`, default **true**). On: the EV tab shows, the overview flow gets
  an **EV node** and a Power row, and the e-ink shows the **Vehicle** row. Off:
  all three disappear and the gun is not polled.
- **IoT button with no car reverts.** A button-started session that finds no
  car (gun never ready) is now stopped after a ~20 s grace and goes back to the
  previous state ("no car on the charger; reverting button start"); a press
  while already charging is ignored instead of resetting the current.

- **IoT button starts EV charging (optional).** The front-panel IoT button
  is GPIO `gpiochip0` line 27 (active-high, idle low) — the vendor `monitor`
  read the same line via libgpiod and used a long press for a factory reset.
  That reset has been removed from driver installs (see DRIVER_OPERATION.md),
  and the driver now listens on the line (`app/src/iot_button.rs`, sysfs +
  poll(2)): a press held `hardware.ev_iot_hold_s` (default 1 s) starts an EV
  session (manual, same path as the web Start), shorter taps ignored. Off by
  default; enable it on the EV charging tab (`hardware.ev_iot_button =
  "charge"`).
- **EV tab visibility follows the "EV charger present" setting** (see above);
  the EV telemetry also carries `present` (gun identity seen) for status.

- **MCU sysfs: read the static nodes once, not every tick.** `temperature`
  (the firmware's `-999.00` sentinel on this unit), `mcu_version`,
  `hardware_version`, `inverter_factory` and `mcu_mode` never change while
  running, so they are now read once at startup (`read_mcu(path, true)`) and
  carried forward; the per-tick path (`read_mcu(path, false)`) only reads the
  live signals (inverter switch states, `mcu_status`, `con_power`) that the
  sleep/switch logic needs.

- **Fixed: all-zero grid/PV/load display (live 2026-12-09).** With
  `mcu_protocol` on, the MCU snapshot always produced a `Powers` value — even
  when the MCU reported no valid CT (`grid_valid: false`), which yielded an
  all-zero grid that then refreshed its own "fresh" timestamp, so the working
  B-sensor meter could never take over (grid pinned at 0 through a night's EV
  charge). Now `compute_powers` returns nothing when no power source answered,
  and `publish_snapshot` only lets the MCU claim the grid when `grid_valid`
  is true — otherwise the meter keeps publishing it.
- **Fixed: sleep mode fought the inverter-switch re-assert.** `poll_mcu`
  asserted the three inverter outputs ON every tick regardless of sleep, so
  it toggled them back on right after the sleep controller switched them off
  — their UART never settled (endless `inverter 0: timeout`), the standby
  saving was lost and battery power flapped. The re-assert now yields while
  sleep holds the inverters off.
- **EV page: removed the misleading "Start automatically / Wait for me to
  press Start" toggle.** The charger can only see the car while the inverters
  are powered, so there is no separate plug-in detection; PV-excess and
  Cheapest-hours already start by themselves when their condition is met, and
  Manual is started with the button. The page now says so instead.

## v0.17.0 — 2026-12-09

- **Fixed: power setpoints were written 10x too small (issue #20).** A
  leftover bench-model factor (`control.power_scale`, default 10) divided
  every setpoint before it reached `0x0FD8`, so "Max charge 10000 W" charged
  at ~1000 W while the status line still showed 10.0 kW. The register holds
  plain signed watts (live-verified), so the setpoint is now written
  unscaled; `power_scale` is deprecated and ignored (still parsed for old
  configs). The whole-bank ceiling is the physical three-phase maximum,
  3 × 3.6 kW = 10800 W; the Max charge/discharge inputs in the Plan tab are
  clamped to it.
- **Proactive current limiting (BAK pack-local cap).** The packs expose a
  pack-local current cap; the CAN poller now toggles it from the measured
  bank current with hysteresis (`policy.derate.proactive_current_limit`,
  trip/release A + hold-off), decoding the pack's state into
  `battery/current_limiting`. Logged and published as a "Proactive current
  limiting" binary sensor. Independent of — and in front of — the inverter
  setpoint.
- **All protection settings are in the web UI.** Settings → Battery /
  hardware now edits the whole `policy.derate` block (temperature bands,
  SOC taper/full/empty, cell-voltage band, rated power ceilings, current
  limit trip/release/hold-off and the master switches) and the
  `control.deadman_secs`, next to reserve and absolute min. Previously only
  a subset was reachable through the page.

## v0.16.0 — 2026-12-08

- **Ported from Joel Agrell's fork:** 2 s meter polling with a smoothed
  `meter.net_w_avg` (the EV fuse limiter now reacts to house spikes ~7× faster),
  a reusable `telemetry::SignalFilter` (median-of-3 + moving average), the
  Open-Meteo azimuth fix (compass → −180..180), and an **EV transient fuse
  assist** (`policy.ev_fuse_assist`): during charging the battery discharges a
  grid-import spike for the seconds the EV takes to ramp down, so house + EV
  stays under the main fuse. Per-phase steering, house-follow damping and
  sleep/UI extras are referenced in CREDITS.md for later.
- **EV charging now works end to end (driver role).** The EV-gun board is
  powered by the inverter **AC output**, enabled with Modbus FC16 `0x0FD3=1`
  (`ToggleAlternatingCurrent`) — separate from the MCU sysfs `inverter_*` run
  switches. A Start (or auto mode wanting charge) enters a **Waking** phase that
  drives the sysfs rail + EV LEDs, writes `0x0FD3=1` to every inverter
  (`bus::enable_ac_output_all`, ported from Joel Agrell's fork) each tick, waits
  ~5 s, then starts the gun once the inverters are healthy. Verified live: a
  car charged at 12 A three-phase (~8.2 kW). Sleep does not drop the rail while
  a session is active. CLI consolidated under `lce ev start|stop|probe|ac-enable
  |set-current N` and `lce probe mcu|can|rs485|…` (legacy flags still work).
  Credits: see CREDITS.md.
- **Battery-protection derating (driver role).** Every setpoint now passes a
  protection clamp before it reaches the inverter (`app/src/derate.rs`, applied
  in `policy.rs` and for direct MQTT/REST setpoints). Pack temperature (lowest
  and highest of the six channels), SOC and lowest cell voltage derate charge
  and discharge in bands around hard limits and block the unsafe direction
  outright (charge MOS open blocks charging); whole-bank `max_charge_w` /
  `max_discharge_w` bound a bad request. Conservative defaults in
  `policy.derate`; each derated setpoint is logged and the level/reasons are
  published on MQTT (`derate/*`) and shown in the web UI. The bridge role is
  unchanged — the vendor app remains the controller and does its own derating
  there.
- **Setpoint dead-man.** `control.deadman_secs` (default 120 s): if no policy
  or API setpoint decision arrives while a non-zero setpoint is latched, the
  controller zeroes `0x0FD8` (journaled + verified). Covers a process that
  stays up but stops deciding; process exit remains covered by
  `ExecStopPost lce --zero-setpoint`, which now also tries the present
  `ttyCH9344USB*` nodes after a port renumbering.
- **New accounting in telemetry/MQTT.** Per-pack `temp_min_c`/`temp_max_c` and
  `cell_min_mv`/`cell_max_mv` are surfaced from `BatteryState`; HA discovery
  gains the hottest-pack temperature, a battery power-limit sensor, the limit
  reason, and two "problem" binary sensors for blocked charge/discharge.

## v0.15.0 — 2026-12-08

- **EV charging in the app.** A dedicated **EV charging tab** (driver role) with
  live status (session, state, power, current, fuse headroom), Start/Stop, and a
  current slider; the same controls over REST (`GET/POST /api/v1/ev`) and MQTT.
  A **main-fuse limiter** keeps house load + EV under the grid connection:
  `hardware.ev_grid_fuse_a` (per phase, e.g. 16 A) with a
  `hardware.ev_fuse_reserve_a` safety margin (**default 2 A**) — both in
  Settings. Every poll the EV current is set to `min(requested, fuse − margin
  − house)`; it drops as the house load rises and returns when it falls, and
  stops when no room is left. Verified live on a 3-phase unit: a kettle step
  throttled the EV from 11 A down and back. Session state is re-adopted after a
  driver restart (previously an orphaned session could not be throttled or
  stopped), and `stop` always sends the frame when the gun is drawing. The car's
  own charge limit is authoritative (commanded 8 A, car drew 6 A) and its SOC/
  kWh target is not in the protocol, so charge completion is detected from the
  current falling to ~0. EV **charge modes** in the tab: *manual*, *PV excess
  only* (never buy grid power for the car) and *cheapest hours* (deliver a kWh
  target by a "ready by" time, from the price forecast), plus **auto-start on
  plug-in vs. wait for the Start button** and a **max-current cap**. The house
  load is derived from PV + grid − battery (not grid − EV), so the fuse limiter
  stays correct at night when the battery discharges.
- EV groundwork, all behind the default-off `hardware.ev_enabled`
  (`docs/EV_PROTOCOL.md`): the charger's serial client
  (`01 04 00 rr`-style frames, CRC high byte first — the reverse of the
  Modbus order used on the inverter and meter ports), a session controller
  with surplus auto-charging, manual start/stop/current, grid-import and
  inverter-health interlocks, a transport watchdog and a port lock;
  commands over CLI, web (`GET/POST /api/v1/ev`) and MQTT (`cmd/ev_*`) with
  Home Assistant entities once the charger answers; every EV command lands
  in the write journal.
- EV client corrected against the first real-hardware capture (2026-12-08,
  cable in, no car): `0x34` is the **firmware** record and `0x35` the
  **serial** (they were swapped); the status read no longer requires the gun
  to report the active state `0x02` — an idle gun answers `0x00` and still
  serves state, max current and error, so `lce --ev-probe` now succeeds on a
  healthy idle charger; the status block (`0x06`) and the six measurement
  records (`0x00`..`0x05`) are read best-effort and only appear once a
  session is active, so an idle probe is not failed by their absence; the
  error record is a single byte on the real gun and is zero-padded.
  Telemetry now carries `ev.ready` (the gun's `0x02` state).
- **EV charging proven on real hardware (2026-12-08):** a car charged at 6 A
  three-phase (~228 V, ~6 A/phase, ~4.0 kW) driven directly by the gun
  control (set current → start), with the MCU dead and the vendor app
  stopped. The six measurement records are decoded — `0x00/02/04` are the
  L1/L2/L3 voltages and `0x01/03/05` the currents, each a big-endian
  IEEE-754 f32 — and `GunStatus::power_w()` sums V·I into `ev.charging_w`.
  The start write's `ff ff` ACK is **not** a refusal (it is the normal
  write-ACK, same as stop); a start now only errors on an all-`ff` *data*
  reply. **To start:** set the current first (moves the gun to state `0x02`),
  then start — starting without setting current is ignored. The vendor app
  itself never starts on its own: it waits for a cloud EV-mode command
  (`0x29`/`0x31`). Full details in `docs/EV_PROTOCOL.md`. A live overnight run
  of the auto modes against a real car remains to be observed.
# Changelog

## 2026-12-23 — Overview: today's energy breakdown (branch `feature/v0.35-batch`)

- **The Today card shows today's kWh by source**, computed from the raw
  history for the running day (the daily roll-up only exists for completed
  days): house consumption, grid in / out, battery in / out and solar.
  The `/api/v1/history/rollups` reply gained a `today` record (same shape
  as a daily roll-up). (Port of Joel Agrell's daily-kWh breakdown, done in
  the web layer on our existing history roll-up model.)

## 2026-12-23 — MQTT-steered settings (branch `feature/v0.35-batch`)

- **`mqtt.overrides` — steer config fields from external MQTT topics**
  (port of Hannes Westman's `cc74d90`). Each entry maps a topic (no
  wildcards) to a config field as a JSON pointer, e.g.
  `{"topic": "home/emaldo/emergency", "path": "/policy/emergency_charge_enabled"}`.
  Before each policy tick the driver applies the topic's latest payload,
  but only when it differs from the one last applied from that topic, so a
  change made in the web page stays until the topic changes again. Values
  are coerced to the field's type (on/off/1/0 for bools, whole numbers for
  integer fields) and round-tripped through the typed config, so a bad
  value is refused and logged instead of breaking the next load. Wildcard
  topics and the `mqtt`, `web`, `admin`, `control`, `paths` and
  `hardware` sections are refused; every applied or refused value is
  logged in Events. The list is empty by default and is edited in the
  config file; nothing changes until it is filled. Whoever can publish to
  those topics can change those settings — keep the topics private.


Dated entries, newest first.

## v0.14.0 — 2026-12-07

The history view, finished: 48 hours by default, older periods on request, axes
and zoom, a fixed set of date-field behaviours, plus a few fixes found along the
way.

- **48 hours by default.** The chart shows the last two days from the samples
  the page already holds; nothing older is fetched until asked.
- **Older data on request.** Pick From/To and *Show range*: only that span is
  loaded (`GET /api/v1/history/range` — raw samples plus the daily roll-ups in
  it) and kept in the tab until the next reload. Either side may be left empty
  (the beginning / now); the fields start blank and are cleared on load, on
  entering History and by *Last 48 hours*. Ranges older than the raw window are
  drawn from the daily roll-up.
- **Scales and zoom.** SOC labels and gridlines, one time axis with a single
  granularity per span (hours below two days, dates from two days, months
  beyond 60 days, at most ~one label per 72 px) and power labels; drag to zoom,
  double-click or *Fit selection* to go back.
- **Fixes:** the chart cache and plan-state flags are declared before first use
  (the chart used to stay at "Building history…" with a ReferenceError); two
  JavaScript `.max()` calls from Rust habits crashed the axis (chart never
  drew); the server routes on the path without its query string, so ranged
  requests no longer 404; a test pins the ISO-8601 parser used by the date
  inputs.

## v0.13.0 — 2026-12-07

Long-term, local-only history: day segments, a daily roll-up kept forever, a
JSONL export, and an importer that accepts other systems' exports.

- **Long-term history without the growing write cost.** Raw 5-minute samples
  now go to one file per UTC day (`history-YYYYMMDD.jsonl`); an append only
  touches today's file instead of parsing and rewriting the whole window. A
  day that leaves the raw window is folded into one line in
  `history-daily.jsonl` (means, min/max SOC, kWh in/out per day), so a year of
  history costs a few hundred KiB.
- **Settings → History**: *Keep raw history (days)* (default 30, ~40 KiB/day —
  the window the learned load/PV models and the backtest read) and *Keep daily
  roll-up (days, 0 = forever)*.
- **`GET /api/v1/history/export`** and a *Download full history (JSONL)* link on
  the History page: raw samples then roll-ups, so a user can keep or upload
  their data before or after a takeover. Nothing is uploaded by the software.
- Existing `history.jsonl` is split into day files on the first housekeeping
  pass. The importer also accepts common aliases and ISO-8601 / millisecond
  timestamps, so exports from other systems can be imported —
  `docs/HISTORY_FORMAT.md` documents the format and how to convert one.
- History loading is robust around the upgrade and long outages: an unsplit
  legacy file is read until the migration pass runs (not up to an hour of empty
  history), and if nothing falls inside the raw window (a unit that was off for
  months) the most recent data is loaded instead of nothing.

## v0.12.0 — 2026-12-07

- **Optional load margin** (Settings, "Load margin (%)", default 0): both
  planners plan for the house load forecast × (1 + margin), so a plan built on
  an under-forecast evening does not run short into the peak. Execution is
  unchanged — follow-the-house still discharges what the house really draws, so
  an unused margin stays in the pack.
- **Wake from a daylight sleep when the PV is producing** (`policy.sleep.
  daylight`, default `probe`): the plan may sleep slots where the forecast sees
  no sun, and asleep the PV cannot be measured (the MPPTs sit in the
  inverters). While a planned sleep runs and the sun is up, the inverters wake
  for 120 s at the start of each hour; ≥ 300 W keeps them on, storing the
  measured surplus (charge limit, below max SOC, never a discharge) until PV
  falls below half that. `awake` never sleeps in daylight, `sleep` keeps the
  old behaviour.
- **Wear cost default 0.013 EUR/kWh** (was 0.04): a year-long 15-minute
  backtest shows 0.013 moves ~10,000 kWh and keeps ~98 % of the savings, where
  0.04 halves the energy moved for ~1/4 less. The field documents the trade.
- Fixed the bridge `Cargo.lock` still naming 0.10.0 for the workspace crates.

Planner work contributed by Martin Lykke Olesen (#15, #16, #17).

## v0.11.0 — 2026-12-06

Plan-page and Apply reliability, the driver role as fault-proof default, one
planning floor for both planners, the DP/PV-only planner improvements (#12/#14),
a concrete Swedish tariff with no more VAT double-counting, and a wear-cost
default.

### Pricing

- **Wear cost defaults to 0.04 EUR/kWh** (a ~13 kEUR 15 kWh bank over ~6,000
  full cycles ≈ 0.046/kWh, discounted to end-of-life capacity; 0 disables).
- **Tariff: spot and VAT are no longer double-counted, and the SE preset is
  concrete.** The price feed's spot is quoted *with* 25 % VAT; the markup and
  hourly grid tariff are quoted *excl.* VAT, and the model now grosses up once
  together with the spot. New `import_markup_spot_share` / `hourly_grid_share`
  model the spot-proportional part of a grid tariff (Kraftringen: 20 öre +
  5 % of the spot). The Sweden preset is now Kraftringen Nät + Bixia:
  VAT 25 %, markup **0.056 EUR/kWh** (0.20 transfer + 0.36 energy tax + ~0.05
  Bixia ≈ 0.61 SEK, before VAT) plus 5 % of the spot, export fee 0.01 — check
  against the bill.

- **Apply policy saves the whole policy in one write.** Reserve, absolute min,
  the charge/discharge caps and selling-to-grid used to be left for separate
  writes (or not saved at all from the Plan page), so a reload showed the old
  values; they are now part of the single config save Apply makes. The caps
  and the selling box are refilled from the config on page open too.
- **No flash of the previous mode after Apply.** The overview and the page
  render from what was just applied until the engine's status confirms it,
  instead of an early render using the previous config copy.
- **“Max charge (W)” / “Max discharge (W)”** replace “Charge/Discharge limit”,
  with a note that 0 means no limit.
- The settings form is refilled from the saved document after an Apply, so a
  later Settings save starts from what was applied.
- The page loads the config on open (it used to load only when Settings was
  visited, so a reload while the page was opened from a different tab could
  apply from an empty document and wipe fields to their defaults).
- First-run/new installs: the Plan page preselects the plan only once the
  config (user choices, e.g. the reserve) has been read, and a status taken
  before the policy loop's first tick (empty mode/planner) falls back to the
  config instead of rendering "Auto". A missing config file starts from the
  built-in defaults as before.

### Plan page

- **The Plan selector opens on the applied plan.** Entering the page (or
  reloading it) now preselects Auto/Quick/Optimal from the plan the engine is
  actually running (the status' `policy.planner`, authoritative), instead of
  trusting a cached settings copy. It also re-syncs if the plan changes from
  elsewhere, and an Apply keeps showing the chosen model instead of drawing the
  old one's preview until the next tick.
- **The "Allow selling battery energy to the grid" box keeps a click.** A
  background settings refresh could land after a click and redraw the box from
  the older saved value; it now only follows genuine changes from the server.
  (Checked against the live box: the click's save does reach the config.)

### Roles and deploys

- **Driver is the default role; the bridge is opt-in.** An `<role>` was being
  recalled from whatever unit happened to be *running* at deploy time. After a
  bridge session (EV capture) was stopped but left enabled, `stop lce; start
  lce-driver` flipped config to bridge and a later deploy brought the bridge
  back as the running role — which is also why "Apply policy" hit the bridge's
  (allowlisted) config API. `install.sh` now enables exactly the role it just
  started, and only treats a *running* bridge as the wanted one; a fresh
  deploy with neither running goes driver. On this box: `lce` is disabled,
  `lce-driver` enabled.
- **One floor formula for both planners.** Quick (greedy) and Optimal (DP) now
  share `optimizer::planner_floor_percent`: floor = max(reserve, absolute_min
  − margin), the absolute minimum passed as the reserve; a positive margin
  plans further up and a negative one is ignored (the defense line wins).
  Previously DP used `reserve + margin` and could sit 5% below the defense
  line with a negative margin.

### Apply / config saves

- **The page reload on "Apply policy" was the bridge UI, not the driver.**
  The box ran the *bridge* role (it serves :4443 too) whose config API has an
  allowlist; the driver policy keys were rejected and the page-level
  role/model sync stayed stale, and some bridge replies end with a page
  reload. The bridge now accepts the driver policy keys (`driver.policy.*`)
  and the UI's bridge-role Apply saves into that driver table in one request,
  with any rejected keys shown in the message instead of failing silently.
  If a reload still happens, :443 (the bridge API) is the process serving the
  page — that is the bridge role, not a driver fault.
- **Config saves are serialized.** `Store::save` was a read-modify-write
  without a lock: Apply (set_mode -> dp) and the charge-limit save in the same
  click could interleave, and the later write landed with the old planner.
  A save lock now holds for the whole read-merge-write.

### Policy limits

- **The Plan page now shows both SOC limits.** "Reserve" and "Absolute min
  SOC" sit side by side, so the hard defended floor is editable there too
  (it used to be Settings-only, which is why only the 20% showed up).
- **Useful reserve defaults.** The old defaults left the Cost optimizer no
  room: reserve 20% and absolute min 20% were the same number, and the
  optimizer's floor is max(reserve, absolute min − margin), so it could never
  plan below 20% and the +bleed defence fired as soon as it did. New defaults:
  reserve **15%**, absolute min **10%**, margin **0** — the optimizer plans down
  to 15% and only defends below 10% (~1.5 kWh above the BMS cut-out, enough for
  the ~180 W housekeeping bleed). The margin (gap between the planning floor
  and the defence line) is now editable in Settings (advanced); keep it
  positive so the planner stops above the defence line.
- Existing configs keep their saved values; only the defaults moved, so an
  already-saved reserve/absolute min still needs setting by hand once.
- **Apply with Optimal no longer snaps back to Quick.** The web UI sent
  `set_mode {mode:"optimize"}`, which leaves the saved planner untouched, so the
  next status tick re-showed the still-saved Quick plan. `set_mode` now takes an
  explicit `planner` (`greedy|dp`, `quick|optimal`), the UI sends it, and the
  selector no longer re-syncs to the applied value while an apply is in flight.
- **Config saves no longer stall behind MQTT.** The config-change hook restarts
  the MQTT client inline, and its connect can block for seconds; the restart now
  runs on its own thread, so a save (and the status tick behind it) returns at
  once instead of waiting on a slow/unreachable broker.

## v0.10.0 — 2026-12-06

Planner improvements from a year-long backtest, pluggable planning models, and
a dimmable front-panel backlight. The planner work is contributed by Martin
Lykke Olesen (see CREDITS.md).

### Dimmable front-panel backlight

- **Display brightness and backlight timeout** in Settings: the panel's front
  light (pwm-backlight, `/sys/class/backlight/backlight-display`) is set to
  `hardware.display_brightness` (0-100, default 50) and switched off after
  `display_backlight_timeout_secs` idle (default 60 s, 0 = always on), back on
  the moment the screen has something new — the same level + power-off the
  vendor app uses. The brightness input also applies live.
- `lce backlight [N|off|on]` diagnostic subcommand.

### Planners from the year-long backtest

- `optimizer.rs` (DP): seven corrections found in a year of live battery data —
  correct round-trip-efficiency accounting on both legs, valley/peak selection
  on net price, a proper idle-sleep rule, and consistent accounting of the
  reserve — so the Optimal plan matches measured behaviour.
- `optimizer.rs` (greedy): with "sell to grid" off, discharges are sized by the
  house load and only the PV surplus is stored, instead of dumping the whole
  pack at every peak.
- `policy.rs`: Discharge and SelfUse slots follow the house; the follow-house
  intent can optionally route PV surplus instead of swallowing it.
- `tariff.rs`: the hourly grid tariff keeps the per-kWh surcharges; a DK preset
  expressed in EUR, with a matching UI row.

### Pluggable planners (`lce-planner-api`)

Pluggable planning models (contract + host wiring). See `docs/PLANNER_PLUGINS.md`.

- New `lce-planner-api` contract crate (`bridge/crates/planner-api`): `Planner`
  trait, `PlannerInput`, `Plan`, and `validate()`.
- `app/src/planners.rs`: registry with built-in `greedy` + `dp`, the greedy/DP
  `Planner` impls, an HTTP sidecar adapter, and greedy fallback on any
  error/invalid plan.
- `compute_plan` builds one `PlannerInput` and dispatches external planner ids
  (registered crates or `http://…` sidecars) through the contract; built-in
  paths unchanged.
- `GET /api/v1/planners` lists the registered models.
- `examples/planner-sidecar/`: dependency-free Python reference sidecar + docs.

## v0.9.0 — 2026-12-04

External-control ergonomics and fixes requested by the SpotNav developer.

- **One-shot expiry in auto writes 0 W.** When a one-shot override table
  expires in `auto` mode (with the default idle hand-back), the engine now
  writes the same gated 0 W setpoint as an explicit clear, instead of leaving
  the last slot's setpoint running.
- **Slot 101 no longer oscillates.** "Cover the house" now targets the house's
  own demand (`battery.power_w − grid.net_w`) rather than raw `grid.net_w`,
  which already included the battery and made the setpoint swing.
- **`override_default` setting.** What an empty table or a `0x80` quarter means
  in `auto`: `0x80` = idle (default) or `101` = cover the house. Published at
  `<prefix>/policy/override_default`; set via `set_override_default` or
  `set_override`'s `"default"`. Lets a controller hand back to "cover the
  house" without a daily 96×101 table.
- **Renewals no longer rewrite the config.** A `set_override` that only extends
  `until` (same table) is applied in RAM only, so frequent 5-minute renewals
  don't save the config 288×/day.
- **Correlation id in `resp/`.** A command may carry `"id"`; the
  `resp/<command>` reply echoes it as `"id"`.
- **Retained `policy/mode` with planner distinction.** `policy/mode` is now
  published retained and is one of `auto`, `quick` (greedy), `optimal` (DP),
  `idle`, `charge`, `discharge`, so a controller (and the HA `work_mode`
  select, whose options now match) can tell when the box plans for itself.
  `set_mode` accepts `quick`/`optimal` and maps them to optimize + planner.

## v0.8.2 — 2026-12-04

- **DP planner can sleep**: the Optimal plan now marks long battery-idle,
  PV-free runs as Sleep (inverters off), the same condition as the Quick plan,
  so the two are comparable in the chart.
- **Selling to grid is configurable from the Plan page**: a "Allow selling
  battery energy to the grid" toggle now sits under the model selector (and
  remains in Settings → Planner). Toggling it saves the setting and redraws the
  selected model’s plan so you can see the effect.
- **Fix: solar panel strings dropped / "+ add" did nothing.** The per-string
  delete button had a duplicate `class` attribute, which threw during render
  and aborted the table — so only the first string showed and adding another
  failed silently. Fixed, and the button is now null-safe. Label renamed to
  “+ add panel string”.

## v0.8.1 — 2026-12-04

- Plan page: the model selector now reads **Auto / Quick / Optimal** (short
  labels that fit the box) with a plain-language explanation of all three just
  below the Mode + limits row.

## v0.8.0 — 2026-12-04

Activate the DP planner in the UI and let the Plan page preview each model.

- The Cost optimizer now has two selectable models — **quick plan** (greedy)
  and **full optimal plan** (DP) — alongside Auto in the Plan page selector,
  in plain language for laypeople.
- Selecting a model **previews** its 48-hour plan in the graph without
  applying anything; the choice only takes effect on **Apply policy**.
- Auto shows “This model doesn't allow for predicted outcomes” instead of a
  plan, since it has no price-driven forecast.
- New `POST /api/v1/preview` computes a plan for a given model from the live
  telemetry and learned inputs without saving or steering the battery.
- The DP planner (pack-energy dynamic programming) is now reachable from the
  UI; greedy remains the default and the fallback.

## v0.7.2 — 2026-12-04

- **Footer UI fixes**: the "sign out" link (and the whole footer) is now hidden
  until you are actually signed in — it no longer appears on the first-run
  setup or login cards. The footer is also centered like the header and main
  content instead of sticking to the left edge.

## v0.7.1 — 2026-12-04

Country-gating, rate limiting, UI, docs and a tagged-release workflow for the
keyless integrations added in v0.7.0.

- **DK tariff gating**: `POST /api/v1/tariff/dk` only works for a Danish price
  area (`DK1`/`DK2`); the hourly overlay is cleared when the price area leaves
  DK, so it can never be misapplied to SE/FI/NO.
- **Rate limiting**: the keyless upstreams are throttled in the web API —
  Nominatim (2 s), Energi Data Service (60 s), MET Norway (5 min), Open-Meteo
  backfill (10 min). Too-soon calls return HTTP 429 with `retry_after`.
- **Web UI**: Settings now has a Tariffs card (enable, preset, markup, VAT,
  export fee/floor, DK netselskab fetch), a Planner card (greedy/DP, wear,
  EV no-discharge, battery→grid sale), and buttons for address lookup, solar
  calibration backfill, MET Norway cross-check, and the backtest.
- **Docs**: README explains that DK is the only open hourly grid-tariff source
  and SE/FI values are manual estimates.
- **CI**: `.github/workflows/release.yml` builds the static ARMv7 binary (and
  an x86_64 build) on `v*` tags and attaches tarballs to the GitHub Release.

## v0.7.0 — 2026-12-04

Planner features inspired by Martin Olesen's DP optimizer, plus keyless
external integrations.

### Planner (offline; no external APIs)

- **DP planner** (`src/dp.rs`): cost-optimal planner over the horizon
  (dynamic programming over pack-energy state), selected with
  `[optimizer] planner = "dp"`; greedy stays the default and the fallback.
- **Buy/sell price model** (`src/tariff.rs`): import price = spot + markup +
  VAT, export price = spot − fee (floored); DK/SE/FI static presets. Off by
  default (import == export == spot).
- **Learned load forecast** (`src/loadforecast.rs`): weekday/quarter median
  profile from `history.jsonl`, used by the DP planner.
- **EV-charge handling**: `optimizer.ev_no_discharge` (default on) stops the
  battery discharging while the car charges.
- **Battery-to-grid sale**: `optimizer.sell_from_battery` (default off).
- **Wear cost**: `optimizer.wear_eur_per_kwh`, so the DP does not cycle the
  pack for tiny spreads.
- **Backtest**: `GET /api/v1/backtest` replays history through no-battery /
  greedy / DP and reports cost and savings.
- **Learned solar model** (`src/solarcal.rs`): calibrates the physics PV
  forecast against measured PV in the history.

### Keyless external integrations (no login, signup or API key)

- **DK grid tariffs** (`src/eds.rs`, Energi Data Service): `POST
  /api/v1/tariff/dk {"owner": "<netselskab>"}` fetches the hourly grid tariff
  and stores it as an hourly import overlay in the tariff model.
- **Address geocoding** (`src/geo.rs`, OpenStreetMap Nominatim): `POST
  /api/v1/geocode {"address": "..."}` resolves lat/long and writes it into the
  solar config — the user types an address instead of coordinates.
- **Open-Meteo enrichment + backfill** (`src/solar.rs`): the live PV forecast
  now uses `global_tilted_irradiance` (per tilt/azimuth) and `is_day`;
  `POST /api/v1/solar/backfill {"days": 14}` warms up the PV calibration from
  historical irradiance instead of waiting for live history.
- **MET Norway cross-check** (`src/metno.rs`): `GET /api/v1/weather/metno`
  returns hourly air temperature and cloud cover as a second opinion for the
  PV model.

## v0.6.0 — 2026-12-04

**Renamed: "emaldo-local" is now "Local control for Emaldo".** The old name
led with a registered trademark (EUTM 018807363, Dinsafer Innovation Co.,
Ltd.) as the product name of this package; the new name uses it
descriptively instead. The README and the web UI now also state clearly
that this is an unofficial community project, not endorsed by or affiliated
with Emaldo.

What changes:

- Package/binary: `emaldo-local` → `local-control-for-emaldo`, invoked as
  `lce` (the deploy installs `/root/emaldo-local/lce` and keeps an
  `emaldo-local` compatibility symlink).
- systemd units: `emaldo-local.service` / `emaldo-local-driver.service` →
  `lce.service` / `lce-driver.service`. `install.sh` migrates in place:
  it detects the role from the old units, retires them, updates the
  persisted `bridge_unit`, and keeps the running role.
- Shared crate `emaldo-proto` → `lce-proto`.
- Repository: `johanneswilm/emaldo-local` →
  `johanneswilm/local-control-for-emaldo` (GitHub redirects the old URL);
  docs at `johanneswilm.github.io/local-control-for-emaldo/`.
- Web UI, docs and Cargo metadata use the new name.

What deliberately does NOT change (interface constants and on-device
state, so nothing breaks): the MQTT topic prefix (`emaldo/powercore`),
the Home Assistant unique-id namespace default, the `emaldo_local` HA
integration domain, the `x-emaldo-local` CSRF header and `emaldo_sid`
cookie, the on-device directory `/root/emaldo-local`, and the
`(managed)` markers the bridge writes into `/etc/hosts`/resolv.conf.

## v0.5.7 — 2026-12-04

- The estimated price stretch (tomorrow extrapolated from today) is now
  drawn as dots — same colour and width as the confirmed price line —
  instead of a faint dash that was hard to tell apart.
- All web responses carry `Cache-Control: no-cache`, so a cached app.js
  no longer survives a firmware upgrade (no more hard resets).

## v0.5.6 — 2026-12-04

Optimizer: price-prioritised discharge and an estimated tomorrow.

- Sale blocks are funded in descending price order, not chronologically:
  when the energy budget is scarce, the day's best prices win it instead
  of the first block that clears the bar. Blocks are ranked by mean price
  (one marginal tail slot sitting on the discharge bar used to demote a
  whole evening peak below a cheaper morning), the budget is global so an
  earlier cheap block cannot double-spend what a later pricier block
  reserved, and within a block the best-priced slots are served first.
  A chronological replay at each slot's own time keeps every booking
  inside the cap/floor, and a lower-priced block can still be funded by
  cheap charge slots before it.
- While Nord Pool has not yet published tomorrow's day-ahead prices
  (usually around midday), the plan horizon is extended with today's
  price curve shifted +24 h, flagged `estimated` — so tonight's cheap
  slots already get charging booked against tomorrow's expected peak.
  Estimated slots are marked in the plan JSON (`estimated: true`) and
  drawn dashed/tinted in the web chart with a note that they are not
  confirmed prices; the chart also gained a date marker at midnight.

## v0.5.5 — 2026-12-04

Safe external control over MQTT (GitHub issue #4, from the SpotNav
integration):

- `<prefix>/role` (retained) names the publishing role (`driver`/`bridge`);
  together with the discovery device's `sw_version` (0.5.2) a controller
  can require driver >= 0.5.0 before steering.
- `set_override` takes an absolute deadline for one-shot tables: `"until"`
  (unix) or `"expires_in"` (seconds), default unchanged at 24 h — a table
  written mid-quarter can no longer re-run that quarter the next day when
  the controller is gone.
- Clearing the override table in `auto` mode writes one gated 0 W setpoint,
  so a clear is a hand-back instead of "the last slot keeps running".
- Slot value **101** ("cover the house", a local extension outside the
  vendor's value space): discharge what the house imports, store a PV
  surplus — grid net driven toward 0, clamped by the usual limits/reserve.
- The settings and the override table are published for read-back:
  `<prefix>/policy/{reserve_percent,charge_limit_w,discharge_limit_w,
  grid_limit_w}` and `<prefix>/policy/override` (slots/repeat/until/high/low).
- Every MQTT command answers on `<prefix>/resp/<command>` with
  `{"ok":...}` — a write can be confirmed.
- Confirmed + documented: slot indices follow local wall-clock quarters
  (`localtime_r`), i.e. exactly what Home Assistant does on DST days.

## v0.5.4 — 2026-12-04

Periodic balancing charge (the vendor's `full_charge_interval` equivalent):
every `policy.optimizer.full_charge_interval_days` (default 14, 0 = off)
the optimizer's charge cap rises from `max_soc_percent` to 100% for up to
24 h, so the BMS can balance near the top of the pack — under a permanent
95% cap balancing would never run. The window closes early once the raw SOC
reaches 99% (the practical ceiling; the last percent is charge-taper
territory) and the cheapest slots carry the extra charge, as with any
planned charge. The last-run stamp (`full_charge_last`) persists in the
config like `override_until`; window open/close appears in the event feed.

## v0.5.3 — 2026-12-04

Optimizer patch release: a nearly full pack no longer glues a phantom
"charge" onto the current slot (which kept the planned inverter sleep from
ever engaging), and the charge ceiling default moves to what the pack can
physically reach.

A nearly full pack (raw SOC ~99%, cap 100%) left ~165 Wh of room, and the
planner's block loop booked later sale blocks' recharge into cheap night
slots without checking the cap room *at those slots' own time*. The final
walk's cap clamp then dumped the token remainder into the earliest assigned
slot — the current one — on every replan: the current slot was glued to a
~660 W "charge" the BMS (tapering at ~40 W) could never deliver, the
planned sleep never engaged, and the buy landed on a non-cheapest price.

The block loop now measures cap room chronologically (replaying everything
booked so far) and refuses a candidate whose segment's room is already
owned by a cheaper charge booked later in the same segment; charges the
cap clamp shrinks below 100 W are dropped as phantoms instead of blocking
the hold/sleep passes. On the live scenario the night now plans as sleep
with the one real top-up at the cheapest slot.

Operational note: the driver reads the raw per-pack BMS SOC, which stalls
at ~99% (the vendor's displayed SOC is a separate, massaged register —
`docs/REGISTERS.md` 0x102E), so a 100% cap is practically unreachable.
`driver.policy.optimizer.max_soc_percent = 95` is set on the live box so
"full" means what the pack can actually reach, and the code default moves
from 100 to 95 to match. (The vendor's own ceiling is configurable via its
`battery_charge_level` key; the vendor default is compiled into its binary
and not yet recovered.)

## v0.5.2 — 2026-12-03

Housekeeping release: the superseded Go skeleton and the pre-bridge
live-capture tooling are removed (both stay in git history), and the
software version is now visible everywhere — the HA MQTT discovery device
block carries `sw_version`, the web API's `/api/v1/status` answers with a
`version` field in both roles, and the bridge workspace version is aligned
with the app so the single binary reports one number.

The original FW-1 Go skeleton (`cmd/emaldo-local`, `cmd/manifest-tool`,
`internal/{config,web,mqtt,hermes,telemetry,bled,ota,display}`, `go.mod`,
`scripts/build.sh`) is deleted. It had been superseded by the Rust driver
and bridge for a long time and was kept only as a readable reference; it
remains in the git history for that purpose. Source comments that cited it
now point at git history instead of live paths. The pre-bridge live-capture
tooling went with it (`scripts/run_stack.sh`, the capture variant of
`e2e_relay.py`, `mitm/probe_tls.py`, and the capture-session log that was
misfiled as `scripts/README.md`) — all superseded by the emulator bench and
the bridge.

## v0.5.1 — 2026-12-03

Patch release for the deploy path: updating a driver-mode box no longer
switches it to the bridge role (the installer restarts whichever role was
running; fresh installs default to the driver), and a bridge-side
`config key=value` write no longer wipes the driver role's settings —
UI password, plain-HTTP listener, hardware — from the shared config.json.
Also the clippy-clean baseline (zero warnings across both crates, one real
bug fixed in the serial poll loop) and a pre-commit hook that gates on
clippy + tests. Details in the dated entries below.

## 2026-12-03 (late, deploy fixes) — Updates keep the running role and the whole config

Two deploy-path bugs that together took the box down on a routine update:

- **install.sh restarted the bridge unconditionally.** On a driver-mode box
  the fresh bridge unit's `Conflicts=` then killed the driver, and the
  bridge applied its mode-local pins on top. The installer now records which
  role is running before the binary swap and restarts that role; a fresh
  install defaults to the driver, and exactly one unit is enabled at a time.
- **A bridge-side `config key=value` write wiped the `driver` table.** The
  CLI round-tripped the shared config.json through the bridge schema only,
  silently dropping everything it did not know — the driver role's UI
  password, the plain-HTTP listener (`web.http_listen_addr`), hardware and
  device sections. It now merges every foreign key back into the document,
  validates both roles' sections before writing, and writes through
  `rewrite_owned` so comments and hand-added keys survive too. install.sh
  additionally only writes config defaults on a fresh install; updates leave
  the operator's file untouched. Regression test:
  `config_cli_preserves_the_driver_table`.

## v0.5.0 — 2026-12-03

Schedules learn to let go: a `set_override` table is now **one-shot** by
default — valid for 24 h from the moment it is saved, every quarter-hour
slot runs exactly once, and the policy loop then clears it — so an
optimizer that goes silent can no longer leave a schedule repeating
forever (`repeat` keeps the old daily behavior). Plus two live fixes
from the evening's charging session: one missed CAN reply no longer
swings the bank SOC (and a ≥10-point pack spread now raises a warning),
and the hero diagram's flow animation finally points the way the energy
actually moves. Details in the dated entries below.

## 2026-12-03 (late) — One-shot schedules; pack-miss SoC flicker fixed; hero flow direction

- **Schedule overrides are one-shot by default.** `set_override`
  (MQTT/REST command) and the web schedule page now write a table that
  is valid for 24 h from the moment it is saved — every quarter-hour
  slot runs exactly once — and the policy loop then clears it
  automatically (logged as an event). A new `repeat` argument (MQTT
  `"repeat": true`/`"daily"`, web checkbox "Repeat daily") keeps the
  previous daily-repeating behavior. An expired table is inert even
  before the sweep clears it, so an orphaned schedule can never fire a
  second day. The bridge role is unchanged — the module's own 0x1a
  table always repeats — and the UI now shows that (checkbox locked).
  New config keys `policy.override_repeat` / `policy.override_until`.
- **One missed CAN reply no longer swings the bank SoC.** The bank
  aggregate now runs over every pack heard in the last 30 s instead of
  only the packs that answered the current poll cycle. Live trigger:
  packs at 14/15/31 % SOC — one low pack dropping a cycle moved the
  average 20 → 23 %, the dashboard flickered, and one policy tick wrote
  0 W in the middle of a charge slot. Also new: a warn event when the
  fresh packs disagree on SOC by ≥ 10 points (LFP gauge drift — a full
  charge re-anchors the gauges).
- **Hero flow animation direction.** The battery/grid arcs only toggled
  on/off with a fixed node→centre animation, so charging looked like
  discharging and export looked like import. The arcs now reverse with
  the flow sign (battery charging = centre→battery, grid export =
  centre→grid).

## v0.4.0 — 2026-12-03

Sleep mode grows up: the optimizer now plans the **full horizon** —
sale blocks funded by the cheapest preceding slots, so a cheap night
buys tomorrow's peak even from an empty battery — and the plan chart
tells the whole story: projected battery-% line, labelled sleep bands,
and a note that the plan is a living prediction. Sleep now also defends
the battery below the absolute-min floor (a sleeping battery loses
nothing), and the bleed estimate heals itself when the hold is
undersized. Details in the dated entries below.

## 2026-12-03 (night, later) — Full-trajectory planning; plan chart shows battery % and sleep

- **The optimizer plans the whole horizon, not just the current charge.**
  Replaced the "discharge from current SOC only" budgeting with sale
  blocks + a chronological trajectory: each expensive block is funded by
  the *cheapest* slots before it (PV surplus first), the projection
  carries energy across the day, and the walk never crosses floor or
  cap. Starting at 19 % SOC the plan now shows tonight's charge AND
  tomorrow's 06:45–… discharge block (previously: no discharge slots at
  all until the charge had physically happened). Cheapest-first selection
  also stops the greedy "charge now at 0.31 when 0.16 comes at 23:45"
  waste. New tests: cheapest-first, night-charge-buys-tomorrow,
  trajectory-never-crosses-floor (replacing the myopic no-discharge
  assertions).
- **Plan chart**: a dashed projected-battery-% line (integrated from the
  plan's slot powers) and stronger, labelled sleep bands, so the whole
  charge/sleep/discharge story is readable at a glance.
- Live: plan now 59 sleep / 26 charge / 16 discharge slots, unit asleep
  until the 20:45 cheap window.

## 2026-12-03 (night) — Sleep below the floor; self-healing bleed estimate

Two live findings from the first evening with sleep mode, both fixed:

- **Sleep was blocked below the absolute-min floor** — exactly where it
  helps most. The floor guard ("the defence hold needs the inverters")
  kept the unit awake at SOC 19.3 % with a grid-paid hold, while
  sleeping would have stopped the loss entirely for free. The guard is
  removed: below the floor, sleep IS the defence; the hold only runs in
  awake slots. Verified live: sleeping at 19.33 %, packs 0.00 A.
- **The defence hold was undersized** (50 W against a ~200 W bleed, so
  the battery kept draining below the floor): the bleed EMA had been
  poisoned by 0-samples during the inverter-off experiments, and the
  setpoint-0 measurement alone can't correct a hold that is too small
  (low-power conversion losses put the true zero-crossing above the
  setpoint-0 bleed). The EMA now also samples at hold-range setpoints
  (`bleed ≈ h − power_w`), with faster weights upward, so an undersized
  hold heals within minutes.
- No-discharge-tomorrow in the plan is expected while the battery sits
  at the floor (nothing above the reserve to discharge); discharge
  slots for the morning/evening peaks appear once the night charge has
  raised the SOC — the plan replans every slot.

## v0.3.0 — 2026-12-03

First tagged release. Since 0.2.0: plain-language web UI with an
Advanced toggle, day scheduling in driver mode (hard constraints),
the defended absolute-min SOC floor, LAN HTTP port,
`--reset-web-password`, charge-MOS auto-recovery, the Power Store 2.0
model identification and v2.35.7 OTA analysis — and **sleep mode**: the
optimizer schedules inverter-off phases that cut the ~170 W standby
drain to zero (details in the dated entries below).

## 2026-12-03 (evening, later) — Sleep mode implemented: the optimizer schedules inverter-off phases

- **New `sleep` module** (`app/src/sleep.rs`): drives the housekeeping
  MCU's `inverter_*` power nodes. Re-asserts the off state every
  `policy.sleep.reassert_secs` (3 s — a single write auto-reverts in
  ~15–20 s), wakes on demand, honours `control.writes_enabled`
  (DRY-RUN when read-only), and has a 30 s dead-man switch that wakes
  the inverters if the policy loop goes silent. Unit-tested against a
  fake sysfs dir (cycle, re-assert after external revert, dead-man,
  read-only).
- **Optimizer schedules sleep** (`Intent::Sleep`): after the
  charge/discharge/hold passes, runs of ≥ `policy.sleep.min_slots`
  (default 4 = one hour, so the day stays at 1–3 inverter off/on cycles
  and short naps don't pay a boot for pennies) consecutive idle/hold
  slots with no PV (< 50 W — a sleeping inverter cannot run its MPPT)
  and no schedule pin convert to sleep slots; they render as dim bands
  in the plan chart. The run-based conversion makes a sleep night ONE
  cycle, and re-asserting an already-off switch does not cycle the
  relay (flat 0.00 A through 66 s of 3 s re-writes, live-verified). On
  the live box the night plan is now wall-to-wall sleep (91 of 129
  slots).
- **Policy integration**: a sleep slot sets setpoint 0 and no register
  writes are attempted while asleep (the first awake tick re-sends);
  hard constraints keep the unit awake — active schedule override, SOC
  within `wake_margin_percent` of the absolute-min floor, the 60 s
  pre-wake window before the next non-sleep slot, mode ≠ optimize,
  watchdog. The bleed EMA is not sampled while asleep. Plain-language
  summary: "Sleeping: the inverters are switched off, so the battery
  loses no energy at all."
- **Config/UI/MQTT**: `policy.sleep` section (enabled — default on,
  min_slots, reassert_secs, mcu_dir, wake_margin_percent, prewake_secs);
  "Sleep when idle" checkbox in Settings; sleep row on the battery card;
  `sleep/sleeping` topic + "Inverter sleep" HA binary sensor.
- Verified live: with SOC at the floor the guard correctly refuses to
  sleep (defence hold active); with the floor lowered the 16:00 sleep
  slot engaged — packs 0.00 A, −169 W bleed gone — and restoring the
  floor woke the unit within seconds.

## 2026-12-03 (evening) — Vendor low-power mode found and live-verified: the bleed is the inverters

- Chasing the low-energy question through the OTA binaries paid off: the
  module's Go firmware (identical in iot v2.35.3 and v2.35.7) contains a
  complete **low-power-mode controller** at
  `internal/inverter/lowpowermode` — state machine
  (pending/activated/deactivated), gated by a per-product feature flag
  and the reserve mode, with vendor preconditions visible in its log
  strings ("need discharging", "enough time for preparing, postpone").
- The actuation chain resolves to
  `hermes.ToggleInverters` → `peripherals/sidecar.ToggleInverter(i, on)`
  → the housekeeping MCU. On the live box the switches are the kernel
  sysfs nodes **`/sys/class/mcu/mcu1/inverter_0/1/2`** (distinct from
  `con_power`, which gates pack-side comms power).
- **Live experiment (user-supervised, house confirmed grid-fed):**
  - All three inverters off ⇒ every pack's CAN current goes to exactly
    0.00 A, battery power 0 W, held for over a minute: **the entire
    ~170–210 W housekeeping bleed is the three inverters**, nothing else
    draws from the packs.
  - The house never lost power; loads are grid-fed straight through.
  - A single sysfs write auto-reverts after ~15–20 s; a 3 s re-write
    cadence holds the inverters off indefinitely (which is why the
    vendor controller is a `Run` loop).
  - Wake is clean: inverters boot and answer Modbus within ~15–25 s,
    the driver re-asserts its setpoint by itself; the box was returned
    to optimize mode with the absolute-min defence active.
- Next step (not yet implemented): a driver sleep mode that turns the
  inverters off in scheduled/expensive/PV-less windows and wakes for
  planned charge slots or SOC-floor defence — worth roughly 4–5 kWh/day
  at the measured bleed. Full write-up in DRIVER_OPERATION.md
  ("Housekeeping bleed"); method note: iot v2.35.7 is UPX-packed
  (`upx -d`), analysis via `scripts/pclntab_dump.py` + capstone.

## 2026-12-03 (afternoon, later) — iot OTA v2.35.7 downloaded and diffed against v2.35.3

- Downloaded the current PC1 iot OTA (**v2.35.7**, md5 verified against
  the manifest) and diffed it against our v2.35.3 reference. The binary
  is now **UPX-packed** (7.3 MB on the wire; `upx -d` restores the 31.5 MB
  ELF) and built with **go1.25.4** (was go1.24.1).
- pclntab function diff (41,908 → 42,113): the e2e/MSCT/Bmtp protocol
  stacks are **unchanged**; four real changes:
  1. **New cloud commands `/get-local-config` and `/set-local-config`**
     (`cloudr.RegisterDebugDB`, magicDB/magicLocalConfig handlers) — the
     vendor cloud can now read *and write* the module's local leveldb
     config remotely.
  2. **Vendor DoH server** `https://doh.emaldo.com/dns-query` added to
     the module's resolver — DNS that bypasses `/etc/hosts` and the LAN
     resolver, i.e. the mechanism the bridge's host pinning relies on.
     Watch item if a bridged module is ever allowed to update.
  3. HTTP/data host handling rework (normalized base/data URLs, separate
     host resolution, persisted server-pushed `RemoteValue`s).
  4. Endpoint policies + custom resolver in the balancing (FCR) SDK.
- Nothing was removed (gone symbols are closure/eq-helper bookkeeping);
  no new TLS pinning; heatfilm/mFRR/limp/firstaid/VPP all predate 2.35.7.
- Artifacts: `iot-v2.35.7-reference.bin` (+ sha256 in MANIFEST),
  `symbols-2.35.7.tsv.gz`, updated `ver-iot.json`, full write-up in the
  capture repo `firmware/ota/README.md`; summary in `docs/FINDINGS.md` §2.

## 2026-12-03 (afternoon) — Power Store 2.0 model string identified; its OTA manifest retrieved

- **`PS1-BAK10-HS10` is the Power Store 2.0.** Candidate strings were
  probed against the vendor OTA endpoint `/bmt/get-latest-ver-url` (which
  answers for any model string, not just owned devices, with an ordinary
  user-account token): `PS1-BAK10-HS10` returns a full firmware manifest,
  `PS2-BAK10-HS10` / `PS1-BAK15-HS10` / `PS2-BAK15-HS10` return zero
  versions. Matches the app-side model table.
- **Its OTA manifest**: iot v2.35.7, cabinet 1.1.11 and sidecar 1.0.4 are
  the *same artifacts* as for our PC1-BAK15-HS10 (identical URLs) — the
  products share the IoT module, cabinet CAN bridge and housekeeping MCU
  firmware. Only the **inverter** image differs: `INV_V5012_20250624_RO`
  (latest 5012, min 5003) vs the PowerCore's V115. Downloaded (74 KB, md5
  `153cada3...`): same 8-byte-header Cortex-M container as V115 — same
  Dinsafer inverter family, different power-stage firmware line.
- Vendor-side changes noticed: the PC1 iot OTA moved from v2.35.3 to
  **v2.35.7**, and iot/cabinet/sidecar downloads moved from
  files.oms.emaldo.com to signed Cloudflare R2 URLs (10-min expiry);
  inverter images remain on the open dinsafer CDN.
- Artifacts + raw manifest + probe script live in the capture repo
  (`emaldo-capture/firmware/ota/`: `ver-ps1-bak10.json`,
  `INV_V5012_*.bin`, `probe_models.py`, README updated). Repo docs
  updated: FINDINGS §2 (OTA endpoint behaviour) and the API.md model
  table.

## 2026-12-03 (night, latest) — Plain-language web UI, Advanced toggle, labelled schedule slots

- **The web UI now speaks plain language.** The policy engine generates a
  one-sentence summary alongside the technical reason
  (`policy.summary`, built in `policy.rs::plain_summary`): "Cost
  optimizer: charging at 3.0 kW — electricity is cheap right now (0.05
  EUR/kWh)" instead of "optimize: soc=47% floor=28% …". The write
  controller does the same for its last command
  (`control.last_plain`, `control.rs::plain_write_result`): "Battery
  power target set to 0 W (idle) — confirmed by the inverter" instead of
  "0x0fd8 max_power=0 -> written+verified". The raw strings stay
  available in a "Technical details" fold (advanced view), the logs and
  MQTT. Both are unit-tested.
- **Advanced toggle in the nav bar.** Day-to-day operation (overview,
  history, plan mode auto/optimize, schedule, settings, password) is
  always visible; technical panes are hidden until the operator opts in
  (persisted in localStorage): the System and Logs tabs, the Diagnostics
  card (slave walk + raw registers), the raw register/sources cards, the
  optimizer tuning knobs and hardware toggles in Settings, the raw
  config view, the write counter, and the manual idle/charge/discharge
  modes in the mode selector (the active mode always stays selectable).
- **Schedule tab labelled.** A line above the grid states which day(s)
  the table applies to ("repeats every day — today is …"; two dates when
  the bridge role serves a 2-day table), every slot shows its exact
  quarter-hour range (00:00–00:15 …), the action names are spelled out
  ("no override", "charge to high %", …), the markers say what they mean
  (charge/discharge target), and the grid is 8 columns so the labels
  don't truncate.
- **Diagnostics explained.** The slave-walk card now says what a slave
  walk is (a read-only probe of each RS-485 device address) and when to
  use it.
- Header padding fixed (the "emaldo-local" title no longer sits flush
  against the left edge).
- Manual updated for all of the above; overview/plan/schedule/settings/
  system screenshots retaken.

## 2026-12-03 (night, later) — Day schedule in driver mode (hard constraints, honored by optimize); read-only is the flagged exception

- **Schedule tab and `/api/v1/schedule` now exist in the driver role.**
  The endpoint mirrors the bridge's JSON shape (raw slot bytes or named
  actions, markers validated) but stores into `policy.override_slots` in
  the driver config; the tab is visible in both roles (only the raw Logs
  tab remains bridge-only).
- **Override slots are hard constraints in optimize mode.** The active
  slot's action beats the plan every tick (`policy.rs override_setpoint`,
  e2e semantics: idle / charge-to-N% / discharge-to-(256-N)%), and slots
  forced to *idle* are passed to the planner as `forced_idle` so it never
  schedules charge/discharge/hold energy there. Charge-to/discharge-to
  slots are enforced live rather than pre-planned (they depend on the SOC
  at the time). All floors still win: no schedule slot discharges through
  reserve or absolute-min, and the absolute-min defence wraps the result.
  Verified live: a forced-idle slot flipped the reason to
  `schedule override: idle` within one policy tick, in optimize mode.
- **Writes-on is the silent default; read-only is the flagged exception.**
  The `--read-only` flag already existed and the driver already defaults
  to `control.writes_enabled=true`; the Plan tab's permanent
  "WRITES ENABLED" pill is gone — a red "READ-ONLY (writes disabled)"
  banner appears only when writes are off. (Fix included for the
  `.pill` CSS class overriding the `hidden` attribute.)
- Manual updated: Schedule section rewritten for the driver semantics,
  READ-ONLY banner documented, `set_override` added to the MQTT command
  list; plan/schedule screenshots retaken.

## 2026-12-03 (night) — Web UI: LAN HTTP port, `--reset-web-password`, nav fix; manual screenshots taken

- **Plain-HTTP listener for the LAN** (`web.http_listen_addr`, e.g.
  `0.0.0.0:8080`; empty = off, the default). Same app and API as the TLS
  port, but without the self-signed-certificate warning. The HTTP
  listener always refuses peers outside loopback/`lan_cidrs`, whatever
  `lan_only` says — a credential-carrying page without TLS stays on the
  LAN. The session cookie's `Secure` attribute is now emitted only on
  TLS connections (browsers refuse Secure cookies over HTTP). Enabled on
  the battery as `http://192.168.50.185:8080`.
- **Password reset**: `--reset-web-password` clears the stored admin
  hash/salt so the web UI offers first-run setup again (run with the
  service stopped — a running driver would overwrite the file from
  memory). Needed after the stored hash turned out not to match any
  known password; procedure documented in the user manual.
- **Nav fix**: `applyRolePanes` treated the nav buttons' `data-pane`
  (a tab identifier) as a role marker and hid every tab except Overview
  in both roles. Nav buttons are now exempt from the role filter; only
  the bridge-only tabs (Schedule, Logs) hide in driver mode.
- **User manual screenshots**: all six taken against the live driver
  role via the browser (1280×900) and committed under
  `docs/manual/images/`; the Schedule section was reworked into a
  System-tab section (Schedule/Logs are bridge-only tabs) and the
  manual documents the HTTP port and the password reset.

## 2026-12-03 (evening) — Three ISSUES.md items fixed: charge-MOS auto-recovery, MQTT commands, bleed-aware planning

All three code-fixable open issues are resolved, tested (175 unit
tests green), deployed and verified live; `ISSUES.md` is down to the
four hardware/observation-blocked items.

- **Charge-MOS auto-recovery (was §5).** The CAN poller now decodes
  BAK state block 6 (`can::BakData.state`, `charge_mos_open` /
  `charging` per pack, aggregated `battery.charge_blocked`), publishes
  `battery/charge_blocked` to MQTT, raises an error event per pack when
  the open state appears, and — gated by `control.writes_enabled`,
  rate-limited to 1/min per pack — re-asserts the charge MOS with the
  vendor's `7E D3 01 05` frame until the state clears
  (`can_poll.rs charge_mos_on_frame`, byte-identical to the frame
  verified live this morning). A pack power cycle no longer silently
  disables charging. The manual recovery procedure stays documented in
  `DRIVER_OPERATION.md` for the writes-disabled case.
- **MQTT commands actually dispatch now (was §6).** `main.rs`
  subscribed `cmd/#` with a no-op handler while the dispatcher sat on
  the global `on_message` hook — and the mqtt routing prefers a
  matching subscription handler, so every command was swallowed. The
  subscription now carries the dispatcher itself. Verified live:
  `set_reserve` published to `emaldo/powercore/cmd/set_reserve` reached
  `commands::dispatch` ("reserve set to 25%") — the first MQTT command
  ever executed on the driver.
- **Bleed-aware discharge budget (was §7).** The optimizer subtracts
  the expected housekeeping bleed between now and each future slot from
  that slot's discharge budget (`optimizer.rs`), so the plan no longer
  schedules energy the pack will have bled away by the time the slot
  arrives. Conservative by design (bleed in hold/PV slots is grid-paid,
  which only grows the real budget); together with the morning's
  `absolute_min_percent` defence the bleed is now accounted for both in
  planning and at the floor.

## 2026-12-03 (later) — `absolute_min_percent`: a hard SOC floor the system defends under all circumstances

Follow-up to the morning's finding that the ~170 W housekeeping bleed
silently drains the battery below the configured reserve (ISSUES §7).
New `policy.absolute_min_percent` (default **20**, editable in the web
UI under Settings → Battery / hardware):

- At or below it, **no discharge is ever commanded** — the discharge
  clamps (optimize, discharge mode, override slots) now use
  `max(reserve_percent, absolute_min_percent)`, and the optimizer's
  planning floor is raised so the plan never schedules discharges the
  defence would refuse.
- And — the part no clamp can do — any **non-charging setpoint is
  raised to a hold** (+measured bleed, config override, or 200 W while
  unmeasured), buying the housekeeping bleed from the grid so the
  battery stops losing energy at the floor. Applies in every mode
  except `auto` (hands off); the stale-telemetry watchdog still wins.
  Reason string: `absolute-min defence: soc=… hold +…W (was: …)`.
- Implemented as `policy.rs defend_absolute_min` + `discharge_floor`,
  three new unit tests (172 total green). Deployed to the battery; with
  SOC at ~25 % and tonight's charge slots ~23:15, the defence is
  expected to engage ~14:30 and hold 20 % until the cheap slots —
  previously the bleed would have taken it to ~12 %.
- Also today: `0x0FD9` restored (morning entry) and the issue list
  renumbered/updated (`ISSUES.md` §5–§7).

## 2026-12-03 — "Optimizer drains instead of charging" traced to open BAK charge MOS on all packs; charge path restored

Two cheap nights passed with the battery at 26 % and no charging, looking
like an optimizer misdecision. The logs exonerated the optimizer and
exposed a hardware-state fault:

- **The optimizer was right all along.** `state/history.jsonl` +
  `state/writes.log` show it planned and commanded night charges
  (+3000 W in the cheapest slots, 22:45–01:40), each
  `written+verified` — but battery power sat at exactly 0 W through
  every charge window (grid import = load; not even the bleed on the
  battery). Last successful charge: 2026-12-01 05:10; every attempt
  after the 12-01 afternoon pack power cycle failed, while discharge
  kept working.
- **Live isolation** (driver stopped, `--write-probe` + `--can-poll`):
  +3000 W setpoint/cap in every combination → 0 mA pack current;
  −1500 W → −34 A instantly. Inverter register `0x0FB4` read 55.8 V
  (charger open-circuit, `0x0FDA`=560) instead of the Nov-29 idle
  baseline 52.3 V (pack voltage) → open switch between charger and
  pack. CAN BAK state block 6 byte[2] = **0x10 ("ChargeMOS −1") on all
  three packs**, protection block clean, cells balanced 3.275–3.279 V,
  16–26 °C, SOH 100 %.
- **Root cause:** the packs re-open their charge MOS on power cycle;
  the vendor canapp closes it (`7E D3 01 05`), the driver sends no MOS
  commands — so the 12-01 power cycle silently disabled charging.
- **Fix applied live:** sent `7E 00 D3 01 05 FE 0D` over the type-7
  CAN tunnel to packs 17/18/19 (one-off SocketCAN C program; the box
  has gcc but no cansend). Block 6 flipped to 0x40 (charging), a probe
  setpoint drew +48 A, and a driver `mode=charge` run charged
  +2.65 kW end-to-end. Full write-up incl. the recovery frame:
  `DRIVER_OPERATION.md` "Charge path: the BAK charge MOS".
- **Side findings:** `0x0FD9` (SetMPPTMaximumPower) was 0 on all three
  inverters (3600 in the 11-29 verified block; cause unknown) —
  restored to 3600. MQTT `cmd/#` messages are swallowed by a routing
  bug (no-op subscription handler shadows the dispatcher) — commands
  have never actually fired. And the optimizer's reserve floor is not
  defended against the ~170 W bleed, which is why SOC sagged to 26 %
  (heading for ~12 %) across the expensive day instead of holding
  25 %. All three are now tracked in `ISSUES.md` (§5–§7).

## 2026-12-01 (night) — Board photos mapped; SW1 = i.MX6 boot straps; U40 identified as the sidecar SWD target

The board photos from the Nov 27/28 opening are now mapped in
`docs/RECOVERY_HARDWARE.md`: module board PC1_MB-V1.1; **SW1 = BOOT0/BOOT1**
(the "USB + both switches on" recovery is the i.MX6 serial-download path —
module Linux recovery, not the sidecar); SW2/SW3 = USER/SMS keys; red-glued
RECOVERY button; TP1–TP12 pads. The sidecar candidate is the **de-marked
100-pin LQFP U40** by the back-side antenna (the kernel DT's `fsl,lora-uart`
names its UART); the 5-pin VCC_LORA header is the LoRa radio's, not SWD.
Added the step-by-step SWD dump plan (CubeProgrammer, RDP check first) —
a dump would recover the missing ~25 KB of sidecar firmware and give a
bench restore path for firmware experiments. Also corrected
§0/§1 against what actually happened during the Nov 27/28 rescue: the
serial-console header hunt (multimeter sweep of the TP pads) found
nothing, and the route that worked was SW1 → USB-SDP → custom u-boot
with the CDC-ACM USB console (`sources/u-boot/`) / UMS — that tooling is
the unit's proven recovery path.

## 2026-12-01 (evening, late) — Thorough hunt for the full sidecar image: the delta is by design; no remote full image exists

Re-verified every delivery channel after questioning whether the
partial `sidecar-1.0.4.bin` was a capture defect: the manifest API only
ever serves `latest` (no version parameter; `sidecar` 1.0.4 over
`min_version 1.0.3`, re-queried live); the R2 bucket is private (no
listing); the box caches no firmware images (`/root/bin/ota` takes a
local file and pushes; the vendor db dirs are app state); and no
Din/Bmtp/ymodem command offers a memory readout, so the complete image
sitting in the MCU's flash cannot be pulled remotely. The `cabinet`
image (min == latest, same reset vector `0x0800823D`) is the same
RT-Thread codebase and also references beyond its EOF — these artifacts
are prefix-style updates over factory flash, not whole images. The one
remaining route to the full sidecar image is physical: SWD on the
sidecar MCU, subject to STM32 readout protection. Documented in
`DRIVER_OPERATION.md` "The MCU link (sidecar)".

## 2026-12-01 (evening) — The bleed is a vendor-specified industry pattern, not a unit defect

External comparison: Emaldo's own help center documents ~**150 W** normal
self-consumption (plus ≤200 W per battery for heat films in the cold)
and frames the battery-side draw as transparency vs brands that hide it
on the grid side. Comparable 3-phase all-in-one systems measure the
same: Sigenergy ~60 W inverter + 35 W per 8 kWh module (~165–170 W for
a 3-module stack — this unit's display reads 166 W), ~300 W on a 20 kW
stack; FoxESS H3 150–200 W hot vs 18 W cold standby. Single-phase
hybrids are 15–55 W. The differentiator is a standby/dormancy feature
(Sigenergy dormancy ≈ 0 W / standby 85 W via Modbus; FoxESS standby
register 41014), which Emaldo does not ship. Folded into
`DRIVER_OPERATION.md` "Housekeeping bleed".

## 2026-12-01 (afternoon) — Physical power cycle: pack 3 reclosed; bleed confirmed flowing through pack 3 only

- **Pack 3 contactor reclosed after the physical power cycle** (issue
  closed; a module reboot alone had NOT sufficed). The reclose also
  answers "when did the bleed resume": the watcher's 10-min samples show
  zero drain on all packs from the power cycle (~15:58) until the
  sample at 16:07, and ~3 A on pack 3 from that sample on — the drain
  resumed the moment pack 3 reclosed, drawn **through pack 3 only**
  (packs 1–2 read 0), at 3.0–3.1 A ≈ 165 W matching the battery
  display's own 166 W. The earlier "equalization current" reading of
  these samples was wrong: a flat multi-amp value for 45+ minutes is
  the converter bleed, not balancing. The pre-test baseline was the
  same total (~1.1 A × 3 packs ≈ 175 W) split across all three; the
  routing through one pack is new since the con_power event. Empirical
  lever confirmed twice now: **pack 3's contactor gates the converter's
  DC feed** — open (by con_power test or by power-cycle re-sequencing)
  = zero bleed; closed = full bleed.
- **The housekeeping bleed paused for the ~1 h that pack 3's contactor
  was open after the power cycle, then resumed at full ~165 W through
  pack 3 alone** — see the pack-3 bullet above; the "major finding"
  hope (power cycle curing the bleed) did not hold. The pack watcher
  (`/root/pack3-watch.log`) now logs all three pack currents every
  10 min with the pre-2026-12-01 baseline in its header.
- **Probe wedge incident:** running `--state-dump` while the driver
  owned the serial ports wedged `/dev/ttyCH9344USB0` (second open of a
  live CH9344 node), the driver's hot re-probe timed out and it dropped
  to 2 inverters; `systemctl restart emaldo-local-driver` recovered all
  3. Trap added to `DRIVER_OPERATION.md`: never open driver-owned
  serial ports while the driver runs.

## 2026-12-01 (midday) — Driver is the boot default; emaldo-mode switch script; driver holds the MCU open-gate itself

- **Boot default flipped to the driver** (DECISIONS.md D6, superseding
  D4 same-day): `emaldo-local-driver` enabled, `emaldo-local` /
  `monitor` / `monitor-dog` disabled. Verified by reboot — the driver
  comes up active from cold and logs `write max_power=0 … verified on
  3 inverter(s)`; the vendor stack stays down. Rationale: the driver is
  the day-to-day owner, and a reboot silently flipping to the vendor app
  was itself the recurring footgun; recovery does not depend on the
  module's software (bootp path).
- **`/usr/local/bin/emaldo-mode driver|vendor|status`** on the box wraps
  the manual stop-order dance (dog → app → bridge; bridge before app on
  the way back) and flips the enabled state both ways. `install.sh` is
  unchanged and still bridge-first — run `emaldo-mode driver` after a
  fresh install (documented in D6 consequences).
- **Cold-boot bug found and fixed in the driver:** with `mcu_protocol=
  false` nothing held `/dev/mcu1` open, so the kernel mcu driver's
  open-gate dropped every `inverter_N=1` re-assert (`no user open
  driver` in dmesg, `warn [mcu] inverter switches: only 0/3 on` every
  poll; it had only ever worked because a leaked test shell happened to
  hold the port). The poll loop now keeps its own gate fd
  (`mcu_gate` in `app/src/poll.rs`) whenever `inverter_switches` is on.
  Deployed and verified: Din ACKs `mask = 188/189/190, status = 1`,
  sysfs reads 1, warnings gone. Side effect: the kernel keepalive is now
  always active while the driver runs.
- Pack 3 contactor still open after the module reboot (0 mA, floating
  ~170 mV high); the pack-3 watcher was re-armed
  (`/root/pack3-watch.sh`). Pre-existing, unrelated: the armv7
  **test-profile** build fails in `src/bridge/actuate.rs` (32-bit
  `time_t` = `i32` vs `i64` at the `localtime_r` call); the release
  cross-build and all 169 native tests pass.

## 2026-12-01 (late morning) — MCU link autopsy: Din alive, Bmtp dead, con_power ruled out as the bleed switch

Step 1+2 of the sidecar investigation, all live-verified on the unit
(driver untouched throughout, house on grid):

- **The MCU link is alive.** `mcu_driver.ko` owns UART2
  (`serial@21e8000`, `fsl,lora-uart`, 115200 — no `ttymxc1` node;
  `/dev/ttymxc2` is UART3 and also gets no Bmtp answers). The MCU
  answers kernel-driver **Din** queries (0xF0/0xF1 frames, XOR
  checksum): version, temperature, mode, IO status, and ACKs IO writes.
  What is dead is the sidecar's **Bmtp application layer** (0x1000
  timeouts on both `/dev/mcu1` and `/dev/ttymxc2`) — the likely reason
  the vendor app always showed Solar 0 / Grid 0.
- **The earlier "con_power unreachable" was the driver's open gate:**
  sysfs show/store drop everything with `no user open driver` unless a
  process holds `/dev/mcu1` open. With `exec 8<>/dev/mcu1` held,
  `echo 0 > con_power` reaches the MCU and is ACKed
  (`mask = 199, status = 0`). Documented in `DRIVER_OPERATION.md` "The
  MCU link (sidecar)" with the full Din command map.
- **`con_power` live test (dead-man armed twice, meter + CAN + Modbus
  watched):** `con_power=0` drops the battery-side CAN bus (flexcan
  bus-off at the i.MX6, all pack frames silent) and made **pack 3 open
  its contactor** (still open afterwards — see `ISSUES.md`); the
  inverters stayed reachable, the house meter stayed flat at ~560 W,
  and the two remaining packs kept discharging ~1.6 A each. The switch
  gates pack-side comms/AUX power, **not** the ~170 W converter bleed.
  Closes the last software bleed avenue (DECISIONS.md D5).
- **`mcu_rst` is inert on this unit:** the kernel driver pulses the
  reset GPIO (35–500 ms) but Din answers continue uninterrupted and no
  boot banner appears. The vendor keepalive auto-reset cannot revive a
  crashed sidecar here either.
- **The sidecar OTA artifact is a partial image.** `sidecar-1.0.4.bin`
  (md5-matched to the vendor CDN, `min_version 1.0.3`) contains only
  the first 36.6 KB: vector slots, a 28-entry function-pointer table at
  `0x8a28` and the `main()` thread entry (`0x0800F20C`) all point to
  code at `0x8F38..0xF525+` that is not in the file. The Bmtp server and
  the `con_pwr`/`iot_pwr` implementations live in that missing region —
  they cannot be statically RE'd from the distributable image.
  Implication for custom firmware: any self-written image must be a
  complete flash image, not an incremental prefix.
- **Vendor `app.log` (8 months) contains no MCU/Bmtp logging at all** —
  the UART link is invisible in vendor logs; nothing historical to
  correlate.
- **Update-path picture (Step 3 input):** UART3 (`/dev/ttymxc2`) is the
  sidecar's second UART — the vendor `/root/bin/ota` CLI drives
  sidecar/cabinet updates there (cloud-router `ww33_send` family), and
  the sidecar's ymodem bootloader receiver lives behind it; UART2/Din
  is the kernel driver's separate link. Step 3 is **not pursued**: with
  `con_power` proven not to gate the bleed (D5), a scheduled-power-down
  custom firmware cannot cut the housekeeping draw, and the flash risk
  has no remote recovery (`mcu_rst` inert) — a brick needs physical
  access and would take the module's own rail (`iot_pwr`) down with it.

## 2026-12-01 (night, cont.) — con_power is unreachable: the last bleed switch is dead

The sidecar firmware (OTA type `sidecar` v1.0.4, RT-Thread) revealed
`con_pwr_power_on/off` handlers — converter power, exposed to Linux as
`/sys/class/mcu/mcu1/con_power` (rw). Live test with a dead-man restore
armed: `echo 0 > con_power` returns success but the value stays 1, the
bleed (~178 W) and meter are unchanged, and dmesg shows the mcu_driver
reporting "no user open driver". The write path forwards to the sidecar
over the MCU link, which is silent on this unit — the function exists
in firmware but is unreachable. This closes the last software avenue
for switching the bleed: 0x0FD3 (no-op), LTE modem (not the cause),
heat films (heated garage), con_power (dead link). The bleed is a
hardware constant; Hold + arbitrage remains the mitigation.

## 2026-12-01 (night) — inverter firmware hunt: OTA types mapped, undocumented 0x1000 register region found

Chasing the sleep-mode question into the vendor's OTA channel (live
`get-latest-ver-url` with the module reg JWT, battery untouched):

- The `inverter` OTA image for PC1-BAK15-HS10 (V115, open CDN) **is**
  genuine inverter firmware — a 71 KB Cortex-M4F power-stage DSP image.
  It does NOT contain the 0x0FA0 register map (no register constants in
  any encoding): the Modbus map lives in the inverter's comms processor,
  whose firmware is not distributed via OTA. The sleep-register question
  cannot be settled from distributable firmware.
- Two more OTA types discovered and captured: `cabinet` v1.1.11 (CAN/BMS
  bridge) and `sidecar` v1.0.4 (housekeeping MCU, matches sysfs
  mcu_version). Both speak Bmtp; no register map either. Images in
  `emaldo-capture/firmware/ota/`.
- Read-only FC03 sweep of the inverter found an **undocumented
  0x1000..0x10FF register region** (config space: power limits, battery
  voltage curves, grid thresholds) — recorded in REGISTERS.md. No
  documented sleep register; write-probing it is unsafe remotely.
- Vendor API still answers OTA queries (module reg JWT from the
  November capture); `iot` and `inverter` types also still served.

## 2026-12-01 (evening) — 0x0FD3 "AC off" is a no-op on this unit; the bleed is not switchable

Tested whether the ~170–210 W housekeeping bleed can be switched off by
turning the inverters off (`0x0FD3 ToggleAlternatingCurrent`, the
register the vendor's `lowpowermode` package drives via
`turnOffInv`). Live window, vendor app stopped, dead-man restore armed:

- FC06 to 0x0FD3 times out; **FC16 count=1 works** (echo + read-back
  verified, `0x0FD0` block reads `[505, 0, 1, <0|1>]`).
- All three inverters AC-"off" for 10 min: CAN pack current steady at
  ~−178 W bleed throughout — no change. Meter import unchanged.
- Charge test with AC verified off (`0x0FD3` reads 0): +1500 W command
  produced +6.6/+7.4/+9.0 A pack currents — identical to AC on. The
  register does not gate the power stage, the grid port, or the bleed.
- Conclusion: the bleed is always-on housekeeping (control PSUs, BMS,
  cabinet, module), not switchable by any known register. The `Hold`
  intent (buy the bleed from the grid in cheap slots) remains the
  correct mitigation. The vendor's own low-power mode drives the same
  register, so it presumably saves nothing on this hardware either.
- House topology confirmed by the owner: the house is not fed through
  the inverters (no blackout even with the battery off entirely).

## 2026-12-01 — driver: grid-telemetry freeze, 2x capacity, 3x setpoint fixes; hold intent; week-monitoring retention

A 48 h live-data review (history.jsonl + CAN probe + writes.log) found the
driver steering with wrong numbers on four axes; all fixes are deployed on
the unit and live-verified unless noted.

- **Grid telemetry froze after the first meter reading.** `meter.rs`
  mirrored the b-sensor into `st.grid` only while import/export were both
  0 — false forever after the first publish — so grid (and the derived
  load, history, and the optimizer's load input) sat hours stale (grid
  pinned at 545 W through an 8 kW charge). `PowerReading` now carries
  `source`/`updated_at`; the meter mirrors whenever no fresh (<60 s)
  MCU/inverter reading exists. Live: history grid tracks the meter again.
- **Battery capacity read 2x high.** BAK record 4 (`full_charge`, ~9860)
  is 10 mAh units (98.6 Ah ≈ 5.1 kWh/pack at ~52 V — the emd battery's
  0x1008/9 unit family), not Wh; the bank read 29.6 kWh instead of ~15.5
  kWh and the optimizer planned up to 17.25 kWh of discharge at 79 % SOC.
  `can.rs::pack_capacity_wh` converts via measured pack voltage. Live: the
  plan at SOC 54 % now budgets 5.25 kWh instead of 9.00.
- **Power limits applied per phase, not system-wide.** The FC16 fan-out
  wrote the configured wattage to each of the 3 phase inverters, so
  `charge_limit_w=3000` pulled ~8 kW (live history: 8.1 kW charge events —
  on a 16 A / 11 kW subscription). `WriteRequest.system_watts` +
  `Controller::request_system`: policy setpoints are divided per phase
  (journal shows "N W/phase x 3"); the range gate checks system watts
  against per-phase limit x phase count. Raw `write_register` keeps
  per-register semantics.
- **Setpoint write churn.** The 30 s keepalive rewrote an unchanged
  setpoint ~2900x/day (~1 MB/day journal). Now `control.keepalive_secs`
  (default 300), write-on-change otherwise. Additionally the optimizer
  plan is cached per slot (`PlanKey`: slot boundary, price/solar update,
  2 % SOC bucket, limits) instead of recomputed — and re-written — every
  5 s tick; the reserve clamp still applies per tick.
- **Housekeeping bleed is now measured and planned around ("hold").** The
  battery loses a measured ~170-210 W at setpoint 0 around the clock
  (power-electronics housekeeping, ~5 kWh/day — the "constant drain" seen
  with the vendor app too). The policy engine keeps an EMA of it
  (`policy.self_consumption_w`, MQTT/web-visible;
  `policy.optimizer.self_consumption_w` overrides). The optimizer's new
  `Hold` intent buys that energy directly from the grid in slots priced
  below cheapest/eta (and in PV-surplus slots) with a small positive
  setpoint ≈ battery net 0, instead of round-tripping it through the
  battery at ~0.9 efficiency.
- **`derive_load` sanity clamp** (-2 kW..50 kW): a frozen grid plus a
  charge spike produced −7.6 kW "load" samples; inconsistent balances now
  keep the previous value.
- **History retention 48 h → 8 days** and samples carry the active
  setpoint (`sp`), so a full week of driver behavior can be reviewed
  before the next tuning round.
- **RE lead for sell-back** (recorded in ISSUES.md at the time, since
  closed): the vendor binary's anti-reflux is a closed loop over the
  b-sensor (`M3P3F4 ConfigureAntiReflux`), and `BatchSetPowers` can
  *disable* anti-reflux — export may be unlockable; untested.

## 2026-12-01 (later) — 0x0FDD is a SIGNED cap: discharge fixed, export unlocked

Follow-up to the entry above, same day. The morning's RE + live window
rewrote the export story:

- **RE (vendor binary v2.35.5, pclntab + capstone):** the anti-reflux
  strings belong to the INVT driver; the HiSolar/centralized bus
  `SetAntiRefluxSettings` returns "To be implemented"; the M3P3
  anti-reflux is a software loop in `psyche`
  (`actAccordingToModePolicyM3P3F4`, b-sensor based), and every selling
  mode (`fullEffortLoadAndSell`, manual selling) actuates through the
  ordinary 0x0FD8/0x0FDD setpoint path. There is no anti-reflux register
  to unlock on this unit.
- **Live window (write-probe, vendor app stopped, block restored after):**
  `0x0FD8=−3000` with `0x0FDD=+3000` → no discharge at all. Same setpoint
  with `0x0FDD=−3000` → **2.66 kW export** on the written phase (b-sensor
  phase A 310 W import → 2659 W export, voltage 232.8→235.4 V). So 0x0FDD
  is a *signed* hard cap: it must mirror the setpoint's sign. The old
  "discharge settles at house load — grid export is off" was this cap,
  not export protection.
- **Driver fix:** `bus::write_setpoint_all` and the `control.rs` RMW now
  write 0x0FDD = setpoint on every setpoint write (both signs), instead
  of only raising it for positive setpoints. Until now every discharge
  the optimizer planned was silently capped to ~0 — the 48 h history has
  not a single discharge sample beyond −400 W despite discharge plans;
  the battery has effectively been charge-only since takeover.
- Consequence: discharge slots now really discharge, and any discharge
  beyond house load exports at raw spot — selling is now a policy
  decision (price threshold, `grid_limit_w` as export clamp), not an
  unlock. Docs: REGISTERS.md (signed cap + export section),
  DRIVER_OPERATION.md corrected, ISSUES.md #3 closed and removed.

## 2026-11-29 — display: userspace UC8276 spidev backend (busy-gated); the fb0 path cannot do full refreshes

The same-session follow-up to the entry below, with the full RE record now
in **docs/PANEL_UC8276.md**. Corrections to what we believed hours earlier:
BUSY (gpio-31) is raw **LOW = busy, HIGH = idle**; `fb_uc8276` waits for it
to return HIGH with a **~2.7 s** cap (not 2 s, and not an assert-wait); the
update trigger is fb_deferred_io faults + ~1 s worker, not fsync/msync; the
frame payload skips byte 0 (vendor quirk); full waveforms measure ~4.5 s.
That cap-vs-waveform gap is exactly why a full refresh can never be driven
safely through /dev/fb0 (392 timeouts on this unit).

New `app/src/panel.rs`: a userspace UC8276 driver over spidev3.0 + sysfs
GPIOs (idempotent unbind of fb_uc8276 at start-up), replaying the vendor's
exact command streams — diff updates with the vendor's own LUT set (tables
dumped from live kernel .data), full refreshes with the vendor's own
recovery sequence (HW reset + init commands + full LUTs). It gates every
submission on BUSY (never submit while LOW; after activation wait for
LOW-then-HIGH), maintains `/run/screen_state` for the vendor app, and
recovers from busy-at-submission with reset+re-init. Two vendor-kernel
spidev traps had to be found the hard way: `SPI_IOC_WR_MODE` was patched
out of the ioctl switch (EINVAL — rely on the DT line settings) and writes
are capped at 420 bytes (EMSGSIZE — chunked). `panel-probe` added as a
standalone BUSY-logging diagnostic. Config: `display_backend` ("fb"
default, "spidev" on the unit) and `display_full_every` (default 900 s;
ignored with a log note on the fb backend). Deployed to the battery unit
with `display_backend=spidev`: boot paper clear + diff updates + 60 s
full-refresh test cycles all clean, `dmesg` free of busy timeouts.
Docs: ISSUES.md #1 rewritten, PANEL_UC8276.md added.

## 2026-11-29 — display: polarity reverted, black-flash removed (root cause: fbtft busy-timeout desync)

The 82a4c50/b7bb2c5 flash theory was wrong on both counts. Ground truth,
established by dumping `/dev/fb0` (`dd`, the device *is* readable) to a
PNG and comparing with the panel: **standard polarity — set bit = dark**;
the "panel inverts" observation was an artifact of dropped updates. The
panel is fbtft `fb_uc8276` built into the kernel (spi3.0, 10 MHz), not an
NXP mxc_epdc controller. Per fsync fbtft computes a dirty-row range;
mmap writes leave it degenerate (`start_line=299 end_line=0` in the log)
so it always ships the whole frame, and it waits on BUSY (gpio-31, the
`rd` line) with a vendor-patched **hard 2 s cap** — while UC8276
full-inversion waveforms run 2–4 s. Every black flash therefore timed
out (365 `busy signal timeout` lines), the driver proceeded anyway, and
the busy controller ignored the follow-up commands → framebuffer/panel
desync → persistent black bars. `INK_POLARITY_NORMAL = true` (paper =
cleared bit), `epd_flash` deleted, boot clear back to two plain paper
passes, `display_flash_every` default 0. Deployed; the boot clear's own
big diff accounts for the last few timeout lines — diff-only operation
afterwards produced none.

## 2026-11-29 — e-ink ghosting: forced full-inversion refresh cycle

The diff-based refreshes are all *partial* updates; the closed vendor
EPD module picks partial waveforms, and particle charge builds up into
visible ghosting within minutes. Added `epd_flash`: fill the whole
framebuffer black, refresh, fill white, refresh — each a full-frame
write so the controller's frame comparison forces full-update
waveforms (also alternates drive polarity across the sheet, helping
VCOM banding). Runs as a boot clear (replacing the old two-white-pass
clear) and every `hardware.display_flash_every` content updates
(default 5, 0 disables). Deployed to the unit; visible effect: a short
black-white flash before the repaint.

## 2026-11-29 — steering register found: the battery now charges and discharges on command

The verified writes landed but the battery never moved: `0x0FDD`
(`SetBatteryMaximumPower`) is a **cap**, not a command. From the vendor
binary's pclntab (`SetMaximumPower`/`BatchSetPowers`) plus live probes:
**`0x0FD8` is the signed-watts steering register (+ = charge)**, written
via the FC16 block `0x0FD8..0x0FDD` (FC06 and single-register FC16 are
rejected there; the value applies ~1 s after the echo). One-port
`+3000` → +10…+12 A pack currents, `−1500` → −6…−8 A, exact restore
after. `RegisterActuator` now targets `0x0FD8`. End-to-end on the
service: `mode=charge` → **+44/+47/+57 A charging**; `mode=discharge`
reverses (settles at house load — grid export is off); `optimize` idles.
Supporting fixes: `--rs485-read "fc:addr:count,..."` (0x-hex) for region
mapping; `WRITE_FC=16` block RMW widened to `0x0FD8..0x0FE7` with read
retries (the x16 read intermittently needs one); `WRITE_REG` hex parsing;
and `vendor_app_running()` switched from `pgrep -f` (self-matching any
shell mentioning the path — random role flips) to an exact
`/proc/<pid>/exe` comparison. The three inverter ports are phases of one
M3P3 system on one bank.

Fail-safe for a dead driver: the inverter **latches the last setpoint**,
so a crashed/stopped driver would keep charging/discharging at its last
command. Added `--zero-setpoint` (writes `0x0FD8=0`, verify-retrying,
skips while the vendor app owns the bus) wired into the unit as
`ExecStopPost=` (also runs between crash-restarts) and `ExecStartPre=`
(clears anything latched before boot). Live: stop the service under an
active `charge +3000` → hook logs `written, verified 0` on all three
inverters, independent reads confirm 0.

`docs/ISSUES.md` 2d has the evidence.

## 2026-11-29 — the optimizer now drives the battery (live)

The driver never attached to the inverter bus: the ghost-node liveness probe
added the day before read `0x1012` **count 1** — refused client-side by
`reject_single()` before touching the wire (and `0x1012` is the MCU's Bmtp
command, not a Modbus register). Every port therefore looked permanently
silent while `writes.log` piled up 3101 `snapshot failed: bus not connected
yet` lines. Fixed: the probe reads the setpoint block it actually needs
(FC03 `0x0FD8 x6`) and keeps any port that answers at all.

Live window on the unit (vendor app stopped, `--rs485-probe` + one-shot
`--write-probe`): all three inverters answer FC03 `0x0FA0 x43` and
`0x0FD8 x6` at slave 1; `0x0FAF x18` answers neither FC03 nor FC04, and
`0x0FD3 x14` does not read. Followed that evidence into the code: poll
telemetry moved FC04→FC03 with slow-block-only degradation, `ensure_snapshot`
covers the answering `0x0FD8 x6` block and no longer fabricates zeros, and
the `--write-probe` restore leaves the pre-test value instead of 0. Live
config: `power_scale` 10→1 (block values are plain watts), `mcu_protocol`
back to false (silent link, was reconnect-hammering `/dev/mcu1`).

Result: `serial connected 3 port(s)` and `0x0fdd ... written+verified` every
policy cycle. Telemetry events are now mirrored to stderr
(`driver-stderr.log`) — no web password needed to watch them.
`docs/ISSUES.md` 2c records the full matrix.

## boot-order unit removed

`emaldo-netguard.service` was ordered `Before=network-pre.target` with
`DefaultDependencies=no` and also stopped `pppd`/downed `ppp0`, putting it ahead
of the vendor's own interface bring-up. The signature it produces is a unit with
radios associated but no IP layer on any interface, and the vendor app then
fails every network operation. BLE (read-only) confirms
associated-but-no-address.

The unit is removed, and the guard now runs as `ExecStartPre=` on
`emaldo-local.service`, after `network-online.target`, where it cannot preempt
the network stack or strand the box. The fault signature and the rule that
prevents it are in `docs/NETWORK_BOOT_FAULTS.md`. Every other change from this
day is unaffected and committed.

---

# Deployed to the live unit 

ARMv7 build pushed to `/root/emaldo-local/emaldo-local` (old binary kept as
`backups/emaldo-local-20261127-1305`, config as `config.json.pre-deploy-*`).
Since the unit restarted: versioned API (`/api/v1/*`; the old `/api/*` paths
answer 401), `/api/v1/role` → `{"role":"bridge","authed":false}`, one page on
`:4443`, 14 MQTT discovery configs republished, bridge RSS ~4 MB, CPU ~12 %.

One regression found during verification and fixed on the spot: the run's
`writes_enabled` read `false` while warm-up held the engine off. The actuator
now reports the gate from the config, not from its last attempt.

Bridge soak running: 30 samples, one a minute.

---

# E-ink: full clear at start, role-aware 

Leftover pixels after a role switch came from two things: the boot clear only
repainted the visible rectangle of the mapping, and nothing cleared the panel
between roles. The clear now fills the whole mapping, repeats after 1.5 s, and
is owned by the role that draws the screen: the driver clears by default
(`hardware.display_clear_on_start`), the bridge adopts what is on screen unless
the flag is set. The refresh trigger stays the vendor's fsync of the fb fd;
the mxc_epdc update ioctls all return ENOTTY on this unit (probed and recorded
in docs/ISSUES.md #1b), so no unverified ioctl ships.

Tests: 146 (2 new: full-mapping clear, role default).

---

# Driver writes by default, --read-only 

The driver role owns the bus it runs on, so `control.writes_enabled` now
defaults to **on** there; `emaldo-local driver --read-only` (in-memory only, the
file keeps the operator's choice) or `control.writes_enabled=false` makes every
write a journaled WOULD-WRITE. The bridge role keeps the gate **off** in its own
constructor: there the vendor app controls and only the E2E override table
moves the battery. A config file that predates the gate reads as closed.

Tests: 144 (2 new: role defaults, absent gate in an old document).

---

# JSON only, with comments 

The TOML reader, the `toml` dependency and the standalone-install migration are
gone: this project's config has only ever been JSON. `/root/config.toml` is the
*vendor* app's file and is still written by the mode switch — that is a
different document and unchanged.

The config parser now accepts `//` comments to end of line (string-aware:
`"https://…"` is untouched) and the writer keeps them: a save rewrites only the
values of the top-level keys the saving role owns, splicing them into the
original text, with new keys appended before the closing brace. Every rewrite
is re-parsed and compared against the intended document; on any disagreement
the value is serialised plainly instead, so a comment-preserving bug can never
store a config that reads back differently. Verified live: a commented file
saved by the driver (61 bridge keys kept) and then by the bridge (driver table
kept) still carried its comments and its `https://` URLs.

Tests: 142 (2 new: new-key insertion, comment survival across a real save).

---

# One config file, versioned API 

**API is versioned again**: every route lives under `/api/v1/` in both roles
(`/api/v1/role`, `/api/v1/status`, `/api/v1/stream`, …) and the page calls only
that prefix, so a future break lands as `v2` beside `v1` instead of on top of
it.

**One config file**: `/root/emaldo-local/config.json` holds the bridge's keys
at the top level and the driver's struct under `driver`. Neither role rewrites
the other's keys:

- `config::shared::merge_driver_doc` keeps every top-level key when the driver
  saves; `bridge::config::Store::document` keeps the `driver` table when the
  bridge saves. Both write 0600 atomically with the usual `.bak`.
- `config::shared::classify` tells a shared JSON document from a pre-merge
  TOML file; a standalone driver install is folded in once at start-up
  (`shared::migrate`), the old files kept as `config.json.pre-merge` /
  `emaldo-local.toml.pre-merge`.
- `emaldo-local-driver.service` now runs `driver --config
  /root/emaldo-local/config.json`; the driver's default path is that file and
  the 48-hour history lives in the shared `paths.state_dir`.

Proof, both roles on one scratch file: driver started from a document with 61
bridge keys, bound the `driver.web` address, saved `device.name`; the file then
still had all 61 keys (users, mode, ports). The bridge loaded it, wrote
`policy.reserve_percent`, and the `driver` table survived unchanged.

Tests: 137 (2 new: cross-key preservation on driver save, TOML→shared
migration).

---

# One page, one port, one auth model 

The two operator UIs are one document (`app/src/web/index.html`), embedded by
both roles; panes carry `data-pane="bridge|driver"` and the page asks
`GET /api/role` before showing anything. The driver's old page (47 KB in
`app/static/`) and the bridge's standalone setup/sign-in pages are deleted.

What the page now assumes of both roles, and what was added to make it true:

- `GET /api/status`, `/api/stream` (SSE), `/api/history`, `/api/events`,
  `/api/role`, `POST /api/setup|login|logout|password` answer in both roles;
  `/api/status` carries a `role` tag. The driver's `/api/v1/*` routes are gone
  (they had no caller left).
- One auth model: session cookie `emaldo_sid`, `x-emaldo-local` on every POST,
  PBKDF2-HMAC-SHA256 at 100 000 iterations (`util::hash_password` now matches
  the bridge's), and the driver applies the bridge's LAN gate
  (`web.lan_only`, `web.lan_cidrs`) before the TLS handshake.
- One address: the driver default listen port moved `:8443` → `:4443`.
- `POST /api/role` hands the box to the other unit (`systemctl enable --now
  emaldo-local[-driver]`; the units `Conflicts=` each other, so the switch is
  one command from either side).
- `emaldo-local` with no role word now runs `auto`: bridge when
  `/root/bin/app` is running, driver otherwise (`detect_role`). An explicit
  `run`/`bridge`/`driver` still wins.
- `POST /api/config` in the bridge role accepts dotted paths
  (`policy.mode`, `policy.reserve_percent`, `policy.charge_limit_w`,
  `policy.discharge_limit_w`, `control.writes_enabled`); before, the plan
  pane's "Apply policy" wrote nothing because the whitelist dropped them.
- History reads the shared `paths.state_dir` in both roles.

Safety fix found on a dev box: the bridge's pin-repair path called
`systemctl restart monitor.service` on any host whose `vendor_db_dir` was
simply missing, which raises a polkit prompt on the operator's desktop.
`restart_vendor_app` now requires the vendor db directory or the unit files,
and the UI's self-restart requires the configured unit to actually exec this
binary (an inherited `INVOCATION_ID` is not evidence).

Tests: 135 (3 new: dotted config write, restart refusal off-unit, vendor
restart skip). Surface probed by hand on both roles: role probe, setup,
login, status, SSE frame, history, password change, LAN gate drop
(`exit 35` off-LAN), restart refusal.

---

# The optimizer runs in the bridge role too 

Cost-aware control no longer needs the Modbus side of the house. The bridge role
now fills the shared `telemetry::State` from the module's E2E reports
(`app/src/bridge/telem.rs`, 5 s merge of `mqtt_pub::state_from_bridge` - skipping
the merge when the module has gone quiet, so `updated_at` ages and the watchdog
sees the gap), starts the price and PV feeders against it, and runs the same
`policy::Engine`.

Actuation went through a seam instead of a register:

- `control::Actuator` / `control::Applied` (`app/src/control.rs`): apply watts,
  report what was confirmed. `RegisterActuator` is the driver's path - watts
  divided by `control.power_scale` into `BAT_MAX_POWER`, through all the existing
  gates (whitelist, range, rate limit, `writes_enabled`, pre-write snapshot).
- `bridge::actuate::E2eActuator` is the bridge path: the plan becomes the
  module's own 96-slot quarter-hour table, written with the same `0x1a` command
  Home Assistant uses (`e2e::write_override`), and mirrored into the relay store
  so `0x1b` readers see it at once. The table speaks SOC targets, not watts
  (`1..=100` charge up to, `0x81..=0xFF` discharge down to `256-value`, `0x00`
  forced idle, `0x80` no override), so the trajectory is walked from live SOC and
  capacity; slots the plan does not cover keep the module's behaviour, except in
  the static modes, where the setpoint covers the day (`charge` writes the
  high-marker target, `discharge` the reserve, `idle` forces idle).
- `policy::PolicySource` answers the loop's two config sections, so the driver
  reads them from its TOML and the bridge from `policy` / `control` inside
  `config.json` - both off-by-default and dry-run until `control.writes_enabled`.
- `/api/status` gained the `optimizer` block (policy, actuator, prices, solar) so
  the plan and where it landed sit next to the module's numbers.

Bench evidence (`emaldo/emubench`, app v2.35.3 against the bridge, static
`charge` mode): actuator `write_count 1`, log `override written (96 slots, high
72 low 20)`, and the schedule the module reports back reads `charge-high (72%)`
across the day; 949 state publishes and 11 Home Assistant discovery configs
arrived at the broker.

Three operational fixes came out of running it:

- **The resolver pin is now kernel-enforced.** The vendor network stack keeps a
  dhclient alive (`netctl-supervisor` logs `re-own missing dhclient on eth0`
  every ~18 s) and dhclient rewrites `/etc/resolv.conf`, so re-pinning from
  userspace every 2 s was a race with 430 log lines behind it. `use_local_resolver`
  now writes the block and sets `chattr +i` (`resolv_immutable`, default on);
  if the file is locked with the wrong content inside it is unlocked, rewritten
  and locked again; `mode vendor` clears the attribute before restoring. The
  per-pin line moved to Debug and the rate-limited rewrite note counts the
  rewrites.
- **`config.json` edits made while the bridge runs are no longer lost in
  silence.** The bridge writes its in-memory config back on every save, which
  quietly reverted a hand edit on the bench (the topic prefix went back to the
  default). The store now compares the file's stamp before saving and the poller
  logs the mismatch once per 10 minutes; restart to pick a hand edit up.
- **Restart races stop the process no more.** API, UI and relay binds retry for
  ~6 s (`bind_retry`): systemd starts the replacement while our own shutdown is
  still draining the relay, which previously read as `cannot bind ... Address
  already in use` and a crash loop.

`emaldo-local version` and the startup banner now report one version
(`CARGO_PKG_VERSION`, 0.2.0) instead of the bridge's stale 0.1.0 next to the
driver's hardcoded `0.2.0-phase2`.

### Same day, on the live unit

The bridge went from bench to the battery with the same binary, and the
operator surface grew to make that workable over SSH:

- `config` accepts dotted keys (`policy.enabled=true`, `prices.area=SE4`,
  `solar.latitude=55.72486`) and types decimals as floats - the first attempt
  on the battery was rejected with `invalid type: string "55.72486", expected
  f64`, and a rejected batch writes nothing. Keys are validated against the
  typed config, so a typo lists the options that exist one level up.
- Global options before the command word no longer drop the command into the
  driver role: `emaldo-local --config X config` used to fail with
  `unknown argument "config"`, which is exactly how `install.sh` calls it.
- `install.sh` keeps the three binaries it replaces in
  `backups/emaldo-local-<stamp>`; a rollback is one `cp` plus a restart.
- The optimizer now leaves the UI: `<prefix>/policy/{mode,setpoint_w,reason,status}`
  and `<prefix>/control/{writes_enabled,write_count,last_result}` are published,
  and one Home Assistant discovery sensor (`optimizer`) carries the plan as
  attributes. On the battery that reads
  `WOULD-WRITE override (96 slots): optimize: soc=22% floor=28% cap=100%, 116
  slots, charge 11.54 kWh, discharge -0.00 kWh, bar 0.326 EUR/kWh` with
  `write_count 0` - the plan exists, nothing was sent, and it is visible without
  the operator password.
- Re-pinning `/etc/resolv.conf` no longer stacks copies: the vendor's `networks`
  binary copies the file through `/etc/resolv.conf.wlan0` and back, so our block
  and our upstream note came home inside the DHCP version and accumulated. The
  rewrite now strips every managed block and note and keeps one `nameserver`
  line per address. The lock is kernel-enforced and survives: `lsattr` reads
  `----i--------` on the battery.
- What the module reports about itself is kept: `state/metrics-last.json` (0600)
  holds the decrypted `submit-v2` / `submit-high-freq-data` body (`data[]` with
  `ac`, `b`, `bct`, `bh`, `bid`, `brt`, `cl`, `fm`, `is`, `m`, `mm`, `p`, `pm`,
  `sp`, `t`, `v`, plus `id`, `model`). The three pack barcodes in it are the same
  three the `0x06` reads return, so the report is a second source for the same
  packs; the values are not yet mapped into the telemetry model.
- A rejected E2E reply now says what came back instead of "module did not answer
  in time" (bytes decrypted and the first 24 in hex, at Debug).

Tests: 129 unit tests, 11 new - plan-to-table encoding (SOC trajectory, reserve
clamp, no-override beyond the horizon, self-use), static-mode day coverage,
marker derivation and direction confirmation, `mktime`-based day start,
`RegisterActuator` scaling and clamping with the write gate closed, the bridge
config's new sections defaulting safe and round-tripping, and the config
clobber flag.

---

# Bridge role publishes telemetry; three E2E/MQTT fixes 

The bridge role now feeds the shared `telemetry::State` and publishes it, so a
single MQTT/HA surface works whichever role is running. New
`app/src/bridge/mqtt_pub.rs`: `state_from_bridge` folds the module's E2E reports
(`0x30` power flow, `0x06` pack records, `Bridge::record_power_flow` daily
totals) into `State` — protocol signs kept (battery + = charge, grid + = import),
the three load legs summed, packs aggregated capacity-weighted (SOC/SOH), summed
energy and current, hottest pack for temperature — and a thread reconciles the
running client with the `mqtt` block of `config.json` (off by default),
publishing availability on transitions and discovery on every CONNACK. The
device id comes from one shared rule (`util::device_id`, `/root/.device_id`
first), so both roles register the same Home Assistant device.

Three bugs found on the live unit, each with a test:

- pack/cabinet/inverter reads (`0x06`, `0x0D`, `0x04`) never answered inside the
  2.5 s `CMD_TIMEOUT` (they cross the module's CAN side); `e2e` now uses
  `BUS_CMD_TIMEOUT` (9 s) for those, and the log stopped filling with
  `battery failed: module did not answer in time`.
- the same `0x06` number also carries non-pack answers; decoded at the pack
  offsets they looked like SOC 10778 / SOH 4112 / 695 degC and reached the UI.
  `emaldo-proto::cmds::parse_battery_info` now rejects SOC/SOH > 100 and a BMS
  temperature outside -40..125 degC.
- the MQTT publisher retained `offline` on the first tick and never published
  `online` again, so Home Assistant kept entities unavailable while fresh
  values arrived. Availability is now published on the transition both ways.

Also: `mqtt.unique_prefix` (default `emaldo-local`) makes the Home Assistant
unique-id namespace configurable, because HA ignores discovery configs for
unique ids whose entities were deleted in its UI; `{"op":"telemetry"}` added to
the `127.0.0.1:1052` control socket (last decoded device reports with age).
113 app tests + 19 `emaldo-proto` tests green.

Live proof (`emaldo-driver.service` stopped, bridge publishing): 8 discovery
configs, retained `online`, HA shows `sensor.power_core_live_*` = SOC 73.0 %,
battery 800 W, 24.95 degC, 52.87 V, −15.15 A, 21168 Wh of 29592 Wh across 3
packs, plus grid/PV/load and the two daily totals — all from module E2E reports.

---

# Display refresh: vendor uses fb fsync/msync, not an ioctl

Fix for ISSUES #1 (panel blank when only our renderer drives `/dev/fb0`). RE of
`app.bin` `internal/display/abi` shows the vendor never issues an fb ioctl: it
maps `/dev/fb0` and its only update call is `mappedFramebuffer.Sync` =
`os.(*File).Sync` after each frame. `driver/src/display.rs` now `msync(MS_SYNC)`s
the written mapping on the live char device and skips it on the emulator's
regular-file backend; the old no-op `FBIOPUT_VSCREENINFO` guess is gone. Two
new unit tests (71 total). Needs a live check, with the strace/modinfo
experiment recorded in `docs/ISSUES.md` #1 if the panel stays dark.

---

# Vendor BLE, config keys and the CAN bus

Analysis additions from the same vendor image `docs/REGISTERS.md` was built
from (`6102ea751f963eea.bin`). **Documentation only — no behaviour change, no
code touched, nothing validated on hardware.**

## New docs

- `docs/BLE-GATT.md` — the vendor's BLE profile: one service + one write
  characteristic (properties `0x0C`) + one notify characteristic (`0x10`),
  nine UUID literals split between a per-model selector
  (`providers.ProvideBluetooth`, models `INVT10_1_0` / `INVT15_1_0` /
  `BST_1_0` / default) and advertising (`sockets/ble.buildOptions`), plus the
  25 dispatcher verbs. Directly relevant to `internal/bled` (FW-1.1).
- `docs/VENDOR-CONFIG.md` — the 155 TOML keys the stock firmware accepts.

## Corrections / additions to existing docs

- `docs/REGISTERS.md` — new § **CAN**: the vendor also drives `can0`
  (`CanSetBaudRateSocket`, `can_restart_ms`, `can_check_interval`). Modbus RTU
  covers the polled registers; CAN is the plausible fast-control path for FCR
  and power setpoints. Frame format still unknown.
- (takeover-repo `IMPLEMENTATION_MAP.md`) — BLE section now records the recovered profile
  shape and the two config keys (`ble_service_uuid`, `no_ble_crypto`) that
  make "fixed key/IV" a default rather than a constant; FCR section notes the
  CAN transport; OTA section records the vendor force semantics.

## Two things worth knowing operationally

1. **The API/OTA endpoints are config keys**: `base_url`, `data_url`,
   `custom_check_update_url`, `custom_check_update_policy`. The strings
   `http base url` / `http data url` in the binary are CLI help text, not TOML
   keys — writing those into `config.toml` does nothing. `custom_check_update_url`
   means OTA can be redirected without the BLE route.
2. **Vendor OTA force flag**: retry limit 5, persisted `HasForceUpgraded`, and
   an unfinished forced update blocks the module from reporting itself
   registered.

## Also recovered (reference only)

- msct opcodes: `0xa093` = "get price setting", `0xa103` = "get all support
  features" (the sibling repo's `APP_COMMANDS.md` labels `0xA103` as
  `update_chips` — worth a joint check).
- 1 033 `json:"…"` struct tags (payload field vocabulary) and BMS safety
  thresholds the module enforces itself (`Cell voltage difference > 4V → stop`,
  `< 45V → 0.2c limit`).

## TODO

- [ ] AES key/IV for the encrypted BLE GATT path (not present as a literal).
- [ ] CAN frame format / bitrate / node ids.
- [ ] Verify the UUID→model branch mapping against a live GATT enumeration.

---

# Changes: hermes reader uses the recovered register map

`internal/hermes/reader.go` now reads the inverter and battery registers
recovered from the vendor firmware (see `docs/REGISTERS.md`). The new tests
pass and the ARMv7 build works. **Nothing has been tried on real hardware
yet.**

## What changed

### `internal/hermes/serial.go`
- `ReadInputRegisters` (function 04) is replaced by `ReadHoldingRegisters`
  (function 03). Function 03 is the only read the vendor firmware uses.
- The 3-byte header is read first, so an error reply from a device comes back
  straight away instead of after the 2 s timeout.
- Invalid read lengths (0 or more than 125 registers) are rejected.
- No longer crashes if the port has no read-deadline method.

### `internal/hermes/reader.go`
The guessed little-endian offsets are gone. Each value now comes from a
named, big-endian register with the vendor's scale factor. Each poll does
three reads:

| Read | Device | Registers | What it gives |
|---|---|---|---|
| Inverter (required) | slave 1 | 97 starting at 0x3600 | PV power (PV1 + PV2), battery power, grid frequency (÷1000), inverter temperature and output power, battery voltage/current as the inverter sees them |
| Grid meter (optional) | slave 1 | 0x3662–63 | grid power |
| Battery (optional) | slave 2 | 47 starting at 0x1000 | SOC from 0x102E, plus voltage, current, SOH, cycle count, highest cell temperature, remaining and full capacity in Wh |

- If the meter or battery doesn't answer, the rest still updates.
- Load is now calculated as grid + PV − battery charging.

### `internal/config/config.go`
- The default port is now `/dev/ttyCH9344USB3` (inverter A) instead of
  `/dev/ttymxc2`, which is the MCU link, not Modbus.
- The default battery slave is 2 instead of 247.

### Docs
- `docs/REGISTERS.md` is replaced with the full register map recovered from
  the firmware.
- The hardware section of the takeover-repo `IMPLEMENTATION_MAP.md` is corrected.

### `internal/hermes/reader_test.go` (new)
Checks the decoding of both blocks, short or truncated replies, error replies,
and a full poll against a fake Modbus device.

## TODO

These are marked `TODO(validate)` in the code.

- [ ] **Signs.** The firmware doesn't show which way the battery power, grid
      meter and battery current are signed. This app expects charging and
      importing to be positive. If any of them read backwards on the device,
      the derived load will be wrong too.
- [ ] **Power units.** The 32-bit powers are probably 0.1 W steps (so dividing
      by 10 gives watts), but that needs checking on the device.
- [ ] **Battery port.** Which port the batteries are on is still unknown, so
      the battery is polled on the inverter's port for now. If it doesn't
      answer there, SOC stays empty and the battery voltage and current fall
      back to the inverter's readings.
- [ ] **Inverters B and C.** Only inverter A is polled. B and C are on
      `/dev/ttyCH9344USB0` and `/dev/ttyCH9344USB2`; supporting them means one
      reader per port.
