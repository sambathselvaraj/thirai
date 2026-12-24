//! DLNA / UPnP AV backend (`MediaRenderer` discovery + SOAP `AVTransport` + DIDL-Lite).

pub mod soap;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use thirai_core::{
    ActiveSession, Backend, BackendKind, CastError, Device, DiscoveryEvent, QuirksRegistry, Result,
    SessionEvent, SessionState, StreamProfile, StreamSource,
};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::soap::{
    DidlOptions, build_didl_lite, build_soap_envelope, parse_transport_state, xml_escape,
};

/// Status checks in a row that may go unanswered before the TV counts as gone.
const MAX_UNANSWERED_POLLS: u32 = 3;

#[derive(Clone)]
pub struct DlnaBackend {
    client: reqwest::Client,
    quirks: Arc<QuirksRegistry>,
}

impl DlnaBackend {
    pub fn new(quirks: Arc<QuirksRegistry>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(6))
            .build()
            .unwrap_or_default();
        Self { client, quirks }
    }
}

#[async_trait]
impl Backend for DlnaBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Dlna
    }

    async fn discover(&self, tx: mpsc::Sender<DiscoveryEvent>) -> Result<()> {
        thirai_discovery::ssdp::discover_dlna_devices(tx).await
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
        let control_url = dev
            .meta
            .get("av_transport_url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CastError::Backend {
                backend: "dlna".into(),
                message: format!("device `{}` missing av_transport_url", dev.name),
            })?
            .to_string();

        let manufacturer = dev.meta.get("manufacturer").and_then(|v| v.as_str());
        let model = dev.meta.get("model").and_then(|v| v.as_str());
        let quirk = self.quirks.find(BackendKind::Dlna, manufacturer, model);

        let content_type = quirk
            .and_then(|q| q.http_content_type.clone())
            .unwrap_or_else(|| "video/mpeg".to_string());
        let didl_class = quirk
            .and_then(|q| q.didl_class.clone())
            .unwrap_or_else(|| "object.item.videoItem".to_string());

        let stream_url = if let Some(suffix) = quirk.and_then(|q| q.url_suffix.as_deref()) {
            if source.ts_url.ends_with(suffix) {
                source.ts_url.clone()
            } else {
                format!("{}{}", source.ts_url, suffix)
            }
        } else {
            source.ts_url.clone()
        };

        let didl = build_didl_lite(&DidlOptions {
            title: "Linux Desktop Cast".to_string(),
            url: stream_url.clone(),
            mime_type: content_type,
            didl_class,
        });

        let set_uri_body = format!(
            "<u:SetAVTransportURI xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">\
               <InstanceID>0</InstanceID>\
               <CurrentURI>{}</CurrentURI>\
               <CurrentURIMetaData>{}</CurrentURIMetaData>\
             </u:SetAVTransportURI>",
            xml_escape(&stream_url),
            xml_escape(&didl),
        );
        send_soap(
            &self.client,
            &control_url,
            "SetAVTransportURI",
            &set_uri_body,
        )
        .await?;

        let play_body = "<u:Play xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">\
                           <InstanceID>0</InstanceID>\
                           <Speed>1</Speed>\
                         </u:Play>";
        send_soap(&self.client, &control_url, "Play", play_body).await?;

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let _ = ev_tx.send(SessionEvent::StateChanged(SessionState::Streaming));
        let _ = ev_tx.send(SessionEvent::Playing);

        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let client = self.client.clone();
        let poll_url = control_url.clone();
        let poll_tx = ev_tx.clone();
        let poll_task = tokio::spawn(async move {
            let mut retried_once = false;
            let mut unanswered = 0;
            let mut ticker = tokio::time::interval(Duration::from_secs(3));
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    _ = ticker.tick() => {
                        let body = "<u:GetTransportInfo xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID></u:GetTransportInfo>";
                        match post_soap(&client, &poll_url, "GetTransportInfo", body).await {
                            // Some TVs may not support this query, so an error reply only
                            // shows that the TV is still there.
                            Ok((status, _)) if !status.is_success() => unanswered = 0,
                            Ok((_, resp)) => {
                                unanswered = 0;
                                match parse_transport_state(&resp).as_deref() {
                                    Some("PLAYING") => {
                                        retried_once = false;
                                    }
                                    Some("TRANSITIONING") => {
                                        let _ = poll_tx.send(SessionEvent::Buffering);
                                    }
                                    Some("STOPPED") | Some("NO_MEDIA_PRESENT") => {
                                        if !retried_once {
                                            retried_once = true;
                                            tracing::warn!("DLNA renderer stopped unexpectedly; retrying Play once");
                                            let _ = send_soap(&client, &poll_url, "Play", play_body).await;
                                        } else {
                                            let _ = poll_tx.send(SessionEvent::Error("DLNA renderer stopped playback".into()));
                                            let _ = poll_tx.send(SessionEvent::Ended);
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Err(e) => {
                                tracing::debug!(error = %e, "GetTransportInfo poll failed");
                                unanswered += 1;
                                if unanswered >= MAX_UNANSWERED_POLLS {
                                    let _ = poll_tx.send(SessionEvent::Error("the TV stopped responding".into()));
                                    let _ = poll_tx.send(SessionEvent::Ended);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Box::new(DlnaActiveSession {
            client: self.client.clone(),
            control_url,
            stop_tx: Some(stop_tx),
            poll_task,
            ev_tx,
            ev_rx: Some(ev_rx),
        }))
    }
}

struct DlnaActiveSession {
    client: reqwest::Client,
    control_url: String,
    stop_tx: Option<oneshot::Sender<()>>,
    poll_task: tokio::task::JoinHandle<()>,
    ev_tx: mpsc::UnboundedSender<SessionEvent>,
    ev_rx: Option<mpsc::UnboundedReceiver<SessionEvent>>,
}

#[async_trait]
impl ActiveSession for DlnaActiveSession {
    async fn stop(mut self: Box<Self>) -> Result<()> {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        self.poll_task.abort();
        let stop_body = "<u:Stop xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">\
                           <InstanceID>0</InstanceID>\
                         </u:Stop>";
        let _ = send_soap(&self.client, &self.control_url, "Stop", stop_body).await;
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

/// Posts a SOAP action and returns the reply; fails only if the TV cannot be reached.
async fn post_soap(
    client: &reqwest::Client,
    control_url: &str,
    action: &str,
    body_inner: &str,
) -> reqwest::Result<(reqwest::StatusCode, String)> {
    let resp = client
        .post(control_url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header(
            "SOAPACTION",
            format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\""),
        )
        .body(build_soap_envelope(body_inner))
        .send()
        .await?;
    let status = resp.status();
    Ok((status, resp.text().await.unwrap_or_default()))
}

async fn send_soap(
    client: &reqwest::Client,
    control_url: &str,
    action: &str,
    body_inner: &str,
) -> Result<String> {
    let (status, text) = post_soap(client, control_url, action, body_inner)
        .await
        .map_err(|e| CastError::Backend {
            backend: "dlna".into(),
            message: format!("SOAP {action} request failed: {e}"),
        })?;
    if !status.is_success() {
        return Err(CastError::Backend {
            backend: "dlna".into(),
            message: format!("SOAP {action} returned HTTP {status}: {text}"),
        });
    }
    Ok(text)
}
