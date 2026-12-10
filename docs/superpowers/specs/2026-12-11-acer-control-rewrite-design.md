# Acer Aspire A715-59G Control Suite (`v2-rust`) Design Specification

**Date:** 2026-12-11  
**Target OS:** Ubuntu Linux (GNOME Wayland, GTK 4.24 / libadwaita 1.10, systemd, StatusNotifierItem)  
**Toolchain:** Rust Workspace (`acer-core`, `acer-daemon`, `acer-cli`, `acer-tray`, `acer-gui`)

---

## 1. Architecture & Workspace Layout

A 5-crate Rust workspace on branch `v2-rust`, replacing the Python/Bash prototype with zero subprocess polling and single-writer EC serialization:

- `crates/acer-core`: Pure hardware, domain, validation, config, and IPC protocol library (`EcTransport`, `SysfsTransport`, `PowerController`, `FanController`, `KeyboardController`, `BatteryController`, `PeripheralController`, `AppConfig`, `IpcMessage`). Fully unit-tested with in-memory `MockEcTransport` and `MockSysfsTransport`.
- `crates/acer-daemon` (`acer-daemon`): Root systemd daemon owning `/sys/kernel/debug/ec/ec0/io`, `ec_sys write_support=1`, single `Mutex<Controller>`, atomic `/etc/acer-control/config.toml` writes, `logind` / `systemd-inhibit` clamshell lock, `--boot-init`, and persistent `/run/acer-control.sock` NDJSON server + 1.5s telemetry event push.
- `crates/acer-cli` (`acerctl`): Unified CLI over `/run/acer-control.sock` with `--dry-run`, `--json`, local XRAM diagnostics (`dump`/`scan`), and `install`/`uninstall`.
- `crates/acer-tray` (`acer-tray`): Native StatusNotifierItem (`ksni` + `zbus`) client subscribing to daemon telemetry events (~3–5 MB idle RAM), rendering a 64×64 badge icon with live CPU temp + profile accent ring.
- `crates/acer-gui` (`acer-gui`): Native `gtk4-rs` + `libadwaita` control center (exits completely on window close -> 0 MB idle RAM) using `--demo` or live socket telemetry.

---

## 2. 135W Power Brick Budget & Power Profiles

Because the OEM AC adapter is **135W max**, sustained CPU PL1 + dGPU power limit must respect the 135W thermal/electrical budget. **Full 75W dGPU draw is strictly restricted to `Entertainment` (`0x00`).**

| Profile | EC `0xD8` | CPU PL1 / PL2 | Default dGPU Target | dGPU Max Allowed | EC Fan Policy |
|---|---|---|---|---|---|
| **Power Saving** | `0x03` | `15W / 30W` | `D3cold` (`pm=0`, `control=auto`) | Disabled (`D3cold`) | `Auto Eco` (`0xD7=0x02`, `0xDC=0x1A`) |
| **Quiet** | `0x02` | `15W / 30W` | `25W` (`control=on`) | `35W` | `Silent-Auto` (`0xD7=0x80`, `0xDC=0x1A`) |
| **Entertainment** | `0x00` | `45W / 115W` | **`75W`** (`control=on`) | **`75W`** | `Auto` (`0xD7=0x02`, `0xDC=0x03`) |
| **Performance** | `0x01` | `60W / 115W` (`60W` max) | **`60W`** (`control=on`) | `60W` (`75W` forbidden) | `Perf-Auto` (`0xD7=0x08`, `0xDC=0x03`) |

Attempting to set `gpu_watts > 60` (such as `75W`) while `Performance` is active returns a validation error from `acer-core`.

---

## 3. EC Protocol Contract (Wiki & Hardware-Verified)

100% WMI-free. Every mailbox operation writes parameter bytes (`0xF9..0xFD`) **before** writing command `0xF8` (`FCMD`), then polls `0xF8 == 0x00`:

- **Power Profile (`0xD8`):** Read `0xF9=0x00, 0xF8=0xD8 -> 0xFA`. Write `EC[0xEB] |= 0x40` (`APRD=1`), then `0xF9=0x01, 0xFA=<0..3>, 0xF8=0xD8`. PECI `0xF0..0xF4` read-only (`watts = (word & 0x7FFF) / 8.0`).
- **Fan (`0xD7`, `0xD9`, `0xE7`, XRAM `0x038C..0x03A7`):** Temps `0x07,0x08,0x0A,0x0B`, duties `0xCE,0xCF`, BE16 tach `0xD0..0xD1`/`0xD2..0xD3` (`RPM = round(2156250 / raw)` if `raw > 0`). Custom curve writes 2-byte words via `0xB2` (`0xFB=0x01, 0xFC=b0, 0xFD=b1, 0xF8=0xB2`) with slope `round((d_next - d_cur) * 408 / (t_next - t_cur))`. Curve editing & manual fan modes lock when active profile is `Quiet` or `PowerSaving`.
- **Keyboard `KBType=6` (`0xCA`, `0xD4`):** Brightness `0xCA` sub `0x06` (`0xF9=0x06, 0xFA=level`); Static RGB `0xCA` sub `0x03` in hardware BRG register order (`0xF9=0x03, 0xFA=B, 0xFB=R, 0xFC=G, 0xFD=0x00, 0xF8=0xCA`, with `cc_scale` clamping `(0,254,129)`/`(0,255,127)` -> `B=70` then halving RGB); Breath `0xCA` sub `0x0F`; Idle timeout `0xD4` (`0xF9=0xFF|0x00, 0xFA=hi, 0xFB=lo`).
- **Battery & FlexiCharger (`0x10`, `0x38..0x39`, `0x94..0x95`, `0xCB`, XRAM `0x06D0..0x06D2`):** Write `0xCB` (`0xF9=stop%, 0xFA=start%, 0xFB=0x02|0x00`), live readback via `0xB1` at `0x06D0..0x06D2`.
- **Peripherals (`0xB8`, `0x03`, `0xDB`, `0xE2`, `0xEC`):** Query `0xB8` (`0xF9=0xA1 -> 0xF9` bit0/bit4) **only** on startup, manual refresh, or peripheral write — never on 1.5s telemetry ticks.
- **D3cold Guard:** Always check `/sys/bus/pci/devices/0000:01:00.0/power/runtime_status != "suspended"` before invoking `nvidia-smi`.

---

## 4. Minimal-Text Native GTK4 + libadwaita UI (`impeccable` Operate Mode)

- **Zero verbose prose:** 1–3 word labels, compact numeric `tabular-nums` badges (`45W • 75W`, `60W • 60W`, `15W • 25W`, `D3cold`), icon-led controls, inline status pills (`Locked`, `EC Live`, `Mock`).
- **Smoked-Glass Dark Canvas:** `#0D1016` canvas, `rgba(24, 29, 38, 0.72)` translucent surfaces with 1px `rgba(255, 255, 255, 0.08)` borders, profile semantic accents, and 150–220ms `AdwSpringAnimation` / `AdwTimedAnimation` transitions.
- **5 Compact Views:** Power (`4` cards + live PL/GPU bars), Fans (live temp/RPM bars, `Auto`/`Max`/`Custom`/`Reset`, offset slider, interactive 4-node curve canvas), Keyboard (swatch grid, color picker, CC Scale/Breath pills, brightness bar, timeout), Battery (% / cycles / AC badge + Start/Stop dual sliders + presets), System (7 compact switch rows + daemon badge).
