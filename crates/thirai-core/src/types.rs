use std::fmt;
use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Stable identifier for a discovered or manually registered receiver device.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub String);

impl DeviceId {
    pub fn new(backend: BackendKind, unique: impl AsRef<str>) -> Self {
        Self(format!("{}:{}", backend.as_str(), unique.as_ref()))
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Supported receiver backend families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    Web,
    Dlna,
    Cast,
    Miracast,
}

impl BackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Dlna => "dlna",
            Self::Cast => "cast",
            Self::Miracast => "miracast",
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BackendKind {
    type Err = crate::CastError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "web" => Ok(Self::Web),
            "dlna" | "upnp" => Ok(Self::Dlna),
            "cast" | "chromecast" => Ok(Self::Cast),
            "miracast" | "wfd" => Ok(Self::Miracast),
            other => Err(crate::CastError::InvalidInput(format!(
                "unknown backend: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Hevc,
    Vp8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioCodec {
    Aac,
    Mp3,
    Lpcm,
    Opus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LatencyClass {
    Low,
    Medium,
    High,
}

/// Capabilities advertised by a receiver device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub video_codecs: Vec<VideoCodec>,
    pub audio_codecs: Vec<AudioCodec>,
    pub max_resolution: (u32, u32),
    pub max_fps: u32,
    pub latency: LatencyClass,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            video_codecs: vec![VideoCodec::H264],
            audio_codecs: vec![AudioCodec::Aac],
            max_resolution: (1920, 1080),
            max_fps: 60,
            latency: LatencyClass::Medium,
        }
    }
}

/// Discovered or manually added receiver device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: DeviceId,
    pub name: String,
    pub backend: BackendKind,
    pub addr: IpAddr,
    pub caps: Capabilities,
    pub meta: serde_json::Value,
    #[serde(default)]
    pub manual: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum H264Profile {
    Baseline,
    Main,
    High,
}

impl H264Profile {
    pub const fn gst_profile(self) -> &'static str {
        match self {
            Self::Baseline => "constrained-baseline",
            Self::Main => "main",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AudioProfile {
    pub codec: AudioCodec,
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
    pub channels: u8,
}

impl Default for AudioProfile {
    fn default() -> Self {
        Self {
            codec: AudioCodec::Aac,
            bitrate_kbps: 160,
            sample_rate: 48_000,
            channels: 2,
        }
    }
}

/// Named quality/latency presets matching §7.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfilePreset {
    Compat,
    Standard,
    Smooth,
    LowLat,
    Uhd,
}

impl std::str::FromStr for ProfilePreset {
    type Err = crate::CastError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "compat" => Ok(Self::Compat),
            "standard" | "default" => Ok(Self::Standard),
            "smooth" => Ok(Self::Smooth),
            "lowlat" | "low-latency" | "low_latency" => Ok(Self::LowLat),
            "uhd" | "4k" => Ok(Self::Uhd),
            other => Err(crate::CastError::InvalidInput(format!(
                "unknown profile preset: {other}"
            ))),
        }
    }
}

/// Negotiated encoding profile for a stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StreamProfile {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bitrate_kbps: u32,
    pub h264_profile: H264Profile,
    pub gop_ms: u32,
    pub low_latency: bool,
    pub audio: AudioProfile,
    pub include_audio: bool,
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self::from_preset(ProfilePreset::Standard)
    }
}

impl StreamProfile {
    pub fn from_preset(preset: ProfilePreset) -> Self {
        match preset {
            ProfilePreset::Compat => Self {
                width: 1280,
                height: 720,
                fps: 30,
                video_bitrate_kbps: 4000,
                h264_profile: H264Profile::Main,
                gop_ms: 1000,
                low_latency: false,
                audio: AudioProfile::default(),
                include_audio: true,
            },
            ProfilePreset::Standard => Self {
                width: 1920,
                height: 1080,
                fps: 30,
                video_bitrate_kbps: 8000,
                h264_profile: H264Profile::High,
                gop_ms: 1000,
                low_latency: false,
                audio: AudioProfile::default(),
                include_audio: true,
            },
            ProfilePreset::Smooth => Self {
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_kbps: 12000,
                h264_profile: H264Profile::High,
                gop_ms: 1000,
                low_latency: false,
                audio: AudioProfile::default(),
                include_audio: true,
            },
            ProfilePreset::LowLat => Self {
                width: 1920,
                height: 1080,
                fps: 30,
                video_bitrate_kbps: 8000,
                h264_profile: H264Profile::Baseline,
                gop_ms: 500,
                low_latency: true,
                audio: AudioProfile::default(),
                include_audio: true,
            },
            ProfilePreset::Uhd => Self {
                width: 3840,
                height: 2160,
                fps: 30,
                video_bitrate_kbps: 25000,
                h264_profile: H264Profile::High,
                gop_ms: 1000,
                low_latency: false,
                audio: AudioProfile::default(),
                include_audio: true,
            },
        }
    }

    /// Intersects `self` with receiver `caps` so resolution and fps never exceed what the receiver handles.
    pub fn clamp_to(&self, caps: &Capabilities) -> Self {
        let mut out = self.clone();
        out.width = out.width.min(caps.max_resolution.0.max(640));
        out.height = out.height.min(caps.max_resolution.1.max(360));
        out.fps = out.fps.min(caps.max_fps.max(15));
        if !caps.audio_codecs.contains(&out.audio.codec)
            && let Some(&fallback) = caps.audio_codecs.first()
        {
            out.audio.codec = fallback;
        }
        out
    }

    pub fn keyframe_interval(&self) -> u32 {
        ((self.fps as u64 * self.gop_ms as u64) / 1000).max(1) as u32
    }
}

/// What desktop source to capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SourceKind {
    Monitor {
        index: Option<u32>,
    },
    Window,
    /// A screen or window that the user picks in the desktop's own dialog, every time.
    ///
    /// Nothing is remembered and nothing already running is reused, so the dialog also confirms
    /// that sharing should start at all.
    Picker,
    Region {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    Test,
}

impl Default for SourceKind {
    fn default() -> Self {
        Self::Monitor { index: None }
    }
}

/// Handle passed to a backend `start` call describing the HTTP/media endpoints exposed for that session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamSource {
    pub session_id: String,
    pub token: String,
    pub local_addr: IpAddr,
    pub http_port: u16,
    /// Full HLS playlist URL reachable by the receiver (e.g. `http://192.168.1.20:8080/s/<token>/live.m3u8`).
    pub hls_url: String,
    /// Full raw MPEG-TS live URL reachable by DLNA renderers (e.g. `http://192.168.1.20:8080/s/<token>/live.ts`).
    pub ts_url: String,
    /// Web receiver page URL if applicable.
    pub web_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DiscoveryEvent {
    DeviceUp {
        device: Device,
        ttl: Option<Duration>,
    },
    DeviceDown {
        id: DeviceId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    RequestingCapture,
    Starting,
    Streaming,
    Reconnecting,
    Stopping,
    Failed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionStats {
    pub capture_fps: f32,
    pub encode_fps: f32,
    pub dropped_frames: u64,
    pub bitrate_kbps: u32,
    pub active_clients: u32,
    pub bytes_sent: u64,
    pub estimated_latency_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SessionEvent {
    StateChanged(SessionState),
    Buffering,
    Playing,
    Stats(SessionStats),
    Error(String),
    Ended,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub device_id: DeviceId,
    pub device_name: String,
    pub backend: BackendKind,
    pub state: SessionState,
    pub profile: StreamProfile,
    pub source: SourceKind,
    pub stream_url: String,
    pub stats: SessionStats,
    pub started_at_unix: u64,
    pub pin: Option<String>,
    pub pin_confirmed: bool,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
    pub hint: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_clamp_respects_receiver_caps() {
        let uhd = StreamProfile::from_preset(ProfilePreset::Uhd);
        let caps = Capabilities {
            max_resolution: (1280, 720),
            max_fps: 30,
            ..Default::default()
        };
        let clamped = uhd.clamp_to(&caps);
        assert_eq!(clamped.width, 1280);
        assert_eq!(clamped.height, 720);
        assert_eq!(clamped.fps, 30);
    }

    #[test]
    fn backend_kind_roundtrip() {
        for kind in [
            BackendKind::Web,
            BackendKind::Dlna,
            BackendKind::Cast,
            BackendKind::Miracast,
        ] {
            let parsed: BackendKind = kind.as_str().parse().expect("parse");
            assert_eq!(parsed, kind);
        }
    }
}
