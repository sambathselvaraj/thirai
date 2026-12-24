use serde::{Deserialize, Serialize};

use crate::{BackendKind, Device, DeviceId, DoctorCheck, ProfilePreset, SessionInfo, SourceKind};

/// JSON-RPC 2.0 request frame over `$XDG_RUNTIME_DIR/thirai/thiraid.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

impl RpcRequest {
    pub fn new(id: u64, method: impl Into<String>, params: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: serde_json::Value::from(id),
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// JSON-RPC 2.0 response frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    pub fn ok(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: serde_json::Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DevicesListParams {
    pub backend: Option<BackendKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicesAddParams {
    pub backend: BackendKind,
    pub address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CastStartParams {
    pub target: String,
    #[serde(default)]
    pub source: SourceKind,
    #[serde(default)]
    pub profile: Option<ProfilePreset>,
    #[serde(default = "default_true")]
    pub audio: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CastStartResult {
    pub session: SessionInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CastStopParams {
    pub session_id: Option<String>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CastUpdateParams {
    pub session_id: String,
    pub profile: Option<ProfilePreset>,
    pub audio_delay_ms: Option<i32>,
    pub mute_local: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebShareParams {
    #[serde(default)]
    pub source: SourceKind,
    #[serde(default)]
    pub profile: Option<ProfilePreset>,
    #[serde(default = "default_true")]
    pub audio: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebShareResult {
    pub session_id: String,
    pub url: String,
    pub qr_svg: String,
    pub pin: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebConfirmPinParams {
    pub session_id: String,
    pub pin: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicesListResult {
    pub devices: Vec<Device>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CastListResult {
    pub sessions: Vec<SessionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorRunResult {
    pub checks: Vec<DoctorCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigGetParams {
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigGetResult {
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigSetParams {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigSetResult {
    /// The setting was saved but only takes effect when `thiraid` restarts.
    pub restart_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceIdParam {
    pub device_id: DeviceId,
}
