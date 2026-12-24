mod doctor;
mod ipc_server;
mod keep_awake;
mod session;

use thirai_client::Client;
use thirai_core::{AppPaths, Config};
use tracing_subscriber::EnvFilter;

use crate::session::DaemonState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let paths = AppPaths::discover();
    // Replacing a live daemon's socket would leave its capture running with no way to stop it.
    if Client::new(paths.socket_path()).is_daemon_running() {
        anyhow::bail!("thiraid is already running");
    }
    let config = Config::load_from(&paths.config_file())?;
    let state = DaemonState::init(paths.clone(), config).await?;

    let sock = paths.socket_path();
    let ipc_state = std::sync::Arc::clone(&state);
    let ipc_handle = tokio::spawn(async move {
        if let Err(e) = ipc_server::serve_ipc(&sock, ipc_state).await {
            tracing::error!(error = %e, "IPC server failed");
        }
    });

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
    tracing::info!("shutting down thiraid");
    ipc_handle.abort();
    state.shutdown().await;
    let _ = std::fs::remove_file(paths.socket_path());
    Ok(())
}
