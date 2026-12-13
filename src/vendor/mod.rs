//! Vendor control adapters: the proprietary side channels companion apps use
//! (ANC modes, EQ, codec masks, sidetone, ...). Backed by the shared sans-IO
//! `audiodev` protocol crate and Linux RFCOMM/L2CAP sockets.

pub mod aap;
pub mod bose;
pub mod l2cap;
pub mod rfcomm;

use crate::bluez;
use anyhow::{anyhow, bail, Result};
use audiodev::protocol::ProtocolSession;
use audiodev::schema::{
    DeviceCommand, DeviceDescriptor, DeviceState, EqBand, OutgoingPacket, ProtocolId,
    SettingKind as CoreKind, SettingValue as CoreValue, TransportKind,
};
use serde::Serialize;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum VendorKind {
    Bose,
    /// Apple Accessory Protocol: AirPods, Beats and other Apple-made headsets.
    Aap,
    /// Qualcomm GAIA v1/v2/v3: Sennheiser Momentum 4 / Accentum / MTW & GAIA headsets.
    Gaia,
    /// Sennheiser Nautilus: MOMENTUM 3, PXC 550, MB 660, Adapt 660.
    SennheiserNautilus,
    /// Qudelix QX Bluetooth/USB DACs (Qudelix 5K & family).
    Qudelix,
    /// FiiO Control Bluetooth/USB DACs (BTR5/7/15/17, UTWS, KA).
    Fiio,
    /// Microsoft Surface Headphones.
    Surface,
}

impl VendorKind {
    pub fn label(self) -> &'static str {
        match self {
            VendorKind::Bose => "Bose",
            VendorKind::Aap => "Apple",
            VendorKind::Gaia => "Sennheiser / GAIA",
            VendorKind::SennheiserNautilus => "Sennheiser",
            VendorKind::Qudelix => "Qudelix",
            VendorKind::Fiio => "FiiO",
            VendorKind::Surface => "Surface",
        }
    }

    pub fn protocol_id(self) -> ProtocolId {
        match self {
            VendorKind::Bose => ProtocolId::BoseBmap,
            VendorKind::Aap => ProtocolId::AppleAap,
            VendorKind::Gaia => ProtocolId::QualcommGaia,
            VendorKind::SennheiserNautilus => ProtocolId::SennheiserNautilus,
            VendorKind::Qudelix => ProtocolId::QudelixQx,
            VendorKind::Fiio => ProtocolId::FiioControl,
            VendorKind::Surface => ProtocolId::MicrosoftSurface,
        }
    }

    fn from_protocol(p: ProtocolId) -> Option<Self> {
        match p {
            ProtocolId::BoseBmap => Some(VendorKind::Bose),
            ProtocolId::AppleAap => Some(VendorKind::Aap),
            ProtocolId::QualcommGaia => Some(VendorKind::Gaia),
            ProtocolId::SennheiserNautilus => Some(VendorKind::SennheiserNautilus),
            ProtocolId::QudelixQx => Some(VendorKind::Qudelix),
            ProtocolId::FiioControl => Some(VendorKind::Fiio),
            ProtocolId::MicrosoftSurface => Some(VendorKind::Surface),
            ProtocolId::GenericAudio => None,
        }
    }
}

/// Convert a BlueZ device record into a transport-agnostic `audiodev` descriptor.
pub fn descriptor_from_bluez(dev: &bluez::Device) -> DeviceDescriptor {
    let vp = dev.vendor_product();
    DeviceDescriptor {
        name: dev.name.clone(),
        address: Some(dev.address.clone()),
        transports: vec![TransportKind::BluetoothClassic],
        vendor_id: vp.map(|(v, _)| v),
        product_id: vp.map(|(_, p)| p),
        service_uuids: dev.uuids.clone(),
        standard_battery: dev.battery,
        active_codec: None,
        sample_rate_hz: None,
        bit_depth: None,
    }
}

/// Which adapter, if any, can talk to this device.
pub fn detect(dev: &bluez::Device) -> Option<VendorKind> {
    let desc = descriptor_from_bluez(dev);
    let m = audiodev::detect_vendor(&desc)?;
    // Preserve strict vendor-id + UUID match for Apple AAP and Bose BMAP when BlueZ exposes modalias.
    match m.protocol {
        ProtocolId::AppleAap | ProtocolId::BoseBmap if desc.vendor_id.is_none() => None,
        other => VendorKind::from_protocol(other),
    }
}

/// Open a control session. Blocking: run it in `spawn_blocking`.
pub fn open(
    kind: VendorKind,
    address: &str,
    product_id: Option<u16>,
) -> Result<Box<dyn VendorControl>> {
    match kind {
        VendorKind::Bose => {
            if let Some(pid) = product_id {
                if !bose::is_supported(pid) {
                    bail!(
                        "{} is a Bose device but its control protocol layout is not verified yet (product 0x{pid:04x})",
                        bose::product_name(pid).unwrap_or("this model")
                    );
                }
            }
            Ok(Box::new(bose::connect(address)?))
        }
        VendorKind::Aap => Ok(Box::new(aap::connect(address)?)),
        VendorKind::Gaia
        | VendorKind::SennheiserNautilus
        | VendorKind::Qudelix
        | VendorKind::Fiio
        | VendorKind::Surface => {
            let desc = DeviceDescriptor {
                name: kind.label().to_string(),
                address: Some(address.to_string()),
                transports: vec![TransportKind::BluetoothClassic],
                product_id,
                ..Default::default()
            };
            Ok(Box::new(SansIoRfcommControl::connect(
                kind, address, &desc,
            )?))
        }
    }
}

/// Generic Linux RFCOMM driver for any sans-IO [`ProtocolSession`] in `audiodev`.
pub struct SansIoRfcommControl {
    kind: VendorKind,
    sock: rfcomm::RfcommSocket,
    session: Box<dyn ProtocolSession>,
}

impl SansIoRfcommControl {
    fn channels_for(kind: VendorKind) -> &'static [u8] {
        match kind {
            VendorKind::Bose => &audiodev::protocol::bose_bmap::CHANNELS,
            VendorKind::Gaia => &audiodev::protocol::gaia_v3::CHANNELS,
            VendorKind::SennheiserNautilus => &audiodev::protocol::sennheiser_nautilus::CHANNELS,
            VendorKind::Qudelix => &[1, 2, 3],
            VendorKind::Fiio => &[1, 2, 5],
            VendorKind::Surface => &[1, 2, 4, 6],
            VendorKind::Aap => &[],
        }
    }

    pub fn connect(kind: VendorKind, address: &str, desc: &DeviceDescriptor) -> Result<Self> {
        let channels = Self::channels_for(kind);
        let timeout = Duration::from_millis(600);
        let mut errors = Vec::new();
        for &ch in channels {
            match rfcomm::RfcommSocket::connect(address, ch, timeout) {
                Ok(sock) => {
                    let session = audiodev::open_session(kind.protocol_id(), desc);
                    let mut ctrl = Self {
                        kind,
                        sock,
                        session,
                    };
                    let init = ctrl.session.initial_packets();
                    match ctrl.send_packets(&init) {
                        Ok(()) if ctrl.session.state().ready => return Ok(ctrl),
                        Ok(()) => errors.push(format!(
                            "channel {ch}: connected but gave no {} reply",
                            kind.label()
                        )),
                        Err(e) => errors.push(format!("channel {ch}: {e:#}")),
                    }
                }
                Err(e) => errors.push(format!("channel {ch}: {e:#}")),
            }
        }
        Err(anyhow!(
            "no {} RFCOMM channel on {address}: {}",
            kind.label(),
            errors.join("; ")
        ))
    }

    fn send_packets(&mut self, pkts: &[OutgoingPacket]) -> Result<()> {
        let mut buf = [0u8; 4096];
        let mut queue: std::collections::VecDeque<OutgoingPacket> = pkts.iter().cloned().collect();
        let mut sent = 0usize;
        while sent < 64 {
            let Some(p) = queue.pop_front() else {
                break;
            };
            sent += 1;
            self.sock.send(&p.bytes)?;
            let settle = p.settle_ms.max(40) as u64;
            std::thread::sleep(Duration::from_millis(settle));
            let reads = if p.expect_burst { 8 } else { 2 };
            for i in 0..reads {
                match self.sock.recv(&mut buf, i > 0) {
                    Ok(0) => bail!("headset closed the control channel"),
                    Ok(n) => {
                        let out = self.session.feed_bytes(&buf[..n]);
                        for reply in out.outgoing {
                            queue.push_back(reply);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        break
                    }
                    Err(e) => return Err(e.into()),
                }
                if i + 1 < reads {
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
        }
        Ok(())
    }
}

impl VendorControl for SansIoRfcommControl {
    fn kind(&self) -> VendorKind {
        self.kind
    }

    fn status(&mut self) -> Result<VendorStatus> {
        let refresh = self.session.refresh_packets();
        if !refresh.is_empty() {
            self.send_packets(&refresh)?;
        } else {
            // Drain any unsolicited notifications and detect peer disconnect.
            let mut buf = [0u8; 4096];
            let mut replies = Vec::new();
            loop {
                match self.sock.recv(&mut buf, true) {
                    Ok(0) => bail!("headset closed the control channel"),
                    Ok(n) => {
                        let out = self.session.feed_bytes(&buf[..n]);
                        replies.extend(out.outgoing);
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        break
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            if !replies.is_empty() {
                self.send_packets(&replies)?;
            }
        }
        Ok(VendorStatus::from_device_state(&self.session.state()))
    }

    fn apply(&mut self, cmd: &VendorCommand) -> Result<()> {
        let core_cmd = cmd.to_device_command();
        let pkts = self.session.build_command(&core_cmd)?;
        self.send_packets(&pkts)
    }

    fn dump(&mut self) -> Result<Vec<String>> {
        let init = self.session.initial_packets();
        let _ = self.send_packets(&init);
        Ok(self.session.dump_lines())
    }
}

/// One option of a choice or flag setting: the value the CLI takes and the
/// label the menus show.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

impl Choice {
    pub fn new(value: &str, label: &str) -> Self {
        Choice {
            value: value.into(),
            label: label.into(),
        }
    }
}

/// How a generic setting is edited.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SettingKind {
    /// on / off.
    Toggle,
    /// Exactly one of the options.
    Choice { options: Vec<Choice> },
    /// A number in `min..=max`.
    Range { min: i64, max: i64 },
    /// Any subset of the options (comma separated on the CLI).
    Flags { options: Vec<Choice> },
    /// Free text (a device name).
    Text,
    /// Shown, never written.
    Info,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum SettingValue {
    Bool(bool),
    Int(i64),
    Text(String),
    List(Vec<String>),
}

/// A setting the adapter exposes by name instead of through a typed field:
/// the long tail of knobs a vendor has that no other vendor shares. The
/// menus and the HUD draw these from the list; the CLI sets them with
/// `btaudioctl set <device> <key> <value>`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Setting {
    pub key: String,
    pub label: String,
    /// Menu section ("Noise control", "Controls", ...).
    pub group: String,
    pub kind: SettingKind,
    pub value: SettingValue,
    pub writable: bool,
    /// Why it cannot be changed, or what is uncertain about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Setting {
    pub fn from_core(s: &audiodev::schema::Setting) -> Self {
        let kind = match &s.kind {
            CoreKind::Toggle => SettingKind::Toggle,
            CoreKind::Choice { options } => SettingKind::Choice {
                options: options
                    .iter()
                    .map(|o| Choice::new(&o.value, &o.label))
                    .collect(),
            },
            CoreKind::Range { min, max, .. } => SettingKind::Range {
                min: *min,
                max: *max,
            },
            CoreKind::Flags { options, .. } => SettingKind::Flags {
                options: options
                    .iter()
                    .map(|o| Choice::new(&o.value, &o.label))
                    .collect(),
            },
            CoreKind::Text { .. } => SettingKind::Text,
            CoreKind::Info => SettingKind::Info,
        };
        let value = match &s.value {
            CoreValue::Bool(b) => SettingValue::Bool(*b),
            CoreValue::Int(i) => SettingValue::Int(*i),
            CoreValue::Text(t) => SettingValue::Text(t.clone()),
            CoreValue::List(l) => SettingValue::List(l.clone()),
        };
        Setting {
            key: s.key.clone(),
            label: s.label.clone(),
            group: s.group.clone(),
            kind,
            value,
            writable: s.writable,
            note: s.blocked_reason.clone(),
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.value {
            SettingValue::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub fn display(&self) -> String {
        match (&self.kind, &self.value) {
            (_, SettingValue::Bool(b)) => onoff(*b).to_string(),
            (SettingKind::Choice { options }, SettingValue::Text(v)) => options
                .iter()
                .find(|o| &o.value == v)
                .map(|o| o.label.clone())
                .unwrap_or_else(|| v.clone()),
            (SettingKind::Flags { options }, SettingValue::List(vs)) => {
                let labels: Vec<&str> = options
                    .iter()
                    .filter(|o| vs.contains(&o.value))
                    .map(|o| o.label.as_str())
                    .collect();
                if labels.is_empty() {
                    "none".into()
                } else {
                    labels.join(", ")
                }
            }
            (_, SettingValue::Int(i)) => i.to_string(),
            (_, SettingValue::Text(t)) => t.clone(),
            (_, SettingValue::List(vs)) => vs.join(", "),
        }
    }

    pub fn accepts(&self) -> String {
        match &self.kind {
            SettingKind::Toggle => "on or off".into(),
            SettingKind::Choice { options } | SettingKind::Flags { options } => options
                .iter()
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            SettingKind::Range { min, max } => format!("{min}..={max}"),
            SettingKind::Text => "text".into(),
            SettingKind::Info => "read-only".into(),
        }
    }
}

/// Charge of one part of a headset (left bud, right bud, case).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BatteryPart {
    pub name: String,
    pub level: u8,
    pub charging: bool,
}

impl BatteryPart {
    pub fn render(&self) -> String {
        if self.charging {
            format!("{} {}% charging", self.name, self.level)
        } else {
            format!("{} {}%", self.name, self.level)
        }
    }
}

#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct Mode {
    pub idx: u8,
    pub name: String,
    pub preset: bool,
    #[serde(default)]
    pub icon: u8,
    #[serde(default)]
    pub settings: Option<ModeSettings>,
}

#[derive(Debug, Clone, Copy, Serialize, Default, PartialEq)]
pub struct ModeSettings {
    pub cnc: u8,
    pub auto_cnc: bool,
    pub spatial: u8,
    pub wind_block: bool,
    pub anc_on: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VendorStatus {
    pub product: String,
    pub firmware: String,
    pub battery: Option<u8>,
    pub mode_idx: Option<u8>,
    #[serde(default)]
    pub mode_custom: bool,
    pub modes: Vec<Mode>,
    pub cnc: Option<u8>,
    pub cnc_max: u8,
    pub auto_cnc: Option<bool>,
    pub spatial: Option<u8>,
    pub wind_block: Option<bool>,
    pub anc_on: Option<bool>,
    pub sidetone: Option<u8>,
    pub multipoint: Option<bool>,
    pub auto_pause: Option<bool>,
    pub eq: Vec<(String, i8)>,
    /// Multi-band equalizer descriptor from `audiodev` (3-band, 5-band, 10-band...).
    #[serde(default)]
    pub eq_bands: Vec<EqBand>,
    #[serde(default)]
    pub parts: Vec<BatteryPart>,
    #[serde(default)]
    pub settings: Vec<Setting>,
}

impl VendorStatus {
    pub fn from_device_state(st: &DeviceState) -> Self {
        let eq_bands = st.eq.as_ref().map(|e| e.bands.clone()).unwrap_or_default();
        let eq = eq_bands
            .iter()
            .map(|b| (b.label.clone(), b.value_db.round() as i8))
            .collect();
        VendorStatus {
            product: st.product.clone(),
            firmware: st.firmware.clone().unwrap_or_default(),
            battery: st.battery,
            mode_idx: st.active_mode_id,
            mode_custom: st.mode_custom,
            modes: st
                .modes
                .iter()
                .map(|m| Mode {
                    idx: m.id,
                    name: m.name.clone(),
                    preset: m.preset,
                    icon: m.vendor_icon,
                    settings: m.overrides.map(|o| ModeSettings {
                        cnc: o.cnc,
                        auto_cnc: o.auto_cnc,
                        spatial: o.spatial,
                        wind_block: o.wind_block,
                        anc_on: o.anc_on,
                    }),
                })
                .collect(),
            cnc: st.cnc,
            cnc_max: st.cnc_max,
            auto_cnc: st.auto_cnc,
            spatial: st.spatial,
            wind_block: st.wind_block,
            anc_on: st.anc_on,
            sidetone: st.sidetone,
            multipoint: st.multipoint,
            auto_pause: st.auto_pause,
            eq,
            eq_bands,
            parts: st
                .battery_parts
                .iter()
                .map(|p| BatteryPart {
                    name: p.name.clone(),
                    level: p.level,
                    charging: p.charging,
                })
                .collect(),
            settings: st.settings.iter().map(Setting::from_core).collect(),
        }
    }

    pub fn mode_name(&self) -> Option<&str> {
        let idx = self.mode_idx?;
        self.modes
            .iter()
            .find(|m| m.idx == idx)
            .map(|m| m.name.as_str())
    }

    pub fn anc_strength(&self) -> Option<u8> {
        self.cnc.map(|c| self.cnc_max.saturating_sub(c))
    }

    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut o = String::new();
        let _ = writeln!(o, "{:<14} {}", "product", self.product);
        let _ = writeln!(o, "{:<14} {}", "firmware", self.firmware);
        if !self.parts.is_empty() {
            let _ = writeln!(
                o,
                "{:<14} {}",
                "battery",
                self.parts
                    .iter()
                    .map(BatteryPart::render)
                    .collect::<Vec<_>>()
                    .join(" · ")
            );
        } else if let Some(b) = self.battery {
            let _ = writeln!(o, "{:<14} {b}%", "battery");
        }
        let _ = writeln!(
            o,
            "{:<14} {}  (available: {})",
            "mode",
            self.mode_name().map(capitalize).unwrap_or_else(|| {
                if self.mode_custom {
                    "custom (no mode active)".into()
                } else {
                    "unknown".into()
                }
            }),
            self.modes
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        if let Some(s) = self.anc_strength() {
            let _ = writeln!(
                o,
                "{:<14} {s}/{}  (0 = ambient, {} = max)",
                "noise cancel", self.cnc_max, self.cnc_max
            );
        }
        if let Some(b) = self.anc_on {
            let _ = writeln!(o, "{:<14} {}", "anc", onoff(b));
        }
        if let Some(b) = self.wind_block {
            let _ = writeln!(o, "{:<14} {}", "wind block", onoff(b));
        }
        if let Some(s) = self.spatial {
            let _ = writeln!(o, "{:<14} {}", "spatial", spatial_name(s));
        }
        if let Some(s) = self.sidetone {
            let _ = writeln!(o, "{:<14} {}", "sidetone", sidetone_name(s));
        }
        if let Some(b) = self.multipoint {
            let _ = writeln!(o, "{:<14} {}", "multipoint", onoff(b));
        }
        if let Some(b) = self.auto_pause {
            let _ = writeln!(o, "{:<14} {}", "auto-pause", onoff(b));
        }
        if !self.eq.is_empty() {
            let _ = writeln!(
                o,
                "{:<14} {}",
                "eq",
                self.eq
                    .iter()
                    .map(|(n, v)| format!("{n} {v:+}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let mut group = "";
        for s in &self.settings {
            if s.group != group {
                group = &s.group;
                let _ = writeln!(o, "\n[{group}]");
            }
            let mut line = format!("  {:<24} {:<22} {}", s.key, s.display(), s.label);
            if !s.writable {
                line.push_str("  (read-only)");
            }
            if let Some(n) = &s.note {
                let _ = write!(line, "  — {n}");
            }
            let _ = writeln!(o, "{line}");
        }
        if !self.settings.is_empty() {
            let _ = writeln!(
                o,
                "\nchange one with: btaudioctl set <device> <key> <value>"
            );
        }
        o
    }

    pub fn setting(&self, key: &str) -> Option<&Setting> {
        self.settings.iter().find(|s| s.key == key)
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(m) = self.mode_name() {
            parts.push(capitalize(m));
        }
        if let Some(s) = self.anc_strength() {
            parts.push(format!("ANC {s}/{}", self.cnc_max));
        }
        parts.join(" · ")
    }
}

pub fn capitalize(s: &str) -> String {
    audiodev::schema::capitalize(s)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[allow(clippy::enum_variant_names)]
pub enum VendorCommand {
    SetMode(u8),
    /// Raw device scale (0 = max ANC).
    SetCnc(u8),
    SetSpatial(u8),
    SetWind(bool),
    SetAnc(bool),
    SetSidetone(u8),
    SetMultipoint(bool),
    SetAutoPause(bool),
    SetEq {
        bass: i8,
        mid: i8,
        treble: i8,
    },
    /// Set a single band of any multi-band equalizer.
    SetEqBand {
        band_id: String,
        value_db: f32,
    },
    /// A generic setting by key.
    Set {
        key: String,
        value: String,
    },
}

impl VendorCommand {
    pub fn to_device_command(&self) -> DeviceCommand {
        match self {
            VendorCommand::SetMode(id) => DeviceCommand::SetMode { id: *id },
            VendorCommand::SetCnc(raw_level) => DeviceCommand::SetCnc {
                raw_level: *raw_level,
            },
            VendorCommand::SetSpatial(level) => DeviceCommand::SetSpatial { level: *level },
            VendorCommand::SetWind(enabled) => DeviceCommand::SetWindBlock { enabled: *enabled },
            VendorCommand::SetAnc(enabled) => DeviceCommand::SetAnc { enabled: *enabled },
            VendorCommand::SetSidetone(level) => DeviceCommand::SetSidetone { level: *level },
            VendorCommand::SetMultipoint(enabled) => {
                DeviceCommand::SetMultipoint { enabled: *enabled }
            }
            VendorCommand::SetAutoPause(enabled) => {
                DeviceCommand::SetAutoPause { enabled: *enabled }
            }
            VendorCommand::SetEq { bass, mid, treble } => DeviceCommand::SetEqAll {
                values_db: vec![f32::from(*bass), f32::from(*mid), f32::from(*treble)],
            },
            VendorCommand::SetEqBand { band_id, value_db } => DeviceCommand::SetEqBand {
                band_id: band_id.clone(),
                value_db: *value_db,
            },
            VendorCommand::Set { key, value } => DeviceCommand::SetSetting {
                key: key.clone(),
                value: value.clone(),
            },
        }
    }

    pub fn describe(&self) -> String {
        match self {
            VendorCommand::Set { key, value } => format!("{key} {value}"),
            VendorCommand::SetMode(i) => format!("mode {i}"),
            VendorCommand::SetCnc(l) => format!("noise cancelling level {l}"),
            VendorCommand::SetSpatial(s) => format!("spatial {}", spatial_name(*s)),
            VendorCommand::SetWind(b) => format!("wind block {}", onoff(*b)),
            VendorCommand::SetAnc(b) => format!("ANC {}", onoff(*b)),
            VendorCommand::SetSidetone(s) => format!("sidetone {}", sidetone_name(*s)),
            VendorCommand::SetMultipoint(b) => format!("multipoint {}", onoff(*b)),
            VendorCommand::SetAutoPause(b) => format!("auto-pause {}", onoff(*b)),
            VendorCommand::SetEq { bass, mid, treble } => format!("EQ {bass:+}/{mid:+}/{treble:+}"),
            VendorCommand::SetEqBand { band_id, value_db } => {
                format!("EQ {band_id} {value_db:+.1} dB")
            }
        }
    }
}

pub fn onoff(b: bool) -> &'static str {
    audiodev::schema::onoff(b)
}
pub fn spatial_name(v: u8) -> &'static str {
    audiodev::protocol::bose_bmap::spatial_name(v)
}
pub fn spatial_value(s: &str) -> Option<u8> {
    audiodev::protocol::bose_bmap::spatial_value(s)
}
pub fn sidetone_name(v: u8) -> &'static str {
    audiodev::protocol::bose_bmap::sidetone_name(v)
}
pub fn sidetone_value(s: &str) -> Option<u8> {
    audiodev::protocol::bose_bmap::sidetone_value(s)
}

/// A live control session with one device. Methods block on Bluetooth I/O.
pub trait VendorControl: Send + Sync {
    #[allow(dead_code)]
    fn kind(&self) -> VendorKind;
    fn status(&mut self) -> Result<VendorStatus>;
    fn apply(&mut self, cmd: &VendorCommand) -> Result<()>;
    fn dump(&mut self) -> Result<Vec<String>>;
}
