use std::sync::OnceLock;

use gstreamer as gst;
use gstreamer::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderInfo {
    pub factory_name: String,
    pub is_hardware: bool,
}

static PROBED_ENCODERS: OnceLock<Vec<EncoderInfo>> = OnceLock::new();

pub const DEFAULT_ENCODER_ORDER: &[&str] = &[
    "nvh264enc",
    "vah264enc",
    "qsvh264enc",
    "v4l2h264enc",
    "x264enc",
    "openh264enc",
];

/// Probes available H.264 encoders by validating each with a short test pipeline.
pub fn probe_encoders(prefer: &[String], force_software: bool) -> Vec<EncoderInfo> {
    let all = PROBED_ENCODERS.get_or_init(run_probe_all);
    let mut result = Vec::new();
    let order: Vec<&str> = if prefer.is_empty() {
        DEFAULT_ENCODER_ORDER.to_vec()
    } else {
        prefer.iter().map(String::as_str).collect()
    };

    for name in order {
        if let Some(info) = all.iter().find(|e| e.factory_name == name) {
            if force_software && info.is_hardware {
                continue;
            }
            result.push(info.clone());
        }
    }
    for info in all {
        if force_software && info.is_hardware {
            continue;
        }
        if !result.iter().any(|r| r.factory_name == info.factory_name) {
            result.push(info.clone());
        }
    }
    result
}

fn run_probe_all() -> Vec<EncoderInfo> {
    if gst::init().is_err() {
        return Vec::new();
    }
    let mut available = Vec::new();
    for &name in DEFAULT_ENCODER_ORDER {
        if gst::ElementFactory::find(name).is_none() {
            continue;
        }
        if validate_encoder(name) {
            available.push(EncoderInfo {
                factory_name: name.to_string(),
                is_hardware: !matches!(name, "x264enc" | "openh264enc"),
            });
        } else {
            tracing::debug!(
                encoder = name,
                "encoder factory present but failed validation test"
            );
        }
    }
    available
}

fn validate_encoder(name: &str) -> bool {
    let launch_str = format!(
        "videotestsrc num-buffers=5 ! videoconvert ! video/x-raw,format=NV12,width=320,height=240,framerate=15/1 ! {name} ! fakesink"
    );
    let Ok(elem) = gst::parse::launch(&launch_str) else {
        return false;
    };
    let Ok(pipeline) = elem.downcast::<gst::Pipeline>() else {
        return false;
    };
    if pipeline.set_state(gst::State::Playing).is_err() {
        let _ = pipeline.set_state(gst::State::Null);
        return false;
    }
    let bus = match pipeline.bus() {
        Some(b) => b,
        None => {
            let _ = pipeline.set_state(gst::State::Null);
            return false;
        }
    };
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(3),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    let _ = pipeline.set_state(gst::State::Null);
    matches!(msg.map(|m| m.type_()), Some(gst::MessageType::Eos))
}
