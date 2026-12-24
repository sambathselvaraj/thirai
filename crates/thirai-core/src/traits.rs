use async_trait::async_trait;
use futures::stream::BoxStream;
use tokio::sync::mpsc;

use crate::{
    BackendKind, Device, DiscoveryEvent, Result, SessionEvent, StreamProfile, StreamSource,
};

/// Pluggable receiver backend contract (§4 of IMPLEMENTATION_PLAN.md).
#[async_trait]
pub trait Backend: Send + Sync {
    fn kind(&self) -> BackendKind;

    /// Long-running discovery loop; emits `DeviceUp`/`DeviceDown` events until cancelled/closed.
    async fn discover(&self, tx: mpsc::Sender<DiscoveryEvent>) -> Result<()>;

    /// Negotiate a `StreamProfile` compatible with `dev` from `requested`.
    fn negotiate(&self, dev: &Device, requested: &StreamProfile) -> StreamProfile;

    /// Start delivering `source` to `dev`. Returns a session handle used to observe and stop it.
    async fn start(
        &self,
        dev: &Device,
        source: StreamSource,
        profile: &StreamProfile,
    ) -> Result<Box<dyn ActiveSession>>;
}

/// Active cast session handle owned by the session manager.
#[async_trait]
pub trait ActiveSession: Send + Sync {
    async fn stop(self: Box<Self>) -> Result<()>;
    fn events(&mut self) -> BoxStream<'static, SessionEvent>;
}
