//! Sennheiser Nautilus sans-IO adapter (MOMENTUM 3, PXC 550, MB 660, Adapt 660).
//!
//! Transport: Bluetooth Classic RFCOMM service UUID `1ddce62a-ecb1-4455-8153-0743c87aec9f`.
//!
//! Wire framing (two layers):
//! 1. **SPP delimiter framing**: frames are bracketed by `0x2A` (`'*'`); inside a frame,
//!    `0x2A` is escaped as `0x3F 0x2F` (`"?/"`) and `0x3F` (`'?'`) as `0x3F 0x3F` (`"??"`).
//! 2. **Nautilus datagram** (all little-endian):
//!    `[0xEB, 0xFE, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, body_len_le16, crc8_le16, body...]`
//!    where `body = [module_id_le16, (optional submodule_id_le16), command_id_le16, params...]`,
//!    `crc8` is CRC-8/SMBUS (poly `0x07`, init `0xFF`) over `body`, every 8-bit parameter occupies
//!    a 16-bit word `[val, 0x00]`, and every 32-bit parameter uses mid-little-endian word order
//!    (`[b2, b3, b0, b1]` of standard LE bytes).

use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    hex_bytes, parse_bool, BatteryPart, ChannelSpec, ChoiceOption, DeviceCommand, DeviceDescriptor,
    DeviceState, EqBand, EqState, FeedOutcome, FormFactor, ListeningModeItem, ModeIconKind,
    OutgoingPacket, Placement, ProtocolId, ProtocolMatch, Setting, SettingKind, SettingValue,
    WearState,
};
use anyhow::{bail, Context, Result};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PENDING_TX: usize = 32;

pub const NAUTILUS_SPP_UUID: &str = "1ddce62a-ecb1-4455-8153-0743c87aec9f";
pub const CHANNELS: [u8; 3] = [1, 2, 3];

const SPP_DELIM: u8 = 0x2a; // '*'
const SPP_ESC1: u8 = 0x3f; // '?'
const SPP_ESC2: u8 = 0x2f; // '/'

const NAUTILUS_SEND_HEADER: [u8; 8] = [0xeb, 0xfe, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00];

const EQ_MIN_DB: f32 = -6.0;
const EQ_MAX_DB: f32 = 6.0;
const EQ_LOWER_MID_HZ: f64 = 280.0;
const EQ_UPPER_MID_HZ: f64 = 1600.0;
const EQ_SAMPLE_RATE: f64 = 44100.0;

const KNOB_BIT_NEW_STORAGE: u16 = 16384;
const KNOB_BIT_OLD_CLASSIC: u16 = 65280;
const KNOB_BIT_CLASSIC_EQ: u16 = 8192;
const KNOB_BIT_BASS_BOOST: u16 = 4096;
const KNOB_BIT_M3_PEAK_FILTER: u16 = 2048;

pub mod mod_id {
    pub const SERVICE: u16 = 0x01;
    pub const TONE: u16 = 0x07;
    pub const INPUT: u16 = 0x08;
    pub const SOUND: u16 = 0x0a;
    pub const BATTERY: u16 = 0x12;
    pub const ANC: u16 = 0x17;
}

pub mod sub_id {
    pub const BATTERY_EVT: u16 = 0x0f;
    pub const PROXIMITY: u16 = 0xef;
}

pub mod cmd_id {
    // Module 0x01 (Service)
    pub const PRODUCT_ID: u16 = 0x02;
    pub const SYSTEM_RELEASE_VERSION: u16 = 0x16;

    // Module 0x07 (Tone / Voice Prompts)
    pub const SET_AUDIO_PROMPT_MODE: u16 = 0x01;
    pub const GET_AUDIO_PROMPT_MODE: u16 = 0x05;

    // Module 0x08, Sub 0xef (Proximity / Smart Pause)
    pub const PROXIMITY_MODE: u16 = 0x01;
    pub const PROXIMITY_STATE: u16 = 0x02;

    // Module 0x0a (Sound / EQ / Codec)
    pub const SET_CUSTOM_EQ: u16 = 0x0d;
    pub const SET_CUSTOM_EQ_KNOB: u16 = 0x0e;
    pub const GET_CUSTOM_EQ_KNOB: u16 = 0x0f;
    pub const GET_CURRENT_CODEC: u16 = 0x10;

    // Module 0x12 (Battery)
    pub const CHARGING_STATUS: u16 = 0x02;
    pub const BATTERY_PERCENT: u16 = 0x03;

    // Module 0x17 (ANC / Transparent Hearing)
    pub const SELECT_ACTIVE_MODE: u16 = 0x08;
    pub const GET_ACTIVE_MODE: u16 = 0x09;
    pub const SET_AMBIENT_AUDIO: u16 = 0x0a;
    pub const GET_AMBIENT_AUDIO: u16 = 0x0b;
    pub const EVT_MODE_CHANGED: u16 = 0x0e;
    pub const GET_CURRENT_CONTROL: u16 = 0x10;
    pub const TOGGLE_AMBIENT_MODE: u16 = 0x11;
}

/// Detect Sennheiser Nautilus headsets (MOMENTUM 3, PXC 550, MB 660, Adapt 660).
pub fn detect(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let has_uuid = desc
        .service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(NAUTILUS_SPP_UUID));
    let lower = desc.name.to_ascii_lowercase();
    let is_known_name = lower.contains("momentum 3")
        || lower.contains("pxc 550")
        || lower.contains("mb 660")
        || lower.contains("adapt 660");
    if !has_uuid && !is_known_name {
        return None;
    }
    Some(ProtocolMatch {
        protocol: ProtocolId::SennheiserNautilus,
        channel: ChannelSpec::Rfcomm {
            uuid: NAUTILUS_SPP_UUID.to_string(),
            channels: CHANNELS.to_vec(),
        },
        verified: lower.contains("momentum 3"),
        product_hint: Some(if desc.name.is_empty() {
            "Sennheiser MOMENTUM 3".into()
        } else {
            desc.name.clone()
        }),
        note: None,
    })
}

pub fn protocol_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::SennheiserNautilus,
        transport_summary: format!("Bluetooth Classic RFCOMM (Nautilus SPP `{NAUTILUS_SPP_UUID}`)"),
        detection_summary: format!(
            "Nautilus SPP UUID `{NAUTILUS_SPP_UUID}` or headset name (MOMENTUM 3, PXC 550, MB 660, Adapt 660)"
        ),
        verified_models: vec!["Sennheiser MOMENTUM 3 (firmware 4.0.8)".into()],
        capabilities: vec![
            "Listening modes: Off, Max ANC, Anti-Wind, Anti-Pressure, and Transparent Hearing".into(),
            "Transparent Hearing audio behavior (keep music playing vs pause music)".into(),
            "3-band custom equalizer (Bass, Mid, Treble, -6..+6 dB) with High-End Sound Tuning".into(),
            "Smart Pause (on-head proximity sensor) and Voice / Tone prompts mode".into(),
            "Live battery percentage, charging status, firmware version, and active Bluetooth codec".into(),
        ],
        notes: vec![
            "Uses Sennheiser's SPP delimiter framing ('*', '?', '/') wrapping little-endian Nautilus CRC-8 datagrams.".into(),
        ],
    }
}

/// CRC-8/SMBUS (poly 0x07, init 0xFF) used in Nautilus datagram headers.
pub fn calc_crc8(data: &[u8]) -> u8 {
    let mut crc: u8 = 0xff;
    for &byte in data {
        for bit in (0..8).rev() {
            let carry = (crc >> 7) ^ ((byte >> bit) & 1);
            crc = crc.wrapping_shl(1);
            if carry != 0 {
                crc ^= 0x07;
            }
        }
    }
    crc
}

/// Mid-little-endian 32-bit word swap used by Nautilus `INT32`/`UINT32` parameters.
pub fn to_mid_le_bytes(v: i32) -> [u8; 4] {
    let le = v.to_le_bytes();
    [le[2], le[3], le[0], le[1]]
}

/// Wrap a raw Nautilus datagram in SPP delimiter + escape framing.
/// `include_leading_delim` is true only for the very first frame on a stream
/// (matching Sennheiser's `SPPFramer`), and false for subsequent frames.
pub fn spp_escape_with_sync(datagram: &[u8], include_leading_delim: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(datagram.len() + 8);
    if include_leading_delim {
        out.push(SPP_DELIM);
    }
    for &b in datagram {
        match b {
            SPP_DELIM => {
                out.push(SPP_ESC1);
                out.push(SPP_ESC2);
            }
            SPP_ESC1 => {
                out.push(SPP_ESC1);
                out.push(SPP_ESC1);
            }
            _ => out.push(b),
        }
    }
    out.push(SPP_DELIM);
    out
}

/// Wrap a raw Nautilus datagram with both leading and trailing SPP delimiters.
pub fn spp_escape(datagram: &[u8]) -> Vec<u8> {
    spp_escape_with_sync(datagram, true)
}

/// Build an unescaped Nautilus datagram (header + length + CRC-8 + body).
pub fn build_datagram(
    module: u16,
    submodule: Option<u16>,
    command: u16,
    payload: &[u8],
) -> Vec<u8> {
    let header_len = if submodule.is_some() { 6 } else { 4 };
    let mut body = Vec::with_capacity(header_len + payload.len());
    body.extend_from_slice(&module.to_le_bytes());
    if let Some(sub) = submodule {
        body.extend_from_slice(&sub.to_le_bytes());
    }
    body.extend_from_slice(&command.to_le_bytes());
    body.extend_from_slice(payload);

    let crc = u16::from(calc_crc8(&body));
    let mut datagram = Vec::with_capacity(12 + body.len());
    datagram.extend_from_slice(&NAUTILUS_SEND_HEADER);
    datagram.extend_from_slice(&(body.len() as u16).to_le_bytes());
    datagram.extend_from_slice(&crc.to_le_bytes());
    datagram.extend_from_slice(&body);
    datagram
}

/// Build an SPP-framed Nautilus command packet (with leading + trailing delimiter, for standalone use/tests).
pub fn build_packet(module: u16, submodule: Option<u16>, command: u16, payload: &[u8]) -> Vec<u8> {
    spp_escape(&build_datagram(module, submodule, command, payload))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeframerState {
    AwaitFirst,
    FrameData,
    EscapeData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NautilusFrame {
    pub module: u16,
    pub submodule: Option<u16>,
    pub command: u16,
    pub payload: Vec<u8>,
}

fn parse_nautilus_datagram(raw: &[u8]) -> Option<NautilusFrame> {
    if raw.len() < 16 {
        return None;
    }
    let module = u16::from_le_bytes([raw[12], raw[13]]);
    let second = u16::from_le_bytes([raw[14], raw[15]]);
    let has_submodule = (module == mod_id::INPUT && second == sub_id::PROXIMITY)
        || (module == mod_id::BATTERY && second == sub_id::BATTERY_EVT);
    if has_submodule {
        if raw.len() < 18 {
            return None;
        }
        let command = u16::from_le_bytes([raw[16], raw[17]]);
        Some(NautilusFrame {
            module,
            submodule: Some(second),
            command,
            payload: raw[18..].to_vec(),
        })
    } else {
        Some(NautilusFrame {
            module,
            submodule: None,
            command: second,
            payload: raw[16..].to_vec(),
        })
    }
}

fn push_u8_word(buf: &mut Vec<u8>, v: u8) {
    buf.push(v);
    buf.push(0);
}

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_i32_mid_le(buf: &mut Vec<u8>, v: i32) {
    buf.extend_from_slice(&to_mid_le_bytes(v));
}

fn read_u16_le(payload: &[u8], off: usize) -> Option<u16> {
    let hi = *payload.get(off + 1)?;
    let lo = *payload.get(off)?;
    Some(u16::from_le_bytes([lo, hi]))
}

fn decode_nautilus_chars(payload: &[u8]) -> String {
    let mut bytes = Vec::with_capacity(payload.len() / 2);
    let mut i = 0;
    while i < payload.len() {
        let ch = payload[i];
        if ch == 0 {
            break;
        }
        bytes.push(ch);
        i += 2;
    }
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn codec_name(code: u8) -> Option<&'static str> {
    Some(match code {
        0 => "SBC",
        6 => "aptX",
        10 => "AAC",
        90 => "aptX LL",
        _ => return None,
    })
}

fn calc_low_shelf(freq_hz: f64, gain_db: f64, q: f64, fs: f64) -> [f64; 5] {
    let w0 = 2.0 * std::f64::consts::PI * freq_hz / fs;
    let a = 10f64.powf(gain_db / 40.0);
    let alpha = w0.sin() / (2.0 * q);
    let cos_w0 = w0.cos();
    let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
    let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
    let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
    let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
    let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
    let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
    let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
    [b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0]
}

fn calc_high_shelf(freq_hz: f64, gain_db: f64, q: f64, fs: f64) -> [f64; 5] {
    let w0 = 2.0 * std::f64::consts::PI * freq_hz / fs;
    let a = 10f64.powf(gain_db / 40.0);
    let alpha = w0.sin() / (2.0 * q);
    let cos_w0 = w0.cos();
    let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
    let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
    let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
    let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
    let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
    let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
    let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
    [b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0]
}

fn calc_peak(freq_hz: f64, gain_db: f64, q: f64, fs: f64) -> [f64; 5] {
    let w0 = 2.0 * std::f64::consts::PI * freq_hz / fs;
    let a = 10f64.powf(gain_db / 40.0);
    let alpha = w0.sin() / (2.0 * q);
    let cos_w0 = w0.cos();
    let b0 = 1.0 + alpha * a;
    let b1 = -2.0 * cos_w0;
    let b2 = 1.0 - alpha * a;
    let a0 = 1.0 + alpha / a;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha / a;
    [b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0]
}

fn encode_eq_knobs(bands: [f32; 3], use_peak_filter: bool) -> (u16, u16) {
    let enc = |g: f32| -> u16 {
        let clamped = g.clamp(EQ_MIN_DB, EQ_MAX_DB);
        (((clamped / EQ_MAX_DB) * 127.0).round() as i32 & 0xff) as u16
    };
    let x = enc(bands[0]) | (enc(bands[1]) << 8);
    let mut y = enc(bands[2]) | KNOB_BIT_NEW_STORAGE;
    if use_peak_filter {
        y |= KNOB_BIT_M3_PEAK_FILTER;
    }
    (x, y)
}

fn decode_eq_knobs(encoded_x: u16, encoded_y: u16) -> Option<([f32; 3], bool)> {
    if (encoded_y & KNOB_BIT_OLD_CLASSIC) == KNOB_BIT_OLD_CLASSIC
        || (encoded_y & KNOB_BIT_NEW_STORAGE) != KNOB_BIT_NEW_STORAGE
    {
        return None;
    }
    let mut y = encoded_y & !KNOB_BIT_NEW_STORAGE;
    if (y & KNOB_BIT_CLASSIC_EQ) == KNOB_BIT_CLASSIC_EQ {
        y &= !KNOB_BIT_CLASSIC_EQ;
    }
    if (y & KNOB_BIT_BASS_BOOST) == KNOB_BIT_BASS_BOOST {
        y &= !KNOB_BIT_BASS_BOOST;
    }
    let use_peak = (y & KNOB_BIT_M3_PEAK_FILTER) == KNOB_BIT_M3_PEAK_FILTER;
    if use_peak {
        y &= !KNOB_BIT_M3_PEAK_FILTER;
    }
    let dec = |byte: u16| -> f32 {
        let signed = i32::from((byte & 0xff) as u8 as i8);
        let raw = (signed as f32 / 127.0) * EQ_MAX_DB;
        ((raw * 2.0).round() / 2.0).clamp(EQ_MIN_DB, EQ_MAX_DB)
    };
    Some(([dec(encoded_x), dec(encoded_x >> 8), dec(y)], use_peak))
}

fn build_set_custom_eq_datagram(
    index: u8,
    no_commit: u8,
    eq_type: u8,
    coeffs: [i32; 5],
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(26);
    push_u8_word(&mut payload, index);
    push_u8_word(&mut payload, no_commit);
    push_u8_word(&mut payload, eq_type);
    for c in coeffs {
        push_i32_mid_le(&mut payload, c);
    }
    build_datagram(mod_id::SOUND, None, cmd_id::SET_CUSTOM_EQ, &payload)
}

fn build_m3_eq_datagrams(bands: [f32; 3], use_peak_filter: bool) -> Vec<Vec<u8>> {
    let (mut low, mut high, mut master_gain) = if use_peak_filter {
        let low = calc_peak(50.0, -4.0, 0.5, EQ_SAMPLE_RATE);
        let high = calc_peak(500.0, 3.0, 1.0, EQ_SAMPLE_RATE);
        (low, high, 1.0f64)
    } else {
        let q = 0.5f64.sqrt();
        let bass = f64::from(bands[0].clamp(EQ_MIN_DB, EQ_MAX_DB));
        let mid = f64::from(bands[1].clamp(EQ_MIN_DB, EQ_MAX_DB));
        let treble = f64::from(bands[2].clamp(EQ_MIN_DB, EQ_MAX_DB));
        let low = calc_low_shelf(EQ_LOWER_MID_HZ, bass - mid, q, EQ_SAMPLE_RATE);
        let high = calc_high_shelf(EQ_UPPER_MID_HZ, treble - mid, q, EQ_SAMPLE_RATE);
        let master = 10f64.powf(mid / 20.0);
        (low, high, master)
    };

    while low[0].abs().max(low[1].abs()).max(low[2].abs()) > 1.9 {
        low[0] *= 0.5;
        low[1] *= 0.5;
        low[2] *= 0.5;
        master_gain *= 2.0;
    }
    while high[0].abs().max(high[1].abs()).max(high[2].abs()) > 1.9 {
        high[0] *= 0.5;
        high[1] *= 0.5;
        high[2] *= 0.5;
        master_gain *= 2.0;
    }

    let q30 = (1u64 << 30) as f64;
    let to_q30 = |arr: [f64; 5]| -> [i32; 5] {
        [
            (arr[0] * q30) as i32,
            (arr[1] * q30) as i32,
            (arr[2] * q30) as i32,
            (arr[3] * q30) as i32,
            (arr[4] * q30) as i32,
        ]
    };
    let low_q = to_q30(low);
    let high_q = to_q30(high);

    let mut shift: i32 = 1;
    while master_gain >= 1.9 {
        shift += 1;
        master_gain *= 0.5;
    }
    let gain_q = (master_gain * q30) as i32;

    let (knob_x, knob_y) = encode_eq_knobs(bands, use_peak_filter);
    let mut px = Vec::with_capacity(4);
    push_u16(&mut px, 0);
    push_u16(&mut px, knob_x);
    let mut py = Vec::with_capacity(4);
    push_u16(&mut py, 1);
    push_u16(&mut py, knob_y);

    vec![
        build_set_custom_eq_datagram(1, 1, 0, high_q),
        build_set_custom_eq_datagram(0, 1, 0, low_q),
        build_set_custom_eq_datagram(0, 0, 3, [gain_q, shift, 2, 0, 0]),
        build_datagram(mod_id::SOUND, None, cmd_id::SET_CUSTOM_EQ_KNOB, &px),
        build_datagram(mod_id::SOUND, None, cmd_id::SET_CUSTOM_EQ_KNOB, &py),
    ]
}

/// Sans-IO Sennheiser Nautilus session (MOMENTUM 3 / PXC 550 / MB 660 / Adapt 660).
pub struct SennheiserNautilusSession {
    name: String,
    product_id: Option<String>,
    firmware: Option<String>,
    active_codec: Option<String>,
    battery: Option<u8>,
    charging: bool,
    /// `0 = off, 1 = ANC active, 2 = Transparent Hearing active`.
    anc_control_type: Option<u8>,
    /// `0 = off, 1 = Max ANC, 3 = Anti-Wind, 4 = Anti-Pressure`.
    anc_active_mode: Option<u16>,
    /// `true` = keep music playing during Transparent Hearing (`ANC_AmbientAudio == 0`).
    keep_music_playing: Option<bool>,
    smart_pause: Option<bool>,
    worn: Option<bool>,
    /// `0 = off, 1 = voice & tone, 2 = tone only`.
    audio_prompt_mode: Option<u8>,
    eq_bands: [f32; 3],
    high_end_tuning: bool,
    encoded_knob_x: Option<u16>,
    pending_knob_queries: VecDeque<u16>,
    framer_synced: bool,
    in_flight_since: Option<Instant>,
    in_flight_cmd: Option<(u16, Option<u16>, u16)>,
    pending_tx: VecDeque<Vec<u8>>,
    deframer_state: DeframerState,
    frame_buf: Vec<u8>,
    dump: Vec<String>,
    ready: bool,
}

impl SennheiserNautilusSession {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        Self {
            name: desc.name.clone(),
            product_id: None,
            firmware: None,
            active_codec: desc.active_codec.clone(),
            battery: desc.standard_battery,
            charging: false,
            anc_control_type: None,
            anc_active_mode: None,
            keep_music_playing: None,
            smart_pause: None,
            worn: None,
            audio_prompt_mode: None,
            eq_bands: [0.0; 3],
            high_end_tuning: false,
            encoded_knob_x: None,
            pending_knob_queries: VecDeque::new(),
            framer_synced: false,
            in_flight_since: None,
            in_flight_cmd: None,
            pending_tx: VecDeque::new(),
            deframer_state: DeframerState::AwaitFirst,
            frame_buf: Vec::new(),
            dump: Vec::new(),
            ready: false,
        }
    }

    /// Frame one datagram using exact `SPPFramer` sync semantics (leading `*` on first frame only).
    fn frame_datagram(&mut self, datagram: &[u8]) -> OutgoingPacket {
        let include_leading = !self.framer_synced;
        self.framer_synced = true;
        OutgoingPacket::simple(spp_escape_with_sync(datagram, include_leading))
    }

    fn dispatch_front(&mut self) -> Vec<OutgoingPacket> {
        if let Some(next) = self.pending_tx.pop_front() {
            self.in_flight_since = Some(Instant::now());
            self.in_flight_cmd =
                parse_nautilus_datagram(&next).map(|f| (f.module, f.submodule, f.command));
            vec![self.frame_datagram(&next)]
        } else {
            self.in_flight_since = None;
            self.in_flight_cmd = None;
            Vec::new()
        }
    }

    /// Enqueue one or more Nautilus datagrams and emit at most ONE packet immediately
    /// (Nautilus expects strictly one command in flight per response). Recovers automatically
    /// if a prior in-flight packet received no reply within `IN_FLIGHT_TIMEOUT`.
    fn enqueue_datagrams(&mut self, datagrams: Vec<Vec<u8>>) -> Vec<OutgoingPacket> {
        if self
            .in_flight_since
            .is_some_and(|t| t.elapsed() >= IN_FLIGHT_TIMEOUT)
        {
            self.in_flight_since = None;
            self.in_flight_cmd = None;
        }
        for d in datagrams {
            while self.pending_tx.len() >= MAX_PENDING_TX {
                self.pending_tx.pop_front();
            }
            self.pending_tx.push_back(d);
        }
        if self.in_flight_since.is_some() {
            return Vec::new();
        }
        self.dispatch_front()
    }

    fn drain_next_after_response(&mut self) -> Vec<OutgoingPacket> {
        self.dispatch_front()
    }

    fn current_unified_mode(&self) -> Option<u8> {
        match self.anc_control_type {
            Some(2) => Some(2), // Transparent Hearing
            Some(0) => Some(0), // Off
            Some(1) | None => self.anc_active_mode.map(|m| match m {
                0 => 0,
                1 => 1,
                3 => 3,
                4 => 4,
                _ => 1,
            }),
            _ => None,
        }
    }

    fn absorb(&mut self, frame: &NautilusFrame) -> bool {
        self.ready = true;
        match (frame.module, frame.submodule, frame.command) {
            (mod_id::SERVICE, None, cmd_id::PRODUCT_ID) if !frame.payload.is_empty() => {
                let s = decode_nautilus_chars(&frame.payload);
                if !s.is_empty() {
                    self.product_id = Some(s);
                    return true;
                }
                false
            }
            (mod_id::SERVICE, None, cmd_id::SYSTEM_RELEASE_VERSION) if frame.payload.len() >= 6 => {
                if let (Some(maj), Some(min), Some(pat)) = (
                    read_u16_le(&frame.payload, 0),
                    read_u16_le(&frame.payload, 2),
                    read_u16_le(&frame.payload, 4),
                ) {
                    self.firmware = Some(format!("{maj}.{min}.{pat}"));
                    return true;
                }
                false
            }
            (mod_id::BATTERY, None, cmd_id::BATTERY_PERCENT) if frame.payload.len() >= 2 => {
                if let Some(pct) = read_u16_le(&frame.payload, 0) {
                    self.battery = Some(pct.min(100) as u8);
                    return true;
                }
                false
            }
            (mod_id::BATTERY, None, cmd_id::CHARGING_STATUS)
            | (mod_id::BATTERY, Some(sub_id::BATTERY_EVT), cmd_id::BATTERY_PERCENT)
                if frame.payload.len() >= 2 =>
            {
                if let Some(st) = read_u16_le(&frame.payload, 0) {
                    self.charging = matches!(st, 1..=3 | 6 | 7);
                    return true;
                }
                false
            }
            (mod_id::SOUND, None, cmd_id::GET_CURRENT_CODEC) if !frame.payload.is_empty() => {
                if let Some(name) = codec_name(frame.payload[0]) {
                    self.active_codec = Some(name.into());
                    return true;
                }
                false
            }
            (mod_id::ANC, None, cmd_id::GET_CURRENT_CONTROL)
            | (mod_id::ANC, None, cmd_id::EVT_MODE_CHANGED)
                if !frame.payload.is_empty() =>
            {
                let ctrl = frame.payload[0];
                let normalized = if ctrl == 3 { 2 } else { ctrl };
                self.anc_control_type = Some(normalized);
                if frame.payload.len() >= 4 {
                    if let Some(mode_id) = read_u16_le(&frame.payload, 2) {
                        self.anc_active_mode = Some(mode_id);
                    }
                }
                true
            }
            (mod_id::ANC, None, cmd_id::GET_ACTIVE_MODE) if frame.payload.len() >= 2 => {
                if let Some(mode_id) = read_u16_le(&frame.payload, 0) {
                    self.anc_active_mode = Some(mode_id);
                    if self.anc_control_type.is_none() {
                        self.anc_control_type = Some(if mode_id == 0 { 0 } else { 1 });
                    }
                    return true;
                }
                false
            }
            (mod_id::ANC, None, cmd_id::GET_AMBIENT_AUDIO) if !frame.payload.is_empty() => {
                self.keep_music_playing = Some(frame.payload[0] == 0);
                true
            }
            (mod_id::INPUT, Some(sub_id::PROXIMITY), cmd_id::PROXIMITY_MODE)
                if !frame.payload.is_empty() =>
            {
                self.smart_pause = Some(frame.payload[0] == 1);
                true
            }
            (mod_id::INPUT, Some(sub_id::PROXIMITY), cmd_id::PROXIMITY_STATE)
                if !frame.payload.is_empty() =>
            {
                self.worn = Some(frame.payload[0] == 0);
                true
            }
            (mod_id::TONE, None, cmd_id::GET_AUDIO_PROMPT_MODE) if !frame.payload.is_empty() => {
                self.audio_prompt_mode = Some(frame.payload[0]);
                true
            }
            (mod_id::SOUND, None, cmd_id::GET_CUSTOM_EQ_KNOB) if frame.payload.len() >= 2 => {
                if let Some(val) = read_u16_le(&frame.payload, 0) {
                    let idx = self.pending_knob_queries.pop_front().unwrap_or(0);
                    if idx == 0 {
                        self.encoded_knob_x = Some(val);
                    } else if let Some(x) = self.encoded_knob_x {
                        if let Some((bands, peak)) = decode_eq_knobs(x, val) {
                            self.eq_bands = bands;
                            self.high_end_tuning = peak;
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn build_modes(&self) -> Vec<ListeningModeItem> {
        vec![
            ListeningModeItem {
                id: 1,
                name: "max anc".into(),
                preset: true,
                icon_kind: ModeIconKind::NoiseCancelling,
                vendor_icon: 1,
                overrides: None,
            },
            ListeningModeItem {
                id: 3,
                name: "anti-wind".into(),
                preset: true,
                icon_kind: ModeIconKind::NoiseCancelling,
                vendor_icon: 3,
                overrides: None,
            },
            ListeningModeItem {
                id: 4,
                name: "anti-pressure".into(),
                preset: true,
                icon_kind: ModeIconKind::NoiseCancelling,
                vendor_icon: 4,
                overrides: None,
            },
            ListeningModeItem {
                id: 2,
                name: "transparent hearing".into(),
                preset: true,
                icon_kind: ModeIconKind::Transparency,
                vendor_icon: 2,
                overrides: None,
            },
            ListeningModeItem {
                id: 0,
                name: "off".into(),
                preset: true,
                icon_kind: ModeIconKind::Off,
                vendor_icon: 0,
                overrides: None,
            },
        ]
    }
}

impl ProtocolSession for SennheiserNautilusSession {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::SennheiserNautilus
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        let mut prox_status = Vec::with_capacity(2);
        push_u16(&mut prox_status, 2); // STATUS query
        let mut knob_x = Vec::with_capacity(2);
        push_u16(&mut knob_x, 0);
        let mut knob_y = Vec::with_capacity(2);
        push_u16(&mut knob_y, 1);

        self.pending_knob_queries.clear();
        self.pending_knob_queries.push_back(0);
        self.pending_knob_queries.push_back(1);
        self.pending_tx.clear();
        self.in_flight_since = None;
        self.in_flight_cmd = None;

        // Strictly sequential 1-in-flight query sequence: only the first packet is emitted now,
        // and each subsequent query is dispatched in `feed_bytes()` after the headset replies.
        self.enqueue_datagrams(vec![
            build_datagram(mod_id::SERVICE, None, cmd_id::PRODUCT_ID, &[]),
            build_datagram(mod_id::SERVICE, None, cmd_id::SYSTEM_RELEASE_VERSION, &[]),
            build_datagram(mod_id::BATTERY, None, cmd_id::BATTERY_PERCENT, &[]),
            build_datagram(mod_id::BATTERY, None, cmd_id::CHARGING_STATUS, &[]),
            build_datagram(mod_id::SOUND, None, cmd_id::GET_CURRENT_CODEC, &[]),
            build_datagram(mod_id::ANC, None, cmd_id::GET_CURRENT_CONTROL, &[]),
            build_datagram(mod_id::ANC, None, cmd_id::GET_ACTIVE_MODE, &[]),
            build_datagram(mod_id::ANC, None, cmd_id::GET_AMBIENT_AUDIO, &[]),
            build_datagram(
                mod_id::INPUT,
                Some(sub_id::PROXIMITY),
                cmd_id::PROXIMITY_MODE,
                &prox_status,
            ),
            build_datagram(
                mod_id::INPUT,
                Some(sub_id::PROXIMITY),
                cmd_id::PROXIMITY_STATE,
                &[],
            ),
            build_datagram(mod_id::TONE, None, cmd_id::GET_AUDIO_PROMPT_MODE, &[]),
            build_datagram(mod_id::SOUND, None, cmd_id::GET_CUSTOM_EQ_KNOB, &knob_x),
            build_datagram(mod_id::SOUND, None, cmd_id::GET_CUSTOM_EQ_KNOB, &knob_y),
        ])
    }

    fn refresh_packets(&mut self) -> Vec<OutgoingPacket> {
        self.enqueue_datagrams(vec![
            build_datagram(mod_id::BATTERY, None, cmd_id::BATTERY_PERCENT, &[]),
            build_datagram(mod_id::ANC, None, cmd_id::GET_CURRENT_CONTROL, &[]),
            build_datagram(mod_id::ANC, None, cmd_id::GET_ACTIVE_MODE, &[]),
        ])
    }

    fn feed_bytes(&mut self, bytes: &[u8]) -> FeedOutcome {
        let mut completed: Vec<Vec<u8>> = Vec::new();

        for &b in bytes {
            match self.deframer_state {
                DeframerState::AwaitFirst => {
                    if b == SPP_DELIM {
                        self.frame_buf.clear();
                        self.deframer_state = DeframerState::FrameData;
                    }
                }
                DeframerState::FrameData => {
                    if b == SPP_DELIM {
                        if !self.frame_buf.is_empty() {
                            completed.push(std::mem::take(&mut self.frame_buf));
                        }
                    } else if b == SPP_ESC1 {
                        self.deframer_state = DeframerState::EscapeData;
                    } else if self.frame_buf.len() < 4096 {
                        self.frame_buf.push(b);
                    } else {
                        self.frame_buf.clear();
                        self.deframer_state = DeframerState::AwaitFirst;
                    }
                }
                DeframerState::EscapeData => {
                    self.deframer_state = DeframerState::FrameData;
                    if b == SPP_ESC1 || b == SPP_ESC2 {
                        if self.frame_buf.len() < 4096 {
                            self.frame_buf
                                .push(if b == SPP_ESC1 { SPP_ESC1 } else { SPP_DELIM });
                        } else {
                            self.frame_buf.clear();
                            self.deframer_state = DeframerState::AwaitFirst;
                        }
                    } else if b == SPP_DELIM {
                        // Malformed escape immediately followed by frame delimiter: drop current
                        // frame but keep delimiter sync for the next frame.
                        self.frame_buf.clear();
                    } else {
                        self.frame_buf.clear();
                        self.deframer_state = DeframerState::AwaitFirst;
                    }
                }
            }
        }

        let mut changed = false;
        let mut decoded = Vec::new();
        let mut got_response = false;
        for raw in completed {
            if let Some(frame) = parse_nautilus_datagram(&raw) {
                if self.dump.len() >= 256 {
                    self.dump.remove(0);
                }
                let line = format!(
                    "nautilus [mod=0x{:02x}{} cmd=0x{:02x}] {}",
                    frame.module,
                    frame
                        .submodule
                        .map(|s| format!(" sub=0x{s:02x}"))
                        .unwrap_or_default(),
                    frame.command,
                    if frame.payload.is_empty() {
                        "(empty)".into()
                    } else {
                        hex_bytes(&frame.payload)
                    }
                );
                self.dump.push(line.clone());
                decoded.push(line);
                // Match responses against the currently in-flight command when known so
                // unsolicited headset events do not trigger a second concurrent command.
                let is_event = (frame.module == mod_id::ANC
                    && frame.submodule.is_none()
                    && frame.command == cmd_id::EVT_MODE_CHANGED)
                    || (frame.module == mod_id::BATTERY
                        && frame.submodule == Some(sub_id::BATTERY_EVT));
                let matches_in_flight = match self.in_flight_cmd {
                    Some((m, s, c)) => {
                        frame.module == m && frame.submodule == s && frame.command == c
                    }
                    None => !is_event,
                };
                if !is_event && matches_in_flight {
                    got_response = true;
                }
                if self.absorb(&frame) {
                    changed = true;
                }
            }
        }
        let outgoing = if got_response {
            self.drain_next_after_response()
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
        let active_mode_id = self.current_unified_mode();

        let th_on = self.anc_control_type == Some(2);
        settings.push(Setting {
            key: "transparent-hearing".into(),
            label: "Transparent hearing".into(),
            description: Some("Hear your surroundings without taking the headphones off.".into()),
            group: "Noise control".into(),
            kind: SettingKind::Toggle,
            value: SettingValue::Bool(th_on),
            writable: true,
            blocked_reason: None,
            echoed: true,
            needs_worn: false,
        });

        let keep_playing = self.keep_music_playing.unwrap_or(true);
        settings.push(Setting {
            key: "keep-music-playing".into(),
            label: "Keep music playing".into(),
            description: Some("Continue playback when transparent hearing is active.".into()),
            group: "Noise control".into(),
            kind: SettingKind::Toggle,
            value: SettingValue::Bool(keep_playing),
            writable: true,
            blocked_reason: None,
            echoed: true,
            needs_worn: false,
        });

        settings.push(Setting {
            key: "high-end-tuning".into(),
            label: "High-end sound tuning".into(),
            description: Some("Sennheiser studio tuning curve (locks custom EQ sliders).".into()),
            group: "Sound".into(),
            kind: SettingKind::Toggle,
            value: SettingValue::Bool(self.high_end_tuning),
            writable: true,
            blocked_reason: None,
            echoed: true,
            needs_worn: false,
        });

        if let Some(sp) = self.smart_pause {
            settings.push(Setting {
                key: "smart-pause".into(),
                label: "Smart pause".into(),
                description: Some("Pause audio when you take the headphones off.".into()),
                group: "Convenience".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(sp),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }

        let prompt_val = match self.audio_prompt_mode.unwrap_or(1) {
            0 => "off",
            2 => "tone",
            _ => "voice",
        };
        settings.push(Setting {
            key: "voice-prompts".into(),
            label: "Voice prompts".into(),
            description: None,
            group: "Convenience".into(),
            kind: SettingKind::Choice {
                options: vec![
                    ChoiceOption::new("voice", "Voice & tone"),
                    ChoiceOption::new("tone", "Tone only"),
                    ChoiceOption::new("off", "Off"),
                ],
            },
            value: SettingValue::Text(prompt_val.into()),
            writable: true,
            blocked_reason: None,
            echoed: true,
            needs_worn: false,
        });

        if let Some(ref codec) = self.active_codec {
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

        let battery_parts = self
            .battery
            .map(|lvl| {
                vec![BatteryPart {
                    name: "Headset".into(),
                    level: lvl,
                    charging: self.charging,
                }]
            })
            .unwrap_or_default();

        let eq_labels = [("bass", 50u32), ("mid", 1000u32), ("treble", 8000u32)];
        let eq = Some(EqState {
            enabled: true,
            preset: if self.high_end_tuning {
                Some("High-end sound tuning".into())
            } else {
                None
            },
            presets: vec!["Custom".into(), "High-end sound tuning".into()],
            bands: eq_labels
                .iter()
                .enumerate()
                .map(|(i, &(lbl, hz))| EqBand {
                    id: lbl.into(),
                    label: lbl.into(),
                    freq_hz: Some(hz),
                    min_db: EQ_MIN_DB,
                    max_db: EQ_MAX_DB,
                    step_db: 0.5,
                    value_db: self.eq_bands[i],
                })
                .collect(),
            writable: !self.high_end_tuning,
        });

        DeviceState {
            protocol: ProtocolId::SennheiserNautilus,
            vendor: "Sennheiser".into(),
            product: self
                .product_id
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.name.clone()),
            model_id: None,
            firmware: self.firmware.clone(),
            form_factor: FormFactor::Headphones,
            battery: self.battery,
            battery_parts,
            wear: self.worn.map(|w| WearState {
                primary: if w { Placement::Worn } else { Placement::Out },
                secondary: None,
            }),
            active_mode_id,
            mode_custom: false,
            modes: self.build_modes(),
            cnc: None,
            cnc_max: 0,
            anc_on: Some(matches!(active_mode_id, Some(1 | 3 | 4))),
            auto_cnc: None,
            spatial: None,
            wind_block: Some(active_mode_id == Some(3)),
            sidetone: None,
            multipoint: None,
            auto_pause: self.smart_pause,
            eq,
            settings,
            active_codec: self.active_codec.clone(),
            ready: self.ready,
        }
    }

    fn build_command(&mut self, cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>> {
        match cmd {
            DeviceCommand::SetMode { id } => {
                let mut dgrams = Vec::new();
                if *id == 2 {
                    if self.anc_control_type != Some(2) {
                        dgrams.push(build_datagram(
                            mod_id::ANC,
                            None,
                            cmd_id::TOGGLE_AMBIENT_MODE,
                            &[],
                        ));
                    }
                    self.anc_control_type = Some(2);
                } else {
                    if !matches!(*id, 0 | 1 | 3 | 4) {
                        bail!("unknown Sennheiser ANC mode {id}");
                    }
                    if self.anc_control_type == Some(2) {
                        dgrams.push(build_datagram(
                            mod_id::ANC,
                            None,
                            cmd_id::TOGGLE_AMBIENT_MODE,
                            &[],
                        ));
                    }
                    let mut p = Vec::with_capacity(2);
                    push_u16(&mut p, u16::from(*id));
                    dgrams.push(build_datagram(
                        mod_id::ANC,
                        None,
                        cmd_id::SELECT_ACTIVE_MODE,
                        &p,
                    ));
                    self.anc_control_type = Some(if *id == 0 { 0 } else { 1 });
                    self.anc_active_mode = Some(u16::from(*id));
                }
                dgrams.push(build_datagram(
                    mod_id::ANC,
                    None,
                    cmd_id::GET_CURRENT_CONTROL,
                    &[],
                ));
                Ok(self.enqueue_datagrams(dgrams))
            }
            DeviceCommand::SetAnc { enabled } => self.build_command(&DeviceCommand::SetMode {
                id: if *enabled { 1 } else { 0 },
            }),
            DeviceCommand::SetWindBlock { enabled } => {
                self.build_command(&DeviceCommand::SetMode {
                    id: if *enabled { 3 } else { 1 },
                })
            }
            DeviceCommand::SetAutoPause { enabled } => {
                self.smart_pause = Some(*enabled);
                let mut p = Vec::with_capacity(2);
                push_u16(&mut p, u16::from(*enabled));
                Ok(self.enqueue_datagrams(vec![build_datagram(
                    mod_id::INPUT,
                    Some(sub_id::PROXIMITY),
                    cmd_id::PROXIMITY_MODE,
                    &p,
                )]))
            }
            DeviceCommand::SetEqBand { band_id, value_db } => {
                if !value_db.is_finite() {
                    bail!("EQ value must be finite");
                }
                let idx = match band_id.to_ascii_lowercase().as_str() {
                    "bass" | "0" => 0,
                    "mid" | "1" => 1,
                    "treble" | "2" => 2,
                    other => bail!("unknown Sennheiser EQ band '{other}' (use bass, mid, treble)"),
                };
                self.high_end_tuning = false;
                self.eq_bands[idx] = (value_db.clamp(EQ_MIN_DB, EQ_MAX_DB) * 2.0).round() / 2.0;
                let dgrams = build_m3_eq_datagrams(self.eq_bands, false);
                Ok(self.enqueue_datagrams(dgrams))
            }
            DeviceCommand::SetEqAll { values_db } => {
                if values_db.len() != 3 || values_db.iter().any(|v| !v.is_finite()) {
                    bail!("Sennheiser 3-band EQ expects 3 finite values (bass, mid, treble)");
                }
                self.high_end_tuning = false;
                for (slot, &v) in self.eq_bands.iter_mut().zip(values_db.iter()) {
                    *slot = (v.clamp(EQ_MIN_DB, EQ_MAX_DB) * 2.0).round() / 2.0;
                }
                let dgrams = build_m3_eq_datagrams(self.eq_bands, false);
                Ok(self.enqueue_datagrams(dgrams))
            }
            DeviceCommand::SetSetting { key, value } => match key.as_str() {
                "transparent-hearing" => {
                    let want = parse_bool(value).context("expected on/off")?;
                    let cur = self.anc_control_type == Some(2);
                    let mut dgrams = Vec::new();
                    if want != cur {
                        dgrams.push(build_datagram(
                            mod_id::ANC,
                            None,
                            cmd_id::TOGGLE_AMBIENT_MODE,
                            &[],
                        ));
                    }
                    self.anc_control_type = Some(if want { 2 } else { 1 });
                    dgrams.push(build_datagram(
                        mod_id::ANC,
                        None,
                        cmd_id::GET_CURRENT_CONTROL,
                        &[],
                    ));
                    Ok(self.enqueue_datagrams(dgrams))
                }
                "keep-music-playing" => {
                    let keep = parse_bool(value).context("expected on/off")?;
                    self.keep_music_playing = Some(keep);
                    let mut p = Vec::with_capacity(2);
                    // ANC_AmbientAudio: 0 = off (keep playing), 1 = on (pause music)
                    push_u8_word(&mut p, if keep { 0 } else { 1 });
                    Ok(self.enqueue_datagrams(vec![build_datagram(
                        mod_id::ANC,
                        None,
                        cmd_id::SET_AMBIENT_AUDIO,
                        &p,
                    )]))
                }
                "smart-pause" | "auto-pause" => self.build_command(&DeviceCommand::SetAutoPause {
                    enabled: parse_bool(value).context("expected on/off")?,
                }),
                "voice-prompts" => {
                    let code: u8 = match value.to_ascii_lowercase().as_str() {
                        "off" | "0" => 0,
                        "voice" | "voice & tone" | "1" => 1,
                        "tone" | "tone only" | "2" => 2,
                        other => bail!("unknown voice prompts mode '{other}'"),
                    };
                    self.audio_prompt_mode = Some(code);
                    let mut p = Vec::with_capacity(2);
                    push_u8_word(&mut p, code);
                    Ok(self.enqueue_datagrams(vec![build_datagram(
                        mod_id::TONE,
                        None,
                        cmd_id::SET_AUDIO_PROMPT_MODE,
                        &p,
                    )]))
                }
                "high-end-tuning" => {
                    let on = parse_bool(value).context("expected on/off")?;
                    self.high_end_tuning = on;
                    let dgrams = build_m3_eq_datagrams(self.eq_bands, on);
                    Ok(self.enqueue_datagrams(dgrams))
                }
                other => bail!("unsupported Sennheiser Nautilus setting '{other}'"),
            },
            other => bail!("Sennheiser Nautilus does not support {:?}", other),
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
    fn detects_momentum_3_by_nautilus_uuid() {
        let desc = DeviceDescriptor {
            name: "MOMENTUM 3".into(),
            service_uuids: vec![
                "00000000-deca-fade-deca-deafdecacaff".into(),
                NAUTILUS_SPP_UUID.into(),
                "931c7e8a-540f-4686-b798-e8df0a2ad9f7".into(),
            ],
            ..Default::default()
        };
        let m = detect(&desc).expect("should match Nautilus");
        assert_eq!(m.protocol, ProtocolId::SennheiserNautilus);
        assert!(
            matches!(m.channel, ChannelSpec::Rfcomm { ref uuid, .. } if uuid == NAUTILUS_SPP_UUID)
        );
    }

    #[test]
    fn spp_framing_and_crc8_round_trip() {
        let pkt = build_packet(0x17, None, 0x08, &[0x2a, 0x3f]);
        assert_eq!(pkt.first(), Some(&SPP_DELIM));
        assert_eq!(pkt.last(), Some(&SPP_DELIM));

        let mut sess = SennheiserNautilusSession::new(&DeviceDescriptor {
            name: "MOMENTUM 3".into(),
            ..Default::default()
        });
        let bat = build_packet(
            mod_id::BATTERY,
            None,
            cmd_id::BATTERY_PERCENT,
            &85u16.to_le_bytes(),
        );
        let fw = build_packet(
            mod_id::SERVICE,
            None,
            cmd_id::SYSTEM_RELEASE_VERSION,
            &[3, 0, 1, 0, 6, 0],
        );
        let anc = build_packet(
            mod_id::ANC,
            None,
            cmd_id::GET_CURRENT_CONTROL,
            &[1, 0, 3, 0],
        );
        let mut wire = Vec::new();
        wire.extend_from_slice(&bat);
        wire.extend_from_slice(&fw);
        wire.extend_from_slice(&anc);

        let outcome = sess.feed_bytes(&wire);
        assert!(outcome.state_changed);
        let st = sess.state();
        assert_eq!(st.battery, Some(85));
        assert_eq!(st.firmware.as_deref(), Some("3.1.6"));
        assert_eq!(st.active_mode_id, Some(3));
        assert!(
            st.summary().to_ascii_lowercase().contains("anti-wind"),
            "got: {}",
            st.summary()
        );
    }

    #[test]
    fn eq_knob_encode_decode_and_biquad_commands_work() {
        let (x, y) = encode_eq_knobs([3.0, -1.5, 4.5], false);
        let (decoded, peak) = decode_eq_knobs(x, y).expect("valid storage");
        assert!(!peak);
        assert!((decoded[0] - 3.0).abs() < 0.01);
        assert!((decoded[1] - (-1.5)).abs() < 0.01);
        assert!((decoded[2] - 4.5).abs() < 0.01);

        let mut sess = SennheiserNautilusSession::new(&DeviceDescriptor::default());
        let pkts = sess
            .build_command(&DeviceCommand::SetEqBand {
                band_id: "bass".into(),
                value_db: 4.0,
            })
            .unwrap();
        // Strictly 1-in-flight: first packet sent now (with leading '*'), remaining 4 queued
        // and emitted one per response without extra leading '*'.
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].bytes.first(), Some(&SPP_DELIM));
        assert_eq!(pkts[0].bytes.last(), Some(&SPP_DELIM));
        assert_eq!(sess.state().eq.unwrap().bands[0].value_db, 4.0);

        let ack = build_packet(mod_id::SOUND, None, cmd_id::SET_CUSTOM_EQ, &[]);
        let out = sess.feed_bytes(&ack);
        assert_eq!(out.outgoing.len(), 1);
        assert_ne!(out.outgoing[0].bytes.first(), Some(&SPP_DELIM));
        assert_eq!(out.outgoing[0].bytes.last(), Some(&SPP_DELIM));
    }

    #[test]
    fn mid_le_word_swap_matches_spec() {
        assert_eq!(to_mid_le_bytes(0x12345678), [0x34, 0x12, 0x78, 0x56]);
    }

    #[test]
    fn eq_knob_signed_extremes_and_malformed_escape_recovery() {
        // 0x80 (-128 as i8) must decode to -6.0 dB without panicking or wrapping.
        let (decoded, peak) =
            decode_eq_knobs(0x8080, 0x0080 | KNOB_BIT_NEW_STORAGE).expect("valid storage");
        assert!(!peak);
        assert_eq!(decoded, [-6.0, -6.0, -6.0]);

        // Unsolicited event does not advance in-flight command; timeout recovers stalled slot.
        let mut sess = SennheiserNautilusSession::new(&DeviceDescriptor::default());
        let first = sess.initial_packets();
        assert_eq!(first.len(), 1);
        assert!(sess.in_flight_since.is_some());

        let evt = build_packet(mod_id::ANC, None, cmd_id::EVT_MODE_CHANGED, &[1, 0, 2, 0]);
        let out_evt = sess.feed_bytes(&evt);
        assert!(out_evt.outgoing.is_empty());
        assert!(sess.in_flight_since.is_some());

        // Simulate stalled response past timeout; enqueueing a new command recovers.
        sess.in_flight_since = Some(Instant::now() - Duration::from_secs(3));
        let recovered = sess
            .build_command(&DeviceCommand::SetAutoPause { enabled: true })
            .unwrap();
        assert_eq!(recovered.len(), 1);

        // Escape sequence followed immediately by '*' drops bad frame and stays synced for next.
        let valid_bat = build_packet(
            mod_id::BATTERY,
            None,
            cmd_id::BATTERY_PERCENT,
            &77u16.to_le_bytes(),
        );
        let mut wire = vec![SPP_DELIM, 0x11, SPP_ESC1, SPP_DELIM];
        // Valid frame payload without leading '*' relies on the preceding '*' keeping FrameData.
        wire.extend_from_slice(&valid_bat[1..]);
        let res = sess.feed_bytes(&wire);
        assert!(res.state_changed);
        assert_eq!(sess.state().battery, Some(77));
    }
}
