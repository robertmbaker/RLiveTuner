use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("SSM NAK: service {service:#04x}, code {code:#04x}")]
    Nak { service: u8, code: u8 },
    #[error("timeout waiting for response")]
    Timeout,
    /// The OpenPort replied with J2534 status 9, not a missing SSM reply.
    #[error("OpenPort error 9 (ERR_TIMEOUT)")]
    OpenPortTimeout,
    #[error("invalid response: {0}")]
    BadResponse(String),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("security access failed: {0}")]
    Security(String),
    #[error("config error: {0}")]
    Config(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// A flash operation ended with other contents than it should have.
    #[error("{0}")]
    FlashDiffers(String),
    /// The image is for another kind of ECU. Refused before any erase.
    #[error("{0}")]
    WrongEcuType(String),
    #[error("{0}")]
    Other(String),
}
