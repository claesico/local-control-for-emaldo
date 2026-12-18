# Method 2 — Bring the battery under local control over the network (Wi-Fi / cloud)

This method gets you into the battery **without opening it**. It uses the
vendor's own remote-support mechanism — a command called **`dc_act`** (the
"diagnostics activate" signal) that the battery already understands. Because the
battery reaches its cloud over the internet (Wi-Fi, LAN or its mobile link), we
can ask it to open a **reverse SSH tunnel**: the battery dials *out* to a jump
host **you** control, and from there you get a root shell on the unit.

When you finish this page you will have **SSH access** to the module. Then
continue to [INSTALL.md](INSTALL.md) to install the driver.

> **Important — what this needs, and why it is the harder of the two.**
> `dc_act` is a *cloud* command. The battery only acts on it when it arrives on
> the right channel, from a session it trusts, with the right credentials. That
> means you must already hold, or be able to obtain:
>
> - the battery's **e2e identity** (`end_id`, `group_id`, `chat_secret`) — the
>   same material the bridge uses, captured from the installation, and
> - a **jump host** (any SSH server you control) where you can authorize a key.
>
> If you do not have this, use the **[USB method](USB.md)** instead — it needs
> none of it.

> **This is not a "press a button" trick.** Everything below was proven on an
> emulator and partially on a live unit; read the caveats at the end before you
> rely on it.

> **Version warning — proven on vendor apps up to the 2.35.x line.** The
> `dc_act` path depends on how the vendor app reaches its gateway, and
> **app v2.35.7 changed that**: on such units the command does not produce a
> tunnel, so this method does not work. Batteries in **Finland and Sweden**
> currently run v2.35.7+ (owner reports say v2.36.8, pushed without their
> consent) and need the **[USB method](USB.md)**. Batteries in **Denmark**
> still run v2.31.1 and are fine. This comes from owner reports, not an
> official Emaldo statement.

## What you need

- The unit **powered and online** (its normal vendor app running as usual).
- Its **e2e credentials**: `end_id`, `group_id` and `chat_secret`. On a unit you
  have already captured this lives in the installation state
  (`/root/emaldo-local/state/`), or in a captured session file. Treat these as
  secrets — never paste them into chats, tickets, or git.
- A **jump host** you control: any machine running `sshd` (a small cloud VPS, or
  even a Raspberry Pi reachable from the battery). You need to be able to edit
  that host's `~/.ssh/authorized_keys`.
- Your **own** SSH keypair (generate one: `ssh-keygen -t ed25519`).
- A Linux/Unix computer with Python 3 and `pycryptodome`
  (`pip install pycryptodome`), plus the helper
  [`scripts/e2e_tap.py`](../../scripts/e2e_tap.py) from this repo.
- The ability to make the battery's relay traffic pass through your computer
  (see Step 3) — on a home router this is a port-forward/NAT rule.

## How it works (so you are not surprised)

```
battery ──UDP:1050──▶ (your tap) ──▶ real relay         ← normal traffic, forwarded untouched
   ▲                                       
   └────────── dc_act frame (from the relay's address) ── your tap injects it
```

1. The battery talks to its relay over UDP port 1050.
2. You put a **tap** (small relay) between the battery and the real relay. It
   forwards everything unchanged, so the battery keeps working.
3. From the tap you send **one** `dc_act` frame that looks like it came from the
   relay. The battery accepts it, because that is exactly the address it trusts.
4. The frame tells the battery: *create a fresh local account, add your SSH key,
   and dial this jump host, forwarding a port back to your new account.*
5. The battery replies with a key it generated (`pk`). You authorize `pk` on the
   jump host, then connect through the tunnel and you are root on the battery.

## Step 1 — Prepare the jump host

On the jump host (as the user the battery will log in as, here called
`tunnel`):

```sh
# on the jump host
adduser tunnel                        # if the user does not exist
mkdir -p ~tunnel/.ssh && chmod 700 ~tunnel/.ssh
touch ~tunnel/.ssh/authorized_keys && chmod 600 ~tunnel/.ssh/authorized_keys
```

You will add a key here in Step 5 (the battery's generated key `pk`). Keep this
shell handy.

## Step 2 — Note the values you will feed it

You need:

| value | meaning | example |
|---|---|---|
| `--chat-secret` | the device's `chat_secret` (base64) | *(from state file — keep secret)* |
| `--sender` | your app `sender_end_id` | 32 chars |
| `--group` | your `sender_group_id` | |
| `--device` | the device `end_id` (receiver) | 32 chars |
| `--jump-host` | your jump host name/IP | `jump.example.net` |
| `--jump-port` | SSH port on the jump host | `22` |
| `--jump-user` | login user on the jump host | `tunnel` |
| `--local-user` | a **fresh** account name to create on the battery | `support1` |
| `--local-key` | your **public** key (a full `ssh-ed25519 …` line) | from `~/.ssh/id_ed25519.pub` |
| `--hours` | how long the tunnel stays open | `4` |

## Step 3 — Put the tap between the battery and the relay

The tap must sit at the address the battery believes is its relay. The reliable
way is a NAT/port-forward on your router: redirect UDP traffic **from the
battery** to the real relay host:1050 so it lands on **your computer**:1050. The
connection tracking then makes every packet your tap sends back to the battery
appear to come *from* the relay — exactly what the injection needs.

Start the tap (run it on your computer; replace the real relay address with the
one the battery uses — visible in a capture or in the vendor config):

```sh
python3 scripts/e2e_tap.py tap \
    --listen  0.0.0.0:1050 \
    --relay   <real-relay-host>:1050 \
    --control 127.0.0.1:1052
```

Check it is alive and forwarding:

```sh
printf '{"op":"state"}\n' | nc 127.0.0.1 1052
```

You should see the module's session and recent frames. The battery keeps
behaving normally in the meantime.

> **Do not try to send `dc_act` "through" the vendor relay.** The vendor's relay
> consumes frames that carry its own control marker, so the command can never
> cross it that way. It must be injected **locally**, from the relay's apparent
> address — which is what the tap does.

## Step 4 — Send the `dc_act` signal

With the tap running, build and inject the command:

```sh
python3 scripts/e2e_tap.py dc-act \
    --control 127.0.0.1:1052 \
    --chat-secret '<device chat_secret>' \
    --sender '<your end_id>' --group '<your group_id>' --device '<device end_id>' \
    --jump-host jump.example.net --jump-port 22 --jump-user tunnel \
    --local-user support1 --local-key "$(cat ~/.ssh/id_ed25519.pub)" \
    --hours 4
```

A successful reply looks like `DcActRsp {"cmd":…,"pk":"ssh-ed25519 AAAA…"}`.
That `pk` is the **key the battery generated for its own outbound connection**.

> If you instead see `status 1, "cmd not allowed"`, the battery received the
> frame but rejected it because it did not arrive on the *cloud* channel it
> expects for support commands. See the caveats below.

## Step 5 — Authorize the battery's key on the jump host

Take the `pk` value from the reply and add it to the jump host's
`authorized_keys` for the `tunnel` user (so the battery is allowed to connect):

```sh
# on the jump host
echo 'ssh-ed25519 AAAA...battery-generated-pk... dctun' >> ~tunnel/.ssh/authorized_keys
```

## Step 6 — Connect through the tunnel

The `cmd` in the reply names the tunnel (a systemd unit like
`dc-<id>.service`) and the reverse port bound on the jump host. From your
computer, log in to the jump host and hop to the battery:

```sh
ssh -J tunnel@jump.example.net:<reverse-port> -p 59282 support1@127.0.0.1
```

You are now in a **root-capable shell** on the battery. If you prefer, from the
jump host simply `ssh -p <reverse-port> support1@127.0.0.1`.

## Step 7 — Make it permanent, then continue to INSTALL.md

`dc_act` tunnels are temporary (they expire after `--hours`). Before relying on
them, **install your own key into `/root/.ssh/authorized_keys`** on the battery
so you have normal LAN SSH that survives reboots — [INSTALL.md](INSTALL.md)
step 1 walks through this. Then continue with the rest of
[INSTALL.md](INSTALL.md) to stop the vendor app and install our driver.

> Some units do not start `sshd` at boot (`ssh.service` not enabled in
> `multi-user.target.wants`) — after a reboot the tunnel would land on a dead
> port. Install the SSH watchdog (`net-helper.service`) from
> [INSTALL.md](INSTALL.md#keep-ssh-alive--the-watchdog-service) as soon as you
> are in; the [USB method](USB.md) can also install it offline before the
> first boot.

Stop the tap when you are done (press Ctrl-C). Removing the NAT rule returns the
battery to its normal path.

## Caveats and reversal

- **Channel gate (the main blocker).** The battery only dispatches `dc_act` when
  it arrives on the **cloud** channel (`cloudr`). Frames that reach it over the
  ordinary **app/user** session are answered with `cmd not allowed` — this was
  seen on the live unit even with a correct frame and credentials. On the
  emulator (cloud channel) the whole path is proven. If you hit `cmd not
  allowed`, the USB method is the dependable fallback.
- **Credentials are secrets.** `chat_secret`, `end_id`, `group_id`, device ids
  and LAN addresses must never go into git or public issues.
- **You are trusting your own tap.** It forwards the battery's traffic; make
  sure it runs on a machine you control and stop it afterwards.
- **Reversal.** Stop the tap and remove the router NAT rule — the battery is
  back to talking to the real relay. The temporary local account on the battery
  (`support1`) and its tunnel go away when they expire; remove the account on
  the box (`userdel -r support1`) if you want it gone immediately.

Background and exact frame format:
[../PROTOCOL.md §5b.1](../PROTOCOL.md),
[../EMULATOR_BENCH.md](../EMULATOR_BENCH.md) (diagchan section),
[../ACCESS.md §1](../ACCESS.md), and the script header of
[`scripts/e2e_tap.py`](../../scripts/e2e_tap.py).
