use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::battery::BatteryStatus;
use crate::config::AppConfig;
use crate::error::{AcerError, Result};
use crate::fan::{FanCurve, FanMode, FanStatus};
use crate::keyboard::{EffectSpeed, KeyboardEffect, KeyboardState, RgbColor};
use crate::peripherals::PeripheralState;
use crate::power::{PowerProfile, PowerStatus};

pub const DEFAULT_SOCKET_PATH: &str = "/run/acer-control.sock";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub timestamp_ms: u64,
    pub power: PowerStatus,
    pub fan: FanStatus,
    pub battery: BatteryStatus,
    pub keyboard: KeyboardState,
    pub clamshell_mode: bool,
    pub apply_on_boot: bool,
    pub mock_mode: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FullStatus {
    pub telemetry: TelemetrySnapshot,
    pub peripherals: PeripheralState,
    pub config: AppConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    GetStatus {
        #[serde(default)]
        include_peripherals: bool,
    },
    SubscribeTelemetry,
    SetPowerProfile {
        profile: PowerProfile,
        gpu_watts: Option<u32>,
        pl1_watts: Option<u32>,
        pl2_watts: Option<u32>,
        #[serde(default = "default_true")]
        sync_rapl: bool,
        #[serde(default = "default_true")]
        sync_os: bool,
    },
    SetFanMode {
        mode: FanMode,
    },
    SetFanOffset {
        pct: u8,
    },
    SetFanCurves {
        cpu_curve: FanCurve,
        gpu_curve: FanCurve,
    },
    ResetFanCurve,
    SetBrightness {
        level: u8,
    },
    SetRgbColor {
        color: RgbColor,
        cc_scale: bool,
    },
    SetRgbBreath,
    SetKeyboardEffect {
        effect: KeyboardEffect,
        #[serde(default)]
        speed: Option<EffectSpeed>,
    },
    SetKeyboardEffectSpeed {
        speed: EffectSpeed,
    },
    SetKeyboardTimeout {
        secs: u16,
    },
    SetFlexiCharger {
        enabled: bool,
        start_pct: u8,
        stop_pct: u8,
    },
    SetPeripheral {
        target: PeripheralTarget,
        enable: bool,
    },
    SetApplyOnBoot {
        enabled: bool,
    },
    ScanXram {
        start: u16,
        len: u16,
    },
    DumpEcXram,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeripheralTarget {
    Webcam,
    Touchpad,
    WakeOnLid,
    Clamshell,
    WinLock,
    FnSwap,
    FnLock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong { version: String, mock_mode: bool },
    Ok,
    Telemetry(Box<TelemetrySnapshot>),
    Status(Box<FullStatus>),
    XramBytes { start: u16, bytes: Vec<u8> },
    EcXramDump { ec_ram: Vec<u8>, xram_0300: Vec<u8>, mode_note: String },
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientMessage {
    pub id: u64,
    #[serde(flatten)]
    pub request: IpcRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerMessage {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(flatten)]
    pub response: IpcResponse,
}

impl KeyboardState {
    pub fn with_effect(&self, effect: KeyboardEffect) -> Self {
        let mut s = self.clone();
        s.effect = effect;
        s
    }
}

/// Blocking UNIX socket client helper for `acerctl`, `acer-tray`, and `acer-gui`.
pub struct SyncIpcClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
}

impl SyncIpcClient {
    pub fn connect(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let stream = UnixStream::connect(path)
            .map_err(|e| AcerError::Ipc(format!("connect {}: {e}", path.display())))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let reader_stream = stream
            .try_clone()
            .map_err(|e| AcerError::Ipc(format!("clone socket: {e}")))?;
        Ok(Self {
            stream,
            reader: BufReader::new(reader_stream),
            next_id: 1,
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.stream
            .set_read_timeout(timeout)
            .map_err(|e| AcerError::Ipc(format!("set_read_timeout: {e}")))
    }

    pub fn send(&mut self, request: IpcRequest) -> Result<IpcResponse> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = ClientMessage { id, request };
        let mut line = serde_json::to_string(&msg)
            .map_err(|e| AcerError::Ipc(format!("encode request: {e}")))?;
        line.push('\n');
        self.stream
            .write_all(line.as_bytes())
            .map_err(|e| AcerError::Ipc(format!("write request: {e}")))?;
        self.stream
            .flush()
            .map_err(|e| AcerError::Ipc(format!("flush request: {e}")))?;

        loop {
            let server_msg = self.read_next()?;
            if server_msg.id == Some(id) || server_msg.id.is_none() {
                return match server_msg.response {
                    IpcResponse::Error { message } => Err(AcerError::Ipc(message)),
                    other => Ok(other),
                };
            }
        }
    }

    pub fn read_next(&mut self) -> Result<ServerMessage> {
        let mut buf = String::new();
        let n = self
            .reader
            .read_line(&mut buf)
            .map_err(|e| AcerError::Ipc(format!("read socket: {e}")))?;
        if n == 0 {
            return Err(AcerError::Ipc("daemon closed IPC socket".into()));
        }
        serde_json::from_str::<ServerMessage>(&buf)
            .map_err(|e| AcerError::Ipc(format!("decode server message: {e}")))
    }
}
