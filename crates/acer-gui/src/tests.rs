use acer_core::battery::{BatteryStatus, FlexiChargerState};
use acer_core::config::BatteryConfig;
use acer_core::fan::{CurveNode, FanCurve, FanMode, FanStatus};
use acer_core::keyboard::RgbColor;
use acer_core::power::{GpuStatus, PeciTelemetry, PowerProfile, PowerStatus, RaplLimits};
use gtk4::gdk;

use crate::backend::ConnectionMode;
use crate::views::battery::{clamp_flexi_thresholds, flexi_badge_text};
use crate::views::fans::{
    clamp_drag_node, duty_to_y, hit_test_middle_node, is_fan_control_locked, segmented_fan_mode,
    temp_to_x, x_to_temp, y_to_duty, PlotRect,
};
use crate::views::keyboard::{
    brightness_for_step, brightness_step_index, rgb_color_to_rgba, rgba_to_rgb_color,
    timeout_step_index,
};
use crate::views::power::{
    brick_budget_used, clamp_performance_gpu_watts, performance_dropdown_index,
    profile_accent_class, PERFORMANCE_GPU_OPTIONS,
};

#[test]
fn fan_curve_coordinate_roundtrip_and_hit_testing() {
    let rect = PlotRect::from_size(640.0, 260.0);
    let curve = FanCurve::default_cpu();

    // Roundtrip Node 2 (60C, 50%)
    let x2 = temp_to_x(60.0, &rect);
    let y2 = duty_to_y(50.0, &rect);
    assert_eq!(x_to_temp(x2, &rect), 60);
    assert_eq!(y_to_duty(y2, &rect), 50);

    // Hit-test middle nodes ONLY: hitting Node 2 returns Some(1), hitting Node 3 returns Some(2)
    assert_eq!(hit_test_middle_node(&curve, x2 + 4.0, y2 - 3.0, &rect, 18.0), Some(1));
    let x3 = temp_to_x(80.0, &rect);
    let y3 = duty_to_y(66.0, &rect);
    assert_eq!(hit_test_middle_node(&curve, x3 - 2.0, y3 + 2.0, &rect, 18.0), Some(2));

    // Anchor nodes (0 and 3) MUST NOT be hit-testable for dragging
    let x1 = temp_to_x(45.0, &rect);
    let y1 = duty_to_y(28.0, &rect);
    assert_eq!(hit_test_middle_node(&curve, x1, y1, &rect, 18.0), None);
    let x4 = temp_to_x(100.0, &rect);
    let y4 = duty_to_y(100.0, &rect);
    assert_eq!(hit_test_middle_node(&curve, x4, y4, &rect, 18.0), None);
}

#[test]
fn fan_curve_drag_clamping_preserves_monotonic_ec_invariants() {
    let cpu = FanCurve::default_cpu(); // (45,28), (60,50), (80,66), (100,100)

    // Dragging Node 2 below Node 1 temp/duty clamps to (46, 28)
    let clamped_low = clamp_drag_node(&cpu, 1, 30, 10);
    assert_eq!(clamped_low.nodes[1], CurveNode { temp_c: 46, duty_pct: 28 });
    assert!(clamped_low.validate().is_ok());

    // Dragging Node 2 past Node 3 temp/duty clamps to (79, 66)
    let clamped_high = clamp_drag_node(&cpu, 1, 95, 90);
    assert_eq!(clamped_high.nodes[1], CurveNode { temp_c: 79, duty_pct: 66 });
    assert!(clamped_high.validate().is_ok());

    // Dragging Node 3 below Node 2 or above Node 4 clamps cleanly
    let n3_low = clamp_drag_node(&cpu, 2, 50, 40);
    assert_eq!(n3_low.nodes[2], CurveNode { temp_c: 61, duty_pct: 50 });
    assert!(n3_low.validate().is_ok());

    let n3_high = clamp_drag_node(&cpu, 2, 100, 100);
    assert_eq!(n3_high.nodes[2], CurveNode { temp_c: 99, duty_pct: 100 });
    assert!(n3_high.validate().is_ok());

    // Anchor nodes (0 and 3) remain untouched if called directly
    let anchor_unchanged = clamp_drag_node(&cpu, 0, 35, 15);
    assert_eq!(anchor_unchanged, cpu);
}

#[test]
fn fan_mode_lock_and_segmentation_logic() {
    let base_fan = FanStatus {
        cpu_temp_c: 44,
        ac1_temp_c: 38,
        vr_temp_c: 42,
        gpu_temp_c: 40,
        cpu_duty_raw: 72,
        cpu_duty_pct: 28,
        gpu_duty_raw: 72,
        gpu_duty_pct: 28,
        cpu_rpm: 2400,
        gpu_rpm: 2400,
        fan_offset_raw: 0,
        fan_offset_pct: 0,
        mode: FanMode::Auto,
        mode_raw: 0x02,
        ec_airp: 0x80,
        ec_policy: 0x03,
        locked_by_profile: false,
        cpu_curve: FanCurve::default_cpu(),
        gpu_curve: FanCurve::default_gpu(),
    };

    assert!(!is_fan_control_locked(Some(PowerProfile::Entertainment), &base_fan));
    assert!(!is_fan_control_locked(Some(PowerProfile::Performance), &base_fan));
    assert!(is_fan_control_locked(Some(PowerProfile::Quiet), &base_fan));
    assert!(is_fan_control_locked(Some(PowerProfile::PowerSaving), &base_fan));

    let mut ec_locked = base_fan.clone();
    ec_locked.locked_by_profile = true;
    assert!(is_fan_control_locked(None, &ec_locked));

    assert_eq!(segmented_fan_mode(FanMode::Auto), Some(0));
    assert_eq!(segmented_fan_mode(FanMode::PerfAuto), Some(0));
    assert_eq!(segmented_fan_mode(FanMode::SilentAuto), Some(0));
    assert_eq!(segmented_fan_mode(FanMode::Max), Some(1));
    assert_eq!(segmented_fan_mode(FanMode::Custom), Some(2));
}

#[test]
fn power_135w_brick_clamping_and_budget() {
    // 75W is strictly disallowed in Performance -> clamped <= 60W
    assert_eq!(clamp_performance_gpu_watts(75), 60);
    assert_eq!(clamp_performance_gpu_watts(60), 60);
    assert_eq!(clamp_performance_gpu_watts(10), 15);
    assert!(!PERFORMANCE_GPU_OPTIONS.contains(&75));
    assert_eq!(performance_dropdown_index(Some(75)), 3);
    assert_eq!(performance_dropdown_index(Some(60)), 3);
    assert_eq!(performance_dropdown_index(Some(45)), 1);
    assert_eq!(performance_dropdown_index(None), 3);

    assert_eq!(profile_accent_class(Some(PowerProfile::Entertainment)), "accent-entertainment");
    assert_eq!(profile_accent_class(Some(PowerProfile::Performance)), "accent-performance");

    let d3cold = PowerStatus {
        profile: Some(PowerProfile::PowerSaving),
        profile_raw: 0x03,
        peci: PeciTelemetry {
            pl1_watts: 15.0,
            pl1_enabled: true,
            pl2_watts: 30.0,
            pl2_enabled: true,
            taut: 56,
        },
        rapl: RaplLimits {
            msr_pl1_watts: Some(15.0),
            msr_pl2_watts: Some(30.0),
            mmio_pl1_watts: Some(15.0),
            mmio_pl2_watts: Some(30.0),
        },
        gpu: GpuStatus {
            present: true,
            runtime_status: "suspended".into(),
            power_control: "auto".into(),
            limit_watts: None,
            max_watts: None,
            draw_watts: None,
            temp_c: None,
        },
    };
    assert_eq!(brick_budget_used(&d3cold), 15);
}

#[test]
fn keyboard_color_conversion_brightness_and_timeouts() {
    let cyan = RgbColor { r: 0, g: 255, b: 200 };
    let rgba = rgb_color_to_rgba(cyan);
    assert_eq!(rgba_to_rgb_color(&rgba), cyan);

    let out_of_range = gdk::RGBA::new(1.5, -0.2, 0.5, 1.0);
    assert_eq!(rgba_to_rgb_color(&out_of_range), RgbColor { r: 255, g: 0, b: 128 });

    assert_eq!(brightness_step_index(0), 0);
    assert_eq!(brightness_step_index(47), 1);
    assert_eq!(brightness_step_index(95), 2);
    assert_eq!(brightness_step_index(143), 3);
    assert_eq!(brightness_step_index(191), 4);
    assert_eq!(brightness_step_index(255), 4);
    assert_eq!(brightness_for_step(4), 191);

    assert_eq!(timeout_step_index(0), 0);
    assert_eq!(timeout_step_index(15), 1);
    assert_eq!(timeout_step_index(30), 2);
    assert_eq!(timeout_step_index(60), 3);
    assert_eq!(timeout_step_index(300), 4);
}

#[test]
fn battery_flexicharger_clamping_and_xram_badges() {
    assert_eq!(clamp_flexi_thresholds(85, 80, true), (85, 86));
    assert_eq!(clamp_flexi_thresholds(85, 80, false), (79, 80));
    assert_eq!(clamp_flexi_thresholds(10, 105, true), (20, 100));
    assert_eq!(clamp_flexi_thresholds(100, 100, true), (99, 100));

    let bat = BatteryStatus {
        ac_online: true,
        bat_present: true,
        ec_remaining_pct: 80,
        cycles: 42,
        sysfs_status: Some("Not charging".into()),
        sysfs_capacity_pct: Some(80),
        flexicharger: Some(FlexiChargerState {
            enabled: true,
            start_pct: 60,
            stop_pct: 80,
            raw_flag: 0x1A,
        }),
    };
    let cfg = BatteryConfig::default();
    assert_eq!(flexi_badge_text(&bat, &cfg), ("XRAM · 60–80%".into(), true));
    assert_eq!(ConnectionMode::LiveEc.pill_text(), "EC Live");
    assert_eq!(ConnectionMode::Demo.pill_text(), "Demo");
}

#[test]
fn style_css_avoids_unsupported_backdrop_filter() {
    let css = include_str!("style.css");
    assert!(!css.contains("backdrop-filter"));
    assert!(css.contains(".smoked-window"));
    assert!(css.contains("tabular-nums"));
}
