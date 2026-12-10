pub mod battery;
pub mod config;
pub mod ec;
pub mod error;
pub mod fan;
pub mod ipc;
pub mod keyboard;
pub mod peripherals;
pub mod power;
pub mod sysfs;

#[cfg(test)]
mod tests;

use std::time::{SystemTime, UNIX_EPOCH};

use battery::{read_battery_status, set_flexicharger};
use config::AppConfig;
use ec::{EcClient, EcTransport, EC_MAILBOX_FCMD};
use error::Result;
use fan::{
    apply_custom_curves, read_fan_status, reset_fan_curve, scan_xram, set_fan_mode, set_fan_offset,
    FanCurve, FanMode,
};
use ipc::{FullStatus, TelemetrySnapshot};
use keyboard::{
    cycle_frame_color, initial_phase_for_color, pulse_frame_color, set_brightness,
    set_idle_timeout, set_rgb_breath, set_rgb_static, thermal_frame_color, EffectSpeed,
    KeyboardEffect, RgbColor,
};
use peripherals::{
    read_peripherals_status, set_fn_lock, set_fn_swap, set_touchpad, set_wake_on_lid, set_webcam,
    set_win_lock,
};
use power::{apply_power_profile, read_power_status, ApplyPowerOptions, PowerProfile};
use sysfs::SysfsTransport;

/// High-level unified controller combining an `EcClient` and `SysfsTransport`.
pub struct AcerController<E: EcTransport, S: SysfsTransport> {
    pub ec: EcClient<E>,
    pub sysfs: S,
    pub config: AppConfig,
    pub mock_mode: bool,
}

impl<E: EcTransport, S: SysfsTransport> AcerController<E, S> {
    pub fn new(ec: E, sysfs: S, config: AppConfig, mock_mode: bool) -> Self {
        Self {
            ec: EcClient::new(ec),
            sysfs,
            config,
            mock_mode,
        }
    }

    pub fn snapshot_telemetry(&mut self) -> Result<TelemetrySnapshot> {
        let power = read_power_status(&mut self.ec, &self.sysfs)?;
        let fan = read_fan_status(&mut self.ec, power.profile)?;
        let battery = read_battery_status(&mut self.ec, &self.sysfs)?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        Ok(TelemetrySnapshot {
            timestamp_ms: ts,
            power,
            fan,
            battery,
            keyboard: self.config.keyboard.clone(),
            clamshell_mode: self.config.peripherals.clamshell_mode,
            apply_on_boot: self.config.apply_on_boot,
            mock_mode: self.mock_mode,
        })
    }

    pub fn full_status(&mut self, include_peripherals: bool) -> Result<FullStatus> {
        let telemetry = self.snapshot_telemetry()?;
        let peripherals = if include_peripherals {
            read_peripherals_status(&mut self.ec, &self.sysfs, self.config.peripherals.clamshell_mode)?
        } else {
            peripherals::PeripheralState {
                clamshell_mode: self.config.peripherals.clamshell_mode,
                ..Default::default()
            }
        };
        Ok(FullStatus {
            telemetry,
            peripherals,
            config: self.config.clone(),
        })
    }

    pub fn set_power_profile(&mut self, profile: PowerProfile, opts: &ApplyPowerOptions) -> Result<()> {
        apply_power_profile(&mut self.ec, &mut self.sysfs, profile, opts)?;
        self.config.power.profile = profile;
        self.config.power.custom_gpu_watts = opts.gpu_watts_override;
        self.config.power.custom_pl1_watts = opts.pl1_override;
        self.config.power.custom_pl2_watts = opts.pl2_override;
        Ok(())
    }

    pub fn set_fan_mode(&mut self, mode: FanMode) -> Result<()> {
        let active = read_power_status(&mut self.ec, &self.sysfs)?.profile;
        set_fan_mode(&mut self.ec, active, mode)?;
        self.config.fan.mode = mode.label().to_ascii_lowercase();
        Ok(())
    }

    pub fn set_fan_offset(&mut self, pct: u8) -> Result<()> {
        let active = read_power_status(&mut self.ec, &self.sysfs)?.profile;
        set_fan_offset(&mut self.ec, active, pct)?;
        self.config.fan.offset_pct = pct;
        Ok(())
    }

    pub fn set_fan_curves(&mut self, cpu_curve: FanCurve, gpu_curve: FanCurve) -> Result<()> {
        let active = read_power_status(&mut self.ec, &self.sysfs)?.profile;
        apply_custom_curves(&mut self.ec, active, &cpu_curve, &gpu_curve)?;
        self.config.fan.mode = "custom".into();
        self.config.fan.cpu_curve = cpu_curve;
        self.config.fan.gpu_curve = gpu_curve;
        Ok(())
    }

    pub fn reset_fan_curve(&mut self) -> Result<()> {
        let active = read_power_status(&mut self.ec, &self.sysfs)?.profile;
        reset_fan_curve(&mut self.ec, active)?;
        self.config.fan.mode = "auto".into();
        self.config.fan.cpu_curve = FanCurve::default_cpu();
        self.config.fan.gpu_curve = FanCurve::default_gpu();
        Ok(())
    }

    pub fn set_brightness(&mut self, level: u8) -> Result<()> {
        set_brightness(&mut self.ec, level)?;
        self.config.keyboard.brightness = level;
        Ok(())
    }

    pub fn set_rgb_color(&mut self, color: RgbColor, cc_scale: bool) -> Result<()> {
        set_rgb_static(&mut self.ec, color, cc_scale)?;
        self.config.keyboard.color = color;
        self.config.keyboard.cc_scale = cc_scale;
        if self.config.keyboard.effect != KeyboardEffect::Pulse {
            self.config.keyboard.effect = KeyboardEffect::Static;
        }
        Ok(())
    }

    pub fn set_rgb_breath(&mut self) -> Result<()> {
        self.set_keyboard_effect(KeyboardEffect::Breath)
    }

    pub fn set_keyboard_effect(&mut self, effect: KeyboardEffect) -> Result<()> {
        let initial_phase = initial_phase_for_color(effect, self.config.keyboard.color);
        match effect {
            KeyboardEffect::Static => {
                set_rgb_static(
                    &mut self.ec,
                    self.config.keyboard.color,
                    self.config.keyboard.cc_scale,
                )?;
            }
            KeyboardEffect::Breath => {
                set_rgb_breath(&mut self.ec)?;
            }
            KeyboardEffect::Pulse => {
                let frame = pulse_frame_color(self.config.keyboard.color, initial_phase);
                set_rgb_static(&mut self.ec, frame, self.config.keyboard.cc_scale)?;
            }
            KeyboardEffect::Cycle => {
                let frame = cycle_frame_color(initial_phase);
                set_rgb_static(&mut self.ec, frame, self.config.keyboard.cc_scale)?;
            }
            KeyboardEffect::Thermal => {
                let cpu = self.ec.read_byte(0x07).unwrap_or(45);
                let gpu = self.ec.read_byte(0x0B).unwrap_or(40);
                let frame = thermal_frame_color(cpu.max(gpu));
                set_rgb_static(&mut self.ec, frame, self.config.keyboard.cc_scale)?;
            }
        }
        self.config.keyboard.effect = effect;
        Ok(())
    }

    pub fn set_keyboard_effect_speed(&mut self, speed: EffectSpeed) -> Result<()> {
        self.config.keyboard.effect_speed = speed;
        Ok(())
    }

    pub fn set_keyboard_timeout(&mut self, secs: u16) -> Result<()> {
        set_idle_timeout(&mut self.ec, secs)?;
        self.config.keyboard.timeout_secs = secs;
        Ok(())
    }

    pub fn set_flexicharger(&mut self, enable: bool, start_pct: u8, stop_pct: u8) -> Result<()> {
        set_flexicharger(&mut self.ec, enable, start_pct, stop_pct)?;
        self.config.battery.flexicharger_enabled = enable;
        if enable {
            self.config.battery.start_pct = start_pct;
            self.config.battery.stop_pct = stop_pct;
        }
        Ok(())
    }

    pub fn set_webcam(&mut self, enable: bool) -> Result<()> {
        set_webcam(&mut self.ec, enable)?;
        self.config.peripherals.webcam = Some(enable);
        Ok(())
    }

    pub fn set_touchpad(&mut self, enable: bool) -> Result<()> {
        set_touchpad(&mut self.ec, &mut self.sysfs, enable)?;
        self.config.peripherals.touchpad = Some(enable);
        Ok(())
    }

    pub fn set_wake_on_lid(&mut self, enable: bool) -> Result<()> {
        set_wake_on_lid(&mut self.ec, &mut self.sysfs, enable)?;
        self.config.peripherals.wake_on_lid = Some(enable);
        Ok(())
    }

    pub fn set_win_lock(&mut self, enable: bool) -> Result<()> {
        set_win_lock(&mut self.ec, enable)?;
        self.config.peripherals.win_lock = Some(enable);
        Ok(())
    }

    pub fn set_fn_swap(&mut self, enable: bool) -> Result<()> {
        set_fn_swap(&mut self.ec, enable)?;
        self.config.peripherals.fn_swap = Some(enable);
        Ok(())
    }

    pub fn set_fn_lock(&mut self, enable: bool) -> Result<()> {
        set_fn_lock(&mut self.ec, enable)?;
        self.config.peripherals.fn_lock = Some(enable);
        Ok(())
    }

    pub fn dump_ec_xram(&mut self) -> Result<(Vec<u8>, Vec<u8>, String)> {
        let ec_ram = self.ec.read_all()?.to_vec();
        let xram_0300 = scan_xram(&mut self.ec, 0x0300, 0xD0)?;
        let fcmd = ec_ram[EC_MAILBOX_FCMD as usize];
        let note = format!("EC FCMD=0x{fcmd:02X}, mock={}", self.mock_mode);
        Ok((ec_ram, xram_0300, note))
    }

    /// Re-applies persisted `AppConfig` on boot or startup.
    pub fn apply_persisted_config(&mut self) -> Result<()> {
        let cfg = self.config.clone();
        let opts = ApplyPowerOptions {
            pl1_override: cfg.power.custom_pl1_watts,
            pl2_override: cfg.power.custom_pl2_watts,
            gpu_watts_override: cfg.power.custom_gpu_watts,
            sync_rapl: true,
            sync_os: true,
        };
        self.set_power_profile(cfg.power.profile, &opts)?;

        if !cfg.power.profile.locks_fan_control() {
            if cfg.fan.mode == "custom" {
                let _ = self.set_fan_curves(cfg.fan.cpu_curve, cfg.fan.gpu_curve);
            } else if cfg.fan.mode == "max" {
                let _ = self.set_fan_mode(FanMode::Max);
            }
            if cfg.fan.offset_pct > 0 {
                let _ = self.set_fan_offset(cfg.fan.offset_pct);
            }
        }

        let _ = self.set_brightness(cfg.keyboard.brightness);
        let _ = self.set_keyboard_effect(cfg.keyboard.effect);
        let _ = self.set_keyboard_timeout(cfg.keyboard.timeout_secs);
        let _ = self.set_flexicharger(
            cfg.battery.flexicharger_enabled,
            cfg.battery.start_pct,
            cfg.battery.stop_pct,
        );

        if let Some(v) = cfg.peripherals.webcam {
            let _ = self.set_webcam(v);
        }
        if let Some(v) = cfg.peripherals.touchpad {
            let _ = self.set_touchpad(v);
        }
        if let Some(v) = cfg.peripherals.wake_on_lid {
            let _ = self.set_wake_on_lid(v);
        }
        if let Some(v) = cfg.peripherals.win_lock {
            let _ = self.set_win_lock(v);
        }
        if let Some(v) = cfg.peripherals.fn_swap {
            let _ = self.set_fn_swap(v);
        }
        if let Some(v) = cfg.peripherals.fn_lock {
            let _ = self.set_fn_lock(v);
        }
        Ok(())
    }
}
