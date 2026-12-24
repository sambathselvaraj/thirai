//! Miracast (Wi-Fi Display) source backend: Wi-Fi Direct via NetworkManager, RTSP control and
//! MPEG-TS over RTP.
//!
//! This does not implement `thirai_core::Backend` because Miracast pushes encoded media itself
//! instead of handing the receiver a URL.

pub mod p2p;
pub mod rtsp;
pub mod session;
pub mod wfd;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use thirai_core::{
    ActiveSession, BackendKind, Capabilities, CastError, Device, DeviceId, DiscoveryEvent,
    H264Profile, LatencyClass, Result, SessionEvent, StreamProfile,
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::p2p::{Peer, WifiDirect};
pub use crate::session::MediaFeed;
use crate::wfd::WFD_RTSP_PORT;

const FIND_DURATION: Duration = Duration::from_secs(30);
const FIND_PAUSE: Duration = Duration::from_secs(30);
/// How long to wait before searching again after Wi-Fi Direct was unavailable.
const SEARCH_RETRY: Duration = Duration::from_secs(10);
const DEVICE_TTL: Duration = Duration::from_secs(120);
/// Sharp enough for desktop text; Wi-Fi Direct links carry many times this.
const FULL_HD_BITRATE_KBPS: u32 = 10_000;
/// How long frames of the previous size may still be leaving the encoder.
const FORMAT_SWITCH_SETTLE: Duration = Duration::from_millis(200);
/// NetworkManager allows a TV only about 5 seconds to join the link, which some just miss.
const LINK_ATTEMPTS: u32 = 2;

#[derive(Clone)]
pub struct MiracastBackend {
    interface: String,
    /// Set while connecting or streaming: scanning would take airtime from the stream.
    busy: Arc<AtomicBool>,
}

struct BusyGuard(Arc<AtomicBool>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl MiracastBackend {
    pub fn new(interface: impl Into<String>) -> Self {
        Self {
            interface: interface.into(),
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Periodically searches for Miracast displays until `tx` closes.
    ///
    /// The Wi-Fi Direct device goes away when the computer sleeps or Wi-Fi is switched off, so a
    /// failed search starts over instead of ending discovery.
    pub async fn discover(&self, tx: mpsc::Sender<DiscoveryEvent>) {
        let mut reported = false;
        while let Err(e) = self.search(&tx).await {
            if reported {
                tracing::debug!(error = %e, "Miracast discovery still unavailable");
            } else {
                tracing::warn!(error = %e, "Miracast discovery unavailable; will keep trying");
                reported = true;
            }
            tokio::time::sleep(SEARCH_RETRY).await;
            if tx.is_closed() {
                return;
            }
        }
    }

    async fn search(&self, tx: &mpsc::Sender<DiscoveryEvent>) -> Result<()> {
        let wifi = WifiDirect::open(&self.interface).await?;
        loop {
            if !self.busy.load(Ordering::Acquire) {
                wifi.start_find(FIND_DURATION).await?;
                for _ in 0..FIND_DURATION.as_secs() / 2 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if self.busy.load(Ordering::Acquire) {
                        break;
                    }
                    for peer in wifi.peers().await? {
                        if !wfd::is_sink(&peer.wfd_ies) {
                            tracing::debug!(name = %peer.name, ies = ?peer.wfd_ies, "Wi-Fi Direct peer is not a Miracast display");
                            continue;
                        }
                        let event = DiscoveryEvent::DeviceUp {
                            device: peer_to_device(&peer),
                            ttl: Some(DEVICE_TTL),
                        };
                        if tx.send(event).await.is_err() {
                            wifi.stop_find().await;
                            return Ok(());
                        }
                    }
                }
            }
            tokio::time::sleep(FIND_PAUSE).await;
        }
    }

    /// The mode to ask the TV for: 1080p30, or 720p30 if no more was requested.
    ///
    /// What a TV offers is known only once it is connected, so `start` may settle for less.
    pub fn negotiate(&self, requested: &StreamProfile) -> StreamProfile {
        let mut profile = StreamProfile {
            include_audio: requested.include_audio,
            ..fallback_profile()
        };
        if requested.height > profile.height {
            profile.width = 1920;
            profile.height = 1080;
            profile.video_bitrate_kbps = FULL_HD_BITRATE_KBPS;
        }
        profile
    }

    /// Connects to the TV (which may ask its user to accept) and starts streaming `feed`.
    /// Also returns the profile in use, which is below `profile` if the TV offers less.
    pub async fn start(
        &self,
        dev: &Device,
        feed: MediaFeed,
        profile: &StreamProfile,
    ) -> Result<(Box<dyn ActiveSession>, StreamProfile)> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(CastError::Backend {
                backend: "miracast".into(),
                message: "only one Miracast session can run at a time".into(),
            });
        }
        let busy = BusyGuard(Arc::clone(&self.busy));
        let hw_address = dev
            .meta
            .get("hw_address")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CastError::DeviceNotFound(dev.name.clone()))?;

        let mut attempt = 1;
        let (link, sink) = loop {
            let wifi = WifiDirect::open(&self.interface).await?;
            let peer = wifi.find_peer(hw_address, Duration::from_secs(20)).await?;
            tracing::info!(name = %peer.name, attempt, "connecting over Wi-Fi Direct; accept the request on the TV");
            // Not retried: the TV's user may have declined.
            let link = wifi.connect(&peer, wfd::source_ie(WFD_RTSP_PORT)).await?;

            // Listen only on the Wi-Fi Direct address, never on the normal network.
            let negotiation = async {
                let listener = TcpListener::bind((link.local_ip, WFD_RTSP_PORT)).await?;
                session::negotiate(listener, profile).await
            };
            let negotiated = tokio::select! {
                result = negotiation => Some(result),
                () = link.lost() => None,
            };
            match negotiated {
                Some(Ok(sink)) => break (link, sink),
                Some(Err(e)) => {
                    link.disconnect().await;
                    return Err(e);
                }
                None if attempt < LINK_ATTEMPTS => {
                    tracing::warn!("the TV did not join the Wi-Fi Direct link in time; retrying");
                    link.disconnect().await;
                    attempt += 1;
                }
                None => {
                    link.disconnect().await;
                    return Err(CastError::Backend {
                        backend: "miracast".into(),
                        message: "the TV did not join the Wi-Fi Direct link; open screen mirroring on it and try again".into(),
                    });
                }
            }
        };

        let chosen = sink.profile().clone();
        if chosen != *profile {
            (feed.set_profile)(&chosen);
            tokio::time::sleep(FORMAT_SWITCH_SETTLE).await;
        }

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _busy = busy;
            sink.stream(feed, stop_rx, events_tx, link.lost()).await;
            link.disconnect().await;
        });
        let session = MiracastSession {
            stop_tx,
            task,
            events_rx: Some(events_rx),
        };
        Ok((Box::new(session), chosen))
    }
}

/// 720p30 constrained baseline, which practically every TV accepts.
pub(crate) fn fallback_profile() -> StreamProfile {
    StreamProfile {
        h264_profile: H264Profile::Baseline,
        low_latency: true,
        ..StreamProfile::from_preset(thirai_core::ProfilePreset::Compat)
    }
}

fn peer_to_device(peer: &Peer) -> Device {
    let name = if peer.name.is_empty() {
        format!("Miracast {}", peer.hw_address)
    } else {
        peer.name.clone()
    };
    Device {
        id: DeviceId::new(BackendKind::Miracast, &peer.hw_address),
        name,
        backend: BackendKind::Miracast,
        // Assigned only once the Wi-Fi Direct link is up.
        addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        caps: Capabilities {
            max_resolution: (1920, 1080),
            max_fps: 30,
            latency: LatencyClass::Low,
            ..Default::default()
        },
        meta: serde_json::json!({
            "hw_address": peer.hw_address,
            "manufacturer": peer.manufacturer,
            "model": peer.model,
        }),
        manual: false,
    }
}

struct MiracastSession {
    stop_tx: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    events_rx: Option<mpsc::UnboundedReceiver<SessionEvent>>,
}

#[async_trait]
impl ActiveSession for MiracastSession {
    async fn stop(self: Box<Self>) -> Result<()> {
        let _ = self.stop_tx.send(());
        let mut task = self.task;
        // Aborting drops the D-Bus connection, which also makes NetworkManager drop the link.
        if tokio::time::timeout(Duration::from_secs(5), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
        Ok(())
    }

    fn events(&mut self) -> BoxStream<'static, SessionEvent> {
        match self.events_rx.take() {
            Some(rx) => UnboundedReceiverStream::new(rx).boxed(),
            None => futures::stream::empty().boxed(),
        }
    }
}
