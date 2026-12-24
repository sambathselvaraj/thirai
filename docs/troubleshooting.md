# Troubleshooting

## 1. Run `thirai doctor`

```bash
thirai doctor
```

Checks Wayland/X11 session, `xdg-desktop-portal` ScreenCast, PipeWire, GStreamer plugins/encoders, audio monitor, network multicast, firewall rules, and Miracast P2P capability.

## 2. Firewall rules

Allow mDNS (`5353/udp`), SSDP (`1900/udp`), and the HTTP streaming port (`tcp`):

```bash
# UFW
sudo ufw allow 5353/udp
sudo ufw allow 1900/udp
# If using a fixed http.port in ~/.config/thirai/config.toml (e.g. 8080):
sudo ufw allow 8080/tcp

# firewalld
sudo firewall-cmd --add-service=mdns --permanent
sudo firewall-cmd --add-port=1900/udp --permanent
sudo firewall-cmd --add-port=8080/tcp --permanent
sudo firewall-cmd --reload
```

## 3. No devices found

- Ensure host and TV are on the same LAN/VLAN and AP client isolation is disabled.
- Use `thirai add --backend cast <ip>` or `thirai add --backend dlna <description-url>` for manual registration across subnets.
