//! Vendor control adapters: the proprietary side channels the phone apps use
//! (ANC modes, EQ, sidetone, ...). One trait, one implementation per
//! protocol family, detected from the BlueZ device record.

pub mod aap;
pub mod bose;
pub mod l2cap;
pub mod rfcomm;

use crate::bluez;
use anyhow::{bail, Result};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum VendorKind {
    Bose,
    /// Apple Accessory Protocol: AirPods, Beats and other Apple-made headsets.
    Aap,
}

impl VendorKind {
    pub fn label(self) -> &'static str {
        match self {
            VendorKind::Bose => "Bose",
            VendorKind::Aap => "Apple",
        }
    }
}

/// Which adapter, if any, can talk to this device.
pub fn detect(dev: &bluez::Device) -> Option<VendorKind> {
    let (vendor, _) = dev.vendor_product()?;
    let has = |uuid: &str| dev.uuids.iter().any(|u| u.eq_ignore_ascii_case(uuid));
    if vendor == bose::VENDOR_ID && has(bose::BMAP_UUID) {
        return Some(VendorKind::Bose);
    }
    if vendor == aap::VENDOR_ID && aap::UUIDS.iter().any(|u| has(u)) {
        return Some(VendorKind::Aap);
    }
    None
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
    pub fn as_bool(&self) -> Option<bool> {
        match self.value {
            SettingValue::Bool(b) => Some(b),
            _ => None,
        }
    }
    /// The value as the menus show it: option labels for choices, on/off
    /// for toggles, the raw text otherwise.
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
    /// What the CLI accepts for this setting, for error messages and help.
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
    /// Vendor icon id for the mode (Bose: 0x01 quiet, 0x02 aware, 0x22
    /// immersion, 0x24 cinema, 0x15 walking, ...).
    #[serde(default)]
    pub icon: u8,
    /// The settings the mode applies, when the config frame carries them.
    #[serde(default)]
    pub settings: Option<ModeSettings>,
}

/// Audio settings stored in a mode slot. Same field order as the live
/// audio-settings frame; for Bose presets the device reports zeros here and
/// applies its built-in values, so only custom slots are meaningful.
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
    /// The device reports no active mode slot (settings changed outside a
    /// mode, e.g. the ANC slider); Bose shows this as "custom".
    #[serde(default)]
    pub mode_custom: bool,
    pub modes: Vec<Mode>,
    /// Raw noise-cancelling level on the device's scale: 0 = max ANC,
    /// `cnc_max` = most ambient.
    pub cnc: Option<u8>,
    pub cnc_max: u8,
    pub auto_cnc: Option<bool>,
    /// 0 off, 1 room, 2 head-tracked.
    pub spatial: Option<u8>,
    pub wind_block: Option<bool>,
    pub anc_on: Option<bool>,
    /// 0 off, 1 high, 2 medium, 3 low (Bose's own numbering).
    pub sidetone: Option<u8>,
    pub multipoint: Option<bool>,
    pub auto_pause: Option<bool>,
    pub eq: Vec<(String, i8)>,
    /// Per-part charge when the device reports it (earbuds and their case).
    #[serde(default)]
    pub parts: Vec<BatteryPart>,
    /// Everything else the device exposes, by name. See [`Setting`].
    #[serde(default)]
    pub settings: Vec<Setting>,
}

impl VendorStatus {
    pub fn mode_name(&self) -> Option<&str> {
        let idx = self.mode_idx?;
        self.modes
            .iter()
            .find(|m| m.idx == idx)
            .map(|m| m.name.as_str())
    }
    /// Noise cancelling as a strength: 0 = off/ambient, max = strongest.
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
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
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
    /// A generic setting by key; the value is spelled as the CLI takes it
    /// (`on`, an option value, a number, comma-separated flags, text).
    Set {
        key: String,
        value: String,
    },
}

impl VendorCommand {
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
        }
    }
}

pub fn onoff(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}
pub fn spatial_name(v: u8) -> &'static str {
    match v {
        0 => "off",
        1 => "room",
        2 => "head",
        _ => "unknown",
    }
}
pub fn spatial_value(s: &str) -> Option<u8> {
    match s {
        "off" => Some(0),
        "room" => Some(1),
        "head" => Some(2),
        _ => None,
    }
}
pub fn sidetone_name(v: u8) -> &'static str {
    match v {
        0 => "off",
        1 => "high",
        2 => "medium",
        3 => "low",
        _ => "unknown",
    }
}
pub fn sidetone_value(s: &str) -> Option<u8> {
    match s {
        "off" => Some(0),
        "high" => Some(1),
        "medium" | "med" => Some(2),
        "low" => Some(3),
        _ => None,
    }
}

/// A live control session with one device. Methods block on Bluetooth I/O.
/// `Sync` as well as `Send`: the tray keeps sessions behind an async mutex that the
/// HUD's tasks hold across awaits.
pub trait VendorControl: Send + Sync {
    #[allow(dead_code)]
    fn kind(&self) -> VendorKind;
    fn status(&mut self) -> Result<VendorStatus>;
    fn apply(&mut self, cmd: &VendorCommand) -> Result<()>;
    /// Every frame the device sends while answering the status queries,
    /// decoded as far as the protocol is understood, one line each. Frames
    /// the adapter cannot name are included with their raw bytes so the
    /// output doubles as a capture for reverse engineering.
    fn dump(&mut self) -> Result<Vec<String>>;
}
