use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use acer_core::fan::FanMode;
use acer_core::ipc::{
    IpcRequest, IpcResponse, PeripheralTarget, SyncIpcClient, TelemetrySnapshot, DEFAULT_SOCKET_PATH,
};
use acer_core::keyboard::{EffectSpeed, KeyboardEffect};
use acer_core::power::PowerProfile;
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{Category, Icon, Status, ToolTip, Tray};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::getuid;

const ICON_SIZE: usize = 64;
const ICON_BYTES: usize = ICON_SIZE * ICON_SIZE * 4;

const BG_PILL: (u8, u8, u8) = (0x12, 0x16, 0x1F);
const RING_ENTERTAINMENT: (u8, u8, u8) = (0x2D, 0xD4, 0xBF);
const RING_PERFORMANCE: (u8, u8, u8) = (0xF9, 0x73, 0x16);
const RING_QUIET: (u8, u8, u8) = (0x34, 0xD3, 0x99);
const RING_POWER_SAVING: (u8, u8, u8) = (0x60, 0xA5, 0xFA);
const RING_DISCONNECTED: (u8, u8, u8) = (0x6B, 0x72, 0x80);
const TEXT_CONNECTED: (u8, u8, u8) = (0xF8, 0xFA, 0xFC);
const TEXT_DISCONNECTED: (u8, u8, u8) = (0x9C, 0xA3, 0xAF);

const PROFILES: [(PowerProfile, &str); 4] = [
    (PowerProfile::Entertainment, "Entertainment  45W • 75W"),
    (PowerProfile::Performance, "Performance    60W • 60W"),
    (PowerProfile::Quiet, "Quiet          15W • 25W"),
    (PowerProfile::PowerSaving, "Power Saving   15W • D3cold"),
];

const KEYBOARD_EFFECTS: [(KeyboardEffect, &str); 5] = [
    (KeyboardEffect::Static, "Static"),
    (KeyboardEffect::Breath, "Breath (15-Color HW)"),
    (KeyboardEffect::Pulse, "Pulse (Active Color)"),
    (KeyboardEffect::Cycle, "Spectrum Cycle"),
    (KeyboardEffect::Thermal, "Thermal Reactive"),
];

const KEYBOARD_SPEEDS: [(EffectSpeed, &str); 3] = [
    (EffectSpeed::Slow, "Speed: Slow"),
    (EffectSpeed::Medium, "Speed: Normal"),
    (EffectSpeed::Fast, "Speed: Fast"),
];

enum CliAction {
    Run { socket_path: PathBuf },
    Help,
    Version,
}

#[derive(Debug, Clone)]
enum TrayCommand {
    Ipc(IpcRequest),
    OpenGui(Option<String>),
    Quit,
}

struct ShutdownSignal {
    stopped: AtomicBool,
    lock: Mutex<bool>,
    cvar: Condvar,
}

impl ShutdownSignal {
    fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            lock: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn trigger(&self) {
        self.stopped.store(true, Ordering::Release);
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.cvar.notify_all();
    }

    fn wait(&self) {
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*guard {
            guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Sleeps for up to `dur` unless shutdown is triggered first. Returns `true` if stopped.
    fn wait_timeout(&self, dur: Duration) -> bool {
        let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = self
            .cvar
            .wait_timeout_while(guard, dur, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

struct AcerTray {
    telemetry: Arc<Mutex<Option<TelemetrySnapshot>>>,
    cmd_tx: mpsc::Sender<TrayCommand>,
}

impl AcerTray {
    fn new(telemetry: Arc<Mutex<Option<TelemetrySnapshot>>>, cmd_tx: mpsc::Sender<TrayCommand>) -> Self {
        Self { telemetry, cmd_tx }
    }

    fn snapshot(&self) -> Option<TelemetrySnapshot> {
        self.telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn send_cmd(&self, cmd: TrayCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    fn build_title(&self) -> String {
        match self.snapshot() {
            Some(snap) => match snap.power.profile {
                Some(profile) => format!("{}°C • {}", snap.fan.cpu_temp_c, profile.label()),
                None => format!("{}°C • Acer Control", snap.fan.cpu_temp_c),
            },
            None => "Acer Control".into(),
        }
    }

    fn build_tooltip(&self) -> ToolTip {
        let title = self.build_title();
        let description = match self.snapshot() {
            Some(snap) => format!(
                "CPU {}°C • GPU {}°C • Fan {} ({} RPM)",
                snap.fan.cpu_temp_c,
                snap.fan.gpu_temp_c,
                snap.fan.mode.label(),
                snap.fan.cpu_rpm,
            ),
            None => "Daemon offline".into(),
        };
        ToolTip {
            title,
            description,
            ..Default::default()
        }
    }

    fn build_menu(&self) -> Vec<MenuItem<Self>> {
        let snap = self.snapshot();

        let selected_profile = snap
            .as_ref()
            .and_then(|s| s.power.profile)
            .and_then(|p| PROFILES.iter().position(|(candidate, _)| *candidate == p))
            .unwrap_or(usize::MAX);

        let profile_options: Vec<RadioItem> = PROFILES
            .iter()
            .map(|(_, label)| RadioItem {
                label: (*label).into(),
                ..Default::default()
            })
            .collect();

        let fan_locked = snap.as_ref().is_some_and(|s| {
            s.fan.locked_by_profile || s.power.profile.is_some_and(PowerProfile::locks_fan_control)
        });

        let fan_submenu = if fan_locked {
            vec![StandardItem {
                label: "Locked (Auto Policy)".into(),
                enabled: false,
                ..Default::default()
            }
            .into()]
        } else {
            let selected_fan = snap
                .as_ref()
                .map(|s| match s.fan.mode {
                    m if m.is_auto_family() => 0,
                    FanMode::Max => 1,
                    FanMode::Custom => 2,
                    _ => usize::MAX,
                })
                .unwrap_or(usize::MAX);

            vec![
                RadioGroup {
                    selected: selected_fan,
                    select: Box::new(|tray: &mut Self, idx: usize| {
                        let mode = match idx {
                            0 => FanMode::Auto,
                            1 => FanMode::Max,
                            2 => FanMode::Custom,
                            _ => return,
                        };
                        tray.send_cmd(TrayCommand::Ipc(IpcRequest::SetFanMode { mode }));
                    }),
                    options: vec![
                        RadioItem {
                            label: "Auto".into(),
                            ..Default::default()
                        },
                        RadioItem {
                            label: "Max Speed".into(),
                            ..Default::default()
                        },
                        RadioItem {
                            label: "Custom Curve".into(),
                            ..Default::default()
                        },
                    ],
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Reset Factory".into(),
                    activate: Box::new(|tray: &mut Self| {
                        tray.send_cmd(TrayCommand::Ipc(IpcRequest::ResetFanCurve));
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        };

        let selected_effect = snap
            .as_ref()
            .and_then(|s| KEYBOARD_EFFECTS.iter().position(|(e, _)| *e == s.keyboard.effect))
            .unwrap_or(usize::MAX);

        let effect_options: Vec<RadioItem> = KEYBOARD_EFFECTS
            .iter()
            .map(|(_, label)| RadioItem {
                label: (*label).into(),
                ..Default::default()
            })
            .collect();

        let selected_speed = snap
            .as_ref()
            .and_then(|s| KEYBOARD_SPEEDS.iter().position(|(sp, _)| *sp == s.keyboard.effect_speed))
            .unwrap_or(1);

        let speed_options: Vec<RadioItem> = KEYBOARD_SPEEDS
            .iter()
            .map(|(_, label)| RadioItem {
                label: (*label).into(),
                ..Default::default()
            })
            .collect();

        let clamshell_checked = snap.as_ref().is_some_and(|s| s.clamshell_mode);

        vec![
            StandardItem {
                label: "Open Control Center".into(),
                activate: Box::new(|tray: &mut Self| {
                    let token = ksni::current_xdg_activation_token();
                    tray.send_cmd(TrayCommand::OpenGui(token));
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            SubMenu {
                label: "Power Profile".into(),
                submenu: vec![RadioGroup {
                    selected: selected_profile,
                    select: Box::new(|tray: &mut Self, idx: usize| {
                        if let Some((profile, _)) = PROFILES.get(idx) {
                            tray.send_cmd(TrayCommand::Ipc(IpcRequest::SetPowerProfile {
                                profile: *profile,
                                gpu_watts: None,
                                pl1_watts: None,
                                pl2_watts: None,
                                sync_rapl: true,
                                sync_os: true,
                            }));
                        }
                    }),
                    options: profile_options,
                }
                .into()],
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Fan Mode".into(),
                submenu: fan_submenu,
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Keyboard Animation".into(),
                submenu: vec![
                    RadioGroup {
                        selected: selected_effect,
                        select: Box::new(|tray: &mut Self, idx: usize| {
                            if let Some((effect, _)) = KEYBOARD_EFFECTS.get(idx) {
                                tray.send_cmd(TrayCommand::Ipc(IpcRequest::SetKeyboardEffect {
                                    effect: *effect,
                                    speed: None,
                                }));
                            }
                        }),
                        options: effect_options,
                    }
                    .into(),
                    MenuItem::Separator,
                    RadioGroup {
                        selected: selected_speed,
                        select: Box::new(|tray: &mut Self, idx: usize| {
                            if let Some((speed, _)) = KEYBOARD_SPEEDS.get(idx) {
                                tray.send_cmd(TrayCommand::Ipc(IpcRequest::SetKeyboardEffectSpeed {
                                    speed: *speed,
                                }));
                            }
                        }),
                        options: speed_options,
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Clamshell Mode".into(),
                checked: clamshell_checked,
                activate: Box::new(|tray: &mut Self| {
                    let current = tray.snapshot().is_some_and(|s| s.clamshell_mode);
                    tray.send_cmd(TrayCommand::Ipc(IpcRequest::SetPeripheral {
                        target: PeripheralTarget::Clamshell,
                        enable: !current,
                    }));
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|tray: &mut Self| {
                    tray.send_cmd(TrayCommand::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

impl Tray for AcerTray {
    fn id(&self) -> String {
        env!("CARGO_PKG_NAME").into()
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn title(&self) -> String {
        self.build_title()
    }

    fn tool_tip(&self) -> ToolTip {
        self.build_tooltip()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let snap = self.snapshot();
        let (temp, profile) = match snap {
            Some(s) => (Some(s.fan.cpu_temp_c), s.power.profile),
            None => (None, None),
        };
        vec![render_tray_icon(temp, profile)]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let token = ksni::current_xdg_activation_token();
        self.send_cmd(TrayCommand::OpenGui(token));
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        self.build_menu()
    }
}

fn profile_ring_color(profile: Option<PowerProfile>, connected: bool) -> (u8, u8, u8) {
    if !connected {
        return RING_DISCONNECTED;
    }
    match profile {
        Some(PowerProfile::Entertainment) => RING_ENTERTAINMENT,
        Some(PowerProfile::Performance) => RING_PERFORMANCE,
        Some(PowerProfile::Quiet) => RING_QUIET,
        Some(PowerProfile::PowerSaving) => RING_POWER_SAVING,
        None => RING_DISCONNECTED,
    }
}

fn render_tray_icon(temp_c: Option<u8>, profile: Option<PowerProfile>) -> Icon {
    let mut data = vec![0u8; ICON_BYTES];
    let connected = temp_c.is_some();
    let ring = profile_ring_color(profile, connected);

    let center = (ICON_SIZE as f32 - 1.0) * 0.5;
    let outer_r = 30.0_f32;
    let inner_r = 27.0_f32;

    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();

            let cov_outer = (outer_r + 0.5 - dist).clamp(0.0, 1.0);
            if cov_outer <= 0.0 {
                continue;
            }
            let cov_inner = (inner_r + 0.5 - dist).clamp(0.0, 1.0);

            let (r, g, b) = lerp_rgb(ring, BG_PILL, cov_inner);
            let a = (cov_outer * 255.0).round().clamp(0.0, 255.0) as u8;
            set_pixel(&mut data, x, y, a, r, g, b);
        }
    }

    match temp_c {
        Some(temp) => {
            let text = temp.to_string();
            let len = text.len();
            if len <= 2 {
                let scale = 3usize;
                let glyph_w = 5 * scale;
                let glyph_h = 7 * scale;
                let digit_gap = 3usize;
                let deg_size = 6usize; // 3x3 ring scaled 2x
                let deg_gap = 2usize;

                let digits_w = len * glyph_w + len.saturating_sub(1) * digit_gap;
                let total_w = digits_w + deg_gap + deg_size;
                let start_x = (ICON_SIZE - total_w) / 2;
                let start_y = (ICON_SIZE - glyph_h) / 2;

                let mut cursor_x = start_x;
                for ch in text.chars() {
                    draw_glyph_5x7(&mut data, cursor_x, start_y, scale, ch, TEXT_CONNECTED);
                    cursor_x += glyph_w + digit_gap;
                }
                let deg_x = start_x + digits_w + deg_gap;
                draw_degree_3x3(&mut data, deg_x, start_y, 2, TEXT_CONNECTED);
            } else {
                let scale = 2usize;
                let glyph_w = 5 * scale;
                let glyph_h = 7 * scale;
                let digit_gap = 2usize;
                let deg_size = 4usize; // 4x4 ring at 1x
                let deg_gap = 1usize;

                let digits_w = len * glyph_w + len.saturating_sub(1) * digit_gap;
                let total_w = digits_w + deg_gap + deg_size;
                let start_x = (ICON_SIZE - total_w) / 2;
                let start_y = (ICON_SIZE - glyph_h) / 2;

                let mut cursor_x = start_x;
                for ch in text.chars() {
                    draw_glyph_5x7(&mut data, cursor_x, start_y, scale, ch, TEXT_CONNECTED);
                    cursor_x += glyph_w + digit_gap;
                }
                let deg_x = start_x + digits_w + deg_gap;
                draw_degree_4x4(&mut data, deg_x, start_y, TEXT_CONNECTED);
            }
        }
        None => {
            let scale = 3usize;
            let glyph_w = 5 * scale;
            let glyph_h = 7 * scale;
            let gap = 3usize;
            let total_w = glyph_w * 2 + gap;
            let start_x = (ICON_SIZE - total_w) / 2;
            let start_y = (ICON_SIZE - glyph_h) / 2;
            draw_glyph_5x7(&mut data, start_x, start_y, scale, '-', TEXT_DISCONNECTED);
            draw_glyph_5x7(
                &mut data,
                start_x + glyph_w + gap,
                start_y,
                scale,
                '-',
                TEXT_DISCONNECTED,
            );
        }
    }

    Icon {
        width: ICON_SIZE as i32,
        height: ICON_SIZE as i32,
        data,
    }
}

fn lerp_rgb(from: (u8, u8, u8), to: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let mix = |a: u8, b: u8| -> u8 {
        (a as f32 + (b as f32 - a as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (mix(from.0, to.0), mix(from.1, to.1), mix(from.2, to.2))
}

fn set_pixel(data: &mut [u8], x: usize, y: usize, a: u8, r: u8, g: u8, b: u8) {
    if x >= ICON_SIZE || y >= ICON_SIZE {
        return;
    }
    let idx = (y * ICON_SIZE + x) * 4;
    data[idx] = a;
    data[idx + 1] = r;
    data[idx + 2] = g;
    data[idx + 3] = b;
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x0E, 0x11, 0x01, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x0E, 0x00, 0x00, 0x00],
        _ => [0x00; 7],
    }
}

fn draw_glyph_5x7(
    data: &mut [u8],
    x0: usize,
    y0: usize,
    scale: usize,
    ch: char,
    color: (u8, u8, u8),
) {
    let rows = glyph_5x7(ch);
    for (row_idx, bits) in rows.iter().enumerate() {
        for col_idx in 0..5usize {
            if ((bits >> (4 - col_idx)) & 1) == 1 {
                draw_scaled_block(
                    data,
                    x0 + col_idx * scale,
                    y0 + row_idx * scale,
                    scale,
                    color,
                );
            }
        }
    }
}

fn draw_degree_3x3(
    data: &mut [u8],
    x0: usize,
    y0: usize,
    scale: usize,
    color: (u8, u8, u8),
) {
    const RING: [u8; 3] = [0b111, 0b101, 0b111];
    for (row_idx, bits) in RING.iter().enumerate() {
        for col_idx in 0..3usize {
            if ((bits >> (2 - col_idx)) & 1) == 1 {
                draw_scaled_block(
                    data,
                    x0 + col_idx * scale,
                    y0 + row_idx * scale,
                    scale,
                    color,
                );
            }
        }
    }
}

fn draw_degree_4x4(data: &mut [u8], x0: usize, y0: usize, color: (u8, u8, u8)) {
    const RING: [u8; 4] = [0b0110, 0b1001, 0b1001, 0b0110];
    for (row_idx, bits) in RING.iter().enumerate() {
        for col_idx in 0..4usize {
            if ((bits >> (3 - col_idx)) & 1) == 1 {
                set_pixel(data, x0 + col_idx, y0 + row_idx, 255, color.0, color.1, color.2);
            }
        }
    }
}

fn draw_scaled_block(
    data: &mut [u8],
    x0: usize,
    y0: usize,
    scale: usize,
    color: (u8, u8, u8),
) {
    for dy in 0..scale {
        for dx in 0..scale {
            set_pixel(data, x0 + dx, y0 + dy, 255, color.0, color.1, color.2);
        }
    }
}

fn resolve_socket_path_from(args: &[String], env_sock: Option<&str>) -> Result<CliAction, String> {
    let mut socket_override: Option<PathBuf> = None;
    let mut i = 1usize;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliAction::Help),
            "-V" | "--version" => return Ok(CliAction::Version),
            "--socket" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--socket requires a path argument".to_string())?;
                socket_override = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--socket=") => {
                let val = &arg["--socket=".len()..];
                if val.is_empty() {
                    return Err("--socket requires a non-empty path".into());
                }
                socket_override = Some(PathBuf::from(val));
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
        i += 1;
    }

    let socket_path = socket_override
        .or_else(|| env_sock.filter(|s| !s.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH));

    Ok(CliAction::Run { socket_path })
}

fn lock_file_path_from(xdg_runtime_dir: Option<&Path>, uid: u32) -> PathBuf {
    match xdg_runtime_dir.filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => dir.join("acer-tray.lock"),
        None => PathBuf::from(format!("/tmp/acer-tray-{uid}.lock")),
    }
}

fn acquire_instance_lock(path: &Path) -> Result<Option<Flock<File>>, String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create lock dir {}: {e}", parent.display()))?;
    }

    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("open lock file {}: {e}", path.display()))?;

    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(mut flock) => {
            let _ = flock.set_len(0);
            let _ = writeln!(*flock, "{}", std::process::id());
            Ok(Some(flock))
        }
        Err((_file, Errno::EAGAIN)) => Ok(None),
        Err((_file, errno)) => Err(format!("lock {}: {errno}", path.display())),
    }
}

fn find_gui_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join("acer-gui");
        if candidate.is_file()
            && let Ok(meta) = candidate.metadata()
            && (meta.permissions().mode() & 0o111) != 0
        {
            return candidate;
        }
    }
    PathBuf::from("acer-gui")
}

fn spawn_acer_gui(activation_token: Option<String>) {
    let bin = find_gui_binary();
    let mut cmd = Command::new(&bin);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);

    if let Some(token) = activation_token {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    }

    match cmd.spawn() {
        Ok(mut child) => {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => {
            eprintln!("acer-tray: failed to launch {}: {err}", bin.display());
        }
    }
}

fn apply_snapshot(
    telemetry: &Arc<Mutex<Option<TelemetrySnapshot>>>,
    handle: &Handle<AcerTray>,
    snapshot: Option<TelemetrySnapshot>,
) -> bool {
    let changed = {
        let mut guard = telemetry.lock().unwrap_or_else(|e| e.into_inner());
        let was_some = guard.is_some();
        let now_some = snapshot.is_some();
        *guard = snapshot;
        now_some || was_some
    };

    if changed && handle.update(|_| {}).is_none() {
        return false;
    }
    !handle.is_closed()
}

fn handle_stream_response(
    resp: IpcResponse,
    telemetry: &Arc<Mutex<Option<TelemetrySnapshot>>>,
    handle: &Handle<AcerTray>,
    shutdown: &Arc<ShutdownSignal>,
) -> std::ops::ControlFlow<bool> {
    let snap = match resp {
        IpcResponse::Telemetry(snap) => Some(*snap),
        IpcResponse::Status(full) => Some(full.telemetry),
        IpcResponse::Error { message } => {
            eprintln!("acer-tray: daemon telemetry error: {message}");
            return std::ops::ControlFlow::Break(false);
        }
        _ => return std::ops::ControlFlow::Continue(()),
    };

    if !apply_snapshot(telemetry, handle, snap) {
        shutdown.trigger();
        return std::ops::ControlFlow::Break(true);
    }
    std::ops::ControlFlow::Continue(())
}

fn spawn_telemetry_worker(
    socket_path: PathBuf,
    telemetry: Arc<Mutex<Option<TelemetrySnapshot>>>,
    handle: Handle<AcerTray>,
    shutdown: Arc<ShutdownSignal>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut backoff = Duration::from_secs(1);
        let mut logged_disconnect = false;

        while !shutdown.is_stopped() {
            match SyncIpcClient::connect(&socket_path) {
                Ok(mut client) => match client.send(IpcRequest::SubscribeTelemetry) {
                    Ok(resp) => {
                        backoff = Duration::from_secs(1);
                        logged_disconnect = false;

                        if let std::ops::ControlFlow::Break(exit_worker) =
                            handle_stream_response(resp, &telemetry, &handle, &shutdown)
                        {
                            if exit_worker {
                                return;
                            }
                        } else {
                            let _ = client.set_read_timeout(None);

                            while !shutdown.is_stopped() {
                                match client.read_next() {
                                    Ok(msg) => {
                                        if let std::ops::ControlFlow::Break(exit_worker) =
                                            handle_stream_response(
                                                msg.response,
                                                &telemetry,
                                                &handle,
                                                &shutdown,
                                            )
                                        {
                                            if exit_worker {
                                                return;
                                            }
                                            break;
                                        }
                                    }
                                    Err(err) => {
                                        if !shutdown.is_stopped() {
                                            eprintln!(
                                                "acer-tray: telemetry stream disconnected: {err}"
                                            );
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if !logged_disconnect {
                            eprintln!("acer-tray: telemetry subscribe failed: {err}");
                            logged_disconnect = true;
                        }
                    }
                },
                Err(err) => {
                    if !logged_disconnect {
                        eprintln!(
                            "acer-tray: waiting for daemon at {}: {err}",
                            socket_path.display()
                        );
                        logged_disconnect = true;
                    }
                }
            }

            if !apply_snapshot(&telemetry, &handle, None) {
                shutdown.trigger();
                return;
            }
            if shutdown.wait_timeout(backoff) {
                return;
            }
            backoff = Duration::from_secs((backoff.as_secs() * 2).min(5));
        }
    })
}

fn spawn_command_worker(
    socket_path: PathBuf,
    telemetry: Arc<Mutex<Option<TelemetrySnapshot>>>,
    handle: Handle<AcerTray>,
    cmd_rx: mpsc::Receiver<TrayCommand>,
    shutdown: Arc<ShutdownSignal>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                TrayCommand::Ipc(req) => match SyncIpcClient::connect(&socket_path) {
                    Ok(mut client) => {
                        if let Err(err) = client.send(req) {
                            eprintln!("acer-tray: IPC command failed: {err}");
                        } else if let Ok(IpcResponse::Status(full)) =
                            client.send(IpcRequest::GetStatus {
                                include_peripherals: false,
                            })
                            && !apply_snapshot(&telemetry, &handle, Some(full.telemetry))
                        {
                            shutdown.trigger();
                            break;
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "acer-tray: failed to connect to {}: {err}",
                            socket_path.display()
                        );
                    }
                },
                TrayCommand::OpenGui(token) => spawn_acer_gui(token),
                TrayCommand::Quit => {
                    shutdown.trigger();
                    break;
                }
            }
        }
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let env_sock = std::env::var("ACER_CONTROL_SOCK").ok();
    let socket_path = match resolve_socket_path_from(&args, env_sock.as_deref()) {
        Ok(CliAction::Run { socket_path }) => socket_path,
        Ok(CliAction::Help) => {
            println!("Usage: acer-tray [--socket <PATH>]");
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::Version) => {
            println!("acer-tray {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("acer-tray: {err}");
            return ExitCode::from(2);
        }
    };

    let xdg_runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let lock_path = lock_file_path_from(xdg_runtime.as_deref(), getuid().as_raw());
    let _instance_lock = match acquire_instance_lock(&lock_path) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!(
                "acer-tray: another instance is already running ({})",
                lock_path.display()
            );
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("acer-tray: failed to acquire instance lock: {err}");
            return ExitCode::FAILURE;
        }
    };

    let telemetry = Arc::new(Mutex::new(None));
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let tray = AcerTray::new(Arc::clone(&telemetry), cmd_tx);

    let handle = match tray.assume_sni_available(true).spawn() {
        Ok(h) => h,
        Err(err) => {
            eprintln!("acer-tray: failed to start StatusNotifierItem service: {err}");
            return ExitCode::FAILURE;
        }
    };

    let shutdown = Arc::new(ShutdownSignal::new());
    let _telemetry_thread = spawn_telemetry_worker(
        socket_path.clone(),
        Arc::clone(&telemetry),
        handle.clone(),
        Arc::clone(&shutdown),
    );
    let cmd_thread = spawn_command_worker(
        socket_path,
        telemetry,
        handle.clone(),
        cmd_rx,
        Arc::clone(&shutdown),
    );

    shutdown.wait();
    handle.shutdown().wait();
    let _ = cmd_thread.join();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use acer_core::battery::BatteryStatus;
    use acer_core::fan::{FanCurve, FanStatus};
    use acer_core::keyboard::KeyboardState;
    use acer_core::power::{GpuStatus, PeciTelemetry, PowerStatus, RaplLimits};

    fn sample_snapshot(
        cpu_temp_c: u8,
        profile: Option<PowerProfile>,
        fan_mode: FanMode,
        locked_by_profile: bool,
        clamshell_mode: bool,
    ) -> TelemetrySnapshot {
        TelemetrySnapshot {
            timestamp_ms: 1_700_000_000_000,
            power: PowerStatus {
                profile,
                profile_raw: profile.map_or(0xFF, PowerProfile::to_ec_byte),
                peci: PeciTelemetry {
                    pl1_watts: 45.0,
                    pl1_enabled: true,
                    pl2_watts: 115.0,
                    pl2_enabled: true,
                    taut: 56,
                },
                rapl: RaplLimits {
                    msr_pl1_watts: Some(45.0),
                    msr_pl2_watts: Some(115.0),
                    mmio_pl1_watts: Some(45.0),
                    mmio_pl2_watts: Some(115.0),
                },
                gpu: GpuStatus {
                    present: true,
                    runtime_status: "active".into(),
                    power_control: "on".into(),
                    limit_watts: Some(75.0),
                    max_watts: Some(75.0),
                    draw_watts: Some(18.0),
                    temp_c: Some(40),
                },
            },
            fan: FanStatus {
                cpu_temp_c,
                ac1_temp_c: 40,
                vr_temp_c: 41,
                gpu_temp_c: 42,
                cpu_duty_raw: 70,
                cpu_duty_pct: 27,
                gpu_duty_raw: 70,
                gpu_duty_pct: 27,
                cpu_rpm: 2400,
                gpu_rpm: 2200,
                fan_offset_raw: 0,
                fan_offset_pct: 0,
                mode: fan_mode,
                mode_raw: fan_mode.to_ec_byte().unwrap_or(0x80),
                ec_airp: 0,
                ec_policy: if locked_by_profile { 0x1A } else { 0x03 },
                locked_by_profile,
                cpu_curve: FanCurve::default_cpu(),
                gpu_curve: FanCurve::default_gpu(),
            },
            battery: BatteryStatus {
                ac_online: true,
                bat_present: true,
                ec_remaining_pct: 80,
                cycles: 12,
                sysfs_status: Some("Not charging".into()),
                sysfs_capacity_pct: Some(80),
                flexicharger: None,
            },
            keyboard: KeyboardState::default(),
            clamshell_mode,
            apply_on_boot: true,
            mock_mode: true,
        }
    }

    fn pixel_at(icon: &Icon, x: usize, y: usize) -> (u8, u8, u8, u8) {
        let idx = (y * ICON_SIZE + x) * 4;
        (
            icon.data[idx],
            icon.data[idx + 1],
            icon.data[idx + 2],
            icon.data[idx + 3],
        )
    }

    #[test]
    fn icon_buffer_dimensions_and_layout() {
        for (temp, profile) in [
            (None, None),
            (Some(8), Some(PowerProfile::PowerSaving)),
            (Some(46), Some(PowerProfile::Entertainment)),
            (Some(100), Some(PowerProfile::Performance)),
        ] {
            let icon = render_tray_icon(temp, profile);
            assert_eq!(icon.width, 64);
            assert_eq!(icon.height, 64);
            assert_eq!(icon.data.len(), 64 * 64 * 4);

            // Outer corner must be transparent.
            assert_eq!(pixel_at(&icon, 0, 0), (0, 0, 0, 0));

            // Inner dark pill background above the text must remain #12161F opaque.
            assert_eq!(pixel_at(&icon, 31, 10), (255, 0x12, 0x16, 0x1F));
        }

        // Connected 2-digit temperature should draw crisp foreground pixels near center.
        let icon_46 = render_tray_icon(Some(46), Some(PowerProfile::Entertainment));
        let mut fg_pixels = 0usize;
        for y in 20..44 {
            for x in 10..54 {
                let px = pixel_at(&icon_46, x, y);
                if px == (255, TEXT_CONNECTED.0, TEXT_CONNECTED.1, TEXT_CONNECTED.2) {
                    fg_pixels += 1;
                }
            }
        }
        assert!(fg_pixels > 40, "expected rendered digits, found {fg_pixels} pixels");
    }

    #[test]
    fn icon_profile_ring_color_differentiation() {
        let cases = [
            (Some(46), Some(PowerProfile::Entertainment), RING_ENTERTAINMENT),
            (Some(82), Some(PowerProfile::Performance), RING_PERFORMANCE),
            (Some(39), Some(PowerProfile::Quiet), RING_QUIET),
            (Some(35), Some(PowerProfile::PowerSaving), RING_POWER_SAVING),
            (None, None, RING_DISCONNECTED),
        ];

        let mut observed_rings = Vec::new();
        for (temp, profile, expected_rgb) in cases {
            let icon = render_tray_icon(temp, profile);
            // (31, 3) has distance sqrt(0.5^2 + 28.5^2) ~= 28.504, centered in [27.0, 30.0].
            let (a, r, g, b) = pixel_at(&icon, 31, 3);
            assert_eq!(a, 255);
            assert_eq!((r, g, b), expected_rgb);
            observed_rings.push((r, g, b));
        }

        for i in 0..observed_rings.len() {
            for j in (i + 1)..observed_rings.len() {
                assert_ne!(observed_rings[i], observed_rings[j]);
            }
        }
    }

    #[test]
    fn menu_state_normal_mode_and_callbacks() {
        let snap = sample_snapshot(46, Some(PowerProfile::Entertainment), FanMode::Auto, false, false);
        let telemetry = Arc::new(Mutex::new(Some(snap)));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let mut tray = AcerTray::new(telemetry, cmd_tx);

        assert_eq!(tray.title(), "46°C • Entertainment");
        let items = tray.menu();
        assert_eq!(items.len(), 8);

        match &items[0] {
            MenuItem::Standard(item) => {
                assert_eq!(item.label, "Open Control Center");
                assert!(item.enabled);
                (item.activate)(&mut tray);
                assert!(matches!(cmd_rx.try_recv().unwrap(), TrayCommand::OpenGui(None)));
            }
            other => panic!("expected Open Control Center StandardItem, got {other:?}"),
        }

        assert!(matches!(items[1], MenuItem::Separator));

        match &items[2] {
            MenuItem::SubMenu(sub) => {
                assert_eq!(sub.label, "Power Profile");
                assert_eq!(sub.submenu.len(), 1);
                match &sub.submenu[0] {
                    MenuItem::RadioGroup(rg) => {
                        assert_eq!(rg.selected, 0);
                        let labels: Vec<&str> = rg.options.iter().map(|o| o.label.as_str()).collect();
                        assert_eq!(
                            labels,
                            vec![
                                "Entertainment  45W • 75W",
                                "Performance    60W • 60W",
                                "Quiet          15W • 25W",
                                "Power Saving   15W • D3cold",
                            ]
                        );
                        (rg.select)(&mut tray, 1);
                        assert!(matches!(
                            cmd_rx.try_recv().unwrap(),
                            TrayCommand::Ipc(IpcRequest::SetPowerProfile {
                                profile: PowerProfile::Performance,
                                gpu_watts: None,
                                pl1_watts: None,
                                pl2_watts: None,
                                sync_rapl: true,
                                sync_os: true,
                            })
                        ));
                    }
                    other => panic!("expected RadioGroup in Power Profile, got {other:?}"),
                }
            }
            other => panic!("expected Power Profile SubMenu, got {other:?}"),
        }

        match &items[3] {
            MenuItem::SubMenu(sub) => {
                assert_eq!(sub.label, "Fan Mode");
                assert_eq!(sub.submenu.len(), 3);
                match &sub.submenu[0] {
                    MenuItem::RadioGroup(rg) => {
                        assert_eq!(rg.selected, 0);
                        let labels: Vec<&str> = rg.options.iter().map(|o| o.label.as_str()).collect();
                        assert_eq!(labels, vec!["Auto", "Max Speed", "Custom Curve"]);
                        (rg.select)(&mut tray, 1);
                        assert!(matches!(
                            cmd_rx.try_recv().unwrap(),
                            TrayCommand::Ipc(IpcRequest::SetFanMode { mode: FanMode::Max })
                        ));
                    }
                    other => panic!("expected Fan Mode RadioGroup, got {other:?}"),
                }
                assert!(matches!(sub.submenu[1], MenuItem::Separator));
                match &sub.submenu[2] {
                    MenuItem::Standard(reset) => {
                        assert_eq!(reset.label, "Reset Factory");
                        assert!(reset.enabled);
                        (reset.activate)(&mut tray);
                        assert!(matches!(
                            cmd_rx.try_recv().unwrap(),
                            TrayCommand::Ipc(IpcRequest::ResetFanCurve)
                        ));
                    }
                    other => panic!("expected Reset Factory StandardItem, got {other:?}"),
                }
            }
            other => panic!("expected Fan Mode SubMenu, got {other:?}"),
        }

        match &items[4] {
            MenuItem::SubMenu(sub) => {
                assert_eq!(sub.label, "Keyboard Animation");
                assert_eq!(sub.submenu.len(), 3);
                match &sub.submenu[0] {
                    MenuItem::RadioGroup(rg) => {
                        assert_eq!(rg.selected, 0);
                        (rg.select)(&mut tray, 3);
                        assert!(matches!(
                            cmd_rx.try_recv().unwrap(),
                            TrayCommand::Ipc(IpcRequest::SetKeyboardEffect {
                                effect: KeyboardEffect::Cycle,
                                speed: None,
                            })
                        ));
                    }
                    other => panic!("expected RadioGroup in Keyboard Animation, got {other:?}"),
                }
            }
            other => panic!("expected Keyboard Animation SubMenu, got {other:?}"),
        }

        match &items[5] {
            MenuItem::Checkmark(cm) => {
                assert_eq!(cm.label, "Clamshell Mode");
                assert!(!cm.checked);
                (cm.activate)(&mut tray);
                assert!(matches!(
                    cmd_rx.try_recv().unwrap(),
                    TrayCommand::Ipc(IpcRequest::SetPeripheral {
                        target: PeripheralTarget::Clamshell,
                        enable: true,
                    })
                ));
            }
            other => panic!("expected Clamshell Mode CheckmarkItem, got {other:?}"),
        }

        assert!(matches!(items[6], MenuItem::Separator));

        match &items[7] {
            MenuItem::Standard(quit) => {
                assert_eq!(quit.label, "Quit");
                (quit.activate)(&mut tray);
                assert!(matches!(cmd_rx.try_recv().unwrap(), TrayCommand::Quit));
            }
            other => panic!("expected Quit StandardItem, got {other:?}"),
        }
    }

    #[test]
    fn menu_state_fan_locked_quiet_mode() {
        let snap = sample_snapshot(38, Some(PowerProfile::Quiet), FanMode::SilentAuto, true, true);
        let telemetry = Arc::new(Mutex::new(Some(snap)));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let mut tray = AcerTray::new(telemetry, cmd_tx);

        assert_eq!(tray.title(), "38°C • Quiet");
        let items = tray.menu();

        match &items[2] {
            MenuItem::SubMenu(sub) => match &sub.submenu[0] {
                MenuItem::RadioGroup(rg) => assert_eq!(rg.selected, 2),
                other => panic!("expected RadioGroup, got {other:?}"),
            },
            other => panic!("expected Power Profile SubMenu, got {other:?}"),
        }

        match &items[3] {
            MenuItem::SubMenu(sub) => {
                assert_eq!(sub.label, "Fan Mode");
                assert_eq!(sub.submenu.len(), 1);
                match &sub.submenu[0] {
                    MenuItem::Standard(locked) => {
                        assert_eq!(locked.label, "Locked (Auto Policy)");
                        assert!(!locked.enabled);
                    }
                    other => panic!("expected locked StandardItem, got {other:?}"),
                }
            }
            other => panic!("expected Fan Mode SubMenu, got {other:?}"),
        }

        match &items[5] {
            MenuItem::Checkmark(cm) => {
                assert_eq!(cm.label, "Clamshell Mode");
                assert!(cm.checked);
                (cm.activate)(&mut tray);
                assert!(matches!(
                    cmd_rx.try_recv().unwrap(),
                    TrayCommand::Ipc(IpcRequest::SetPeripheral {
                        target: PeripheralTarget::Clamshell,
                        enable: false,
                    })
                ));
            }
            other => panic!("expected Clamshell Mode CheckmarkItem, got {other:?}"),
        }
    }

    #[test]
    fn menu_state_disconnected() {
        let telemetry = Arc::new(Mutex::new(None));
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let tray = AcerTray::new(telemetry, cmd_tx);

        assert_eq!(tray.title(), "Acer Control");
        let items = tray.menu();
        match &items[2] {
            MenuItem::SubMenu(sub) => match &sub.submenu[0] {
                MenuItem::RadioGroup(rg) => assert_eq!(rg.selected, usize::MAX),
                other => panic!("expected RadioGroup, got {other:?}"),
            },
            other => panic!("expected Power Profile SubMenu, got {other:?}"),
        }
    }

    #[test]
    fn socket_and_lock_path_resolution() {
        let args = vec!["acer-tray".into()];
        assert!(matches!(
            resolve_socket_path_from(&args, None),
            Ok(CliAction::Run { socket_path }) if socket_path == Path::new(DEFAULT_SOCKET_PATH)
        ));
        assert!(matches!(
            resolve_socket_path_from(&args, Some("/tmp/env.sock")),
            Ok(CliAction::Run { socket_path }) if socket_path == Path::new("/tmp/env.sock")
        ));

        let flag_args = vec!["acer-tray".into(), "--socket".into(), "/tmp/cli.sock".into()];
        assert!(matches!(
            resolve_socket_path_from(&flag_args, Some("/tmp/env.sock")),
            Ok(CliAction::Run { socket_path }) if socket_path == Path::new("/tmp/cli.sock")
        ));

        let eq_args = vec!["acer-tray".into(), "--socket=/tmp/eq.sock".into()];
        assert!(matches!(
            resolve_socket_path_from(&eq_args, None),
            Ok(CliAction::Run { socket_path }) if socket_path == Path::new("/tmp/eq.sock")
        ));

        assert_eq!(
            lock_file_path_from(Some(Path::new("/run/user/1000")), 1000),
            PathBuf::from("/run/user/1000/acer-tray.lock")
        );
        assert_eq!(
            lock_file_path_from(None, 1000),
            PathBuf::from("/tmp/acer-tray-1000.lock")
        );
    }

    #[test]
    fn single_instance_flock_enforces_exclusivity() {
        let dir = std::env::temp_dir();
        let lock_path = dir.join(format!("acer-tray-test-{}.lock", std::process::id()));
        let _ = std::fs::remove_file(&lock_path);

        let first = acquire_instance_lock(&lock_path)
            .expect("first lock call should succeed")
            .expect("first lock must be acquired");
        let second = acquire_instance_lock(&lock_path)
            .expect("second lock call should not error");
        assert!(second.is_none(), "second lock must fail with EAGAIN/None");

        drop(first);

        let third = acquire_instance_lock(&lock_path)
            .expect("third lock call should succeed")
            .expect("lock must be reacquirable after drop");
        drop(third);
        let _ = std::fs::remove_file(&lock_path);
    }
}
