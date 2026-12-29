# lce user manual

This manual covers day-to-day operation of the battery system through its
web app: reading the dashboard, understanding what the optimizer is doing,
and changing the settings you are likely to touch. For installation,
recovery and protocol internals see the [documentation index](../).

The web app runs on the battery unit itself and is reachable from the home
network at:

```
http://<battery-address>:8080     plain HTTP, LAN only — no certificate warning
https://<battery-address>:4443    HTTPS (self-signed certificate)
```

Both serve the same app. The HTTP port only accepts connections from the
LAN (loopback and the configured `lan_cidrs`), so it is the convenient
default at home. Use the HTTPS port if you want to install the app to a
phone home screen (service workers require HTTPS) or if you have imported
the certificate into your devices; its certificate is self-signed, so the
browser shows a one-time warning there.

![Login screen](images/login.png)

The web app keeps day-to-day operation simple: the tabs and fields you need
to choose between cost optimization and automatic mode, and to override
individual quarter-hours, are always visible. The navigation groups the
pages into **Energy**, **System** and **Settings**, each entry with a small
icon. Everything technical — diagnostics, raw registers, tuning knobs, the
Updates & Logs and Logs tabs — sits behind the **Advanced** toggle in the
navigation bar (the choice is remembered by the browser).

## 1. Logging in

Enter the admin username and password on the login screen. The first time
the system runs, the same screen offers **first-run setup** to create the
admin account. Sessions last 24 hours; the password can be changed later
under *Setup → Password*.

## 2. Overview tab

The landing page after login.

![Overview tab](images/overview.png)

- **Realtime power** — the live energy-flow diagram: PV (solar), grid,
  battery and house load, with arrows showing the direction energy is
  moving right now. If you tick **Setup → UPS / KeepOn installed**, a
  **Keep-On** backup node appears at the bottom of the diagram (its power
  is already counted in house load). Solar and EV symbols are hidden when
  neither a solar forecast/external inverter nor an EV charger (built-in
  gun or external OCPP wallbox) is configured.
- **Battery** — state of charge in %, with temperature and remaining
  energy underneath.
- **Power / Today** — current watts per channel and today's kWh counters
  (grid import/export).
- **Connectivity** — which data sources are live (battery CAN bus, grid
  meter, price feed, PV forecast, MQTT).
- **Device tree / battery registers** — the low-level view: per-pack cell
  voltages, temperatures and state, for when you want to look under the
  hood.

**Flow detail popups** — click a node in the diagram (battery, grid, load,
solar, EV or Keep-On) and a small card opens with that component's live
readings; it updates while open and closes on ✕, on clicking outside, or on
Escape.

## 3. Operating modes

The system always runs one of five modes, set on the **Plan** tab under
*Policy & control* (or from Home Assistant, see §9). The ones you will
actually choose between:

- **Auto** — the battery just follows its own built-in behaviour, as if
  this software were not there. Nothing is bought or sold based on
  prices. Your charge/discharge limits, the reserve, and any
  [schedule overrides](#6-schedule-tab) still apply.
- **Cost optimizer** — the system watches the electricity price for every
  quarter hour of the day (and the solar forecast), then **charges the
  battery when energy is cheap and powers your home from it when energy is
  expensive**. You can see its plan and its reasoning on the Plan tab.
  The cost optimizer comes with several planners, chosen in the same selector on
  the Plan tab:

  | Choice | What it does |
  |---|---|
  | **Quick** | Charges in clearly cheap quarter-hours and discharges in clearly expensive ones. Fast, easy to follow, and captures most of the savings. This is the default. |
  | **Optimal** | Plans the whole ~48-hour horizon at once for the lowest total bill, taking buy/sell prices, solar and your usage into account. Uses a little more CPU, usually saves a bit more. |
  | **Pendulum (DP + sleep)** | An added dynamic-programming planner that also decides when to switch the inverters off itself. Included in release binaries; choose it explicitly on the Plan tab and press **Apply policy**. |
  | **Phone** | Emulates the default plan shown in the original phone app with quite high accuracy using only local Nordpool spot prices — no account login and no cloud plan data. The original phone app cycles about **25 kWh/day**; **Daily throughput (kWh/day)** slider (3–25, default **25**) lets you lower that. Local emulation, not an official vendor plan; see `docs/VENDOR_PLANS.md`. |

  Switching the selector only *previews* a model on the Plan tab — you see
  what that model would do over the next 48 hours before committing.
  Nothing changes on the battery until you press **Apply policy**.

In short: *cost optimizer* actively trades on electricity prices to lower
your bill; *auto* leaves the battery alone and only enforces the limits
and fixed schedule you set yourself.

Three further modes exist for special situations (visible with the
**Advanced** toggle on):

| Mode | What it does |
|---|---|
| idle | Battery held at 0 W (it still loses its ~170 W housekeeping draw). |
| charge | Charge at the configured limit until 72 % SOC. |
| discharge | Discharge at the configured limit down to the reserve. |

Two floors protect the battery in every mode except `auto`:

- **Reserve (%)** — no *discharge* is ever commanded below this SOC.
- **Absolute min SOC (%)** — defended under **all** circumstances: at or
  below it the battery stops losing energy entirely, because the system
  buys the ~170 W housekeeping draw from the grid instead of letting the
  battery pay it. This is what keeps the battery from slowly bleeding
  through the reserve during a long expensive day.

## 3a. Sleep mode — zero standby drain

The battery's power electronics draw ~170 W around the clock, even when
nothing is happening — that is roughly 4–5 kWh per day. In **cost
optimizer** mode the system can switch the inverters off entirely during
quiet hours (no solar, no charging or discharging planned): the standby
draw drops to **zero**. These *sleep slots* appear as dim blue bands in
the plan chart, and while asleep the status line says so.

You do not have to manage it:

- It only sleeps when **nothing is planned** — a charge, discharge or
  solar slot always wins, and it wakes up about a minute before the next
  planned slot so the inverters are ready in time.
- Below the **absolute min** floor it sleeps too — a sleeping battery
  loses nothing, so sleep *is* the protection there; the grid-paid
  standby hold only runs when the unit has to stay awake (e.g. daylight
  slots). It never sleeps while a
  [schedule override](#6-schedule-tab) is active or in any mode other
  than cost optimizer.
- Waking is automatic and takes about 15–25 seconds for the inverters to
  boot and answer Modbus again; the house is supplied by the grid the
  whole time (backup/KeepOn circuits, if you have any, are off while
  sleeping — leave sleep mode off in that case).

Sleep mode is on by default; the checkbox *Sleep when idle* under
**Setup → Battery / hardware** turns it off.

**Doze: why inverters can switch off outside the blue sleep bands.** Even
outside planned *sleep* slots, an idle unit in cost-optimizer mode switches
its inverters off ("doze") when solar production stays below the inverters'
own ~150 W standby overhead for **5 minutes** (`doze_pv_w` / `doze_delay_secs`
under `policy.sleep` in `config.json`). At night an idle unit with no PV
dozes without waiting for a planned sleep slot. A dozed daytime unit wakes
briefly for an hourly solar probe (or sooner when solar surplus or plan
work appears) and goes back off if PV is still below ~150 W. *Daylight
operation* under **Setup → Battery / hardware** controls daytime probing:

- **Probe for solar production** (default): hourly ~2-minute probes by day;
  stays awake on solar when PV reaches ~300 W; sleeps/dozes when idle below
  ~150 W PV after dark as well.
- **Meter external solar surplus**: for AC-coupled solar with a live grid
  meter; uses meter export instead of hourly inverter probes.
- **Stay awake during daylight**: no sleep/doze while the sun is up (idle
  sleep after dark still applies).
- **Sleep according to plan**: follows planner sleep slots without hourly
  PV probes; idle doze outside planned sleep slots still applies.

**Good to know when reading logs or restarting while asleep** (full detail
in [DRIVER_OPERATION.md](../DRIVER_OPERATION.md#sleep-and-doze)):

- Inverter switch-offs are logged as `inverters off (sleep: doze: ...)` or
  `planned slot`. On v0.33.8 and newer each wake logs its actual reason
  (`inverters on (probe: measuring PV)`, `inverters on (wake: PV ...)` etc.);
  builds up to v0.33.7 labelled every wake `inverters on (slot ended)`.
  While switches are off, the status `sleep.sleeping` flag (and the MQTT
  `sleep/sleeping` sensor) is authoritative; `inverters` telemetry can
  still show last-seen pre-sleep values.
- Timeout warnings (`read cycle: hisolar blocks ... timeout`) in the driver
  log during sleep are **expected** — the inverters are powered off.
- One setpoint write failing (`partial` or a read timeout) in the first
  ~20 seconds after wake is also normal while the inverters finish booting;
  it retries and verifies on its own. **Restarting the driver while asleep
  or dozing wakes the inverters** and restarts the 5-minute doze delay, so
  avoid restarting just to check on a sleeping unit.
- `min_slots` limits planner *sleep slots*, not doze cycles. Since v0.33.8
  (issue #68 fixed), doze no longer wakes just because a zero-power *Idle*
  slot is about to start — it holds through those slot boundaries and
  only pre-wakes early before real non-zero work (or wakes on solar probes,
  solar above ~300 W, or work appearing now). Charge that hard limits hold
  at 0 W (such as at the SOC ceiling) also counts as idle for doze in
  v0.33.8, so a full battery isn't kept awake just for a zeroed charge
  plan. If you still want the inverters held on for a period (e.g. manual
  testing), switch *Sleep when idle* off temporarily.

## 4. The Plan tab — what the optimizer is doing and why

![Plan tab](images/plan.png)

**Choosing and previewing a plan.** The **Mode** selector offers **Auto**,
**Quick** and **Optimal** (plus the manual modes under Advanced). Selecting a
model does **not** apply it — it draws that model's 48-hour plan in the chart
so you can compare Quick and Optimal side by side on your own prices before
committing. A short note under the chart says which model you are previewing
and that it is not applied yet. **Auto** has no price-driven plan, so its
space says *"This model doesn't allow for predicted outcomes"* instead of a
chart. If the chosen planner declares its own options (for example **Phone**
has the *Daily throughput* slider and an opt-in *Sleep inverters in quiet slots*
checkbox, which also needs the driver's global sleep switch), they appear right under the
Mode selector; changing them redraws the preview at once without applying
anything. When you have found the model and options you want, press **Apply
policy** (both are saved together).

The chart shows the whole story at a glance: the day-ahead electricity
price per quarter hour, the plan (green bars = charge, orange bars =
discharge, blue-shaded bands marked *sleep* = inverters off), and a
**dashed line with the projected battery level** — so you can see
tonight's cheap charge fill the battery and tomorrow's expensive slots
empty it, all before any of it has happened. The plan covers the full
~2-day horizon: each expensive block is funded by the cheapest slots
before it, so even starting from a nearly empty battery the coming
charge and discharge blocks are all visible. The plan is recomputed
whenever an input changes (new prices, new PV forecast, a 15-minute
boundary, SOC drift). Under the chart, the **status line** states the
current decision in plain language, e.g.:

> Cost optimizer: charging at 3.0 kW — electricity is cheap right now
> (0.05 EUR/kWh).

or, below the protected minimum:

> The battery is at its protected minimum (20%). It is held there with
> 176 W from the grid so it cannot drain any further.

**Expected house consumption.** While a cost plan is running, a line under
the status says how much consumption the plan counts on: the rest of today
and the whole of tomorrow, in kWh. It comes from the day profile learned from
your recorded history (the median per weekday and quarter-hour); until a few
days are recorded it is the current load held flat, and the line says so.

**Heating and the outdoor temperature.** A house with electric heating or a
heat pump uses more the colder it is, and a weekday profile cannot know that
tomorrow is ten degrees colder than the weeks it learned from. Under
*Setup → Planner*, switch on **House load follows the outdoor temperature**
and give two numbers: the **extra load per °C** (watts, as a whole-day
average) and the outdoor temperature **below** which it applies. The driver
then fetches hourly temperatures for the location under *PV array* (past and
forecast, from Open-Meteo; the PV forecast itself need not be enabled), takes
the heating share out of the recorded load before learning the profile, and
adds the heating share of the forecast temperature to each planned
quarter-hour. The consumption line then also shows the forecast temperature.
To find your numbers, compare daily consumption with daily mean outdoor
temperature over a winter: the slope of the cold days is the watts per degree
(kWh per day per degree × 1000 / 24), and the temperature where the line
flattens is the limit. Config: `policy.optimizer.load_temp`
(`enabled`, `w_per_degree`, `below_c`).

The last command sent to the hardware is translated the same way ("Battery
power target set to 0 W (idle) — confirmed by the inverter"). With the
**Advanced** toggle on, a *Technical details* fold under the status line
shows the raw planner numbers behind the decision, e.g.:

```
optimize: soc=47% floor=28% cap=100%, 96 slots, charge 3.75 kWh,
discharge 3.75 kWh, bar 0.302 EUR/kWh, hold 3x167W
```

Reading the raw line: with the battery at 47 %, the planner will buy
3.75 kWh in the cheapest slots and sell 3.75 kWh back in slots above
0.302 EUR/kWh; in 3 cheap slots it holds the battery at +167 W (buying the
housekeeping draw from the grid because that is cheaper than draining the
battery and recharging later at a loss).

Things worth knowing:

- **Prices** come from Nordpool day-ahead for your area (tomorrow's prices
  appear around midday). A restart briefly shows "no price data" until the
  first fetch completes.
- **Charge setpoints are whole-bank watts** — a 3000 W charge limit means
  3 kW total across the three phase inverters.
- **The planner accounts for the housekeeping draw** when it budgets
  future discharges, so it will not plan energy the battery will have bled
  away by the time an expensive slot arrives.
- **A red "READ-ONLY" banner** appears next to *Policy & control* only
  when writes to the hardware are disabled (`--read-only` or
  `control.writes_enabled=false`). Writing is the normal state; no banner
  means the setpoints you see are really being applied.
- **Selling to the grid** — by default the battery only powers your home; any
  surplus stays in the battery. Tick *Allow selling battery energy to the
  grid* on the Plan tab (or in *Setup → Planner*) and the optimizer may
  also discharge the battery into the grid when the sell price makes it worth
  it. Toggling it redraws the current model's plan so you can see the
  difference. Only enable this if your electricity contract pays you for
  export.
- **Why is the plan flat / why doesn't it discharge?** The optimizer never
  plans a discharge below the reserve + margin. If the battery sits at or
  below that floor, or the coming prices are flat, there is little or nothing
  worth doing and the plan will be mostly empty — that is correct, not a bug.
  Lower the reserve in *Setup → Battery / hardware* to give it headroom,
  or try the **Optimal** model on flat-price days.
- **Backtest** — the *Run backtest* button replays your recorded history
  through *no battery*, *Quick* and *Optimal* and reports the cost of each,
  so you can see what each model would have saved on your own data.

## 5. History tab

![History tab](images/history.png)

The last 48 hours: SOC, battery power, grid import/export, house load and
electricity price on one timeline. This is the place to verify that the
night looked the way the plan said it would — e.g. charging during the
cheap hours and the SOC rising accordingly.

### Grid per quarter-hour

Below the chart, a table lists the last 48 hours one quarter-hour at a
time: the energy bought, the energy sold, the net of the two, and how much
of the quarter-hour the battery spent following the house (covering the
consumption, or storing the solar surplus). It is measured at the grid meter
with the three phases added up.

This matters where the electricity bill nets what you buy against what you
sell inside each quarter-hour (Finland does): a kettle that pulls 100 Wh
from the grid before the battery catches up costs nothing if the same
quarter-hour sells 100 Wh back. The line above the table adds up how the
quarter-hours that aimed at zero really ended.

**Setup → End each quarter-hour at zero** makes the battery do that on
purpose. While it follows the house, it also watches the net of the running
quarter-hour and spreads it over the time left: 50 Wh bought with 7.5
minutes to go becomes 400 W more discharge until the quarter-hour ends. It
starts 5 minutes into the quarter-hour, because early differences often
cancel by themselves, and stops 30 seconds before the end, because the grid
company's meter clock is not exactly the unit's. The correction is limited
(1000 W by default). Quarter-hours that charge from the grid, sell, idle or
sleep are not touched. Leave it off if your bill does not net per
quarter-hour: it would then only move energy around for nothing.

## 6. Schedule tab

![Schedule tab](images/schedule.png)

A schedule of 96 quarter-hour slots (slot 0 = 00:00 local — a line above
the grid states which day(s) the table applies to, and every slot is
labelled with its exact time range, e.g. `14:00–14:15`) that acts as
**hard constraints** on top of whatever mode is active. By default the
table is **one-shot**: it is valid for 24 hours from the moment it is
saved — every slot runs exactly once — and is then cleared automatically,
so a schedule sent by an external optimizer cannot keep repeating after
the sender goes away. Tick **Repeat daily** to keep the previous
behavior (the table repeats every day until cleared). Each slot is one
of:

- **no override** — leave the quarter-hour to the mode/optimizer (the default);
- **idle (0 W)** — battery held at 0 W;
- **charge to low % / charge to high % / charge to 100 %** — charge until
  the SOC reaches the low marker, the high marker, or 100 %;
- **discharge to low % / discharge to high %** — discharge until the SOC
  falls to the low/high marker.

In **optimize** mode the active slot beats the plan, and slots forced to
*idle* are excluded from the optimizer's charge/discharge planning
entirely — so "never touch the battery during dinner" is respected by the
planner, not just overridden after the fact. Charge/discharge slots
depend on the SOC at the time, so they are enforced live rather than
pre-planned. All the usual floors still apply: no schedule slot will
discharge through the reserve or the absolute-minimum floor.

Tick **Enabled** and *Save schedule* to activate; untick and save to hand
control fully back to the mode. The high/low markers define what
"charge-low" etc. mean and default to 72 % / 20 %.

**Handing back to "cover the house".** In **auto** mode an empty schedule
does nothing — the battery just idles. If you would rather it *cover the
house* when no schedule slot applies (power the home from the battery, store
any solar surplus), set the **default for empty / `0x80` slots** to *cover the
house* instead of *idle*. External controllers can do the same with the
`override_default` setting (see §9) rather than writing a whole table of
*cover the house* into every quarter. *Cover the house* always respects the
reserve and the limits, and never discharges into a charging car.

## 7. Setup tab

![Setup tab](images/settings.png)

The settings you are likely to touch:

- **Prices** — market area (e.g. `SE4` for southern Sweden), currency, and
  the one **Time zone** (IANA name, e.g. `Europe/Berlin`; `UTC` by default)
  used for prices, the schedule and EV windows, the plan, the panel clock and
  logs.
- **PV array** — location and panel strings, feeding the solar forecast
  the optimizer plans with.
  - *Find address → set lat/long* looks the coordinates up from an address
    (no account needed).
  - The forecast corrects itself: every time the plan is recalculated, it
    is compared against what your panels actually produced over recent days
    (orientation, shading, real efficiency), and the optimizer plans with the
    corrected forecast. Nothing to run by hand.
  - *Check the weather at your address (yr.no)* fetches a second weather source (air temperature and
    cloud) for a sanity check on the forecast.
- **Tariffs (buy / sell prices)** — how the price you pay and receive is built
  from the spot price.
  - Turn the **tariff model** on to add your grid tariff, energy tax and VAT to
    the spot price on import, and to subtract an export fee on sales. Enter
    your own numbers (netselskab/retailer markup, VAT rate, export fee/floor)
    or start from a country preset.
  - **Denmark**: enter your *netselskab* name and press *Fetch DK grid tariff*
    to load your real hourly grid tariff from Energi Data Service. This only
    works for a Danish price area (`DK1`/`DK2`); it is cleared automatically if
    you switch to another area.
  - **Sweden / Finland**: there is no open national grid-tariff feed, so enter
    your flat values by hand — the presets only pre-fill rough starting
    numbers.
  - **Import / export spot markup (%)** models a retailer margin quoted as a
    share of spot rather than a flat amount (for example Sweden's 5 % transfer
    component). Import share is added before VAT (unless the hourly tariff
    replaces it); export share is added to export revenue before the export fee,
    export floor and optional VAT. A negative share reduces the amount paid;
    export share defaults to 0. All tariff number fields must be filled (blank
    is not 0); spot shares accept −100 to 100 %.
- **Battery / hardware**
  - *Reserve (%)* — the discharge floor (§3).
  - *Absolute min SOC (%)* — the always-defended floor (§3). Default 20.
  - *(advanced)* *Optimizer: min price spread* — minimum price difference
    (EUR/kWh) between charge and discharge before the optimizer bothers
    cycling the battery; protects against trading for pennies and losing
    to conversion losses.
  - *(advanced)* *Optimizer: round-trip efficiency* — used to price in
    conversion losses; leave at the default unless you have measured your
    own.
  - *(advanced)* *Optimizer: max charge to SOC (%)* — upper charge target.
- **Planner**
  - *Planner* — Quick or Optimal (the same choice as on the Plan tab, §3).
    Planner-specific options are also shown on the Plan tab under the Mode
    selector and can be previewed there before pressing *Apply policy*.
  - *Wear cost (EUR/kWh)* — a per-kWh cost for cycling the battery, so the
    optimizer does not cycle it for amounts too small to beat wear.
  - *Don't discharge into the car* (default on) — when a car is detected
    charging, the battery will not discharge into it (the car's pack is much
    larger than the house battery, so it never pays).
  - *Allow battery→grid sale* — same as the Plan-tab switch (§4).
- **EV charging & EV charger tabs** — appear when either **Built-in EV
  charger (RS485 gun)** or **External car charger (OCPP 1.6J)** is ticked in
  **Base information → General**. The **EV charging** tab shows live status,
  Start/Stop, current, and **Charge now (N h)** for each enabled charger; the
  **EV charger** tab holds the charge modes (Manual, PV excess, or
  scheduled/cheapest hours), min/max current, phases, and night-window/price
  rules. Both the built-in gun and an external OCPP charger are capped by the
  one **Main fuse guard** under **Base information → Battery and planner**
  (its fuse rating and percentage limit also protect battery charging). If
  both chargers are enabled, **Allow both chargers at once** (off by default)
  lets them run simultaneously; a warning appears if the household fuse is
  unset or smaller than their combined maximum current. See `docs/EV_CHARGER.md` for the OCPP wallbox details.
- **MQTT / Home Assistant** — broker address and credentials (§9).
- **Emaldo servers tab** — the Emaldo servers connection and the one switch
  for it and Grid rewards are together at the top of the **Emaldo servers**
  tab. Off by default: you can also tick/untick the plain **Connect to Emaldo's
  servers** checkbox under **Base information → Integrations → Emaldo cloud**
  (unticked means zero data is sent to Emaldo's servers). Press **Enable** to
  turn both on using the battery's own device token (from `/root/config.toml`)
  — no account login is needed or offered. Daily planning stays on your chosen
  planner (for example Pendulum, or **Phone** which emulates the phone app's
  default plan locally from Nordpool spot prices without any account login).
  **Disable** turns both off. The Grid rewards status and settings cards
  appear on the same tab while enabled.
- **Password** — change the admin password.

## 8. Updates & Logs tab (advanced)

![Updates & Logs tab](images/system.png)

Visible with the **Advanced** toggle on. Which role the box runs (driver =
this software owns the hardware; bridge is a developer-only research build
that is not part of release binaries), the raw configuration, and the **Events**
log — price fetches, plan changes, every
write to the hardware, and warnings all show up here. This is the first
place to look when something seems off.

The **Software update** card checks GitHub for a newer release when you
press **Check for update**. When one is available, **Show changes** opens
the changelog for every version between yours and the newest release.
Automatic checks at sign-in (with a dismissible banner) are off by default;
enable them under **Setup → Check for updates at sign-in**.

The Plan tab's **Diagnostics** card is likewise advanced: its *slave walk*
is a read-only scan of the RS-485 bus that probes each device address
("slave id") to see which inverters/meters answer — useful after rewiring
or when a device seems missing.

In a developer `--features bridge` build that runs the bridge role instead,
one extra tab appears: **Logs** (the raw log file of the vendor-facing bridge).

## 9. Home Assistant

With MQTT configured, the system announces itself to Home Assistant
automatically (HA discovery): sensors for SOC, battery/grid/load power,
temperatures, prices and plan state, plus controls for mode and the
charge/discharge/reserve limits. The **Work mode** select offers
`auto`, `quick`, `optimal`, `idle`, `charge` and `discharge` — i.e. the same
choices as the Plan tab, with Quick and Optimal being the two cost-optimizer
planners.

Everything is also available as raw MQTT topics under `emaldo/powercore/#` —
for example `emaldo/powercore/battery/soc_percent`, `…/plan/reason`, and
`…/battery/charge_blocked`. Useful for controllers:

- `emaldo/powercore/policy/mode` — **retained**, and one of `auto`, `quick`,
  `optimal`, `idle`, `charge`, `discharge`. Read it to tell when the box is
  planning for itself (quick/optimal) so an external controller can keep its
  hands off.
- `emaldo/powercore/policy/override_default` — what an empty schedule or a
  `0x80` quarter means in auto (`128` = idle, `101` = cover the house).
- Commands are accepted on `emaldo/powercore/cmd/<name>` (`set_mode`,
  `set_charge_limit`, `set_discharge_limit`, `set_reserve`, `set_grid_limit`,
  `set_override`, `set_override_default` for the schedule table — one-shot
  for 24 h by default, add `"repeat": true` to make it repeat daily). Each
  command is answered on `emaldo/powercore/resp/<name>`; include an `"id"`
  in the command and it is echoed in the reply so you can match request and
  answer. Whoever can publish to the broker can steer the battery, so lock
  the broker down with ACLs; if that is not possible, set
  `mqtt.command_token` (in the config file or via
  `lce config mqtt.command_token=…`) and add `"token": "<secret>"` to every
  command payload — commands without it are refused on the resp topic.
- A repeated `set_override` that only extends the deadline of the same table
  is applied in memory and does not rewrite the config file, so renewing a
  short one-shot table every few minutes is cheap.

## 10. Everyday questions

**The battery loses a few percent overnight even when idle.**
That is the ~170 W housekeeping draw of the power electronics — it exists
in the vendor firmware too. In optimize mode with sleep enabled (§3a) the
inverters are switched off in quiet hours and the draw drops to zero;
outside sleep slots the system decides per slot whether the battery pays
the draw or the grid pays it directly, whichever is cheaper, and at the
absolute-min floor the grid always pays it.

**The battery sat below the reserve — is something broken?**
The reserve only stops *discharging*. The housekeeping draw can still
pull the SOC down slowly; the absolute-min floor (§3) is the hard stop
that defends a minimum under all circumstances. Set it to the level you
want guaranteed.

**The battery refuses to charge (setpoints look fine, 0 W flows).**
After a battery power cycle the packs' charge switch (charge MOS) can be
left open. The system detects this and re-enables charging automatically
within about a minute — watch `battery/charge_blocked` (MQTT) or the
Events log. Details: [Charge path: the BAK charge MOS](../DRIVER_OPERATION.md).

**Where are the logs?**
The **Events** card on the Updates & Logs tab shows price fetches, plan changes,
writes to the hardware and warnings. On the box itself:
`/root/emaldo-local/driver-stderr.log`.

**I forgot the web password — how do I reset it?**
Over SSH on the battery (the reset needs shell access; there is
deliberately no way to do it from the web):

```
systemctl stop lce-driver
/root/emaldo-local/lce --config /root/emaldo-local/config.json --reset-web-password
systemctl start lce-driver
```

The stored password is cleared and the web app offers the first-run
setup screen again on the next visit, where you set a new one (min 10
characters). Stop the service first: a running driver holds the config
in memory and a later save would undo the reset. Your MQTT/prices/PV
settings survive — only the password is cleared.

**"no price data" in the reason line.**
Transient after a restart, or the price feed is unreachable; the last good
prices are cached and the feed retries automatically.

**Which cost-optimizer model should I pick — Quick or Optimal?**
Quick is the safe default and captures most of the savings. Optimal plans the
whole horizon for the lowest total bill and tends to do a little better on
volatile days, at the cost of a little more CPU. On the Plan tab, switch the
selector between the two to preview both plans on your own prices, run the
*backtest* to see which would have saved more on your recorded history, then
press **Apply policy** on the one you prefer.

**The DK grid tariff fetch says it is not allowed / does nothing.**
The Danish hourly grid tariff is only available for a Danish price area. Set
the area to `DK1` or `DK2` in *Setup → Prices* first. If you switch to a
non-Danish area the tariff is cleared automatically.

**Can the battery sell to the grid?**
Only if you turn it on: tick *Allow selling battery energy to the grid* on the
Plan tab (default off), and only if your contract pays for export. The
optimizer still respects the reserve and limits.

---

*Screenshots: the images under [`images/`](images/) are referenced from
this manual; the capture checklist lives in that folder's README.*
