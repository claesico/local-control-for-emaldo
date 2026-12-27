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

Per-device commands as JSON/msgpack payloads. In the firmware, this topic is
consumed by the FCR/mFRR schedule handlers — i.e. **grid-rewards dispatch**
(`fcrScheduleCmdHandler`, `mfrrScheduleCmdHandler`,
`fcrComplexScheduleCmdHandler`; related log strings "mqtt: fcr
set-complex-schedule err=…", "mqtt: mfrr set-schedule err=…"). Schedule and
plan pushes are event-driven: nothing arrives until the cloud has something to
deliver.

The module acknowledges QoS 1 deliveries and publishes responses on
`iot/<id>/up/resp/…` (e.g. `iot/<id>/up/resp/get_role_info`).

The E2E relay separately carries "magic directives" (JSON/msgpack datagrams
such as `get_prices_setting`, override-table writes and peak-shaving schedules)
— see `app/src/vendor_cloud/plan.rs` for the capture. Both push channels are
covered by the driver's passive capture (`vendor_cloud_directives.jsonl`).

## 5. Related endpoints (device plane, same gm=2 envelope)

| Endpoint | Purpose |
|---|---|
| `/bmt/get-global-config` | per-product config list (AES-encrypted Result, `IV = ciphertext[:16]`): `mqtt_broker_router_url`, `access_security_level`, `rc_enabled_by_default`, `rootfs_mirrors_url`, `server_env`, each with a per-device `bmt_value` override field |
| `/bmt/get-elec-prices` | the module's own price source (device plane) |
| `/bmt/get-electricity-price-percents-v2` | price-tracking thresholds |
| `/bmt/get-prices-timeunit` | price time-unit configuration |

Note for implementers: the device JWT is **accepted** on the module plane
(`/bmt/*` above) and **rejected** on the app-plane plan/stats endpoints. Price
*settings* flow to the module (and are queried by the backend); the daily
charge/discharge *plan* content itself is served from the app plane, which is
why the driver fetches it through the UAC sign-in
([`DRIVER_OPERATION.md`](DRIVER_OPERATION.md) §Emaldo cloud).

## 6. Driver support

The optional vendor_cloud seam (off by default) ships a passive observer
(`driver.vendor_cloud.mqtt_watch = true`): it fetches the broker URL and access
token with the module's own identity, holds the `iot/<id>/down/cmd` session,
refreshes the token ahead of expiry, and writes every received frame into
`vendor_cloud_directives.jsonl` (plan-shaped payloads are recorded as the
selectable "Emaldo cloud" planner's plan). It never actuates anything; control
writes still go through the same safety funnel as every other command.
