use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Router, response::IntoResponse};
use bytes::Bytes;
use futures::StreamExt;
use thirai_backend_dlna::DlnaBackend;
use thirai_core::{
    Backend, BackendKind, Capabilities, Device, DeviceId, QuirksRegistry, SessionEvent,
    StreamProfile, StreamSource,
};
use thirai_http::{SessionRouteConfig, TsStream, TsStreamProvider, start_server};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, broadcast};

#[derive(Clone, Default)]
struct MockState {
    actions: Arc<Mutex<Vec<(String, String)>>>,
}

async fn soap_handler(
    State(state): State<MockState>,
    headers: HeaderMap,
    body: String,
) -> impl IntoResponse {
    let action = headers
        .get("SOAPACTION")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    state.actions.lock().await.push((action.clone(), body));

    if action.contains("GetTransportInfo") {
        return (
            StatusCode::OK,
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><u:GetTransportInfoResponse xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><CurrentTransportState>PLAYING</CurrentTransportState></u:GetTransportInfoResponse></s:Body></s:Envelope>",
        );
    }
    (
        StatusCode::OK,
        "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body/></s:Envelope>",
    )
}

struct DummyTs;
impl TsStreamProvider for DummyTs {
    fn subscribe(&self) -> TsStream {
        let (tx, rx) = broadcast::channel(4);
        let _ = tx.send(Bytes::from_static(b"TS_PAYLOAD"));
        TsStream {
            initial_gop: Bytes::from_static(b"PAT_PMT_IDR"),
            rx,
        }
    }
}

#[tokio::test]
async fn dlna_backend_sends_soap_sequence_and_serves_ts_stream() {
    let mock_state = MockState::default();
    let app = Router::new()
        .route("/upnp/control/AVTransport1", post(soap_handler))
        .with_state(mock_state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let http_srv = start_server("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let token = thirai_core::token::generate_token();
    let tmp_dir = std::env::temp_dir().join(format!("thirai-dlna-test-{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    http_srv.registry.register(
        SessionRouteConfig {
            token: token.clone(),
            hls_dir: tmp_dir.clone(),
            ts_provider: Some(Arc::new(DummyTs)),
            ttl: Duration::from_secs(60),
            allow_ip: None,
            pin: None,
            pin_confirmed: Arc::new(AtomicBool::new(true)),
            ts_content_type: "video/mpeg".into(),
            send_content_features: true,
        },
        false,
    );

    let quirks = Arc::new(QuirksRegistry::load_default_and(None).unwrap());
    let backend = DlnaBackend::new(quirks);

    let dev = Device {
        id: DeviceId::new(BackendKind::Dlna, "mock-samsung"),
        name: "Mock Samsung".into(),
        backend: BackendKind::Dlna,
        addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        caps: Capabilities::default(),
        meta: serde_json::json!({
            "manufacturer": "Samsung Electronics",
            "model": "UE55TU7000",
            "av_transport_url": format!("http://{mock_addr}/upnp/control/AVTransport1"),
        }),
        manual: true,
    };

    let src = StreamSource {
        session_id: "s1".into(),
        token: token.clone(),
        local_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: http_srv.port(),
        hls_url: format!("http://127.0.0.1:{}/s/{token}/live.m3u8", http_srv.port()),
        ts_url: format!("http://127.0.0.1:{}/s/{token}/live.ts", http_srv.port()),
        web_url: format!("http://127.0.0.1:{}/r/{token}", http_srv.port()),
    };

    let session = backend
        .start(&dev, src.clone(), &StreamProfile::default())
        .await
        .unwrap();

    // Verify DLNA renderer can HEAD the live TS endpoint with DLNA headers
    let client = reqwest::Client::new();
    let head_resp = client.head(&src.ts_url).send().await.unwrap();
    assert_eq!(head_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        head_resp
            .headers()
            .get("transfermode.dlna.org")
            .and_then(|v| v.to_str().ok()),
        Some("Streaming")
    );
    assert!(
        head_resp
            .headers()
            .get("contentfeatures.dlna.org")
            .is_some()
    );

    session.stop().await.unwrap();

    let recorded = mock_state.actions.lock().await;
    assert!(recorded[0].0.contains("SetAVTransportURI"));
    assert!(recorded[0].1.contains("DIDL-Lite"));
    assert!(recorded[1].0.contains("Play"));
    assert!(recorded.iter().any(|(a, _)| a.contains("Stop")));

    let _ = std::fs::remove_dir_all(&tmp_dir);
    let _ = Body::empty();
}

#[tokio::test]
async fn session_ends_when_the_tv_stops_responding() {
    // `Connection: close` keeps the client from reusing a connection the closed listener left.
    let app = Router::new().route(
        "/control",
        post(|| async { ([("connection", "close")], "<ok/>") }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let backend = DlnaBackend::new(Arc::new(QuirksRegistry::load_default_and(None).unwrap()));
    let dev = Device {
        id: DeviceId::new(BackendKind::Dlna, "mock"),
        name: "Mock".into(),
        backend: BackendKind::Dlna,
        addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        caps: Capabilities::default(),
        meta: serde_json::json!({ "av_transport_url": format!("http://{addr}/control") }),
        manual: true,
    };
    let src = StreamSource {
        session_id: "s1".into(),
        token: "t".into(),
        local_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 1,
        hls_url: String::new(),
        ts_url: "http://127.0.0.1:1/live.ts".into(),
        web_url: String::new(),
    };
    let mut session = backend
        .start(&dev, src, &StreamProfile::default())
        .await
        .unwrap();
    let mut events = session.events();

    tv.abort();
    let mut failed = false;
    let ended = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = events.next().await {
            match event {
                SessionEvent::Error(_) => failed = true,
                SessionEvent::Ended => return true,
                _ => {}
            }
        }
        false
    })
    .await;
    assert_eq!(ended, Ok(true));
    assert!(failed, "the loss is reported as an error");
}
