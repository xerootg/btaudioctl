//! Bose BMAP (Bose Messaging and Protocol) over RFCOMM.
//!
//! Framing and function addresses follow the open-source bosectl project
//! (MIT), which reverse engineered and verified them on real hardware.
//! Packet: `[fblock, func, flags, payload_len, payload...]`, flags low
//! nibble = operator. GET and SETGET need no authentication on the blocks
//! used here; SET does, so we never use it.
//!
//! Only the QuietComfort Ultra Headphones 2nd Gen layout ("wolverine",
//! product 0x4082/0x4083) is wired up. Other Bose models speak the same
//! framing but place features at different addresses or with different
//! payload layouts, so they are refused until verified.

use super::rfcomm::RfcommSocket;
use super::{Mode, ModeSettings, VendorCommand, VendorControl, VendorKind, VendorStatus};
use anyhow::{anyhow, bail, Context, Result};
use std::time::Duration;

#[allow(dead_code)]
pub const VENDOR_ID: u16 = 0x009e;
#[allow(dead_code)]
pub const BMAP_UUID: &str = "00000000-deca-fade-deca-deafdecacaff";
/// Channels to try, in order. Wolverine answers on 2; older models on 8/9.
pub const CHANNELS: [u8; 3] = [2, 8, 9];

#[allow(dead_code)]
pub const OP_SET: u8 = 0;
pub const OP_GET: u8 = 1;
pub const OP_SETGET: u8 = 2;
pub const OP_STATUS: u8 = 3;
pub const OP_ERROR: u8 = 4;
pub const OP_START: u8 = 5;
pub const OP_RESULT: u8 = 6;
pub const OP_PROCESSING: u8 = 7;

/// Function addresses, QC Ultra 2 layout.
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

pub const PRESET_MODES: [(u8, &str); 4] =
    [(0, "quiet"), (1, "aware"), (2, "immersion"), (3, "cinema")];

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

pub fn is_supported(pid: u16) -> bool {
    matches!(pid, 0x4082 | 0x4083)
}

fn error_name(code: u8) -> &'static str {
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

pub fn packet(addr: (u8, u8), op: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![addr.0, addr.1, op & 0x0f, payload.len() as u8];
    p.extend_from_slice(payload);
    p
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub fblock: u8,
    pub func: u8,
    pub op: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    fn addr(&self) -> (u8, u8) {
        (self.fblock, self.func)
    }
}

/// How far a function address is understood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// Verified on hardware (round trips, or documented by bosectl).
    Known,
    /// Field layout inferred from captures; may be wrong in the details.
    Tentative,
    /// Seen on the wire, meaning unknown.
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decoded {
    pub name: &'static str,
    pub confidence: Confidence,
    pub fields: Vec<(&'static str, String)>,
}

fn op_name(op: u8) -> &'static str {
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

/// Decode one frame by function address. Everything the adapter reads for
/// `status()` is `Known`; the rest of what the headset volunteers in the
/// mode dump is `Tentative` or `Unknown` and shown with raw bytes.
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
                fields.push(("slot", m.idx.to_string()));
                fields.push(("name", m.name.clone()));
                fields.push(("icon", format!("{:#04x}", m.icon)));
                fields.push(("preset", m.preset.to_string()));
                if let Some(s) = m.settings {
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
                    let extra = p.get(48..).map(hex).unwrap_or_default();
                    fields.push((
                        "tail",
                        format!("{} .. {} {}", hex(&p[38..41]), reserved, extra)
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

/// One text line per frame: address, op, name, confidence, fields, raw bytes.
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
            hex(&f.payload)
        }
    )
}

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Split concatenated frames; stops at the first malformed one.
pub fn parse_frames(data: &[u8]) -> Vec<Frame> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + 4 <= data.len() {
        let op = data[pos + 2] & 0x0f;
        if op > OP_PROCESSING {
            break;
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
    out
}

/// Byte transport under the protocol. Mocked in tests.
pub trait Transport: Send + Sync {
    /// Send one packet and return whatever the device answers. With
    /// `drain`, keep reading until the device goes quiet (multi-frame
    /// replies such as the mode list).
    fn send_recv(&mut self, pkt: &[u8], drain: bool) -> Result<Vec<u8>>;
}

pub struct RfcommTransport {
    sock: RfcommSocket,
    timeout: Duration,
}

impl RfcommTransport {
    pub fn connect(address: &str, channel: u8) -> Result<Self> {
        let timeout = Duration::from_secs(3);
        Ok(RfcommTransport {
            sock: RfcommSocket::connect(address, channel, timeout)?,
            timeout,
        })
    }

    /// Drop late replies and unsolicited STATUS frames so they are not read
    /// as the answer to the next request.
    fn discard_pending(&self) {
        let mut buf = [0u8; 4096];
        for _ in 0..64 {
            match self.sock.recv(&mut buf, true) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

impl Transport for RfcommTransport {
    fn send_recv(&mut self, pkt: &[u8], drain: bool) -> Result<Vec<u8>> {
        self.discard_pending();
        self.sock.send(pkt).context("sending to headset")?;
        std::thread::sleep(Duration::from_millis(200));
        let mut buf = vec![0u8; 4096];
        let n = self
            .sock
            .recv(&mut buf, false)
            .context("no response from headset")?;
        if n == 0 {
            bail!("headset closed the control channel");
        }
        let mut data = buf[..n].to_vec();
        if drain {
            self.sock.set_timeout(Duration::from_millis(500))?;
            loop {
                match self.sock.recv(&mut buf, false) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => data.extend_from_slice(&buf[..n]),
                }
            }
            self.sock.set_timeout(self.timeout)?;
        }
        Ok(data)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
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
        Some(AudioSettings {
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

/// Mode slot as reported by a 48-byte ModeConfig STATUS (wolverine layout).
pub fn parse_mode_config(p: &[u8]) -> Option<Mode> {
    parse_mode_config_full(p).filter(|m| m.preset || !m.name.is_empty())
}

/// Layout of a 48-byte mode slot frame (captured on a QC Ultra 2nd Gen):
/// `[0] slot  [1..3] prompt  [3] user_configurable  [4] configured  [5] favorite
/// [6..38] name (NUL-padded)  [38..41] 0  [41] mutability_mask  [42] cnc
/// [43] auto_cnc  [44] spatial  [45] reserved  [46] wind_block  [47] anc_on`.
/// Shorter frames (older firmware) carry the name at `[3..35]` and no settings.
fn parse_mode_config_full(p: &[u8]) -> Option<Mode> {
    if p.len() < 6 {
        return None;
    }
    let idx = p[0];
    let has_full = p.len() >= 44;
    let name_bytes: &[u8] = if has_full {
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
    let name = String::from_utf8_lossy(&name_bytes[..end]).into_owned();
    let configured = !has_full || p[4] != 0;
    let preset = PRESET_MODES.iter().any(|(i, _)| *i == idx);
    if !preset && !configured {
        return None;
    }
    let icon = if has_full { p[2] } else { 0 };
    let settings = if has_full {
        let has_spatial = p.len() >= 45 && p[44] != 0xff;
        let has_wind = p.len() >= 47 && p[46] <= 1;
        let has_anc = p.len() >= 48 && p[47] <= 1;
        Some(ModeSettings {
            cnc: p[42],
            auto_cnc: p[43] == 1,
            spatial: if has_spatial { p[44] } else { 0 },
            wind_block: has_wind && p[46] == 1,
            anc_on: !has_anc || p[47] == 1,
        })
    } else {
        None
    };
    let name = if preset {
        PRESET_MODES
            .iter()
            .find(|(i, _)| *i == idx)
            .map(|(_, n)| n.to_string())
            .unwrap()
    } else {
        name
    };
    Some(Mode {
        idx,
        name,
        preset,
        icon,
        settings,
    })
}

pub struct BoseDevice<T: Transport> {
    t: T,
}

impl<T: Transport> BoseDevice<T> {
    pub fn new(t: T) -> Self {
        BoseDevice { t }
    }

    fn check(&self, data: &[u8], addr: (u8, u8)) -> Result<Frame> {
        let frames = parse_frames(data);
        for f in frames.iter().filter(|f| f.addr() != addr) {
            tracing::debug!(frame = %render_frame(f), "unsolicited bmap frame");
        }
        if let Some(f) = frames.iter().find(|f| f.addr() == addr) {
            if f.op == OP_ERROR {
                let code = f.payload.first().copied().unwrap_or(0);
                bail!(
                    "device error at [{}.{}]: {} ({code})",
                    addr.0,
                    addr.1,
                    error_name(code)
                );
            }
            return Ok(f.clone());
        }
        match frames.first() {
            Some(f) => bail!(
                "out of step: reply came from [{}.{}], expected [{}.{}]; reopen the connection",
                f.fblock,
                f.func,
                addr.0,
                addr.1
            ),
            None => bail!("empty or invalid response for [{}.{}]", addr.0, addr.1),
        }
    }

    /// Every frame received in answer to one GET, matching or not.
    fn get_frames(&mut self, addr: (u8, u8)) -> Result<Vec<Frame>> {
        let data = self.t.send_recv(&packet(addr, OP_GET, &[]), false)?;
        Ok(parse_frames(&data))
    }
    /// All frames the device sends for the status queries plus the mode
    /// dump, in wire order.
    pub fn dump_frames(&mut self) -> Result<Vec<Frame>> {
        let mut out = Vec::new();
        for a in [
            addr::BATTERY,
            addr::FIRMWARE,
            addr::PRODUCT_NAME,
            addr::CURRENT_MODE,
            addr::CNC,
            addr::AUDIO_SETTINGS,
            addr::SIDETONE,
            addr::MULTIPOINT,
            addr::AUTO_PAUSE,
            addr::EQ,
        ] {
            out.extend(self.get_frames(a)?);
        }
        let data = self
            .t
            .send_recv(&packet(addr::GET_ALL_MODES, OP_START, &[]), true)?;
        out.extend(parse_frames(&data));
        Ok(out)
    }
    fn get(&mut self, addr: (u8, u8)) -> Result<Vec<u8>> {
        self.get_with(addr, &[])
    }
    fn get_with(&mut self, addr: (u8, u8), req_payload: &[u8]) -> Result<Vec<u8>> {
        let data = self
            .t
            .send_recv(&packet(addr, OP_GET, req_payload), false)?;
        let payload = self.check(&data, addr)?.payload;
        tracing::debug!(?addr, payload = %hex(&payload), "bmap get");
        Ok(payload)
    }
    fn setget(&mut self, addr: (u8, u8), payload: &[u8]) -> Result<Frame> {
        let data = self.t.send_recv(&packet(addr, OP_SETGET, payload), false)?;
        self.check(&data, addr)
    }
    fn start(&mut self, addr: (u8, u8), payload: &[u8]) -> Result<Frame> {
        let data = self.t.send_recv(&packet(addr, OP_START, payload), false)?;
        self.check(&data, addr)
    }

    pub fn battery(&mut self) -> Result<u8> {
        self.get(addr::BATTERY)?
            .first()
            .copied()
            .ok_or_else(|| anyhow!("empty battery reply"))
    }
    pub fn firmware(&mut self) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.get(addr::FIRMWARE)?).into_owned())
    }
    pub fn product_name(&mut self) -> Result<String> {
        let p = self.get(addr::PRODUCT_NAME)?;
        Ok(String::from_utf8_lossy(p.get(1..).unwrap_or(&[])).into_owned())
    }
    /// `None` when the device reports 0xff: no mode slot is active because
    /// a setting was changed outside a mode (the app shows "custom").
    pub fn mode_idx(&mut self) -> Result<Option<u8>> {
        let idx = self
            .get(addr::CURRENT_MODE)?
            .first()
            .copied()
            .ok_or_else(|| anyhow!("empty mode reply"))?;
        Ok((idx != 0xff).then_some(idx))
    }
    /// All configured mode slots: presets 0..3 plus custom profiles.
    pub fn modes(&mut self) -> Result<Vec<Mode>> {
        let data = self
            .t
            .send_recv(&packet(addr::GET_ALL_MODES, OP_START, &[]), true)?;
        let frames = parse_frames(&data);
        for f in &frames {
            tracing::debug!(addr = ?f.addr(), op = f.op, payload = %hex(&f.payload), "bmap mode frame");
        }
        let mut modes: Vec<Mode> = frames
            .iter()
            .filter(|f| f.addr() == addr::MODE_CONFIG && f.op == OP_STATUS)
            .filter_map(|f| parse_mode_config(&f.payload))
            .collect();
        for (idx, name) in PRESET_MODES {
            if !modes.iter().any(|m| m.idx == idx) {
                modes.push(Mode {
                    idx,
                    name: name.into(),
                    preset: true,
                    ..Default::default()
                });
            }
        }
        modes.sort_by_key(|m| m.idx);
        modes.dedup_by_key(|m| m.idx);
        Ok(modes)
    }
    /// (current, max) on the raw scale, 0 = max ANC.
    pub fn cnc(&mut self) -> Result<(u8, u8)> {
        let p = self.get(addr::CNC)?;
        if p.len() >= 3 {
            Ok((p[1], p[0].saturating_sub(1)))
        } else {
            Ok((0, 10))
        }
    }
    pub fn audio_settings(&mut self) -> Result<AudioSettings> {
        AudioSettings::parse(&self.get(addr::AUDIO_SETTINGS)?)
            .ok_or_else(|| anyhow!("short audio settings reply"))
    }
    pub fn sidetone(&mut self) -> Result<u8> {
        Ok(self.get(addr::SIDETONE)?.get(1).copied().unwrap_or(0))
    }
    pub fn multipoint(&mut self) -> Result<bool> {
        Ok(self
            .get(addr::MULTIPOINT)?
            .first()
            .map(|b| b & 1 != 0)
            .unwrap_or(false))
    }
    pub fn auto_pause(&mut self) -> Result<bool> {
        Ok(self
            .get(addr::AUTO_PAUSE)?
            .first()
            .map(|b| *b != 0)
            .unwrap_or(false))
    }
    /// 4-byte groups: [min, max, current, band_id].
    pub fn eq(&mut self) -> Result<Vec<(String, i8)>> {
        let p = self.get(addr::EQ)?;
        Ok(p.chunks_exact(4)
            .map(|c| {
                let name = match c[3] {
                    0 => "bass".to_string(),
                    1 => "mid".to_string(),
                    2 => "treble".to_string(),
                    n => format!("band{n}"),
                };
                (name, c[2] as i8)
            })
            .collect())
    }

    pub fn set_mode(&mut self, idx: u8) -> Result<()> {
        let f = self.start(addr::CURRENT_MODE, &[idx, 0])?;
        if f.op != OP_RESULT && f.op != OP_PROCESSING {
            bail!("mode switch not acknowledged (op {})", f.op);
        }
        Ok(())
    }
    fn update_audio_settings(&mut self, f: impl FnOnce(&mut AudioSettings)) -> Result<()> {
        let mut s = self.audio_settings()?;
        f(&mut s);
        self.setget(addr::AUDIO_SETTINGS, &s.build())?;
        Ok(())
    }

    fn update_mode_or_audio_settings(
        &mut self,
        mutability_bit: u8,
        require_mutable: bool,
        require_anc_on: bool,
        field_label: &str,
        f: impl FnOnce(&mut AudioSettings),
    ) -> Result<()> {
        if let Ok(Some(mode_idx)) = self.mode_idx() {
            if let Ok(raw) = self.get_with(addr::MODE_CONFIG, &[mode_idx]) {
                if raw.len() >= 44 {
                    let mask = raw[41];
                    let has_spatial = raw.len() >= 45 && raw[44] != 0xff;
                    let has_wind = raw.len() >= 47 && raw[46] <= 1;
                    let has_anc = raw.len() >= 48 && raw[47] <= 1;
                    let anc_on = !has_anc || raw[47] == 1;
                    let enforce_mutable =
                        require_mutable && (mutability_bit != (1 << 4) || has_anc);
                    if (mask & mutability_bit) == 0 {
                        if enforce_mutable {
                            bail!("{field_label} is not available in this mode");
                        }
                    } else {
                        if require_anc_on && has_anc && !anc_on {
                            bail!("turn on Noise cancelling to use {field_label}");
                        }
                        let mut s = AudioSettings {
                            cnc: raw[42],
                            auto_cnc: raw[43] == 1,
                            spatial: if has_spatial { raw[44] } else { 0 },
                            wind_block: has_wind && raw[46] == 1,
                            anc_on,
                        };
                        f(&mut s);
                        let mut payload = Vec::with_capacity(40);
                        payload.push(mode_idx);
                        payload.push(raw[1]);
                        payload.push(raw[2]);
                        let mut name_buf = [0u8; 32];
                        let name_raw = &raw[6..38];
                        let nul = name_raw
                            .iter()
                            .position(|&b| b == 0)
                            .unwrap_or(name_raw.len());
                        let name_slice = &name_raw[..nul];
                        if name_slice.len() <= 31 {
                            name_buf[..name_slice.len()].copy_from_slice(name_slice);
                        } else {
                            let text = String::from_utf8_lossy(name_slice);
                            let mut len = 31.min(text.len());
                            while len > 0 && !text.is_char_boundary(len) {
                                len -= 1;
                            }
                            name_buf[..len].copy_from_slice(&text.as_bytes()[..len]);
                        }
                        payload.extend_from_slice(&name_buf);
                        payload.push(s.cnc);
                        payload.push(s.auto_cnc as u8);
                        if has_spatial || has_wind || has_anc {
                            payload.push(if has_spatial { s.spatial } else { 0 });
                            payload.push(if has_wind { s.wind_block as u8 } else { 0 });
                        }
                        if has_anc {
                            payload.push(s.anc_on as u8);
                        }
                        self.setget(addr::MODE_CONFIG, &payload)?;
                        return Ok(());
                    }
                }
            }
        }
        self.update_audio_settings(f)
    }
    pub fn set_cnc(&mut self, level: u8) -> Result<()> {
        let (_, max) = self.cnc()?;
        if level > max {
            bail!("noise cancelling level must be 0..={max}");
        }
        self.update_audio_settings(|s| s.cnc = level)
    }
    pub fn set_sidetone(&mut self, level: u8) -> Result<()> {
        self.setget(addr::SIDETONE, &[1, level])?;
        Ok(())
    }
    pub fn set_multipoint(&mut self, on: bool) -> Result<()> {
        self.setget(addr::MULTIPOINT, &[on as u8])?;
        Ok(())
    }
    pub fn set_auto_pause(&mut self, on: bool) -> Result<()> {
        self.setget(addr::AUTO_PAUSE, &[on as u8])?;
        Ok(())
    }
    pub fn set_eq(&mut self, bass: i8, mid: i8, treble: i8) -> Result<()> {
        for (band, v) in [(0u8, bass), (1, mid), (2, treble)] {
            if !(-10..=10).contains(&v) {
                bail!("EQ values must be within -10..=10");
            }
            self.setget(addr::EQ, &[v as u8, band])?;
        }
        Ok(())
    }
}

impl<T: Transport> VendorControl for BoseDevice<T> {
    fn kind(&self) -> VendorKind {
        VendorKind::Bose
    }

    fn dump(&mut self) -> Result<Vec<String>> {
        Ok(self.dump_frames()?.iter().map(render_frame).collect())
    }

    fn status(&mut self) -> Result<VendorStatus> {
        // Battery first: a wrong channel or a dead link fails here fast.
        let battery = self.battery()?;
        let mode_read = self.mode_idx().ok();
        let mode_idx = mode_read.flatten();
        let mode_custom = mode_read == Some(None);
        let modes = self.modes().unwrap_or_default();
        let (cnc, cnc_max) = self.cnc().unwrap_or((0, 10));
        let audio = self.audio_settings().ok();
        let eq = self.eq().unwrap_or_default();
        let eq_bands: Vec<audiodev::schema::EqBand> = eq
            .iter()
            .enumerate()
            .map(|(i, (name, val))| audiodev::schema::EqBand {
                id: name.clone(),
                label: name.clone(),
                freq_hz: match i {
                    0 => Some(100),
                    1 => Some(1000),
                    2 => Some(8000),
                    _ => None,
                },
                min_db: -10.0,
                max_db: 10.0,
                step_db: 1.0,
                value_db: f32::from(*val),
            })
            .collect();
        let mut settings = Vec::new();
        let anc_val = audio.map(|a| a.cnc).unwrap_or(cnc);
        settings.push(super::Setting {
            key: "anc-level".into(),
            label: "Noise cancelling level".into(),
            group: "Noise control".into(),
            kind: super::SettingKind::Range {
                min: 0,
                max: i64::from(cnc_max),
            },
            value: super::SettingValue::Int(i64::from(cnc_max.saturating_sub(anc_val))),
            writable: true,
            note: None,
        });
        if let Some(a) = audio {
            settings.push(super::Setting {
                key: "anc".into(),
                label: "Noise cancelling".into(),
                group: "Noise control".into(),
                kind: super::SettingKind::Toggle,
                value: super::SettingValue::Bool(a.anc_on),
                writable: true,
                note: None,
            });
            settings.push(super::Setting {
                key: "auto-cnc".into(),
                label: "ActiveSense".into(),
                group: "Noise control".into(),
                kind: super::SettingKind::Toggle,
                value: super::SettingValue::Bool(a.auto_cnc),
                writable: true,
                note: None,
            });
            settings.push(super::Setting {
                key: "wind-block".into(),
                label: "Wind block".into(),
                group: "Noise control".into(),
                kind: super::SettingKind::Toggle,
                value: super::SettingValue::Bool(a.wind_block),
                writable: true,
                note: None,
            });
            settings.push(super::Setting {
                key: "spatial".into(),
                label: "Immersive audio".into(),
                group: "Sound".into(),
                kind: super::SettingKind::Choice {
                    options: vec![
                        super::Choice::new("off", "Off"),
                        super::Choice::new("room", "Still (Room)"),
                        super::Choice::new("head", "Motion (Head)"),
                    ],
                },
                value: super::SettingValue::Text(super::spatial_name(a.spatial).into()),
                writable: true,
                note: None,
            });
        }
        let sidetone = self.sidetone().ok();
        if let Some(st) = sidetone {
            settings.push(super::Setting {
                key: "sidetone".into(),
                label: "Sidetone".into(),
                group: "Calls".into(),
                kind: super::SettingKind::Choice {
                    options: vec![
                        super::Choice::new("off", "Off"),
                        super::Choice::new("low", "Low"),
                        super::Choice::new("medium", "Medium"),
                        super::Choice::new("high", "High"),
                    ],
                },
                value: super::SettingValue::Text(super::sidetone_name(st).into()),
                writable: true,
                note: None,
            });
        }
        let multipoint = self.multipoint().ok();
        if let Some(mp) = multipoint {
            settings.push(super::Setting {
                key: "multipoint".into(),
                label: "Multipoint".into(),
                group: "Connection".into(),
                kind: super::SettingKind::Toggle,
                value: super::SettingValue::Bool(mp),
                writable: true,
                note: None,
            });
        }
        let auto_pause = self.auto_pause().ok();
        if let Some(ap) = auto_pause {
            settings.push(super::Setting {
                key: "auto-pause".into(),
                label: "On-head auto-pause".into(),
                group: "Controls".into(),
                kind: super::SettingKind::Toggle,
                value: super::SettingValue::Bool(ap),
                writable: true,
                note: None,
            });
        }
        Ok(VendorStatus {
            product: self.product_name().unwrap_or_default(),
            firmware: self.firmware().unwrap_or_default(),
            battery: Some(battery),
            mode_idx,
            mode_custom,
            modes,
            cnc: Some(anc_val),
            cnc_max,
            auto_cnc: audio.map(|a| a.auto_cnc),
            spatial: audio.map(|a| a.spatial),
            wind_block: audio.map(|a| a.wind_block),
            anc_on: audio.map(|a| a.anc_on),
            sidetone,
            multipoint,
            auto_pause,
            eq,
            eq_bands,
            parts: Vec::new(),
            settings,
        })
    }

    fn apply(&mut self, cmd: &VendorCommand) -> Result<()> {
        match cmd {
            VendorCommand::Set { key, value } => match key.as_str() {
                "anc-level" => {
                    let (_, max) = self.cnc()?;
                    let strength: u8 = value
                        .trim()
                        .parse()
                        .with_context(|| format!("anc-level takes 0..={max}, got '{value}'"))?;
                    if strength > max {
                        bail!("anc-level takes 0..={max}, got '{value}'");
                    }
                    self.set_cnc(max - strength)
                }
                "anc" => {
                    let on = audiodev::schema::parse_bool(value)?;
                    self.update_mode_or_audio_settings(
                        1 << 4,
                        true,
                        false,
                        "Noise cancelling",
                        |a| a.anc_on = on,
                    )
                }
                "auto-cnc" => {
                    let on = audiodev::schema::parse_bool(value)?;
                    self.update_mode_or_audio_settings(1 << 1, true, on, "ActiveSense", |a| {
                        a.auto_cnc = on
                    })
                }
                "wind-block" | "wind" => {
                    let on = audiodev::schema::parse_bool(value)?;
                    self.update_mode_or_audio_settings(1 << 3, true, on, "Wind block", |a| {
                        a.wind_block = on
                    })
                }
                "spatial" => {
                    let s = super::spatial_value(value).with_context(|| {
                        format!("spatial takes off, room, or head; got '{value}'")
                    })?;
                    self.update_mode_or_audio_settings(
                        1 << 2,
                        false,
                        false,
                        "Immersive audio",
                        |a| a.spatial = s,
                    )
                }
                "sidetone" => {
                    let l = super::sidetone_value(value).with_context(|| {
                        format!("sidetone takes off, low, medium, or high; got '{value}'")
                    })?;
                    self.set_sidetone(l)
                }
                "multipoint" => self.set_multipoint(audiodev::schema::parse_bool(value)?),
                "auto-pause" | "autopause" => {
                    self.set_auto_pause(audiodev::schema::parse_bool(value)?)
                }
                _ => bail!("Bose headsets have no setting '{key}'"),
            },
            VendorCommand::SetMode(i) => self.set_mode(*i),
            VendorCommand::SetCnc(l) => self.set_cnc(*l),
            VendorCommand::SetSpatial(s) => {
                self.update_mode_or_audio_settings(1 << 2, false, false, "Immersive audio", |a| {
                    a.spatial = *s
                })
            }
            VendorCommand::SetWind(b) => {
                self.update_mode_or_audio_settings(1 << 3, true, *b, "Wind block", |a| {
                    a.wind_block = *b
                })
            }
            VendorCommand::SetAnc(b) => {
                self.update_mode_or_audio_settings(1 << 4, true, false, "Noise cancelling", |a| {
                    a.anc_on = *b
                })
            }
            VendorCommand::SetSidetone(l) => self.set_sidetone(*l),
            VendorCommand::SetMultipoint(b) => self.set_multipoint(*b),
            VendorCommand::SetAutoPause(b) => self.set_auto_pause(*b),
            VendorCommand::SetEq { bass, mid, treble } => self.set_eq(*bass, *mid, *treble),
            VendorCommand::SetEqBand { band_id, value_db } => {
                if !value_db.is_finite() {
                    bail!("EQ value must be finite");
                }
                let band_num: u8 = match band_id.to_ascii_lowercase().as_str() {
                    "bass" | "0" => 0,
                    "mid" | "1" => 1,
                    "treble" | "2" => 2,
                    other => bail!("unknown Bose EQ band '{other}'"),
                };
                let v = value_db.round() as i32;
                if !(-10..=10).contains(&v) {
                    bail!("EQ values must be within -10..=10");
                }
                self.setget(addr::EQ, &[(v as i8) as u8, band_num])?;
                Ok(())
            }
        }
    }
}

/// Open the control channel, probing the known RFCOMM channels and
/// verifying each with a battery read. The headset refuses a new RFCOMM
/// connection for a moment after the previous one closed, so each pass is
/// retried a few times with a short pause.
pub fn connect(address: &str) -> Result<BoseDevice<RfcommTransport>> {
    let mut errors: Vec<String> = Vec::new();
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(700));
        }
        for ch in CHANNELS {
            match RfcommTransport::connect(address, ch) {
                Ok(t) => {
                    let mut dev = BoseDevice::new(t);
                    match dev.battery() {
                        Ok(_) => return Ok(dev),
                        Err(e) => {
                            errors.push(format!("channel {ch}: answered but not BMAP ({e:#})"))
                        }
                    }
                }
                Err(e) => errors.push(format!("channel {ch}: {}", root_cause(&e))),
            }
        }
    }
    errors.dedup();
    Err(anyhow!(
        "no BMAP channel on {address}: {}",
        errors.join("; ")
    ))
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

    /// Scripted transport: each send pops the next canned reply.
    struct Fake {
        sent: Vec<Vec<u8>>,
        replies: VecDeque<Vec<u8>>,
    }
    impl Fake {
        fn new(replies: Vec<Vec<u8>>) -> Self {
            Fake {
                sent: vec![],
                replies: replies.into(),
            }
        }
    }
    impl Transport for Fake {
        fn send_recv(&mut self, pkt: &[u8], _drain: bool) -> Result<Vec<u8>> {
            self.sent.push(pkt.to_vec());
            self.replies
                .pop_front()
                .ok_or_else(|| anyhow!("no scripted reply"))
        }
    }

    fn reply(addr: (u8, u8), op: u8, payload: &[u8]) -> Vec<u8> {
        packet(addr, op, payload)
    }

    #[test]
    fn packet_framing() {
        assert_eq!(packet((31, 3), OP_GET, &[]), vec![31, 3, 1, 0]);
        assert_eq!(packet((31, 3), OP_START, &[2, 0]), vec![31, 3, 5, 2, 2, 0]);
        let frames = parse_frames(&[2, 2, 3, 1, 87, 31, 3, 3, 1, 0, 9, 9]);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].payload, vec![87]);
        assert_eq!(frames[1].addr(), (31, 3));
    }

    #[test]
    fn get_battery_and_errors() {
        let mut d = BoseDevice::new(Fake::new(vec![
            reply(addr::BATTERY, OP_STATUS, &[73]),
            reply(addr::BATTERY, OP_ERROR, &[5]),
            reply(addr::CNC, OP_STATUS, &[11, 4, 1]),
        ]));
        assert_eq!(d.battery().unwrap(), 73);
        let e = d.battery().unwrap_err().to_string();
        assert!(e.contains("needs auth"), "{e}");
        let e = d.battery().unwrap_err().to_string();
        assert!(e.contains("out of step"), "{e}");
        assert_eq!(d.t.sent[0], vec![2, 2, 1, 0]);
    }

    #[test]
    fn mode_list_from_status_frames() {
        let mut custom = vec![6u8, 0, 0, 1, 1, 0];
        custom.extend_from_slice(b"Office\0");
        custom.resize(38, 0);
        custom.extend_from_slice(&[0, 0, 0, 0, 3, 0, 1, 1, 0, 1]);
        assert_eq!(custom.len(), 48);
        let mut unconfigured = custom.clone();
        unconfigured[0] = 7;
        unconfigured[4] = 0;
        let mut data = reply(addr::MODE_CONFIG, OP_STATUS, &[0, 0, 1, 0, 1, 0]);
        data.extend(reply(addr::MODE_CONFIG, OP_STATUS, &custom));
        data.extend(reply(addr::MODE_CONFIG, OP_STATUS, &unconfigured));
        let mut d = BoseDevice::new(Fake::new(vec![data]));
        let modes = d.modes().unwrap();
        let names: Vec<(u8, &str, bool)> = modes
            .iter()
            .map(|m| (m.idx, m.name.as_str(), m.preset))
            .collect();
        assert_eq!(
            names,
            vec![
                (0, "quiet", true),
                (1, "aware", true),
                (2, "immersion", true),
                (3, "cinema", true),
                (6, "Office", false)
            ]
        );
    }

    #[test]
    fn set_cnc_reads_then_writes_settings() {
        let mut d = BoseDevice::new(Fake::new(vec![
            reply(addr::CNC, OP_STATUS, &[11, 0, 1]),
            reply(addr::AUDIO_SETTINGS, OP_STATUS, &[0, 0, 2, 1, 1]),
            reply(addr::AUDIO_SETTINGS, OP_STATUS, &[7, 0, 2, 1, 1]),
        ]));
        d.set_cnc(7).unwrap();
        assert_eq!(d.t.sent[2], vec![31, 10, 2, 5, 7, 0, 2, 1, 1]);
        let mut d = BoseDevice::new(Fake::new(vec![reply(addr::CNC, OP_STATUS, &[11, 0, 1])]));
        assert!(d.set_cnc(11).is_err());
    }

    #[test]
    fn set_mode_needs_result_or_processing() {
        let mut d = BoseDevice::new(Fake::new(vec![
            reply(addr::CURRENT_MODE, OP_RESULT, &[]),
            reply(addr::CURRENT_MODE, OP_STATUS, &[1]),
        ]));
        d.set_mode(1).unwrap();
        assert_eq!(d.t.sent[0], vec![31, 3, 5, 2, 1, 0]);
        assert!(d.set_mode(1).is_err());
    }

    #[test]
    fn status_summary() {
        let s = VendorStatus {
            mode_idx: Some(0),
            modes: vec![Mode {
                idx: 0,
                icon: 0,
                settings: None,
                name: "quiet".into(),
                preset: true,
            }],
            cnc: Some(0),
            cnc_max: 10,
            ..Default::default()
        };
        assert_eq!(s.summary(), "Quiet · ANC 10/10");
        assert_eq!(s.anc_strength(), Some(10));
    }

    #[test]
    fn decodes_captured_mode_dump_frames() {
        // Frames a QC Ultra 2nd Gen volunteers after GET_ALL_MODES.
        let slot = Frame {
            fblock: 31,
            func: 8,
            op: OP_STATUS,
            payload: vec![0x0b, 0x00, 0x1f],
        };
        let d = decode_frame(&slot);
        assert_eq!(d.name, "mode slot usage");
        assert_eq!(d.confidence, Confidence::Tentative);
        assert!(d
            .fields
            .iter()
            .any(|(k, v)| *k == "configured-mask" && v == "0x1f"));

        let cur = Frame {
            fblock: 31,
            func: 3,
            op: OP_STATUS,
            payload: vec![0xff],
        };
        assert!(decode_frame(&cur).fields[0].1.contains("none active"));

        let mut custom = vec![0x04, 0x00, 0x15, 0x01, 0x01, 0x01];
        custom.extend_from_slice(b"Run");
        custom.resize(38, 0);
        custom.extend_from_slice(&[0, 0, 0, 0x1d, 0, 0, 0, 1, 1, 1]);
        let m = parse_mode_config(&custom).unwrap();
        assert_eq!(
            (m.idx, m.name.as_str(), m.preset, m.icon),
            (4, "Run", false, 0x15)
        );
        let s = m.settings.unwrap();
        assert!(s.wind_block && s.anc_on && !s.auto_cnc && s.cnc == 0 && s.spatial == 0);

        let unknown = Frame {
            fblock: 31,
            func: 11,
            op: OP_STATUS,
            payload: vec![0x1f, 0xff, 0xff, 0xff, 0xff],
        };
        let line = render_frame(&unknown);
        assert!(
            line.contains("[unknown]") && line.contains("raw: 1f ff ff ff ff"),
            "{line}"
        );
    }

    #[test]
    fn current_mode_ff_is_custom() {
        let mut dev = BoseDevice::new(Fake::new(vec![reply(
            addr::CURRENT_MODE,
            OP_STATUS,
            &[0xff],
        )]));
        assert_eq!(dev.mode_idx().unwrap(), None);
    }

    #[test]
    fn auto_cnc_updates_active_mode_config_slot() {
        let mut aware = vec![1u8, 0x00, 0x02, 0, 1, 1];
        aware.resize(38, 0);
        aware.extend_from_slice(&[0, 0, 0, 0x1e, 10, 0, 0, 1, 0, 1]);
        assert_eq!(aware.len(), 48);
        let mut aware_on = aware.clone();
        aware_on[43] = 1;
        let mut dev = BoseDevice::new(Fake::new(vec![
            reply(addr::CURRENT_MODE, OP_STATUS, &[1]),
            reply(addr::MODE_CONFIG, OP_STATUS, &aware),
            reply(addr::MODE_CONFIG, OP_STATUS, &aware_on),
        ]));
        use super::VendorControl;
        dev.apply(&VendorCommand::Set {
            key: "auto-cnc".into(),
            value: "on".into(),
        })
        .unwrap();
        assert_eq!(dev.t.sent.len(), 3);
        assert_eq!(dev.t.sent[1], vec![31, 6, OP_GET, 1, 1]);
        assert_eq!(dev.t.sent[2].len(), 4 + 40);
        assert_eq!(&dev.t.sent[2][..4], &[31, 6, OP_SETGET, 40]);
        assert_eq!(&dev.t.sent[2][4 + 35..4 + 40], &[10, 1, 0, 0, 1]);

        // Quiet mode (mutability mask 0x1d: auto_cnc bit clear) rejects ActiveSense writes.
        let mut quiet = aware.clone();
        quiet[0] = 0;
        quiet[41] = 0x1d;
        let mut dev2 = BoseDevice::new(Fake::new(vec![
            reply(addr::CURRENT_MODE, OP_STATUS, &[0]),
            reply(addr::MODE_CONFIG, OP_STATUS, &quiet),
        ]));
        assert!(dev2
            .apply(&VendorCommand::Set {
                key: "auto-cnc".into(),
                value: "on".into(),
            })
            .is_err());
    }
}
