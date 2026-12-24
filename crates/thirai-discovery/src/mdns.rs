use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent};
use thirai_core::{
    AudioCodec, BackendKind, Capabilities, CastError, Device, DeviceId, DiscoveryEvent,
    LatencyClass, Result, VideoCodec,
};
use tokio::sync::mpsc;

pub const GOOGLECAST_SERVICE: &str = "_googlecast._tcp.local.";

/// How long a device that failed to connect has to answer before it is reported as gone.
const RECHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// Finds Google Cast devices over mDNS. Clones share one search.
#[derive(Clone, Default)]
pub struct CastBrowser {
    daemon: Arc<Mutex<Option<ServiceDaemon>>>,
}

impl CastBrowser {
    /// Runs discovery until `tx` closes or an error occurs.
    pub async fn discover(&self, tx: mpsc::Sender<DiscoveryEvent>) -> Result<()> {
        let mdns = start_daemon()?;
        *self.daemon.lock().expect("mDNS lock poisoned") = Some(mdns.clone());
        browse(mdns, tx).await
    }

    /// Asks a device that did not answer to announce itself again. Discovery then reports it gone,
    /// or at its new address, instead of trusting the old announcement for minutes.
    pub fn recheck(&self, device: &Device) {
        let Some(fullname) = device.meta.get("fullname").and_then(|v| v.as_str()) else {
            return; // Added by hand, so never announced.
        };
        if let Some(mdns) = &*self.daemon.lock().expect("mDNS lock poisoned")
            && let Err(e) = mdns.verify(fullname.to_string(), RECHECK_TIMEOUT)
        {
            tracing::debug!(error = %e, "cannot recheck Cast device");
        }
    }
}

fn start_daemon() -> Result<ServiceDaemon> {
    let mdns = ServiceDaemon::new()
        .map_err(|e| CastError::Discovery(format!("failed to start mDNS daemon: {e}")))?;
    // Media URLs are IPv4, and link-local IPv6 answers are not connectable without a scope id.
    mdns.disable_interface(IfKind::IPv6)
        .map_err(|e| CastError::Discovery(format!("failed to configure mDNS: {e}")))?;
    Ok(mdns)
}

async fn browse(mdns: ServiceDaemon, tx: mpsc::Sender<DiscoveryEvent>) -> Result<()> {
    let receiver = mdns
        .browse(GOOGLECAST_SERVICE)
        .map_err(|e| CastError::Discovery(format!("failed to browse {GOOGLECAST_SERVICE}: {e}")))?;

    // Removal events carry only the mDNS name, while device ids come from the TXT record.
    let mut ids: HashMap<String, DeviceId> = HashMap::new();
    loop {
        let event = match receiver.recv_async().await {
            Ok(ev) => ev,
            Err(_) => break,
        };
        match event {
            ServiceEvent::ServiceResolved(info) => {
                let Some(device) = service_info_to_device(&info) else {
                    continue;
                };
                ids.insert(info.get_fullname().to_string(), device.id.clone());
                // No TTL: mdns-sd tracks record expiry and reports `ServiceRemoved`.
                if tx
                    .send(DiscoveryEvent::DeviceUp { device, ttl: None })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            ServiceEvent::ServiceRemoved(_ty, fullname) => {
                let Some(id) = ids.remove(&fullname) else {
                    continue;
                };
                if tx.send(DiscoveryEvent::DeviceDown { id }).await.is_err() {
                    break;
                }
            }
            _ => {}
        }
    }

    let _ = mdns.shutdown();
    Ok(())
}

fn service_info_to_device(info: &mdns_sd::ServiceInfo) -> Option<Device> {
    let addr = connectable_address(info.get_addresses().iter().copied())?;

    let props = info.get_properties();
    let uuid = props
        .get_property_val_str("id")
        .unwrap_or_else(|| info.get_fullname());
    let friendly = props
        .get_property_val_str("fn")
        .unwrap_or_else(|| info.get_hostname().trim_end_matches('.'));
    let model = props.get_property_val_str("md").unwrap_or("Chromecast");
    let ca_bits = props
        .get_property_val_str("ca")
        .and_then(|v| v.parse::<u32>().ok());

    if is_audio_only(model, ca_bits) {
        tracing::debug!(name = friendly, model, "ignoring audio-only Cast device");
        return None;
    }

    Some(Device {
        id: DeviceId::new(BackendKind::Cast, uuid),
        name: friendly.to_string(),
        backend: BackendKind::Cast,
        addr,
        caps: Capabilities {
            video_codecs: vec![VideoCodec::H264],
            audio_codecs: vec![AudioCodec::Aac],
            max_resolution: (1920, 1080),
            max_fps: 60,
            latency: LatencyClass::High,
        },
        meta: serde_json::json!({
            "port": info.get_port(),
            "model": model,
            "uuid": uuid,
            "fullname": info.get_fullname(),
        }),
        manual: false,
    })
}

/// Prefers IPv4 and never picks link-local IPv6, which needs a scope id to connect.
fn connectable_address(addrs: impl Iterator<Item = IpAddr>) -> Option<IpAddr> {
    addrs
        .filter(|ip| !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local()))
        .min_by_key(IpAddr::is_ipv6)
}

/// Bit 0 (0x01) of Cast `ca` TXT record indicates video-out capability.
pub fn is_audio_only(model: &str, ca_bits: Option<u32>) -> bool {
    if let Some(ca) = ca_bits
        && (ca & 0x01) == 0
    {
        return true;
    }
    let m = model.to_ascii_lowercase();
    m.contains("google home") || m.contains("chromecast audio") || m.contains("nest mini")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_connectable_address() {
        let pick = |ips: &[&str]| connectable_address(ips.iter().map(|s| s.parse().unwrap()));
        let v4: IpAddr = "192.168.0.147".parse().unwrap();
        assert_eq!(pick(&["fe80::1", "2001:db8::1", "192.168.0.147"]), Some(v4));
        assert_eq!(
            pick(&["fe80::1", "2001:db8::1"]),
            "2001:db8::1".parse().ok()
        );
        assert_eq!(pick(&["fe80::1"]), None);
    }

    #[test]
    fn audio_only_cast_filter() {
        assert!(is_audio_only("Google Home", Some(4)));
        assert!(is_audio_only("Unknown", Some(0x04)));
        assert!(!is_audio_only("Chromecast", Some(0x05)));
        assert!(!is_audio_only("BRAVIA 4K", None));
    }
}
