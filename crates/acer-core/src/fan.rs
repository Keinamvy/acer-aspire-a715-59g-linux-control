use serde::{Deserialize, Serialize};

use crate::ec::{EcClient, EcTransport, EC_MAILBOX_FBUF, EC_MAILBOX_FDAT};
use crate::error::{AcerError, Result};
use crate::power::PowerProfile;

pub const EC_REG_TEMP_CPU: u8 = 0x07;
pub const EC_REG_TEMP_AC1: u8 = 0x08;
pub const EC_REG_TEMP_VR: u8 = 0x0A;
pub const EC_REG_TEMP_GPU: u8 = 0x0B;

pub const EC_REG_DUTY_CPU: u8 = 0xCE;
pub const EC_REG_DUTY_GPU: u8 = 0xCF;
pub const EC_REG_TACH_CPU_HI: u8 = 0xD0;
pub const EC_REG_TACH_GPU_HI: u8 = 0xD2;

pub const EC_REG_AIRP: u8 = 0xD9;
pub const EC_REG_FAN_POLICY: u8 = 0xDC;
pub const EC_REG_FAN_OFFSET: u8 = 0xE7;

pub const EC_CMD_FAN_MODE: u8 = 0xD7;
pub const EC_CMD_FAN_RESET: u8 = 0xD9;

pub const XRAM_CPU_CURVE_BASE: u16 = 0x038C;
pub const XRAM_GPU_CURVE_BASE: u16 = 0x039A;
pub const XRAM_KB_TYPE: u16 = 0x038B;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FanMode {
    Auto,
    PerfAuto,
    SilentAuto,
    Max,
    Custom,
    MaxQ,
    Mode7,
    Slow,
    Unknown(u8),
}

impl FanMode {
    pub fn from_ec_byte(b: u8) -> Self {
        match b {
            0x02 => Self::Auto,
            0x08 => Self::PerfAuto,
            0x80 => Self::SilentAuto,
            0x10 => Self::Max,
            0x04 => Self::Custom,
            0x01 => Self::MaxQ,
            0x20 => Self::Mode7,
            0x40 => Self::Slow,
            other => Self::Unknown(other),
        }
    }

    pub fn from_name(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "perf-auto" | "perf_auto" | "mode2" => Ok(Self::PerfAuto),
            "max" | "full" => Ok(Self::Max),
            "custom" => Ok(Self::Custom),
            "maxq" => Ok(Self::MaxQ),
            "mode7" => Ok(Self::Mode7),
            "silent" | "slow" | "noiseless" => Ok(Self::Slow),
            other => Err(AcerError::Validation(format!("unknown fan mode '{other}'"))),
        }
    }

    pub fn to_ec_byte(self) -> Result<u8> {
        match self {
            Self::Auto => Ok(0x02),
            Self::PerfAuto => Ok(0x08),
            Self::Max => Ok(0x10),
            Self::Custom => Ok(0x04),
            Self::MaxQ => Ok(0x01),
            Self::Mode7 => Ok(0x20),
            Self::Slow => Ok(0x40),
            Self::SilentAuto => Err(AcerError::Validation(
                "Silent-Auto (0x80) is read-only EC state in Quiet mode".into(),
            )),
            Self::Unknown(b) => Ok(b),
        }
    }

    pub fn is_auto_family(self) -> bool {
        matches!(self, Self::Auto | Self::PerfAuto | Self::SilentAuto)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::PerfAuto => "Perf-Auto",
            Self::SilentAuto => "Silent-Auto",
            Self::Max => "Max",
            Self::Custom => "Custom",
            Self::MaxQ => "MaxQ",
            Self::Mode7 => "Mode7",
            Self::Slow => "Silent",
            Self::Unknown(_) => "Custom/Flags",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurveNode {
    pub temp_c: u8,
    pub duty_pct: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanCurve {
    pub nodes: [CurveNode; 4],
}

impl Default for FanCurve {
    fn default() -> Self {
        Self::default_cpu()
    }
}

impl FanCurve {
    pub fn default_cpu() -> Self {
        Self {
            nodes: [
                CurveNode { temp_c: 45, duty_pct: 28 },
                CurveNode { temp_c: 60, duty_pct: 50 },
                CurveNode { temp_c: 80, duty_pct: 66 },
                CurveNode { temp_c: 100, duty_pct: 100 },
            ],
        }
    }

    pub fn default_gpu() -> Self {
        Self {
            nodes: [
                CurveNode { temp_c: 45, duty_pct: 28 },
                CurveNode { temp_c: 60, duty_pct: 58 },
                CurveNode { temp_c: 80, duty_pct: 66 },
                CurveNode { temp_c: 99, duty_pct: 100 },
            ],
        }
    }

    /// Validates monotonicity and bounds matching `fan.sh::validate_curve_nodes`.
    pub fn validate(&self) -> Result<()> {
        let [n1, n2, n3, n4] = self.nodes;
        if !(n1.temp_c >= 30
            && n1.temp_c < n2.temp_c
            && n2.temp_c < n3.temp_c
            && n3.temp_c < n4.temp_c
            && n4.temp_c <= 100)
        {
            return Err(AcerError::Validation(format!(
                "fan curve temperatures must strictly increase within 30..=100C (got {}, {}, {}, {})",
                n1.temp_c, n2.temp_c, n3.temp_c, n4.temp_c
            )));
        }
        if !(n1.duty_pct <= n2.duty_pct
            && n2.duty_pct <= n3.duty_pct
            && n3.duty_pct <= n4.duty_pct
            && n4.duty_pct > 0
            && n4.duty_pct <= 100)
        {
            return Err(AcerError::Validation(format!(
                "fan curve duties must be non-decreasing within 0..=100% with T4>0 (got {}, {}, {}, {})",
                n1.duty_pct, n2.duty_pct, n3.duty_pct, n4.duty_pct
            )));
        }
        Ok(())
    }

    /// Updates editable middle nodes `[1]` and `[2]` while keeping firmware anchors `[0]` and `[3]`.
    pub fn with_middle_nodes(&self, t2: u8, d2: u8, t3: u8, d3: u8) -> Result<Self> {
        let mut updated = self.clone();
        updated.nodes[1] = CurveNode { temp_c: t2, duty_pct: d2 };
        updated.nodes[2] = CurveNode { temp_c: t3, duty_pct: d3 };
        updated.nodes[3] = CurveNode { temp_c: 100, duty_pct: 100 };
        updated.validate()?;
        Ok(updated)
    }

    /// Computes EC XRAM slopes `(R12, R23, R34)` using `round((d_next - d_cur) * 408 / (t_next - t_cur))`.
    pub fn slopes_be16(&self) -> Result<[u16; 3]> {
        self.validate()?;
        let mut out = [0u16; 3];
        for i in 0..3 {
            let dt = (self.nodes[i + 1].temp_c - self.nodes[i].temp_c) as i32;
            let dd = (self.nodes[i + 1].duty_pct - self.nodes[i].duty_pct) as i32;
            let num = dd * 408 + dt / 2;
            out[i] = (num / dt).clamp(0, u16::MAX as i32) as u16;
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanStatus {
    pub cpu_temp_c: u8,
    pub ac1_temp_c: u8,
    pub vr_temp_c: u8,
    pub gpu_temp_c: u8,
    pub cpu_duty_raw: u8,
    pub cpu_duty_pct: u8,
    pub gpu_duty_raw: u8,
    pub gpu_duty_pct: u8,
    pub cpu_rpm: u32,
    pub gpu_rpm: u32,
    pub fan_offset_raw: u8,
    pub fan_offset_pct: u8,
    pub mode: FanMode,
    pub mode_raw: u8,
    pub ec_airp: u8,
    pub ec_policy: u8,
    pub locked_by_profile: bool,
    pub cpu_curve: FanCurve,
    pub gpu_curve: FanCurve,
}

pub fn raw_duty_to_pct(raw: u8) -> u8 {
    (((raw as u16) * 100 + 127) / 255) as u8
}

pub fn pct_to_raw_duty(pct: u8) -> u8 {
    (((pct.min(100) as u16) * 255 + 50) / 100) as u8
}

pub fn tach_raw_to_rpm(raw: u16) -> u32 {
    if raw == 0 {
        0
    } else {
        (2_156_250 + (raw as u32) / 2) / (raw as u32)
    }
}

pub fn read_fan_status<E: EcTransport>(
    ec: &mut EcClient<E>,
    active_profile: Option<PowerProfile>,
) -> Result<FanStatus> {
    let ram = ec.read_all()?;
    let cpu_temp_c = ram[EC_REG_TEMP_CPU as usize];
    let ac1_temp_c = ram[EC_REG_TEMP_AC1 as usize];
    let vr_temp_c = ram[EC_REG_TEMP_VR as usize];
    let gpu_temp_c = ram[EC_REG_TEMP_GPU as usize];

    let cpu_duty_raw = ram[EC_REG_DUTY_CPU as usize];
    let gpu_duty_raw = ram[EC_REG_DUTY_GPU as usize];
    let cpu_tach = u16::from_be_bytes([ram[EC_REG_TACH_CPU_HI as usize], ram[EC_REG_TACH_CPU_HI as usize + 1]]);
    let gpu_tach = u16::from_be_bytes([ram[EC_REG_TACH_GPU_HI as usize], ram[EC_REG_TACH_GPU_HI as usize + 1]]);

    let fan_offset_raw = ram[EC_REG_FAN_OFFSET as usize];
    let ec_airp = ram[EC_REG_AIRP as usize];
    let ec_policy = ram[EC_REG_FAN_POLICY as usize];

    let mode_raw = if ec.transport.is_live_ec() {
        ec.mailbox_exec(EC_CMD_FAN_MODE, &[(EC_MAILBOX_FDAT, 0x00)])?;
        ec.read_byte(EC_MAILBOX_FBUF)?
    } else {
        0x02
    };
    let mode = FanMode::from_ec_byte(mode_raw);

    let locked_by_profile = active_profile.is_some_and(PowerProfile::locks_fan_control)
        || ec_policy == 0x1A
        || mode == FanMode::SilentAuto;

    let cpu_curve = read_curve_xram(ec, XRAM_CPU_CURVE_BASE).unwrap_or_else(|_| FanCurve::default_cpu());
    let gpu_curve = read_curve_xram(ec, XRAM_GPU_CURVE_BASE).unwrap_or_else(|_| FanCurve::default_gpu());

    Ok(FanStatus {
        cpu_temp_c,
        ac1_temp_c,
        vr_temp_c,
        gpu_temp_c,
        cpu_duty_raw,
        cpu_duty_pct: raw_duty_to_pct(cpu_duty_raw),
        gpu_duty_raw,
        gpu_duty_pct: raw_duty_to_pct(gpu_duty_raw),
        cpu_rpm: tach_raw_to_rpm(cpu_tach),
        gpu_rpm: tach_raw_to_rpm(gpu_tach),
        fan_offset_raw,
        fan_offset_pct: raw_duty_to_pct(fan_offset_raw),
        mode,
        mode_raw,
        ec_airp,
        ec_policy,
        locked_by_profile,
        cpu_curve,
        gpu_curve,
    })
}

pub fn read_curve_xram<E: EcTransport>(ec: &mut EcClient<E>, base_addr: u16) -> Result<FanCurve> {
    if !ec.transport.is_live_ec() {
        return Ok(if base_addr == XRAM_CPU_CURVE_BASE {
            FanCurve::default_cpu()
        } else {
            FanCurve::default_gpu()
        });
    }
    let ts = ec.xram_read_bytes(base_addr, 4)?;
    let ds = ec.xram_read_bytes(base_addr + 4, 4)?;
    let curve = FanCurve {
        nodes: [
            CurveNode { temp_c: ts[0], duty_pct: raw_duty_to_pct(ds[0]) },
            CurveNode { temp_c: ts[1], duty_pct: raw_duty_to_pct(ds[1]) },
            CurveNode { temp_c: ts[2], duty_pct: raw_duty_to_pct(ds[2]) },
            CurveNode { temp_c: ts[3], duty_pct: raw_duty_to_pct(ds[3]) },
        ],
    };
    curve.validate()?;
    Ok(curve)
}

fn ensure_unlocked<E: EcTransport>(ec: &EcClient<E>, profile: Option<PowerProfile>) -> Result<()> {
    let policy = ec.read_byte(EC_REG_FAN_POLICY).unwrap_or(0);
    if profile.is_some_and(PowerProfile::locks_fan_control) || policy == 0x1A {
        return Err(AcerError::ProfileLocked(
            "switch to Entertainment or Performance to edit fan controls".into(),
        ));
    }
    Ok(())
}

pub fn set_fan_mode<E: EcTransport>(
    ec: &mut EcClient<E>,
    active_profile: Option<PowerProfile>,
    mode: FanMode,
) -> Result<()> {
    ensure_unlocked(ec, active_profile)?;
    let byte = mode.to_ec_byte()?;
    ec.mailbox_exec(EC_CMD_FAN_MODE, &[(EC_MAILBOX_FDAT, byte)])
}

pub fn reset_fan_curve<E: EcTransport>(
    ec: &mut EcClient<E>,
    active_profile: Option<PowerProfile>,
) -> Result<()> {
    ensure_unlocked(ec, active_profile)?;
    ec.mailbox_exec(EC_CMD_FAN_RESET, &[])
}

pub fn set_fan_offset<E: EcTransport>(
    ec: &mut EcClient<E>,
    active_profile: Option<PowerProfile>,
    pct: u8,
) -> Result<()> {
    ensure_unlocked(ec, active_profile)?;
    if pct > 100 {
        return Err(AcerError::Validation(format!(
            "fan offset pct must be 0..=100 (got {pct})"
        )));
    }
    ec.write_byte(EC_REG_FAN_OFFSET, pct_to_raw_duty(pct))
}

pub fn apply_custom_curves<E: EcTransport>(
    ec: &mut EcClient<E>,
    active_profile: Option<PowerProfile>,
    cpu_curve: &FanCurve,
    gpu_curve: &FanCurve,
) -> Result<()> {
    ensure_unlocked(ec, active_profile)?;
    program_single_curve(ec, XRAM_CPU_CURVE_BASE, cpu_curve)?;
    program_single_curve(ec, XRAM_GPU_CURVE_BASE, gpu_curve)?;
    ec.mailbox_exec(EC_CMD_FAN_MODE, &[(EC_MAILBOX_FDAT, FanMode::Custom.to_ec_byte()?)])
}

fn program_single_curve<E: EcTransport>(
    ec: &mut EcClient<E>,
    base_addr: u16,
    curve: &FanCurve,
) -> Result<()> {
    let slopes = curve.slopes_be16()?;
    let n = curve.nodes;
    let d1_raw = pct_to_raw_duty(n[0].duty_pct);
    let d2_raw = pct_to_raw_duty(n[1].duty_pct);
    let d3_raw = pct_to_raw_duty(n[2].duty_pct);
    let d4_raw = 255u8;

    let words = [
        (0u16, n[0].temp_c, n[1].temp_c),
        (2, n[2].temp_c, n[3].temp_c),
        (4, d1_raw, d2_raw),
        (6, d3_raw, d4_raw),
        (8, ((slopes[0] >> 8) & 0xFF) as u8, (slopes[0] & 0xFF) as u8),
        (10, ((slopes[1] >> 8) & 0xFF) as u8, (slopes[1] & 0xFF) as u8),
        (12, ((slopes[2] >> 8) & 0xFF) as u8, (slopes[2] & 0xFF) as u8),
    ];

    for (off, b0, b1) in words {
        ec.xram_write_word(base_addr + off, b0, b1)?;
    }
    Ok(())
}

/// Scans an arbitrary XRAM range via ECMD 0xB1 (`len` up to 4 per read).
pub fn scan_xram<E: EcTransport>(ec: &mut EcClient<E>, start: u16, len: u16) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len as usize);
    let mut offset = 0u16;
    while offset < len {
        let chunk = ((len - offset) as usize).min(4);
        let bytes = ec.xram_read_bytes(start + offset, chunk)?;
        out.extend_from_slice(&bytes);
        offset += chunk as u16;
    }
    Ok(out)
}
