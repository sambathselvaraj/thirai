use thirai_core::{CastError, Result};
use tokio::process::Command;

use crate::VideoCaptureSource;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11Monitor {
    pub index: u32,
    pub name: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

pub async fn monitor_source(index: Option<u32>) -> Result<VideoCaptureSource> {
    let Some(idx) = index else {
        return Ok(VideoCaptureSource::X11 {
            startx: None,
            starty: None,
            endx: None,
            endy: None,
            show_pointer: true,
        });
    };

    let monitors = list_monitors().await?;
    let mon = monitors
        .into_iter()
        .find(|m| m.index == idx)
        .ok_or_else(|| CastError::InvalidInput(format!("X11 monitor index {idx} not found")))?;

    Ok(VideoCaptureSource::X11 {
        startx: Some(mon.x),
        starty: Some(mon.y),
        endx: Some(mon.x.saturating_add(mon.width).saturating_sub(1)),
        endy: Some(mon.y.saturating_add(mon.height).saturating_sub(1)),
        show_pointer: true,
    })
}

async fn list_monitors() -> Result<Vec<X11Monitor>> {
    let out = Command::new("xrandr")
        .arg("--listmonitors")
        .output()
        .await
        .map_err(|e| CastError::Capture(format!("failed to execute xrandr: {e}")))?;
    if !out.status.success() {
        return Err(CastError::Capture("xrandr --listmonitors failed".into()));
    }
    Ok(parse_xrandr_monitors(&String::from_utf8_lossy(&out.stdout)))
}

/// Parses `xrandr --listmonitors` output lines like:
/// ` 0: +*eDP-1 1920/344x1080/193+0+0  eDP-1`
pub fn parse_xrandr_monitors(output: &str) -> Vec<X11Monitor> {
    let mut monitors = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let Some((idx_str, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let Ok(index) = idx_str.trim().parse::<u32>() else {
            continue;
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let geom = parts[1];
        if let Some((w, h, x, y)) = parse_xrandr_geometry(geom) {
            monitors.push(X11Monitor {
                index,
                name: parts.last().copied().unwrap_or("unknown").to_string(),
                x,
                y,
                width: w,
                height: h,
            });
        }
    }
    monitors
}

fn parse_xrandr_geometry(geom: &str) -> Option<(u32, u32, u32, u32)> {
    // Format: 1920/344x1080/193+0+0
    let mut plus_parts = geom.split('+');
    let dims = plus_parts.next()?;
    let x: u32 = plus_parts.next()?.parse().ok()?;
    let y: u32 = plus_parts.next()?.parse().ok()?;
    let (w_part, h_part) = dims.split_once('x')?;
    let w: u32 = w_part.split('/').next()?.parse().ok()?;
    let h: u32 = h_part.split('/').next()?.parse().ok()?;
    Some((w, h, x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xrandr_listmonitors() {
        let sample = "\
Monitors: 2
 0: +*eDP-1 1920/344x1080/193+0+0  eDP-1
 1: +HDMI-1 2560/597x1440/336+1920+0  HDMI-1
";
        let mons = parse_xrandr_monitors(sample);
        assert_eq!(mons.len(), 2);
        assert_eq!(mons[0].width, 1920);
        assert_eq!(mons[1].x, 1920);
        assert_eq!(mons[1].height, 1440);
    }
}
