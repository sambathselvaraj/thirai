//! Google Cast (CASTV2) backend using TLS + protobuf + Default Media Receiver (`CC1AD845`).

pub mod proto;
pub mod tls;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use thirai_core::{
    ActiveSession, Backend, BackendKind, CastError, Device, DiscoveryEvent, Result, SessionEvent,
    SessionState, StreamProfile, StreamSource,
};
use thirai_discovery::mdns::CastBrowser;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::TlsConnector;
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::proto::{
    CastMessage, DEFAULT_MEDIA_RECEIVER_APP_ID, NS_CONNECTION, NS_HEARTBEAT, NS_MEDIA, NS_RECEIVER,
    read_frame, write_frame,
};
use crate::tls::{PinStore, PinningVerifier};

#[derive(Clone)]
pub struct CastBackend {
    pin_store_path: PathBuf,
    pins: Arc<Mutex<HashMap<String, String>>>,
    browser: CastBrowser,
}

impl CastBackend {
    pub fn new(pin_store_path: PathBuf) -> Self {
        let loaded = PinStore::load(&pin_store_path);
        Self {
            pin_store_path,
            pins: Arc::new(Mutex::new(loaded)),
            browser: CastBrowser::default(),
        }
    }

    /// Explains a failed connection in the user's terms; the technical cause goes to the log.
    fn unreachable(&self, dev: &Device, addr: &str, cause: &dyn std::fmt::Display) -> CastError {
        tracing::warn!(device = %dev.name, addr, %cause, "cannot connect to Cast device");
        self.browser.recheck(dev);
        CastError::Backend {
            backend: "cast".into(),
            message: format!(
                "{} isn't answering. Check that it is on and on the same network as this computer, \
                 then try again.",
                dev.name
            ),
        }
    }
}

#[async_trait]
impl Backend for CastBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Cast
    }

    async fn discover(&self, tx: mpsc::Sender<DiscoveryEvent>) -> Result<()> {
        self.browser.discover(tx).await
    }

    fn negotiate(&self, dev: &Device, requested: &StreamProfile) -> StreamProfile {
        requested.clamp_to(&dev.caps)
    }

    async fn start(
        &self,
        dev: &Device,
        source: StreamSource,
        _profile: &StreamProfile,
    ) -> Result<Box<dyn ActiveSession>> {
        let port = dev
            .meta
            .get("port")
            .and_then(|v| v.as_u64())
            .unwrap_or(8009) as u16;
        let addr = format!("{}:{port}", dev.addr);

        let tcp = tokio::time::timeout(Duration::from_secs(6), TcpStream::connect(&addr))
            .await
            .map_err(|_| self.unreachable(dev, &addr, &"timed out"))?
            .map_err(|e| self.unreachable(dev, &addr, &e))?;

        let verifier = Arc::new(PinningVerifier::new(
            dev.id.0.clone(),
            Arc::clone(&self.pins),
            self.pin_store_path.clone(),
        ));
        #[allow(deprecated)] // ring avoids cmake/nasm build requirements of aws-lc-rs
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| CastError::Backend {
                backend: "cast".into(),
                message: format!("TLS config error: {e}"),
            })?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();

        let connector = TlsConnector::from(Arc::new(tls_config));
        let server_name = rustls::pki_types::ServerName::IpAddress(dev.addr.into());
        let mut tls =
            connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| CastError::Backend {
                    backend: "cast".into(),
                    message: format!("CASTV2 TLS handshake failed: {e}"),
                })?;

        let sender_id = "sender-0".to_string();
        // 1. CONNECT to receiver-0
        write_frame(
            &mut tls,
            &CastMessage::json(
                &sender_id,
                "receiver-0",
                NS_CONNECTION,
                r#"{"type":"CONNECT"}"#,
            ),
        )
        .await?;

        // 2. LAUNCH Default Media Receiver
        let launch_req = serde_json::json!({
            "type": "LAUNCH",
            "requestId": 1,
            "appId": DEFAULT_MEDIA_RECEIVER_APP_ID,
        });
        write_frame(
            &mut tls,
            &CastMessage::json(
                &sender_id,
                "receiver-0",
                NS_RECEIVER,
                &launch_req.to_string(),
            ),
        )
        .await?;

        let (transport_id, session_id) = wait_for_launch(&mut tls, &sender_id).await?;

        // 3. CONNECT to app transportId and LOAD live HLS stream
        write_frame(
            &mut tls,
            &CastMessage::json(
                &sender_id,
                &transport_id,
                NS_CONNECTION,
                r#"{"type":"CONNECT"}"#,
            ),
        )
        .await?;

        let load_req = serde_json::json!({
            "type": "LOAD",
            "requestId": 2,
            "autoplay": true,
            "currentTime": 0,
            "media": {
                "contentId": source.hls_url,
                "streamType": "LIVE",
                "contentType": "application/x-mpegURL"
            }
        });
        write_frame(
            &mut tls,
            &CastMessage::json(&sender_id, &transport_id, NS_MEDIA, &load_req.to_string()),
        )
        .await?;

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let _ = ev_tx.send(SessionEvent::StateChanged(SessionState::Streaming));

        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let task_ev_tx = ev_tx.clone();
        let task_sender = sender_id.clone();
        let task = tokio::spawn(async move {
            let mut ping_interval = tokio::time::interval(Duration::from_secs(5));
            let mut last_pong = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => {
                        let stop_msg = serde_json::json!({
                            "type": "STOP",
                            "requestId": 99,
                            "sessionId": session_id,
                        });
                        let _ = write_frame(
                            &mut tls,
                            &CastMessage::json(&task_sender, "receiver-0", NS_RECEIVER, &stop_msg.to_string()),
                        ).await;
                        break;
                    }
                    _ = ping_interval.tick() => {
                        if last_pong.elapsed() > Duration::from_secs(15) {
                            let _ = task_ev_tx.send(SessionEvent::Error("Cast heartbeat timeout".into()));
                            let _ = task_ev_tx.send(SessionEvent::Ended);
                            break;
                        }
                        if write_frame(
                            &mut tls,
                            &CastMessage::json(&task_sender, "receiver-0", NS_HEARTBEAT, r#"{"type":"PING"}"#),
                        ).await.is_err() {
                            let _ = task_ev_tx.send(SessionEvent::Error("Cast write failed".into()));
                            let _ = task_ev_tx.send(SessionEvent::Ended);
                            break;
                        }
                    }
                    frame = read_frame(&mut tls) => {
                        match frame {
                            Ok(msg) => {
                                if msg.namespace == NS_HEARTBEAT {
                                    if msg.payload_utf8.as_deref().is_some_and(|p| p.contains("\"PING\"")) {
                                        let _ = write_frame(
                                            &mut tls,
                                            &CastMessage::json(&task_sender, "receiver-0", NS_HEARTBEAT, r#"{"type":"PONG"}"#),
                                        ).await;
                                    } else if msg.payload_utf8.as_deref().is_some_and(|p| p.contains("\"PONG\"")) {
                                        last_pong = tokio::time::Instant::now();
                                    }
                                } else if msg
                                    .payload_utf8
                                    .as_deref()
                                    .is_some_and(|p| app_was_closed(&msg, p, &transport_id, &session_id))
                                {
                                    // The TLS link outlives the app, so this is the only signal
                                    // that the user exited playback on the TV.
                                    tracing::info!("Cast receiver app closed on the device");
                                    let _ = task_ev_tx.send(SessionEvent::Ended);
                                    break;
                                } else if msg.namespace == NS_MEDIA
                                    && let Some(payload) = msg.payload_utf8.as_deref()
                                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(payload)
                                    && let Some(statuses) = val.get("status").and_then(|s| s.as_array())
                                {
                                    for st in statuses {
                                        match st.get("playerState").and_then(|s| s.as_str()) {
                                            Some("BUFFERING") => { let _ = task_ev_tx.send(SessionEvent::Buffering); }
                                            Some("PLAYING") => { let _ = task_ev_tx.send(SessionEvent::Playing); }
                                            Some("IDLE")
                                                if st.get("idleReason").and_then(|r| r.as_str())
                                                    == Some("ERROR") =>
                                            {
                                                let _ = task_ev_tx.send(SessionEvent::Error(
                                                    "Cast receiver reported playback error".into(),
                                                ));
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = task_ev_tx.send(SessionEvent::Error(format!("Cast connection closed: {e}")));
                                let _ = task_ev_tx.send(SessionEvent::Ended);
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(Box::new(CastActiveSession {
            stop_tx: Some(stop_tx),
            task,
            ev_tx,
            ev_rx: Some(ev_rx),
        }))
    }
}

/// Whether `msg` reports that our receiver app session is no longer running.
fn app_was_closed(msg: &CastMessage, payload: &str, transport_id: &str, session_id: &str) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) else {
        return false;
    };
    let msg_type = val.get("type").and_then(|t| t.as_str());
    match (msg.namespace.as_str(), msg_type) {
        (NS_CONNECTION, Some("CLOSE")) => msg.source_id == transport_id,
        (NS_RECEIVER, Some("RECEIVER_STATUS")) => val.get("status").is_some_and(|status| {
            // `applications` is omitted entirely when nothing is running.
            !status
                .get("applications")
                .and_then(|a| a.as_array())
                .is_some_and(|apps| {
                    apps.iter().any(|app| {
                        app.get("sessionId").and_then(|s| s.as_str()) == Some(session_id)
                    })
                })
        }),
        _ => false,
    }
}

async fn wait_for_launch<S>(stream: &mut S, sender_id: &str) -> Result<(String, String)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    loop {
        let msg = tokio::time::timeout_at(deadline, read_frame(stream))
            .await
            .map_err(|_| CastError::Backend {
                backend: "cast".into(),
                message: "timed out waiting for RECEIVER_STATUS".into(),
            })??;

        if msg.namespace == NS_HEARTBEAT
            && msg
                .payload_utf8
                .as_deref()
                .is_some_and(|p| p.contains("\"PING\""))
        {
            write_frame(
                stream,
                &CastMessage::json(sender_id, "receiver-0", NS_HEARTBEAT, r#"{"type":"PONG"}"#),
            )
            .await?;
            continue;
        }

        if msg.namespace == NS_RECEIVER
            && let Some(payload) = msg.payload_utf8.as_deref()
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(payload)
            && let Some(apps) = val
                .get("status")
                .and_then(|s| s.get("applications"))
                .and_then(|a| a.as_array())
        {
            for app in apps {
                if app.get("appId").and_then(|id| id.as_str())
                    == Some(DEFAULT_MEDIA_RECEIVER_APP_ID)
                    && let (Some(tid), Some(sid)) = (
                        app.get("transportId").and_then(|t| t.as_str()),
                        app.get("sessionId").and_then(|s| s.as_str()),
                    )
                {
                    return Ok((tid.to_string(), sid.to_string()));
                }
            }
        }
    }
}

struct CastActiveSession {
    stop_tx: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
    ev_tx: mpsc::UnboundedSender<SessionEvent>,
    ev_rx: Option<mpsc::UnboundedReceiver<SessionEvent>>,
}

#[async_trait]
impl ActiveSession for CastActiveSession {
    async fn stop(mut self: Box<Self>) -> Result<()> {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut self.task).await;
        self.task.abort();
        let _ = self.ev_tx.send(SessionEvent::Ended);
        Ok(())
    }

    fn events(&mut self) -> BoxStream<'static, SessionEvent> {
        match self.ev_rx.take() {
            Some(rx) => UnboundedReceiverStream::new(rx).boxed(),
            None => futures::stream::empty().boxed(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closed(source: &str, namespace: &str, payload: &str) -> bool {
        let msg = CastMessage::json(source, "sender-0", namespace, payload);
        app_was_closed(&msg, payload, "transport-1", "sess-1")
    }

    #[test]
    fn detects_receiver_app_closed_on_device() {
        let running = r#"{"type":"RECEIVER_STATUS","status":{"applications":[{"sessionId":"sess-1"}],"volume":{}}}"#;
        let replaced =
            r#"{"type":"RECEIVER_STATUS","status":{"applications":[{"sessionId":"other"}]}}"#;
        let home = r#"{"type":"RECEIVER_STATUS","status":{"volume":{}}}"#;
        let close = r#"{"type":"CLOSE"}"#;

        assert!(!closed("receiver-0", NS_RECEIVER, running));
        assert!(closed("receiver-0", NS_RECEIVER, replaced));
        assert!(closed("receiver-0", NS_RECEIVER, home));
        assert!(closed("transport-1", NS_CONNECTION, close));
        assert!(!closed("other-transport", NS_CONNECTION, close));
        assert!(!closed(
            "transport-1",
            NS_MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[]}"#
        ));
        assert!(!closed("receiver-0", NS_RECEIVER, "not json"));
    }
}
