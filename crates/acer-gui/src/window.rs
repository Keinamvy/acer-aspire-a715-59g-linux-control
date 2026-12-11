use std::rc::Rc;

use acer_core::ipc::{FullStatus, TelemetrySnapshot};
use acer_core::power::PowerProfile;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::backend::{BackendCommand, BackendEvent, BackendHandle, ConnectionMode};
use crate::views::battery::BatteryView;
use crate::views::fans::FansView;
use crate::views::keyboard::KeyboardView;
use crate::views::power::{profile_accent_class, PowerView};
use crate::views::system::SystemView;

const NAV_ITEMS: [(&str, &str, &str); 5] = [
    ("power", "Power", "power-profile-balanced-symbolic"),
    ("fans", "Fans", "weather-windy-symbolic"),
    ("keyboard", "Keyboard", "input-keyboard-symbolic"),
    ("battery", "Battery", "battery-symbolic"),
    ("system", "System", "preferences-system-symbolic"),
];

pub struct MainWindow {
    pub window: adw::ApplicationWindow,
    toast_overlay: adw::ToastOverlay,
    header_title: gtk4::Label,
    header_mode_pill: gtk4::Label,
    sidebar_dot: gtk4::Box,
    sidebar_temps_lbl: gtk4::Label,
    sidebar_profile_lbl: gtk4::Label,
    power_view: PowerView,
    fans_view: FansView,
    keyboard_view: KeyboardView,
    battery_view: BatteryView,
    system_view: SystemView,
}

impl MainWindow {
    pub fn new(app: &adw::Application, backend: Rc<BackendHandle>) -> Self {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Acer Control")
            .default_width(940)
            .default_height(620)
            .build();
        window.add_css_class("smoked-window");
        window.set_size_request(540, 460);

        let toast_overlay = adw::ToastOverlay::new();
        let split_view = adw::NavigationSplitView::new();
        split_view.set_min_sidebar_width(205.0);
        split_view.set_max_sidebar_width(235.0);
        split_view.set_sidebar_width_fraction(0.24);

        // Responsive collapse below 680sp
        let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            680.0,
            adw::LengthUnit::Sp,
        ));
        bp.add_setter(&split_view, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(bp);

        // Sidebar pane
        let sidebar_box = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        sidebar_box.add_css_class("sidebar-pane");

        let sidebar_toolbar = adw::ToolbarView::new();
        let sidebar_hdr = adw::HeaderBar::new();
        sidebar_hdr.set_show_end_title_buttons(false);
        sidebar_hdr.set_show_start_title_buttons(false);
        let brand_lbl = gtk4::Label::new(Some("A715-59G"));
        brand_lbl.add_css_class("brand-title");
        sidebar_hdr.set_title_widget(Some(&brand_lbl));
        sidebar_toolbar.add_top_bar(&sidebar_hdr);

        let nav_list = gtk4::ListBox::new();
        nav_list.add_css_class("nav-list");
        nav_list.set_selection_mode(gtk4::SelectionMode::Single);
        nav_list.set_vexpand(true);

        for (slug, title, icon_name) in NAV_ITEMS {
            let row = gtk4::ListBoxRow::new();
            row.set_widget_name(slug);

            let row_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            let icon = gtk4::Image::from_icon_name(icon_name);
            icon.set_pixel_size(16);
            let lbl = gtk4::Label::new(Some(title));
            lbl.set_xalign(0.0);
            lbl.set_hexpand(true);
            row_box.append(&icon);
            row_box.append(&lbl);
            row.set_child(Some(&row_box));
            nav_list.append(&row);
        }
        sidebar_box.append(&nav_list);

        // Bottom live telemetry pill in sidebar
        let footer_card = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        footer_card.add_css_class("sidebar-telemetry");
        footer_card.set_margin_start(10);
        footer_card.set_margin_end(10);
        footer_card.set_margin_bottom(10);

        let top_pill_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let sidebar_dot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        sidebar_dot.add_css_class("status-dot");
        sidebar_dot.set_valign(gtk4::Align::Center);

        let sidebar_temps_lbl = gtk4::Label::new(Some("CPU --°C | GPU --°C"));
        sidebar_temps_lbl.add_css_class("metric-small");
        sidebar_temps_lbl.set_xalign(0.0);
        sidebar_temps_lbl.set_hexpand(true);

        top_pill_row.append(&sidebar_dot);
        top_pill_row.append(&sidebar_temps_lbl);

        let sidebar_profile_lbl = gtk4::Label::new(Some("Connecting"));
        sidebar_profile_lbl.add_css_class("dim-label");
        sidebar_profile_lbl.set_xalign(0.0);

        footer_card.append(&top_pill_row);
        footer_card.append(&sidebar_profile_lbl);
        sidebar_box.append(&footer_card);

        sidebar_toolbar.set_content(Some(&sidebar_box));
        let sidebar_page = adw::NavigationPage::new(&sidebar_toolbar, "Acer Control");
        split_view.set_sidebar(Some(&sidebar_page));

        // Content pane
        let content_toolbar = adw::ToolbarView::new();
        let content_hdr = adw::HeaderBar::new();
        content_hdr.add_css_class("content-header");

        let hdr_title_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let header_title = gtk4::Label::new(Some("Power"));
        header_title.add_css_class("view-title");
        let header_mode_pill = gtk4::Label::new(Some("Offline"));
        header_mode_pill.add_css_class("pill");
        header_mode_pill.add_css_class("pill-offline");
        hdr_title_box.append(&header_title);
        hdr_title_box.append(&header_mode_pill);
        content_hdr.set_title_widget(Some(&hdr_title_box));

        let refresh_btn = gtk4::Button::from_icon_name("view-refresh-symbolic");
        refresh_btn.set_tooltip_text(Some("Refresh"));
        {
            let b = backend.clone();
            refresh_btn.connect_clicked(move |_| {
                b.send(BackendCommand::Refresh);
            });
        }
        content_hdr.pack_end(&refresh_btn);
        content_toolbar.add_top_bar(&content_hdr);

        // View Stack (Crossfade 180ms)
        let stack = gtk4::Stack::new();
        stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
        stack.set_transition_duration(180);

        let power_view = PowerView::new(backend.clone());
        let fans_view = FansView::new(backend.clone());
        let keyboard_view = KeyboardView::new(backend.clone());
        let battery_view = BatteryView::new(backend.clone());
        let system_view = SystemView::new(backend.clone());

        let wrap_page = |w: &gtk4::Box| -> gtk4::ScrolledWindow {
            let clamp = adw::Clamp::new();
            clamp.set_maximum_size(780);
            clamp.set_child(Some(w));
            let scroller = gtk4::ScrolledWindow::new();
            scroller.set_hscrollbar_policy(gtk4::PolicyType::Never);
            scroller.set_vscrollbar_policy(gtk4::PolicyType::Automatic);
            scroller.set_child(Some(&clamp));
            scroller
        };

        stack.add_named(&wrap_page(&power_view.widget), Some("power"));
        stack.add_named(&wrap_page(&fans_view.widget), Some("fans"));
        stack.add_named(&wrap_page(&keyboard_view.widget), Some("keyboard"));
        stack.add_named(&wrap_page(&battery_view.widget), Some("battery"));
        stack.add_named(&wrap_page(&system_view.widget), Some("system"));

        content_toolbar.set_content(Some(&stack));
        let content_page = adw::NavigationPage::new(&content_toolbar, "Power");
        split_view.set_content(Some(&content_page));

        // Navigation row activation
        {
            let stack_c = stack.clone();
            let title_c = header_title.clone();
            let split_c = split_view.clone();
            let page_c = content_page.clone();
            nav_list.connect_row_selected(move |_, opt_row| {
                let Some(row) = opt_row else {
                    return;
                };
                let slug = row.widget_name();
                if let Some((_, label, _)) = NAV_ITEMS.iter().find(|&&(s, _, _)| s == slug.as_str())
                {
                    stack_c.set_visible_child_name(slug.as_str());
                    title_c.set_text(label);
                    page_c.set_title(label);
                    split_c.set_show_content(true);
                }
            });
        }

        if let Some(first_row) = nav_list.row_at_index(0) {
            nav_list.select_row(Some(&first_row));
        }

        toast_overlay.set_child(Some(&split_view));
        window.set_content(Some(&toast_overlay));

        Self {
            window,
            toast_overlay,
            header_title,
            header_mode_pill,
            sidebar_dot,
            sidebar_temps_lbl,
            sidebar_profile_lbl,
            power_view,
            fans_view,
            keyboard_view,
            battery_view,
            system_view,
        }
    }

    pub fn handle_event(&self, event: BackendEvent, backend: &BackendHandle) {
        match event {
            BackendEvent::Connected { mode, status } => {
                self.set_connection_mode(mode);
                self.apply_full_status(&status);
            }
            BackendEvent::Status { epoch, status } => {
                if backend.is_status_current(epoch) {
                    self.apply_full_status(&status);
                }
            }
            BackendEvent::Telemetry { epoch, snap } => {
                if backend.should_apply_telemetry(epoch) {
                    self.apply_telemetry(&snap, None);
                }
            }
            BackendEvent::CommandError(msg) => {
                self.show_toast(&msg);
            }
            BackendEvent::Disconnected(msg) => {
                self.set_connection_mode(ConnectionMode::Offline);
                self.sidebar_profile_lbl.set_text("Reconnecting");
                self.show_toast(&msg);
            }
        }
    }

    fn apply_full_status(&self, full: &FullStatus) {
        self.apply_telemetry(&full.telemetry, Some(full));
        self.system_view
            .update_peripherals(&full.peripherals, full.telemetry.apply_on_boot);
    }

    fn apply_telemetry(&self, snap: &TelemetrySnapshot, full: Option<&FullStatus>) {
        let custom_gpu = full.and_then(|f| f.config.power.custom_gpu_watts);
        let bat_cfg = full.map(|f| f.config.battery.clone()).unwrap_or_default();

        self.power_view.update(&snap.power, custom_gpu);
        self.fans_view.update(snap.power.profile, &snap.fan);
        self.keyboard_view
            .update(&snap.keyboard, snap.fan.cpu_temp_c.max(snap.fan.gpu_temp_c));
        self.battery_view.update(&snap.battery, &bat_cfg);
        if full.is_none() {
            self.system_view
                .update_telemetry_flags(snap.clamshell_mode, snap.apply_on_boot);
        }

        self.sidebar_temps_lbl.set_text(&format!(
            "CPU {}°C | GPU {}°C",
            snap.fan.cpu_temp_c, snap.fan.gpu_temp_c
        ));
        self.sidebar_profile_lbl.set_text(
            snap.power
                .profile
                .map(PowerProfile::label)
                .unwrap_or("Unknown"),
        );

        self.update_sidebar_dot(snap.power.profile, false);
        let _ = &self.header_title;
    }

    fn set_connection_mode(&self, mode: ConnectionMode) {
        self.header_mode_pill.set_text(mode.pill_text());
        self.header_mode_pill.remove_css_class("pill-live");
        self.header_mode_pill.remove_css_class("pill-demo");
        self.header_mode_pill.remove_css_class("pill-offline");
        match mode {
            ConnectionMode::LiveEc => self.header_mode_pill.add_css_class("pill-live"),
            ConnectionMode::MockDaemon | ConnectionMode::Demo => {
                self.header_mode_pill.add_css_class("pill-demo")
            }
            ConnectionMode::Offline => {
                self.header_mode_pill.add_css_class("pill-offline");
                self.update_sidebar_dot(None, true);
            }
        }
        self.system_view.update_connection_mode(mode);
    }

    fn update_sidebar_dot(&self, profile: Option<PowerProfile>, offline: bool) {
        for cls in [
            "accent-entertainment",
            "accent-performance",
            "accent-quiet",
            "accent-powersaving",
            "offline",
        ] {
            self.sidebar_dot.remove_css_class(cls);
        }
        if offline {
            self.sidebar_dot.add_css_class("offline");
        } else {
            self.sidebar_dot
                .add_css_class(profile_accent_class(profile));
        }
    }

    fn show_toast(&self, msg: &str) {
        let toast = adw::Toast::new(msg);
        toast.set_timeout(3);
        self.toast_overlay.add_toast(toast);
    }
}
