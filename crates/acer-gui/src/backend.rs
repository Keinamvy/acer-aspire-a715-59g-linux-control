use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const TELEMETRY_HOLD_AFTER_CMD: Duration = Duration::from_millis(500);

use acer_core::config::AppConfig;
use acer_core::ec::MockEcTransport;
use acer_core::fan::{pct_to_raw_duty, raw_duty_to_pct, FanCurve, FanMode};
use acer_core::ipc::{
    ClientMessage, FullStatus, IpcRequest, IpcResponse, PeripheralTarget, ServerMessage,
    SyncIpcClient, TelemetrySnapshot,
};
use acer_core::keyboard::{EffectSpeed, KeyboardEffect, RgbColor};
use acer_core::power::{ApplyPowerOptions, PowerProfile};
use acer_core::sysfs::MockSysfs;
use acer_core::AcerController;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionMode {
    LiveEc,
    MockDaemon,
    Demo,
    Offline,
}

impl ConnectionMode {
    pub fn pill_text(self) -> &'static str {
        match self {
            Self::LiveEc => "EC Live",
            Self::MockDaemon => "Mock",
            Self::Demo => "Demo",
            Self::Offline => "Offline",
        }
    }

    pub fn system_label(self) -> &'static str {
        match self {
            Self::LiveEc => "Live EC",
            Self::MockDaemon => "Mock Daemon",
            Self::Demo => "Demo",
            Self::Offline => "Offline",
        }
    }
}

#[derive(Debug, Clone)]
pub enum BackendCommand {
    Refresh,
    SetPowerProfile {
        profile: PowerProfile,
        gpu_watts: Option<u32>,
    },
    SetFanMode(FanMode),
    SetFanOffset(u8),
    SetFanCurves {
        cpu_curve: FanCurve,
        gpu_curve: FanCurve,
    },
    ResetFanCurve,
    SetBrightness(u8),
    SetRgbColor {
        color: RgbColor,
        cc_scale: bool,
    },
    SetKeyboardEffect(KeyboardEffect),
    SetKeyboardEffectSpeed(EffectSpeed),
    SetKeyboardTimeout(u16),
    SetFlexiCharger {
        enabled: bool,
        start_pct: u8,
        stop_pct: u8,
    },
    SetPeripheral {
        target: PeripheralTarget,
        enable: bool,
    },
    SetApplyOnBoot(bool),
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    Connected {
        mode: ConnectionMode,
        status: Box<FullStatus>,
    },
    Telemetry {
        epoch: u64,
        snap: Box<TelemetrySnapshot>,
    },
    Status {
        epoch: u64,
        status: Box<FullStatus>,
    },
    CommandError(String),
    Disconnected(String),
}

#[derive(Clone)]
struct SyncGate {
    pending_cmds: Arc<AtomicUsize>,
    cmd_epoch: Arc<AtomicU64>,
    hold_telemetry_until: Arc<Mutex<Instant>>,
}

impl SyncGate {
    fn new() -> Self {
        Self {
            pending_cmds: Arc::new(AtomicUsize::new(0)),
            cmd_epoch: Arc::new(AtomicU64::new(0)),
            hold_telemetry_until: Arc::new(Mutex::new(Instant::now())),
        }
    }

    fn bump_for_command(&self) {
        self.pending_cmds.fetch_add(1, Ordering::SeqCst);
        self.cmd_epoch.fetch_add(1, Ordering::SeqCst);
    }

    fn mark_command_settled(&self) -> bool {
        let prev = self.pending_cmds.fetch_sub(1, Ordering::SeqCst);
        let settled = prev <= 1;
        if settled {
            self.hold_telemetry();
        }
        settled
    }

    fn hold_telemetry(&self) {
        if let Ok(mut guard) = self.hold_telemetry_until.lock() {
            *guard = Instant::now() + TELEMETRY_HOLD_AFTER_CMD;
        }
    }

    fn current_epoch(&self) -> u64 {
        self.cmd_epoch.load(Ordering::SeqCst)
    }

    fn is_status_current(&self, epoch: u64) -> bool {
        self.pending_cmds.load(Ordering::SeqCst) == 0 && self.current_epoch() == epoch
    }

    fn should_apply_telemetry(&self, epoch: u64) -> bool {
        if !self.is_status_current(epoch) {
            return false;
        }
        self.hold_telemetry_until
            .lock()
            .map(|until| Instant::now() >= *until)
            .unwrap_or(true)
    }
}

pub struct BackendHandle {
    pub cmd_tx: mpsc::Sender<BackendCommand>,
    pub event_rx: mpsc::Receiver<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
    gate: SyncGate,
}

impl BackendHandle {
    pub fn send(&self, cmd: BackendCommand) {
        if !matches!(cmd, BackendCommand::Shutdown | BackendCommand::Refresh) {
            self.gate.bump_for_command();
        }
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn is_status_current(&self, epoch: u64) -> bool {
        self.gate.is_status_current(epoch)
    }

    pub fn should_apply_telemetry(&self, epoch: u64) -> bool {
        self.gate.should_apply_telemetry(epoch)
    }

    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(BackendCommand::Shutdown);
    }
}

pub fn spawn_backend(demo: bool, socket_path: PathBuf) -> BackendHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<BackendCommand>();
    let (event_tx, event_rx) = mpsc::channel::<BackendEvent>();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let gate = SyncGate::new();

    if demo {
        spawn_demo_workers(cmd_rx, event_tx, stop_flag.clone(), gate.clone());
    } else {
        spawn_socket_workers(socket_path, cmd_rx, event_tx, stop_flag.clone(), gate.clone());
    }

    BackendHandle {
        cmd_tx,
        event_rx,
        stop_flag,
        gate,
    }
}

fn spawn_demo_workers(
    cmd_rx: mpsc::Receiver<BackendCommand>,
    event_tx: mpsc::Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
    gate: SyncGate,
) {
    let ctrl = Arc::new(Mutex::new(AcerController::new(
        MockEcTransport::default(),
        MockSysfs::default(),
        AppConfig::default(),
        true,
    )));

    // Push initial state immediately so the window opens populated.
    if let Ok(mut guard) = ctrl.lock()
        && let Ok(status) = guard.full_status(true)
    {
        let _ = event_tx.send(BackendEvent::Connected {
            mode: ConnectionMode::Demo,
            status: Box::new(status),
        });
    }

    // Command thread
    let ctrl_cmd = ctrl.clone();
    let tx_cmd = event_tx.clone();
    let stop_cmd = stop_flag.clone();
    let gate_cmd = gate.clone();
    thread::spawn(move || {
        while let Ok(cmd) = cmd_rx.recv() {
            if matches!(cmd, BackendCommand::Shutdown) || stop_cmd.load(Ordering::Relaxed) {
                break;
            }
            let is_refresh = matches!(cmd, BackendCommand::Refresh);
            let res = {
                let Ok(mut guard) = ctrl_cmd.lock() else {
                    if !is_refresh {
                        gate_cmd.mark_command_settled();
                    }
                    continue;
                };
                let r = apply_demo_command(&mut guard, &cmd);
                let settled = if is_refresh {
                    true
                } else {
                    gate_cmd.mark_command_settled()
                };
                let full = guard.full_status(r.as_ref().copied().unwrap_or(true));
                (r, settled, full)
            };
            let (apply_res, settled, full_res) = res;
            if let Err(msg) = apply_res {
                gate_cmd.hold_telemetry();
                let _ = tx_cmd.send(BackendEvent::CommandError(msg));
                if settled && let Ok(status) = full_res {
                    let _ = tx_cmd.send(BackendEvent::Status {
                        epoch: gate_cmd.current_epoch(),
                        status: Box::new(status),
                    });
                }
            } else if settled && let Ok(status) = full_res {
                let _ = tx_cmd.send(BackendEvent::Status {
                    epoch: gate_cmd.current_epoch(),
                    status: Box::new(status),
                });
            }
        }
    });

    // Periodic 1.5s telemetry ticker
    let gate_tel = gate;
    thread::spawn(move || {
        let mut tick_idx: u64 = 0;
        while !stop_flag.load(Ordering::Relaxed) {
            sleep_interruptible(Duration::from_millis(1500), &stop_flag);
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            tick_idx = tick_idx.wrapping_add(1);
            let epoch = gate_tel.current_epoch();
            if let Ok(mut guard) = ctrl.lock() {
                // Subtle realistic thermal drift in demo mode so gauges visibly animate.
                let phase = ((tick_idx % 4) as i16) - 1;
                let base_cpu = match guard.config.power.profile {
                    PowerProfile::Performance => 62,
                    PowerProfile::Entertainment => 48,
                    PowerProfile::Quiet => 42,
                    PowerProfile::PowerSaving => 39,
                };
                let base_gpu = match guard.config.power.profile {
                    PowerProfile::Performance => 54,
                    PowerProfile::Entertainment => 51,
                    PowerProfile::Quiet => 41,
                    PowerProfile::PowerSaving => 36,
                };
                guard.ec.transport.ram[0x07] = (base_cpu + phase).clamp(32, 95) as u8;
                guard.ec.transport.ram[0x0B] = (base_gpu + phase).clamp(30, 90) as u8;

                if let Ok(snap) = guard.snapshot_telemetry() {
                    let _ = event_tx.send(BackendEvent::Telemetry {
                        epoch,
                        snap: Box::new(snap),
                    });
                }
            }
        }
    });
}

fn apply_demo_command(
    ctrl: &mut AcerController<MockEcTransport, MockSysfs>,
    cmd: &BackendCommand,
) -> Result<bool, String> {
    apply_demo_command_inner(ctrl, cmd).map_err(|e| e.to_string())
}

fn apply_demo_command_inner(
    ctrl: &mut AcerController<MockEcTransport, MockSysfs>,
    cmd: &BackendCommand,
) -> acer_core::error::Result<bool> {
    let mut include_peripherals = false;
    match cmd {
        BackendCommand::Refresh => {
            include_peripherals = true;
        }
        BackendCommand::SetPowerProfile { profile, gpu_watts } => {
            let mut opts = ApplyPowerOptions::standard();
            opts.gpu_watts_override = *gpu_watts;
            ctrl.set_power_profile(*profile, &opts)?;
            sync_demo_fan_telemetry(ctrl);
        }
        BackendCommand::SetFanMode(mode) => {
            ctrl.set_fan_mode(*mode)?;
            sync_demo_fan_telemetry(ctrl);
        }
        BackendCommand::SetFanOffset(pct) => {
            ctrl.set_fan_offset(*pct)?;
            sync_demo_fan_telemetry(ctrl);
        }
        BackendCommand::SetFanCurves {
            cpu_curve,
            gpu_curve,
        } => {
            ctrl.set_fan_curves(cpu_curve.clone(), gpu_curve.clone())?;
            sync_demo_fan_telemetry(ctrl);
        }
        BackendCommand::ResetFanCurve => {
            ctrl.reset_fan_curve()?;
            sync_demo_fan_telemetry(ctrl);
        }
        BackendCommand::SetBrightness(level) => ctrl.set_brightness(*level)?,
        BackendCommand::SetRgbColor { color, cc_scale } => ctrl.set_rgb_color(*color, *cc_scale)?,
        BackendCommand::SetKeyboardEffect(effect) => ctrl.set_keyboard_effect(*effect)?,
        BackendCommand::SetKeyboardEffectSpeed(speed) => ctrl.set_keyboard_effect_speed(*speed)?,
        BackendCommand::SetKeyboardTimeout(secs) => ctrl.set_keyboard_timeout(*secs)?,
        BackendCommand::SetFlexiCharger {
            enabled,
            start_pct,
            stop_pct,
        } => ctrl.set_flexicharger(*enabled, *start_pct, *stop_pct)?,
        BackendCommand::SetPeripheral { target, enable } => {
            include_peripherals = true;
            match target {
                PeripheralTarget::Webcam => ctrl.set_webcam(*enable)?,
                PeripheralTarget::Touchpad => ctrl.set_touchpad(*enable)?,
                PeripheralTarget::WakeOnLid => ctrl.set_wake_on_lid(*enable)?,
                PeripheralTarget::WinLock => ctrl.set_win_lock(*enable)?,
                PeripheralTarget::FnSwap => ctrl.set_fn_swap(*enable)?,
                PeripheralTarget::FnLock => ctrl.set_fn_lock(*enable)?,
                PeripheralTarget::Clamshell => {
                    ctrl.config.peripherals.clamshell_mode = *enable;
                }
            }
        }
        BackendCommand::SetApplyOnBoot(enabled) => {
            include_peripherals = true;
            ctrl.config.apply_on_boot = *enabled;
        }
        BackendCommand::Shutdown => {}
    }
    Ok(include_peripherals)
}

fn sync_demo_fan_telemetry(ctrl: &mut AcerController<MockEcTransport, MockSysfs>) {
    let mode = FanMode::from_ec_byte(ctrl.ec.transport.fan_mode);
    let offset_pct = raw_duty_to_pct(ctrl.ec.transport.ram[0xE7]);
    let base_duty = match mode {
        FanMode::Max => 100u8,
        FanMode::PerfAuto => 54,
        FanMode::SilentAuto => 20,
        FanMode::Custom => 46,
        _ => 30,
    };
    let eff_duty = base_duty.saturating_add(offset_pct / 2).min(100);
    let raw_duty = pct_to_raw_duty(eff_duty);
    ctrl.ec.transport.ram[0xCE] = raw_duty;
    ctrl.ec.transport.ram[0xCF] = raw_duty;

    // RPM ~ 1800..5400 scaled linearly by duty
    let rpm = if eff_duty == 0 {
        0u32
    } else {
        1700 + (eff_duty as u32) * 37
    };
    let tach = 2_156_250u32
        .checked_div(rpm)
        .map_or(0u16, |v| v.clamp(1, u16::MAX as u32) as u16);
    let [hi, lo] = tach.to_be_bytes();
    ctrl.ec.transport.ram[0xD0] = hi;
    ctrl.ec.transport.ram[0xD1] = lo;
    ctrl.ec.transport.ram[0xD2] = hi;
    ctrl.ec.transport.ram[0xD3] = lo;
}

fn spawn_socket_workers(
    socket_path: PathBuf,
    cmd_rx: mpsc::Receiver<BackendCommand>,
    event_tx: mpsc::Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
    gate: SyncGate,
) {
    // Dedicated command thread (separate IPC socket so unsolicited telemetry never collides with SyncIpcClient::send)
    let cmd_sock = socket_path.clone();
    let cmd_tx = event_tx.clone();
    let cmd_stop = stop_flag.clone();
    let gate_cmd = gate.clone();
    thread::spawn(move || {
        let mut client: Option<SyncIpcClient> = None;
        while let Ok(cmd) = cmd_rx.recv() {
            if matches!(cmd, BackendCommand::Shutdown) || cmd_stop.load(Ordering::Relaxed) {
                break;
            }
            let is_refresh = matches!(cmd, BackendCommand::Refresh);
            let (req, include_peripherals) = match command_to_ipc(&cmd) {
                Some(pair) => pair,
                None => {
                    if !is_refresh {
                        gate_cmd.mark_command_settled();
                    }
                    continue;
                }
            };

            let res = send_mutation_with_coalesce(
                &cmd_sock,
                &mut client,
                req,
                include_peripherals,
                &gate_cmd,
                is_refresh,
            );
            match res {
                Ok(Some(status)) => {
                    let _ = cmd_tx.send(BackendEvent::Status {
                        epoch: gate_cmd.current_epoch(),
                        status: Box::new(status),
                    });
                }
                Ok(None) => {}
                Err(msg) => {
                    gate_cmd.hold_telemetry();
                    let _ = cmd_tx.send(BackendEvent::CommandError(msg));
                }
            }
        }
    });

    // Dedicated telemetry subscription thread
    thread::spawn(move || {
        let mut next_id = 1u64;
        let mut reported_disconnect = false;

        while !stop_flag.load(Ordering::Relaxed) {
            match connect_and_stream_telemetry(
                &socket_path,
                &mut next_id,
                &event_tx,
                &stop_flag,
                &gate,
            ) {
                Ok(()) => break,
                Err(err) => {
                    if !reported_disconnect {
                        let _ = event_tx.send(BackendEvent::Disconnected(err));
                        reported_disconnect = true;
                    }
                    sleep_interruptible(Duration::from_millis(1500), &stop_flag);
                }
            }
        }
    });
}

fn send_mutation_with_coalesce(
    socket_path: &PathBuf,
    client_slot: &mut Option<SyncIpcClient>,
    request: IpcRequest,
    include_peripherals: bool,
    gate: &SyncGate,
    is_refresh: bool,
) -> Result<Option<FullStatus>, String> {
    let mut mut_err: Option<String> = None;
    let mut direct_status: Option<FullStatus> = None;

    for attempt in 0..2 {
        if client_slot.is_none() {
            match SyncIpcClient::connect(socket_path) {
                Ok(c) => *client_slot = Some(c),
                Err(_) => {
                    mut_err = Some("Daemon offline".to_string());
                    break;
                }
            }
        }

        let client = client_slot.as_mut().unwrap();
        match client.send(request.clone()) {
            Ok(IpcResponse::Status(full)) => {
                direct_status = Some(*full);
                mut_err = None;
                break;
            }
            Ok(IpcResponse::Error { message }) => {
                mut_err = Some(message);
                break;
            }
            Ok(_) => {
                mut_err = None;
                break;
            }
            Err(e) => {
                let msg = e.to_string();
                let is_io = msg.contains("socket") || msg.contains("Broken pipe");
                if is_io && attempt == 0 {
                    *client_slot = None;
                    continue;
                }
                mut_err = Some(msg);
                break;
            }
        }
    }

    let settled = if is_refresh {
        gate.hold_telemetry();
        true
    } else {
        gate.mark_command_settled()
    };

    if let Some(err) = mut_err {
        return Err(err);
    }

    // If more user toggles are queued behind this one, skip the redundant GetStatus roundtrip.
    if !settled {
        return Ok(None);
    }

    if let Some(full) = direct_status {
        return Ok(Some(full));
    }

    for attempt in 0..2 {
        if client_slot.is_none() {
            *client_slot = Some(
                SyncIpcClient::connect(socket_path)
                    .map_err(|_| "Daemon offline".to_string())?,
            );
        }
        let client = client_slot.as_mut().unwrap();
        match client.send(IpcRequest::GetStatus {
            include_peripherals,
        }) {
            Ok(IpcResponse::Status(full)) => return Ok(Some(*full)),
            Ok(other) => return Err(format!("Unexpected daemon response: {other:?}")),
            Err(e) => {
                let msg = e.to_string();
                let is_io = msg.contains("socket") || msg.contains("Broken pipe");
                if is_io && attempt == 0 {
                    *client_slot = None;
                    continue;
                }
                return Err(msg);
            }
        }
    }
    Err("Daemon offline".into())
}

fn connect_and_stream_telemetry(
    socket_path: &PathBuf,
    next_id: &mut u64,
    event_tx: &mpsc::Sender<BackendEvent>,
    stop_flag: &AtomicBool,
    gate: &SyncGate,
) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|_| "Daemon offline".to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(reader_stream);
    let mut line_buf = String::new();

    // 1. Initial full status including peripherals
    let status_id = *next_id;
    *next_id += 1;
    write_ipc_line(
        &mut stream,
        &ClientMessage {
            id: status_id,
            request: IpcRequest::GetStatus {
                include_peripherals: true,
            },
        },
    )?;

    let initial_status = loop {
        if stop_flag.load(Ordering::Relaxed) {
            return Ok(());
        }
        match read_ipc_line(&mut reader, &mut line_buf) {
            Ok(Some(msg)) if msg.id == Some(status_id) || msg.id.is_none() => match msg.response {
                IpcResponse::Status(full) => break *full,
                IpcResponse::Error { message } => return Err(message),
                _ => {}
            },
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(e) => return Err(e),
        }
    };

    let mode = if initial_status.telemetry.mock_mode {
        ConnectionMode::MockDaemon
    } else {
        ConnectionMode::LiveEc
    };
    let _ = event_tx.send(BackendEvent::Connected {
        mode,
        status: Box::new(initial_status),
    });

    // 2. Subscribe to 1.5s telemetry pushes
    let sub_id = *next_id;
    *next_id += 1;
    write_ipc_line(
        &mut stream,
        &ClientMessage {
            id: sub_id,
            request: IpcRequest::SubscribeTelemetry,
        },
    )?;

    while !stop_flag.load(Ordering::Relaxed) {
        match read_ipc_line(&mut reader, &mut line_buf) {
            Ok(Some(msg)) => {
                let epoch = gate.current_epoch();
                match msg.response {
                    IpcResponse::Telemetry(snap) => {
                        let _ = event_tx.send(BackendEvent::Telemetry { epoch, snap });
                    }
                    IpcResponse::Status(full) => {
                        let _ = event_tx.send(BackendEvent::Status {
                            epoch,
                            status: full,
                        });
                    }
                    IpcResponse::Error { message } => {
                        let _ = event_tx.send(BackendEvent::CommandError(message));
                    }
                    IpcResponse::Ok | IpcResponse::Pong { .. } => {}
                    _ => {}
                }
            }
            Ok(None) => continue,
            Err(e) => return Err(e),
        }
    }

    Ok(())
}

fn write_ipc_line(stream: &mut UnixStream, msg: &ClientMessage) -> Result<(), String> {
    let mut json = serde_json::to_string(msg).map_err(|e| e.to_string())?;
    json.push('\n');
    stream.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())
}

fn read_ipc_line(
    reader: &mut BufReader<UnixStream>,
    buf: &mut String,
) -> Result<Option<ServerMessage>, String> {
    match reader.read_line(buf) {
        Ok(0) => Err("Daemon closed socket".into()),
        Ok(_) => {
            if !buf.ends_with('\n') {
                return Ok(None);
            }
            let line = std::mem::take(buf);
            let msg = serde_json::from_str::<ServerMessage>(&line).map_err(|e| e.to_string())?;
            Ok(Some(msg))
        }
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn command_to_ipc(cmd: &BackendCommand) -> Option<(IpcRequest, bool)> {
    match cmd {
        BackendCommand::Refresh => Some((
            IpcRequest::GetStatus {
                include_peripherals: true,
            },
            true,
        )),
        BackendCommand::SetPowerProfile { profile, gpu_watts } => Some((
            IpcRequest::SetPowerProfile {
                profile: *profile,
                gpu_watts: *gpu_watts,
                pl1_watts: None,
                pl2_watts: None,
                sync_rapl: true,
                sync_os: true,
            },
            false,
        )),
        BackendCommand::SetFanMode(mode) => Some((IpcRequest::SetFanMode { mode: *mode }, false)),
        BackendCommand::SetFanOffset(pct) => Some((IpcRequest::SetFanOffset { pct: *pct }, false)),
        BackendCommand::SetFanCurves {
            cpu_curve,
            gpu_curve,
        } => Some((
            IpcRequest::SetFanCurves {
                cpu_curve: cpu_curve.clone(),
                gpu_curve: gpu_curve.clone(),
            },
            false,
        )),
        BackendCommand::ResetFanCurve => Some((IpcRequest::ResetFanCurve, false)),
        BackendCommand::SetBrightness(level) => {
            Some((IpcRequest::SetBrightness { level: *level }, false))
        }
        BackendCommand::SetRgbColor { color, cc_scale } => Some((
            IpcRequest::SetRgbColor {
                color: *color,
                cc_scale: *cc_scale,
            },
            false,
        )),
        BackendCommand::SetKeyboardEffect(effect) => Some((
            IpcRequest::SetKeyboardEffect {
                effect: *effect,
                speed: None,
            },
            false,
        )),
        BackendCommand::SetKeyboardEffectSpeed(speed) => {
            Some((IpcRequest::SetKeyboardEffectSpeed { speed: *speed }, false))
        }
        BackendCommand::SetKeyboardTimeout(secs) => {
            Some((IpcRequest::SetKeyboardTimeout { secs: *secs }, false))
        }
        BackendCommand::SetFlexiCharger {
            enabled,
            start_pct,
            stop_pct,
        } => Some((
            IpcRequest::SetFlexiCharger {
                enabled: *enabled,
                start_pct: *start_pct,
                stop_pct: *stop_pct,
            },
            false,
        )),
        BackendCommand::SetPeripheral { target, enable } => Some((
            IpcRequest::SetPeripheral {
                target: *target,
                enable: *enable,
            },
            true,
        )),
        BackendCommand::SetApplyOnBoot(enabled) => {
            Some((IpcRequest::SetApplyOnBoot { enabled: *enabled }, true))
        }
        BackendCommand::Shutdown => None,
    }
}

fn sleep_interruptible(total: Duration, stop_flag: &AtomicBool) {
    let step = Duration::from_millis(150);
    let mut elapsed = Duration::ZERO;
    while elapsed < total && !stop_flag.load(Ordering::Relaxed) {
        let chunk = step.min(total - elapsed);
        thread::sleep(chunk);
        elapsed += chunk;
    }
}
