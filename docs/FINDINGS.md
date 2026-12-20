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
  commands, not raw Bmtp frames (raw `write()` to `/dev/mcu1` fails EFAULT).
* Idle when unopened; polls while a process holds the device. Din frames parse
  when driven (`Din_data_analysis`, `Din_xor`), so the link is alive.
* `temperature = -999` is the MCU's "no reading" sentinel, not a fault. The only
  MCU-only nicety is gun-status telemetry (`0x100a`/`0x1012`) — cosmetic.
* No custom sidecar firmware or SWD work is needed. (The vendor firmware image
  is archived at `firmware/ota/sidecar-1.0.4.bin` for reference/any future need.)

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
4. MQTT transport: `internal/mqtt` + `eventcloud` + `mqtt-enabled` config
   flags exist; if the cloud can push over MQTT (`broker_url` config key),
   a local MQTT broker might replace part of the relay entirely.
