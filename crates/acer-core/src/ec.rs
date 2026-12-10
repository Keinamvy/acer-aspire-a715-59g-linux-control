use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use crate::error::{AcerError, Result};

pub const DEFAULT_EC_IO_PATH: &str = "/sys/kernel/debug/ec/ec0/io";
pub const EC_MAILBOX_FCMD: u8 = 0xF8;
pub const EC_MAILBOX_FDAT: u8 = 0xF9;
pub const EC_MAILBOX_FBUF: u8 = 0xFA;
pub const EC_MAILBOX_FBF1: u8 = 0xFB;
pub const EC_MAILBOX_FBF2: u8 = 0xFC;
pub const EC_MAILBOX_FBF3: u8 = 0xFD;

/// Low-level 256-byte Embedded Controller RAM transport.
pub trait EcTransport: Send {
    fn read_byte(&self, offset: u8) -> Result<u8>;
    fn write_byte(&mut self, offset: u8, val: u8) -> Result<()>;

    fn read_all(&self) -> Result<[u8; 256]> {
        let mut buf = [0u8; 256];
        for (i, slot) in buf.iter_mut().enumerate() {
            *slot = self.read_byte(i as u8)?;
        }
        Ok(buf)
    }

    fn is_live_ec(&self) -> bool {
        true
    }
}

/// Direct kernel debugfs `/sys/kernel/debug/ec/ec0/io` pread/pwrite transport.
pub struct SysfsEcTransport {
    file: File,
    path: PathBuf,
}

impl SysfsEcTransport {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| AcerError::EcIo(format!("failed to open {}: {e}", path.display())))?;
        Ok(Self { file, path })
    }

    /// Ensures `ec_sys` kernel module is loaded with `write_support=1`.
    pub fn ensure_ec_sys_loaded() -> Result<()> {
        let param_path = Path::new("/sys/module/ec_sys/parameters/write_support");
        if let Ok(val) = std::fs::read_to_string(param_path)
            && val.trim() == "Y"
        {
            return Ok(());
        }

        let _ = Command::new("modprobe").args(["-r", "ec_sys"]).status();
        let status = Command::new("modprobe")
            .args(["ec_sys", "write_support=1"])
            .status()
            .map_err(|e| AcerError::EcIo(format!("failed to invoke modprobe ec_sys: {e}")))?;

        if !status.success() {
            return Err(AcerError::EcIo("modprobe ec_sys write_support=1 failed".into()));
        }

        let val = std::fs::read_to_string(param_path)
            .map_err(|e| AcerError::EcIo(format!("missing ec_sys write_support param: {e}")))?;
        if val.trim() != "Y" {
            return Err(AcerError::EcIo(format!(
                "ec_sys write_support is '{}', expected 'Y'",
                val.trim()
            )));
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl EcTransport for SysfsEcTransport {
    fn read_byte(&self, offset: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.file
            .read_exact_at(&mut buf, offset as u64)
            .map_err(|e| AcerError::EcIo(format!("read EC[0x{offset:02X}]: {e}")))?;
        Ok(buf[0])
    }

    fn write_byte(&mut self, offset: u8, val: u8) -> Result<()> {
        self.file
            .write_all_at(&[val], offset as u64)
            .map_err(|e| AcerError::EcIo(format!("write EC[0x{offset:02X}]=0x{val:02X}: {e}")))
    }

    fn read_all(&self) -> Result<[u8; 256]> {
        let mut buf = [0u8; 256];
        self.file
            .read_exact_at(&mut buf, 0)
            .map_err(|e| AcerError::EcIo(format!("read full EC[0x00..0xFF]: {e}")))?;
        Ok(buf)
    }
}

/// Deterministic in-memory EC + XRAM hardware simulator for unit tests and `--mock` daemon mode.
pub struct MockEcTransport {
    pub ram: [u8; 256],
    pub xram: Vec<u8>,
    pub power_profile: u8,
    pub fan_mode: u8,
    pub peripheral_mask: u8, // bit0 = webcam on, bit4 = touchpad enabled
    pub write_log: Vec<(u8, u8)>,
    pub dry_run: bool,
}

impl Default for MockEcTransport {
    fn default() -> Self {
        let mut ram = [0u8; 256];
        ram[0x03] = 0x05; // LSTE=1 (lid open), LWKE=1 (wake on lid enabled)
        ram[0x07] = 46; // CPU 46C
        ram[0x08] = 39; // AC1 39C
        ram[0x0A] = 44; // CPU VR 44C
        ram[0x0B] = 41; // dGPU 41C
        ram[0x10] = 0x05; // AC present + BAT0 present
        ram[0x38] = 84; // 84% LE16
        ram[0x94] = 42; // 42 cycles LE16
        ram[0xCE] = 72; // CPU duty (~28%)
        ram[0xCF] = 72; // GPU duty (~28%)
        // ~2400 RPM => 2156250 / 898 = 2401
        let tach = 898u16.to_be_bytes();
        ram[0xD0] = tach[0];
        ram[0xD1] = tach[1];
        ram[0xD2] = tach[0];
        ram[0xD3] = tach[1];
        ram[0xD9] = 0x80; // Entertainment AIRP
        ram[0xDC] = 0x03; // Ent/Perf fan policy
        ram[0xEB] = 0x40;
        // Read-only PECI telemetry: 45W / 115W (watts * 8, enable bit 15)
        let pl1 = ((45u16 * 8) | 0x8000).to_le_bytes();
        let pl2 = ((115u16 * 8) | 0x8000).to_le_bytes();
        ram[0xF0] = pl1[0];
        ram[0xF1] = pl1[1];
        ram[0xF2] = pl2[0];
        ram[0xF3] = pl2[1];
        ram[0xF4] = 0x38;

        let mut xram = vec![0u8; 0x2000];
        xram[0x038B] = 0x06; // KBType=6
        // CPU default curve 0x038C..0x0393: T=(45,60,80,100), D=(71,128,168,255)
        xram[0x038C..0x0390].copy_from_slice(&[45, 60, 80, 100]);
        xram[0x0390..0x0394].copy_from_slice(&[71, 128, 168, 255]);
        // GPU default curve 0x039A..0x03A1: T=(45,60,80,99), D=(71,148,168,255)
        xram[0x039A..0x039E].copy_from_slice(&[45, 60, 80, 99]);
        xram[0x039E..0x03A2].copy_from_slice(&[71, 148, 168, 255]);
        // FlexiCharger XRAM 0x06D0..0x06D2: disabled (100% / 80%)
        xram[0x06D0] = 0x18;
        xram[0x06D1] = 80;
        xram[0x06D2] = 100;

        Self {
            ram,
            xram,
            power_profile: 0x00,
            fan_mode: 0x02,
            peripheral_mask: 0x11, // webcam ON, touchpad enabled (bit4=1)
            write_log: Vec::new(),
            dry_run: false,
        }
    }
}

impl MockEcTransport {
    fn handle_mailbox(&mut self, cmd: u8) {
        match cmd {
            0xB1 => {
                // XRAM Read: 0xF9=hi, 0xFA=lo, 0xFB=len(1..4) -> 0xF9..
                let addr = ((self.ram[0xF9] as usize) << 8) | (self.ram[0xFA] as usize);
                let len = (self.ram[0xFB] as usize).clamp(1, 4);
                for i in 0..len {
                    self.ram[0xF9 + i] = self.xram.get(addr + i).copied().unwrap_or(0);
                }
            }
            0xB2 => {
                // XRAM Write: 0xF9=hi, 0xFA=lo, 0xFC=b0, 0xFD=b1
                let addr = ((self.ram[0xF9] as usize) << 8) | (self.ram[0xFA] as usize);
                if addr + 1 < self.xram.len() {
                    self.xram[addr] = self.ram[0xFC];
                    self.xram[addr + 1] = self.ram[0xFD];
                }
            }
            0xB8 => {
                // Peripherals: 0xF9=0xA1 query, or 0xC2(ON)/0xC3(OFF) + 0xFA=0xA1(cam)|0xA5(tp)
                match self.ram[0xF9] {
                    0xA1 => self.ram[0xF9] = self.peripheral_mask,
                    0xC2 => match self.ram[0xFA] {
                        0xA1 => {
                            self.peripheral_mask |= 0x01;
                            self.ram[0xDB] |= 0x01;
                        }
                        0xA5 => {
                            self.peripheral_mask |= 0x10;
                            self.ram[0xDB] |= 0x04;
                        }
                        _ => {}
                    },
                    0xC3 => match self.ram[0xFA] {
                        0xA1 => {
                            self.peripheral_mask &= !0x01;
                            self.ram[0xDB] &= !0x01;
                        }
                        0xA5 => {
                            self.peripheral_mask &= !0x10;
                            self.ram[0xDB] |= 0x04;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            0xCB => {
                // FlexiCharger write: 0xF9=stop%, 0xFA=start%, 0xFB=0x02|0x00
                let stop = self.ram[0xF9];
                let start = self.ram[0xFA];
                let en = self.ram[0xFB];
                self.xram[0x06D0] = if (en & 0x02) != 0 { 0x1A } else { 0x18 };
                self.xram[0x06D1] = start;
                self.xram[0x06D2] = stop;
            }
            0xD7 => {
                // Fan mode: 0xF9=0x00 read -> 0xFA; else set mode
                let arg = self.ram[0xF9];
                if arg == 0x00 {
                    self.ram[0xFA] = self.fan_mode;
                } else {
                    self.fan_mode = arg;
                }
            }
            0xD8 => {
                // Power profile: 0xF9=0x00 read -> 0xFA; 0xF9=0x01 set 0xFA
                match self.ram[0xF9] {
                    0x00 => self.ram[0xFA] = self.power_profile,
                    0x01 => {
                        let mode = self.ram[0xFA];
                        self.power_profile = mode;
                        match mode {
                            0x00 => {
                                self.ram[0xD9] = 0x80;
                                self.ram[0xDC] = 0x03;
                                self.fan_mode = 0x02;
                                self.set_peci(45, 115);
                            }
                            0x01 => {
                                self.ram[0xD9] = 0x84;
                                self.ram[0xDC] = 0x03;
                                self.fan_mode = 0x08;
                                self.set_peci(60, 115);
                            }
                            0x02 => {
                                self.ram[0xD9] = 0x88;
                                self.ram[0xDC] = 0x1A;
                                self.fan_mode = 0x80;
                                self.set_peci(15, 30);
                            }
                            0x03 => {
                                self.ram[0xD9] = 0x8C;
                                self.ram[0xDC] = 0x1A;
                                self.fan_mode = 0x02;
                                self.set_peci(15, 30);
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            0xD9 => {
                // Fan curve factory reset
                self.xram[0x038C..0x0390].copy_from_slice(&[45, 60, 80, 100]);
                self.xram[0x0390..0x0394].copy_from_slice(&[71, 128, 168, 255]);
                self.xram[0x039A..0x039E].copy_from_slice(&[45, 60, 80, 99]);
                self.xram[0x039E..0x03A2].copy_from_slice(&[71, 148, 168, 255]);
            }
            _ => {}
        }
        // EC clears FCMD (0xF8) to 0x00 when done.
        self.ram[EC_MAILBOX_FCMD as usize] = 0x00;
    }

    fn set_peci(&mut self, pl1_w: u16, pl2_w: u16) {
        let p1 = ((pl1_w * 8) | 0x8000).to_le_bytes();
        let p2 = ((pl2_w * 8) | 0x8000).to_le_bytes();
        self.ram[0xF0] = p1[0];
        self.ram[0xF1] = p1[1];
        self.ram[0xF2] = p2[0];
        self.ram[0xF3] = p2[1];
    }
}

impl EcTransport for MockEcTransport {
    fn read_byte(&self, offset: u8) -> Result<u8> {
        Ok(self.ram[offset as usize])
    }

    fn write_byte(&mut self, offset: u8, val: u8) -> Result<()> {
        self.write_log.push((offset, val));
        if self.dry_run {
            return Ok(());
        }
        self.ram[offset as usize] = val;
        if offset == EC_MAILBOX_FCMD && val != 0 {
            self.handle_mailbox(val);
        }
        Ok(())
    }

    fn read_all(&self) -> Result<[u8; 256]> {
        Ok(self.ram)
    }

    fn is_live_ec(&self) -> bool {
        !self.dry_run
    }
}

/// Higher-level EC mailbox and register operations built on `EcTransport`.
pub struct EcClient<T: EcTransport> {
    pub transport: T,
}

impl<T: EcTransport> EcClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn read_byte(&self, offset: u8) -> Result<u8> {
        self.transport.read_byte(offset)
    }

    pub fn write_byte(&mut self, offset: u8, val: u8) -> Result<()> {
        self.transport.write_byte(offset, val)
    }

    pub fn read_all(&self) -> Result<[u8; 256]> {
        self.transport.read_all()
    }

    pub fn read_le16(&self, offset_lo: u8) -> Result<u16> {
        let lo = self.read_byte(offset_lo)?;
        let hi = self.read_byte(offset_lo + 1)?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    pub fn read_be16(&self, offset_hi: u8) -> Result<u16> {
        let hi = self.read_byte(offset_hi)?;
        let lo = self.read_byte(offset_hi + 1)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    pub fn wait_cmd_done(&self, cmd: u8) -> Result<()> {
        if !self.transport.is_live_ec() {
            return Ok(());
        }
        for _ in 0..400 {
            if self.transport.read_byte(EC_MAILBOX_FCMD)? == 0 {
                return Ok(());
            }
            thread::sleep(Duration::from_micros(500));
        }
        Err(AcerError::MailboxTimeout { cmd })
    }

    /// Executes an ECMD mailbox call: populates parameter registers before writing `0xF8` LAST.
    pub fn mailbox_exec(&mut self, cmd: u8, args: &[(u8, u8)]) -> Result<()> {
        self.wait_cmd_done(cmd)?;
        for &(reg, val) in args {
            debug_assert!((EC_MAILBOX_FDAT..=EC_MAILBOX_FBF3).contains(&reg));
            self.transport.write_byte(reg, val)?;
        }
        self.transport.write_byte(EC_MAILBOX_FCMD, cmd)?;
        self.wait_cmd_done(cmd)
    }

    /// Reads `1..=4` consecutive bytes from EC XRAM via `ECMD 0xB1`.
    pub fn xram_read_bytes(&mut self, addr: u16, len: usize) -> Result<Vec<u8>> {
        if !(1..=4).contains(&len) {
            return Err(AcerError::Validation(format!(
                "XRAM read len must be 1..=4 (got {len})"
            )));
        }
        let hi = ((addr >> 8) & 0xFF) as u8;
        let lo = (addr & 0xFF) as u8;
        self.mailbox_exec(
            0xB1,
            &[
                (EC_MAILBOX_FDAT, hi),
                (EC_MAILBOX_FBUF, lo),
                (EC_MAILBOX_FBF1, len as u8),
                (EC_MAILBOX_FBF2, 0x00),
                (EC_MAILBOX_FBF3, 0x00),
            ],
        )?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(self.transport.read_byte(EC_MAILBOX_FDAT + i as u8)?);
        }
        Ok(out)
    }

    /// Writes a 2-byte word to EC XRAM via `ECMD 0xB2`.
    pub fn xram_write_word(&mut self, addr: u16, byte0: u8, byte1: u8) -> Result<()> {
        let hi = ((addr >> 8) & 0xFF) as u8;
        let lo = (addr & 0xFF) as u8;
        self.mailbox_exec(
            0xB2,
            &[
                (EC_MAILBOX_FDAT, hi),
                (EC_MAILBOX_FBUF, lo),
                (EC_MAILBOX_FBF1, 0x01),
                (EC_MAILBOX_FBF2, byte0),
                (EC_MAILBOX_FBF3, byte1),
            ],
        )
    }

    /// Read-modify-write a single bit in static EC RAM, returning `(old_val, new_val, target_bit)`.
    pub fn rmw_bit(&mut self, reg: u8, bit_pos: u8, target: Option<bool>) -> Result<(u8, u8, bool)> {
        let cur = self.read_byte(reg)?;
        let cur_bit = ((cur >> bit_pos) & 1) == 1;
        let desired = target.unwrap_or(!cur_bit);
        let mask = 1u8 << bit_pos;
        let new_val = if desired { cur | mask } else { cur & !mask };
        self.write_byte(reg, new_val)?;
        Ok((cur, new_val, desired))
    }
}
