//! Client for the `thiraid` JSON-RPC socket, shared by the `thirai` CLI and the desktop app.
//!
//! Calls block and use one connection each, so the client works under any async runtime and a
//! slow request (such as waiting for a TV to accept) never delays another one.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use thirai_core::ipc::{
    CastListResult, CastStartParams, CastStartResult, CastStopParams, ConfigGetParams,
    ConfigGetResult, ConfigSetParams, ConfigSetResult, DevicesAddParams, DevicesListParams,
    DevicesListResult, DoctorRunResult, RpcError, RpcRequest, RpcResponse, WebConfirmPinParams,
    WebShareParams, WebShareResult,
};
use thirai_core::{
    AppPaths, BackendKind, CastError, Device, DoctorCheck, Result, SessionInfo, exit_code,
};

/// Limit for requests the daemon answers from memory.
const QUICK: Duration = Duration::from_secs(5);
/// Limit for requests that talk to a device or probe the system.
const SLOW: Duration = Duration::from_secs(60);
const DAEMON_START_LIMIT: Duration = Duration::from_secs(15);

/// Abandons a start from another thread, whether or not it has begun.
#[derive(Debug, Clone, Default)]
pub struct Canceller(Arc<Mutex<CancelState>>);

#[derive(Debug, Default)]
struct CancelState {
    cancelled: bool,
    stream: Option<UnixStream>,
}

impl Canceller {
    pub fn cancel(&self) {
        let mut state = self.0.lock().expect("cancel lock");
        state.cancelled = true;
        // The daemon gives up a start when its client hangs up.
        if let Some(stream) = state.stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.lock().expect("cancel lock").cancelled
    }

    fn attach(&self, stream: &UnixStream) -> Result<()> {
        let mut state = self.0.lock().expect("cancel lock");
        if state.cancelled {
            return Err(CastError::DaemonUnreachable("cancelled".into()));
        }
        state.stream = Some(stream.try_clone()?);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Client {
    socket: PathBuf,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    /// Whether a daemon is answering on the socket. A socket that merely exists does not count.
    pub fn is_daemon_running(&self) -> bool {
        self.call::<serde_json::Value>(
            "devices.list",
            DevicesListParams::default(),
            Some(Duration::from_secs(2)),
        )
        .is_ok()
    }

    pub fn devices(&self, backend: Option<BackendKind>) -> Result<Vec<Device>> {
        self.call::<DevicesListResult>("devices.list", DevicesListParams { backend }, Some(QUICK))
            .map(|r| r.devices)
    }

    pub fn start_discovery(&self) -> Result<()> {
        self.call::<serde_json::Value>("scan.start", serde_json::json!({}), Some(QUICK))
            .map(|_| ())
    }

    pub fn add_device(&self, params: DevicesAddParams) -> Result<Device> {
        self.call("devices.add", params, Some(SLOW))
    }

    pub fn sessions(&self) -> Result<Vec<SessionInfo>> {
        self.call::<CastListResult>("cast.list", serde_json::json!({}), Some(QUICK))
            .map(|r| r.sessions)
    }

    /// Starts casting. Waits as long as the screen picker or the TV needs an answer.
    ///
    /// If this process exits before the daemon replies, the daemon abandons the start.
    pub fn start_cast(&self, params: CastStartParams) -> Result<SessionInfo> {
        self.start_cast_cancellable(params, &Canceller::default())
    }

    /// Like [`Self::start_cast`], and fails soon after `canceller` is used.
    pub fn start_cast_cancellable(
        &self,
        params: CastStartParams,
        canceller: &Canceller,
    ) -> Result<SessionInfo> {
        self.call_cancellable::<CastStartResult>("cast.start", params, None, canceller)
            .map(|r| r.session)
    }

    /// Starts a browser session. Waits as long as the screen picker needs an answer.
    pub fn share_to_browser(&self, params: WebShareParams) -> Result<WebShareResult> {
        self.share_to_browser_cancellable(params, &Canceller::default())
    }

    /// Like [`Self::share_to_browser`], and fails soon after `canceller` is used.
    pub fn share_to_browser_cancellable(
        &self,
        params: WebShareParams,
        canceller: &Canceller,
    ) -> Result<WebShareResult> {
        self.call_cancellable("web.share", params, None, canceller)
    }

    pub fn confirm_pin(&self, params: WebConfirmPinParams) -> Result<()> {
        self.call::<serde_json::Value>("web.confirm_pin", params, Some(QUICK))
            .map(|_| ())
    }

    /// Stops sessions and returns how many were stopped.
    pub fn stop(&self, params: CastStopParams) -> Result<u64> {
        let val: serde_json::Value = self.call("cast.stop", params, Some(SLOW))?;
        Ok(val.get("stopped").and_then(|v| v.as_u64()).unwrap_or(0))
    }

    pub fn doctor(&self) -> Result<Vec<DoctorCheck>> {
        self.call::<DoctorRunResult>("doctor.run", serde_json::json!({}), Some(SLOW))
            .map(|r| r.checks)
    }

    pub fn config(&self, key: &str) -> Result<String> {
        self.call::<ConfigGetResult>(
            "config.get",
            ConfigGetParams { key: key.into() },
            Some(QUICK),
        )
        .map(|r| r.value)
    }

    /// Saves a setting and applies it to the running daemon where possible.
    pub fn set_config(&self, key: &str, value: &str) -> Result<ConfigSetResult> {
        self.call(
            "config.set",
            ConfigSetParams {
                key: key.into(),
                value: value.into(),
            },
            Some(SLOW),
        )
    }

    /// Starts `thiraid` if nothing answers on the socket, and waits until it does.
    ///
    /// The daemon outlives the caller, so the CLI and the app keep sharing its sessions.
    pub fn ensure_daemon(&self, paths: &AppPaths) -> Result<()> {
        if self.is_daemon_running() {
            return Ok(());
        }
        paths.ensure_dirs()?;
        let log_path = paths.state_dir.join("thiraid.log");
        let log = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)?;
        let program = daemon_program();
        let mut child = Command::new(&program)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .spawn()
            .map_err(|e| {
                CastError::DaemonUnreachable(format!("cannot run {}: {e}", program.display()))
            })?;

        let deadline = Instant::now() + DAEMON_START_LIMIT;
        while Instant::now() < deadline {
            if self.is_daemon_running() {
                return Ok(());
            }
            if child.try_wait()?.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(CastError::DaemonUnreachable(format!(
            "thiraid did not start; see {}",
            log_path.display()
        )))
    }

    fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
        timeout: Option<Duration>,
    ) -> Result<T> {
        self.call_cancellable(method, params, timeout, &Canceller::default())
    }

    fn call_cancellable<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
        timeout: Option<Duration>,
        canceller: &Canceller,
    ) -> Result<T> {
        let mut stream = UnixStream::connect(&self.socket).map_err(|e| {
            CastError::DaemonUnreachable(format!(
                "cannot connect to {} ({e}); start `thiraid` first",
                self.socket.display()
            ))
        })?;
        stream.set_read_timeout(timeout)?;
        canceller.attach(&stream)?;

        let params = serde_json::to_value(params).map_err(protocol_error)?;
        let mut line =
            serde_json::to_vec(&RpcRequest::new(1, method, params)).map_err(protocol_error)?;
        line.push(b'\n');
        stream.write_all(&line).map_err(unreachable_error)?;

        let mut reply = String::new();
        BufReader::new(stream)
            .read_line(&mut reply)
            .map_err(unreachable_error)?;
        if reply.is_empty() {
            return Err(CastError::DaemonUnreachable(
                "thiraid closed the connection".into(),
            ));
        }
        let resp: RpcResponse = serde_json::from_str(&reply).map_err(protocol_error)?;
        if let Some(err) = resp.error {
            return Err(from_rpc_error(err));
        }
        serde_json::from_value(resp.result.unwrap_or_default()).map_err(protocol_error)
    }
}

/// Prefers the `thiraid` installed next to the running program.
fn daemon_program() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("thiraid")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| Path::new("thiraid").to_path_buf())
}

fn unreachable_error(e: std::io::Error) -> CastError {
    CastError::DaemonUnreachable(format!("thiraid did not answer: {e}"))
}

fn protocol_error(e: serde_json::Error) -> CastError {
    CastError::Config(format!("invalid daemon message: {e}"))
}

/// Rebuilds the daemon's error. Its text already carries the variant's prefix, so drop that.
fn from_rpc_error(err: RpcError) -> CastError {
    let strip = |prefix: &str| {
        err.message
            .strip_prefix(prefix)
            .unwrap_or(&err.message)
            .to_string()
    };
    match err.code {
        exit_code::USAGE => CastError::InvalidInput(strip("invalid usage or argument: ")),
        exit_code::DEVICE_NOT_FOUND if err.message.starts_with("session not found: ") => {
            CastError::SessionNotFound(strip("session not found: "))
        }
        exit_code::DEVICE_NOT_FOUND => CastError::DeviceNotFound(strip("device not found: ")),
        exit_code::CAPTURE_DENIED => CastError::CaptureDenied,
        _ => match err
            .message
            .strip_prefix("backend (")
            .and_then(|rest| rest.split_once(") error: "))
        {
            Some((backend, message)) => CastError::Backend {
                backend: backend.into(),
                message: message.into(),
            },
            None => CastError::Backend {
                backend: "daemon".into(),
                message: err.message,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn socket_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "thirai-client-{}.sock",
            uuid::Uuid::new_v4().simple()
        ))
    }

    /// Answers one connection with `reply`, or just closes it.
    fn serve_once(reply: Option<RpcResponse>) -> Client {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            if let Some(reply) = reply {
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                stream.write_all(&bytes).unwrap();
            }
        });
        Client::new(path)
    }

    #[test]
    fn rebuilds_daemon_errors_without_repeating_prefixes() {
        for original in [
            CastError::InvalidInput("PIN mismatch".into()),
            CastError::DeviceNotFound("cast:abc".into()),
            CastError::SessionNotFound("s1".into()),
            CastError::CaptureDenied,
            CastError::Backend {
                backend: "miracast".into(),
                message: "the TV refused".into(),
            },
        ] {
            let client = serve_once(Some(RpcResponse::err(
                1.into(),
                original.to_exit_code(),
                original.to_string(),
            )));
            let rebuilt = client.sessions().unwrap_err();
            assert_eq!(rebuilt.to_string(), original.to_string());
            assert_eq!(rebuilt.to_exit_code(), original.to_exit_code());
        }
    }

    #[test]
    fn cancelling_unblocks_a_waiting_start_and_refuses_a_later_one() {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let client = Client::new(path);
        let canceller = Canceller::default();
        let params = || CastStartParams {
            target: "tv".into(),
            source: thirai_core::SourceKind::Test,
            profile: None,
            audio: false,
        };
        let waiting = std::thread::spawn({
            let (client, canceller) = (client.clone(), canceller.clone());
            move || client.start_cast_cancellable(params(), &canceller)
        });
        let (stream, _) = listener.accept().unwrap();
        let mut from_client = BufReader::new(stream);
        from_client.read_line(&mut String::new()).unwrap();

        canceller.cancel();
        assert!(waiting.join().unwrap().is_err());
        // The daemon sees the client hang up.
        assert_eq!(from_client.read_line(&mut String::new()).unwrap(), 0);
        assert!(client.start_cast_cancellable(params(), &canceller).is_err());
    }

    #[test]
    fn reports_a_missing_or_silent_daemon_as_unreachable() {
        assert!(!Client::new(socket_path()).is_daemon_running());
        let err = serve_once(None).sessions().unwrap_err();
        assert_eq!(err.to_exit_code(), exit_code::DAEMON_UNREACHABLE);
    }
}
