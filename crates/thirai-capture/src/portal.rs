use std::fs;
use std::os::fd::OwnedFd;
use std::path::Path;

use ashpd::WindowIdentifier;
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::desktop::{PersistMode, Session};
use ashpd::zbus::{self, proxy::SignalStream};
use futures::StreamExt;
use thirai_core::{CastError, Result, SourceKind};
use tokio::sync::watch;

pub struct PortalOpenResult {
    pub fd: OwnedFd,
    pub node_id: u32,
    pub closed_rx: watch::Receiver<bool>,
    pub guard: PortalSessionGuard,
}

/// Ends the portal session when the cast ends.
pub struct PortalSessionGuard {
    _task: tokio::task::JoinHandle<()>,
}

impl Drop for PortalSessionGuard {
    fn drop(&mut self) {
        self._task.abort();
    }
}

/// Closes the portal session on drop. `ashpd` does not, and its D-Bus connection lives as long as
/// the process, so the desktop would keep showing that the screen is shared.
struct OpenSession(Option<Session<'static, Screencast<'static>>>);

impl OpenSession {
    fn get(&self) -> &Session<'static, Screencast<'static>> {
        self.0.as_ref().expect("taken only on drop")
    }
}

impl Drop for OpenSession {
    fn drop(&mut self) {
        // Without a runtime the process is exiting, which closes the session too.
        if let Some(session) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                if let Err(e) = session.close().await {
                    tracing::debug!(error = %e, "portal session was already closed");
                }
            });
        }
    }
}

/// Reports when the desktop ends the session, such as from GNOME's top bar.
///
/// Used instead of `Session::receive_closed`, which expects an empty message and silently drops
/// the real one because it carries a dictionary.
async fn closed_signal(
    proxy: &Screencast<'_>,
    session: &OpenSession,
) -> std::result::Result<SignalStream<'static>, zbus::Error> {
    // The path is not exposed, but it is what the session serializes to.
    let path = serde_json::to_value(session.get())
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    // The signal is addressed to the connection that opened the session.
    let signals = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(proxy.connection())
        .destination("org.freedesktop.portal.Desktop")?
        .path(path)?
        .interface("org.freedesktop.portal.Session")?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?
        .receive_signal("Closed")
        .await?;
    Ok(signals)
}

pub async fn open_screencast(
    source: &SourceKind,
    cursor_embedded: bool,
    restore_token_path: &Path,
) -> Result<PortalOpenResult> {
    if matches!(source, SourceKind::Picker) {
        return try_open_portal(source, cursor_embedded, None, None).await;
    }
    let saved_token = read_restore_token(restore_token_path);
    match try_open_portal(
        source,
        cursor_embedded,
        saved_token.as_deref(),
        Some(restore_token_path),
    )
    .await
    {
        Ok(res) => Ok(res),
        // The user answered; do not ask again.
        Err(CastError::CaptureDenied) => Err(CastError::CaptureDenied),
        Err(err) if saved_token.is_some() => {
            tracing::warn!(
                error = %err,
                "saved portal restore token rejected; removing stale token and prompting user"
            );
            let _ = fs::remove_file(restore_token_path);
            try_open_portal(source, cursor_embedded, None, Some(restore_token_path)).await
        }
        Err(err) => Err(err),
    }
}

async fn try_open_portal(
    source: &SourceKind,
    cursor_embedded: bool,
    restore_token: Option<&str>,
    // Where to remember the choice; `None` asks again next time.
    save_token_to: Option<&Path>,
) -> Result<PortalOpenResult> {
    let proxy = Screencast::new()
        .await
        .map_err(|e| CastError::Capture(format!("failed to connect to ScreenCast portal: {e}")))?;

    let session = proxy
        .create_session()
        .await
        .map_err(|e| CastError::Capture(format!("portal CreateSession failed: {e}")))?;
    let session = OpenSession(Some(session));
    let mut closed = closed_signal(&proxy, &session)
        .await
        .map_err(|e| CastError::Capture(format!("cannot watch the portal session: {e}")))?;

    let source_types = match source {
        SourceKind::Window => SourceType::Window.into(),
        SourceKind::Picker => SourceType::Monitor | SourceType::Window,
        _ => SourceType::Monitor.into(),
    };
    let cursor_mode = if cursor_embedded {
        CursorMode::Embedded
    } else {
        CursorMode::Hidden
    };

    proxy
        .select_sources(
            session.get(),
            cursor_mode,
            source_types,
            false,
            restore_token,
            if save_token_to.is_some() {
                PersistMode::ExplicitlyRevoked
            } else {
                PersistMode::DoNot
            },
        )
        .await
        .map_err(|e| CastError::Capture(format!("portal SelectSources failed: {e}")))?;

    let response = proxy
        .start(session.get(), None::<&WindowIdentifier>)
        .await
        .map_err(|e| CastError::Capture(format!("portal Start failed: {e}")))?
        .response()
        .map_err(|e| match e {
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => {
                CastError::CaptureDenied
            }
            other => CastError::Capture(format!("portal response error: {other}")),
        })?;

    if let Some(path) = save_token_to
        && let Some(new_token) = response.restore_token()
        && let Err(e) = write_restore_token(path, new_token)
    {
        tracing::warn!(error = %e, "failed to persist portal restore token");
    }

    let streams = response.streams();
    let target_idx = match source {
        SourceKind::Monitor { index: Some(i) } => {
            (*i as usize).min(streams.len().saturating_sub(1))
        }
        _ => 0,
    };
    let stream = streams
        .get(target_idx)
        .ok_or_else(|| CastError::Capture("portal returned no PipeWire streams".into()))?;
    let node_id = stream.pipe_wire_node_id();

    let fd = proxy
        .open_pipe_wire_remote(session.get())
        .await
        .map_err(|e| CastError::Capture(format!("OpenPipeWireRemote failed: {e}")))?;

    let (closed_tx, closed_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        // Closed when this task is aborted on stop.
        let _session = session;
        if closed.next().await.is_some() {
            let _ = closed_tx.send(true);
        }
        std::future::pending::<()>().await;
    });

    Ok(PortalOpenResult {
        fd,
        node_id,
        closed_rx,
        guard: PortalSessionGuard { _task: task },
    })
}

fn read_restore_token(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn write_restore_token(path: &Path, token: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, token)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}
