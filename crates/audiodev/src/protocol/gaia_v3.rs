//! Qualcomm / CSR GAIA (v1/v2 and v3) sans-IO adapter.
//!
//! Covers:
//! - **GAIA v1/v2** (`0xFF 0x01`, CSR vendor `0x000A`, RFCOMM UUID
//!   `00001107-d102-11e1-9b23-00025b00a5a5`): Microsoft Surface Headphones, CSR86xx/QCC30xx
//!   headsets — API version, firmware, battery, EQ presets (0..6), 5-band custom EQ (1/60 dB),
//!   Bass Boost, 3D Enhancement, Voice Prompts, active codec.
//! - **GAIA v3** (`0xFF 0x03`, Qualcomm `0x001D` and Sennheiser `0x0495`, RFCOMM UUIDs
//!   `a2129ff3-081b-4c45-8afe-469d9c4842ec`, `a2129ff3-081b-4c45-8afe-469d9c4842eb`,
//!   `00001107-d102-11e1-9b23-00025b00a5a5`): Sennheiser MOMENTUM 4 / Accentum / MTW3/4 and
//!   modern QCC-series headsets.

use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    hex_bytes, parse_bool, ChannelSpec, ChoiceOption, DeviceCommand, DeviceDescriptor, DeviceState,
    EqBand, EqState, FeedOutcome, FormFactor, ListeningModeItem, ModeIconKind, OutgoingPacket,
    ProtocolId, ProtocolMatch, Setting, SettingKind, SettingValue,
};
use anyhow::{bail, Context, Result};
use std::collections::VecDeque;

pub const CSR_VENDOR_ID: u16 = 0x000a;
pub const QUALCOMM_VENDOR_ID: u16 = 0x001d;
pub const SENNHEISER_BT_VENDOR_ID: u16 = 0x0495;

pub const GAIA_SPP_UUID: &str = "00001107-d102-11e1-9b23-00025b00a5a5";
pub const SENNHEISER_GAIA3_SPP_UUID: &str = "a2129ff3-081b-4c45-8afe-469d9c4842ec";
pub const SENNHEISER_GAIA_LEGACY_SPP_UUID: &str = "a2129ff3-081b-4c45-8afe-469d9c4842eb";
pub const SENNHEISER_UUID: &str = "63331358-23c1-11e5-b696-feff819cdc9f";
pub const CHANNELS: [u8; 3] = [1, 2, 6];

pub const SOF: u8 = 0xff;
pub const VERSION_V1: u8 = 0x01;
pub const VERSION_V3: u8 = 0x03;
pub const VERSION_V4: u8 = 0x04;

pub const PDU_COMMAND: u8 = 0;
pub const PDU_NOTIFICATION: u8 = 1;
pub const PDU_RESPONSE: u8 = 2;
pub const PDU_ERROR: u8 = 3;

/// GAIA v1/v2 command IDs (vendor `0x000A`, big-endian 16-bit; bit 15 = ACK).
pub mod v1_cmd {
    pub const ACK_MASK: u16 = 0x8000;
    pub const CMD_MASK: u16 = 0x7fff;

    pub const SET_VOICE_PROMPT_CONTROL: u16 = 0x020a; // 522
    pub const GET_VOICE_PROMPT_CONTROL: u16 = 0x028a; // 650

    pub const SET_EQ_CONTROL: u16 = 0x0214; // 532
    pub const GET_EQ_CONTROL: u16 = 0x0294; // 660

    pub const SET_BASS_BOOST_CONTROL: u16 = 0x0215; // 533
    pub const GET_BASS_BOOST_CONTROL: u16 = 0x0295; // 661

    pub const SET_3D_ENHANCEMENT_CONTROL: u16 = 0x0216; // 534
    pub const GET_3D_ENHANCEMENT_CONTROL: u16 = 0x0296; // 662

    pub const SET_EQ_PARAMETER: u16 = 0x021a; // 538
    pub const GET_EQ_PARAMETER: u16 = 0x029a; // 666

    pub const SET_USER_EQ_CONTROL: u16 = 0x0220; // 544
    pub const GET_USER_EQ_CONTROL: u16 = 0x02a0; // 672

    pub const GET_CODEC: u16 = 0x02c0; // 704

    pub const GET_API_VERSION: u16 = 0x0300; // 768
    pub const GET_CURRENT_BATTERY_LEVEL: u16 = 0x0302; // 770
    pub const GET_APPLICATION_VERSION: u16 = 0x0304; // 772
}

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
    let pick_uuid = [
        SENNHEISER_GAIA3_SPP_UUID,
        SENNHEISER_GAIA_LEGACY_SPP_UUID,
        GAIA_SPP_UUID,
        SENNHEISER_UUID,
    ]
    .into_iter()
    .find(|candidate| {
        desc.service_uuids
            .iter()
            .any(|u| u.eq_ignore_ascii_case(candidate))
    });
    let is_sennheiser_vid = desc.vendor_id == Some(SENNHEISER_BT_VENDOR_ID);
    if pick_uuid.is_none() && !is_sennheiser_vid {
        return None;
    }
    let uuid = pick_uuid.unwrap_or(SENNHEISER_GAIA3_SPP_UUID);
    Some(ProtocolMatch {
        protocol: ProtocolId::QualcommGaia,
        channel: ChannelSpec::Rfcomm {
            uuid: uuid.to_string(),
            channels: CHANNELS.to_vec(),
        },
        verified: false,
        product_hint: (!desc.name.is_empty()).then(|| desc.name.clone()),
        note: Some(
            "Qualcomm GAIA (v1/v2 and v3); probes supported features dynamically on connect."
                .into(),
        ),
    })
}

pub fn protocol_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::QualcommGaia,
        transport_summary: format!(
            "Bluetooth Classic RFCOMM (GAIA `{GAIA_SPP_UUID}`, Sennheiser GAIA3 `{SENNHEISER_GAIA3_SPP_UUID}`)"
        ),
        detection_summary: format!(
            "GAIA SPP UUID, Sennheiser GAIA3/Legacy SPP UUIDs, or Sennheiser VID `0x{SENNHEISER_BT_VENDOR_ID:04x}`"
        ),
        verified_models: vec![],
        capabilities: vec![
            "Auto-detects GAIA v1/v2 (CSR vendor 0x000A) and GAIA v3 (Qualcomm 0x001D / Sennheiser 0x0495)".into(),
            "ANC state, mode selection, gain slider, and wind noise reduction (GAIA v3)".into(),
            "5-band custom equalizer (1/60 dB GAIA v1/v2 or 0.1 dB GAIA v3), EQ presets, Bass Boost, 3D Enhancement, Voice Prompts".into(),
            "Full raw GAIA frame dump for capturing vendor-specific extensions".into(),
        ],
        notes: vec![
            "Works across Qualcomm CSR/QCC headsets and Sennheiser MOMENTUM 4 / Accentum / MTW3/4.".into(),
        ],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GaiaFrame {
    pub version: u8,
    pub vendor_id: u16,
    pub command_id: u16,
    pub feature: u8,
    pub pdu_type: u8,
    pub specific_id: u8,
    pub payload: Vec<u8>,
}

/// Build a GAIA v1/v2 packet (`0xFF 0x01`, vendor `0x000A`, raw 16-bit `command_id`).
pub fn build_v1_packet(vendor_id: u16, command_id: u16, payload: &[u8]) -> Vec<u8> {
    let len = payload.len().min(254);
    let mut pkt = Vec::with_capacity(8 + len);
    pkt.push(SOF);
    pkt.push(VERSION_V1);
    pkt.push(0x00); // flags: no checksum
    pkt.push(len as u8);
    pkt.extend_from_slice(&vendor_id.to_be_bytes());
    pkt.extend_from_slice(&command_id.to_be_bytes());
    pkt.extend_from_slice(&payload[..len]);
    pkt
}

/// Build a GAIA v3 packet (`0xFF 0x03`, 7-bit feature | 2-bit PDU | 7-bit specific ID).
pub fn build_packet(vendor_id: u16, feature: u8, pdu_type: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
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
        let version = data[pos + 1];
        if !matches!(version, VERSION_V1 | VERSION_V3 | VERSION_V4) {
            pos += 1;
            continue;
        }
        let flags = data[pos + 2];
        if (flags & !0x03) != 0 {
            pos += 1;
            continue;
        }
        let has_checksum = (flags & 0x01) != 0;
        let len_ext = (flags & 0x02) != 0 && version >= VERSION_V3;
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
            version,
            vendor_id,
            command_id,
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
    if f.version == VERSION_V1 {
        let ack = if (f.command_id & v1_cmd::ACK_MASK) != 0 {
            "ACK"
        } else {
            "CMD"
        };
        return format!(
            "gaia v1 [vid=0x{:04x} {ack} cmd=0x{:04x}] {}",
            f.vendor_id,
            f.command_id & v1_cmd::CMD_MASK,
            if f.payload.is_empty() {
                "(empty)".into()
            } else {
                hex_bytes(&f.payload)
            }
        );
    }
    let pdu = match f.pdu_type {
        PDU_COMMAND => "CMD",
        PDU_NOTIFICATION => "NTF",
        PDU_RESPONSE => "RSP",
        PDU_ERROR => "ERR",
        _ => "?",
    };
    format!(
        "gaia v{} [vid=0x{:04x} feat=0x{:02x} {pdu} id=0x{:02x}] {}",
        f.version,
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

fn mv_to_battery_percent(raw: u16) -> u8 {
    if raw <= 100 {
        return raw as u8;
    }
    // Typical single-cell Li-ion discharge curve: 3300 mV (0%) .. 4200 mV (100%).
    let clamped = raw.clamp(3300, 4200);
    (((u32::from(clamped - 3300)) * 100) / 900) as u8
}

/// Sans-IO Qualcomm / CSR GAIA (v1/v2 & v3) session.
pub struct GaiaV3Session {
    protocol_override: ProtocolId,
    name: String,
    vendor_label: String,
    eq_freqs: [(u32, &'static str); 5],
    is_sennheiser_gaia3: bool,
    v1_active: bool,
    v3_active: bool,
    active_codec: Option<String>,
    firmware: Option<String>,
    serial: Option<String>,
    battery: Option<u8>,
    anc_enabled: Option<bool>,
    anc_mode: Option<u8>,
    anc_gain: Option<u8>,
    wind_reduction: Option<bool>,
    eq_preset: Option<u8>,
    user_eq_enabled: Option<bool>,
    bass_boost: Option<bool>,
    enhancement_3d: Option<bool>,
    voice_prompts: Option<bool>,
    eq_bands: Vec<f32>,
    eq_supported: bool,
    v1_probed: bool,
    v3_probed: bool,
    pending_tx: VecDeque<Vec<u8>>,
    rx_buf: Vec<u8>,
    dump: Vec<String>,
    ready: bool,
}

impl GaiaV3Session {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        let lower = desc.name.to_ascii_lowercase();
        let is_sennheiser = desc.vendor_id == Some(SENNHEISER_BT_VENDOR_ID)
            || lower.contains("sennheiser")
            || lower.contains("momentum")
            || lower.contains("accentum")
            || desc.service_uuids.iter().any(|u| {
                u.eq_ignore_ascii_case(SENNHEISER_GAIA3_SPP_UUID)
                    || u.eq_ignore_ascii_case(SENNHEISER_GAIA_LEGACY_SPP_UUID)
            });
        let vendor_label = if is_sennheiser {
            "Sennheiser".into()
        } else {
            "Qualcomm GAIA".into()
        };
        let is_sennheiser_gaia3 = desc
            .service_uuids
            .iter()
            .any(|u| u.eq_ignore_ascii_case(SENNHEISER_GAIA3_SPP_UUID));
        Self::with_profile(
            desc,
            ProtocolId::QualcommGaia,
            vendor_label,
            DEFAULT_EQ_FREQS,
            is_sennheiser_gaia3,
        )
    }

    pub(crate) fn with_profile(
        desc: &DeviceDescriptor,
        protocol_override: ProtocolId,
        vendor_label: String,
        eq_freqs: [(u32, &'static str); 5],
        is_sennheiser_gaia3: bool,
    ) -> Self {
        Self {
            protocol_override,
            name: desc.name.clone(),
            vendor_label,
            eq_freqs,
            is_sennheiser_gaia3,
            v1_active: false,
            v3_active: false,
            active_codec: desc.active_codec.clone(),
            firmware: None,
            serial: None,
            battery: desc.standard_battery,
            anc_enabled: None,
            anc_mode: None,
            anc_gain: None,
            wind_reduction: None,
            eq_preset: None,
            user_eq_enabled: None,
            bass_boost: None,
            enhancement_3d: None,
            voice_prompts: None,
            eq_bands: vec![0.0; eq_freqs.len()],
            eq_supported: false,
            v1_probed: false,
            v3_probed: false,
            pending_tx: VecDeque::new(),
            rx_buf: Vec::new(),
            dump: Vec::new(),
            ready: false,
        }
    }

    fn queue_v1_probes(&mut self) {
        if self.v1_probed {
            return;
        }
        self.v1_probed = true;
        for &cmd in &[
            v1_cmd::GET_APPLICATION_VERSION,
            v1_cmd::GET_CURRENT_BATTERY_LEVEL,
            v1_cmd::GET_EQ_CONTROL,
            v1_cmd::GET_USER_EQ_CONTROL,
            v1_cmd::GET_BASS_BOOST_CONTROL,
            v1_cmd::GET_3D_ENHANCEMENT_CONTROL,
            v1_cmd::GET_VOICE_PROMPT_CONTROL,
            v1_cmd::GET_CODEC,
        ] {
            self.pending_tx
                .push_back(build_v1_packet(CSR_VENDOR_ID, cmd, &[]));
        }
        for band in 1u8..=5 {
            self.pending_tx.push_back(build_v1_packet(
                CSR_VENDOR_ID,
                v1_cmd::GET_EQ_PARAMETER,
                &[1, (band << 4) | 2],
            ));
        }
    }

    fn queue_v3_probes(&mut self) {
        if self.v3_probed {
            return;
        }
        self.v3_probed = true;
        if self.is_sennheiser_gaia3 {
            // (0x0495, 9, 0x06) model id is already sent by initial_packets().
            self.pending_tx.push_back(build_packet(
                SENNHEISER_BT_VENDOR_ID,
                9,
                PDU_COMMAND,
                0x01,
                &[],
            ));
            self.pending_tx.push_back(build_packet(
                SENNHEISER_BT_VENDOR_ID,
                3,
                PDU_COMMAND,
                0x03,
                &[],
            ));
        }
        for (feat, cmd, payload) in [
            (feature::CORE, core_cmd::GET_APPLICATION_VERSION, &[][..]),
            (feature::CORE, core_cmd::GET_SUPPORTED_FEATURES, &[][..]),
            (feature::AUDIO_CURATION, anc_cmd::GET_STATE, &[][..]),
            (feature::AUDIO_CURATION, anc_cmd::GET_MODE, &[][..]),
            (feature::AUDIO_CURATION, anc_cmd::GET_GAIN, &[][..]),
            (
                feature::AUDIO_CURATION,
                anc_cmd::GET_WIND_REDUCTION,
                &[][..],
            ),
            (feature::MUSIC_PROCESSING, eq_cmd::GET_EQ_PRESET, &[][..]),
            (
                feature::MUSIC_PROCESSING,
                eq_cmd::GET_USER_EQ_BANDS,
                &[0u8, 5][..],
            ),
            (
                feature::CORE,
                core_cmd::REGISTER_NOTIFICATION,
                &[feature::AUDIO_CURATION][..],
            ),
        ] {
            self.pending_tx.push_back(build_packet(
                QUALCOMM_VENDOR_ID,
                feat,
                PDU_COMMAND,
                cmd,
                payload,
            ));
        }
    }

    fn absorb_v1(&mut self, f: &GaiaFrame) -> bool {
        if (f.command_id & v1_cmd::ACK_MASK) == 0 {
            return false;
        }
        // GAIA v1/v2 ACK payload starts with status byte (0x00 = SUCCESS).
        // Ignore error ACKs so an unsupported probe does not poison version detection.
        if f.payload.first().copied() != Some(0x00) {
            return false;
        }
        self.v1_active = true;
        self.ready = true;
        self.queue_v1_probes();
        let cmd = f.command_id & v1_cmd::CMD_MASK;
        let data = &f.payload[1..];
        match cmd {
            v1_cmd::GET_API_VERSION if data.len() >= 3 => true,
            v1_cmd::GET_APPLICATION_VERSION if !data.is_empty() => {
                let s = String::from_utf8_lossy(data)
                    .trim_matches('\0')
                    .trim()
                    .to_string();
                if !s.is_empty() {
                    self.firmware = Some(s);
                    return true;
                }
                false
            }
            v1_cmd::GET_CURRENT_BATTERY_LEVEL if data.len() >= 2 => {
                let raw = u16::from_be_bytes([data[0], data[1]]);
                self.battery = Some(mv_to_battery_percent(raw));
                true
            }
            v1_cmd::GET_EQ_CONTROL if !data.is_empty() => {
                self.eq_preset = Some(data[0]);
                self.eq_supported = true;
                true
            }
            v1_cmd::GET_USER_EQ_CONTROL if !data.is_empty() => {
                self.user_eq_enabled = Some(data[0] != 0);
                self.eq_supported = true;
                true
            }
            v1_cmd::GET_BASS_BOOST_CONTROL if !data.is_empty() => {
                self.bass_boost = Some(data[0] != 0);
                true
            }
            v1_cmd::GET_3D_ENHANCEMENT_CONTROL if !data.is_empty() => {
                self.enhancement_3d = Some(data[0] != 0);
                true
            }
            v1_cmd::GET_VOICE_PROMPT_CONTROL if !data.is_empty() => {
                self.voice_prompts = Some(data[0] != 0);
                true
            }
            v1_cmd::GET_EQ_PARAMETER if data.len() >= 4 => {
                // payload[1..]: [bank, (band<<4)|param, val_hi, val_lo]
                let id_byte = data[1];
                let band = usize::from((id_byte >> 4) & 0x0f);
                let param = id_byte & 0x0f;
                if band >= 1 && band <= self.eq_bands.len() && param == 2 {
                    let raw = i16::from_be_bytes([data[2], data[3]]);
                    let db = (f32::from(raw) / 60.0).clamp(-12.0, 12.0);
                    self.eq_bands[band - 1] = (db * 2.0).round() / 2.0;
                    self.eq_supported = true;
                    return true;
                }
                false
            }
            v1_cmd::GET_CODEC if !data.is_empty() => {
                let name = match data[0] {
                    0 => Some("SBC"),
                    1 => Some("AAC"),
                    2 => Some("aptX"),
                    3 => Some("aptX HD"),
                    _ => None,
                };
                if let Some(c) = name {
                    self.active_codec = Some(c.into());
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    fn absorb_v3(&mut self, f: &GaiaFrame) -> bool {
        if f.pdu_type == PDU_ERROR {
            return false;
        }
        self.v3_active = true;
        self.queue_v3_probes();
        // Sennheiser 0x0495 vendor responses (MOMENTUM 4 / Accentum / MTW3/4).
        if f.vendor_id == SENNHEISER_BT_VENDOR_ID {
            self.ready = true;
            match (f.feature, f.specific_id) {
                (3, 0x03) if !f.payload.is_empty() => {
                    self.battery = Some(f.payload[0].min(100));
                    return true;
                }
                (9, 0x01) if f.payload.len() >= 6 => {
                    let maj = u16::from_be_bytes([f.payload[0], f.payload[1]]);
                    let min = u16::from_be_bytes([f.payload[2], f.payload[3]]);
                    let pat = u16::from_be_bytes([f.payload[4], f.payload[5]]);
                    self.firmware = Some(format!("{maj}.{min}.{pat}"));
                    return true;
                }
                (9, 0x06) if !f.payload.is_empty() => {
                    let s = String::from_utf8_lossy(&f.payload)
                        .trim_matches('\0')
                        .trim()
                        .to_string();
                    if !s.is_empty() {
                        self.name = s;
                        return true;
                    }
                    return false;
                }
                _ => return false,
            }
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
                self.eq_supported = true;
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
                    self.eq_supported = true;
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

    fn absorb(&mut self, f: &GaiaFrame) -> bool {
        if f.version == VERSION_V1 {
            self.absorb_v1(f)
        } else {
            self.absorb_v3(f)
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
        self.protocol_override
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        self.pending_tx.clear();
        self.v1_probed = false;
        self.v3_probed = false;
        // Send only minimal version probes first; full feature queries drain 1-in-flight
        // once the headset answers with GAIA v1/v2 or GAIA v3.
        if self.is_sennheiser_gaia3 {
            vec![OutgoingPacket::simple(build_packet(
                SENNHEISER_BT_VENDOR_ID,
                9,
                PDU_COMMAND,
                0x06,
                &[],
            ))]
        } else {
            vec![
                OutgoingPacket::simple(build_v1_packet(
                    CSR_VENDOR_ID,
                    v1_cmd::GET_API_VERSION,
                    &[],
                )),
                OutgoingPacket::simple(build_packet(
                    QUALCOMM_VENDOR_ID,
                    feature::CORE,
                    PDU_COMMAND,
                    core_cmd::GET_API_VERSION,
                    &[],
                )),
            ]
        }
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
        let outgoing = if !frames.is_empty() {
            self.pending_tx
                .pop_front()
                .map(|b| vec![OutgoingPacket::simple(b)])
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        FeedOutcome {
            state_changed: changed,
            outgoing,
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
        if let Some(user_eq) = self.user_eq_enabled {
            settings.push(Setting {
                key: "user-eq".into(),
                label: "User equalizer".into(),
                description: Some("Enable custom equalizer bank on the headset.".into()),
                group: "Sound".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(user_eq),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(preset) = self.eq_preset {
            let options = if self.v1_active && !self.v3_active {
                vec![
                    ChoiceOption::new("0", "Off / Flat"),
                    ChoiceOption::new("1", "Custom"),
                    ChoiceOption::new("2", "Preset 2"),
                    ChoiceOption::new("3", "Preset 3"),
                    ChoiceOption::new("4", "Preset 4"),
                    ChoiceOption::new("5", "Preset 5"),
                    ChoiceOption::new("6", "Preset 6"),
                ]
            } else {
                vec![
                    ChoiceOption::new("0", "Off / Flat"),
                    ChoiceOption::new("1", "Rock"),
                    ChoiceOption::new("2", "Pop"),
                    ChoiceOption::new("3", "Classical"),
                    ChoiceOption::new("4", "Hip-Hop"),
                    ChoiceOption::new("63", "Custom"),
                ]
            };
            settings.push(Setting {
                key: "eq-preset".into(),
                label: "EQ preset".into(),
                description: Some("Select a built-in sound profile or user equalizer.".into()),
                group: "Sound".into(),
                kind: SettingKind::Choice { options },
                value: SettingValue::Text(preset.to_string()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(bb) = self.bass_boost {
            settings.push(Setting {
                key: "bass-boost".into(),
                label: "Bass boost".into(),
                description: None,
                group: "Sound".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(bb),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(enh) = self.enhancement_3d {
            settings.push(Setting {
                key: "3d-enhancement".into(),
                label: "3D audio enhancement".into(),
                description: None,
                group: "Sound".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(enh),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(vp) = self.voice_prompts {
            settings.push(Setting {
                key: "voice-prompts".into(),
                label: "Voice prompts".into(),
                description: Some("Spoken status prompts from the headphones.".into()),
                group: "Convenience".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(vp),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(codec) = &self.active_codec {
            settings.push(Setting {
                key: "active-codec".into(),
                label: "Active codec".into(),
                description: None,
                group: "Bluetooth".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(codec.clone()),
                writable: false,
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

        let show_eq = self.eq_supported || !self.ready;
        let eq = if show_eq {
            let bands: Vec<EqBand> = self
                .eq_bands
                .iter()
                .enumerate()
                .map(|(idx, &val)| {
                    let (freq, label) = self.eq_freqs.get(idx).copied().unwrap_or((0, "band"));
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
            Some(EqState {
                enabled: self.user_eq_enabled.unwrap_or(true),
                preset: self.eq_preset.map(|p| p.to_string()),
                presets: vec!["Flat".into(), "Custom".into()],
                bands,
                writable: true,
            })
        } else {
            None
        };

        DeviceState {
            protocol: self.protocol_override,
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
            eq,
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
                self.eq_supported = true;
                if self.v1_active && !self.v3_active {
                    let raw = (clamped * 60.0).round() as i16;
                    let be = raw.to_be_bytes();
                    let band_num = (idx as u8) + 1;
                    // [bank=1, (band<<4)|param_gain(2), val_hi, val_lo, recalc=1]
                    return Ok(vec![OutgoingPacket::rfcomm(
                        build_v1_packet(
                            CSR_VENDOR_ID,
                            v1_cmd::SET_EQ_PARAMETER,
                            &[1, (band_num << 4) | 2, be[0], be[1], 1],
                        ),
                        false,
                    )]);
                }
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
                        pkts.extend(self.build_command(&DeviceCommand::SetEqBand {
                            band_id: idx.to_string(),
                            value_db: v,
                        })?);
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
                    if self.v1_active && !self.v3_active {
                        return Ok(vec![OutgoingPacket::rfcomm(
                            build_v1_packet(CSR_VENDOR_ID, v1_cmd::SET_EQ_CONTROL, &[p]),
                            false,
                        )]);
                    }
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
                "user-eq" => {
                    let on = parse_bool(value)?;
                    self.user_eq_enabled = Some(on);
                    Ok(vec![OutgoingPacket::rfcomm(
                        build_v1_packet(
                            CSR_VENDOR_ID,
                            v1_cmd::SET_USER_EQ_CONTROL,
                            &[u8::from(on)],
                        ),
                        false,
                    )])
                }
                "bass-boost" => {
                    let on = parse_bool(value)?;
                    self.bass_boost = Some(on);
                    Ok(vec![OutgoingPacket::rfcomm(
                        build_v1_packet(
                            CSR_VENDOR_ID,
                            v1_cmd::SET_BASS_BOOST_CONTROL,
                            &[u8::from(on)],
                        ),
                        false,
                    )])
                }
                "3d-enhancement" => {
                    let on = parse_bool(value)?;
                    self.enhancement_3d = Some(on);
                    Ok(vec![OutgoingPacket::rfcomm(
                        build_v1_packet(
                            CSR_VENDOR_ID,
                            v1_cmd::SET_3D_ENHANCEMENT_CONTROL,
                            &[u8::from(on)],
                        ),
                        false,
                    )])
                }
                "voice-prompts" => {
                    let on = parse_bool(value)?;
                    self.voice_prompts = Some(on);
                    Ok(vec![OutgoingPacket::rfcomm(
                        build_v1_packet(
                            CSR_VENDOR_ID,
                            v1_cmd::SET_VOICE_PROMPT_CONTROL,
                            &[u8::from(on)],
                        ),
                        false,
                    )])
                }
                _ => bail!("GAIA has no writable setting '{key}'"),
            },
            other => bail!("GAIA does not support {:?}", other),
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
            service_uuids: vec![SENNHEISER_GAIA3_SPP_UUID.into()],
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

    #[test]
    fn gaia_v1_ack_parsing_and_eq_round_trip() {
        let mut s = GaiaV3Session::new(&DeviceDescriptor {
            name: "Surface Headphones".into(),
            service_uuids: vec![GAIA_SPP_UUID.into()],
            ..Default::default()
        });
        let bat = build_v1_packet(
            CSR_VENDOR_ID,
            v1_cmd::GET_CURRENT_BATTERY_LEVEL | v1_cmd::ACK_MASK,
            &[0x00, 0x0f, 0xd2], // 4050 mV -> ~83%
        );
        let eq_band1 = build_v1_packet(
            CSR_VENDOR_ID,
            v1_cmd::GET_EQ_PARAMETER | v1_cmd::ACK_MASK,
            &[0x00, 0x01, (1 << 4) | 2, 0x00, 0xb4], // +180 / 60 = +3.0 dB
        );
        let vp = build_v1_packet(
            CSR_VENDOR_ID,
            v1_cmd::GET_VOICE_PROMPT_CONTROL | v1_cmd::ACK_MASK,
            &[0x00, 0x01],
        );
        let mut wire = Vec::new();
        wire.extend_from_slice(&bat);
        wire.extend_from_slice(&eq_band1);
        wire.extend_from_slice(&vp);

        let res = s.feed_bytes(&wire);
        assert!(res.state_changed);
        let st = s.state();
        assert_eq!(st.battery, Some(83));
        assert_eq!(st.eq.as_ref().unwrap().bands[0].value_db, 3.0);
        assert!(st.settings.iter().any(|x| x.key == "voice-prompts"));

        let set_eq = s
            .build_command(&DeviceCommand::SetEqBand {
                band_id: "0".into(),
                value_db: -2.0,
            })
            .unwrap();
        assert_eq!(set_eq.len(), 1);
        assert_eq!(set_eq[0].bytes[1], VERSION_V1);
    }

    #[test]
    fn gaia_v3_error_does_not_poison_v1_session() {
        let mut s = GaiaV3Session::new(&DeviceDescriptor {
            name: "Surface Headphones".into(),
            service_uuids: vec![GAIA_SPP_UUID.into()],
            ..Default::default()
        });
        let init = s.initial_packets();
        assert_eq!(init.len(), 2);

        // A v3 PDU_ERROR reply must NOT set v3_active or suppress v1 mode.
        let v3_err = build_packet(
            QUALCOMM_VENDOR_ID,
            feature::CORE,
            PDU_ERROR,
            core_cmd::GET_API_VERSION,
            &[0x01],
        );
        let _ = s.feed_bytes(&v3_err);
        assert!(!s.v3_active);

        // Non-zero v1 ACK status (not supported) must not activate v1 either.
        let v1_err = build_v1_packet(
            CSR_VENDOR_ID,
            v1_cmd::GET_API_VERSION | v1_cmd::ACK_MASK,
            &[0x01],
        );
        let _ = s.feed_bytes(&v1_err);
        assert!(!s.v1_active);

        // Status 0x00 activates v1 and queues v1 probes.
        let v1_ok = build_v1_packet(
            CSR_VENDOR_ID,
            v1_cmd::GET_API_VERSION | v1_cmd::ACK_MASK,
            &[0x00, 0x02, 0x00, 0x00],
        );
        let out = s.feed_bytes(&v1_ok);
        assert!(s.v1_active);
        assert!(!s.v3_active);
        assert_eq!(out.outgoing.len(), 1);
        assert_eq!(out.outgoing[0].bytes[1], VERSION_V1);
    }
}
