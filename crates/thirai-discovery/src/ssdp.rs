use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use quick_xml::Reader;
use quick_xml::events::Event;
use thirai_core::{
    AudioCodec, BackendKind, Capabilities, CastError, Device, DeviceId, DiscoveryEvent,
    LatencyClass, Result, VideoCodec,
};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

pub const SSDP_ADDR: &str = "239.255.255.250:1900";
pub const MEDIA_RENDERER_ST: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsdpMessage {
    pub is_response: bool,
    pub headers: HashMap<String, String>,
}

/// Parses an SSDP HTTP-like UDP datagram (M-SEARCH response or NOTIFY).
pub fn parse_ssdp_message(raw: &str) -> Option<SsdpMessage> {
    let mut lines = raw.lines();
    let start = lines.next()?.trim();
    let is_response = if start.starts_with("HTTP/1.") && start.contains("200") {
        true
    } else if start.starts_with("NOTIFY ") {
        false
    } else {
        return None;
    };

    let mut headers = HashMap::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some(SsdpMessage {
        is_response,
        headers,
    })
}

pub fn build_msearch_packet(st: &str, mx_secs: u8) -> Vec<u8> {
    format!(
        "M-SEARCH * HTTP/1.1\r\n\
         HOST: {SSDP_ADDR}\r\n\
         MAN: \"ssdp:discover\"\r\n\
         MX: {mx_secs}\r\n\
         ST: {st}\r\n\r\n"
    )
    .into_bytes()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DlnaDeviceDesc {
    pub udn: String,
    pub friendly_name: String,
    pub manufacturer: Option<String>,
    pub model_name: Option<String>,
    pub av_transport_control_url: Option<String>,
    pub connection_manager_control_url: Option<String>,
}

/// Parses a UPnP device description XML document.
pub fn parse_device_description(xml: &str, base_url: &str) -> Result<DlnaDeviceDesc> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut current_tag = String::new();
    let mut in_service = false;
    let mut svc_type = String::new();
    let mut svc_control = String::new();

    let mut udn = String::new();
    let mut friendly_name = String::new();
    let mut manufacturer = None;
    let mut model_name = None;
    let mut av_transport_control_url = None;
    let mut connection_manager_control_url = None;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let local = name.rsplit(':').next().unwrap_or(&name).to_string();
                if local == "service" {
                    in_service = true;
                    svc_type.clear();
                    svc_control.clear();
                }
                current_tag = local;
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let local = name.rsplit(':').next().unwrap_or(&name);
                if local == "service" && in_service {
                    if svc_type.contains("AVTransport") && !svc_control.is_empty() {
                        av_transport_control_url = Some(resolve_url(base_url, &svc_control));
                    } else if svc_type.contains("ConnectionManager") && !svc_control.is_empty() {
                        connection_manager_control_url = Some(resolve_url(base_url, &svc_control));
                    }
                    in_service = false;
                }
                current_tag.clear();
            }
            Ok(Event::Text(e)) => {
                let text = e.unescape().map(|c| c.into_owned()).unwrap_or_default();
                if text.is_empty() {
                    continue;
                }
                if in_service {
                    match current_tag.as_str() {
                        "serviceType" => svc_type = text,
                        "controlURL" => svc_control = text,
                        _ => {}
                    }
                } else {
                    match current_tag.as_str() {
                        "UDN" if udn.is_empty() => udn = text,
                        "friendlyName" if friendly_name.is_empty() => friendly_name = text,
                        "manufacturer" if manufacturer.is_none() => manufacturer = Some(text),
                        "modelName" if model_name.is_none() => model_name = Some(text),
                        _ => {}
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(CastError::Discovery(format!(
                    "failed to parse UPnP XML description: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    if udn.is_empty() {
        udn = base_url.to_string();
    }
    if friendly_name.is_empty() {
        friendly_name = model_name
            .clone()
            .unwrap_or_else(|| "DLNA Renderer".to_string());
    }

    Ok(DlnaDeviceDesc {
        udn,
        friendly_name,
        manufacturer,
        model_name,
        av_transport_control_url,
        connection_manager_control_url,
    })
}

pub fn resolve_url(base_url: &str, relative: &str) -> String {
    if relative.starts_with("http://") || relative.starts_with("https://") {
        return relative.to_string();
    }
    if let Ok(base) = reqwest::Url::parse(base_url)
        && let Ok(joined) = base.join(relative)
    {
        return joined.to_string();
    }
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        relative.trim_start_matches('/')
    )
}

/// Fetches a UPnP device description URL and converts it into a `Device`.
pub async fn fetch_dlna_device(
    client: &reqwest::Client,
    location_url: &str,
    manual: bool,
) -> Result<Device> {
    let parsed_url = reqwest::Url::parse(location_url)
        .map_err(|e| CastError::Discovery(format!("invalid DLNA location URL: {e}")))?;
    let host_str = parsed_url
        .host_str()
        .ok_or_else(|| CastError::Discovery("DLNA URL missing host".into()))?;
    let addr: IpAddr = host_str
        .parse()
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

    let xml = client
        .get(location_url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| CastError::Discovery(format!("failed to fetch {location_url}: {e}")))?
        .text()
        .await
        .map_err(|e| CastError::Discovery(format!("failed to read {location_url}: {e}")))?;

    let desc = parse_device_description(&xml, location_url)?;
    if desc.av_transport_control_url.is_none() {
        return Err(CastError::Discovery(format!(
            "device {} has no AVTransport service",
            desc.friendly_name
        )));
    }

    Ok(Device {
        id: DeviceId::new(BackendKind::Dlna, &desc.udn),
        name: desc.friendly_name,
        backend: BackendKind::Dlna,
        addr,
        caps: Capabilities {
            video_codecs: vec![VideoCodec::H264],
            audio_codecs: vec![AudioCodec::Aac, AudioCodec::Mp3],
            max_resolution: (1920, 1080),
            max_fps: 60,
            latency: LatencyClass::High,
        },
        meta: serde_json::json!({
            "location": location_url,
            "udn": desc.udn,
            "manufacturer": desc.manufacturer,
            "model": desc.model_name,
            "av_transport_url": desc.av_transport_control_url,
            "connection_manager_url": desc.connection_manager_control_url,
        }),
        manual,
    })
}

/// Periodically sends SSDP `M-SEARCH` and listens for `MediaRenderer` responses.
pub async fn discover_dlna_devices(tx: mpsc::Sender<DiscoveryEvent>) -> Result<()> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| CastError::Discovery(format!("SSDP socket bind failed: {e}")))?;
    let ssdp_target: SocketAddr = SSDP_ADDR.parse().unwrap();
    let probe = build_msearch_packet(MEDIA_RENDERER_ST, 3);
    let client = reqwest::Client::new();
    let mut buf = [0u8; 4096];

    let mut interval = tokio::time::interval(Duration::from_secs(15));
    loop {
        tokio::select! {
            _ = interval.tick() => {
                if let Err(e) = socket.send_to(&probe, ssdp_target).await {
                    tracing::debug!(error = %e, "SSDP M-SEARCH send failed");
                }
            }
            res = socket.recv_from(&mut buf) => {
                let Ok((n, _peer)) = res else { break; };
                let raw = String::from_utf8_lossy(&buf[..n]);
                let Some(msg) = parse_ssdp_message(&raw) else { continue; };
                let matches_mr = msg.headers.get("st").is_some_and(|s| s.contains("MediaRenderer"))
                    || msg.headers.get("nt").is_some_and(|s| s.contains("MediaRenderer"));
                if !matches_mr {
                    continue;
                }
                if msg.headers.get("nts").is_some_and(|s| s.eq_ignore_ascii_case("ssdp:byebye")) {
                    if let Some(usn) = msg.headers.get("usn") {
                        let udn = usn.split("::").next().unwrap_or(usn);
                        let _ = tx.send(DiscoveryEvent::DeviceDown { id: DeviceId::new(BackendKind::Dlna, udn) }).await;
                    }
                    continue;
                }
                if let Some(loc) = msg.headers.get("location") {
                    match fetch_dlna_device(&client, loc, false).await {
                        Ok(dev) => {
                            if tx.send(DiscoveryEvent::DeviceUp { device: dev, ttl: Some(Duration::from_secs(180)) }).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            tracing::debug!(location = loc, error = %e, "ignoring SSDP device");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_ssdp_200_and_upnp_description() {
        let ssdp = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nLOCATION: http://192.168.1.50:9197/dmr\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\nUSN: uuid:1234::urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
        let msg = parse_ssdp_message(ssdp).unwrap();
        assert!(msg.is_response);
        assert_eq!(
            msg.headers.get("location").unwrap(),
            "http://192.168.1.50:9197/dmr"
        );

        let xml = r#"
        <root xmlns="urn:schemas-upnp-org:device-1-0">
          <device>
            <friendlyName>Living Room Samsung</friendlyName>
            <manufacturer>Samsung Electronics</manufacturer>
            <modelName>UE55TU7000</modelName>
            <UDN>uuid:abc-123</UDN>
            <serviceList>
              <service>
                <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                <controlURL>/upnp/control/AVTransport1</controlURL>
              </service>
            </serviceList>
          </device>
        </root>"#;
        let desc = parse_device_description(xml, "http://192.168.1.50:9197/dmr").unwrap();
        assert_eq!(desc.friendly_name, "Living Room Samsung");
        assert_eq!(
            desc.av_transport_control_url.as_deref(),
            Some("http://192.168.1.50:9197/upnp/control/AVTransport1")
        );
    }

    proptest! {
        #[test]
        fn parse_ssdp_never_panics(s in ".*") {
            let _ = parse_ssdp_message(&s);
        }
    }
}
