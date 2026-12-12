//! BlueZ view of Bluetooth audio devices, read over the system D-Bus with
//! `org.freedesktop.DBus.ObjectManager`. Nothing here needs root.

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use std::collections::HashMap;
use std::time::Duration;
use zbus::Connection;
use zbus::{OwnedObjectPath, OwnedVariant};

pub const UUID_HSP_HS: &str = "00001108-0000-1000-8000-00805f9b34fb";
#[allow(dead_code)]
pub const UUID_A2DP_SOURCE: &str = "0000110a-0000-1000-8000-00805f9b34fb";
pub const UUID_A2DP_SINK: &str = "0000110b-0000-1000-8000-00805f9b34fb";
pub const UUID_HFP_HF: &str = "0000111e-0000-1000-8000-00805f9b34fb";

/// A remote A2DP stream endpoint (SEP) the device advertises, as exposed by
/// BlueZ under `org.bluez.MediaEndpoint1`.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteEndpoint {
    pub path: String,
    pub uuid: String,
    pub codec: u8,
    pub capabilities: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Transport {
    pub path: String,
    pub state: String,
    pub codec: u8,
    /// Sink-reported playback delay in 1/10 ms (A2DP delay reporting), when it reports.
    pub delay: Option<u16>,
    /// A2DP absolute volume 0..=127, when the sink supports it.
    pub volume: Option<u16>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Device {
    pub path: String,
    pub address: String,
    pub name: String,
    pub alias: String,
    pub icon: String,
    pub class: u32,
    pub connected: bool,
    pub paired: bool,
    /// `org.bluez.Device1.Trusted`: incoming service connections need no authorization.
    pub trusted: bool,
    /// `org.bluez.Device1.Blocked`: every incoming connection is rejected.
    pub blocked: bool,
    pub uuids: Vec<String>,
    pub modalias: Option<String>,
    pub battery: Option<u8>,
    pub endpoints: Vec<RemoteEndpoint>,
    pub transports: Vec<Transport>,
}

impl Device {
    fn has_uuid(&self, uuid: &str) -> bool {
        self.uuids.iter().any(|u| u.eq_ignore_ascii_case(uuid))
    }
    /// Advertises an audio role this host would render to or capture from.
    pub fn is_audio(&self) -> bool {
        self.supports_a2dp() || self.supports_hfp()
    }
    /// Device can play A2DP audio from this host.
    pub fn supports_a2dp(&self) -> bool {
        self.has_uuid(UUID_A2DP_SINK)
    }
    /// Device has a microphone path (HFP hands-free or HSP headset role).
    pub fn supports_hfp(&self) -> bool {
        self.has_uuid(UUID_HFP_HF) || self.has_uuid(UUID_HSP_HS)
    }
    /// Device can also stream audio *to* this host (phones do this).
    #[allow(dead_code)]
    pub fn is_a2dp_source(&self) -> bool {
        self.has_uuid(UUID_A2DP_SOURCE)
    }
    /// (vendor, product) from the `bluetooth:vXXXXpYYYYdZZZZ` modalias.
    pub fn vendor_product(&self) -> Option<(u16, u16)> {
        let m = self.modalias.as_deref()?;
        let rest = m.strip_prefix("bluetooth:v")?;
        let (v, rest) = rest.split_at(rest.find('p')?);
        let p = &rest[1..rest.find('d').unwrap_or(rest.len())];
        Some((
            u16::from_str_radix(v, 16).ok()?,
            u16::from_str_radix(p, 16).ok()?,
        ))
    }
}

type Props = HashMap<String, OwnedVariant>;

fn get_str(p: &Props, k: &str) -> Option<String> {
    p.get(k).and_then(|v| String::try_from(v.clone()).ok())
}
fn get_bool(p: &Props, k: &str) -> bool {
    p.get(k)
        .and_then(|v| bool::try_from(v.clone()).ok())
        .unwrap_or(false)
}
fn get_u8(p: &Props, k: &str) -> Option<u8> {
    p.get(k).and_then(|v| u8::try_from(v.clone()).ok())
}
fn get_u16(p: &Props, k: &str) -> Option<u16> {
    p.get(k).and_then(|v| u16::try_from(v.clone()).ok())
}
fn get_u32(p: &Props, k: &str) -> Option<u32> {
    p.get(k).and_then(|v| u32::try_from(v.clone()).ok())
}
fn get_strv(p: &Props, k: &str) -> Vec<String> {
    p.get(k)
        .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
        .unwrap_or_default()
}
fn get_bytes(p: &Props, k: &str) -> Vec<u8> {
    p.get(k)
        .and_then(|v| Vec::<u8>::try_from(v.clone()).ok())
        .unwrap_or_default()
}
fn get_path(p: &Props, k: &str) -> Option<String> {
    p.get(k)
        .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
        .map(|p| p.to_string())
}

/// Every paired device BlueZ knows about, with its endpoints and transports
/// attached. Devices without any audio UUID are left out.
pub async fn list_devices() -> Result<Vec<Device>> {
    let conn = Connection::system()
        .await
        .context("connecting to the system D-Bus")?;
    let om = zbus::fdo::ObjectManagerProxy::builder(&conn)
        .destination("org.bluez")
        .path("/")
        .build()
        .await?;
    let objects = om
        .get_managed_objects()
        .await
        .context("org.bluez not available on the system bus (is bluetoothd running?)")?;

    let mut devices: HashMap<String, Device> = HashMap::new();
    let mut endpoints: Vec<(String, RemoteEndpoint)> = Vec::new();
    let mut transports: Vec<(String, Transport)> = Vec::new();
    let mut batteries: HashMap<String, u8> = HashMap::new();

    for (path, ifaces) in objects.iter() {
        let path = path.to_string();
        for (iface, props) in ifaces.iter() {
            match iface.as_str() {
                "org.bluez.Device1" => {
                    let address = get_str(props, "Address").unwrap_or_default();
                    devices.insert(
                        path.clone(),
                        Device {
                            path: path.clone(),
                            name: get_str(props, "Name").unwrap_or_default(),
                            alias: get_str(props, "Alias").unwrap_or_else(|| address.clone()),
                            address,
                            icon: get_str(props, "Icon").unwrap_or_default(),
                            class: get_u32(props, "Class").unwrap_or(0),
                            connected: get_bool(props, "Connected"),
                            paired: get_bool(props, "Paired"),
                            trusted: get_bool(props, "Trusted"),
                            blocked: get_bool(props, "Blocked"),
                            uuids: get_strv(props, "UUIDs"),
                            modalias: get_str(props, "Modalias"),
                            battery: None,
                            endpoints: Vec::new(),
                            transports: Vec::new(),
                        },
                    );
                }
                "org.bluez.Battery1" => {
                    if let Some(p) = get_u8(props, "Percentage") {
                        batteries.insert(path.clone(), p);
                    }
                }
                "org.bluez.MediaEndpoint1" => {
                    if let Some(dev) = get_path(props, "Device") {
                        endpoints.push((
                            dev,
                            RemoteEndpoint {
                                path: path.clone(),
                                uuid: get_str(props, "UUID").unwrap_or_default(),
                                codec: get_u8(props, "Codec").unwrap_or(0xff),
                                capabilities: get_bytes(props, "Capabilities"),
                            },
                        ));
                    }
                }
                "org.bluez.MediaTransport1" => {
                    if let Some(dev) = get_path(props, "Device") {
                        transports.push((
                            dev,
                            Transport {
                                path: path.clone(),
                                state: get_str(props, "State").unwrap_or_default(),
                                codec: get_u8(props, "Codec").unwrap_or(0xff),
                                delay: get_u16(props, "Delay"),
                                volume: get_u16(props, "Volume"),
                            },
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    for (path, pct) in batteries {
        if let Some(d) = devices.get_mut(&path) {
            d.battery = Some(pct);
        }
    }
    for (dev, ep) in endpoints {
        if let Some(d) = devices.get_mut(&dev) {
            d.endpoints.push(ep);
        }
    }
    for (dev, t) in transports {
        if let Some(d) = devices.get_mut(&dev) {
            d.transports.push(t);
        }
    }
    let mut out: Vec<Device> = devices.into_values().filter(Device::is_audio).collect();
    for d in &mut out {
        // D-Bus hands us a map; keep endpoint order stable (sep5, sep6, sep10).
        d.endpoints.sort_by_key(|e| (e.path.len(), e.path.clone()));
        d.transports.sort_by_key(|t| (t.path.len(), t.path.clone()));
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then(a.alias.cmp(&b.alias)));
    Ok(out)
}

async fn device_proxy(conn: &Connection, address: &str) -> Result<zbus::Proxy<'static>> {
    let devices = list_devices().await?;
    let dev = devices
        .iter()
        .find(|d| d.address.eq_ignore_ascii_case(address))
        .ok_or_else(|| anyhow!("no paired audio device with address {address}"))?;
    Ok(zbus::Proxy::new(conn, "org.bluez", dev.path.clone(), "org.bluez.Device1").await?)
}

pub async fn disconnect(address: &str) -> Result<()> {
    let conn = Connection::system().await?;
    let p = device_proxy(&conn, address).await?;
    p.call_method("Disconnect", &())
        .await
        .with_context(|| format!("Disconnect {address}"))?;
    Ok(())
}

/// Sets `org.bluez.Device1.Blocked`. Blocking a connected device drops it at once.
pub async fn set_blocked(address: &str, blocked: bool) -> Result<()> {
    let conn = Connection::system().await?;
    let p = device_proxy(&conn, address).await?;
    let current: bool = p.get_property("Blocked").await.unwrap_or(false);
    if current == blocked {
        return Ok(());
    }
    p.set_property("Blocked", blocked)
        .await
        .with_context(|| format!("setting Blocked={blocked} on {address}"))?;
    Ok(())
}

pub async fn connect(address: &str) -> Result<()> {
    let conn = Connection::system().await?;
    let p = device_proxy(&conn, address).await?;
    p.call_method("Connect", &())
        .await
        .with_context(|| format!("Connect {address}"))?;
    Ok(())
}

/// Disconnect, wait for the link to drop, connect again. BlueZ re-discovers
/// the remote endpoints on connect, which is the only way to get A2DP
/// profiles back after WirePlumber restarted while the device stayed up.
pub async fn reconnect(address: &str) -> Result<()> {
    disconnect(address).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    connect(address).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(uuids: &[&str], modalias: Option<&str>) -> Device {
        Device {
            path: "/org/bluez/hci0/dev_00_11_22_33_44_55".into(),
            address: "00:11:22:33:44:55".into(),
            name: "Test".into(),
            alias: "Test".into(),
            icon: "audio-headset".into(),
            class: 0,
            connected: true,
            paired: true,
            trusted: true,
            blocked: false,
            uuids: uuids.iter().map(|s| s.to_string()).collect(),
            modalias: modalias.map(String::from),
            battery: None,
            endpoints: vec![],
            transports: vec![],
        }
    }

    #[test]
    fn roles_from_uuids() {
        let d = dev(&[UUID_A2DP_SINK, UUID_HFP_HF], None);
        assert!(d.is_audio() && d.supports_a2dp() && d.supports_hfp());
        let phone = dev(&[UUID_A2DP_SOURCE], None);
        assert!(!phone.is_audio() && phone.is_a2dp_source());
    }

    #[test]
    fn modalias_parses() {
        let d = dev(&[UUID_A2DP_SINK], Some("bluetooth:v009Ep4082d0ACE"));
        assert_eq!(d.vendor_product(), Some((0x009e, 0x4082)));
        assert_eq!(dev(&[UUID_A2DP_SINK], None).vendor_product(), None);
    }
}
