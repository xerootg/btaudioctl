//! Vendor control adapters: the proprietary side channels the phone apps use
//! (ANC modes, EQ, sidetone, ...). One trait, one implementation per
//! protocol family, detected from the BlueZ device record.

pub mod bose;
pub mod rfcomm;

use crate::bluez;
use anyhow::{bail, Result};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum VendorKind {
    Bose,
}

impl VendorKind {
    pub fn label(self) -> &'static str {
        match self {
            VendorKind::Bose => "Bose",
        }
    }
}

/// Which adapter, if any, can talk to this device.
pub fn detect(dev: &bluez::Device) -> Option<VendorKind> {
    let (vendor, _) = dev.vendor_product()?;
    if vendor == bose::VENDOR_ID
        && dev
            .uuids
            .iter()
            .any(|u| u.eq_ignore_ascii_case(bose::BMAP_UUID))
    {
        return Some(VendorKind::Bose);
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
        if let Some(b) = self.battery {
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
        o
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
}

impl VendorCommand {
    pub fn describe(&self) -> String {
        match self {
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
