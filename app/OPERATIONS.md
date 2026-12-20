# Operating the local bridge on a battery

Concrete commands for the daemon in `app/src/bridge`. Verified against
the live Power Core (i.MX6 ULL, 236 MiB RAM, Debian 11, vendor app v2.35.5)
on 2026-11-25. Every command below is the one actually used.

SSH access to the box (keys, persistence, shutting the vendor out, and the
safety/rollback steps) is shared across approaches and lives in
[`../docs/ACCESS.md`](../docs/ACCESS.md).

## Install

```sh
app/deploy/deploy.sh <ssh-target> --install            # build ARMv7 static, push, install
```

`deploy.sh` cross-builds (`armv7-unknown-linux-gnueabihf`), copies the binary to
`/root/emaldo-local/lce.new`, and runs `install.sh` on the device, which:

1. notes which role is running (bridge or driver; a fresh install defaults to
   the **driver**), stops it, swaps the binary (`0700`);
2. writes `/root/emaldo-local/config.json` with `api_bind/relay_bind/ui_bind`
   on `0.0.0.0`, ports 443 / 1050+1051 / 4443, `lan_only=true` and
   `lan_cidrs=<the /24 this box sits in>` (the bridge also carries an LTE
   address, and a private-looking LTE address is not the home LAN);
3. if given an `identity.json` argument, installs it as the bridge's captured
   vendor identity (`/root/emaldo-local/state/identity.json`, 0600);
4. generates the CA and the leaf for the vendor names, and puts the CA into the
   device's system trust store - the vendor app validates `api.emaldo.com`
   against the system bundle;
5. installs both units and enables + starts **the role from step 1** — exactly
   one of `lce.service` (bridge) / `lce-driver.service` is
   enabled at a time (they `Conflicts=` with each other).

A bridge-role install that already has a captured `identity.json` can copy it
up first and pass it to the installer (never commit it to the repo):

```sh
scp -q identity.json <ssh-target>:/root/emaldo-local/identity.json
ssh <ssh-target> 'chmod 600 /root/emaldo-local/identity.json && /root/emaldo-local/install.sh /root/emaldo-local/identity.json'
```

Choosing the role has one version constraint: the bridge needs a vendor app
up to the **v2.35.x line** (v2.35.7 changed how the app reaches its gateway
and breaks the bridge — see
[`BRIDGE.md`](BRIDGE.md#vendor-app-version-compatibility)); the driver runs
on all versions seen (v2.31.1 … v2.36.8). User reports have Danish units
still on v2.31.1 (bridge works) and Finnish/Swedish units pushed to
v2.36.8 (driver only), so on those units the driver is not just the default
but the only working role.

Layout: `/root/emaldo-local/{lce,config.json,state,logs,backups}`.
Nothing outside that directory is touched, except the managed blocks described
under "Mode switch".

Listeners: `0.0.0.0:443` vendor REST (TLS), `0.0.0.0:1050/1051` UDP E2E,
`0.0.0.0:4443` operator UI/API (TLS), `127.0.0.1:53` local resolver,
`127.0.0.1:1052` control socket.

## First contact (no default password)

The UI has no credentials until the operator sets them. Either open
`https://<battery-ip>:4443/` on the LAN and use the setup form, or:

```sh
curl -k -X POST https://<battery-ip>:4443/setup \
     -H 'content-type: application/json' -H 'x-emaldo-local: 1' \
     -d '{"user":"<name>","password":"<at least 10 characters>"}'
```

Log in with `POST /login {"user":...,"password":...}`; the session comes back as
a cookie, and every API call also needs the `x-emaldo-local: 1` header (the
same-origin guard). Passwords are PBKDF2-HMAC-SHA256, 100 000 iterations, random
16-byte salt, stored in `config.json` (0600). Get the CA for other clients from
`https://<battery-ip>:4443/ca.pem`.

## Mode switch (one command, reversible)

```sh
E=/root/emaldo-local/lce
$E --config /root/emaldo-local/config.json mode status
$E --config /root/emaldo-local/config.json mode local
$E --config /root/emaldo-local/config.json mode vendor
```

`mode local` - in this order, each step reported in the returned JSON:
snapshots the vendor state DB (`/root/db` -> `backups/db-<unix>.tar.gz`), pins
the vendor names in `/etc/hosts` (managed block), writes the endpoint pin in the
vendor app's own config (`/root/config.toml`, see below), closes the cellular
path (unbinds the USB modem, stops pppd, brings `ppp0` down), adds `prohibit`
routes for the vendor addresses and public DNS resolvers, installs the local
resolver (`/etc/resolv.conf` managed block plus `prepend domain-name-servers
127.0.0.1;` in `/etc/dhcp/dhclient.conf`), and restarts the vendor app so it
re-reads its config.

`mode vendor` undoes all of it: removes the pins and routes, puts the app's own
endpoint keys back, rebinds the modem, restores `/etc/resolv.conf` from
`state/resolv.conf.bak`, restarts the app. It reopens the path to the vendor
cloud - only run it deliberately.

### The endpoint pin (`/root/config.toml`)

`/etc/hosts` and the local resolver never move the vendor app: it resolves its
API host itself (plain DNS **and** DNS-over-HTTPS to `1.1.1.1`/`8.8.8.8`, seen
in `strace` as `connect()` to :53 and :443), and its endpoint is a plain key in
its own config file - the binary reads `CONFIG`, default `/root/config.toml`
(`env:"CONFIG,file" envDefault:"/root/config.toml"`). So local mode writes it:

```toml
# >>> emaldo-local (managed) >>>
base_url = "https://192.0.2.10:443"
data_url = "https://192.0.2.10:443"
# <<< emaldo-local (managed) <<<
```

- Any `base_url`/`data_url` the app itself carried is parked as a comment inside
  the block while the pin is active (TOML rejects duplicate keys, and a duplicate
  would make the app ignore the whole file) and is restored verbatim by
  `mode vendor`. The file's other keys are never touched.
- If the file held nothing but the managed block, `mode vendor` deletes it: the
  app had no config file before and goes back to its compiled-in defaults.
- Before the first write the previous file is copied to `state/appconfig.bak`.
- Settings: `app_config_file` (default `/root/config.toml`) and `pin_app_url`
  (default `true`). With `pin_app_url` on, the poller re-asserts the pin every
  30 s if something (a vendor config push, an operator edit) removed it, and
  restarts the app so it picks the pin up.
- `mode status` reports it under `app_config` (`pinned`, `base_url`, `file`).
- Proof on the bench: with the pin at `10.0.2.15:443`, the stock app (v2.35.3)
  sent 361 `/bmt/*` requests to the bridge; with the pin removed it went back to
  the sandbox endpoint at `:1443`.

`/etc/resolv.conf` needs attention: the vendor app's own `netmonitor` rewrites
it from the DHCP answer roughly every ten seconds, so the bridge re-asserts its
block every two seconds from the poller. If a lease renewal wins the race, the
app's next lookups go back to the router's answer; the bridge log records every
re-assertion (`/etc/resolv.conf was rewritten: ...`).

## Backup and restore

- Vendor app state: every mode switch writes `backups/db-<unix>.tar.gz`
  (`/root/db` plus `/root/filedb`). Restore by stopping the vendor app
  (`systemctl stop monitor.service monitor-dog.service`), extracting over
  `/root`, and starting it again.
- Bridge state: `state/` (identity, CA and leaf, `hosts.bak`,
  `resolv.conf.bak`, `override.bak`) and `config.json`. Copy them; they are all
  0600 and contain credential material, so they must not end up in the repo.
- Uninstall: `app/deploy/uninstall.sh` (device copy at `/root/emaldo-local/`)
  removes the unit, the managed blocks and `/root/emaldo-local`, leaving the
  vendor app and its supervisor exactly as they were.

## Troubleshooting

- Config edits from the shell: `lce config key=value`, and dotted keys
  reach the nested sections (`policy.enabled=true`, `control.writes_enabled=true`,
  `prices.area=SE4`, `solar.latitude=55.72486`). The type follows the value the
  key already holds: booleans, integers, decimals, comma-separated lists. Edit
  while the **service is stopped**: the running bridge writes its own in-memory
  copy back on the next save, and says so once in the log when it notices the
  mismatch.
- Logs: `logs/bridge.log` (structured JSON, rotating; `config log_level=debug`
  and restart for the diagnostic lines - rejected E2E replies, metrics uploads,
  DNS re-pins) and `logs/access.log`
  (one line per `/bmt` call: method, path, gm, peer, request key names - never
  encrypted material). `journalctl -u lce` for start/stop.
- Is the module talking to us? `grep peer=<battery-ip> logs/access.log` for
  `/bmt/login` and `ss -unp | grep -E ':1050|:1051'` for the E2E session; the
  poller logs `module E2E session is live` when telemetry starts.
- Relay internals: the battery has no `nc`, so forward the control socket to your
  own machine — `ssh -L 11052:127.0.0.1:1052 emaldo-battery`, then
  `printf '{"op":"state"}\n' | nc 127.0.0.1 11052` (also `rx`, `override`,
  `telemetry` — the last decoded device reports with their age — and `send`
  with `{"b64":...}`).
- MQTT/HA shows stale or unavailable entities: `{"op":"telemetry"}` shows how
  old the module's last report is (`age_s`), and `logs/bridge.log` lines tagged
  `mqtt`/`poll` show the publisher and the E2E reads. `sensor.power_core_live_*`
  entities are created by discovery; if they were deleted in the HA UI, bump
  `mqtt.unique_prefix` (HA remembers deleted unique ids and ignores their
  configs forever) and restart the role that publishes.
- The app probes a connectivity URL before it will talk to its cloud. The
  answer must be an **empty 204**: `curl -k https://<battery-ip>/generate_204`
  should return `status=204 size=0`. A body reads as a captive portal and the
  app then sits out its login retries.
- The app's API client is the hard case: it resolves and dials its API host
  itself, so `/etc/hosts`, the local resolver and the vendor-address blocks never
  move it. What moves it is the `base_url`/`data_url` key in its own config file,
  written by `mode local` (see "The endpoint pin" above). If the module is not
  talking to the bridge, check that pin first:
  `grep -A4 "emaldo-local (managed)" /root/config.toml`. A file the app (or a
  vendor push) rewrote is repaired by the poller within 30 s; restarting the
  bridge by hand does not restart the app.
- Setting writes are accepted at the bridge but the module decides what it
  stores: `0x5E` (export limit / selling protection) accepted a threshold change
  (`0` -> `1` -> `0` round-trip through `0x5F`), but sending `on=1` came back as
  `on=0`. Treat "enable" on that setting as unverified; the read-back after every
  write is the authority. UI/API switch fields accept `true`/`false` and `0`/`1`.
- Restarting the bridge signs every UI session out (sessions are in memory) and
  drops the E2E session for a few seconds; the module re-establishes it from its
  own frames, the poller logs `module E2E session is live` again.
- Resource budget on the unit: RSS ~3.8 MB (`grep VmRSS /proc/$(pidof lce)/status`),
  negligible CPU, 4.0 MB binary. `df -h /` had ~908 MB free after install.
- Updating: `app/deploy/deploy.sh emaldo-battery --install` keeps the three
  previous binaries in `state/../backups/lce-<stamp>`; roll back with
  `cp /root/emaldo-local/backups/lce-<stamp> /root/emaldo-local/lce`
  and `systemctl restart lce.service`.
- What the module says about itself: `state/metrics-last.json` (0600) holds the
  last `submit-v2` / `submit-high-freq-data` upload, decrypted
  (`data[]` records with `ac`, `b`, `bct`, `bh`, `bid`, `brt`, `cl`, `fm`, `is`,
  `m`, `mm`, `p`, `pm`, `sp`, `t`, `v`, plus `id` and `model`). It is kept for
  diagnosis: the pack identity and cell groups there agree with the `0x06`
  battery reads, but the report is not yet folded into the telemetry model.

## Home Assistant

Live path: HA consumes the app's **MQTT discovery** (retained QoS 1 configs +
retained availability) — no custom component needed. The broker is the HAOS
add-on (`core-mosquitto`), reachable from the LAN at `192.0.2.30:1883`
(`192.0.2.30:8883` is TLS and demands a client certificate). The broker
user/password are the ones HA itself uses; they live in the `mqtt` block of the
device config (0600) — never in git. A raw (anonymous/PLAIN) subscriber against
that broker is refused by it, so debug from the app side, not by subscribing.

Alternative (kept for the stock integration path, currently not used): point
the Emaldo integration at the bridge. The module and the app-side session are
on the bridge; what it takes is one host change plus a trust decision, because
HA's client verifies certificates with the default (certifi) bundle:

1. Point the integration at the bridge. Either install the `emaldo_local`
   cutover component (patches the loaded client's `API_HOST`/`DP_HOST` module
   globals, nothing in the integration itself changes) or patch
   `custom_components/emaldo/emaldo_lib/const.py` the way the hosted cutover
   already did (`inject_patch.py` into a HAOS backup).
2. Make TLS work for the new host string. Two ways:
   - **Bridge CA.** `api_host = 192.0.2.10`. The bridge leaf already carries
     that IP as a SAN; download `https://<battery-ip>:4443/ca.pem` and make the
     client use it - `self._http.verify = "/config/emaldo_local_ca.pem"` in
     `emaldo_lib/client.py` (requests ignores the system store, so a plain CA
     upload does not help). No expiry problem, no internet dependency.
   - **Public name.** Use your own publicly trusted name (e.g.
     `emaldo.example.com`) with a valid certificate (e.g. Let's Encrypt) and
     make it resolve to `192.0.2.10` on HA's resolver - which means the
     bridge's DNS answers for it on HA's side. HA then needs that name's leaf
     and key copied to the bridge, and re-copying on renewal; the bridge has
     no ACME client.
3. Check after the change: entities update, prices/solar arrive, a schedule write
   reaches the module, and the optimizer's `set_override` lands -
   `logs/access.log` shows the app-side calls (`/bmt/e2e-user-login`,
   `/home/e2e-login`), `{"op":"state"}` on the control socket shows the stored
   override, and HA's `ha_last_seen` stops being 0 in `/api/status`.

The bridge-side half of this is measured: `/api/status` already reports the
device session and telemetry, and settings writes round-trip to the module. The
HA-side half has not been run against this installation yet.

