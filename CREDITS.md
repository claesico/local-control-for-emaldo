# Credits & acknowledgements

This project builds on the work of others. Where we reference, port or
re-use their designs, findings or protocols, they are credited here — one
entry per person. If you maintain one of these projects and would like a
different description or link, or if we have inadvertently used your work
without credit, please open an issue. The goal is one working,
openly-documented path for Emaldo owners before the vendor cloud
disappears.

- **[Johannes Wilm](https://github.com/johanneswilm)** — the initiative: how
  to gain access to the device, the initial app built from scratch, the
  takeover instructions, and this repository's one-binary, two-roles
  architecture (driver + bridge). His
  [ha-emaldo-local](https://github.com/johanneswilm/ha-emaldo-local) was the
  local cutover of the Emaldo integration for the post-cloud case, and its
  takeover findings (E2E relay, hosts pinning, OTA contract) inform the
  bridge and the docs.

- **[Martin Lykke Olesen](https://github.com/martinlykkeolesen)** — the
  planners. He collected a year of data from his own install and turned it
  into a long backtest; the DP and greedy fixes, the follow-the-house and
  PV-routing behaviour, house-sized discharges, the load margin, the hourly
  tariff handling with the DK grid-tariff fetch, and the pluggable-planner
  contract (`lce-planner-api`) came out of that. He also contributed the
  Settings rework with the full-screen setup guide, the grid-company pick
  list (DK/SE/FI), the manual schedule and one-shot overrides that planners
  plan around, the self-learning solar correction, the opt-in "Saved today"
  card, the plugin planners in the Mode list with a configurable
  recommendation, the live EV-charger switch, and the Overview flow-frame
  fixes.

- **[Pekka Ylenius](https://github.com/pylenius)** — the emulator's
  batteries, inverters, cloud stage, commands, house model and MQTT grid
  services; the re-probe of inverter ports that were silent when the bus
  was attached; the load forecast following the outdoor temperature; the
  Home Assistant discovery fixes with per-inverter entities; the per-phase
  split of the battery setpoint; and the quarter-hour grid slots with the
  opt-in end-at-zero balancing. He also maintains
  [ha-emaldo](https://github.com/pylenius/ha-emaldo), the Home Assistant
  integration for the Emaldo Power Core whose entity surface and
  reverse-engineering informed this project from the start. Most recently:
  the plan chart's dashed battery line drawn from the DP planner's own
  end-of-slot levels (with a round-trip-loss fallback for the other
  planners), the 24-hour chart zoom with full-height idle and self-use
  bands, and the optional Finnish price forecast (`prices.forecast`, off
  by default) built on the open
  [nordpool-predict-fi](https://github.com/vividfog/nordpool-predict-fi)
  model, which halves the hourly estimate error for unpublished quarters
  in his measurements.

- **[Claes Hellenäs](https://github.com/claesico)** — a batch of safety and
  correctness hardening across the stack: the verified-zero inverter check
  that must pass on every configured port before a non-zero setpoint is
  admitted at startup, after Sleep or on reattachment; the fuse charge
  ramp that restarts gradually after a charge-MOS veto instead of jumping
  back to the pre-interruption level; envelope validation of framed BAK
  battery reports (length, checksum, terminator, sane SOC) before they
  become telemetry on either CAN path; hundredths-of-a-percent precision
  when aggregating the battery bank's SOC; tracking of silent battery
  seats through empty polls with recovery announced only on real evidence;
  the read-only enforcement `probe mcu-reset` was missing; SunSpec
  register-map walking by declared model length so external PV readers
  stay inside each model on devices like the SMA Tripower; validation of
  delivery area, date and market currency before a cached price day is
  reused; and DST/clock-change awareness in the price refresher while it
  is running.

- **[Hannes Westman](https://github.com/klaparp/local-control-for-emaldo)** —
  a long series of ports from his fork. Most of the web UI's later shape:
  user accounts with admin/viewer roles, the Hardware and Batteries tabs,
  the Plan tab's recorded-history graph (click-to-read, drag-to-pan, prices
  in SEK via Nord Pool's own rate), the theme system, the grouped
  navigation with flow-node detail popups, live power figures on the
  sign-in page, and the on-page branding. The safety and charger work: the
  main fuse guard (`fuse.rs`), the hard safety limits, the
  reserve-recharge hysteresis, the timed emergency charge, and the external
  car charger over OCPP 1.6J (the `ocpp` charge point server, including the
  car's own per-phase current on the card and the overload pause with stall
  recovery). The planners: "Simple" (`simple.rs`) and his forecaster-based
  **`simple_forecast`** — in our UI the **Patient** planner (`patient`,
  built on the same `simple.rs`); it holds a sale back while a higher price
  comes later and never sleeps an inverter through a dear slot. Keep that
  name mapping in mind when pulling his future updates for it. Also the
  external inverter reader (`extpv.rs`, Growatt and SunSpec/SolarEdge over
  read-only Modbus TCP), the CPU-load reductions (changed-values-only MQTT
  publishes, TLS session tickets), the in-app software update with
  rollback, and the full-state MQTT snapshot once a minute with
  auto-generated diagnostic entities. His install reports drove the SSH
  watchdog (`net-helper.service`) and the MQTT credential fields in the
  web UI. Also from his fork: `mqtt.overrides` — Home Assistant topics
  that steer individual config fields, with the web-vs-topic
  "latest change wins" semantics and the refuse-list for sensitive
  sections — and the persistent 96-hour event log with its viewer, the
  `.local` mDNS name, the standard web ports (443/80) and the web
  certificate that follows the device name.


- **[Joel Agrell](https://github.com/joelagrell)** — EV charging. His fork's
  built-in EV-charger driver revealed that the gun board is powered from the
  inverter's **AC output stage** (`0x0FD3 = 1` on wake) — the missing piece
  that made the gun answer. We also ported his 2 s meter poll with the
  smoothed net average and the reusable `SignalFilter`, and took the
  Open-Meteo azimuth fix from him; his IEC-61851-aware regulator design is
  the reference for the further hardening of ours. From his newer work: the
  web's dotted-patch config saves (a stale open page can no longer revert
  edits made elsewhere), the `ev_max_current_a` cap applied on every
  current path, not just the auto modes' start decision, the per-phase
  fuse guard — the phase split as "cover your own phase" with per-phase
  charge caps and a reservation that holds back only the car's unmet
  current while it ramps — and the rebuilt house-following loop
  (sample-and-hold with per-inverter-count tuning and a plant model,
  3–16 W rms grid error after load steps where the previous loop drifted
  hundreds of watts). Also the sleep-quality items still applicable here:
  the anti-pendling cooldown between sleep/wake toggles and the
  Today-card kWh breakdown (house, grid, battery, solar) on our history
  roll-up model.

- **[wertigpar](https://github.com/wertigpar)** — the
  [ha-battery-optimizer](https://github.com/wertigpar/ha-battery-optimizer)
  (96-slot price + PV planning pushed as a rolling override window) whose
  schedule model, price/PV strategy and actual-vs-forecast scaling informed
  our on-box planner and the Plan chart; and the reverse-engineering
  documentation of the vendor's BLE GATT profile, config keys and the INVT
  register map.

## References

- The Emaldo E2E / REST reverse-engineering efforts of the wider community —
  the Python API/CLI and E2E client reflected in `emaldo_re/` — first
  documented the vendor protocol; our `docs/PROTOCOL.md` and `docs/API.md`
  extend that work rather than replace it.
- The CAN "DIN" cabinet/battery wire format and the BAK battery frames used
  by `can.rs` / `can_poll.rs` and the emulator fakes were reconstructed from
  captures and vendor-binary analysis in this project's own
  reverse-engineering effort.
