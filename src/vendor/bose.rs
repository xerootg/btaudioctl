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
use super::{Mode, VendorCommand, VendorControl, VendorKind, VendorStatus};
use anyhow::{anyhow, bail, Context, Result};
use std::time::Duration;

pub const VENDOR_ID: u16 = 0x009e;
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
pub trait Transport: Send {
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
    if p.len() < 6 {
        return None;
    }
    let idx = p[0];
    let name_bytes: &[u8] = if p.len() >= 48 {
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
    let configured = p.len() < 48 || p[4] != 0;
    let preset = PRESET_MODES.iter().any(|(i, _)| *i == idx);
    if !preset && (!configured || name.is_empty()) {
        return None;
    }
    let name = if preset {
        PRESET_MODES
            .iter()
            .find(|(i, _)| *i == idx)
            .map(|(_, n)| n.to_string())
            .unwrap()
    } else {
        name
    };
    Some(Mode { idx, name, preset })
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

    fn get(&mut self, addr: (u8, u8)) -> Result<Vec<u8>> {
        let data = self.t.send_recv(&packet(addr, OP_GET, &[]), false)?;
        Ok(self.check(&data, addr)?.payload)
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
    pub fn mode_idx(&mut self) -> Result<u8> {
        self.get(addr::CURRENT_MODE)?
            .first()
            .copied()
            .ok_or_else(|| anyhow!("empty mode reply"))
    }
    /// All configured mode slots: presets 0..3 plus custom profiles.
    pub fn modes(&mut self) -> Result<Vec<Mode>> {
        let data = self
            .t
            .send_recv(&packet(addr::GET_ALL_MODES, OP_START, &[]), true)?;
        let mut modes: Vec<Mode> = parse_frames(&data)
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

    fn status(&mut self) -> Result<VendorStatus> {
        // Battery first: a wrong channel or a dead link fails here fast.
        let battery = self.battery()?;
        let mode_idx = self.mode_idx().ok();
        let modes = self.modes().unwrap_or_default();
        let (cnc, cnc_max) = self.cnc().unwrap_or((0, 10));
        let audio = self.audio_settings().ok();
        Ok(VendorStatus {
            product: self.product_name().unwrap_or_default(),
            firmware: self.firmware().unwrap_or_default(),
            battery: Some(battery),
            mode_idx,
            modes,
            cnc: Some(audio.map(|a| a.cnc).unwrap_or(cnc)),
            cnc_max,
            auto_cnc: audio.map(|a| a.auto_cnc),
            spatial: audio.map(|a| a.spatial),
            wind_block: audio.map(|a| a.wind_block),
            anc_on: audio.map(|a| a.anc_on),
            sidetone: self.sidetone().ok(),
            multipoint: self.multipoint().ok(),
            auto_pause: self.auto_pause().ok(),
            eq: self.eq().unwrap_or_default(),
        })
    }

    fn apply(&mut self, cmd: &VendorCommand) -> Result<()> {
        match *cmd {
            VendorCommand::SetMode(i) => self.set_mode(i),
            VendorCommand::SetCnc(l) => self.set_cnc(l),
            VendorCommand::SetSpatial(s) => self.update_audio_settings(|a| a.spatial = s),
            VendorCommand::SetWind(b) => self.update_audio_settings(|a| a.wind_block = b),
            VendorCommand::SetAnc(b) => self.update_audio_settings(|a| a.anc_on = b),
            VendorCommand::SetSidetone(l) => self.set_sidetone(l),
            VendorCommand::SetMultipoint(b) => self.set_multipoint(b),
            VendorCommand::SetAutoPause(b) => self.set_auto_pause(b),
            VendorCommand::SetEq { bass, mid, treble } => self.set_eq(bass, mid, treble),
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
}
