//! Keeps the computer awake while a cast is running.

use std::convert::Infallible;

use ashpd::desktop::Request;
use ashpd::desktop::inhibit::{InhibitFlags, InhibitProxy};
use tokio::sync::oneshot;

/// Prevents automatic suspend and screen blanking until dropped.
///
/// The user can still suspend the computer or close its lid.
pub struct KeepAwake {
    _release: oneshot::Sender<Infallible>,
}

impl KeepAwake {
    /// Asks the desktop in the background: a desktop without support must not delay casting.
    pub fn hold() -> Self {
        let (release, released) = oneshot::channel();
        tokio::spawn(async move {
            match inhibit().await {
                Ok(request) => {
                    tracing::debug!("keeping the computer awake");
                    let _ = released.await;
                    if let Err(e) = request.close().await {
                        tracing::warn!(error = %e, "could not allow the computer to sleep again");
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cannot keep the computer awake while casting");
                }
            }
        });
        Self { _release: release }
    }
}

async fn inhibit() -> ashpd::Result<Request<()>> {
    InhibitProxy::new()
        .await?
        .inhibit(
            None,
            InhibitFlags::Suspend | InhibitFlags::Idle,
            "Casting the screen",
        )
        .await
}
