use gpui_kit::component::{Theme, TitleBar};
use gpui_kit::{AppContext as _, Bounds, KeyBinding, WindowBounds, WindowOptions, px, size};
use thirai_client::Client;
use thirai_core::AppPaths;
use thirai_gui::{AppAssets, CastWindow, CloseWindow};

/// Matches `packaging/thirai-gui.desktop`, so the desktop shows the right name and icon.
const APP_ID: &str = "thirai-gui";

fn main() {
    gpui_kit::application().with_assets(AppAssets).run(|cx| {
        gpui_kit::init(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-w", CloseWindow, None),
            KeyBinding::new("ctrl-q", CloseWindow, None),
        ]);

        let paths = AppPaths::discover();
        let client = Client::new(paths.socket_path());
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(480.), px(360.)),
                cx,
            ))),
            window_min_size: Some(size(px(360.), px(300.))),
            app_id: Some(APP_ID.into()),
            ..TitleBar::window_options()
        };
        let opening = gpui_kit::open_window(options, cx, |window, cx| {
            Theme::sync_system_appearance(Some(window), cx);
            cx.new(|cx| CastWindow::new(client, Some(paths), window, cx))
        });
        cx.spawn(async move |cx| match opening.await {
            Ok(_) => cx.update(|cx| cx.activate(true)),
            Err(e) => {
                eprintln!("thirai-gui: cannot open a window: {e:#}");
                std::process::exit(1);
            }
        })
        .detach();
    });
    // A cast still waiting for an answer must not keep the process alive: exiting closes its
    // connection, which makes thiraid abandon it.
    std::process::exit(0);
}
