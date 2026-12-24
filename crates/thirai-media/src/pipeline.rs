use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use thirai_capture::{AudioCaptureSource, CaptureSession, VideoCaptureSource};
use thirai_core::{AudioCodec, CastError, Config, Result, SessionStats, StreamProfile};
use tokio::sync::watch;

use crate::probe::probe_encoders;
use crate::ts_hub::TsHub;

/// PIDs 0x1011 and 0x1100: required by Miracast, accepted by every other receiver.
const TS_VIDEO_PAD: &str = "sink_4113";
const TS_AUDIO_PAD: &str = "sink_4352";

pub struct MediaPipeline {
    pipeline: gst::Pipeline,
    encoder: gst::Element,
    size_filter: gst::Element,
    hls_dir: PathBuf,
    ts_hub: TsHub,
    frames_encoded: Arc<AtomicU64>,
    stopped: Arc<AtomicBool>,
    _capture: CaptureSession,
    error_rx: watch::Receiver<Option<String>>,
}

/// Thread-safe handle to interact with a running `MediaPipeline`.
#[derive(Clone)]
pub struct PipelineHandle {
    ts_hub: TsHub,
    hls_dir: PathBuf,
    frames_encoded: Arc<AtomicU64>,
    /// Shared by every clone, since it can change while streaming.
    profile: Arc<RwLock<StreamProfile>>,
    encoder: gst::Element,
    size_filter: gst::Element,
}

impl PipelineHandle {
    pub fn ts_hub(&self) -> &TsHub {
        &self.ts_hub
    }

    pub fn hls_dir(&self) -> &Path {
        &self.hls_dir
    }

    /// Asks the encoder for an immediate keyframe (new viewer, or packet loss at the receiver).
    pub fn request_keyframe(&self) {
        let event = gst_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        if let Some(pad) = self.encoder.static_pad("src") {
            pad.send_event(event);
        }
    }

    /// Changes the size, frame rate and bitrate of the running stream, without capturing anew.
    pub fn set_profile(&self, profile: &StreamProfile) {
        self.size_filter
            .set_property("caps", raw_video_caps(profile));
        set_bitrate(&self.encoder, profile.video_bitrate_kbps);
        *self.profile.write().expect("profile lock poisoned") = profile.clone();
    }

    pub fn stats(&self) -> SessionStats {
        let profile = self.profile.read().expect("profile lock poisoned");
        SessionStats {
            capture_fps: profile.fps as f32,
            encode_fps: profile.fps as f32,
            dropped_frames: 0,
            bitrate_kbps: profile.video_bitrate_kbps,
            active_clients: self.ts_hub.subscriber_count() as u32,
            bytes_sent: self.frames_encoded.load(Ordering::Relaxed),
            estimated_latency_ms: if profile.low_latency { 250 } else { 3500 },
        }
    }
}

impl MediaPipeline {
    /// Builds and starts a GStreamer encoding/muxing pipeline for `capture` and `profile`.
    pub fn start(
        capture: CaptureSession,
        profile: &StreamProfile,
        hls_dir: PathBuf,
        config: &Config,
    ) -> Result<Self> {
        gst::init().map_err(|e| CastError::Media(format!("gstreamer init failed: {e}")))?;

        let encoders = probe_encoders(&config.encoder.prefer, config.encoder.force_software);
        let chosen_enc = encoders
            .first()
            .ok_or_else(|| {
                CastError::Media(
                    "no working H.264 encoder found (install x264 / VA-API / OpenH264 plugins)"
                        .into(),
                )
            })?
            .factory_name
            .clone();

        fs::create_dir_all(&hls_dir)?;

        let pipeline = gst::Pipeline::with_name("thirai-pipeline");

        // Video source
        let vsrc = build_video_source(&capture.video)?;
        let vconv = make_elem("videoconvert", "vconv")?;
        let vscale = make_elem("videoscale", "vscale")?;
        let vrate = make_elem("videorate", "vrate")?;
        let vcaps_filter = make_elem("capsfilter", "vcaps")?;
        vcaps_filter.set_property("caps", raw_video_caps(profile));

        let encoder = build_h264_encoder(&chosen_enc, profile)?;
        let h264parse = make_elem("h264parse", "vparse")?;
        h264parse.set_property("config-interval", -1i32);

        let h264_caps_filter = make_elem("capsfilter", "h264caps")?;
        let h264_caps = gst::Caps::builder("video/x-h264")
            .field("profile", profile.h264_profile.gst_profile())
            .build();
        h264_caps_filter.set_property("caps", &h264_caps);

        let vtee = make_elem("tee", "vtee")?;

        add_elements(
            &pipeline,
            &[
                &vsrc,
                &vconv,
                &vscale,
                &vrate,
                &vcaps_filter,
                &encoder,
                &h264_caps_filter,
                &h264parse,
                &vtee,
            ],
        )?;

        gst::Element::link_many([
            &vsrc,
            &vconv,
            &vscale,
            &vrate,
            &vcaps_filter,
            &encoder,
            &h264_caps_filter,
            &h264parse,
            &vtee,
        ])
        .map_err(|e| CastError::Media(format!("failed to link video chain: {e}")))?;

        // Branch 1: HLS sink (`hlssink2`)
        let vqueue_hls = make_elem("queue", "vq_hls")?;
        let hlssink = make_elem("hlssink2", "hlssink")?;
        hlssink.set_property("target-duration", 1u32);
        hlssink.set_property("playlist-length", 4u32);
        hlssink.set_property("max-files", 8u32);
        let seg_pattern = hls_dir.join("seg_%05d.ts");
        let playlist_loc = hls_dir.join("live.m3u8");
        hlssink.set_property("location", seg_pattern.to_string_lossy().as_ref());
        hlssink.set_property("playlist-location", playlist_loc.to_string_lossy().as_ref());

        add_elements(&pipeline, &[&vqueue_hls, &hlssink])?;
        link_tee_branch(&vtee, &vqueue_hls)?;
        link_to_pad(&vqueue_hls, &hlssink, "video")?;

        // Branch 2: Raw MPEG-TS muxer -> appsink -> TsHub
        let vqueue_ts = make_elem("queue", "vq_ts")?;
        let tsmux = make_elem("mpegtsmux", "tsmux")?;
        tsmux.set_property("alignment", 7i32);
        let appsink_elem = make_elem("appsink", "ts_appsink")?;
        let appsink = appsink_elem
            .clone()
            .downcast::<gst_app::AppSink>()
            .map_err(|_| CastError::Media("appsink downcast failed".into()))?;
        appsink.set_property("sync", false);
        appsink.set_property("emit-signals", false);

        add_elements(&pipeline, &[&vqueue_ts, &tsmux, &appsink_elem])?;
        link_tee_branch(&vtee, &vqueue_ts)?;
        link_to_pad(&vqueue_ts, &tsmux, TS_VIDEO_PAD)?;
        tsmux
            .link(&appsink_elem)
            .map_err(|e| CastError::Media(format!("failed to link mpegtsmux to appsink: {e}")))?;

        let ts_hub = TsHub::default();
        let frames_encoded = Arc::new(AtomicU64::new(0));
        {
            let hub = ts_hub.clone();
            let counter = Arc::clone(&frames_encoded);
            appsink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if let Some(buf) = sample.buffer()
                            && let Ok(map) = buf.map_readable()
                        {
                            counter.fetch_add(map.len() as u64, Ordering::Relaxed);
                            hub.push_chunk(map.as_slice());
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }

        // Optional audio chain feeding both `hlssink2` and `mpegtsmux`
        if !matches!(capture.audio, AudioCaptureSource::None) {
            attach_audio_chain(&pipeline, &capture.audio, profile, &hlssink, &tsmux)?;
        }

        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(CastError::Media(format!(
                "failed to set pipeline Playing: {e}"
            )));
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let (error_tx, error_rx) = watch::channel(None);
        if let Some(bus) = pipeline.bus() {
            let stop_flag = Arc::clone(&stopped);
            std::thread::Builder::new()
                .name("thirai-gst-bus".into())
                .spawn(move || {
                    while !stop_flag.load(Ordering::Relaxed) {
                        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(250)) {
                            match msg.view() {
                                gst::MessageView::Error(err) => {
                                    let _ = error_tx.send(Some(format!(
                                        "{} ({:?})",
                                        err.error(),
                                        err.debug()
                                    )));
                                    break;
                                }
                                gst::MessageView::Eos(_) => {
                                    let _ = error_tx.send(Some("end of stream".into()));
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                })
                .ok();
        }

        tracing::info!(
            encoder = %chosen_enc,
            width = profile.width,
            height = profile.height,
            fps = profile.fps,
            "media pipeline started"
        );

        Ok(Self {
            pipeline,
            encoder,
            size_filter: vcaps_filter,
            hls_dir,
            ts_hub,
            frames_encoded,
            stopped,
            _capture: capture,
            error_rx,
        })
    }

    pub fn handle(&self, profile: StreamProfile) -> PipelineHandle {
        PipelineHandle {
            ts_hub: self.ts_hub.clone(),
            hls_dir: self.hls_dir.clone(),
            frames_encoded: Arc::clone(&self.frames_encoded),
            profile: Arc::new(RwLock::new(profile)),
            encoder: self.encoder.clone(),
            size_filter: self.size_filter.clone(),
        }
    }

    pub fn error_receiver(&self) -> watch::Receiver<Option<String>> {
        self.error_rx.clone()
    }

    pub fn portal_closed_receiver(&self) -> watch::Receiver<bool> {
        self._capture.closed_rx.clone()
    }

    pub fn stop(self) {}
}

/// Also covers a pipeline dropped without `stop`, such as when the daemon's runtime shuts down:
/// GStreamer may crash if elements are freed while still running.
impl Drop for MediaPipeline {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
        let _ = fs::remove_dir_all(&self.hls_dir);
    }
}

fn attach_audio_chain(
    pipeline: &gst::Pipeline,
    audio: &AudioCaptureSource,
    profile: &StreamProfile,
    hlssink: &gst::Element,
    tsmux: &gst::Element,
) -> Result<()> {
    let asrc = build_audio_source(audio)?;
    let aconv = make_elem("audioconvert", "aconv")?;
    let aresample = make_elem("audioresample", "aresample")?;
    let acaps_filter = make_elem("capsfilter", "acaps")?;
    let acaps = gst::Caps::builder("audio/x-raw")
        .field("rate", profile.audio.sample_rate as i32)
        .field("channels", profile.audio.channels as i32)
        .build();
    acaps_filter.set_property("caps", &acaps);

    let (aenc, aparse) = build_audio_encoder(profile.audio.codec, profile.audio.bitrate_kbps)?;
    let atee = make_elem("tee", "atee")?;
    let aq_hls = make_elem("queue", "aq_hls")?;
    let aq_ts = make_elem("queue", "aq_ts")?;

    add_elements(
        pipeline,
        &[
            &asrc,
            &aconv,
            &aresample,
            &acaps_filter,
            &aenc,
            &aparse,
            &atee,
            &aq_hls,
            &aq_ts,
        ],
    )?;

    gst::Element::link_many([
        &asrc,
        &aconv,
        &aresample,
        &acaps_filter,
        &aenc,
        &aparse,
        &atee,
    ])
    .map_err(|e| CastError::Media(format!("failed to link audio chain: {e}")))?;

    link_tee_branch(&atee, &aq_hls)?;
    link_to_pad(&aq_hls, hlssink, "audio")?;

    link_tee_branch(&atee, &aq_ts)?;
    link_to_pad(&aq_ts, tsmux, TS_AUDIO_PAD)?;

    Ok(())
}

fn build_video_source(video: &VideoCaptureSource) -> Result<gst::Element> {
    match video {
        VideoCaptureSource::PipeWire { fd, node_id } => {
            let src = make_elem("pipewiresrc", "vsrc")?;
            src.set_property("fd", fd.as_raw_fd());
            src.set_property("path", node_id.to_string());
            src.set_property("do-timestamp", true);
            src.set_property("keepalive-time", 1000i32);
            Ok(src)
        }
        VideoCaptureSource::X11 {
            startx,
            starty,
            endx,
            endy,
            show_pointer,
        } => {
            let src = make_elem("ximagesrc", "vsrc")?;
            src.set_property("use-damage", false);
            src.set_property("show-pointer", *show_pointer);
            if let Some(sx) = startx {
                src.set_property("startx", *sx);
            }
            if let Some(sy) = starty {
                src.set_property("starty", *sy);
            }
            if let Some(ex) = endx {
                src.set_property("endx", *ex);
            }
            if let Some(ey) = endy {
                src.set_property("endy", *ey);
            }
            Ok(src)
        }
        VideoCaptureSource::Test => {
            let src = make_elem("videotestsrc", "vsrc")?;
            src.set_property("is-live", true);
            Ok(src)
        }
    }
}

fn build_audio_source(audio: &AudioCaptureSource) -> Result<gst::Element> {
    match audio {
        AudioCaptureSource::PulseMonitor { device } => {
            let src = make_elem("pulsesrc", "asrc")?;
            src.set_property("device", device.as_str());
            src.set_property("do-timestamp", true);
            Ok(src)
        }
        AudioCaptureSource::Test => {
            let src = make_elem("audiotestsrc", "asrc")?;
            src.set_property("is-live", true);
            src.set_property_from_str("wave", "silence");
            Ok(src)
        }
        AudioCaptureSource::None => Err(CastError::Media("no audio source".into())),
    }
}

fn raw_video_caps(profile: &StreamProfile) -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("format", "NV12")
        .field("width", profile.width as i32)
        .field("height", profile.height as i32)
        .field("framerate", gst::Fraction::new(profile.fps as i32, 1))
        .field("colorimetry", "bt709")
        .build()
}

/// Encoders whose bitrate the pipeline does not manage are left alone.
fn set_bitrate(encoder: &gst::Element, kbps: u32) {
    let factory = encoder.factory().map(|f| f.name());
    match factory.as_deref() {
        Some("openh264enc") => encoder.set_property("bitrate", kbps * 1000),
        Some("x264enc" | "vah264enc" | "nvh264enc" | "qsvh264enc") => {
            encoder.set_property("bitrate", kbps);
        }
        _ => {}
    }
}

fn build_h264_encoder(factory: &str, profile: &StreamProfile) -> Result<gst::Element> {
    let enc = make_elem(factory, "venc")?;
    set_bitrate(&enc, profile.video_bitrate_kbps);
    let key_int = profile.keyframe_interval();
    match factory {
        "x264enc" => {
            enc.set_property_from_str("tune", "zerolatency");
            enc.set_property_from_str("speed-preset", "veryfast");
            enc.set_property("key-int-max", key_int);
            enc.set_property("bframes", 0u32);
        }
        "vah264enc" | "nvh264enc" | "qsvh264enc" => {
            if enc.find_property("bframes").is_some() && profile.low_latency {
                enc.set_property("bframes", 0u32);
            }
            if enc.find_property("key-int-max").is_some() {
                enc.set_property("key-int-max", key_int);
            }
        }
        _ => {}
    }
    Ok(enc)
}

fn build_audio_encoder(
    codec: AudioCodec,
    bitrate_kbps: u32,
) -> Result<(gst::Element, gst::Element)> {
    match codec {
        AudioCodec::Aac | AudioCodec::Lpcm | AudioCodec::Mp3 => {
            let enc = if gst::ElementFactory::find("fdkaacenc").is_some() {
                let e = make_elem("fdkaacenc", "aenc")?;
                e.set_property("bitrate", (bitrate_kbps * 1000) as i32);
                e
            } else {
                let e = make_elem("avenc_aac", "aenc")?;
                e.set_property("bitrate", (bitrate_kbps * 1000) as i32);
                e
            };
            let parse = make_elem("aacparse", "aparse")?;
            Ok((enc, parse))
        }
        AudioCodec::Opus => {
            let enc = make_elem("opusenc", "aenc")?;
            enc.set_property("bitrate", (bitrate_kbps * 1000) as i32);
            let parse = make_elem("opusparse", "aparse")?;
            Ok((enc, parse))
        }
    }
}

fn make_elem(factory: &str, name: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .map_err(|e| CastError::Media(format!("missing GStreamer element `{factory}`: {e}")))
}

fn link_tee_branch(tee: &gst::Element, queue: &gst::Element) -> Result<()> {
    let tee_pad = tee
        .request_pad_simple("src_%u")
        .ok_or_else(|| CastError::Media("failed to request tee src pad".into()))?;
    let q_pad = queue
        .static_pad("sink")
        .ok_or_else(|| CastError::Media("queue missing sink pad".into()))?;
    tee_pad
        .link(&q_pad)
        .map_err(|e| CastError::Media(format!("failed to link tee pad: {e}")))?;
    Ok(())
}

fn link_to_pad(src: &gst::Element, sink: &gst::Element, sink_pad_name: &str) -> Result<()> {
    let src_pad = src
        .static_pad("src")
        .ok_or_else(|| CastError::Media("element missing src pad".into()))?;
    let sink_pad = sink
        .request_pad_simple(sink_pad_name)
        .ok_or_else(|| CastError::Media(format!("failed to request `{sink_pad_name}` pad")))?;
    src_pad
        .link(&sink_pad)
        .map_err(|e| CastError::Media(format!("failed to link to `{sink_pad_name}`: {e}")))?;
    Ok(())
}

fn add_elements(pipeline: &gst::Pipeline, elems: &[&gst::Element]) -> Result<()> {
    pipeline
        .add_many(elems)
        .map_err(|e| CastError::Media(format!("failed to add elements to pipeline: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thirai_core::{ProfilePreset, SourceKind};

    #[tokio::test]
    async fn synthetic_pipeline_produces_ts_and_hls() {
        let paths = thirai_core::AppPaths::discover();
        let cfg = Config::default();
        let capture = thirai_capture::acquire_capture(&SourceKind::Test, true, &cfg, &paths)
            .await
            .unwrap();

        let hls_dir =
            std::env::temp_dir().join(format!("thirai-media-test-{}", uuid::Uuid::new_v4()));
        let mut profile = StreamProfile::from_preset(ProfilePreset::Compat);
        profile.width = 320;
        profile.height = 240;
        profile.fps = 15;
        profile.gop_ms = 500;

        let pipeline = MediaPipeline::start(capture, &profile, hls_dir.clone(), &cfg).unwrap();
        let handle = pipeline.handle(profile);

        // Wait up to 5 seconds for encoded MPEG-TS bytes & HLS playlist
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let stats = handle.stats();
            if stats.bytes_sent > 0 && hls_dir.join("live.m3u8").exists() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for synthetic GStreamer output (bytes_sent={})",
                stats.bytes_sent
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        let sub = handle.ts_hub().subscribe();
        assert!(!sub.initial_gop.is_empty());
        assert_eq!(sub.initial_gop[0], 0x47);
        let playlist = std::fs::read_to_string(hls_dir.join("live.m3u8")).unwrap();
        assert!(playlist.contains("#EXTM3U"));

        pipeline.stop();
        let _ = std::fs::remove_dir_all(&hls_dir);
    }

    #[tokio::test]
    async fn changes_size_while_running() {
        let paths = thirai_core::AppPaths::discover();
        let cfg = Config::default();
        let capture = thirai_capture::acquire_capture(&SourceKind::Test, false, &cfg, &paths)
            .await
            .unwrap();
        let hls_dir =
            std::env::temp_dir().join(format!("thirai-media-test-{}", uuid::Uuid::new_v4()));
        let large = StreamProfile {
            width: 1920,
            height: 1080,
            h264_profile: thirai_core::H264Profile::Baseline,
            ..StreamProfile::from_preset(ProfilePreset::Compat)
        };
        let small = StreamProfile {
            width: 1280,
            height: 720,
            video_bitrate_kbps: 2000,
            ..large.clone()
        };

        let pipeline = MediaPipeline::start(capture, &large, hls_dir, &cfg).unwrap();
        let handle = pipeline.handle(large.clone());
        let encoded_size = || {
            let caps = pipeline.encoder.static_pad("src")?.current_caps()?;
            let s = caps.structure(0)?;
            Some((s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?))
        };
        let wait_for = async |size: (i32, i32)| {
            for _ in 0..100 {
                if encoded_size() == Some(size) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("encoder stayed at {:?}, not {size:?}", encoded_size());
        };
        wait_for((1920, 1080)).await;
        handle.set_profile(&small);
        wait_for((1280, 720)).await;

        // The stream has to keep flowing after the change.
        let mut rx = handle.ts_hub().subscribe().rx;
        for _ in 0..5 {
            tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("stream stalled")
                .unwrap();
        }
        assert_eq!(*pipeline.error_receiver().borrow(), None);
        assert_eq!(handle.stats().bitrate_kbps, 2000);
    }
}
