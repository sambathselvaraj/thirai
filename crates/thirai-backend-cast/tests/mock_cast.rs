use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use thirai_backend_cast::CastBackend;
use thirai_backend_cast::proto::{
    CastMessage, DEFAULT_MEDIA_RECEIVER_APP_ID, NS_CONNECTION, NS_MEDIA, NS_RECEIVER, read_frame,
    write_frame,
};
use thirai_core::{
    Backend, BackendKind, Capabilities, CastError, Device, DeviceId, StreamProfile, StreamSource,
};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

#[tokio::test]
async fn cast_backend_connects_launches_loads_and_stops_against_mock_tls_receiver() {
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let cert_der = CertificateDer::from(cert.cert);
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();

    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();

        // 1. Expect CONNECT to receiver-0
        let m1 = read_frame(&mut tls).await.unwrap();
        assert_eq!(m1.namespace, NS_CONNECTION);
        assert_eq!(m1.destination_id, "receiver-0");

        // 2. Expect LAUNCH CC1AD845
        let m2 = read_frame(&mut tls).await.unwrap();
        assert_eq!(m2.namespace, NS_RECEIVER);
        assert!(
            m2.payload_utf8
                .as_deref()
                .unwrap()
                .contains(DEFAULT_MEDIA_RECEIVER_APP_ID)
        );

        let status = serde_json::json!({
            "type": "RECEIVER_STATUS",
            "requestId": 1,
            "status": {
                "applications": [{
                    "appId": DEFAULT_MEDIA_RECEIVER_APP_ID,
                    "sessionId": "sess-123",
                    "transportId": "app-transport-1"
                }]
            }
        });
        write_frame(
            &mut tls,
            &CastMessage::json("receiver-0", "sender-0", NS_RECEIVER, &status.to_string()),
        )
        .await
        .unwrap();

        // 3. Expect CONNECT to app-transport-1
        let m3 = read_frame(&mut tls).await.unwrap();
        assert_eq!(m3.namespace, NS_CONNECTION);
        assert_eq!(m3.destination_id, "app-transport-1");

        // 4. Expect LOAD with HLS URL
        let m4 = read_frame(&mut tls).await.unwrap();
        assert_eq!(m4.namespace, NS_MEDIA);
        let load_json: serde_json::Value =
            serde_json::from_str(m4.payload_utf8.as_deref().unwrap()).unwrap();
        assert_eq!(load_json["type"], "LOAD");
        assert_eq!(load_json["media"]["contentType"], "application/x-mpegURL");

        // 5. Expect STOP before closing
        loop {
            let next = read_frame(&mut tls).await.unwrap();
            if next.namespace == NS_RECEIVER
                && next
                    .payload_utf8
                    .as_deref()
                    .is_some_and(|p| p.contains("\"STOP\""))
            {
                break;
            }
        }
    });

    let pin_path = std::env::temp_dir().join(format!("cast-pins-test-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&pin_path);
    let backend = CastBackend::new(pin_path.clone());

    let dev = Device {
        id: DeviceId::new(BackendKind::Cast, "mock-cc"),
        name: "Mock Chromecast".into(),
        backend: BackendKind::Cast,
        addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        caps: Capabilities::default(),
        meta: serde_json::json!({ "port": port }),
        manual: true,
    };

    let src = StreamSource {
        session_id: "s1".into(),
        token: "tok".into(),
        local_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 8080,
        hls_url: "http://127.0.0.1:8080/s/tok/live.m3u8".into(),
        ts_url: "http://127.0.0.1:8080/s/tok/live.ts".into(),
        web_url: "http://127.0.0.1:8080/r/tok".into(),
    };

    let session = backend
        .start(&dev, src, &StreamProfile::default())
        .await
        .unwrap();
    session.stop().await.unwrap();
    server_task.await.unwrap();
    assert!(pin_path.exists());
    let _ = std::fs::remove_file(&pin_path);
}

#[tokio::test]
async fn explains_an_unreachable_tv_without_technical_details() {
    // Bound and dropped, so nothing listens there.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let device = Device {
        id: DeviceId::new(BackendKind::Cast, "gone"),
        name: "Hall TV".into(),
        backend: BackendKind::Cast,
        addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        caps: Capabilities::default(),
        meta: serde_json::json!({ "port": port, "fullname": "gone._googlecast._tcp.local." }),
        manual: false,
    };
    let source = StreamSource {
        session_id: "s".into(),
        token: "t".into(),
        local_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 1,
        hls_url: String::new(),
        ts_url: String::new(),
        web_url: String::new(),
    };
    let pins = std::env::temp_dir().join(format!("cast-unreachable-{port}.json"));
    let result = CastBackend::new(pins)
        .start(&device, source, &StreamProfile::default())
        .await;
    let Err(CastError::Backend { message, .. }) = result else {
        panic!("connecting to a closed port must fail with a backend error");
    };
    assert!(message.starts_with("Hall TV isn't answering."), "{message}");
    assert!(!message.contains("os error") && !message.contains("127.0.0.1"));
}
