use std::cell::{Cell, RefCell};
use std::f64::consts::TAU;
use std::rc::Rc;
use std::time::Duration;

use acer_core::fan::{CurveNode, FanCurve, FanMode, FanStatus};
use acer_core::power::PowerProfile;
use gtk4::cairo;
use gtk4::glib;
use gtk4::prelude::*;

use crate::anim::{AnimatedScalar, SpringScalar};
use crate::backend::{BackendCommand, BackendHandle};

pub const CURVE_TEMP_MIN: f64 = 30.0;
pub const CURVE_TEMP_MAX: f64 = 100.0;
pub const CURVE_DUTY_MIN: f64 = 0.0;
pub const CURVE_DUTY_MAX: f64 = 100.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurveTarget {
    Cpu,
    Gpu,
}

#[derive(Debug, Clone, Copy)]
pub struct PlotRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl PlotRect {
    pub fn from_size(width: f64, height: f64) -> Self {
        let left = 38.0;
        let right = 18.0;
        let top = 16.0;
        let bottom = 26.0;
        Self {
            x: left,
            y: top,
            w: (width - left - right).max(40.0),
            h: (height - top - bottom).max(40.0),
        }
    }
}

pub fn temp_to_x(temp_c: f64, rect: &PlotRect) -> f64 {
    let frac = ((temp_c - CURVE_TEMP_MIN) / (CURVE_TEMP_MAX - CURVE_TEMP_MIN)).clamp(0.0, 1.0);
    rect.x + frac * rect.w
}

pub fn duty_to_y(duty_pct: f64, rect: &PlotRect) -> f64 {
    let frac = ((duty_pct - CURVE_DUTY_MIN) / (CURVE_DUTY_MAX - CURVE_DUTY_MIN)).clamp(0.0, 1.0);
    rect.y + rect.h * (1.0 - frac)
}

pub fn x_to_temp(x: f64, rect: &PlotRect) -> u8 {
    let frac = ((x - rect.x) / rect.w).clamp(0.0, 1.0);
    (CURVE_TEMP_MIN + frac * (CURVE_TEMP_MAX - CURVE_TEMP_MIN))
        .round()
        .clamp(CURVE_TEMP_MIN, CURVE_TEMP_MAX) as u8
}

pub fn y_to_duty(y: f64, rect: &PlotRect) -> u8 {
    let frac = (1.0 - (y - rect.y) / rect.h).clamp(0.0, 1.0);
    (CURVE_DUTY_MIN + frac * (CURVE_DUTY_MAX - CURVE_DUTY_MIN))
        .round()
        .clamp(CURVE_DUTY_MIN, CURVE_DUTY_MAX) as u8
}

/// Hit-tests ONLY editable middle nodes (`1` and `2`); anchor nodes (`0` and `3`) are read-only.
pub fn hit_test_middle_node(
    curve: &FanCurve,
    px: f64,
    py: f64,
    rect: &PlotRect,
    radius: f64,
) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for idx in [1usize, 2usize] {
        let node = curve.nodes[idx];
        let nx = temp_to_x(node.temp_c as f64, rect);
        let ny = duty_to_y(node.duty_pct as f64, rect);
        let dist = ((px - nx).powi(2) + (py - ny).powi(2)).sqrt();
        if dist <= radius && best.is_none_or(|(_, bd)| dist < bd) {
            best = Some((idx, dist));
        }
    }
    best.map(|(idx, _)| idx)
}

/// Clamps dragged node `1` or `2` strictly within monotonic EC curve invariants.
pub fn clamp_drag_node(curve: &FanCurve, node_idx: usize, temp_c: u8, duty_pct: u8) -> FanCurve {
    let mut updated = curve.clone();
    if node_idx != 1 && node_idx != 2 {
        return updated;
    }

    let min_temp = updated.nodes[node_idx - 1].temp_c.saturating_add(1);
    let max_temp = updated.nodes[node_idx + 1].temp_c.saturating_sub(1);
    let min_duty = updated.nodes[node_idx - 1].duty_pct;
    let max_duty = updated.nodes[node_idx + 1].duty_pct;

    let clamped_temp = if min_temp <= max_temp {
        temp_c.clamp(min_temp, max_temp)
    } else {
        updated.nodes[node_idx].temp_c
    };
    let clamped_duty = if min_duty <= max_duty {
        duty_pct.clamp(min_duty, max_duty)
    } else {
        updated.nodes[node_idx].duty_pct
    };

    updated.nodes[node_idx] = CurveNode {
        temp_c: clamped_temp,
        duty_pct: clamped_duty,
    };
    updated
}

pub fn is_fan_control_locked(profile: Option<PowerProfile>, fan: &FanStatus) -> bool {
    fan.locked_by_profile || profile.is_some_and(PowerProfile::locks_fan_control)
}

/// Maps hardware `FanMode` variants into the 3-button segmented control (`0=Auto, 1=Max, 2=Custom`).
pub fn segmented_fan_mode(mode: FanMode) -> Option<usize> {
    if mode.is_auto_family() {
        Some(0)
    } else if mode == FanMode::Max {
        Some(1)
    } else if mode == FanMode::Custom {
        Some(2)
    } else {
        None
    }
}

struct CurveEditorState {
    target: CurveTarget,
    draft_cpu: FanCurve,
    draft_gpu: FanCurve,
    synced_cpu: FanCurve,
    synced_gpu: FanCurve,
    curve_dirty: bool,
    locked: bool,
    dragging_node: Option<usize>,
    hover_node: Option<usize>,
    drag_start: (f64, f64),
    pointer: Option<(f64, f64)>,
    live_cpu_temp: f64,
    live_cpu_duty: f64,
    live_gpu_temp: f64,
    live_gpu_duty: f64,
    halo_scale: f64,
}

impl Default for CurveEditorState {
    fn default() -> Self {
        Self {
            target: CurveTarget::Cpu,
            draft_cpu: FanCurve::default_cpu(),
            draft_gpu: FanCurve::default_gpu(),
            synced_cpu: FanCurve::default_cpu(),
            synced_gpu: FanCurve::default_gpu(),
            curve_dirty: false,
            locked: false,
            dragging_node: None,
            hover_node: None,
            drag_start: (0.0, 0.0),
            pointer: None,
            live_cpu_temp: 46.0,
            live_cpu_duty: 28.0,
            live_gpu_temp: 41.0,
            live_gpu_duty: 28.0,
            halo_scale: 0.0,
        }
    }
}

#[derive(Clone)]
pub struct FansView {
    pub widget: gtk4::Box,
    cpu_temp_lbl: gtk4::Label,
    cpu_rpm_lbl: gtk4::Label,
    cpu_duty_lbl: gtk4::Label,
    cpu_bar: gtk4::ProgressBar,
    cpu_bar_anim: AnimatedScalar,
    gpu_temp_lbl: gtk4::Label,
    gpu_rpm_lbl: gtk4::Label,
    gpu_duty_lbl: gtk4::Label,
    gpu_bar: gtk4::ProgressBar,
    gpu_bar_anim: AnimatedScalar,
    vr_ac1_pill: gtk4::Label,
    mode_auto_btn: gtk4::ToggleButton,
    mode_max_btn: gtk4::ToggleButton,
    mode_custom_btn: gtk4::ToggleButton,
    mode_other_btn: gtk4::ToggleButton,
    reset_btn: gtk4::Button,
    locked_pill: gtk4::Box,
    offset_scale: gtk4::Scale,
    offset_val_lbl: gtk4::Label,
    offset_dragging: Rc<Cell<bool>>,
    syncing: Rc<Cell<bool>>,
    curve_state: Rc<RefCell<CurveEditorState>>,
    drawing_area: gtk4::DrawingArea,
    n2_pill: gtk4::Label,
    n3_pill: gtk4::Label,
    discard_btn: gtk4::Button,
    apply_btn: gtk4::Button,
    cpu_live_temp_anim: AnimatedScalar,
    cpu_live_duty_anim: AnimatedScalar,
    gpu_live_temp_anim: AnimatedScalar,
    gpu_live_duty_anim: AnimatedScalar,
}

impl FansView {
    pub fn new(backend: Rc<BackendHandle>) -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        root.set_margin_top(16);
        root.set_margin_bottom(16);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let syncing = Rc::new(Cell::new(false));
        let offset_dragging = Rc::new(Cell::new(false));
        let curve_state = Rc::new(RefCell::new(CurveEditorState::default()));

        // Top dual telemetry cards (CPU | GPU)
        let tel_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        tel_row.set_homogeneous(true);

        // CPU telemetry card
        let cpu_card = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        cpu_card.add_css_class("frosted-card");
        let cpu_hdr = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let cpu_title = gtk4::Label::new(Some("CPU Fan"));
        cpu_title.add_css_class("section-label");
        cpu_title.set_xalign(0.0);
        cpu_title.set_hexpand(true);
        let cpu_temp_lbl = gtk4::Label::new(Some("46°C"));
        cpu_temp_lbl.add_css_class("metric-medium");
        cpu_hdr.append(&cpu_title);
        cpu_hdr.append(&cpu_temp_lbl);

        let cpu_mid = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let cpu_rpm_lbl = gtk4::Label::new(Some("2401 RPM"));
        cpu_rpm_lbl.add_css_class("metric-small");
        cpu_rpm_lbl.set_xalign(0.0);
        cpu_rpm_lbl.set_hexpand(true);
        let cpu_duty_lbl = gtk4::Label::new(Some("28%"));
        cpu_duty_lbl.add_css_class("pill");
        cpu_mid.append(&cpu_rpm_lbl);
        cpu_mid.append(&cpu_duty_lbl);

        let cpu_bar = gtk4::ProgressBar::new();
        cpu_bar.add_css_class("telemetry-bar");
        cpu_card.append(&cpu_hdr);
        cpu_card.append(&cpu_mid);
        cpu_card.append(&cpu_bar);

        // GPU telemetry card
        let gpu_card = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        gpu_card.add_css_class("frosted-card");
        let gpu_hdr = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let gpu_title = gtk4::Label::new(Some("GPU Fan"));
        gpu_title.add_css_class("section-label");
        gpu_title.set_xalign(0.0);
        gpu_title.set_hexpand(true);
        let gpu_temp_lbl = gtk4::Label::new(Some("41°C"));
        gpu_temp_lbl.add_css_class("metric-medium");
        gpu_hdr.append(&gpu_title);
        gpu_hdr.append(&gpu_temp_lbl);

        let gpu_mid = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let gpu_rpm_lbl = gtk4::Label::new(Some("2401 RPM"));
        gpu_rpm_lbl.add_css_class("metric-small");
        gpu_rpm_lbl.set_xalign(0.0);
        gpu_rpm_lbl.set_hexpand(true);
        let gpu_duty_lbl = gtk4::Label::new(Some("28%"));
        gpu_duty_lbl.add_css_class("pill");
        gpu_mid.append(&gpu_rpm_lbl);
        gpu_mid.append(&gpu_duty_lbl);

        let gpu_bar = gtk4::ProgressBar::new();
        gpu_bar.add_css_class("telemetry-bar");
        gpu_bar.add_css_class("accent-gpu");
        gpu_card.append(&gpu_hdr);
        gpu_card.append(&gpu_mid);
        gpu_card.append(&gpu_bar);

        tel_row.append(&cpu_card);
        tel_row.append(&gpu_card);
        root.append(&tel_row);

        // Controls card (mode segmented control, Reset, Locked pill, Offset slider)
        let ctrl_card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        ctrl_card.add_css_class("frosted-card");

        let mode_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let seg_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        seg_box.add_css_class("segmented-group");

        let mode_auto_btn = gtk4::ToggleButton::with_label("Auto");
        let mode_max_btn = gtk4::ToggleButton::with_label("Max");
        let mode_custom_btn = gtk4::ToggleButton::with_label("Custom");
        let mode_other_btn = gtk4::ToggleButton::new();
        mode_max_btn.set_group(Some(&mode_auto_btn));
        mode_custom_btn.set_group(Some(&mode_auto_btn));
        mode_other_btn.set_group(Some(&mode_auto_btn));
        mode_auto_btn.set_active(true);

        for btn in [&mode_auto_btn, &mode_max_btn, &mode_custom_btn] {
            btn.add_css_class("segmented-btn");
            seg_box.append(btn);
        }

        let reset_btn = gtk4::Button::new();
        reset_btn.add_css_class("pill-button");
        let reset_inner = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let reset_icon = gtk4::Image::from_icon_name("edit-undo-symbolic");
        reset_icon.set_pixel_size(14);
        let reset_lbl = gtk4::Label::new(Some("Reset"));
        reset_inner.append(&reset_icon);
        reset_inner.append(&reset_lbl);
        reset_btn.set_child(Some(&reset_inner));

        let locked_pill = gtk4::Box::new(gtk4::Orientation::Horizontal, 5);
        locked_pill.add_css_class("pill");
        locked_pill.add_css_class("pill-locked");
        let lock_icon = gtk4::Image::from_icon_name("changes-prevent-symbolic");
        lock_icon.set_pixel_size(12);
        let lock_lbl = gtk4::Label::new(Some("Locked"));
        locked_pill.append(&lock_icon);
        locked_pill.append(&lock_lbl);
        locked_pill.set_visible(false);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);

        let vr_ac1_pill = gtk4::Label::new(Some("VR 44°C · AC1 39°C"));
        vr_ac1_pill.add_css_class("pill");

        mode_row.append(&seg_box);
        mode_row.append(&reset_btn);
        mode_row.append(&locked_pill);
        mode_row.append(&spacer);
        mode_row.append(&vr_ac1_pill);
        ctrl_card.append(&mode_row);

        // Offset slider row
        let offset_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let offset_lbl = gtk4::Label::new(Some("Fan Offset"));
        offset_lbl.add_css_class("dim-label");
        let offset_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.0, 100.0, 5.0);
        offset_scale.set_value(0.0);
        offset_scale.set_hexpand(true);
        offset_scale.set_draw_value(false);
        let offset_val_lbl = gtk4::Label::new(Some("0%"));
        offset_val_lbl.add_css_class("metric-small");
        offset_val_lbl.set_width_chars(4);
        offset_val_lbl.set_xalign(1.0);
        offset_row.append(&offset_lbl);
        offset_row.append(&offset_scale);
        offset_row.append(&offset_val_lbl);
        ctrl_card.append(&offset_row);
        root.append(&ctrl_card);

        // Curve Editor Card
        let curve_card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        curve_card.add_css_class("frosted-card");
        curve_card.set_vexpand(true);

        let curve_hdr = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let curve_title = gtk4::Label::new(Some("Fan Curve"));
        curve_title.add_css_class("section-label");

        let target_group = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        target_group.add_css_class("segmented-group");
        let target_cpu_btn = gtk4::ToggleButton::with_label("CPU");
        let target_gpu_btn = gtk4::ToggleButton::with_label("GPU");
        target_gpu_btn.set_group(Some(&target_cpu_btn));
        target_cpu_btn.set_active(true);
        target_cpu_btn.add_css_class("segmented-btn");
        target_gpu_btn.add_css_class("segmented-btn");
        target_group.append(&target_cpu_btn);
        target_group.append(&target_gpu_btn);

        let n2_pill = gtk4::Label::new(Some("N2 60°C · 50%"));
        n2_pill.add_css_class("pill");
        let n3_pill = gtk4::Label::new(Some("N3 80°C · 66%"));
        n3_pill.add_css_class("pill");

        let curve_spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        curve_spacer.set_hexpand(true);

        let discard_btn = gtk4::Button::with_label("Discard");
        discard_btn.add_css_class("pill-button");
        discard_btn.set_sensitive(false);

        let apply_btn = gtk4::Button::with_label("Apply");
        apply_btn.add_css_class("pill-button");
        apply_btn.add_css_class("accent-primary");
        apply_btn.set_sensitive(false);

        curve_hdr.append(&curve_title);
        curve_hdr.append(&target_group);
        curve_hdr.append(&n2_pill);
        curve_hdr.append(&n3_pill);
        curve_hdr.append(&curve_spacer);
        curve_hdr.append(&discard_btn);
        curve_hdr.append(&apply_btn);
        curve_card.append(&curve_hdr);

        let drawing_area = gtk4::DrawingArea::new();
        drawing_area.set_content_height(245);
        drawing_area.set_hexpand(true);
        drawing_area.set_vexpand(true);

        let curve_frame = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        curve_frame.add_css_class("curve-frame");
        curve_frame.set_vexpand(true);
        curve_frame.append(&drawing_area);
        curve_card.append(&curve_frame);
        root.append(&curve_card);

        // Draw function
        {
            let state_ref = curve_state.clone();
            drawing_area.set_draw_func(move |_, cr, w, h| {
                let st = state_ref.borrow();
                draw_fan_curve(cr, w as f64, h as f64, &st);
            });
        }

        // Spring animation for node hover/drag halo
        let halo_spring = {
            let da = drawing_area.clone();
            let st_ref = curve_state.clone();
            SpringScalar::new(&drawing_area, 0.0, move |val| {
                st_ref.borrow_mut().halo_scale = val;
                da.queue_draw();
            })
        };

        // Motion hover controller
        {
            let motion = gtk4::EventControllerMotion::new();
            let st_ref = curve_state.clone();
            let da = drawing_area.clone();
            let spring = halo_spring.clone();
            motion.connect_motion(move |_, x, y| {
                let rect = PlotRect::from_size(da.width() as f64, da.height() as f64);
                let mut st = st_ref.borrow_mut();
                st.pointer = Some((x, y));
                if st.dragging_node.is_none() && !st.locked {
                    let active_curve = match st.target {
                        CurveTarget::Cpu => &st.draft_cpu,
                        CurveTarget::Gpu => &st.draft_gpu,
                    };
                    let hit = hit_test_middle_node(active_curve, x, y, &rect, 18.0);
                    if hit != st.hover_node {
                        st.hover_node = hit;
                        spring.animate_to(if hit.is_some() { 1.0 } else { 0.0 });
                    }
                }
                da.queue_draw();
            });

            let st_leave = curve_state.clone();
            let da_leave = drawing_area.clone();
            let spring_leave = halo_spring.clone();
            motion.connect_leave(move |_| {
                let mut st = st_leave.borrow_mut();
                st.pointer = None;
                if st.dragging_node.is_none() {
                    st.hover_node = None;
                    spring_leave.animate_to(0.0);
                }
                da_leave.queue_draw();
            });
            drawing_area.add_controller(motion);
        }

        // GestureDrag for Node 2 & Node 3
        {
            let drag = gtk4::GestureDrag::new();
            let st_begin = curve_state.clone();
            let da_begin = drawing_area.clone();
            let spring_begin = halo_spring.clone();
            drag.connect_drag_begin(move |_, sx, sy| {
                let rect = PlotRect::from_size(da_begin.width() as f64, da_begin.height() as f64);
                let mut st = st_begin.borrow_mut();
                if st.locked {
                    return;
                }
                let active_curve = match st.target {
                    CurveTarget::Cpu => &st.draft_cpu,
                    CurveTarget::Gpu => &st.draft_gpu,
                };
                if let Some(node_idx) = hit_test_middle_node(active_curve, sx, sy, &rect, 20.0) {
                    st.dragging_node = Some(node_idx);
                    st.hover_node = Some(node_idx);
                    st.drag_start = (sx, sy);
                    st.pointer = Some((sx, sy));
                    spring_begin.animate_to(1.25);
                    da_begin.queue_draw();
                }
            });

            let st_upd = curve_state.clone();
            let da_upd = drawing_area.clone();
            let n2_lbl = n2_pill.clone();
            let n3_lbl = n3_pill.clone();
            let disc_btn = discard_btn.clone();
            let app_btn = apply_btn.clone();
            drag.connect_drag_update(move |_, ox, oy| {
                let rect = PlotRect::from_size(da_upd.width() as f64, da_upd.height() as f64);
                let mut st = st_upd.borrow_mut();
                let Some(node_idx) = st.dragging_node else {
                    return;
                };
                let px = st.drag_start.0 + ox;
                let py = st.drag_start.1 + oy;
                st.pointer = Some((px, py));

                let temp = x_to_temp(px, &rect);
                let duty = y_to_duty(py, &rect);
                match st.target {
                    CurveTarget::Cpu => {
                        st.draft_cpu = clamp_drag_node(&st.draft_cpu, node_idx, temp, duty);
                    }
                    CurveTarget::Gpu => {
                        st.draft_gpu = clamp_drag_node(&st.draft_gpu, node_idx, temp, duty);
                    }
                }
                st.curve_dirty = true;
                sync_node_pills(&st, &n2_lbl, &n3_lbl);
                disc_btn.set_sensitive(true);
                app_btn.set_sensitive(true);
                da_upd.queue_draw();
            });

            let st_end = curve_state.clone();
            let da_end = drawing_area.clone();
            let spring_end = halo_spring;
            drag.connect_drag_end(move |_, _, _| {
                let mut st = st_end.borrow_mut();
                if st.dragging_node.take().is_some() {
                    spring_end.animate_to(if st.hover_node.is_some() { 1.0 } else { 0.0 });
                    da_end.queue_draw();
                }
            });
            drawing_area.add_controller(drag);
        }

        // Target CPU/GPU switcher
        {
            let st_cpu = curve_state.clone();
            let da = drawing_area.clone();
            let n2 = n2_pill.clone();
            let n3 = n3_pill.clone();
            target_cpu_btn.connect_toggled(move |btn| {
                if !btn.is_active() {
                    return;
                }
                let mut st = st_cpu.borrow_mut();
                st.target = CurveTarget::Cpu;
                sync_node_pills(&st, &n2, &n3);
                da.queue_draw();
            });

            let st_gpu = curve_state.clone();
            let da2 = drawing_area.clone();
            let n2_2 = n2_pill.clone();
            let n3_2 = n3_pill.clone();
            target_gpu_btn.connect_toggled(move |btn| {
                if !btn.is_active() {
                    return;
                }
                let mut st = st_gpu.borrow_mut();
                st.target = CurveTarget::Gpu;
                sync_node_pills(&st, &n2_2, &n3_2);
                da2.queue_draw();
            });
        }

        // Apply & Discard buttons
        {
            let b = backend.clone();
            let st_ref = curve_state.clone();
            let disc = discard_btn.clone();
            let app = apply_btn.clone();
            apply_btn.connect_clicked(move |_| {
                let (cpu_c, gpu_c) = {
                    let mut st = st_ref.borrow_mut();
                    let Ok(cpu_c) = st.draft_cpu.with_middle_nodes(
                        st.draft_cpu.nodes[1].temp_c,
                        st.draft_cpu.nodes[1].duty_pct,
                        st.draft_cpu.nodes[2].temp_c,
                        st.draft_cpu.nodes[2].duty_pct,
                    ) else {
                        return;
                    };
                    let Ok(gpu_c) = st.draft_gpu.with_middle_nodes(
                        st.draft_gpu.nodes[1].temp_c,
                        st.draft_gpu.nodes[1].duty_pct,
                        st.draft_gpu.nodes[2].temp_c,
                        st.draft_gpu.nodes[2].duty_pct,
                    ) else {
                        return;
                    };
                    st.draft_cpu = cpu_c.clone();
                    st.draft_gpu = gpu_c.clone();
                    st.synced_cpu = cpu_c.clone();
                    st.synced_gpu = gpu_c.clone();
                    st.curve_dirty = false;
                    (cpu_c, gpu_c)
                };
                disc.set_sensitive(false);
                app.set_sensitive(false);
                b.send(BackendCommand::SetFanCurves {
                    cpu_curve: cpu_c,
                    gpu_curve: gpu_c,
                });
            });
        }

        {
            let st_ref = curve_state.clone();
            let da = drawing_area.clone();
            let n2 = n2_pill.clone();
            let n3 = n3_pill.clone();
            let disc = discard_btn.clone();
            let app = apply_btn.clone();
            discard_btn.connect_clicked(move |_| {
                let mut st = st_ref.borrow_mut();
                st.draft_cpu = st.synced_cpu.clone();
                st.draft_gpu = st.synced_gpu.clone();
                st.curve_dirty = false;
                sync_node_pills(&st, &n2, &n3);
                disc.set_sensitive(false);
                app.set_sensitive(false);
                da.queue_draw();
            });
        }

        // Mode segmented buttons
        let wire_mode = |btn: &gtk4::ToggleButton, mode: FanMode| {
            let b = backend.clone();
            let sync_f = syncing.clone();
            btn.connect_toggled(move |t| {
                if sync_f.get() || !t.is_active() {
                    return;
                }
                b.send(BackendCommand::SetFanMode(mode));
            });
        };
        wire_mode(&mode_auto_btn, FanMode::Auto);
        wire_mode(&mode_max_btn, FanMode::Max);
        wire_mode(&mode_custom_btn, FanMode::Custom);

        // Reset button
        {
            let b = backend.clone();
            let st_ref = curve_state.clone();
            let disc = discard_btn.clone();
            let app = apply_btn.clone();
            reset_btn.connect_clicked(move |_| {
                st_ref.borrow_mut().curve_dirty = false;
                disc.set_sensitive(false);
                app.set_sensitive(false);
                b.send(BackendCommand::ResetFanCurve);
            });
        }

        // Debounced offset slider
        {
            let b = backend.clone();
            let sync_f = syncing.clone();
            let drag_f = offset_dragging.clone();
            let lbl = offset_val_lbl.clone();
            let timer_slot: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
            offset_scale.connect_value_changed(move |s| {
                if sync_f.get() {
                    return;
                }
                let pct = s.value().round().clamp(0.0, 100.0) as u8;
                lbl.set_text(&format!("{pct}%"));
                drag_f.set(true);

                if let Some(prev) = timer_slot.borrow_mut().take() {
                    prev.remove();
                }
                let b_inner = b.clone();
                let drag_inner = drag_f.clone();
                let slot_inner = timer_slot.clone();
                let id = glib::timeout_add_local_once(Duration::from_millis(160), move || {
                    *slot_inner.borrow_mut() = None;
                    drag_inner.set(false);
                    b_inner.send(BackendCommand::SetFanOffset(pct));
                });
                *timer_slot.borrow_mut() = Some(id);
            });
        }

        // Animated progress bars & live curve crosshair
        let cpu_bar_ref = cpu_bar.clone();
        let cpu_bar_anim = AnimatedScalar::new(&cpu_bar, 0.28, 180, move |v| {
            cpu_bar_ref.set_fraction(v.clamp(0.0, 1.0));
        });
        let gpu_bar_ref = gpu_bar.clone();
        let gpu_bar_anim = AnimatedScalar::new(&gpu_bar, 0.28, 180, move |v| {
            gpu_bar_ref.set_fraction(v.clamp(0.0, 1.0));
        });

        let cpu_live_temp_anim = {
            let st_ref = curve_state.clone();
            let da = drawing_area.clone();
            AnimatedScalar::new(&drawing_area, 46.0, 190, move |v| {
                st_ref.borrow_mut().live_cpu_temp = v;
                da.queue_draw();
            })
        };
        let cpu_live_duty_anim = {
            let st_ref = curve_state.clone();
            let da = drawing_area.clone();
            AnimatedScalar::new(&drawing_area, 28.0, 190, move |v| {
                st_ref.borrow_mut().live_cpu_duty = v;
                da.queue_draw();
            })
        };
        let gpu_live_temp_anim = {
            let st_ref = curve_state.clone();
            let da = drawing_area.clone();
            AnimatedScalar::new(&drawing_area, 41.0, 190, move |v| {
                st_ref.borrow_mut().live_gpu_temp = v;
                da.queue_draw();
            })
        };
        let gpu_live_duty_anim = {
            let st_ref = curve_state.clone();
            let da = drawing_area.clone();
            AnimatedScalar::new(&drawing_area, 28.0, 190, move |v| {
                st_ref.borrow_mut().live_gpu_duty = v;
                da.queue_draw();
            })
        };

        Self {
            widget: root,
            cpu_temp_lbl,
            cpu_rpm_lbl,
            cpu_duty_lbl,
            cpu_bar,
            cpu_bar_anim,
            gpu_temp_lbl,
            gpu_rpm_lbl,
            gpu_duty_lbl,
            gpu_bar,
            gpu_bar_anim,
            vr_ac1_pill,
            mode_auto_btn,
            mode_max_btn,
            mode_custom_btn,
            mode_other_btn,
            reset_btn,
            locked_pill,
            offset_scale,
            offset_val_lbl,
            offset_dragging,
            syncing,
            curve_state,
            drawing_area,
            n2_pill,
            n3_pill,
            discard_btn,
            apply_btn,
            cpu_live_temp_anim,
            cpu_live_duty_anim,
            gpu_live_temp_anim,
            gpu_live_duty_anim,
        }
    }

    pub fn update(&self, active_profile: Option<PowerProfile>, fan: &FanStatus) {
        self.cpu_temp_lbl.set_text(&format!("{}°C", fan.cpu_temp_c));
        self.cpu_rpm_lbl.set_text(&format!("{} RPM", fan.cpu_rpm));
        self.cpu_duty_lbl.set_text(&format!("{}%", fan.cpu_duty_pct));
        self.cpu_bar_anim
            .animate_to((fan.cpu_duty_pct as f64 / 100.0).clamp(0.0, 1.0));
        let _ = &self.cpu_bar;

        self.gpu_temp_lbl.set_text(&format!("{}°C", fan.gpu_temp_c));
        self.gpu_rpm_lbl.set_text(&format!("{} RPM", fan.gpu_rpm));
        self.gpu_duty_lbl.set_text(&format!("{}%", fan.gpu_duty_pct));
        self.gpu_bar_anim
            .animate_to((fan.gpu_duty_pct as f64 / 100.0).clamp(0.0, 1.0));
        let _ = &self.gpu_bar;

        self.vr_ac1_pill
            .set_text(&format!("VR {}°C · AC1 {}°C", fan.vr_temp_c, fan.ac1_temp_c));

        let locked = is_fan_control_locked(active_profile, fan);
        self.locked_pill.set_visible(locked);
        self.mode_auto_btn.set_sensitive(!locked);
        self.mode_max_btn.set_sensitive(!locked);
        self.mode_custom_btn.set_sensitive(!locked);
        self.reset_btn.set_sensitive(!locked);
        self.offset_scale.set_sensitive(!locked);

        self.syncing.set(true);
        match segmented_fan_mode(fan.mode) {
            Some(0) => self.mode_auto_btn.set_active(true),
            Some(1) => self.mode_max_btn.set_active(true),
            Some(2) => self.mode_custom_btn.set_active(true),
            _ => self.mode_other_btn.set_active(true),
        }
        if !self.offset_dragging.get() {
            self.offset_scale.set_value(fan.fan_offset_pct as f64);
            self.offset_val_lbl.set_text(&format!("{}%", fan.fan_offset_pct));
        }
        self.syncing.set(false);

        self.cpu_live_temp_anim.animate_to(fan.cpu_temp_c as f64);
        self.cpu_live_duty_anim.animate_to(fan.cpu_duty_pct as f64);
        self.gpu_live_temp_anim.animate_to(fan.gpu_temp_c as f64);
        self.gpu_live_duty_anim.animate_to(fan.gpu_duty_pct as f64);

        let dirty = {
            let mut st = self.curve_state.borrow_mut();
            st.locked = locked;
            st.synced_cpu = fan.cpu_curve.clone();
            st.synced_gpu = fan.gpu_curve.clone();
            if !st.curve_dirty {
                st.draft_cpu = fan.cpu_curve.clone();
                st.draft_gpu = fan.gpu_curve.clone();
                sync_node_pills(&st, &self.n2_pill, &self.n3_pill);
            }
            st.curve_dirty
        };

        self.discard_btn.set_sensitive(dirty && !locked);
        self.apply_btn.set_sensitive(dirty && !locked);
        self.drawing_area.queue_draw();
    }
}

fn sync_node_pills(st: &CurveEditorState, n2_lbl: &gtk4::Label, n3_lbl: &gtk4::Label) {
    let curve = match st.target {
        CurveTarget::Cpu => &st.draft_cpu,
        CurveTarget::Gpu => &st.draft_gpu,
    };
    n2_lbl.set_text(&format!(
        "N2 {}°C · {}%",
        curve.nodes[1].temp_c, curve.nodes[1].duty_pct
    ));
    n3_lbl.set_text(&format!(
        "N3 {}°C · {}%",
        curve.nodes[2].temp_c, curve.nodes[2].duty_pct
    ));
}

fn draw_fan_curve(cr: &cairo::Context, width: f64, height: f64, st: &CurveEditorState) {
    let rect = PlotRect::from_size(width, height);
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
    cr.set_font_size(10.5);

    // Gridlines (temp: 30..=100 step 10, duty: 0..=100 step 20)
    cr.set_line_width(1.0);
    for t in (30..=100).step_by(10) {
        let x = temp_to_x(t as f64, &rect);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.06);
        cr.move_to(x, rect.y);
        cr.line_to(x, rect.y + rect.h);
        let _ = cr.stroke();

        cr.set_source_rgba(0.60, 0.66, 0.75, 0.72);
        let label = format!("{t}°");
        if let Ok(ext) = cr.text_extents(&label) {
            cr.move_to(x - ext.width() / 2.0, rect.y + rect.h + 15.0);
            let _ = cr.show_text(&label);
        }
    }

    for d in (0..=100).step_by(20) {
        let y = duty_to_y(d as f64, &rect);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.06);
        cr.move_to(rect.x, y);
        cr.line_to(rect.x + rect.w, y);
        let _ = cr.stroke();

        cr.set_source_rgba(0.60, 0.66, 0.75, 0.72);
        let label = format!("{d}%");
        if let Ok(ext) = cr.text_extents(&label) {
            cr.move_to(rect.x - ext.width() - 7.0, y + 3.5);
            let _ = cr.show_text(&label);
        }
    }

    let (active_curve, secondary_curve, accent, sec_accent, live_temp, live_duty) = match st.target
    {
        CurveTarget::Cpu => (
            &st.draft_cpu,
            &st.draft_gpu,
            (0.176, 0.831, 0.749), // #2DD4BF Teal
            (0.976, 0.451, 0.086), // #F97316 Amber-Coral
            st.live_cpu_temp,
            st.live_cpu_duty,
        ),
        CurveTarget::Gpu => (
            &st.draft_gpu,
            &st.draft_cpu,
            (0.976, 0.451, 0.086),
            (0.176, 0.831, 0.749),
            st.live_gpu_temp,
            st.live_gpu_duty,
        ),
    };

    // Secondary curve (subtle dashed background reference)
    cr.set_line_width(1.5);
    cr.set_dash(&[4.0, 4.0], 0.0);
    cr.set_source_rgba(sec_accent.0, sec_accent.1, sec_accent.2, 0.34);
    for (idx, node) in secondary_curve.nodes.iter().enumerate() {
        let x = temp_to_x(node.temp_c as f64, &rect);
        let y = duty_to_y(node.duty_pct as f64, &rect);
        if idx == 0 {
            cr.move_to(x, y);
        } else {
            cr.line_to(x, y);
        }
    }
    let _ = cr.stroke();
    cr.set_dash(&[], 0.0);

    // Gradient fill beneath active curve
    let first = active_curve.nodes[0];
    let last = active_curve.nodes[3];
    let x0 = temp_to_x(first.temp_c as f64, &rect);
    let x3 = temp_to_x(last.temp_c as f64, &rect);
    let base_y = duty_to_y(0.0, &rect);

    cr.move_to(x0, base_y);
    for node in active_curve.nodes.iter() {
        cr.line_to(
            temp_to_x(node.temp_c as f64, &rect),
            duty_to_y(node.duty_pct as f64, &rect),
        );
    }
    cr.line_to(x3, base_y);
    cr.close_path();

    let grad = cairo::LinearGradient::new(0.0, rect.y, 0.0, rect.y + rect.h);
    grad.add_color_stop_rgba(0.0, accent.0, accent.1, accent.2, if st.locked { 0.14 } else { 0.28 });
    grad.add_color_stop_rgba(1.0, accent.0, accent.1, accent.2, 0.02);
    let _ = cr.set_source(&grad);
    let _ = cr.fill();

    // Primary curve stroke
    cr.set_line_width(2.5);
    cr.set_source_rgba(accent.0, accent.1, accent.2, if st.locked { 0.50 } else { 0.96 });
    for (idx, node) in active_curve.nodes.iter().enumerate() {
        let x = temp_to_x(node.temp_c as f64, &rect);
        let y = duty_to_y(node.duty_pct as f64, &rect);
        if idx == 0 {
            cr.move_to(x, y);
        } else {
            cr.line_to(x, y);
        }
    }
    let _ = cr.stroke();

    // Live operating crosshair + point
    let lx = temp_to_x(live_temp, &rect);
    let ly = duty_to_y(live_duty, &rect);
    cr.set_line_width(1.0);
    cr.set_dash(&[3.0, 3.0], 0.0);
    cr.set_source_rgba(accent.0, accent.1, accent.2, 0.38);
    cr.move_to(lx, rect.y);
    cr.line_to(lx, rect.y + rect.h);
    cr.move_to(rect.x, ly);
    cr.line_to(rect.x + rect.w, ly);
    let _ = cr.stroke();
    cr.set_dash(&[], 0.0);

    cr.set_source_rgba(accent.0, accent.1, accent.2, 0.26);
    cr.arc(lx, ly, 8.0, 0.0, TAU);
    let _ = cr.fill();
    cr.set_source_rgba(0.95, 0.97, 1.0, 0.95);
    cr.arc(lx, ly, 3.6, 0.0, TAU);
    let _ = cr.fill();

    // Draw the 4 nodes
    for (idx, node) in active_curve.nodes.iter().enumerate() {
        let nx = temp_to_x(node.temp_c as f64, &rect);
        let ny = duty_to_y(node.duty_pct as f64, &rect);

        if idx == 0 || idx == 3 {
            // Read-only anchor nodes
            cr.set_source_rgba(0.08, 0.10, 0.14, 0.95);
            cr.arc(nx, ny, 4.5, 0.0, TAU);
            let _ = cr.fill_preserve();
            cr.set_line_width(1.8);
            cr.set_source_rgba(0.65, 0.72, 0.82, 0.75);
            let _ = cr.stroke();
            continue;
        }

        let is_active = st.dragging_node == Some(idx) || st.hover_node == Some(idx);
        if is_active && st.halo_scale > 0.01 && !st.locked {
            let halo_r = 7.0 + 7.5 * st.halo_scale;
            cr.set_source_rgba(accent.0, accent.1, accent.2, 0.24 * st.halo_scale.min(1.0));
            cr.arc(nx, ny, halo_r, 0.0, TAU);
            let _ = cr.fill();
        }

        cr.set_source_rgba(0.06, 0.08, 0.12, 0.98);
        cr.arc(nx, ny, 6.2, 0.0, TAU);
        let _ = cr.fill_preserve();
        cr.set_line_width(2.4);
        let alpha = if st.locked { 0.45 } else { 1.0 };
        cr.set_source_rgba(accent.0, accent.1, accent.2, alpha);
        let _ = cr.stroke();

        if is_active && !st.locked {
            draw_crosshair_pill(
                cr,
                nx,
                ny,
                &rect,
                &format!("{}°C · {}%", node.temp_c, node.duty_pct),
                accent,
            );
        }
    }

    // Hover crosshair readout when pointer is over plot (even between nodes)
    if st.dragging_node.is_none()
        && st.hover_node.is_none()
        && let Some((px, py)) = st.pointer
        && px >= rect.x
        && px <= rect.x + rect.w
        && py >= rect.y
        && py <= rect.y + rect.h
    {
        let ht = x_to_temp(px, &rect);
        let hd = y_to_duty(py, &rect);
        cr.set_line_width(1.0);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.10);
        cr.move_to(px, rect.y);
        cr.line_to(px, rect.y + rect.h);
        cr.move_to(rect.x, py);
        cr.line_to(rect.x + rect.w, py);
        let _ = cr.stroke();
        draw_crosshair_pill(cr, px, py, &rect, &format!("{ht}°C · {hd}%"), accent);
    }
}

fn draw_crosshair_pill(
    cr: &cairo::Context,
    anchor_x: f64,
    anchor_y: f64,
    rect: &PlotRect,
    text: &str,
    accent: (f64, f64, f64),
) {
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(10.5);
    let Ok(ext) = cr.text_extents(text) else {
        return;
    };
    let pw = ext.width() + 14.0;
    let ph = 20.0;
    let mut bx = anchor_x - pw / 2.0;
    bx = bx.clamp(rect.x + 2.0, rect.x + rect.w - pw - 2.0);
    let mut by = anchor_y - ph - 12.0;
    if by < rect.y + 2.0 {
        by = anchor_y + 12.0;
    }

    draw_rounded_rect(cr, bx, by, pw, ph, 6.0);
    cr.set_source_rgba(0.08, 0.10, 0.14, 0.92);
    let _ = cr.fill_preserve();
    cr.set_line_width(1.0);
    cr.set_source_rgba(accent.0, accent.1, accent.2, 0.65);
    let _ = cr.stroke();

    cr.set_source_rgba(0.95, 0.97, 1.0, 0.96);
    cr.move_to(bx + 7.0, by + 13.5);
    let _ = cr.show_text(text);
}

fn draw_rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    cr.arc(
        x + r,
        y + h - r,
        r,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cr.arc(
        x + r,
        y + r,
        r,
        std::f64::consts::PI,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cr.close_path();
}
