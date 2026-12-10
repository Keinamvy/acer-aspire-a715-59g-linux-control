use std::fmt::Write as _;

use serde::Serialize;

use acer_core::battery::BatteryStatus;
use acer_core::fan::{raw_duty_to_pct, FanCurve};
use acer_core::ipc::{FullStatus, IpcRequest};
use acer_core::keyboard::{KeyboardState, RgbColor, RGB_PRESETS};
use acer_core::peripherals::PeripheralState;
use acer_core::sysfs::MockSysfs;

#[derive(Debug, Serialize)]
pub struct EcWriteEntry {
    pub offset: String,
    pub value: String,
}

#[derive(Debug, Serialize)]
pub struct SysfsWriteEntry {
    pub path: String,
    pub value: String,
}

#[derive(Debug, Serialize)]
pub struct CommandOutput {
    pub ok: bool,
    pub dry_run: bool,
    pub command: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<IpcRequest>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ec_writes: Vec<EcWriteEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sysfs_writes: Vec<SysfsWriteEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct XramDumpOutput {
    pub dry_run: bool,
    pub mode_note: String,
    pub ec_ram: Vec<u8>,
    pub xram_0300: Vec<u8>,
}

#[derive(Debug, Serialize)]
pub struct CurveHit {
    pub addr: String,
    pub temps: [u8; 4],
    pub raw_duties: [u8; 4],
    pub pct_duties: [u8; 4],
}

#[derive(Debug, Serialize)]
pub struct XramScanOutput {
    pub dry_run: bool,
    pub start: String,
    pub start_u16: u16,
    pub len: u16,
    pub bytes: Vec<u8>,
    pub curve_hits: Vec<CurveHit>,
}

pub fn format_ec_writes(log: &[(u8, u8)]) -> Vec<EcWriteEntry> {
    log.iter()
        .map(|&(off, val)| EcWriteEntry {
            offset: format!("0x{off:02X}"),
            value: format!("0x{val:02X}"),
        })
        .collect()
}

pub fn format_sysfs_writes(sysfs: &MockSysfs) -> Vec<SysfsWriteEntry> {
    sysfs
        .write_log
        .iter()
        .map(|(p, v)| SysfsWriteEntry {
            path: p.display().to_string(),
            value: v.clone(),
        })
        .collect()
}

pub fn print_command_output(out: &CommandOutput, json: bool) -> Result<(), serde_json::Error> {
    if json {
        println!("{}", serde_json::to_string_pretty(out)?);
        return Ok(());
    }
    let prefix = if out.dry_run { "[dry-run] " } else { "" };
    println!("{prefix}{}: {}", out.command, out.detail);
    if !out.ec_writes.is_empty() {
        let chain: Vec<String> = out
            .ec_writes
            .iter()
            .map(|w| format!("EC[{}]={}", w.offset, w.value))
            .collect();
        println!("{prefix}EC writes  : {}", chain.join(", "));
    }
    for w in &out.sysfs_writes {
        println!("{prefix}sysfs write: {} <- {}", w.path, w.value);
    }
    for note in &out.notes {
        println!("{prefix}note       : {note}");
    }
    Ok(())
}

pub fn format_full_status(status: &FullStatus, include_peripherals: bool, dry_run: bool) -> String {
    let mut out = String::new();
    let t = &status.telemetry;
    let p = &t.power;
    let f = &t.fan;

    let mode_tag = if dry_run {
        "DRY-RUN (Mock EC/Sysfs)"
    } else if t.mock_mode {
        "Mock Daemon"
    } else {
        "Live EC"
    };

    let _ = writeln!(out, "=== Acer Aspire A715-59G Status [{mode_tag}] ===");

    // Power / PECI / RAPL / GPU
    let _ = writeln!(out, "\n[Power / PECI / RAPL / GPU]");
    let profile_str = p
        .profile
        .map(|pr| pr.label().to_string())
        .unwrap_or_else(|| format!("Unknown(0x{:02X})", p.profile_raw));
    let _ = writeln!(
        out,
        "  {:<16}: {} (0x{:02X}) | boot_apply={}",
        "Profile",
        profile_str,
        p.profile_raw,
        on_off(t.apply_on_boot)
    );
    let _ = writeln!(
        out,
        "  {:<16}: PL1={:.1}W ({}) | PL2={:.1}W ({}) | TAUT={}",
        "PECI (0xF0..F4)",
        p.peci.pl1_watts,
        if p.peci.pl1_enabled { "en" } else { "dis" },
        p.peci.pl2_watts,
        if p.peci.pl2_enabled { "en" } else { "dis" },
        p.peci.taut
    );
    let _ = writeln!(
        out,
        "  {:<16}: MSR={}/{} | MMIO={}/{}",
        "RAPL (PL1/PL2)",
        fmt_opt_watts(p.rapl.msr_pl1_watts),
        fmt_opt_watts(p.rapl.msr_pl2_watts),
        fmt_opt_watts(p.rapl.mmio_pl1_watts),
        fmt_opt_watts(p.rapl.mmio_pl2_watts),
    );
    let gpu_line = if !p.gpu.present {
        "absent".to_string()
    } else {
        format!(
            "state={} control={} limit={} max={} draw={} temp={}",
            p.gpu.runtime_status,
            p.gpu.power_control,
            fmt_opt_watts(p.gpu.limit_watts),
            fmt_opt_watts(p.gpu.max_watts),
            fmt_opt_watts(p.gpu.draw_watts),
            p.gpu
                .temp_c
                .map(|c| format!("{c}C"))
                .unwrap_or_else(|| "n/a".into())
        )
    };
    let _ = writeln!(out, "  {:<16}: {gpu_line}", "dGPU (01:00.0)");

    // Fans / Temps / RPM / Curves
    let _ = writeln!(out, "\n[Fans / Temps / RPM / Curves]");
    let _ = writeln!(
        out,
        "  {:<16}: CPU={}C  GPU={}C  VR={}C  AC1={}C",
        "Temperatures", f.cpu_temp_c, f.gpu_temp_c, f.vr_temp_c, f.ac1_temp_c
    );
    let _ = writeln!(
        out,
        "  {:<16}: {} RPM ({}% / raw 0x{:02X})",
        "CPU Fan", f.cpu_rpm, f.cpu_duty_pct, f.cpu_duty_raw
    );
    let _ = writeln!(
        out,
        "  {:<16}: {} RPM ({}% / raw 0x{:02X})",
        "GPU Fan", f.gpu_rpm, f.gpu_duty_pct, f.gpu_duty_raw
    );
    let _ = writeln!(
        out,
        "  {:<16}: {} (0x{:02X}) | offset={}% (0x{:02X}) | policy=0x{:02X} airp=0x{:02X} | locked={}",
        "Fan Mode",
        f.mode.label(),
        f.mode_raw,
        f.fan_offset_pct,
        f.fan_offset_raw,
        f.ec_policy,
        f.ec_airp,
        yes_no(f.locked_by_profile)
    );
    let _ = writeln!(out, "  {:<16}: {}", "CPU Curve", format_curve(&f.cpu_curve));
    let _ = writeln!(out, "  {:<16}: {}", "GPU Curve", format_curve(&f.gpu_curve));

    // Battery / FlexiCharger
    let _ = writeln!(out, "\n[Battery / FlexiCharger]");
    out.push_str(&format_battery_lines(&t.battery));

    // Keyboard
    let _ = writeln!(out, "\n[Keyboard (KBType=6)]");
    out.push_str(&format_keyboard_lines(&t.keyboard));

    // Peripherals
    let _ = writeln!(out, "\n[Peripherals]");
    if include_peripherals {
        out.push_str(&format_peripheral_lines(&status.peripherals));
    } else {
        let _ = writeln!(
            out,
            "  {:<16}: {} (pass --all to query EC 0xB8 peripherals)",
            "Clamshell",
            on_off(t.clamshell_mode)
        );
    }

    out.trim_end().to_string()
}

pub fn format_battery_lines(b: &BatteryStatus) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "  {:<16}: AC={} | BAT0={} | EC={}% | cycles={}",
        "Power Supply",
        if b.ac_online { "online" } else { "offline" },
        if b.bat_present { "present" } else { "absent" },
        b.ec_remaining_pct,
        b.cycles
    );
    let _ = writeln!(
        out,
        "  {:<16}: status={} | capacity={}",
        "Sysfs BAT0",
        b.sysfs_status.as_deref().unwrap_or("n/a"),
        b.sysfs_capacity_pct
            .map(|c| format!("{c}%"))
            .unwrap_or_else(|| "n/a".into())
    );
    let flex_str = match &b.flexicharger {
        Some(f) if f.enabled => format!(
            "enabled (start={}%, stop={}%, raw=0x{:02X})",
            f.start_pct, f.stop_pct, f.raw_flag
        ),
        Some(f) => format!(
            "disabled / 100% full (start={}%, stop={}%, raw=0x{:02X})",
            f.start_pct, f.stop_pct, f.raw_flag
        ),
        None => "n/a (non-live EC)".into(),
    };
    let _ = writeln!(out, "  {:<16}: {flex_str}", "FlexiCharger");
    out
}

pub fn format_keyboard_lines(k: &KeyboardState) -> String {
    let mut out = String::new();
    let preset = preset_name(k.color)
        .map(|n| format!(" ({n})"))
        .unwrap_or_default();
    let effect_str = k.effect.cli_name();
    let timeout_str = if k.timeout_secs == 0 {
        "off (disabled)".into()
    } else {
        format!("{}s", k.timeout_secs)
    };
    let _ = writeln!(
        out,
        "  {:<16}: {}/255 ({}%)",
        "Brightness",
        k.brightness,
        raw_duty_to_pct(k.brightness)
    );
    let _ = writeln!(
        out,
        "  {:<16}: rgb({}, {}, {}){} | cc_scale={} | effect={} ({})",
        "RGB Lighting",
        k.color.r,
        k.color.g,
        k.color.b,
        preset,
        on_off(k.cc_scale),
        effect_str,
        k.effect_speed.cli_name()
    );
    let _ = writeln!(out, "  {:<16}: {timeout_str}", "Idle Timeout");
    out
}

pub fn format_peripheral_lines(p: &PeripheralState) -> String {
    let mut out = String::new();
    let inh = match p.touchpad_inhibited {
        Some(v) => format!(" (sysfs inhibited={})", yes_no(v)),
        None => String::new(),
    };
    let _ = writeln!(out, "  {:<16}: {}", "Webcam", on_off(p.webcam));
    let _ = writeln!(out, "  {:<16}: {}{inh}", "Touchpad", on_off(p.touchpad));
    let _ = writeln!(
        out,
        "  {:<16}: {} | wake_on_lid={} | clamshell={}",
        "Lid",
        if p.lid_open { "open" } else { "closed" },
        on_off(p.wake_on_lid),
        on_off(p.clamshell_mode)
    );
    let _ = writeln!(
        out,
        "  {:<16}: win_lock={} | fn_swap={} | fn_lock={}",
        "Key Locks",
        on_off(p.win_lock),
        on_off(p.fn_swap),
        on_off(p.fn_lock)
    );
    out
}

pub fn format_curve(c: &FanCurve) -> String {
    let pts: Vec<String> = c
        .nodes
        .iter()
        .map(|n| format!("{}C:{}%", n.temp_c, n.duty_pct))
        .collect();
    let slopes = c
        .slopes_be16()
        .map(|s| format!(" slopes=[0x{:04X},0x{:04X},0x{:04X}]", s[0], s[1], s[2]))
        .unwrap_or_default();
    format!("[{}]{slopes}", pts.join(" -> "))
}

pub fn format_hex_dump(base: u16, bytes: &[u8]) -> String {
    let mut out = String::new();
    for (row_idx, chunk) in bytes.chunks(16).enumerate() {
        let addr = (base as usize) + row_idx * 16;
        let _ = write!(out, "  {addr:04X}: ");
        for i in 0..16 {
            if let Some(b) = chunk.get(i) {
                let _ = write!(out, "{b:02X} ");
            } else {
                out.push_str("   ");
            }
        }
        out.push('|');
        for &b in chunk {
            if (0x20..=0x7E).contains(&b) {
                out.push(b as char);
            } else {
                out.push('.');
            }
        }
        for _ in chunk.len()..16 {
            out.push(' ');
        }
        out.push_str("|\n");
    }
    out
}

pub fn find_curve_hits(start: u16, bytes: &[u8]) -> Vec<CurveHit> {
    let mut hits = Vec::new();
    if bytes.len() < 8 {
        return hits;
    }
    for i in 0..=bytes.len() - 8 {
        let [t1, t2, t3, t4, d1, d2, d3, d4] = [
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ];
        if t1 >= 30 && t1 < t2 && t2 < t3 && t3 < t4 && t4 <= 100 && d1 <= d2 && d2 <= d3 && d3 <= d4 && d4 > 0 {
            hits.push(CurveHit {
                addr: format!("0x{:04X}", start as usize + i),
                temps: [t1, t2, t3, t4],
                raw_duties: [d1, d2, d3, d4],
                pct_duties: [
                    raw_duty_to_pct(d1),
                    raw_duty_to_pct(d2),
                    raw_duty_to_pct(d3),
                    raw_duty_to_pct(d4),
                ],
            });
        }
    }
    hits
}

pub fn preset_name(color: RgbColor) -> Option<&'static str> {
    RGB_PRESETS
        .iter()
        .find(|(_, c)| *c == color)
        .map(|(name, _)| *name)
}

fn fmt_opt_watts(w: Option<f32>) -> String {
    w.map(|v| format!("{v:.1}W")).unwrap_or_else(|| "n/a".into())
}

fn on_off(v: bool) -> &'static str {
    if v {
        "on"
    } else {
        "off"
    }
}

fn yes_no(v: bool) -> &'static str {
    if v {
        "yes"
    } else {
        "no"
    }
}
