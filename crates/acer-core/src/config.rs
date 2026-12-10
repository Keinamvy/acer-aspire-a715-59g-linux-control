use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{AcerError, Result};
use crate::fan::FanCurve;
use crate::keyboard::KeyboardState;
use crate::power::PowerProfile;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/acer-control/config.toml";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PowerConfig {
    pub profile: PowerProfile,
    pub custom_gpu_watts: Option<u32>,
    pub custom_pl1_watts: Option<u32>,
    pub custom_pl2_watts: Option<u32>,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            profile: PowerProfile::Entertainment,
            custom_gpu_watts: None,
            custom_pl1_watts: None,
            custom_pl2_watts: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanConfig {
    pub mode: String,
    pub offset_pct: u8,
    pub cpu_curve: FanCurve,
    pub gpu_curve: FanCurve,
}

impl Default for FanConfig {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            offset_pct: 0,
            cpu_curve: FanCurve::default_cpu(),
            gpu_curve: FanCurve::default_gpu(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryConfig {
    pub flexicharger_enabled: bool,
    pub start_pct: u8,
    pub stop_pct: u8,
}

impl Default for BatteryConfig {
    fn default() -> Self {
        Self {
            flexicharger_enabled: false,
            start_pct: 60,
            stop_pct: 80,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeripheralsConfig {
    pub webcam: Option<bool>,
    pub touchpad: Option<bool>,
    pub wake_on_lid: Option<bool>,
    pub clamshell_mode: bool,
    pub win_lock: Option<bool>,
    pub fn_swap: Option<bool>,
    pub fn_lock: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    pub version: u32,
    pub apply_on_boot: bool,
    #[serde(default)]
    pub power: PowerConfig,
    #[serde(default)]
    pub fan: FanConfig,
    #[serde(default)]
    pub keyboard: KeyboardState,
    #[serde(default)]
    pub battery: BatteryConfig,
    #[serde(default)]
    pub peripherals: PeripheralsConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 2,
            apply_on_boot: true,
            power: PowerConfig::default(),
            fan: FanConfig::default(),
            keyboard: KeyboardState::default(),
            battery: BatteryConfig::default(),
            peripherals: PeripheralsConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn load_or_default(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| AcerError::Config(format!("read {}: {e}", path.display())))?;
        toml::from_str::<Self>(&raw)
            .map_err(|e| AcerError::Config(format!("parse {}: {e}", path.display())))
    }

    pub fn save_atomic(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| AcerError::Config(format!("mkdir {}: {e}", parent.display())))?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| AcerError::Config(format!("serialize TOML: {e}")))?;

        let tmp = path.with_extension("toml.tmp");
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp)
                .map_err(|e| AcerError::Config(format!("open tmp {}: {e}", tmp.display())))?;
            file.write_all(body.as_bytes())
                .map_err(|e| AcerError::Config(format!("write tmp {}: {e}", tmp.display())))?;
            file.sync_all()
                .map_err(|e| AcerError::Config(format!("fsync tmp {}: {e}", tmp.display())))?;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o644));
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            AcerError::Config(format!("rename {} -> {}: {e}", tmp.display(), path.display()))
        })
    }
}
