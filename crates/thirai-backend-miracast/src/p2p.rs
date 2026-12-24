//! Wi-Fi Direct discovery and connection through NetworkManager.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::Duration;

use thirai_core::{CastError, Result};
use tokio::time::Instant;
use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const IF_DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const IF_P2P: &str = "org.freedesktop.NetworkManager.Device.WifiP2P";
const IF_PEER: &str = "org.freedesktop.NetworkManager.WifiP2PPeer";
const IF_ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const IF_IP4: &str = "org.freedesktop.NetworkManager.IP4Config";
const DEVICE_TYPE_WIFI_P2P: u32 = 30;
const ACTIVE_STATE_ACTIVATED: u32 = 2;
/// Leaves time to accept the prompt shown on the TV.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(90);
/// How long to wait for a new sighting of a TV that NetworkManager only remembers.
const FRESH_PEER_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct Peer {
    path: OwnedObjectPath,
    pub hw_address: String,
    pub name: String,
    pub manufacturer: String,
    pub model: String,
    pub wfd_ies: Vec<u8>,
    /// Seconds since boot when the peer was last seen, or -1.
    last_seen: i32,
}

/// Seconds since boot, the clock NetworkManager uses for `LastSeen`.
fn uptime_secs() -> i32 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split('.').next()?.parse().ok())
        .unwrap_or(0)
}

fn dbus_err(e: impl std::fmt::Display) -> CastError {
    CastError::Backend {
        backend: "miracast".into(),
        message: format!("NetworkManager: {e}"),
    }
}

/// NetworkManager's Wi-Fi Direct device.
pub struct WifiDirect {
    conn: Connection,
    device: OwnedObjectPath,
}

/// An active Wi-Fi Direct link. NetworkManager drops it if our D-Bus connection goes away.
pub struct P2pLink {
    conn: Connection,
    active: OwnedObjectPath,
    pub local_ip: Ipv4Addr,
    down: bool,
}

/// Covers a connection attempt that is abandoned halfway.
impl Drop for P2pLink {
    fn drop(&mut self) {
        if !self.down
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(deactivate(self.conn.clone(), self.active.clone()));
        }
    }
}

async fn deactivate(conn: Connection, active: OwnedObjectPath) {
    if let Err(e) = conn
        .call_method(
            Some(NM),
            NM_PATH,
            Some(NM),
            "DeactivateConnection",
            &(&active,),
        )
        .await
    {
        tracing::debug!(error = %e, "Wi-Fi Direct link was already down");
    }
}

async fn property<T>(conn: &Connection, path: &str, iface: &str, name: &str) -> Result<T>
where
    T: TryFrom<OwnedValue>,
    T::Error: std::fmt::Display,
{
    let reply = conn
        .call_method(
            Some(NM),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, name),
        )
        .await
        .map_err(dbus_err)?;
    let value: OwnedValue = reply.body().deserialize().map_err(dbus_err)?;
    T::try_from(value).map_err(dbus_err)
}

impl WifiDirect {
    /// Opens the Wi-Fi Direct device; `interface` is a device name or `auto`.
    pub async fn open(interface: &str) -> Result<Self> {
        let conn = Connection::system().await.map_err(dbus_err)?;
        let devices: Vec<OwnedObjectPath> = conn
            .call_method(Some(NM), NM_PATH, Some(NM), "GetAllDevices", &())
            .await
            .map_err(dbus_err)?
            .body()
            .deserialize()
            .map_err(dbus_err)?;
        for device in devices {
            let kind: u32 = property(&conn, &device, IF_DEVICE, "DeviceType").await?;
            if kind != DEVICE_TYPE_WIFI_P2P {
                continue;
            }
            if interface != "auto" {
                let name: String = property(&conn, &device, IF_DEVICE, "Interface").await?;
                if name != interface {
                    continue;
                }
            }
            return Ok(Self { conn, device });
        }
        Err(dbus_err("no Wi-Fi Direct device available"))
    }

    pub async fn start_find(&self, duration: Duration) -> Result<()> {
        let options = HashMap::from([("timeout", Value::from(duration.as_secs() as i32))]);
        self.conn
            .call_method(
                Some(NM),
                &self.device,
                Some(IF_P2P),
                "StartFind",
                &(options,),
            )
            .await
            .map_err(dbus_err)?;
        Ok(())
    }

    pub async fn stop_find(&self) {
        let _ = self
            .conn
            .call_method(Some(NM), &self.device, Some(IF_P2P), "StopFind", &())
            .await;
    }

    pub async fn peers(&self) -> Result<Vec<Peer>> {
        let paths: Vec<OwnedObjectPath> =
            property(&self.conn, &self.device, IF_P2P, "Peers").await?;
        let mut peers = Vec::with_capacity(paths.len());
        for path in paths {
            // Peers can vanish while being read.
            match self.read_peer(path).await {
                Ok(p) => peers.push(p),
                Err(e) => tracing::debug!(error = %e, "skipping Wi-Fi Direct peer"),
            }
        }
        Ok(peers)
    }

    async fn read_peer(&self, path: OwnedObjectPath) -> Result<Peer> {
        let c = &self.conn;
        Ok(Peer {
            hw_address: property(c, &path, IF_PEER, "HwAddress").await?,
            name: property(c, &path, IF_PEER, "Name").await?,
            manufacturer: property(c, &path, IF_PEER, "Manufacturer").await?,
            model: property(c, &path, IF_PEER, "Model").await?,
            wfd_ies: property(c, &path, IF_PEER, "WfdIEs").await?,
            last_seen: property(c, &path, IF_PEER, "LastSeen").await?,
            path,
        })
    }

    /// Finds the peer with this hardware address, searching for up to `limit`.
    ///
    /// Prefers a peer seen since this search began: a remembered one can expire just as the
    /// connection starts, which makes it fail.
    pub async fn find_peer(&self, hw_address: &str, limit: Duration) -> Result<Peer> {
        let started = Instant::now();
        let started_uptime = uptime_secs();
        let deadline = started + limit;
        self.start_find(limit).await?;
        loop {
            let found = self
                .peers()
                .await?
                .into_iter()
                .find(|p| p.hw_address.eq_ignore_ascii_case(hw_address));
            if let Some(peer) = found
                && (peer.last_seen >= started_uptime || started.elapsed() >= FRESH_PEER_WAIT)
            {
                return Ok(peer);
            }
            if Instant::now() >= deadline {
                return Err(CastError::DeviceNotFound(format!(
                    "{hw_address} (is the TV's Miracast screen open?)"
                )));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Connects to `peer`, waiting for the user to accept on the TV.
    pub async fn connect(self, peer: &Peer, source_ie: Vec<u8>) -> Result<P2pLink> {
        let id = format!("Thirai Miracast {}", peer.name);
        let settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::from([
            (
                "connection",
                HashMap::from([
                    ("id", Value::from(id)),
                    ("type", Value::from("wifi-p2p")),
                    ("autoconnect", Value::from(false)),
                ]),
            ),
            (
                "wifi-p2p",
                HashMap::from([
                    ("peer", Value::from(peer.hw_address.as_str())),
                    ("wfd-ies", Value::from(source_ie)),
                ]),
            ),
            (
                "ipv4",
                HashMap::from([
                    ("method", Value::from("auto")),
                    // Keep internet traffic on the normal connection.
                    ("never-default", Value::from(true)),
                ]),
            ),
            ("ipv6", HashMap::from([("method", Value::from("ignore"))])),
        ]);
        let options = HashMap::from([
            ("persist", Value::from("volatile")),
            ("bind-activation", Value::from("dbus-client")),
        ]);
        let reply = self
            .conn
            .call_method(
                Some(NM),
                NM_PATH,
                Some(NM),
                "AddAndActivateConnection2",
                &(settings, &self.device, &peer.path, options),
            )
            .await
            .map_err(dbus_err)?;
        let (_, active, _): (
            OwnedObjectPath,
            OwnedObjectPath,
            HashMap<String, OwnedValue>,
        ) = reply.body().deserialize().map_err(dbus_err)?;

        let mut link = P2pLink {
            conn: self.conn,
            active,
            local_ip: Ipv4Addr::UNSPECIFIED,
            down: false,
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, link.wait_for_address()).await {
            Ok(Ok(ip)) => {
                link.local_ip = ip;
                Ok(link)
            }
            Ok(Err(e)) => {
                link.disconnect().await;
                Err(e)
            }
            Err(_) => {
                link.disconnect().await;
                Err(dbus_err("timed out; was the request accepted on the TV?"))
            }
        }
    }
}

impl P2pLink {
    /// Completes when NetworkManager gives up on the link, such as when the TV never joins it.
    pub async fn lost(&self) {
        while let Ok(ACTIVE_STATE_ACTIVATED) =
            property::<u32>(&self.conn, &self.active, IF_ACTIVE, "State").await
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn wait_for_address(&self) -> Result<Ipv4Addr> {
        loop {
            // The active connection object disappears when activation fails.
            let state: u32 = property(&self.conn, &self.active, IF_ACTIVE, "State")
                .await
                .map_err(|_| {
                    dbus_err("Wi-Fi Direct connection failed or was declined on the TV")
                })?;
            if state == ACTIVE_STATE_ACTIVATED {
                break;
            }
            if state > ACTIVE_STATE_ACTIVATED {
                return Err(dbus_err("Wi-Fi Direct connection failed or was declined"));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let config: OwnedObjectPath =
            property(&self.conn, &self.active, IF_ACTIVE, "Ip4Config").await?;
        let addresses: Vec<HashMap<String, OwnedValue>> = {
            let reply = self
                .conn
                .call_method(
                    Some(NM),
                    &config,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(IF_IP4, "AddressData"),
                )
                .await
                .map_err(dbus_err)?;
            let value: OwnedValue = reply.body().deserialize().map_err(dbus_err)?;
            value.try_into().map_err(dbus_err)?
        };
        addresses
            .first()
            .and_then(|a| a.get("address"))
            .and_then(|v| <&str>::try_from(v).ok())
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| dbus_err("Wi-Fi Direct link has no IPv4 address"))
    }

    pub async fn disconnect(mut self) {
        deactivate(self.conn.clone(), self.active.clone()).await;
        self.down = true;
    }
}
