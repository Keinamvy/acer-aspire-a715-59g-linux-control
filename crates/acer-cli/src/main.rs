mod format;
mod install;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};

use acer_core::battery::validate_flexicharger;
use acer_core::config::AppConfig;
use acer_core::ec::MockEcTransport;
use acer_core::error::{AcerError, Result};
use acer_core::fan::{scan_xram, FanCurve, FanMode};
use acer_core::ipc::{FullStatus, IpcRequest, IpcResponse, PeripheralTarget, SyncIpcClient, DEFAULT_SOCKET_PATH};
use acer_core::keyboard::{
    parse_brightness_arg, validate_timeout, EffectSpeed, KeyboardEffect, RgbColor, RGB_PRESETS,
};
use acer_core::power::{ApplyPowerOptions, PowerProfile};
use acer_core::sysfs::MockSysfs;
use acer_core::AcerController;

use format::{
    find_curve_hits, format_battery_lines, format_ec_writes, format_full_status, format_hex_dump,
    format_keyboard_lines, format_peripheral_lines, format_sysfs_writes, preset_name,
    print_command_output, CommandOutput, XramDumpOutput, XramScanOutput,
};
use install::{
    build_install_plan, build_uninstall_plan, execute_install, execute_uninstall,
    resolve_binary_source_dir,
};

#[derive(Debug, Parser)]
#[command(
    name = "acerctl",
    version,
    about = "Acer Aspire A715-59G Linux Control CLI"
)]
pub struct Cli {
    /// UNIX domain socket path for acer-daemon IPC
    #[arg(long, global = true, default_value = DEFAULT_SOCKET_PATH, value_name = "PATH")]
    pub socket: PathBuf,

    /// Emit structured JSON output
    #[arg(long, global = true)]
    pub json: bool,

    /// Validate and simulate locally via MockEcTransport + MockSysfs without daemon or hardware writes
    #[arg(long, global = true)]
    pub dry_run: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Display hardware, power, thermal, battery, keyboard, and peripheral telemetry
    Status {
        /// Include live EC 0xB8 peripheral query (webcam, touchpad, lid, key locks)
        #[arg(long)]
        all: bool,
    },

    /// Set power profile and CPU RAPL / dGPU power limits (enforces 135W AC brick budget)
    Power(PowerArgs),

    /// Control fan mode, fan offset, custom 4-node curves, or factory curve reset
    Fan {
        #[command(subcommand)]
        action: FanCommand,
    },

    /// Control KBType=6 keyboard RGB lighting, breathing effect, or idle sleep timeout
    Rgb(RgbArgs),

    /// Set or inspect keyboard backlight brightness (off|low|med|high|max|full|0..255|status)
    Brightness {
        /// Preset (off, low, med, high, max, full), raw byte (0..255), or 'status'
        #[arg(value_name = "LEVEL_OR_STATUS")]
        level: String,
    },

    /// Inspect battery telemetry or configure FlexiCharger charge thresholds
    Battery {
        #[command(subcommand)]
        action: BatteryCommand,
    },

    /// Inspect or toggle webcam, touchpad, lid wake/close behavior, and key locks
    Peripherals {
        #[command(subcommand)]
        action: PeripheralsCommand,
    },

    /// Read-only EC RAM & XRAM hex dump / range scan diagnostics
    Xram {
        #[command(subcommand)]
        action: XramCommand,
    },

    /// Install release binaries, systemd units, and desktop launcher
    Install,

    /// Uninstall binaries, systemd units, and desktop launcher
    Uninstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PowerProfileArg {
    #[value(alias = "balanced", alias = "ent")]
    Entertainment,
    #[value(alias = "perf")]
    Performance,
    #[value(alias = "silent")]
    Quiet,
    #[value(
        name = "powersaving",
        alias = "power-saving",
        alias = "power_saving",
        alias = "saving",
        alias = "eco",
        alias = "saver"
    )]
    PowerSaving,
}

impl From<PowerProfileArg> for PowerProfile {
    fn from(arg: PowerProfileArg) -> Self {
        match arg {
            PowerProfileArg::Entertainment => PowerProfile::Entertainment,
            PowerProfileArg::Performance => PowerProfile::Performance,
            PowerProfileArg::Quiet => PowerProfile::Quiet,
            PowerProfileArg::PowerSaving => PowerProfile::PowerSaving,
        }
    }
}

#[derive(Debug, Args)]
pub struct PowerArgs {
    /// Power profile preset
    #[arg(value_enum)]
    pub profile: PowerProfileArg,

    /// dGPU power limit in watts (75W is strictly restricted to Entertainment mode)
    #[arg(long, value_name = "W")]
    pub gpu_watts: Option<u32>,

    /// CPU PL1 sustained limit in watts (1..=250)
    #[arg(long, value_name = "W")]
    pub pl1: Option<u32>,

    /// CPU PL2 boost limit in watts (1..=250)
    #[arg(long, value_name = "W")]
    pub pl2: Option<u32>,

    /// Skip syncing Intel RAPL MSR/MMIO sysfs power limits
    #[arg(long)]
    pub no_rapl: bool,

    /// Skip syncing OS power-profiles-daemon (powerprofilesctl)
    #[arg(long)]
    pub no_os: bool,
}

#[derive(Debug, Subcommand)]
pub enum FanCommand {
    /// Set EC automatic fan control (0xD7=0x02)
    Auto,
    /// Set maximum fan speed (0xD7=0x10)
    #[command(alias = "full")]
    Max,
    /// Switch to custom fan mode, or program 4-node CPU/GPU curves
    #[command(alias = "curve")]
    Custom {
        /// Optional: 4 args (T2 D2 T3 D3 for CPU & GPU) or 8 args (CPU T2 D2 T3 D3 + GPU GT2 GD2 GT3 GD3)
        #[arg(value_name = "VAL")]
        args: Vec<u8>,
    },
    /// Set EC fan speed offset percentage (0..100) at 0xE7
    Offset {
        /// Fan offset percentage (0..=100)
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        pct: u8,
    },
    /// Reset EC fan curve tables to BIOS defaults (0xD9)
    Reset,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct RgbArgs {
    #[command(subcommand)]
    pub command: Option<RgbCommand>,

    /// Preset name (cyan, red, ...) or raw R G B bytes (0..=255)
    #[arg(value_name = "PRESET_OR_RGB", num_args = 1..=3)]
    pub values: Vec<String>,

    /// Apply Control Center KBType=6 channel halving (R/2, G/2, B/2)
    #[arg(long)]
    pub cc_scale: bool,
}

#[derive(Debug, Subcommand)]
pub enum RgbCommand {
    /// Show current keyboard RGB lighting status
    Status,
    /// Set static RGB color by preset name or R G B bytes
    Color {
        /// Preset name or raw R G B bytes (0..=255)
        #[arg(required = true, num_args = 1..=3, value_name = "PRESET_OR_RGB")]
        values: Vec<String>,

        /// Apply Control Center KBType=6 channel halving (R/2, G/2, B/2)
        #[arg(long)]
        cc_scale: bool,
    },
    /// Enable 15-color breathing effect (KBType=6, 0xCA sub 0x0F)
    Breath,
    /// Select keyboard animation/effect (static, breath, pulse, cycle, thermal)
    Effect {
        /// Effect name (static, breath, pulse, cycle, thermal)
        effect: String,

        /// Animation speed (slow, medium, fast) for Pulse/Cycle
        #[arg(long)]
        speed: Option<String>,
    },
    /// Set keyboard animation speed (slow, medium, fast)
    Speed {
        /// Speed preset (slow, medium/normal, fast)
        speed: String,
    },
    /// Set keyboard backlight idle timeout (<5..65535|off|0>)
    Timeout {
        /// Timeout in seconds (5..=65535), or 'off'/'0' to disable
        #[arg(value_name = "5..65535|off|0")]
        value: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum BatteryCommand {
    /// Show battery & FlexiCharger status
    Status,
    /// Enable FlexiCharger (defaults to 60% start / 80% stop, or specify <START> <STOP>)
    Enable {
        start: Option<u8>,
        stop: Option<u8>,
    },
    /// Set custom FlexiCharger start/stop percentage thresholds (20 <= start < stop <= 100)
    Limit {
        start: u8,
        stop: u8,
    },
    /// Disable FlexiCharger and allow 100% full charge
    #[command(alias = "disable")]
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ToggleState {
    #[value(alias = "true", alias = "1", alias = "enable", alias = "enabled")]
    On,
    #[value(alias = "false", alias = "0", alias = "disable", alias = "disabled")]
    Off,
}

impl ToggleState {
    fn as_bool(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LidCloseMode {
    Suspend,
    Ignore,
}

#[derive(Debug, Subcommand)]
pub enum PeripheralsCommand {
    /// Query all peripheral states (EC 0xB8 + static EC + sysfs)
    Status,
    /// Enable or disable integrated webcam
    Webcam {
        #[arg(value_enum)]
        state: ToggleState,
    },
    /// Enable or disable ELAN touchpad
    Touchpad {
        #[arg(value_enum)]
        state: ToggleState,
    },
    /// Enable or disable wake-on-lid
    LidWake {
        #[arg(value_enum)]
        state: ToggleState,
    },
    /// Set lid-close behavior ('suspend' or 'ignore' for clamshell mode)
    LidClose {
        #[arg(value_enum)]
        mode: LidCloseMode,
    },
    /// Enable or disable Windows-key lock
    WinLock {
        #[arg(value_enum)]
        state: ToggleState,
    },
    /// Enable or disable Fn/Win key swap
    FnSwap {
        #[arg(value_enum)]
        state: ToggleState,
    },
    /// Enable or disable Fn-Lock
    FnLock {
        #[arg(value_enum)]
        state: ToggleState,
    },
}

#[derive(Debug, Subcommand)]
pub enum XramCommand {
    /// Dump EC RAM (0x00..0xFF) and XRAM (0x0300..0x03CF)
    Dump,
    /// Scan an arbitrary XRAM byte range via ECMD 0xB1
    Scan {
        /// Hexadecimal start address (e.g. 0x038C or 038C)
        #[arg(value_name = "HEX_START")]
        start: String,
        /// Hexadecimal byte count (e.g. 0x1C or 1C)
        #[arg(value_name = "HEX_LEN")]
        len: String,
    },
}

#[derive(Debug, Clone)]
pub enum CliAction {
    Status { include_peripherals: bool },
    RgbStatus,
    BrightnessStatus,
    BatteryStatus,
    PeripheralsStatus,
    Ipc {
        request: IpcRequest,
        command_name: String,
        summary: String,
    },
    XramDump,
    XramScan { start: u16, len: u16 },
    Install,
    Uninstall,
}

pub fn validate_power_options(profile: PowerProfile, opts: &ApplyPowerOptions) -> Result<()> {
    let (oem_pl1, oem_pl2) = profile.oem_cpu_watts();
    let pl1_w = profile.validate_cpu_pl1_watts(opts.pl1_override.unwrap_or(oem_pl1))?;
    let pl2_w = opts.pl2_override.unwrap_or(oem_pl2);
    if !(1..=250).contains(&pl2_w) {
        return Err(AcerError::Validation(format!(
            "PL2 watts must be within 1..=250W (got {pl2_w}W)"
        )));
    }

    match (profile, opts.gpu_watts_override) {
        (PowerProfile::PowerSaving, Some(_)) => Err(AcerError::Validation(
            "cannot specify GPU watt limit in Power Saving (D3cold) mode".into(),
        )),
        (_, Some(req_w)) => {
            profile.validate_gpu_watts(req_w, pl1_w)?;
            Ok(())
        }
        (_, None) => Ok(()),
    }
}

pub fn parse_rgb_color_values(values: &[String]) -> Result<RgbColor> {
    match values {
        [preset] => RgbColor::from_preset(preset).ok_or_else(|| {
            let names: Vec<&str> = RGB_PRESETS.iter().map(|(n, _)| *n).collect();
            AcerError::Validation(format!(
                "unknown RGB preset '{preset}' (expected one of: {}, or <R> <G> <B>)",
                names.join(", ")
            ))
        }),
        [r_raw, g_raw, b_raw] => {
            let parse_chan = |name: &str, raw: &str| -> Result<u8> {
                raw.parse::<u8>().map_err(|_| {
                    AcerError::Validation(format!("{name} must be 0..=255 (got '{raw}')"))
                })
            };
            Ok(RgbColor {
                r: parse_chan("R", r_raw)?,
                g: parse_chan("G", g_raw)?,
                b: parse_chan("B", b_raw)?,
            })
        }
        _ => Err(AcerError::Validation(format!(
            "expected a color preset or 3 RGB integers <R> <G> <B> (got {} argument(s))",
            values.len()
        ))),
    }
}

pub fn parse_timeout_arg(raw: &str) -> Result<u16> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm == "off" || norm == "0" {
        return Ok(0);
    }
    let secs = norm.parse::<u16>().map_err(|_| {
        AcerError::Validation(format!(
            "idle timeout must be 'off', 0, or 5..=65535 seconds (got '{raw}')"
        ))
    })?;
    validate_timeout(secs)
}

pub fn parse_hex_u16(raw: &str) -> Result<u16> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AcerError::Validation(format!(
            "expected hexadecimal value (got '{raw}')"
        )));
    }
    u16::from_str_radix(hex, 16)
        .map_err(|_| AcerError::Validation(format!("hex value out of 16-bit range (got '{raw}')")))
}

pub fn validate_xram_range(start: u16, len: u16) -> Result<()> {
    if len == 0 {
        return Err(AcerError::Validation(
            "XRAM scan length must be at least 1 byte".into(),
        ));
    }
    let end = (start as u32) + (len as u32);
    if end > 0x1_0000 {
        return Err(AcerError::Validation(format!(
            "XRAM scan range 0x{start:04X}..0x{:04X} exceeds 16-bit XRAM bounds",
            end - 1
        )));
    }
    Ok(())
}

pub fn build_action(cmd: &Command) -> Result<CliAction> {
    match cmd {
        Command::Status { all } => Ok(CliAction::Status {
            include_peripherals: *all,
        }),
        Command::Power(args) => {
            let profile: PowerProfile = args.profile.into();
            let opts = ApplyPowerOptions {
                pl1_override: args.pl1,
                pl2_override: args.pl2,
                gpu_watts_override: args.gpu_watts,
                sync_rapl: !args.no_rapl,
                sync_os: !args.no_os,
            };
            validate_power_options(profile, &opts)?;
            let (oem_pl1, oem_pl2) = profile.oem_cpu_watts();
            let eff_pl1 = args.pl1.unwrap_or(oem_pl1);
            let eff_pl2 = args.pl2.unwrap_or(oem_pl2);
            let gpu_desc = match (profile, args.gpu_watts) {
                (PowerProfile::PowerSaving, _) => "D3cold".into(),
                (_, Some(w)) => format!("{w}W"),
                (_, None) => profile
                    .default_gpu_watts()
                    .map(|w| format!("{w}W"))
                    .unwrap_or_else(|| "D3cold".into()),
            };
            Ok(CliAction::Ipc {
                request: IpcRequest::SetPowerProfile {
                    profile,
                    gpu_watts: args.gpu_watts,
                    pl1_watts: args.pl1,
                    pl2_watts: args.pl2,
                    sync_rapl: !args.no_rapl,
                    sync_os: !args.no_os,
                },
                command_name: "power".into(),
                summary: format!(
                    "profile={} (PL1={}W, PL2={}W, GPU={}, rapl={}, os={})",
                    profile.label(),
                    eff_pl1,
                    eff_pl2,
                    gpu_desc,
                    !args.no_rapl,
                    !args.no_os
                ),
            })
        }
        Command::Fan { action } => match action {
            FanCommand::Auto => Ok(CliAction::Ipc {
                request: IpcRequest::SetFanMode {
                    mode: FanMode::Auto,
                },
                command_name: "fan auto".into(),
                summary: "mode=Auto (0x02)".into(),
            }),
            FanCommand::Max => Ok(CliAction::Ipc {
                request: IpcRequest::SetFanMode { mode: FanMode::Max },
                command_name: "fan max".into(),
                summary: "mode=Max (0x10)".into(),
            }),
            FanCommand::Reset => Ok(CliAction::Ipc {
                request: IpcRequest::ResetFanCurve,
                command_name: "fan reset".into(),
                summary: "reset EC fan curves to BIOS defaults (0xD9)".into(),
            }),
            FanCommand::Offset { pct } => {
                if *pct > 100 {
                    return Err(AcerError::Validation(format!(
                        "fan offset must be 0..=100 (got {pct})"
                    )));
                }
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetFanOffset { pct: *pct },
                    command_name: "fan offset".into(),
                    summary: format!("fan offset={pct}%"),
                })
            }
            FanCommand::Custom { args } => match args.as_slice() {
                [] => Ok(CliAction::Ipc {
                    request: IpcRequest::SetFanMode {
                        mode: FanMode::Custom,
                    },
                    command_name: "fan custom".into(),
                    summary: "mode=Custom (0x04)".into(),
                }),
                &[t2, d2, t3, d3] => {
                    let cpu_curve = FanCurve::default_cpu().with_middle_nodes(t2, d2, t3, d3)?;
                    let gpu_curve = FanCurve::default_gpu().with_middle_nodes(t2, d2, t3, d3)?;
                    Ok(CliAction::Ipc {
                        request: IpcRequest::SetFanCurves {
                            cpu_curve,
                            gpu_curve,
                        },
                        command_name: "fan custom".into(),
                        summary: format!(
                            "CPU & GPU curves T=[45,{t2},{t3},100]C D=[28,{d2},{d3},100]%"
                        ),
                    })
                }
                &[ct2, cd2, ct3, cd3, gt2, gd2, gt3, gd3] => {
                    let cpu_curve =
                        FanCurve::default_cpu().with_middle_nodes(ct2, cd2, ct3, cd3)?;
                    let gpu_curve =
                        FanCurve::default_gpu().with_middle_nodes(gt2, gd2, gt3, gd3)?;
                    Ok(CliAction::Ipc {
                        request: IpcRequest::SetFanCurves {
                            cpu_curve,
                            gpu_curve,
                        },
                        command_name: "fan custom".into(),
                        summary: format!(
                            "CPU T=[45,{ct2},{ct3},100]C D=[28,{cd2},{cd3},100]%, GPU T=[45,{gt2},{gt3},100]C D=[28,{gd2},{gd3},100]%"
                        ),
                    })
                }
                other => Err(AcerError::Validation(format!(
                    "fan custom expects 0 (switch mode), 4 (<T2> <D2> <T3> <D3>), or 8 (<T2> <D2> <T3> <D3> <GT2> <GD2> <GT3> <GD3>) args (got {})",
                    other.len()
                ))),
            },
        },
        Command::Rgb(rgb) => match &rgb.command {
            Some(RgbCommand::Status) => Ok(CliAction::RgbStatus),
            Some(RgbCommand::Breath) => Ok(CliAction::Ipc {
                request: IpcRequest::SetRgbBreath,
                command_name: "rgb breath".into(),
                summary: "KBType=6 15-color breathing effect".into(),
            }),
            Some(RgbCommand::Effect { effect, speed }) => {
                let eff = KeyboardEffect::from_name(effect).ok_or_else(|| {
                    AcerError::Validation(format!(
                        "unknown keyboard effect '{effect}' (use static, breath, pulse, cycle, thermal)"
                    ))
                })?;
                let spd = match speed {
                    Some(raw) => Some(EffectSpeed::from_name(raw).ok_or_else(|| {
                        AcerError::Validation(format!(
                            "unknown animation speed '{raw}' (use slow, medium, fast)"
                        ))
                    })?),
                    None => None,
                };
                let summary = match spd {
                    Some(s) => format!("effect={}, speed={}", eff.cli_name(), s.cli_name()),
                    None => format!("effect={}", eff.cli_name()),
                };
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetKeyboardEffect {
                        effect: eff,
                        speed: spd,
                    },
                    command_name: "rgb effect".into(),
                    summary,
                })
            }
            Some(RgbCommand::Speed { speed }) => {
                let spd = EffectSpeed::from_name(speed).ok_or_else(|| {
                    AcerError::Validation(format!(
                        "unknown animation speed '{speed}' (use slow, medium, fast)"
                    ))
                })?;
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetKeyboardEffectSpeed { speed: spd },
                    command_name: "rgb speed".into(),
                    summary: format!("speed={}", spd.cli_name()),
                })
            }
            Some(RgbCommand::Timeout { value }) => {
                let secs = parse_timeout_arg(value)?;
                let label = if secs == 0 {
                    "disabled (off)".into()
                } else {
                    format!("{secs}s")
                };
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetKeyboardTimeout { secs },
                    command_name: "rgb timeout".into(),
                    summary: format!("keyboard idle timeout={label}"),
                })
            }
            Some(RgbCommand::Color { values, cc_scale }) => {
                let color = parse_rgb_color_values(values)?;
                let hw = if *cc_scale {
                    color.scaled_for_cc()
                } else {
                    color
                };
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetRgbColor {
                        color,
                        cc_scale: *cc_scale,
                    },
                    command_name: "rgb color".into(),
                    summary: format!(
                        "rgb({}, {}, {}) cc_scale={} -> hw=({}, {}, {})",
                        color.r, color.g, color.b, cc_scale, hw.r, hw.g, hw.b
                    ),
                })
            }
            None => {
                if rgb.values.is_empty() {
                    if rgb.cc_scale {
                        return Err(AcerError::Validation(
                            "--cc-scale requires a color preset or <R> <G> <B> values".into(),
                        ));
                    }
                    return Ok(CliAction::RgbStatus);
                }
                let color = parse_rgb_color_values(&rgb.values)?;
                let hw = if rgb.cc_scale {
                    color.scaled_for_cc()
                } else {
                    color
                };
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetRgbColor {
                        color,
                        cc_scale: rgb.cc_scale,
                    },
                    command_name: "rgb".into(),
                    summary: format!(
                        "rgb({}, {}, {}) cc_scale={} -> hw=({}, {}, {})",
                        color.r, color.g, color.b, rgb.cc_scale, hw.r, hw.g, hw.b
                    ),
                })
            }
        },
        Command::Brightness { level } => {
            if level.trim().eq_ignore_ascii_case("status") {
                return Ok(CliAction::BrightnessStatus);
            }
            let val = parse_brightness_arg(level)?;
            Ok(CliAction::Ipc {
                request: IpcRequest::SetBrightness { level: val },
                command_name: "brightness".into(),
                summary: format!("brightness={val}/255 (0x{val:02X})"),
            })
        }
        Command::Battery { action } => match action {
            BatteryCommand::Status => Ok(CliAction::BatteryStatus),
            BatteryCommand::Enable { start, stop } => {
                let (s, e) = match (start, stop) {
                    (None, None) => (60, 80),
                    (Some(s), Some(e)) => {
                        validate_flexicharger(*s, *e)?;
                        (*s, *e)
                    }
                    _ => {
                        return Err(AcerError::Validation(
                            "battery enable requires both <START> and <STOP> or neither (defaults to 60 80)".into(),
                        ));
                    }
                };
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetFlexiCharger {
                        enabled: true,
                        start_pct: s,
                        stop_pct: e,
                    },
                    command_name: "battery enable".into(),
                    summary: format!("FlexiCharger enabled (start={s}%, stop={e}%)"),
                })
            }
            BatteryCommand::Limit { start, stop } => {
                validate_flexicharger(*start, *stop)?;
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetFlexiCharger {
                        enabled: true,
                        start_pct: *start,
                        stop_pct: *stop,
                    },
                    command_name: "battery limit".into(),
                    summary: format!("FlexiCharger enabled (start={start}%, stop={stop}%)"),
                })
            }
            BatteryCommand::Full => Ok(CliAction::Ipc {
                request: IpcRequest::SetFlexiCharger {
                    enabled: false,
                    start_pct: 80,
                    stop_pct: 100,
                },
                command_name: "battery full".into(),
                summary: "FlexiCharger disabled (100% full charge)".into(),
            }),
        },
        Command::Peripherals { action } => match action {
            PeripheralsCommand::Status => Ok(CliAction::PeripheralsStatus),
            PeripheralsCommand::Webcam { state } => Ok(peripheral_action(
                PeripheralTarget::Webcam,
                state.as_bool(),
                "webcam",
            )),
            PeripheralsCommand::Touchpad { state } => Ok(peripheral_action(
                PeripheralTarget::Touchpad,
                state.as_bool(),
                "touchpad",
            )),
            PeripheralsCommand::LidWake { state } => Ok(peripheral_action(
                PeripheralTarget::WakeOnLid,
                state.as_bool(),
                "lid-wake",
            )),
            PeripheralsCommand::LidClose { mode } => {
                let clamshell = matches!(mode, LidCloseMode::Ignore);
                let label = if clamshell { "ignore (clamshell)" } else { "suspend" };
                Ok(CliAction::Ipc {
                    request: IpcRequest::SetPeripheral {
                        target: PeripheralTarget::Clamshell,
                        enable: clamshell,
                    },
                    command_name: "peripherals lid-close".into(),
                    summary: format!("lid-close={label}"),
                })
            }
            PeripheralsCommand::WinLock { state } => Ok(peripheral_action(
                PeripheralTarget::WinLock,
                state.as_bool(),
                "win-lock",
            )),
            PeripheralsCommand::FnSwap { state } => Ok(peripheral_action(
                PeripheralTarget::FnSwap,
                state.as_bool(),
                "fn-swap",
            )),
            PeripheralsCommand::FnLock { state } => Ok(peripheral_action(
                PeripheralTarget::FnLock,
                state.as_bool(),
                "fn-lock",
            )),
        },
        Command::Xram { action } => match action {
            XramCommand::Dump => Ok(CliAction::XramDump),
            XramCommand::Scan { start, len } => {
                let s = parse_hex_u16(start)?;
                let l = parse_hex_u16(len)?;
                validate_xram_range(s, l)?;
                Ok(CliAction::XramScan { start: s, len: l })
            }
        },
        Command::Install => Ok(CliAction::Install),
        Command::Uninstall => Ok(CliAction::Uninstall),
    }
}

fn peripheral_action(target: PeripheralTarget, enable: bool, name: &str) -> CliAction {
    CliAction::Ipc {
        request: IpcRequest::SetPeripheral { target, enable },
        command_name: format!("peripherals {name}"),
        summary: format!("{name}={}", if enable { "on" } else { "off" }),
    }
}

fn apply_ipc_on_mock(
    ctrl: &mut AcerController<MockEcTransport, MockSysfs>,
    req: &IpcRequest,
) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    match req {
        IpcRequest::SetPowerProfile {
            profile,
            gpu_watts,
            pl1_watts,
            pl2_watts,
            sync_rapl,
            sync_os,
        } => {
            let opts = ApplyPowerOptions {
                pl1_override: *pl1_watts,
                pl2_override: *pl2_watts,
                gpu_watts_override: *gpu_watts,
                sync_rapl: *sync_rapl,
                sync_os: *sync_os,
            };
            ctrl.set_power_profile(*profile, &opts)?;
            if *sync_os {
                notes.push(format!("powerprofilesctl set {}", ctrl.sysfs.os_profile));
            }
            if *profile == PowerProfile::PowerSaving {
                notes.push("nvidia-smi -pm 0 (D3cold runtime PM auto)".into());
            } else if let Some(w) = ctrl.sysfs.gpu_limit_watts {
                notes.push(format!("nvidia-smi -pl {w}"));
            }
        }
        IpcRequest::SetFanMode { mode } => ctrl.set_fan_mode(*mode)?,
        IpcRequest::SetFanOffset { pct } => ctrl.set_fan_offset(*pct)?,
        IpcRequest::SetFanCurves {
            cpu_curve,
            gpu_curve,
        } => ctrl.set_fan_curves(cpu_curve.clone(), gpu_curve.clone())?,
        IpcRequest::ResetFanCurve => ctrl.reset_fan_curve()?,
        IpcRequest::SetBrightness { level } => ctrl.set_brightness(*level)?,
        IpcRequest::SetRgbColor { color, cc_scale } => ctrl.set_rgb_color(*color, *cc_scale)?,
        IpcRequest::SetRgbBreath => ctrl.set_rgb_breath()?,
        IpcRequest::SetKeyboardEffect { effect, speed } => {
            if let Some(s) = speed {
                ctrl.set_keyboard_effect_speed(*s)?;
            }
            ctrl.set_keyboard_effect(*effect)?;
        }
        IpcRequest::SetKeyboardEffectSpeed { speed } => ctrl.set_keyboard_effect_speed(*speed)?,
        IpcRequest::SetKeyboardTimeout { secs } => ctrl.set_keyboard_timeout(*secs)?,
        IpcRequest::SetFlexiCharger {
            enabled,
            start_pct,
            stop_pct,
        } => ctrl.set_flexicharger(*enabled, *start_pct, *stop_pct)?,
        IpcRequest::SetPeripheral { target, enable } => match target {
            PeripheralTarget::Webcam => ctrl.set_webcam(*enable)?,
            PeripheralTarget::Touchpad => ctrl.set_touchpad(*enable)?,
            PeripheralTarget::WakeOnLid => ctrl.set_wake_on_lid(*enable)?,
            PeripheralTarget::Clamshell => {
                ctrl.config.peripherals.clamshell_mode = *enable;
                if *enable {
                    notes.push(
                        "start systemd-inhibit --what=handle-lid-switch sleep infinity (clamshell)"
                            .into(),
                    );
                } else {
                    notes.push("stop systemd-inhibit handle-lid-switch (suspend on lid)".into());
                }
            }
            PeripheralTarget::WinLock => ctrl.set_win_lock(*enable)?,
            PeripheralTarget::FnSwap => ctrl.set_fn_swap(*enable)?,
            PeripheralTarget::FnLock => ctrl.set_fn_lock(*enable)?,
        },
        other => {
            return Err(AcerError::Validation(format!(
                "unsupported mock mutation request: {other:?}"
            )));
        }
    }
    Ok(notes)
}

pub fn execute_dry_run_controller(
    ctrl: &mut AcerController<MockEcTransport, MockSysfs>,
    action: &CliAction,
    json: bool,
) -> Result<()> {
    match action {
        CliAction::Status {
            include_peripherals,
        } => {
            let status = ctrl.full_status(*include_peripherals)?;
            emit_status(&status, *include_peripherals, true, json)?;
        }
        CliAction::RgbStatus => {
            let status = ctrl.full_status(false)?;
            emit_rgb_status(&status, true, json)?;
        }
        CliAction::BrightnessStatus => {
            let status = ctrl.full_status(false)?;
            emit_brightness_status(&status, true, json)?;
        }
        CliAction::BatteryStatus => {
            let status = ctrl.full_status(false)?;
            emit_battery_status(&status, true, json)?;
        }
        CliAction::PeripheralsStatus => {
            let status = ctrl.full_status(true)?;
            emit_peripherals_status(&status, true, json)?;
        }
        CliAction::Ipc {
            request,
            command_name,
            summary,
        } => {
            let notes = apply_ipc_on_mock(ctrl, request)?;
            let out = CommandOutput {
                ok: true,
                dry_run: true,
                command: command_name.clone(),
                detail: summary.clone(),
                request: Some(request.clone()),
                ec_writes: format_ec_writes(&ctrl.ec.transport.write_log),
                sysfs_writes: format_sysfs_writes(&ctrl.sysfs),
                notes,
            };
            print_command_output(&out, json)
                .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
        }
        CliAction::XramDump => {
            let (ec_ram, xram_0300, mode_note) = ctrl.dump_ec_xram()?;
            emit_xram_dump(ec_ram, xram_0300, mode_note, true, json)?;
        }
        CliAction::XramScan { start, len } => {
            let bytes = scan_xram(&mut ctrl.ec, *start, *len)?;
            emit_xram_scan(*start, bytes, true, json)?;
        }
        CliAction::Install => {
            let cwd = std::env::current_dir().ok();
            let exe = std::env::current_exe().ok();
            let src_dir = resolve_binary_source_dir(
                exe.as_deref().and_then(Path::parent),
                cwd.as_deref(),
            );
            let plan = build_install_plan(&src_dir, cwd.as_deref(), Path::new("/"), true);
            execute_install(&plan, json)?;
        }
        CliAction::Uninstall => {
            let plan = build_uninstall_plan(Path::new("/"), true);
            execute_uninstall(&plan, json)?;
        }
    }
    Ok(())
}

fn execute_live(socket: &Path, action: &CliAction, json: bool) -> Result<()> {
    match action {
        CliAction::Install => {
            let cwd = std::env::current_dir().ok();
            let exe = std::env::current_exe().ok();
            let src_dir = resolve_binary_source_dir(
                exe.as_deref().and_then(Path::parent),
                cwd.as_deref(),
            );
            let plan = build_install_plan(&src_dir, cwd.as_deref(), Path::new("/"), false);
            return execute_install(&plan, json);
        }
        CliAction::Uninstall => {
            let plan = build_uninstall_plan(Path::new("/"), false);
            return execute_uninstall(&plan, json);
        }
        _ => {}
    }

    let mut client = SyncIpcClient::connect(socket)?;

    match action {
        CliAction::Status {
            include_peripherals,
        } => {
            let resp = client.send(IpcRequest::GetStatus {
                include_peripherals: *include_peripherals,
            })?;
            match resp {
                IpcResponse::Status(status) => {
                    emit_status(&status, *include_peripherals, false, json)?;
                }
                other => return Err(unexpected_response(other)),
            }
        }
        CliAction::RgbStatus => match client.send(IpcRequest::GetStatus {
            include_peripherals: false,
        })? {
            IpcResponse::Status(status) => emit_rgb_status(&status, false, json)?,
            other => return Err(unexpected_response(other)),
        },
        CliAction::BrightnessStatus => match client.send(IpcRequest::GetStatus {
            include_peripherals: false,
        })? {
            IpcResponse::Status(status) => emit_brightness_status(&status, false, json)?,
            other => return Err(unexpected_response(other)),
        },
        CliAction::BatteryStatus => match client.send(IpcRequest::GetStatus {
            include_peripherals: false,
        })? {
            IpcResponse::Status(status) => emit_battery_status(&status, false, json)?,
            other => return Err(unexpected_response(other)),
        },
        CliAction::PeripheralsStatus => match client.send(IpcRequest::GetStatus {
            include_peripherals: true,
        })? {
            IpcResponse::Status(status) => emit_peripherals_status(&status, false, json)?,
            other => return Err(unexpected_response(other)),
        },
        CliAction::Ipc {
            request,
            command_name,
            summary,
        } => match client.send(request.clone())? {
            IpcResponse::Ok => {
                let out = CommandOutput {
                    ok: true,
                    dry_run: false,
                    command: command_name.clone(),
                    detail: summary.clone(),
                    request: Some(request.clone()),
                    ec_writes: Vec::new(),
                    sysfs_writes: Vec::new(),
                    notes: Vec::new(),
                };
                print_command_output(&out, json)
                    .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
            }
            other => return Err(unexpected_response(other)),
        },
        CliAction::XramDump => match client.send(IpcRequest::DumpEcXram)? {
            IpcResponse::EcXramDump {
                ec_ram,
                xram_0300,
                mode_note,
            } => emit_xram_dump(ec_ram, xram_0300, mode_note, false, json)?,
            other => return Err(unexpected_response(other)),
        },
        CliAction::XramScan { start, len } => match client.send(IpcRequest::ScanXram {
            start: *start,
            len: *len,
        })? {
            IpcResponse::XramBytes { start, bytes } => {
                emit_xram_scan(start, bytes, false, json)?;
            }
            other => return Err(unexpected_response(other)),
        },
        CliAction::Install | CliAction::Uninstall => unreachable!(),
    }
    Ok(())
}

fn unexpected_response(resp: IpcResponse) -> AcerError {
    AcerError::Ipc(format!("unexpected daemon IPC response: {resp:?}"))
}

fn emit_status(
    status: &FullStatus,
    include_peripherals: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    if json {
        let s = serde_json::to_string_pretty(status)
            .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
        println!("{s}");
    } else {
        println!("{}", format_full_status(status, include_peripherals, dry_run));
    }
    Ok(())
}

fn emit_rgb_status(status: &FullStatus, dry_run: bool, json: bool) -> Result<()> {
    let kb = &status.telemetry.keyboard;
    if json {
        let s = serde_json::to_string_pretty(kb)
            .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
        println!("{s}");
    } else {
        let prefix = if dry_run { " [DRY-RUN]" } else { "" };
        println!("=== Keyboard RGB Status (KBType=6){prefix} ===");
        print!("{}", format_keyboard_lines(kb));
        if let Some(p) = preset_name(kb.color) {
            println!("  {:<16}: {p}", "Matched Preset");
        }
        if kb.effect == KeyboardEffect::Breath {
            println!("  {:<16}: active (0xCA sub 0x0F)", "Breathing");
        } else if kb.effect != KeyboardEffect::Static {
            println!("  {:<16}: active ({})", "Animation", kb.effect.label());
        }
    }
    Ok(())
}

fn emit_brightness_status(status: &FullStatus, dry_run: bool, json: bool) -> Result<()> {
    let kb = &status.telemetry.keyboard;
    if json {
        let s = serde_json::to_string_pretty(&serde_json::json!({
            "dry_run": dry_run,
            "brightness": kb.brightness,
            "hex": format!("0x{:02X}", kb.brightness),
            "effect": kb.effect,
            "timeout_secs": kb.timeout_secs,
        }))
        .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
        println!("{s}");
    } else {
        let preset = match kb.brightness {
            0 => " (off)",
            47 => " (low)",
            95 => " (med)",
            143 => " (high)",
            191 => " (max)",
            255 => " (full)",
            _ => "",
        };
        let prefix = if dry_run { "[dry-run] " } else { "" };
        println!(
            "{prefix}Keyboard brightness: {}/255 (0x{:02X}){preset}",
            kb.brightness, kb.brightness
        );
    }
    Ok(())
}

fn emit_battery_status(status: &FullStatus, dry_run: bool, json: bool) -> Result<()> {
    let bat = &status.telemetry.battery;
    if json {
        let s = serde_json::to_string_pretty(bat)
            .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
        println!("{s}");
    } else {
        let prefix = if dry_run { " [DRY-RUN]" } else { "" };
        println!("=== Battery / FlexiCharger Status{prefix} ===");
        print!("{}", format_battery_lines(bat));
    }
    Ok(())
}

fn emit_peripherals_status(status: &FullStatus, dry_run: bool, json: bool) -> Result<()> {
    let p = &status.peripherals;
    if json {
        let s = serde_json::to_string_pretty(p)
            .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
        println!("{s}");
    } else {
        let prefix = if dry_run { " [DRY-RUN]" } else { "" };
        println!("=== Peripherals Status{prefix} ===");
        print!("{}", format_peripheral_lines(p));
    }
    Ok(())
}

fn emit_xram_dump(
    ec_ram: Vec<u8>,
    xram_0300: Vec<u8>,
    mode_note: String,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    if json {
        let payload = XramDumpOutput {
            dry_run,
            mode_note,
            ec_ram,
            xram_0300,
        };
        let s = serde_json::to_string_pretty(&payload)
            .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
        println!("{s}");
        return Ok(());
    }

    let tag = if dry_run { " [DRY-RUN]" } else { "" };
    println!("=== EC RAM 0x00..0xFF ({mode_note}){tag} ===");
    print!("{}", format_hex_dump(0x0000, &ec_ram));
    println!(
        "=== EC XRAM 0x0300..0x{:04X} ({} bytes via 0xB1) ===",
        0x0300 + xram_0300.len().saturating_sub(1),
        xram_0300.len()
    );
    print!("{}", format_hex_dump(0x0300, &xram_0300));

    let hits = find_curve_hits(0x0300, &xram_0300);
    if !hits.is_empty() {
        println!("=== Decoded Curve Tables ===");
        for h in hits {
            println!(
                "  {}: T={:?}C  D_raw={:?} ({:?}%)",
                h.addr, h.temps, h.raw_duties, h.pct_duties
            );
        }
    }
    Ok(())
}

fn emit_xram_scan(start: u16, bytes: Vec<u8>, dry_run: bool, json: bool) -> Result<()> {
    let curve_hits = find_curve_hits(start, &bytes);
    if json {
        let payload = XramScanOutput {
            dry_run,
            start: format!("0x{start:04X}"),
            start_u16: start,
            len: bytes.len() as u16,
            bytes,
            curve_hits,
        };
        let s = serde_json::to_string_pretty(&payload)
            .map_err(|e| AcerError::Config(format!("encode JSON: {e}")))?;
        println!("{s}");
        return Ok(());
    }

    let end = start as usize + bytes.len().saturating_sub(1);
    let tag = if dry_run { " [DRY-RUN]" } else { "" };
    println!(
        "=== EC XRAM Scan 0x{start:04X}..0x{end:04X} ({} bytes via 0xB1){tag} ===",
        bytes.len()
    );
    print!("{}", format_hex_dump(start, &bytes));
    println!("=== Monotonic Curve-Like Hits ===");
    if curve_hits.is_empty() {
        println!("  (none)");
    } else {
        for h in curve_hits {
            println!(
                "  {}: T={:?}C  D_raw={:?} ({:?}%)",
                h.addr, h.temps, h.raw_duties, h.pct_duties
            );
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let action = build_action(&cli.command)?;
    if cli.dry_run {
        let mut ctrl = AcerController::new(
            MockEcTransport::default(),
            MockSysfs::default(),
            AppConfig::default(),
            true,
        );
        execute_dry_run_controller(&mut ctrl, &action, cli.json)
    } else {
        execute_live(&cli.socket, &action, cli.json)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        eprintln!("Error: {err}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn parse_cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("CLI arguments should parse")
    }

    fn new_mock_ctrl() -> AcerController<MockEcTransport, MockSysfs> {
        AcerController::new(
            MockEcTransport::default(),
            MockSysfs::default(),
            AppConfig::default(),
            true,
        )
    }

    #[test]
    fn clap_global_flags_and_subcommands_parse() {
        let cli = parse_cli(&[
            "acerctl",
            "--socket",
            "/tmp/test.sock",
            "--json",
            "--dry-run",
            "status",
            "--all",
        ]);
        assert_eq!(cli.socket, PathBuf::from("/tmp/test.sock"));
        assert!(cli.json);
        assert!(cli.dry_run);
        assert!(matches!(cli.command, Command::Status { all: true }));

        // Global flags placed after subcommand
        let cli_after = parse_cli(&["acerctl", "power", "entertainment", "--gpu-watts", "75", "--dry-run"]);
        assert!(cli_after.dry_run);
        assert_eq!(cli_after.socket, PathBuf::from(DEFAULT_SOCKET_PATH));

        // RGB shorthand & subcommand variants
        assert!(!parse_cli(&["acerctl", "rgb", "cyan"]).dry_run);
        let rgb_raw = parse_cli(&["acerctl", "rgb", "0", "255", "200", "--cc-scale"]);
        match rgb_raw.command {
            Command::Rgb(r) => {
                assert!(r.cc_scale);
                assert_eq!(r.values, vec!["0", "255", "200"]);
            }
            _ => panic!("expected rgb command"),
        }
        assert!(Cli::try_parse_from(["acerctl", "rgb", "breath"]).is_ok());
        assert!(Cli::try_parse_from(["acerctl", "rgb", "timeout", "off"]).is_ok());
        assert!(Cli::try_parse_from(["acerctl", "rgb", "status"]).is_ok());
        assert!(Cli::try_parse_from(["acerctl", "rgb", "color", "cyan", "--cc-scale"]).is_ok());
        assert!(Cli::try_parse_from(["acerctl", "rgb", "--cc-scale", "0", "255", "200"]).is_ok());
        assert!(Cli::try_parse_from(["acerctl", "rgb", "color", "0", "255", "200", "--cc-scale"]).is_ok());
        assert!(Cli::try_parse_from(["acerctl", "rgb", "breath", "--cc-scale"]).is_err());
        assert!(Cli::try_parse_from(["acerctl", "rgb", "status", "--cc-scale"]).is_err());
    }

    #[test]
    fn power_75w_rejected_in_performance_and_accepted_in_entertainment() {
        // 75W in Performance MUST fail fast at validation
        let perf_75 = parse_cli(&["acerctl", "--dry-run", "power", "performance", "--gpu-watts", "75"]);
        let err = build_action(&perf_75.command).unwrap_err();
        assert!(matches!(err, AcerError::Validation(_)));
        assert!(err.to_string().contains("75W"));

        // 75W in Performance also fails inside dry-run controller without writing EC/sysfs
        let mut ctrl = new_mock_ctrl();
        let err_ctrl = ctrl
            .set_power_profile(
                PowerProfile::Performance,
                &ApplyPowerOptions {
                    gpu_watts_override: Some(75),
                    ..ApplyPowerOptions::standard()
                },
            )
            .unwrap_err();
        assert!(matches!(err_ctrl, AcerError::Validation(_)));
        assert!(ctrl.ec.transport.write_log.is_empty());
        assert!(ctrl.sysfs.write_log.is_empty());

        // 75W in Entertainment succeeds and sets RAPL + OS profile + GPU limit
        let ent_75 = parse_cli(&[
            "acerctl",
            "--dry-run",
            "power",
            "entertainment",
            "--gpu-watts",
            "75",
            "--no-os",
        ]);
        let action = build_action(&ent_75.command).unwrap();
        execute_dry_run_controller(&mut ctrl, &action, false).unwrap();
        assert_eq!(ctrl.sysfs.gpu_limit_watts, Some(75));
        assert_eq!(ctrl.sysfs.os_profile, "balanced");
        assert!(!ctrl.ec.transport.write_log.is_empty());
        assert!(!ctrl.sysfs.write_log.is_empty());

        // PowerSaving rejects explicit GPU watts
        let ps_gpu = parse_cli(&["acerctl", "power", "powersaving", "--gpu-watts", "25"]);
        assert!(matches!(
            build_action(&ps_gpu.command).unwrap_err(),
            AcerError::Validation(_)
        ));
    }

    #[test]
    fn fan_curve_parsing_and_dry_run_programming() {
        // 0 args switches mode to Custom
        let custom_mode = parse_cli(&["acerctl", "--dry-run", "fan", "custom"]);
        match build_action(&custom_mode.command).unwrap() {
            CliAction::Ipc {
                request: IpcRequest::SetFanMode { mode: FanMode::Custom },
                ..
            } => {}
            other => panic!("unexpected action: {other:?}"),
        }

        // 4 args sets both CPU & GPU curves identically
        let curve4 = parse_cli(&["acerctl", "--dry-run", "fan", "custom", "55", "45", "78", "75"]);
        let act4 = build_action(&curve4.command).unwrap();
        match &act4 {
            CliAction::Ipc {
                request:
                    IpcRequest::SetFanCurves {
                        cpu_curve,
                        gpu_curve,
                    },
                ..
            } => {
                assert_eq!(cpu_curve, gpu_curve);
                assert_eq!(cpu_curve.nodes[1].temp_c, 55);
                assert_eq!(cpu_curve.nodes[1].duty_pct, 45);
                assert_eq!(cpu_curve.nodes[2].temp_c, 78);
                assert_eq!(cpu_curve.nodes[2].duty_pct, 75);
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // 8 args sets independent CPU & GPU curves
        let curve8 = parse_cli(&[
            "acerctl", "--dry-run", "fan", "custom", "55", "45", "78", "75", "58", "50", "82", "85",
        ]);
        let act8 = build_action(&curve8.command).unwrap();
        let mut ctrl = new_mock_ctrl();
        execute_dry_run_controller(&mut ctrl, &act8, false).unwrap();
        assert_eq!(ctrl.config.fan.cpu_curve.nodes[1].temp_c, 55);
        assert_eq!(ctrl.config.fan.gpu_curve.nodes[1].temp_c, 58);
        assert_eq!(ctrl.config.fan.gpu_curve.nodes[2].duty_pct, 85);
        assert_eq!(ctrl.ec.transport.fan_mode, 0x04);

        // Wrong arg count rejected
        let bad_count = parse_cli(&["acerctl", "fan", "custom", "55", "45", "78"]);
        assert!(matches!(
            build_action(&bad_count.command).unwrap_err(),
            AcerError::Validation(_)
        ));

        // Non-monotonic curve rejected
        let bad_mono = parse_cli(&["acerctl", "fan", "custom", "80", "45", "70", "75"]);
        assert!(matches!(
            build_action(&bad_mono.command).unwrap_err(),
            AcerError::Validation(_)
        ));

        // Fan offset out of bounds rejected by clap
        assert!(Cli::try_parse_from(["acerctl", "fan", "offset", "101"]).is_err());
    }

    #[test]
    fn rgb_preset_raw_breath_and_timeout_parsing() {
        // Preset cyan
        let cyan = parse_cli(&["acerctl", "--dry-run", "rgb", "cyan"]);
        match build_action(&cyan.command).unwrap() {
            CliAction::Ipc {
                request:
                    IpcRequest::SetRgbColor {
                        color: RgbColor { r: 0, g: 255, b: 200 },
                        cc_scale: false,
                    },
                ..
            } => {}
            other => panic!("unexpected action: {other:?}"),
        }

        // Raw RGB + --cc-scale with special (0,254,129) -> B=70 then halved -> (0,127,35) in BRG order
        let raw_cc = parse_cli(&["acerctl", "--dry-run", "rgb", "0", "254", "129", "--cc-scale"]);
        let act = build_action(&raw_cc.command).unwrap();
        let mut ctrl = new_mock_ctrl();
        execute_dry_run_controller(&mut ctrl, &act, false).unwrap();
        let tail: Vec<(u8, u8)> = ctrl.ec.transport.write_log.iter().copied().rev().take(6).collect();
        assert_eq!(tail[0], (0xF8, 0xCA));
        assert_eq!(tail[1], (0xFD, 0x00));
        assert_eq!(tail[2], (0xFC, 127));
        assert_eq!(tail[3], (0xFB, 0));
        assert_eq!(tail[4], (0xFA, 35));
        assert_eq!(tail[5], (0xF9, 0x03));

        // Unknown preset or wrong byte count rejected
        let bad_preset = parse_cli(&["acerctl", "rgb", "ultraviolet"]);
        assert!(build_action(&bad_preset.command).is_err());
        let bad_len = parse_cli(&["acerctl", "rgb", "0", "255"]);
        assert!(build_action(&bad_len.command).is_err());

        // Timeout off, 0, valid, invalid
        let t_off = parse_cli(&["acerctl", "rgb", "timeout", "off"]);
        match build_action(&t_off.command).unwrap() {
            CliAction::Ipc {
                request: IpcRequest::SetKeyboardTimeout { secs: 0 },
                ..
            } => {}
            other => panic!("unexpected action: {other:?}"),
        }
        let t_bad = parse_cli(&["acerctl", "rgb", "timeout", "3"]);
        assert!(build_action(&t_bad.command).is_err());

        // Brightness parsing
        let b_max = parse_cli(&["acerctl", "brightness", "max"]);
        match build_action(&b_max.command).unwrap() {
            CliAction::Ipc {
                request: IpcRequest::SetBrightness { level: 191 },
                ..
            } => {}
            other => panic!("unexpected action: {other:?}"),
        }
        let b_bad = parse_cli(&["acerctl", "brightness", "256"]);
        assert!(build_action(&b_bad.command).is_err());
    }

    #[test]
    fn flexicharger_validation_and_dry_run() {
        let enable_def = parse_cli(&["acerctl", "--dry-run", "battery", "enable"]);
        match build_action(&enable_def.command).unwrap() {
            CliAction::Ipc {
                request:
                    IpcRequest::SetFlexiCharger {
                        enabled: true,
                        start_pct: 60,
                        stop_pct: 80,
                    },
                ..
            } => {}
            other => panic!("unexpected action: {other:?}"),
        }

        let limit_ok = parse_cli(&["acerctl", "--dry-run", "battery", "limit", "50", "80"]);
        let act = build_action(&limit_ok.command).unwrap();
        let mut ctrl = new_mock_ctrl();
        execute_dry_run_controller(&mut ctrl, &act, false).unwrap();
        let status = ctrl.full_status(false).unwrap();
        let flex = status.telemetry.battery.flexicharger.unwrap();
        assert!(flex.enabled);
        assert_eq!(flex.start_pct, 50);
        assert_eq!(flex.stop_pct, 80);

        // Invalid thresholds rejected
        for (s, e) in [("85", "80"), ("10", "80"), ("60", "101"), ("70", "70")] {
            let bad = parse_cli(&["acerctl", "battery", "limit", s, e]);
            assert!(matches!(
                build_action(&bad.command).unwrap_err(),
                AcerError::Validation(_)
            ));
        }

        let full = parse_cli(&["acerctl", "--dry-run", "battery", "full"]);
        let full_act = build_action(&full.command).unwrap();
        execute_dry_run_controller(&mut ctrl, &full_act, false).unwrap();
        let status2 = ctrl.full_status(false).unwrap();
        assert!(!status2.telemetry.battery.flexicharger.unwrap().enabled);
    }

    #[test]
    fn peripheral_command_building_and_dry_run() {
        let cases = [
            (
                vec!["acerctl", "peripherals", "webcam", "off"],
                PeripheralTarget::Webcam,
                false,
            ),
            (
                vec!["acerctl", "peripherals", "touchpad", "off"],
                PeripheralTarget::Touchpad,
                false,
            ),
            (
                vec!["acerctl", "peripherals", "lid-wake", "off"],
                PeripheralTarget::WakeOnLid,
                false,
            ),
            (
                vec!["acerctl", "peripherals", "lid-close", "ignore"],
                PeripheralTarget::Clamshell,
                true,
            ),
            (
                vec!["acerctl", "peripherals", "lid-close", "suspend"],
                PeripheralTarget::Clamshell,
                false,
            ),
            (
                vec!["acerctl", "peripherals", "win-lock", "on"],
                PeripheralTarget::WinLock,
                true,
            ),
            (
                vec!["acerctl", "peripherals", "fn-swap", "on"],
                PeripheralTarget::FnSwap,
                true,
            ),
            (
                vec!["acerctl", "peripherals", "fn-lock", "on"],
                PeripheralTarget::FnLock,
                true,
            ),
        ];

        let mut ctrl = new_mock_ctrl();
        for (argv, expected_target, expected_enable) in cases {
            let cli = parse_cli(&argv);
            let action = build_action(&cli.command).unwrap();
            match &action {
                CliAction::Ipc {
                    request: IpcRequest::SetPeripheral { target, enable },
                    ..
                } => {
                    assert_eq!(*target, expected_target);
                    assert_eq!(*enable, expected_enable);
                }
                other => panic!("unexpected action: {other:?}"),
            }
            execute_dry_run_controller(&mut ctrl, &action, false).unwrap();
        }

        let full = ctrl.full_status(true).unwrap();
        assert!(!full.peripherals.webcam);
        assert!(!full.peripherals.touchpad);
        assert_eq!(full.peripherals.touchpad_inhibited, Some(true));
        assert!(!full.peripherals.wake_on_lid);
        assert!(!full.peripherals.clamshell_mode);
        assert!(full.peripherals.win_lock);
        assert!(full.peripherals.fn_swap);
        assert!(full.peripherals.fn_lock);
    }

    #[test]
    fn xram_hex_parsing_and_dry_run_scan() {
        let scan = parse_cli(&["acerctl", "--dry-run", "xram", "scan", "0x038C", "0x1C"]);
        match build_action(&scan.command).unwrap() {
            CliAction::XramScan { start, len } => {
                assert_eq!(start, 0x038C);
                assert_eq!(len, 0x1C);
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let mut ctrl = new_mock_ctrl();
        let bytes = scan_xram(&mut ctrl.ec, 0x038C, 0x1C).unwrap();
        let hits = find_curve_hits(0x038C, &bytes);
        assert!(hits.iter().any(|h| h.addr == "0x038C"));
        assert!(hits.iter().any(|h| h.addr == "0x039A"));

        let oob = parse_cli(&["acerctl", "xram", "scan", "0xFFFF", "0x02"]);
        assert!(build_action(&oob.command).is_err());
        let zero = parse_cli(&["acerctl", "xram", "scan", "0x0300", "0x00"]);
        assert!(build_action(&zero.command).is_err());
    }

    #[test]
    fn install_plan_and_prefix_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("acerctl-install-test-{}", std::process::id()));
        let src_dir = tmp.join("src");
        let root_dir = tmp.join("root");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&src_dir).unwrap();

        for name in install::SUITE_BINARIES {
            let p = src_dir.join(name);
            fs::write(&p, b"#!/bin/sh\necho ok\n").unwrap();
        }

        let dry_plan = build_install_plan(&src_dir, None, Path::new("/"), true);
        assert!(dry_plan
            .sudo_commands
            .iter()
            .any(|c| c.contains("/usr/local/bin/acerctl")));
        assert!(dry_plan
            .sudo_commands
            .iter()
            .any(|c| c.contains("/etc/systemd/system/acer-control-daemon.service")));
        assert!(dry_plan
            .sudo_commands
            .iter()
            .any(|c| c.contains("/etc/systemd/user/acer-control-tray.service")));
        assert!(dry_plan
            .sudo_commands
            .iter()
            .any(|c| c.contains("/usr/local/share/applications/acer-control.desktop")));

        // Install into temp prefix
        let plan = build_install_plan(&src_dir, None, &root_dir, false);
        execute_install(&plan, false).unwrap();

        for name in install::SUITE_BINARIES {
            let bin_dst = root_dir.join("usr/local/bin").join(name);
            assert!(bin_dst.is_file());
            let mode = fs::metadata(&bin_dst).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
        assert!(root_dir
            .join("etc/systemd/system/acer-control-daemon.service")
            .is_file());
        assert!(root_dir
            .join("etc/systemd/user/acer-control-tray.service")
            .is_file());
        assert!(root_dir
            .join("usr/local/share/applications/acer-control.desktop")
            .is_file());

        // Uninstall from temp prefix
        let unplan = build_uninstall_plan(&root_dir, false);
        execute_uninstall(&unplan, false).unwrap();
        assert!(!root_dir.join("usr/local/bin/acerctl").exists());
        assert!(!root_dir
            .join("etc/systemd/system/acer-control-daemon.service")
            .exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}
