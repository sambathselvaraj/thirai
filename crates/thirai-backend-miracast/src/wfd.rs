//! Wi-Fi Display information elements and `wfd_*` parameter negotiation.

use thirai_core::{CastError, H264Profile, Result, StreamProfile};

/// Default WFD session management (RTSP) port. The source listens; the sink connects.
pub const WFD_RTSP_PORT: u16 = 7236;

/// WFD Device Information subelement advertising this host as an available source.
pub fn source_ie(rtsp_port: u16) -> Vec<u8> {
    let port = rtsp_port.to_be_bytes();
    // id 0, length 6, device info 0x0010 (source, session available), port, 200 Mbps
    vec![0x00, 0x00, 0x06, 0x00, 0x10, port[0], port[1], 0x00, 0xc8]
}

/// Whether a peer's WFD subelements describe a device that can display a stream.
pub fn is_sink(ies: &[u8]) -> bool {
    let mut rest = ies;
    while let [id, hi, lo, tail @ ..] = rest {
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        if tail.len() < len {
            return false;
        }
        if *id == 0 && len >= 2 {
            // 0 = source, 1 = primary sink, 2 = secondary sink, 3 = dual role
            return tail[1] & 0x03 != 0;
        }
        rest = &tail[len..];
    }
    false
}

fn cea_mode_bit(p: &StreamProfile) -> Option<(u32, u8)> {
    // (CEA resolution bit, minimum H.264 level bit)
    match (p.width, p.height, p.fps) {
        (640, 480, 60) => Some((1 << 0, 0x01)),
        (1280, 720, 30) => Some((1 << 5, 0x01)),
        (1280, 720, 60) => Some((1 << 6, 0x02)),
        (1920, 1080, 30) => Some((1 << 7, 0x04)),
        (1920, 1080, 60) => Some((1 << 8, 0x10)),
        _ => None,
    }
}

/// Builds the `wfd_video_formats` selection for `profile`, if the sink supports it.
pub fn select_video_format(sink: &str, profile: &StreamProfile) -> Result<String> {
    let unsupported = |why: &str| CastError::Backend {
        backend: "miracast".into(),
        message: format!(
            "TV cannot display {}x{}@{}: {why}",
            profile.width, profile.height, profile.fps
        ),
    };
    let (mode, level) =
        cea_mode_bit(profile).ok_or_else(|| unsupported("not a Miracast video mode"))?;
    let want: u8 = match profile.h264_profile {
        H264Profile::Baseline => 0x01,
        H264Profile::Main | H264Profile::High => {
            return Err(unsupported("only constrained baseline is supported"));
        }
    };

    // "native preferred profile level cea vesa hh ...[, profile level cea vesa hh ...]"
    let fields: Vec<&str> = sink.trim().splitn(3, ' ').collect();
    let [_, _, codecs] = fields[..] else {
        return Err(unsupported("no video formats offered"));
    };
    let supported = codecs.split(',').any(|codec| {
        let mut f = codec.split_whitespace();
        let prof = f.next().and_then(|v| u8::from_str_radix(v, 16).ok());
        let max_level = f.next().and_then(|v| u8::from_str_radix(v, 16).ok());
        let cea = f.next().and_then(|v| u32::from_str_radix(v, 16).ok());
        prof.is_some_and(|v| v & want != 0)
            && max_level.is_some_and(|v| v >= level)
            && cea.is_some_and(|v| v & mode != 0)
    });
    if !supported {
        return Err(unsupported("mode not offered by the TV"));
    }
    Ok(format!(
        "00 00 {want:02x} {level:02x} {mode:08x} 00000000 00000000 00 0000 0000 00 none none"
    ))
}

/// AAC-LC 48 kHz stereo when offered; `None` means the TV will play video only.
pub fn select_audio_codec(sink: &str) -> Option<&'static str> {
    sink.split(',').find_map(|c| {
        let mut f = c.split_whitespace();
        let is_aac = f.next() == Some("AAC");
        let modes = f.next().and_then(|v| u32::from_str_radix(v, 16).ok())?;
        (is_aac && modes & 1 != 0).then_some("AAC 00000001 00")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use thirai_core::ProfilePreset;

    const TV: &str = "40 00 02 04 0001DEFF 157C7FFF 00000FFF 00 0000 0000 11 none none, 01 04 0001DEFF 157C7FFF 00000FFF 00 0000 0000 11 none none";

    fn profile() -> StreamProfile {
        StreamProfile {
            h264_profile: H264Profile::Baseline,
            ..StreamProfile::from_preset(ProfilePreset::Compat)
        }
    }

    #[test]
    fn recognises_sinks_but_not_sources() {
        assert!(!is_sink(&source_ie(WFD_RTSP_PORT)));
        assert!(is_sink(&[0, 0, 6, 0x00, 0x11, 0x1c, 0x44, 0, 200]));
        // Another subelement first, then a dual-role device.
        assert!(is_sink(&[1, 0, 1, 9, 0, 0, 6, 0, 0x13, 0, 0, 0, 0]));
        assert!(!is_sink(&[]));
        assert!(!is_sink(&[0, 0, 6, 0]));
    }

    #[test]
    fn selects_offered_mode_and_rejects_missing_one() {
        assert_eq!(
            select_video_format(TV, &profile()).unwrap(),
            "00 00 01 01 00000020 00000000 00000000 00 0000 0000 00 none none"
        );
        let vga_only = "00 00 01 01 00000001 00000000 00000000 00 0000 0000 00 none none";
        assert!(select_video_format(vga_only, &profile()).is_err());
        assert!(select_video_format("none", &profile()).is_err());
    }

    #[test]
    fn full_hd_needs_a_high_enough_level() {
        let full_hd = StreamProfile {
            width: 1920,
            height: 1080,
            ..profile()
        };
        assert_eq!(
            select_video_format(TV, &full_hd).unwrap(),
            "00 00 01 04 00000080 00000000 00000000 00 0000 0000 00 none none"
        );
        let level_3_1 = "00 00 01 01 000001ff 00000000 00000000 00 0000 0000 00 none none";
        assert!(select_video_format(level_3_1, &full_hd).is_err());
        assert!(select_video_format(level_3_1, &profile()).is_ok());
    }

    #[test]
    fn selects_aac_only_when_offered() {
        let both = "LPCM 00000003 00, AAC 00000001 00";
        assert_eq!(select_audio_codec(both), Some("AAC 00000001 00"));
        assert_eq!(select_audio_codec("LPCM 00000003 00"), None);
        assert_eq!(select_audio_codec("none"), None);
    }
}
