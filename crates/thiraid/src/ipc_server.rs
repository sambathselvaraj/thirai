use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use thirai_core::ipc::{
    CastListResult, CastStartParams, CastStartResult, CastStopParams, CastUpdateParams,
    ConfigGetParams, ConfigGetResult, ConfigSetParams, ConfigSetResult, DevicesAddParams,
    DevicesListParams, DevicesListResult, DoctorRunResult, RpcRequest, RpcResponse,
    WebConfirmPinParams, WebShareParams,
};
use thirai_core::{CastError, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;

use crate::doctor;
use crate::session::DaemonState;

pub async fn serve_ipc(socket_path: &Path, state: Arc<DaemonState>) -> Result<()> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }

    let listener = UnixListener::bind(socket_path)
        .map_err(|e| CastError::Io(std::io::Error::other(format!("bind unix socket: {e}"))))?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;

    let my_uid = current_uid();
    tracing::info!(socket = %socket_path.display(), "IPC JSON-RPC server listening");

    loop {
        let (stream, _) = listener.accept().await?;
        if let Some(expected_uid) = my_uid
            && let Ok(cred) = stream.peer_cred()
            && cred.uid() != expected_uid
        {
            tracing::warn!(
                peer_uid = cred.uid(),
                "rejected IPC client with mismatched UID"
            );
            continue;
        }
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, st).await {
                tracing::debug!(error = %e, "IPC client disconnected");
            }
        });
    }
}

async fn handle_client(stream: UnixStream, state: Arc<DaemonState>) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();

    let mut early = None;
    loop {
        let line = match early.take() {
            Some(line) => line,
            None => match lines.next_line().await? {
                Some(line) => line,
                None => break,
            },
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: RpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let err =
                    RpcResponse::err(serde_json::Value::Null, -32700, format!("parse error: {e}"));
                write_json_line(&mut write_half, &err).await?;
                continue;
            }
        };

        if req.method == "events.subscribe" {
            let ok = RpcResponse::ok(req.id, serde_json::json!({ "subscribed": true }));
            write_json_line(&mut write_half, &ok).await?;
            let mut rx = state.subscribe_events();
            while let Ok(ev) = rx.recv().await {
                let notif = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "event",
                    "params": ev,
                });
                write_json_line(&mut write_half, &notif).await?;
            }
            break;
        }

        // A client that hangs up no longer wants what it asked to start.
        let cancel = CancellationToken::new();
        let resp = {
            let response = dispatch(&state, req, &cancel);
            tokio::pin!(response);
            loop {
                tokio::select! {
                    resp = &mut response => break resp,
                    line = lines.next_line(), if early.is_none() && !cancel.is_cancelled() => {
                        match line {
                            Ok(Some(next)) => early = Some(next),
                            Ok(None) | Err(_) => cancel.cancel(),
                        }
                    }
                }
            }
        };
        if let Err(e) = write_json_line(&mut write_half, &resp).await {
            // The client left just as its cast started: nobody knows the screen is shared.
            if let Some(session_id) = started_session_id(&resp) {
                tracing::info!(%session_id, "client disconnected while starting; stopping its session");
                let _ = state
                    .stop_sessions(CastStopParams {
                        session_id: Some(session_id),
                        all: false,
                    })
                    .await;
            }
            return Err(e);
        }
    }
    Ok(())
}

/// The session created by a `cast.start` or `web.share` response.
fn started_session_id(resp: &RpcResponse) -> Option<String> {
    let result = resp.result.as_ref()?;
    result
        .get("session")
        .unwrap_or(result)
        .get("session_id")?
        .as_str()
        .map(str::to_string)
}

async fn dispatch(
    state: &Arc<DaemonState>,
    req: RpcRequest,
    cancel: &CancellationToken,
) -> RpcResponse {
    let id = req.id.clone();
    let res = match req.method.as_str() {
        "devices.list" => {
            let p: DevicesListParams = serde_json::from_value(req.params).unwrap_or_default();
            let devices = state.registry.list(p.backend);
            serde_json::to_value(DevicesListResult { devices }).map_err(CastError::from_serde)
        }
        "devices.add" => match serde_json::from_value::<DevicesAddParams>(req.params) {
            Ok(p) => state
                .add_manual_device(p)
                .await
                .and_then(|d| serde_json::to_value(d).map_err(CastError::from_serde)),
            Err(e) => Err(CastError::InvalidInput(e.to_string())),
        },
        "scan.start" => {
            state.start_discovery().await;
            Ok(serde_json::json!({ "ok": true }))
        }
        "scan.stop" => {
            state.stop_discovery().await;
            Ok(serde_json::json!({ "ok": true }))
        }
        "cast.start" => match serde_json::from_value::<CastStartParams>(req.params) {
            Ok(p) => state.start_cast(p, cancel).await.and_then(|session| {
                serde_json::to_value(CastStartResult { session }).map_err(CastError::from_serde)
            }),
            Err(e) => Err(CastError::InvalidInput(e.to_string())),
        },
        "cast.stop" => match serde_json::from_value::<CastStopParams>(req.params) {
            Ok(p) => state
                .stop_sessions(p)
                .await
                .map(|stopped| serde_json::json!({ "stopped": stopped })),
            Err(e) => Err(CastError::InvalidInput(e.to_string())),
        },
        "cast.list" => {
            let sessions = state.list_sessions().await;
            serde_json::to_value(CastListResult { sessions }).map_err(CastError::from_serde)
        }
        "cast.update" => match serde_json::from_value::<CastUpdateParams>(req.params) {
            Ok(p) => state
                .update_session(p)
                .await
                .map(|()| serde_json::json!({ "ok": true })),
            Err(e) => Err(CastError::InvalidInput(e.to_string())),
        },
        "web.share" => match serde_json::from_value::<WebShareParams>(req.params) {
            Ok(p) => state
                .start_web_share(p, cancel)
                .await
                .and_then(|r| serde_json::to_value(r).map_err(CastError::from_serde)),
            Err(e) => Err(CastError::InvalidInput(e.to_string())),
        },
        "web.confirm_pin" => match serde_json::from_value::<WebConfirmPinParams>(req.params) {
            Ok(p) => state
                .confirm_web_pin(p)
                .await
                .map(|()| serde_json::json!({ "ok": true })),
            Err(e) => Err(CastError::InvalidInput(e.to_string())),
        },
        "config.get" => match serde_json::from_value::<ConfigGetParams>(req.params) {
            Ok(p) => {
                let value = state.config.read().await.get_key(&p.key);
                value.and_then(|value| {
                    serde_json::to_value(ConfigGetResult { value }).map_err(CastError::from_serde)
                })
            }
            Err(e) => Err(CastError::InvalidInput(e.to_string())),
        },
        "config.set" => match serde_json::from_value::<ConfigSetParams>(req.params) {
            Ok(p) => state
                .set_config(&p.key, &p.value)
                .await
                .and_then(|restart_required| {
                    serde_json::to_value(ConfigSetResult { restart_required })
                        .map_err(CastError::from_serde)
                }),
            Err(e) => Err(CastError::InvalidInput(e.to_string())),
        },
        "doctor.run" => {
            let cfg = state.config.read().await.clone();
            let checks = doctor::run_doctor(&cfg).await;
            serde_json::to_value(DoctorRunResult { checks }).map_err(CastError::from_serde)
        }
        other => Err(CastError::InvalidInput(format!(
            "unknown RPC method: {other}"
        ))),
    };

    match res {
        Ok(val) => RpcResponse::ok(id, val),
        Err(err) => RpcResponse::err(id, err.to_exit_code(), err.to_string()),
    }
}

trait SerdeErrExt {
    fn from_serde(e: serde_json::Error) -> Self;
}

impl SerdeErrExt for CastError {
    fn from_serde(e: serde_json::Error) -> Self {
        CastError::Config(format!("json serialization error: {e}"))
    }
}

async fn write_json_line<W: AsyncWriteExt + Unpin, T: serde::Serialize>(
    writer: &mut W,
    val: &T,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(val)
        .map_err(|e| CastError::Config(format!("failed to encode RPC frame: {e}")))?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

fn current_uid() -> Option<u32> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u32>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::{SlowTv, isolated_state, within_a_second};
    use std::time::Duration;

    #[tokio::test]
    async fn a_client_that_leaves_while_starting_leaves_nothing_running() {
        let (state, root) = isolated_state().await;
        let mut tv = SlowTv::start().await;
        state.registry.upsert(tv.device(), None);

        let (mut client, server) = UnixStream::pair().unwrap();
        let request = RpcRequest::new(
            1,
            "cast.start",
            serde_json::json!({
                "target": tv.device().id,
                "source": { "kind": "test" },
                "profile": "compat",
                "audio": false,
            }),
        );
        write_json_line(&mut client, &request).await.unwrap();
        let serving = tokio::spawn(handle_client(server, Arc::clone(&state)));
        assert_eq!(tv.next_action().await, "SetAVTransportURI");
        assert!(state.is_capturing().await);

        drop(client);
        // The picture is cut before the TV has even answered.
        within_a_second(async {
            while state.is_capturing().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        tv.answer();
        assert_eq!(tv.next_action().await, "Play");
        assert_eq!(tv.next_action().await, "Stop");
        let _ = serving.await;
        assert!(state.list_sessions().await.is_empty());

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
