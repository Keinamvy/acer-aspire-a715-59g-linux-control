use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ec::{EcClient, EcTransport, EC_MAILBOX_FBUF, EC_MAILBOX_FDAT};
use crate::error::{AcerError, Result};
use crate::sysfs::{GPU_AUDIO_PCI_DEV, GPU_PCI_DEV, RAPL_MMIO_DIR, RAPL_MSR_DIR, SysfsTransport};

pub const EC_REG_APRD: u8 = 0xEB;
pub const EC_REG_PL1T_LO: u8 = 0xF0;
pub const EC_REG_PL2T_LO: u8 = 0xF2;
pub const EC_REG_TAUT: u8 = 0xF4;
pub const EC_CMD_POWER_PROFILE: u8 = 0xD8;

/// Hardware OEM AC brick ceiling: 135W max combined draw.
pub const AC_BRICK_WATTS: u32 = 135;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerProfile {
    Entertainment,
    Performance,
    Quiet,
    PowerSaving,
}

impl PowerProfile {
    pub fn from_ec_byte(b: u8) -> Option<Self> {
        match b {
            0x00 => Some(Self::Entertainment),
            0x01 => Some(Self::Performance),
            0x02 => Some(Self::Quiet),
            0x03 => Some(Self::PowerSaving),
            _ => None,
        }
    }

    pub fn from_name(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "entertainment" | "balanced" | "ent" => Ok(Self::Entertainment),
            "performance" | "perf" => Ok(Self::Performance),
            "quiet" | "silent" => Ok(Self::Quiet),
            "powersaving" | "power-saving" | "power_saving" | "saving" | "eco" | "saver" => {
                Ok(Self::PowerSaving)
            }
            other => Err(AcerError::Validation(format!(
                "unknown power profile '{other}'"
            ))),
        }
    }

    pub fn to_ec_byte(self) -> u8 {
        match self {
            Self::Entertainment => 0x00,
            Self::Performance => 0x01,
            Self::Quiet => 0x02,
            Self::PowerSaving => 0x03,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Entertainment => "Entertainment",
            Self::Performance => "Performance",
            Self::Quiet => "Quiet",
            Self::PowerSaving => "Power Saving",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Entertainment => "entertainment",
            Self::Performance => "performance",
            Self::Quiet => "quiet",
            Self::PowerSaving => "powersaving",
        }
    }

    pub fn os_profile(self) -> &'static str {
        match self {
            Self::Entertainment => "balanced",
            Self::Performance => "performance",
            Self::Quiet | Self::PowerSaving => "power-saver",
        }
    }

    /// Returns `(PL1_watts, PL2_watts)`.
    /// Performance caps PL1 at `60W` max to prevent 90W thermal throttling.
    pub fn oem_cpu_watts(self) -> (u32, u32) {
        match self {
            Self::Entertainment => (45, 115),
            Self::Performance => (60, 115),
            Self::Quiet | Self::PowerSaving => (15, 30),
        }
    }

    /// Default dGPU power cap enforcing the 135W brick rule:
    /// full 75W dGPU is only active in Entertainment (45W CPU + 75W GPU = 120W <= 135W).
    /// Performance runs 60W CPU PL1 + 60W dGPU = 120W <= 135W.
    pub fn default_gpu_watts(self) -> Option<u32> {
        match self {
            Self::Entertainment => Some(75),
            Self::Performance => Some(60),
            Self::Quiet => Some(25),
            Self::PowerSaving => None,
        }
    }

    /// Maximum allowable dGPU power cap under the active CPU profile.
    pub fn max_gpu_watts(self) -> u32 {
        match self {
            Self::Entertainment => 75,
            Self::Performance => 60, // Locked <=60W in Performance; 75W is Entertainment-only
            Self::Quiet => 35,
            Self::PowerSaving => 0,
        }
    }

    /// Validates user-supplied CPU PL1 ceiling against per-profile thermal limits.
    pub fn validate_cpu_pl1_watts(self, pl1_watts: u32) -> Result<u32> {
        if !(1..=250).contains(&pl1_watts) {
            return Err(AcerError::Validation(format!(
                "PL1 watts must be within 1..=250W (got {pl1_watts}W)"
            )));
        }
        if self == Self::Performance && pl1_watts > 60 {
            return Err(AcerError::Validation(format!(
                "Performance CPU PL1 is capped at 60W max to prevent thermal throttling (got {pl1_watts}W)"
            )));
        }
        Ok(pl1_watts)
    }

    /// Whether manual fan control is locked by EC ROM/Flash policy.
    pub fn locks_fan_control(self) -> bool {
        matches!(self, Self::Quiet | Self::PowerSaving)
    }

    /// Validates user-supplied GPU/CPU power caps against the 135W adapter rule.
    pub fn validate_gpu_watts(self, watts: u32, cpu_pl1_watts: u32) -> Result<u32> {
        if self == Self::PowerSaving {
            return Err(AcerError::Validation(
                "dGPU cannot have an active watt cap in Power Saving (D3cold)".into(),
            ));
        }
        if watts == 75 && self != Self::Entertainment {
            return Err(AcerError::Validation(format!(
                "75W dGPU draw is only permitted in Entertainment mode (135W AC brick limit; active={})",
                self.label()
            )));
        }
        let max_allowed = self.max_gpu_watts();
        if watts > max_allowed {
            return Err(AcerError::Validation(format!(
                "requested {watts}W GPU exceeds {} max ({max_allowed}W) under 135W brick budget",
                self.label()
            )));
        }
        if watts < 15 {
            return Err(AcerError::Validation(format!(
                "dGPU cap {watts}W is below minimum 15W"
            )));
        }
        if cpu_pl1_watts + watts > AC_BRICK_WATTS {
            return Err(AcerError::Validation(format!(
                "combined CPU PL1 ({cpu_pl1_watts}W) + dGPU ({watts}W) exceeds {AC_BRICK_WATTS}W brick safety budget"
            )));
        }
        Ok(watts)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeciTelemetry {
    pub pl1_watts: f32,
    pub pl1_enabled: bool,
    pub pl2_watts: f32,
    pub pl2_enabled: bool,
    pub taut: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaplLimits {
    pub msr_pl1_watts: Option<f32>,
    pub msr_pl2_watts: Option<f32>,
    pub mmio_pl1_watts: Option<f32>,
    pub mmio_pl2_watts: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuStatus {
    pub present: bool,
    pub runtime_status: String,
    pub power_control: String,
    pub limit_watts: Option<f32>,
    pub max_watts: Option<f32>,
    pub draw_watts: Option<f32>,
    pub temp_c: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PowerStatus {
    pub profile: Option<PowerProfile>,
    pub profile_raw: u8,
    pub peci: PeciTelemetry,
    pub rapl: RaplLimits,
    pub gpu: GpuStatus,
}

#[derive(Debug, Clone, Default)]
pub struct ApplyPowerOptions {
    pub pl1_override: Option<u32>,
    pub pl2_override: Option<u32>,
    pub gpu_watts_override: Option<u32>,
    pub sync_rapl: bool,
    pub sync_os: bool,
}

impl ApplyPowerOptions {
    pub fn standard() -> Self {
        Self {
            pl1_override: None,
            pl2_override: None,
            gpu_watts_override: None,
            sync_rapl: true,
            sync_os: true,
        }
    }
}

pub fn read_peci_from_ram(ram: &[u8; 256]) -> PeciTelemetry {
    let p1 = u16::from_le_bytes([ram[EC_REG_PL1T_LO as usize], ram[EC_REG_PL1T_LO as usize + 1]]);
    let p2 = u16::from_le_bytes([ram[EC_REG_PL2T_LO as usize], ram[EC_REG_PL2T_LO as usize + 1]]);
    let taut = ram[EC_REG_TAUT as usize];
    PeciTelemetry {
        pl1_watts: ((p1 & 0x7FFF) as f32) / 8.0,
        pl1_enabled: ((p1 >> 15) & 1) == 1,
        pl2_watts: ((p2 & 0x7FFF) as f32) / 8.0,
        pl2_enabled: ((p2 >> 15) & 1) == 1,
        taut,
    }
}

pub fn read_power_status<E: EcTransport, S: SysfsTransport>(
    ec: &mut EcClient<E>,
    sysfs: &S,
) -> Result<PowerStatus> {
    let ram = ec.read_all()?;
    let peci = read_peci_from_ram(&ram);

    let profile_raw = if ec.transport.is_live_ec() {
        ec.mailbox_exec(EC_CMD_POWER_PROFILE, &[(EC_MAILBOX_FDAT, 0x00)])?;
        ec.read_byte(EC_MAILBOX_FBUF)?
    } else {
        0x00
    };
    let profile = PowerProfile::from_ec_byte(profile_raw);

    let rapl = RaplLimits {
        msr_pl1_watts: read_uw_watts(sysfs, &format!("{RAPL_MSR_DIR}/constraint_0_power_limit_uw")),
        msr_pl2_watts: read_uw_watts(sysfs, &format!("{RAPL_MSR_DIR}/constraint_1_power_limit_uw")),
        mmio_pl1_watts: read_uw_watts(sysfs, &format!("{RAPL_MMIO_DIR}/constraint_0_power_limit_uw")),
        mmio_pl2_watts: read_uw_watts(sysfs, &format!("{RAPL_MMIO_DIR}/constraint_1_power_limit_uw")),
    };

    let gpu = read_gpu_status(sysfs);

    Ok(PowerStatus {
        profile,
        profile_raw,
        peci,
        rapl,
        gpu,
    })
}

/// D3cold-safe GPU telemetry reader: NEVER runs `nvidia-smi` when `runtime_status == "suspended"`.
pub fn read_gpu_status<S: SysfsTransport>(sysfs: &S) -> GpuStatus {
    let dev = Path::new(GPU_PCI_DEV);
    if !sysfs.exists(dev) {
        return GpuStatus {
            present: false,
            runtime_status: "absent".into(),
            power_control: "n/a".into(),
            limit_watts: None,
            max_watts: None,
            draw_watts: None,
            temp_c: None,
        };
    }
    let runtime_status = sysfs
        .read_to_string(&dev.join("power/runtime_status"))
        .unwrap_or_else(|_| "unknown".into());
    let power_control = sysfs
        .read_to_string(&dev.join("power/control"))
        .unwrap_or_else(|_| "unknown".into());

    if runtime_status == "suspended" {
        return GpuStatus {
            present: true,
            runtime_status,
            power_control,
            limit_watts: None,
            max_watts: None,
            draw_watts: None,
            temp_c: None,
        };
    }

    let smi = sysfs.nvidia_smi_query().unwrap_or_default();
    GpuStatus {
        present: true,
        runtime_status,
        power_control,
        limit_watts: smi.limit_watts,
        max_watts: smi.max_watts,
        draw_watts: smi.draw_watts,
        temp_c: smi.temp_c,
    }
}

pub fn apply_power_profile<E: EcTransport, S: SysfsTransport>(
    ec: &mut EcClient<E>,
    sysfs: &mut S,
    profile: PowerProfile,
    opts: &ApplyPowerOptions,
) -> Result<()> {
    let (oem_pl1, oem_pl2) = profile.oem_cpu_watts();
    let pl1_w = profile.validate_cpu_pl1_watts(opts.pl1_override.unwrap_or(oem_pl1))?;
    let pl2_w = opts.pl2_override.unwrap_or(oem_pl2);
    if !(1..=250).contains(&pl2_w) {
        return Err(AcerError::Validation(format!(
            "PL2 watts must be within 1..=250W (got {pl2_w}W)"
        )));
    }

    // Validate GPU watts under the 135W brick rule BEFORE modifying any EC state!
    let target_gpu_watts = match (profile, opts.gpu_watts_override) {
        (PowerProfile::PowerSaving, Some(_)) => {
            return Err(AcerError::Validation(
                "cannot specify GPU watt limit in Power Saving (D3cold) mode".into(),
            ));
        }
        (_, Some(req_w)) => Some(profile.validate_gpu_watts(req_w, pl1_w)?),
        (_, None) => profile.default_gpu_watts(),
    };

    // Step 1: EC[0xEB] |= 0x40 (APRD=1) and ECMD 0xD8 write.
    let aprd = ec.read_byte(EC_REG_APRD)?;
    ec.write_byte(EC_REG_APRD, aprd | 0x40)?;
    ec.mailbox_exec(
        EC_CMD_POWER_PROFILE,
        &[
            (EC_MAILBOX_FDAT, 0x01),
            (EC_MAILBOX_FBUF, profile.to_ec_byte()),
        ],
    )?;

    // Step 2: Intel RAPL limits (MSR + MMIO)
    if opts.sync_rapl {
        let pl1_uw = (pl1_w * 1_000_000).to_string();
        let pl2_uw = (pl2_w * 1_000_000).to_string();
        for dir in [RAPL_MSR_DIR, RAPL_MMIO_DIR] {
            if sysfs.exists(Path::new(dir)) {
                let p0 = Path::new(dir).join("constraint_0_power_limit_uw");
                let p1 = Path::new(dir).join("constraint_1_power_limit_uw");
                if sysfs.exists(&p0) {
                    let _ = sysfs.write_string(&p0, &pl1_uw);
                }
                if sysfs.exists(&p1) {
                    let _ = sysfs.write_string(&p1, &pl2_uw);
                }
            }
        }
    }

    // Step 3: OS powerprofilesctl
    if opts.sync_os {
        let _ = sysfs.set_power_profiles_daemon(profile.os_profile());
    }

    // Step 4: dGPU PCI Runtime PM + nvidia-smi (D3cold-guarded)
    let gpu_dev = Path::new(GPU_PCI_DEV);
    let gpu_audio = Path::new(GPU_AUDIO_PCI_DEV);
    if profile == PowerProfile::PowerSaving {
        if sysfs.exists(gpu_dev) {
            let rt = sysfs
                .read_to_string(&gpu_dev.join("power/runtime_status"))
                .unwrap_or_default();
            if rt != "suspended" {
                let _ = sysfs.nvidia_smi_disable_persistence();
            }
            let _ = sysfs.write_string(&gpu_dev.join("power/control"), "auto");
        }
        if sysfs.exists(gpu_audio) {
            let _ = sysfs.write_string(&gpu_audio.join("power/control"), "auto");
        }
    } else {
        if sysfs.exists(gpu_dev) {
            let _ = sysfs.write_string(&gpu_dev.join("power/control"), "on");
        }
        if let Some(w) = target_gpu_watts
            && sysfs.exists(gpu_dev)
        {
            let _ = sysfs.nvidia_smi_set_power_limit(w);
        }
    }

    Ok(())
}

fn read_uw_watts<S: SysfsTransport>(sysfs: &S, path: &str) -> Option<f32> {
    let raw = sysfs.read_to_string(Path::new(path)).ok()?;
    let uw = raw.parse::<u64>().ok()?;
    Some((uw as f32) / 1_000_000.0)
}
