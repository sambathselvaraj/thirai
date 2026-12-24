# Linux Screen Casting App — Technical Implementation Plan

> Name: **Thirai** (daemon `thiraid`, CLI `thirai`, optional GUI `thirai-gui`)
> Status: Draft v1 · Date: 2026-12-21
> Scope: Cast a Linux desktop (video + audio) to TVs / displays / dongles over the local network:
> Chromecast-built-in TVs, Samsung / LG / Sony DLNA renderers, Miracast sinks, and any TV with a web browser.

---

## Table of contents

1. [Goals and non-goals](#1-goals-and-non-goals)
2. [Assumptions and open questions](#2-assumptions-and-open-questions)
3. [Protocol landscape and support matrix](#3-protocol-landscape-and-support-matrix)
4. [System architecture](#4-system-architecture)
5. [Technology choices](#5-technology-choices)
6. [Repository and workspace layout](#6-repository-and-workspace-layout)
7. [Core media pipeline](#7-core-media-pipeline)
8. [Device discovery](#8-device-discovery)
9. [Backends in detail](#9-backends-in-detail)
10. [Session manager, daemon and IPC](#10-session-manager-daemon-and-ipc)
11. [CLI and GUI](#11-cli-and-gui)
12. [Configuration](#12-configuration)
13. [Security and privacy](#13-security-and-privacy)
14. [Performance and latency budget](#14-performance-and-latency-budget)
15. [Testing strategy](#15-testing-strategy)
16. [Packaging and distribution](#16-packaging-and-distribution)
17. [Milestones and task breakdown](#17-milestones-and-task-breakdown)
18. [Risks and mitigations](#18-risks-and-mitigations)
19. [Repository workflow](#19-repository-workflow)
20. [Appendices](#20-appendices)

---

## 1. Goals and non-goals

### Goals

- G1. Mirror a chosen monitor (and later a window) plus system audio from Linux (Wayland first, X11 supported) to a network display.
- G2. Support multiple receiver families behind one abstraction: **DLNA/UPnP**, **Google Cast**, **web receiver (browser on TV)**, **Miracast**.
- G3. Automatic discovery of receivers on the LAN; one-command or one-click casting.
- G4. Hardware-accelerated encoding where available, with a software fallback.
- G5. Sensible latency modes: *Video mode* (smooth, 2–5 s latency is acceptable) and *Low-latency mode* (presentations, gaming, < 300 ms where the protocol allows).
- G6. Safe by default: explicit user consent for screen capture, LAN-only, unguessable stream URLs, no stream when no session is active.

### Non-goals (v1)

- Acting as a **receiver / sink** (e.g. cast *to* Linux). Out of scope.
- **AirPlay mirroring sender** (FairPlay-protected, no practical open implementation). Research spike only.
- DRM content capture (Netflix, etc.). Will show black/blank by design on most systems.
- Internet / WAN casting, NAT traversal, relay servers.
- Mobile apps. (A web receiver and a CLI/GUI for Linux only.)
- Remote control of the TV (volume, apps). Possible later via vendor APIs.

---

## 2. Assumptions and open questions

### Assumptions

- Host OS is a current Linux desktop with **PipeWire** and **xdg-desktop-portal** (the dev machine is Ubuntu-like, kernel 7.x).
- Implementation language is **Rust** (matches existing tooling/skills on the dev machine).
- Media handling uses **GStreamer** rather than hand-rolled encoders/muxers.
- Receivers are on the same L2/L3 network segment as the host (mDNS/SSDP multicast works).

### Open questions (resolve during Milestone 0)

| # | Question | Why it matters | Resolve by |
|---|---|---|---|
| Q1 | Exact TV models to support (Samsung model/year, LG webOS version, MiraCast dongle brand)? | Drives which backend is priority and quirks list | User |
| Q2 | Wayland (GNOME / KDE / wlroots) or X11 on the dev machine? | Capture path and portal backend | User / M0 |
| Q3 | Wi-Fi chipset and whether it supports P2P (`iw list` shows `P2P-client` / `P2P-GO`)? | Gate for Miracast feasibility | M0 spike |
| Q4 | CLI-only first, or GUI at v1? Which GUI stack (gpui-kit vs GTK4 vs tray + CLI)? | Scope/timeline | User |
| Q5 | Licence of the project (MIT/Apache-2 vs GPL-3)? | If code is borrowed from GNOME Network Displays (GPL-3) the project must be GPL-3 | User |
| Q6 | Is the host wired or on Wi-Fi? | Wi-Fi + Miracast P2P can disrupt the infrastructure connection | M0 |
| Q7 | Must it work with the TV on a different VLAN/subnet? | mDNS/SSDP don't cross subnets without reflectors; need manual-IP entry | User |

---

## 3. Protocol landscape and support matrix

There is no universal "cast to any TV" protocol. The app is therefore a **core pipeline + pluggable backends**.

| Backend | Typical receivers | Transport | Latency | Effort | Priority |
|---|---|---|---|---|---|
| **Web receiver** (TV browser opens a URL) | Any smart TV with a browser (Samsung Tizen, LG webOS, Android TV, Fire TV) | HTTP: WebRTC (low latency) / HLS (fallback) | 150–400 ms (WebRTC) · 3–6 s (HLS) | Low–Med | **P0** |
| **DLNA / UPnP AV** | Samsung, LG, Sony, Philips, many older TVs; VLC; Kodi | SSDP + SOAP control; HTTP MPEG-TS pull by the TV | 3–10 s | Low | **P0** |
| **Google Cast (Default Media Receiver)** | Chromecast, Google/Android TV, Sony, TCL, Hisense, Philips, Nvidia Shield | mDNS + CASTV2 (TLS/protobuf) + HLS pull | 3–6 s | Medium | **P0** |
| **Miracast (Wi-Fi Display)** | Samsung "Screen Mirroring", LG "Screen Share", Roku, Windows, dongles | Wi-Fi Direct (P2P) + RTSP + RTP/MPEG-TS | 100–300 ms | High | **P1** |
| **Google Cast mirroring (Cast Streaming)** | Chromecast family (low-latency mirroring) | CASTV2 + encrypted RTP-like streaming (Open Screen) | 100–300 ms | Very high | P2 (stretch) |
| **AirPlay 2** | Apple TV, newer Samsung/LG/Sony | HAP pairing + FairPlay | low | Very high / legal | P3 (spike only) |

Practical coverage estimate: **Web receiver + DLNA + Cast** together cover almost every smart TV sold in the last 8 years. Miracast is the answer for "dumb" dongles and TVs with no network services.

### Vendor notes

- **Samsung (Tizen)**: DLNA renderer (usually enabled by default), Miracast (“Screen Mirroring”), AirPlay 2 (2019+ models), built-in browser. Smart View is proprietary (skip). Samsung's DLNA stack is *picky about DIDL-Lite metadata and `protocolInfo`*; budget time for quirks.
- **LG (webOS)**: DLNA, Miracast (“Screen Share”), AirPlay 2, browser. webOS has a network control protocol (SSAP) usable later for "open URL on TV".
- **Sony / TCL / Hisense / Philips (Google/Android TV)**: Google Cast built-in; also DLNA on some.
- **Roku**: Miracast; ECP control API; no Cast, no DLNA on most.

---

## 4. System architecture

```
                         ┌───────────────────────────────────────────────────────┐
                         │                       thiraid (daemon)                │
 ┌────────────┐ Unix     │                                                       │
 │ thirai CLI │◄─socket─►│  ┌──────────────┐      ┌───────────────────────────┐  │
 └────────────┘ JSON-RPC │  │ Session Mgr  │─────►│     Media Engine          │  │
 ┌────────────┐          │  │ (state, auth,│      │                           │  │
 │ thirai-gui │◄────────►│  │  lifecycle)  │      │ Capture ─► Convert/Scale  │  │
 └────────────┘          │  └──────┬───────┘      │        ─► Encode (H.264)  │  │
                         │         │              │ Audio  ─► AAC / Opus      │  │
                         │  ┌──────▼───────┐      │        ─► Fan-out broker  │  │
                         │  │ Device Reg.  │      └────────────┬──────────────┘  │
                         │  │ (discovery)  │                   │ encoded A/V     │
                         │  └──────┬───────┘      ┌────────────▼──────────────┐  │
                         │  mDNS / SSDP / P2P     │      Backend adapters     │  │
                         │         │              │  web │ dlna │ cast │ miracast│ │
                         │         ▼              └────────────┬──────────────┘  │
                         │  ┌─────────────────────────────────▼───────────────┐ │
                         │  │ HTTP server (axum): HLS, MPEG-TS, web receiver, │ │
                         │  │ WebRTC signalling                               │ │
                         │  └─────────────────────────────────────────────────┘ │
                         └──────────────┬────────────────────────────┬───────────┘
                                        │ D-Bus (portal)             │ LAN
                                        ▼                            ▼
                            xdg-desktop-portal ScreenCast      TVs / dongles
                            + PipeWire (video + audio)
```

### Key design principles

1. **Capture once, encode once per profile, fan out to many backends.** A second TV added to the same profile costs near-zero CPU.
2. **Backends are thin.** They handle discovery, control signalling and "how does the receiver get bytes" — not capture or encoding.
3. **The daemon owns everything with a lifecycle** (portal session, GStreamer pipeline, HTTP server). CLI/GUI are stateless clients.
4. **Everything async on Tokio**; GStreamer runs on its own threads and is bridged through channels/appsink.
5. **Capabilities, not device types.** Each device advertises `{codecs, containers, max_res, max_fps, latency_class}`; the session manager picks a profile from the intersection.

### Core abstractions (sketch)

```rust
// thirai-core
pub struct Device {
    pub id: DeviceId,              // stable: backend + UUID/MAC/mDNS name
    pub name: String,
    pub backend: BackendKind,      // Web | Dlna | Cast | Miracast
    pub addr: IpAddr,
    pub caps: Capabilities,
    pub meta: serde_json::Value,   // backend-specific (control URLs, ports, ...)
}

pub struct Capabilities {
    pub video_codecs: Vec<VideoCodec>,   // H264 (profile/level), HEVC, VP8, ...
    pub audio_codecs: Vec<AudioCodec>,   // AAC, MP3, LPCM, Opus
    pub max_resolution: (u32, u32),
    pub max_fps: u32,
    pub latency: LatencyClass,           // Low | Medium | High
}

pub struct StreamProfile {
    pub width: u32, pub height: u32, pub fps: u32,
    pub video_bitrate_kbps: u32,
    pub h264_profile: H264Profile,       // Baseline | Main | High
    pub gop_ms: u32, pub low_latency: bool,
    pub audio: AudioProfile,
}

#[async_trait]
pub trait Backend: Send + Sync {
    fn kind(&self) -> BackendKind;
    /// Long-running; emits DeviceUp/DeviceDown events.
    async fn discover(&self, tx: mpsc::Sender<DiscoveryEvent>) -> Result<()>;
    /// Which profile can this device take?
    fn negotiate(&self, dev: &Device, requested: &StreamProfile) -> StreamProfile;
    /// Start delivering `source` to the device. Returns a handle used to stop it.
    async fn start(&self, dev: &Device, source: StreamSource, p: &StreamProfile)
        -> Result<Box<dyn ActiveSession>>;
}

#[async_trait]
pub trait ActiveSession: Send {
    async fn stop(self: Box<Self>) -> Result<()>;
    fn events(&mut self) -> BoxStream<'static, SessionEvent>; // buffering, error, ended
}
```

---

## 5. Technology choices

| Concern | Choice | Notes / alternatives |
|---|---|---|
| Language | Rust (edition 2024), Tokio | — |
| Capture (Wayland) | `xdg-desktop-portal` ScreenCast via **`ashpd`** → PipeWire fd + node id | Mandatory on Wayland; user-consented. |
| Capture (X11) | GStreamer `ximagesrc` (or `pipewiresrc` via portal too) | Simple; supports `startx/starty/endx/endy` crop. |
| Audio capture | PipeWire/Pulse **monitor of the default sink** via `pulsesrc device=<sink>.monitor` (or `pipewiresrc` targeting the sink monitor) | Portal ScreenCast does not provide system audio. |
| Media framework | **GStreamer 1.22+** via `gstreamer-rs` | Muxers (`mpegtsmux`, `hlssink2`), encoders, `webrtcbin`. |
| Video encoders | HW: `vah264enc` (VA-API, gst-plugins-bad `va`), `nvh264enc`, `qsvh264enc`, `v4l2h264enc`. SW: `x264enc` (fallback `openh264enc`) | Probed at runtime; names differ between GStreamer versions. |
| Audio encoder | `avenc_aac` (gst-libav) or `fdkaacenc` if present; `opusenc` for WebRTC | |
| HTTP server | `axum` + `tower-http` (CORS, range, cache headers) | HLS, TS stream, web receiver, signalling. |
| WebRTC | GStreamer `webrtcbin` (primary); `str0m` as an alternative to evaluate | Own signalling (HTTP POST offer/answer, WHEP-style). |
| mDNS | `mdns-sd` (pure Rust) — or Avahi via D-Bus if system integration preferred | Cast uses `_googlecast._tcp`. |
| SSDP | `ssdp-client` or hand-rolled UDP (small) | DLNA MediaRenderer discovery. |
| SOAP/XML | `quick-xml` + `reqwest` | UPnP control & DIDL-Lite. |
| Cast protocol | `rust_cast` crate (evaluate) or own CASTV2 with `prost` + `tokio-rustls` | Cast devices use self-signed certs → custom verifier. |
| Miracast | `wpa_supplicant` P2P over D-Bus (`zbus`) or NetworkManager P2P API; own RTSP (`tokio` + small parser) | Hardest backend. |
| IPC | Unix socket, JSON-RPC 2.0 (`jsonrpsee` or minimal custom) + event stream | D-Bus interface is an option later. |
| CLI | `clap` v4, `comfy-table` | |
| GUI | `gpui-kit` 1.1 (Rust ≥ 1.100) | Q4 decided: `crates/thirai-gui`. |
| Config | TOML (`serde`, `toml`), XDG dirs (`directories`) | |
| Logging | `tracing`, `tracing-subscriber`, journald layer | Redact tokens. |
| Errors | `thiserror` in libs, `anyhow` in binaries | |
| CI | GitLab CI: `fmt`, `clippy -D warnings`, `test`, `build` | See §19. |

### System packages (Debian/Ubuntu dev setup)

```bash
sudo apt install build-essential pkg-config \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libgstreamer-plugins-bad1.0-dev \
  gstreamer1.0-plugins-{base,good,bad,ugly} gstreamer1.0-libav gstreamer1.0-pipewire \
  gstreamer1.0-vaapi gstreamer1.0-nice \
  libpipewire-0.3-dev xdg-desktop-portal xdg-desktop-portal-gnome   # or -kde / -wlr
sudo apt install iw wpasupplicant avahi-daemon avahi-utils gupnp-tools  # diagnostics
```

---

## 6. Repository and workspace layout

```
thirai/
├── Cargo.toml                  # [workspace]
├── IMPLEMENTATION_PLAN.md
├── README.md
├── .gitignore  .gitlab-ci.yml  rust-toolchain.toml  deny.toml
├── docs/
│   ├── protocols/              # notes: cast, dlna, miracast captures, quirks
│   ├── device-matrix.md        # tested TVs and results
│   └── troubleshooting.md
├── crates/
│   ├── thirai-core/              # types, traits, errors, events, profiles
│   ├── thirai-capture/           # portal (ashpd), pipewire/x11 source bin builder
│   ├── thirai-media/             # GStreamer pipeline builder, encoder probing, fan-out broker
│   ├── thirai-http/              # axum server: HLS, TS, receiver page, WebRTC signalling
│   ├── thirai-discovery/         # registry; mDNS + SSDP helpers
│   ├── thirai-backend-web/       # web-receiver backend (URL + QR + WebRTC/HLS)
│   ├── thirai-backend-dlna/      # UPnP AV control point
│   ├── thirai-backend-cast/      # CASTV2 client + Default Media Receiver
│   ├── thirai-backend-miracast/  # P2P + RTSP source + RTP/TS sender
│   ├── thirai-backend-airplay/   # stub / research
│   ├── thiraid/                  # daemon binary
│   ├── thirai-cli/               # `thirai` binary
│   └── thirai-gui/               # optional GUI
├── web/receiver/               # static receiver page (HTML/JS, hls.js vendored)
├── packaging/                  # deb, flatpak manifest, systemd user unit, desktop file
└── tests/                      # integration tests + mock receivers
```

---

## 7. Core media pipeline

### 7.1 Capture

**Wayland (primary path)**

1. Call `org.freedesktop.portal.ScreenCast` through `ashpd`:
   `CreateSession` → `SelectSources(types=MONITOR|WINDOW (|VIRTUAL later), cursor_mode=EMBEDDED, persist_mode=2)` → `Start`.
2. The portal returns PipeWire **node id(s)** and, via `OpenPipeWireRemote`, a **file descriptor**.
3. Feed GStreamer: `pipewiresrc fd=<fd> path=<node-id> do-timestamp=true keepalive-time=1000`.
4. Store the **restore token** (returned by the portal) in config so subsequent casts do not re-prompt (the user can revoke in system settings). Handle token rejection gracefully by falling back to the prompt.
5. Keep the portal session alive for the whole cast; close it on stop. Handle `Closed` signal (user clicked "stop sharing" in the compositor) → end the session cleanly.

**X11**

- `ximagesrc use-damage=false show-pointer=true [startx= starty= endx= endy=]`. Offer a monitor picker via XRandR geometry.

**Window capture** is the same portal flow with `types=WINDOW`.

**Future (nice-to-have):** portal source type `VIRTUAL` (where the compositor supports it, e.g. GNOME/Mutter) lets the TV act as an **extended monitor** rather than a mirror.

### 7.2 Audio

- Discover the default sink via PipeWire (`pw-dump`/`wpctl` or the `pipewire` crate) and capture `<sink-name>.monitor`.
- Resample to 48 kHz stereo. Encode AAC-LC (HLS/DLNA/Cast/Miracast-AAC) or Opus (WebRTC).
- Audio/video sync: both sources use the pipeline clock with `do-timestamp=true`; the muxer aligns on PTS. Expose a per-session `audio_delay_ms` knob because TVs differ.
- Optionally mute local output while casting (user setting, off by default).

### 7.3 Processing, scaling and colour

- Convert to NV12/I420 and scale to the negotiated profile (`videoconvert`/`videoscale`, or `vapostproc` / `glcolorconvert` on GPU paths to avoid CPU copies of DMA-BUFs).
- Fix the frame rate with `videorate` (30 fps default; 60 fps for low-latency profile when the receiver allows).
- Tag colorimetry as **BT.709, limited range** to avoid washed-out/crushed colours on TVs.
- Preserve aspect ratio: letterbox/pillarbox (`videobox` or compositor) when the TV aspect ratio differs.

### 7.4 Encoding

**Encoder probing at startup** (`ElementFactory::find`), preferred order:

1. `nvh264enc` (NVIDIA) · `vah264enc` (Intel/AMD VA) · `qsvh264enc` · `v4l2h264enc` (ARM/embedded)
2. `x264enc` (software; use `tune=zerolatency speed-preset=veryfast`)
3. `openh264enc` (fallback)

Each candidate is validated by running a 1-second test pipeline (a broken VA driver should not become the default). The result is cached.

**Profiles (defaults)**

| Profile | Res | FPS | Bitrate | H.264 | GOP | Use |
|---|---|---|---|---|---|---|
| `compat` | 1280×720 | 30 | 4 Mbps | Main L3.1 (Baseline for dongles) | 1 s | Old TVs, Miracast CBP |
| `standard` (default) | 1920×1080 | 30 | 8 Mbps | High L4.1 | 1 s | Most TVs |
| `smooth` | 1920×1080 | 60 | 12 Mbps | High L4.2 | 1 s | Receivers that accept it |
| `lowlat` | 1920×1080 | 30/60 | 8–10 Mbps CBR | Constrained Baseline / Main, **no B-frames** | 0.5–1 s | Web WebRTC, Miracast |
| `uhd` (opt-in) | 3840×2160 | 30 | 25 Mbps | HEVC/H.264 L5.1 | 1 s | Capable TVs/HW only |

Low-latency settings: no B-frames, no lookahead, CBR/VBV ≈ 1 frame, slice/intra-refresh optional, keyframe on demand (needed for new viewers and Miracast IDR requests: send a `GstForceKeyUnit` event upstream of the encoder).

### 7.5 Pipeline templates (reference — built programmatically with gstreamer-rs)

**HLS (DLNA-adjacent, Cast DMR, web fallback)**

```text
pipewiresrc fd=$FD path=$NODE do-timestamp=true
  ! videoconvert ! videoscale ! videorate
  ! video/x-raw,format=NV12,width=1920,height=1080,framerate=30/1
  ! x264enc tune=zerolatency speed-preset=veryfast bitrate=8000 key-int-max=30 bframes=0
  ! video/x-h264,profile=high ! h264parse config-interval=-1
  ! mux.

pulsesrc device=alsa_output.xxx.monitor
  ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2
  ! avenc_aac bitrate=160000 ! aacparse ! mux.

hlssink2 name=mux target-duration=1 playlist-length=4 max-files=8 \
  location=/run/user/$UID/thirai/$SESSION/seg_%05d.ts \
  playlist-location=/run/user/$UID/thirai/$SESSION/live.m3u8
```
(Segments in tmpfs; or keep in memory by using `splitmuxsink`/appsink and serving from a ring buffer to avoid disk I/O.)

**Raw MPEG-TS over HTTP (DLNA live)**

```text
... ! mpegtsmux name=mux alignment=7 ! appsink name=ts sync=false emit-signals=true
```
`appsink` buffers are pushed into a `tokio::sync::broadcast`-like ring; each HTTP client gets the stream starting at the last keyframe (needs a "GOP cache": keep the last N TS packets from the most recent PAT/PMT + IDR).

**WebRTC**

```text
... ! x264enc (lowlat) ! h264parse ! rtph264pay config-interval=-1 pt=102 ! webrtcbin
audio: ... ! opusenc ! rtpopuspay ! webrtcbin
```

**Miracast** — see §9.4 (TS packaging differs: PAT/PMT every ≤100 ms, 7×188-byte UDP payloads, LPCM/AAC audio per negotiated format).

### 7.6 Fan-out broker

```
 capture ─► convert/scale ─► encoder[profile A] ─► parse ─► tee ─┬─► appsink ► HLS muxer + HTTP
                           └► encoder[profile B] ─► ...          ├─► appsink ► TS muxer  ► DLNA HTTP / Miracast RTP
                                                                  └─► webrtcbin(s) (per peer)
```

- Encoders are created **lazily per distinct profile** and destroyed when the last consumer leaves.
- Each consumer registers through `StreamSource::subscribe(profile) -> Subscription` and receives encoded access units (`bytes::Bytes` + PTS/DTS + keyframe flag) from a bounded broadcast channel. Slow consumers are dropped to the next keyframe (never block capture).
- Dynamic bitrate: adjust `bitrate` property live based on feedback (WebRTC RTCP stats, Miracast RTCP RR, HTTP send-queue depth).

---

## 8. Device discovery

| Source | Mechanism | Detail |
|---|---|---|
| **Google Cast** | mDNS browse `_googlecast._tcp.local` | TXT: `id` (UUID), `fn` (friendly name), `md` (model), `ca` (capabilities bitfield; bit for video-out/audio-out), `ve`, `st`. Port usually 8009. Filter audio-only (`md` = "Google Home", `ca` has no video bit). |
| **DLNA** | SSDP `M-SEARCH` to `239.255.255.250:1900`, `ST: urn:schemas-upnp-org:device:MediaRenderer:1`; also listen for `NOTIFY` | Fetch `LOCATION` XML; parse `friendlyName`, `modelName`, `serviceList` (`AVTransport`, `RenderingControl`, `ConnectionManager`) control URLs. Call `ConnectionManager#GetProtocolInfo` to learn supported MIME/profiles → `Capabilities`. |
| **Web receiver** | No discovery — the host *is* the server. Show URL + QR + short code (e.g. `http://192.168.1.20:8080/r/ab12`) | Optional later: Samsung/LG remote APIs to open the URL on the TV. |
| **Miracast** | Wi-Fi P2P find via wpa_supplicant (`P2P_FIND`), peers with the WFD IE ("source/primary-sink") | Requires P2P-capable adapter. Peer list over D-Bus `fi.w1.wpa_supplicant1`. |
| **Manual** | `thirai add --backend cast 192.168.1.50` / `dlna http://…/desc.xml` | Needed for VLANs, mDNS-blocking APs. |

**Device registry**: in-memory map with TTL; devices expire if no refresh within `max-age` (SSDP) / mDNS goodbye. Emits `DeviceUp/Down` events to clients. Persist "known devices" to the state file for quick listing.

**Network interface handling:** enumerate interfaces, bind multicast sockets per interface, advertise stream URLs using the IP on the *same subnet as the receiver* (pick the local address by routing lookup to the receiver's IP). Handle multi-homed hosts and VPNs.

---

## 9. Backends in detail

### 9.1 Web receiver backend (P0)

**Idea:** The TV's browser opens `http://<host>:<port>/r/<session-token>`. The page plays the stream using WebRTC, falling back to HLS.

- `web/receiver/index.html` + minimal JS:
  1. Try WebRTC: `POST /r/<token>/offer` (SDP) → answer; `<video autoplay muted playsinline>`; unmute on click (autoplay policy).
  2. If `RTCPeerConnection` is missing or ICE fails in 3 s → HLS: native `<video src=".../live.m3u8">` (Tizen/webOS/Safari support native HLS) or `hls.js` (MSE).
  3. Show connection status, resolution, and a fullscreen button; auto-reconnect.
- Large-TV-friendly UI: no required keyboard; remote-control-friendly focus.
- Host UX: `thirai web` prints the URL and a QR code in the terminal; GUI shows it large. Optionally a short numeric PIN on the TV page that the host must confirm (prevents anyone else on the LAN from viewing).
- Codec constraint for TV browsers: **H.264 Constrained Baseline/Main** for WebRTC; Opus audio (fall back AAC in HLS).

### 9.2 DLNA / UPnP AV backend (P0)

**Flow**

1. Discover renderers (§8).
2. Start a TS or HLS stream endpoint on the HTTP server for this session.
3. SOAP `SetAVTransportURI` (with **DIDL-Lite** metadata) → `Play`.
4. Poll `GetTransportInfo` / `GetPositionInfo` (or subscribe via `SUBSCRIBE` GENA events) for state; on `STOPPED` unexpectedly → report error / auto-retry once.
5. On stop: `Stop`, tear down endpoint.

**SOAP example**

```http
POST /upnp/control/AVTransport1 HTTP/1.1
Content-Type: text/xml; charset="utf-8"
SOAPACTION: "urn:schemas-upnp-org:service:AVTransport:1#SetAVTransportURI"

<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"
            s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:SetAVTransportURI xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">
      <InstanceID>0</InstanceID>
      <CurrentURI>http://192.168.1.20:8080/s/TOKEN/live.ts</CurrentURI>
      <CurrentURIMetaData>&lt;DIDL-Lite ...&gt;...&lt;/DIDL-Lite&gt;</CurrentURIMetaData>
    </u:SetAVTransportURI>
  </s:Body>
</s:Envelope>
```

**DIDL-Lite item** must include `<res protocolInfo="http-get:*:video/mpeg:DLNA.ORG_PN=MPEG_TS_HD_NA_ISO;DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000">URL</res>` — flags indicate a *live, non-seekable, streaming* resource.

**HTTP server requirements for DLNA TVs**

- Response headers: `Content-Type: video/mpeg` (or `video/MP2T` — vendor dependent; make it configurable per device quirk), `transferMode.dlna.org: Streaming`, `contentFeatures.dlna.org: DLNA.ORG_OP=00;...`, `Connection: keep-alive`, `Cache-Control: no-cache`.
- No `Content-Length`; use chunked transfer or close-delimited response.
- Handle `HEAD` requests and `Range: bytes=0-` (TVs probe; respond 200 with full live stream or 206 semantic appropriate to the device).
- Start each client at the most recent keyframe + PAT/PMT.

**Quirks table** (`docs/device-matrix.md`, loaded as data in `quirks.toml`): MIME type, whether to send `contentFeatures`, DIDL `upnp:class` (`object.item.videoItem` vs `.videoItem.movie`), H.264 level limit, audio codec preference (AAC vs AC3 vs MP3), needs `.ts` suffix in URL. Match by `manufacturer`/`modelName` regex.

**Latency:** TVs buffer several seconds regardless; accept 3–10 s and document it. Lower with small GOP and `DLNA.ORG_FLAGS` tuned, but not controllable on most firmware.

### 9.3 Google Cast backend (P0)

**Stage A — Default Media Receiver (DMR), HLS pull** (feasible, well-trodden)

1. Connect TLS to `<ip>:8009` (self-signed device cert → accept but pin by device `id` from mDNS; Cast device authentication challenge is *not* required for senders choosing to skip verification, which is fine for a local tool).
2. Frame format: 4-byte big-endian length + protobuf `CastMessage { protocol_version, source_id, destination_id, namespace, payload_type, payload_utf8 | payload_binary }`.
3. Namespaces & sequence:
   - `urn:x-cast:com.google.cast.tp.connection` → `{"type":"CONNECT"}` to `receiver-0`
   - `urn:x-cast:com.google.cast.tp.heartbeat` → `PING` every 5 s, expect `PONG` (timeout 10–15 s → reconnect)
   - `urn:x-cast:com.google.cast.receiver` → `{"type":"LAUNCH","appId":"CC1AD845","requestId":N}` (Default Media Receiver); wait for `RECEIVER_STATUS` containing `transportId` + `sessionId`
   - CONNECT to the app `transportId`
   - `urn:x-cast:com.google.cast.media` → `LOAD`:
     ```json
     {"type":"LOAD","requestId":3,"autoplay":true,"currentTime":0,
      "media":{"contentId":"http://192.168.1.20:8080/s/TOKEN/live.m3u8",
               "streamType":"LIVE","contentType":"application/x-mpegURL"}}
     ```
   - Track `MEDIA_STATUS` (playerState `BUFFERING/PLAYING/IDLE` + `idleReason`).
   - Stop: `STOP` on receiver namespace (stops the app) and close.
4. **CORS is mandatory**: the receiver fetches playlists/segments with XHR/MSE, so the HTTP server must send `Access-Control-Allow-Origin: *` (and handle `OPTIONS`).
5. HLS must be Cast-friendly: H.264 High ≤ L4.1, AAC-LC stereo, 1–2 s segments, correct `EXT-X-TARGETDURATION`, `EXT-X-PROGRAM-DATE-TIME` optional, ideally `#EXT-X-INDEPENDENT-SEGMENTS`. Prefer MPEG-TS segments first; fMP4 later.
6. Typical latency 3–6 s. Mark as *Video mode*.

**Stage B (stretch) — Cast mirroring ("Cast Streaming")**

- Launch the Chrome Mirroring receiver app (app id `0F5096E8`; audio-only variant exists — verify current ids against the Open Screen sources before use), negotiate via `urn:x-cast:com.google.cast.webrtc` (`OFFER`/`ANSWER` with RTP-like streams, AES-CTR encryption keys exchanged in OFFER), send encrypted RTP over UDP with Cast's custom RTCP feedback.
- The Chromium **Open Screen** library contains a reference sender; evaluate wrapping it via FFI or porting the sender state machine to Rust. Treat as a separate research milestone — high effort, high payoff (100–300 ms).

### 9.4 Miracast backend (P1 — highest risk)

Miracast = **Wi-Fi Display (WFD)**. The Linux machine is the **source**, the TV/dongle is the **sink**.

**Prerequisites check (`thirai doctor`)**

- `iw list` shows `P2P-client` and `P2P-GO` in supported interface modes.
- `wpa_supplicant` built with P2P (`CONFIG_P2P`, `CONFIG_WIFI_DISPLAY`) and D-Bus control enabled.
- NetworkManager's P2P device support (NM ≥ 1.16) or run wpa_supplicant P2P control ourselves with the interface set unmanaged.
- Concurrency: if the adapter can't run STA + P2P on different channels, the infrastructure Wi-Fi connection will **drop or move channel** during casting. Warn the user; recommend Ethernet for the host's normal connectivity.

**Phases**

1. **P2P discovery** – `P2P_FIND`; collect peers whose WFD subelements indicate *sink* (device type: primary-sink or dual role). Show names in the registry.
2. **P2P connection** – `P2P_CONNECT <peer> pbc` (push-button) with GO intent chosen so the **sink typically ends up GO** (many sinks insist). Obtain the IP via DHCP (we run a client) or static addressing if we are GO (run a tiny DHCP server or use `dnsmasq`/NM-shared — prefer letting NM manage the `p2p-wlan` link).
3. **RTSP control (WFD session)**: we, the source, **listen** on the RTSP port advertised in our WFD device-info subelement (default **7236**); the sink connects to us.

   | Msg | Direction | Purpose |
   |---|---|---|
   | M1 | Source → Sink `OPTIONS` | Capabilities of RTSP methods (`org.wfa.wfd1.0`) |
   | M2 | Sink → Source `OPTIONS` | Sink asks the same; we reply with `Public: org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER` |
   | M3 | Source → Sink `GET_PARAMETER` | Query `wfd_video_formats`, `wfd_audio_codecs`, `wfd_client_rtp_ports`, `wfd_content_protection`, `wfd_display_edid`, … |
   | M4 | Source → Sink `SET_PARAMETER` | Choose format (resolution/profile/level), audio codec, RTP ports, presentation URL |
   | M5 | Source → Sink `SET_PARAMETER` | `wfd_trigger_method: SETUP` |
   | M6 | Sink → Source `SETUP` | Sink gives its RTP port + session id (transport `RTP/AVP/UDP;unicast;client_port=…`) |
   | M7 | Sink → Source `PLAY` | Streaming starts |
   | later | either | `wfd_idr_request` (sink wants a keyframe), keepalive `GET_PARAMETER`, `TEARDOWN` |

4. **Media**: RTP/UDP carrying **MPEG-TS** (payload type 33): H.264 (CBP/CHP, levels per negotiated `wfd_video_formats` bitmask: e.g. 1280×720p30 CEA / 1920×1080p30), audio LPCM 48 kHz or AAC (per `wfd_audio_codecs`). TS rules: PAT/PMT every ≤ 100 ms, PCR on video PID ≤ 40 ms, 7 TS packets (1316 B) per UDP datagram, constant bitrate preferred. Handle RTCP receiver reports and IDR requests.
5. **HDCP** (`wfd_content_protection`): do not implement; advertise none. Most sinks accept unprotected streams; some refuse (document in quirks).
6. **Teardown**: RTSP `TEARDOWN` → `P2P_GROUP_REMOVE` → restore NM state.

**Implementation approach**

- Study **GNOME Network Displays** (source implementation: NM P2P + GStreamer + RTSP) and **MiracleCast** for message formats and sink quirks. *Licence caution:* GND is GPL-3.0; copying code forces GPL-3 on this project (Q5). Re-implement from the spec/captures if a permissive licence is desired.
- Build in this order: (a) P2P discovery + connect only; (b) RTSP M1–M7 against a **test sink** (GND in sink mode on a second Linux laptop, or a Windows PC "Connect" app); (c) TS/RTP sender with fixed 720p30; (d) negotiate formats; (e) quirk handling for real TVs.
- Use `tcpdump`/Wireshark captures from a known-good source (Windows/Android → TV) as the ground truth.

**Realistic expectations:** works well on many Samsung/LG TVs and Microsoft Wireless Display Adapters, flaky on cheap dongles; entirely dependent on the Wi-Fi chipset/driver (Intel AX2xx/BE2xx usually OK; Realtek/Broadcom vary; some Atheros lack P2P).

### 9.5 AirPlay (P3 — research only)

- Sender-side screen mirroring requires FairPlay pairing; no maintained open sender. **Do not ship.**
- Feasible subset to evaluate later: AirPlay "video URL" push (`POST /play`) to receivers that accept unauthenticated/transient-pair access (Apple TV requires pairing; Samsung/LG AirPlay 2 may require PIN). Test with UxPlay as a target.

---

## 10. Session manager, daemon and IPC

### 10.1 Daemon (`thiraid`)

- Runs as a **systemd user service** (`thiraid.service`, socket-activated via `thiraid.socket`) or foreground via CLI `thirai daemon`.
- Owns: Tokio runtime, discovery tasks, HTTP server, GStreamer main loop thread, active sessions.
- Starts discovery lazily (on first client or on `thirai scan`), stops when idle for N minutes to reduce multicast noise.

### 10.2 Session state machine

```
Idle ─► RequestingCapture ─► Starting(device) ─► Streaming ─► Stopping ─► Idle
              │ user denies           │ error                │ receiver stopped /
              ▼                       ▼                      ▼ network lost
            Failed ◄──────────────── Failed ◄─────────── Reconnecting (≤3 tries) ─► Streaming|Failed
```

- A **capture session** (portal + pipeline) is shared; multiple **casts** (device targets) attach to it.
- Reference counting: capture stops when the last cast detaches.
- Watchdogs: no encoded frames for 5 s → restart capture; receiver heartbeat lost → reconnect; HTTP client count = 0 for 30 s while "Streaming" → warn.

### 10.3 IPC API (JSON-RPC 2.0 over Unix socket `$XDG_RUNTIME_DIR/thirai/thiraid.sock`)

| Method | Params | Returns |
|---|---|---|
| `devices.list` | `{backend?}` | `[Device]` |
| `devices.add` | `{backend, address}` | `Device` |
| `scan.start / scan.stop` | | |
| `cast.start` | `{device_id, source: "monitor"\|"window"\|"region", profile?, audio?: bool}` | `{session_id}` |
| `cast.stop` | `{session_id}` | |
| `cast.list` | | `[SessionInfo]` |
| `cast.update` | `{session_id, profile?, audio_delay_ms?, mute_local?}` | |
| `web.share` | `{source, profile?}` | `{url, qr_svg, pin}` |
| `doctor.run` | | `[Check{name, status, hint}]` |
| `events.subscribe` | | stream of `DeviceUp/Down`, `SessionState`, `Stats` |

Socket file mode `0600`; peer credential check (`SO_PEERCRED`) ensures same UID.

---

## 11. CLI and GUI

### CLI (`thirai`)

```text
thirai scan                          # list devices found (live for N seconds)
thirai devices                       # known devices
thirai start "Living Room TV"        # mirror primary monitor, auto backend/profile
thirai start tv --monitor 2 --profile lowlat --no-audio
thirai start tv --window             # portal window picker
thirai web                           # print URL/QR for browser-on-TV
thirai status                        # sessions, stats (fps, bitrate, clients, latency estimate)
thirai stop [session|--all]
thirai doctor                        # environment checks (see §20.2)
thirai add --backend dlna http://192.168.1.50:9197/dmr
thirai config get|set <key> [value]
```

Exit codes: 0 ok, 2 usage, 3 daemon unreachable, 4 device not found, 5 capture denied, 6 backend error.

### GUI (optional, M7)

- Tray/menu-bar icon + main window: device list (icons by backend, signal/latency badge), big "Cast" button, source picker (screen/window), quality dropdown, audio toggle, active-session cards with stats, "Show TV URL / QR" for web mode, `Doctor` page with fix hints.
- Follow GPUI Kit design guides if `gpui-kit` is chosen (Q4).
- GUI talks only to `thiraid` over the same JSON-RPC socket.

---

## 12. Configuration

`~/.config/thirai/config.toml`

```toml
[general]
default_profile = "standard"
preferred_backend_order = ["cast", "dlna", "web", "miracast"]
interface = "auto"           # or "wlp3s0"
mute_local_audio = false

[capture]
restore_token_path = "~/.local/state/thirai/portal-token"   # or inline, 0600
cursor = "embedded"

[encoder]
prefer = ["nvh264enc", "vah264enc", "x264enc"]   # empty = auto
force_software = false

[http]
bind = "auto"                # interface IP chosen per receiver
port = 0                     # 0 = random, or fixed e.g. 8080 for firewall rules
token_ttl_minutes = 480

[miracast]
enabled = false              # opt-in until stable
p2p_interface = "auto"

[quirks]
file = "~/.config/thirai/quirks.toml"     # overrides bundled device quirks
```

State (known devices, tokens) in `~/.local/state/thirai/`. Runtime files (HLS segments, sockets) in `$XDG_RUNTIME_DIR/thirai/`.

---

## 13. Security and privacy

Screen content is highly sensitive; the HTTP server is a LAN-exposed attack surface.

1. **Consent:** capture only through the portal (explicit prompt). Show a persistent indicator (tray/CLI status) while casting. Never start capture without a user-initiated request.
2. **Unguessable URLs:** each cast session gets a 128-bit random token in the path (`/s/<token>/…`). Tokens expire at session end and after `token_ttl`. Constant-time compare; no directory listing; 404 for everything else.
3. **Binding:** bind only on interfaces/IPs routed to the chosen receiver (not `0.0.0.0` by default). Reject requests from outside the local subnet unless configured.
4. **Per-device ACL (optional):** after the receiver fetches the stream, restrict that token to the receiver's source IP (`allow_ip`), which blocks token sharing/sniffing from other hosts. (Cast and DLNA receivers fetch from their own IP; web receivers may sit behind NAT/proxy — make it a setting.)
5. **Web receiver PIN:** require a 4–6 digit PIN confirmed on the host before the first byte of video is served to a browser.
6. **Transport:** plain HTTP is unavoidable for most TVs (no custom CA). Document that anyone on the LAN who can sniff traffic can see the stream; recommend trusted networks; WebRTC path is DTLS-SRTP encrypted.
7. **Control channel:** Cast uses TLS (self-signed; pin cert fingerprint per device id after first connect, warn on change). UPnP SOAP is unauthenticated by nature.
8. **IPC:** Unix socket `0600`, same-UID check.
9. **Logging:** redact tokens and URLs at `info`; full only at `trace` with an explicit flag. Never log SDP/ICE credentials.
10. **Firewall:** `thirai doctor` detects ufw/firewalld rules and prints the exact commands to allow: mDNS `5353/udp`, SSDP `1900/udp`, the HTTP port (`tcp`), WebRTC UDP range (fixed `rtp-port-range`), Miracast RTP/RTSP ports on the P2P interface only.
11. **Dependencies:** `cargo deny` + `cargo audit` in CI; pin GStreamer ≥ latest security release.
12. **Privacy of project data:** no telemetry. Any future crash reporting must be opt-in and strip device names/IPs.
13. **Secrets:** none committed; restore tokens/device pins live in user state files with `0600`.

---

## 14. Performance and latency budget

### Latency budget (glass-to-glass)

| Stage | Video mode (HLS) | Low-latency (WebRTC / Miracast) |
|---|---|---|
| Capture (compositor → PipeWire) | 16–33 ms | 16–33 ms |
| Convert/scale | 2–5 ms (GPU) / 5–15 ms (CPU) | same |
| Encode | 10–40 ms HW · 15–60 ms x264 veryfast | 5–20 ms HW · 10–30 ms x264 zerolatency |
| Mux + segmenting | 1–2 s segment × 2–3 buffered ≈ **2–4 s** | 5–20 ms |
| Network (Wi-Fi) | 2–20 ms | 2–20 ms (jitter!) |
| Receiver buffer | 1–3 s (player policy) | 30–100 ms |
| Decode + display | 20–50 ms | 20–50 ms |
| **Total** | **~3–8 s** | **~120–300 ms** |

### Resource targets (1080p30, mid-range laptop)

- HW encode: < 10 % of one CPU core + modest GPU; SW x264 veryfast: ≤ 1.5 cores.
- RSS < 150 MB for daemon + pipeline.
- Zero-copy DMA-BUF path where possible (PipeWire → VA/NVENC) to avoid readbacks; fall back to SHM copies if the driver chain fails.
- Bitrate adaptation: step down 25 % on sustained send-queue growth / packet loss > 2 %; step up slowly (+10 % per 10 s) with a ceiling at the profile max.

### Measuring

- Built-in `thirai status --stats`: capture fps, encode fps, dropped frames, queue depth, bitrate, per-client throughput.
- Latency test harness: render a millisecond counter on the host screen, photograph TV + screen together; or use a flashing patch and a photodiode for repeatability.

---

## 15. Testing strategy

### 15.1 Unit tests

- DIDL-Lite generation/parsing; SOAP envelopes; SSDP parser; CASTV2 framing and JSON messages; RTSP parser/serializer (WFD messages M1–M7); MPEG-TS packet alignment; token generation/validation; profile negotiation; quirks matching.
- Property tests (`proptest`) for parsers (SSDP, RTSP, DIDL).

### 15.2 Integration tests (no hardware)

| Target | Mock / stand-in |
|---|---|
| DLNA | `gmrender-resurrect` (Linux UPnP renderer) or a Rust mock renderer asserting SOAP calls + fetching the stream |
| Cast | Rust mock CASTV2 receiver (TLS + protobuf) that emulates LAUNCH/LOAD and then GETs the HLS URL with `Origin` header to verify CORS |
| Web | Headless Chromium/Playwright opens receiver page against the daemon; assert decoded frames (`requestVideoFrameCallback`) |
| Miracast | Second Linux machine running GNOME Network Displays as sink, or recorded RTSP transcripts replayed against our source state machine |
| Capture | GStreamer `videotestsrc` + `audiotestsrc` swapped in for `pipewiresrc` via an env/feature flag |
| Media | Pipeline smoke tests: each encoder variant produces decodable output (`ffprobe`/GStreamer decode), keyframe interval correct, A/V sync within ±40 ms |

### 15.3 Real-device matrix (`docs/device-matrix.md`)

Maintain a table: *Device · Firmware · Backend · Profile · Works? · Latency · Notes/quirks*. Minimum before v1.0 release: 1 Samsung, 1 LG, 1 Chromecast/Google TV, 1 Miracast dongle/TV, 1 generic Android TV browser.

### 15.4 Soak and failure tests

- 4-hour continuous cast, memory/handle leak check.
- Wi-Fi drop/rejoin, AP roaming, receiver power-cycle mid-cast, host suspend/resume, compositor restart, portal "stop sharing" click, monitor hot-unplug, audio device switch mid-session.

### 15.5 CI

- GitLab CI stages: `lint` (fmt, clippy `-D warnings`) → `test` (unit + mock integration in a container with GStreamer) → `build` (release, deb) → `audit` (cargo-deny/audit).
- Hardware tests are manual/nightly on a self-hosted runner with a TV lab (optional).

---

## 16. Packaging and distribution

| Format | Notes |
|---|---|
| **`.deb`** (`cargo-deb`) | Primary target. Depends on GStreamer plugin packages, `xdg-desktop-portal`; ships systemd user unit + desktop file. Full Miracast support (needs system D-Bus access to wpa_supplicant/NM). |
| **Flatpak** | Portal-friendly (good for capture). Needs `--share=network`, `--socket=pulseaudio`, `--socket=wayland`, `--filesystem=xdg-run/pipewire-0`. Miracast needs `--system-talk-name=fi.w1.wpa_supplicant1` and NM access → likely **Miracast disabled** in Flatpak (document). Multicast works under `--share=network`. |
| **AppImage** | Possible but GStreamer plugin bundling is painful; low priority. |
| **crates.io / `cargo install`** | For CLI users (document system deps). |
| **AUR / Nix** | Community-friendly follow-up. |

Release flow: semantic versioning; release notes with features, fixes, known limitations, upgrade notes.

---

## 17. Milestones and task breakdown

Estimates are rough solo-developer effort assuming part-time; hardware availability is the main schedule risk.

### M0 — Foundations and spikes (≈ 1 week)

- [ ] Resolve open questions Q1–Q3, Q6; inventory TVs and Wi-Fi hardware.
- [ ] Initialise git repo (§19); Cargo workspace, CI skeleton, `rust-toolchain.toml`, lint config.
- [ ] **Spike A (capture):** portal ScreenCast via `ashpd` → `pipewiresrc` → `autovideosink`; confirm restore token reuse.
- [ ] **Spike B (encode):** probe encoders; x264 and HW → file; verify with `ffprobe`.
- [ ] **Spike C (Miracast feasibility):** `iw list`, wpa_supplicant P2P find, see the TV in `P2P_PEER`. Go/no-go for M8.
- [ ] **Spike D (Cast/DLNA):** `go-chromecast`/`pychromecast` and `gupnp-av-cp`/`gmrender` manual casts of a test HLS stream to the real TVs to confirm each TV accepts the planned stream format.
- **Exit criteria:** screen visible locally from the pipeline; list of TVs and which protocols each works with; written quirks.

### M1 — Core engine + local HLS (≈ 1–2 weeks)

- [ ] `thirai-core` types/traits; `thirai-capture` (portal + X11 + test source); `thirai-media` pipeline builder with encoder probing and profiles.
- [ ] Fan-out broker with bounded channels and keyframe-aware subscribers.
- [ ] Audio capture (default sink monitor), AAC encode, A/V sync check.
- [ ] `thirai-http`: HLS serving from tmpfs/ring buffer, token routing, CORS, cache headers.
- **Exit criteria:** `thiraid` serves a playable `live.m3u8` that VLC/Chrome plays with audio, 1080p30, < 10 % CPU on HW encode, stable 30 min.

### M2 — Web receiver backend + CLI skeleton (≈ 1 week)

- [ ] Receiver page (HLS first), QR/URL output, PIN confirmation.
- [ ] JSON-RPC IPC, `thiraid` lifecycle, `thirai web|status|stop|doctor` (basic).
- **Exit criteria:** TV browser (Samsung/LG) plays the screen via HLS; stop works; stale tokens return 404.

### M3 — DLNA backend (≈ 1–2 weeks)

- [ ] SSDP discovery + device description + `GetProtocolInfo`.
- [ ] SOAP control: `SetAVTransportURI`/`Play`/`Stop`/status polling; DIDL-Lite builder.
- [ ] TS-over-HTTP live endpoint with GOP cache; HEAD/Range handling; DLNA headers.
- [ ] Quirks mechanism + first quirks for tested Samsung/LG models.
- **Exit criteria:** `thirai start "<Samsung TV>"` shows the desktop with audio; auto-recovers once on transient stop; documented latency.

### M4 — Google Cast backend (≈ 1–2 weeks)

- [ ] mDNS discovery with capability filtering.
- [ ] CASTV2 TLS client, heartbeat, connect/launch/load/status/stop; reconnect logic.
- [ ] HLS tuned for DMR; CORS verified.
- **Exit criteria:** cast to Chromecast/Google TV works for ≥ 1 h; stop returns the TV to its home screen.

### M5 — Daemon polish and UX (≈ 1 week)

- [ ] Multi-session support, ref-counted capture, watchdogs, reconnect policy.
- [ ] Config file, device persistence, `thirai add` manual entries, `thirai doctor` (firewall, portal, encoders, P2P).
- [ ] Systemd user unit + socket activation; structured logging with redaction.
- **Exit criteria:** two TVs cast simultaneously from one capture; documented troubleshooting; no leaked processes on stop/crash.

### M6 — Low-latency WebRTC path (≈ 2 weeks)

- [ ] `webrtcbin` integration, signalling endpoints, per-peer pipeline branches, keyframe-on-demand.
- [ ] Bitrate adaptation from RTCP/`get-stats`.
- [ ] Receiver page: WebRTC-first with HLS fallback.
- **Exit criteria:** ≤ 300 ms glass-to-glass over 5 GHz Wi-Fi on a TV browser; fallback works on a TV without WebRTC.

### M7 — GUI (≈ 2 weeks, optional/parallelisable)

- [x] Device list, source picker, start/stop, QR/URL view, Doctor dialog, shared `thirai-client` crate.
- [ ] Stats (once `thiraid` measures them), tray integration, general settings.
- **Exit criteria:** every CLI flow reachable from the GUI; accessibility/keyboard navigation checked.

### M8 — Miracast backend (≈ 4–8 weeks, gated by M0 Spike C)

- [ ] P2P discovery and connect (wpa_supplicant D-Bus / NM).
- [ ] RTSP source state machine M1–M7 + keepalive/IDR request; test against reference sink.
- [ ] MPEG-TS/RTP sender with correct PAT/PMT/PCR cadence; format negotiation from `wfd_video_formats`.
- [ ] Network-state management (restore Wi-Fi), error mapping, quirks for real TVs/dongles.
- **Exit criteria:** stable 720p30 then 1080p30 mirroring to ≥ 2 distinct sinks for 30 min; clean teardown restores networking.

### M9 — Hardening and release (≈ 1–2 weeks)

- [ ] Soak/failure tests (§15.4), security review (use the security-audit pass), dependency audit.
- [ ] `.deb` + Flatpak packaging, README, user docs, `device-matrix.md` complete.
- [ ] Tag `v0.1.0` via the release flow (§19).

### M10 — Stretch / research

- Cast mirroring protocol (Open Screen) for low-latency Chromecast.
- AirPlay video-URL push; vendor remote APIs ("open receiver URL on TV", wake-on-LAN, volume).
- Virtual extended-display mode via portal `VIRTUAL` source.
- HEVC/4K profile, HDR tone-mapping, PipeWire audio per-application capture.
- D-Bus API for desktop integration (GNOME Shell extension "Cast" quick-settings toggle).

### Dependency graph

```
M0 ─► M1 ─┬─► M2 ─► M3 ─► M5 ─► M9
          │          └► M4 ─┘
          ├─► M6 (needs M1, M2)
          ├─► M7 (needs M5 IPC)
          └─► M8 (needs M1; gated by Spike C) ─► M9
```

---

## 18. Risks and mitigations

| # | Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|---|
| R1 | Wi-Fi adapter lacks P2P / unstable P2P driver | High | Miracast unusable on that machine | Spike C early; `doctor` check; position Miracast as optional; suggest USB P2P-capable adapter or alternatives (web/DLNA/Cast) |
| R2 | TV-specific DLNA quirks (metadata, MIME, codecs) | High | Backend works on some TVs only | Quirks data file, packet captures from other senders, device matrix, community-editable overrides |
| R3 | HLS latency considered too high | Medium | Poor UX for presentations/gaming | Document; deliver WebRTC and Miracast "low-latency" modes; segment/GOP tuning |
| R4 | Portal/compositor differences (GNOME/KDE/wlroots), restore tokens, DMA-BUF formats | Medium | Capture failures or green frames | Test on all three; fallbacks to SHM path; version-guard on portal features |
| R5 | HW encoder bugs / driver mismatches | Medium | Corrupt output | Validate encoders at startup with a test run; auto fallback; override option |
| R6 | CASTV2 changes / DMR behaviour changes | Low–Med | Breakage after firmware update | Keep Cast backend isolated; integration tests with mock + periodic real-device checks |
| R7 | Licensing (GPL code reuse; patented codecs) | Medium | Distribution constraints | Decide Q5 early; use system GStreamer plugins (user-installed) for x264/AAC; no bundled codecs |
| R8 | LAN exposure of screen content | Medium | Privacy breach | §13: tokens, IP binding/ACL, PIN, short TTL, status indicator |
| R9 | mDNS/SSDP blocked by AP isolation, VLANs, firewalls | High (home mesh / corporate) | "No devices found" | Manual add, `doctor` diagnostics, clear docs (disable client isolation, mDNS reflector) |
| R10 | Scope creep from "support every TV" | High | Never ships | Strict priority order P0 → P1 → P2; each backend behind a feature flag; v0.1 = Web + DLNA + Cast |
| R11 | Flatpak sandbox blocks Miracast/system access | High | Reduced Flatpak feature set | Primary distribution via deb; document Flatpak limits |
| R12 | Audio capture differences (PipeWire vs Pulse, multiple sinks) | Medium | Silent casts or wrong source | Sink picker, `audio_source` config, monitor discovery tests |

---

## 19. Repository workflow

- Commits are atomic: `<type>(<scope>): <short description>`, with types `feat|fix|refactor|test|docs|ci|chore|revert`.
- Before pushing: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo build --release`; review the diff for secrets, debug logging and generated files.
- `.gitignore` excludes `target/`, `dist/`, `*.log`, `.env`, `*.key`, `.idea/`, `.zed/` and packet captures (`*.pcap`).
- Releases use semantic versioning and an annotated tag `vX.Y.Z` on the released commit. Published tags are never moved.

---

## 20. Appendices

### 20.1 Useful commands and diagnostics

```bash
# Capture / portal
busctl --user introspect org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop | grep ScreenCast
pw-dump | jq '.[] | select(.info.props."media.class"=="Video/Source")'
gst-launch-1.0 videotestsrc ! videoconvert ! x264enc tune=zerolatency ! fakesink

# Encoder inventory
gst-inspect-1.0 | grep -E 'h264enc|x264|vaapi|nvh264|qsv'

# Discovery
avahi-browse -rt _googlecast._tcp
gssdp-discover -n 5 --target urn:schemas-upnp-org:device:MediaRenderer:1   # gupnp-tools
iw list | sed -n '/Supported interface modes/,/Band/p'                     # look for P2P-client / P2P-GO

# Miracast debugging
wpa_cli -i wlan0 p2p_find && wpa_cli -i wlan0 p2p_peers
sudo tcpdump -i p2p-wlan0-0 -w /tmp/miracast.pcap 'port 7236 or udp'

# DLNA stream sanity
ffprobe -hide_banner http://HOST:PORT/s/TOKEN/live.ts
curl -I http://HOST:PORT/s/TOKEN/live.ts
```

### 20.2 `thirai doctor` checks

| Check | Pass condition | Hint on fail |
|---|---|---|
| Session type | Wayland or X11 detected | — |
| Portal | `org.freedesktop.portal.ScreenCast` present & version ≥ 4 | Install `xdg-desktop-portal-<desktop>` |
| PipeWire | `pipewire`/`wireplumber` running | Enable user services |
| GStreamer plugins | required elements found | List missing packages |
| Encoders | ≥ 1 validated H.264 encoder; reports HW/SW | Install VA/NVENC drivers |
| Audio monitor | default sink monitor found | Select an output device |
| Network | interface up, multicast enabled | — |
| Firewall | ports allowed or firewall inactive | Print `ufw`/`firewall-cmd` rules |
| mDNS/SSDP | Avahi reachable / UDP 1900 listen OK | Disable AP client isolation |
| Miracast | P2P modes present, wpa_supplicant P2P, NM state | Capability explanation |
| Clock | NTP synced (TLS cert/time sanity for Cast) | — |

### 20.3 Quirks file format (`quirks.toml`)

```toml
[[quirk]]
match = { manufacturer = "Samsung", model = "UE.*" }
backend = "dlna"
http_content_type = "video/mpeg"
send_content_features = true
didl_class = "object.item.videoItem"
max_h264_level = "4.1"
audio = "aac"
url_suffix = ".ts"

[[quirk]]
match = { manufacturer = "LG", model = ".*webOS.*" }
backend = "dlna"
http_content_type = "video/mp2t"
```

### 20.4 Reference material to consult

- Google Cast: CASTV2 protocol descriptions (community: `node-castv2`, `pychromecast`, `go-chromecast`), Chromium **Open Screen** repository (Cast Streaming sender/receiver).
- UPnP Forum: *AVTransport:1*, *ConnectionManager:1*, *MediaRenderer:1* specs; DLNA Guidelines for `protocolInfo` / flags.
- Wi-Fi Alliance: *Wi-Fi Display Technical Specification* (RTSP M1–M7, WFD subelements); Wi-Fi P2P spec.
- Open-source references: GNOME Network Displays, MiracleCast, `gmrender-resurrect`, UxPlay, `gst-plugins-rs` (WebRTC/WHEP).
- GStreamer docs: `pipewiresrc`, `hlssink2`, `mpegtsmux`, `webrtcbin`, VA/NVENC encoder properties.
- xdg-desktop-portal: ScreenCast interface docs; `ashpd` crate docs.

### 20.5 Definition of Done for v0.1.0

- [ ] Wayland (GNOME + KDE) and X11 capture works; restore token avoids repeated prompts.
- [ ] Web receiver, DLNA and Google Cast backends cast 1080p30 with audio for ≥ 1 h on at least one real device each.
- [ ] CLI complete; `thirai doctor` accurate; systemd user unit shipped.
- [ ] Security measures in §13 implemented and reviewed; no tokens in default logs.
- [ ] `cargo fmt`, `clippy -D warnings`, tests, and `cargo deny` green in CI.
- [ ] `device-matrix.md` populated; known limitations documented (HLS latency, Miracast status).
- [ ] `.deb` package builds and installs on a clean Ubuntu LTS VM.
