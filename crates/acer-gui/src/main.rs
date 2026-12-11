mod anim;
mod backend;
mod views;
mod window;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use acer_core::ipc::DEFAULT_SOCKET_PATH;
use clap::Parser;
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;

use crate::backend::spawn_backend;
use crate::window::MainWindow;

const APP_ID: &str = "com.acer.a715_59g.Control";
const STYLE_CSS: &str = include_str!("style.css");

#[derive(Debug, Parser)]
#[command(name = "acer-gui", about = "Acer Aspire A715-59G Control Center")]
struct CliArgs {
    /// Run with an in-process mock EC & sysfs backend (no daemon required)
    #[arg(long)]
    demo: bool,

    /// Path to acer-daemon UNIX socket
    #[arg(long, default_value = DEFAULT_SOCKET_PATH)]
    socket: PathBuf,
}

fn load_css() {
    let provider = gtk4::CssProvider::new();
    provider.connect_parsing_error(|_, section, err| {
        eprintln!(
            "CSS parse warning at {}:{}: {err}",
            section.start_location().lines() + 1,
            section.start_location().line_chars() + 1
        );
    });
    provider.load_from_string(STYLE_CSS);
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn main() -> glib::ExitCode {
    let args = CliArgs::parse();
    let demo = args.demo;
    let socket = args.socket;

    let app = adw::Application::new(Some(APP_ID), gio::ApplicationFlags::NON_UNIQUE);

    app.connect_startup(|_| {
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
        load_css();
    });

    app.connect_activate(move |app| {
        let backend = Rc::new(spawn_backend(demo, socket.clone()));
        let main_win = Rc::new(MainWindow::new(app, backend.clone()));

        // Poll backend events on the GTK main loop every 16ms (~60Hz, non-blocking try_recv).
        let backend_poll = backend.clone();
        let win_poll = main_win.clone();
        let source_id = glib::timeout_add_local(Duration::from_millis(16), move || {
            while let Ok(ev) = backend_poll.event_rx.try_recv() {
                win_poll.handle_event(ev, &backend_poll);
            }
            glib::ControlFlow::Continue
        });

        let source_slot = Rc::new(std::cell::RefCell::new(Some(source_id)));
        let backend_close = backend.clone();
        main_win.window.connect_close_request(move |_| {
            if let Some(id) = source_slot.borrow_mut().take() {
                id.remove();
            }
            backend_close.shutdown();
            glib::Propagation::Proceed
        });

        main_win.window.present();
    });

    app.run_with_args::<&str>(&[])
}
