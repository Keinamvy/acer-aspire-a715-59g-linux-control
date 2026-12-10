use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use acer_core::AcerController;
use acer_core::config::{AppConfig, DEFAULT_CONFIG_PATH};
use acer_core::ec::{DEFAULT_EC_IO_PATH, MockEcTransport, SysfsEcTransport};
use acer_core::error::{AcerError, Result};
use acer_core::fan::{FanCurve, FanMode, scan_xram};
use acer_core::ipc::{
    ClientMessage, DEFAULT_SOCKET_PATH, FullStatus, IpcRequest, IpcResponse, PeripheralTarget,
    ServerMessage, TelemetrySnapshot,
};
use acer_core::keyboard::{
    KeyboardEffect, KeyboardState, RgbColor, cycle_frame_color, initial_phase_for_color,
    pulse_frame_color, set_rgb_static, thermal_frame_color,
};
use acer_core::power::{ApplyPowerOptions, PowerProfile};
use acer_core::sysfs::{MockSysfs, RealSysfs};
use clap::Parser;
use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, broadcast, oneshot, watch};
use tokio::task::JoinSet;

const TELEMETRY_INTERVAL: Duration = Duration::from_millis(1500);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const BROADCAST_CAPACITY: usize = 64;

#[derive(Debug, Parser)]
#[command(
    name = "acer-daemon",
    version,
    about = "Acer Aspire A715-59G EC/ACPI control daemon"
)]
struct Cli {
    /// Path to the UNIX domain IPC socket
    #[arg(long, default_value = DEFAULT_SOCKET_PATH)]
    socket: PathBuf,

    /// Path to the persistent TOML configuration file
    #[arg(long, default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,

    /// Load ec_sys write_support=1 (unless --mock) and apply persisted config if apply_on_boot is true
    #[arg(long)]
    boot_init: bool,

    /// Use in-memory MockEcTransport + MockSysfs so daemon runs unprivileged for testing/CI
    #[arg(long)]
    mock: bool,
}

#[allow(clippy::large_enum_variant)]
pub enum ControllerHandle {
    Live(AcerController<SysfsEcTransport, RealSysfs>),
    Mock(AcerController<MockEcTransport, MockSysfs>),
}

macro_rules! on_controller {
    ($self:expr, $ctrl:ident => $body:expr) => {
        match $self {
            ControllerHandle::Live($ctrl) => $body,
            ControllerHandle::Mock($ctrl) => $body,
        }
    };
}

impl ControllerHandle {
    fn mock_mode(&self) -> bool {
        on_controller!(self, c => c.mock_mode)
    }

    fn config(&self) -> &AppConfig {
        on_controller!(self, c => &c.config)
    }

    fn config_mut(&mut self) -> &mut AppConfig {
        on_controller!(self, c => &mut c.config)
    }

    fn snapshot_telemetry(&mut self) -> Result<TelemetrySnapshot> {
        on_controller!(self, c => c.snapshot_telemetry())
    }

    fn full_status(&mut self, include_peripherals: bool) -> Result<FullStatus> {
        on_controller!(self, c => c.full_status(include_peripherals))
    }

    fn set_power_profile(&mut self, profile: PowerProfile, opts: &ApplyPowerOptions) -> Result<()> {
        on_controller!(self, c => c.set_power_profile(profile, opts))
    }

    fn set_fan_mode(&mut self, mode: FanMode) -> Result<()> {
        on_controller!(self, c => c.set_fan_mode(mode))
    }

    fn set_fan_offset(&mut self, pct: u8) -> Result<()> {
        on_controller!(self, c => c.set_fan_offset(pct))
    }

    fn set_fan_curves(&mut self, cpu_curve: FanCurve, gpu_curve: FanCurve) -> Result<()> {
        on_controller!(self, c => c.set_fan_curves(cpu_curve, gpu_curve))
    }

    fn reset_fan_curve(&mut self) -> Result<()> {
        on_controller!(self, c => c.reset_fan_curve())
    }

    fn set_brightness(&mut self, level: u8) -> Result<()> {
        on_controller!(self, c => c.set_brightness(level))
    }

    fn set_rgb_color(&mut self, color: RgbColor, cc_scale: bool) -> Result<()> {
        on_controller!(self, c => c.set_rgb_color(color, cc_scale))
    }

    fn set_rgb_breath(&mut self) -> Result<()> {
        on_controller!(self, c => c.set_rgb_breath())
    }

    fn set_keyboard_effect(&mut self, effect: KeyboardEffect) -> Result<()> {
        on_controller!(self, c => c.set_keyboard_effect(effect))
    }

    fn set_keyboard_effect_speed(
        &mut self,
        speed: acer_core::keyboard::EffectSpeed,
    ) -> Result<()> {
        on_controller!(self, c => c.set_keyboard_effect_speed(speed))
    }

    fn apply_anim_rgb(&mut self, color: RgbColor, cc_scale: bool) -> Result<()> {
        on_controller!(self, c => set_rgb_static(&mut c.ec, color, cc_scale).map(|_| ()))
    }

    fn read_max_temp(&self) -> u8 {
        on_controller!(self, c => {
            let cpu = c.ec.read_byte(0x07).unwrap_or(45);
            let gpu = c.ec.read_byte(0x0B).unwrap_or(40);
            cpu.max(gpu)
        })
    }

    fn set_keyboard_timeout(&mut self, secs: u16) -> Result<()> {
        on_controller!(self, c => c.set_keyboard_timeout(secs))
    }

    fn set_flexicharger(&mut self, enable: bool, start_pct: u8, stop_pct: u8) -> Result<()> {
        on_controller!(self, c => c.set_flexicharger(enable, start_pct, stop_pct))
    }

    fn set_webcam(&mut self, enable: bool) -> Result<()> {
        on_controller!(self, c => c.set_webcam(enable))
    }

    fn set_touchpad(&mut self, enable: bool) -> Result<()> {
        on_controller!(self, c => c.set_touchpad(enable))
    }

    fn set_wake_on_lid(&mut self, enable: bool) -> Result<()> {
        on_controller!(self, c => c.set_wake_on_lid(enable))
    }

    fn set_win_lock(&mut self, enable: bool) -> Result<()> {
        on_controller!(self, c => c.set_win_lock(enable))
    }

    fn set_fn_swap(&mut self, enable: bool) -> Result<()> {
        on_controller!(self, c => c.set_fn_swap(enable))
    }

    fn set_fn_lock(&mut self, enable: bool) -> Result<()> {
        on_controller!(self, c => c.set_fn_lock(enable))
    }

    fn scan_xram(&mut self, start: u16, len: u16) -> Result<Vec<u8>> {
        if start.checked_add(len).is_none() {
            return Err(AcerError::Validation(format!(
                "XRAM scan range 0x{start:04X}+{len} overflows u16"
            )));
        }
        on_controller!(self, c => scan_xram(&mut c.ec, start, len))
    }

    fn dump_ec_xram(&mut self) -> Result<(Vec<u8>, Vec<u8>, String)> {
        on_controller!(self, c => c.dump_ec_xram())
    }

    fn apply_persisted_config(&mut self) -> Result<()> {
        on_controller!(self, c => c.apply_persisted_config())
    }
}

/// Manages the `systemd-inhibit --what=handle-lid-switch` child process for Clamshell mode.
struct ClamshellManager {
    child: Option<Child>,
    enabled: bool,
    mock_mode: bool,
}

impl ClamshellManager {
    fn new(mock_mode: bool) -> Self {
        Self {
            child: None,
            enabled: false,
            mock_mode,
        }
    }

    fn set_enabled(&mut self, enable: bool) {
        self.enabled = enable;
        if !enable {
            self.stop_child();
            return;
        }
        if self.mock_mode {
            tracing::debug!("mock mode: tracking clamshell_mode=true without spawning systemd-inhibit");
            return;
        }

        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(None) => return,
                Ok(Some(status)) => {
                    tracing::warn!(?status, "existing systemd-inhibit exited; respawning");
                    self.child = None;
                }
                Err(e) => {
                    tracing::warn!("failed checking systemd-inhibit status: {e}");
                    self.child = None;
                }
            }
        }

        match Command::new("systemd-inhibit")
            .args([
                "--what=handle-lid-switch",
                "--who=acer-daemon",
                "--why=Clamshell",
                "--mode=block",
                "sleep",
                "infinity",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                tracing::info!(pid = child.id(), "started systemd-inhibit clamshell lock");
                self.child = Some(child);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!("systemd-inhibit unavailable; tracking clamshell_mode=true without child");
            }
            Err(e) => {
                tracing::warn!("failed to spawn systemd-inhibit ({e}); tracking clamshell_mode=true");
            }
        }
    }

    fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            match child.try_wait() {
                Ok(Some(status)) => {
                    tracing::debug!(pid, ?status, "systemd-inhibit already exited");
                }
                Ok(None) | Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::info!(pid, "stopped and reaped systemd-inhibit clamshell lock");
                }
            }
        }
    }
}

impl Drop for ClamshellManager {
    fn drop(&mut self) {
        self.stop_child();
    }
}

#[derive(Clone)]
struct DaemonState {
    controller: Arc<Mutex<ControllerHandle>>,
    clamshell: Arc<std::sync::Mutex<ClamshellManager>>,
    config_path: PathBuf,
    telemetry_tx: broadcast::Sender<TelemetrySnapshot>,
    kb_watch_tx: watch::Sender<KeyboardState>,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    if let Err(e) = run_daemon(cli, shutdown_rx, None).await {
        tracing::error!("acer-daemon exited with error: {e}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = ctrl_c => tracing::info!("received SIGINT"),
        _ = terminate => tracing::info!("received SIGTERM"),
    }
}

fn init_controller_and_clamshell(cli: &Cli) -> Result<(ControllerHandle, ClamshellManager)> {
    let config = AppConfig::load_or_default(&cli.config)?;
    let mut handle = if cli.mock {
        ControllerHandle::Mock(AcerController::new(
            MockEcTransport::default(),
            MockSysfs::default(),
            config,
            true,
        ))
    } else {
        SysfsEcTransport::ensure_ec_sys_loaded()?;
        let ec = SysfsEcTransport::open(DEFAULT_EC_IO_PATH)?;
        let sysfs = RealSysfs::new(false);
        ControllerHandle::Live(AcerController::new(ec, sysfs, config, false))
    };

    let mut clamshell = ClamshellManager::new(cli.mock);
    if cli.boot_init {
        if handle.config().apply_on_boot {
            tracing::info!(
                "boot-init: applying persisted configuration from {}",
                cli.config.display()
            );
            if let Err(e) = handle.apply_persisted_config() {
                tracing::error!("boot-init: failed applying persisted config: {e}");
            }
            if handle.config().peripherals.clamshell_mode {
                clamshell.set_enabled(true);
            }
        } else {
            tracing::info!("boot-init: apply_on_boot=false; skipping startup application");
        }
    } else if handle.config().peripherals.clamshell_mode {
        clamshell.set_enabled(true);
    }

    Ok((handle, clamshell))
}

fn bind_unix_socket(socket_path: &Path) -> Result<UnixListener> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            AcerError::Ipc(format!("create socket directory {}: {e}", parent.display()))
        })?;
    }

    match std::fs::remove_file(socket_path) {
        Ok(()) => tracing::info!("removed stale socket {}", socket_path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(AcerError::Ipc(format!(
                "remove stale socket {}: {e}",
                socket_path.display()
            )));
        }
    }

    let listener = UnixListener::bind(socket_path)
        .map_err(|e| AcerError::Ipc(format!("bind {}: {e}", socket_path.display())))?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o666))
        .map_err(|e| AcerError::Ipc(format!("chmod 0666 {}: {e}", socket_path.display())))?;
    Ok(listener)
}

async fn run_daemon(
    cli: Cli,
    mut shutdown_rx: watch::Receiver<bool>,
    ready_tx: Option<oneshot::Sender<()>>,
) -> Result<()> {
    let (handle, clamshell) = tokio::task::spawn_blocking({
        let cli_ref_socket = cli.socket.clone();
        let cli_ref_config = cli.config.clone();
        let boot_init = cli.boot_init;
        let mock = cli.mock;
        move || {
            let cli_copy = Cli {
                socket: cli_ref_socket,
                config: cli_ref_config,
                boot_init,
                mock,
            };
            init_controller_and_clamshell(&cli_copy)
        }
    })
    .await
    .map_err(|e| AcerError::Ipc(format!("init task panicked: {e}")))??;

    let listener = bind_unix_socket(&cli.socket)?;
    tracing::info!(
        socket = %cli.socket.display(),
        config = %cli.config.display(),
        mock = cli.mock,
        boot_init = cli.boot_init,
        "acer-daemon listening"
    );

    if let Some(tx) = ready_tx {
        let _ = tx.send(());
    }

    let initial_kb = handle.config().keyboard.clone();
    let (telemetry_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
    let (kb_watch_tx, kb_watch_rx) = watch::channel(initial_kb);
    let state = DaemonState {
        controller: Arc::new(Mutex::new(handle)),
        clamshell: Arc::new(std::sync::Mutex::new(clamshell)),
        config_path: cli.config.clone(),
        telemetry_tx,
        kb_watch_tx,
    };

    let ticker_handle = tokio::spawn(telemetry_ticker_loop(state.clone(), shutdown_rx.clone()));
    let rgb_anim_handle = tokio::spawn(rgb_animation_loop(
        state.clone(),
        kb_watch_rx,
        shutdown_rx.clone(),
    ));
    let mut client_tasks = JoinSet::new();

    loop {
        tokio::select! {
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    tracing::info!("shutting down acer-daemon");
                    break;
                }
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        log_peer_cred(&stream);
                        let st = state.clone();
                        let rx = shutdown_rx.clone();
                        client_tasks.spawn(async move {
                            if let Err(e) = handle_client(stream, st, rx).await {
                                tracing::debug!("IPC client disconnected: {e}");
                            }
                        });
                    }
                    Err(e) => tracing::warn!("UNIX listener accept error: {e}"),
                }
            }
            Some(_) = client_tasks.join_next(), if !client_tasks.is_empty() => {}
        }
    }

    drop(listener);
    let _ = std::fs::remove_file(&cli.socket);

    let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
        let _ = ticker_handle.await;
        let _ = rgb_anim_handle.await;
        while client_tasks.join_next().await.is_some() {}
    })
    .await;
    client_tasks.abort_all();

    if let Ok(mut cm) = state.clamshell.lock() {
        cm.set_enabled(false);
    }

    tracing::info!("acer-daemon stopped cleanly");
    Ok(())
}

fn log_peer_cred(stream: &UnixStream) {
    match getsockopt(stream, PeerCredentials) {
        Ok(cred) => {
            tracing::info!(
                uid = cred.uid(),
                gid = cred.gid(),
                pid = cred.pid(),
                "IPC client connected"
            );
        }
        Err(e) => {
            tracing::warn!("failed to inspect peer credentials: {e}");
        }
    }
}

async fn telemetry_ticker_loop(state: DaemonState, mut shutdown_rx: watch::Receiver<bool>) {
    let start = tokio::time::Instant::now() + TELEMETRY_INTERVAL;
    let mut interval = tokio::time::interval_at(start, TELEMETRY_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                if state.telemetry_tx.receiver_count() == 0 {
                    continue;
                }
                let guard = state.controller.clone().lock_owned().await;
                let res = tokio::task::spawn_blocking(move || {
                    let mut ctrl = guard;
                    ctrl.snapshot_telemetry()
                })
                .await;

                match res {
                    Ok(Ok(snap)) => {
                        let _ = state.telemetry_tx.send(snap);
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("telemetry tick failed: {e}");
                    }
                    Err(e) => {
                        tracing::error!("telemetry tick task panicked: {e}");
                    }
                }
            }
        }
    }
}

async fn rgb_animation_loop(
    state: DaemonState,
    mut kb_rx: watch::Receiver<KeyboardState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    const ANIM_FRAME: Duration = Duration::from_millis(33);
    const THERMAL_FRAME: Duration = Duration::from_millis(1500);

    let mut active_effect: Option<KeyboardEffect> = None;
    let mut active_speed = acer_core::keyboard::EffectSpeed::Medium;
    let mut phase_offset: f64 = 0.0;
    let mut phase_origin = Instant::now();
    let mut last_color: Option<RgbColor> = None;

    let mut frame_timer = tokio::time::interval(ANIM_FRAME);
    frame_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let kb = kb_rx.borrow().clone();
        let now = Instant::now();

        if active_effect != Some(kb.effect) {
            active_effect = Some(kb.effect);
            active_speed = kb.effect_speed;
            phase_offset = initial_phase_for_color(kb.effect, kb.color);
            phase_origin = now;
            // Record the initial color just written by set_keyboard_effect so tick 0
            // doesn't re-write the same color or flash abruptly.
            last_color = match kb.effect {
                KeyboardEffect::Pulse => Some(pulse_frame_color(kb.color, phase_offset)),
                KeyboardEffect::Cycle => Some(cycle_frame_color(phase_offset)),
                _ => None,
            };
        } else if active_speed != kb.effect_speed {
            let elapsed = now.duration_since(phase_origin).as_secs_f64();
            phase_offset = (phase_offset + elapsed / active_speed.cycle_secs()).rem_euclid(1.0);
            phase_origin = now;
            active_speed = kb.effect_speed;
        }

        if kb.brightness == 0 || !matches!(kb.effect, KeyboardEffect::Pulse | KeyboardEffect::Cycle | KeyboardEffect::Thermal) {
            last_color = None;
            tokio::select! {
                res = kb_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    continue;
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
            }
        }

        if kb.effect == KeyboardEffect::Thermal {
            tokio::select! {
                _ = tokio::time::sleep(THERMAL_FRAME) => {}
                res = kb_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    continue;
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
            }
        } else {
            tokio::select! {
                _ = frame_timer.tick() => {}
                res = kb_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    continue;
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
            }
        }

        let kb_now = kb_rx.borrow().clone();
        if kb_now.brightness == 0 || !matches!(kb_now.effect, KeyboardEffect::Pulse | KeyboardEffect::Cycle | KeyboardEffect::Thermal) {
            continue;
        }

        let elapsed = Instant::now().duration_since(phase_origin).as_secs_f64();
        let phase = (phase_offset + elapsed / kb_now.effect_speed.cycle_secs()).rem_euclid(1.0);

        if let Ok(guard) = state.controller.clone().try_lock_owned() {
            let prev = last_color;
            let res = tokio::task::spawn_blocking(move || {
                let mut ctrl = guard;
                let cfg_kb = ctrl.config().keyboard.clone();
                if cfg_kb.brightness == 0 {
                    return Ok(None);
                }
                let frame = match cfg_kb.effect {
                    KeyboardEffect::Pulse => pulse_frame_color(cfg_kb.color, phase),
                    KeyboardEffect::Cycle => cycle_frame_color(phase),
                    KeyboardEffect::Thermal => thermal_frame_color(ctrl.read_max_temp()),
                    KeyboardEffect::Static | KeyboardEffect::Breath => return Ok(None),
                };
                if prev == Some(frame) {
                    return Ok(Some(frame));
                }
                ctrl.apply_anim_rgb(frame, cfg_kb.cc_scale)?;
                Ok::<Option<RgbColor>, AcerError>(Some(frame))
            })
            .await;

            if let Ok(Ok(sent)) = res {
                last_color = sent;
            }
        }
    }
}

async fn handle_client(
    stream: UnixStream,
    state: DaemonState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut sub_rx: Option<broadcast::Receiver<TelemetrySnapshot>> = None;

    loop {
        line.clear();
        tokio::select! {
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            read_res = reader.read_line(&mut line) => {
                let n = read_res?;
                if n == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let client_msg = match serde_json::from_str::<ClientMessage>(trimmed) {
                    Ok(m) => m,
                    Err(e) => {
                        let err_msg = ServerMessage {
                            id: None,
                            response: IpcResponse::Error {
                                message: format!("invalid JSON request: {e}"),
                            },
                        };
                        write_server_message(&mut write_half, &err_msg).await?;
                        continue;
                    }
                };

                match client_msg.request {
                    IpcRequest::SubscribeTelemetry => {
                        match subscribe_telemetry(&state).await {
                            Ok((snap, rx)) => {
                                sub_rx = Some(rx);
                                let reply = ServerMessage {
                                    id: Some(client_msg.id),
                                    response: IpcResponse::Telemetry(Box::new(snap)),
                                };
                                write_server_message(&mut write_half, &reply).await?;
                            }
                            Err(e) => {
                                let reply = ServerMessage {
                                    id: Some(client_msg.id),
                                    response: IpcResponse::Error {
                                        message: e.to_string(),
                                    },
                                };
                                write_server_message(&mut write_half, &reply).await?;
                            }
                        }
                    }
                    other => {
                        let response = execute_single_request(&state, other).await;
                        let reply = ServerMessage {
                            id: Some(client_msg.id),
                            response,
                        };
                        write_server_message(&mut write_half, &reply).await?;
                    }
                }
            }
            recv_res = recv_telemetry_opt(&mut sub_rx) => {
                match recv_res {
                    Ok(snap) => {
                        let push = ServerMessage {
                            id: None,
                            response: IpcResponse::Telemetry(Box::new(snap)),
                        };
                        write_server_message(&mut write_half, &push).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "slow telemetry subscriber skipped lagged frames");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    Ok(())
}

async fn recv_telemetry_opt(
    sub_rx: &mut Option<broadcast::Receiver<TelemetrySnapshot>>,
) -> std::result::Result<TelemetrySnapshot, broadcast::error::RecvError> {
    match sub_rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn subscribe_telemetry(
    state: &DaemonState,
) -> Result<(TelemetrySnapshot, broadcast::Receiver<TelemetrySnapshot>)> {
    let guard = state.controller.clone().lock_owned().await;
    let tx = state.telemetry_tx.clone();
    tokio::task::spawn_blocking(move || {
        let mut ctrl = guard;
        let snap = ctrl.snapshot_telemetry()?;
        let rx = tx.subscribe();
        Ok((snap, rx))
    })
    .await
    .map_err(|e| AcerError::Ipc(format!("subscribe worker panicked: {e}")))?
}

async fn execute_single_request(state: &DaemonState, req: IpcRequest) -> IpcResponse {
    let is_kb_req = matches!(
        req,
        IpcRequest::SetBrightness { .. }
            | IpcRequest::SetRgbColor { .. }
            | IpcRequest::SetRgbBreath
            | IpcRequest::SetKeyboardEffect { .. }
            | IpcRequest::SetKeyboardEffectSpeed { .. }
            | IpcRequest::SetKeyboardTimeout { .. }
    );
    let guard = state.controller.clone().lock_owned().await;
    let clamshell = state.clamshell.clone();
    let config_path = state.config_path.clone();
    let telemetry_tx = state.telemetry_tx.clone();
    let kb_watch_tx = state.kb_watch_tx.clone();

    let res = tokio::task::spawn_blocking(move || {
        let mut ctrl = guard;
        let out = handle_controller_request(&mut ctrl, &clamshell, &config_path, &telemetry_tx, req);
        if is_kb_req && out.is_ok() {
            let _ = kb_watch_tx.send(ctrl.config().keyboard.clone());
        }
        out
    })
    .await;

    match res {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => IpcResponse::Error {
            message: e.to_string(),
        },
        Err(e) => IpcResponse::Error {
            message: format!("daemon worker panicked: {e}"),
        },
    }
}

fn handle_controller_request(
    ctrl: &mut ControllerHandle,
    clamshell: &std::sync::Mutex<ClamshellManager>,
    config_path: &Path,
    telemetry_tx: &broadcast::Sender<TelemetrySnapshot>,
    req: IpcRequest,
) -> Result<IpcResponse> {
    match req {
        IpcRequest::Ping => Ok(IpcResponse::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
            mock_mode: ctrl.mock_mode(),
        }),
        IpcRequest::GetStatus { include_peripherals } => {
            Ok(IpcResponse::Status(Box::new(ctrl.full_status(include_peripherals)?)))
        }
        IpcRequest::ScanXram { start, len } => {
            let bytes = ctrl.scan_xram(start, len)?;
            Ok(IpcResponse::XramBytes { start, bytes })
        }
        IpcRequest::DumpEcXram => {
            let (ec_ram, xram_0300, mode_note) = ctrl.dump_ec_xram()?;
            Ok(IpcResponse::EcXramDump {
                ec_ram,
                xram_0300,
                mode_note,
            })
        }
        mutating => {
            apply_mutating_request(ctrl, clamshell, mutating)?;
            ctrl.config().save_atomic(config_path)?;
            if telemetry_tx.receiver_count() > 0 {
                match ctrl.snapshot_telemetry() {
                    Ok(snap) => {
                        let _ = telemetry_tx.send(snap);
                    }
                    Err(e) => {
                        tracing::warn!("telemetry broadcast snapshot failed: {e}");
                    }
                }
            }
            Ok(IpcResponse::Ok)
        }
    }
}

fn apply_mutating_request(
    ctrl: &mut ControllerHandle,
    clamshell: &std::sync::Mutex<ClamshellManager>,
    req: IpcRequest,
) -> Result<()> {
    match req {
        IpcRequest::SetPowerProfile {
            profile,
            gpu_watts,
            pl1_watts,
            pl2_watts,
            sync_rapl,
            sync_os,
        } => {
            let opts = ApplyPowerOptions {
                pl1_override: pl1_watts,
                pl2_override: pl2_watts,
                gpu_watts_override: gpu_watts,
                sync_rapl,
                sync_os,
            };
            ctrl.set_power_profile(profile, &opts)
        }
        IpcRequest::SetFanMode { mode } => ctrl.set_fan_mode(mode),
        IpcRequest::SetFanOffset { pct } => ctrl.set_fan_offset(pct),
        IpcRequest::SetFanCurves {
            cpu_curve,
            gpu_curve,
        } => ctrl.set_fan_curves(cpu_curve, gpu_curve),
        IpcRequest::ResetFanCurve => ctrl.reset_fan_curve(),
        IpcRequest::SetBrightness { level } => ctrl.set_brightness(level),
        IpcRequest::SetRgbColor { color, cc_scale } => ctrl.set_rgb_color(color, cc_scale),
        IpcRequest::SetRgbBreath => ctrl.set_rgb_breath(),
        IpcRequest::SetKeyboardEffect { effect, speed } => {
            if let Some(s) = speed {
                ctrl.set_keyboard_effect_speed(s)?;
            }
            ctrl.set_keyboard_effect(effect)
        }
        IpcRequest::SetKeyboardEffectSpeed { speed } => ctrl.set_keyboard_effect_speed(speed),
        IpcRequest::SetKeyboardTimeout { secs } => ctrl.set_keyboard_timeout(secs),
        IpcRequest::SetFlexiCharger {
            enabled,
            start_pct,
            stop_pct,
        } => ctrl.set_flexicharger(enabled, start_pct, stop_pct),
        IpcRequest::SetPeripheral { target, enable } => match target {
            PeripheralTarget::Webcam => ctrl.set_webcam(enable),
            PeripheralTarget::Touchpad => ctrl.set_touchpad(enable),
            PeripheralTarget::WakeOnLid => ctrl.set_wake_on_lid(enable),
            PeripheralTarget::Clamshell => {
                if let Ok(mut cm) = clamshell.lock() {
                    cm.set_enabled(enable);
                }
                ctrl.config_mut().peripherals.clamshell_mode = enable;
                Ok(())
            }
            PeripheralTarget::WinLock => ctrl.set_win_lock(enable),
            PeripheralTarget::FnSwap => ctrl.set_fn_swap(enable),
            PeripheralTarget::FnLock => ctrl.set_fn_lock(enable),
        },
        IpcRequest::SetApplyOnBoot { enabled } => {
            ctrl.config_mut().apply_on_boot = enabled;
            Ok(())
        }
        IpcRequest::Ping
        | IpcRequest::GetStatus { .. }
        | IpcRequest::SubscribeTelemetry
        | IpcRequest::ScanXram { .. }
        | IpcRequest::DumpEcXram => {
            Err(AcerError::Ipc("internal error: non-mutating request routed to mutator".into()))
        }
    }
}

async fn write_server_message(
    writer: &mut OwnedWriteHalf,
    msg: &ServerMessage,
) -> std::io::Result<()> {
    let mut encoded = serde_json::to_string(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    encoded.push('\n');

    tokio::time::timeout(CLIENT_WRITE_TIMEOUT, async {
        writer.write_all(encoded.as_bytes()).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "IPC client write timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream as StdUnixStream;
    use std::sync::atomic::{AtomicU64, Ordering};

    use acer_core::ipc::SyncIpcClient;
    use acer_core::keyboard::KeyboardEffect;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDaemon {
        dir: PathBuf,
        socket_path: PathBuf,
        config_path: PathBuf,
        shutdown_tx: Option<watch::Sender<bool>>,
        handle: Option<tokio::task::JoinHandle<Result<()>>>,
    }

    impl TestDaemon {
        async fn start(boot_init: bool, pre_config: Option<AppConfig>) -> Self {
            let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "acer-daemon-test-{}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let socket_path = dir.join("acer-control.sock");
            let config_path = dir.join("config.toml");

            // Pre-create a stale file at socket_path to verify stale socket cleanup.
            std::fs::write(&socket_path, b"stale").unwrap();

            if let Some(cfg) = pre_config {
                cfg.save_atomic(&config_path).unwrap();
            }

            let cli = Cli {
                socket: socket_path.clone(),
                config: config_path.clone(),
                boot_init,
                mock: true,
            };
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let (ready_tx, ready_rx) = oneshot::channel();
            let handle = tokio::spawn(run_daemon(cli, shutdown_rx, Some(ready_tx)));
            ready_rx.await.expect("daemon failed before becoming ready");

            Self {
                dir,
                socket_path,
                config_path,
                shutdown_tx: Some(shutdown_tx),
                handle: Some(handle),
            }
        }

        async fn stop(&mut self) {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(true);
            }
            if let Some(handle) = self.handle.take() {
                handle.await.unwrap().unwrap();
            }
        }
    }

    impl Drop for TestDaemon {
        fn drop(&mut self) {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(true);
            }
            if let Some(handle) = self.handle.take() {
                handle.abort();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn send_raw_request(socket: &PathBuf, id: u64, request: IpcRequest) -> ServerMessage {
        let mut stream = StdUnixStream::connect(socket).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut line = serde_json::to_string(&ClientMessage { id, request }).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut reader = BufReader::new(stream);
        let mut resp = String::new();
        reader.read_line(&mut resp).unwrap();
        serde_json::from_str::<ServerMessage>(&resp).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn socket_ping_status_power_brick_and_config_persistence() {
        let mut daemon = TestDaemon::start(false, None).await;
        let sock = daemon.socket_path.clone();

        // Socket permissions must be 0o666 for unprivileged desktop clients.
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o666);

        // 1. Ping
        let pong = tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || SyncIpcClient::connect(&sock).unwrap().send(IpcRequest::Ping).unwrap()
        })
        .await
        .unwrap();
        match pong {
            IpcResponse::Pong { version, mock_mode } => {
                assert_eq!(version, env!("CARGO_PKG_VERSION"));
                assert!(mock_mode);
            }
            other => panic!("expected Pong, got {other:?}"),
        }

        // 2. GetStatus (with peripherals)
        let status = tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                SyncIpcClient::connect(&sock)
                    .unwrap()
                    .send(IpcRequest::GetStatus {
                        include_peripherals: true,
                    })
                    .unwrap()
            }
        })
        .await
        .unwrap();
        match status {
            IpcResponse::Status(full) => {
                assert!(full.telemetry.mock_mode);
                assert!(full.peripherals.webcam);
                assert!(full.peripherals.touchpad);
                assert!(!full.peripherals.clamshell_mode);
            }
            other => panic!("expected Status, got {other:?}"),
        }

        // 3. Performance + 75W GPU MUST return IpcResponse::Error (135W brick rule)
        let err_msg = tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                send_raw_request(
                    &sock,
                    42,
                    IpcRequest::SetPowerProfile {
                        profile: PowerProfile::Performance,
                        gpu_watts: Some(75),
                        pl1_watts: None,
                        pl2_watts: None,
                        sync_rapl: true,
                        sync_os: true,
                    },
                )
            }
        })
        .await
        .unwrap();
        assert_eq!(err_msg.id, Some(42));
        match err_msg.response {
            IpcResponse::Error { message } => {
                assert!(message.contains("Entertainment"));
            }
            other => panic!("expected IpcResponse::Error, got {other:?}"),
        }
        assert!(!daemon.config_path.exists());

        // 4. Entertainment + 75W GPU MUST succeed and save TOML config
        let ok_resp = tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                SyncIpcClient::connect(&sock)
                    .unwrap()
                    .send(IpcRequest::SetPowerProfile {
                        profile: PowerProfile::Entertainment,
                        gpu_watts: Some(75),
                        pl1_watts: None,
                        pl2_watts: None,
                        sync_rapl: true,
                        sync_os: true,
                    })
                    .unwrap()
            }
        })
        .await
        .unwrap();
        assert!(matches!(ok_resp, IpcResponse::Ok));

        let saved = AppConfig::load_or_default(&daemon.config_path).unwrap();
        assert_eq!(saved.power.profile, PowerProfile::Entertainment);
        assert_eq!(saved.power.custom_gpu_watts, Some(75));

        // 5. Graceful shutdown removes socket
        daemon.stop().await;
        assert!(!sock.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_telemetry_receives_initial_mutation_and_periodic_frames() {
        let mut daemon = TestDaemon::start(false, None).await;
        let sock = daemon.socket_path.clone();

        let (tx_sub_ready, rx_sub_ready) = oneshot::channel();
        let sub_task = tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                let mut client = SyncIpcClient::connect(&sock).unwrap();
                client.set_read_timeout(Some(Duration::from_secs(4))).unwrap();

                let initial = match client.send(IpcRequest::SubscribeTelemetry).unwrap() {
                    IpcResponse::Telemetry(snap) => snap,
                    other => panic!("expected initial Telemetry, got {other:?}"),
                };
                assert_eq!(initial.keyboard.brightness, 191);

                // Verify multiplexed request works on the same socket.
                let ping_resp = client.send(IpcRequest::Ping).unwrap();
                assert!(matches!(ping_resp, IpcResponse::Pong { .. }));

                let _ = tx_sub_ready.send(());

                // Next frame: broadcast triggered by SetBrightness below.
                let update_msg = client.read_next().unwrap();
                assert_eq!(update_msg.id, None);
                let updated = match update_msg.response {
                    IpcResponse::Telemetry(snap) => snap,
                    other => panic!("expected pushed Telemetry update, got {other:?}"),
                };
                assert_eq!(updated.keyboard.brightness, 95);

                // Periodic 1500ms tick frame.
                let tick_msg = client.read_next().unwrap();
                assert_eq!(tick_msg.id, None);
                assert!(matches!(tick_msg.response, IpcResponse::Telemetry(_)));
            }
        });

        rx_sub_ready.await.unwrap();

        tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                let mut cmd = SyncIpcClient::connect(&sock).unwrap();
                let resp = cmd.send(IpcRequest::SetBrightness { level: 95 }).unwrap();
                assert!(matches!(resp, IpcResponse::Ok));
            }
        })
        .await
        .unwrap();

        sub_task.await.unwrap();
        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_peripheral_and_other_mutations_persist_to_config() {
        let mut daemon = TestDaemon::start(false, None).await;
        let sock = daemon.socket_path.clone();

        tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                let mut client = SyncIpcClient::connect(&sock).unwrap();

                for (target, enable) in [
                    (PeripheralTarget::Webcam, false),
                    (PeripheralTarget::Touchpad, false),
                    (PeripheralTarget::WakeOnLid, false),
                    (PeripheralTarget::Clamshell, true),
                    (PeripheralTarget::WinLock, true),
                    (PeripheralTarget::FnSwap, true),
                    (PeripheralTarget::FnLock, true),
                ] {
                    let resp = client
                        .send(IpcRequest::SetPeripheral { target, enable })
                        .unwrap();
                    assert!(matches!(resp, IpcResponse::Ok));
                }

                assert!(matches!(
                    client
                        .send(IpcRequest::SetRgbColor {
                            color: RgbColor { r: 255, g: 127, b: 0 },
                            cc_scale: true,
                        })
                        .unwrap(),
                    IpcResponse::Ok
                ));
                assert!(matches!(
                    client.send(IpcRequest::SetRgbBreath).unwrap(),
                    IpcResponse::Ok
                ));
                assert!(matches!(
                    client
                        .send(IpcRequest::SetKeyboardTimeout { secs: 60 })
                        .unwrap(),
                    IpcResponse::Ok
                ));
                assert!(matches!(
                    client
                        .send(IpcRequest::SetFlexiCharger {
                            enabled: true,
                            start_pct: 55,
                            stop_pct: 80,
                        })
                        .unwrap(),
                    IpcResponse::Ok
                ));
                assert!(matches!(
                    client
                        .send(IpcRequest::SetApplyOnBoot { enabled: false })
                        .unwrap(),
                    IpcResponse::Ok
                ));
            }
        })
        .await
        .unwrap();

        let status = tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                SyncIpcClient::connect(&sock)
                    .unwrap()
                    .send(IpcRequest::GetStatus {
                        include_peripherals: true,
                    })
                    .unwrap()
            }
        })
        .await
        .unwrap();

        match status {
            IpcResponse::Status(full) => {
                assert!(!full.peripherals.webcam);
                assert!(!full.peripherals.touchpad);
                assert_eq!(full.peripherals.touchpad_inhibited, Some(true));
                assert!(!full.peripherals.wake_on_lid);
                assert!(full.peripherals.clamshell_mode);
                assert!(full.peripherals.win_lock);
                assert!(full.peripherals.fn_swap);
                assert!(full.peripherals.fn_lock);
                assert!(!full.telemetry.apply_on_boot);
                assert_eq!(full.telemetry.keyboard.effect, KeyboardEffect::Breath);
                assert_eq!(full.telemetry.keyboard.timeout_secs, 60);
                assert_eq!(
                    full.telemetry
                        .battery
                        .flexicharger
                        .as_ref()
                        .map(|f| (f.enabled, f.start_pct, f.stop_pct)),
                    Some((true, 55, 80))
                );
            }
            other => panic!("expected Status, got {other:?}"),
        }

        let cfg = AppConfig::load_or_default(&daemon.config_path).unwrap();
        assert_eq!(cfg.peripherals.webcam, Some(false));
        assert_eq!(cfg.peripherals.touchpad, Some(false));
        assert_eq!(cfg.peripherals.wake_on_lid, Some(false));
        assert!(cfg.peripherals.clamshell_mode);
        assert_eq!(cfg.peripherals.win_lock, Some(true));
        assert_eq!(cfg.peripherals.fn_swap, Some(true));
        assert_eq!(cfg.peripherals.fn_lock, Some(true));
        assert!(!cfg.apply_on_boot);

        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_init_applies_persisted_config_only_when_enabled() {
        let mut cfg = AppConfig {
            apply_on_boot: true,
            ..Default::default()
        };
        cfg.power.profile = PowerProfile::Performance;
        cfg.keyboard.brightness = 143;
        cfg.peripherals.clamshell_mode = true;

        let mut daemon = TestDaemon::start(true, Some(cfg)).await;
        let sock = daemon.socket_path.clone();

        let status = tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                SyncIpcClient::connect(&sock)
                    .unwrap()
                    .send(IpcRequest::GetStatus {
                        include_peripherals: true,
                    })
                    .unwrap()
            }
        })
        .await
        .unwrap();

        match status {
            IpcResponse::Status(full) => {
                assert_eq!(full.telemetry.power.profile, Some(PowerProfile::Performance));
                assert_eq!(full.telemetry.keyboard.brightness, 143);
                assert!(full.peripherals.clamshell_mode);
            }
            other => panic!("expected Status, got {other:?}"),
        }
        daemon.stop().await;

        // Now verify apply_on_boot = false skips applying Performance on startup.
        let mut skipped_cfg = AppConfig {
            apply_on_boot: false,
            ..Default::default()
        };
        skipped_cfg.power.profile = PowerProfile::Performance;
        let mut daemon2 = TestDaemon::start(true, Some(skipped_cfg)).await;
        let sock2 = daemon2.socket_path.clone();

        let status2 = tokio::task::spawn_blocking(move || {
            SyncIpcClient::connect(&sock2)
                .unwrap()
                .send(IpcRequest::GetStatus {
                    include_peripherals: false,
                })
                .unwrap()
        })
        .await
        .unwrap();
        match status2 {
            IpcResponse::Status(full) => {
                assert_eq!(
                    full.telemetry.power.profile,
                    Some(PowerProfile::Entertainment)
                );
            }
            other => panic!("expected Status, got {other:?}"),
        }
        daemon2.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fan_curves_diagnostics_and_malformed_json_over_socket() {
        let mut daemon = TestDaemon::start(false, None).await;
        let sock = daemon.socket_path.clone();

        tokio::task::spawn_blocking({
            let sock = sock.clone();
            move || {
                // Malformed JSON line yields Error without closing socket.
                let mut raw = StdUnixStream::connect(&sock).unwrap();
                raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                raw.write_all(b"{not-valid-json}\n").unwrap();
                raw.flush().unwrap();
                let mut reader = BufReader::new(raw.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let msg: ServerMessage = serde_json::from_str(&line).unwrap();
                assert!(matches!(msg.response, IpcResponse::Error { .. }));

                let mut client = SyncIpcClient::connect(&sock).unwrap();
                assert!(matches!(
                    client.send(IpcRequest::SetFanOffset { pct: 15 }).unwrap(),
                    IpcResponse::Ok
                ));
                let cpu_curve = FanCurve::default_cpu().with_middle_nodes(54, 42, 76, 72).unwrap();
                let gpu_curve = FanCurve::default_gpu().with_middle_nodes(56, 50, 78, 80).unwrap();
                assert!(matches!(
                    client
                        .send(IpcRequest::SetFanCurves {
                            cpu_curve,
                            gpu_curve,
                        })
                        .unwrap(),
                    IpcResponse::Ok
                ));
                assert!(matches!(
                    client.send(IpcRequest::ResetFanCurve).unwrap(),
                    IpcResponse::Ok
                ));
                assert!(matches!(
                    client
                        .send(IpcRequest::SetFanMode { mode: FanMode::Max })
                        .unwrap(),
                    IpcResponse::Ok
                ));

                match client.send(IpcRequest::ScanXram { start: 0x038B, len: 1 }).unwrap() {
                    IpcResponse::XramBytes { start, bytes } => {
                        assert_eq!(start, 0x038B);
                        assert_eq!(bytes, vec![0x06]);
                    }
                    other => panic!("expected XramBytes, got {other:?}"),
                }

                match client.send(IpcRequest::DumpEcXram).unwrap() {
                    IpcResponse::EcXramDump {
                        ec_ram,
                        xram_0300,
                        mode_note,
                    } => {
                        assert_eq!(ec_ram.len(), 256);
                        assert_eq!(xram_0300.len(), 0xD0);
                        assert!(mode_note.contains("mock=true"));
                    }
                    other => panic!("expected EcXramDump, got {other:?}"),
                }
            }
        })
        .await
        .unwrap();

        daemon.stop().await;
    }
}
