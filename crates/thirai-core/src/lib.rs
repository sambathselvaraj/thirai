//! Core types, traits, configuration, security tokens, quirks, and IPC wire definitions.

pub mod config;
pub mod error;
pub mod ipc;
pub mod quirks;
pub mod token;
pub mod traits;
pub mod types;

pub use config::{AppPaths, Config};
pub use error::{CastError, Result, exit_code};
pub use quirks::{QuirkMatch, QuirkRule, QuirksRegistry};
pub use traits::{ActiveSession, Backend};
pub use types::*;

/// DLNA description of the live stream: H.264 and AAC in MPEG-TS, transcoded, no seeking.
///
/// Used for both the metadata sent to the TV and the HTTP response, which must agree.
pub const DLNA_LIVE_TS_FEATURES: &str = "DLNA.ORG_PN=AVC_TS_MP_HD_AAC_MULT5_ISO;DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000";
