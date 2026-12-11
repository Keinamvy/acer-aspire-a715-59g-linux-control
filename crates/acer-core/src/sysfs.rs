use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::{AcerError, Result};

const NVIDIA_SMI_CACHE_TTL: Duration = Duration::from_millis(1100);

pub const RAPL_MSR_DIR: &str = "/sys/class/powercap/intel-rapl/intel-rapl:0";
pub const RAPL_MMIO_DIR: &str = "/sys/class/powercap/intel-rapl-mmio/intel-rapl-mmio:0";
pub const GPU_PCI_DEV: &str = "/sys/bus/pci/devices/0000:01:00.0";
pub const GPU_AUDIO_PCI_DEV: &str = "/sys/bus/pci/devices/0000:01:00.1";
pub const BAT0_DIR: &str = "/sys/class/power_supply/BAT0";
pub const LID_WAKEUP_PATH: &str = "/sys/devices/LNXSYSTM:00/LNXSYBUS:00/PNP0C0D:00/power/wakeup";
pub const LID_PROC_PATH: &str = "/proc/acpi/button/lid/LID0/state";

#[derive(Debug, Clone, Default)]
pub struct GpuSmiReading {
    pub limit_watts: Option<f32>,
    pub default_watts: Option<f32>,
    pub max_watts: Option<f32>,
    pub draw_watts: Option<f32>,
    pub temp_c: Option<u8>,
}

/// System sysfs, PCI PM, RAPL, input, and nvidia-smi/powerprofilesctl abstraction.
pub trait SysfsTransport: Send {
    fn exists(&self, path: &Path) -> bool;
    fn read_to_string(&self, path: &Path) -> Result<String>;
    fn write_string(&mut self, path: &Path, val: &str) -> Result<()>;
    fn list_input_touchpad_inhibit_paths(&self) -> Vec<PathBuf>;
    fn set_power_profiles_daemon(&mut self, profile: &str) -> Result<()>;
    fn nvidia_smi_query(&self) -> Option<GpuSmiReading>;
    fn nvidia_smi_set_power_limit(&mut self, watts: u32) -> Result<()>;
    fn nvidia_smi_disable_persistence(&mut self) -> Result<()>;
}

pub struct RealSysfs {
    pub dry_run: bool,
    gpu_cache: Mutex<Option<(Instant, GpuSmiReading)>>,
}

impl RealSysfs {
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            gpu_cache: Mutex::new(None),
        }
    }

    fn invalidate_gpu_cache(&self) {
        if let Ok(mut guard) = self.gpu_cache.lock() {
            *guard = None;
        }
    }
}

impl SysfsTransport for RealSysfs {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn read_to_string(&self, path: &Path) -> Result<String> {
        std::fs::read_to_string(path)
            .map(|s| s.trim().to_string())
            .map_err(|e| AcerError::Sysfs(format!("read {}: {e}", path.display())))
    }

    fn write_string(&mut self, path: &Path, val: &str) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        std::fs::write(path, format!("{val}\n"))
            .map_err(|e| AcerError::Sysfs(format!("write '{}' -> {}: {e}", val, path.display())))
    }

    fn list_input_touchpad_inhibit_paths(&self) -> Vec<PathBuf> {
        let mut exact = Vec::new();
        let mut elan = Vec::new();
        let mut tp = Vec::new();
        let Ok(entries) = std::fs::read_dir("/sys/class/input") else {
            return Vec::new();
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name_file = p.join("name");
            let inh_file = p.join("inhibited");
            let Ok(name) = std::fs::read_to_string(&name_file) else {
                continue;
            };
            if !inh_file.exists() {
                continue;
            }
            let has_elan = name.contains("ELAN");
            let has_tp = name.contains("Touchpad");
            if has_elan && has_tp {
                exact.push(inh_file);
            } else if has_elan {
                elan.push(inh_file);
            } else if has_tp {
                tp.push(inh_file);
            }
        }
        exact.extend(elan);
        exact.extend(tp);
        exact
    }

    fn set_power_profiles_daemon(&mut self, profile: &str) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        let _ = Command::new("powerprofilesctl")
            .args(["set", profile])
            .output();
        Ok(())
    }

    fn nvidia_smi_query(&self) -> Option<GpuSmiReading> {
        if let Ok(guard) = self.gpu_cache.lock()
            && let Some((ts, ref cached)) = *guard
            && ts.elapsed() < NVIDIA_SMI_CACHE_TTL
        {
            return Some(cached.clone());
        }
        let out = Command::new("nvidia-smi")
            .args([
                "--query-gpu=power.limit,power.default_limit,power.max_limit,power.draw,temperature.gpu",
                "--format=csv,noheader,nounits",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let line = String::from_utf8_lossy(&out.stdout).lines().next()?.to_string();
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() < 5 {
            return None;
        }
        let reading = GpuSmiReading {
            limit_watts: parts[0].parse::<f32>().ok(),
            default_watts: parts[1].parse::<f32>().ok(),
            max_watts: parts[2].parse::<f32>().ok(),
            draw_watts: parts[3].parse::<f32>().ok(),
            temp_c: parts[4].parse::<u8>().ok(),
        };
        if let Ok(mut guard) = self.gpu_cache.lock() {
            *guard = Some((Instant::now(), reading.clone()));
        }
        Some(reading)
    }

    fn nvidia_smi_set_power_limit(&mut self, watts: u32) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        self.invalidate_gpu_cache();
        let status = Command::new("nvidia-smi")
            .args(["-pl", &watts.to_string()])
            .status()
            .map_err(|e| AcerError::Sysfs(format!("failed to invoke nvidia-smi -pl {watts}: {e}")))?;
        if !status.success() {
            return Err(AcerError::Sysfs(format!(
                "nvidia-smi -pl {watts} exited non-zero"
            )));
        }
        Ok(())
    }

    fn nvidia_smi_disable_persistence(&mut self) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        self.invalidate_gpu_cache();
        let _ = Command::new("nvidia-smi").args(["-pm", "0"]).status();
        Ok(())
    }
}

/// Deterministic in-memory sysfs mock for tests and `--mock` / `--demo` sessions.
pub struct MockSysfs {
    pub files: BTreeMap<PathBuf, String>,
    pub gpu_present: bool,
    pub gpu_limit_watts: Option<u32>,
    pub gpu_persistence_disabled: bool,
    pub os_profile: String,
    pub nvidia_smi_queries: u32,
    pub write_log: Vec<(PathBuf, String)>,
}

impl Default for MockSysfs {
    fn default() -> Self {
        let mut files = BTreeMap::new();
        for dir in [RAPL_MSR_DIR, RAPL_MMIO_DIR] {
            files.insert(PathBuf::from(dir), String::new());
            files.insert(
                PathBuf::from(format!("{dir}/constraint_0_power_limit_uw")),
                "45000000".into(),
            );
            files.insert(
                PathBuf::from(format!("{dir}/constraint_1_power_limit_uw")),
                "115000000".into(),
            );
            files.insert(
                PathBuf::from(format!("{dir}/constraint_0_max_power_uw")),
                "45000000".into(),
            );
        }
        files.insert(PathBuf::from(GPU_PCI_DEV), String::new());
        files.insert(
            PathBuf::from(format!("{GPU_PCI_DEV}/power/control")),
            "on".into(),
        );
        files.insert(
            PathBuf::from(format!("{GPU_PCI_DEV}/power/runtime_status")),
            "active".into(),
        );
        files.insert(
            PathBuf::from(format!("{GPU_AUDIO_PCI_DEV}/power/control")),
            "on".into(),
        );
        files.insert(PathBuf::from(format!("{BAT0_DIR}/status")), "Charging".into());
        files.insert(PathBuf::from(format!("{BAT0_DIR}/capacity")), "84".into());
        files.insert(PathBuf::from(LID_WAKEUP_PATH), "enabled".into());
        files.insert(
            PathBuf::from("/sys/class/input/input99/name"),
            "ELAN050A:01 04F3:3158 Touchpad".into(),
        );
        files.insert(
            PathBuf::from("/sys/class/input/input99/inhibited"),
            "0".into(),
        );

        Self {
            files,
            gpu_present: true,
            gpu_limit_watts: Some(75),
            gpu_persistence_disabled: false,
            os_profile: "balanced".into(),
            nvidia_smi_queries: 0,
            write_log: Vec::new(),
        }
    }
}

impl SysfsTransport for MockSysfs {
    fn exists(&self, path: &Path) -> bool {
        self.files.contains_key(path)
    }

    fn read_to_string(&self, path: &Path) -> Result<String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| AcerError::Sysfs(format!("missing mock path {}", path.display())))
    }

    fn write_string(&mut self, path: &Path, val: &str) -> Result<()> {
        let val = val.trim().to_string();
        self.write_log.push((path.to_path_buf(), val.clone()));
        self.files.insert(path.to_path_buf(), val.clone());
        if path == Path::new(&format!("{GPU_PCI_DEV}/power/control")) {
            let rt = if val == "auto" { "suspended" } else { "active" };
            self.files.insert(
                PathBuf::from(format!("{GPU_PCI_DEV}/power/runtime_status")),
                rt.into(),
            );
        }
        Ok(())
    }

    fn list_input_touchpad_inhibit_paths(&self) -> Vec<PathBuf> {
        self.files
            .keys()
            .filter(|p| p.ends_with("inhibited"))
            .cloned()
            .collect()
    }

    fn set_power_profiles_daemon(&mut self, profile: &str) -> Result<()> {
        self.os_profile = profile.to_string();
        Ok(())
    }

    fn nvidia_smi_query(&self) -> Option<GpuSmiReading> {
        if !self.gpu_present {
            return None;
        }
        let lim = self.gpu_limit_watts? as f32;
        Some(GpuSmiReading {
            limit_watts: Some(lim),
            default_watts: Some(lim),
            max_watts: Some(75.0),
            draw_watts: Some(lim * 0.45),
            temp_c: Some(41),
        })
    }

    fn nvidia_smi_set_power_limit(&mut self, watts: u32) -> Result<()> {
        self.gpu_limit_watts = Some(watts);
        self.gpu_persistence_disabled = false;
        Ok(())
    }

    fn nvidia_smi_disable_persistence(&mut self) -> Result<()> {
        self.gpu_persistence_disabled = true;
        Ok(())
    }
}
