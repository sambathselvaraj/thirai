//! Drives the WFD source against a scripted TV over loopback (no Wi-Fi Direct needed).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use thirai_backend_miracast::MiracastBackend;
use thirai_backend_miracast::rtsp::Channel;
use thirai_backend_miracast::session::{MediaFeed, negotiate};
use thirai_core::{CastError, ProfilePreset, SessionEvent, StreamProfile};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{broadcast, mpsc, oneshot};

const FULL_CEA: &str = "00 00 01 04 000001ff 00000000 00000000 00 0000 0000 00 none none";
const HD_ONLY: &str = "00 00 01 01 00000021 00000000 00000000 00 0000 0000 00 none none";
const VGA_ONLY: &str = "00 00 01 01 00000001 00000000 00000000 00 0000 0000 00 none none";

fn profile() -> StreamProfile {
    MiracastBackend::new("auto").negotiate(&StreamProfile::default())
}

/// Plays the TV's half of M1-M7 and returns the M4 body it was sent.
async fn sink_handshake(tv: &mut Channel, rtp_port: u16, video: &str) -> Option<String> {
    let m1 = tv.read().await.unwrap();
    assert_eq!(m1.method(), "OPTIONS");
    assert_eq!(m1.header("Require"), Some("org.wfa.wfd1.0"));
    tv.reply_ok(
        &m1,
        &[("Public", "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER")],
    )
    .await
    .unwrap();
    tv.request("OPTIONS *", &[("Require", "org.wfa.wfd1.0")], "")
        .await
        .unwrap();
    assert!(
        tv.read()
            .await
            .unwrap()
            .header("Public")
            .unwrap()
            .contains("PLAY")
    );

    let m3 = tv.read().await.unwrap();
    assert_eq!(m3.method(), "GET_PARAMETER");
    let caps = format!(
        "wfd_video_formats: {video}\r\nwfd_audio_codecs: LPCM 00000003 00, AAC 00000001 00\r\nwfd_client_rtp_ports: RTP/AVP/UDP;unicast {rtp_port} 0 mode=play\r\n"
    );
    tv.reply_ok_with_body(&m3, &caps).await.unwrap();

    let m4 = tv.read().await.ok()?;
    tv.reply_ok(&m4, &[]).await.unwrap();
    let m5 = tv.read().await.unwrap();
    assert_eq!(m5.param("wfd_trigger_method"), Some("SETUP"));
    tv.reply_ok(&m5, &[]).await.unwrap();

    let transport = format!("RTP/AVP/UDP;unicast;client_port={rtp_port}");
    tv.request(
        "SETUP rtsp://x/wfd1.0/streamid=0",
        &[("Transport", &transport)],
        "",
    )
    .await
    .unwrap();
    let session = tv
        .read()
        .await
        .unwrap()
        .header("Session")
        .unwrap()
        .to_string();
    let id = session.split(';').next().unwrap();
    tv.request("PLAY rtsp://x/wfd1.0/streamid=0", &[("Session", id)], "")
        .await
        .unwrap();
    assert_eq!(tv.read().await.unwrap().status(), Some(200));
    Some(m4.body)
}

struct Fixture {
    ts_tx: broadcast::Sender<Bytes>,
    keyframes: Arc<AtomicUsize>,
    feed: MediaFeed,
}

fn fixture() -> Fixture {
    let (ts_tx, _) = broadcast::channel(64);
    let keyframes = Arc::new(AtomicUsize::new(0));
    let (tx, kf) = (ts_tx.clone(), Arc::clone(&keyframes));
    Fixture {
        ts_tx,
        keyframes,
        feed: MediaFeed {
            subscribe: Arc::new(move || tx.subscribe()),
            request_keyframe: Arc::new(move || {
                kf.fetch_add(1, Ordering::SeqCst);
            }),
            set_profile: Arc::new(|_| {}),
        },
    }
}

#[tokio::test]
async fn negotiates_streams_rtp_and_ends_on_teardown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let rtp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let rtp_port = rtp.local_addr().unwrap().port();

    let tv = tokio::spawn(async move {
        let mut tv = Channel::new(TcpStream::connect(addr).await.unwrap());
        let m4 = sink_handshake(&mut tv, rtp_port, FULL_CEA).await.unwrap();
        (tv, m4)
    });
    let sink = negotiate(listener, &profile()).await.unwrap();
    let (mut tv, m4) = tv.await.unwrap();
    assert!(m4.contains("wfd_video_formats: 00 00 01 04 00000080"));
    assert!(m4.contains("wfd_audio_codecs: AAC 00000001 00"));
    assert_eq!(sink.profile(), &profile());

    let fx = fixture();
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let (_stop_tx, stop_rx) = oneshot::channel();
    let streaming = tokio::spawn(sink.stream(fx.feed, stop_rx, events_tx, std::future::pending()));
    assert!(matches!(events.recv().await, Some(SessionEvent::Playing)));

    // 14 TS packets must arrive as two sequential RTP datagrams of 7.
    let ts: Vec<u8> = std::iter::repeat_n([0x47u8; 188], 14).flatten().collect();
    fx.ts_tx.send(Bytes::from(ts)).unwrap();
    let mut buf = [0u8; 2048];
    let mut sequences = Vec::new();
    for _ in 0..2 {
        let n = tokio::time::timeout(Duration::from_secs(2), rtp.recv(&mut buf))
            .await
            .expect("RTP packet")
            .unwrap();
        assert_eq!((n, buf[0], buf[1], buf[12]), (12 + 7 * 188, 0x80, 33, 0x47));
        sequences.push(u16::from_be_bytes([buf[2], buf[3]]));
    }
    assert_eq!(sequences[1], sequences[0].wrapping_add(1));

    let before = fx.keyframes.load(Ordering::SeqCst);
    tv.request("SET_PARAMETER rtsp://x/wfd1.0", &[], "wfd_idr_request\r\n")
        .await
        .unwrap();
    assert_eq!(tv.read().await.unwrap().status(), Some(200));
    assert_eq!(fx.keyframes.load(Ordering::SeqCst), before + 1);

    tv.request("TEARDOWN rtsp://x/wfd1.0/streamid=0", &[], "")
        .await
        .unwrap();
    assert_eq!(tv.read().await.unwrap().status(), Some(200));
    assert!(matches!(events.recv().await, Some(SessionEvent::Ended)));
    streaming.await.unwrap();
}

#[tokio::test]
async fn stop_asks_the_tv_to_tear_down() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tv = tokio::spawn(async move {
        let mut tv = Channel::new(TcpStream::connect(addr).await.unwrap());
        sink_handshake(&mut tv, 19_000, FULL_CEA).await.unwrap();
        let trigger = tv.read().await.unwrap();
        assert_eq!(trigger.param("wfd_trigger_method"), Some("TEARDOWN"));
        tv.reply_ok(&trigger, &[]).await.unwrap();
        tv.request("TEARDOWN rtsp://x/wfd1.0/streamid=0", &[], "")
            .await
            .unwrap();
        assert_eq!(tv.read().await.unwrap().status(), Some(200));
    });
    let sink = negotiate(listener, &profile()).await.unwrap();
    let (events_tx, _events) = mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = oneshot::channel();
    let streaming =
        tokio::spawn(sink.stream(fixture().feed, stop_rx, events_tx, std::future::pending()));
    stop_tx.send(()).unwrap();
    streaming.await.unwrap();
    tv.await.unwrap();
}

#[tokio::test]
async fn losing_the_link_ends_the_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tv = tokio::spawn(async move {
        let mut tv = Channel::new(TcpStream::connect(addr).await.unwrap());
        sink_handshake(&mut tv, 19_000, FULL_CEA).await.unwrap();
        tv
    });
    let sink = negotiate(listener, &profile()).await.unwrap();
    // The TV's side stays open: nothing but the link itself reports the loss.
    let _tv = tv.await.unwrap();
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let (_stop_tx, stop_rx) = oneshot::channel();
    let (lose_link, link_lost) = oneshot::channel::<()>();
    let streaming = tokio::spawn(sink.stream(fixture().feed, stop_rx, events_tx, async {
        let _ = link_lost.await;
    }));
    assert!(matches!(events.recv().await, Some(SessionEvent::Playing)));

    lose_link.send(()).unwrap();
    assert!(matches!(events.recv().await, Some(SessionEvent::Error(_))));
    assert!(matches!(events.recv().await, Some(SessionEvent::Ended)));
    streaming.await.unwrap();
}

#[tokio::test]
async fn settles_for_720p_when_the_tv_offers_no_more() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tv = tokio::spawn(async move {
        let mut tv = Channel::new(TcpStream::connect(addr).await.unwrap());
        sink_handshake(&mut tv, 19_000, HD_ONLY).await.unwrap()
    });
    let wanted = profile();
    let sink = negotiate(listener, &wanted).await.unwrap();
    assert!(
        tv.await
            .unwrap()
            .contains("wfd_video_formats: 00 00 01 01 00000020")
    );
    assert_eq!((wanted.width, wanted.height), (1920, 1080));
    assert_eq!((sink.profile().width, sink.profile().height), (1280, 720));
    assert!(sink.profile().video_bitrate_kbps < wanted.video_bitrate_kbps);
}

#[test]
fn keeps_720p_when_no_more_was_requested() {
    let compat = StreamProfile::from_preset(ProfilePreset::Compat);
    let chosen = MiracastBackend::new("auto").negotiate(&compat);
    assert_eq!((chosen.width, chosen.height), (1280, 720));
}

#[tokio::test]
async fn rejects_tv_without_a_usable_video_mode() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tv = tokio::spawn(async move {
        let mut tv = Channel::new(TcpStream::connect(addr).await.unwrap());
        sink_handshake(&mut tv, 19_000, VGA_ONLY).await
    });
    let result = negotiate(listener, &profile()).await;
    assert!(
        matches!(result.err(), Some(CastError::Backend { message, .. }) if message.contains("1280x720"))
    );
    assert_eq!(tv.await.unwrap(), None);
}
