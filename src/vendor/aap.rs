//! Apple Accessory Protocol (AAP): the side channel the Apple ecosystem uses
//! to read battery and ear state and to change settings on AirPods, Beats
//! and other Apple-made headsets.
//!
//! Transport: an L2CAP connection on PSM 0x1001 over BR/EDR, one frame per
//! datagram, no privileges needed. After a fixed handshake the device
//! streams its state (device info, every setting it has, battery, ear
//! detection) and keeps sending changes while the channel is open. Settings
//! are opcode 0x09 frames carrying `<id> <4 value bytes>`; writes use the
//! same frame and are usually not echoed, so a session keeps the last
//! written value until the device reports otherwise.
//!
//! Protocol facts come from public reverse-engineering notes (LibrePods'
//! protocol docs, zeffd's airpods script) and from captures on an AirPods
//! Pro 3; settings whose encoding is not verified are exposed read-only
//! with their raw bytes so the status output doubles as a capture.

use super::l2cap::L2capSocket;
use super::{
    capitalize, onoff, BatteryPart, Choice, Mode, Setting, SettingKind, SettingValue,
    VendorCommand, VendorControl, VendorKind, VendorStatus,
};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Bluetooth SIG company id of Apple, as the DeviceID record shows it.
#[allow(dead_code)]
pub const VENDOR_ID: u16 = 0x004C;
/// Service UUIDs AAP devices advertise (the first on every AirPods model
/// seen so far, the second alongside it on newer ones).
#[allow(dead_code)]
pub const UUIDS: [&str; 2] = [
    "74ec2172-0bad-4d01-8f77-997b2be0722a",
    "4715650b-5e9d-4ac2-b898-a4fc0aa5df78",
];
const PSM: u16 = 0x1001;
const HEADER: [u8; 4] = [0x04, 0x00, 0x04, 0x00];
const HANDSHAKE: [u8; 16] = [0, 0, 4, 0, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0];
/// Opcode 0x4D: which host features to enable (every flag set).
const SET_FEATURES: [u8; 10] = [0x4d, 0x00, 0xff, 0, 0, 0, 0, 0, 0, 0];
/// Opcode 0x0F: ask for every notification (battery, ear detection, ...).
const REQUEST_NOTIFICATIONS: [u8; 6] = [0x0f, 0x00, 0xff, 0xff, 0xff, 0xff];

mod op {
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

/// Listening modes as the device numbers them in setting 0x0D.
pub const MODE_OFF: u8 = 1;
pub const MODE_ANC: u8 = 2;
pub const MODE_TRANSPARENCY: u8 = 3;
pub const MODE_ADAPTIVE: u8 = 4;
const MODES: [(u8, &str); 4] = [
    (MODE_OFF, "off"),
    (MODE_ANC, "noise cancellation"),
    (MODE_TRANSPARENCY, "transparency"),
    (MODE_ADAPTIVE, "adaptive"),
];
const ID_LISTENING_MODE: u8 = 0x0d;
const ID_ALLOWED_MODES: u8 = 0x1a;

/// Product names by Apple model number (from the device-info frame).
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

/// Models with noise control but without an adaptive mode.
fn lacks_adaptive(model: &str) -> bool {
    matches!(model, "A2084" | "A2083" | "A2096" | "A3184")
}

/// How a setting's value bytes are read and written.
#[derive(Clone, Copy)]
enum Enc {
    /// 0x01 on, 0x02 off (the common form).
    OnOff,
    /// Byte `at` is a number in `min..=max`.
    Level { at: usize, min: u8, max: u8 },
    /// Byte `at` is one of the listed values.
    Pick {
        at: usize,
        options: &'static [(u8, &'static str, &'static str)],
    },
    /// Byte 0 is a bitmask of the listed flags.
    Mask(&'static [(u8, &'static str, &'static str)]),
    /// Two bytes, both 0x01 for on, 0x02 for off (hearing aid).
    DoubleOnOff,
    /// Not understood well enough to write: shown as hex.
    Raw,
}

struct Def {
    id: u8,
    key: &'static str,
    label: &'static str,
    group: &'static str,
    enc: Enc,
    note: Option<&'static str>,
}

const fn def(id: u8, key: &'static str, label: &'static str, group: &'static str, enc: Enc) -> Def {
    Def {
        id,
        key,
        label,
        group,
        enc,
        note: None,
    }
}
const fn raw(id: u8, key: &'static str, label: &'static str, group: &'static str) -> Def {
    Def {
        id,
        key,
        label,
        group,
        enc: Enc::Raw,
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

/// Every setting id known, in the order the status output lists them.
/// The listening mode (0x0D) is handled as the typed mode list, not here.
const DEFS: &[Def] = &[
    def(
        ID_ALLOWED_MODES,
        "mode-cycle",
        "Modes in the noise control cycle",
        NOISE,
        Enc::Mask(MODE_FLAGS),
    ),
    def(
        0x34,
        "off-in-cycle",
        "Allow off in the cycle",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x2e,
        "adaptive-strength",
        "Adaptive noise strength",
        NOISE,
        Enc::Level {
            at: 0,
            min: 0,
            max: 100,
        },
    ),
    def(
        0x1b,
        "one-bud-anc",
        "Noise cancelling with one bud",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x28,
        "conversation-awareness",
        "Conversation awareness",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x29,
        "loud-sound-reduction",
        "Loud sound reduction",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x26,
        "personalized-volume",
        "Personalized volume",
        NOISE,
        Enc::OnOff,
    ),
    def(
        0x16,
        "hold-right",
        "Press and hold (right)",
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
        CONTROLS,
        Enc::OnOff,
    ),
    def(
        0x23,
        "volume-swipe-speed",
        "Volume swipe speed",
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
        CALLS,
        Enc::Pick {
            at: 0,
            options: MIC_MODES,
        },
    ),
    def(0x1e, "auto-answer", "Auto-answer calls", CALLS, Enc::OnOff),
    raw(0x24, "call-controls", "Call controls", CALLS),
    raw(0x27, "software-mute", "Software mute", CALLS),
    def(
        0x12,
        "hey-siri",
        "\"Hey Siri\" voice trigger",
        SIRI,
        Enc::OnOff,
    ),
    raw(0x32, "siri-multitone", "Siri multitone", SIRI),
    raw(0x3c, "siri-system-message", "System Siri message", SIRI),
    def(
        0x0a,
        "ear-detection",
        "Automatic ear detection",
        CONNECTION,
        Enc::OnOff,
    ),
    def(
        0x20,
        "connect-automatically",
        "Connect automatically",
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
        HEARING,
        Enc::DoubleOnOff,
    ),
    def(
        0x33,
        "hearing-assist",
        "Hearing assist",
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
    def(0x30, "heart-rate", "Heart rate sensing", HEALTH, Enc::OnOff),
    def(
        0x35,
        "sleep-detection",
        "Sleep detection",
        HEALTH,
        Enc::OnOff,
    ),
    def(
        0x1f,
        "chime-volume",
        "Chime volume",
        CASE,
        Enc::Level {
            at: 0,
            min: 0,
            max: 100,
        },
    ),
    def(
        0x31,
        "case-tone",
        "Tone when placed in the case",
        CASE,
        Enc::OnOff,
    ),
    def(
        0x40,
        "case-tone-volume",
        "Case tone volume",
        CASE,
        Enc::Level {
            at: 0,
            min: 0,
            max: 100,
        },
    ),
    raw(0x3b, "dynamic-end-of-charge", "Dynamic end of charge", CASE),
];

fn def_by_key(key: &str) -> Option<&'static Def> {
    DEFS.iter().find(|d| d.key == key)
}

/// A decoded frame: opcode plus payload (the four header bytes stripped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub op: u16,
    pub payload: Vec<u8>,
}

/// Parse one datagram. The handshake reply uses a different header and
/// comes back as opcode 0xffff.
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

fn setting_packet(id: u8, value: [u8; 4]) -> Vec<u8> {
    let mut p = vec![id];
    p.extend_from_slice(&value);
    packet(op::SETTING, &p)
}

fn rename_packet(name: &str) -> Vec<u8> {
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

/// The device-info frame: NUL-separated strings after a short prefix.
pub fn parse_info(payload: &[u8]) -> DeviceInfo {
    // A short binary prefix, then the strings; drop the leading pieces that
    // hold control bytes rather than text.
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

/// Battery frame: `<count>` then five bytes per part: kind, ?, level,
/// state (1 charging, 2 discharging, 4 absent), ?.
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

/// Byte transport under the protocol. Mocked in tests.
pub trait Transport: Send + Sync {
    fn send(&mut self, pkt: &[u8]) -> Result<()>;
    /// The next frame, or `None` when nothing arrived within `wait`.
    fn recv(&mut self, wait: Duration) -> Result<Option<Vec<u8>>>;
}

pub struct L2capTransport {
    sock: L2capSocket,
    timeout: Duration,
}

impl L2capTransport {
    pub fn connect(address: &str) -> Result<Self> {
        let timeout = Duration::from_secs(5);
        Ok(L2capTransport {
            sock: L2capSocket::connect(address, PSM, timeout)?,
            timeout,
        })
    }
}

impl Transport for L2capTransport {
    fn send(&mut self, pkt: &[u8]) -> Result<()> {
        self.sock.send(pkt).context("sending to headset")?;
        Ok(())
    }

    fn recv(&mut self, wait: Duration) -> Result<Option<Vec<u8>>> {
        if wait != self.timeout {
            // A zero timeout means "block forever" to the kernel; keep it short instead.
            self.sock.set_timeout(wait.max(Duration::from_millis(10)))?;
            self.timeout = wait;
        }
        let mut buf = vec![0u8; 2048];
        match self.sock.recv(&mut buf) {
            Ok(0) => bail!("headset closed the control channel"),
            Ok(n) => Ok(Some(buf[..n].to_vec())),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e).context("reading from headset"),
        }
    }
}

/// One AAP session: the transport plus the device's last reported state.
pub struct AapDevice<T: Transport> {
    t: T,
    info: DeviceInfo,
    parts: Vec<BatteryPart>,
    ear: Option<(u8, u8)>,
    /// Setting id -> its four value bytes, as last reported or written.
    values: BTreeMap<u8, [u8; 4]>,
    /// Every frame received, for `dump`.
    log: Vec<Frame>,
    handshaken: bool,
}

impl<T: Transport> AapDevice<T> {
    pub fn new(t: T) -> Self {
        AapDevice {
            t,
            info: DeviceInfo::default(),
            parts: Vec::new(),
            ear: None,
            values: BTreeMap::new(),
            log: Vec::new(),
            handshaken: false,
        }
    }

    /// Handshake, then collect what the device volunteers until it goes
    /// quiet. Fails when nothing AAP-shaped comes back.
    pub fn start(&mut self) -> Result<()> {
        self.t.send(&HANDSHAKE)?;
        self.t.send(&packet_raw(&SET_FEATURES))?;
        self.t.send(&packet_raw(&REQUEST_NOTIFICATIONS))?;
        self.collect(Duration::from_millis(700), Duration::from_secs(4))?;
        if !self.handshaken && self.info.model.is_empty() && self.values.is_empty() {
            bail!("no AAP reply from the device");
        }
        Ok(())
    }

    /// Read frames until `quiet` passes without one or `total` elapses.
    fn collect(&mut self, quiet: Duration, total: Duration) -> Result<usize> {
        let start = Instant::now();
        let mut n = 0;
        while start.elapsed() < total {
            match self.t.recv(quiet)? {
                Some(d) => {
                    if let Some(f) = parse_frame(&d) {
                        self.absorb(&f);
                        self.log.push(f);
                        n += 1;
                    }
                }
                None => break,
            }
        }
        Ok(n)
    }

    fn absorb(&mut self, f: &Frame) {
        match f.op {
            0xffff => self.handshaken = true,
            op::INFO => self.info = parse_info(&f.payload),
            op::BATTERY => self.parts = parse_battery(&f.payload),
            op::EAR if f.payload.len() >= 2 => self.ear = Some((f.payload[0], f.payload[1])),
            op::SETTING if f.payload.len() >= 5 => {
                let mut v = [0u8; 4];
                v.copy_from_slice(&f.payload[1..5]);
                self.values.insert(f.payload[0], v);
            }
            _ => {}
        }
    }

    fn mode(&self) -> Option<u8> {
        self.values.get(&ID_LISTENING_MODE).map(|v| v[0])
    }

    /// Listening modes this device offers: the reported allow-mask when
    /// there is one, else every mode the model is known to have.
    fn modes(&self) -> Vec<Mode> {
        if self.mode().is_none() {
            return Vec::new();
        }
        let mask = self.values.get(&ID_ALLOWED_MODES).map(|v| v[0]);
        MODES
            .iter()
            .filter(|(v, _)| match mask {
                Some(m) => m & (1 << (v - 1)) != 0 || *v == self.mode().unwrap_or(0),
                None => *v != MODE_ADAPTIVE || !lacks_adaptive(&self.info.model),
            })
            .map(|(v, name)| Mode {
                idx: *v,
                name: (*name).into(),
                preset: true,
                icon: 0,
                settings: None,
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
            Enc::Level { at, .. } => (
                match d.enc {
                    Enc::Level { min, max, .. } => SettingKind::Range {
                        min: i64::from(min),
                        max: i64::from(max),
                    },
                    _ => unreachable!(),
                },
                SettingValue::Int(i64::from(v[at])),
                true,
            ),
            Enc::Pick { at, options } => (
                SettingKind::Choice {
                    options: options.iter().map(|(_, k, l)| Choice::new(k, l)).collect(),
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
                    options: flags.iter().map(|(_, k, l)| Choice::new(k, l)).collect(),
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
            Enc::Raw => (
                SettingKind::Info,
                SettingValue::Text(
                    v.iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                false,
            ),
        };
        Setting {
            key: d.key.into(),
            label: d.label.into(),
            group: d.group.into(),
            kind,
            value,
            writable,
            note: d.note.map(Into::into),
        }
    }

    fn settings(&self) -> Vec<Setting> {
        let mut out = Vec::new();
        out.push(Setting {
            key: "name".into(),
            label: "Name".into(),
            group: "Device".into(),
            kind: SettingKind::Text,
            value: SettingValue::Text(self.info.name.clone()),
            writable: true,
            note: None,
        });
        if let Some((a, b)) = self.ear {
            out.push(Setting {
                key: "ear".into(),
                label: "Ear detection state".into(),
                group: "Device".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(format!(
                    "primary {} · secondary {}",
                    ear_state(a),
                    ear_state(b)
                )),
                writable: false,
                note: None,
            });
        }
        if !self.info.serial.is_empty() {
            out.push(Setting {
                key: "serial".into(),
                label: "Serial number".into(),
                group: "Device".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(self.info.serial.clone()),
                writable: false,
                note: None,
            });
        }
        for d in DEFS {
            if let Some(v) = self.values.get(&d.id) {
                out.push(self.setting_from(d, *v));
            }
        }
        // Ids the device reports that the table does not know yet.
        for (id, v) in &self.values {
            if *id == ID_LISTENING_MODE || DEFS.iter().any(|d| d.id == *id) {
                continue;
            }
            out.push(Setting {
                key: format!("setting-{id:02x}"),
                label: format!("Setting 0x{id:02x}"),
                group: "Unknown".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(
                    v.iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                writable: false,
                note: Some("not in the known table".into()),
            });
        }
        out
    }

    fn write_setting(&mut self, id: u8, value: [u8; 4]) -> Result<()> {
        self.t.send(&setting_packet(id, value))?;
        // Writes are rarely echoed; keep the value we sent unless the device
        // says otherwise in the next moment.
        self.values.insert(id, value);
        self.collect(Duration::from_millis(250), Duration::from_millis(600))?;
        Ok(())
    }

    pub fn set_mode(&mut self, mode: u8) -> Result<()> {
        if !MODES.iter().any(|(v, _)| *v == mode) {
            bail!("no listening mode {mode}");
        }
        self.write_setting(ID_LISTENING_MODE, [mode, 0, 0, 0])
    }

    /// Encode a CLI value for a setting and write it.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        if key == "name" {
            let name = value.trim();
            if name.is_empty() || name.len() > 64 {
                bail!("name must be 1..=64 bytes");
            }
            self.t.send(&rename_packet(name))?;
            self.info.name = name.into();
            self.collect(Duration::from_millis(250), Duration::from_millis(600))?;
            return Ok(());
        }
        if key == "listening-mode" || key == "mode" {
            let m = MODES
                .iter()
                .find(|(_, n)| *n == value || n.split(' ').next() == Some(value))
                .map(|(v, _)| *v)
                .with_context(|| {
                    format!("mode must be one of off, noise, transparency, adaptive; got '{value}'")
                })?;
            return self.set_mode(m);
        }
        let d = def_by_key(key).with_context(|| {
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
            Enc::Level { at, min, max } => {
                let n: u8 = value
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
            Enc::Raw => bail!(
                "{key} is read-only: its encoding is not verified (value {})",
                v.iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        }
        self.write_setting(d.id, v)
    }

    pub fn render_frame(f: &Frame) -> String {
        let hex = |b: &[u8]| {
            b.iter()
                .map(|x| format!("{x:02x}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        match f.op {
            0xffff => format!("handshake ack        {}", hex(&f.payload)),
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
                    hex(&f.payload[1..])
                )
            }
            op::FEATURES_ACK => format!("features ack         {}", hex(&f.payload)),
            op::CONNECTED => format!("connected devices    {}", hex(&f.payload)),
            op::AUDIO_SOURCE => format!("audio source         {}", hex(&f.payload)),
            op::CONVERSATION => format!("conversation         {}", hex(&f.payload)),
            op::EQ => format!("eq                   {}", hex(&f.payload)),
            o => format!("op 0x{o:04x}            {}", hex(&f.payload)),
        }
    }
}

fn packet_raw(body: &[u8]) -> Vec<u8> {
    let mut v = HEADER.to_vec();
    v.extend_from_slice(body);
    v
}

fn parse_bool(s: &str) -> Result<bool> {
    match s {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        _ => bail!("expected on or off, got '{s}'"),
    }
}

impl<T: Transport> VendorControl for AapDevice<T> {
    fn kind(&self) -> VendorKind {
        VendorKind::Aap
    }

    fn dump(&mut self) -> Result<Vec<String>> {
        self.collect(Duration::from_millis(300), Duration::from_secs(1))?;
        Ok(self.log.iter().map(Self::render_frame).collect())
    }

    fn status(&mut self) -> Result<VendorStatus> {
        // Pick up whatever changed since the last call (battery, ear, settings).
        self.collect(Duration::from_millis(60), Duration::from_millis(400))?;
        let mode = self.mode();
        let modes = self.modes();
        let buds: Vec<u8> = self
            .parts
            .iter()
            .filter(|p| p.name != "case")
            .map(|p| p.level)
            .collect();
        let product = match model_name(&self.info.model) {
            Some(n) => format!("{n} ({})", self.info.model),
            None if self.info.model.is_empty() => "Apple headset".into(),
            None => format!("Apple {}", self.info.model),
        };
        Ok(VendorStatus {
            product,
            firmware: self.info.firmware.clone(),
            battery: buds.iter().copied().min(),
            mode_idx: mode,
            mode_custom: false,
            modes,
            cnc: None,
            cnc_max: 0,
            auto_cnc: None,
            spatial: None,
            wind_block: None,
            anc_on: mode.map(|m| m == MODE_ANC),
            sidetone: None,
            multipoint: None,
            auto_pause: self.values.get(&0x0a).map(|v| v[0] == 1),
            eq: Vec::new(),
            eq_bands: Vec::new(),
            parts: self.parts.clone(),
            settings: self.settings(),
        })
    }

    fn apply(&mut self, cmd: &VendorCommand) -> Result<()> {
        match cmd {
            VendorCommand::SetMode(m) => self.set_mode(*m),
            VendorCommand::SetAnc(on) => {
                if *on {
                    self.set_mode(MODE_ANC)
                } else {
                    // Off unless the cycle excludes it; then transparency.
                    let off_allowed = self
                        .values
                        .get(&ID_ALLOWED_MODES)
                        .map(|v| v[0] & 1 != 0)
                        .unwrap_or(true);
                    self.set_mode(if off_allowed {
                        MODE_OFF
                    } else {
                        MODE_TRANSPARENCY
                    })
                }
            }
            VendorCommand::SetAutoPause(on) => self.set("ear-detection", onoff(*on)),
            VendorCommand::Set { key, value } => self.set(key, value),
            other => bail!(
                "{} has no {} control",
                capitalize(&self.info.name),
                other.describe()
            ),
        }
    }
}

pub fn connect(address: &str) -> Result<AapDevice<L2capTransport>> {
    let t = L2capTransport::connect(address).map_err(|e| {
        anyhow!(
            "{}: the AAP channel is in use by another session or the device refused it ({})",
            address,
            root_cause(&e)
        )
    })?;
    let mut dev = AapDevice::new(t);
    dev.start()?;
    Ok(dev)
}

fn root_cause(e: &anyhow::Error) -> String {
    e.chain()
        .last()
        .map(|c| c.to_string())
        .unwrap_or_else(|| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Scripted transport: frames the device "sends", in order, after each
    /// host packet. Empty entries mean silence.
    struct Fake {
        sent: Vec<Vec<u8>>,
        inbox: VecDeque<Vec<u8>>,
    }
    impl Fake {
        fn new(frames: Vec<Vec<u8>>) -> Self {
            Fake {
                sent: vec![],
                inbox: frames.into(),
            }
        }
    }
    impl Transport for Fake {
        fn send(&mut self, pkt: &[u8]) -> Result<()> {
            self.sent.push(pkt.to_vec());
            Ok(())
        }
        fn recv(&mut self, _wait: Duration) -> Result<Option<Vec<u8>>> {
            Ok(self.inbox.pop_front())
        }
    }

    fn setting(id: u8, v: [u8; 4]) -> Vec<u8> {
        setting_packet(id, v)
    }

    /// A synthetic device-info frame in the layout the Pro 3 sends.
    fn info_frame(name: &str, model: &str, fw: &str) -> Vec<u8> {
        let mut p = vec![0x02, 0xd9, 0x00, 0x04, 0x00];
        for s in [name, model, "Apple Inc.", "SERIAL0000", fw, fw, "1.0.0"] {
            p.extend_from_slice(s.as_bytes());
            p.push(0);
        }
        packet(op::INFO, &p)
    }

    fn pro3_session() -> AapDevice<Fake> {
        let mut frames = vec![
            vec![0x01, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00],
            packet(op::FEATURES_ACK, &[0x01, 0x88]),
            info_frame("Buds", "A3063", "8A356"),
            setting(ID_LISTENING_MODE, [MODE_ANC, 0, 0, 0]),
            setting(0x1b, [1, 0, 0, 0]),
            setting(0x28, [2, 0, 0, 0]),
            setting(0x2e, [40, 0, 0, 0]),
            setting(0x1f, [50, 80, 0, 0]),
            setting(0x16, [1, 5, 0, 0]),
            setting(0x2c, [2, 0, 0, 0]),
            setting(0x37, [0, 0, 0, 0]),
            setting(0x77, [9, 9, 9, 9]),
            packet(
                op::BATTERY,
                &[3, 0x02, 1, 100, 2, 1, 0x04, 1, 90, 1, 1, 0x08, 1, 0, 4, 1],
            ),
            packet(op::EAR, &[0, 1]),
        ];
        frames.push(packet(0x55, &[1, 1, 0, 0x19]));
        let mut d = AapDevice::new(Fake::new(frames));
        d.start().unwrap();
        d
    }

    #[test]
    fn framing() {
        assert_eq!(
            setting_packet(0x0d, [2, 0, 0, 0]),
            vec![4, 0, 4, 0, 9, 0, 0x0d, 2, 0, 0, 0]
        );
        assert_eq!(
            rename_packet("Hi"),
            vec![4, 0, 4, 0, 0x1a, 0, 1, 2, 0, b'H', b'i']
        );
        let f = parse_frame(&[4, 0, 4, 0, 6, 0, 0, 3]).unwrap();
        assert_eq!(
            f,
            Frame {
                op: 6,
                payload: vec![0, 3]
            }
        );
        assert!(parse_frame(&[1, 2, 3]).is_none());
        assert!(parse_frame(&[9, 9, 9, 9, 1, 0]).is_none());
        assert_eq!(parse_frame(&[1, 0, 4, 0, 7]).unwrap().op, 0xffff);
    }

    #[test]
    fn device_info_strings() {
        let f = parse_frame(&info_frame("Buds", "A3063", "8A356")).unwrap();
        let i = parse_info(&f.payload);
        assert_eq!(i.name, "Buds");
        assert_eq!(i.model, "A3063");
        assert_eq!(i.manufacturer, "Apple Inc.");
        assert_eq!(i.serial, "SERIAL0000");
        assert_eq!(i.firmware, "8A356");
        assert_eq!(model_name("A3063"), Some("AirPods Pro 3"));
        assert_eq!(model_name("A0000"), None);
    }

    #[test]
    fn battery_parts_skip_absent() {
        let parts = parse_battery(&[3, 0x02, 1, 100, 2, 1, 0x04, 1, 0, 4, 1, 0x08, 1, 55, 1, 1]);
        assert_eq!(parts.len(), 2);
        assert_eq!(
            (parts[0].name.as_str(), parts[0].level, parts[0].charging),
            ("right", 100, false)
        );
        assert_eq!(
            (parts[1].name.as_str(), parts[1].level, parts[1].charging),
            ("case", 55, true)
        );
        assert!(parse_battery(&[]).is_empty());
    }

    #[test]
    fn handshake_is_sent_and_status_reflects_the_frames() {
        let mut d = pro3_session();
        assert_eq!(d.t.sent[0], HANDSHAKE.to_vec());
        assert_eq!(d.t.sent[1][..6], [4, 0, 4, 0, 0x4d, 0]);
        assert_eq!(d.t.sent[2][..6], [4, 0, 4, 0, 0x0f, 0]);
        let st = d.status().unwrap();
        assert_eq!(st.product, "AirPods Pro 3 (A3063)");
        assert_eq!(st.firmware, "8A356");
        assert_eq!(st.battery, Some(90));
        assert_eq!(st.parts.len(), 2);
        assert_eq!(st.mode_idx, Some(MODE_ANC));
        assert_eq!(st.anc_on, Some(true));
        assert_eq!(st.mode_name(), Some("noise cancellation"));
        assert_eq!(st.modes.len(), 4, "no allow-mask: every mode of the model");
        let keys: Vec<&str> = st.settings.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "name",
                "ear",
                "serial",
                "adaptive-strength",
                "one-bud-anc",
                "conversation-awareness",
                "hold-right",
                "hold-left",
                "hearing-aid",
                "hearing-protection",
                "chime-volume",
                "setting-77",
            ]
        );
        let get = |k: &str| st.setting(k).unwrap();
        assert_eq!(get("one-bud-anc").as_bool(), Some(true));
        assert_eq!(get("conversation-awareness").display(), "off");
        assert_eq!(get("adaptive-strength").value, SettingValue::Int(40));
        assert_eq!(get("chime-volume").value, SettingValue::Int(50));
        assert_eq!(get("hold-right").display(), "Noise control");
        assert_eq!(get("hold-left").display(), "Siri");
        assert_eq!(get("hearing-aid").as_bool(), Some(false));
        assert!(!get("hearing-protection").writable);
        assert_eq!(get("hearing-protection").display(), "00 00 00 00");
        assert_eq!(get("setting-77").display(), "09 09 09 09");
        assert_eq!(get("ear").display(), "primary in ear · secondary out");
        assert_eq!(
            st.auto_pause, None,
            "ear detection setting was not reported"
        );
    }

    #[test]
    fn allow_mask_and_model_limit_the_modes() {
        let mut d = AapDevice::new(Fake::new(vec![
            info_frame("Buds", "A2084", "6A326"),
            setting(ID_LISTENING_MODE, [MODE_TRANSPARENCY, 0, 0, 0]),
        ]));
        d.start().unwrap();
        let names: Vec<u8> = d.modes().iter().map(|m| m.idx).collect();
        assert_eq!(names, vec![MODE_OFF, MODE_ANC, MODE_TRANSPARENCY]);
        let mut d = AapDevice::new(Fake::new(vec![
            info_frame("Buds", "A3063", "8A356"),
            setting(ID_LISTENING_MODE, [MODE_OFF, 0, 0, 0]),
            setting(ID_ALLOWED_MODES, [2 | 4, 0, 0, 0]),
        ]));
        d.start().unwrap();
        let names: Vec<u8> = d.modes().iter().map(|m| m.idx).collect();
        assert_eq!(
            names,
            vec![MODE_OFF, MODE_ANC, MODE_TRANSPARENCY],
            "the current mode stays listed even when the cycle excludes it"
        );
        let st = d.status().unwrap();
        assert_eq!(
            st.setting("mode-cycle").unwrap().display(),
            "Noise cancellation, Transparency"
        );
    }

    #[test]
    fn writes_encode_and_cache_optimistically() {
        let mut d = pro3_session();
        let n = d.t.sent.len();
        d.set("conversation-awareness", "on").unwrap();
        assert_eq!(d.t.sent[n], setting(0x28, [1, 0, 0, 0]));
        d.set("hold-left", "noise-control").unwrap();
        assert_eq!(
            d.t.sent[n + 1],
            setting(0x16, [1, 1, 0, 0]),
            "the other bud's byte is kept"
        );
        d.set("chime-volume", "75").unwrap();
        assert_eq!(d.t.sent[n + 2], setting(0x1f, [75, 80, 0, 0]));
        d.set("mode-cycle", "anc, transparency").unwrap();
        assert_eq!(d.t.sent[n + 3], setting(ID_ALLOWED_MODES, [6, 0, 0, 0]));
        d.set("hearing-aid", "on").unwrap();
        assert_eq!(d.t.sent[n + 4], setting(0x2c, [1, 1, 0, 0]));
        d.set("name", "Buds 2").unwrap();
        assert_eq!(d.t.sent[n + 5], rename_packet("Buds 2"));
        d.apply(&VendorCommand::SetAnc(false)).unwrap();
        assert_eq!(
            d.t.sent[n + 6],
            setting(ID_LISTENING_MODE, [MODE_TRANSPARENCY, 0, 0, 0]),
            "off is out of the cycle now, so ANC off means transparency"
        );
        d.apply(&VendorCommand::SetAutoPause(false)).unwrap();
        assert_eq!(d.t.sent[n + 7], setting(0x0a, [2, 0, 0, 0]));
        let st = d.status().unwrap();
        assert_eq!(
            st.setting("conversation-awareness").unwrap().as_bool(),
            Some(true)
        );
        assert_eq!(st.setting("hold-left").unwrap().display(), "Noise control");
        assert_eq!(st.setting("name").unwrap().display(), "Buds 2");
        assert_eq!(st.mode_idx, Some(MODE_TRANSPARENCY));
        assert_eq!(st.auto_pause, Some(false));
    }

    #[test]
    fn bad_values_are_refused_before_sending() {
        let mut d = pro3_session();
        let n = d.t.sent.len();
        assert!(d
            .set("chime-volume", "101")
            .unwrap_err()
            .to_string()
            .contains("0..=100"));
        assert!(d
            .set("hold-left", "dance")
            .unwrap_err()
            .to_string()
            .contains("noise-control"));
        assert!(d
            .set("hearing-protection", "on")
            .unwrap_err()
            .to_string()
            .contains("read-only"));
        assert!(d
            .set("nope", "1")
            .unwrap_err()
            .to_string()
            .contains("no setting"));
        assert!(d.set("mode-cycle", "anc,loud").is_err());
        assert!(d.apply(&VendorCommand::SetSidetone(1)).is_err());
        assert_eq!(d.t.sent.len(), n);
    }

    #[test]
    fn detected_from_vendor_id_and_service_uuid() {
        let mut dev = crate::model::testutil::headset_device(true);
        dev.modalias = Some("bluetooth:v004Cp2027d0422".into());
        dev.uuids = vec![crate::bluez::UUID_A2DP_SINK.into(), UUIDS[0].to_uppercase()];
        assert_eq!(super::super::detect(&dev), Some(VendorKind::Aap));
        dev.uuids = vec![crate::bluez::UUID_A2DP_SINK.into()];
        assert_eq!(
            super::super::detect(&dev),
            None,
            "Apple vendor id alone is not AAP"
        );
        dev.uuids = vec![UUIDS[1].into()];
        dev.modalias = Some("bluetooth:v009Ep4082d0ACE".into());
        assert_eq!(
            super::super::detect(&dev),
            None,
            "the UUID alone is not enough either"
        );
    }

    #[test]
    fn a_silent_device_is_an_error() {
        let mut d = AapDevice::new(Fake::new(vec![]));
        assert!(d.start().unwrap_err().to_string().contains("no AAP reply"));
    }

    #[test]
    fn dump_names_the_frames() {
        let mut d = pro3_session();
        let lines = d.dump().unwrap();
        assert!(lines[0].starts_with("handshake ack"));
        assert!(
            lines.iter().any(|l| l.contains("AirPods Pro 3")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("listening-mode")));
        assert!(lines.iter().any(|l| l.contains("hold-right/hold-left")));
        assert!(lines
            .iter()
            .any(|l| l.contains("right 100% · left 90% charging")));
        assert!(lines.iter().any(|l| l.starts_with("op 0x0055")));
    }
}
