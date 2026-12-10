use std::path::Path;

use crate::battery::{read_battery_status, set_flexicharger, validate_flexicharger};
use crate::config::AppConfig;
use crate::ec::{EcClient, MockEcTransport, EC_MAILBOX_FCMD, EC_MAILBOX_FDAT};
use crate::error::AcerError;
use crate::fan::{
    apply_custom_curves, read_curve_xram, set_fan_mode, tach_raw_to_rpm, FanCurve, FanMode,
    XRAM_CPU_CURVE_BASE,
};
use crate::keyboard::{
    cycle_frame_color, initial_phase_for_color, pulse_frame_color, set_brightness,
    set_idle_timeout, set_rgb_breath, set_rgb_static, thermal_frame_color, EffectSpeed,
    KeyboardEffect, RgbColor,
};
use crate::peripherals::{read_peripherals_status, set_touchpad, set_webcam, set_win_lock};
use crate::power::{
    apply_power_profile, read_gpu_status, read_power_status, ApplyPowerOptions, PowerProfile,
    EC_REG_APRD,
};
use crate::sysfs::{MockSysfs, GPU_PCI_DEV};
use crate::AcerController;

#[test]
fn power_profile_135w_brick_invariant() {
    let mut ec = EcClient::new(MockEcTransport::default());
    let mut sysfs = MockSysfs::default();

    // Entertainment -> 45W CPU + 75W GPU default (120W <= 135W brick)
    apply_power_profile(&mut ec, &mut sysfs, PowerProfile::Entertainment, &ApplyPowerOptions::standard()).unwrap();
    assert_eq!(sysfs.gpu_limit_watts, Some(75));
    assert_eq!(sysfs.os_profile, "balanced");

    // Performance -> 60W CPU max + 60W GPU locked/default (120W <= 135W brick)
    apply_power_profile(&mut ec, &mut sysfs, PowerProfile::Performance, &ApplyPowerOptions::standard()).unwrap();
    assert_eq!(sysfs.gpu_limit_watts, Some(60));
    assert_eq!(sysfs.os_profile, "performance");
    assert_eq!(
        sysfs.files.get(Path::new("/sys/class/powercap/intel-rapl/intel-rapl:0/constraint_0_power_limit_uw")).map(String::as_str),
        Some("60000000")
    );

    // Performance > 60W CPU PL1 MUST be rejected (prevents 90W thermal throttling)
    let mut opts_pl1_90 = ApplyPowerOptions::standard();
    opts_pl1_90.pl1_override = Some(90);
    assert!(matches!(
        apply_power_profile(&mut ec, &mut sysfs, PowerProfile::Performance, &opts_pl1_90).unwrap_err(),
        AcerError::Validation(_)
    ));

    // Attempting 75W GPU in Performance MUST be rejected!
    let mut opts_75 = ApplyPowerOptions::standard();
    opts_75.gpu_watts_override = Some(75);
    let err = apply_power_profile(&mut ec, &mut sysfs, PowerProfile::Performance, &opts_75).unwrap_err();
    assert!(matches!(err, AcerError::Validation(_)));
    assert!(err.to_string().contains("Entertainment"));

    // PowerSaving -> RTD3 D3cold
    apply_power_profile(&mut ec, &mut sysfs, PowerProfile::PowerSaving, &ApplyPowerOptions::standard()).unwrap();
    assert!(sysfs.gpu_persistence_disabled);
    assert_eq!(
        sysfs.files.get(Path::new(&format!("{GPU_PCI_DEV}/power/control"))).map(String::as_str),
        Some("auto")
    );
    let gpu_status = read_gpu_status(&sysfs);
    assert_eq!(gpu_status.runtime_status, "suspended");
    assert!(gpu_status.limit_watts.is_none());
}

#[test]
fn mailbox_writes_args_before_fcmd_and_aprd_before_profile() {
    let mut ec = EcClient::new(MockEcTransport::default());
    let mut sysfs = MockSysfs::default();

    apply_power_profile(&mut ec, &mut sysfs, PowerProfile::Quiet, &ApplyPowerOptions::standard()).unwrap();

    let log = &ec.transport.write_log;
    let aprd_idx = log.iter().position(|&(r, v)| r == EC_REG_APRD && (v & 0x40) != 0).unwrap();
    let fcmd_idx = log.iter().position(|&(r, v)| r == EC_MAILBOX_FCMD && v == 0xD8).unwrap();
    let fdat_idx = log.iter().position(|&(r, v)| r == EC_MAILBOX_FDAT && v == 0x01).unwrap();
    assert!(aprd_idx < fcmd_idx);
    assert!(fdat_idx < fcmd_idx);
}

#[test]
fn fan_curve_validation_slopes_and_quiet_lock() {
    let cpu = FanCurve::default_cpu();
    assert!(cpu.validate().is_ok());
    let slopes = cpu.slopes_be16().unwrap();
    assert!(slopes[0] > 0 && slopes[1] > 0 && slopes[2] > 0);
    assert_eq!(tach_raw_to_rpm(898), 2401);
    assert_eq!(tach_raw_to_rpm(0), 0);

    // Custom curve programming & XRAM readback
    let mut ec = EcClient::new(MockEcTransport::default());
    let custom_cpu = cpu.with_middle_nodes(55, 45, 78, 75).unwrap();
    let custom_gpu = FanCurve::default_gpu().with_middle_nodes(58, 52, 80, 82).unwrap();
    apply_custom_curves(&mut ec, Some(PowerProfile::Entertainment), &custom_cpu, &custom_gpu).unwrap();
    let readback = read_curve_xram(&mut ec, XRAM_CPU_CURVE_BASE).unwrap();
    assert_eq!(readback.nodes[1].temp_c, 55);
    assert_eq!(readback.nodes[2].temp_c, 78);

    // Locked in Quiet / PowerSaving
    let err = set_fan_mode(&mut ec, Some(PowerProfile::Quiet), FanMode::Max).unwrap_err();
    assert!(matches!(err, AcerError::ProfileLocked(_)));
}

#[test]
fn keyboard_rgb_brg_order_and_cc_scale() {
    let mut ec = EcClient::new(MockEcTransport::default());
    let color = RgbColor { r: 0, g: 254, b: 129 };
    let hw = set_rgb_static(&mut ec, color, true).unwrap();
    // (0,254,129) clamps B->70 then halves -> (0, 127, 35)
    assert_eq!(hw, RgbColor { r: 0, g: 127, b: 35 });

    let tail: Vec<(u8, u8)> = ec.transport.write_log.iter().copied().rev().take(6).collect();
    // Last write is (0xF8, 0xCA), preceded by 0xFD=0, 0xFC=G(127), 0xFB=R(0), 0xFA=B(35), 0xF9=0x03
    assert_eq!(tail[0], (0xF8, 0xCA));
    assert_eq!(tail[1], (0xFD, 0x00));
    assert_eq!(tail[2], (0xFC, 127));
    assert_eq!(tail[3], (0xFB, 0));
    assert_eq!(tail[4], (0xFA, 35));
    assert_eq!(tail[5], (0xF9, 0x03));

    set_brightness(&mut ec, 191).unwrap();
    set_rgb_breath(&mut ec).unwrap();
    set_idle_timeout(&mut ec, 45).unwrap();
    assert!(set_idle_timeout(&mut ec, 3).is_err());
}

#[test]
fn flexicharger_and_peripherals_roundtrip() {
    let mut ec = EcClient::new(MockEcTransport::default());
    let mut sysfs = MockSysfs::default();

    assert!(validate_flexicharger(85, 80).is_err());
    set_flexicharger(&mut ec, true, 60, 80).unwrap();
    let bat = read_battery_status(&mut ec, &sysfs).unwrap();
    let flex = bat.flexicharger.unwrap();
    assert!(flex.enabled);
    assert_eq!(flex.start_pct, 60);
    assert_eq!(flex.stop_pct, 80);

    // Disable touchpad -> 0xB8 + EC[0xDB]|=0x04 + sysfs input inhibit=1
    set_touchpad(&mut ec, &mut sysfs, false).unwrap();
    set_webcam(&mut ec, false).unwrap();
    set_win_lock(&mut ec, true).unwrap();
    let p = read_peripherals_status(&mut ec, &sysfs, true).unwrap();
    assert!(!p.touchpad);
    assert_eq!(p.touchpad_inhibited, Some(true));
    assert!(!p.webcam);
    assert!(p.win_lock);
    assert!(p.clamshell_mode);

    // Re-enable touchpad -> EC bit4=1 AND sysfs input inhibit=0 -> touchpad=true
    set_touchpad(&mut ec, &mut sysfs, true).unwrap();
    let p_on = read_peripherals_status(&mut ec, &sysfs, false).unwrap();
    assert!(p_on.touchpad);
    assert_eq!(p_on.touchpad_inhibited, Some(false));

    // Verify EC bit4 fallback when no sysfs inhibit path exists: bit4=1 -> true, bit4=0 -> false
    sysfs.files.retain(|k, _| !k.to_string_lossy().contains("/sys/class/input/"));
    set_touchpad(&mut ec, &mut sysfs, false).unwrap();
    assert!(!read_peripherals_status(&mut ec, &sysfs, false).unwrap().touchpad);
    set_touchpad(&mut ec, &mut sysfs, true).unwrap();
    assert!(read_peripherals_status(&mut ec, &sysfs, false).unwrap().touchpad);
}

#[test]
fn keyboard_effect_generators_and_controller_transitions() {
    let base = RgbColor { r: 200, g: 100, b: 50 };
    assert_eq!(pulse_frame_color(base, 0.5), base);
    assert!(pulse_frame_color(base, 0.0).r < pulse_frame_color(base, 0.5).r);
    assert!((initial_phase_for_color(KeyboardEffect::Pulse, base) - 0.5).abs() < 1e-9);
    // Cyan hue (~0.46) matches closely from initial_phase_for_color
    let cyan = RgbColor { r: 0, g: 255, b: 200 };
    let h_cyan = initial_phase_for_color(KeyboardEffect::Cycle, cyan);
    assert!((0.40..0.55).contains(&h_cyan));
    let cyc0 = cycle_frame_color(0.0);
    let cyc3 = cycle_frame_color(0.3333);
    assert_ne!(cyc0, cyc3);
    let cool = thermal_frame_color(40);
    let hot = thermal_frame_color(90);
    assert!(hot.r > cool.r && cool.b > hot.b);

    let mut ctrl = AcerController::new(
        MockEcTransport::default(),
        MockSysfs::default(),
        AppConfig::default(),
        true,
    );
    ctrl.set_keyboard_effect_speed(EffectSpeed::Fast).unwrap();
    assert_eq!(ctrl.config.keyboard.effect_speed, EffectSpeed::Fast);
    for effect in [
        KeyboardEffect::Cycle,
        KeyboardEffect::Pulse,
        KeyboardEffect::Thermal,
        KeyboardEffect::Breath,
        KeyboardEffect::Static,
    ] {
        ctrl.set_keyboard_effect(effect).unwrap();
        assert_eq!(ctrl.config.keyboard.effect, effect);
    }
}

#[test]
fn controller_snapshot_skips_0xb8_and_config_persists_atomically() {
    let mut ctrl = AcerController::new(
        MockEcTransport::default(),
        MockSysfs::default(),
        AppConfig::default(),
        true,
    );

    ctrl.set_power_profile(PowerProfile::Performance, &ApplyPowerOptions::standard()).unwrap();
    let snap = ctrl.snapshot_telemetry().unwrap();
    assert_eq!(snap.power.profile, Some(PowerProfile::Performance));
    assert!(!ctrl.ec.transport.write_log.iter().any(|&(r, v)| r == 0xF8 && v == 0xB8));

    let power_status = read_power_status(&mut ctrl.ec, &ctrl.sysfs).unwrap();
    assert_eq!(power_status.profile, Some(PowerProfile::Performance));

    let dir = std::env::temp_dir().join(format!("acer-core-test-{}", std::process::id()));
    let cfg_path = dir.join("config.toml");
    ctrl.config.save_atomic(&cfg_path).unwrap();
    let loaded = AppConfig::load_or_default(&cfg_path).unwrap();
    assert_eq!(loaded, ctrl.config);
    let _ = std::fs::remove_dir_all(&dir);
}
