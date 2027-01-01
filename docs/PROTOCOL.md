
## 1. Transport

- **UDP**, raw MSCT binary frames (NOT KCP)
- **Relay**: `e2e2.emaldo.com:1050` (IP `35.187.68.18`) — hostname is API-returned
  by ``e2e-user-login``; ``e2e2`` is the default fallback when the API omits it.
- No TCP fallback; all E2E traffic goes through the cloud relay to the device

---

## 2. Encryption

### 2.1 REST API (HTTPS)

- **RC4** symmetric cipher (key = `app_secret` from credentials)
- Responses are **RC4 decrypted → Snappy decompressed**
- Request fields sent as `encrypt_field(json_string)` → RC4 → hex string
- See `emaldo_re/crypto.py`

### 2.2 E2E UDP

- **AES-256-CBC** with **PKCS#7** padding
- IV = session nonce (16-byte ASCII alphanumeric string sent in-band)
- Two distinct keys — determined by packet type:

| Key | Field in credentials | Used for |
|-----|---------------------|----------|
| `end_secret` | `home_end_secret` / `sender_end_secret` | Alive packets (relay auth) |
| `chat_secret` | `chat_secret` | Heartbeat, wake, all device commands |
| `home_chat_secret` | `home_chat_secret` | Fallback AES key for power-flow decrypt (shared across devices on the same home) |

---

## 3. Credentials

All obtained via `EmaldoClient.e2e_login()` (REST API call to `/bmt/search-bmt/`).

| Field | Type | Description |
|-------|------|-------------|
| `host` | `str` | Relay hostname (usually `e2e2.emaldo.com:1050`) |
| `sender_end_id` | `str (32 chars)` | App's endpoint ID |
| `sender_group_id` | `str (32 chars)` | App's group ID |
| `sender_end_secret` | `str (32 chars)` | App's end secret (for alive packets) |
| `recipient_end_id` | `str (32 chars)` | Device endpoint ID |
| `home_end_id` | `str (32 chars)` | Home hub endpoint ID |
| `home_group_id` | `str (32 chars)` | Home hub group ID |
| `home_end_secret` | `str (32 chars)` | Home hub end secret |
| `home_chat_secret` | `str (32 chars)` | Shared AES fallback key for power-flow decrypt |
| `chat_secret` | `str (32 chars)` | AES key for all device communication |

---

## 4. Packet Structure

### 4.1 Byte-Swap Rule (critical)

Command codes are encoded as a 16-bit value where the high byte is the mode and the low byte is the type.
On the wire these are **byte-swapped** to `[type_byte, mode_byte]`.

Example: code `0xA041` → wire bytes `[0x41, 0xA0]` → `msg_type=0x41, mode=0xA0`.

### 4.2 Mode Bytes

| Value | Meaning |
|-------|---------|
| `0xA0` | Subscribe / fire-and-forget (server-held state or write command) |
| `0x10` | Direct request to device (expects a response payload) |

### 4.3 Command Packet (subscription / write)

```
0xD9 0xA0 0xA0              header + END_ID tag
<sender_end_id: 32 bytes>
0xA0 0xA1                   GROUP_ID tag
<sender_group_id: 32 bytes>
0xA0 0xA2                   RECEIVER_ID tag
<recipient_end_id: 32 bytes>
0x90 0xA3                   AES nonce tag
<nonce: 16 bytes ASCII>
0x81 0xF1 0x01              PROXY (1 byte value=1)
0xA0 0xB5                   APP_ID tag
<app_id: 32 bytes>
0x82 0xF5 <type> <mode>     METHOD (2 bytes: type byte, mode byte)
0x9B 0xF6                   MSGID tag
<msg_id: 27 bytes ASCII>
0x10 0xB7                   Content-Type tag (LAST)
b"application/byte"
<AES-256-CBC encrypted payload>
```

**msg_id format**: `"and_" + 10 random alphanumeric chars + 13-digit millisecond timestamp` (27 chars total)

### 4.4 Alive Packet

```
0xD9 0xA0 0xA0
<sender_end_id: 32 bytes>
0xA0 0xA1
<sender_group_id: 32 bytes>
0x90 0xA3
<nonce: 16 bytes>
0x85 0xF5                   METHOD = string "alive" (5 bytes)
b"alive"
0x9B 0xF6
<msg_id: 27 bytes>
0x10 0xB7
b"application/json"
<AES-CBC( end_secret, nonce, '{"__time":<unix_ts>}' )>
```

Note: Alive packets do **not** include RECEIVER_ID or APP_ID.

### 4.5 Heartbeat Packet

Same structure as command packet but `METHOD` field is `0x89 0xF5 b"heartbeat"` (9-byte string).
Uses `chat_secret`. Payload is `{"__time": <unix_ts>}` JSON.

### 4.6 Wake Packet

Similar to heartbeat but `METHOD` is `0x84 0xF5 b"wake"` (4-byte string).
No MSGID+CT suffix — the MSGID tag byte is `0x1B 0xF6` and is the last field.
Uses `chat_secret`.

### 4.7 Override Packet (special)

Type `0x1A` (`METHOD [0x1A, 0xA0]`, i.e. `0xA01A` read as a little-endian u16).
Has a slightly different structure: uses `0x84 0xF1 0x00 0x00 0x00 0x01`
(4-byte PROXY) and the MSGID tag uses a different prefix (`0xA0 0x9B 0xF6` instead of
`0x9B 0xF6`). APP_ID **is** present.

Stock `bmt-go` handles `METHOD [0x1A, 0xA0]` in `usersr.NewRouter.func31` (`0xd7682c`
in 2.35.7, `0xd65f44` in 2.36.8). It is the **AI scheduled reserve setting write**
(`bmtp.ReserveAiScheduledReq`), **not** a separate phone-override table: it writes
the same `st_reserve_scheduled_ai_v2` AI schedule store that cloud/cluster AI
schedule pushes write and that `0x1B` reads back (verified both in ELF and on an
independent real unit's LevelDB — see `docs/VENDOR_PLANS.md` §2.3.1 and §2.8).

Body encoding is `bmtp/encoding` (struct tags `len:"n"` and `span:"n"`, fields packed
sequentially without Go alignment padding — **not** JSON). In Go memory
`ReserveAiScheduledReq` is 16 bytes because `SchedulesData` is a 12-byte slice header
at offset 4; on the wire the header is **4 bytes** followed by `sdl` slot bytes
(total body `4 + sdl` bytes = **100 bytes** when `sdl = 96`):

```
byte 0:   srt     (SmartReserveThreshold, u8 -> stored raw as UserSmartReserveThreshold)
byte 1:   ert     (EmergencyReserveThreshold, u8 -> stored raw as UserEmergencyReserveThreshold)
byte 2:   ass     (AiSettingStatus, u8 -> stored as SettingStatus, 4-byte int at struct offset 0x310)
byte 3:   sdl     (SchedulesDataLength, u8; must equal 24*SlicePerHour, i.e. 0x60 = 96 for 15-min units)
bytes 4+: sd      (SchedulesData, sdl x int8 slot bytes; sdl bytes read via span:"n")
```

(Older field names `high_marker`, `low_marker`, `battery_range_override`, `slot_count`
in this section were descriptive labels for those same bytes 0, 1, 2, 3.)

**Length check (`parseScheduledBmtpData`):** compares `sdl` against
`24 * SlicePerHour` (`SlicePerHour` from `PricesTimeUnit`; `4` → `sdl` must be `96`).
`sdl = 0xC0` (192) **fails** `Import` on 15-minute units with
`"invalid data length: %d, should be: %d"` (logged by `Import` as
`"failed to import reserve ai scheduled setting, error: %s"`). Because `func31`
calls `ReserveMode.SetMode(2)` **before** `Import` and does not branch on `Import`'s
error return, a bad-length `0x1A` **still sets `st_reserve_mode` `Mode = 2`** while
leaving `HoursData`, `SettingStatus` and user thresholds unchanged.

**Slot indexing — local clock quarters from midnight, not "today then tomorrow":**
`Import` replaces **all 24** `HoursData` entries (`HoursData[h].Slice =
sd[h*SlicePerHour : (h+1)*SlicePerHour]`). `GetByTime(now)` indexes
`HoursData[local_hour]` and slice position `floor(local_minute / (60/SlicePerHour))`
(local hour computed from `time.Time.absSec()` including zone offset). So slot byte
`sd[4*h + k]` is local time `h:k*15` (`h` in `0..23`, `k` in `0..3` for 15-minute
units) and **repeats at the same local clock times each day while fresh** — `sd` is
**not** 96 today-slots followed by 96 tomorrow-slots.

Empirical confirmation on a second unit's stock LevelDB (`tredjepartsväxelriktare, SE4,
firmware 2.35.7`, snapshot from a read-only 2026-12-10 eMMC image, `.log` WAL applied
by highest sequence number in `/root/db/db` only): its Home Assistant `0x1A` push
wrote `UserSmartReserveThreshold: 25, UserEmergencyReserveThreshold: 10`,
`SettingStatus: 1`, all 24 `UpdateAt` within `2026-12-05T15:15:13.268155Z`–
`...13.268410Z` (`16:15:13.268` local, UTC+1, ~255 µs total span from per-hour
`time.Now()` calls), and `HoursData[16].Slice = [0, -10, -10, 0]` with all other
hours `[0, 0, 0, 0]` — slots **65 and 66** = local **16:15 and 16:30**, proving
index 0 = 00:00 local. Reconstructed wire body: `srt=25, ert=10, ass=1, sdl=96`,
`sd[65] = sd[66] = 0xF6` (`-10`), all other `sd` bytes `0x00`.

**Slot byte values and execution (`linscheduled`, index 23):**
- `0x80` (`-128`, signed `-128`) is the **only** no-target sentinel: `GetByTime`
  returns `invalid = true` for a quarter whose byte is `-128`, `linscheduled` does
  not validate on that tick, and `lin` falls through to `linpricetrack` (which logs
  its name as `"ai mode"`).
- `0x00` (`0`) is a **valid target `0`** (`calcOriginalSocInt8(0) = 0`): `GetByTime`
  returns `invalid = false`, `linscheduled` **validates and holds (`Mode = 4`)** — it
  does **not** fall through to `linpricetrack`.
- Non-zero `b` on IoT v2 → `calcOriginalSocInt8(b) = min(100, UnDecorateSOC(b))`:
  e.g. `b = -10` → raw target **`-12`** (`UnDecorateSOC(-10) = -12`, corresponding to
  ~10 on the decorated/display SoC scale via `DecorateSOC(12) = 10`), discharge with
  margin-3 hysteresis (`Mode = 3` above band, `Mode = 4` once inside/below); `b = 25`
  → raw target `27` (`Mode = 2` charge below band, `Mode = 4` inside/above).
- Freshness: an hour is stale only when `UpdateAt` is non-zero **and**
  `time.Since(UpdateAt) > 24 h` (strict `>`; `UpdateAt` zero is not rejected).
  Hours with all `-128` bytes get zero `UpdateAt` from `Import`; any hour with at
  least one byte `!= 0x80` gets `UpdateAt = time.Now()` at import. Stale hours have
  their in-memory slices reset to `-128` by `GetByTime` (not written back to LevelDB),
  so after 24 h slots interleave/fall through to `linpricetrack` quarter by quarter.

**Other effects of `0x1A` in `func31` (all before `Respond`, except the goroutine):**
1. `ReserveMode.SetMode(2)` — persists `st_reserve_mode` `Mode = 2` (`Flag` unchanged;
   only `SetMode(0)` is ignored when `Flag&1 != 0`). **No FCR-contract gate exists in
   `func31`** — the FCR guard (`"now is in fcr aigrid/grid reward, could not change
   to schedule..."`) belongs to `cloudr` `set_reserve_setting` (`func140`), a
   different route.
2. `ReserveScheduledAi.Import(req)` — persists `st_reserve_scheduled_ai_v2` and calls
   `UpdateThresholds(srt, ert)` (`0x5698ac`):
   - Clamps `srt` and `ert` into **`[7, 100]`** (`srt=3, ert=120` → stored `7, 100`)
     and stores them in `UserSmartReserveThreshold` / `UserEmergencyReserveThreshold`.
   - Also **re-aligns slots matching old thresholds**: scans all 24 `HoursData`
     slices (explicitly skipping `-128`/`0x80` bytes) and rewrites any byte equal
     to old `-UserSmart` → new `-UserSmart`, old `-UserEmergency` → new
     `-UserEmergency`, old `UserSmart` → new `UserSmart`, old `UserEmergency` →
     new `UserEmergency` (compared as unsigned bytes). Other slot bytes (`0`,
     `-10`, etc., whenever old user thresholds are not `0`/`∓10` themselves)
     pass through **unchanged** — verified in Unicorn on real 2.36.8 `Import` +
     `UpdateThresholds` machine code, including reproduction of the SE4 User
     `HoursData` state byte-for-byte from a prior `User` `56/56` state and his
     reconstructed `0x1A` `sd`.
3. `Segments.UpdateReserveByMode()` — updates and persists `st_price_track`
   `ReserveThresholds` (`Original`/`Filtered`). Observed result for `srt=25, ert=10`
   in `Mode=2`: `Original.Smart = 27`, `Original.Emergency = 12`
   (`UnDecorateSOC(25)`/`UnDecorateSOC(10)`), `Filtered.Smart = 25`,
   `Filtered.Emergency = 10`.
4. Evaluates `IsScheduledMode()` (`false` for `Mode=2, Flag=1`; see `VENDOR_PLANS.md`
   §2.3.1 for the exact formula) and spawns an async goroutine calling
   `Sync.UpdateReserveMode(...)`, then replies via `ctx.Respond` with
   `*bmtp.ReserveAiScheduledRsp` — an **empty struct (`size 0`, 0 fields)**, so the
   encoded response body is empty (the "ACK 161B" figure in earlier tables was the
   full framed packet size, not a 161-byte body payload).

**`ass` (`SettingStatus`) and cloud price-template updates:** `ImportPricesTemplate`
(`0x7d3698`) always refreshes `st_price_track` `Template` fields from cloud
`PricesTemplate`, but only calls `ReserveScheduledAi.UpdateThresholds(...)` when
`GetSettingStatus() == 0`. With `ass = 1` (`SettingStatus = 1`), later cloud template
refreshes leave HA/user `srt`/`ert` intact — observed on the unit above where
`Template.Smart/Emergency` stayed `76/15` while `User` stayed `25/10` and runtime
`Original` was `27/12`.

---

## 5. Session Flow

Every interaction requires a full handshake before sending commands:

```
1. Alive(home)   — sender=home_end_id, key=home_end_secret   → relay auth for hub
2. Alive(device) — sender=sender_end_id, key=sender_end_secret → relay auth for app
3. Wake          — key=chat_secret, wakes relay routing table
4. Heartbeat     — key=chat_secret
5. sleep(0.2s)
6. Command(s)    — key=chat_secret
```

Each session uses a fresh **session nonce** (16-char random alphanumeric).
All packets in a session share the same nonce (except alive packets which generate their own).

### 5.1 Relay Session TTL

The relay enforces a hard session TTL of approximately **30 seconds** from the last
packet exchange. After expiry the relay returns a 212-byte "session expired"
response (status `21204`) and then enters a **reject window of ~30 seconds**
during which reconnection attempts receive a 146-byte rejection response.

Typical relay responses by size:

| Size | Meaning |
|------|---------|
| 211 B | Power flow data (success) |
| 212 B | Session expired (status 21204) |
| 179 B | Alive ACK |
| 180 B | Wake ACK |
| 168 B | Heartbeat ACK |
| 163 B | Subscription ACK (no new data) |
| 146 B | Reconnect rejected (relay reject window) |

### 5.2 Keepalive

To extend a session beyond the default TTL, send the **full 4-packet handshake
sequence** (same as the initial session handshake, steps 1–4 above) at intervals
shorter than the relay TTL. Sending only `dev_alive + heartbeat` is insufficient
— the relay responds with 163 B (subscription ACK/"nothing new") and does **not**
reset the session timer.

Recommended keepalive interval: **≤10 seconds** between sends.

After session expiry, the integration applies an **adaptive backoff**
(`RECONNECT_BACKOFF_SECONDS`, ≈2 s base, escalated on repeated failures) before
re-handshaking on the same socket, rather than waiting out the full reject
window. It first retries with the current credentials (UDP-only), and only
refreshes cloud credentials if the re-handshake still returns non-`ok`.

### 5.3 Persistent Session Polling

For real-time monitoring, opening a fresh socket and running the full handshake
on every read is too expensive. `PersistentE2ESession` (in `emaldo_lib/e2e.py`)
performs the handshake **once**, keeps a single UDP socket open, and re-uses it
for each subsequent read (e.g. `0x30` power flow), completing in one
request/response round trip.

**Per-device sessions (#47 Option C / beta16h-C3):** each device on a home
creates its *own* `PersistentE2ESession` (its own socket, its own stream
thread) and establishes it as itself via its own
`Alive(home)+Alive(device)+Wake+Heartbeat`. The relay pushes frames for *all*
home devices to every open socket, so each session also receives the other
device's frames — but it only decrypts its own device's frames (the others
fail decryption and are classified as status/control pushes). This avoids the
relay `Alive(home)` collision that occurred with a single shared session.

To keep the socket alive, send a keepalive (a fresh
`alive(home) + alive(device) + heartbeat`) every **~7 seconds** from the
session's background stream thread (`DEFAULT_KEEPALIVE_INTERVAL = 7`).

**21204 recovery (in place):** if a read or keepalive observes a `21204`
(session expired), the session re-handshakes on the **same** socket. Because the
relay rejects re-handshakes made immediately after expiry, it applies an
adaptive backoff (`RECONNECT_BACKOFF_SECONDS`, ≈2 s base, escalated on
repeated failures) before rebuilding. On a 21204 the session first tries a
re-handshake with the *current* credentials (UDP-only, no cloud call); only if
that still returns non-`ok` does it refresh credentials and retry. A successful
reconnect clears the escalation streak.

**Diagnostics:** a live session exposes `last_rtt_ms` (last UDP round-trip),
`last_keepalive_failure_reason`, and `last_power_flow_diag` (per-read counters:
initial timeout / session-expired / non-matching, plus drained-packet counts).
It also tracks `stream_reconnects` / `stream_reconnect_reasons` (cumulative
reconnect-cause breakdown) surfaced via the "Realtime connection" diagnostic
sensor.

### 5.4 Multi-Device Session Management (#47 — per-device sessions + home-secret coordination)

**Problem:** ``/home/e2e-login/`` rotates the shared ``home_end_secret``
server-side on every call. When two devices on the same account both need fresh
credentials, they can race: Device A's refresh rotates the secret → Device B's
live session receives a ``force-logout`` from the relay → Device B calls
``/home/e2e-login/`` to recover → secret rotates back → Device A gets
``force-logout`` → infinite ping-pong (mutual 21204 storm).

**Per-device sessions (Option C / beta16h-C3):** each device owns its own
``PersistentE2ESession`` and its own socket, so there is no shared-session
``Alive(home)`` collision. The remaining risk is the home-secret rotation
ping-pong, addressed by the coordination below.

**Primary publishes, secondary never rotates:** only the **primary** device
(per-home deterministic election across all config entries sharing a home_id)
publishes ``home_end_secret`` / ``home_chat_secret`` to a shared dict at
session creation. Secondary devices override their REST-fetched home secret
with the primary's published value and pass ``allow_home_refresh=False``, so
they can **never** escalate to ``force_home_refresh=True``. Only the primary can
rotate the shared home secret; the secondary always reuses the primary's value.

**Per-home serialization lock:** ``EmaldoClient._get_home_e2e()`` still
serializes concurrent ``/home/e2e-login/`` calls per ``home_id`` using a
``threading.Lock``. A 5-second grace window (``_home_e2e_cache`` age < 5 s)
reuses cached credentials for **routine** refresh requests, preventing
back-to-back rotations when two devices escalate simultaneously. The grace
applies only when ``force_refresh`` is **False** — a genuine escalation
(``force_refresh=True``, i.e. ≥3 generations within 60 s) bypasses the
grace and hits the rotation API so the shared home secret actually rotates
and a wedged stream can rejoin (#47 RC5/RC4; see β16m changelog). The
home login result has its own 30-minute TTL, separate from the perdevice
10-minute ``e2e_login`` cache.

**Home secret rotation callbacks:** Registered by each live
``PersistentE2ESession`` via ``register_home_secret_callback()``. When
``_get_home_e2e()`` returns fresh data (cache miss, or force-refresh), it fires
all registered callbacks. Each callback calls ``session.rekey_home(home_data)``
to update the in-memory ``home_end_id``, ``home_group_id``,
``home_end_secret``, and ``home_chat_secret`` without a UDP re-handshake. The
callbacks are fired outside the per-home lock to avoid deadlock with the
session's own lock.

**Force-logout datagram detection:** The relay may send an encrypted JSON
datagram ``{"cmd":"force-logout"}`` when the home ``end_secret`` was rotated by
another device. The stream drain loop decrypts it with the cached
``home_end_secret``, flags a reconnect with ``_stream_needs_creds_refresh =
True``, and the session re-keys on the next handshake.

**Callback cleanup:** ``_invalidate_session_ref()`` calls the unregister
callable returned by ``register_home_secret_callback()``, ensuring a stale
session is not re-keyed after the coordinator has moved to a replacement
session.

---

## 5b. Device-side channel demux (CloudConn vs UserConn)

The module multiplexes several logical e2e connections over the one UDP socket
(`msct/e2e` connfork), and it picks the handler **per message from the MSCT
headers**, not from the login identity or the sender end:

| Condition | Logical conn | Router |
|---|---|---|
| `Headers.ShouldGet(0xA0) == "SERVER"` (`CheckIsServerMsg`) | `CloudConn` | `cloudr` (body JSON-decoded by `CloudRecvIntcp`) |
| `F1` present (`CheckIsProxyMsg`) and not SERVER | `UserConn` | `usersr` (body left raw for the `bmtp` codec) |
| neither | `BgConn` | background keepalive |

Tower kind mapping (`msct/codec.msctToTower`): msct `0xD` -> kind 0, `0xC` ->
kind 2, `0xE` -> kind 1. This is why a frame's sender/receiver IDs do **not**
switch the router: append an **`A0="SERVER"`** option (it may be a duplicate of
the sender; it must be the last `A0` so `ShouldGet` returns it) to force the
cloud path, and omit `F1` to keep it off the user path. Replies echo the
receiver as `SERVER` (harmless).

### 5b.1 Diag Activate (`dc_act`) over the cloud path

`dc_act` is a normal `cloudr` route that calls `internal/diagchan.Activate`.
Request body (`cloudr.DcActReq`, JSON):

| Field | Meaning |
|---|---|
| `h`,`p`,`u` | jump host/port/user (the module dials this SSH server) |
| `rp` | reverse-forward port requested on the jump host |
| `lp` | local target port on the module; **`0` = default `0xE792` = 59282** (the diag sshd) |
| `lu` | local account to create/use (must be uid>=1000; a fresh name is created with GECOS `diagchan_managed`) |
| `lk` | **full** `ssh-ed25519 AAAA...` line appended to `lu`'s `authorized_keys` |
| `t` | hours the channel may stay up |

Reply `cloudr.DcActRsp` `{"cmd":"ssh -J <u>@<h>:<p> -p <rp> <lu>@127.0.0.1",
"pk":"ssh-ed25519 ..."}`. Authorize `pk` on the jump host; the child then dials
the jump and binds `rp` -> `127.0.0.1:<lp>`, giving a shell as `lu` (diagchan
also writes a `NOPASSWD:ALL` sudoers entry when it can). This was verified on
v2.35.3 and v2.35.5 with **no firmware change or OTA**; see
`docs/EMULATOR_BENCH.md` for the exact frame.

**Delivery — read this before sending anything.** `dc_act` has only ever been
verified with the frame delivered **directly to the module's UDP socket**: the
bridge relay's control `{"op":"send"}` (a raw write to the device socket) or a
LAN DNAT/ARP hairpin impersonating the relay. The `A0="SERVER"` option selects
the *module-side* router; it was **never** verified through the vendor cloud
relay. Do not send it through e2e2/e2e3 as an app: `SERVER` is also the vendor
relay's own control-frame marker and relay server-frames use a server-side key
(not the group `chat_secret`), so the relay consumes such frames itself —
observed 2026-12-03 as `DECRYPT_ERROR` for every body/key variant, including
plaintext, against `e2e3.emaldo.com` (34.51.201.11 — a second relay cluster,
serving e.g. PS1-BAK10-HS10 / fw v2.31.0 units; both unknown here until then).
`MEMBER_EXPIRED` is the relay's membership check on the plaintext headers,
evaluated before any decryption, so it proves nothing about the body either
way. The e2e3 report also confirmed the §5.1 handshake ACK sizes hold on the
PS1 line.

---

## 5c. How the module picks its cloud endpoint

The module does not honour `/etc/hosts` for its API client. `strace` of
`/root/bin/app` (v2.35.3) shows it resolving on its own - `connect()` to
`1.1.1.1:53` and `8.8.8.8:53` (plain DNS) plus `1.1.1.1:443` (DNS-over-HTTPS),
alongside NTP to `162.159.200.123`/`216.239.35.4`. So a takeover box cannot move
the module by DNS tricks alone: block the old address and the client simply
stops dialing rather than falling back to a local answer.

What does move it is the app's own config file. The binary carries
`env:"CONFIG,file" envDefault:"/root/config.toml"`, and the keys it reads include
`base_url`, `data_url`, `app_id`, `app_secret`, `cloud_token`, `home_id`,
`reg_token`, `enable_log_modules`. Pointing the endpoint keys at the takeover box

```toml
base_url = "https://192.0.2.10:443"
data_url = "https://192.0.2.10:443"
```

puts the whole REST leg there (verified on the bench: 361 `/bmt/*` requests from
the stock v2.35.3 app, and on the live unit), and the app must be restarted to
re-read the file. TLS then has to validate for the host string in the URL: the
served leaf needs a SAN for it (IP SAN for a literal address).

A live unit ships **without** `/root/config.toml` (defaults compiled in); the
first write creates it, and removing it returns the app to the vendor endpoint.
`mode local` / `mode vendor` in the bridge manage that block, parking any
endpoint the app itself carried.

---

## 6. Known Commands

| Type | Mode | Direction | Payload | Response |
|------|------|-----------|---------|----------|
| `0x01` | `0xA0` | Write | `[on u8, start u32le, end u32le]` 9B (zeros=cancel) | ACK 161B |
| `0x04` | `0x10` | Read | `[inverter_idx u8]` 1B | InverterInfo ≥19B (§7.11) |
| `0x05` | `0xA0` | Write | `[on u8, len u8, user_id utf8]` | set_virtualpowerplant – Sell Back to Grid (fire-and-forget; user_id required for auth) |
| `0x06` | `0x10` | Read | `[cabinet_idx u8]` 1B | Battery info (§7.3) |
| `0x06` | `0xA0` | Subscribe | (empty) | get_virtualpowerplant – sell-back state 1B |
| `0x0D` | `0x10` | Read | `[cabinet_idx u8]` 1B | CabinetState ≥5B (§7.12) |
| `0x0E` | `0x10` | Read | (empty) | CabinetAllInfo — first byte NOT a reliable count; never drives discovery |
| `0x1A` | `0xA0` | Write | AI scheduled reserve setting `srt/ert/ass/sdl` + `sdl` slot bytes (see §4.7; writes `st_reserve_scheduled_ai_v2`) | Empty `ReserveAiScheduledRsp` body ACK (~161B full frame) |
| `0x1B` | `0xA0` | Subscribe | (empty) | AI schedule export readback (see §7.2; reads `st_reserve_scheduled_ai_v2`) |

Cluster/multi-device counterparts on the same user tower router:
`0x91`/`0xA0` writes `ClusterReserveAiScheduledReq` (same 4-byte header + `sdl`
slot layout as §4.7, via `ReserveAiScheduledUseCase.UpdateReserveAiScheduledSetting`
plus cluster fan-out) and `0x92`/`0xA0` reads AI schedule state.
| `0x20` | `0xA0` | Subscribe | (empty) | EV charging mode 6B |
| `0x22` | `0xA0` | Write | EV smart mode 9B | ACK |
| `0x29` | `0xA0` | Write | `[instant_on u8]` 1B | ACK |
| `0x30` | `0xA0` | Subscribe | `[0x01]` 1B | Power flow 20–22B |
| `0x31` | `0xA0` | Write | EV instant mode 4B | ACK |
| `0x41` | `0xA0` | Write | `[on u8]` 1B (1=on,0=off) | ACK (fire-and-forget) |
| `0x45` | `0xA0` | Subscribe | (empty) | FCR/mFRR state 2–4B |
| `0x57` | `0xA0` | Write | `[enabled u8]` 1B | ACK |
| `0x58` | `0xA0` | Write | `[peak_pct u8, ups_pct u8]` 2B | ACK |
| `0x5A` | `0xA0` | Write | Peak schedule 15B+ | ACK |
| `0x5B` | `0xA0` | Subscribe | (empty) | Peak shaving config 20B |
| `0x5C` | `0xA0` | Subscribe | (empty) | Peak schedule 28B |
| `0x5E` | `0xA0` | Write | `[on u8, threshold u32le]` 5B | set_sellingprotection – Sell Limit cap in kWh/day (fire-and-forget) |
| `0x5F` | `0xA0` | Subscribe | (empty) | get_sellingprotection – selling protection state 6B |
| `0x77` | `0xA0` | Write | `[redundancy u8]` 1B | ACK |
| `0x80` | `0xA0` | Write | `[on u8, target u32le, expand u8]` 6B | ACK |
| `0x81` | `0xA0` | Subscribe | `b""` | Manual selling state 10B |

---

## 7. Response Payload Formats

All payloads are little-endian unless noted.

### 7.1 Power Flow (`0x30`, 20–22 bytes)

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0–1 | `s16` | `battery_w` | ×100 W; positive=discharging, negative=charging |
| 2–3 | `s16` | `solar_w` | ×100 W |
| 4–5 | `s16` | `grid_w` | ×100 W; positive=import, negative=export |
| 6–7 | `s16` | `addition_load_w` | ×100 W; negative=consuming |
| 8–9 | `s16` | `other_load_w` | ×100 W; negative=consuming |
| 10–11 | `s16` | `ev_w` | ×100 W; negative=charging the car |
| 12–13 | `u16` | `ip2_w` | raw W (unsigned, not ×100) |
| 14–15 | `u16` | `op2_w` | raw W (unsigned, not ×100) |
| 16 | `u8` | `grid_valid` | 1 = CT sensor present |
| 17 | `u8` | `bsensor_valid` | 1 = battery sensor present |
| 18 | `u8` | `solar_efficiency` | enum |
| 19 | `u8` | `thirdparty_pv_on` | 1 = third-party PV enabled |
| 20–21 | `s16` | `dual_power_w` | ×100 W; repeats `addition_load_w` in every frame seen |

### 7.2 Override State (`0x1B`, ≥105 bytes)

`METHOD [0x1B, 0xA0]` is handled by `usersr.NewRouter.func32` (`0xd65e60` in 2.36.8).
It calls `ReserveScheduledAi.Export()` (`0x569dc0`) and returns
`bmtp.ReadReserveAiScheduledRsp` encoded with `bmtp/encoding` (packed sequentially
in field declaration order, **no Go struct alignment padding**; integers
little-endian). `Export()` reads the stored `st_reserve_scheduled_ai_v2` state:

- `srt`/`ert` = `UserSmartReserveThreshold` / `UserEmergencyReserveThreshold`;
  `ass` = low byte of `SettingStatus` (`+0x310`).
- `PricesTimeUnit` byte = `int(PricesTimeUnit.TimeUnit / time.Minute)` — `15`
  (`0x0f`) for 15-minute units (`60` for 1 h).
- `SchedulesData` = **raw concatenation of all 24 `HoursData[h].Slice` slices** in
  hour order `h = 0..23` — `Export()` does **not** call `GetByTime`, so it performs
  **no freshness filtering and no `-128` rewriting** (stale or unwritten hours come
  back with whatever bytes are currently in memory).
- `sdl` (`SchedulesDataLength`) = total appended byte count (sum of
  `len(HoursData[h].Slice)` — `0x60` = 96 when every hour slice has 4 bytes).

Wire payload layout (total `9 + sdl` bytes = **105 bytes when `sdl = 96`**):

| Offset | Type | Go field / JSON-abbrev name | Notes |
|--------|------|------------------------------|-------|
| 0 | `u8` | `SmartReserveThreshold` (`srt`) | `UserSmartReserveThreshold` (25 on the HA unit above) |
| 1 | `u8` | `EmergencyReserveThreshold` (`ert`) | `UserEmergencyReserveThreshold` (10 there) |
| 2 | `u8` | `AiSettingStatus` (`ass`) | `SettingStatus` (`1` there; see §4.7 for template-overwrite gating) |
| 3–6 | `u32` LE | `FullEnergy` | `state.FullEnergy - FcrRewardsMode.GetBalanceEnergy()` when `Puller.ShouldGetState()` returns true, else `0` (`Export` leaves it 0) |
| 7 | `u8` | `PricesTimeUnit` | Slot duration in minutes (`0x0f` = 15 for 15-min slots, `0x3c` = 60 for 1 h) |
| 8 | `u8` | `SchedulesDataLength` (`sdl`) | Total slot byte count (`0x60` = 96 normally; `0xC0` = 192 if hour slices sum to 192 bytes) |
| 9+ | `int8[]` | `SchedulesData` (`sd`) | `sdl` slot bytes (`sd[4*h+k]` = local hour `h` quarter `k` for 15-min units; see §4.7) |

In Go memory `ReadReserveAiScheduledRsp` is 24 bytes with `FullEnergy` at offset 4,
`PricesTimeUnit` at 8, `SchedulesDataLength` at 9 and `SchedulesData` slice header at
12 (`0x0c`); the packed wire format above omits Go's padding bytes. **Machine-verified
in Unicorn on real 2.36.8 `Export()` (`0x569dc0`) machine code:** running `Export` on
`HoursData` matching the SE4 User DB above returned `srt=25, ert=10, ass=1`,
`FullEnergy=0` (filled later by `func32`), struct byte 8 = `15` (`0x0f`, and `60`
(`0x3c`) when `TimeUnit = 1 h`), struct byte 9 = `96` (`0x60`), and 96 `SchedulesData`
bytes identical to the input `sd` (`-10` at indices 65 and 66). Serialized with
`bmtp/encoding` packing (and `FullEnergy = 15808` as an example `func32` fill), the
wire body is `105` bytes starting `19 0a 01 c0 3d 00 00 0f 60 ...` (`FullEnergy`
15808 = `0x3DC0` LE at bytes 3–6) with `0xF6` at wire byte offsets `9 + 65 = 74` and
`9 + 66 = 75`. This explains
every offset seen in real captures (`0x60`/`0xC0` at byte 8, slots starting at byte
9, minimum 105-byte body): earlier notes read byte 3 (the low byte of `FullEnergy`,
often `0x00` for round Wh capacities) as a "subscription tag", bytes 4–7 as an
"extended header", and mislabeled `srt`/`ert`/`ass` as `high_marker`/`low_marker`/
`battery_range_override`. Slot byte semantics (`0x80` = invalid/fallback, `0` = valid
hold, non-zero converted via `calcOriginalSocInt8`) are identical to §4.7 because
this is the same schedule store.

### 7.3 Battery Info (`0x06`, ≥32 bytes variable, request mode `0x10`)

Minimum 32 bytes = 24-byte fixed header + three 1-byte length prefixes (empty strings) + 5-byte tail; actual size grows with the string lengths.

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0–1 | `u16` | `state_flags` | bit0=discharge switch ON, bit1=charge switch ON, bits2+= faults. Switch state, not current direction: `3` (`03 00`) is the common healthy-header signature when both switches are closed; stock can also send 1, 2 or 0 per BAK state when a switch is open |
| 2–3 | `u16` | `bms_temp` | deciKelvin (÷10 − 273.15 = °C) |
| 4–5 | `u16` | `electrode_a_temp` | deciKelvin |
| 6–7 | `u16` | `electrode_b_temp` | deciKelvin |
| 8–9 | `u16` | `voltage_mv` | millivolts |
| 10–13 | `s32` | `current_ma` | milliamps; negative = discharging |
| 14–15 | `u16` | `soc` | State of charge % |
| 16–17 | `u16` | `cur_charge` | Charge now, 0.01 Ah |
| 18–19 | `u16` | `full_charge` | Full charge, 0.01 Ah |
| 20–21 | `u16` | `cycle_count` | Charge cycle count |
| 22–23 | `u16` | `soh` | State of health % |
| 24+ | variable | `id_info`, `version`, `barcode` | Length-prefixed strings (`u8` length + bytes) |
| + | `u8` | `cabinet_index` | Cabinet index |
| + | `u8` | `cabinet_position_index` | Position within cabinet (0-based) |
| + | `u8` | `index` | Battery instance / slot index |
| + | `u16` | `capacity` | Pack capacity Wh |

Energy fields 16–19 are charge in **0.01 Ah** (not Wh ticks); energy in Wh = `round(raw * voltage_mv / 100_000)` (rounded half up, matching Rust `f64::round()`). The five tail bytes immediately after `barcode` are mandatory (`cabinet_index`, `cabinet_position_index`, `index`, then `capacity` u16 LE in Wh) — without them the app decoder throws and marks packs Unknown.

lce's vendor_cloud leg answers `0x06` only from a fresh CAN pack at the requested slot (fresh `last_seen`: `0 < last_seen <= now` and age ≤ 30 s, with meaningful pack data). Empty or stale-only slots get **no reply** — never a synthetic bank-aggregate module labelled `1-1`, which would poison `ha-emaldo` initial discovery into one fake module. `soh` is clamped to ≤ 100 and `soc` to ≤ 100. Switch flags come from BAK state byte 2 (`0x10` = charge MOS open, `0x20` = discharge MOS open); when byte 2 was not reported, flags are not faked closed (`03 00` is never sent for unknown/open switches). `barcode` carries the seat label `"cab-pos"` (e.g. `"1-2"`), keeping physical slots distinct without pack serial numbers.

### 7.4 FCR/mFRR State (`0x45`, 2–4 bytes)

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0–1 | `u16` | `state` | 0=Idle,1=OnHold,2=FcrN,3=FcrDUp,4=FcrDDown,5=FcrDUpDown,6=MFRRUp,7=MFRRDown |
| 2–3 | `u16` | `error_flag` | present in 4-byte variant; `≠1` means error |

### 7.5 Reserve Mode Config (`0x5B`, 20 bytes)

Previously documented here as "Peak Shaving Config". The 20-byte response actually
carries the reserve-mode configuration. Established by observation against a real
battery rather than from the APK: the range was changed in the app and bytes 15
and 17 followed it exactly, twice (63/25 → 55/30 → 25/10), in plain binary.

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0–6 | — | — | Always zero so far |
| 7–10 | `u32` | `full_charge_wh` | Full charge capacity, Wh, LE |
| 11–14 | `u32` | — | Static, meaning unknown. Not current energy — stayed at 7128 while SoC was 54% of 15288 |
| 15 | `u8` | `emergency_pct` | Lower (emergency) reserve % |
| 16 | `u8` | — | Always 100 so far. Not `plenty_reserve`, which is 98 |
| 17 | `u8` | `smart_pct` | Upper (smart) reserve % |
| 18 | `u8` | `reserve_mode` | 1 = price tracking, 2 = scheduled, 3 = AI adapter |
| 19 | `u8` | `enabled` | |

**The only read that reports the current reserve mode.** For the battery range it
agrees with `0x18`, so the two can be cross-checked.

### 7.5b Scheduled Mode Schedule (`0x18`, 57 bytes)

`get_schedule_reservemode` — the scheduled-mode hourly schedule *and* the battery
range. Layout per the APK callback (`module_bmt/zd/q0.java`), confirmed live.

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0 | `u8` | `smart_pct` | Genuinely the range here, unlike `0x46` |
| 1 | `u8` | `emergency_pct` | |
| 2 | `u8` | `lowpower_alert` | |
| 3 | `u8` | `battery_protect` | |
| 4–27 | `u8[24]` | `weekday_hours` | One per hour; see §8b |
| 28–51 | `u8[24]` | `weekend_hours` | Read back as zeros when `sync` is set |
| 52 | `u8` | `sync` | 1 = device stores weekday only |
| 53–56 | `u32` | `full_charge_wh` | LE |

Not to be confused with `get_custom_schedulemode` (`0x46`, 58 bytes), a separate
block that reads back `0x80` for every hour regardless of the app's setting, and
whose bytes 0–1 are a fixed header (`0x50 0x0F`) rather than the battery range.

### 7.6 Peak Schedule (`0x5C`, ≥16 bytes)

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0–1 | `u16` | `schedule_id` | |
| 2 | `u8` | `all_day` | 1 = ignore start/end times |
| 3–6 | `u32` | `start_seconds` | Seconds from midnight |
| 7–10 | `u32` | `end_seconds` | Seconds from midnight |
| 11 | `u8` | `repeat_days` | Day-of-week bitmask |
| 12–13 | `u16` | `min_peak_power_w` | Watts |
| 16–19 | `u32` | `created_ts` | Unix timestamp (if ≥20B) |

### 7.7 Manual Selling State (`0x81`, 10 bytes)

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0 | `u8` | `first_use` | 1 = never used before |
| 1 | `u8` | `enabled` | 1 = currently selling |
| 2–5 | `u32` | `target_deci_kwh` | Target in 0.1 kWh units |
| 6–9 | `u32` | `sold_deci_kwh` | Sold so far in 0.1 kWh units |

### 7.8 EV Charging Mode (`0x20`, 6 bytes)

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0 | `u8` | `mode_minus1` | mode enum − 1; add 1 to get: 1=LowestPrice, 2=SolarOnly, 3=Scheduled, 4=InstantFull, 5=InstantFixed |
| 1–2 | `u16` | `fixed_kwh` | kWh slider value |
| 3–4 | `u16` | `fixed_full_kwh` | kWh slider max |
| 5 | `u8` | `price_percent` | (semantics unknown) |

### 7.9 Sell Back to Grid / VPP state (`0x06` mode `0xA0`, 1 byte)

The opcode `0x06` is reused: with mode `0x10` it reads battery info (see §7.3);
with mode `0xA0` it subscribes to the sell-back-to-grid (Virtual Power Plant) state.

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0 | `u8` | `sell_back_to_grid_on` | 1 = sell-back enabled, 0 = disabled |

### 7.10 Selling Protection state (`0x5F`, 6 bytes)

Response payload for `get_sellingprotection` (opcode `0x5F`, mode `0xA0`).

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0 | `u8` | `status` | Always 0x00 (firstUse/status byte) |
| 1 | `u8` | `selling_protection_on` | 1 = export capped/blocked, 0 = allowed |
| 2–5 | `u32le` | `threshold_kwh` | Daily export cap in kWh/day (0 = no cap) |

The write command (`0x5E`) payload format is **different** — it does **not** include the leading status byte:

```
byte 0:   on              (1=enable protection, 0=disable)
bytes 1–4: threshold_kwh  (LE u32; daily kWh cap; 0 = safe default)
```

### 7.11 Inverter Info (`0x04`, ≥19 bytes, request mode `0x10`)

Parsed by `parse_inverter_info` (e2e.py). Layout per `sd/v0.smali` in the app.

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0 | `u8` | `state` | raw inverter state stateValue |
| 1–2 | `u16le` | `battery_exceptions` | bitmap |
| 3–4 | `u16le` | `inverter_exceptions` | bitmap |
| 5–6 | `u16le` | `grid_exceptions` | bitmap |
| 7–8 | `u16le` | `system_exceptions` | bitmap; bit 12 = Fan fault → SystemException code 13 |
| 9–10 | `u16le` | `mppt_exceptions` | bitmap |
| 11–12 | `u16le` | `present_exceptions` | bitmap |
| 13–14 | `u16le` | `dc_exceptions` | bitmap |
| 15 | `u8` len + N | `id_info` | ASCII |
| var | `u8` len + M | `version` | firmware version, ASCII |
| var | `u8` | `fan_state` | raw 0 = stopped, 1 = running, 0xFF = unknown (no reading) → FanState 1=STOP, 2=RUNNING; 0xFF/other → -1 ("unknown") |
| var | `u8` | `index` | inverter index |

The parser maps `fan_state` to the app's `InverterFanState` codes (1 = STOP, 2 = RUNNING); raw `0xFF` (or any other value outside 0/1) maps to `-1` / `"unknown"` in e2e.py, the official app and ha-emaldo (`lce-proto` keeps the raw byte `0xFF`). The enum cannot represent a fan fault — that arrives via `InverterSystemException` Fan = 13 in `system_exceptions`. lce reports `0xFF` when its `fan_raw` is `None` or not `0`/`1`, and returns **no reply** for an absent inverter index instead of fabricating a `state = 0` (ShutDown) inverter with a valid version string.

### 7.12 Cabinet State (`0x0D`, ≥5 bytes, request mode `0x10`)

Parsed by `parse_cabinet_state` (e2e.py). Layout per `Mcu.Cabinet` enums + `sd/f0.java`; wire values are the enums' *stateValue*, not their code.

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0 | `u8` | `water_state` | 0 = valid/dry, 1 = exception/water, 0xFF = unknown (unread or stale) |
| 1 | `u8` | `smoke_state` | 0 = valid, 1 = exception |
| 2 | `u8` | `fan_state` | 0 = stopped, 1 = running, 2 = exception |
| 3 | `u8` | `exceptions_bitmap` | bit 0 = Communication |
| 4 | `u8` len + N | `firmware_version` | ASCII (all `0x00` with N > 0 = phantom cabinet) |
| 5+N | `u8` | `index` | cabinet index |

e2e.py normalises to app enum codes: water 0→1 (dry/valid), 1→2 (water), `0xFF`→-1 (unknown); smoke 1=valid, 2=exception; fan 1=stop, 2=running, 3=exception; -1 = unknown (`lce-proto` keeps raw `water_state` u8 with `0xFF` for unknown). The e2e.py probe validator accepts water `0`/`1`/`255` (`0xFF` unknown water parses immediately), smoke `0`/`1` and fan `0`–`2`. The device also pushes unsolicited `cabinet_state_changed` frames (wire byte 0x07, opcode 8199) with the same layout; only the request/response types are polled.

Absent `0x0D` cabinet indices are **not** left silent by stock: the device answers immediately with a stock-shaped NUL-version phantom reply — header bytes `00 00 00 00` (`water=0`, `smoke=0`, `fan=0`, `exceptions=0`, all valid so byte validators pass), a **non-zero-length** firmware version whose bytes are all `0x00` (N > 0), and the echoed `index`. `lce-proto::parse_cabinet_state` and e2e.py `parse_cabinet_state` return `None` for these, and ha-emaldo's external version guard discards them — so an absent index is rejected immediately on the version guard instead of costing a ~1.5–2 s probe timeout. lce's vendor_cloud leg emits this exact NUL-version phantom for every index outside its canonical fresh cabinet roster (sorted physical cabinet IDs with either a fresh type-9 status — `0 < last_seen <= now` and age ≤ 120 s — or a fresh BAK pack; `0x0D` water is `0xFF` when that cabinet's own water status is stale or future-dated). `0x0D` presence is never bounded by the `0x0E` count byte: lce's `0x0E` still clamps to at least 1 for app compatibility, so absent index 0 also gets the NUL-version phantom even when `0x0E` reads `01`.

**External `ha-emaldo` client compatibility:** current external `ha-emaldo` checks a strict `03 00` start header on `0x06` and probes water on `0x0D` with `p[0] in (0, 1)`. Open-MOS switch-flag values `0`, `1` or `2` (wire `00 00`, `01 00`, `02 00`) and `0xFF` unknown water on `0x0D` are therefore **not fully consumed by that external integration yet** — the official Emaldo app and our Python client (`emaldo_re/e2e.py`) handle them (`0x06` switch flags `0..3` with byte 1 = `0`; `0x0D` `0xFF` → unknown). Seat labels (`cab-pos` in `barcode`) keep physical slots distinct without serial numbers. When `ha-emaldo` drops non-`03 00` / open-MOS `0x06` records during a scan, it may retain previously cached module values until it times out or refreshes — operators should know about that stale-cache behaviour. lce never changes wire flags to fake `03 00` on open MOS switches (that would lie to the official app).

---

## 8. Override Slot Values

96 slots per day (15 min per slot). Slots index 0=00:00, 95=23:45.
192 slots = today (0–95) + tomorrow (96–191).

| Value | Meaning |
|-------|---------|
| `0x80` (128) | No override — follow smart schedule |
| `0x00` (0) | Idle — neither charge nor discharge |
| 1–100 | Charge when SoC < N% |
| 129–255 | Discharge when SoC > (256 − N)% |

Constants in `const.py`:
- `SLOT_NO_OVERRIDE = 0x80`
- `SLOT_IDLE = 0x00`
- `SLOT_CHARGE_DEFAULT = 0x48` (charge when SoC < 72%)
- `DEFAULT_MARKER_HIGH = 72`, `DEFAULT_MARKER_LOW = 20`

---

## 8b. Scheduled Mode Hour Values

24 hours per day type (weekday / weekend), one byte each. An hour carries a
**target percentage**, not an on/off flag.

| Value | Meaning |
|-------|---------|
| `0x00` (0) | Neither charge nor discharge |
| 1–100 | Charge up to N% |
| `0x80` (128) | No setting |
| 129–255 | Discharge down to (256 − N)% |
| 101–127 | Not a valid value |

Verified live: five hours were each set to a different option in the app and read
back from `0x18` with smart=25, emergency=10, giving `100 25 10 231 246`. Writing
the same five back reproduced those bytes and the app agreed.

The six named actions in `e2e.py` (`SCHEDULE_ACTIONS`) resolve against the battery
range **being written in the same `0x19` command**, not the range currently on the
device — confirmed by writing 80/20 while the device held 25/10, which encoded
`charge_to_smart` as 80.

---

## 8c. `0x19` set_reservemode (54 bytes)

APK dispatch-table case 43 (`'+'`). Subscribe mode.

| Offset | Type | Field | Notes |
|--------|------|-------|-------|
| 0 | `u8` | `mode - 1` | 0 = price tracking, 1 = scheduled, 2 = AI adapter |
| 1 | `u8` | `clear_flag` | 1 wipes the schedule; set only when scheduled mode is sent with no slot data |
| 2 | `u8` | `smart_pct` | Carried on **every** write — see below |
| 3 | `u8` | `emergency_pct` | |
| 4–27 | `u8[24]` | `weekday_hours` | §8b encoding |
| 28–51 | `u8[24]` | `weekend_hours` | Discarded by the device when `sync` = 1 |
| 52 | `u8` | `sync` | |
| 53 | `u8` | `enable` | |

Because bytes 2–3 ride along on every write, a caller that does not mean to change
the battery range must read the current value (`0x5B` or `0x18`) and send it back.
`set_reserve_mode` therefore takes `smart_pct`/`emergency_pct` as required
arguments with no defaults.

`sync` is authoritative over the weekend array: with it set, the device discards
bytes 28–51 (`0x18` reads them back as zeros) and the app derives the weekend from
the weekday.

---

## 9. EV Charging Mode Commands

### `0x22` SET_EV_CHARGING_MODE (Smart modes, 9 bytes)

```
byte 0:   mode − 1        (0=LowestPrice, 1=SolarOnly, 2=Scheduled)
byte 1:   no_schedule     (1 if no hour bitmaps, 0 if bitmaps supplied)
bytes 2–4: weekday bitmap  (24-bit, LSB=hour 0, packed 8h/byte)
bytes 5–7: weekend bitmap  (same format)
byte 8:   sync            (1 = sync to other home devices)
```

### `0x31` SET_EVCHARGINGMODE_INSTANT (Instant modes, 4 bytes)

```
byte 0:   mode − 1        (3=InstantFull, 4=InstantFixed)
byte 1:   consume_flag    (0 if mode==InstantFixed, else 1)
bytes 2–3: fixed_kwh      (LE u16; 0 for InstantFull)
```

### `0x29` SET_EVCHARGINGMODE_INSTANTCHARGE (toggle, 1 byte)

```
byte 0:   instant_on      (1=enable Instant, 0=return to Smart)
```

---

## 10. Emergency Charge / Manual Selling Commands

### `0x01` set_emergency_charge (9 bytes)

```
byte 0:   on              (1=enable, 0=disable)
bytes 1–4: start_unix     (LE u32; unix timestamp)
bytes 5–8: end_unix       (LE u32; unix timestamp)
9 zero bytes = cancel
```
Default window when enabling: now → now + 1h (coordinator fallback) or
top-of-current-hour + 48h (standalone firmware default).

### `0x80` set_manual_selling (6 bytes)

```
byte 0:   on              (1=enable, 0=disable)
bytes 1–4: target_kwh     (LE u32; integer kWh)
byte 5:   expand          (1=expand selling, 0=no)
```

### `0x05` set_virtualpowerplant (variable length)

Enables or disables "Sell Back to Grid" (Virtual Power Plant feature).
The device firmware requires the account `user_id` for authorisation; without it
the command is silently ignored.

```
byte 0:    on             (1=enable, 0=disable)
byte 1:    len            (length of user_id in bytes)
bytes 2+:  user_id        (UTF-8 encoded account user_id)
```

When `user_id` is empty, send only `[on(1B)]` as a fallback (device may reject it).

### `0x5E` set_sellingprotection (5 bytes)

Enables or disables the daily grid-export cap ("Sell Limit").
This is a fire-and-forget command; the device does **not** send a response payload.

```
byte 0:    on             (1=enable cap, 0=disable cap)
bytes 1–4: threshold_kwh  (LE u32; daily export cap in kWh/day; 0 = safe default)
```

---

## 11. Response Sizes / Error Patterns

| Size | Meaning |
|------|---------|
| 212B | `CONN_NOT_ESTABLISHED` — stale credentials or device offline |
| 166B | Relay routing echo — command forwarded but device not yet connected |
| 161B | Normal ACK for write commands |
| 146B | `MEMBER_EXSPIRED` — credentials expired |

The relay always responds (even to commands it forwarded); the actual device response (if any) arrives as a separate UDP packet.

---

## 12. REST API

Base URL: `https://api.emaldo.com` (some data endpoints on `https://dp.emaldo.com`)

### Auth

```
POST /user/login/
Body (form-encoded): json=<encrypt_field({"username":…,"password":…})>, gm=1
Response: {"Status":1, "Result":{"token":…, "user_id":…}}
```

Token is stored locally and passed in subsequent requests as `token=<encrypt_field(token + timestamp)>`.
Auth status `-12` → session expired → re-login required.

### Key Endpoints

| Endpoint | Description |
|----------|-------------|
| `/home/list-homes/` | List homes |
| `/bmt/list-bmt/` | List devices in home |
| `/bmt/search-bmt/` | Get E2E credentials for device |
| `/bmt/stats/b-sensor/` | Battery sensor overview |
| `/bmt/stats/battery-v2/day/` | Daily battery stats |
| `/bmt/stats/battery/power-level/day/` | Daily SoC levels |
| `/bmt/stats/load/usage-v2/day/` | Daily load usage |
| `/bmt/stats/mppt-v2/day/` | Daily solar (MPPT) data |
| `/bmt/stats/grid/day/` | Daily grid import/export |
| `/bmt/stats/get-charging-discharging-plans-v2-minute/` | Current charge schedule |
| `/bmt/stats/revenue-v2/day/` | Daily revenue |
| `/bmt/is-dual-power-open/` | Dual-power / third-party PV status |
| `/bmt/get-manual-selling-history/` | Manual selling history |
| `/home/get-home-fcr-predict-revenue-summary/` | FCR revenue summary |
| `/home/get-home-fcr-predict-revenue-daily/` | FCR revenue by day |
| `/domain/getappversionstate/` | App version info |

All JSON bodies sent as `json=<encrypt_field(json_string)>` + `token=<encrypt_field(token+ts)>` + `gm=1`.
Responses contain `{"Status": int, "Result": …}`. `Result` is RC4+Snappy encrypted when it is a string.

---

## 13. App Credentials (APK)

Hardcoded in APK, extracted via `emaldo/extract_keys.py`:

| Field | Description |
|-------|-------------|
| `app_id` | 32-char app identifier used in E2E packets and REST requests |
| `app_secret` | 32-char RC4 key for REST API encryption |

---

## 14. Implementation Notes

- **Credential freshness**: Per-device `e2e_login()` results are cached for **10 minutes** and reused across reads/reconnects (the relay validates credentials and returns 21204/`CONN_NOT_ESTABLISHED` if they are genuinely stale). A 21204 triggers an in-place re-handshake with current creds first; cloud credential refresh (`force_refresh`) only happens if that fails. Account-level `/home/e2e-login/` is cached 30 minutes with a per-home serialization lock so concurrent multi-device refreshes don't ping-pong-rotate the shared home secret (#47).
- **Command timing**: Wait ≥200ms after heartbeat before sending commands, or the relay may reject them.
- **Fire-and-forget**: Commands like `0x41` (third-party PV), `0x05` (sell-back-to-grid), and `0x5E` (sell limit) have `setIsNeedResult=false` in the APK — they send no application-level response payload. Only a relay ACK (~161B) is returned.
- **State lag**: After a write command, wait ≥1–2s before reading back state via a subscribe command — the device takes time to apply changes.
- **Multiple responses**: Subscribe commands (`0xA0` mode) may return multiple UDP packets. The first is often a relay echo/ACK; the actual data arrives in a subsequent packet.
- **Battery probing**: Send one `0x06` request per *physical* slot index. Slots are addressed by their position in the cabinet (a module in the third slot answers at index 2; empty lower slots stay silent), so probing walks fixed index tiers (e.g. 0–2, 3–7, 8–12) to also cover a second cabinet whose modules start at a higher base index. Stop probing a tier after two consecutive short (<250B) or missing responses, but continue into the next tier rather than aborting the whole scan. A short per-probe timeout (≈1.5 s, vs. the full handshake timeout) keeps empty slots cheap.
- **Accessory probing (fans + water sensor — 0x0E / 0x0D / 0x04):** probe order is deliberate — InverterInfo (0x04) first, then CabinetState (0x0D), then CabinetAllInfo (0x0E) last (result unused). The probe set and order exist to bound cost: every probe shares one `max_duration` budget (default **12.0 s**, `read_accessories_state`), checked once per loop before each probe. When the first datagram fails its `payload_validator` (often a subscription ACK) a follow-up `recvfrom` waits up to ~1.5 s and is silently swallowed on timeout — a stall costs up to ~2.1 s per probe. This budget/timing interplay caused the β32 regression: a late-added InverterInfo loop, a 6.0 s budget and 4×~2.1 s cabinet stalls meant the InverterInfo loop broke before its first iteration and fans stayed `unknown` (fixed by reordering 0x04 first + raising the budget to 12.0 s).
- **Phantom cabinet guard (#63):** stock does **not** leave absent `0x0D` cabinet indices silent — it sends a NUL-version phantom reply (safe `00` state bytes and an all-zero firmware version with non-zero length). Discard a cabinet whose version (length N > 0) is all NUL bytes; `lce-proto::parse_cabinet_state` and e2e.py `parse_cabinet_state` both return `None` for it, and lce's vendor_cloud `0x0D` deliberately mirrors this stock reply so absent indices fail fast without a probe timeout. The `0x0E` first byte is NOT a reliable cabinet count (large/unstable on real firmware), so the per-cabinet loop binds to a constant (`ACCESSORY_MAX_CABINETS = 4`) and keeps whichever cabinets actually reply.

---

## 15. Adding a New Probe or Sensor (checklist)

Follow this when adding a sensor that needs a new E2E read. Skips caused the β32 starvation regression (fans `unknown` all day because a new probe loop never ran).

1. **Document the wire format in this file first** — add the request row to §6 and the payload layout to §7. Layout comes from the APK smali callback (name the file in the section, e.g. `sd/v0.smali`); confirm semantics live by changing the value in the app and reading it back.
2. **e2e.py** — add the opcode constant (e.g. `_INVERTER_INFO_TYPE`) and a `parse_*` function. The `payload_validator` passed to `_probe` must match the first-byte set of a real response (e.g. InverterInfo: `len(p) >= 19 and p[0] in (0, 1, 2)`); any other datagram is treated as a subscription ACK and burns the follow-up recvfrom.
3. **read_accessories_state** — add a probe loop:
   - A probe that fails validation costs up to ~2.1 s (first datagram + 1.5 s follow-up timeout).
   - `max_duration` (default 12.0 s) is checked once per loop, before each probe. Re-check worst-case runtime when adding a probe; prefer raising the budget over dropping probes or data.
   - **Order by priority**: value-critical probes first. 0x04 goes before 0x0D/0x0E because fan state is the expensive-to-starve one.
   - Never let a probe response drive the loop bound (`0x0E`'s first byte is unreliable; use constants).
   - Never handshake inside a probe — a 21204 raises `_Expired` and aborts the scan; the stream reconnect machinery owns recovery.
4. **sensor.py** — add an `EmaldoSensorEntityDescription` (`key`, `translation_key`, `options` for ENUM device class, `value_fn` reading from the scan dict, e.g. `_fan_pack_state(d, idx)`) and instantiate it in `async_setup_entry` (FAN_PACK_DESCRIPTIONS, WATER_SENSOR_DESCRIPTION). A state of `unknown` until the first scan completes is by design, not a bug.
5. **Verify live**: `Accessories scan complete: cabinets=N inverters=M` in the log; the new sensor must leave `unknown` after the first scan (~1 min cadence).

---

# See also

https://medium.com/@ylenius/how-i-reverse-engineered-my-home-batterys-protocol-in-one-day-with-an-ai-pair-programmer-60de36e75df9
