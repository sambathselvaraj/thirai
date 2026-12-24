use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use thirai_backend_cast::CastBackend;
use thirai_backend_dlna::DlnaBackend;
use thirai_backend_miracast::{MediaFeed, MiracastBackend};
use thirai_backend_web::{WebBackend, render_qr_svg};
use thirai_core::ipc::{
    CastStartParams, CastStopParams, CastUpdateParams, DevicesAddParams, WebConfirmPinParams,
    WebShareParams, WebShareResult,
};
use thirai_core::token::{generate_pin, generate_token, redact_tokens};
use thirai_core::{
    ActiveSession, AppPaths, Backend, BackendKind, Capabilities, CastError, Config, Device,
    DeviceId, DiscoveryEvent, LatencyClass, QuirksRegistry, Result, SessionEvent, SessionInfo,
    SessionState, SourceKind, StreamProfile, StreamSource, now_unix_secs,
};
use thirai_discovery::{DeviceRegistry, default_lan_ip, local_ip_for};
use thirai_http::{HttpServerHandle, SessionRouteConfig, TsStream, TsStreamProvider, start_server};
use thirai_media::{MediaPipeline, PipelineHandle, TsHub};
use tokio::sync::{RwLock, broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::keep_awake::KeepAwake;

/// How long to wait for the portal to explain a capture failure.
const PORTAL_CLOSE_GRACE: Duration = Duration::from_millis(500);

/// How long an interrupted start may take to reach the TV, so that it can be told to stop.
const INTERRUPTED_START_GRACE: Duration = Duration::from_secs(5);

struct TsHubAdapter(TsHub);
impl TsStreamProvider for TsHubAdapter {
    fn subscribe(&self) -> TsStream {
        let sub = self.0.subscribe();
        TsStream {
            initial_gop: sub.initial_gop,
            rx: sub.rx,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipelineKey {
    source_key: String,
    profile: StreamProfile,
}

impl PipelineKey {
    fn new(source: &SourceKind, profile: StreamProfile) -> Self {
        let source_key = match source {
            // Each pick is its own choice, never a copy of one already running.
            SourceKind::Picker => format!("picker:{}", uuid::Uuid::new_v4()),
            _ => serde_json::to_string(source).unwrap_or_default(),
        };
        Self {
            source_key,
            profile,
        }
    }
}

struct SharedPipeline {
    id: String,
    handle: PipelineHandle,
    ref_count: usize,
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    end: watch::Sender<Option<PipelineEnd>>,
}

/// Why a pipeline ended while something still used it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PipelineEnd {
    /// The user stopped sharing from the desktop, such as with GNOME's top bar.
    SharingStopped,
    Failed(String),
}

impl PipelineEnd {
    fn into_error(self) -> CastError {
        match self {
            Self::SharingStopped => CastError::CaptureDenied,
            Self::Failed(e) => CastError::Media(e),
        }
    }
}

/// One use of a pipeline. The id tells it apart from a later pipeline for the same source.
#[derive(Clone)]
struct PipelineLease {
    key: PipelineKey,
    id: String,
    end: watch::Receiver<Option<PipelineEnd>>,
}

impl PipelineLease {
    /// Completes only if the pipeline ends on its own, not when its last user releases it.
    async fn ended(&self) -> PipelineEnd {
        let mut end = self.end.clone();
        let reason = match end.wait_for(Option::is_some).await {
            Ok(reason) => reason.clone(),
            Err(_) => None,
        };
        match reason {
            Some(reason) => reason,
            None => std::future::pending().await,
        }
    }

    fn check(&self) -> Result<()> {
        match self.end.borrow().clone() {
            Some(reason) => Err(reason.into_error()),
            None => Ok(()),
        }
    }
}

struct ManagedSession {
    info: SessionInfo,
    token: String,
    pipeline: PipelineLease,
    active: Option<Box<dyn ActiveSession>>,
    pin_confirmed: Arc<AtomicBool>,
    /// Released when the session is removed.
    _keep_awake: Option<KeepAwake>,
}

pub struct DaemonState {
    pub paths: AppPaths,
    pub config: RwLock<Config>,
    pub quirks: Arc<QuirksRegistry>,
    pub registry: DeviceRegistry,
    pub http: Mutex<HttpServerHandle>,
    pipelines: tokio::sync::Mutex<HashMap<PipelineKey, SharedPipeline>>,
    sessions: tokio::sync::Mutex<HashMap<String, ManagedSession>>,
    scan_tasks: tokio::sync::Mutex<Vec<JoinHandle<()>>>,
    events_tx: broadcast::Sender<serde_json::Value>,
    web_backend: WebBackend,
    dlna_backend: DlnaBackend,
    cast_backend: CastBackend,
    miracast_backend: MiracastBackend,
    /// Runs only while Miracast is enabled in the configuration.
    miracast_scan: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// Feeds the device registry; present while discovery runs.
    discovery_tx: tokio::sync::Mutex<Option<mpsc::Sender<DiscoveryEvent>>>,
}

impl DaemonState {
    pub async fn init(paths: AppPaths, config: Config) -> Result<Arc<Self>> {
        paths.ensure_dirs()?;
        let quirks = Arc::new(QuirksRegistry::load_default_and(
            config.quirks.file.as_deref(),
        )?);
        let registry = DeviceRegistry::new();
        let _ = registry.load_from(&paths.devices_file());

        let bind_ip: IpAddr = if config.http.bind == "auto" {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            config
                .http
                .bind
                .parse()
                .map_err(|e| CastError::Config(format!("invalid http.bind: {e}")))?
        };
        let http = start_server(SocketAddr::new(bind_ip, config.http.port)).await?;
        let (events_tx, _) = broadcast::channel(128);

        let web_backend = WebBackend::new();
        let dlna_backend = DlnaBackend::new(Arc::clone(&quirks));
        let cast_backend = CastBackend::new(paths.cert_pins_file());
        let miracast_backend = MiracastBackend::new(config.miracast.p2p_interface.clone());

        let state = Arc::new(Self {
            paths,
            config: RwLock::new(config),
            quirks,
            registry,
            http: Mutex::new(http),
            pipelines: tokio::sync::Mutex::new(HashMap::new()),
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            scan_tasks: tokio::sync::Mutex::new(Vec::new()),
            events_tx,
            web_backend,
            dlna_backend,
            cast_backend,
            miracast_backend,
            miracast_scan: tokio::sync::Mutex::new(None),
            discovery_tx: tokio::sync::Mutex::new(None),
        });

        state.start_discovery().await;
        Ok(state)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<serde_json::Value> {
        self.events_tx.subscribe()
    }

    pub async fn start_discovery(self: &Arc<Self>) {
        let mut tasks = self.scan_tasks.lock().await;
        if !tasks.is_empty() {
            return;
        }
        let (ev_tx, mut ev_rx) = mpsc::channel::<DiscoveryEvent>(64);

        let dlna = self.dlna_backend.clone();
        let tx1 = ev_tx.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(e) = dlna.discover(tx1).await {
                tracing::debug!(error = %e, "DLNA discovery loop ended");
            }
        }));

        let cast = self.cast_backend.clone();
        let tx2 = ev_tx.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(e) = cast.discover(tx2).await {
                tracing::debug!(error = %e, "Cast discovery loop ended");
            }
        }));

        *self.discovery_tx.lock().await = Some(ev_tx);
        if self.config.read().await.miracast.enabled {
            self.start_miracast_scan().await;
        }

        let me = Arc::clone(self);
        tasks.push(tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    DiscoveryEvent::DeviceUp { device, ttl } => {
                        me.registry.upsert(device.clone(), ttl);
                        let _ = me.events_tx.send(serde_json::json!({
                            "type": "DeviceUp",
                            "device": device,
                        }));
                    }
                    DiscoveryEvent::DeviceDown { id } => {
                        me.registry.remove(&id);
                        let _ = me.events_tx.send(serde_json::json!({
                            "type": "DeviceDown",
                            "device_id": id,
                        }));
                    }
                }
            }
        }));
    }

    pub async fn stop_discovery(&self) {
        let mut tasks = self.scan_tasks.lock().await;
        for t in tasks.drain(..) {
            t.abort();
        }
        self.discovery_tx.lock().await.take();
        self.stop_miracast_scan().await;
    }

    async fn start_miracast_scan(&self) {
        let Some(tx) = self.discovery_tx.lock().await.clone() else {
            return;
        };
        let mut scan = self.miracast_scan.lock().await;
        if scan.is_none() {
            let miracast = self.miracast_backend.clone();
            *scan = Some(tokio::spawn(async move {
                miracast.discover(tx).await;
            }));
        }
    }

    async fn stop_miracast_scan(&self) {
        if let Some(scan) = self.miracast_scan.lock().await.take() {
            scan.abort();
        }
    }

    /// Saves a setting and applies it. Returns whether `thiraid` must restart for it to take effect.
    pub async fn set_config(&self, key: &str, value: &str) -> Result<bool> {
        let mut config = self.config.write().await;
        let was_enabled = config.miracast.enabled;
        let mut updated = config.clone();
        updated.set_key(key, value)?;
        let miracast_disabled = was_enabled && !updated.miracast.enabled;
        if miracast_disabled && self.has_session_on(BackendKind::Miracast).await {
            return Err(CastError::InvalidInput(
                "stop the running Miracast session first".into(),
            ));
        }

        // The file may hold edits made since startup, so change only this key in it.
        let path = self.paths.config_file();
        let mut saved = Config::load_from(&path)?;
        saved.set_key(key, value)?;
        saved.save_to(&path)?;
        let now_enabled = updated.miracast.enabled;
        *config = updated;
        drop(config);

        if now_enabled && !was_enabled {
            self.start_miracast_scan().await;
        } else if miracast_disabled {
            self.stop_miracast_scan().await;
            for dev in self.registry.list(Some(BackendKind::Miracast)) {
                self.registry.remove(&dev.id);
            }
        }
        Ok(matches!(key, "http.bind" | "http.port"))
    }

    async fn has_session_on(&self, backend: BackendKind) -> bool {
        let sessions = self.sessions.lock().await;
        sessions.values().any(|s| s.info.backend == backend)
    }

    pub async fn add_manual_device(&self, params: DevicesAddParams) -> Result<Device> {
        let dev = match params.backend {
            BackendKind::Cast => {
                let ip: IpAddr = params.address.parse().map_err(|e| {
                    CastError::InvalidInput(format!("invalid Cast IP `{}`: {e}", params.address))
                })?;
                Device {
                    id: DeviceId::new(BackendKind::Cast, ip.to_string()),
                    name: format!("Cast ({ip})"),
                    backend: BackendKind::Cast,
                    addr: ip,
                    caps: Capabilities {
                        latency: LatencyClass::High,
                        ..Default::default()
                    },
                    meta: serde_json::json!({ "port": 8009, "manual": true }),
                    manual: true,
                }
            }
            BackendKind::Dlna => {
                let client = reqwest::Client::new();
                thirai_discovery::ssdp::fetch_dlna_device(&client, &params.address, true).await?
            }
            BackendKind::Web | BackendKind::Miracast => {
                return Err(CastError::InvalidInput(format!(
                    "manual add not supported for backend {}",
                    params.backend
                )));
            }
        };
        self.registry.upsert(dev.clone(), None);
        let _ = self.registry.save_to(&self.paths.devices_file());
        Ok(dev)
    }

    /// Starts casting. `cancel` abandons the start at any point, including while the user is being
    /// asked what to share or the TV is being connected.
    pub async fn start_cast(
        self: &Arc<Self>,
        params: CastStartParams,
        cancel: &CancellationToken,
    ) -> Result<SessionInfo> {
        let dev = self.registry.resolve(&params.target)?;
        let cfg = self.config.read().await.clone();
        let preset = params.profile.unwrap_or(cfg.general.default_profile);
        let mut requested = StreamProfile::from_preset(preset);
        requested.include_audio = params.audio;

        let profile = match dev.backend {
            BackendKind::Cast => self.cast_backend.negotiate(&dev, &requested),
            BackendKind::Dlna => self.dlna_backend.negotiate(&dev, &requested),
            BackendKind::Web => self.web_backend.negotiate(&dev, &requested),
            BackendKind::Miracast if !cfg.miracast.enabled => {
                return Err(CastError::Backend {
                    backend: "miracast".into(),
                    message: "disabled; run `thirai config set miracast.enabled true`".into(),
                });
            }
            BackendKind::Miracast => self.miracast_backend.negotiate(&requested),
        };

        let (pipeline, handle) = tokio::select! {
            acquired = self.acquire_pipeline(&params.source, &profile, &cfg) => acquired?,
            () = cancel.cancelled() => return Err(cancelled()),
        };
        let token = generate_token();
        let session_id = uuid::Uuid::new_v4().to_string();

        let local_addr = local_ip_for(dev.addr).unwrap_or_else(default_lan_ip);
        let http_port = self.http.lock().expect("http lock").port();

        let manufacturer = dev.meta.get("manufacturer").and_then(|v| v.as_str());
        let model = dev.meta.get("model").and_then(|v| v.as_str());
        let quirk = self.quirks.find(dev.backend, manufacturer, model);
        let ts_content_type = quirk
            .and_then(|q| q.http_content_type.clone())
            .unwrap_or_else(|| "video/mpeg".into());
        let send_content_features = quirk.and_then(|q| q.send_content_features).unwrap_or(true);

        let pin_confirmed = Arc::new(AtomicBool::new(true));
        // Miracast pushes RTP itself, so nothing is exposed over HTTP for it.
        if dev.backend != BackendKind::Miracast {
            let http = self.http.lock().expect("http lock");
            http.registry.register(
                SessionRouteConfig {
                    token: token.clone(),
                    hls_dir: handle.hls_dir().to_path_buf(),
                    ts_provider: Some(Arc::new(TsHubAdapter(handle.ts_hub().clone()))),
                    ttl: Duration::from_secs(cfg.http.token_ttl_minutes * 60),
                    allow_ip: if cfg.http.allow_ip_pinning {
                        Some(dev.addr)
                    } else {
                        None
                    },
                    pin: None,
                    pin_confirmed: Arc::clone(&pin_confirmed),
                    ts_content_type,
                    send_content_features,
                },
                cfg.http.allow_ip_pinning,
            );
        }

        let stream_src = StreamSource {
            session_id: session_id.clone(),
            token: token.clone(),
            local_addr,
            http_port,
            hls_url: format!("http://{local_addr}:{http_port}/s/{token}/live.m3u8"),
            ts_url: format!("http://{local_addr}:{http_port}/s/{token}/live.ts"),
            web_url: format!("http://{local_addr}:{http_port}/r/{token}"),
        };

        let starting = async {
            let active = match dev.backend {
                BackendKind::Cast => {
                    self.cast_backend
                        .start(&dev, stream_src.clone(), &profile)
                        .await?
                }
                BackendKind::Dlna => {
                    self.dlna_backend
                        .start(&dev, stream_src.clone(), &profile)
                        .await?
                }
                BackendKind::Web => {
                    self.web_backend
                        .start(&dev, stream_src.clone(), &profile)
                        .await?
                }
                BackendKind::Miracast => {
                    let hub = handle.ts_hub().clone();
                    let keyframes = handle.clone();
                    let running = handle.clone();
                    let feed = MediaFeed {
                        subscribe: Arc::new(move || hub.subscribe().rx),
                        request_keyframe: Arc::new(move || keyframes.request_keyframe()),
                        set_profile: Arc::new(move |profile| running.set_profile(profile)),
                    };
                    // The TV may have settled for less than was asked for.
                    return self.miracast_backend.start(&dev, feed, &profile).await;
                }
            };
            Ok((active, profile.clone()))
        };
        tokio::pin!(starting);
        let started = tokio::select! {
            result = &mut starting => result,
            interrupted = async {
                tokio::select! {
                    end = pipeline.ended() => end.into_error(),
                    () = cancel.cancelled() => cancelled(),
                }
            } => {
                // Cut the picture first: the TV may already be loading it.
                self.withdraw(&token, &pipeline).await;
                // A TV that was already told to play has to be told to stop. Miracast instead
                // drops its link to the TV, and could wait long for somebody to accept it.
                if dev.backend != BackendKind::Miracast
                    && let Ok(Ok((active, _))) =
                        tokio::time::timeout(INTERRUPTED_START_GRACE, &mut starting).await
                {
                    let _ = active.stop().await;
                }
                tracing::info!(device = %dev.name, "cast interrupted while starting");
                return Err(interrupted);
            }
        };
        let (active, profile) = match started {
            Ok(a) => a,
            Err(e) => {
                self.withdraw(&token, &pipeline).await;
                return Err(e);
            }
        };

        let stream_url = match dev.backend {
            BackendKind::Dlna => stream_src.ts_url.clone(),
            BackendKind::Cast => stream_src.hls_url.clone(),
            BackendKind::Web => stream_src.web_url.clone(),
            BackendKind::Miracast => dev.id.to_string(),
        };

        let info = SessionInfo {
            session_id: session_id.clone(),
            device_id: dev.id.clone(),
            device_name: dev.name.clone(),
            backend: dev.backend,
            state: SessionState::Streaming,
            profile: profile.clone(),
            source: params.source,
            stream_url: stream_url.clone(),
            stats: handle.stats(),
            started_at_unix: now_unix_secs(),
            pin: None,
            pin_confirmed: true,
        };

        tracing::info!(
            session_id = %session_id,
            device = %dev.name,
            backend = %dev.backend,
            url = %redact_tokens(&stream_url),
            "cast session started"
        );

        self.insert_session(
            info.clone(),
            token,
            pipeline,
            active,
            pin_confirmed,
            Some(KeepAwake::hold()),
        )
        .await?;
        Ok(info)
    }

    pub async fn start_web_share(
        self: &Arc<Self>,
        params: WebShareParams,
        cancel: &CancellationToken,
    ) -> Result<WebShareResult> {
        let cfg = self.config.read().await.clone();
        let preset = params.profile.unwrap_or(cfg.general.default_profile);
        let mut profile = StreamProfile::from_preset(preset);
        profile.include_audio = params.audio;

        let (pipeline, handle) = tokio::select! {
            acquired = self.acquire_pipeline(&params.source, &profile, &cfg) => acquired?,
            () = cancel.cancelled() => return Err(cancelled()),
        };
        let token = generate_token();
        let session_id = uuid::Uuid::new_v4().to_string();
        let local_addr = default_lan_ip();
        let http_port = self.http.lock().expect("http lock").port();

        let pin = if cfg.http.require_web_pin {
            Some(generate_pin())
        } else {
            None
        };
        let pin_confirmed = Arc::new(AtomicBool::new(pin.is_none()));

        {
            let http = self.http.lock().expect("http lock");
            http.registry.register(
                SessionRouteConfig {
                    token: token.clone(),
                    hls_dir: handle.hls_dir().to_path_buf(),
                    ts_provider: Some(Arc::new(TsHubAdapter(handle.ts_hub().clone()))),
                    ttl: Duration::from_secs(cfg.http.token_ttl_minutes * 60),
                    allow_ip: None,
                    pin: pin.clone(),
                    pin_confirmed: Arc::clone(&pin_confirmed),
                    ts_content_type: "video/mpeg".into(),
                    send_content_features: false,
                },
                false,
            );
        }

        let url = format!("http://{local_addr}:{http_port}/r/{token}");

        let dev = Device {
            id: DeviceId::new(BackendKind::Web, &session_id),
            name: "Web Receiver".into(),
            backend: BackendKind::Web,
            addr: local_addr,
            caps: Capabilities::default(),
            meta: serde_json::json!({}),
            manual: false,
        };
        let stream_src = StreamSource {
            session_id: session_id.clone(),
            token: token.clone(),
            local_addr,
            http_port,
            hls_url: format!("http://{local_addr}:{http_port}/s/{token}/live.m3u8"),
            ts_url: format!("http://{local_addr}:{http_port}/s/{token}/live.ts"),
            web_url: url.clone(),
        };
        let started = async {
            let qr_svg = render_qr_svg(&url)?;
            let active = self.web_backend.start(&dev, stream_src, &profile).await?;
            Ok((qr_svg, active))
        }
        .await;
        let (qr_svg, active) = match started {
            Ok(v) => v,
            Err(e) => {
                self.withdraw(&token, &pipeline).await;
                return Err(e);
            }
        };

        let info = SessionInfo {
            session_id: session_id.clone(),
            device_id: dev.id,
            device_name: dev.name,
            backend: BackendKind::Web,
            state: SessionState::Streaming,
            profile,
            source: params.source,
            stream_url: url.clone(),
            stats: handle.stats(),
            started_at_unix: now_unix_secs(),
            pin: pin.clone(),
            pin_confirmed: pin.is_none(),
        };

        self.insert_session(
            info,
            token,
            pipeline,
            active,
            pin_confirmed,
            Some(KeepAwake::hold()),
        )
        .await?;

        Ok(WebShareResult {
            session_id,
            url,
            qr_svg,
            pin,
        })
    }

    /// Registers a running session, then starts watching it for receiver-side events.
    /// Fails, after stopping the session, if its pipeline ended before the session was known.
    async fn insert_session(
        self: &Arc<Self>,
        info: SessionInfo,
        token: String,
        pipeline: PipelineLease,
        mut active: Box<dyn ActiveSession>,
        pin_confirmed: Arc<AtomicBool>,
        keep_awake: Option<KeepAwake>,
    ) -> Result<()> {
        let session_id = info.session_id.clone();
        let events = active.events();
        let lease = pipeline.clone();
        {
            let mut sessions = self.sessions.lock().await;
            self.spawn_session_watcher(session_id.clone(), events);
            sessions.insert(
                session_id.clone(),
                ManagedSession {
                    info,
                    token,
                    pipeline,
                    active: Some(active),
                    pin_confirmed,
                    _keep_awake: keep_awake,
                },
            );
        }
        if let Err(e) = lease.check() {
            self.stop_one(&session_id).await;
            return Err(e);
        }
        Ok(())
    }

    /// Undoes what a start set up before its session existed.
    async fn withdraw(&self, token: &str, pipeline: &PipelineLease) {
        self.http
            .lock()
            .expect("http lock")
            .registry
            .unregister(token);
        self.release_pipeline(pipeline).await;
    }

    pub async fn confirm_web_pin(&self, params: WebConfirmPinParams) -> Result<()> {
        let mut sessions = self.sessions.lock().await;
        let sess = sessions
            .get_mut(&params.session_id)
            .ok_or_else(|| CastError::SessionNotFound(params.session_id.clone()))?;
        if let Some(expected) = &sess.info.pin
            && !thirai_core::token::constant_time_eq(expected, params.pin.trim())
        {
            return Err(CastError::InvalidInput("PIN mismatch".into()));
        }
        sess.pin_confirmed.store(true, Ordering::Release);
        sess.info.pin_confirmed = true;
        self.http
            .lock()
            .expect("http lock")
            .registry
            .confirm_pin(&sess.token);
        Ok(())
    }

    pub async fn list_sessions(&self) -> Vec<SessionInfo> {
        let mut sessions = self.sessions.lock().await;
        // Held for as long as a screen picker is open, and listing must not wait for that.
        let pipelines = self.pipelines.try_lock().ok();
        let mut out = Vec::with_capacity(sessions.len());
        for sess in sessions.values_mut() {
            if let Some(p) = pipelines.as_ref().and_then(|p| p.get(&sess.pipeline.key)) {
                sess.info.stats = p.handle.stats();
            }
            sess.info.pin_confirmed = sess.pin_confirmed.load(Ordering::Acquire);
            out.push(sess.info.clone());
        }
        out
    }

    pub async fn update_session(&self, params: CastUpdateParams) -> Result<()> {
        let sessions = self.sessions.lock().await;
        if !sessions.contains_key(&params.session_id) {
            return Err(CastError::SessionNotFound(params.session_id));
        }
        Err(CastError::InvalidInput(
            "changing a running session is not supported yet; stop it and start again".into(),
        ))
    }

    pub async fn stop_sessions(&self, params: CastStopParams) -> Result<usize> {
        let ids: Vec<String> = {
            let sessions = self.sessions.lock().await;
            if params.all {
                sessions.keys().cloned().collect()
            } else if let Some(id) = params.session_id {
                if !sessions.contains_key(&id) {
                    return Err(CastError::SessionNotFound(id));
                }
                vec![id]
            } else if sessions.len() == 1 {
                sessions.keys().cloned().collect()
            } else if sessions.is_empty() {
                return Ok(0);
            } else {
                return Err(CastError::InvalidInput(
                    "multiple active sessions; specify session_id or --all".into(),
                ));
            }
        };

        let mut stopped = 0;
        for id in ids {
            self.stop_one(&id).await;
            stopped += 1;
        }
        Ok(stopped)
    }

    async fn stop_one(&self, session_id: &str) {
        let removed = self.sessions.lock().await.remove(session_id);
        if let Some(mut sess) = removed {
            // The watcher task is not aborted here: it may be the caller, and aborting it would
            // cancel this cleanup and leave capture running. It exits when its events end.
            self.http
                .lock()
                .expect("http lock")
                .registry
                .unregister(&sess.token);
            if let Some(active) = sess.active.take() {
                let _ = active.stop().await;
            }
            self.release_pipeline(&sess.pipeline).await;
            let _ = self.events_tx.send(serde_json::json!({
                "type": "SessionState",
                "session_id": session_id,
                "state": SessionState::Idle,
            }));
        }
    }

    async fn acquire_pipeline(
        self: &Arc<Self>,
        source: &SourceKind,
        profile: &StreamProfile,
        cfg: &Config,
    ) -> Result<(PipelineLease, PipelineHandle)> {
        let key = PipelineKey::new(source, profile.clone());
        // Ask before locking: other casts must stay stoppable while the picker is open.
        let picked = match source {
            SourceKind::Picker => Some(
                thirai_capture::acquire_capture(source, profile.include_audio, cfg, &self.paths)
                    .await?,
            ),
            _ => None,
        };
        let mut guard = self.pipelines.lock().await;
        if let Some(existing) = guard.get_mut(&key) {
            existing.ref_count += 1;
            let lease = PipelineLease {
                key,
                id: existing.id.clone(),
                end: existing.end.subscribe(),
            };
            return Ok((lease, existing.handle.clone()));
        }

        let capture = match picked {
            Some(capture) => capture,
            None => {
                thirai_capture::acquire_capture(source, profile.include_audio, cfg, &self.paths)
                    .await?
            }
        };
        let pipeline_id = uuid::Uuid::new_v4().to_string();
        let hls_dir = self.paths.hls_dir(&pipeline_id);
        let pipeline = MediaPipeline::start(capture, profile, hls_dir, cfg)?;
        let handle = pipeline.handle(profile.clone());

        let mut err_rx = pipeline.error_receiver();
        let mut portal_rx = pipeline.portal_closed_receiver();
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

        let (end_tx, end_rx) = watch::channel(None);
        let lease = PipelineLease {
            key: key.clone(),
            id: pipeline_id.clone(),
            end: end_rx,
        };
        let me = Arc::clone(self);
        let watched = lease.clone();
        tokio::spawn(async move {
            let mut err_done = false;
            let mut portal_done = false;
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    res = err_rx.changed(), if !err_done => {
                        match res {
                            Ok(()) => {
                                let maybe_err = err_rx.borrow().clone();
                                if let Some(err) = maybe_err {
                                    // When sharing is stopped from the desktop, the stream dies
                                    // moments before the portal reports the session closed.
                                    let closed = tokio::time::timeout(
                                        PORTAL_CLOSE_GRACE,
                                        portal_rx.wait_for(|closed| *closed),
                                    )
                                    .await
                                    .is_ok_and(|r| r.is_ok());
                                    if closed {
                                        tracing::info!("screen sharing was stopped from the desktop; ending attached sessions");
                                        me.end_pipeline(&watched, PipelineEnd::SharingStopped).await;
                                        break;
                                    }
                                    tracing::error!(error = %err, "media pipeline errored; tearing down attached sessions");
                                    me.end_pipeline(&watched, PipelineEnd::Failed(err)).await;
                                    break;
                                }
                            }
                            Err(_) => err_done = true,
                        }
                    }
                    res = portal_rx.changed(), if !portal_done => {
                        match res {
                            Ok(()) => {
                                let closed = *portal_rx.borrow();
                                if closed {
                                    tracing::info!("screen sharing was stopped from the desktop; ending attached sessions");
                                    me.end_pipeline(&watched, PipelineEnd::SharingStopped).await;
                                    break;
                                }
                            }
                            Err(_) => portal_done = true,
                        }
                    }
                }
            }
            pipeline.stop();
        });

        guard.insert(
            key,
            SharedPipeline {
                id: pipeline_id,
                handle: handle.clone(),
                ref_count: 1,
                stop_tx: Some(stop_tx),
                end: end_tx,
            },
        );
        Ok((lease, handle))
    }

    async fn release_pipeline(&self, lease: &PipelineLease) {
        let mut guard = self.pipelines.lock().await;
        if let Some(p) = guard.get_mut(&lease.key).filter(|p| p.id == lease.id) {
            p.ref_count = p.ref_count.saturating_sub(1);
            if p.ref_count == 0
                && let Some(mut removed) = guard.remove(&lease.key)
            {
                if let Some(tx) = removed.stop_tx.take() {
                    let _ = tx.send(());
                }
                tracing::info!(pipeline_id = %removed.id, "last consumer detached; pipeline stopped");
            }
        }
    }

    /// Retires a pipeline that ended on its own, along with everything using it.
    async fn end_pipeline(&self, lease: &PipelineLease, reason: PipelineEnd) {
        {
            let mut guard = self.pipelines.lock().await;
            if let Some(p) = guard.get(&lease.key).filter(|p| p.id == lease.id) {
                // Starts still under way have no session yet; this interrupts them.
                p.end.send_replace(Some(reason));
                guard.remove(&lease.key);
            }
        }
        let session_ids: Vec<String> = {
            let sessions = self.sessions.lock().await;
            sessions
                .iter()
                .filter(|(_, s)| s.pipeline.id == lease.id)
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in session_ids {
            self.stop_one(&id).await;
        }
    }

    fn spawn_session_watcher(
        self: &Arc<Self>,
        session_id: String,
        mut events: futures::stream::BoxStream<'static, SessionEvent>,
    ) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(ev) = events.next().await {
                match &ev {
                    SessionEvent::Error(msg) => {
                        tracing::warn!(session_id = %session_id, error = %msg, "session error event");
                    }
                    SessionEvent::Ended => {
                        me.stop_one(&session_id).await;
                        break;
                    }
                    _ => {}
                }
            }
        });
    }

    pub async fn shutdown(&self) {
        self.stop_discovery().await;
        let _ = self
            .stop_sessions(CastStopParams {
                session_id: None,
                all: true,
            })
            .await;
        self.http.lock().expect("http lock").shutdown();
    }
}

/// Answers a start whose client is gone, so nobody reads it.
fn cancelled() -> CastError {
    CastError::InvalidInput("cancelled by the client".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use thirai_core::ProfilePreset;

    /// A DLNA TV that answers its first request only when told to.
    pub(crate) struct SlowTv {
        address: SocketAddr,
        actions: mpsc::UnboundedReceiver<String>,
        ready: watch::Sender<bool>,
    }

    impl SlowTv {
        pub(crate) async fn start() -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (actions_tx, actions) = mpsc::unbounded_channel();
            let (ready, ready_rx) = watch::channel(false);
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let actions = actions_tx.clone();
                    let mut ready = ready_rx.clone();
                    tokio::spawn(async move {
                        let mut request = String::new();
                        let mut chunk = [0; 4096];
                        while !request.contains("</s:Envelope>") {
                            match stream.read(&mut chunk).await {
                                Ok(n) if n > 0 => {
                                    request.push_str(&String::from_utf8_lossy(&chunk[..n]));
                                }
                                _ => return,
                            }
                        }
                        let action = ["SetAVTransportURI", "Play", "Stop"]
                            .into_iter()
                            .find(|a| request.contains(&format!("AVTransport:1#{a}\"")))
                            .unwrap_or("other");
                        if action != "other" {
                            let _ = actions.send(action.to_string());
                        }
                        let _ = ready.wait_for(|ready| *ready).await;
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                            .await;
                    });
                }
            });
            Self {
                address,
                actions,
                ready,
            }
        }

        pub(crate) fn device(&self) -> Device {
            Device {
                id: DeviceId::new(BackendKind::Dlna, "slow"),
                name: "Slow TV".into(),
                backend: BackendKind::Dlna,
                addr: self.address.ip(),
                caps: Capabilities::default(),
                meta: serde_json::json!({
                    "av_transport_url": format!("http://{}/control", self.address),
                }),
                manual: false,
            }
        }

        pub(crate) fn answer(&self) {
            self.ready.send_replace(true);
        }

        pub(crate) async fn next_action(&mut self) -> String {
            tokio::time::timeout(Duration::from_secs(5), self.actions.recv())
                .await
                .expect("the TV was not contacted")
                .unwrap()
        }
    }

    impl DaemonState {
        pub(crate) async fn is_capturing(&self) -> bool {
            !self.pipelines.lock().await.is_empty()
        }
    }

    pub(crate) async fn within_a_second(work: impl Future<Output = ()>) {
        tokio::time::timeout(Duration::from_secs(1), work)
            .await
            .expect("took longer than a second");
    }

    fn test_cast(tv: &SlowTv) -> CastStartParams {
        CastStartParams {
            target: tv.device().id.0,
            source: SourceKind::Test,
            profile: Some(ProfilePreset::Compat),
            audio: false,
        }
    }

    /// What the pipeline watcher does when GNOME reports that sharing was stopped.
    async fn stop_sharing_from_the_desktop(state: &DaemonState) {
        let lease = {
            let pipelines = state.pipelines.lock().await;
            let (key, pipeline) = pipelines.iter().next().unwrap();
            PipelineLease {
                key: key.clone(),
                id: pipeline.id.clone(),
                end: pipeline.end.subscribe(),
            }
        };
        state
            .end_pipeline(&lease, PipelineEnd::SharingStopped)
            .await;
    }

    #[tokio::test]
    async fn stopping_from_the_desktop_while_connecting_ends_the_start() {
        let (state, root) = isolated_state().await;
        let mut tv = SlowTv::start().await;
        state.registry.upsert(tv.device(), None);

        let starting = tokio::spawn({
            let (state, params) = (Arc::clone(&state), test_cast(&tv));
            async move { state.start_cast(params, &CancellationToken::new()).await }
        });
        assert_eq!(tv.next_action().await, "SetAVTransportURI");
        stop_sharing_from_the_desktop(&state).await;
        assert!(!state.is_capturing().await);
        tv.answer();

        let result = starting.await.unwrap();
        assert!(matches!(result, Err(CastError::CaptureDenied)));
        assert_eq!(tv.next_action().await, "Play");
        assert_eq!(tv.next_action().await, "Stop");
        assert!(state.list_sessions().await.is_empty());

        // A new cast gets a live pipeline, not the one that ended.
        state
            .start_cast(test_cast(&tv), &CancellationToken::new())
            .await
            .unwrap();
        assert!(state.is_capturing().await);
        assert_eq!(state.list_sessions().await.len(), 1);

        stop_sharing_from_the_desktop(&state).await;
        assert!(state.list_sessions().await.is_empty());
        assert!(!state.is_capturing().await);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Daemon state in its own directory, on loopback, with discovery off.
    pub(crate) async fn isolated_state() -> (Arc<DaemonState>, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("thiraid-test-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            runtime_dir: root.join("run"),
        };
        let mut config = Config::default();
        config.http.bind = "127.0.0.1".into();
        config.http.port = 0;
        let state = DaemonState::init(paths, config).await.unwrap();
        state.stop_discovery().await;
        (state, root)
    }

    #[tokio::test]
    async fn setting_changes_apply_live_and_keep_other_edits_to_the_file() {
        let (state, root) = isolated_state().await;
        let path = state.paths.config_file();
        // Edited by hand while the daemon runs.
        let mut on_disk = Config::default();
        on_disk
            .set_key("general.default_profile", "lowlat")
            .unwrap();
        on_disk.save_to(&path).unwrap();

        assert!(!state.set_config("miracast.enabled", "true").await.unwrap());
        assert!(state.config.read().await.miracast.enabled);
        let saved = Config::load_from(&path).unwrap();
        assert!(saved.miracast.enabled);
        assert_eq!(saved.general.default_profile, ProfilePreset::LowLat);

        assert!(state.set_config("http.port", "9000").await.unwrap());
        assert!(state.set_config("miracast.enabled", "maybe").await.is_err());
        assert!(state.config.read().await.miracast.enabled);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Receiver session whose `stop` yields to the runtime, like a real network round-trip.
    struct SlowStopSession {
        stopped: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ActiveSession for SlowStopSession {
        async fn stop(self: Box<Self>) -> Result<()> {
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.stopped.store(true, Ordering::Release);
            Ok(())
        }

        fn events(&mut self) -> BoxStream<'static, SessionEvent> {
            futures::stream::iter([SessionEvent::Ended]).boxed()
        }
    }

    #[tokio::test]
    async fn receiver_initiated_end_releases_capture_pipeline() {
        let (state, root) = isolated_state().await;
        let config = state.config.read().await.clone();

        let source = SourceKind::Test;
        let mut profile = StreamProfile::from_preset(ProfilePreset::Compat);
        profile.width = 320;
        profile.height = 240;
        let (pipeline, handle) = state
            .acquire_pipeline(&source, &profile, &config)
            .await
            .unwrap();
        let hls_dir = handle.hls_dir().to_path_buf();
        assert!(hls_dir.exists());

        let session_id = "session-under-test".to_string();
        let stopped = Arc::new(AtomicBool::new(false));
        let info = SessionInfo {
            session_id: session_id.clone(),
            device_id: DeviceId::new(BackendKind::Dlna, "mock"),
            device_name: "Mock".into(),
            backend: BackendKind::Dlna,
            state: SessionState::Streaming,
            profile,
            source,
            stream_url: String::new(),
            stats: handle.stats(),
            started_at_unix: now_unix_secs(),
            pin: None,
            pin_confirmed: true,
        };
        state
            .insert_session(
                info,
                generate_token(),
                pipeline,
                Box::new(SlowStopSession {
                    stopped: Arc::clone(&stopped),
                }),
                Arc::new(AtomicBool::new(true)),
                None,
            )
            .await
            .unwrap();

        // The receiver ends the session on its own: capture must stop with it.
        let released = tokio::time::timeout(Duration::from_secs(5), async {
            while hls_dir.exists() || !state.pipelines.lock().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;

        assert!(state.sessions.lock().await.is_empty());
        assert!(
            released.is_ok(),
            "capture pipeline leaked after session end"
        );
        assert!(
            stopped.load(Ordering::Acquire),
            "receiver was never stopped"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
