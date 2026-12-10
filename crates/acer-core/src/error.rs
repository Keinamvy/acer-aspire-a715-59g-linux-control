use thiserror::Error;

pub type Result<T> = std::result::Result<T, AcerError>;

#[derive(Debug, Error)]
pub enum AcerError {
    #[error("EC I/O error: {0}")]
    EcIo(String),

    #[error("EC mailbox command 0x{cmd:02X} timed out (0xF8 did not clear)")]
    MailboxTimeout { cmd: u8 },

    #[error("Sysfs error: {0}")]
    Sysfs(String),

    #[error("Validation error: {0}")]
    Validation(String),

    #[error("Operation locked in active profile: {0}")]
    ProfileLocked(String),

    #[error("IPC error: {0}")]
    Ipc(String),

    #[error("Config error: {0}")]
    Config(String),
}
