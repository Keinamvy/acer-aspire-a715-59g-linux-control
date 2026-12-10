use std::cell::Cell;
use std::rc::Rc;

use acer_core::battery::{validate_flexicharger, BatteryStatus};
use acer_core::config::BatteryConfig;
use gtk4::prelude::*;

use crate::anim::AnimatedScalar;
use crate::backend::{BackendCommand, BackendHandle};

/// Clamps FlexiCharger thresholds so `20 <= start < stop <= 100`.
pub fn clamp_flexi_thresholds(start_pct: u8, stop_pct: u8, edited_start: bool) -> (u8, u8) {
    let mut start = start_pct.clamp(20, 99);
    let mut stop = stop_pct.clamp(21, 100);
    if start >= stop {
        if edited_start {
            stop = start.saturating_add(1).min(100);
            if start >= stop {
                start = stop.saturating_sub(1);
            }
        } else {
            start = stop.saturating_sub(1).max(20);
            if start >= stop {
                stop = start.saturating_add(1);
            }
        }
    }
    (start, stop)
}

/// Formats concise FlexiCharger status badge and reports whether it is XRAM-confirmed.
pub fn flexi_badge_text(bat: &BatteryStatus, cfg: &BatteryConfig) -> (String, bool) {
    match &bat.flexicharger {
        Some(fc) if fc.enabled => (format!("XRAM · {}–{}%", fc.start_pct, fc.stop_pct), true),
        Some(_) => ("XRAM · 100%".into(), true),
        None if cfg.flexicharger_enabled => {
            (format!("Config · {}–{}%", cfg.start_pct, cfg.stop_pct), false)
        }
        None => ("100% Full".into(), false),
    }
}

#[derive(Clone)]
pub struct BatteryView {
    pub widget: gtk4::Box,
    pct_label: gtk4::Label,
    charge_bar: gtk4::ProgressBar,
    charge_anim: AnimatedScalar,
    ac_pill: gtk4::Label,
    cycles_pill: gtk4::Label,
    xram_pill: gtk4::Label,
    preset_60_80: gtk4::ToggleButton,
    preset_70_85: gtk4::ToggleButton,
    preset_100: gtk4::ToggleButton,
    preset_custom: gtk4::ToggleButton,
    start_scale: gtk4::Scale,
    stop_scale: gtk4::Scale,
    start_val_lbl: gtk4::Label,
    stop_val_lbl: gtk4::Label,
    dirty: Rc<Cell<bool>>,
    syncing: Rc<Cell<bool>>,
}

impl BatteryView {
    pub fn new(backend: Rc<BackendHandle>) -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 14);
        root.set_margin_top(16);
        root.set_margin_bottom(16);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let dirty = Rc::new(Cell::new(false));
        let syncing = Rc::new(Cell::new(false));

        // Status Card
        let status_card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        status_card.add_css_class("frosted-card");

        let top_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let pct_label = gtk4::Label::new(Some("84%"));
        pct_label.add_css_class("metric-large");
        pct_label.set_xalign(0.0);
        pct_label.set_hexpand(true);

        let ac_pill = gtk4::Label::new(Some("AC · Charging"));
        ac_pill.add_css_class("pill");
        ac_pill.add_css_class("pill-live");

        let cycles_pill = gtk4::Label::new(Some("42 cycles"));
        cycles_pill.add_css_class("pill");

        let xram_pill = gtk4::Label::new(Some("XRAM · 100%"));
        xram_pill.add_css_class("pill");

        top_row.append(&pct_label);
        top_row.append(&ac_pill);
        top_row.append(&cycles_pill);
        top_row.append(&xram_pill);

        let charge_bar = gtk4::ProgressBar::new();
        charge_bar.add_css_class("telemetry-bar");
        charge_bar.add_css_class("accent-battery");

        status_card.append(&top_row);
        status_card.append(&charge_bar);
        root.append(&status_card);

        // Thresholds Card
        let flexi_card = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        flexi_card.add_css_class("frosted-card");

        let hdr_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let hdr_lbl = gtk4::Label::new(Some("FlexiCharger"));
        hdr_lbl.add_css_class("section-label");
        hdr_lbl.set_hexpand(true);
        hdr_lbl.set_xalign(0.0);

        let presets_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        presets_box.add_css_class("segmented-group");

        let preset_60_80 = gtk4::ToggleButton::with_label("60–80%");
        let preset_70_85 = gtk4::ToggleButton::with_label("70–85%");
        let preset_100 = gtk4::ToggleButton::with_label("100%");
        let preset_custom = gtk4::ToggleButton::new();
        preset_70_85.set_group(Some(&preset_60_80));
        preset_100.set_group(Some(&preset_60_80));
        preset_custom.set_group(Some(&preset_60_80));

        for btn in [&preset_60_80, &preset_70_85, &preset_100] {
            btn.add_css_class("segmented-btn");
            btn.add_css_class("tabular-nums");
            presets_box.append(btn);
        }

        hdr_row.append(&hdr_lbl);
        hdr_row.append(&presets_box);
        flexi_card.append(&hdr_row);

        // Start slider
        let start_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let start_title = gtk4::Label::new(Some("Start"));
        start_title.add_css_class("dim-label");
        start_title.set_width_chars(5);
        start_title.set_xalign(0.0);
        let start_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 20.0, 99.0, 1.0);
        start_scale.set_value(60.0);
        start_scale.set_hexpand(true);
        start_scale.set_draw_value(false);
        let start_val_lbl = gtk4::Label::new(Some("60%"));
        start_val_lbl.add_css_class("metric-small");
        start_val_lbl.set_width_chars(4);
        start_val_lbl.set_xalign(1.0);
        start_row.append(&start_title);
        start_row.append(&start_scale);
        start_row.append(&start_val_lbl);

        // Stop slider
        let stop_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let stop_title = gtk4::Label::new(Some("Stop"));
        stop_title.add_css_class("dim-label");
        stop_title.set_width_chars(5);
        stop_title.set_xalign(0.0);
        let stop_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 21.0, 100.0, 1.0);
        stop_scale.set_value(80.0);
        stop_scale.set_hexpand(true);
        stop_scale.set_draw_value(false);
        let stop_val_lbl = gtk4::Label::new(Some("80%"));
        stop_val_lbl.add_css_class("metric-small");
        stop_val_lbl.set_width_chars(4);
        stop_val_lbl.set_xalign(1.0);
        stop_row.append(&stop_title);
        stop_row.append(&stop_scale);
        stop_row.append(&stop_val_lbl);

        flexi_card.append(&start_row);
        flexi_card.append(&stop_row);

        // Apply row
        let footer = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let range_pill = gtk4::Label::new(Some("20–100%"));
        range_pill.add_css_class("dim-label");
        range_pill.add_css_class("tabular-nums");
        range_pill.set_hexpand(true);
        range_pill.set_xalign(0.0);

        let apply_btn = gtk4::Button::with_label("Apply");
        apply_btn.add_css_class("pill-button");
        apply_btn.add_css_class("accent-primary");
        footer.append(&range_pill);
        footer.append(&apply_btn);
        flexi_card.append(&footer);

        root.append(&flexi_card);

        // Wire slider coupling & dirty flag
        {
            let stop_s = stop_scale.clone();
            let start_lbl = start_val_lbl.clone();
            let stop_lbl = stop_val_lbl.clone();
            let dirty_f = dirty.clone();
            let sync_f = syncing.clone();
            start_scale.connect_value_changed(move |s| {
                if sync_f.get() {
                    return;
                }
                dirty_f.set(true);
                let raw_start = s.value().round() as u8;
                let raw_stop = stop_s.value().round() as u8;
                let (cl_start, cl_stop) = clamp_flexi_thresholds(raw_start, raw_stop, true);
                sync_f.set(true);
                if cl_start != raw_start {
                    s.set_value(cl_start as f64);
                }
                if cl_stop != raw_stop {
                    stop_s.set_value(cl_stop as f64);
                }
                sync_f.set(false);
                start_lbl.set_text(&format!("{cl_start}%"));
                stop_lbl.set_text(&format!("{cl_stop}%"));
            });
        }

        {
            let start_s = start_scale.clone();
            let start_lbl = start_val_lbl.clone();
            let stop_lbl = stop_val_lbl.clone();
            let dirty_f = dirty.clone();
            let sync_f = syncing.clone();
            stop_scale.connect_value_changed(move |s| {
                if sync_f.get() {
                    return;
                }
                dirty_f.set(true);
                let raw_start = start_s.value().round() as u8;
                let raw_stop = s.value().round() as u8;
                let (cl_start, cl_stop) = clamp_flexi_thresholds(raw_start, raw_stop, false);
                sync_f.set(true);
                if cl_start != raw_start {
                    start_s.set_value(cl_start as f64);
                }
                if cl_stop != raw_stop {
                    s.set_value(cl_stop as f64);
                }
                sync_f.set(false);
                start_lbl.set_text(&format!("{cl_start}%"));
                stop_lbl.set_text(&format!("{cl_stop}%"));
            });
        }

        // Quick presets
        let wire_preset = |btn: &gtk4::ToggleButton, enabled: bool, start: u8, stop: u8| {
            let b = backend.clone();
            let sync_f = syncing.clone();
            let dirty_f = dirty.clone();
            let start_s = start_scale.clone();
            let stop_s = stop_scale.clone();
            let start_lbl = start_val_lbl.clone();
            let stop_lbl = stop_val_lbl.clone();
            btn.connect_toggled(move |t| {
                if sync_f.get() || !t.is_active() {
                    return;
                }
                dirty_f.set(false);
                sync_f.set(true);
                start_s.set_value(start as f64);
                stop_s.set_value(stop as f64);
                sync_f.set(false);
                start_lbl.set_text(&format!("{start}%"));
                stop_lbl.set_text(&format!("{stop}%"));
                b.send(BackendCommand::SetFlexiCharger {
                    enabled,
                    start_pct: start,
                    stop_pct: stop,
                });
            });
        };

        wire_preset(&preset_60_80, true, 60, 80);
        wire_preset(&preset_70_85, true, 70, 85);
        wire_preset(&preset_100, false, 80, 100);

        // Apply button
        {
            let b = backend.clone();
            let start_s = start_scale.clone();
            let stop_s = stop_scale.clone();
            let dirty_f = dirty.clone();
            apply_btn.connect_clicked(move |_| {
                let (start, stop) = clamp_flexi_thresholds(
                    start_s.value().round() as u8,
                    stop_s.value().round() as u8,
                    true,
                );
                if validate_flexicharger(start, stop).is_ok() {
                    dirty_f.set(false);
                    b.send(BackendCommand::SetFlexiCharger {
                        enabled: true,
                        start_pct: start,
                        stop_pct: stop,
                    });
                }
            });
        }

        let bar_ref = charge_bar.clone();
        let charge_anim = AnimatedScalar::new(&charge_bar, 0.84, 180, move |v| {
            bar_ref.set_fraction(v.clamp(0.0, 1.0));
        });

        Self {
            widget: root,
            pct_label,
            charge_bar,
            charge_anim,
            ac_pill,
            cycles_pill,
            xram_pill,
            preset_60_80,
            preset_70_85,
            preset_100,
            preset_custom,
            start_scale,
            stop_scale,
            start_val_lbl,
            stop_val_lbl,
            dirty,
            syncing,
        }
    }

    pub fn update(&self, bat: &BatteryStatus, cfg: &BatteryConfig) {
        let pct = bat
            .sysfs_capacity_pct
            .map(|p| p as u16)
            .unwrap_or(bat.ec_remaining_pct)
            .min(100);
        self.pct_label.set_text(&format!("{pct}%"));
        self.charge_anim.animate_to((pct as f64 / 100.0).clamp(0.0, 1.0));
        let _ = &self.charge_bar;

        let power_src = if bat.ac_online { "AC" } else { "Battery" };
        let status_txt = bat.sysfs_status.as_deref().unwrap_or("Idle");
        self.ac_pill.set_text(&format!("{power_src} · {status_txt}"));
        if bat.ac_online {
            self.ac_pill.add_css_class("pill-live");
        } else {
            self.ac_pill.remove_css_class("pill-live");
        }

        self.cycles_pill.set_text(&format!("{} cycles", bat.cycles));

        let (badge, xram_ok) = flexi_badge_text(bat, cfg);
        self.xram_pill.set_text(&badge);
        if xram_ok {
            self.xram_pill.add_css_class("pill-live");
        } else {
            self.xram_pill.remove_css_class("pill-live");
        }

        if self.dirty.get() {
            return;
        }

        let (enabled, start, stop) = match &bat.flexicharger {
            Some(fc) => (fc.enabled, fc.start_pct, fc.stop_pct),
            None => (cfg.flexicharger_enabled, cfg.start_pct, cfg.stop_pct),
        };
        let (start, stop) = clamp_flexi_thresholds(start, stop, true);

        self.syncing.set(true);
        self.start_scale.set_value(start as f64);
        self.stop_scale.set_value(stop as f64);
        self.start_val_lbl.set_text(&format!("{start}%"));
        self.stop_val_lbl.set_text(&format!("{stop}%"));

        if !enabled {
            self.preset_100.set_active(true);
        } else if start == 60 && stop == 80 {
            self.preset_60_80.set_active(true);
        } else if start == 70 && stop == 85 {
            self.preset_70_85.set_active(true);
        } else {
            self.preset_custom.set_active(true);
        }
        self.syncing.set(false);
    }
}
