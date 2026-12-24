use thiserror::Error;

/// Canonical error type across all Thirai library crates.
#[derive(Debug, Error)]
pub enum CastError {
    #[error("invalid usage or argument: {0}")]
    InvalidInput(String),

    #[error("device not found: {0}")]
    DeviceNotFound(String),

    #[error("session not found: {0}")]
    SessionNotFound(String),

    #[error("capture permission denied or cancelled by user")]
    CaptureDenied,

    #[error("capture error: {0}")]
    Capture(String),

    #[error("media pipeline error: {0}")]
    Media(String),

    #[error("discovery error: {0}")]
    Discovery(String),

    #[error("backend ({backend}) error: {message}")]
    Backend { backend: String, message: String },

    #[error("http server error: {0}")]
    Http(String),

    #[error("daemon unreachable: {0}")]
    DaemonUnreachable(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, CastError>;

/// Exit codes specified by the CLI contract (§11 of IMPLEMENTATION_PLAN.md).
pub mod exit_code {
    pub const OK: i32 = 0;
    pub const USAGE: i32 = 2;
    pub const DAEMON_UNREACHABLE: i32 = 3;
    pub const DEVICE_NOT_FOUND: i32 = 4;
    pub const CAPTURE_DENIED: i32 = 5;
    pub const BACKEND_ERROR: i32 = 6;
}

impl CastError {
    pub fn to_exit_code(&self) -> i32 {
        match self {
            Self::InvalidInput(_) | Self::Config(_) => exit_code::USAGE,
            Self::DaemonUnreachable(_) => exit_code::DAEMON_UNREACHABLE,
            Self::DeviceNotFound(_) | Self::SessionNotFound(_) => exit_code::DEVICE_NOT_FOUND,
            Self::CaptureDenied => exit_code::CAPTURE_DENIED,
            _ => exit_code::BACKEND_ERROR,
        }
    }
}
