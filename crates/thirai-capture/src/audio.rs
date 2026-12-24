use tokio::process::Command;

/// Discovers the default PulseAudio/PipeWire sink monitor name (e.g. `alsa_output...monitor`).
pub async fn discover_default_monitor() -> Option<String> {
    if let Ok(out) = Command::new("pactl").arg("get-default-sink").output().await
        && out.status.success()
    {
        let sink = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !sink.is_empty() && sink != "@DEFAULT_SINK@" {
            return Some(format!("{sink}.monitor"));
        }
    }

    if let Ok(out) = Command::new("wpctl")
        .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
        .output()
        .await
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let cleaned = line.trim().trim_start_matches('*').trim();
            if let Some(rest) = cleaned.strip_prefix("node.name = ") {
                let name = rest.trim().trim_matches('"');
                if !name.is_empty() {
                    return Some(format!("{name}.monitor"));
                }
            }
        }
    }

    None
}
