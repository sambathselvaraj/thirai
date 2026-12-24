//! Drives the real window against a fake `thiraid` socket.

use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::test::{TestEventExt, TestQueryExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, App, AppContext, MouseButton, TestAppContext, Window, base::Root, px, size,
};
use serde_json::Value;
use thirai_client::Client;
use thirai_core::ipc::{
    CastListResult, CastStartResult, ConfigGetResult, ConfigSetResult, DevicesListResult,
    RpcRequest, RpcResponse, WebShareResult,
};
use thirai_core::{
    BackendKind, Capabilities, CastError, Device, DeviceId, SessionInfo, SessionState,
    SessionStats, SourceKind, StreamProfile, now_unix_secs,
};
use thirai_gui::{CastWindow, CloseWindow};

#[derive(Default)]
struct Daemon {
    devices: Vec<Device>,
    sessions: Vec<SessionInfo>,
    miracast: bool,
    start_error: Option<CastError>,
    calls: Vec<(String, Value)>,
}

struct FakeDaemon {
    socket: PathBuf,
    state: Arc<Mutex<Daemon>>,
}

impl FakeDaemon {
    fn new(devices: Vec<Device>) -> Self {
        let socket =
            std::env::temp_dir().join(format!("thirai-gui-{}.sock", uuid::Uuid::new_v4().simple()));
        let listener = UnixListener::bind(&socket).unwrap();
        let state = Arc::new(Mutex::new(Daemon {
            devices,
            ..Default::default()
        }));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                answer(stream, &shared);
            }
        });
        Self { socket, state }
    }

    fn edit(&self, edit: impl FnOnce(&mut Daemon)) {
        edit(&mut self.state.lock().unwrap());
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        let state = self.state.lock().unwrap();
        state
            .calls
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, params)| params.clone())
            .collect()
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn answer(mut stream: UnixStream, state: &Mutex<Daemon>) {
    let mut line = String::new();
    BufReader::new(stream.try_clone().unwrap())
        .read_line(&mut line)
        .unwrap();
    let Ok(req) = serde_json::from_str::<RpcRequest>(&line) else {
        return;
    };
    let mut state = state.lock().unwrap();
    state.calls.push((req.method.clone(), req.params.clone()));
    let result = match req.method.as_str() {
        "devices.list" => serde_json::to_value(DevicesListResult {
            devices: state.devices.clone(),
        }),
        "cast.list" => serde_json::to_value(CastListResult {
            sessions: state.sessions.clone(),
        }),
        "config.get" => serde_json::to_value(ConfigGetResult {
            value: state.miracast.to_string(),
        }),
        "config.set" => {
            state.miracast = req.params["value"] == "true";
            serde_json::to_value(ConfigSetResult {
                restart_required: false,
            })
        }
        "cast.start" => {
            if let Some(e) = state.start_error.take() {
                let resp = RpcResponse::err(req.id, e.to_exit_code(), e.to_string());
                return reply(&mut stream, &resp);
            }
            let id = req.params["target"].as_str().unwrap().to_string();
            let device = state.devices.iter().find(|d| d.id.0 == id).unwrap();
            let session = session(device);
            state.sessions.push(session.clone());
            serde_json::to_value(CastStartResult { session })
        }
        "web.share" => {
            let mut dev = device("web:1", "Web Receiver");
            dev.backend = BackendKind::Web;
            let mut shared = session(&dev);
            shared.pin = Some("4821".into());
            shared.pin_confirmed = false;
            state.sessions.push(shared.clone());
            serde_json::to_value(WebShareResult {
                session_id: shared.session_id,
                url: shared.stream_url,
                qr_svg: String::new(),
                pin: shared.pin,
            })
        }
        "web.confirm_pin" => {
            for s in &mut state.sessions {
                s.pin_confirmed = true;
            }
            Ok(serde_json::json!({ "ok": true }))
        }
        "cast.stop" => {
            let id = req.params["session_id"].as_str().map(str::to_string);
            let before = state.sessions.len();
            state
                .sessions
                .retain(|s| id.as_ref().is_some_and(|id| &s.session_id != id));
            Ok(serde_json::json!({ "stopped": before - state.sessions.len() }))
        }
        other => panic!("unexpected method {other}"),
    };
    reply(&mut stream, &RpcResponse::ok(req.id, result.unwrap()));
}

fn reply(stream: &mut UnixStream, resp: &RpcResponse) {
    let mut bytes = serde_json::to_vec(resp).unwrap();
    bytes.push(b'\n');
    let _ = stream.write_all(&bytes);
}

fn device(id: &str, name: &str) -> Device {
    Device {
        id: DeviceId(id.into()),
        name: name.into(),
        backend: BackendKind::Cast,
        addr: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
        caps: Capabilities::default(),
        meta: serde_json::json!({ "model": "Test TV" }),
        manual: false,
    }
}

fn session(device: &Device) -> SessionInfo {
    SessionInfo {
        session_id: format!("session-{}", device.id.0),
        device_id: device.id.clone(),
        device_name: device.name.clone(),
        backend: device.backend,
        state: SessionState::Streaming,
        profile: StreamProfile::default(),
        source: SourceKind::Test,
        stream_url: "http://192.0.2.1:8099/r/0123456789abcdef0123456789abcdef".into(),
        stats: SessionStats::default(),
        started_at_unix: now_unix_secs(),
        pin: None,
        pin_confirmed: true,
    }
}

/// Two TVs that only their id and address tell apart.
fn twins() -> Vec<Device> {
    vec![device("cast:first", "TV"), device("cast:second", "TV")]
}

fn open(daemon: &FakeDaemon, cx: &mut TestAppContext) -> AnyWindowHandle {
    cx.update(gpui_kit::init);
    let client = Client::new(&daemon.socket);
    let handle = cx.open_window(size(px(480.), px(360.)), |window, cx| {
        let view = cx.new(|cx| CastWindow::new(client, None, window, cx));
        Root::new(view, window, cx)
    });
    cx.run_until_parked();
    handle.into()
}

/// Runs `act` in the window, then lets the requests it caused finish.
fn act<R>(
    window: AnyWindowHandle,
    cx: &mut TestAppContext,
    act: impl FnOnce(&mut Window, &mut App) -> R,
) -> R {
    let result = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            act(window, cx)
        })
        .unwrap();
    cx.run_until_parked();
    result
}

fn next_poll(cx: &mut TestAppContext) {
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
}

fn label(window: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> String {
    act(window, cx, |window, _| {
        window.find(id).label().unwrap().to_string()
    })
}

/// Opens the options menu and picks an item in it.
fn choose(window: AnyWindowHandle, cx: &mut TestAppContext, item: &'static str) {
    act(window, cx, |window, cx| window.click("more", cx));
    act(window, cx, |window, cx| {
        let center = window.find_by_label(item).bounds().center();
        window.pointer_move(center, None, cx);
        window.pointer_down(center, MouseButton::Left, cx);
        window.pointer_up(center, MouseButton::Left, cx);
    });
}

fn is_showing(window: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> bool {
    act(window, cx, |window, _| window.try_find(id).is_some())
}

#[gpui_kit::test]
fn never_casts_without_a_click(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(vec![device("cast:only", "Only TV")]);
    let window = open(&daemon, cx);
    next_poll(cx);
    assert!(is_showing(window, cx, "cast:only"));
    assert!(daemon.calls("cast.start").is_empty());
}

#[gpui_kit::test]
fn casts_to_the_clicked_tv_by_id_exactly_once(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    let window = open(&daemon, cx);
    let name = label(window, cx, "cast:second");
    assert!(name.starts_with("Cast to TV, Google Cast"), "{name}");
    assert!(name.contains("192.0.2.10"), "{name}");

    act(window, cx, |window, cx| {
        window.click("cast:second", cx);
        assert!(window.try_find("cast:second").is_none());
        assert!(window.try_find("cancel-start").is_some());
    });
    let starts = daemon.calls("cast.start");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["target"], "cast:second");
    assert_eq!(starts[0]["source"]["kind"], "picker");
    assert_eq!(starts[0]["audio"], true);

    act(window, cx, |window, cx| {
        window.click("stop-session-cast:second", cx);
    });
    assert_eq!(
        daemon.calls("cast.stop")[0]["session_id"],
        "session-cast:second"
    );
    assert!(is_showing(window, cx, "cast:second"));
}

#[gpui_kit::test]
fn works_with_the_keyboard_alone(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(vec![device("cast:only", "Only TV")]);
    let window = open(&daemon, cx);
    // Past the options button to the first TV.
    act(window, cx, |window, cx| {
        for _ in 0..8 {
            if window.find("cast:only").focused() == Some(true) {
                break;
            }
            window.press("tab", cx);
        }
        assert_eq!(window.find("cast:only").focused(), Some(true));
        window.press("enter", cx);
    });
    assert_eq!(daemon.calls("cast.start").len(), 1);
}

#[gpui_kit::test]
fn cancelling_a_start_returns_to_the_list(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    let window = open(&daemon, cx);
    // Both clicks land before the request has gone out.
    act(window, cx, |window, cx| {
        window.click("cast:first", cx);
        window.click("cancel-start", cx);
        assert!(window.try_find("cast:first").is_some());
    });
    assert!(daemon.calls("cast.start").is_empty());
    assert!(!is_showing(window, cx, "close"), "no error is shown");

    act(window, cx, |window, cx| window.click("cast:first", cx));
    assert_eq!(daemon.calls("cast.start").len(), 1);
}

#[gpui_kit::test]
fn sends_the_chosen_source_quality_and_sound(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    let window = open(&daemon, cx);

    choose(window, cx, "Send a test pattern");
    choose(window, cx, "Send sound");
    act(window, cx, |window, cx| window.click("cast:first", cx));

    let start = &daemon.calls("cast.start")[0];
    assert_eq!(start["target"], "cast:first");
    assert_eq!(start["source"]["kind"], "test");
    assert_eq!(start["audio"], false);
    assert_eq!(start["profile"], "standard");
}

#[gpui_kit::test]
fn rows_keep_their_place_when_another_tv_appears(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(vec![device("cast:b", "Bedroom")]);
    let window = open(&daemon, cx);
    let top = |window: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str| {
        act(window, cx, |window, _| window.find(id).bounds().origin.y)
    };
    let before = top(window, cx, "cast:b");

    daemon.edit(|d| d.devices.insert(0, device("cast:a", "Attic")));
    next_poll(cx);
    assert_eq!(top(window, cx, "cast:b"), before);
    assert!(top(window, cx, "cast:a") > before);

    daemon.edit(|d| d.devices.retain(|d| d.name != "Bedroom"));
    next_poll(cx);
    assert!(!is_showing(window, cx, "cast:b"));
}

#[gpui_kit::test]
fn shows_and_stops_casts_started_elsewhere(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    let window = open(&daemon, cx);

    daemon.edit(|d| d.sessions.push(session(&d.devices[0].clone())));
    next_poll(cx);
    act(window, cx, |window, cx| {
        window.click("stop-session-cast:first", cx);
    });
    assert_eq!(daemon.calls("cast.stop").len(), 1);

    daemon.edit(|d| d.sessions.push(session(&d.devices[0].clone())));
    next_poll(cx);
    daemon.edit(|d| d.sessions.clear());
    next_poll(cx);
    act(window, cx, |window, _| {
        assert!(window.try_find("stop-session-cast:first").is_none());
    });
}

#[gpui_kit::test]
fn declining_to_share_is_not_an_error(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    daemon.edit(|d| d.start_error = Some(CastError::CaptureDenied));
    let window = open(&daemon, cx);

    act(window, cx, |window, cx| window.click("cast:first", cx));
    assert_eq!(daemon.calls("cast.start").len(), 1);
    assert!(is_showing(window, cx, "cast:first"));
    assert!(!is_showing(window, cx, "close"));
}

#[gpui_kit::test]
fn a_failed_start_is_explained_and_can_be_retried(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    daemon.edit(|d| {
        d.start_error = Some(CastError::Backend {
            backend: "miracast".into(),
            message: "the TV did not join".into(),
        });
    });
    let window = open(&daemon, cx);

    act(window, cx, |window, cx| window.click("cast:first", cx));
    act(window, cx, |window, _| {
        assert!(window.try_find("close").is_some(), "error is shown");
        assert!(window.try_find("stop-session-cast:first").is_none());
    });
    act(window, cx, |window, cx| window.click("cast:first", cx));
    assert_eq!(daemon.calls("cast.start").len(), 2);
    act(window, cx, |window, _| {
        assert!(window.try_find("close").is_none(), "error is gone");
        assert!(window.try_find("stop-session-cast:first").is_some());
    });
}

#[gpui_kit::test]
fn shares_to_a_browser_and_confirms_the_pin(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(Vec::new());
    let window = open(&daemon, cx);

    choose(window, cx, "Share to a browser");
    act(window, cx, |window, cx| {
        assert!(window.try_find("copy-session-web:1").is_some());
        window.click("allow-session-web:1", cx);
    });
    assert_eq!(daemon.calls("web.confirm_pin")[0]["pin"], "4821");
    act(window, cx, |window, _| {
        assert!(window.try_find("allow-session-web:1").is_none());
    });
}

#[gpui_kit::test]
fn shares_to_a_browser_in_4k(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(Vec::new());
    let window = open(&daemon, cx);

    choose(window, cx, "Share to a browser in 4K");
    assert_eq!(daemon.calls("web.share")[0]["profile"], "uhd");
}

#[gpui_kit::test]
fn switches_miracast_on_in_the_daemon(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(Vec::new());
    let window = open(&daemon, cx);

    choose(window, cx, "Find Miracast TVs");
    let set = &daemon.calls("config.set")[0];
    assert_eq!(set["key"], "miracast.enabled");
    assert_eq!(set["value"], "true");
    next_poll(cx);
    // The option now switches it off again.
    choose(window, cx, "Find Miracast TVs");
    assert_eq!(daemon.calls("config.set")[1]["value"], "false");
}

#[gpui_kit::test]
fn asks_before_closing_while_casting(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    daemon.edit(|d| d.sessions.push(session(&d.devices[0].clone())));
    let window = open(&daemon, cx);
    let close = |window: &mut Window, cx: &mut App| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    };

    act(window, cx, close);
    act(window, cx, |window, cx| window.click("cancel-close", cx));
    assert!(daemon.calls("cast.stop").is_empty());
    assert_eq!(cx.windows().len(), 1);

    act(window, cx, close);
    act(window, cx, |window, cx| window.click("stop-and-close", cx));
    assert_eq!(daemon.calls("cast.stop")[0]["all"], true);
    assert!(cx.windows().is_empty());
}

#[gpui_kit::test]
fn closes_without_asking_when_nothing_is_shared(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    let window = open(&daemon, cx);
    act(window, cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    assert!(cx.windows().is_empty());
}

#[gpui_kit::test]
fn a_missing_daemon_offers_to_start_it(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new(twins());
    let missing = FakeDaemon {
        socket: daemon.socket.with_extension("missing"),
        state: Arc::default(),
    };
    let window = open(&missing, cx);
    act(window, cx, |window, _| {
        assert!(window.try_find("start-service").is_some());
        assert!(window.try_find("more").is_some());
    });
}
