use std::process::Stdio;

use thirai_core::{CheckStatus, Config, DoctorCheck};
use tokio::process::Command;

pub async fn run_doctor(config: &Config) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    // 1. Display session
    let wayland = thirai_capture::is_wayland();
    let x11 = std::env::var_os("DISPLAY").is_some();
    checks.push(if wayland {
        DoctorCheck {
            name: "Session type".into(),
            status: CheckStatus::Pass,
            detail: "Wayland detected".into(),
            hint: None,
        }
    } else if x11 {
        DoctorCheck {
            name: "Session type".into(),
            status: CheckStatus::Pass,
            detail: "X11 detected".into(),
            hint: None,
        }
    } else {
        DoctorCheck {
            name: "Session type".into(),
            status: CheckStatus::Warn,
            detail: "No Wayland or X11 display in environment".into(),
            hint: Some("Run from a desktop session or use --test source".into()),
        }
    });

    // 2. Portal ScreenCast
    let portal_ok = check_cmd_contains(
        "busctl",
        &[
            "--user",
            "introspect",
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
        ],
        "org.freedesktop.portal.ScreenCast",
    )
    .await;
    checks.push(if portal_ok {
        DoctorCheck {
            name: "Desktop portal".into(),
            status: CheckStatus::Pass,
            detail: "org.freedesktop.portal.ScreenCast available".into(),
            hint: None,
        }
    } else {
        DoctorCheck {
            name: "Desktop portal".into(),
            status: if wayland {
                CheckStatus::Fail
            } else {
                CheckStatus::Warn
            },
            detail: "org.freedesktop.portal.ScreenCast not found".into(),
            hint: Some("Install xdg-desktop-portal and xdg-desktop-portal-gnome/-kde/-wlr".into()),
        }
    });

    // 3. PipeWire
    let pw_ok = check_cmd_success("pw-dump", &["--version"]).await
        || check_cmd_success("wpctl", &["--version"]).await;
    checks.push(if pw_ok {
        DoctorCheck {
            name: "PipeWire".into(),
            status: CheckStatus::Pass,
            detail: "PipeWire CLI tools reachable".into(),
            hint: None,
        }
    } else {
        DoctorCheck {
            name: "PipeWire".into(),
            status: CheckStatus::Warn,
            detail: "pw-dump / wpctl not found".into(),
            hint: Some("Ensure pipewire and wireplumber user services are running".into()),
        }
    });

    // 4. Encoders (blocking GStreamer probe)
    let prefer = config.encoder.prefer.clone();
    let force_sw = config.encoder.force_software;
    let encoders =
        tokio::task::spawn_blocking(move || thirai_media::probe_encoders(&prefer, force_sw))
            .await
            .unwrap_or_default();
    if encoders.is_empty() {
        checks.push(DoctorCheck {
            name: "H.264 encoders".into(),
            status: CheckStatus::Fail,
            detail: "No working H.264 encoder validated".into(),
            hint: Some("Install gstreamer1.0-plugins-ugly (x264enc) or gstreamer1.0-vaapi".into()),
        });
    } else {
        let names: Vec<String> = encoders
            .iter()
            .map(|e| {
                format!(
                    "{} ({})",
                    e.factory_name,
                    if e.is_hardware { "HW" } else { "SW" }
                )
            })
            .collect();
        checks.push(DoctorCheck {
            name: "H.264 encoders".into(),
            status: CheckStatus::Pass,
            detail: names.join(", "),
            hint: None,
        });
    }

    // 5. Audio monitor
    let audio = thirai_capture::audio::discover_default_monitor().await;
    checks.push(match audio {
        Some(dev) => DoctorCheck {
            name: "Audio monitor".into(),
            status: CheckStatus::Pass,
            detail: dev,
            hint: None,
        },
        None => DoctorCheck {
            name: "Audio monitor".into(),
            status: CheckStatus::Warn,
            detail: "No default sink monitor detected".into(),
            hint: Some("Select an audio output device in desktop settings".into()),
        },
    });

    // 6. Network
    let lan_ip = thirai_discovery::default_lan_ip();
    checks.push(DoctorCheck {
        name: "Network".into(),
        status: if lan_ip.is_loopback() {
            CheckStatus::Warn
        } else {
            CheckStatus::Pass
        },
        detail: format!("Default LAN address: {lan_ip}"),
        hint: if lan_ip.is_loopback() {
            Some("Connect to a local network for TV casting".into())
        } else {
            None
        },
    });

    // 7. Firewall
    let ufw_active = check_cmd_contains("ufw", &["status"], "Status: active").await;
    let firewalld_active = check_cmd_contains("firewall-cmd", &["--state"], "running").await;
    if ufw_active {
        let port = config.http.port;
        let port_hint = if port == 0 {
            "Set http.port in config.toml (e.g. 8080) and allow tcp".to_string()
        } else {
            format!("sudo ufw allow {port}/tcp")
        };
        checks.push(DoctorCheck {
            name: "Firewall".into(),
            status: CheckStatus::Warn,
            detail: "ufw is active".into(),
            hint: Some(format!("Ensure mDNS/SSDP/HTTP allowed: sudo ufw allow 5353/udp; sudo ufw allow 1900/udp; {port_hint}")),
        });
    } else if firewalld_active {
        checks.push(DoctorCheck {
            name: "Firewall".into(),
            status: CheckStatus::Warn,
            detail: "firewalld is active".into(),
            hint: Some("Allow mdns, 1900/udp, and your http.port/tcp in firewall-cmd".into()),
        });
    } else {
        checks.push(DoctorCheck {
            name: "Firewall".into(),
            status: CheckStatus::Pass,
            detail: "No active ufw/firewalld blocking detected".into(),
            hint: None,
        });
    }

    // 8. Miracast P2P
    let p2p_ok = check_cmd_contains("iw", &["list"], "P2P-client").await
        && check_cmd_contains("iw", &["list"], "P2P-GO").await;
    checks.push(DoctorCheck {
        name: "Miracast P2P".into(),
        status: if p2p_ok {
            CheckStatus::Pass
        } else {
            CheckStatus::Warn
        },
        detail: if p2p_ok {
            "Wi-Fi adapter supports P2P-client and P2P-GO (enable with `thirai config set miracast.enabled true`)".into()
        } else {
            "Wi-Fi P2P modes not advertised by `iw list`".into()
        },
        hint: if p2p_ok {
            None
        } else {
            Some("Use Web, DLNA, or Cast backends (Miracast unsupported on this adapter)".into())
        },
    });

    checks
}

async fn check_cmd_success(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
}

async fn check_cmd_contains(cmd: &str, args: &[&str], needle: &str) -> bool {
    let Ok(out) = Command::new(cmd).args(args).output().await else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    String::from_utf8_lossy(&out.stdout).contains(needle)
}
