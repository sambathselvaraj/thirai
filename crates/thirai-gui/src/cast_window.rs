use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, Theme, TitleBar,
    WindowExt as _,
    alert::Alert,
    button::{Button, ButtonVariants as _},
    clipboard::Clipboard,
    dialog::DialogFooter,
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::{
    Anchor, AnyElement, AppContext as _, Context, Div, FocusHandle, Image, ImageFormat,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Task, Window, actions, div, img, prelude::FluentBuilder as _, relative,
};
use thirai_backend_web::render_qr_svg;
use thirai_client::{Canceller, Client};
use thirai_core::ipc::{CastStartParams, CastStopParams, WebConfirmPinParams, WebShareParams};
use thirai_core::{
    AppPaths, BackendKind, CastError, Device, DeviceId, ProfilePreset, Result, SessionInfo,
    SourceKind, now_unix_secs,
};

use crate::add_tv::AddTv;
use crate::diagnostics::Diagnostics;
use crate::text::{device_detail, error_message, session_detail, short_name};

actions!(thirai_gui, [CloseWindow]);

/// Polling, rather than events, also shows casts started or stopped from the CLI and survives a
/// daemon restart.
const POLL_INTERVAL: Duration = Duration::from_millis(1500);
const MIRACAST_KEY: &str = "miracast.enabled";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Connection {
    Connecting,
    Ready,
    Lost,
}

/// 4K is left out because every TV is limited to 1080p; only a browser can show it.
const QUALITIES: [(ProfilePreset, &str); 4] = [
    (ProfilePreset::Standard, "Standard (1080p)"),
    (ProfilePreset::Smooth, "Smooth motion (1080p, 60 fps)"),
    (ProfilePreset::LowLat, "Slightly less delay (1080p)"),
    (ProfilePreset::Compat, "Most compatible (720p)"),
];

/// A start that is waiting for the user, the TV, or both.
struct Starting {
    /// The TV's name and description, or `None` for a browser link.
    tv: Option<(SharedString, SharedString)>,
    canceller: Canceller,
}

struct Snapshot {
    devices: Vec<Device>,
    sessions: Vec<SessionInfo>,
    miracast: bool,
}

fn fetch(client: &Client) -> Result<Snapshot> {
    Ok(Snapshot {
        devices: client.devices(None)?,
        sessions: client.sessions()?,
        miracast: client.config(MIRACAST_KEY)? == "true",
    })
}

/// The app's only window. It shows one step at a time: the available TVs, the connection being
/// made, or what is being shared.
pub struct CastWindow {
    client: Client,
    /// Set when the app may start `thiraid` itself.
    daemon_paths: Option<AppPaths>,
    connection: Connection,
    devices: Vec<Device>,
    sessions: Vec<SessionInfo>,
    miracast: bool,
    test_pattern: bool,
    quality: ProfilePreset,
    sound: bool,
    starting: Option<Starting>,
    stopping: HashSet<String>,
    switching_miracast: bool,
    error: Option<SharedString>,
    /// Bumped by every change made here, so an older poll result cannot undo it on screen.
    revision: u64,
    qr_codes: HashMap<String, Arc<Image>>,
    focus: FocusHandle,
    _poll: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl CastWindow {
    /// Connects to `thiraid`, starting it first when `daemon_paths` is given and it is not running.
    pub fn new(
        client: Client,
        daemon_paths: Option<AppPaths>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![cx.observe_window_appearance(window, |_, window, cx| {
            Theme::sync_system_appearance(Some(window), cx);
        })];

        let this = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |this, cx| this.confirm_close(window, cx))
                .unwrap_or(true)
        });

        let focus = cx.focus_handle();
        focus.focus(window, cx);

        let mut this = Self {
            client,
            daemon_paths,
            connection: Connection::Connecting,
            devices: Vec::new(),
            sessions: Vec::new(),
            miracast: false,
            test_pattern: false,
            quality: ProfilePreset::Standard,
            sound: true,
            starting: None,
            stopping: HashSet::new(),
            switching_miracast: false,
            error: None,
            revision: 0,
            qr_codes: HashMap::new(),
            focus,
            _poll: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.connect(cx);
        this
    }

    /// Starts the daemon if needed, then keeps the window in step with it.
    fn connect(&mut self, cx: &mut Context<Self>) {
        self.connection = Connection::Connecting;
        self.error = None;
        cx.notify();

        let client = self.client.clone();
        let paths = self.daemon_paths.clone();
        self._poll = cx.spawn(async move |this, cx| {
            if let Some(paths) = paths {
                let starter = client.clone();
                let started = cx
                    .background_spawn(async move { starter.ensure_daemon(&paths) })
                    .await;
                if let Err(e) = started {
                    this.update(cx, |this, cx| {
                        this.connection = Connection::Lost;
                        this.fail(&e, cx);
                    })
                    .ok();
                }
            }
            loop {
                let Ok(revision) = this.read_with(cx, |this, _| this.revision) else {
                    return;
                };
                let poller = client.clone();
                let snapshot = cx.background_spawn(async move { fetch(&poller) }).await;
                if this
                    .update(cx, |this, cx| this.apply(revision, snapshot, cx))
                    .is_err()
                {
                    return;
                }
                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        });
    }

    fn apply(&mut self, revision: u64, snapshot: Result<Snapshot>, cx: &mut Context<Self>) {
        let Ok(snapshot) = snapshot else {
            self.connection = Connection::Lost;
            self.devices.clear();
            self.sessions.clear();
            cx.notify();
            return;
        };
        self.connection = Connection::Ready;
        self.set_devices(snapshot.devices);
        if revision == self.revision {
            self.set_sessions(snapshot.sessions);
            if !self.switching_miracast {
                self.miracast = snapshot.miracast;
            }
        }
        cx.notify();
    }

    /// Keeps the rows already shown where they are and adds new ones below, so that a TV never
    /// moves under the pointer just before a click.
    fn set_devices(&mut self, mut devices: Vec<Device>) {
        let shown: HashMap<DeviceId, usize> = self
            .devices
            .iter()
            .enumerate()
            .map(|(ix, d)| (d.id.clone(), ix))
            .collect();
        devices.sort_by_cached_key(|d| {
            (
                shown.get(&d.id).copied().unwrap_or(usize::MAX),
                d.name.to_lowercase(),
                // The same TV can be reachable in several ways: list the fastest first.
                d.backend != BackendKind::Miracast,
                d.id.0.clone(),
            )
        });
        self.devices = devices;
    }

    fn set_sessions(&mut self, mut sessions: Vec<SessionInfo>) {
        sessions.sort_by(|a, b| {
            (a.started_at_unix, &a.session_id).cmp(&(b.started_at_unix, &b.session_id))
        });
        self.qr_codes
            .retain(|id, _| sessions.iter().any(|s| &s.session_id == id));
        for session in &sessions {
            if session.backend == BackendKind::Web
                && !self.qr_codes.contains_key(&session.session_id)
                && let Ok(svg) = render_qr_svg(&session.stream_url)
            {
                let image = Image::from_bytes(ImageFormat::Svg, svg.into_bytes());
                self.qr_codes
                    .insert(session.session_id.clone(), Arc::new(image));
            }
        }
        self.sessions = sessions;
    }

    fn fail(&mut self, error: &CastError, cx: &mut Context<Self>) {
        self.error = Some(error_message(error).into());
        cx.notify();
    }

    fn is_startable(&self) -> bool {
        self.connection == Connection::Ready && self.starting.is_none()
    }

    /// Asks the desktop what to share each time, which also guards against a wrong click.
    fn source(&self) -> SourceKind {
        if self.test_pattern {
            SourceKind::Test
        } else {
            SourceKind::Picker
        }
    }

    fn start_cast(&mut self, id: &DeviceId, cx: &mut Context<Self>) {
        let Some(device) = self.devices.iter().find(|d| &d.id == id) else {
            return;
        };
        // The id, not the name: names are not unique.
        let params = CastStartParams {
            target: device.id.0.clone(),
            source: self.source(),
            profile: Some(self.quality),
            audio: self.sound,
        };
        let tv = (device.name.clone().into(), device_detail(device).into());
        self.start(Some(tv), cx, |client, canceller| {
            client
                .start_cast_cancellable(params, canceller)
                .map(|session| session.session_id)
        });
    }

    fn share_link(&mut self, quality: ProfilePreset, cx: &mut Context<Self>) {
        let params = WebShareParams {
            source: self.source(),
            profile: Some(quality),
            audio: self.sound,
        };
        self.start(None, cx, |client, canceller| {
            client
                .share_to_browser_cancellable(params, canceller)
                .map(|share| share.session_id)
        });
    }

    /// Runs `request`, which returns the id of the session it started.
    fn start(
        &mut self,
        tv: Option<(SharedString, SharedString)>,
        cx: &mut Context<Self>,
        request: impl FnOnce(&Client, &Canceller) -> Result<String> + Send + 'static,
    ) {
        if !self.is_startable() {
            return;
        }
        let canceller = Canceller::default();
        self.starting = Some(Starting {
            tv,
            canceller: canceller.clone(),
        });
        self.error = None;
        self.revision += 1;
        cx.notify();

        let client = self.client.clone();
        let requested = canceller.clone();
        cx.spawn(async move |this, cx| {
            let (result, sessions) = cx
                .background_spawn(async move {
                    let result = request(&client, &requested);
                    (result, client.sessions())
                })
                .await;
            this.update(cx, |this, cx| {
                this.revision += 1;
                if let Ok(sessions) = sessions {
                    this.set_sessions(sessions);
                }
                if canceller.is_cancelled() {
                    // It may have started just before it was cancelled.
                    if let Ok(session_id) = result {
                        this.stop_session(session_id, cx);
                    }
                } else {
                    this.starting = None;
                    match result {
                        // Declining to share is an answer, not a problem to report.
                        Ok(_) | Err(CastError::CaptureDenied) => {}
                        Err(e) => this.fail(&e, cx),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel_start(&mut self, cx: &mut Context<Self>) {
        if let Some(starting) = self.starting.take() {
            starting.canceller.cancel();
            cx.notify();
        }
    }

    fn stop_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.stopping.insert(session_id.clone()) {
            return;
        }
        self.error = None;
        let params = CastStopParams {
            session_id: Some(session_id.clone()),
            all: false,
        };
        self.request(
            cx,
            move |client| client.stop(params).map(|_| ()),
            move |this, _| {
                this.stopping.remove(&session_id);
            },
        );
    }

    fn allow_without_pin(&mut self, session: &SessionInfo, cx: &mut Context<Self>) {
        let Some(pin) = session.pin.clone() else {
            return;
        };
        let params = WebConfirmPinParams {
            session_id: session.session_id.clone(),
            pin,
        };
        self.request(cx, move |client| client.confirm_pin(params), |_, _| {});
    }

    fn set_miracast(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let previous = self.miracast;
        self.miracast = enabled;
        self.switching_miracast = true;
        self.error = None;
        self.request(
            cx,
            move |client| {
                client
                    .set_config(MIRACAST_KEY, &enabled.to_string())
                    .map(|_| ())
            },
            move |this, succeeded| {
                this.switching_miracast = false;
                if !succeeded {
                    this.miracast = previous;
                }
            },
        );
    }

    /// Sends a request, runs `finish` with whether it succeeded, and refreshes the sessions.
    fn request(
        &mut self,
        cx: &mut Context<Self>,
        request: impl FnOnce(&Client) -> Result<()> + Send + 'static,
        finish: impl FnOnce(&mut Self, bool) + 'static,
    ) {
        self.revision += 1;
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let (result, sessions) = cx
                .background_spawn(async move {
                    let result = request(&client);
                    (result, client.sessions())
                })
                .await;
            this.update(cx, |this, cx| {
                this.revision += 1;
                finish(this, result.is_ok());
                if let Ok(sessions) = sessions {
                    this.set_sessions(sessions);
                }
                if let Err(e) = &result {
                    this.fail(e, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Returns whether the window may close now, asking first when something is being shared.
    fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.sessions.is_empty() {
            return true;
        }
        if window.has_active_dialog(cx) {
            window.close_all_dialogs(cx);
        }
        let title: SharedString = match self.sessions.as_slice() {
            [only] => format!("Stop casting to “{}”?", short_name(&only.device_name)).into(),
            many => format!("Stop casting to {} devices?", many.len()).into(),
        };
        let this = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            alert
                .title(title.clone())
                .description(
                    "If you keep casting, stop it later from the top bar or by opening Thirai again.",
                )
                .footer(
                    DialogFooter::new()
                        .flex_wrap()
                        .child(
                            Button::new("cancel-close")
                                .outline()
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("keep-casting")
                                .outline()
                                .label("Keep casting")
                                .on_click(|_, window, _| window.remove_window()),
                        )
                        .child(
                            Button::new("stop-and-close")
                                .primary()
                                .label("Stop casting")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    this.update(cx, |this, cx| this.stop_and_close(window, cx));
                                }),
                        ),
                )
        });
        false
    }

    /// Closes only once everything has stopped, so a failure stays visible.
    fn stop_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.revision += 1;
        self.stopping
            .extend(self.sessions.iter().map(|s| s.session_id.clone()));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    client.stop(CastStopParams {
                        session_id: None,
                        all: true,
                    })
                })
                .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(_) => window.remove_window(),
                Err(e) => {
                    this.stopping.clear();
                    this.fail(&e, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn close_window(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirm_close(window, cx) {
            window.remove_window();
        }
    }

    fn open_add_tv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = cx.new(|cx| AddTv::new(self.client.clone(), window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title("Add TV").child(form.clone())
        });
    }

    fn open_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let report = cx.new(|cx| Diagnostics::new(self.client.clone(), cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title("Diagnostics").child(report.clone())
        });
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        TitleBar::new()
            .on_close_window(cx.listener(|this, _, window, cx| {
                this.close_window(&CloseWindow, window, cx);
            }))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(div().text_sm().child("Thirai"))
                    .child(self.render_menu(cx)),
            )
    }

    fn render_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let (sound, miracast, test_pattern, quality) =
            (self.sound, self.miracast, self.test_pattern, self.quality);
        let switching_miracast = self.switching_miracast;
        let can_share = self.is_startable();
        Button::new("more")
            .ghost()
            .small()
            .icon(IconName::Ellipsis)
            .accessibility_label("Options")
            .disabled(self.connection != Connection::Ready)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                let item =
                    |label: &'static str, act: fn(&mut Self, &mut Window, &mut Context<Self>)| {
                        let this = this.clone();
                        PopupMenuItem::new(label).on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| act(this, window, cx));
                        })
                    };
                let for_quality = this.clone();
                menu.item(
                    item("Send sound", |this, _, cx| {
                        this.sound = !this.sound;
                        cx.notify();
                    })
                    .checked(sound),
                )
                .submenu("Quality", window, cx, move |menu, _, _| {
                    QUALITIES.iter().fold(menu, |menu, (preset, label)| {
                        let this = for_quality.clone();
                        menu.item(
                            PopupMenuItem::new(*label)
                                .checked(*preset == quality)
                                .on_click(move |_, _, cx| {
                                    this.update(cx, |this, cx| {
                                        this.quality = *preset;
                                        cx.notify();
                                    });
                                }),
                        )
                    })
                })
                .item(
                    item("Send a test pattern", |this, _, cx| {
                        this.test_pattern = !this.test_pattern;
                        cx.notify();
                    })
                    .checked(test_pattern),
                )
                .separator()
                .item(
                    item("Find Miracast TVs", |this, _, cx| {
                        this.set_miracast(!this.miracast, cx);
                    })
                    .checked(miracast)
                    .disabled(switching_miracast),
                )
                .item(item("Add TV…", Self::open_add_tv))
                .item(
                    item("Share to a browser", |this, _, cx| {
                        this.share_link(this.quality, cx);
                    })
                    .disabled(!can_share),
                )
                .item(
                    item("Share to a browser in 4K", |this, _, cx| {
                        this.share_link(ProfilePreset::Uhd, cx);
                    })
                    .disabled(!can_share),
                )
                .separator()
                .item(item("Diagnostics…", Self::open_diagnostics))
            })
    }

    fn render_connection(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = v_flex().flex_1().items_center().justify_center().gap_3();
        if self.connection == Connection::Connecting {
            return panel
                .child(Spinner::new())
                .child("Starting the Thirai service")
                .into_any_element();
        }
        panel
            .p_4()
            .child("The Thirai service isn’t running")
            .child(muted(
                self.error
                    .clone()
                    .unwrap_or("TVs and casts appear here once it starts.".into()),
                cx,
            ))
            .child(
                Button::new("start-service")
                    .label("Start service")
                    .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
            )
            .into_any_element()
    }

    fn render_devices(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let error = self.error.clone().map(|message| {
            Alert::error("error", message).on_close(cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            }))
        });
        page()
            .children(error)
            .child(
                h_flex()
                    .gap_2()
                    .child(heading("Available screens"))
                    .child(Spinner::new().small()),
            )
            .map(|this| {
                if self.devices.is_empty() {
                    let hint = if self.miracast {
                        "Turn the TV on and connect it to the same Wi-Fi, or open screen mirroring on it."
                    } else {
                        "Turn the TV on and connect it to the same Wi-Fi."
                    };
                    return this.child(muted(hint, cx));
                }
                let last = self.devices.len() - 1;
                this.child(
                    frame(cx).children(
                        self.devices
                            .iter()
                            .enumerate()
                            .map(|(ix, device)| self.render_device(device, ix < last, cx)),
                    ),
                )
            })
            .when(self.test_pattern, |this| {
                this.child(muted(
                    "A test pattern is sent instead of your screen.",
                    cx,
                ))
            })
    }

    fn render_device(
        &self,
        device: &Device,
        divided: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let detail = device_detail(device);
        let id = device.id.clone();
        div()
            .p_1()
            .when(divided, |this| {
                this.border_b_1().border_color(cx.theme().border)
            })
            .child(
                Button::new(SharedString::from(device.id.0.clone()))
                    .ghost()
                    .w_full()
                    .h_auto()
                    .px_2()
                    .py_2()
                    .accessibility_label(format!("Cast to {}, {detail}", device.name))
                    .child(tv_row(device.name.clone().into(), detail.into(), cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.start_cast(&id, cx))),
            )
    }

    fn render_starting(&self, starting: &Starting, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = match (&starting.tv, self.test_pattern) {
            (Some(_), false) => {
                "Choose what to share, then accept the request on the TV if it asks."
            }
            (Some(_), true) => "Accept the request on the TV if it asks.",
            (None, _) => "Choose what to share.",
        };
        page()
            .child(
                h_flex()
                    .gap_2()
                    .child(Spinner::new().small())
                    .child(heading("Connecting")),
            )
            .children(starting.tv.clone().map(|(name, detail)| {
                frame(cx).child(div().px_3().py_3().child(tv_row(name, detail, cx)))
            }))
            .child(muted(hint, cx))
            .child(
                h_flex().child(
                    Button::new("cancel-start")
                        .outline()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_start(cx))),
                ),
            )
    }

    fn render_sessions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let now = now_unix_secs();
        let shares_screen = self.sessions.iter().any(|s| s.source != SourceKind::Test);
        page()
            .child(heading("Streaming"))
            .children(self.sessions.iter().map(|session| {
                let id = session.session_id.clone();
                let stopping = self.stopping.contains(&id);
                frame(cx).child(
                    v_flex()
                        .px_3()
                        .py_3()
                        .gap_3()
                        .child(
                            h_flex()
                                .gap_3()
                                .child(tv_row(
                                    session.device_name.clone().into(),
                                    session_detail(session, now).into(),
                                    cx,
                                ))
                                .child(
                                    Button::new(SharedString::from(format!("stop-{id}")))
                                        .outline()
                                        .label("Stop")
                                        .accessibility_label(format!(
                                            "Stop casting to {}",
                                            session.device_name
                                        ))
                                        .loading(stopping)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.stop_session(id.clone(), cx);
                                        })),
                                ),
                        )
                        .when(session.backend == BackendKind::Web, |this| {
                            this.child(self.render_link(session, cx))
                        }),
                )
            }))
            .children(self.error.clone().map(|message| {
                Alert::error("error", message).on_close(cx.listener(|this, _, _, cx| {
                    this.error = None;
                    cx.notify();
                }))
            }))
            .when(shares_screen, |this| {
                this.child(muted("You can also stop sharing from the top bar.", cx))
            })
    }

    fn render_link(&self, session: &SessionInfo, cx: &mut Context<Self>) -> impl IntoElement {
        let id = &session.session_id;
        let waiting_for_pin = session.pin.is_some() && !session.pin_confirmed;
        h_flex()
            .items_start()
            .gap_3()
            .when_some(self.qr_codes.get(id).cloned(), |this, qr| {
                this.child(img(qr).size_32().flex_shrink_0())
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(muted("Scan the code, or open this link on the TV", cx))
                    .child(
                        h_flex()
                            .items_start()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .child(session.stream_url.clone()),
                            )
                            .child(
                                Clipboard::new(SharedString::from(format!("copy-{id}")))
                                    .accessibility_label("Copy link")
                                    .value(session.stream_url.clone()),
                            ),
                    )
                    .when_some(
                        session.pin.clone().filter(|_| waiting_for_pin),
                        |this, pin| {
                            let session = session.clone();
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .child(muted("PIN", cx))
                                    .child(div().text_xl().child(pin)),
                            )
                            .child(
                                Button::new(SharedString::from(format!("allow-{id}")))
                                    .outline()
                                    .small()
                                    .label("Allow without PIN")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.allow_without_pin(&session, cx);
                                    })),
                            )
                        },
                    ),
            )
    }
}

/// One step of the window: a heading, what it is about, and what can be done.
fn page() -> Div {
    v_flex().w_full().p_6().gap_4()
}

fn heading(title: &'static str) -> impl IntoElement {
    div().font_semibold().child(title)
}

/// The boundary around a list of TVs.
fn frame(cx: &Context<CastWindow>) -> Div {
    v_flex()
        .w_full()
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius_lg)
}

fn tv_row(
    name: SharedString,
    detail: SharedString,
    cx: &Context<CastWindow>,
) -> impl IntoElement + use<> {
    h_flex()
        .flex_1()
        .min_w_0()
        .gap_3()
        .child(
            Icon::new(IconName::Tv)
                .large()
                .text_color(cx.theme().muted_foreground),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                // Buttons set a tighter line height, which would clip descenders here.
                .line_height(relative(1.5))
                .child(div().truncate().child(name))
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(detail),
                ),
        )
}

fn muted(text: impl Into<SharedString>, cx: &Context<CastWindow>) -> impl IntoElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

impl Render for CastWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::close_window))
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_title_bar(cx))
            .map(|this| {
                if self.connection != Connection::Ready {
                    return this.child(self.render_connection(cx));
                }
                let step = match &self.starting {
                    Some(starting) => self.render_starting(starting, cx).into_any_element(),
                    None if self.sessions.is_empty() => self.render_devices(cx).into_any_element(),
                    None => self.render_sessions(cx).into_any_element(),
                };
                this.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(div().size_full().child(step).overflow_y_scrollbar()),
                )
            })
    }
}
