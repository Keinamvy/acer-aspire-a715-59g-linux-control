use serde::{Deserialize, Serialize};

use crate::ec::{
    EcClient, EcTransport, EC_MAILBOX_FBF1, EC_MAILBOX_FBF2, EC_MAILBOX_FBF3, EC_MAILBOX_FBUF,
    EC_MAILBOX_FDAT,
};
use crate::error::{AcerError, Result};

pub const EC_CMD_KEYBOARD_LIGHT: u8 = 0xCA;
pub const EC_CMD_KEYBOARD_TIMEOUT: u8 = 0xD4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub fn from_preset(name: &str) -> Option<Self> {
        let (r, g, b) = match name.trim().to_ascii_lowercase().as_str() {
            "blue" => (0, 0, 255),
            "green" => (0, 255, 0),
            "red" => (255, 0, 0),
            "cyan" => (0, 255, 200),
            "skyblue" => (0, 255, 229),
            "yellow" => (255, 255, 0),
            "orange" => (255, 127, 0),
            "purple" => (162, 0, 255),
            "pink" => (255, 0, 210),
            "white" => (255, 255, 255),
            "off" => (0, 0, 0),
            _ => return None,
        };
        Some(Self { r, g, b })
    }

    /// Control Center `KBType=6` `cc-scale` hardware curve correction.
    pub fn scaled_for_cc(self) -> Self {
        let r = self.r;
        let g = self.g;
        let mut b = self.b;
        if (r == 0 && g == 254 && b == 129) || (r == 0 && g == 255 && b == 127) {
            b = 70;
        }
        Self {
            r: r / 2,
            g: g / 2,
            b: b / 2,
        }
    }
}

pub const RGB_PRESETS: [(&str, RgbColor); 11] = [
    ("blue", RgbColor { r: 0, g: 0, b: 255 }),
    ("green", RgbColor { r: 0, g: 255, b: 0 }),
    ("red", RgbColor { r: 255, g: 0, b: 0 }),
    ("cyan", RgbColor { r: 0, g: 255, b: 200 }),
    ("skyblue", RgbColor { r: 0, g: 255, b: 229 }),
    ("yellow", RgbColor { r: 255, g: 255, b: 0 }),
    ("orange", RgbColor { r: 255, g: 127, b: 0 }),
    ("purple", RgbColor { r: 162, g: 0, b: 255 }),
    ("pink", RgbColor { r: 255, g: 0, b: 210 }),
    ("white", RgbColor { r: 255, g: 255, b: 255 }),
    ("off", RgbColor { r: 0, g: 0, b: 0 }),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyboardEffect {
    Static,
    Breath,
    Pulse,
    Cycle,
    Thermal,
}

impl KeyboardEffect {
    pub fn label(self) -> &'static str {
        match self {
            Self::Static => "Static",
            Self::Breath => "Breath",
            Self::Pulse => "Pulse",
            Self::Cycle => "Cycle",
            Self::Thermal => "Thermal",
        }
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Breath => "breath",
            Self::Pulse => "pulse",
            Self::Cycle => "cycle",
            Self::Thermal => "thermal",
        }
    }

    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "static" | "solid" => Some(Self::Static),
            "breath" | "breathing" => Some(Self::Breath),
            "pulse" => Some(Self::Pulse),
            "cycle" | "rainbow" | "spectrum" => Some(Self::Cycle),
            "thermal" | "temp" | "reactive" => Some(Self::Thermal),
            _ => None,
        }
    }

    pub fn is_software_timer(self) -> bool {
        matches!(self, Self::Pulse | Self::Cycle)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectSpeed {
    Slow,
    #[default]
    Medium,
    Fast,
}

impl EffectSpeed {
    pub fn label(self) -> &'static str {
        match self {
            Self::Slow => "Slow",
            Self::Medium => "Normal",
            Self::Fast => "Fast",
        }
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Slow => "slow",
            Self::Medium => "medium",
            Self::Fast => "fast",
        }
    }

    pub fn cycle_ms(self) -> u32 {
        match self {
            Self::Slow => 5600,
            Self::Medium => 3000,
            Self::Fast => 1400,
        }
    }

    pub fn cycle_secs(self) -> f64 {
        f64::from(self.cycle_ms()) / 1000.0
    }

    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "slow" => Some(Self::Slow),
            "medium" | "med" | "normal" => Some(Self::Medium),
            "fast" | "high" => Some(Self::Fast),
            _ => None,
        }
    }
}

/// Smooth single-color breathing curve using the selected base RGB (`phase` in `0.0..=1.0`).
/// Starts at peak (`1.0`) when `phase == 0.5` so transitioning from Static -> Pulse has zero jump.
pub fn pulse_frame_color(base: RgbColor, phase: f64) -> RgbColor {
    let p = phase.rem_euclid(1.0);
    let wave = 0.5 - 0.5 * (p * std::f64::consts::TAU).cos();
    let scale = 0.18 + 0.82 * wave.powf(1.35);
    RgbColor {
        r: ((base.r as f64) * scale).round().clamp(0.0, 255.0) as u8,
        g: ((base.g as f64) * scale).round().clamp(0.0, 255.0) as u8,
        b: ((base.b as f64) * scale).round().clamp(0.0, 255.0) as u8,
    }
}

/// Computes an initial continuous phase so toggling from Static -> Pulse or Cycle
/// starts directly from the current keyboard color without an abrupt brightness/hue jump.
pub fn initial_phase_for_color(effect: KeyboardEffect, color: RgbColor) -> f64 {
    match effect {
        KeyboardEffect::Pulse => 0.5,
        KeyboardEffect::Cycle => {
            let r = f64::from(color.r) / 255.0;
            let g = f64::from(color.g) / 255.0;
            let b = f64::from(color.b) / 255.0;
            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            let delta = max - min;
            if max <= 0.0 || delta / max < 0.15 {
                return 0.0;
            }
            let h = if (max - r).abs() < f64::EPSILON {
                ((g - b) / delta).rem_euclid(6.0)
            } else if (max - g).abs() < f64::EPSILON {
                (b - r) / delta + 2.0
            } else {
                (r - g) / delta + 4.0
            };
            (h / 6.0).rem_euclid(1.0)
        }
        _ => 0.0,
    }
}

/// Full-spectrum rainbow color cycle (`phase` in `0.0..1.0`).
pub fn cycle_frame_color(phase: f64) -> RgbColor {
    let h = phase.rem_euclid(1.0) * 6.0;
    let sector = h.floor() as u8;
    let f = h - h.floor();
    let q = (1.0 - f) * 255.0;
    let t = f * 255.0;
    let (r, g, b) = match sector % 6 {
        0 => (255.0, t, 0.0),
        1 => (q, 255.0, 0.0),
        2 => (0.0, 255.0, t),
        3 => (0.0, q, 255.0),
        4 => (t, 0.0, 255.0),
        _ => (255.0, 0.0, q),
    };
    RgbColor {
        r: r.round().clamp(0.0, 255.0) as u8,
        g: g.round().clamp(0.0, 255.0) as u8,
        b: b.round().clamp(0.0, 255.0) as u8,
    }
}

/// Smooth cool-cyan -> emerald -> amber -> coral-red gradient from max CPU/GPU temperature.
pub fn thermal_frame_color(temp_c: u8) -> RgbColor {
    let t = temp_c as f64;
    let lerp = |a: f64, b: f64, f: f64| -> u8 { (a + (b - a) * f.clamp(0.0, 1.0)).round() as u8 };
    if t <= 45.0 {
        RgbColor { r: 0, g: 220, b: 255 }
    } else if t <= 62.0 {
        let f = (t - 45.0) / 17.0;
        RgbColor {
            r: lerp(0.0, 50.0, f),
            g: lerp(220.0, 245.0, f),
            b: lerp(255.0, 95.0, f),
        }
    } else if t <= 78.0 {
        let f = (t - 62.0) / 16.0;
        RgbColor {
            r: lerp(50.0, 255.0, f),
            g: lerp(245.0, 175.0, f),
            b: lerp(95.0, 0.0, f),
        }
    } else {
        let f = (t - 78.0) / 12.0;
        RgbColor {
            r: 255,
            g: lerp(175.0, 32.0, f),
            b: lerp(0.0, 28.0, f),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardState {
    pub brightness: u8,
    pub color: RgbColor,
    pub cc_scale: bool,
    pub effect: KeyboardEffect,
    #[serde(default)]
    pub effect_speed: EffectSpeed,
    pub timeout_secs: u16, // 0 = disabled
}

impl Default for KeyboardState {
    fn default() -> Self {
        Self {
            brightness: 191,
            color: RgbColor { r: 0, g: 255, b: 200 },
            cc_scale: false,
            effect: KeyboardEffect::Static,
            effect_speed: EffectSpeed::Medium,
            timeout_secs: 30,
        }
    }
}

pub fn parse_brightness_arg(s: &str) -> Result<u8> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" | "p0" => Ok(0),
        "low" | "p1" => Ok(47),
        "med" | "medium" | "p2" => Ok(95),
        "high" | "p3" => Ok(143),
        "max" | "p4" => Ok(191),
        "full" => Ok(255),
        raw => raw
            .parse::<u8>()
            .map_err(|_| AcerError::Validation(format!("brightness must be preset or 0..=255 (got '{raw}')"))),
    }
}

pub fn set_brightness<E: EcTransport>(ec: &mut EcClient<E>, level: u8) -> Result<()> {
    ec.mailbox_exec(
        EC_CMD_KEYBOARD_LIGHT,
        &[(EC_MAILBOX_FDAT, 0x06), (EC_MAILBOX_FBUF, level)],
    )
}

/// Applies static `KBType=6` color using hardware-verified **BRG** register order:
/// `0xF9=0x03`, `0xFA=B`, `0xFB=R`, `0xFC=G`, `0xFD=0x00`, `0xF8=0xCA`.
pub fn set_rgb_static<E: EcTransport>(
    ec: &mut EcClient<E>,
    color: RgbColor,
    cc_scale: bool,
) -> Result<RgbColor> {
    let hw = if cc_scale { color.scaled_for_cc() } else { color };
    ec.mailbox_exec(
        EC_CMD_KEYBOARD_LIGHT,
        &[
            (EC_MAILBOX_FDAT, 0x03),
            (EC_MAILBOX_FBUF, hw.b),
            (EC_MAILBOX_FBF1, hw.r),
            (EC_MAILBOX_FBF2, hw.g),
            (EC_MAILBOX_FBF3, 0x00),
        ],
    )?;
    Ok(hw)
}

pub fn set_rgb_breath<E: EcTransport>(ec: &mut EcClient<E>) -> Result<()> {
    ec.mailbox_exec(
        EC_CMD_KEYBOARD_LIGHT,
        &[
            (EC_MAILBOX_FDAT, 0x0F),
            (EC_MAILBOX_FBUF, 0x07),
            (EC_MAILBOX_FBF1, 0x10),
            (EC_MAILBOX_FBF2, 0x00),
            (EC_MAILBOX_FBF3, 0x00),
        ],
    )
}

pub fn validate_timeout(secs: u16) -> Result<u16> {
    if secs == 0 || secs >= 5 {
        Ok(secs)
    } else {
        Err(AcerError::Validation(format!(
            "idle timeout must be 0 (off) or 5..=65535 seconds (got {secs})"
        )))
    }
}

pub fn set_idle_timeout<E: EcTransport>(ec: &mut EcClient<E>, secs: u16) -> Result<()> {
    let secs = validate_timeout(secs)?;
    let (en, hi, lo) = if secs == 0 {
        (0x00, 0x00, 0x00)
    } else {
        let [hi, lo] = secs.to_be_bytes();
        (0xFF, hi, lo)
    };
    ec.mailbox_exec(
        EC_CMD_KEYBOARD_TIMEOUT,
        &[
            (EC_MAILBOX_FDAT, en),
            (EC_MAILBOX_FBUF, hi),
            (EC_MAILBOX_FBF1, lo),
        ],
    )
}
