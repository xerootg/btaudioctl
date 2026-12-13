//! Apple Accessory Protocol (AAP) sans-IO adapter.
//!
//! Unifies every AAP capability from `btaudioctl` (40+ setting IDs, listening modes,
//! per-part battery, ear detection, rename, hearing-aid toggles, raw diagnostics)
//! with `gemstone`'s CAPod-derived encodings (Call Controls 0x24 short/long forms,
//! Charge Limit 0x3B, `needs_worn` and `echoed` flags).

use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    hex_bytes, parse_bool, BatteryPart, ChannelSpec, ChoiceOption, DeviceCommand, DeviceDescriptor,
    DeviceState, FeedOutcome, FormFactor, ListeningModeItem, ModeIconKind, OutgoingPacket,
    Placement, ProtocolId, ProtocolMatch, Setting, SettingKind, SettingValue, WearState,
};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;

pub const VENDOR_ID: u16 = 0x004c;
pub const UUIDS: [&str; 3] = [
    "74ec2172-0bad-4d01-8f77-997b2be0722a",
    "4715650b-5e9d-4ac2-b898-a4fc0aa5df78",
    "2a72e02b-7b99-778f-014d-ad0b7221ec74",
];
pub const PSM: u16 = 0x1001;

pub const HEADER: [u8; 4] = [0x04, 0x00, 0x04, 0x00];
pub const HANDSHAKE: [u8; 16] = [0, 0, 4, 0, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0];
pub const SET_FEATURES: [u8; 10] = [0x4d, 0x00, 0xff, 0, 0, 0, 0, 0, 0, 0];
pub const REQUEST_NOTIFICATIONS: [u8; 6] = [0x0f, 0x00, 0xff, 0xff, 0xff, 0xff];

pub mod op {
    pub const BATTERY: u16 = 0x0004;
    pub const EAR: u16 = 0x0006;
    pub const SETTING: u16 = 0x0009;
    pub const AUDIO_SOURCE: u16 = 0x000e;
    pub const RENAME: u16 = 0x001a;
    pub const INFO: u16 = 0x001d;
    pub const FEATURES_ACK: u16 = 0x002b;
    pub const CONNECTED: u16 = 0x002e;
    pub const CONVERSATION: u16 = 0x004b;
    pub const EQ: u16 = 0x0053;
}

pub const MODE_OFF: u8 = 1;
pub const MODE_ANC: u8 = 2;
pub const MODE_TRANSPARENCY: u8 = 3;
pub const MODE_ADAPTIVE: u8 = 4;

const MODES: [(u8, &str, ModeIconKind); 4] = [
    (MODE_OFF, "off", ModeIconKind::Off),
    (
        MODE_ANC,
        "noise cancellation",
        ModeIconKind::NoiseCancelling,
    ),
    (
        MODE_TRANSPARENCY,
        "transparency",
        ModeIconKind::Transparency,
    ),
    (MODE_ADAPTIVE, "adaptive", ModeIconKind::Adaptive),
];

const ID_LISTENING_MODE: u8 = 0x0d;
const ID_ALLOWED_MODES: u8 = 0x1a;

pub fn model_name(model: &str) -> Option<&'static str> {
    Some(match model {
        "A1523" | "A1722" => "AirPods",
        "A2032" | "A2031" => "AirPods (2nd generation)",
        "A2565" | "A2564" => "AirPods (3rd generation)",
        "A3053" | "A3050" | "A3054" => "AirPods 4",
        "A3056" | "A3055" | "A3057" => "AirPods 4 (ANC)",
        "A2084" | "A2083" => "AirPods Pro",
        "A2931" | "A2699" | "A2698" => "AirPods Pro 2",
        "A3047" | "A3048" | "A3049" => "AirPods Pro 2 (USB-C)",
        "A3063" | "A3064" | "A3065" => "AirPods Pro 3",
        "A2096" => "AirPods Max",
        "A3184" => "AirPods Max (USB-C)",
        _ => return None,
    })
}

fn is_over_ear(model: &str) -> bool {
    matches!(model, "A2096" | "A3184")
}

fn lacks_adaptive(model: &str) -> bool {
    matches!(model, "A2084" | "A2083" | "A2096" | "A3184")
}

pub fn detect(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let has_uuid = desc
        .service_uuids
        .iter()
        .any(|u| UUIDS.iter().any(|known| u.eq_ignore_ascii_case(known)));
    if !has_uuid {
        return None;
    }
    if let Some(vid) = desc.vendor_id {
        if vid != VENDOR_ID {
            return None;
        }
    }
    Some(ProtocolMatch {
        protocol: ProtocolId::AppleAap,
        channel: ChannelSpec::L2cap {
            psm: PSM,
            seqpacket: true,
        },
        verified: true,
        product_hint: (!desc.name.is_empty()).then(|| desc.name.clone()),
        note: None,
    })
}

pub fn protocol_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::AppleAap,
        transport_summary: "Bluetooth Classic L2CAP SEQPACKET on PSM `0x1001`".into(),
        detection_summary: format!("Vendor ID `0x{VENDOR_ID:04x}` + AAP service UUID"),
        verified_models: vec![
            "AirPods Pro 3 (`A3063`/`A3064`/`A3065`)".into(),
            "AirPods Pro / Pro 2 / AirPods 4 (ANC) / AirPods Max".into(),
        ],
        capabilities: vec![
            "Listening modes (Off, Noise cancellation, Transparency, Adaptive)".into(),
            "Per-part battery (left, right, case, charging) and ear detection".into(),
            "40+ AAP settings including call controls, charge limit, hearing aid, conversation awareness, stem gestures, and device rename".into(),
        ],
        notes: vec![
            "Settings are pushed by the device after the 3-packet handshake; writes are cached optimistically when not echoed.".into(),
            "Android 17 enforces PSM 128..255 on public L2CAP builder APIs, so Android uses the L2CAP fallback channel.".into(),
        ],
    }
}

#[derive(Clone, Copy)]
enum Enc {
    OnOff,
    Level {
        at: usize,
        min: u8,
        max: u8,
        unit: Option<&'static str>,
    },
    Pick {
        at: usize,
        options: &'static [(u8, &'static str, &'static str)],
    },
    Mask(&'static [(u8, &'static str, &'static str)]),
    DoubleOnOff,
    CallControls,
    Raw,
}

struct Def {
    id: u8,
    key: &'static str,
    label: &'static str,
    description: Option<&'static str>,
    group: &'static str,
    enc: Enc,
    echoed: bool,
    needs_worn: bool,
    note: Option<&'static str>,
}

const fn def(
    id: u8,
    key: &'static str,
    label: &'static str,
    description: &'static str,
    group: &'static str,
    enc: Enc,
) -> Def {
    Def {
        id,
        key,
        label,
        description: Some(description),
        group,
        enc,
        echoed: true,
        needs_worn: true,
        note: None,
    }
}

const fn raw(id: u8, key: &'static str, label: &'static str, group: &'static str) -> Def {
    Def {
        id,
        key,
        label,
        description: None,
        group,
        enc: Enc::Raw,
        echoed: true,
        needs_worn: false,
        note: Some("encoding not verified; read-only"),
    }
}

const NOISE: &str = "Noise control";
const CONTROLS: &str = "Controls";
const CALLS: &str = "Calls";
const CONNECTION: &str = "Connection";
const HEARING: &str = "Hearing";
const HEALTH: &str = "Health";
const CASE: &str = "Case and chimes";
const SIRI: &str = "Siri";

const HOLD_ACTIONS: &[(u8, &str, &str)] =
    &[(1, "noise-control", "Noise control"), (5, "siri", "Siri")];
const SPEEDS: &[(u8, &str, &str)] = &[
    (0, "default", "Default"),
    (1, "slower", "Slower"),
    (2, "slowest", "Slowest"),
];
const HOLD_DURATIONS: &[(u8, &str, &str)] = &[
    (0, "default", "Default"),
    (1, "shorter", "Shorter"),
    (2, "shortest", "Shortest"),
];
const SWIPE_SPEEDS: &[(u8, &str, &str)] = &[
    (0, "default", "Default"),
    (1, "longer", "Longer"),
    (2, "longest", "Longest"),
];
const MODE_FLAGS: &[(u8, &str, &str)] = &[
    (1, "off", "Off"),
    (2, "anc", "Noise cancellation"),
    (4, "transparency", "Transparency"),
    (8, "adaptive", "Adaptive"),
];
const MIC_MODES: &[(u8, &str, &str)] = &[
    (0, "auto", "Automatic"),
    (1, "right", "Always right"),
    (2, "left", "Always left"),
];
const CROWN: &[(u8, &str, &str)] = &[(2, "default", "Default"), (1, "reversed", "Reversed")];
const CALL_CONTROL_OPTIONS: &[(u8, &str, &str)] = &[
    (0, "mute-once", "One press mutes, two hang up"),
    (1, "hang-up-once", "One press hangs up, two mute"),
];

const DEFS: &[Def] = &[
    Def {
        id: ID_ALLOWED_MODES,
        key: "mode-cycle",
        label: "Modes in the noise control cycle",
        description: Some("Pressing and holding moves through these modes."),
        group: NOISE,
        enc: Enc::Mask(MODE_FLAGS),
        echoed: false,
        needs_worn: true,
        note: None,
    },
    Def {
        id: 0x34,
        key: "off-in-cycle",
        label: "Allow off in the cycle",
        description: Some("Whether noise control can be turned off."),
        group: NOISE,
        enc: Enc::OnOff,
        echoed: false,
        needs_worn: true,
        note: None,
    },
    Def {
        id: 0x2e,
        key: "adaptive-strength",
        label: "Adaptive noise strength",
        description: Some("How much outside noise adaptive mode filters out."),
        group: NOISE,
        enc: Enc::Level {
            at: 0,
            min: 0,
            max: 100,
            unit: Some("%"),
        },
        echoed: false,
        needs_worn: true,
        note: None,
    },
    def(
        0x1b,
        "one-bud-anc",
        "Noise cancelling with one bud",
        "Keep noise cancelling active while only one earbud is worn.",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x28,
        "conversation-awareness",
        "Conversation awareness",
        "Lower media volume and let voices in while you speak.",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x29,
        "loud-sound-reduction",
        "Loud sound reduction",
        "Dampen sudden loud sounds in transparency and adaptive modes.",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x26,
        "personalized-volume",
        "Personalized volume",
        "Adjust media volume automatically based on your surroundings.",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x16,
        "hold-right",
        "Press and hold (right)",
        "Action when holding the right stem.",
        CONTROLS,
        Enc::Pick {
            at: 0,
            options: HOLD_ACTIONS,
        },
    ),
    def(
        0x16,
        "hold-left",
        "Press and hold (left)",
        "Action when holding the left stem.",
        CONTROLS,
        Enc::Pick {
            at: 1,
            options: HOLD_ACTIONS,
        },
    ),
    def(
        0x17,
        "press-speed",
        "Press speed",
        "How fast double and triple presses must follow each other.",
        CONTROLS,
        Enc::Pick {
            at: 0,
            options: SPEEDS,
        },
    ),
    def(
        0x18,
        "hold-duration",
        "Press and hold duration",
        "How long a press and hold takes to trigger.",
        CONTROLS,
        Enc::Pick {
            at: 0,
            options: HOLD_DURATIONS,
        },
    ),
    def(
        0x25,
        "volume-swipe",
        "Volume control by swiping",
        "Swipe the stem to change volume.",
        CONTROLS,
        Enc::OnOff,
    ),
    def(
        0x23,
        "volume-swipe-speed",
        "Volume swipe speed",
        "Wait time between consecutive volume swipes.",
        CONTROLS,
        Enc::Pick {
            at: 0,
            options: SWIPE_SPEEDS,
        },
    ),
    def(
        0x1c,
        "crown-direction",
        "Digital Crown direction",
        "Rotation direction for volume up on AirPods Max.",
        CONTROLS,
        Enc::Pick {
            at: 0,
            options: CROWN,
        },
    ),
    raw(0x14, "single-press", "Single press", CONTROLS),
    raw(0x15, "double-press", "Double press", CONTROLS),
    raw(0x39, "stem-gestures", "Customised stem gestures", CONTROLS),
    raw(0x41, "buttons-disabled", "Button input disabled", CONTROLS),
    raw(0x05, "button-send-mode", "Button send mode", CONTROLS),
    def(
        0x01,
        "mic",
        "Microphone",
        "Which earbud microphone is used for calls.",
        CALLS,
        Enc::Pick {
            at: 0,
            options: MIC_MODES,
        },
    ),
    def(
        0x1e,
        "auto-answer",
        "Auto-answer calls",
        "Answer incoming calls automatically.",
        CALLS,
        Enc::OnOff,
    ),
    def(
        0x24,
        "call-controls",
        "Call controls",
        "What stem presses do during a phone call.",
        CALLS,
        Enc::CallControls,
    ),
    raw(0x27, "software-mute", "Software mute", CALLS),
    def(
        0x12,
        "hey-siri",
        "\"Hey Siri\" voice trigger",
        "Listen for voice assistant trigger word.",
        SIRI,
        Enc::OnOff,
    ),
    raw(0x32, "siri-multitone", "Siri multitone", SIRI),
    raw(0x3c, "siri-system-message", "System Siri message", SIRI),
    def(
        0x0a,
        "ear-detection",
        "Automatic ear detection",
        "Detect when earbuds are placed in or removed from the ear.",
        CONNECTION,
        Enc::OnOff,
    ),
    def(
        0x20,
        "connect-automatically",
        "Connect automatically",
        "Automatically switch audio to this device when worn.",
        CONNECTION,
        Enc::OnOff,
    ),
    raw(0x36, "allow-auto-connect", "Allow auto connect", CONNECTION),
    raw(0x3a, "temporary-pairing", "Temporary pairing", CONNECTION),
    raw(0x06, "owns-connection", "Owns connection", CONNECTION),
    def(
        0x2c,
        "hearing-aid",
        "Hearing aid",
        "Enable clinical hearing aid processing with a loaded audiogram.",
        HEARING,
        Enc::DoubleOnOff,
    ),
    def(
        0x33,
        "hearing-assist",
        "Hearing assist",
        "Enable hearing assistance pipeline.",
        HEARING,
        Enc::OnOff,
    ),
    raw(
        0x3d,
        "hearing-aid-generic",
        "Hearing aid (generic)",
        HEARING,
    ),
    raw(
        0x37,
        "hearing-protection",
        "Hearing protection (PPE)",
        HEARING,
    ),
    raw(
        0x38,
        "hearing-protection-cap",
        "Hearing protection cap level",
        HEARING,
    ),
    raw(0x2f, "hps-gain-swipe", "HPS gain swipe", HEARING),
    raw(0x3e, "uplink-eq-bud", "Uplink EQ (bud)", HEARING),
    raw(0x3f, "uplink-eq-source", "Uplink EQ (source)", HEARING),
    def(
        0x30,
        "heart-rate",
        "Heart rate sensing",
        "Use optical sensors in the earbuds to measure heart rate.",
        HEALTH,
        Enc::OnOff,
    ),
    def(
        0x35,
        "sleep-detection",
        "Sleep detection",
        "Pause audio automatically when you fall asleep.",
        HEALTH,
        Enc::OnOff,
    ),
    def(
        0x1f,
        "chime-volume",
        "Chime volume",
        "Volume of the earbuds' own sound effects and chimes.",
        CASE,
        Enc::Level {
            at: 0,
            min: 0,
            max: 100,
            unit: Some("%"),
        },
    ),
    def(
        0x31,
        "case-tone",
        "Tone when placed in the case",
        "Play a chime from the case when charging or pairing.",
        CASE,
        Enc::OnOff,
    ),
    def(
        0x40,
        "case-tone-volume",
        "Case tone volume",
        "Volume of chimes played by the charging case.",
        CASE,
        Enc::Level {
            at: 0,
            min: 0,
            max: 100,
            unit: Some("%"),
        },
    ),
    Def {
        id: 0x3b,
        key: "charge-limit",
        label: "Optimised charge limit",
        description: Some("Stop charging around 80% to preserve battery longevity."),
        group: CASE,
        enc: Enc::OnOff,
        echoed: true,
        needs_worn: false,
        note: None,
    },
];

fn def_by_key(key: &str) -> Option<&'static Def> {
    DEFS.iter().find(|d| d.key == key)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub op: u16,
    pub payload: Vec<u8>,
}

pub fn parse_frame(data: &[u8]) -> Option<Frame> {
    if data.len() < 4 {
        return None;
    }
    if data[..4] == [0x01, 0x00, 0x04, 0x00] {
        return Some(Frame {
            op: 0xffff,
            payload: data[4..].to_vec(),
        });
    }
    if data[..4] != HEADER || data.len() < 6 {
        return None;
    }
    Some(Frame {
        op: u16::from_le_bytes([data[4], data[5]]),
        payload: data[6..].to_vec(),
    })
}

pub fn packet(op: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = HEADER.to_vec();
    v.extend_from_slice(&op.to_le_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn packet_raw(body: &[u8]) -> Vec<u8> {
    let mut v = HEADER.to_vec();
    v.extend_from_slice(body);
    v
}

pub fn setting_packet(id: u8, value: [u8; 4]) -> Vec<u8> {
    let mut p = vec![id];
    p.extend_from_slice(&value);
    packet(op::SETTING, &p)
}

pub fn rename_packet(name: &str) -> Vec<u8> {
    let bytes = name.as_bytes();
    let mut p = vec![0x01, bytes.len() as u8, 0x00];
    p.extend_from_slice(bytes);
    packet(op::RENAME, &p)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub model: String,
    pub manufacturer: String,
    pub serial: String,
    pub firmware: String,
}

pub fn parse_info(payload: &[u8]) -> DeviceInfo {
    let strings: Vec<String> = payload
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .skip_while(|s| s.iter().any(|b| *b < 0x20))
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .take(7)
        .collect();
    let get = |i: usize| strings.get(i).cloned().unwrap_or_default();
    DeviceInfo {
        name: get(0),
        model: get(1),
        manufacturer: get(2),
        serial: get(3),
        firmware: get(4),
    }
}

pub fn parse_battery(payload: &[u8]) -> Vec<BatteryPart> {
    let mut out = Vec::new();
    let Some((&count, rest)) = payload.split_first() else {
        return out;
    };
    for chunk in rest.chunks_exact(5).take(count as usize) {
        let name = match chunk[0] {
            0x01 => "headphones",
            0x02 => "right",
            0x04 => "left",
            0x08 => "case",
            _ => continue,
        };
        if chunk[3] == 0x04 {
            continue;
        }
        out.push(BatteryPart {
            name: name.into(),
            level: chunk[2].min(100),
            charging: chunk[3] == 0x01,
        });
    }
    out
}

fn ear_state(v: u8) -> &'static str {
    match v {
        0 => "in ear",
        1 => "out",
        2 => "in case",
        _ => "absent",
    }
}

fn placement(v: u8) -> Placement {
    match v {
        0 => Placement::Worn,
        1 => Placement::Out,
        2 => Placement::InCase,
        _ => Placement::Absent,
    }
}

fn decode_call_controls(v: [u8; 4]) -> Option<&'static str> {
    match v[0] {
        0x00 | 0x20 => match v[1] {
            0x03 => Some("mute-once"),
            0x02 => Some("hang-up-once"),
            _ => None,
        },
        0x21 => match (v[1], v[2]) {
            (0x23, 0x02) => Some("mute-once"),
            (0x22, 0x03) => Some("hang-up-once"),
            _ => None,
        },
        _ => None,
    }
}

pub fn render_frame(f: &Frame) -> String {
    match f.op {
        0xffff => format!("handshake ack        {}", hex_bytes(&f.payload)),
        op::INFO => {
            let i = parse_info(&f.payload);
            format!(
                "device info          name '{}' model {} ({}) firmware {}",
                i.name,
                i.model,
                model_name(&i.model).unwrap_or("unknown model"),
                i.firmware
            )
        }
        op::BATTERY => format!(
            "battery              {}",
            parse_battery(&f.payload)
                .iter()
                .map(BatteryPart::render)
                .collect::<Vec<_>>()
                .join(" · ")
        ),
        op::EAR if f.payload.len() >= 2 => format!(
            "ear detection        primary {} · secondary {}",
            ear_state(f.payload[0]),
            ear_state(f.payload[1])
        ),
        op::SETTING if f.payload.len() >= 5 => {
            let id = f.payload[0];
            let name = if id == ID_LISTENING_MODE {
                "listening-mode".to_string()
            } else {
                DEFS.iter()
                    .filter(|d| d.id == id)
                    .map(|d| d.key)
                    .collect::<Vec<_>>()
                    .join("/")
            };
            format!(
                "setting 0x{id:02x}         {:<24} {}",
                if name.is_empty() { "?".into() } else { name },
                hex_bytes(&f.payload[1..])
            )
        }
        op::FEATURES_ACK => format!("features ack         {}", hex_bytes(&f.payload)),
        op::CONNECTED => format!("connected devices    {}", hex_bytes(&f.payload)),
        op::AUDIO_SOURCE => format!("audio source         {}", hex_bytes(&f.payload)),
        op::CONVERSATION => format!("conversation         {}", hex_bytes(&f.payload)),
        op::EQ => format!("eq                   {}", hex_bytes(&f.payload)),
        o => format!("op 0x{o:04x}            {}", hex_bytes(&f.payload)),
    }
}

/// Sans-IO Apple AAP session.
pub struct AppleAapSession {
    info: DeviceInfo,
    parts: Vec<BatteryPart>,
    ear: Option<(u8, u8)>,
    values: BTreeMap<u8, [u8; 4]>,
    dump: Vec<String>,
    handshaken: bool,
    active_codec: Option<String>,
}

impl AppleAapSession {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        let mut info = DeviceInfo::default();
        if !desc.name.is_empty() {
            info.name = desc.name.clone();
        }
        Self {
            info,
            parts: Vec::new(),
            ear: None,
            values: BTreeMap::new(),
            dump: Vec::new(),
            handshaken: false,
            active_codec: desc.active_codec.clone(),
        }
    }

    pub fn is_handshaken(&self) -> bool {
        self.handshaken || !self.info.model.is_empty() || !self.values.is_empty()
    }

    fn mode(&self) -> Option<u8> {
        self.values.get(&ID_LISTENING_MODE).map(|v| v[0])
    }

    fn modes(&self) -> Vec<ListeningModeItem> {
        if self.mode().is_none() {
            return Vec::new();
        }
        let mask = self.values.get(&ID_ALLOWED_MODES).map(|v| v[0]);
        MODES
            .iter()
            .filter(|(v, _, _)| match mask {
                Some(m) => m & (1 << (v - 1)) != 0 || *v == self.mode().unwrap_or(0),
                None => *v != MODE_ADAPTIVE || !lacks_adaptive(&self.info.model),
            })
            .map(|(v, name, icon_kind)| ListeningModeItem {
                id: *v,
                name: (*name).into(),
                preset: true,
                icon_kind: *icon_kind,
                vendor_icon: 0,
                overrides: None,
            })
            .collect()
    }

    fn setting_from(&self, d: &Def, v: [u8; 4]) -> Setting {
        let (kind, value, writable) = match d.enc {
            Enc::OnOff => (
                SettingKind::Toggle,
                match v[0] {
                    1 => SettingValue::Bool(true),
                    2 => SettingValue::Bool(false),
                    b => SettingValue::Text(format!("unset ({b:02x})")),
                },
                true,
            ),
            Enc::DoubleOnOff => (
                SettingKind::Toggle,
                match (v[0], v[1]) {
                    (1, 1) => SettingValue::Bool(true),
                    (b, _) | (_, b) if b == 2 => SettingValue::Bool(false),
                    _ => SettingValue::Text(format!("unset ({:02x} {:02x})", v[0], v[1])),
                },
                true,
            ),
            Enc::Level { at, min, max, unit } => (
                SettingKind::Range {
                    min: i64::from(min),
                    max: i64::from(max),
                    step: 1,
                    unit: unit.map(str::to_string),
                    min_label: None,
                    max_label: None,
                },
                SettingValue::Int(i64::from(v[at])),
                true,
            ),
            Enc::Pick { at, options } => (
                SettingKind::Choice {
                    options: options
                        .iter()
                        .map(|(_, k, l)| ChoiceOption::new(*k, *l))
                        .collect(),
                },
                options
                    .iter()
                    .find(|(b, _, _)| *b == v[at])
                    .map(|(_, k, _)| SettingValue::Text((*k).into()))
                    .unwrap_or_else(|| SettingValue::Text(format!("unknown ({:02x})", v[at]))),
                true,
            ),
            Enc::Mask(flags) => (
                SettingKind::Flags {
                    options: flags
                        .iter()
                        .map(|(_, k, l)| ChoiceOption::new(*k, *l))
                        .collect(),
                    min_selected: 2,
                },
                SettingValue::List(
                    flags
                        .iter()
                        .filter(|(b, _, _)| v[0] & b != 0)
                        .map(|(_, k, _)| (*k).into())
                        .collect(),
                ),
                true,
            ),
            Enc::CallControls => (
                SettingKind::Choice {
                    options: CALL_CONTROL_OPTIONS
                        .iter()
                        .map(|(_, k, l)| ChoiceOption::new(*k, *l))
                        .collect(),
                },
                match decode_call_controls(v) {
                    Some(k) => SettingValue::Text(k.into()),
                    None => SettingValue::Text(hex_bytes(&v)),
                },
                true,
            ),
            Enc::Raw => (SettingKind::Info, SettingValue::Text(hex_bytes(&v)), false),
        };
        Setting {
            key: d.key.into(),
            label: d.label.into(),
            description: d.description.map(str::to_string),
            group: d.group.into(),
            kind,
            value,
            writable,
            blocked_reason: d.note.map(str::to_string),
            echoed: d.echoed,
            needs_worn: d.needs_worn,
        }
    }

    fn build_settings(&self) -> Vec<Setting> {
        let mut out = Vec::new();
        out.push(Setting {
            key: "name".into(),
            label: "Name".into(),
            description: Some("Bluetooth display name stored on the earbuds.".into()),
            group: "Device".into(),
            kind: SettingKind::Text { max_len: Some(64) },
            value: SettingValue::Text(self.info.name.clone()),
            writable: true,
            blocked_reason: None,
            echoed: true,
            needs_worn: false,
        });
        if let Some((a, b)) = self.ear {
            out.push(Setting {
                key: "ear".into(),
                label: "Ear detection state".into(),
                description: None,
                group: "Device".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(format!(
                    "primary {} · secondary {}",
                    ear_state(a),
                    ear_state(b)
                )),
                writable: false,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if !self.info.serial.is_empty() {
            out.push(Setting {
                key: "serial".into(),
                label: "Serial number".into(),
                description: None,
                group: "Device".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(self.info.serial.clone()),
                writable: false,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        for d in DEFS {
            if let Some(v) = self.values.get(&d.id) {
                out.push(self.setting_from(d, *v));
            }
        }
        for (id, v) in &self.values {
            if *id == ID_LISTENING_MODE || DEFS.iter().any(|d| d.id == *id) {
                continue;
            }
            out.push(Setting {
                key: format!("setting-{id:02x}"),
                label: format!("Setting 0x{id:02x}"),
                description: None,
                group: "Unknown".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(hex_bytes(v)),
                writable: false,
                blocked_reason: Some("not in the known table".into()),
                echoed: true,
                needs_worn: false,
            });
        }
        out
    }

    fn write_setting(&mut self, id: u8, value: [u8; 4]) -> Vec<OutgoingPacket> {
        self.values.insert(id, value);
        vec![OutgoingPacket::simple(setting_packet(id, value))]
    }
}

impl ProtocolSession for AppleAapSession {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::AppleAap
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        vec![
            OutgoingPacket::simple(HANDSHAKE.to_vec()),
            OutgoingPacket::simple(packet_raw(&SET_FEATURES)),
            OutgoingPacket::simple(packet_raw(&REQUEST_NOTIFICATIONS)),
        ]
    }

    fn feed_bytes(&mut self, bytes: &[u8]) -> FeedOutcome {
        let Some(f) = parse_frame(bytes) else {
            return FeedOutcome {
                state_changed: false,
                outgoing: Vec::new(),
                decoded_frames: Vec::new(),
                error: None,
            };
        };
        let line = render_frame(&f);
        if self.dump.len() >= 256 {
            self.dump.remove(0);
        }
        self.dump.push(line.clone());
        let changed = match f.op {
            0xffff => {
                self.handshaken = true;
                true
            }
            op::INFO => {
                self.info = parse_info(&f.payload);
                true
            }
            op::BATTERY => {
                self.parts = parse_battery(&f.payload);
                true
            }
            op::EAR if f.payload.len() >= 2 => {
                self.ear = Some((f.payload[0], f.payload[1]));
                true
            }
            op::SETTING if f.payload.len() >= 5 => {
                let mut v = [0u8; 4];
                v.copy_from_slice(&f.payload[1..5]);
                self.values.insert(f.payload[0], v);
                true
            }
            _ => false,
        };
        FeedOutcome {
            state_changed: changed,
            outgoing: Vec::new(),
            decoded_frames: vec![line],
            error: None,
        }
    }

    fn state(&self) -> DeviceState {
        let mode = self.mode();
        let buds: Vec<u8> = self
            .parts
            .iter()
            .filter(|p| p.name != "case")
            .map(|p| p.level)
            .collect();
        let product = match model_name(&self.info.model) {
            Some(n) => format!("{n} ({})", self.info.model),
            None if self.info.model.is_empty() => {
                if self.info.name.is_empty() {
                    "Apple headset".into()
                } else {
                    self.info.name.clone()
                }
            }
            None => format!("Apple {}", self.info.model),
        };
        let form_factor = if is_over_ear(&self.info.model) {
            FormFactor::Headphones
        } else {
            FormFactor::Earbuds
        };
        DeviceState {
            protocol: ProtocolId::AppleAap,
            vendor: "Apple".into(),
            product,
            model_id: (!self.info.model.is_empty()).then(|| self.info.model.clone()),
            firmware: (!self.info.firmware.is_empty()).then(|| self.info.firmware.clone()),
            form_factor,
            battery: buds.iter().copied().min(),
            battery_parts: self.parts.clone(),
            wear: self.ear.map(|(a, b)| WearState {
                primary: placement(a),
                secondary: Some(placement(b)),
            }),
            active_mode_id: mode,
            mode_custom: false,
            modes: self.modes(),
            cnc: None,
            cnc_max: 0,
            anc_on: mode.map(|m| m == MODE_ANC),
            auto_cnc: None,
            spatial: None,
            wind_block: None,
            sidetone: None,
            multipoint: None,
            auto_pause: self.values.get(&0x0a).map(|v| v[0] == 1),
            eq: None,
            settings: self.build_settings(),
            active_codec: self.active_codec.clone(),
            ready: self.is_handshaken(),
        }
    }

    fn build_command(&mut self, cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>> {
        match cmd {
            DeviceCommand::SetMode { id } => {
                if !MODES.iter().any(|(v, _, _)| *v == *id) {
                    bail!("no listening mode {id}");
                }
                Ok(self.write_setting(ID_LISTENING_MODE, [*id, 0, 0, 0]))
            }
            DeviceCommand::SetAnc { enabled } => {
                let target = if *enabled {
                    MODE_ANC
                } else {
                    let off_allowed = self
                        .values
                        .get(&ID_ALLOWED_MODES)
                        .map(|v| v[0] & 1 != 0)
                        .unwrap_or(true);
                    if off_allowed {
                        MODE_OFF
                    } else {
                        MODE_TRANSPARENCY
                    }
                };
                Ok(self.write_setting(ID_LISTENING_MODE, [target, 0, 0, 0]))
            }
            DeviceCommand::SetAutoPause { enabled } => {
                self.build_command(&DeviceCommand::SetSetting {
                    key: "ear-detection".into(),
                    value: if *enabled { "on" } else { "off" }.into(),
                })
            }
            DeviceCommand::SetSetting { key, value } => {
                if key == "name" {
                    let name = value.trim();
                    if name.is_empty() || name.len() > 64 {
                        bail!("name must be 1..=64 bytes");
                    }
                    self.info.name = name.into();
                    return Ok(vec![OutgoingPacket::simple(rename_packet(name))]);
                }
                if key == "listening-mode" || key == "mode" {
                    let q = value.trim().to_ascii_lowercase();
                    let m = if q == "anc" {
                        Some(MODE_ANC)
                    } else {
                        MODES
                            .iter()
                            .find(|(_, n, _)| *n == q || n.split(' ').next() == Some(q.as_str()))
                            .map(|(v, _, _)| *v)
                    }
                    .with_context(|| {
                        format!(
                            "mode must be one of off, anc, noise, transparency, adaptive; got '{value}'"
                        )
                    })?;
                    return Ok(self.write_setting(ID_LISTENING_MODE, [m, 0, 0, 0]));
                }
                let lookup_key = if key == "dynamic-end-of-charge" {
                    "charge-limit"
                } else {
                    key.as_str()
                };
                let d = def_by_key(lookup_key).with_context(|| {
                    format!(
                        "no setting '{key}'; known: {}",
                        DEFS.iter().map(|d| d.key).collect::<Vec<_>>().join(", ")
                    )
                })?;
                let mut v = self.values.get(&d.id).copied().unwrap_or([0; 4]);
                match d.enc {
                    Enc::OnOff => v[0] = if parse_bool(value)? { 1 } else { 2 },
                    Enc::DoubleOnOff => {
                        let b = if parse_bool(value)? { 1 } else { 2 };
                        v[0] = b;
                        v[1] = b;
                    }
                    Enc::Level { at, min, max, .. } => {
                        let n: u8 = value
                            .trim()
                            .parse()
                            .ok()
                            .filter(|n| (min..=max).contains(n))
                            .with_context(|| format!("{key} takes {min}..={max}, got '{value}'"))?;
                        v[at] = n;
                    }
                    Enc::Pick { at, options } => {
                        let b = options
                            .iter()
                            .find(|(_, k, _)| *k == value)
                            .map(|(b, _, _)| *b)
                            .with_context(|| {
                                format!(
                                    "{key} takes one of {}; got '{value}'",
                                    options
                                        .iter()
                                        .map(|(_, k, _)| *k)
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )
                            })?;
                        v[at] = b;
                    }
                    Enc::Mask(flags) => {
                        let mut m = 0u8;
                        for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                            let bit = flags
                                .iter()
                                .find(|(_, k, _)| *k == part)
                                .map(|(b, _, _)| *b)
                                .with_context(|| {
                                    format!(
                                        "{key} takes a comma list of {}; got '{part}'",
                                        flags
                                            .iter()
                                            .map(|(_, k, _)| *k)
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    )
                                })?;
                            m |= bit;
                        }
                        v[0] = m;
                    }
                    Enc::CallControls => {
                        let byte = match value.trim() {
                            "mute-once" | "0" => 0x03,
                            "hang-up-once" | "1" => 0x02,
                            _ => bail!(
                                "call-controls takes mute-once or hang-up-once; got '{value}'"
                            ),
                        };
                        v = [0x20, byte, 0x00, 0x00];
                    }
                    Enc::Raw => bail!(
                        "{key} is read-only: its encoding is not verified (value {})",
                        hex_bytes(&v)
                    ),
                }
                Ok(self.write_setting(d.id, v))
            }
            other => bail!("Apple AAP does not support {:?}", other),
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
    fn call_controls_and_charge_limit_round_trip() {
        let mut s = AppleAapSession::new(&DeviceDescriptor::default());
        assert_eq!(s.initial_packets().len(), 3);
        s.feed_bytes(&[0x01, 0x00, 0x04, 0x00, 0x00]);
        s.feed_bytes(&setting_packet(0x24, [0x20, 0x03, 0, 0]));
        s.feed_bytes(&setting_packet(0x3b, [1, 0, 0, 0]));
        let st = s.state();
        assert_eq!(
            st.setting("call-controls").unwrap().value,
            SettingValue::Text("mute-once".into())
        );
        assert_eq!(st.setting("charge-limit").unwrap().as_bool(), Some(true));
        let pkts = s
            .build_command(&DeviceCommand::SetSetting {
                key: "call-controls".into(),
                value: "hang-up-once".into(),
            })
            .unwrap();
        assert_eq!(pkts[0].bytes, setting_packet(0x24, [0x20, 0x02, 0, 0]));
    }
}
