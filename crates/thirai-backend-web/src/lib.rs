//! Web-receiver backend: generates shareable receiver URL + QR codes (HLS playback).

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use qrcode::QrCode;
use qrcode::render::{svg, unicode};
use thirai_core::{
    ActiveSession, Backend, BackendKind, CastError, Device, DiscoveryEvent, H264Profile, Result,
    SessionEvent, SessionState, StreamProfile, StreamSource,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;

#[derive(Debug, Default)]
pub struct WebBackend;

impl WebBackend {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Backend for WebBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Web
    }

    async fn discover(&self, _tx: mpsc::Sender<DiscoveryEvent>) -> Result<()> {
        // Web receivers connect as HTTP clients; no active LAN discovery needed.
        std::future::pending::<()>().await;
        Ok(())
    }

    fn negotiate(&self, dev: &Device, requested: &StreamProfile) -> StreamProfile {
        let mut profile = requested.clamp_to(&dev.caps);
        if profile.low_latency {
            profile.h264_profile = H264Profile::Baseline;
        }
        profile
    }

    async fn start(
        &self,
        _dev: &Device,
        _source: StreamSource,
        _profile: &StreamProfile,
    ) -> Result<Box<dyn ActiveSession>> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(SessionEvent::StateChanged(SessionState::Streaming));
        Ok(Box::new(WebActiveSession { tx, rx: Some(rx) }))
    }
}

struct WebActiveSession {
    tx: mpsc::UnboundedSender<SessionEvent>,
    rx: Option<mpsc::UnboundedReceiver<SessionEvent>>,
}

#[async_trait]
impl ActiveSession for WebActiveSession {
    async fn stop(self: Box<Self>) -> Result<()> {
        let _ = self.tx.send(SessionEvent::Ended);
        Ok(())
    }

    fn events(&mut self) -> BoxStream<'static, SessionEvent> {
        match self.rx.take() {
            Some(rx) => UnboundedReceiverStream::new(rx).boxed(),
            None => futures::stream::empty().boxed(),
        }
    }
}

/// Renders an SVG QR code for the GUI/API.
pub fn render_qr_svg(url: &str) -> Result<String> {
    let code = QrCode::new(url.as_bytes()).map_err(|e| CastError::Backend {
        backend: "web".into(),
        message: format!("QR generation failed: {e}"),
    })?;
    Ok(code
        .render::<svg::Color<'_>>()
        .min_dimensions(240, 240)
        .build())
}

/// Renders a compact UTF-8 block QR code suitable for terminal output.
pub fn render_qr_terminal(url: &str) -> Result<String> {
    let code = QrCode::new(url.as_bytes()).map_err(|e| CastError::Backend {
        backend: "web".into(),
        message: format!("QR generation failed: {e}"),
    })?;
    Ok(code
        .render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_qr_svg_and_terminal() {
        let url = "http://192.168.1.20:8080/r/0123456789abcdef0123456789abcdef";
        let svg = render_qr_svg(url).unwrap();
        assert!(svg.contains("<svg"));
        let term = render_qr_terminal(url).unwrap();
        assert!(term.lines().count() > 5);
    }
}
