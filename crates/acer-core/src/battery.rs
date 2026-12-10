use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ec::{EcClient, EcTransport, EC_MAILBOX_FBF1, EC_MAILBOX_FBUF, EC_MAILBOX_FDAT};
use crate::error::{AcerError, Result};
use crate::sysfs::{BAT0_DIR, SysfsTransport};

pub const EC_REG_PSTAT: u8 = 0x10;
pub const EC_REG_BRS0_LO: u8 = 0x38;
pub const EC_REG_CYCLES_LO: u8 = 0x94;
pub const EC_CMD_FLEXICHARGER: u8 = 0xCB;
pub const XRAM_FLEXI_FLAG: u16 = 0x06D0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlexiChargerState {
    pub enabled: bool,
    pub start_pct: u8,
    pub stop_pct: u8,
    pub raw_flag: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatteryStatus {
    pub ac_online: bool,
    pub bat_present: bool,
    pub ec_remaining_pct: u16,
    pub cycles: u16,
    pub sysfs_status: Option<String>,
    pub sysfs_capacity_pct: Option<u8>,
    pub flexicharger: Option<FlexiChargerState>,
}

pub fn validate_flexicharger(start_pct: u8, stop_pct: u8) -> Result<()> {
    if !(20 <= start_pct && start_pct < stop_pct && stop_pct <= 100) {
        return Err(AcerError::Validation(format!(
            "FlexiCharger requires 20 <= start < stop <= 100 (got start={start_pct}, stop={stop_pct})"
        )));
    }
    Ok(())
}

pub fn read_battery_status<E: EcTransport, S: SysfsTransport>(
    ec: &mut EcClient<E>,
    sysfs: &S,
) -> Result<BatteryStatus> {
    let pstat = ec.read_byte(EC_REG_PSTAT)?;
    let ec_remaining_pct = ec.read_le16(EC_REG_BRS0_LO)?;
    let cycles = ec.read_le16(EC_REG_CYCLES_LO)?;

    let bat_dir = Path::new(BAT0_DIR);
    let sysfs_status = sysfs.read_to_string(&bat_dir.join("status")).ok();
    let sysfs_capacity_pct = sysfs
        .read_to_string(&bat_dir.join("capacity"))
        .ok()
        .and_then(|s| s.parse::<u8>().ok());

    let flexicharger = if ec.transport.is_live_ec() {
        ec.xram_read_bytes(XRAM_FLEXI_FLAG, 3)
            .ok()
            .filter(|b| b.len() == 3)
            .map(|b| FlexiChargerState {
                enabled: (b[0] & 0x02) != 0,
                start_pct: b[1],
                stop_pct: b[2],
                raw_flag: b[0],
            })
    } else {
        None
    };

    Ok(BatteryStatus {
        ac_online: (pstat & 0x01) != 0,
        bat_present: (pstat & 0x04) != 0,
        ec_remaining_pct,
        cycles,
        sysfs_status,
        sysfs_capacity_pct,
        flexicharger,
    })
}

pub fn set_flexicharger<E: EcTransport>(
    ec: &mut EcClient<E>,
    enable: bool,
    start_pct: u8,
    stop_pct: u8,
) -> Result<()> {
    if enable {
        validate_flexicharger(start_pct, stop_pct)?;
    }
    let (stop, start, flag) = if enable {
        (stop_pct, start_pct, 0x02)
    } else {
        (100, 80, 0x00)
    };
    ec.mailbox_exec(
        EC_CMD_FLEXICHARGER,
        &[
            (EC_MAILBOX_FDAT, stop),
            (EC_MAILBOX_FBUF, start),
            (EC_MAILBOX_FBF1, flag),
        ],
    )
}
