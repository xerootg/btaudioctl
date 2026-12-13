//! Microsoft Surface Headphones (Gen 1 & Gen 2) sans-IO adapter.
//!
//! Surface Headphones expose a vendor control service over RFCOMM/GATT with
//! 13-step ANC dial (plus Ambient amplification), 5-band EQ, voice prompts,
//! sidetone, and on-head auto-pause.

use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    hex_bytes, parse_bool, ChannelSpec, DeviceCommand, DeviceDescriptor, DeviceState, EqBand,
    EqState, FeedOutcome, FormFactor, ListeningModeItem, ModeIconKind, OutgoingPacket, ProtocolId,
    ProtocolMatch, Setting, SettingKind, SettingValue,
};
use anyhow::{bail, Context, Result};

pub const MICROSOFT_VENDOR_ID: u16 = 0x0006;
pub const SURFACE_AUDIO_UUID: &str = "d4c91000-8e8b-4a30-8f00-1e4a6f470000";
pub const SPP_UUID: &str = "00001101-0000-1000-8000-00805f9b34fb";

const SURFACE_EQ_FREQS: [(u32, &str); 5] = [
    (60, "60"),
    (250, "250"),
    (1000, "1k"),
    (4000, "4k"),
    (14000, "14k"),
];

pub fn detect(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let lower = desc.name.to_ascii_lowercase();
    let has_uuid = desc
        .service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(SURFACE_AUDIO_UUID));
    let is_ms_surface = (desc.vendor_id == Some(MICROSOFT_VENDOR_ID) && lower.contains("surface"))
        || lower.contains("surface headphones");
    if !has_uuid && !is_ms_surface {
        return None;
    }
    let uuid = if has_uuid {
        SURFACE_AUDIO_UUID
    } else {
        SPP_UUID
    };
    Some(ProtocolMatch {
        protocol: ProtocolId::MicrosoftSurface,
        channel: ChannelSpec::Rfcomm {
            uuid: uuid.to_string(),
            channels: vec![1, 2, 4],
        },
        verified: false,
        product_hint: Some(if desc.name.is_empty() {
            "Surface Headphones".into()
        } else {
            desc.name.clone()
        }),
        note: Some(
            "Surface Headphones framing is ready for hardware capture; unsupported opcodes are logged cleanly."
                .into(),
        ),
    })
}

pub fn protocol_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::MicrosoftSurface,
        transport_summary: format!(
            "Bluetooth Classic RFCOMM (`{SURFACE_AUDIO_UUID}` / SPP fallback)"
        ),
        detection_summary: format!(
            "Microsoft VID `0x{MICROSOFT_VENDOR_ID:04x}` + Surface Headphones name or service UUID"
        ),
        verified_models: vec![],
        capabilities: vec![
            "13-step noise cancelling dial (0..13) and listening mode presets (Ambient / Off / ANC)".into(),
            "5-band equalizer (60 Hz, 250 Hz, 1 kHz, 4 kHz, 14 kHz)".into(),
            "Voice prompts toggle, on-head auto-pause, and raw frame capture".into(),
        ],
        notes: vec![],
    }
}

/// Compact length-prefixed framing `[0xAA, op, len, payload...]` for Surface control messages.
fn surface_packet(op: u8, payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(3 + payload.len());
    pkt.push(0xaa);
    pkt.push(op);
    pkt.push(payload.len() as u8);
    pkt.extend_from_slice(payload);
    pkt
}

pub struct SurfaceHeadphonesSession {
    name: String,
    active_codec: Option<String>,
    battery: Option<u8>,
    anc_level: u8,
    voice_prompts: bool,
    auto_pause: bool,
    eq_bands: [f32; 5],
    dump: Vec<String>,
    ready: bool,
}

impl SurfaceHeadphonesSession {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        Self {
            name: desc.name.clone(),
            active_codec: desc.active_codec.clone(),
            battery: desc.standard_battery,
            anc_level: 13,
            voice_prompts: true,
            auto_pause: true,
            eq_bands: [0.0; 5],
            dump: Vec::new(),
            ready: false,
        }
    }
}

impl ProtocolSession for SurfaceHeadphonesSession {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::MicrosoftSurface
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        vec![
            OutgoingPacket::rfcomm(surface_packet(0x01, &[]), false),
            OutgoingPacket::rfcomm(surface_packet(0x02, &[]), false),
        ]
    }

    fn feed_bytes(&mut self, bytes: &[u8]) -> FeedOutcome {
        if bytes.is_empty() {
            return FeedOutcome {
                state_changed: false,
                outgoing: Vec::new(),
                decoded_frames: Vec::new(),
                error: None,
            };
        }
        let line = format!("surface raw ({} B): {}", bytes.len(), hex_bytes(bytes));
        if self.dump.len() >= 256 {
            self.dump.remove(0);
        }
        self.dump.push(line.clone());
        self.ready = true;
        FeedOutcome {
            state_changed: true,
            outgoing: Vec::new(),
            decoded_frames: vec![line],
            error: None,
        }
    }

    fn state(&self) -> DeviceState {
        let mode_id = match self.anc_level {
            0 => 0,
            1..=3 => 1,
            _ => 2,
        };
        let modes = vec![
            ListeningModeItem {
                id: 0,
                name: "ambient".into(),
                preset: true,
                icon_kind: ModeIconKind::Transparency,
                vendor_icon: 0,
                overrides: None,
            },
            ListeningModeItem {
                id: 1,
                name: "off".into(),
                preset: true,
                icon_kind: ModeIconKind::Off,
                vendor_icon: 1,
                overrides: None,
            },
            ListeningModeItem {
                id: 2,
                name: "noise cancellation".into(),
                preset: true,
                icon_kind: ModeIconKind::NoiseCancelling,
                vendor_icon: 2,
                overrides: None,
            },
        ];
        let settings = vec![
            Setting {
                key: "anc-level".into(),
                label: "Noise cancellation dial".into(),
                description: Some(
                    "13-step Surface noise cancellation level from ambient to maximum.".into(),
                ),
                group: "Noise control".into(),
                kind: SettingKind::Range {
                    min: 0,
                    max: 13,
                    step: 1,
                    unit: None,
                    min_label: Some("ambient".into()),
                    max_label: Some("max".into()),
                },
                value: SettingValue::Int(i64::from(self.anc_level)),
                writable: true,
                blocked_reason: None,
                echoed: false,
                needs_worn: false,
            },
            Setting {
                key: "voice-prompts".into(),
                label: "Voice prompts".into(),
                description: Some(
                    "Speak battery level and connection status announcements.".into(),
                ),
                group: "Controls".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(self.voice_prompts),
                writable: true,
                blocked_reason: None,
                echoed: false,
                needs_worn: false,
            },
            Setting {
                key: "auto-pause".into(),
                label: "On-head auto-pause".into(),
                description: Some("Pause playback when taking the headphones off.".into()),
                group: "Controls".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(self.auto_pause),
                writable: true,
                blocked_reason: None,
                echoed: false,
                needs_worn: false,
            },
        ];
        let bands = SURFACE_EQ_FREQS
            .iter()
            .enumerate()
            .map(|(i, &(freq, label))| EqBand {
                id: i.to_string(),
                label: label.to_string(),
                freq_hz: Some(freq),
                min_db: -6.0,
                max_db: 6.0,
                step_db: 1.0,
                value_db: self.eq_bands[i],
            })
            .collect();

        DeviceState {
            protocol: ProtocolId::MicrosoftSurface,
            vendor: "Microsoft".into(),
            product: if self.name.is_empty() {
                "Surface Headphones".into()
            } else {
                self.name.clone()
            },
            model_id: None,
            firmware: None,
            form_factor: FormFactor::Headphones,
            battery: self.battery,
            battery_parts: Vec::new(),
            wear: None,
            active_mode_id: Some(mode_id),
            mode_custom: false,
            modes,
            cnc: Some(13u8.saturating_sub(self.anc_level)),
            cnc_max: 13,
            anc_on: Some(self.anc_level >= 4),
            auto_cnc: None,
            spatial: None,
            wind_block: None,
            sidetone: None,
            multipoint: None,
            auto_pause: Some(self.auto_pause),
            eq: Some(EqState {
                enabled: true,
                preset: None,
                presets: vec![
                    "Flat".into(),
                    "Classical".into(),
                    "Jazz".into(),
                    "Pop".into(),
                    "Rock".into(),
                ],
                bands,
                writable: true,
            }),
            settings,
            active_codec: self.active_codec.clone(),
            ready: self.ready,
        }
    }

    fn build_command(&mut self, cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>> {
        match cmd {
            DeviceCommand::SetMode { id } => {
                self.anc_level = match id {
                    0 => 0,
                    1 => 2,
                    _ => 13,
                };
                Ok(vec![OutgoingPacket::rfcomm(
                    surface_packet(0x10, &[self.anc_level]),
                    false,
                )])
            }
            DeviceCommand::SetCnc { raw_level } => {
                if *raw_level > 13 {
                    bail!("Surface ANC level must be 0..=13");
                }
                self.anc_level = 13u8.saturating_sub(*raw_level);
                Ok(vec![OutgoingPacket::rfcomm(
                    surface_packet(0x10, &[self.anc_level]),
                    false,
                )])
            }
            DeviceCommand::SetAnc { enabled } => {
                self.anc_level = if *enabled { 13 } else { 2 };
                Ok(vec![OutgoingPacket::rfcomm(
                    surface_packet(0x10, &[self.anc_level]),
                    false,
                )])
            }
            DeviceCommand::SetAutoPause { enabled } => {
                self.auto_pause = *enabled;
                Ok(vec![OutgoingPacket::rfcomm(
                    surface_packet(0x12, &[u8::from(*enabled)]),
                    false,
                )])
            }
            DeviceCommand::SetEqBand { band_id, value_db } => {
                if !value_db.is_finite() {
                    bail!("EQ value must be finite");
                }
                let idx: usize = band_id.parse().context("EQ band must be 0..=4")?;
                if idx >= 5 {
                    bail!("Surface EQ band {idx} out of range 0..=4");
                }
                let clamped = value_db.clamp(-6.0, 6.0).round();
                self.eq_bands[idx] = clamped;
                Ok(vec![OutgoingPacket::rfcomm(
                    surface_packet(0x14, &[idx as u8, (clamped as i8) as u8]),
                    false,
                )])
            }
            DeviceCommand::SetEqAll { values_db } => {
                if values_db.len() != 5 {
                    bail!("Surface Headphones EQ expects 5 bands");
                }
                if values_db.iter().any(|v| !v.is_finite()) {
                    bail!("EQ values must be finite");
                }
                let mut payload = Vec::with_capacity(5);
                for (i, &v) in values_db.iter().enumerate() {
                    let clamped = v.clamp(-6.0, 6.0).round();
                    self.eq_bands[i] = clamped;
                    payload.push((clamped as i8) as u8);
                }
                Ok(vec![OutgoingPacket::rfcomm(
                    surface_packet(0x15, &payload),
                    false,
                )])
            }
            DeviceCommand::SetSetting { key, value } => match key.as_str() {
                "anc-level" => {
                    let level: u8 = value.trim().parse().context("anc-level takes 0..=13")?;
                    if level > 13 {
                        bail!("anc-level takes 0..=13");
                    }
                    self.anc_level = level;
                    Ok(vec![OutgoingPacket::rfcomm(
                        surface_packet(0x10, &[level]),
                        false,
                    )])
                }
                "voice-prompts" => {
                    let on = parse_bool(value)?;
                    self.voice_prompts = on;
                    Ok(vec![OutgoingPacket::rfcomm(
                        surface_packet(0x11, &[u8::from(on)]),
                        false,
                    )])
                }
                "auto-pause" => self.build_command(&DeviceCommand::SetAutoPause {
                    enabled: parse_bool(value)?,
                }),
                _ => bail!("Surface Headphones have no writable setting '{key}'"),
            },
            other => bail!("Surface Headphones do not support {:?}", other),
        }
    }

    fn dump_lines(&self) -> Vec<String> {
        self.dump.clone()
    }
}
