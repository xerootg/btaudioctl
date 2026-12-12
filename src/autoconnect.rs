//! Per-device auto-connect, and the small preferences file behind it.
//!
//! A headset that is paired to several hosts (a laptop and a work PC, say) connects to
//! whichever it last saw as soon as it is in range. BlueZ accepts that from any paired
//! device. The only host-side primitive that refuses it is `org.bluez.Device1.Blocked`:
//! the kernel rejects the incoming link before any profile comes up. btaudioctl keeps the
//! user's choice in its own preferences (`auto_connect` per address) and reconciles it
//! onto `Blocked`:
//!
//! * auto-connect off and the device is not connected → blocked;
//! * the user connects it by hand → unblocked for the session, then blocked again once it
//!   disconnects (the tray's refresh loop, `disconnect`, or `doctor --fix` do that);
//! * auto-connect on → never blocked.
//!
//! Turning auto-connect off while connected does not drop the link; it takes effect at
//! the next disconnect. The preferences live in
//! `$XDG_CONFIG_HOME/btaudioctl/prefs.json`, written atomically.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::bluez;
use crate::model::Snapshot;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DevicePrefs {
    /// Accept the headset's own connection attempts (default: yes).
    #[serde(default = "yes")]
    pub auto_connect: bool,
}

fn yes() -> bool {
    true
}

impl Default for DevicePrefs {
    fn default() -> Self {
        Self { auto_connect: true }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Prefs {
    /// Keyed by upper-case Bluetooth address.
    #[serde(default)]
    pub devices: BTreeMap<String, DevicePrefs>,
}

impl Prefs {
    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("btaudioctl").join("prefs.json"))
    }

    /// The saved preferences, or the defaults when there is no file yet.
    pub fn load() -> Result<Self> {
        let Some(path) = Self::path() else {
            return Ok(Self::default());
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }

    pub fn render(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into());
        s.push('\n');
        s
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path().context("no HOME or XDG_CONFIG_HOME to save preferences under")?;
        crate::wp_config::write_atomic(&path, &self.render())
    }

    pub fn device(&self, address: &str) -> DevicePrefs {
        self.devices
            .get(&address.to_ascii_uppercase())
            .cloned()
            .unwrap_or_default()
    }

    pub fn auto_connect(&self, address: &str) -> bool {
        self.device(address).auto_connect
    }

    /// Sets the choice; the default choice removes the entry so the file stays small.
    pub fn set_auto_connect(&mut self, address: &str, on: bool) {
        let key = address.to_ascii_uppercase();
        let mut d = self.device(&key);
        d.auto_connect = on;
        if d == DevicePrefs::default() {
            self.devices.remove(&key);
        } else {
            self.devices.insert(key, d);
        }
    }
}

/// One `Blocked` change the preferences call for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drift {
    pub address: String,
    pub label: String,
    pub blocked: bool,
}

/// Where BlueZ's `Blocked` disagrees with the preferences: pure, for `doctor` and tests.
pub fn drift(snap: &Snapshot) -> Vec<Drift> {
    snap.headsets
        .iter()
        .filter_map(|h| {
            let want = !h.auto_connect && !h.connected;
            (want != h.blocked).then(|| Drift {
                address: h.address.clone(),
                label: h.label(),
                blocked: want,
            })
        })
        .collect()
}

/// Applies [`drift`] to BlueZ. Returns what changed.
pub async fn reconcile(snap: &Snapshot) -> Result<Vec<Drift>> {
    let changes = drift(snap);
    for d in &changes {
        bluez::set_blocked(&d.address, d.blocked).await?;
    }
    Ok(changes)
}

/// Connect by hand: lifts the block for this session first.
pub async fn connect(address: &str) -> Result<()> {
    bluez::set_blocked(address, false).await?;
    bluez::connect(address).await
}

/// Disconnect, then put the block back if auto-connect is off.
pub async fn disconnect(prefs: &Prefs, address: &str) -> Result<()> {
    bluez::disconnect(address).await?;
    if !prefs.auto_connect(address) {
        bluez::set_blocked(address, true).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_round_trip_and_default_entries_vanish() {
        let mut p = Prefs::default();
        assert!(p.auto_connect("aa:bb:cc:dd:ee:ff"));
        p.set_auto_connect("aa:bb:cc:dd:ee:ff", false);
        assert!(!p.auto_connect("AA:BB:CC:DD:EE:FF"));
        let text = p.render();
        assert!(text.contains("\"AA:BB:CC:DD:EE:FF\""), "{text}");
        assert_eq!(Prefs::parse(&text).unwrap(), p);
        p.set_auto_connect("AA:BB:CC:DD:EE:FF", true);
        assert!(p.devices.is_empty());
        assert_eq!(Prefs::parse("{}").unwrap(), Prefs::default());
        // Unknown keys are tolerated, missing ones default.
        let p =
            Prefs::parse(r#"{"devices":{"11:22:33:44:55:66":{"future":1}},"other":true}"#).unwrap();
        assert!(p.auto_connect("11:22:33:44:55:66"));
    }

    #[test]
    fn drift_follows_connection_state() {
        use crate::model::testutil::*;
        let mut snap = snapshot_with(headset_device(false));
        snap.headsets[0].auto_connect = false;
        // Off and disconnected: should be blocked.
        assert_eq!(drift(&snap).len(), 1);
        assert!(drift(&snap)[0].blocked);
        snap.headsets[0].blocked = true;
        assert!(drift(&snap).is_empty());
        // Connected by hand while off: the block stays lifted.
        snap.headsets[0].connected = true;
        assert!(!drift(&snap)[0].blocked);
        // Back on: never blocked.
        snap.headsets[0].connected = false;
        snap.headsets[0].auto_connect = true;
        assert!(!drift(&snap)[0].blocked);
        snap.headsets[0].blocked = false;
        assert!(drift(&snap).is_empty());
    }
}
