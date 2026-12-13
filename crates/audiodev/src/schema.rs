//! Unified, vendor-agnostic data model for audio devices (Bluetooth headsets,
//! earbuds, Bluetooth DAC/amps, and USB DACs).
//!
//! Every protocol adapter produces a [`DeviceState`] whose `modes`, `eq`, and
//! `settings` are self-describing so Linux (`btaudioctl` CLI/tray/HUD),
//! Android (`gemstone` Metro UI), and generated Markdown docs render every
//! device uniformly without vendor-specific UI code.

use serde::{Deserialize, Serialize};

/// Transport mechanisms a host can open to an audio device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    BluetoothClassic,
    BluetoothLe,
    UsbAudio,
}

/// Supported protocol families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolId {
    /// Bose Messaging and Protocol (BMAP) over RFCOMM.
    BoseBmap,
    /// Apple Accessory Protocol (AAP) over L2CAP PSM 0x1001.
    AppleAap,
    /// Qualcomm GAIA v1/v2/v3 over RFCOMM or GATT (Sennheiser M4/Accentum, Qualcomm/CSR headsets).
    QualcommGaia,
    /// Sennheiser Nautilus over RFCOMM SPP (MOMENTUM 3, PXC 550, MB 660, Adapt 660).
    SennheiserNautilus,
    /// Qudelix QX protocol over RFCOMM SPP / USB HID (Qudelix 5K & family).
    QudelixQx,
    /// FiiO Control protocol over RFCOMM SPP / GATT / USB HID (BTR5/7/15/17, UTWS, KA series).
    FiioControl,
    /// Microsoft Surface Headphones control protocol over RFCOMM / GATT.
    MicrosoftSurface,
    /// Generic connected Bluetooth or USB audio device without a vendor side channel.
    GenericAudio,
}

impl ProtocolId {
    pub fn key(self) -> &'static str {
        match self {
            ProtocolId::BoseBmap => "bose-bmap",
            ProtocolId::AppleAap => "apple-aap",
            ProtocolId::QualcommGaia => "qualcomm-gaia",
            ProtocolId::SennheiserNautilus => "sennheiser-nautilus",
            ProtocolId::QudelixQx => "qudelix-qx",
            ProtocolId::FiioControl => "fiio-control",
            ProtocolId::MicrosoftSurface => "microsoft-surface",
            ProtocolId::GenericAudio => "generic-audio",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProtocolId::BoseBmap => "Bose BMAP",
            ProtocolId::AppleAap => "Apple AAP",
            ProtocolId::QualcommGaia => "Qualcomm GAIA",
            ProtocolId::SennheiserNautilus => "Sennheiser Nautilus",
            ProtocolId::QudelixQx => "Qudelix QX",
            ProtocolId::FiioControl => "FiiO Control",
            ProtocolId::MicrosoftSurface => "Microsoft Surface",
            ProtocolId::GenericAudio => "Generic Audio",
        }
    }

    pub fn vendor_label(self) -> &'static str {
        match self {
            ProtocolId::BoseBmap => "Bose",
            ProtocolId::AppleAap => "Apple",
            ProtocolId::QualcommGaia => "Qualcomm / Sennheiser",
            ProtocolId::SennheiserNautilus => "Sennheiser",
            ProtocolId::QudelixQx => "Qudelix",
            ProtocolId::FiioControl => "FiiO",
            ProtocolId::MicrosoftSurface => "Microsoft",
            ProtocolId::GenericAudio => "Audio",
        }
    }
}

/// Physical form factor, used for icons, battery wording, and wear-detection semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormFactor {
    Earbuds,
    Headphones,
    BluetoothDac,
    UsbDac,
    Speaker,
    #[default]
    Unknown,
}

/// What the host knows about a connected device before opening a vendor control channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceDescriptor {
    pub name: String,
    pub address: Option<String>,
    pub transports: Vec<TransportKind>,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub service_uuids: Vec<String>,
    pub standard_battery: Option<u8>,
    pub active_codec: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub bit_depth: Option<u8>,
}

/// How the host should open the byte transport for a matched protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChannelSpec {
    /// Bluetooth Classic RFCOMM socket (try UUID first on Android, channel numbers on Linux).
    Rfcomm { uuid: String, channels: Vec<u8> },
    /// Bluetooth Classic L2CAP socket (e.g. Apple AAP PSM 0x1001).
    L2cap { psm: u16, seqpacket: bool },
    /// Bluetooth Low Energy GATT write/notify characteristics.
    Gatt {
        service_uuid: String,
        write_char_uuid: String,
        notify_char_uuid: String,
    },
    /// USB HID report interface.
    UsbHid {
        usage_page: u16,
        interface_index: Option<u8>,
        report_size: u16,
    },
    /// No proprietary side channel needed (generic system-level readout only).
    None,
}

/// Result of matching a [`DeviceDescriptor`] against the protocol registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolMatch {
    pub protocol: ProtocolId,
    pub channel: ChannelSpec,
    /// True if the exact product/model layout is verified on hardware; false means
    /// protocol framing matches and safe read/probe queries can be attempted.
    pub verified: bool,
    pub product_hint: Option<String>,
    pub note: Option<String>,
}

/// Packet the host should write to the transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingPacket {
    pub bytes: Vec<u8>,
    /// True when the protocol expects multiple frames back before going quiet
    /// (e.g. Bose GET_ALL_MODES).
    pub expect_burst: bool,
    /// Optional delay after sending before reading on half-duplex RFCOMM links.
    pub settle_ms: u32,
}

impl OutgoingPacket {
    pub fn simple(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            expect_burst: false,
            settle_ms: 0,
        }
    }

    pub fn rfcomm(bytes: Vec<u8>, expect_burst: bool) -> Self {
        Self {
            bytes,
            expect_burst,
            settle_ms: 150,
        }
    }
}

/// One option of a [`SettingKind::Choice`] or [`SettingKind::Flags`] setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceOption {
    pub value: String,
    pub label: String,
}

impl ChoiceOption {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

/// How a generic setting is rendered and edited across CLI, HUD, and Android UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SettingKind {
    Toggle,
    Choice {
        options: Vec<ChoiceOption>,
    },
    Range {
        min: i64,
        max: i64,
        step: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        min_label: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_label: Option<String>,
    },
    Flags {
        options: Vec<ChoiceOption>,
        min_selected: u32,
    },
    Text {
        #[serde(skip_serializing_if = "Option::is_none")]
        max_len: Option<u32>,
    },
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum SettingValue {
    Bool(bool),
    Int(i64),
    Text(String),
    List(Vec<String>),
}

/// Self-describing device setting with grouping, UI copy, and availability metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    pub key: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub group: String,
    pub kind: SettingKind,
    pub value: SettingValue,
    pub writable: bool,
    /// Plain reason why the setting cannot be changed right now (rendered greyed with reason).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// True if the device echoes the setting back; false if the host should remember last-sent values.
    pub echoed: bool,
    /// True if changing this setting requires wearing the headset/earbuds.
    pub needs_worn: bool,
}

impl Setting {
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
            (SettingKind::Flags { options, .. }, SettingValue::List(vs)) => {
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
            (SettingKind::Range { unit: Some(u), .. }, SettingValue::Int(i)) => format!("{i}{u}"),
            (_, SettingValue::Int(i)) => i.to_string(),
            (_, SettingValue::Text(t)) => t.clone(),
            (_, SettingValue::List(vs)) => vs.join(", "),
        }
    }

    pub fn accepts(&self) -> String {
        match &self.kind {
            SettingKind::Toggle => "on or off".into(),
            SettingKind::Choice { options } | SettingKind::Flags { options, .. } => options
                .iter()
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            SettingKind::Range { min, max, .. } => format!("{min}..={max}"),
            SettingKind::Text { .. } => "text".into(),
            SettingKind::Info => "read-only".into(),
        }
    }
}

/// Charge of one part of a device (left bud, right bud, case, or headphones).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Placement of a single bud/cup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Worn,
    Out,
    InCase,
    Absent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WearState {
    pub primary: Placement,
    pub secondary: Option<Placement>,
}

/// Semantic icon role for a listening mode so Now Playing & HUD can pick a consistent icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeIconKind {
    Off,
    NoiseCancelling,
    Transparency,
    Adaptive,
    Immersion,
    #[default]
    Custom,
}

/// Stored overrides on a mode slot (used by Bose custom modes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeOverrides {
    pub cnc: u8,
    pub auto_cnc: bool,
    pub spatial: u8,
    pub wind_block: bool,
    pub anc_on: bool,
}

/// One selectable listening mode (e.g. Bose Quiet/Aware/Immersion/Cinema/custom, Apple ANC/Transparency/Adaptive/Off).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListeningModeItem {
    pub id: u8,
    pub name: String,
    pub preset: bool,
    pub icon_kind: ModeIconKind,
    pub vendor_icon: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overrides: Option<ModeOverrides>,
}

/// One frequency band of a multi-band equalizer.
///
/// Rendered uniformly across devices as simple vertical sliders arrayed on a horizontal plane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqBand {
    pub id: String,
    /// Short horizontal-plane label ("bass", "63", "1k", "16k").
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freq_hz: Option<u32>,
    pub min_db: f32,
    pub max_db: f32,
    pub step_db: f32,
    pub value_db: f32,
}

/// Multi-band equalizer state for any headset or DAC.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EqState {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub presets: Vec<String>,
    pub bands: Vec<EqBand>,
    pub writable: bool,
}

/// Unified snapshot of a connected audio device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceState {
    pub protocol: ProtocolId,
    pub vendor: String,
    pub product: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    pub form_factor: FormFactor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub battery: Option<u8>,
    pub battery_parts: Vec<BatteryPart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wear: Option<WearState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_mode_id: Option<u8>,
    /// True when settings were tweaked outside any named mode slot (e.g. Bose 0xff).
    pub mode_custom: bool,
    pub modes: Vec<ListeningModeItem>,
    /// Raw ANC level if the device has stepped ANC (0 = max ANC, `cnc_max` = most ambient).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cnc: Option<u8>,
    pub cnc_max: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anc_on: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_cnc: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spatial: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_block: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidetone: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multipoint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_pause: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eq: Option<EqState>,
    pub settings: Vec<Setting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_codec: Option<String>,
    pub ready: bool,
}

impl Default for DeviceState {
    fn default() -> Self {
        Self {
            protocol: ProtocolId::GenericAudio,
            vendor: String::new(),
            product: String::new(),
            model_id: None,
            firmware: None,
            form_factor: FormFactor::Unknown,
            battery: None,
            battery_parts: Vec::new(),
            wear: None,
            active_mode_id: None,
            mode_custom: false,
            modes: Vec::new(),
            cnc: None,
            cnc_max: 0,
            anc_on: None,
            auto_cnc: None,
            spatial: None,
            wind_block: None,
            sidetone: None,
            multipoint: None,
            auto_pause: None,
            eq: None,
            settings: Vec::new(),
            active_codec: None,
            ready: false,
        }
    }
}

impl DeviceState {
    pub fn active_mode_name(&self) -> Option<&str> {
        let id = self.active_mode_id?;
        self.modes
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.name.as_str())
    }

    /// Noise cancelling as user-facing strength: 0 = ambient/off, `cnc_max` = max ANC.
    pub fn anc_strength(&self) -> Option<u8> {
        self.cnc.map(|c| self.cnc_max.saturating_sub(c))
    }

    pub fn setting(&self, key: &str) -> Option<&Setting> {
        self.settings.iter().find(|s| s.key == key)
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(m) = self.active_mode_name() {
            parts.push(capitalize(m));
        } else if self.mode_custom {
            parts.push("Custom".to_string());
        }
        if let Some(s) = self.anc_strength() {
            if self.cnc_max > 0 {
                parts.push(format!("ANC {s}/{}", self.cnc_max));
            }
        }
        if let Some(codec) = &self.active_codec {
            if parts.is_empty() {
                parts.push(codec.clone());
            }
        }
        parts.join(" · ")
    }
}

/// High-level commands accepted by every [`crate::protocol::ProtocolSession`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DeviceCommand {
    SetMode {
        id: u8,
    },
    /// Raw CNC value (0 = max ANC).
    SetCnc {
        raw_level: u8,
    },
    SetAnc {
        enabled: bool,
    },
    SetSpatial {
        level: u8,
    },
    SetWindBlock {
        enabled: bool,
    },
    SetSidetone {
        level: u8,
    },
    SetMultipoint {
        enabled: bool,
    },
    SetAutoPause {
        enabled: bool,
    },
    /// Set one EQ band by its band id (e.g. "bass", "0", "1000").
    SetEqBand {
        band_id: String,
        value_db: f32,
    },
    /// Set all EQ bands at once in band order.
    SetEqAll {
        values_db: Vec<f32>,
    },
    /// Set any self-describing setting by key.
    SetSetting {
        key: String,
        value: String,
    },
}

/// Output from feeding received bytes into a sans-IO session.
#[derive(Debug, Clone, PartialEq)]
pub struct FeedOutcome {
    pub state_changed: bool,
    pub outgoing: Vec<OutgoingPacket>,
    pub decoded_frames: Vec<String>,
    pub error: Option<String>,
}

pub fn onoff(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

pub fn parse_bool(s: &str) -> anyhow::Result<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        _ => anyhow::bail!("expected on or off, got '{s}'"),
    }
}

pub fn hex_bytes(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}
