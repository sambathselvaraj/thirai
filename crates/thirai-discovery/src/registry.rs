use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use thirai_core::{BackendKind, CastError, Device, DeviceId, DiscoveryEvent, Result};
use tokio::sync::broadcast;

#[derive(Debug, Clone)]
struct Entry {
    device: Device,
    expires_at: Option<Instant>,
}

/// In-memory device registry with TTL expiration, event broadcast, and known-device persistence.
#[derive(Clone)]
pub struct DeviceRegistry {
    entries: Arc<RwLock<HashMap<DeviceId, Entry>>>,
    events_tx: broadcast::Sender<DiscoveryEvent>,
}

impl Default for DeviceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceRegistry {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(128);
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            events_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DiscoveryEvent> {
        self.events_tx.subscribe()
    }

    pub fn upsert(&self, device: Device, ttl: Option<Duration>) {
        let expires_at = if device.manual {
            None
        } else {
            ttl.map(|d| Instant::now() + d)
        };
        let id = device.id.clone();
        {
            let mut map = self.entries.write().expect("registry lock poisoned");
            map.insert(
                id,
                Entry {
                    device: device.clone(),
                    expires_at,
                },
            );
        }
        let _ = self
            .events_tx
            .send(DiscoveryEvent::DeviceUp { device, ttl });
    }

    pub fn remove(&self, id: &DeviceId) -> bool {
        let removed = {
            let mut map = self.entries.write().expect("registry lock poisoned");
            map.remove(id).is_some()
        };
        if removed {
            let _ = self
                .events_tx
                .send(DiscoveryEvent::DeviceDown { id: id.clone() });
        }
        removed
    }

    pub fn prune_expired(&self) -> usize {
        let now = Instant::now();
        let expired: Vec<DeviceId> = {
            let map = self.entries.read().expect("registry lock poisoned");
            map.iter()
                .filter_map(|(id, e)| {
                    if let Some(exp) = e.expires_at
                        && now >= exp
                    {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        let count = expired.len();
        for id in expired {
            self.remove(&id);
        }
        count
    }

    pub fn list(&self, backend: Option<BackendKind>) -> Vec<Device> {
        self.prune_expired();
        let map = self.entries.read().expect("registry lock poisoned");
        let mut out: Vec<Device> = map
            .values()
            .filter(|e| backend.is_none_or(|b| e.device.backend == b))
            .map(|e| e.device.clone())
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Resolves a target string by exact `DeviceId`, case-insensitive exact name, IP, or unique substring.
    pub fn resolve(&self, query: &str) -> Result<Device> {
        let devices = self.list(None);
        if let Some(d) = devices.iter().find(|d| d.id.0 == query) {
            return Ok(d.clone());
        }
        let q_lower = query.to_ascii_lowercase();
        let same_name: Vec<&Device> = devices
            .iter()
            .filter(|d| d.name.to_ascii_lowercase() == q_lower)
            .collect();
        match same_name.as_slice() {
            [] => {}
            [only] => return Ok((*only).clone()),
            many => return Err(ambiguous(query, many.len())),
        }
        if let Some(d) = devices.iter().find(|d| d.addr.to_string() == query) {
            return Ok(d.clone());
        }
        let matches: Vec<Device> = devices
            .into_iter()
            .filter(|d| d.name.to_ascii_lowercase().contains(&q_lower))
            .collect();
        match matches.len() {
            1 => Ok(matches.into_iter().next().unwrap()),
            0 => Err(CastError::DeviceNotFound(query.to_string())),
            n => Err(ambiguous(query, n)),
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let devices = self.list(None);
        let json = serde_json::to_string_pretty(&devices)
            .map_err(|e| CastError::Config(format!("failed to serialize devices: {e}")))?;
        std::fs::write(path, json)?;
        Ok(())
    }

    pub fn load_from(&self, path: &Path) -> Result<usize> {
        if !path.exists() {
            return Ok(0);
        }
        let raw = std::fs::read_to_string(path)?;
        let devices: Vec<Device> = serde_json::from_str(&raw)
            .map_err(|e| CastError::Config(format!("invalid devices.json: {e}")))?;
        let count = devices.len();
        for dev in devices {
            let ttl = if dev.manual {
                None
            } else {
                Some(Duration::from_secs(300))
            };
            self.upsert(dev, ttl);
        }
        Ok(count)
    }
}

fn ambiguous(query: &str, matches: usize) -> CastError {
    CastError::InvalidInput(format!(
        "ambiguous target `{query}` matched {matches} devices; use exact device id"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use thirai_core::Capabilities;

    fn sample_device(name: &str, ip: [u8; 4], manual: bool) -> Device {
        Device {
            id: DeviceId::new(BackendKind::Cast, name.to_lowercase().replace(' ', "-")),
            name: name.to_string(),
            backend: BackendKind::Cast,
            addr: IpAddr::V4(Ipv4Addr::from(ip)),
            caps: Capabilities::default(),
            meta: serde_json::json!({}),
            manual,
        }
    }

    #[test]
    fn resolves_by_name_substring_and_ip() {
        let reg = DeviceRegistry::new();
        reg.upsert(
            sample_device("Living Room TV", [192, 168, 1, 50], true),
            None,
        );
        reg.upsert(
            sample_device("Bedroom Monitor", [192, 168, 1, 51], true),
            None,
        );

        assert_eq!(reg.resolve("living").unwrap().name, "Living Room TV");
        assert_eq!(reg.resolve("192.168.1.51").unwrap().name, "Bedroom Monitor");
        assert!(reg.resolve("nonexistent").is_err());
    }

    #[test]
    fn refuses_to_guess_between_devices_with_the_same_name() {
        let reg = DeviceRegistry::new();
        let first = sample_device("TV", [192, 168, 1, 50], true);
        let mut second = sample_device("TV", [192, 168, 1, 51], true);
        second.id = DeviceId::new(BackendKind::Cast, "other");
        reg.upsert(first, None);
        reg.upsert(second.clone(), None);

        assert!(matches!(reg.resolve("TV"), Err(CastError::InvalidInput(_))));
        assert_eq!(reg.resolve("cast:other").unwrap().id, second.id);
        assert_eq!(reg.resolve("192.168.1.51").unwrap().id, second.id);
    }
}
