use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::{BackendKind, CastError, ProfilePreset, Result};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Self {
        let proj = ProjectDirs::from("", "", "thirai");
        let config_dir = proj
            .as_ref()
            .map(|p| p.config_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".config/thirai"));
        let state_dir = proj
            .as_ref()
            .and_then(|p| p.state_dir().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| config_dir.join("state"));
        let runtime_dir = proj
            .as_ref()
            .and_then(|p| p.runtime_dir().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| std::env::temp_dir().join("thirai-runtime"));
        Self {
            config_dir,
            state_dir,
            runtime_dir,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join("thiraid.sock")
    }

    pub fn portal_token_file(&self) -> PathBuf {
        self.state_dir.join("portal-token")
    }

    pub fn devices_file(&self) -> PathBuf {
        self.state_dir.join("devices.json")
    }

    pub fn cert_pins_file(&self) -> PathBuf {
        self.state_dir.join("cast-pins.json")
    }

    pub fn hls_dir(&self, session_id: &str) -> PathBuf {
        self.runtime_dir.join("hls").join(session_id)
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.config_dir)?;
        fs::create_dir_all(&self.state_dir)?;
        fs::create_dir_all(&self.runtime_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.runtime_dir, fs::Permissions::from_mode(0o700));
            let _ = fs::set_permissions(&self.state_dir, fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub default_profile: ProfilePreset,
    pub preferred_backend_order: Vec<BackendKind>,
    pub interface: String,
    pub mute_local_audio: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_profile: ProfilePreset::Standard,
            preferred_backend_order: vec![
                BackendKind::Cast,
                BackendKind::Dlna,
                BackendKind::Web,
                BackendKind::Miracast,
            ],
            interface: "auto".to_string(),
            mute_local_audio: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub restore_token_path: Option<PathBuf>,
    pub cursor: String,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            restore_token_path: None,
            cursor: "embedded".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EncoderConfig {
    pub prefer: Vec<String>,
    pub force_software: bool,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            prefer: vec![
                "nvh264enc".to_string(),
                "vah264enc".to_string(),
                "qsvh264enc".to_string(),
                "v4l2h264enc".to_string(),
                "x264enc".to_string(),
                "openh264enc".to_string(),
            ],
            force_software: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    pub bind: String,
    pub port: u16,
    pub token_ttl_minutes: u64,
    pub allow_ip_pinning: bool,
    pub require_web_pin: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: "auto".to_string(),
            port: 0,
            token_ttl_minutes: 480,
            allow_ip_pinning: false,
            require_web_pin: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MiracastConfig {
    pub enabled: bool,
    pub p2p_interface: String,
}

impl Default for MiracastConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            p2p_interface: "auto".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QuirksConfig {
    pub file: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub capture: CaptureConfig,
    pub encoder: EncoderConfig,
    pub http: HttpConfig,
    pub miracast: MiracastConfig,
    pub quirks: QuirksConfig,
}

impl Config {
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        toml::from_str(&raw).map_err(|e| CastError::Config(format!("invalid config.toml: {e}")))
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let raw = toml::to_string_pretty(self)
            .map_err(|e| CastError::Config(format!("failed to serialize config: {e}")))?;
        fs::write(path, raw)?;
        Ok(())
    }

    /// Reads a dotted configuration key (e.g. `http.port`, `general.default_profile`).
    pub fn get_key(&self, key: &str) -> Result<String> {
        match key {
            "general.default_profile" => {
                Ok(format!("{:?}", self.general.default_profile).to_lowercase())
            }
            "general.interface" => Ok(self.general.interface.clone()),
            "general.mute_local_audio" => Ok(self.general.mute_local_audio.to_string()),
            "capture.cursor" => Ok(self.capture.cursor.clone()),
            "encoder.force_software" => Ok(self.encoder.force_software.to_string()),
            "http.bind" => Ok(self.http.bind.clone()),
            "http.port" => Ok(self.http.port.to_string()),
            "http.token_ttl_minutes" => Ok(self.http.token_ttl_minutes.to_string()),
            "http.allow_ip_pinning" => Ok(self.http.allow_ip_pinning.to_string()),
            "http.require_web_pin" => Ok(self.http.require_web_pin.to_string()),
            "miracast.enabled" => Ok(self.miracast.enabled.to_string()),
            _ => Err(CastError::InvalidInput(format!(
                "unknown config key: {key}"
            ))),
        }
    }

    /// Updates a dotted configuration key.
    pub fn set_key(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "general.default_profile" => {
                self.general.default_profile = value.parse()?;
            }
            "general.interface" => {
                self.general.interface = value.to_string();
            }
            "general.mute_local_audio" => {
                self.general.mute_local_audio = parse_bool(key, value)?;
            }
            "capture.cursor" => {
                self.capture.cursor = value.to_string();
            }
            "encoder.force_software" => {
                self.encoder.force_software = parse_bool(key, value)?;
            }
            "http.bind" => {
                self.http.bind = value.to_string();
            }
            "http.port" => {
                self.http.port = value
                    .parse()
                    .map_err(|_| CastError::InvalidInput(format!("invalid port: {value}")))?;
            }
            "http.token_ttl_minutes" => {
                self.http.token_ttl_minutes = value
                    .parse()
                    .map_err(|_| CastError::InvalidInput(format!("invalid ttl: {value}")))?;
            }
            "http.allow_ip_pinning" => {
                self.http.allow_ip_pinning = parse_bool(key, value)?;
            }
            "http.require_web_pin" => {
                self.http.require_web_pin = parse_bool(key, value)?;
            }
            "miracast.enabled" => {
                self.miracast.enabled = parse_bool(key, value)?;
            }
            _ => {
                return Err(CastError::InvalidInput(format!(
                    "unknown config key: {key}"
                )));
            }
        }
        Ok(())
    }
}

fn parse_bool(key: &str, value: &str) -> Result<bool> {
    value
        .parse()
        .map_err(|_| CastError::InvalidInput(format!("expected boolean for {key}, got {value}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_key_mutation() {
        let mut cfg = Config::default();
        cfg.set_key("http.port", "8080").unwrap();
        cfg.set_key("general.default_profile", "lowlat").unwrap();
        assert_eq!(cfg.get_key("http.port").unwrap(), "8080");
        assert_eq!(cfg.get_key("general.default_profile").unwrap(), "lowlat");
    }
}
