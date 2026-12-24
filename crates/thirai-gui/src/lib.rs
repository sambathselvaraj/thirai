//! Desktop app for Thirai. Like the CLI, it only talks to `thiraid`, so both show and control the
//! same devices and sessions.

mod add_tv;
mod assets;
mod cast_window;
mod diagnostics;
mod text;

pub use assets::AppAssets;
pub use cast_window::{CastWindow, CloseWindow};
