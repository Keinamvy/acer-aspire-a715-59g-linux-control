use std::cell::{Cell, RefCell};
use std::rc::Rc;

use acer_core::power::{PowerProfile, PowerStatus, AC_BRICK_WATTS};
use gtk4::prelude::*;

use crate::anim::AnimatedScalar;
use crate::backend::{BackendCommand, BackendHandle};

pub const PERFORMANCE_GPU_OPTIONS: [u32; 4] = [35, 45, 55, 60];

pub fn clamp_performance_gpu_watts(watts: u32) -> u32 {
    watts.clamp(15, PowerProfile::Performance.max_gpu_watts())
}

pub fn performance_dropdown_index(watts: Option<u32>) -> u32 {
    let target = clamp_performance_gpu_watts(watts.unwrap_or(60));
    PERFORMANCE_GPU_OPTIONS
        .iter()
        .enumerate()
        .min_by_key(|&(_, &opt)| opt.abs_diff(target))
        .map(|(idx, _)| idx as u32)
        .unwrap_or(3)
}

pub fn profile_accent_class(profile: Option<PowerProfile>) -> &'static str {
    match profile {
        Some(PowerProfile::Entertainment) => "accent-entertainment",
        Some(PowerProfile::Performance) => "accent-performance",
        Some(PowerProfile::Quiet) => "accent-quiet",
        Some(PowerProfile::PowerSaving) => "accent-powersaving",
        None => "accent-entertainment",
    }
}

pub fn brick_budget_used(power: &PowerStatus) -> u32 {
    let cpu = power.peci.pl1_watts.round().max(0.0) as u32;
    let gpu = if power.gpu.runtime_status == "suspended" {
        0
    } else {
        power
            .gpu
            .limit_watts
            .map(|w| w.round().max(0.0) as u32)
            .unwrap_or_else(|| {
                power
                    .profile
                    .and_then(PowerProfile::default_gpu_watts)
                    .unwrap_or(0)
            })
    };
    cpu.saturating_add(gpu)
}

struct ProfileCard {
    profile: PowerProfile,
    container: gtk4::Box,
}

#[derive(Clone)]
pub struct PowerView {
    pub widget: gtk4::Box,
    cards: Rc<Vec<ProfileCard>>,
    perf_dropdown: gtk4::DropDown,
    perf_gpu_watts: Rc<Cell<u32>>,
    syncing_dropdown: Rc<Cell<bool>>,
    peci_label: gtk4::Label,
    peci_bar: gtk4::ProgressBar,
    peci_anim: AnimatedScalar,
    rapl_label: gtk4::Label,
    gpu_label: gtk4::Label,
    gpu_pci_pill: gtk4::Label,
    gpu_bar: gtk4::ProgressBar,
    gpu_anim: AnimatedScalar,
    brick_label: gtk4::Label,
    brick_bar: gtk4::ProgressBar,
    brick_anim: AnimatedScalar,
}

impl PowerView {
    pub fn new(backend: Rc<BackendHandle>) -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 14);
        root.set_margin_top(16);
        root.set_margin_bottom(16);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let grid = gtk4::Grid::new();
        grid.set_row_spacing(12);
        grid.set_column_spacing(12);
        grid.set_row_homogeneous(true);
        grid.set_column_homogeneous(true);

        let perf_gpu_watts = Rc::new(Cell::new(60u32));
        let syncing_dropdown = Rc::new(Cell::new(false));
        let active_profile_ref: Rc<RefCell<Option<PowerProfile>>> = Rc::new(RefCell::new(None));

        let perf_labels: Vec<&str> = vec!["35W", "45W", "55W", "60W"];
        let perf_model = gtk4::StringList::new(&perf_labels);
        let perf_dropdown = gtk4::DropDown::new(Some(perf_model), gtk4::Expression::NONE);
        perf_dropdown.set_selected(3); // 60W Performance GPU cap default
        perf_dropdown.add_css_class("compact-dropdown");
        perf_dropdown.set_valign(gtk4::Align::Center);
        perf_dropdown.set_tooltip_text(Some("dGPU cap (<=60W)"));

        let specs = [
            (
                PowerProfile::Entertainment,
                "profile-entertainment",
                "power-profile-balanced-symbolic",
                "45W • 75W",
                0,
                0,
            ),
            (
                PowerProfile::Performance,
                "profile-performance",
                "power-profile-performance-symbolic",
                "60W • 60W",
                1,
                0,
            ),
            (
                PowerProfile::Quiet,
                "profile-quiet",
                "audio-volume-low-symbolic",
                "15W • 25W",
                0,
                1,
            ),
            (
                PowerProfile::PowerSaving,
                "profile-powersaving",
                "power-profile-power-saver-symbolic",
                "15W • D3cold",
                1,
                1,
            ),
        ];

        let mut cards = Vec::with_capacity(4);
        let mut hits = Vec::with_capacity(4);
        for (profile, cls, icon_name, watt_text, col, row) in specs {
            let card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
            card.add_css_class("profile-card");
            card.add_css_class(cls);

            let hit = gtk4::Button::new();
            hit.add_css_class("profile-hit");
            hit.set_hexpand(true);
            hit.set_vexpand(true);

            let hit_body = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
            let top_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            let icon = gtk4::Image::from_icon_name(icon_name);
            icon.set_pixel_size(18);
            let title = gtk4::Label::new(Some(profile.label()));
            title.add_css_class("profile-title");
            title.set_xalign(0.0);
            title.set_hexpand(true);

            top_row.append(&icon);
            top_row.append(&title);
            hit_body.append(&top_row);

            let bottom_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            let watt_pill = gtk4::Label::new(Some(watt_text));
            watt_pill.add_css_class("pill");
            watt_pill.add_css_class("watt-pill");
            watt_pill.set_halign(gtk4::Align::Start);
            bottom_row.append(&watt_pill);

            if profile == PowerProfile::Performance {
                hit_body.append(&bottom_row);
                hit.set_child(Some(&hit_body));
                card.append(&hit);

                let cap_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
                let cap_lbl = gtk4::Label::new(Some("dGPU Limit"));
                cap_lbl.add_css_class("dim-label");
                cap_lbl.set_hexpand(true);
                cap_lbl.set_xalign(0.0);
                cap_row.append(&cap_lbl);
                cap_row.append(&perf_dropdown);
                card.append(&cap_row);
            } else {
                hit_body.append(&bottom_row);
                hit.set_child(Some(&hit_body));
                card.append(&hit);
            }

            grid.attach(&card, col, row, 1, 1);
            cards.push(ProfileCard {
                profile,
                container: card,
            });
            hits.push((profile, hit));
        }

        let cards_rc = Rc::new(cards);
        for (profile, hit) in hits {
            let b = backend.clone();
            let perf_w = perf_gpu_watts.clone();
            let cards_c = cards_rc.clone();
            let active_prof = active_profile_ref.clone();
            hit.connect_clicked(move |_| {
                *active_prof.borrow_mut() = Some(profile);
                for c in cards_c.iter() {
                    if c.profile == profile {
                        c.container.add_css_class("active");
                    } else {
                        c.container.remove_css_class("active");
                    }
                }
                let gpu_watts = if profile == PowerProfile::Performance {
                    Some(clamp_performance_gpu_watts(perf_w.get()))
                } else {
                    None
                };
                b.send(BackendCommand::SetPowerProfile { profile, gpu_watts });
            });
        }

        // Dropdown changes immediately apply if Performance is active, or store ceiling for next switch.
        {
            let b = backend.clone();
            let perf_w = perf_gpu_watts.clone();
            let syncing = syncing_dropdown.clone();
            let active_prof = active_profile_ref.clone();
            perf_dropdown.connect_selected_notify(move |dd| {
                let idx = dd.selected() as usize;
                let watts = PERFORMANCE_GPU_OPTIONS.get(idx).copied().unwrap_or(60);
                let clamped = clamp_performance_gpu_watts(watts);
                perf_w.set(clamped);
                if syncing.get() {
                    return;
                }
                if *active_prof.borrow() == Some(PowerProfile::Performance) {
                    b.send(BackendCommand::SetPowerProfile {
                        profile: PowerProfile::Performance,
                        gpu_watts: Some(clamped),
                    });
                }
            });
        }

        root.append(&grid);

        // Live telemetry readout card
        let telemetry_card = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        telemetry_card.add_css_class("frosted-card");

        let cols = gtk4::Box::new(gtk4::Orientation::Horizontal, 16);
        cols.set_homogeneous(true);

        // Col 1: PECI PL1/PL2
        let peci_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let peci_title = gtk4::Label::new(Some("PL1 / PL2 PECI"));
        peci_title.add_css_class("section-label");
        peci_title.set_xalign(0.0);
        let peci_label = gtk4::Label::new(Some("45W / 115W"));
        peci_label.add_css_class("metric-medium");
        peci_label.set_xalign(0.0);
        let peci_bar = gtk4::ProgressBar::new();
        peci_bar.add_css_class("telemetry-bar");
        peci_box.append(&peci_title);
        peci_box.append(&peci_label);
        peci_box.append(&peci_bar);

        // Col 2: RAPL
        let rapl_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let rapl_title = gtk4::Label::new(Some("RAPL"));
        rapl_title.add_css_class("section-label");
        rapl_title.set_xalign(0.0);
        let rapl_label = gtk4::Label::new(Some("MSR 45W · MMIO 45W"));
        rapl_label.add_css_class("metric-medium");
        rapl_label.set_xalign(0.0);
        let rapl_sub = gtk4::Label::new(Some("Intel Package"));
        rapl_sub.add_css_class("dim-label");
        rapl_sub.set_xalign(0.0);
        rapl_box.append(&rapl_title);
        rapl_box.append(&rapl_label);
        rapl_box.append(&rapl_sub);

        // Col 3: dGPU
        let gpu_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let gpu_hdr = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let gpu_title = gtk4::Label::new(Some("dGPU"));
        gpu_title.add_css_class("section-label");
        gpu_title.set_xalign(0.0);
        gpu_title.set_hexpand(true);
        let gpu_pci_pill = gtk4::Label::new(Some("active · on"));
        gpu_pci_pill.add_css_class("pill");
        gpu_hdr.append(&gpu_title);
        gpu_hdr.append(&gpu_pci_pill);

        let gpu_label = gtk4::Label::new(Some("33.8W / 75W"));
        gpu_label.add_css_class("metric-medium");
        gpu_label.set_xalign(0.0);
        let gpu_bar = gtk4::ProgressBar::new();
        gpu_bar.add_css_class("telemetry-bar");
        gpu_bar.add_css_class("accent-gpu");
        gpu_box.append(&gpu_hdr);
        gpu_box.append(&gpu_label);
        gpu_box.append(&gpu_bar);

        cols.append(&peci_box);
        cols.append(&rapl_box);
        cols.append(&gpu_box);
        telemetry_card.append(&cols);

        // 135W brick budget strip
        let brick_sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
        brick_sep.set_opacity(0.25);
        telemetry_card.append(&brick_sep);

        let brick_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let brick_title = gtk4::Label::new(Some("135W Brick"));
        brick_title.add_css_class("section-label");
        let brick_bar = gtk4::ProgressBar::new();
        brick_bar.add_css_class("telemetry-bar");
        brick_bar.add_css_class("accent-brick");
        brick_bar.set_hexpand(true);
        brick_bar.set_valign(gtk4::Align::Center);
        let brick_label = gtk4::Label::new(Some("120W / 135W"));
        brick_label.add_css_class("metric-small");
        brick_row.append(&brick_title);
        brick_row.append(&brick_bar);
        brick_row.append(&brick_label);
        telemetry_card.append(&brick_row);

        root.append(&telemetry_card);

        let peci_bar_ref = peci_bar.clone();
        let peci_anim = AnimatedScalar::new(&peci_bar, 0.39, 180, move |v| {
            peci_bar_ref.set_fraction(v.clamp(0.0, 1.0));
        });

        let gpu_bar_ref = gpu_bar.clone();
        let gpu_anim = AnimatedScalar::new(&gpu_bar, 0.45, 180, move |v| {
            gpu_bar_ref.set_fraction(v.clamp(0.0, 1.0));
        });

        let brick_bar_ref = brick_bar.clone();
        let brick_anim = AnimatedScalar::new(&brick_bar, 120.0 / 135.0, 180, move |v| {
            brick_bar_ref.set_fraction(v.clamp(0.0, 1.0));
        });

        // Keep active_profile_ref wired via update_power
        let view = Self {
            widget: root,
            cards: cards_rc,
            perf_dropdown,
            perf_gpu_watts,
            syncing_dropdown,
            peci_label,
            peci_bar,
            peci_anim,
            rapl_label,
            gpu_label,
            gpu_pci_pill,
            gpu_bar,
            gpu_anim,
            brick_label,
            brick_bar,
            brick_anim,
        };

        // Store shared active profile handle inside widget data so dropdown knows current profile.
        unsafe {
            view.widget.set_data("active-profile-ref", active_profile_ref);
        }

        view
    }

    pub fn update(&self, power: &PowerStatus, custom_perf_gpu: Option<u32>) {
        if let Some(slot) =
            unsafe { self.widget.data::<Rc<RefCell<Option<PowerProfile>>>>("active-profile-ref") }
        {
            *unsafe { slot.as_ref() }.borrow_mut() = power.profile;
        }

        for card in self.cards.iter() {
            if power.profile == Some(card.profile) {
                card.container.add_css_class("active");
            } else {
                card.container.remove_css_class("active");
            }
        }

        if power.profile == Some(PowerProfile::Performance) {
            let watts = power
                .gpu
                .limit_watts
                .map(|w| w.round() as u32)
                .or(custom_perf_gpu);
            if let Some(w) = watts {
                let clamped = clamp_performance_gpu_watts(w);
                self.perf_gpu_watts.set(clamped);
                self.syncing_dropdown.set(true);
                self.perf_dropdown
                    .set_selected(performance_dropdown_index(Some(clamped)));
                self.syncing_dropdown.set(false);
            }
        }

        self.peci_label.set_text(&format!(
            "{:.0}W / {:.0}W",
            power.peci.pl1_watts, power.peci.pl2_watts
        ));
        self.peci_anim
            .animate_to((power.peci.pl1_watts as f64 / 115.0).clamp(0.0, 1.0));
        let _ = &self.peci_bar;

        let msr = power
            .rapl
            .msr_pl1_watts
            .map(|w| format!("{w:.0}W"))
            .unwrap_or_else(|| "--".into());
        let mmio = power
            .rapl
            .mmio_pl1_watts
            .map(|w| format!("{w:.0}W"))
            .unwrap_or_else(|| "--".into());
        self.rapl_label.set_text(&format!("MSR {msr} · MMIO {mmio}"));

        if power.gpu.runtime_status == "suspended" || !power.gpu.present {
            self.gpu_label.set_text("D3cold");
            self.gpu_pci_pill
                .set_text(&format!("{} · {}", power.gpu.runtime_status, power.gpu.power_control));
            self.gpu_anim.animate_to(0.0);
        } else {
            let draw = power
                .gpu
                .draw_watts
                .map(|w| format!("{w:.1}W"))
                .unwrap_or_else(|| "--".into());
            let cap = power
                .gpu
                .limit_watts
                .map(|w| format!("{w:.0}W"))
                .unwrap_or_else(|| "--".into());
            self.gpu_label.set_text(&format!("{draw} / {cap}"));
            self.gpu_pci_pill
                .set_text(&format!("{} · {}", power.gpu.runtime_status, power.gpu.power_control));
            let frac = match (power.gpu.draw_watts, power.gpu.limit_watts) {
                (Some(d), Some(l)) if l > 0.0 => (d as f64 / l as f64).clamp(0.0, 1.0),
                _ => 0.0,
            };
            self.gpu_anim.animate_to(frac);
        }
        let _ = &self.gpu_bar;

        let used = brick_budget_used(power);
        self.brick_label
            .set_text(&format!("{used}W / {AC_BRICK_WATTS}W"));
        self.brick_anim
            .animate_to((used as f64 / AC_BRICK_WATTS as f64).clamp(0.0, 1.0));
        let _ = &self.brick_bar;
    }
}
