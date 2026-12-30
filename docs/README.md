# Shared documentation

Reference material for the single `lce` binary in either role
([driver](../app/README.md) | [bridge](../app/BRIDGE.md)). Each document
states current facts; superseded claims are folded into the current
statement rather than kept as "correction" chains.

| doc | what it covers |
|---|---|
| [`REGISTERS.md`](REGISTERS.md) | Modbus register maps (HiSolar gauge + control blocks, INVT reference), CAN cabinet/BMS bus + BAK TLV, MCU Bmtp protocol + 0x1012 register bridge, MCU sysfs, bus/port map, RTU framing quirks |
| [`EV_PROTOCOL.md`](EV_PROTOCOL.md) | Serial protocol between the vendor app and the built-in EV charger: frames, checksum byte order, records, what is assumed, and the driver's switched-off client |
| [`DRIVER_OPERATION.md`](DRIVER_OPERATION.md) | Driver vs vendor stack ownership, takeover sequence, capability comparison, config layout, operational decisions/traps |
| [`PANEL_UC8276.md`](PANEL_UC8276.md) | E-ink panel: vendor fb driver internals, waveform LUTs, BUSY semantics, the userspace spidev backend |
| [`ISSUES.md`](ISSUES.md) | Only the not-yet-resolved problems |
| [`DECISIONS.md`](DECISIONS.md) | Architecture decisions: why the system is shaped as it is (one binary, two roles, …) |
| [`PLANNER_PLUGINS.md`](PLANNER_PLUGINS.md) | Proposal: pluggable prediction/planning models (contract crate + feature-gated Rust crates or HTTP sidecar), greedy fallback |
| [`GRID_REWARDS.md`](GRID_REWARDS.md) | Grid-rewards / FCR / mFRR operation modes: vendor wire & MCU surface, driver implementation & module layout, usage, safety invariants and live hardware validation |
| [`PROTOCOL.md`](PROTOCOL.md) | E2E / MSCT wire protocol over UDP :1050 (MSCT frames, AES keys, packet + payload formats, command codes, override/schedule encodings) |
| [`API.md`](API.md) | Vendor cloud REST API (RC4/APP_SECRET envelope, auth, stats) and the BMT E2E command catalogue |
| [`MQTT_CHANNEL.md`](MQTT_CHANNEL.md) | The vendor MQTT push channel: EMQX access tokens from `/bmt/access/auth`, broker discovery via the middle layer, `iot/<id>/down/cmd` semantics (FCR/mFRR dispatch), device-plane config |
| [`BMTPSDK_WIRE_FORMAT.md`](BMTPSDK_WIRE_FORMAT.md) | Vendor SDK wire format details |
| [`BLE-GATT.md`](BLE-GATT.md) | Vendor BLE GATT profile: service/characteristics, per-model UUIDs, command verbs |
| [`FINDINGS.md`](FINDINGS.md) | RE findings: module gm2 REST, OTA, the E2E roster gate, takeover path, diagchan |
| [`VENDOR-CONFIG.md`](VENDOR-CONFIG.md) | Vendor `config.toml` keys (the stock firmware's own settings) |
| [`VENDOR_PLANS.md`](VENDOR_PLANS.md) | Vendor plans: phone-visible plan vs. on-battery plan (and why phone never goes to battery); exact phone plan formula, throughput, price-only replica & caveats; verified local `lin` / `linscheduled` / `linpricetrack` / `buyadditioncond` on-battery algorithm, inputs, SoC codec and hardware execution |
| [`HISTORY_FORMAT.md`](HISTORY_FORMAT.md) | History storage (raw 5-min segments, daily roll-up, retention) and how to import an export from another system |
| [`EXTERNAL_AC_PLANNING.md`](EXTERNAL_AC_PLANNING.md) | Opt-in external AC solar (SunSpec/Huawei/Growatt over Modbus TCP, up to 8 inverters) in shared planner inputs: net/gross meter modes, safeguards, offline replay/import |
| [`EMALDO_STATE_GATE.md`](EMALDO_STATE_GATE.md) | How the stock app leaves `Unconfigured` (config identity + link-online gate), with the measured trail |
| [`EMULATOR_BENCH.md`](EMULATOR_BENCH.md) | Operating manual for the QEMU emulator bench (units, gates, log map, probes, traps) |
| [`ACCESS.md`](ACCESS.md) | SSH access to the module, persisting it, and isolating the vendor (cloud + remote tunnel), with safety/rollback |
| [`NETWORK_BOOT_FAULTS.md`](NETWORK_BOOT_FAULTS.md) | Boot-time networking fault modes and the safety rules that avoid them |
| [`FACTORY_RESET_RESTORE.md`](FACTORY_RESET_RESTORE.md) | What a vendor factory reset destroys and how to restore from backup |
| [`TAKEOVER_RUNBOOK.md`](TAKEOVER_RUNBOOK.md) | Recovering/re-homing a unit without the vendor (SSH, BLE, SDP, UMS paths) |
| [`takeover/`](takeover/README.md) | Plain-language takeover manual: USB method, ending with SSH access + our driver installed |
| [`RECOVERY_HARDWARE.md`](RECOVERY_HARDWARE.md) | Physical recovery: board, eMMC boot areas, imaging |
| [`RECOVERY_SERIAL.md`](RECOVERY_SERIAL.md) | Serial console (`ttymxc0`) parameters and wiring |

The U-Boot SDP/UMS starter (the rescue bootloader) is documented with its
sources in [`../sources/u-boot/README.md`](../sources/u-boot/README.md).

Approach-specific docs live with the approach:

- Driver: [`../app/README.md`](../app/README.md)
- Bridge: [`../app/BRIDGE.md`](../app/BRIDGE.md),
  [`../app/OPERATIONS.md`](../app/OPERATIONS.md)
- Emulator architecture + build: [`../emulator/README.md`](../emulator/README.md)

The emulator is shared tooling used by both approaches.
