//! HTTP media and web-receiver server (`axum`).
//!
//! Serves HLS playlists/segments, live MPEG-TS streams for DLNA renderers, and the browser
//! receiver page behind unguessable 128-bit session tokens.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use thirai_core::token::constant_time_eq;
use thirai_core::{CastError, Result};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::cors::CorsLayer;

const RECEIVER_HTML: &str = include_str!("../../../web/receiver/index.html");
/// Bundled so the receiver page works offline and loads no third-party code.
const HLS_JS: &str = include_str!("../../../web/receiver/hls.min.js");

/// Abstract MPEG-TS stream subscription returned to HTTP clients.
pub struct TsStream {
    pub initial_gop: Bytes,
    pub rx: broadcast::Receiver<Bytes>,
}

/// Implemented by `thirai-media::TsHub` adapters so `thirai-http` has no C media dependency.
pub trait TsStreamProvider: Send + Sync {
    fn subscribe(&self) -> TsStream;
}

#[derive(Clone)]
pub struct SessionRouteConfig {
    pub token: String,
    pub hls_dir: PathBuf,
    pub ts_provider: Option<Arc<dyn TsStreamProvider>>,
    pub ttl: Duration,
    pub allow_ip: Option<IpAddr>,
    pub pin: Option<String>,
    pub pin_confirmed: Arc<AtomicBool>,
    pub ts_content_type: String,
    pub send_content_features: bool,
}

#[derive(Clone)]
struct RegisteredSession {
    cfg: SessionRouteConfig,
    created_at: Instant,
    pinned_client_ip: Arc<RwLock<Option<IpAddr>>>,
    pin_ip_locking: bool,
}

impl RegisteredSession {
    fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= self.cfg.ttl
    }

    fn is_authorized(&self, peer_ip: IpAddr) -> bool {
        if let Some(expected) = self.cfg.allow_ip
            && peer_ip != expected
        {
            return false;
        }
        if self.pin_ip_locking {
            let mut guard = self.pinned_client_ip.write().expect("ip lock poisoned");
            match *guard {
                Some(ip) if ip != peer_ip => return false,
                None => *guard = Some(peer_ip),
                Some(_) => {}
            }
        }
        true
    }

    fn is_pin_satisfied(&self) -> bool {
        self.cfg.pin.is_none() || self.cfg.pin_confirmed.load(Ordering::Acquire)
    }
}

#[derive(Clone, Default)]
pub struct HttpRegistry {
    sessions: Arc<RwLock<HashMap<String, RegisteredSession>>>,
}

impl HttpRegistry {
    pub fn register(&self, cfg: SessionRouteConfig, pin_ip_locking: bool) {
        let mut map = self.sessions.write().expect("http registry poisoned");
        map.insert(
            cfg.token.clone(),
            RegisteredSession {
                cfg,
                created_at: Instant::now(),
                pinned_client_ip: Arc::new(RwLock::new(None)),
                pin_ip_locking,
            },
        );
    }

    pub fn unregister(&self, token: &str) {
        let mut map = self.sessions.write().expect("http registry poisoned");
        map.remove(token);
    }

    pub fn confirm_pin(&self, token: &str) -> bool {
        let map = self.sessions.read().expect("http registry poisoned");
        if let Some(sess) = map.get(token) {
            sess.cfg.pin_confirmed.store(true, Ordering::Release);
            return true;
        }
        false
    }

    fn lookup(&self, token: &str) -> Option<RegisteredSession> {
        let map = self.sessions.read().expect("http registry poisoned");
        // Constant-time comparison across registered tokens.
        let mut found: Option<RegisteredSession> = None;
        for (k, v) in map.iter() {
            if constant_time_eq(k, token) {
                found = Some(v.clone());
            }
        }
        found.filter(|s| !s.is_expired())
    }
}

#[derive(Clone)]
struct AppState {
    registry: HttpRegistry,
}

pub struct HttpServerHandle {
    pub local_addr: SocketAddr,
    pub registry: HttpRegistry,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl HttpServerHandle {
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for HttpServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub async fn start_server(bind_addr: SocketAddr) -> Result<HttpServerHandle> {
    let registry = HttpRegistry::default();
    let state = AppState {
        registry: registry.clone(),
    };

    let router = build_router(state);
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| CastError::Http(format!("failed to bind {bind_addr}: {e}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| CastError::Http(format!("local_addr failed: {e}")))?;

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let svc = router.into_make_service_with_connect_info::<SocketAddr>();
        if let Err(e) = axum::serve(listener, svc)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
        {
            tracing::error!(error = %e, "HTTP server exited with error");
        }
    });

    tracing::info!(%local_addr, "HTTP server listening");
    Ok(HttpServerHandle {
        local_addr,
        registry,
        shutdown_tx: Some(shutdown_tx),
    })
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route(
            "/s/{token}/{file}",
            get(serve_stream_file).head(serve_stream_file),
        )
        .route("/r/{token}", get(serve_receiver_page))
        .route("/static/hls.min.js", get(serve_hls_js))
        .route("/r/{token}/status", get(serve_receiver_status))
        .route("/r/{token}/pin", post(submit_receiver_pin))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn serve_hls_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "max-age=86400"),
        ],
        HLS_JS,
    )
}

async fn serve_receiver_page(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    if state.registry.lookup(&token).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    Html(RECEIVER_HTML).into_response()
}

#[derive(Serialize)]
struct ReceiverStatus {
    hls_ready: bool,
    pin_required: bool,
    pin_confirmed: bool,
    hls_url: String,
}

async fn serve_receiver_status(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Response {
    let Some(sess) = state.registry.lookup(&token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let hls_ready = sess.cfg.hls_dir.join("live.m3u8").exists();
    Json(ReceiverStatus {
        hls_ready,
        pin_required: sess.cfg.pin.is_some(),
        pin_confirmed: sess.is_pin_satisfied(),
        hls_url: format!("/s/{token}/live.m3u8"),
    })
    .into_response()
}

#[derive(Deserialize)]
struct PinSubmit {
    pin: String,
}

async fn submit_receiver_pin(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Json(body): Json<PinSubmit>,
) -> Response {
    let Some(sess) = state.registry.lookup(&token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(expected) = &sess.cfg.pin else {
        return Json(serde_json::json!({ "ok": true })).into_response();
    };
    if constant_time_eq(expected, body.pin.trim()) {
        sess.cfg.pin_confirmed.store(true, Ordering::Release);
        Json(serde_json::json!({ "ok": true })).into_response()
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

async fn serve_stream_file(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    headers: HeaderMap,
    Path((token, file)): Path<(String, String)>,
) -> Response {
    let Some(sess) = state.registry.lookup(&token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !sess.is_authorized(peer.ip()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !sess.is_pin_satisfied() {
        return StatusCode::FORBIDDEN.into_response();
    }

    if file == "live.ts" || file == "stream.ts" {
        return serve_live_ts(&sess, method, &headers);
    }

    if file == "live.m3u8" {
        let playlist_path = sess.cfg.hls_dir.join("live.m3u8");
        let Ok(bytes) = tokio::fs::read(&playlist_path).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return build_hls_response(method, "application/vnd.apple.mpegurl", bytes);
    }

    if is_safe_segment_name(&file) {
        let seg_path = sess.cfg.hls_dir.join(&file);
        let Ok(bytes) = tokio::fs::read(&seg_path).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return build_hls_response(method, "video/mp2t", bytes);
    }

    StatusCode::NOT_FOUND.into_response()
}

fn build_hls_response(method: Method, content_type: &'static str, body: Vec<u8>) -> Response {
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .header(header::CONTENT_LENGTH, body.len());

    let resp_body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    };
    builder
        .body(resp_body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn serve_live_ts(sess: &RegisteredSession, method: Method, req_headers: &HeaderMap) -> Response {
    let header = |name: &str| req_headers.get(name).and_then(|v| v.to_str().ok());
    tracing::debug!(
        %method,
        user_agent = header("user-agent"),
        range = header("range"),
        transfer_mode = header("transfermode.dlna.org"),
        "live stream requested"
    );
    let Some(provider) = &sess.cfg.ts_provider else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, sess.cfg.ts_content_type.as_str())
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header(
            HeaderName::from_static("transfermode.dlna.org"),
            HeaderValue::from_static("Streaming"),
        );

    if sess.cfg.send_content_features {
        builder = builder.header(
            HeaderName::from_static("contentfeatures.dlna.org"),
            HeaderValue::from_static(thirai_core::DLNA_LIVE_TS_FEATURES),
        );
    }

    if method == Method::HEAD {
        // An empty body would add `content-length: 0`, and TVs that check first (seen on a Samsung
        // AU7600) then report an error instead of playing. A body of unknown length adds nothing.
        let unknown_length = futures::stream::pending::<std::io::Result<Bytes>>();
        return builder
            .body(Body::from_stream(unknown_length))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let sub = provider.subscribe();
    let initial = if sub.initial_gop.is_empty() {
        futures::stream::empty().boxed()
    } else {
        futures::stream::once(futures::future::ready(Ok::<Bytes, std::io::Error>(
            sub.initial_gop,
        )))
        .boxed()
    };

    let live = BroadcastStream::new(sub.rx).filter_map(|res| async move {
        match res {
            Ok(bytes) => Some(Ok::<Bytes, std::io::Error>(bytes)),
            Err(_) => None, // lagged consumer skips to next live chunk
        }
    });

    let stream = initial.chain(live);
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn is_safe_segment_name(name: &str) -> bool {
    name.starts_with("seg_")
        && name.ends_with(".ts")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use tokio::sync::broadcast;

    struct DummyTsProvider;
    impl TsStreamProvider for DummyTsProvider {
        fn subscribe(&self) -> TsStream {
            let (tx, rx) = broadcast::channel(4);
            let _ = tx.send(Bytes::from_static(b"LIVE_CHUNK"));
            TsStream {
                initial_gop: Bytes::from_static(b"GOP_HEAD"),
                rx,
            }
        }
    }

    #[tokio::test]
    async fn unknown_token_returns_404_and_known_serves_hls_with_cors() {
        let dir = std::env::temp_dir().join(format!("thirai-http-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("live.m3u8"), "#EXTM3U\n").unwrap();

        let srv = start_server("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let token = thirai_core::token::generate_token();
        srv.registry.register(
            SessionRouteConfig {
                token: token.clone(),
                hls_dir: dir.clone(),
                ts_provider: Some(Arc::new(DummyTsProvider)),
                ttl: Duration::from_secs(60),
                allow_ip: None,
                pin: None,
                pin_confirmed: Arc::new(AtomicBool::new(true)),
                ts_content_type: "video/mpeg".into(),
                send_content_features: true,
            },
            false,
        );

        let port = srv.port();
        // Verify router directly via reqwest-like TCP or hyper/tokio HTTP? Let's use raw TcpStream HTTP/1.1 test or std!
        let addr = format!("127.0.0.1:{port}");
        let resp_404 = raw_http_get(&addr, "/s/00000000000000000000000000000000/live.m3u8").await;
        assert!(resp_404.starts_with("HTTP/1.1 404"));

        let resp_ok = raw_http_get(&addr, &format!("/s/{token}/live.m3u8")).await;
        assert!(resp_ok.starts_with("HTTP/1.1 200"));
        assert!(resp_ok.contains("access-control-allow-origin: *"));
        assert!(resp_ok.contains("#EXTM3U"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_stream_never_claims_a_length() {
        let srv = start_server("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let token = thirai_core::token::generate_token();
        srv.registry.register(
            SessionRouteConfig {
                token: token.clone(),
                hls_dir: std::env::temp_dir(),
                ts_provider: Some(Arc::new(DummyTsProvider)),
                ttl: Duration::from_secs(60),
                allow_ip: None,
                pin: None,
                pin_confirmed: Arc::new(AtomicBool::new(true)),
                ts_content_type: "video/mpeg".into(),
                send_content_features: true,
            },
            false,
        );

        let addr = format!("127.0.0.1:{}", srv.port());
        let resp = raw_http_get(&addr, &format!("/s/{token}/live.ts")).await;
        assert!(resp.contains(" 200 OK\r\n"), "{resp}");
        assert!(!resp.contains("content-length"), "{resp}");
        assert!(resp.contains(thirai_core::DLNA_LIVE_TS_FEATURES), "{resp}");
        assert!(resp.contains("GOP_HEAD"), "{resp}");

        let head = raw_http(&addr, "HEAD", &format!("/s/{token}/live.ts")).await;
        assert!(head.contains(" 200 OK\r\n"), "{head}");
        assert!(!head.contains("content-length"), "{head}");
    }

    #[tokio::test]
    async fn receiver_page_uses_only_bundled_scripts() {
        assert!(!RECEIVER_HTML.contains("src=\"http"));
        assert!(RECEIVER_HTML.contains("src=\"/static/hls.min.js\""));

        let srv = start_server("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = format!("127.0.0.1:{}", srv.port());
        let resp = raw_http_get(&addr, "/static/hls.min.js").await;
        assert!(resp.starts_with("HTTP/1.1 200"));
        assert!(resp.contains("content-type: text/javascript"));
        assert!(resp.ends_with(HLS_JS));
    }

    #[tokio::test]
    async fn pin_gate_blocks_until_confirmed() {
        let dir = std::env::temp_dir().join(format!("thirai-http-pin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("live.m3u8"), "#EXTM3U\n").unwrap();

        let srv = start_server("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let token = thirai_core::token::generate_token();
        let confirmed = Arc::new(AtomicBool::new(false));
        srv.registry.register(
            SessionRouteConfig {
                token: token.clone(),
                hls_dir: dir.clone(),
                ts_provider: None,
                ttl: Duration::from_secs(60),
                allow_ip: None,
                pin: Some("4242".into()),
                pin_confirmed: Arc::clone(&confirmed),
                ts_content_type: "video/mpeg".into(),
                send_content_features: false,
            },
            false,
        );

        let addr = format!("127.0.0.1:{}", srv.port());
        let blocked = raw_http_get(&addr, &format!("/s/{token}/live.m3u8")).await;
        assert!(blocked.starts_with("HTTP/1.1 403"));

        assert!(srv.registry.confirm_pin(&token));
        let allowed = raw_http_get(&addr, &format!("/s/{token}/live.m3u8")).await;
        assert!(allowed.starts_with("HTTP/1.1 200"));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = to_bytes(Body::empty(), 1).await;
    }

    async fn raw_http_get(addr: &str, path: &str) -> String {
        raw_http(addr, "GET", path).await
    }

    async fn raw_http(addr: &str, method: &str, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://receiver.local\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }
}
