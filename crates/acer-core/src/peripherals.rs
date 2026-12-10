use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ec::{EcClient, EcTransport, EC_MAILBOX_FBUF, EC_MAILBOX_FDAT};
use crate::error::Result;
use crate::sysfs::{LID_PROC_PATH, LID_WAKEUP_PATH, SysfsTransport};

pub const EC_REG_LID: u8 = 0x03;
pub const EC_REG_DB_PERIPH: u8 = 0xDB;
pub const EC_REG_ECKS: u8 = 0xE2;
pub const EC_REG_B2E9: u8 = 0xEC;
pub const EC_CMD_PERIPHERALS: u8 = 0xB8;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeripheralState {
    pub webcam: bool,
    pub touchpad: bool,
    pub touchpad_inhibited: Option<bool>,
    pub lid_open: bool,
    pub wake_on_lid: bool,
    pub clamshell_mode: bool,
    pub win_lock: bool,
    pub fn_swap: bool,
    pub fn_lock: bool,
}

/// Reads peripheral states via `ECMD 0xB8` + static EC bits (`0x03`, `0xE2`, `0xEC`) + sysfs.
/// Note: Intentionally NOT called in periodic 1.5s telemetry ticks to avoid `0xB8` mailbox churn.
pub fn read_peripherals_status<E: EcTransport, S: SysfsTransport>(
    ec: &mut EcClient<E>,
    sysfs: &S,
    clamshell_mode: bool,
) -> Result<PeripheralState> {
    let ram = ec.read_all()?;

    let (webcam, ec_touchpad) = if ec.transport.is_live_ec() {
        ec.mailbox_exec(EC_CMD_PERIPHERALS, &[(EC_MAILBOX_FDAT, 0xA1)])?;
        let mask = ec.read_byte(EC_MAILBOX_FDAT)?;
        ((mask & 0x01) != 0, (mask & 0x10) != 0)
    } else {
        ((ram[EC_REG_DB_PERIPH as usize] & 0x01) != 0, true)
    };

    let inhibit_paths = sysfs.list_input_touchpad_inhibit_paths();
    let touchpad_inhibited = inhibit_paths.first().and_then(|p| {
        sysfs
            .read_to_string(p)
            .ok()
            .map(|v| v.trim() == "1")
    });
    let touchpad = match touchpad_inhibited {
        Some(inh) => !inh,
        None => ec_touchpad,
    };

    let ec03 = ram[EC_REG_LID as usize];
    let lid_open = if ec.transport.is_live_ec() {
        (ec03 & 0x01) != 0
    } else {
        sysfs
            .read_to_string(Path::new(LID_PROC_PATH))
            .map(|s| !s.to_ascii_lowercase().contains("closed"))
            .unwrap_or(true)
    };
    let wake_on_lid = (ec03 & 0x04) != 0;

    let ecks = ram[EC_REG_ECKS as usize];
    let fn_swap = ((ecks >> 3) & 1) == 1;
    let win_lock = ((ecks >> 4) & 1) == 1;
    let fn_lock = ((ram[EC_REG_B2E9 as usize] >> 5) & 1) == 1;

    Ok(PeripheralState {
        webcam,
        touchpad,
        touchpad_inhibited,
        lid_open,
        wake_on_lid,
        clamshell_mode,
        win_lock,
        fn_swap,
        fn_lock,
    })
}

pub fn set_webcam<E: EcTransport>(ec: &mut EcClient<E>, enable: bool) -> Result<()> {
    let fdat = if enable { 0xC2 } else { 0xC3 };
    ec.mailbox_exec(
        EC_CMD_PERIPHERALS,
        &[(EC_MAILBOX_FDAT, fdat), (EC_MAILBOX_FBUF, 0xA1)],
    )
}

pub fn set_touchpad<E: EcTransport, S: SysfsTransport>(
    ec: &mut EcClient<E>,
    sysfs: &mut S,
    enable: bool,
) -> Result<()> {
    let fdat = if enable { 0xC2 } else { 0xC3 };
    ec.mailbox_exec(
        EC_CMD_PERIPHERALS,
        &[(EC_MAILBOX_FDAT, fdat), (EC_MAILBOX_FBUF, 0xA5)],
    )?;
    let db = ec.read_byte(EC_REG_DB_PERIPH)?;
    if (db & 0x04) == 0 {
        ec.write_byte(EC_REG_DB_PERIPH, db | 0x04)?;
    }
    let inh_val = if enable { "0" } else { "1" };
    let paths = sysfs.list_input_touchpad_inhibit_paths();
    let mut wrote_any = false;
    let mut last_err = None;
    for p in &paths {
        match sysfs.write_string(p, inh_val) {
            Ok(()) => wrote_any = true,
            Err(e) => last_err = Some(e),
        }
    }
    if !paths.is_empty() && !wrote_any
        && let Some(err) = last_err
    {
        return Err(err);
    }
    Ok(())
}

pub fn set_wake_on_lid<E: EcTransport, S: SysfsTransport>(
    ec: &mut EcClient<E>,
    sysfs: &mut S,
    enable: bool,
) -> Result<()> {
    ec.rmw_bit(EC_REG_LID, 2, Some(enable))?;
    let wake_path = Path::new(LID_WAKEUP_PATH);
    if sysfs.exists(wake_path) {
        let _ = sysfs.write_string(wake_path, if enable { "enabled" } else { "disabled" });
    }
    Ok(())
}

pub fn set_win_lock<E: EcTransport>(ec: &mut EcClient<E>, enable: bool) -> Result<()> {
    ec.rmw_bit(EC_REG_ECKS, 4, Some(enable)).map(|_| ())
}

pub fn set_fn_swap<E: EcTransport>(ec: &mut EcClient<E>, enable: bool) -> Result<()> {
    ec.rmw_bit(EC_REG_ECKS, 3, Some(enable)).map(|_| ())
}

pub fn set_fn_lock<E: EcTransport>(ec: &mut EcClient<E>, enable: bool) -> Result<()> {
    ec.rmw_bit(EC_REG_B2E9, 5, Some(enable)).map(|_| ())
}
