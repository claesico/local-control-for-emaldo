# The vendor MQTT channel (`iot/<id>/down/cmd`)

How the vendor module receives cloud **pushes** — FCR/mFRR schedule dispatch and
other per-device directives — over MQTT, with no user account involved. This
complements [`API.md`](API.md) (the `/bmt/*` REST surface), [`PROTOCOL.md`](PROTOCOL.md)
(the E2E relay) and [`DRIVER_OPERATION.md`](DRIVER_OPERATION.md) (§Vendor cloud
presence). Recovered from the module firmware binary (bmt-go, app v2.35.3) and
verified live against the production cloud (2026-12-27). Device identifiers in
the examples are placeholders; the `APP_ID`/`APP_SECRET` product constants are
in [`API.md`](API.md).

## The three cloud channels, at a glance

| Channel | Transport | Direction | Auth | What flows |
|---|---|---|---|---|
| REST `/bmt/*` | HTTPS, gm=2 AES form envelope | module → cloud (pull) | device `cloud_token` JWT | telemetry submit, prices config, global config, OTA manifest, e2e identity |
| E2E relay | UDP MSCT (see [`PROTOCOL.md`](PROTOCOL.md)) | bidirectional | per-session end/chat secrets | app polls, override tables (`0x1A`), prices-settings probes |
| **MQTT downlink** | MQTT over TLS | cloud → module (**push**) | EMQX access token JWT (1 h TTL) | `iot/<id>/down/cmd` — commands incl. **FCR/mFRR schedule dispatch** |

## 1. Discovering the broker

The MQTT broker URL is **not** hardcoded. The module fetches it from the
"middle layer" service:

```
POST https://ems.emaldo.com/auth/broker_url
Content-Type: application/x-www-form-urlencoded

gm=2&iv=…&json=…&token=…        (gm=2 envelope, §Firmware Module API)
payload = {"id": "<BMT_ID>", "model": "<MODEL>", "home_id": "<HOME_ID>"}
token   = AES-256-CBC(APP_SECRET, iv, <cloud_token JWT>)
```

Answer: `{"Status":1,…,"Result":"<b64>"}` with `Result` decrypting **under the
request's own `iv`** to `{"broker_url":"tls://mqtt1.emaldo.com:8883"}`.
Unknown parameter sets answer `Status:-54 "Bad Parameters"`; unknown paths
answer the Go default-mux `404 page not found`.

The middle-layer URL itself comes from `get-global-config`: its (AES-encrypted,
`IV = ciphertext[:16]`, key = `APP_SECRET`) response is a list of config items
including `mqtt_broker_router_url` → `https://ems.emaldo.com` (note: MQTT v5 in
the firmware speaks **`wss://`** to the same host:port; MQTT v3.1.1 over plain
TLS also works).

## 2. Fetching the access token

```
POST https://dp.emaldo.com/bmt/access/auth/<APP_ID>      (note the data plane!)
gm=2 envelope
payload = {"id": "<BMT_ID>"}                             (the only field)
token   = AES-256-CBC(APP_SECRET, iv, <cloud_token JWT>)
```

Answer: `{"Status":1,…,"Result":"<b64>"}` with `Result` decrypting **under the
request's own `iv`** to:

```json
{"token": "<RS256 JWT>", "expired_at": 1798394860, "broker_url": "…"}
```

- The token is an **EMQX-style RS256 JWT with a 1-hour TTL** (`exp = iat + 3600`)
  embedding `clientid`/`username`/`sub` = the BMT id and
  `client_attrs` = `{bmt_id, device_model, home_id, type: "IoT"}`.
- `broker_url` may be absent (it comes from the middle layer above); the
  firmware's response struct carries the field for deployments where it is set.
- The `cloud_token` JWT (issued at registration, in `/root/config.toml`) is the
  only credential needed — **no user account**. It is *not* valid for the plan
  stats endpoints (`/bmt/stats/get-charging-discharging-plans*` answer
  `-12`/`401` — those require the app's user session).

## 3. Connecting

```
MQTT v3.1.1 (the firmware uses v5; v3.1.1 is accepted) over TLS
host:port   from the broker URL above (mqtt1.emaldo.com:8883)
username    <BMT_ID>
password    <access token JWT from /bmt/access/auth>
client_id   <BMT_ID>
keepalive   ~60 s
```

Live-verified: `CONNACK rc=0`. Then:

```
SUBSCRIBE iot/<BMT_ID>/down/cmd   (QoS 1)   → granted
```

Broker ACL notes:

- **Wildcards are denied** — `iot/<id>/#` is rejected with SUBACK
  "Not authorized"; only the exact topic works.
- **One session per `client_id`**: connecting with the module's client id kicks
  any other live session with the same id (EMQX "session taken over"). The
  module reconnects automatically, but a test client should keep windows short
  unless it is the device's only MQTT client.
- The access token expires hourly; the firmware refreshes it ahead of expiry
  and reconnects ("mqtt: refreshing token (current expires_at=…)",
  "mqtt: serving stale token for connect").

## 4. What arrives on `iot/<id>/down/cmd`

Verified on 2.36.8 `internal/mqtt/handler.CmdDomain.Register` (`0x84468c`):
stock subscribes on `iot/%s/down/cmd` and registers **exactly four schedule
verbs** — no other command domain is registered on MQTT in 2.36.8:

- `set_fcr_schedule` (`fcrScheduleCmdHandler`, envelope `model.FcrScheduleCmd`,
  payload `model.FcrTaskParams` — `maxPower` in W, `start`, `minutes`, `testCase`,
  `dryRun`, `soc_preparation`, …)
- `set_complex_fcr_schedule` (`fcrComplexScheduleCmdHandler`, envelope
  `model.FcrComplexScheduleCmd`, payload `model.FcrComplexScheduleTask` —
  `start`, `minutes`, `dryRun`, `force`, `tasks: [FcrTaskParams…]`)
- `set_mfrr_schedule` (`mfrrScheduleCmdHandler`, envelope
  `model.MfrrScheduleCmd`, payload `model.MfrrScheduleTask` — `max_power` in W,
  `start_time`, `activation_time`, `end_time`, `minutes`, `bidding_capacity`,
  `activation_type`, `test_case`, `dry_run` is not in this struct)
- `set_mfrr_eam_schedule` (`mfrrEamScheduleCmdHandler` @ `0x843178`, envelope
  `model.MfrrEamScheduleCmd`, payload `model.MfrrEamScheduleTask` — `id`, `kind`
  (`11` up / `12` down), `activation_type`, `start_time`, `end_time`,
  `max_power`, `force`, `dry_run` (snake_case), `remote_log_dir`, `log_format`,
  `postHighFreqDataCounter`, `log_extend_duration_sec`, `ramp_up_duration_sec`,
  `ramp_down_duration_sec`; **no** `minutes` or `soc_preparation`)

Envelope format: **plain unencrypted JSON** (unmarshaled by
`types.Helper.Unmarshal` via `encoding/json/v2`) shaped
`{"cmd": "<verb>", "trace_id": "…", "ver": "…", "bmt_id": "…", "payload": {…}}`.

`del_fcr_tasks` is **not** registered on MQTT `down/cmd` in stock 2.36.8 (it is
an E2E `cloudr` / local route). Stops over stock MQTT use `kind: 0` with `id` in
the schedule payload — verified in `fcrctrl.SetSchedule` (`0x7dba84` → `abort`
at `0x7dbb38`), `SetMfrrSchedule` (`0x7dc660`) and `SetMfrrEamSchedule`
(`0x7dd300`), which abort the task with that id.

Stock responses are published at **QoS 1** (`types.Helper.Publish` @ `0x83f4d0`
hardcodes QoS 1) with body type `model.CmdAck` (`0x1d25b98`):
`{"cmd": "<verb>", "code": <int>, "result": {"bmt_id": "<id>", "task_ids": ["<id>"]}}`
(`code` = `0` on success, `base/error.GetCodeByError` codes `1..19` on known
errors, `65535` for unmapped errors). Stock's topic argument to `Publish` is
`msg.GetResponseTopic()` (MQTT v5 Response Topic property from the incoming
message) when non-empty, otherwise `fallbackAckTopic` =
`iot/<id>/up/resp` (`CmdDomain.Register` `0x84473c`, format string
`iot/%s/up/resp` @ `0xefcc30` length 14 — no `<verb>` suffix in the fallback
format itself). Other `iot/<id>/up/resp/…` paths exist for non-`down/cmd` domain
topics (e.g. `get_role_info` under its own topic/response handling).

Schedule pushes are event-driven: nothing arrives on `down/cmd` until the cloud
has a schedule to deliver.

The E2E relay separately carries "magic directives" (JSON/msgpack datagrams
such as `get_prices_setting`, override-table writes and peak-shaving schedules)
— see `app/src/vendor_cloud/plan.rs` for the capture. Both push channels are
covered by the driver's passive capture (`vendor_cloud_directives.jsonl`).

## 5. Related endpoints (device plane, same gm=2 envelope)

| Endpoint | Purpose |
|---|---|
| `/bmt/get-global-config` | per-product config list (AES-encrypted Result, `IV = ciphertext[:16]`): `mqtt_broker_router_url`, `access_security_level`, `rc_enabled_by_default`, `rootfs_mirrors_url`, `server_env`, each with a per-device `bmt_value` override field |
| `/bmt/get-elec-prices` | the module's own price source (device plane) |
| `/bmt/get-electricity-price-percents` | price-tracking thresholds (`percent`, `userPrices`) |
| `/bmt/get-prices-timeunit` | price time-unit configuration |

Live probe on 2026-12-29 (SE4 unit, `gm=2`, trailing slash before `<APP_ID>`):
`/bmt/get-electricity-price-percents/` answered `Status: 1` with `{percent:
[24 floats], userPrices: [24 floats], gmtime}` and
`/bmt/is-support-price-tracking/` with `{country_code: "SE", region: "SE4"}`
answered `Status: 1 {"support": true}`; `/bmt/get-global-config/` answered
`Status: 1` (5 config items, all `bmt_value` empty); `/bmt/get_master_config_area/`
with `{bmt_id}` answered `{country_code: "SE", country_name: "Sweden",
timezone: "Europe/Stockholm", delivery_area: "SE4", flag: 1}`.

`get-elec-price-info` / `get-elec-prices` notes:

* `/bmt/get-elec-prices/` (module `bhsdk.GetElecPrices`, body `{day, home_id,
  id, model, month, timezone, year}`) returns `Status: 0
  "INVALID_COUNTRY_CODE: SE"` for this unit. Server looks up the BMT document
  in Mongo by `(id, model)` (`GetBmt: mongo: no documents in result` on wrong
  `model`; `-54` on missing required fields) and then fails on the BMT doc's
  own stored `country_code: "SE"`. Exhaustively tested on 2026-12-29: 220 body
  combinations across `country_code`/`country`/`countryCode`/`region`/`area`/
  `delivery_area`/`timezone`/`country_name` (`SE`, `se`, `SWE`, `swe`, `S`,
  `Sweden`, `sweden`, `Sverige`, `sverige`, `SVE`, `SWEDEN`, `SEK`, `SE4`, plus
  DK/DNK variants and paired `region`/`area` values) — all 220 returned the
  identical `INVALID_COUNTRY_CODE: SE`, as did `gm=1` (APK RC4 envelope),
  `gm=2` (device JWT) and `gm=6` (user OAuth JWE) envelopes and requests from
  both Swedish and German IPs. `/bmt/list-region-countries/` (authoritative
  server list) gives Sweden `country_code: "SE"` with `elec_support: true`, so
  body codes are simply ignored — failure is downstream of `GetBmt` on the
  BMT's stored `"SE"` (`get-elec-prices` is broken/legacy for this record).
* The official APK never calls `get-elec-prices`. It fetches hourly spot
  prices from **`/bmt/get-elec-price-info/`** on `api.emaldo.com` (`gm=6` JWE +
  user `Bearer`) with APK body `{home_id, bmt_id: <device id>, model, offset}`
  (`offset` = day offset `0` today, `-1` yesterday, `1` tomorrow). Returns
  `Status: 1` `{start_time, timezone, unit: "SEK/kWh", data: [[price, norm, 0]…]}`
  (`data` 24 hourly rows; `null` before tomorrow's prices publish).
  `data[i][0]` equals `userPrices[i]` from device-plane
  `/bmt/get-electricity-price-percents/`, so hourly prices are available on
  the device plane without a user session via `userPrices`.
* `/bmt/stats/get-charging-discharging-plans-v3/` on `dp.emaldo.com` (`gm=6`
  user token, `{home_id, id, model}`) returns an **hourly** 24-slot plan
  (`hope_charge_discharges`) plus `market_prices`, `forecast_solars`, etc.
* `/bmt/get-electricity-price-percents-v2/` on `api.emaldo.com` works with the
  **device `cloud_token` (`gm=2`)** when `page` and `page_size` are supplied
  (`{day, id, model, month, year, page: 1, page_size: 140}` — omitting
  `page`/`page_size` returns `-54`, and `dp.emaldo.com` or dropping `<APP_ID>`
  returns 404). Response: `{percent: […], userPrices: […], price_gap: 15,
  total, gmtime}` — `price_gap` (minutes per slot) supplies the time-unit
  granularity. The module's `NewPricesFetchFunc` calls this exact `v2`
  endpoint (`GetElecPricePercentsOfFlexTimeUnit`, `page`/`page_size`), which
  is how the module pulls price series without a user session.
* `/bmt/get-prices-timeunit/` returned 404 on `api.emaldo.com` and
  `dp.emaldo.com` for `{home_id, id, model}` (`gm=2` device and `gm=6` user).
* Firmware versions checked: gateway 2.36.8 and **2.37.3** (2.37.3 is live OTA
  `latest_version` and `min_version` as of 2026-12-29; UPX-unpacked and
  diffed). `bhsdk` has the identical 74 `(*bh)` methods and 57 endpoint paths
  in both; `cloudr` `CommandString` routes are unchanged except one addition
  `sync_telemetry_config`. Phone APK used for decompiled sources is
  `3.0.0` (versionCode 86, Nov 2026). The MQTT `down/cmd` command domain below was
re-verified on 2.36.8 disassembly (`CmdDomain.Register` @ `0x84468c`).

Note for implementers: the device JWT is **accepted** on the module plane
(`/bmt/*` above) and **rejected** on the app-plane plan/stats endpoints. Price
*settings* flow to the module (and are queried by the backend); the daily
charge/discharge *plan* content itself is served from the app plane, which is
why the driver fetches it through the UAC sign-in
([`DRIVER_OPERATION.md`](DRIVER_OPERATION.md) §Emaldo cloud).

## 6. Driver support

The vendor_cloud seam (`driver.vendor_cloud.enabled` off by default) has an
MQTT `down/cmd` watcher controlled by `driver.vendor_cloud.mqtt_watch` (default
`false` in config; now set to `true` by **Enable** on the **Emaldo servers** tab /
`POST /api/v1/emaldo/enable`). It fetches the broker URL and access token with
the module's own device identity, holds the `iot/<id>/down/cmd` session (MQTT
3.1.1), refreshes the token ahead of expiry, and writes every received frame
into `vendor_cloud_directives.jsonl`:

- **Passive by default (no `control` needed):** JSON/msgpack directives are
  logged and plan-shaped payloads are recorded for the selectable "Emaldo
  cloud" planner. `get_prices_setting` requests are answered on
  `iot/<id>/up/resp/get_prices_setting` from the device-plane price template
  (kept for compatibility; stock registers `get_prices_setting` on E2E `cloudr`,
  not MQTT `down/cmd`).
- **Vendor schedule execution — gated by `vendor_cloud.commands.control`
  (default `false`):** when a JSON object arrives with `cmd` in `lce`'s handled
  schedule set (`set_fcr_schedule`, `set_complex_fcr_schedule`,
  `set_mfrr_schedule`, `set_mfrr_eam_schedule`, plus `del_fcr_tasks` and the
  `set_fcr_complex_schedule` alias), `lce` executes it through the Grid rewards
  command funnel **only if `commands.control` is `true`**. Either way (for any
  such `cmd` envelope) it publishes a QoS 1 ACK on both stock's fallback
  **`iot/<id>/up/resp`** and **`iot/<id>/up/resp/<verb>`** (dual-published
  because stock normally answers an MQTT v5 `Response Topic` property which a
  3.1.1 session cannot see, and stock's fallback is bare `up/resp`) with body
  `{"cmd": "<verb>", "code": <int>, "result": {"bmt_id": "<id>", "task_ids": […]}}`:
  - `code: 0` and affected task IDs on success;
  - non-zero `code` on rejection (mapped to stock `GetCodeByError` codes where
    the category is clear, else `65535`) and **`code: 65535` when `control` is
    off** (so the cloud is never told an unexecuted command succeeded).
- **Further gates and safety inside Grid rewards:**
  `gridrewards.allow_fast_fcr` (default `false`) must also be `true` for fast FCR
  droop actuation; `Task.dry_run` (`dryRun` / `dry_run`) computes status without
  emitting a bus directive or settlement record; `kind: 0` stops only the
  non-empty `id` given; `force: true` replaces same-id / aborts overlapping
  unfinished tasks; non-zero `testCase` / `test_case` waveforms are rejected
  explicitly (`code: 6`, "not supported") instead of running wrong power.
  Even an accepted task is subject to `control.writes_enabled`, `paused`, fuse,
  LER/SOC, hard-limit and derate gates in the driver's policy engine.

The E2E leg handles CloudConn magic directives too: `A0="SERVER"` frames with
string `METHOD` names (e.g. `get_prices_setting`, `set_reserve_setting`) are
decrypted (JSON or msgpack), logged to `vendor_cloud_server.jsonl`, and run
through the same plan recorders. On E2E `get_prices_setting` the driver replies
with a single JSON `GetPricesSettingRsp` + `update_at` frame and triggers a
rate-limited (5 min) background read of the device-plane price and config
endpoints above, logged in full to `vendor_cloud_price_data.jsonl`. E2E
`cloudr` schedule verbs (including `set_mfrr_eam_schedule`) go through
`server_decision` and execute only when `commands.control` is `true`; their E2E
reply framing is unchanged.
