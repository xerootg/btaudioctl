//! Bose BMAP (Bose Messaging and Protocol) sans-IO adapter.
//!
//! Verified on QuietComfort Ultra Headphones (2nd Gen) (product 0x4082) over
//! RFCOMM. Framing: `[fblock, func, flags, payload_len, payload...]` where
//! `flags & 0x0f` is the operator. GET, SETGET, and START require no auth on
//! these function blocks; SET does and is never emitted.

use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    hex_bytes, parse_bool, BatteryPart, ChannelSpec, ChoiceOption, DeviceCommand, DeviceDescriptor,
    DeviceState, EqBand, EqState, FeedOutcome, FormFactor, ListeningModeItem, ModeIconKind,
    ModeOverrides, OutgoingPacket, ProtocolId, ProtocolMatch, Setting, SettingKind, SettingValue,
};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub const VENDOR_ID: u16 = 0x009e;
/// Standard Bluetooth Serial Port Profile (SPP) UUID — the actual BMAP RFCOMM endpoint used by
/// Bose headphones on Android and Linux.
pub const SPP_UUID: &str = "00001101-0000-1000-8000-00805f9b34fb";
/// Apple MFi iAP2 UUID advertised alongside SPP by Bose headsets (used for detection when vendor
/// ID is unavailable on Android, NOT as the BMAP RFCOMM connect target).
pub const BMAP_UUID: &str = "00000000-deca-fade-deca-deafdecacaff";
/// RFCOMM channels to probe on Linux / fallback on Android (QC Ultra 2 answers on 2; older on 8/9).
pub const CHANNELS: [u8; 3] = [2, 8, 9];

const PROBE_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PENDING_TX: usize = 32;

pub const OP_SET: u8 = 0;
pub const OP_GET: u8 = 1;
pub const OP_SETGET: u8 = 2;
pub const OP_STATUS: u8 = 3;
pub const OP_ERROR: u8 = 4;
pub const OP_START: u8 = 5;
pub const OP_RESULT: u8 = 6;
pub const OP_PROCESSING: u8 = 7;

pub mod addr {
    pub const FIRMWARE: (u8, u8) = (0, 5);
    pub const PRODUCT_NAME: (u8, u8) = (1, 2);
    pub const CNC: (u8, u8) = (1, 5);
    pub const EQ: (u8, u8) = (1, 7);
    pub const MULTIPOINT: (u8, u8) = (1, 10);
    pub const SIDETONE: (u8, u8) = (1, 11);
    pub const AUTO_PAUSE: (u8, u8) = (1, 24);
    pub const BATTERY: (u8, u8) = (2, 2);
    pub const GET_ALL_MODES: (u8, u8) = (31, 1);
    pub const CURRENT_MODE: (u8, u8) = (31, 3);
    pub const MODE_CONFIG: (u8, u8) = (31, 6);
    pub const AUDIO_SETTINGS: (u8, u8) = (31, 10);
}

pub const PRESET_MODES: [(u8, &str, ModeIconKind); 4] = [
    (0, "quiet", ModeIconKind::NoiseCancelling),
    (1, "aware", ModeIconKind::Transparency),
    (2, "immersion", ModeIconKind::Immersion),
    (3, "cinema", ModeIconKind::Immersion),
];

pub fn product_name(pid: u16) -> Option<&'static str> {
    Some(match pid {
        0x400c => "QuietComfort 35",
        0x4020 => "QuietComfort 35 II",
        0x4024 => "Noise Cancelling Headphones 700",
        0x4039 => "QuietComfort 45",
        0x4066 => "QuietComfort Ultra Headphones",
        0x4075 => "QuietComfort Headphones",
        0x4082 => "QuietComfort Ultra Headphones (2nd Gen)",
        0x4083 => "QuietComfort Headphones (2nd Gen)",
        0x402f => "QuietComfort Earbuds",
        0x4062 => "QuietComfort Ultra Earbuds (2nd Gen)",
        0x4064 => "QuietComfort Earbuds II",
        0x4068 => "Ultra Open Earbuds",
        0x4072 => "QuietComfort Ultra Earbuds",
        _ => return None,
    })
}

pub fn is_earbuds(pid: u16) -> bool {
    matches!(pid, 0x402f | 0x4062 | 0x4064 | 0x4068 | 0x4072)
}

pub fn is_verified(pid: u16) -> bool {
    matches!(pid, 0x4082 | 0x4083)
}

/// Known non-Bose service UUIDs that may co-occur with Apple iAP2 (`00000000-deca-fade-...`).
const NON_BOSE_UUIDS: [&str; 3] = [
    // Sennheiser Nautilus SPP (MOMENTUM 3 / PXC 550 / MB 660)
    "1ddce62a-ecb1-4455-8153-0743c87aec9f",
    // Sony MDR control protocol UUID
    "96cc203e-5068-46ad-b32d-e316f5e069ba",
    // Android Auto / automotive head-unit service
    "4de17a00-52cb-11e6-bdf4-0800200c9a66",
];

fn looks_like_bose_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("bose")
        || lower.contains("quietcomfort")
        || lower.contains("qc ultra")
        || lower.contains("qc35")
        || lower.contains("qc45")
        || lower.contains("nc 700")
        || lower.contains("noise cancelling headphones 700")
        || lower.contains("soundlink")
}

pub fn detect(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let has_spp = desc
        .service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(SPP_UUID));
    let has_iap2 = desc
        .service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(BMAP_UUID));
    let has_non_bose = desc
        .service_uuids
        .iter()
        .any(|u| NON_BOSE_UUIDS.iter().any(|bad| u.eq_ignore_ascii_case(bad)));
    let matched = if let Some(vid) = desc.vendor_id {
        vid == VENDOR_ID && (has_spp || has_iap2)
    } else if has_non_bose {
        // Never claim devices advertising another vendor's control or automotive UUID when
        // vendor_id is unavailable (e.g. a Bose-branded car head unit with Android Auto).
        false
    } else {
        has_iap2 || (has_spp && looks_like_bose_name(&desc.name))
    };
    if !matched {
        return None;
    }
    let verified = desc.product_id.map(is_verified).unwrap_or(true);
    let hint = desc
        .product_id
        .and_then(product_name)
        .map(str::to_string)
        .or_else(|| (!desc.name.is_empty()).then(|| desc.name.clone()));
    let note = if !verified {
        Some(format!(
            "Bose BMAP layout not yet verified for product 0x{:04x}; unsupported features are skipped safely.",
            desc.product_id.unwrap_or(0)
        ))
    } else {
        None
    };
    Some(ProtocolMatch {
        protocol: ProtocolId::BoseBmap,
        channel: ChannelSpec::Rfcomm {
            uuid: SPP_UUID.to_string(),
            channels: CHANNELS.to_vec(),
        },
        verified,
        product_hint: hint,
        note,
    })
}

pub fn protocol_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::BoseBmap,
        transport_summary: format!(
            "Bluetooth Classic RFCOMM (SPP UUID `{SPP_UUID}`, channels 2, 8, 9)"
        ),
        detection_summary: format!("Vendor ID `0x{VENDOR_ID:04x}` + SPP/BMAP service UUID"),
        verified_models: vec![
            "QuietComfort Ultra Headphones (2nd Gen) (`0x4082`)".into(),
            "QuietComfort Headphones (2nd Gen) (`0x4083`)".into(),
        ],
        capabilities: vec![
            "Listening modes (Quiet, Aware, Immersion, Cinema, plus custom slots)".into(),
            "Noise cancelling strength (0–10), ANC toggle, ActiveSense / Auto-CNC".into(),
            "Spatial / Immersive Audio (Off, Still/Room, Motion/Head)".into(),
            "Wind Block, Sidetone (Off, Low, Medium, High), Multipoint, Auto-pause".into(),
            "3-band Equalizer (Bass, Mid, Treble, -10..+10 dB)".into(),
            "Battery percent, charging state, remaining minutes, firmware, product name".into(),
        ],
        notes: vec![
            "Uses GET, SETGET, and START operations only (no auth required).".into(),
            "Mode 0xff indicates custom audio settings outside any saved mode slot.".into(),
            "Headsets may refuse a fresh RFCOMM connection for ~1 s right after closing one."
                .into(),
        ],
    }
}

pub fn error_name(code: u8) -> &'static str {
    match code {
        0 => "Unknown",
        1 => "Length",
        2 => "Checksum",
        3 => "FblockNotSupported",
        4 => "FuncNotSupported",
        5 => "OpNotSupported (needs auth)",
        6 => "InvalidData",
        7 => "DataUnavailable",
        8 => "Runtime",
        9 => "Timeout",
        10 => "InvalidState",
        15 => "InvalidTransition",
        20 => "InsecureTransport",
        _ => "error",
    }
}

pub fn op_name(op: u8) -> &'static str {
    match op {
        OP_SET => "SET",
        OP_GET => "GET",
        OP_SETGET => "SETGET",
        OP_STATUS => "STATUS",
        OP_ERROR => "ERROR",
        OP_START => "START",
        OP_RESULT => "RESULT",
        OP_PROCESSING => "PROCESSING",
        _ => "?",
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
    match s.trim().to_ascii_lowercase().as_str() {
        "off" | "0" => Some(0),
        "room" | "still" | "1" => Some(1),
        "head" | "motion" | "2" => Some(2),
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
    match s.trim().to_ascii_lowercase().as_str() {
        "off" | "0" => Some(0),
        "high" | "1" => Some(1),
        "medium" | "med" | "2" => Some(2),
        "low" | "3" => Some(3),
        _ => None,
    }
}

pub fn packet(addr: (u8, u8), op: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![addr.0, addr.1, op & 0x0f, payload.len() as u8];
    p.extend_from_slice(payload);
    p
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub fblock: u8,
    pub func: u8,
    pub op: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn addr(&self) -> (u8, u8) {
        (self.fblock, self.func)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    Known,
    Tentative,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    pub name: &'static str,
    pub confidence: Confidence,
    pub fields: Vec<(&'static str, String)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioSettings {
    pub cnc: u8,
    pub auto_cnc: bool,
    pub spatial: u8,
    pub wind_block: bool,
    pub anc_on: bool,
}

impl AudioSettings {
    pub fn parse(p: &[u8]) -> Option<Self> {
        if p.len() < 5 {
            return None;
        }
        Some(Self {
            cnc: p[0],
            auto_cnc: p[1] != 0,
            spatial: p[2],
            wind_block: p[3] != 0,
            anc_on: p[4] != 0,
        })
    }

    pub fn build(&self) -> [u8; 5] {
        [
            self.cnc,
            self.auto_cnc as u8,
            self.spatial,
            self.wind_block as u8,
            self.anc_on as u8,
        ]
    }
}

pub fn parse_frames(data: &[u8]) -> Vec<Frame> {
    let (frames, _) = parse_frames_stream(data);
    frames
}

/// Parse complete frames from a stream buffer, returning `(frames, bytes_consumed)`.
pub fn parse_frames_stream(data: &[u8]) -> (Vec<Frame>, usize) {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + 4 <= data.len() {
        let op = data[pos + 2] & 0x0f;
        if op > OP_PROCESSING {
            // Skip malformed byte so the stream resyncs instead of stalling.
            pos += 1;
            continue;
        }
        let len = data[pos + 3] as usize;
        if pos + 4 + len > data.len() {
            break;
        }
        out.push(Frame {
            fblock: data[pos],
            func: data[pos + 1],
            op,
            payload: data[pos + 4..pos + 4 + len].to_vec(),
        });
        pos += 4 + len;
    }
    (out, pos)
}

/// Copy up to 31 valid UTF-8 bytes before the first NUL into a 32-byte NUL-terminated buffer.
fn sanitize_mode_name(raw: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let slice = &raw[..end];
    if slice.len() <= 31 {
        out[..slice.len()].copy_from_slice(slice);
        return out;
    }
    let text = String::from_utf8_lossy(slice);
    let mut len = 31.min(text.len());
    while len > 0 && !text.is_char_boundary(len) {
        len -= 1;
    }
    out[..len].copy_from_slice(&text.as_bytes()[..len]);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModeSlotMeta {
    prompt_bytes: [u8; 2],
    raw_name: [u8; 32],
    mutability_mask: u8,
    has_spatial: bool,
    has_wind_block: bool,
    has_anc_toggle: bool,
    overrides: ModeOverrides,
}

impl ModeSlotMeta {
    const MUT_CNC: u8 = 1 << 0;
    const MUT_AUTO_CNC: u8 = 1 << 1;
    const MUT_SPATIAL: u8 = 1 << 2;
    const MUT_WIND_BLOCK: u8 = 1 << 3;
    const MUT_ANC_TOGGLE: u8 = 1 << 4;

    fn is_mutable(&self, bit: u8) -> bool {
        (self.mutability_mask & bit) != 0
    }

    fn build_setget_payload(&self, mode_idx: u8, s: &AudioSettings) -> Vec<u8> {
        let mut out = Vec::with_capacity(40);
        out.push(mode_idx);
        out.extend_from_slice(&self.prompt_bytes);
        out.extend_from_slice(&self.raw_name);
        out.push(s.cnc);
        out.push(s.auto_cnc as u8);
        if self.has_spatial || self.has_wind_block || self.has_anc_toggle {
            out.push(if self.has_spatial { s.spatial } else { 0 });
            out.push(if self.has_wind_block {
                s.wind_block as u8
            } else {
                0
            });
        }
        if self.has_anc_toggle {
            out.push(s.anc_on as u8);
        }
        out
    }
}

pub fn parse_mode_config(p: &[u8]) -> Option<ListeningModeItem> {
    parse_mode_config_with_meta(p)
        .map(|(item, _)| item)
        .filter(|m| m.preset || !m.name.is_empty())
}

fn parse_mode_config_full(p: &[u8]) -> Option<ListeningModeItem> {
    parse_mode_config_with_meta(p).map(|(item, _)| item)
}

fn parse_mode_config_with_meta(p: &[u8]) -> Option<(ListeningModeItem, Option<ModeSlotMeta>)> {
    if p.len() < 6 {
        return None;
    }
    let idx = p[0];
    let has_full_layout = p.len() >= 44;
    let name_bytes: &[u8] = if has_full_layout {
        &p[6..38]
    } else if p.len() >= 35 {
        &p[3..35]
    } else {
        &p[3..]
    };
    let end = name_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(name_bytes.len());
    let raw_name = String::from_utf8_lossy(&name_bytes[..end]).into_owned();
    let configured = !has_full_layout || p[4] != 0;
    let preset_entry = PRESET_MODES.iter().find(|(i, _, _)| *i == idx);
    let preset = preset_entry.is_some();
    if !preset && !configured {
        return None;
    }
    let vendor_icon = if has_full_layout { p[2] } else { 0 };
    let (overrides, meta) = if has_full_layout {
        let has_spatial = p.len() >= 45 && p[44] != 0xff;
        let has_wind_block = p.len() >= 47 && p[46] <= 1;
        let has_anc_toggle = p.len() >= 48 && p[47] <= 1;
        let ov = ModeOverrides {
            cnc: p[42],
            auto_cnc: p[43] == 1,
            spatial: if has_spatial { p[44] } else { 0 },
            wind_block: has_wind_block && p[46] == 1,
            anc_on: !has_anc_toggle || p[47] == 1,
        };
        let name_buf = sanitize_mode_name(&p[6..38]);
        let m = ModeSlotMeta {
            prompt_bytes: [p[1], p[2]],
            raw_name: name_buf,
            mutability_mask: p[41],
            has_spatial,
            has_wind_block,
            has_anc_toggle,
            overrides: ov,
        };
        (Some(ov), Some(m))
    } else {
        (None, None)
    };
    let (name, icon_kind) = match preset_entry {
        Some((_, n, icon)) => ((*n).to_string(), *icon),
        None => {
            let icon = match vendor_icon {
                0x01 => ModeIconKind::NoiseCancelling,
                0x02 => ModeIconKind::Transparency,
                0x22 | 0x24 => ModeIconKind::Immersion,
                _ => ModeIconKind::Custom,
            };
            (raw_name, icon)
        }
    };
    Some((
        ListeningModeItem {
            id: idx,
            name,
            preset,
            icon_kind,
            vendor_icon,
            overrides,
        },
        meta,
    ))
}

pub fn decode_frame(f: &Frame) -> Decoded {
    use Confidence::*;
    let p = &f.payload;
    let b = |i: usize| p.get(i).copied();
    let mut fields: Vec<(&'static str, String)> = Vec::new();
    let (name, confidence) = match f.addr() {
        (0, 5) => {
            fields.push(("firmware", String::from_utf8_lossy(p).into_owned()));
            ("firmware version", Known)
        }
        (1, 2) => {
            fields.push((
                "name",
                String::from_utf8_lossy(p.get(1..).unwrap_or(&[])).into_owned(),
            ));
            ("product name", Known)
        }
        (1, 5) => {
            if let (Some(steps), Some(level)) = (b(0), b(1)) {
                fields.push(("steps", steps.to_string()));
                fields.push(("level", format!("{level} (0 = max ANC)")));
            }
            if let Some(x) = b(2) {
                fields.push(("byte2", format!("{x:#04x} (unknown)")));
            }
            ("noise cancelling (CNC)", Known)
        }
        (1, 7) => {
            for g in p.chunks(4) {
                if g.len() == 4 {
                    fields.push((
                        "band",
                        format!(
                            "id {} = {} (range {}..={})",
                            g[3], g[2] as i8, g[0] as i8, g[1] as i8
                        ),
                    ));
                }
            }
            ("equaliser", Known)
        }
        (1, 10) => {
            if let Some(x) = b(0) {
                fields.push(("enabled", (x & 1 != 0).to_string()));
                fields.push(("raw", format!("{x:#04x} (upper bits unknown)")));
            }
            ("multipoint", Known)
        }
        (1, 11) => {
            if let (Some(en), Some(level), Some(mask)) = (b(0), b(1), b(2)) {
                fields.push(("enabled", (en != 0).to_string()));
                fields.push(("level", level.to_string()));
                fields.push(("supported-mask", format!("{mask:#04x} (tentative)")));
            }
            ("sidetone", Known)
        }
        (1, 24) => {
            fields.push(("enabled", b(0).map(|x| x != 0).unwrap_or(false).to_string()));
            ("auto-pause on removal", Known)
        }
        (2, 2) => {
            if let Some(x) = b(0) {
                fields.push(("percent", x.to_string()));
            }
            if p.len() >= 3 {
                let mins = u16::from_be_bytes([p[1], p[2]]);
                fields.push((
                    "minutes-left",
                    if mins == 0xffff {
                        "unknown (0xffff)".into()
                    } else {
                        mins.to_string()
                    },
                ));
            }
            if let Some(x) = b(3) {
                fields.push(("charging", format!("{x:#04x} (tentative)")));
            }
            ("battery", Known)
        }
        (31, 0) => {
            fields.push(("version", String::from_utf8_lossy(p).into_owned()));
            ("modes block version", Tentative)
        }
        (31, 1) => ("get all modes (session marker)", Known),
        (31, 2) => {
            if p.len() >= 7 {
                fields.push(("presets", p[0].to_string()));
                fields.push(("custom-slots", p[1].to_string()));
                fields.push(("custom-slot-mask", format!("{:#04x}", p[5])));
                fields.push(("byte6", format!("{:#04x} (unknown)", p[6])));
            }
            ("mode slot capabilities", Tentative)
        }
        (31, 3) => {
            match b(0) {
                Some(0xff) => fields.push(("mode", "none active (custom settings)".into())),
                Some(i) => fields.push(("mode", format!("slot {i}"))),
                None => {}
            }
            ("current mode", Known)
        }
        (31, 6) => {
            if let Some(m) = parse_mode_config_full(p) {
                fields.push(("slot", m.id.to_string()));
                fields.push(("name", m.name.clone()));
                fields.push(("icon", format!("{:#04x}", m.vendor_icon)));
                fields.push(("preset", m.preset.to_string()));
                if let Some(s) = m.overrides {
                    fields.push((
                        "settings",
                        format!(
                            "cnc {} auto {} spatial {} wind {} anc {}",
                            s.cnc, s.auto_cnc as u8, s.spatial, s.wind_block as u8, s.anc_on as u8
                        ),
                    ));
                }
                if p.len() >= 44 {
                    fields.push((
                        "flags",
                        format!("custom {} configured {} enabled {}", p[3], p[4], p[5]),
                    ));
                    fields.push(("mask", format!("{:#04x} (mutability bitmask)", p[41])));
                    let reserved = p.get(45).map(|b| format!("{b:02x}")).unwrap_or_default();
                    let extra = p.get(48..).map(hex_bytes).unwrap_or_default();
                    fields.push((
                        "tail",
                        format!("{} .. {} {}", hex_bytes(&p[38..41]), reserved, extra)
                            .trim_end()
                            .to_string(),
                    ));
                }
            } else if let Some(i) = b(0) {
                fields.push(("slot", format!("{i} (empty)")));
            }
            ("mode slot config", Known)
        }
        (31, 8) => {
            if p.len() >= 3 {
                fields.push(("slots", p[0].to_string()));
                fields.push(("configured-mask", format!("{:#04x}", p[2])));
            }
            ("mode slot usage", Tentative)
        }
        (31, 10) => {
            if let Some(a) = AudioSettings::parse(p) {
                fields.push((
                    "settings",
                    format!(
                        "cnc {} auto {} spatial {} wind {} anc {}",
                        a.cnc, a.auto_cnc as u8, a.spatial, a.wind_block as u8, a.anc_on as u8
                    ),
                ));
            }
            ("audio settings", Known)
        }
        (31, 11) => {
            if let Some(x) = b(0) {
                fields.push(("mask", format!("{x:#04x} (matches configured slots)")));
            }
            ("mode cycle / favourites?", Unknown)
        }
        _ => ("unknown", Unknown),
    };
    Decoded {
        name,
        confidence,
        fields,
    }
}

pub fn render_frame(f: &Frame) -> String {
    let d = decode_frame(f);
    let conf = match d.confidence {
        Confidence::Known => "",
        Confidence::Tentative => " [tentative]",
        Confidence::Unknown => " [unknown]",
    };
    let fields = d
        .fields
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("  ");
    format!(
        "[{:>2}.{:<2}] {:<10} {}{}{}{}\n        raw: {}",
        f.fblock,
        f.func,
        op_name(f.op),
        d.name,
        conf,
        if fields.is_empty() { "" } else { "  " },
        fields,
        if f.payload.is_empty() {
            "(empty)".to_string()
        } else {
            hex_bytes(&f.payload)
        }
    )
}

#[derive(Debug, Clone)]
struct EqBandRaw {
    id: u8,
    min: i8,
    max: i8,
    value: i8,
}

impl EqBandRaw {
    fn key(&self) -> String {
        match self.id {
            0 => "bass".to_string(),
            1 => "mid".to_string(),
            2 => "treble".to_string(),
            n => format!("band{n}"),
        }
    }

    fn label(&self) -> String {
        match self.id {
            0 => "bass".to_string(),
            1 => "mid".to_string(),
            2 => "treble".to_string(),
            n => format!("band {n}"),
        }
    }

    fn freq_hz(&self) -> Option<u32> {
        match self.id {
            0 => Some(100),
            1 => Some(1000),
            2 => Some(8000),
            _ => None,
        }
    }
}

/// Sans-IO Bose BMAP session.
pub struct BoseBmapSession {
    product_hint: String,
    product_id: Option<u16>,
    active_codec: Option<String>,
    firmware: String,
    product_name: String,
    battery: Option<u8>,
    battery_minutes: Option<u16>,
    charging: Option<bool>,
    mode_idx: Option<u8>,
    mode_custom: bool,
    modes: Vec<ListeningModeItem>,
    mode_meta: BTreeMap<u8, ModeSlotMeta>,
    cnc: Option<u8>,
    cnc_max: u8,
    audio: Option<AudioSettings>,
    sidetone: Option<u8>,
    multipoint: Option<bool>,
    auto_pause: Option<bool>,
    eq: Vec<EqBandRaw>,
    rx_buf: Vec<u8>,
    dump: Vec<String>,
    pending_tx: VecDeque<((u8, u8), OutgoingPacket)>,
    in_flight_addr: Option<(u8, u8)>,
    in_flight_since: Option<Instant>,
    pending_audio_write: bool,
    ready: bool,
}

impl BoseBmapSession {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        let product_hint = desc
            .product_id
            .and_then(product_name)
            .map(str::to_string)
            .unwrap_or_else(|| desc.name.clone());
        Self {
            product_hint,
            product_id: desc.product_id,
            active_codec: desc.active_codec.clone(),
            firmware: String::new(),
            product_name: String::new(),
            battery: desc.standard_battery,
            battery_minutes: None,
            charging: None,
            mode_idx: None,
            mode_custom: false,
            modes: Vec::new(),
            mode_meta: BTreeMap::new(),
            cnc: None,
            cnc_max: 10,
            audio: None,
            sidetone: None,
            multipoint: None,
            auto_pause: None,
            eq: Vec::new(),
            rx_buf: Vec::new(),
            dump: Vec::new(),
            pending_tx: VecDeque::new(),
            in_flight_addr: None,
            in_flight_since: None,
            pending_audio_write: false,
            ready: false,
        }
    }

    fn enqueue_probes(&mut self, items: Vec<((u8, u8), OutgoingPacket)>) -> Vec<OutgoingPacket> {
        if self
            .in_flight_since
            .is_some_and(|t| t.elapsed() >= PROBE_IN_FLIGHT_TIMEOUT)
        {
            self.in_flight_addr = None;
            self.in_flight_since = None;
        }
        for item in items {
            if self.pending_tx.len() >= MAX_PENDING_TX {
                break;
            }
            self.pending_tx.push_back(item);
        }
        if self.in_flight_addr.is_none() {
            if let Some((addr, pkt)) = self.pending_tx.pop_front() {
                self.in_flight_addr = Some(addr);
                self.in_flight_since = Some(Instant::now());
                return vec![pkt];
            }
        }
        Vec::new()
    }

    fn advance_after_reply(&mut self) -> Vec<OutgoingPacket> {
        self.in_flight_addr = None;
        self.in_flight_since = None;
        if let Some((addr, pkt)) = self.pending_tx.pop_front() {
            self.in_flight_addr = Some(addr);
            self.in_flight_since = Some(Instant::now());
            vec![pkt]
        } else {
            Vec::new()
        }
    }

    fn ensure_preset_modes(&mut self) {
        if self.modes.is_empty() && self.mode_idx.is_none() && !self.mode_custom {
            return;
        }
        for (idx, name, icon_kind) in PRESET_MODES {
            if !self.modes.iter().any(|m| m.id == idx) {
                self.modes.push(ListeningModeItem {
                    id: idx,
                    name: name.to_string(),
                    preset: true,
                    icon_kind,
                    vendor_icon: 0,
                    overrides: None,
                });
            }
        }
        self.modes.sort_by_key(|m| m.id);
        self.modes.dedup_by_key(|m| m.id);
    }

    fn absorb(&mut self, f: &Frame) -> bool {
        if f.op == OP_ERROR {
            return false;
        }
        let p = &f.payload;
        match f.addr() {
            addr::FIRMWARE if !p.is_empty() => {
                self.firmware = String::from_utf8_lossy(p).into_owned();
                self.ready = true;
                true
            }
            addr::PRODUCT_NAME if p.len() > 1 => {
                self.product_name = String::from_utf8_lossy(&p[1..]).into_owned();
                self.ready = true;
                true
            }
            addr::BATTERY if !p.is_empty() => {
                self.battery = Some(p[0].min(100));
                if p.len() >= 3 {
                    let mins = u16::from_be_bytes([p[1], p[2]]);
                    self.battery_minutes = (mins != 0xffff).then_some(mins);
                }
                if let Some(&chg) = p.get(3) {
                    self.charging = Some(chg != 0);
                }
                self.ready = true;
                true
            }
            addr::CNC if p.len() >= 2 => {
                self.cnc_max = p[0].saturating_sub(1).max(1);
                self.cnc = Some(p[1]);
                self.ready = true;
                true
            }
            addr::AUDIO_SETTINGS => {
                if let Some(a) = AudioSettings::parse(p) {
                    self.cnc = Some(a.cnc);
                    self.audio = Some(a);
                    self.pending_audio_write = false;
                    self.ready = true;
                    true
                } else {
                    false
                }
            }
            addr::CURRENT_MODE if f.op == OP_STATUS && !p.is_empty() => {
                let idx = p[0];
                if idx == 0xff {
                    self.mode_idx = None;
                    self.mode_custom = true;
                } else {
                    let mode_changed = self.mode_custom || self.mode_idx != Some(idx);
                    self.mode_idx = Some(idx);
                    self.mode_custom = false;
                    if mode_changed {
                        if let Some(slot_meta) = self.mode_meta.get(&idx).cloned() {
                            self.apply_mode_overrides(&slot_meta);
                        }
                    }
                }
                self.ensure_preset_modes();
                self.ready = true;
                true
            }
            addr::MODE_CONFIG if f.op == OP_STATUS => {
                if let Some((m, meta)) = parse_mode_config_with_meta(p) {
                    if !m.preset && m.name.is_empty() {
                        return false;
                    }
                    let id = m.id;
                    if let Some(slot_meta) = meta {
                        if !self.mode_custom && self.mode_idx == Some(id) {
                            self.apply_mode_overrides(&slot_meta);
                            self.pending_audio_write = false;
                        }
                        self.mode_meta.insert(id, slot_meta);
                    }
                    if let Some(existing) = self.modes.iter_mut().find(|x| x.id == id) {
                        *existing = m;
                    } else {
                        self.modes.push(m);
                    }
                    self.ensure_preset_modes();
                    self.ready = true;
                    true
                } else {
                    false
                }
            }
            addr::SIDETONE if p.len() >= 2 => {
                self.sidetone = Some(p[1]);
                self.ready = true;
                true
            }
            addr::MULTIPOINT if !p.is_empty() => {
                self.multipoint = Some(p[0] & 1 != 0);
                self.ready = true;
                true
            }
            addr::AUTO_PAUSE if !p.is_empty() => {
                self.auto_pause = Some(p[0] != 0);
                self.ready = true;
                true
            }
            addr::EQ if p.len() >= 4 => {
                let mut bands = Vec::new();
                for c in p.chunks_exact(4) {
                    bands.push(EqBandRaw {
                        min: c[0] as i8,
                        max: c[1] as i8,
                        value: c[2] as i8,
                        id: c[3],
                    });
                }
                if !bands.is_empty() {
                    self.eq = bands;
                    self.ready = true;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn apply_mode_overrides(&mut self, slot_meta: &ModeSlotMeta) {
        let ov = slot_meta.overrides;
        self.cnc = Some(ov.cnc);
        let mut next = self.audio.unwrap_or(AudioSettings {
            cnc: ov.cnc,
            auto_cnc: ov.auto_cnc,
            spatial: ov.spatial,
            wind_block: ov.wind_block,
            anc_on: ov.anc_on,
        });
        next.cnc = ov.cnc;
        next.auto_cnc = ov.auto_cnc;
        if slot_meta.has_spatial {
            next.spatial = ov.spatial;
        }
        if slot_meta.has_wind_block {
            next.wind_block = ov.wind_block;
        }
        if slot_meta.has_anc_toggle {
            next.anc_on = ov.anc_on;
        }
        self.audio = Some(next);
    }

    fn active_mode_meta(&self) -> Option<(u8, &ModeSlotMeta)> {
        if self.mode_custom {
            return None;
        }
        let id = self.mode_idx?;
        self.mode_meta.get(&id).map(|m| (id, m))
    }

    fn has_anc_toggle_device(&self) -> bool {
        self.mode_meta.values().any(|m| m.has_anc_toggle)
    }

    fn build_audio_update(
        &mut self,
        mutability_bit: u8,
        require_mutable: bool,
        field_label: &str,
        f: impl FnOnce(&mut AudioSettings),
    ) -> Result<Vec<OutgoingPacket>> {
        let Some(mut s) = self.audio else {
            bail!("audio settings not received from headset yet");
        };
        let active = self.active_mode_meta().map(|(id, m)| (id, m.clone()));
        if let Some((mode_id, meta)) = active {
            if meta.is_mutable(mutability_bit) {
                f(&mut s);
                self.audio = Some(s);
                self.cnc = Some(s.cnc);
                self.pending_audio_write = true;
                return Ok(vec![
                    OutgoingPacket::rfcomm(
                        packet(
                            addr::MODE_CONFIG,
                            OP_SETGET,
                            &meta.build_setget_payload(mode_id, &s),
                        ),
                        false,
                    ),
                    OutgoingPacket::rfcomm(packet(addr::AUDIO_SETTINGS, OP_GET, &[]), false),
                ]);
            }
            if require_mutable {
                bail!("{field_label} is not available in this mode");
            }
        }
        f(&mut s);
        self.audio = Some(s);
        self.cnc = Some(s.cnc);
        self.pending_audio_write = true;
        Ok(vec![OutgoingPacket::rfcomm(
            packet(addr::AUDIO_SETTINGS, OP_SETGET, &s.build()),
            false,
        )])
    }

    fn build_settings(&self) -> Vec<Setting> {
        let mut out = Vec::new();
        if let Some(cnc) = self.cnc {
            let max = i64::from(self.cnc_max);
            let strength = max - i64::from(cnc.min(self.cnc_max));
            out.push(Setting {
                key: "anc-level".into(),
                label: "Noise cancelling level".into(),
                description: Some(
                    "How much outside sound is blocked, from full ambient to maximum noise cancelling."
                        .into(),
                ),
                group: "Noise control".into(),
                kind: SettingKind::Range {
                    min: 0,
                    max,
                    step: 1,
                    unit: None,
                    min_label: Some("ambient".into()),
                    max_label: Some("max".into()),
                },
                value: SettingValue::Int(strength),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(a) = self.audio {
            let active_meta = self.active_mode_meta().map(|(_, m)| m);
            let anc_toggle_supported = self.has_anc_toggle_device();
            let anc_blocked = active_meta
                .filter(|m| m.has_anc_toggle && !m.is_mutable(ModeSlotMeta::MUT_ANC_TOGGLE))
                .map(|_| "Noise cancelling cannot be turned off in this mode.".to_string());
            let auto_cnc_blocked =
                if active_meta.is_some_and(|m| !m.is_mutable(ModeSlotMeta::MUT_AUTO_CNC)) {
                    Some("ActiveSense is only available in Aware mode.".to_string())
                } else if anc_toggle_supported && !a.anc_on {
                    Some("Turn on Noise cancelling to use ActiveSense.".to_string())
                } else {
                    None
                };
            let wind_blocked =
                if active_meta.is_some_and(|m| !m.is_mutable(ModeSlotMeta::MUT_WIND_BLOCK)) {
                    Some("Wind block is not available in this mode.".to_string())
                } else if anc_toggle_supported && !a.anc_on {
                    Some("Turn on Noise cancelling to use Wind block.".to_string())
                } else {
                    None
                };
            out.push(Setting {
                key: "anc".into(),
                label: "Noise cancelling".into(),
                description: Some("Enable or disable active noise cancellation.".into()),
                group: "Noise control".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(a.anc_on),
                writable: anc_blocked.is_none(),
                blocked_reason: anc_blocked,
                echoed: true,
                needs_worn: false,
            });
            out.push(Setting {
                key: "auto-cnc".into(),
                label: "ActiveSense".into(),
                description: Some(
                    "Automatically dampen sudden loud noise while in Aware mode.".into(),
                ),
                group: "Noise control".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(a.auto_cnc),
                writable: auto_cnc_blocked.is_none(),
                blocked_reason: auto_cnc_blocked,
                echoed: true,
                needs_worn: false,
            });
            out.push(Setting {
                key: "wind-block".into(),
                label: "Wind block".into(),
                description: Some("Reduce wind noise through the external microphones.".into()),
                group: "Noise control".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(a.wind_block),
                writable: wind_blocked.is_none(),
                blocked_reason: wind_blocked,
                echoed: true,
                needs_worn: false,
            });
            out.push(Setting {
                key: "spatial".into(),
                label: "Immersive audio".into(),
                description: Some(
                    "Soundstage anchored in front of you (Still) or moving with your head (Motion)."
                        .into(),
                ),
                group: "Sound".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("off", "Off"),
                        ChoiceOption::new("room", "Still (Room)"),
                        ChoiceOption::new("head", "Motion (Head)"),
                    ],
                },
                value: SettingValue::Text(spatial_name(a.spatial).to_string()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(s) = self.sidetone {
            out.push(Setting {
                key: "sidetone".into(),
                label: "Self voice (sidetone)".into(),
                description: Some("How loudly you hear your own voice during calls.".into()),
                group: "Calls".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("off", "Off"),
                        ChoiceOption::new("low", "Low"),
                        ChoiceOption::new("medium", "Medium"),
                        ChoiceOption::new("high", "High"),
                    ],
                },
                value: SettingValue::Text(sidetone_name(s).to_string()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(m) = self.multipoint {
            out.push(Setting {
                key: "multipoint".into(),
                label: "Multipoint connection".into(),
                description: Some(
                    "Stay connected to two Bluetooth devices at the same time.".into(),
                ),
                group: "Connection".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(m),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(ap) = self.auto_pause {
            out.push(Setting {
                key: "auto-pause".into(),
                label: "On-head auto-pause".into(),
                description: Some(
                    "Pause playback automatically when taking the headphones off.".into(),
                ),
                group: "Controls".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(ap),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(mins) = self.battery_minutes {
            let hours = mins / 60;
            let rem = mins % 60;
            out.push(Setting {
                key: "battery-remaining".into(),
                label: "Estimated listening time".into(),
                description: None,
                group: "Device".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(if hours > 0 {
                    format!("{hours}h {rem}m")
                } else {
                    format!("{rem}m")
                }),
                writable: false,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(pid) = self.product_id {
            if !is_verified(pid) {
                out.push(Setting {
                    key: "model-status".into(),
                    label: "Protocol verification".into(),
                    description: Some(
                        "This Bose model uses BMAP framing, but some function addresses may differ from QC Ultra 2nd Gen."
                            .into(),
                    ),
                    group: "Device".into(),
                    kind: SettingKind::Info,
                    value: SettingValue::Text(format!("unverified (0x{pid:04x})")),
                    writable: false,
                    blocked_reason: None,
                    echoed: true,
                    needs_worn: false,
                });
            }
        }
        out
    }

    fn build_eq(&self) -> Option<EqState> {
        if self.eq.is_empty() {
            return None;
        }
        Some(EqState {
            enabled: true,
            preset: None,
            presets: vec!["Flat".into(), "Bass boost".into(), "Treble boost".into()],
            bands: self
                .eq
                .iter()
                .map(|b| EqBand {
                    id: b.key(),
                    label: b.label(),
                    freq_hz: b.freq_hz(),
                    min_db: f32::from(b.min),
                    max_db: f32::from(b.max),
                    step_db: 1.0,
                    value_db: f32::from(b.value),
                })
                .collect(),
            writable: true,
        })
    }
}

impl ProtocolSession for BoseBmapSession {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::BoseBmap
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        self.pending_tx.clear();
        self.in_flight_addr = None;
        self.in_flight_since = None;
        // Send probes 1-in-flight so the reader loop starts immediately and multi-frame
        // GET_ALL_MODES runs after single-frame GET queries finish.
        let mut probes: Vec<((u8, u8), OutgoingPacket)> = [
            addr::BATTERY,
            addr::FIRMWARE,
            addr::PRODUCT_NAME,
            addr::CURRENT_MODE,
            addr::CNC,
            addr::AUDIO_SETTINGS,
            addr::EQ,
            addr::SIDETONE,
            addr::MULTIPOINT,
            addr::AUTO_PAUSE,
        ]
        .into_iter()
        .map(|a| (a, OutgoingPacket::simple(packet(a, OP_GET, &[]))))
        .collect();
        probes.push((
            addr::GET_ALL_MODES,
            OutgoingPacket::rfcomm(packet(addr::GET_ALL_MODES, OP_START, &[]), true),
        ));
        self.enqueue_probes(probes)
    }

    fn refresh_packets(&mut self) -> Vec<OutgoingPacket> {
        let probes: Vec<((u8, u8), OutgoingPacket)> = [
            addr::BATTERY,
            addr::CURRENT_MODE,
            addr::CNC,
            addr::AUDIO_SETTINGS,
            addr::EQ,
            addr::SIDETONE,
            addr::MULTIPOINT,
            addr::AUTO_PAUSE,
        ]
        .into_iter()
        .map(|a| (a, OutgoingPacket::simple(packet(a, OP_GET, &[]))))
        .collect();
        self.enqueue_probes(probes)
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
        let mut last_error = None;
        let mut matched_in_flight = false;
        let mut need_audio_resync = false;
        for f in &frames {
            let line = render_frame(f);
            if self.dump.len() >= 256 {
                self.dump.remove(0);
            }
            self.dump.push(line.clone());
            decoded.push(line);
            if Some(f.addr()) == self.in_flight_addr
                && f.op != OP_PROCESSING
                && (f.addr() != addr::GET_ALL_MODES || f.op == OP_RESULT || f.op == OP_ERROR)
            {
                matched_in_flight = true;
            }
            if f.op == OP_ERROR {
                let code = f.payload.first().copied().unwrap_or(0);
                // Ignore unsupported feature errors silently during probing; record serious ones.
                if !matches!(code, 3 | 4) {
                    last_error = Some(format!(
                        "device error at [{}.{}]: {} ({code})",
                        f.fblock,
                        f.func,
                        error_name(code)
                    ));
                    if matches!(f.addr(), addr::AUDIO_SETTINGS | addr::MODE_CONFIG)
                        && self.pending_audio_write
                    {
                        self.pending_audio_write = false;
                        need_audio_resync = true;
                    }
                }
            } else if self.absorb(f) {
                changed = true;
            }
        }
        if !matched_in_flight
            && self
                .in_flight_since
                .is_some_and(|t| t.elapsed() >= PROBE_IN_FLIGHT_TIMEOUT)
        {
            matched_in_flight = true;
        }
        let mut outgoing = if matched_in_flight {
            self.advance_after_reply()
        } else {
            Vec::new()
        };
        if need_audio_resync {
            outgoing.extend(self.enqueue_probes(vec![
                (
                    addr::CURRENT_MODE,
                    OutgoingPacket::simple(packet(addr::CURRENT_MODE, OP_GET, &[])),
                ),
                (
                    addr::AUDIO_SETTINGS,
                    OutgoingPacket::simple(packet(addr::AUDIO_SETTINGS, OP_GET, &[])),
                ),
            ]));
        }
        FeedOutcome {
            state_changed: changed,
            outgoing,
            decoded_frames: decoded,
            error: last_error,
        }
    }

    fn state(&self) -> DeviceState {
        let product = if !self.product_name.is_empty() {
            self.product_name.clone()
        } else if !self.product_hint.is_empty() {
            self.product_hint.clone()
        } else {
            "Bose Headset".into()
        };
        let form_factor = if self.product_id.map(is_earbuds).unwrap_or(false) {
            FormFactor::Earbuds
        } else {
            FormFactor::Headphones
        };
        let battery_parts = self
            .battery
            .map(|level| {
                vec![BatteryPart {
                    name: if form_factor == FormFactor::Earbuds {
                        "earbuds".into()
                    } else {
                        "headphones".into()
                    },
                    level,
                    charging: self.charging.unwrap_or(false),
                }]
            })
            .unwrap_or_default();
        DeviceState {
            protocol: ProtocolId::BoseBmap,
            vendor: "Bose".into(),
            product,
            model_id: self.product_id.map(|p| format!("0x{p:04x}")),
            firmware: (!self.firmware.is_empty()).then(|| self.firmware.clone()),
            form_factor,
            battery: self.battery,
            battery_parts,
            wear: None,
            active_mode_id: self.mode_idx,
            mode_custom: self.mode_custom,
            modes: self.modes.clone(),
            cnc: self.cnc,
            cnc_max: self.cnc_max,
            anc_on: self.audio.map(|a| a.anc_on),
            auto_cnc: self.audio.map(|a| a.auto_cnc),
            spatial: self.audio.map(|a| a.spatial),
            wind_block: self.audio.map(|a| a.wind_block),
            sidetone: self.sidetone,
            multipoint: self.multipoint,
            auto_pause: self.auto_pause,
            eq: self.build_eq(),
            settings: self.build_settings(),
            active_codec: self.active_codec.clone(),
            ready: self.ready,
        }
    }

    fn build_command(&mut self, cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>> {
        match cmd {
            DeviceCommand::SetMode { id } => {
                self.mode_idx = Some(*id);
                self.mode_custom = false;
                Ok(vec![
                    OutgoingPacket::rfcomm(packet(addr::CURRENT_MODE, OP_START, &[*id, 0]), false),
                    OutgoingPacket::rfcomm(packet(addr::CURRENT_MODE, OP_GET, &[]), false),
                    OutgoingPacket::rfcomm(packet(addr::AUDIO_SETTINGS, OP_GET, &[]), false),
                ])
            }
            DeviceCommand::SetCnc { raw_level } => {
                if *raw_level > self.cnc_max {
                    bail!("noise cancelling level must be 0..={}", self.cnc_max);
                }
                let raw = *raw_level;
                self.build_audio_update(
                    ModeSlotMeta::MUT_CNC,
                    false,
                    "Noise cancelling level",
                    |a| a.cnc = raw,
                )
            }
            DeviceCommand::SetAnc { enabled } => {
                let on = *enabled;
                let require_mutable = self
                    .active_mode_meta()
                    .is_some_and(|(_, m)| m.has_anc_toggle);
                self.build_audio_update(
                    ModeSlotMeta::MUT_ANC_TOGGLE,
                    require_mutable,
                    "Noise cancelling",
                    |a| a.anc_on = on,
                )
            }
            DeviceCommand::SetSpatial { level } => {
                if *level > 2 {
                    bail!("spatial level must be 0 (off), 1 (room), or 2 (head)");
                }
                let s = *level;
                self.build_audio_update(ModeSlotMeta::MUT_SPATIAL, false, "Immersive audio", |a| {
                    a.spatial = s
                })
            }
            DeviceCommand::SetWindBlock { enabled } => {
                let on = *enabled;
                if self
                    .active_mode_meta()
                    .is_some_and(|(_, m)| !m.is_mutable(ModeSlotMeta::MUT_WIND_BLOCK))
                {
                    bail!("Wind block is not available in this mode");
                }
                if on && self.has_anc_toggle_device() && self.audio.is_some_and(|a| !a.anc_on) {
                    bail!("turn on Noise cancelling to use Wind block");
                }
                self.build_audio_update(ModeSlotMeta::MUT_WIND_BLOCK, true, "Wind block", |a| {
                    a.wind_block = on
                })
            }
            DeviceCommand::SetSidetone { level } => {
                if *level > 3 {
                    bail!("sidetone must be 0..=3");
                }
                self.sidetone = Some(*level);
                Ok(vec![OutgoingPacket::rfcomm(
                    packet(addr::SIDETONE, OP_SETGET, &[1, *level]),
                    false,
                )])
            }
            DeviceCommand::SetMultipoint { enabled } => {
                self.multipoint = Some(*enabled);
                Ok(vec![OutgoingPacket::rfcomm(
                    packet(addr::MULTIPOINT, OP_SETGET, &[*enabled as u8]),
                    false,
                )])
            }
            DeviceCommand::SetAutoPause { enabled } => {
                self.auto_pause = Some(*enabled);
                Ok(vec![OutgoingPacket::rfcomm(
                    packet(addr::AUTO_PAUSE, OP_SETGET, &[*enabled as u8]),
                    false,
                )])
            }
            DeviceCommand::SetEqBand { band_id, value_db } => {
                if !value_db.is_finite() {
                    bail!("EQ value must be finite");
                }
                let band_num: u8 = match band_id.to_ascii_lowercase().as_str() {
                    "bass" | "0" => 0,
                    "mid" | "1" => 1,
                    "treble" | "2" => 2,
                    other => other
                        .strip_prefix("band")
                        .and_then(|s| s.parse().ok())
                        .with_context(|| format!("unknown Bose EQ band '{band_id}'"))?,
                };
                let v = value_db.round() as i32;
                if !(-10..=10).contains(&v) {
                    bail!("EQ values must be within -10..=10");
                }
                let val_i8 = v as i8;
                if let Some(b) = self.eq.iter_mut().find(|b| b.id == band_num) {
                    b.value = val_i8;
                }
                Ok(vec![OutgoingPacket::rfcomm(
                    packet(addr::EQ, OP_SETGET, &[val_i8 as u8, band_num]),
                    false,
                )])
            }
            DeviceCommand::SetEqAll { values_db } => {
                if values_db.len() != 3 {
                    bail!("Bose EQ expects 3 bands (bass, mid, treble)");
                }
                let mut validated = [0i8; 3];
                for (idx, val) in values_db.iter().enumerate() {
                    if !val.is_finite() {
                        bail!("EQ values must be finite");
                    }
                    let v = val.round() as i32;
                    if !(-10..=10).contains(&v) {
                        bail!("EQ values must be within -10..=10");
                    }
                    validated[idx] = v as i8;
                }
                let mut pkts = Vec::with_capacity(3);
                for (idx, val_i8) in validated.into_iter().enumerate() {
                    if let Some(b) = self.eq.iter_mut().find(|b| b.id == idx as u8) {
                        b.value = val_i8;
                    }
                    pkts.push(OutgoingPacket::rfcomm(
                        packet(addr::EQ, OP_SETGET, &[val_i8 as u8, idx as u8]),
                        false,
                    ));
                }
                Ok(pkts)
            }
            DeviceCommand::SetSetting { key, value } => match key.as_str() {
                "anc-level" => {
                    let strength: u8 = value.trim().parse().with_context(|| {
                        format!("anc-level takes 0..={}, got '{value}'", self.cnc_max)
                    })?;
                    if strength > self.cnc_max {
                        bail!("anc-level takes 0..={}, got '{value}'", self.cnc_max);
                    }
                    let raw = self.cnc_max.saturating_sub(strength);
                    self.build_command(&DeviceCommand::SetCnc { raw_level: raw })
                }
                "anc" => self.build_command(&DeviceCommand::SetAnc {
                    enabled: parse_bool(value)?,
                }),
                "auto-cnc" => {
                    let on = parse_bool(value)?;
                    if self
                        .active_mode_meta()
                        .is_some_and(|(_, m)| !m.is_mutable(ModeSlotMeta::MUT_AUTO_CNC))
                    {
                        bail!("ActiveSense is not available in this mode");
                    }
                    if on && self.has_anc_toggle_device() && self.audio.is_some_and(|a| !a.anc_on) {
                        bail!("turn on Noise cancelling to use ActiveSense");
                    }
                    self.build_audio_update(ModeSlotMeta::MUT_AUTO_CNC, true, "ActiveSense", |a| {
                        a.auto_cnc = on
                    })
                }
                "wind-block" | "wind" => self.build_command(&DeviceCommand::SetWindBlock {
                    enabled: parse_bool(value)?,
                }),
                "spatial" => {
                    let level = spatial_value(value).with_context(|| {
                        format!("spatial takes off, room, or head; got '{value}'")
                    })?;
                    self.build_command(&DeviceCommand::SetSpatial { level })
                }
                "sidetone" => {
                    let level = sidetone_value(value).with_context(|| {
                        format!("sidetone takes off, low, medium, or high; got '{value}'")
                    })?;
                    self.build_command(&DeviceCommand::SetSidetone { level })
                }
                "multipoint" => self.build_command(&DeviceCommand::SetMultipoint {
                    enabled: parse_bool(value)?,
                }),
                "auto-pause" | "autopause" => self.build_command(&DeviceCommand::SetAutoPause {
                    enabled: parse_bool(value)?,
                }),
                "mode" => {
                    let q = value.trim().to_ascii_lowercase();
                    let id = self
                        .modes
                        .iter()
                        .find(|m| m.name.to_ascii_lowercase() == q)
                        .map(|m| m.id)
                        .or_else(|| {
                            PRESET_MODES
                                .iter()
                                .find(|(_, n, _)| *n == q)
                                .map(|(i, _, _)| *i)
                        })
                        .with_context(|| format!("unknown Bose mode '{value}'"))?;
                    self.build_command(&DeviceCommand::SetMode { id })
                }
                _ => bail!("Bose headsets have no writable setting '{key}'"),
            },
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
    fn sans_io_session_parses_full_qc_ultra_2_status_and_eq() {
        let desc = DeviceDescriptor {
            name: "Bose QC Ultra".into(),
            vendor_id: Some(VENDOR_ID),
            product_id: Some(0x4082),
            service_uuids: vec![BMAP_UUID.into()],
            ..Default::default()
        };
        let matched = detect(&desc).unwrap();
        assert!(matched.verified);
        assert_eq!(matched.protocol, ProtocolId::BoseBmap);
        assert!(
            matches!(matched.channel, ChannelSpec::Rfcomm { ref uuid, .. } if uuid == SPP_UUID),
            "Bose BMAP must connect over Standard SPP, not Apple iAP2"
        );

        let mut s = BoseBmapSession::new(&desc);
        let first = s.initial_packets();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].bytes, packet(addr::BATTERY, OP_GET, &[]));

        // Reply to BATTERY advances to FIRMWARE; OP_ERROR on FIRMWARE advances to PRODUCT_NAME.
        let r_bat = s.feed_bytes(&packet(addr::BATTERY, OP_STATUS, &[82, 0x03, 0x20, 0]));
        assert_eq!(r_bat.outgoing.len(), 1);
        assert_eq!(r_bat.outgoing[0].bytes, packet(addr::FIRMWARE, OP_GET, &[]));
        let r_err = s.feed_bytes(&packet(addr::FIRMWARE, OP_ERROR, &[4]));
        assert_eq!(r_err.outgoing.len(), 1);
        assert_eq!(
            r_err.outgoing[0].bytes,
            packet(addr::PRODUCT_NAME, OP_GET, &[])
        );

        let mut wire = Vec::new();
        wire.extend(packet(addr::FIRMWARE, OP_STATUS, b"10.12.1"));
        wire.extend(packet(addr::PRODUCT_NAME, OP_STATUS, b"\0QC Ultra 2"));
        wire.extend(packet(addr::CURRENT_MODE, OP_STATUS, &[0]));
        wire.extend(packet(addr::CNC, OP_STATUS, &[11, 2, 3]));
        wire.extend(packet(addr::AUDIO_SETTINGS, OP_STATUS, &[2, 1, 2, 1, 1]));
        wire.extend(packet(addr::SIDETONE, OP_STATUS, &[1, 2, 0x0f]));
        wire.extend(packet(addr::MULTIPOINT, OP_STATUS, &[1]));
        wire.extend(packet(addr::AUTO_PAUSE, OP_STATUS, &[1]));
        wire.extend(packet(
            addr::EQ,
            OP_STATUS,
            &[
                (-10i8) as u8,
                10,
                3,
                0,
                (-10i8) as u8,
                10,
                0,
                1,
                (-10i8) as u8,
                10,
                (-2i8) as u8,
                2,
            ],
        ));

        // Feed in two fragmented chunks to test stream reassembly.
        let split = wire.len() / 2;
        let r1 = s.feed_bytes(&wire[..split]);
        let r2 = s.feed_bytes(&wire[split..]);
        assert!(r1.state_changed || r2.state_changed);

        let st = s.state();
        assert!(st.ready);
        assert_eq!(st.product, "QC Ultra 2");
        assert_eq!(st.firmware.as_deref(), Some("10.12.1"));
        assert_eq!(st.battery, Some(82));
        assert_eq!(st.anc_strength(), Some(8));
        assert_eq!(st.active_mode_name(), Some("quiet"));
        assert_eq!(st.spatial, Some(2));
        assert_eq!(st.wind_block, Some(true));
        assert_eq!(st.sidetone, Some(2));
        assert_eq!(st.multipoint, Some(true));
        assert_eq!(st.auto_pause, Some(true));

        let eq = st.eq.as_ref().unwrap();
        assert_eq!(eq.bands.len(), 3);
        assert_eq!(eq.bands[0].value_db, 3.0);
        assert_eq!(eq.bands[2].value_db, -2.0);

        // Generic settings expose Bose controls cleanly for uniform Metro UI & CLI.
        assert_eq!(st.setting("anc-level").unwrap().value, SettingValue::Int(8));
        assert_eq!(
            st.setting("spatial").unwrap().value,
            SettingValue::Text("head".into())
        );

        let eq_pkts = s
            .build_command(&DeviceCommand::SetEqBand {
                band_id: "bass".into(),
                value_db: 5.0,
            })
            .unwrap();
        assert_eq!(eq_pkts[0].bytes, packet(addr::EQ, OP_SETGET, &[5, 0]));

        let anc_pkts = s
            .build_command(&DeviceCommand::SetSetting {
                key: "anc-level".into(),
                value: "10".into(),
            })
            .unwrap();
        assert_eq!(
            anc_pkts[0].bytes,
            packet(addr::AUDIO_SETTINGS, OP_SETGET, &[0, 1, 2, 1, 1])
        );

        // Bose-branded car head unit with Android Auto UUID must not match BoseBmap.
        let bose_car = DeviceDescriptor {
            name: "Mazda Bose Audio".into(),
            service_uuids: vec![
                SPP_UUID.into(),
                "4de17a00-52cb-11e6-bdf4-0800200c9a66".into(),
            ],
            ..Default::default()
        };
        assert!(detect(&bose_car).is_none());

        // GET_ALL_MODES OP_PROCESSING does not prematurely advance in-flight; OP_RESULT does.
        let mut s2 = BoseBmapSession::new(&desc);
        s2.in_flight_addr = Some(addr::GET_ALL_MODES);
        s2.in_flight_since = Some(Instant::now());
        s2.pending_tx.push_back((
            addr::BATTERY,
            OutgoingPacket::simple(packet(addr::BATTERY, OP_GET, &[])),
        ));
        let proc_out = s2.feed_bytes(&packet(addr::GET_ALL_MODES, OP_PROCESSING, &[]));
        assert!(proc_out.outgoing.is_empty());
        let res_out = s2.feed_bytes(&packet(addr::GET_ALL_MODES, OP_RESULT, &[]));
        assert_eq!(res_out.outgoing.len(), 1);
        assert_eq!(
            res_out.outgoing[0].bytes,
            packet(addr::BATTERY, OP_GET, &[])
        );
    }

    fn make_mode_config_48(
        idx: u8,
        prompt: [u8; 2],
        name: &str,
        mutability_mask: u8,
        reserved_45: u8,
        s: AudioSettings,
    ) -> Vec<u8> {
        let mut p = vec![idx, prompt[0], prompt[1], 0, 1, 1];
        let mut name_buf = [0u8; 32];
        let nb = name.as_bytes();
        let copy_len = nb.len().min(31);
        name_buf[..copy_len].copy_from_slice(&nb[..copy_len]);
        p.extend_from_slice(&name_buf);
        p.extend_from_slice(&[
            0,
            0,
            0,
            mutability_mask,
            s.cnc,
            s.auto_cnc as u8,
            s.spatial,
            reserved_45,
            s.wind_block as u8,
            s.anc_on as u8,
        ]);
        assert_eq!(p.len(), 48);
        p
    }

    #[test]
    fn mode_config_parses_wind_and_anc_at_bytes_46_and_47_and_writes_activesense_via_mode_config() {
        let desc = DeviceDescriptor {
            name: "Bose QC Ultra".into(),
            vendor_id: Some(VENDOR_ID),
            product_id: Some(0x4082),
            service_uuids: vec![SPP_UUID.into()],
            ..Default::default()
        };
        let mut s = BoseBmapSession::new(&desc);
        // Aware mode (slot 1): cnc=10, auto_cnc=false, spatial=0, reserved_45=1, wind_block=false, anc_on=true
        // mutability_mask 0x1e = auto_cnc | spatial | wind_block | anc_toggle (cnc immutable)
        let aware = make_mode_config_48(
            1,
            [0x00, 0x02],
            "",
            0x1e,
            1,
            AudioSettings {
                cnc: 10,
                auto_cnc: false,
                spatial: 0,
                wind_block: false,
                anc_on: true,
            },
        );
        // Quiet mode (slot 0): auto_cnc NOT mutable (0x1d = cnc | spatial | wind_block | anc_toggle)
        let quiet = make_mode_config_48(
            0,
            [0x00, 0x01],
            "",
            0x1d,
            1,
            AudioSettings {
                cnc: 0,
                auto_cnc: false,
                spatial: 0,
                wind_block: true,
                anc_on: true,
            },
        );

        let mut wire = Vec::new();
        wire.extend(packet(addr::CURRENT_MODE, OP_STATUS, &[1]));
        wire.extend(packet(addr::AUDIO_SETTINGS, OP_STATUS, &[10, 0, 0, 0, 1]));
        wire.extend(packet(addr::MODE_CONFIG, OP_STATUS, &quiet));
        wire.extend(packet(addr::MODE_CONFIG, OP_STATUS, &aware));
        s.feed_bytes(&wire);

        let st = s.state();
        let aware_item = st.modes.iter().find(|m| m.id == 1).unwrap();
        let ov = aware_item.overrides.unwrap();
        // Byte 45 = 1 must NOT be mistaken for wind_block; byte 46 = 0 is wind_block and byte 47 = 1 is anc_on.
        assert!(!ov.wind_block);
        assert!(ov.anc_on);
        assert!(st.setting("auto-cnc").unwrap().writable);

        // Toggling ActiveSense ON in Aware mode must emit [31, 6] OP_SETGET (40-byte payload) + [31, 10] OP_GET.
        let pkts = s
            .build_command(&DeviceCommand::SetSetting {
                key: "auto-cnc".into(),
                value: "on".into(),
            })
            .unwrap();
        assert_eq!(pkts.len(), 2);
        let expected_payload = {
            let mut v = vec![1u8, 0x00, 0x02];
            v.resize(35, 0);
            v.extend_from_slice(&[10, 1, 0, 0, 1]);
            v
        };
        assert_eq!(expected_payload.len(), 40);
        assert_eq!(
            pkts[0].bytes,
            packet(addr::MODE_CONFIG, OP_SETGET, &expected_payload)
        );
        assert_eq!(pkts[1].bytes, packet(addr::AUDIO_SETTINGS, OP_GET, &[]));

        // Headset confirms via [31, 6] OP_STATUS with auto_cnc=true and wind_block=false.
        let aware_on = make_mode_config_48(
            1,
            [0x00, 0x02],
            "",
            0x1e,
            1,
            AudioSettings {
                cnc: 10,
                auto_cnc: true,
                spatial: 0,
                wind_block: false,
                anc_on: true,
            },
        );
        let out = s.feed_bytes(&packet(addr::MODE_CONFIG, OP_STATUS, &aware_on));
        assert!(out.state_changed);
        assert_eq!(s.state().auto_cnc, Some(true));

        // Switching to Quiet mode marks ActiveSense non-writable and rejects direct writes.
        s.feed_bytes(&packet(addr::CURRENT_MODE, OP_STATUS, &[0]));
        let quiet_st = s.state();
        let auto_setting = quiet_st.setting("auto-cnc").unwrap();
        assert!(!auto_setting.writable);
        assert!(auto_setting.blocked_reason.is_some());
        assert!(s
            .build_command(&DeviceCommand::SetSetting {
                key: "auto-cnc".into(),
                value: "on".into(),
            })
            .is_err());

        // OP_ERROR on MODE_CONFIG only triggers resync after a write, and a second OP_ERROR does not loop.
        let _ = s
            .build_command(&DeviceCommand::SetWindBlock { enabled: false })
            .unwrap();
        let err_out = s.feed_bytes(&packet(addr::MODE_CONFIG, OP_ERROR, &[6]));
        assert!(err_out.error.as_deref().unwrap().contains("InvalidData"));
        assert_eq!(
            err_out.outgoing[0].bytes,
            packet(addr::CURRENT_MODE, OP_GET, &[])
        );
        let next_resync = s.feed_bytes(&packet(addr::CURRENT_MODE, OP_STATUS, &[0]));
        assert_eq!(
            next_resync.outgoing[0].bytes,
            packet(addr::AUDIO_SETTINGS, OP_GET, &[])
        );
        // Error on the resync AUDIO_SETTINGS GET must NOT trigger another resync loop.
        let loop_err = s.feed_bytes(&packet(addr::AUDIO_SETTINGS, OP_ERROR, &[6]));
        assert!(loop_err.outgoing.is_empty());

        // Turning ANC off blocks ActiveSense and Wind Block in both saved and custom modes.
        s.feed_bytes(&packet(addr::CURRENT_MODE, OP_STATUS, &[1]));
        let _ = s
            .build_command(&DeviceCommand::SetAnc { enabled: false })
            .unwrap();
        let anc_off_st = s.state();
        assert!(!anc_off_st.setting("auto-cnc").unwrap().writable);
        assert!(!anc_off_st.setting("wind-block").unwrap().writable);
        assert!(s
            .build_command(&DeviceCommand::SetSetting {
                key: "auto-cnc".into(),
                value: "on".into(),
            })
            .is_err());
        s.feed_bytes(&packet(addr::CURRENT_MODE, OP_STATUS, &[0xff]));
        assert!(!s.state().setting("auto-cnc").unwrap().writable);

        // UTF-8 mode name truncation preserves valid UTF-8 boundary and NUL termination.
        let multi = format!("{}{}", "a".repeat(30), "é");
        assert_eq!(multi.len(), 32);
        let buf = sanitize_mode_name(multi.as_bytes());
        assert_eq!(buf[30], 0);
        assert_eq!(buf[31], 0);
        assert_eq!(std::str::from_utf8(&buf[..30]).unwrap(), "a".repeat(30));

        // Anc-toggle-only MODE_CONFIG payload width is 40 (never malformed 38 bytes).
        let anc_only_meta = ModeSlotMeta {
            prompt_bytes: [0, 2],
            raw_name: [0; 32],
            mutability_mask: 0x1f,
            has_spatial: false,
            has_wind_block: false,
            has_anc_toggle: true,
            overrides: ModeOverrides {
                cnc: 10,
                auto_cnc: false,
                spatial: 0,
                wind_block: false,
                anc_on: true,
            },
        };
        let p40 = anc_only_meta.build_setget_payload(
            1,
            &AudioSettings {
                cnc: 10,
                auto_cnc: true,
                spatial: 0,
                wind_block: false,
                anc_on: true,
            },
        );
        assert_eq!(p40.len(), 40);
        assert_eq!(p40[37], 0);
        assert_eq!(p40[38], 0);
        assert_eq!(p40[39], 1);
    }
}
