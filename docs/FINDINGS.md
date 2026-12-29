# FINDINGS

Everything here was derived by black-box reverse engineering on a single
Power Core 2.0 (BMT module, model `PC1-BAK15-HS10`, fw iot `v2.35.3`) while
the vendor cloud was still up. See `docs/PROTOCOL.md` for the wire protocol
and `docs/API.md` for the REST API.

## Confirmed

> REST envelope: the **app SDK** (`gm=1`) and the **module** (`gm=2`) differ.
> The app (`docs/API.md`) encrypts the `json`/`token` form fields with **RC4**
> keyed by `APP_SECRET`; the module's `gm=2` path uses **AES-256-CBC** keyed by
> `APP_SECRET` with the IV from the `iv` form field (below).

1. **Module HTTP API (gm2)** — the module speaks the same API as the app but
   with `gm=2`: `json`/`token` form fields are **AES-256-CBC** with key
   `APP_SECRET` (the global app secret, see `emaldo_re/const.py`), IV = the
   16 ASCII chars in the `iv` form field, payload base64-encoded (URL-encoded
   in the form). Requests also carry the module's own JWT
   (`{"unique_id":"<bmt_id>"}`, HS256, no expiry observed) as the token.
   We can now *decode every module call*: `e2e-bmt-login`, `iot-online`,
   `metrics`, `bmt-save-event`, `get-latest-ver-url`, `update-eid-v2`
   (SIM eID, not the e2e id), `get-global-config`, `get_master_switch`,
   `get_master_config_area`, `get-default-price-percent`,
   `insert-bmt-reboot-log-many`, `get-balance-contract-status`,
   `get-cloudflare-r2-upload-token`, `submit-bmt-low-freq-data`, `e2e-bmt-logout`.

2. **OTA / firmware retrieval** — `POST /bmt/get-latest-ver-url/{APP_ID}`
   body `{"types":["iot"],"id":"<bmt_id>","model":"<model>"}` returns
   `{"versions":[{"latest_version","min_version","url","md5","type"}]}`.
   The URL is a **public unauthenticated** file:
   `https://files.oms.emaldo.com/new_firmware/iot/6102ea751f963eea.bin`
   (md5 verified; that host/path form was decommissioned — see the
   2026-12-03 note below for where iot/cabinet/sidecar downloads live now). We downloaded it: a 31 MB **Go binary (32-bit ARM ELF)**,
   internal module path `gitlab.sca.im/server/bmt-go`, app name `hermes`.
   ~10k function names survived in pclntab (`bmtgo_symbols.txt`, 10k lines)
   including the whole e2e stack: `msct/e2e` (CloudConn/UserConn/BgConn,
   `CheckIsProxyMsg`, `CheckIsServerMsg`, `GenIv`, interceptors),
   `msct/codec`, `blep/codec` (BLE AES codec, fixed key),
   `internal/checkupdate` (OTA), `internal/mqtt` (command handlers),
   `internal/eventcloud` (MQTT event subscriber), `internal/diagchan`
   (SSH-based diagnostics channel!). The module updates its own apt-based
   rootfs from an emaldo apt repo (`/etc/apt/sources.list.d/emaldo.list`,
   `/usr/share/keyrings/emaldo.gpg`, `/opt/emaldo/release/...`).
   `get_version` over BLE = `v2.35.3` = exactly what the OTA endpoint
   lists, so the OTA endpoint works for *any* user account.
   * 2026-12-03 re-check: the endpoint answers for arbitrary model strings,
     not just owned devices. **`PS1-BAK10-HS10` (Power Store 2.0)** returns
     a full manifest: iot/cabinet/sidecar are the *same artifacts* as
     PC1-BAK15-HS10; only the inverter image differs (`INV_V5012_...`,
     latest 5012/min 5003, vs PowerCore's V115) — same Dinsafer inverter
     family, different power-stage firmware line. `PS2-*`/`PS1-BAK15-*`
     return zero versions. The iot OTA meanwhile moved to **v2.35.7** and
     iot/cabinet/sidecar downloads moved to signed Cloudflare R2 URLs
     (10-minute expiry); inverter images stay on the open dinsafer CDN —
     so the artifact URLs really are a new route, while the manifest
     endpoint is still the same `POST /bmt/get-latest-ver-url/{APP_ID}`.
   * **2026-12-06 re-check** (live, app user token; identical to the 12-03
     answer): manifest endpoint unchanged and still `Status: 1` for
     PC1-BAK15-HS10 and PS1-BAK10-HS10, `iot` still **v2.35.7** (same md5
     21439447…), cabinet 1.1.11, sidecar 1.0.4, inverters V115 / 5012 —
     nothing newer offered, including for the extra types rootfs/os/system/
     app/panel/ble/meter/gateway (all empty). No `.emaldo` host is left in
     the manifest: the **only** routes are
     `https://017031489aafcea3cd4885166deb7391.eu.r2.cloudflarestorage.com/oms/new_firmware/{iot,cabinet,sidecar}/…`
     (AWS SigV4 query, 600 s) and `https://qn-hps-file.dinsafer.com/{inverter,hps}/…`.
     The old `files.oms.emaldo.com/new_firmware/…` paths 404. In 2.35.7 the
     updater subscribes to `cloudr/updater` (push, `ver/bmt-go/internal/
     routers/cloudr/updater`) and hands URLs to `internal/ota/otadownloader`
     — the download path never names a host itself, it fetches whatever the
     manifest returns.
   * **v2.35.7 vs v2.35.3** (downloaded, UPX-4.22-packed — `upx -d`
     restores the ELF; go1.24.1 → go1.25.4; pclntab diff 41,908 → 42,113
     functions, full write-up in the capture repo's `firmware/ota/README.md`).
     The e2e/MSCT/Bmtp protocol stacks are untouched; the four real
     changes: (1) new cloud-router routes **`/get-local-config` /
     `/set-local-config`** — the vendor cloud can now read *and write* the
     module's local leveldb config over the command channel; (2) a
     vendor-run DoH server **`https://doh.emaldo.com/dns-query`** added to
     netmonitor's resolver — name resolution that bypasses `/etc/hosts`
     and the LAN resolver, i.e. exactly what the bridge's host pinning
     relies on (watch item if a bridged module is ever allowed to update);
     (3) HTTP/data host handling rework (`initHTTPURLs`, `normalize*URL`,
     `resolve{HTTP,Data}Host`, persisted `RemoteValue`s); (4) endpoint
     policies + custom resolver in the balancing (FCR) SDK. No feature was
     removed and no new TLS pinning appeared.

3. **E2E (UDP/MSCT :1050) roster gate.**
   * The app's `e2e_user_login` **rotates** `end_id`+`end_secret` (device and
     app-side records) on every call but `chat_secret`+`group_id` stay.
   * The module, at its own `e2e-bmt-login`, is handed the credentials that
     were in the DB at that moment (incl. presumably the app/home end ids).
     It then **accepts app commands only from the sender ends it learned**,
     and replies are encrypted with keys we do not hold if the sender end was
     forged. In captures the real relay forwarded app commands and the module
     answered with e3-envelope frames; for commands from rotated (stale) ends
     the module produced plaintext error frames containing **`cmd not
     allowed`**, and another frame `index out of bounds, index: 1, end index:
     1` — these leak as ASCII into the frame. This is very likely also why the
     official HA integration's data goes stale after restarts.
   * Forcing a module re-login (kill its UDP session; it re-logs in to
     `api.emaldo.com` via HTTPS within ~2–10 min) makes the module adopt the
     current DB pair — but the module re-logs in **by itself**, so any
     app-side credentials we rotate first get overwritten unless *we* are the
     login server. Running our own login server + relay is what the takeover
     bridge (`bridge/`) does.

4. **Working relay emulator** (`emulator/e2e_relay.py`) — blind UDP relay with
   byte-accurate session behaviour: real alive-ACK (158B template, echo
   end/group/nonce/msgid), receiver-id rewrite to the module's live session,
   forwarding of app `d9` frames verbatim (the real relay does the same),
   device-frame routing by msgid (`and_…`) and address. The module keeps a
   healthy session against it (10 s alive cadence) and **answers our
   `0x06/0xA0` subscribe frames with 195B `e3` frames echoing our msgid and
   status `0000`** — but the reply body is encrypted with the key pair the
   module holds, and 7+ key/IV combinations tried so far don't decrypt it.
   The subscribe payload of the real app is `01` (`0x06` + mode `0xA0`,
   NOT request-mode `0x10` which the module ignores).

5. **Takeover path** — BLE `set_http_host` to a host we control (valid TLS
   cert required, no pinning detected), our REST front answers
   `e2e-bmt-login` with **our** `chat_secret`/`end_id`s and **our** relay
   `host` — the module then dials our relay and everything decrypts. The
   module re-logs in within seconds of `set_http_host` (no reboot needed)
   and retries `e2e-bmt-login` until the response format/fields are right.
   `set_data_host` works; `restart_network`/`reboot`/`update_config` via BLE
   return status 0 (unsupported on this fw; not needed anyway). This is the
   protocol the takeover bridge (`bridge/`) implements; the bridge does not
   currently work end to end (bug under active investigation).

### Built-in EV charger (EV-gun) — confirmed 2026-12-08

* The gun is a plain Modbus-RTU slave on `/dev/ttyCH9344USB4` (9600 8N1, slave
  `0x01`, CRC-16/Modbus **high byte first**), protocol in `EV_PROTOCOL.md`.
  Identity: firmware `V2.2.4.240311`, serial `V1205203_2346` (records `0x34` =
  firmware, `0x35` = serial). State `0x0a`: `0x00` idle, `0x02` ready, `0x04`
  transient. Records `0x00/02/04` = L1/L2/L3 voltage, `0x01/03/05` = current
  (big-endian IEEE-754 f32). Start = set current (moves state to `0x02`) then
  `0x10 00 30` (write-ACK `ff ff` is normal, not a refusal).
* **The EV-gun board is powered by the inverter AC OUTPUT, enabled with Modbus
  FC16 `0x0FD3 = 1` (`ToggleAlternatingCurrent`) to each inverter over RS485**
  — *not* by the MCU sysfs `inverter_*` run switches. This is what makes the gun
  answer serial. Our driver writes it automatically when an EV session wakes
  (`bus::enable_ac_output_all`, credited to joelagrell's fork). Verified live: a
  car charged at 12 A three-phase (~8.2 kW).
* Sleep is a *held* signal: the inverters auto-wake ~15-20 s after the last
  "stay asleep" write, so starting EV releases sleep and waits for the rail.

### MCU / sidecar — confirmed 2026-12-08

* The MCU is **healthy and not required for any feature** (EV included). It is a
  normal Din device driven over `/dev/mcu1` via `mcu_driver.ko`; userspace uses
  **sysfs** (`/sys/class/mcu/mcu1/inverter_*`, `ev_red/green`, `con_power`,
  `mcu_status`, …) — the vendor app does the same via literal `echo N > …`
  commands, not raw Bmtp frames (the module sends what is written to
  `/dev/mcu1` as a LoRa packet; a raw `write()` was also seen to fail EFAULT).
* Idle when unopened; polls while a process holds the device. Din frames parse
  when driven (`Din_data_analysis`, `Din_xor`), so the link is alive.
* `temperature = -999` is the MCU's "no reading" sentinel, not a fault. The only
  MCU-only nicety is gun-status telemetry (`0x100a`/`0x1012`) — cosmetic.
* No custom sidecar firmware or SWD work is needed. (The vendor firmware image
  is archived at `firmware/ota/sidecar-1.0.4.bin` for reference/any future need.)

### A live Danish production rootfs (2026-12-21)

A Danish owner (Martin) pulled a full eMMC image of an in-service DK Power
Core 2.0 (`PC1-BAK15-HS10`, device_type v2) over the i.MX6 serial-download
port on 2026-12-20 and shared a sanitised rootfs tarball plus the standalone
firmware blobs (`emaldo-capture/danish/`). Compared against our Swedish unit
(live over SSH + the `firmware/ota/` captures), full notes in
`emaldo-capture/danish/COMPARISON_NOTES.md`:

* **Danish units run gateway 2.36.8 even when the phone app reports 2.31.1.**
  The DK unit's `/root/bin/app` is byte-identical (`2e709ef5…`) to our
  `iot-v2.36.8-reference.bin`, while the product/app version shows 2.31.1.
  The two numbers are separate namespaces: the vendor changelog says iot
  2.36.8 is "served as the minimum version, so any app that logs in is forced
  onto it" — an in-place swap of `/root/bin/app` that does not advance the
  product release. **The app-reported version tells you nothing about the
  gateway's hardening**; check `/root/bin/app` itself. So the earlier
  assumption "Danish = 2.31.1 = bridge-compatible" is wrong — the bridge is
  only realistic on units that still carry a ≤ v2.35.x gateway, i.e. owners
  who backed the vendor app up before the forced update and restore that
  copy (the swap is unsigned, so a backed-up older `/root/bin/app` can be
  put back).
* **Everything else is byte-identical between the DK image and the live SE
  unit**: rootfs release 1.2.1 / Debian 11.6 / kernel 5.4.70 / device_type v2;
  all 402 dpkg packages; 3,400/3,400 common binaries and libraries; 365/368
  common `/etc` files (the 7 diffs are identity/runtime/our takeover);
  `/opt/emaldo` rootfsd scripts, package manifests and `info/*.info` (same
  versions, upgrade timestamps ~30 min apart — same provisioning batch);
  `/root/bin` cabinet/invdatatracker/mcu_driver.ko/monitor/monitor-dog/
  networks/ota; the active aic8800 Wi-Fi modules. Vendor-side differences are
  stock-age only: the DK image keeps a **legacy opkg rootfs-update stack**
  (`/usr/bin/opkg`, `/usr/bin/rootfs-manager`, `libopkg`, `libarchive`,
  `/etc/opkg/opkg.conf` → `https://files.emaldo.com/opkg-repo/iot` — now 404,
  `/var/lib/opkg`), factory-test leftovers in `/home`, a Wi-Fi driver backup
  dir, and an older `factorytest` (103 KB, 2024-10 vs the SE unit's 139 KB,
  2025-06 — the only genuinely different vendor binary).
* **`rootfsd` toolchain** (`/opt/emaldo/release/rootfsd-{check,common,upgrade,
  downgrade}`, identical on both units): bash scripts around the apt rootfs
  repo. `rootfsd-downgrade --package <prefix>-mirrors_<ver>_<ts>.tar.gz`
  extracts a mirror package and installs its `mirrors/main/*.deb` with plain
  **`dpkg -i` — no repo, no signature check** (an `apt-get install -f`
  fallback fixes dependencies), then rewrites `/etc/version_rootfs`,
  `/opt/emaldo/release/version_rootfs` and `release.info`. There is also a
  `fast_downgrade` mode that only edits the version files. Together with the
  unsigned app swap below this is the concrete firmware-pinning/recovery
  surface. **No A/B slots.**
* **The `ota` binary applies packages MD5-only, via a local SDK on
  `127.0.0.1:9332`.** Strings confirm `CheckMd5`/`clientMD5`/`serverMD5`,
  `crypto/md5`, `lz4.*` and `addonsdk.SDK`; `127.0.0.1:9332` is in the
  binary. Packages are lz4 archives, verified **unsigned MD5-only**, applied
  in place.
* **`networks` (the OS connectivity manager, `netctl.service`) has three
  behaviours relevant to takeovers**, all verified in its strings:
  `chattr +i %s` / `chattr -i %s` (it can make `/etc/resolv.conf` immutable
  and rewrite it), a reachability probe of **`http://api.dinsafer.com/`**
  (`http test url` — if it fails, `networks` can cycle connectivity, so a
  bridge must answer/allow it rather than blackhole everything), and a
  **dormant ZeroTier hook** (`get_zt_state`,
  `cloudr.RebootZerotierCmd`/`GetZerotierStateCmd`) — not installed on either
  unit, but a vendor remote-access lever that could arrive via OTA.
* **Balancing task stores confirmed on disk**: `/root/filedb/fcr_tasks_v1`
  (exists on our SE unit), `/root/filedb/mfrr_cm_tasks_v1` (mFRR capacity
  tasks; only on an enrolled unit) and `/root/db/themisbalancing` — the
  on-device side of the FCR/mFRR task model in [`GRID_REWARDS.md`](GRID_REWARDS.md).
* Minor: the SIMCom A7670E's APN is `teal`; the DK share's second inverter
  blob `INV_V5012` is the **PS1-BAK10-HS10 (Power Store 2.0)** image, not a
  second PC1 inverter MCU (see the 2026-12-03 OTA-manifest note above) — the
  DK analysis mislabels it "2nd MCU"; the driver's HiSolar/BST family
  autodetection is version-agnostic, so neither image needs driver work.

## Practical notes

* BLE: fixed AES key/IV (`bleredir.py`), service `156df971-…`, write char
  `156df971…`/notify `1c7d885f…`; commands are JSON `{"cmd":…}`; full table
  in API.md. BLE MAC from `bluetoothctl scan`.
* The DNAT hairpin trick (`arp_relay.py`) intercepts the
  module's UDP to the real relay without touching its HTTP config.
* During the learn phase the fake API was reached from the module under a
  publicly trusted hostname (Let's Encrypt on a reverse proxy → local port
  8199). Reproducing that needs a host of your own with a valid cert, **or**
  confirming the module's TLS verification policy (if the module accepts
  self-signed, no public infra is needed at all — untested; test by pointing
  it at a host with a self-signed cert).
* `search-bmt` returns the device with `"end_id":""` when its e2e session is
  down — use it as a session-health probe. The battery's live end changes
  without a reboot (module re-login).
* Battery data frame (`0x06`, push, ~211B): binary layout parsed by
  `emaldo_re/e2e.py:parse_battery_data` (soc, voltage, current, temps, soh...).
* `metrics` upload body contains the module's own rich telemetry (brt/fm/m/mm/ac
  arrays) — a local fake API can log this as a data source.

## Attack surface / how the e2e path was opened up

1. `e2e-bmt-login` response acceptance is implemented in the takeover REST
   front (`bridge/crates/emaldo-bridge`): running our own login server + relay
   means the module adopts *our* credentials instead of rotating away from
   them. (An earlier `fake_api.py` was the scratch bench for this.)
2. ~~Decompile `msct/e2e.userClientConnFilter` / `userServerConnFilter` /
   `CheckIsProxyMsg` ...~~ **Done (2026-11-25).** The connfork selects the
   logical conn **per message**, independent of the login/sender:
   `CheckIsServerMsg` = `Headers.ShouldGet(0xA0) == "SERVER"` -> **CloudConn**
   (`cloudConnFilter`); otherwise `CheckIsProxyMsg` (`F1` present) -> **UserConn**
   (`userConnFilter`). Kinds: `codec.msctToTower` maps msct 0xD -> tower 0,
   0xC -> 2, 0xE -> 1. `CloudRecvIntcp` JSON-decodes the body; `UserRecvIntcp`
   leaves it raw for the users server's `bmtp` codec.
3. ~~`diagchan` = an SSH diagnostics channel ... find its config ...~~
   **Done (2026-11-25).** `dc_act` is a `cloudr` route -> 
   `diagchan.Activate`; reached by marking the frame `A0="SERVER"` (append it
   last; may duplicate the sender) and omitting `F1` so the usersr path does
   not answer the `cmd not allowed` sentinel. `cloudr.DcActReq` fields
   `h,p,u,rp,lp,lu,lk,t`; **`lp=0` makes `Activate` use its default local port
   `0xE792 = 59282`**, the module's diag sshd. A fresh `lu` (uid>=1000,
   diagchan-created) and a **full** `ssh-ed25519 ...` `lk` are required. The
   reply `DcActRsp {"cmd","pk"}` gives the tunnel command and child key; after
   authorizing `pk` on the jump host the reverse tunnel yields a shell
   (`sudo` NOPASSWD is written for `lu`). Verified on emulator v2.35.3 and
   live v2.35.5 **without firmware patch or OTA**. Full recipe:
   `docs/EMULATOR_BENCH.md` ("Diagchan reachable ...").
4. ~~MQTT transport: `internal/mqtt` + `eventcloud` + `mqtt-enabled` config
   flags exist; if the cloud can push over MQTT (`broker_url` config key),
   a local MQTT broker might replace part of the relay entirely.~~
   **Largely answered (2026-12-27)** — see `docs/MQTT_CHANNEL.md` and finding
   6 below: the module fetches broker URL + EMQX access token
   (`ems.emaldo.com/auth/broker_url` + `/bmt/access/auth`, both
   device-JWT-authenticated, gm=2) and subscribes `iot/<id>/down/cmd`
   (QoS 1, wildcards denied) for grid-rewards dispatch. The arbitrage plan
   does **not** ride MQTT — it is pushed over E2E (finding 6).

## AI plan delivery to the module (2026-12-27)

Exhaustive static enumeration (pclntab symbol map + gotypes struct recovery
over 166 `bhsdk.*` types, 92 slash-named "magic directives", ~205 tower
commands; artifacts `cloudr_cmds.json`, `cloudr_routes.json`, `bhsdk_types.txt`
in the 2026-12-27 analysis session): the module has **no REST endpoint that
fetches plan content** — zero plan structures across all 166 `bhsdk` types.
The AI charge/discharge plan arrives **by push**, on two channels:

1. **Cloud backend → module (E2E tower, CloudConn)**: command
   `set_reserve_setting` (clustering variant `set_clustering_reserve_setting`)
   carrying `transmitter.ReserveSettings{m, t, a}` where `a` =
   `ReserveAiScheduledSetting{srt, ert, ass, sdl, sd}` — `sd` (SchedulesData)
   is the **plan table: `24 × SlicePerHour` int8 slots**; positive =
   charge-to-%, negative = discharge-to-%, `0x80` = follow-smart sentinel.
   Handler `cloudr.NewRouter.func127` (VA 0xd1719c) applies it behind the
   `is ai mode supported` gate.
2. **App → module (E2E user channel, cloud-proxied)**: tower command `0xA01A`
   (`usersr.NewRouter.func31`, VA 0xd60b28, log "reserve setting req: %+v") —
   the APK fetches the plan from app-plane REST with the user session and
   **pushes it to the module here**. Guarded against mode changes during
   active FCR contracts.

The module is a **plan executor, not a price planner**, in AI-scheduled mode:
`linscheduled.(*handler).calc` (VA 0xc1fbd0) reads the current slot and
dispatches it straight to the inverter over LIN (slot > 0 = charge-to-%,
slot < 0 = discharge-to-%, `0x80` = follow-smart → fallback). REST on the
module plane carries prices/thresholds only (`get-elec-prices`,
`get-electricity-price-percents-v2`, `get-default-price-percent`,
`get-prices-timeunit`, `is-support-price-tracking` — all device-JWT
authenticated; `get-default-price-percent` verified live to return this
unit's "Sweden SE4" template).

Driver implications:

* Slot semantics match `app/src/vendor_cloud/plan.rs` normalization exactly;
  slot indexing is `24 × SlicePerHour` (`PricesTimeUnit`) from an anchor hour
  that is not yet pinned — **verify alignment against a live push before
  executing captured `sd` tables**.
* The passive capture logs safe CloudConn bodies to
  `vendor_cloud_server.jsonl` and plan candidates to
  `planners/emaldo/vendor_cloud_plan.json` (`sd` tables via
  `record_reserve_settings` and `0x1A`/`0x91` tables with non-`0x80` slots).
  Active planner selection decides whether a recorded candidate is ever
  executed (default planner is `pendulum`/`dp`, not `emaldo`).
* Static check in `iot-v2.36.8` route registration (`cloudr.init` +
  `NewRouter` + `RegisterRouters`): non-clustering `get_prices_setting`
  (`CommandString` global `0x1e7cb38`) routes to `cloudr.NewRouter.func41`
  (`0xd34634`), whose response struct has 14 JSON tags: `{type, update_at,
  fully, plenty, smart, emergency, warn, protect, c1..c3, s1..s2, name}`
  (`update_at` is an int64 settings last-modified timestamp). The clustering
  `get_clustering_prices_setting` route uses
  `(*clusterHandler).GetPricesSettingHandler` returning the 13-field
  `GetPricesSettingRsp` (no `update_at`). CloudConn bodies and `Ctx.Respond`
  replies are JSON (`CloudRecvIntcp` / `JsonCodec` use `encoding/json`);
  `towerToMsct` responses carry `STATUS [0,0]`, echoed msgid/method, and the
  JSON body in one frame. `set_reserve_setting` (`NewRouter.func140`) binds
  `m` (4, 5 or 15 accepted) and calls `ctx.Respond(nil)` after handling.
* Other module routes seen in `cloudr.NewRouter`: `request_fetch_price`
  (`func125`, publishes internal `"FetchPrices"` on the event bus ->
  `pricesSubscriber.fetchPriceHandler` updates prices and publishes
  `"PricesUpdated"`), `request_update_prices_setting` (`func40`, spawns a
  goroutine publishing `"FetchSegments"`) — both `ctx.Respond(nil)`.
* Grid-rewards dispatch (FCR/mFRR) rides MQTT instead — see
  `docs/MQTT_CHANNEL.md`.
