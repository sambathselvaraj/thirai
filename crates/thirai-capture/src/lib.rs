//! Desktop video & audio capture descriptors (Wayland ScreenCast portal, X11, PipeWire/Pulse monitor, synthetic test source).

pub mod audio;
pub mod portal;
pub mod x11;

use std::os::fd::OwnedFd;

use thirai_core::{AppPaths, CastError, Config, Result, SourceKind};
use tokio::sync::watch;

/// Video capture source handed to `thirai-media`.
#[derive(Debug)]
pub enum VideoCaptureSource {
    PipeWire {
        fd: OwnedFd,
        node_id: u32,
    },
    X11 {
        startx: Option<u32>,
        starty: Option<u32>,
        endx: Option<u32>,
        endy: Option<u32>,
        show_pointer: bool,
    },
    Test,
}

/// Audio capture source handed to `thirai-media`.
#[derive(Debug, Clone)]
pub enum AudioCaptureSource {
    None,
    PulseMonitor { device: String },
    Test,
}

/// Owns the portal session lifetime (if Wayland) and notifies when the compositor closes sharing.
pub struct CaptureSession {
    pub video: VideoCaptureSource,
    pub audio: AudioCaptureSource,
    pub closed_rx: watch::Receiver<bool>,
    _closed_tx: Option<watch::Sender<bool>>,
    _portal_guard: Option<portal::PortalSessionGuard>,
}

/// Acquires capture sources according to the active display server and `SourceKind`.
pub async fn acquire_capture(
    source: &SourceKind,
    include_audio: bool,
    config: &Config,
    paths: &AppPaths,
) -> Result<CaptureSession> {
    if matches!(source, SourceKind::Test) {
        let (closed_tx, closed_rx) = watch::channel(false);
        return Ok(CaptureSession {
            video: VideoCaptureSource::Test,
            audio: if include_audio {
                AudioCaptureSource::Test
            } else {
                AudioCaptureSource::None
            },
            closed_rx,
            _closed_tx: Some(closed_tx),
            _portal_guard: None,
        });
    }

    let audio = if include_audio {
        match audio::discover_default_monitor().await {
            Some(dev) => AudioCaptureSource::PulseMonitor { device: dev },
            None => {
                tracing::warn!(
                    "no PipeWire/PulseAudio default sink monitor found; casting without audio"
                );
                AudioCaptureSource::None
            }
        }
    } else {
        AudioCaptureSource::None
    };

    if is_wayland() {
        let token_path = config
            .capture
            .restore_token_path
            .clone()
            .unwrap_or_else(|| paths.portal_token_file());
        let cursor_embedded = config.capture.cursor != "hidden";
        let portal_res = portal::open_screencast(source, cursor_embedded, &token_path).await?;
        return Ok(CaptureSession {
            video: VideoCaptureSource::PipeWire {
                fd: portal_res.fd,
                node_id: portal_res.node_id,
            },
            audio,
            closed_rx: portal_res.closed_rx,
            _closed_tx: None,
            _portal_guard: Some(portal_res.guard),
        });
    }

    if std::env::var_os("DISPLAY").is_some() {
        let (closed_tx, closed_rx) = watch::channel(false);
        let video = match source {
            SourceKind::Monitor { index } => x11::monitor_source(*index).await?,
            // X11 has no picker; share the primary screen.
            SourceKind::Picker => x11::monitor_source(None).await?,
            SourceKind::Region {
                x,
                y,
                width,
                height,
            } => VideoCaptureSource::X11 {
                startx: Some(*x),
                starty: Some(*y),
                endx: Some(x.saturating_add(*width).saturating_sub(1)),
                endy: Some(y.saturating_add(*height).saturating_sub(1)),
                show_pointer: config.capture.cursor != "hidden",
            },
            SourceKind::Window => {
                return Err(CastError::Capture(
                    "window capture requires Wayland xdg-desktop-portal".into(),
                ));
            }
            SourceKind::Test => unreachable!(),
        };
        return Ok(CaptureSession {
            video,
            audio,
            closed_rx,
            _closed_tx: Some(closed_tx),
            _portal_guard: None,
        });
    }

    Err(CastError::Capture(
        "neither Wayland nor X11 display detected".into(),
    ))
}

pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}
