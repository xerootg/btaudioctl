//! Qualcomm GAIA v3 sans-IO adapter (Sennheiser Momentum 4 / Accentum / MTW3/4
//! and standard Qualcomm QCC-series headsets & Bluetooth DACs).
//!
//! Framing (GAIA v3 over RFCOMM / GATT):
//! `[0xFF, 0x03, flags, payload_len, vendor_hi, vendor_lo, feature_id, pdu_cmd, payload..., (optional checksum)]`
//! where `pdu_type = (pdu_cmd >> 5) & 0x07` (0=Command, 1=Notification, 2=Response, 3=Error)
//! and `specific_id = pdu_cmd & 0x1F`.

use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    hex_bytes, parse_bool, ChannelSpec, ChoiceOption, DeviceCommand, DeviceDescriptor, DeviceState,
    EqBand, EqState, FeedOutcome, FormFactor, ListeningModeItem, ModeIconKind, OutgoingPacket,
    ProtocolId, ProtocolMatch, Setting, SettingKind, SettingValue,
};
use anyhow::{bail, Context, Result};

pub const QUALCOMM_VENDOR_ID: u16 = 0x001d;
pub const SENNHEISER_BT_VENDOR_ID: u16 = 0x0495;
pub const GAIA_SPP_UUID: &str = "00001107-d102-11e1-9b23-00025b00a5a5";
pub const SENNHEISER_UUID: &str = "63331358-23c1-11e5-b696-feff819cdc9f";
pub const CHANNELS: [u8; 3] = [1, 2, 6];

pub const SOF: u8 = 0xff;
pub const VERSION_V3: u8 = 0x03;

pub const PDU_COMMAND: u8 = 0;
pub const PDU_NOTIFICATION: u8 = 1;
pub const PDU_RESPONSE: u8 = 2;
pub const PDU_ERROR: u8 = 3;

pub mod feature {
    pub const CORE: u8 = 0x00;
    pub const EARBUD: u8 = 0x01;
    pub const ANC_LEGACY: u8 = 0x02;
    pub const AUDIO_CURATION: u8 = 0x03;
    pub const MUSIC_PROCESSING: u8 = 0x04;
    pub const BATTERY: u8 = 0x06;
}

pub mod core_cmd {
    pub const GET_API_VERSION: u8 = 0x00;
    pub const GET_SUPPORTED_FEATURES: u8 = 0x01;
    pub const GET_SERIAL_NUMBER: u8 = 0x03;
    pub const GET_APPLICATION_VERSION: u8 = 0x05;
    pub const REGISTER_NOTIFICATION: u8 = 0x07;
}

pub mod anc_cmd {
    pub const GET_STATE: u8 = 0x00;
    pub const SET_STATE: u8 = 0x01;
    pub const GET_MODE: u8 = 0x02;
    pub const SET_MODE: u8 = 0x03;
    pub const GET_GAIN: u8 = 0x04;
    pub const SET_GAIN: u8 = 0x05;
    pub const GET_WIND_REDUCTION: u8 = 0x0c;
    pub const SET_WIND_REDUCTION: u8 = 0x0d;
}

pub mod eq_cmd {
    pub const GET_EQ_STATE: u8 = 0x00;
    pub const GET_EQ_PRESET: u8 = 0x01;
    pub const SET_EQ_PRESET: u8 = 0x02;
    pub const GET_USER_EQ_BANDS: u8 = 0x04;
    pub const SET_USER_EQ_BAND: u8 = 0x05;
}

const DEFAULT_EQ_FREQS: [(u32, &str); 5] = [
    (63, "63"),
    (250, "250"),
    (1000, "1k"),
    (4000, "4k"),
    (8000, "8k"),
];

pub fn detect(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let has_gaia_uuid = desc
        .service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(GAIA_SPP_UUID) || u.eq_ignore_ascii_case(SENNHEISER_UUID));
    let is_sennheiser_vid = desc.vendor_id == Some(SENNHEISER_BT_VENDOR_ID);
    if !has_gaia_uuid && !is_sennheiser_vid {
        return None;
    }
    let uuid = if desc
        .service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(SENNHEISER_UUID))
    {
        SENNHEISER_UUID
    } else {
        GAIA_SPP_UUID
    };
    Some(ProtocolMatch {
        protocol: ProtocolId::QualcommGaia,
        channel: ChannelSpec::Rfcomm {
            uuid: uuid.to_string(),
            channels: CHANNELS.to_vec(),
        },
        verified: false,
        product_hint: (!desc.name.is_empty()).then(|| desc.name.clone()),
        note: Some(
            "Qualcomm GAIA v3 framing; probes supported features dynamically on connect.".into(),
        ),
    })
}

pub fn protocol_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::QualcommGaia,
        transport_summary: format!("Bluetooth Classic RFCOMM (GAIA UUID `{GAIA_SPP_UUID}`)"),
        detection_summary: format!(
            "GAIA SPP UUID, Sennheiser UUID (`{SENNHEISER_UUID}`), or Sennheiser VID `0x{SENNHEISER_BT_VENDOR_ID:04x}`"
        ),
        verified_models: vec![],
        capabilities: vec![
            "Dynamic GAIA v3 feature discovery (Core, Audio Curation / ANC, Music Processing EQ, Battery)".into(),
            "ANC state, mode selection, gain slider, and wind noise reduction".into(),
            "5-band user equalizer rendered on a horizontal plane".into(),
            "Full raw GAIA v3 frame dump for capturing vendor-specific extensions".into(),
        ],
        notes: vec![
            "Works across Qualcomm QCC-based Sennheiser (Momentum 4, Accentum, MTW3/4) and other GAIA v3 headphones.".into(),
        ],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GaiaFrame {
    pub vendor_id: u16,
    pub feature: u8,
    pub pdu_type: u8,
    pub specific_id: u8,
    pub payload: Vec<u8>,
}

pub fn build_packet(vendor_id: u16, feature: u8, pdu_type: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
    // Qualcomm GAIA v3 16-bit command_id: 7-bit feature | 2-bit PDU type | 7-bit specific ID.
    let command_id: u16 = (u16::from(feature & 0x7f) << 9)
        | (u16::from(pdu_type & 0x03) << 7)
        | u16::from(cmd & 0x7f);
    let len = payload.len().min(u8::MAX as usize);
    let mut pkt = Vec::with_capacity(8 + len);
    pkt.push(SOF);
    pkt.push(VERSION_V3);
    pkt.push(0x00); // flags: no checksum, 8-bit length
    pkt.push(len as u8);
    pkt.extend_from_slice(&vendor_id.to_be_bytes());
    pkt.extend_from_slice(&command_id.to_be_bytes());
    pkt.extend_from_slice(&payload[..len]);
    pkt
}

pub fn parse_frames_stream(data: &[u8]) -> (Vec<GaiaFrame>, usize) {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + 8 <= data.len() {
        if data[pos] != SOF {
            pos += 1;
            continue;
        }
        if data[pos + 1] != VERSION_V3 {
            pos += 1;
            continue;
        }
        let flags = data[pos + 2];
        if (flags & !0x03) != 0 {
            pos += 1;
            continue;
        }
        let has_checksum = (flags & 0x01) != 0;
        let len_ext = (flags & 0x02) != 0;
        let (header_len, payload_len) = if len_ext {
            if pos + 9 > data.len() {
                break;
            }
            (
                9usize,
                u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as usize,
            )
        } else {
            (8usize, data[pos + 3] as usize)
        };
        let total = header_len + payload_len + usize::from(has_checksum);
        if pos + total > data.len() {
            break;
        }
        if has_checksum {
            let xor = data[pos..pos + total - 1]
                .iter()
                .fold(0u8, |acc, &b| acc ^ b);
            if xor != data[pos + total - 1] {
                pos += 1;
                continue;
            }
        }
        let v_off = header_len - 4;
        let vendor_id = u16::from_be_bytes([data[pos + v_off], data[pos + v_off + 1]]);
        let command_id = u16::from_be_bytes([data[pos + v_off + 2], data[pos + v_off + 3]]);
        let feature = ((command_id >> 9) & 0x7f) as u8;
        let pdu_type = ((command_id >> 7) & 0x03) as u8;
        let specific_id = (command_id & 0x7f) as u8;
        let payload = data[pos + header_len..pos + header_len + payload_len].to_vec();
        out.push(GaiaFrame {
            vendor_id,
            feature,
            pdu_type,
            specific_id,
            payload,
        });
        pos += total;
    }
    (out, pos)
}

pub fn render_frame(f: &GaiaFrame) -> String {
    let pdu = match f.pdu_type {
        PDU_COMMAND => "CMD",
        PDU_NOTIFICATION => "NTF",
        PDU_RESPONSE => "RSP",
        PDU_ERROR => "ERR",
        _ => "?",
    };
    format!(
        "gaia v3 [vid=0x{:04x} feat=0x{:02x} {pdu} id=0x{:02x}] {}",
        f.vendor_id,
        f.feature,
        f.specific_id,
        if f.payload.is_empty() {
            "(empty)".into()
        } else {
            hex_bytes(&f.payload)
        }
    )
}

/// Sans-IO Qualcomm GAIA v3 session.
pub struct GaiaV3Session {
    name: String,
    vendor_label: String,
    active_codec: Option<String>,
    firmware: Option<String>,
    serial: Option<String>,
    battery: Option<u8>,
    anc_enabled: Option<bool>,
    anc_mode: Option<u8>,
    anc_gain: Option<u8>,
    wind_reduction: Option<bool>,
    eq_preset: Option<u8>,
    eq_bands: Vec<f32>,
    rx_buf: Vec<u8>,
    dump: Vec<String>,
    ready: bool,
}

impl GaiaV3Session {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        let vendor_label = if desc.vendor_id == Some(SENNHEISER_BT_VENDOR_ID)
            || desc.name.to_ascii_lowercase().contains("sennheiser")
            || desc.name.to_ascii_lowercase().contains("momentum")
            || desc.name.to_ascii_lowercase().contains("accentum")
        {
            "Sennheiser".into()
        } else {
            "Qualcomm GAIA".into()
        };
        Self {
            name: desc.name.clone(),
            vendor_label,
            active_codec: desc.active_codec.clone(),
            firmware: None,
            serial: None,
            battery: desc.standard_battery,
            anc_enabled: None,
            anc_mode: None,
            anc_gain: None,
            wind_reduction: None,
            eq_preset: None,
            eq_bands: vec![0.0; DEFAULT_EQ_FREQS.len()],
            rx_buf: Vec::new(),
            dump: Vec::new(),
            ready: false,
        }
    }

    fn absorb(&mut self, f: &GaiaFrame) -> bool {
        if f.pdu_type == PDU_ERROR {
            return false;
        }
        match (f.feature, f.specific_id) {
            (feature::CORE, core_cmd::GET_APPLICATION_VERSION) if !f.payload.is_empty() => {
                self.firmware = Some(
                    String::from_utf8_lossy(&f.payload)
                        .trim_matches('\0')
                        .into(),
                );
                self.ready = true;
                true
            }
            (feature::CORE, core_cmd::GET_SERIAL_NUMBER) if !f.payload.is_empty() => {
                self.serial = Some(
                    String::from_utf8_lossy(&f.payload)
                        .trim_matches('\0')
                        .into(),
                );
                self.ready = true;
                true
            }
            (feature::AUDIO_CURATION, anc_cmd::GET_STATE) if !f.payload.is_empty() => {
                self.anc_enabled = Some(f.payload[0] != 0);
                self.ready = true;
                true
            }
            (feature::AUDIO_CURATION, anc_cmd::GET_MODE) if !f.payload.is_empty() => {
                self.anc_mode = Some(f.payload[0]);
                self.ready = true;
                true
            }
            (feature::AUDIO_CURATION, anc_cmd::GET_GAIN) if !f.payload.is_empty() => {
                self.anc_gain = Some(f.payload[0]);
                self.ready = true;
                true
            }
            (feature::AUDIO_CURATION, anc_cmd::GET_WIND_REDUCTION) if !f.payload.is_empty() => {
                self.wind_reduction = Some(f.payload[0] != 0);
                self.ready = true;
                true
            }
            (feature::MUSIC_PROCESSING, eq_cmd::GET_EQ_PRESET) if !f.payload.is_empty() => {
                self.eq_preset = Some(f.payload[0]);
                self.ready = true;
                true
            }
            (feature::MUSIC_PROCESSING, eq_cmd::GET_USER_EQ_BANDS) if f.payload.len() >= 2 => {
                let count = (f.payload[0] as usize).min(10);
                let mut gains = Vec::with_capacity(count);
                for i in 0..count {
                    if let Some(&b) = f.payload.get(1 + i) {
                        gains.push(f32::from(b as i8) / 10.0);
                    }
                }
                if !gains.is_empty() {
                    self.eq_bands = gains;
                    self.ready = true;
                    return true;
                }
                false
            }
            (feature::BATTERY, 0x01) if f.payload.len() >= 2 => {
                self.battery = Some(f.payload[1].min(100));
                self.ready = true;
                true
            }
            _ => {
                self.ready = true;
                false
            }
        }
    }

    fn build_modes(&self) -> Vec<ListeningModeItem> {
        if self.anc_enabled.is_none() && self.anc_mode.is_none() {
            return Vec::new();
        }
        vec![
            ListeningModeItem {
                id: 0,
                name: "off".into(),
                preset: true,
                icon_kind: ModeIconKind::Off,
                vendor_icon: 0,
                overrides: None,
            },
            ListeningModeItem {
                id: 1,
                name: "noise cancellation".into(),
                preset: true,
                icon_kind: ModeIconKind::NoiseCancelling,
                vendor_icon: 1,
                overrides: None,
            },
            ListeningModeItem {
                id: 2,
                name: "transparency".into(),
                preset: true,
                icon_kind: ModeIconKind::Transparency,
                vendor_icon: 2,
                overrides: None,
            },
            ListeningModeItem {
                id: 3,
                name: "adaptive".into(),
                preset: true,
                icon_kind: ModeIconKind::Adaptive,
                vendor_icon: 3,
                overrides: None,
            },
        ]
    }
}

impl ProtocolSession for GaiaV3Session {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::QualcommGaia
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        vec![
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::CORE,
                    PDU_COMMAND,
                    core_cmd::GET_API_VERSION,
                    &[],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::CORE,
                    PDU_COMMAND,
                    core_cmd::GET_APPLICATION_VERSION,
                    &[],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::CORE,
                    PDU_COMMAND,
                    core_cmd::GET_SUPPORTED_FEATURES,
                    &[],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::AUDIO_CURATION,
                    PDU_COMMAND,
                    anc_cmd::GET_STATE,
                    &[],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::AUDIO_CURATION,
                    PDU_COMMAND,
                    anc_cmd::GET_MODE,
                    &[],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::AUDIO_CURATION,
                    PDU_COMMAND,
                    anc_cmd::GET_GAIN,
                    &[],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::AUDIO_CURATION,
                    PDU_COMMAND,
                    anc_cmd::GET_WIND_REDUCTION,
                    &[],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::MUSIC_PROCESSING,
                    PDU_COMMAND,
                    eq_cmd::GET_EQ_PRESET,
                    &[],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::MUSIC_PROCESSING,
                    PDU_COMMAND,
                    eq_cmd::GET_USER_EQ_BANDS,
                    &[0, 5],
                ),
                false,
            ),
            OutgoingPacket::rfcomm(
                build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::CORE,
                    PDU_COMMAND,
                    core_cmd::REGISTER_NOTIFICATION,
                    &[feature::AUDIO_CURATION],
                ),
                false,
            ),
        ]
    }

    fn feed_bytes(&mut self, bytes: &[u8]) -> FeedOutcome {
        self.rx_buf.extend_from_slice(bytes);
        let (frames, consumed) = parse_frames_stream(&self.rx_buf);
        if consumed > 0 {
            self.rx_buf.drain(..consumed);
        } else if self.rx_buf.len() > 4096 {
            self.rx_buf.clear();
        }
        let mut changed = false;
        let mut decoded = Vec::new();
        for f in &frames {
            let line = render_frame(f);
            if self.dump.len() >= 256 {
                self.dump.remove(0);
            }
            self.dump.push(line.clone());
            decoded.push(line);
            if self.absorb(f) {
                changed = true;
            }
        }
        FeedOutcome {
            state_changed: changed,
            outgoing: Vec::new(),
            decoded_frames: decoded,
            error: None,
        }
    }

    fn state(&self) -> DeviceState {
        let mut settings = Vec::new();
        if let Some(anc) = self.anc_enabled {
            settings.push(Setting {
                key: "anc".into(),
                label: "Noise cancellation".into(),
                description: Some("Enable or disable active noise cancellation.".into()),
                group: "Noise control".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(anc),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(gain) = self.anc_gain {
            settings.push(Setting {
                key: "anc-gain".into(),
                label: "Noise control level".into(),
                description: Some("Adjust ANC or transparency blend level.".into()),
                group: "Noise control".into(),
                kind: SettingKind::Range {
                    min: 0,
                    max: 255,
                    step: 15,
                    unit: None,
                    min_label: Some("low".into()),
                    max_label: Some("max".into()),
                },
                value: SettingValue::Int(i64::from(gain)),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(wind) = self.wind_reduction {
            settings.push(Setting {
                key: "wind-block".into(),
                label: "Wind noise reduction".into(),
                description: Some("Reduce wind rumble on the microphones.".into()),
                group: "Noise control".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(wind),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(preset) = self.eq_preset {
            settings.push(Setting {
                key: "eq-preset".into(),
                label: "EQ preset".into(),
                description: Some("Select a built-in sound profile or user equalizer.".into()),
                group: "Sound".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("0", "Off / Flat"),
                        ChoiceOption::new("1", "Rock"),
                        ChoiceOption::new("2", "Pop"),
                        ChoiceOption::new("3", "Classical"),
                        ChoiceOption::new("4", "Hip-Hop"),
                        ChoiceOption::new("63", "Custom"),
                    ],
                },
                value: SettingValue::Text(preset.to_string()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(serial) = &self.serial {
            settings.push(Setting {
                key: "serial".into(),
                label: "Serial number".into(),
                description: None,
                group: "Device".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(serial.clone()),
                writable: false,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        let bands: Vec<EqBand> = self
            .eq_bands
            .iter()
            .enumerate()
            .map(|(idx, &val)| {
                let (freq, label) = DEFAULT_EQ_FREQS.get(idx).copied().unwrap_or((0, "band"));
                EqBand {
                    id: idx.to_string(),
                    label: if freq > 0 {
                        label.to_string()
                    } else {
                        format!("b{}", idx + 1)
                    },
                    freq_hz: (freq > 0).then_some(freq),
                    min_db: -6.0,
                    max_db: 6.0,
                    step_db: 0.5,
                    value_db: val,
                }
            })
            .collect();

        DeviceState {
            protocol: ProtocolId::QualcommGaia,
            vendor: self.vendor_label.clone(),
            product: if self.name.is_empty() {
                format!("{} Headset", self.vendor_label)
            } else {
                self.name.clone()
            },
            model_id: None,
            firmware: self.firmware.clone(),
            form_factor: FormFactor::Headphones,
            battery: self.battery,
            battery_parts: Vec::new(),
            wear: None,
            active_mode_id: self.anc_mode,
            mode_custom: false,
            modes: self.build_modes(),
            cnc: None,
            cnc_max: 0,
            anc_on: self.anc_enabled,
            auto_cnc: None,
            spatial: None,
            wind_block: self.wind_reduction,
            sidetone: None,
            multipoint: None,
            auto_pause: None,
            eq: Some(EqState {
                enabled: true,
                preset: self.eq_preset.map(|p| p.to_string()),
                presets: vec!["Flat".into(), "Custom".into()],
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
                self.anc_mode = Some(*id);
                let enable = u8::from(*id != 0);
                self.anc_enabled = Some(*id != 0);
                Ok(vec![
                    OutgoingPacket::rfcomm(
                        build_packet(
                            QUALCOMM_VENDOR_ID,
                            feature::AUDIO_CURATION,
                            PDU_COMMAND,
                            anc_cmd::SET_STATE,
                            &[enable],
                        ),
                        false,
                    ),
                    OutgoingPacket::rfcomm(
                        build_packet(
                            QUALCOMM_VENDOR_ID,
                            feature::AUDIO_CURATION,
                            PDU_COMMAND,
                            anc_cmd::SET_MODE,
                            &[*id],
                        ),
                        false,
                    ),
                ])
            }
            DeviceCommand::SetAnc { enabled } => {
                self.anc_enabled = Some(*enabled);
                Ok(vec![OutgoingPacket::rfcomm(
                    build_packet(
                        QUALCOMM_VENDOR_ID,
                        feature::AUDIO_CURATION,
                        PDU_COMMAND,
                        anc_cmd::SET_STATE,
                        &[u8::from(*enabled)],
                    ),
                    false,
                )])
            }
            DeviceCommand::SetWindBlock { enabled } => {
                self.wind_reduction = Some(*enabled);
                Ok(vec![OutgoingPacket::rfcomm(
                    build_packet(
                        QUALCOMM_VENDOR_ID,
                        feature::AUDIO_CURATION,
                        PDU_COMMAND,
                        anc_cmd::SET_WIND_REDUCTION,
                        &[u8::from(*enabled)],
                    ),
                    false,
                )])
            }
            DeviceCommand::SetEqBand { band_id, value_db } => {
                if !value_db.is_finite() {
                    bail!("EQ value must be finite");
                }
                let idx: usize = band_id
                    .parse()
                    .with_context(|| format!("invalid GAIA EQ band '{band_id}'"))?;
                if idx >= self.eq_bands.len() {
                    bail!("EQ band {idx} out of range");
                }
                let clamped = value_db.clamp(-6.0, 6.0);
                self.eq_bands[idx] = clamped;
                let encoded = (clamped * 10.0).round() as i8;
                Ok(vec![OutgoingPacket::rfcomm(
                    build_packet(
                        QUALCOMM_VENDOR_ID,
                        feature::MUSIC_PROCESSING,
                        PDU_COMMAND,
                        eq_cmd::SET_USER_EQ_BAND,
                        &[idx as u8, encoded as u8],
                    ),
                    false,
                )])
            }
            DeviceCommand::SetEqAll { values_db } => {
                if values_db.iter().any(|v| !v.is_finite()) {
                    bail!("EQ values must be finite");
                }
                let mut pkts = Vec::new();
                for (idx, &v) in values_db.iter().enumerate() {
                    if idx < self.eq_bands.len() {
                        let clamped = v.clamp(-6.0, 6.0);
                        self.eq_bands[idx] = clamped;
                        let encoded = (clamped * 10.0).round() as i8;
                        pkts.push(OutgoingPacket::rfcomm(
                            build_packet(
                                QUALCOMM_VENDOR_ID,
                                feature::MUSIC_PROCESSING,
                                PDU_COMMAND,
                                eq_cmd::SET_USER_EQ_BAND,
                                &[idx as u8, encoded as u8],
                            ),
                            false,
                        ));
                    }
                }
                Ok(pkts)
            }
            DeviceCommand::SetSetting { key, value } => match key.as_str() {
                "anc" => self.build_command(&DeviceCommand::SetAnc {
                    enabled: parse_bool(value)?,
                }),
                "wind-block" | "wind" => self.build_command(&DeviceCommand::SetWindBlock {
                    enabled: parse_bool(value)?,
                }),
                "anc-gain" => {
                    let g: u8 = value.trim().parse().context("anc-gain takes 0..=255")?;
                    self.anc_gain = Some(g);
                    Ok(vec![OutgoingPacket::rfcomm(
                        build_packet(
                            QUALCOMM_VENDOR_ID,
                            feature::AUDIO_CURATION,
                            PDU_COMMAND,
                            anc_cmd::SET_GAIN,
                            &[g],
                        ),
                        false,
                    )])
                }
                "eq-preset" => {
                    let p: u8 = value
                        .trim()
                        .parse()
                        .context("eq-preset takes an integer id")?;
                    self.eq_preset = Some(p);
                    Ok(vec![OutgoingPacket::rfcomm(
                        build_packet(
                            QUALCOMM_VENDOR_ID,
                            feature::MUSIC_PROCESSING,
                            PDU_COMMAND,
                            eq_cmd::SET_EQ_PRESET,
                            &[p],
                        ),
                        false,
                    )])
                }
                _ => bail!("GAIA v3 has no writable setting '{key}'"),
            },
            other => bail!("GAIA v3 does not support {:?}", other),
        }
    }

    fn dump_lines(&self) -> Vec<String> {
        self.dump.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaia_v3_framing_and_eq_round_trip() {
        let pkt = build_packet(
            QUALCOMM_VENDOR_ID,
            feature::AUDIO_CURATION,
            PDU_RESPONSE,
            anc_cmd::GET_STATE,
            &[1],
        );
        let (frames, consumed) = parse_frames_stream(&pkt);
        assert_eq!(consumed, pkt.len());
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].feature, feature::AUDIO_CURATION);

        let desc = DeviceDescriptor {
            name: "MOMENTUM 4".into(),
            vendor_id: Some(SENNHEISER_BT_VENDOR_ID),
            service_uuids: vec![GAIA_SPP_UUID.into()],
            ..Default::default()
        };
        let mut s = GaiaV3Session::new(&desc);
        let res = s.feed_bytes(&pkt);
        assert!(res.state_changed);
        assert_eq!(s.state().anc_on, Some(true));
        assert_eq!(s.state().vendor, "Sennheiser");

        let eq_pkts = s
            .build_command(&DeviceCommand::SetEqBand {
                band_id: "2".into(),
                value_db: 2.5,
            })
            .unwrap();
        assert_eq!(eq_pkts.len(), 1);
        assert_eq!(s.state().eq.unwrap().bands[2].value_db, 2.5);
    }
}
