//! Interface wording for daemon data.

use thirai_core::{BackendKind, CastError, Device, SessionInfo, SourceKind};

pub(crate) fn backend_name(backend: BackendKind) -> &'static str {
    match backend {
        BackendKind::Web => "Browser",
        BackendKind::Dlna => "DLNA",
        BackendKind::Cast => "Google Cast",
        BackendKind::Miracast => "Miracast",
    }
}

/// How the TV is reached and what tells it apart from others that share its name.
pub(crate) fn device_detail(device: &Device) -> String {
    let delay = match device.backend {
        BackendKind::Miracast => "shortest delay · up to 1080p",
        _ => "a few seconds behind",
    };
    let mut parts = vec![backend_name(device.backend).to_string(), delay.to_string()];
    if !device.addr.is_unspecified() {
        parts.push(device.addr.to_string());
    }
    if let Some(model) = device.meta.get("model").and_then(|v| v.as_str())
        && !model.is_empty()
    {
        parts.push(model.to_string());
    }
    parts.join(" · ")
}

pub(crate) fn session_detail(session: &SessionInfo, now_unix: u64) -> String {
    let source = match session.source {
        SourceKind::Monitor { .. } => "Screen",
        SourceKind::Window => "Window",
        SourceKind::Region { .. } => "Region",
        SourceKind::Picker => "Screen or window",
        SourceKind::Test => "Test pattern",
    };
    let minutes = now_unix.saturating_sub(session.started_at_unix) / 60;
    let elapsed = match (minutes / 60, minutes % 60) {
        (0, 0) => "just started".to_string(),
        (0, m) => format!("{m} min"),
        (h, m) => format!("{h} h {m} min"),
    };
    format!("{source} · {}p · {elapsed}", session.profile.height)
}

/// Keeps a device name short enough for a button.
pub(crate) fn short_name(name: &str) -> String {
    const LIMIT: usize = 26;
    if name.chars().count() <= LIMIT {
        return name.to_string();
    }
    let kept: String = name.chars().take(LIMIT - 1).collect();
    format!("{}…", kept.trim_end())
}

pub(crate) fn error_message(error: &CastError) -> String {
    let text = match error {
        CastError::CaptureDenied => return "Screen sharing was cancelled.".into(),
        CastError::DeviceNotFound(_) => return "That TV is no longer available.".into(),
        CastError::SessionNotFound(_) => return "That session has already ended.".into(),
        CastError::InvalidInput(m) | CastError::DaemonUnreachable(m) => m.clone(),
        CastError::Backend { message, .. } => message.clone(),
        other => other.to_string(),
    };
    let mut chars = text.chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Something went wrong".into(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortens_only_long_names_and_respects_characters() {
        assert_eq!(short_name("Bedroom TV - MI"), "Bedroom TV - MI");
        let long = short_name("வரவேற்பறை தொலைக்காட்சி பெரிய திரை மேல் மாடி");
        assert_eq!(long.chars().last(), Some('…'));
        assert!(long.chars().count() <= 26);
    }

    #[test]
    fn errors_read_as_sentences() {
        let e = CastError::Backend {
            backend: "miracast".into(),
            message: "the TV refused".into(),
        };
        assert_eq!(error_message(&e), "The TV refused.");
    }
}
