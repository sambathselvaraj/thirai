# Thirai

Thirai (திரை, Tamil for "screen") casts your Linux screen and sound to a TV.

Linux screen casting daemon (`thiraid`), CLI (`thirai`) and desktop app (`thirai-gui`) supporting **Web receiver**, **DLNA/UPnP**, **Google Cast**, and experimental **Miracast** backends.

## System dependencies (Debian / Ubuntu)

```bash
sudo apt install build-essential pkg-config \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libgstreamer-plugins-bad1.0-dev \
  gstreamer1.0-plugins-{base,good,bad,ugly} gstreamer1.0-libav gstreamer1.0-pipewire \
  gstreamer1.0-vaapi gstreamer1.0-nice \
  libpipewire-0.3-dev xdg-desktop-portal xdg-desktop-portal-gnome \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libxcb1-dev libfontconfig-dev libvulkan1
```

## Quick start

```bash
# Check environment
cargo run -p thirai-cli -- doctor

# Start daemon in foreground
cargo run -p thiraid

# In another terminal:
cargo run -p thirai-cli -- scan
cargo run -p thirai-cli -- web
cargo run -p thirai-cli -- start "Living Room TV"
cargo run -p thirai-cli -- status
cargo run -p thirai-cli -- stop --all
```

## Desktop app

```bash
cargo build --release
./target/release/thirai-gui
```

Click a TV in the list, then choose a screen or window in the desktop's own dialog, which appears
every time. Stop from the app or with the desktop's sharing indicator, such as the stop button in
GNOME's top bar. Sound, quality, Miracast search, a test pattern and sharing to a browser are in the
"…" menu. The app starts `thiraid` if it is not running, preferring
the one next to its own binary, and logs it to `~/.local/state/thirai/thiraid.log`.

The app and the CLI are both clients of `thiraid`, so you can mix them: a cast started with
`thirai start` shows up in the app and can be stopped there, and the other way round. `thiraid` keeps
running after the app closes; closing the window while casting asks whether to stop.

`packaging/thirai-gui.desktop` adds it to the application menu once `thirai-gui` is on your `PATH`.

## Miracast (experimental)

Off by default. It needs a Wi-Fi adapter with Wi-Fi Direct support and NetworkManager.

```bash
thirai config set miracast.enabled true   # or "Find Miracast TVs" in the app
thirai scan --seconds 30                  # open the Miracast screen on the TV first
thirai start "Living Room TV" --test      # accept the request on the TV
```

Streams 1080p30 with AAC audio, or 720p30 if the TV offers no more. Your normal Wi-Fi connection may slow down or drop briefly while
casting, because one adapter serves both links.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE), at your option.

`web/receiver/hls.min.js` is hls.js, licensed under Apache-2.0; see `web/receiver/hls.LICENSE`.
