# Device Compatibility Matrix

| Device | Firmware | Backend | Profile | Works? | Latency | Notes / Quirks |
|---|---|---|---|---|---|---|
| Samsung Smart TV | — | DLNA / Web | standard | Untested | — | Requires DIDL-Lite `DLNA.ORG_FLAGS` |
| LG webOS TV | — | DLNA / Web | standard | Untested | — | `video/mp2t` MIME preferred |
| Chromecast / Google TV | — | Cast (DMR) | standard | Untested | 3–6 s | Requires CORS `Access-Control-Allow-Origin: *` |
| Xiaomi MiTV-MOOR0 | Cast 3.72.446070 | Cast (DMR) | standard | Test pattern fetched steadily at 1080p30; picture not visually confirmed | — | Remote app exit ends the session |
| Xiaomi TV | — | Miracast | 1080p30 | Works; picture and text confirmed good by the user | Acceptable to the user; not measured | Visible only while its Miracast screen is open. 720p30 at 4 Mbps also plays, but desktop text is unreadable |
| Samsung UA43AU7600KXXL | — | DLNA | standard | Real screen and test pattern play at 1080p30 (TV reports `PLAYING` for over a minute) | ~4–6 s (estimated from playback position) | Refuses to play if the `HEAD` reply says `content-length: 0` |
| Samsung UA43AU7600KXXL | — | Miracast | 720p30 | Connected and streamed for 25 s; picture not visually confirmed | — | About 18 s to connect; laptop was on its usual Wi-Fi afterwards |
| Generic TV Browser | — | Web | standard | Untested | 3–6 s | Native HLS (Tizen/webOS) or `hls.js` |
