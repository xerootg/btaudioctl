//! UniFFI bindings exposing [`audiodev`] to Kotlin/Android (`gemstone`).

use audiodev::protocol::ProtocolSession;
use audiodev::schema::{
    BatteryPart, ChannelSpec, ChoiceOption, DeviceCommand, DeviceDescriptor, DeviceState, EqBand,
    EqState, FeedOutcome, FormFactor, ListeningModeItem, ModeIconKind, ModeOverrides,
    OutgoingPacket, Placement, ProtocolId, ProtocolMatch, Setting, SettingKind, SettingValue,
    TransportKind, WearState,
};
use std::sync::{Arc, Mutex};

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum AudioDevError {
    #[error("{detail}")]
    Command { detail: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiTransportKind {
    BluetoothClassic,
    BluetoothLe,
    UsbAudio,
}

impl From<FfiTransportKind> for TransportKind {
    fn from(v: FfiTransportKind) -> Self {
        match v {
            FfiTransportKind::BluetoothClassic => TransportKind::BluetoothClassic,
            FfiTransportKind::BluetoothLe => TransportKind::BluetoothLe,
            FfiTransportKind::UsbAudio => TransportKind::UsbAudio,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiProtocolId {
    BoseBmap,
    AppleAap,
    QualcommGaia,
    SennheiserNautilus,
    QudelixQx,
    FiioControl,
    MicrosoftSurface,
    GenericAudio,
}

impl From<ProtocolId> for FfiProtocolId {
    fn from(v: ProtocolId) -> Self {
        match v {
            ProtocolId::BoseBmap => FfiProtocolId::BoseBmap,
            ProtocolId::AppleAap => FfiProtocolId::AppleAap,
            ProtocolId::QualcommGaia => FfiProtocolId::QualcommGaia,
            ProtocolId::SennheiserNautilus => FfiProtocolId::SennheiserNautilus,
            ProtocolId::QudelixQx => FfiProtocolId::QudelixQx,
            ProtocolId::FiioControl => FfiProtocolId::FiioControl,
            ProtocolId::MicrosoftSurface => FfiProtocolId::MicrosoftSurface,
            ProtocolId::GenericAudio => FfiProtocolId::GenericAudio,
        }
    }
}

impl From<FfiProtocolId> for ProtocolId {
    fn from(v: FfiProtocolId) -> Self {
        match v {
            FfiProtocolId::BoseBmap => ProtocolId::BoseBmap,
            FfiProtocolId::AppleAap => ProtocolId::AppleAap,
            FfiProtocolId::QualcommGaia => ProtocolId::QualcommGaia,
            FfiProtocolId::SennheiserNautilus => ProtocolId::SennheiserNautilus,
            FfiProtocolId::QudelixQx => ProtocolId::QudelixQx,
            FfiProtocolId::FiioControl => ProtocolId::FiioControl,
            FfiProtocolId::MicrosoftSurface => ProtocolId::MicrosoftSurface,
            FfiProtocolId::GenericAudio => ProtocolId::GenericAudio,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiFormFactor {
    Earbuds,
    Headphones,
    BluetoothDac,
    UsbDac,
    Speaker,
    Unknown,
}

impl From<FormFactor> for FfiFormFactor {
    fn from(v: FormFactor) -> Self {
        match v {
            FormFactor::Earbuds => FfiFormFactor::Earbuds,
            FormFactor::Headphones => FfiFormFactor::Headphones,
            FormFactor::BluetoothDac => FfiFormFactor::BluetoothDac,
            FormFactor::UsbDac => FfiFormFactor::UsbDac,
            FormFactor::Speaker => FfiFormFactor::Speaker,
            FormFactor::Unknown => FfiFormFactor::Unknown,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiDeviceDescriptor {
    pub name: String,
    pub address: Option<String>,
    pub transports: Vec<FfiTransportKind>,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub service_uuids: Vec<String>,
    pub standard_battery: Option<u8>,
    pub active_codec: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub bit_depth: Option<u8>,
}

impl From<FfiDeviceDescriptor> for DeviceDescriptor {
    fn from(d: FfiDeviceDescriptor) -> Self {
        DeviceDescriptor {
            name: d.name,
            address: d.address,
            transports: d.transports.into_iter().map(Into::into).collect(),
            vendor_id: d.vendor_id,
            product_id: d.product_id,
            service_uuids: d.service_uuids,
            standard_battery: d.standard_battery,
            active_codec: d.active_codec,
            sample_rate_hz: d.sample_rate_hz,
            bit_depth: d.bit_depth,
        }
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiChannelSpec {
    Rfcomm {
        uuid: String,
        channels: Vec<u8>,
    },
    L2cap {
        psm: u16,
        seqpacket: bool,
    },
    Gatt {
        service_uuid: String,
        write_char_uuid: String,
        notify_char_uuid: String,
    },
    UsbHid {
        usage_page: u16,
        interface_index: Option<u8>,
        report_size: u16,
    },
    None,
}

impl From<ChannelSpec> for FfiChannelSpec {
    fn from(c: ChannelSpec) -> Self {
        match c {
            ChannelSpec::Rfcomm { uuid, channels } => FfiChannelSpec::Rfcomm { uuid, channels },
            ChannelSpec::L2cap { psm, seqpacket } => FfiChannelSpec::L2cap { psm, seqpacket },
            ChannelSpec::Gatt {
                service_uuid,
                write_char_uuid,
                notify_char_uuid,
            } => FfiChannelSpec::Gatt {
                service_uuid,
                write_char_uuid,
                notify_char_uuid,
            },
            ChannelSpec::UsbHid {
                usage_page,
                interface_index,
                report_size,
            } => FfiChannelSpec::UsbHid {
                usage_page,
                interface_index,
                report_size,
            },
            ChannelSpec::None => FfiChannelSpec::None,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiProtocolMatch {
    pub protocol: FfiProtocolId,
    pub channel: FfiChannelSpec,
    pub verified: bool,
    pub product_hint: Option<String>,
    pub note: Option<String>,
}

impl From<ProtocolMatch> for FfiProtocolMatch {
    fn from(m: ProtocolMatch) -> Self {
        Self {
            protocol: m.protocol.into(),
            channel: m.channel.into(),
            verified: m.verified,
            product_hint: m.product_hint,
            note: m.note,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiOutgoingPacket {
    pub bytes: Vec<u8>,
    pub expect_burst: bool,
    pub settle_ms: u32,
}

impl From<OutgoingPacket> for FfiOutgoingPacket {
    fn from(p: OutgoingPacket) -> Self {
        Self {
            bytes: p.bytes,
            expect_burst: p.expect_burst,
            settle_ms: p.settle_ms,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiChoiceOption {
    pub value: String,
    pub label: String,
}

impl From<ChoiceOption> for FfiChoiceOption {
    fn from(o: ChoiceOption) -> Self {
        Self {
            value: o.value,
            label: o.label,
        }
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiSettingKind {
    Toggle,
    Choice {
        options: Vec<FfiChoiceOption>,
    },
    Range {
        min: i64,
        max: i64,
        step: i64,
        unit: Option<String>,
        min_label: Option<String>,
        max_label: Option<String>,
    },
    Flags {
        options: Vec<FfiChoiceOption>,
        min_selected: u32,
    },
    Text {
        max_len: Option<u32>,
    },
    Info,
}

impl From<SettingKind> for FfiSettingKind {
    fn from(k: SettingKind) -> Self {
        match k {
            SettingKind::Toggle => FfiSettingKind::Toggle,
            SettingKind::Choice { options } => FfiSettingKind::Choice {
                options: options.into_iter().map(Into::into).collect(),
            },
            SettingKind::Range {
                min,
                max,
                step,
                unit,
                min_label,
                max_label,
            } => FfiSettingKind::Range {
                min,
                max,
                step,
                unit,
                min_label,
                max_label,
            },
            SettingKind::Flags {
                options,
                min_selected,
            } => FfiSettingKind::Flags {
                options: options.into_iter().map(Into::into).collect(),
                min_selected,
            },
            SettingKind::Text { max_len } => FfiSettingKind::Text { max_len },
            SettingKind::Info => FfiSettingKind::Info,
        }
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiSettingValue {
    Bool { value: bool },
    Int { value: i64 },
    Text { value: String },
    StringList { values: Vec<String> },
}

impl From<SettingValue> for FfiSettingValue {
    fn from(v: SettingValue) -> Self {
        match v {
            SettingValue::Bool(value) => FfiSettingValue::Bool { value },
            SettingValue::Int(value) => FfiSettingValue::Int { value },
            SettingValue::Text(value) => FfiSettingValue::Text { value },
            SettingValue::List(values) => FfiSettingValue::StringList { values },
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSetting {
    pub key: String,
    pub label: String,
    pub description: Option<String>,
    pub group: String,
    pub kind: FfiSettingKind,
    pub value: FfiSettingValue,
    pub display: String,
    pub writable: bool,
    pub blocked_reason: Option<String>,
    pub echoed: bool,
    pub needs_worn: bool,
}

impl From<Setting> for FfiSetting {
    fn from(s: Setting) -> Self {
        let display = s.display();
        Self {
            key: s.key,
            label: s.label,
            description: s.description,
            group: s.group,
            kind: s.kind.into(),
            value: s.value.into(),
            display,
            writable: s.writable,
            blocked_reason: s.blocked_reason,
            echoed: s.echoed,
            needs_worn: s.needs_worn,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiBatteryPart {
    pub name: String,
    pub level: u8,
    pub charging: bool,
}

impl From<BatteryPart> for FfiBatteryPart {
    fn from(p: BatteryPart) -> Self {
        Self {
            name: p.name,
            level: p.level,
            charging: p.charging,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiPlacement {
    Worn,
    Out,
    InCase,
    Absent,
}

impl From<Placement> for FfiPlacement {
    fn from(p: Placement) -> Self {
        match p {
            Placement::Worn => FfiPlacement::Worn,
            Placement::Out => FfiPlacement::Out,
            Placement::InCase => FfiPlacement::InCase,
            Placement::Absent => FfiPlacement::Absent,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiWearState {
    pub primary: FfiPlacement,
    pub secondary: Option<FfiPlacement>,
}

impl From<WearState> for FfiWearState {
    fn from(w: WearState) -> Self {
        Self {
            primary: w.primary.into(),
            secondary: w.secondary.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiModeIconKind {
    Off,
    NoiseCancelling,
    Transparency,
    Adaptive,
    Immersion,
    Custom,
}

impl From<ModeIconKind> for FfiModeIconKind {
    fn from(i: ModeIconKind) -> Self {
        match i {
            ModeIconKind::Off => FfiModeIconKind::Off,
            ModeIconKind::NoiseCancelling => FfiModeIconKind::NoiseCancelling,
            ModeIconKind::Transparency => FfiModeIconKind::Transparency,
            ModeIconKind::Adaptive => FfiModeIconKind::Adaptive,
            ModeIconKind::Immersion => FfiModeIconKind::Immersion,
            ModeIconKind::Custom => FfiModeIconKind::Custom,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiModeOverrides {
    pub cnc: u8,
    pub auto_cnc: bool,
    pub spatial: u8,
    pub wind_block: bool,
    pub anc_on: bool,
}

impl From<ModeOverrides> for FfiModeOverrides {
    fn from(o: ModeOverrides) -> Self {
        Self {
            cnc: o.cnc,
            auto_cnc: o.auto_cnc,
            spatial: o.spatial,
            wind_block: o.wind_block,
            anc_on: o.anc_on,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiListeningModeItem {
    pub id: u8,
    pub name: String,
    pub preset: bool,
    pub icon_kind: FfiModeIconKind,
    pub vendor_icon: u8,
    pub overrides: Option<FfiModeOverrides>,
}

impl From<ListeningModeItem> for FfiListeningModeItem {
    fn from(m: ListeningModeItem) -> Self {
        Self {
            id: m.id,
            name: m.name,
            preset: m.preset,
            icon_kind: m.icon_kind.into(),
            vendor_icon: m.vendor_icon,
            overrides: m.overrides.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiEqBand {
    pub id: String,
    pub label: String,
    pub freq_hz: Option<u32>,
    pub min_db: f32,
    pub max_db: f32,
    pub step_db: f32,
    pub value_db: f32,
}

impl From<EqBand> for FfiEqBand {
    fn from(b: EqBand) -> Self {
        Self {
            id: b.id,
            label: b.label,
            freq_hz: b.freq_hz,
            min_db: b.min_db,
            max_db: b.max_db,
            step_db: b.step_db,
            value_db: b.value_db,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiEqState {
    pub enabled: bool,
    pub preset: Option<String>,
    pub presets: Vec<String>,
    pub bands: Vec<FfiEqBand>,
    pub writable: bool,
}

impl From<EqState> for FfiEqState {
    fn from(e: EqState) -> Self {
        Self {
            enabled: e.enabled,
            preset: e.preset,
            presets: e.presets,
            bands: e.bands.into_iter().map(Into::into).collect(),
            writable: e.writable,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiDeviceState {
    pub protocol: FfiProtocolId,
    pub vendor: String,
    pub product: String,
    pub model_id: Option<String>,
    pub firmware: Option<String>,
    pub form_factor: FfiFormFactor,
    pub battery: Option<u8>,
    pub battery_parts: Vec<FfiBatteryPart>,
    pub wear: Option<FfiWearState>,
    pub active_mode_id: Option<u8>,
    pub mode_custom: bool,
    pub modes: Vec<FfiListeningModeItem>,
    pub anc_strength: Option<u8>,
    pub cnc_max: u8,
    pub anc_on: Option<bool>,
    pub eq: Option<FfiEqState>,
    pub settings: Vec<FfiSetting>,
    pub active_codec: Option<String>,
    pub summary: String,
    pub ready: bool,
}

impl From<DeviceState> for FfiDeviceState {
    fn from(s: DeviceState) -> Self {
        let anc_strength = s.anc_strength();
        let summary = s.summary();
        Self {
            protocol: s.protocol.into(),
            vendor: s.vendor,
            product: s.product,
            model_id: s.model_id,
            firmware: s.firmware,
            form_factor: s.form_factor.into(),
            battery: s.battery,
            battery_parts: s.battery_parts.into_iter().map(Into::into).collect(),
            wear: s.wear.map(Into::into),
            active_mode_id: s.active_mode_id,
            mode_custom: s.mode_custom,
            modes: s.modes.into_iter().map(Into::into).collect(),
            anc_strength,
            cnc_max: s.cnc_max,
            anc_on: s.anc_on,
            eq: s.eq.map(Into::into),
            settings: s.settings.into_iter().map(Into::into).collect(),
            active_codec: s.active_codec,
            summary,
            ready: s.ready,
        }
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiDeviceCommand {
    SetMode { id: u8 },
    SetCnc { raw_level: u8 },
    SetAnc { enabled: bool },
    SetSpatial { level: u8 },
    SetWindBlock { enabled: bool },
    SetSidetone { level: u8 },
    SetMultipoint { enabled: bool },
    SetAutoPause { enabled: bool },
    SetEqBand { band_id: String, value_db: f32 },
    SetEqAll { values_db: Vec<f32> },
    SetSetting { key: String, value: String },
}

impl From<FfiDeviceCommand> for DeviceCommand {
    fn from(c: FfiDeviceCommand) -> Self {
        match c {
            FfiDeviceCommand::SetMode { id } => DeviceCommand::SetMode { id },
            FfiDeviceCommand::SetCnc { raw_level } => DeviceCommand::SetCnc { raw_level },
            FfiDeviceCommand::SetAnc { enabled } => DeviceCommand::SetAnc { enabled },
            FfiDeviceCommand::SetSpatial { level } => DeviceCommand::SetSpatial { level },
            FfiDeviceCommand::SetWindBlock { enabled } => DeviceCommand::SetWindBlock { enabled },
            FfiDeviceCommand::SetSidetone { level } => DeviceCommand::SetSidetone { level },
            FfiDeviceCommand::SetMultipoint { enabled } => DeviceCommand::SetMultipoint { enabled },
            FfiDeviceCommand::SetAutoPause { enabled } => DeviceCommand::SetAutoPause { enabled },
            FfiDeviceCommand::SetEqBand { band_id, value_db } => {
                DeviceCommand::SetEqBand { band_id, value_db }
            }
            FfiDeviceCommand::SetEqAll { values_db } => DeviceCommand::SetEqAll { values_db },
            FfiDeviceCommand::SetSetting { key, value } => DeviceCommand::SetSetting { key, value },
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiFeedOutcome {
    pub state_changed: bool,
    pub outgoing: Vec<FfiOutgoingPacket>,
    pub decoded_frames: Vec<String>,
    pub error: Option<String>,
}

impl From<FeedOutcome> for FfiFeedOutcome {
    fn from(o: FeedOutcome) -> Self {
        Self {
            state_changed: o.state_changed,
            outgoing: o.outgoing.into_iter().map(Into::into).collect(),
            decoded_frames: o.decoded_frames,
            error: o.error,
        }
    }
}

#[uniffi::export]
pub fn detect_device(desc: FfiDeviceDescriptor) -> FfiProtocolMatch {
    audiodev::detect(&desc.into()).into()
}

#[uniffi::export]
pub fn detect_vendor_device(desc: FfiDeviceDescriptor) -> Option<FfiProtocolMatch> {
    audiodev::detect_vendor(&desc.into()).map(Into::into)
}

#[uniffi::export]
pub fn protocol_markdown(protocol: FfiProtocolId) -> String {
    audiodev::protocol_markdown(protocol.into())
}

#[uniffi::export]
pub fn all_protocols_markdown() -> String {
    audiodev::all_protocols_markdown()
}

#[derive(uniffi::Object)]
pub struct AudioDeviceSession {
    inner: Mutex<Box<dyn ProtocolSession>>,
}

#[uniffi::export]
impl AudioDeviceSession {
    #[uniffi::constructor]
    pub fn new(protocol: FfiProtocolId, desc: FfiDeviceDescriptor) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(audiodev::open_session(protocol.into(), &desc.into())),
        })
    }

    pub fn protocol(&self) -> FfiProtocolId {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .protocol()
            .into()
    }

    pub fn initial_packets(&self) -> Vec<FfiOutgoingPacket> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .initial_packets()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    pub fn refresh_packets(&self) -> Vec<FfiOutgoingPacket> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refresh_packets()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    pub fn feed_bytes(&self, bytes: Vec<u8>) -> FfiFeedOutcome {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .feed_bytes(&bytes)
            .into()
    }

    pub fn state(&self) -> FfiDeviceState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state()
            .into()
    }

    pub fn build_command(
        &self,
        cmd: FfiDeviceCommand,
    ) -> Result<Vec<FfiOutgoingPacket>, AudioDevError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .build_command(&cmd.into())
            .map(|pkts| pkts.into_iter().map(Into::into).collect())
            .map_err(|e| AudioDevError::Command {
                detail: e.to_string(),
            })
    }

    pub fn dump_lines(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dump_lines()
    }

    pub fn describe_markdown(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .describe_markdown()
    }
}
