use std::cell::{Cell, RefCell};
use std::rc::Rc;

use acer_core::keyboard::{
    cycle_frame_color, initial_phase_for_color, pulse_frame_color, thermal_frame_color,
    EffectSpeed, KeyboardEffect, KeyboardState, RgbColor, RGB_PRESETS,
};
use gtk4::cairo;
use gtk4::gdk;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::backend::{BackendCommand, BackendHandle};

pub const BRIGHTNESS_STEPS: [(&str, u8); 5] = [
    ("Off", 0),
    ("25%", 47),
    ("50%", 95),
    ("75%", 143),
    ("Max", 191),
];

pub const TIMEOUT_STEPS: [(&str, u16); 5] = [
    ("Off", 0),
    ("15s", 15),
    ("30s", 30),
    ("60s", 60),
    ("5m", 300),
];

pub const EFFECT_MODES: [(KeyboardEffect, &str); 5] = [
    (KeyboardEffect::Static, "Static"),
    (KeyboardEffect::Breath, "Breath"),
    (KeyboardEffect::Pulse, "Pulse"),
    (KeyboardEffect::Cycle, "Cycle"),
    (KeyboardEffect::Thermal, "Thermal"),
];

pub const SPEED_MODES: [(EffectSpeed, &str); 3] = [
    (EffectSpeed::Slow, "Slow"),
    (EffectSpeed::Medium, "Normal"),
    (EffectSpeed::Fast, "Fast"),
];

pub fn rgba_to_rgb_color(rgba: &gdk::RGBA) -> RgbColor {
    RgbColor {
        r: (rgba.red().clamp(0.0, 1.0) * 255.0).round() as u8,
        g: (rgba.green().clamp(0.0, 1.0) * 255.0).round() as u8,
        b: (rgba.blue().clamp(0.0, 1.0) * 255.0).round() as u8,
    }
}

pub fn rgb_color_to_rgba(color: RgbColor) -> gdk::RGBA {
    gdk::RGBA::new(
        color.r as f32 / 255.0,
        color.g as f32 / 255.0,
        color.b as f32 / 255.0,
        1.0,
    )
}

pub fn brightness_step_index(level: u8) -> usize {
    if level == 0 {
        0
    } else if level <= 71 {
        1
    } else if level <= 119 {
        2
    } else if level <= 167 {
        3
    } else {
        4
    }
}

pub fn brightness_for_step(idx: usize) -> u8 {
    BRIGHTNESS_STEPS.get(idx).map(|&(_, v)| v).unwrap_or(191)
}

pub fn timeout_step_index(secs: u16) -> usize {
    if secs == 0 {
        0
    } else if secs <= 22 {
        1
    } else if secs <= 45 {
        2
    } else if secs <= 180 {
        3
    } else {
        4
    }
}

struct PreviewState {
    keyboard: KeyboardState,
    breath_phase: f64,
    phase_offset: f64,
    max_temp_c: u8,
}

impl Default for PreviewState {
    fn default() -> Self {
        Self {
            keyboard: KeyboardState::default(),
            breath_phase: 0.0,
            phase_offset: 0.0,
            max_temp_c: 46,
        }
    }
}

#[derive(Clone)]
pub struct KeyboardView {
    pub widget: gtk4::Box,
    preview_area: gtk4::DrawingArea,
    preview_state: Rc<RefCell<PreviewState>>,
    breath_anim: adw::TimedAnimation,
    swatch_buttons: Rc<Vec<(RgbColor, gtk4::Button)>>,
    color_dialog_btn: gtk4::ColorDialogButton,
    cc_scale_btn: gtk4::ToggleButton,
    effect_btns: Rc<Vec<(KeyboardEffect, gtk4::ToggleButton)>>,
    speed_row: gtk4::Box,
    speed_btns: Rc<Vec<(EffectSpeed, gtk4::ToggleButton)>>,
    effect_badge: gtk4::Label,
    brightness_btns: Rc<Vec<gtk4::ToggleButton>>,
    timeout_btns: Rc<Vec<gtk4::ToggleButton>>,
    mode_pill: gtk4::Label,
    hex_pill: gtk4::Label,
    local_state: Rc<RefCell<KeyboardState>>,
    syncing: Rc<Cell<bool>>,
}

impl KeyboardView {
    pub fn new(backend: Rc<BackendHandle>) -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        root.set_margin_top(16);
        root.set_margin_bottom(16);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let syncing = Rc::new(Cell::new(false));
        let local_state = Rc::new(RefCell::new(KeyboardState::default()));
        let preview_state = Rc::new(RefCell::new(PreviewState::default()));

        // Live Keyboard Illumination Bar Preview
        let preview_card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        preview_card.add_css_class("frosted-card");

        let preview_hdr = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let preview_title = gtk4::Label::new(Some("KBType=6 Zone"));
        preview_title.add_css_class("section-label");
        preview_title.set_xalign(0.0);
        preview_title.set_hexpand(true);

        let mode_pill = gtk4::Label::new(Some("Static · Max"));
        mode_pill.add_css_class("pill");
        let hex_pill = gtk4::Label::new(Some("#00FFC8"));
        hex_pill.add_css_class("pill");
        preview_hdr.append(&preview_title);
        preview_hdr.append(&mode_pill);
        preview_hdr.append(&hex_pill);

        let preview_area = gtk4::DrawingArea::new();
        preview_area.set_content_height(68);
        preview_area.set_hexpand(true);

        let preview_frame = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        preview_frame.add_css_class("curve-frame");
        preview_frame.append(&preview_area);

        preview_card.append(&preview_hdr);
        preview_card.append(&preview_frame);
        root.append(&preview_card);

        {
            let st_ref = preview_state.clone();
            preview_area.set_draw_func(move |_, cr, w, h| {
                let st = st_ref.borrow();
                draw_keyboard_preview(cr, w as f64, h as f64, &st);
            });
        }

        // Continuous preview animation for Breath, Pulse, and Cycle
        let breath_anim = {
            let st_ref = preview_state.clone();
            let da = preview_area.clone();
            let target = adw::CallbackAnimationTarget::new(move |val| {
                st_ref.borrow_mut().breath_phase = val;
                da.queue_draw();
            });
            let anim = adw::TimedAnimation::new(&preview_area, 0.0, 1.0, 2800, target);
            anim.set_repeat_count(u32::MAX);
            anim.set_alternate(false);
            anim.set_easing(adw::Easing::Linear);
            anim
        };

        // Dedicated Animation / Effect Selector Card
        let effect_card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        effect_card.add_css_class("frosted-card");

        let effect_hdr = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let effect_lbl = gtk4::Label::new(Some("Animation"));
        effect_lbl.add_css_class("section-label");
        effect_lbl.set_xalign(0.0);
        effect_lbl.set_hexpand(true);

        let effect_badge = gtk4::Label::new(Some("Solid"));
        effect_badge.add_css_class("pill");
        effect_hdr.append(&effect_lbl);
        effect_hdr.append(&effect_badge);
        effect_card.append(&effect_hdr);

        let effect_seg = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        effect_seg.add_css_class("segmented-group");
        effect_seg.set_homogeneous(true);
        let mut effect_btns = Vec::with_capacity(EFFECT_MODES.len());
        let mut first_effect: Option<gtk4::ToggleButton> = None;

        for (eff, label) in EFFECT_MODES {
            let btn = gtk4::ToggleButton::with_label(label);
            btn.add_css_class("segmented-btn");
            if let Some(ref g) = first_effect {
                btn.set_group(Some(g));
            } else {
                first_effect = Some(btn.clone());
            }
            effect_seg.append(&btn);
            effect_btns.push((eff, btn));
        }
        effect_card.append(&effect_seg);

        // Speed option row for Pulse / Cycle
        let speed_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let speed_lbl = gtk4::Label::new(Some("Speed"));
        speed_lbl.add_css_class("section-label");
        speed_lbl.set_xalign(0.0);
        speed_lbl.set_hexpand(true);

        let speed_seg = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        speed_seg.add_css_class("segmented-group");
        let mut speed_btns = Vec::with_capacity(SPEED_MODES.len());
        let mut first_speed: Option<gtk4::ToggleButton> = None;
        for (spd, label) in SPEED_MODES {
            let btn = gtk4::ToggleButton::with_label(label);
            btn.add_css_class("segmented-btn");
            if let Some(ref g) = first_speed {
                btn.set_group(Some(g));
            } else {
                first_speed = Some(btn.clone());
            }
            speed_seg.append(&btn);
            speed_btns.push((spd, btn));
        }
        speed_row.append(&speed_lbl);
        speed_row.append(&speed_seg);
        speed_row.set_sensitive(false);
        effect_card.append(&speed_row);

        root.append(&effect_card);

        // Color & Swatches Card
        let color_card = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        color_card.add_css_class("frosted-card");

        let color_hdr = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let color_lbl = gtk4::Label::new(Some("Color"));
        color_lbl.add_css_class("section-label");
        color_lbl.set_xalign(0.0);
        color_lbl.set_hexpand(true);

        let cc_scale_btn = gtk4::ToggleButton::with_label("CC Scale");
        cc_scale_btn.add_css_class("pill-button");

        let dialog = gtk4::ColorDialog::builder().with_alpha(false).build();
        let color_dialog_btn = gtk4::ColorDialogButton::new(Some(dialog));
        color_dialog_btn.set_rgba(&rgb_color_to_rgba(KeyboardState::default().color));
        color_dialog_btn.set_tooltip_text(Some("Custom RGB"));

        color_hdr.append(&color_lbl);
        color_hdr.append(&cc_scale_btn);
        color_hdr.append(&color_dialog_btn);
        color_card.append(&color_hdr);

        // 11 Circular Swatches
        let swatch_row = gtk4::FlowBox::new();
        swatch_row.set_selection_mode(gtk4::SelectionMode::None);
        swatch_row.set_max_children_per_line(11);
        swatch_row.set_min_children_per_line(6);
        swatch_row.set_column_spacing(8);
        swatch_row.set_row_spacing(8);

        let provider = gtk4::CssProvider::new();
        let mut swatch_css = String::new();
        let mut swatch_buttons = Vec::with_capacity(RGB_PRESETS.len());

        for (idx, (name, color)) in RGB_PRESETS.iter().enumerate() {
            let btn = gtk4::Button::new();
            btn.add_css_class("color-swatch");
            let cls = format!("swatch-{idx}");
            btn.add_css_class(&cls);
            btn.set_tooltip_text(Some(name));
            btn.set_halign(gtk4::Align::Center);
            btn.set_valign(gtk4::Align::Center);

            if *name == "off" {
                swatch_css.push_str(&format!(
                    "button.color-swatch.{cls} {{ background-color: #141820; background-image: linear-gradient(135deg, transparent 45%, rgba(248, 113, 113, 0.75) 48%, rgba(248, 113, 113, 0.75) 52%, transparent 55%); }}\n"
                ));
            } else {
                swatch_css.push_str(&format!(
                    "button.color-swatch.{cls} {{ background-color: rgb({}, {}, {}); }}\n",
                    color.r, color.g, color.b
                ));
            }

            let b = backend.clone();
            let loc = local_state.clone();
            let mode_pill_c = mode_pill.clone();
            let hex_pill_c = hex_pill.clone();
            let color_dialog_c = color_dialog_btn.clone();
            let sync_c = syncing.clone();
            let preview_area_c = preview_area.clone();
            let preview_state_c = preview_state.clone();
            let color_val = *color;
            btn.connect_clicked(move |_| {
                let next_kb = {
                    let mut st = loc.borrow_mut();
                    st.color = color_val;
                    if st.effect != KeyboardEffect::Pulse {
                        st.effect = KeyboardEffect::Static;
                    }
                    st.clone()
                };
                sync_c.set(true);
                color_dialog_c.set_rgba(&rgb_color_to_rgba(color_val));
                sync_c.set(false);
                preview_state_c.borrow_mut().keyboard = next_kb.clone();
                let b_label = BRIGHTNESS_STEPS[brightness_step_index(next_kb.brightness)].0;
                mode_pill_c.set_text(&format!("{} · {b_label}", next_kb.effect.label()));
                if matches!(next_kb.effect, KeyboardEffect::Static | KeyboardEffect::Pulse) {
                    hex_pill_c.set_text(&format!(
                        "#{:02X}{:02X}{:02X}",
                        color_val.r, color_val.g, color_val.b
                    ));
                }
                preview_area_c.queue_draw();
                b.send(BackendCommand::SetRgbColor {
                    color: color_val,
                    cc_scale: next_kb.cc_scale,
                });
            });

            swatch_row.insert(&btn, -1);
            swatch_buttons.push((*color, btn));
        }

        provider.load_from_string(&swatch_css);
        if let Some(display) = gdk::Display::default() {
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            );
        }

        color_card.append(&swatch_row);
        root.append(&color_card);

        // Brightness & Idle Timeout Card
        let level_card = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        level_card.add_css_class("frosted-card");

        // Brightness 5-step row
        let bright_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let bright_lbl = gtk4::Label::new(Some("Brightness"));
        bright_lbl.add_css_class("section-label");
        bright_lbl.set_xalign(0.0);
        bright_lbl.set_hexpand(true);

        let bright_seg = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        bright_seg.add_css_class("segmented-group");
        let mut brightness_btns = Vec::with_capacity(5);
        let mut first_bright: Option<gtk4::ToggleButton> = None;

        for (idx, (label, _)) in BRIGHTNESS_STEPS.iter().enumerate() {
            let btn = gtk4::ToggleButton::with_label(label);
            btn.add_css_class("segmented-btn");
            btn.add_css_class("tabular-nums");
            if let Some(ref g) = first_bright {
                btn.set_group(Some(g));
            } else {
                first_bright = Some(btn.clone());
            }
            let b = backend.clone();
            let sync_f = syncing.clone();
            let loc = local_state.clone();
            let preview_state_c = preview_state.clone();
            let preview_area_c = preview_area.clone();
            let mode_pill_c = mode_pill.clone();
            let breath_anim_c = breath_anim.clone();
            let val = brightness_for_step(idx);
            btn.connect_toggled(move |t| {
                if sync_f.get() || !t.is_active() {
                    return;
                }
                let next_kb = {
                    let mut st = loc.borrow_mut();
                    st.brightness = val;
                    st.clone()
                };
                preview_state_c.borrow_mut().keyboard = next_kb.clone();
                let b_label = BRIGHTNESS_STEPS[brightness_step_index(val)].0;
                mode_pill_c.set_text(&format!("{} · {b_label}", next_kb.effect.label()));
                if val == 0 && breath_anim_c.state() == adw::AnimationState::Playing {
                    breath_anim_c.pause();
                } else if val > 0
                    && matches!(
                        next_kb.effect,
                        KeyboardEffect::Breath | KeyboardEffect::Pulse | KeyboardEffect::Cycle
                    )
                    && breath_anim_c.state() != adw::AnimationState::Playing
                {
                    breath_anim_c.play();
                }
                preview_area_c.queue_draw();
                b.send(BackendCommand::SetBrightness(val));
            });
            bright_seg.append(&btn);
            brightness_btns.push(btn);
        }
        bright_row.append(&bright_lbl);
        bright_row.append(&bright_seg);
        level_card.append(&bright_row);

        // Timeout 5-step row
        let timeout_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let timeout_lbl = gtk4::Label::new(Some("Idle Timeout"));
        timeout_lbl.add_css_class("section-label");
        timeout_lbl.set_xalign(0.0);
        timeout_lbl.set_hexpand(true);

        let timeout_seg = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        timeout_seg.add_css_class("segmented-group");
        let mut timeout_btns = Vec::with_capacity(5);
        let mut first_timeout: Option<gtk4::ToggleButton> = None;

        for (label, secs) in TIMEOUT_STEPS {
            let btn = gtk4::ToggleButton::with_label(label);
            btn.add_css_class("segmented-btn");
            btn.add_css_class("tabular-nums");
            if let Some(ref g) = first_timeout {
                btn.set_group(Some(g));
            } else {
                first_timeout = Some(btn.clone());
            }
            let b = backend.clone();
            let sync_f = syncing.clone();
            let loc = local_state.clone();
            btn.connect_toggled(move |t| {
                if sync_f.get() || !t.is_active() {
                    return;
                }
                loc.borrow_mut().timeout_secs = secs;
                b.send(BackendCommand::SetKeyboardTimeout(secs));
            });
            timeout_seg.append(&btn);
            timeout_btns.push(btn);
        }
        timeout_row.append(&timeout_lbl);
        timeout_row.append(&timeout_seg);
        level_card.append(&timeout_row);
        root.append(&level_card);

        // ColorDialogButton callback
        {
            let b = backend.clone();
            let sync_f = syncing.clone();
            let loc = local_state.clone();
            color_dialog_btn.connect_rgba_notify(move |btn| {
                if sync_f.get() {
                    return;
                }
                let rgb = rgba_to_rgb_color(&btn.rgba());
                let cc = {
                    let mut st = loc.borrow_mut();
                    st.color = rgb;
                    if st.effect != KeyboardEffect::Pulse {
                        st.effect = KeyboardEffect::Static;
                    }
                    st.cc_scale
                };
                b.send(BackendCommand::SetRgbColor {
                    color: rgb,
                    cc_scale: cc,
                });
            });
        }

        // CC Scale toggle
        {
            let b = backend.clone();
            let sync_f = syncing.clone();
            let loc = local_state.clone();
            cc_scale_btn.connect_toggled(move |t| {
                if sync_f.get() {
                    return;
                }
                let cc = t.is_active();
                let (color, effect) = {
                    let mut st = loc.borrow_mut();
                    st.cc_scale = cc;
                    (st.color, st.effect)
                };
                if matches!(effect, KeyboardEffect::Static | KeyboardEffect::Pulse) {
                    b.send(BackendCommand::SetRgbColor {
                        color,
                        cc_scale: cc,
                    });
                }
            });
        }

        let view = Self {
            widget: root,
            preview_area,
            preview_state,
            breath_anim,
            swatch_buttons: Rc::new(swatch_buttons),
            color_dialog_btn,
            cc_scale_btn,
            effect_btns: Rc::new(effect_btns),
            speed_row,
            speed_btns: Rc::new(speed_btns),
            effect_badge,
            brightness_btns: Rc::new(brightness_btns),
            timeout_btns: Rc::new(timeout_btns),
            mode_pill,
            hex_pill,
            local_state,
            syncing,
        };

        // Wire effect toggle buttons with immediate optimistic preview
        for (eff, btn) in view.effect_btns.iter() {
            let eff = *eff;
            let b = backend.clone();
            let v = view.clone();
            btn.connect_toggled(move |t| {
                if v.syncing.get() || !t.is_active() {
                    return;
                }
                let next_kb = {
                    let mut st = v.local_state.borrow_mut();
                    st.effect = eff;
                    st.clone()
                };
                let max_temp = v.preview_state.borrow().max_temp_c;
                v.apply_preview_and_badges(&next_kb, max_temp, true);
                b.send(BackendCommand::SetKeyboardEffect(eff));
            });
        }

        // Wire speed toggle buttons cleanly without resetting animation phase
        for (spd, btn) in view.speed_btns.iter() {
            let spd = *spd;
            let b = backend.clone();
            let v = view.clone();
            btn.connect_toggled(move |t| {
                if v.syncing.get() || !t.is_active() {
                    return;
                }
                let next_kb = {
                    let mut st = v.local_state.borrow_mut();
                    st.effect_speed = spd;
                    st.clone()
                };
                let max_temp = v.preview_state.borrow().max_temp_c;
                v.apply_preview_and_badges(&next_kb, max_temp, false);
                b.send(BackendCommand::SetKeyboardEffectSpeed(spd));
            });
        }

        view
    }

    pub fn update(&self, kb: &KeyboardState, max_temp_c: u8) {
        let prev_effect = self.local_state.borrow().effect;
        *self.local_state.borrow_mut() = kb.clone();

        self.syncing.set(true);
        self.color_dialog_btn.set_rgba(&rgb_color_to_rgba(kb.color));
        self.cc_scale_btn.set_active(kb.cc_scale);
        for (eff, btn) in self.effect_btns.iter() {
            if *eff == kb.effect {
                btn.set_active(true);
            }
        }
        for (spd, btn) in self.speed_btns.iter() {
            if *spd == kb.effect_speed {
                btn.set_active(true);
            }
        }

        let b_idx = brightness_step_index(kb.brightness);
        if let Some(btn) = self.brightness_btns.get(b_idx) {
            btn.set_active(true);
        }
        let t_idx = timeout_step_index(kb.timeout_secs);
        if let Some(btn) = self.timeout_btns.get(t_idx) {
            btn.set_active(true);
        }
        self.syncing.set(false);

        self.apply_preview_and_badges(kb, max_temp_c, prev_effect != kb.effect);
    }

    fn apply_preview_and_badges(&self, kb: &KeyboardState, max_temp_c: u8, effect_changed: bool) {
        {
            let mut st = self.preview_state.borrow_mut();
            if effect_changed {
                let init_phase = initial_phase_for_color(kb.effect, kb.color);
                st.phase_offset = (init_phase - st.breath_phase).rem_euclid(1.0);
            }
            st.keyboard = kb.clone();
            st.max_temp_c = max_temp_c;
        }

        self.speed_row
            .set_sensitive(matches!(kb.effect, KeyboardEffect::Pulse | KeyboardEffect::Cycle));

        let show_selected_swatch =
            matches!(kb.effect, KeyboardEffect::Static | KeyboardEffect::Pulse);
        for (color, btn) in self.swatch_buttons.iter() {
            if show_selected_swatch && *color == kb.color {
                btn.add_css_class("selected");
            } else {
                btn.remove_css_class("selected");
            }
        }

        let b_idx = brightness_step_index(kb.brightness);
        let b_label = BRIGHTNESS_STEPS[b_idx].0;
        let speed_lbl = kb.effect_speed.label();
        let (effect_lbl, badge_lbl) = match kb.effect {
            KeyboardEffect::Static => ("Static", "Solid".to_string()),
            KeyboardEffect::Breath => ("Breath", "HW 15-Color".to_string()),
            KeyboardEffect::Pulse => ("Pulse", format!("SW · {speed_lbl}")),
            KeyboardEffect::Cycle => ("Cycle", format!("SW · {speed_lbl}")),
            KeyboardEffect::Thermal => ("Thermal", "Live Temp".to_string()),
        };
        self.mode_pill.set_text(&format!("{effect_lbl} · {b_label}"));
        self.effect_badge.set_text(&badge_lbl);

        let shown_color = match kb.effect {
            KeyboardEffect::Thermal => thermal_frame_color(max_temp_c),
            _ => kb.color,
        };
        self.hex_pill.set_text(&match kb.effect {
            KeyboardEffect::Breath => "15-Color".to_string(),
            KeyboardEffect::Cycle => "Spectrum".to_string(),
            KeyboardEffect::Thermal => format!("{max_temp_c}°C"),
            KeyboardEffect::Static | KeyboardEffect::Pulse => format!(
                "#{:02X}{:02X}{:02X}",
                shown_color.r, shown_color.g, shown_color.b
            ),
        });

        let target_ms = match kb.effect {
            KeyboardEffect::Breath => 2800,
            _ => kb.effect_speed.cycle_ms(),
        };
        if self.breath_anim.duration() != target_ms {
            self.breath_anim.set_duration(target_ms);
        }

        let should_animate = kb.brightness > 0
            && matches!(
                kb.effect,
                KeyboardEffect::Breath | KeyboardEffect::Pulse | KeyboardEffect::Cycle
            );
        if should_animate {
            if self.breath_anim.state() != adw::AnimationState::Playing {
                self.breath_anim.play();
            }
        } else if self.breath_anim.state() == adw::AnimationState::Playing {
            self.breath_anim.pause();
        }

        self.preview_area.queue_draw();
    }
}

fn draw_keyboard_preview(cr: &cairo::Context, width: f64, height: f64, st: &PreviewState) {
    let kb = &st.keyboard;
    let level = (kb.brightness as f64 / 255.0).clamp(0.0, 1.0);

    let phase = (st.breath_phase + st.phase_offset).rem_euclid(1.0);
    let (r, g, b, pulse) = match kb.effect {
        KeyboardEffect::Breath => {
            let c = cycle_frame_color(phase);
            let wave = 0.28 + 0.72 * (0.5 - 0.5 * (phase * std::f64::consts::TAU).cos());
            (c.r as f64 / 255.0, c.g as f64 / 255.0, c.b as f64 / 255.0, wave)
        }
        KeyboardEffect::Pulse => {
            let base = if kb.cc_scale {
                kb.color.scaled_for_cc()
            } else {
                kb.color
            };
            let boost = if kb.cc_scale { 1.35 } else { 1.0 };
            let c = pulse_frame_color(base, phase);
            (
                ((c.r as f64 / 255.0) * boost).min(1.0),
                ((c.g as f64 / 255.0) * boost).min(1.0),
                ((c.b as f64 / 255.0) * boost).min(1.0),
                1.0,
            )
        }
        KeyboardEffect::Cycle => {
            let c = cycle_frame_color(phase);
            (c.r as f64 / 255.0, c.g as f64 / 255.0, c.b as f64 / 255.0, 1.0)
        }
        KeyboardEffect::Thermal => {
            let c = thermal_frame_color(st.max_temp_c);
            (c.r as f64 / 255.0, c.g as f64 / 255.0, c.b as f64 / 255.0, 1.0)
        }
        KeyboardEffect::Static => {
            let c = if kb.cc_scale {
                kb.color.scaled_for_cc()
            } else {
                kb.color
            };
            let boost = if kb.cc_scale { 1.35 } else { 1.0 };
            (
                ((c.r as f64 / 255.0) * boost).min(1.0),
                ((c.g as f64 / 255.0) * boost).min(1.0),
                ((c.b as f64 / 255.0) * boost).min(1.0),
                1.0,
            )
        }
    };

    let intensity = level * pulse;

    // Subtle dark chassis bed
    cr.set_source_rgba(0.05, 0.06, 0.09, 0.95);
    cr.rectangle(0.0, 0.0, width, height);
    let _ = cr.fill();

    // Ambient underglow bar
    let glow = cairo::LinearGradient::new(0.0, 0.0, width, 0.0);
    glow.add_color_stop_rgba(0.0, r, g, b, 0.05 * intensity);
    glow.add_color_stop_rgba(0.5, r, g, b, 0.42 * intensity);
    glow.add_color_stop_rgba(1.0, r, g, b, 0.05 * intensity);
    let _ = cr.set_source(&glow);
    cr.rectangle(8.0, 8.0, (width - 16.0).max(20.0), (height - 16.0).max(16.0));
    let _ = cr.fill();

    // Stylized minimal keycap rows illuminated by zone color
    let rows = 3usize;
    let cols = 15usize;
    let pad_x = 14.0;
    let pad_y = 12.0;
    let gap = 4.0;
    let cell_w = ((width - pad_x * 2.0 - gap * (cols as f64 - 1.0)) / cols as f64).max(6.0);
    let cell_h = ((height - pad_y * 2.0 - gap * (rows as f64 - 1.0)) / rows as f64).max(6.0);

    for row in 0..rows {
        for col in 0..cols {
            let kx = pad_x + col as f64 * (cell_w + gap);
            let ky = pad_y + row as f64 * (cell_h + gap);
            cr.set_source_rgba(0.09, 0.11, 0.15, 0.90);
            cr.rectangle(kx, ky, cell_w, cell_h);
            let _ = cr.fill_preserve();
            cr.set_line_width(1.0);
            cr.set_source_rgba(r, g, b, 0.14 + 0.72 * intensity);
            let _ = cr.stroke();
        }
    }
}
