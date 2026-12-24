//! WFD source session: RTSP M1-M7 negotiation, then MPEG-TS over RTP.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use thirai_core::{CastError, Result, SessionEvent, StreamProfile};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};

use crate::fallback_profile;
use crate::rtsp::{Channel, Message};
use crate::wfd::{select_audio_codec, select_video_format};

const SINK_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(20);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const SINK_SILENCE_LIMIT: Duration = Duration::from_secs(65);
/// Seven TS packets, the largest group that fits an Ethernet-sized datagram.
const RTP_PAYLOAD_BYTES: usize = 7 * 188;
const RTP_PAYLOAD_TYPE_MP2T: u8 = 33;
const WFD_URI: &str = "rtsp://localhost/wfd1.0";
const PUBLIC_METHODS: &str =
    "org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER";

/// Encoded media supplied by the session manager.
#[derive(Clone)]
pub struct MediaFeed {
    pub subscribe: Arc<dyn Fn() -> broadcast::Receiver<Bytes> + Send + Sync>,
    pub request_keyframe: Arc<dyn Fn() + Send + Sync>,
    /// Changes the size and bitrate of the running stream.
    pub set_profile: Arc<dyn Fn(&StreamProfile) + Send + Sync>,
}

fn err(message: impl Into<String>) -> CastError {
    CastError::Backend {
        backend: "miracast".into(),
        message: message.into(),
    }
}

/// A sink that has completed negotiation and asked for playback.
pub struct PlayingSink {
    channel: Channel,
    rtp: UdpSocket,
    session: String,
    profile: StreamProfile,
}

/// Waits for the TV to connect to `listener` and negotiates up to `PLAY`, settling for 720p if the
/// TV does not offer `profile`.
pub async fn negotiate(listener: TcpListener, profile: &StreamProfile) -> Result<PlayingSink> {
    let (stream, peer) = timeout(SINK_CONNECT_TIMEOUT, listener.accept())
        .await
        .map_err(|_| err("TV joined Wi-Fi Direct but never opened a Miracast session"))??;
    let local_ip = stream.local_addr()?.ip();
    let rtp = UdpSocket::bind(SocketAddr::new(local_ip, 0)).await?;
    let mut channel = Channel::new(stream);
    let session = format!("{:08x}", rand::random::<u32>());

    let deadline = Instant::now() + NEGOTIATION_TIMEOUT;
    let (rtp_port, profile) = timeout_at(
        deadline,
        handshake(
            &mut channel,
            local_ip,
            rtp.local_addr()?.port(),
            &session,
            profile,
        ),
    )
    .await
    .map_err(|_| err("Miracast negotiation timed out"))??;
    rtp.connect(SocketAddr::new(peer.ip(), rtp_port)).await?;
    Ok(PlayingSink {
        channel,
        rtp,
        session,
        profile,
    })
}

/// Which of our requests is awaiting a response.
#[derive(PartialEq)]
enum Awaiting {
    Options,
    SinkOptions,
    Capabilities,
    FormatAccepted,
    TriggerAccepted,
    Nothing,
}

async fn handshake(
    ch: &mut Channel,
    local_ip: IpAddr,
    server_port: u16,
    session: &str,
    profile: &StreamProfile,
) -> Result<(u16, StreamProfile)> {
    let mut rtp_port = None;
    let mut chosen = profile.clone();
    let mut sink_options_seen = false;
    let mut awaiting = Awaiting::Options;
    ch.request("OPTIONS *", &[("Require", "org.wfa.wfd1.0")], "")
        .await?; // M1

    loop {
        let msg = ch.read().await?;
        if let Some(code) = msg.status() {
            if code != 200 {
                return Err(err(format!("TV rejected the session: {}", msg.start_line)));
            }
            awaiting = match awaiting {
                Awaiting::Options => Awaiting::SinkOptions,
                Awaiting::Capabilities => {
                    let (body, port, accepted) = choose_parameters(&msg, local_ip, profile)?;
                    chosen = accepted;
                    rtp_port = Some(port);
                    ch.request(&format!("SET_PARAMETER {WFD_URI}"), &[], &body)
                        .await?; // M4
                    Awaiting::FormatAccepted
                }
                Awaiting::FormatAccepted => {
                    ch.request(
                        &format!("SET_PARAMETER {WFD_URI}"),
                        &[],
                        "wfd_trigger_method: SETUP\r\n",
                    )
                    .await?; // M5
                    Awaiting::TriggerAccepted
                }
                Awaiting::TriggerAccepted => Awaiting::Nothing,
                other => other,
            };
        } else {
            match msg.method() {
                "OPTIONS" => {
                    ch.reply_ok(&msg, &[("Public", PUBLIC_METHODS)]).await?; // M2
                    sink_options_seen = true;
                }
                "SETUP" => {
                    // M6
                    let port = msg
                        .header("Transport")
                        .and_then(transport_client_port)
                        .or(rtp_port)
                        .ok_or_else(|| err("TV sent SETUP without an RTP port"))?;
                    rtp_port = Some(port);
                    let transport =
                        format!("RTP/AVP/UDP;unicast;client_port={port};server_port={server_port}");
                    let session = format!("{session};timeout=60");
                    ch.reply_ok(&msg, &[("Session", &session), ("Transport", &transport)])
                        .await?;
                }
                "PLAY" => {
                    // M7
                    let port = rtp_port.ok_or_else(|| err("TV sent PLAY before SETUP"))?;
                    ch.reply_ok(&msg, &[("Session", session)]).await?;
                    return Ok((port, chosen));
                }
                "TEARDOWN" => {
                    let _ = ch.reply_ok(&msg, &[]).await;
                    return Err(err("TV cancelled the session"));
                }
                _ => ch.reply_ok(&msg, &[]).await?,
            }
        }
        if awaiting == Awaiting::SinkOptions && sink_options_seen {
            ch.request(
                &format!("GET_PARAMETER {WFD_URI}"),
                &[],
                "wfd_video_formats\r\nwfd_audio_codecs\r\nwfd_client_rtp_ports\r\n",
            )
            .await?; // M3
            awaiting = Awaiting::Capabilities;
        }
    }
}

/// Builds the M4 body from the TV's capabilities; also returns its RTP port and the video profile.
fn choose_parameters(
    caps: &Message,
    local_ip: IpAddr,
    profile: &StreamProfile,
) -> Result<(String, u16, StreamProfile)> {
    let offered = caps.param("wfd_video_formats").unwrap_or("none");
    let (video, chosen) = choose_video(offered, profile)?;
    tracing::info!(
        offered,
        width = chosen.width,
        height = chosen.height,
        "Miracast video format chosen"
    );
    let ports = caps
        .param("wfd_client_rtp_ports")
        .ok_or_else(|| err("TV did not report an RTP port"))?;
    let port = ports
        .split_whitespace()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .filter(|p| *p != 0)
        .ok_or_else(|| err(format!("unusable RTP port from TV: {ports}")))?;

    let mut body = format!("wfd_video_formats: {video}\r\n");
    match select_audio_codec(caps.param("wfd_audio_codecs").unwrap_or("none")) {
        Some(audio) => body.push_str(&format!("wfd_audio_codecs: {audio}\r\n")),
        None => tracing::warn!("TV does not offer AAC audio; casting video only"),
    }
    body.push_str(&format!(
        "wfd_presentation_URL: rtsp://{local_ip}/wfd1.0/streamid=0 none\r\nwfd_client_rtp_ports: {ports}\r\n"
    ));
    Ok((body, port, chosen))
}

fn choose_video(offered: &str, wanted: &StreamProfile) -> Result<(String, StreamProfile)> {
    if let Ok(format) = select_video_format(offered, wanted) {
        return Ok((format, wanted.clone()));
    }
    let fallback = StreamProfile {
        include_audio: wanted.include_audio,
        ..fallback_profile()
    };
    Ok((select_video_format(offered, &fallback)?, fallback))
}

fn transport_client_port(transport: &str) -> Option<u16> {
    transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("client_port="))?
        .split('-')
        .next()?
        .parse()
        .ok()
        .filter(|p| *p != 0)
}

impl PlayingSink {
    /// The profile agreed with the TV.
    pub fn profile(&self) -> &StreamProfile {
        &self.profile
    }

    /// Streams until `stop` fires, the TV ends the session or `link_lost` completes, then reports
    /// `Ended`.
    pub async fn stream(
        mut self,
        feed: MediaFeed,
        mut stop: oneshot::Receiver<()>,
        events: mpsc::UnboundedSender<SessionEvent>,
        link_lost: impl Future<Output = ()>,
    ) {
        tokio::pin!(link_lost);
        let mut media = (feed.subscribe)();
        (feed.request_keyframe)();
        let _ = events.send(SessionEvent::Playing);

        let mut packetizer = RtpPacketizer::new();
        let mut keepalive =
            tokio::time::interval_at(Instant::now() + KEEPALIVE_INTERVAL, KEEPALIVE_INTERVAL);
        let mut last_heard = Instant::now();
        let failure = loop {
            tokio::select! {
                _ = &mut stop => {
                    let _ = self.teardown().await;
                    break None;
                }
                // Such as after the computer slept. UDP sends and the idle control channel would
                // not notice for a minute or more.
                () = &mut link_lost => break Some("the Wi-Fi Direct link to the TV was lost".into()),
                chunk = media.recv() => match chunk {
                    Ok(chunk) => {
                        for payload in chunk.chunks(RTP_PAYLOAD_BYTES) {
                            // Transient UDP errors only cost a packet; the control channel
                            // decides whether the TV is gone.
                            if let Err(e) = self.rtp.send(packetizer.packet(payload)).await {
                                tracing::debug!(error = %e, "RTP send failed");
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(chunks = n, "Miracast sender fell behind");
                        (feed.request_keyframe)();
                    }
                    Err(broadcast::error::RecvError::Closed) => break None,
                },
                msg = self.channel.read() => match msg {
                    Ok(msg) => {
                        last_heard = Instant::now();
                        if msg.status().is_some() {
                            continue;
                        }
                        if msg.body.contains("wfd_idr_request") {
                            (feed.request_keyframe)();
                        }
                        if let Err(e) = self.channel.reply_ok(&msg, &[]).await {
                            break Some(e.to_string());
                        }
                        if msg.method() == "TEARDOWN" {
                            tracing::info!("TV ended the Miracast session");
                            break None;
                        }
                    }
                    Err(e) => break Some(e.to_string()),
                },
                _ = keepalive.tick() => {
                    if last_heard.elapsed() > SINK_SILENCE_LIMIT {
                        break Some("TV stopped responding".into());
                    }
                    let request = format!("GET_PARAMETER {WFD_URI}");
                    let headers = [("Session", self.session.as_str())];
                    if let Err(e) = self.channel.request(&request, &headers, "").await {
                        break Some(e.to_string());
                    }
                }
            }
        };
        if let Some(message) = failure {
            let _ = events.send(SessionEvent::Error(message));
        }
        let _ = events.send(SessionEvent::Ended);
    }

    async fn teardown(&mut self) -> Result<()> {
        self.channel
            .request(
                &format!("SET_PARAMETER {WFD_URI}"),
                &[],
                "wfd_trigger_method: TEARDOWN\r\n",
            )
            .await?;
        let _ = timeout(Duration::from_secs(1), async {
            loop {
                let msg = self.channel.read().await?;
                if msg.method() == "TEARDOWN" {
                    return self.channel.reply_ok(&msg, &[]).await;
                }
            }
        })
        .await;
        Ok(())
    }
}

struct RtpPacketizer {
    buf: Vec<u8>,
    sequence: u16,
    ssrc: u32,
    started: Instant,
}

impl RtpPacketizer {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(12 + RTP_PAYLOAD_BYTES),
            sequence: rand::random(),
            ssrc: rand::random(),
            started: Instant::now(),
        }
    }

    fn packet(&mut self, payload: &[u8]) -> &[u8] {
        // 90 kHz clock; RTP timestamps wrap by design.
        let timestamp = (self.started.elapsed().as_micros() * 9 / 100) as u32;
        self.buf.clear();
        self.buf.extend_from_slice(&[0x80, RTP_PAYLOAD_TYPE_MP2T]);
        self.buf.extend_from_slice(&self.sequence.to_be_bytes());
        self.buf.extend_from_slice(&timestamp.to_be_bytes());
        self.buf.extend_from_slice(&self.ssrc.to_be_bytes());
        self.buf.extend_from_slice(payload);
        self.sequence = self.sequence.wrapping_add(1);
        &self.buf
    }
}
