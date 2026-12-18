# Screenshots for the user manual

The manual (`../README.md`) references the PNG files in this folder.
Captured at 1280×900 against the live driver role. To refresh one, log
into the web app, open the matching tab and capture the viewport with the
same file name.

| file | what it shows |
|---|---|
| `login.png` | The login screen (logged out state). |
| `overview.png` | Overview tab: realtime power-flow diagram + Battery/Power/Today cards. |
| `plan.png` | Plan tab: policy & control card, reason line, 48 h price chart with the plan bars. |
| `history.png` | History tab: the 48 h chart (SOC, grid, PV, load). |
| `schedule.png` | Schedule tab: the 96-slot day-schedule editor (driver role). |
| `settings.png` | Setup tab: MQTT, Prices, PV array, Battery / hardware (Reserve, Absolute min SOC, optimizer). |
| `system.png` | Updates & Logs tab: role, configuration, Events log. |

Tips for re-capturing:

- The bridge role adds the Logs tab; the manual describes the driver
  role, so shots are taken with the driver running.
- Best moments for `plan.png`/`history.png` are after a cheap night, when
  the chart shows real charge slots and a rising SOC.
- Keep files reasonably small (PNG, < 500 KB each) — they are served by
  GitHub Pages and rendered inline in the manual.
