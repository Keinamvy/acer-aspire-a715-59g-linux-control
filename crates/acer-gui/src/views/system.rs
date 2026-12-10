use std::cell::Cell;
use std::rc::Rc;

use acer_core::ipc::PeripheralTarget;
use acer_core::peripherals::PeripheralState;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::backend::{BackendCommand, BackendHandle, ConnectionMode};

#[derive(Clone)]
pub struct SystemView {
    pub widget: gtk4::Box,
    webcam_row: adw::SwitchRow,
    touchpad_row: adw::SwitchRow,
    win_lock_row: adw::SwitchRow,
    fn_lock_row: adw::SwitchRow,
    fn_swap_row: adw::SwitchRow,
    wake_lid_row: adw::SwitchRow,
    clamshell_row: adw::SwitchRow,
    apply_boot_row: adw::SwitchRow,
    mode_badge: gtk4::Label,
    lid_badge: gtk4::Label,
    syncing: Rc<Cell<bool>>,
}

impl SystemView {
    pub fn new(backend: Rc<BackendHandle>) -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 14);
        root.set_margin_top(16);
        root.set_margin_bottom(16);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let syncing = Rc::new(Cell::new(false));

        let periph_group = adw::PreferencesGroup::new();
        periph_group.set_title("Peripherals");

        let make_row = |title: &str, target: PeripheralTarget| -> adw::SwitchRow {
            let row = adw::SwitchRow::builder().title(title).build();
            let b = backend.clone();
            let sync_f = syncing.clone();
            row.connect_active_notify(move |r| {
                if sync_f.get() {
                    return;
                }
                b.send(BackendCommand::SetPeripheral {
                    target,
                    enable: r.is_active(),
                });
            });
            periph_group.add(&row);
            row
        };

        let webcam_row = make_row("Webcam", PeripheralTarget::Webcam);
        let touchpad_row = make_row("Trackpad", PeripheralTarget::Touchpad);
        let win_lock_row = make_row("Win Lock", PeripheralTarget::WinLock);
        let fn_lock_row = make_row("Fn Lock", PeripheralTarget::FnLock);
        let fn_swap_row = make_row("Fn / Win Swap", PeripheralTarget::FnSwap);
        let wake_lid_row = make_row("Wake on Lid", PeripheralTarget::WakeOnLid);
        let clamshell_row = make_row("Clamshell", PeripheralTarget::Clamshell);

        root.append(&periph_group);

        let daemon_group = adw::PreferencesGroup::new();
        daemon_group.set_title("Service");

        let apply_boot_row = adw::SwitchRow::builder().title("Apply on Boot").build();
        {
            let b = backend.clone();
            let sync_f = syncing.clone();
            apply_boot_row.connect_active_notify(move |r| {
                if sync_f.get() {
                    return;
                }
                b.send(BackendCommand::SetApplyOnBoot(r.is_active()));
            });
        }
        daemon_group.add(&apply_boot_row);

        let conn_row = adw::ActionRow::builder().title("Transport").build();
        let mode_badge = gtk4::Label::new(Some("Offline"));
        mode_badge.add_css_class("pill");
        mode_badge.set_valign(gtk4::Align::Center);
        conn_row.add_suffix(&mode_badge);
        daemon_group.add(&conn_row);

        let lid_row = adw::ActionRow::builder().title("Lid Sensor").build();
        let lid_badge = gtk4::Label::new(Some("Open"));
        lid_badge.add_css_class("pill");
        lid_badge.set_valign(gtk4::Align::Center);
        lid_row.add_suffix(&lid_badge);
        daemon_group.add(&lid_row);

        root.append(&daemon_group);

        Self {
            widget: root,
            webcam_row,
            touchpad_row,
            win_lock_row,
            fn_lock_row,
            fn_swap_row,
            wake_lid_row,
            clamshell_row,
            apply_boot_row,
            mode_badge,
            lid_badge,
            syncing,
        }
    }

    pub fn update_peripherals(&self, p: &PeripheralState, apply_on_boot: bool) {
        self.syncing.set(true);
        self.webcam_row.set_active(p.webcam);
        self.touchpad_row.set_active(p.touchpad);
        self.win_lock_row.set_active(p.win_lock);
        self.fn_lock_row.set_active(p.fn_lock);
        self.fn_swap_row.set_active(p.fn_swap);
        self.wake_lid_row.set_active(p.wake_on_lid);
        self.clamshell_row.set_active(p.clamshell_mode);
        self.apply_boot_row.set_active(apply_on_boot);
        self.syncing.set(false);

        self.lid_badge
            .set_text(if p.lid_open { "Open" } else { "Closed" });
    }

    pub fn update_telemetry_flags(&self, clamshell_mode: bool, apply_on_boot: bool) {
        self.syncing.set(true);
        self.clamshell_row.set_active(clamshell_mode);
        self.apply_boot_row.set_active(apply_on_boot);
        self.syncing.set(false);
    }

    pub fn update_connection_mode(&self, mode: ConnectionMode) {
        self.mode_badge.set_text(mode.system_label());
        self.mode_badge.remove_css_class("pill-live");
        self.mode_badge.remove_css_class("pill-demo");
        self.mode_badge.remove_css_class("pill-offline");
        match mode {
            ConnectionMode::LiveEc => self.mode_badge.add_css_class("pill-live"),
            ConnectionMode::MockDaemon | ConnectionMode::Demo => {
                self.mode_badge.add_css_class("pill-demo")
            }
            ConnectionMode::Offline => self.mode_badge.add_css_class("pill-offline"),
        }
    }
}
