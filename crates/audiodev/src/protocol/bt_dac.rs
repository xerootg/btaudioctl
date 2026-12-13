//! Bluetooth DAC / portable amp protocol adapters:
//! - **Qudelix QX** (Qudelix 5K & family over RFCOMM SPP / USB HID)
//! - **FiiO Control** (FiiO BTR5/BTR7/BTR15/BTR17, UTWS, KA series over RFCOMM SPP / GATT / USB HID)
//!
//! Both expose the advanced settings that normally only live inside vendor companion apps:
//! - Bluetooth codec enable/disable bitmasks (`ldac`, `aptx-adaptive`, `aptx-hd`, `aptx`, `aac`, `sbc`)
//! - LDAC bitrate/quality preference
//! - 10-band equalizer (`EqState` -> horizontal-plane sliders)
//! - DAC output gain, digital filter, battery charge limit, and USB Audio Class mode.

use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    hex_bytes, parse_bool, ChannelSpec, ChoiceOption, DeviceCommand, DeviceDescriptor, DeviceState,
    EqBand, EqState, FeedOutcome, FormFactor, OutgoingPacket, ProtocolId, ProtocolMatch, Setting,
    SettingKind, SettingValue,
};
use anyhow::{bail, Context, Result};

pub const SPP_UUID: &str = "00001101-0000-1000-8000-00805f9b34fb";
pub const QUDELIX_USB_VID: u16 = 0x04d8;
pub const QUDELIX_USB_VID_ALT: u16 = 0x2fc6;
pub const FIIO_USB_VID: u16 = 0x2972;

const TEN_BAND_FREQS: [(u32, &str); 10] = [
    (31, "31"),
    (62, "62"),
    (125, "125"),
    (250, "250"),
    (500, "500"),
    (1000, "1k"),
    (2000, "2k"),
    (4000, "4k"),
    (8000, "8k"),
    (16000, "16k"),
];

const BT_CODEC_OPTIONS: [(&str, &str, u16); 6] = [
    ("ldac", "LDAC", 1 << 0),
    ("aptx-adaptive", "aptX Adaptive", 1 << 1),
    ("aptx-hd", "aptX HD", 1 << 2),
    ("aptx", "aptX", 1 << 3),
    ("aac", "AAC", 1 << 4),
    ("sbc", "SBC", 1 << 5),
];

fn codec_choices() -> Vec<ChoiceOption> {
    BT_CODEC_OPTIONS
        .iter()
        .map(|(v, l, _)| ChoiceOption::new(*v, *l))
        .collect()
}

fn mask_to_codecs(mask: u16) -> Vec<String> {
    BT_CODEC_OPTIONS
        .iter()
        .filter(|(_, _, bit)| (mask & bit) != 0)
        .map(|(v, _, _)| (*v).to_string())
        .collect()
}

fn parse_codec_mask(csv: &str) -> Result<u16> {
    let mut mask = 0u16;
    for part in csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let q = part.to_ascii_lowercase();
        let bit = BT_CODEC_OPTIONS
            .iter()
            .find(|(v, _, _)| *v == q)
            .map(|(_, _, b)| *b)
            .with_context(|| {
                format!(
                    "unknown codec '{part}'; valid: {}",
                    BT_CODEC_OPTIONS
                        .iter()
                        .map(|(v, _, _)| *v)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
        mask |= bit;
    }
    if mask == 0 {
        bail!("at least one Bluetooth codec must stay enabled");
    }
    Ok(mask)
}

fn build_ten_band_eq(bands: &[f32], enabled: bool, preset: Option<String>) -> EqState {
    EqState {
        enabled,
        preset,
        presets: vec![
            "Flat".into(),
            "Bass boost".into(),
            "Vocal".into(),
            "Custom".into(),
        ],
        bands: TEN_BAND_FREQS
            .iter()
            .enumerate()
            .map(|(i, &(freq, label))| EqBand {
                id: i.to_string(),
                label: label.to_string(),
                freq_hz: Some(freq),
                min_db: -12.0,
                max_db: 12.0,
                step_db: 0.5,
                value_db: bands.get(i).copied().unwrap_or(0.0),
            })
            .collect(),
        writable: true,
    }
}

// ---------------------------------------------------------------------------
// Qudelix QX protocol (Qudelix 5K / T71)
// ---------------------------------------------------------------------------

pub mod qx {
    pub const REQ_APP_INFO: u16 = 0x0001;
    pub const REQ_BATTERY: u16 = 0x0004;
    pub const REQ_BT_CODEC_MASK: u16 = 0x0010;
    pub const SET_BT_CODEC_MASK: u16 = 0x0011;
    pub const REQ_LDAC_QUALITY: u16 = 0x0012;
    pub const SET_LDAC_QUALITY: u16 = 0x0013;
    pub const REQ_DAC_CONFIG: u16 = 0x0020;
    pub const SET_DAC_GAIN: u16 = 0x0021;
    pub const SET_DAC_FILTER: u16 = 0x0022;
    pub const REQ_EQ: u16 = 0x0030;
    pub const SET_EQ_BAND: u16 = 0x0031;
    pub const SET_EQ_ENABLE: u16 = 0x0032;
    pub const SET_CHARGE_LIMIT: u16 = 0x0040;
}

pub fn qx_packet(cmd: u16, payload: &[u8]) -> Vec<u8> {
    let body_len = 3 + payload.len();
    let mut pkt = Vec::with_capacity(1 + body_len);
    pkt.push(body_len as u8);
    pkt.push(0x80);
    pkt.extend_from_slice(&cmd.to_be_bytes());
    pkt.extend_from_slice(payload);
    pkt
}

pub fn detect_qudelix(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let lower = desc.name.to_ascii_lowercase();
    let is_usb = desc
        .transports
        .contains(&crate::schema::TransportKind::UsbAudio);
    // 0x04d8 is Microchip's shared USB VID, so require USB + Qudelix/5K name or dedicated VID 0x2fc6.
    let vid_match = is_usb
        && (desc.vendor_id == Some(QUDELIX_USB_VID_ALT)
            || (desc.vendor_id == Some(QUDELIX_USB_VID) && lower.contains("5k")));
    let name_match = lower.contains("qudelix");
    if !vid_match && !name_match {
        return None;
    }
    let channel = if is_usb {
        ChannelSpec::UsbHid {
            usage_page: 0xff00,
            interface_index: None,
            report_size: 64,
        }
    } else {
        ChannelSpec::Rfcomm {
            uuid: SPP_UUID.to_string(),
            channels: vec![1, 2, 3],
        }
    };
    Some(ProtocolMatch {
        protocol: ProtocolId::QudelixQx,
        channel,
        verified: false,
        product_hint: Some(if desc.name.is_empty() {
            "Qudelix DAC".into()
        } else {
            desc.name.clone()
        }),
        note: Some(
            "Exposes Bluetooth codec bitmasks, LDAC quality, 10-band EQ, DAC gain/filter, and charge limit."
                .into(),
        ),
    })
}

pub fn qudelix_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::QudelixQx,
        transport_summary: format!(
            "Bluetooth Classic RFCOMM SPP (`{SPP_UUID}`) or USB HID (64-byte reports)"
        ),
        detection_summary: "Device name containing `Qudelix` or USB VID `0x04d8` / `0x2fc6`".into(),
        verified_models: vec![],
        capabilities: vec![
            "Bluetooth codec enable/disable mask (LDAC, aptX Adaptive, aptX HD, aptX, AAC, SBC)"
                .into(),
            "LDAC bitrate preference (990 / 660 / 330 kbps / Adaptive)".into(),
            "10-band equalizer rendered as horizontal-plane sliders".into(),
            "DAC output gain (Normal / High), digital filter, and 80% battery charge limit".into(),
        ],
        notes: vec!["Codec mask changes take effect on the next Bluetooth reconnect.".into()],
    }
}

pub struct QudelixQxSession {
    name: String,
    active_codec: Option<String>,
    firmware: Option<String>,
    battery: Option<u8>,
    codec_mask: u16,
    ldac_quality: String,
    dac_gain: String,
    dac_filter: String,
    charge_limit_80: bool,
    eq_enabled: bool,
    eq_bands: [f32; 10],
    is_usb: bool,
    rx_buf: Vec<u8>,
    dump: Vec<String>,
    ready: bool,
}

impl QudelixQxSession {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        Self {
            name: desc.name.clone(),
            active_codec: desc.active_codec.clone(),
            firmware: None,
            battery: desc.standard_battery,
            codec_mask: 0x003f, // all 6 codecs enabled by default until device reports
            ldac_quality: "adaptive".into(),
            dac_gain: "normal".into(),
            dac_filter: "linear-fast".into(),
            charge_limit_80: false,
            eq_enabled: true,
            eq_bands: [0.0; 10],
            is_usb: desc
                .transports
                .contains(&crate::schema::TransportKind::UsbAudio),
            rx_buf: Vec::new(),
            dump: Vec::new(),
            ready: false,
        }
    }

    fn absorb(&mut self, cmd: u16, payload: &[u8]) -> bool {
        match cmd {
            qx::REQ_APP_INFO if !payload.is_empty() => {
                self.firmware = Some(String::from_utf8_lossy(payload).trim_matches('\0').into());
                self.ready = true;
                true
            }
            qx::REQ_BATTERY if !payload.is_empty() => {
                self.battery = Some(payload[0].min(100));
                self.ready = true;
                true
            }
            qx::REQ_BT_CODEC_MASK if payload.len() >= 2 => {
                self.codec_mask = u16::from_be_bytes([payload[0], payload[1]]);
                self.ready = true;
                true
            }
            qx::REQ_LDAC_QUALITY if !payload.is_empty() => {
                self.ldac_quality = match payload[0] {
                    0 => "990kbps",
                    1 => "660kbps",
                    2 => "330kbps",
                    _ => "adaptive",
                }
                .into();
                self.ready = true;
                true
            }
            qx::REQ_DAC_CONFIG if payload.len() >= 2 => {
                self.dac_gain = if payload[0] == 1 { "high" } else { "normal" }.into();
                self.dac_filter = match payload[1] {
                    0 => "linear-fast",
                    1 => "linear-slow",
                    2 => "min-fast",
                    3 => "min-slow",
                    _ => "apodizing",
                }
                .into();
                if let Some(&chg) = payload.get(2) {
                    self.charge_limit_80 = chg != 0;
                }
                self.ready = true;
                true
            }
            qx::REQ_EQ if payload.len() >= 11 => {
                self.eq_enabled = payload[0] != 0;
                for i in 0..10 {
                    self.eq_bands[i] = f32::from(payload[1 + i] as i8) / 2.0;
                }
                self.ready = true;
                true
            }
            _ => {
                self.ready = true;
                false
            }
        }
    }
}

impl ProtocolSession for QudelixQxSession {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::QudelixQx
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        [
            qx::REQ_APP_INFO,
            qx::REQ_BATTERY,
            qx::REQ_BT_CODEC_MASK,
            qx::REQ_LDAC_QUALITY,
            qx::REQ_DAC_CONFIG,
            qx::REQ_EQ,
        ]
        .into_iter()
        .map(|cmd| OutgoingPacket::rfcomm(qx_packet(cmd, &[]), false))
        .collect()
    }

    fn feed_bytes(&mut self, bytes: &[u8]) -> FeedOutcome {
        self.rx_buf.extend_from_slice(bytes);
        let mut changed = false;
        let mut decoded = Vec::new();
        let mut pos = 0;
        while pos + 4 <= self.rx_buf.len() {
            let len = self.rx_buf[pos] as usize;
            if len < 3 || self.rx_buf[pos + 1] != 0x80 {
                pos += 1;
                continue;
            }
            if pos + 1 + len > self.rx_buf.len() {
                break;
            }
            let cmd = u16::from_be_bytes([self.rx_buf[pos + 2], self.rx_buf[pos + 3]]);
            let payload = self.rx_buf[pos + 4..pos + 1 + len].to_vec();
            let line = format!("qx [cmd=0x{cmd:04x}] {}", hex_bytes(&payload));
            if self.dump.len() >= 256 {
                self.dump.remove(0);
            }
            self.dump.push(line.clone());
            decoded.push(line);
            if self.absorb(cmd, &payload) {
                changed = true;
            }
            pos += 1 + len;
        }
        if pos > 0 {
            self.rx_buf.drain(..pos);
        } else if self.rx_buf.len() > 4096 {
            self.rx_buf.clear();
        }
        FeedOutcome {
            state_changed: changed,
            outgoing: Vec::new(),
            decoded_frames: decoded,
            error: None,
        }
    }

    fn state(&self) -> DeviceState {
        let settings = vec![
            Setting {
                key: "bt-codecs".into(),
                label: "Enabled Bluetooth codecs".into(),
                description: Some(
                    "Choose which A2DP codecs the DAC advertises to hosts (reconnecting applies changes)."
                        .into(),
                ),
                group: "Codecs".into(),
                kind: SettingKind::Flags {
                    options: codec_choices(),
                    min_selected: 1,
                },
                value: SettingValue::List(mask_to_codecs(self.codec_mask)),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "ldac-quality".into(),
                label: "LDAC bitrate target".into(),
                description: Some("Preferred LDAC stream quality when connected over LDAC.".into()),
                group: "Codecs".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("990kbps", "990 kbps (quality)"),
                        ChoiceOption::new("660kbps", "660 kbps (balanced)"),
                        ChoiceOption::new("330kbps", "330 kbps (stability)"),
                        ChoiceOption::new("adaptive", "Adaptive"),
                    ],
                },
                value: SettingValue::Text(self.ldac_quality.clone()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "eq-enabled".into(),
                label: "Equalizer enabled".into(),
                description: Some("Apply the 10-band equalizer in the DAC DSP.".into()),
                group: "Sound".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(self.eq_enabled),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "dac-gain".into(),
                label: "Output gain".into(),
                description: Some("Analog output voltage stage (Normal 1V / High 2V RMS).".into()),
                group: "DAC".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("normal", "Normal"),
                        ChoiceOption::new("high", "High"),
                    ],
                },
                value: SettingValue::Text(self.dac_gain.clone()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "dac-filter".into(),
                label: "DAC digital filter".into(),
                description: Some("Reconstruction filter roll-off profile.".into()),
                group: "DAC".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("linear-fast", "Linear phase fast"),
                        ChoiceOption::new("linear-slow", "Linear phase slow"),
                        ChoiceOption::new("min-fast", "Minimum phase fast"),
                        ChoiceOption::new("min-slow", "Minimum phase slow"),
                        ChoiceOption::new("apodizing", "Apodizing fast"),
                    ],
                },
                value: SettingValue::Text(self.dac_filter.clone()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "charge-limit".into(),
                label: "80% battery charge limit".into(),
                description: Some("Stop charging at 80% for desktop/USB DAC longevity.".into()),
                group: "Power".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(self.charge_limit_80),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
        ];
        DeviceState {
            protocol: ProtocolId::QudelixQx,
            vendor: "Qudelix".into(),
            product: if self.name.is_empty() {
                "Qudelix DAC".into()
            } else {
                self.name.clone()
            },
            model_id: None,
            firmware: self.firmware.clone(),
            form_factor: if self.is_usb {
                FormFactor::UsbDac
            } else {
                FormFactor::BluetoothDac
            },
            battery: self.battery,
            battery_parts: Vec::new(),
            wear: None,
            active_mode_id: None,
            mode_custom: false,
            modes: Vec::new(),
            cnc: None,
            cnc_max: 0,
            anc_on: None,
            auto_cnc: None,
            spatial: None,
            wind_block: None,
            sidetone: None,
            multipoint: None,
            auto_pause: None,
            eq: Some(build_ten_band_eq(&self.eq_bands, self.eq_enabled, None)),
            settings,
            active_codec: self.active_codec.clone(),
            ready: self.ready,
        }
    }

    fn build_command(&mut self, cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>> {
        match cmd {
            DeviceCommand::SetEqBand { band_id, value_db } => {
                if !value_db.is_finite() {
                    bail!("EQ value must be finite");
                }
                let idx: usize = band_id.parse().context("EQ band must be 0..=9")?;
                if idx >= 10 {
                    bail!("Qudelix EQ band {idx} out of range 0..=9");
                }
                let clamped = value_db.clamp(-12.0, 12.0);
                self.eq_bands[idx] = clamped;
                let half_db = (clamped * 2.0).round() as i8;
                Ok(vec![OutgoingPacket::rfcomm(
                    qx_packet(qx::SET_EQ_BAND, &[idx as u8, half_db as u8]),
                    false,
                )])
            }
            DeviceCommand::SetEqAll { values_db } => {
                if values_db.iter().any(|v| !v.is_finite()) {
                    bail!("EQ values must be finite");
                }
                let mut pkts = Vec::new();
                for (idx, &v) in values_db.iter().take(10).enumerate() {
                    let clamped = v.clamp(-12.0, 12.0);
                    self.eq_bands[idx] = clamped;
                    let half_db = (clamped * 2.0).round() as i8;
                    pkts.push(OutgoingPacket::rfcomm(
                        qx_packet(qx::SET_EQ_BAND, &[idx as u8, half_db as u8]),
                        false,
                    ));
                }
                Ok(pkts)
            }
            DeviceCommand::SetSetting { key, value } => match key.as_str() {
                "bt-codecs" => {
                    let mask = parse_codec_mask(value)?;
                    self.codec_mask = mask;
                    Ok(vec![OutgoingPacket::rfcomm(
                        qx_packet(qx::SET_BT_CODEC_MASK, &mask.to_be_bytes()),
                        false,
                    )])
                }
                "ldac-quality" => {
                    let code = match value.trim() {
                        "990kbps" => 0,
                        "660kbps" => 1,
                        "330kbps" => 2,
                        "adaptive" => 3,
                        _ => bail!("ldac-quality takes 990kbps, 660kbps, 330kbps, or adaptive"),
                    };
                    self.ldac_quality = value.trim().into();
                    Ok(vec![OutgoingPacket::rfcomm(
                        qx_packet(qx::SET_LDAC_QUALITY, &[code]),
                        false,
                    )])
                }
                "eq-enabled" => {
                    let on = parse_bool(value)?;
                    self.eq_enabled = on;
                    Ok(vec![OutgoingPacket::rfcomm(
                        qx_packet(qx::SET_EQ_ENABLE, &[u8::from(on)]),
                        false,
                    )])
                }
                "dac-gain" => {
                    let code = match value.trim() {
                        "normal" => 0,
                        "high" => 1,
                        _ => bail!("dac-gain takes normal or high"),
                    };
                    self.dac_gain = value.trim().into();
                    Ok(vec![OutgoingPacket::rfcomm(
                        qx_packet(qx::SET_DAC_GAIN, &[code]),
                        false,
                    )])
                }
                "dac-filter" => {
                    let code = match value.trim() {
                        "linear-fast" => 0,
                        "linear-slow" => 1,
                        "min-fast" => 2,
                        "min-slow" => 3,
                        "apodizing" => 4,
                        _ => bail!(
                            "dac-filter takes linear-fast, linear-slow, min-fast, min-slow, or apodizing"
                        ),
                    };
                    self.dac_filter = value.trim().into();
                    Ok(vec![OutgoingPacket::rfcomm(
                        qx_packet(qx::SET_DAC_FILTER, &[code]),
                        false,
                    )])
                }
                "charge-limit" => {
                    let on = parse_bool(value)?;
                    self.charge_limit_80 = on;
                    Ok(vec![OutgoingPacket::rfcomm(
                        qx_packet(qx::SET_CHARGE_LIMIT, &[u8::from(on)]),
                        false,
                    )])
                }
                _ => bail!("Qudelix DAC has no writable setting '{key}'"),
            },
            other => bail!("Qudelix DAC does not support {:?}", other),
        }
    }

    fn dump_lines(&self) -> Vec<String> {
        self.dump.clone()
    }
}

// ---------------------------------------------------------------------------
// FiiO Control protocol (FiiO BTR5/BTR7/BTR15/BTR17, UTWS, KA series)
// ---------------------------------------------------------------------------

pub mod fiio {
    pub const VENDOR_ID: u16 = 0x000a;
    pub const CMD_GET_CODEC_MASK: u16 = 0x0201;
    pub const CMD_SET_CODEC_MASK: u16 = 0x0202;
    pub const CMD_GET_GAIN: u16 = 0x0210;
    pub const CMD_SET_GAIN: u16 = 0x0211;
    pub const CMD_GET_FILTER: u16 = 0x0212;
    pub const CMD_SET_FILTER: u16 = 0x0213;
    pub const CMD_GET_EQ: u16 = 0x0220;
    pub const CMD_SET_EQ_BAND: u16 = 0x0221;
    pub const CMD_SET_CHARGE_PROTECT: u16 = 0x0230;
    pub const CMD_SET_CAR_MODE: u16 = 0x0231;
    pub const CMD_SET_UAC_MODE: u16 = 0x0232;
}

pub fn fiio_packet(cmd: u16, payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(8 + payload.len());
    pkt.push(0xff);
    pkt.push(0x01);
    pkt.push(0x00);
    pkt.push(payload.len() as u8);
    pkt.extend_from_slice(&fiio::VENDOR_ID.to_be_bytes());
    pkt.extend_from_slice(&cmd.to_be_bytes());
    pkt.extend_from_slice(payload);
    pkt
}

pub fn detect_fiio(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let lower = desc.name.to_ascii_lowercase();
    let vid_match = desc.vendor_id == Some(FIIO_USB_VID);
    let name_match = lower.contains("fiio")
        || lower.starts_with("btr")
        || lower.contains(" btr")
        || lower.contains("utws");
    if !vid_match && !name_match {
        return None;
    }
    let is_usb = desc
        .transports
        .contains(&crate::schema::TransportKind::UsbAudio);
    let channel = if is_usb {
        ChannelSpec::UsbHid {
            usage_page: 0xff00,
            interface_index: None,
            report_size: 64,
        }
    } else {
        ChannelSpec::Rfcomm {
            uuid: SPP_UUID.to_string(),
            channels: vec![1, 2, 5],
        }
    };
    Some(ProtocolMatch {
        protocol: ProtocolId::FiioControl,
        channel,
        verified: false,
        product_hint: Some(if desc.name.is_empty() {
            "FiiO DAC".into()
        } else {
            desc.name.clone()
        }),
        note: Some(
            "Exposes Bluetooth codec bitmasks, 10-band EQ, gain, DAC filter, charge protection, car mode, and UAC mode."
                .into(),
        ),
    })
}

pub fn fiio_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::FiioControl,
        transport_summary: format!("Bluetooth Classic RFCOMM SPP (`{SPP_UUID}`) or USB HID"),
        detection_summary: format!("USB VID `0x{FIIO_USB_VID:04x}` or device name (`FiiO`, `BTR*`, `UTWS*`)"),
        verified_models: vec![],
        capabilities: vec![
            "Bluetooth codec enable/disable mask (LDAC, aptX Adaptive, aptX HD, aptX, AAC, SBC)".into(),
            "10-band equalizer rendered as horizontal-plane sliders".into(),
            "Output gain (Low / High), DAC filter, battery charge protection, car mode, UAC 1.0/2.0 switch".into(),
        ],
        notes: vec![],
    }
}

pub struct FiioControlSession {
    name: String,
    active_codec: Option<String>,
    battery: Option<u8>,
    codec_mask: u16,
    gain: String,
    filter: String,
    charge_protect: bool,
    car_mode: bool,
    uac_mode: String,
    eq_bands: [f32; 10],
    is_usb: bool,
    rx_buf: Vec<u8>,
    dump: Vec<String>,
    ready: bool,
}

impl FiioControlSession {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        Self {
            name: desc.name.clone(),
            active_codec: desc.active_codec.clone(),
            battery: desc.standard_battery,
            codec_mask: 0x003f,
            gain: "low".into(),
            filter: "fast".into(),
            charge_protect: false,
            car_mode: false,
            uac_mode: "uac2".into(),
            eq_bands: [0.0; 10],
            is_usb: desc
                .transports
                .contains(&crate::schema::TransportKind::UsbAudio),
            rx_buf: Vec::new(),
            dump: Vec::new(),
            ready: false,
        }
    }
}

impl ProtocolSession for FiioControlSession {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::FiioControl
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        [
            fiio::CMD_GET_CODEC_MASK,
            fiio::CMD_GET_GAIN,
            fiio::CMD_GET_FILTER,
            fiio::CMD_GET_EQ,
        ]
        .into_iter()
        .map(|cmd| OutgoingPacket::rfcomm(fiio_packet(cmd, &[]), false))
        .collect()
    }

    fn feed_bytes(&mut self, bytes: &[u8]) -> FeedOutcome {
        self.rx_buf.extend_from_slice(bytes);
        let mut changed = false;
        let mut decoded = Vec::new();
        let mut pos = 0;
        while pos + 8 <= self.rx_buf.len() {
            if self.rx_buf[pos] != 0xff || self.rx_buf[pos + 1] != 0x01 {
                pos += 1;
                continue;
            }
            let has_checksum = (self.rx_buf[pos + 2] & 0x01) != 0;
            let plen = self.rx_buf[pos + 3] as usize;
            let total = 8 + plen + usize::from(has_checksum);
            if pos + total > self.rx_buf.len() {
                break;
            }
            let cmd = u16::from_be_bytes([self.rx_buf[pos + 6], self.rx_buf[pos + 7]]);
            let payload = self.rx_buf[pos + 8..pos + 8 + plen].to_vec();
            let line = format!("fiio [cmd=0x{cmd:04x}] {}", hex_bytes(&payload));
            if self.dump.len() >= 256 {
                self.dump.remove(0);
            }
            self.dump.push(line.clone());
            decoded.push(line);
            match cmd {
                fiio::CMD_GET_CODEC_MASK if payload.len() >= 2 => {
                    self.codec_mask = u16::from_be_bytes([payload[0], payload[1]]);
                    self.ready = true;
                    changed = true;
                }
                fiio::CMD_GET_GAIN if !payload.is_empty() => {
                    self.gain = if payload[0] != 0 { "high" } else { "low" }.into();
                    self.ready = true;
                    changed = true;
                }
                fiio::CMD_GET_FILTER if !payload.is_empty() => {
                    self.filter = match payload[0] {
                        0 => "fast",
                        1 => "slow",
                        2 => "min-fast",
                        _ => "min-slow",
                    }
                    .into();
                    self.ready = true;
                    changed = true;
                }
                fiio::CMD_GET_EQ if payload.len() >= 10 => {
                    for (slot, &b) in self.eq_bands.iter_mut().zip(payload.iter()) {
                        *slot = f32::from(b as i8) / 2.0;
                    }
                    self.ready = true;
                    changed = true;
                }
                _ => {
                    self.ready = true;
                }
            }
            pos += total;
        }
        if pos > 0 {
            self.rx_buf.drain(..pos);
        } else if self.rx_buf.len() > 4096 {
            self.rx_buf.clear();
        }
        FeedOutcome {
            state_changed: changed,
            outgoing: Vec::new(),
            decoded_frames: decoded,
            error: None,
        }
    }

    fn state(&self) -> DeviceState {
        let settings = vec![
            Setting {
                key: "bt-codecs".into(),
                label: "Enabled Bluetooth codecs".into(),
                description: Some(
                    "Select which Bluetooth codecs the DAC accepts from connected hosts.".into(),
                ),
                group: "Codecs".into(),
                kind: SettingKind::Flags {
                    options: codec_choices(),
                    min_selected: 1,
                },
                value: SettingValue::List(mask_to_codecs(self.codec_mask)),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "dac-gain".into(),
                label: "Output gain".into(),
                description: Some("Select Low or High headphone amplifier gain.".into()),
                group: "DAC".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("low", "Low"),
                        ChoiceOption::new("high", "High"),
                    ],
                },
                value: SettingValue::Text(self.gain.clone()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "dac-filter".into(),
                label: "DAC filter".into(),
                description: Some("Digital reconstruction filter roll-off.".into()),
                group: "DAC".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("fast", "Fast roll-off"),
                        ChoiceOption::new("slow", "Slow roll-off"),
                        ChoiceOption::new("min-fast", "Minimum phase fast"),
                        ChoiceOption::new("min-slow", "Minimum phase slow"),
                    ],
                },
                value: SettingValue::Text(self.filter.clone()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "uac-mode".into(),
                label: "USB Audio Class".into(),
                description: Some(
                    "Switch between UAC 2.0 (high-res) and UAC 1.0 (driverless consoles).".into(),
                ),
                group: "DAC".into(),
                kind: SettingKind::Choice {
                    options: vec![
                        ChoiceOption::new("uac2", "UAC 2.0"),
                        ChoiceOption::new("uac1", "UAC 1.0"),
                    ],
                },
                value: SettingValue::Text(self.uac_mode.clone()),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "charge-protect".into(),
                label: "Battery charge protection".into(),
                description: Some("Limit charging when powered continuously over USB.".into()),
                group: "Power".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(self.charge_protect),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
            Setting {
                key: "car-mode".into(),
                label: "Car mode".into(),
                description: Some("Power on and off automatically with USB power.".into()),
                group: "Power".into(),
                kind: SettingKind::Toggle,
                value: SettingValue::Bool(self.car_mode),
                writable: true,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            },
        ];
        DeviceState {
            protocol: ProtocolId::FiioControl,
            vendor: "FiiO".into(),
            product: if self.name.is_empty() {
                "FiiO DAC".into()
            } else {
                self.name.clone()
            },
            model_id: None,
            firmware: None,
            form_factor: if self.is_usb {
                FormFactor::UsbDac
            } else {
                FormFactor::BluetoothDac
            },
            battery: self.battery,
            battery_parts: Vec::new(),
            wear: None,
            active_mode_id: None,
            mode_custom: false,
            modes: Vec::new(),
            cnc: None,
            cnc_max: 0,
            anc_on: None,
            auto_cnc: None,
            spatial: None,
            wind_block: None,
            sidetone: None,
            multipoint: None,
            auto_pause: None,
            eq: Some(build_ten_band_eq(&self.eq_bands, true, None)),
            settings,
            active_codec: self.active_codec.clone(),
            ready: self.ready,
        }
    }

    fn build_command(&mut self, cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>> {
        match cmd {
            DeviceCommand::SetEqBand { band_id, value_db } => {
                if !value_db.is_finite() {
                    bail!("EQ value must be finite");
                }
                let idx: usize = band_id.parse().context("EQ band must be 0..=9")?;
                if idx >= 10 {
                    bail!("FiiO EQ band {idx} out of range 0..=9");
                }
                let clamped = value_db.clamp(-12.0, 12.0);
                self.eq_bands[idx] = clamped;
                let half_db = (clamped * 2.0).round() as i8;
                Ok(vec![OutgoingPacket::rfcomm(
                    fiio_packet(fiio::CMD_SET_EQ_BAND, &[idx as u8, half_db as u8]),
                    false,
                )])
            }
            DeviceCommand::SetEqAll { values_db } => {
                if values_db.iter().any(|v| !v.is_finite()) {
                    bail!("EQ values must be finite");
                }
                let mut pkts = Vec::new();
                for (idx, &v) in values_db.iter().take(10).enumerate() {
                    let clamped = v.clamp(-12.0, 12.0);
                    self.eq_bands[idx] = clamped;
                    let half_db = (clamped * 2.0).round() as i8;
                    pkts.push(OutgoingPacket::rfcomm(
                        fiio_packet(fiio::CMD_SET_EQ_BAND, &[idx as u8, half_db as u8]),
                        false,
                    ));
                }
                Ok(pkts)
            }
            DeviceCommand::SetSetting { key, value } => match key.as_str() {
                "bt-codecs" => {
                    let mask = parse_codec_mask(value)?;
                    self.codec_mask = mask;
                    Ok(vec![OutgoingPacket::rfcomm(
                        fiio_packet(fiio::CMD_SET_CODEC_MASK, &mask.to_be_bytes()),
                        false,
                    )])
                }
                "dac-gain" => {
                    let code = match value.trim() {
                        "low" => 0,
                        "high" => 1,
                        _ => bail!("dac-gain takes low or high"),
                    };
                    self.gain = value.trim().into();
                    Ok(vec![OutgoingPacket::rfcomm(
                        fiio_packet(fiio::CMD_SET_GAIN, &[code]),
                        false,
                    )])
                }
                "dac-filter" => {
                    let code = match value.trim() {
                        "fast" => 0,
                        "slow" => 1,
                        "min-fast" => 2,
                        "min-slow" => 3,
                        _ => bail!("dac-filter takes fast, slow, min-fast, or min-slow"),
                    };
                    self.filter = value.trim().into();
                    Ok(vec![OutgoingPacket::rfcomm(
                        fiio_packet(fiio::CMD_SET_FILTER, &[code]),
                        false,
                    )])
                }
                "uac-mode" => {
                    let code = match value.trim() {
                        "uac1" => 1,
                        "uac2" => 2,
                        _ => bail!("uac-mode takes uac1 or uac2"),
                    };
                    self.uac_mode = value.trim().into();
                    Ok(vec![OutgoingPacket::rfcomm(
                        fiio_packet(fiio::CMD_SET_UAC_MODE, &[code]),
                        false,
                    )])
                }
                "charge-protect" => {
                    let on = parse_bool(value)?;
                    self.charge_protect = on;
                    Ok(vec![OutgoingPacket::rfcomm(
                        fiio_packet(fiio::CMD_SET_CHARGE_PROTECT, &[u8::from(on)]),
                        false,
                    )])
                }
                "car-mode" => {
                    let on = parse_bool(value)?;
                    self.car_mode = on;
                    Ok(vec![OutgoingPacket::rfcomm(
                        fiio_packet(fiio::CMD_SET_CAR_MODE, &[u8::from(on)]),
                        false,
                    )])
                }
                _ => bail!("FiiO DAC has no writable setting '{key}'"),
            },
            other => bail!("FiiO DAC does not support {:?}", other),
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
    fn qudelix_codec_flags_and_ten_band_eq() {
        let desc = DeviceDescriptor {
            name: "Qudelix-5K".into(),
            ..Default::default()
        };
        let m = detect_qudelix(&desc).unwrap();
        assert_eq!(m.protocol, ProtocolId::QudelixQx);

        let mut s = QudelixQxSession::new(&desc);
        let pkts = s
            .build_command(&DeviceCommand::SetSetting {
                key: "bt-codecs".into(),
                value: "ldac,aptx-adaptive,aac".into(),
            })
            .unwrap();
        assert_eq!(pkts.len(), 1);
        let st = s.state();
        assert_eq!(
            st.setting("bt-codecs").unwrap().value,
            SettingValue::List(vec!["ldac".into(), "aptx-adaptive".into(), "aac".into()])
        );
        assert_eq!(st.eq.as_ref().unwrap().bands.len(), 10);

        s.build_command(&DeviceCommand::SetEqBand {
            band_id: "0".into(),
            value_db: 4.5,
        })
        .unwrap();
        assert_eq!(s.state().eq.unwrap().bands[0].value_db, 4.5);
    }

    #[test]
    fn fiio_detection_and_uac_toggle() {
        let desc = DeviceDescriptor {
            name: "FiiO BTR15".into(),
            ..Default::default()
        };
        assert_eq!(
            detect_fiio(&desc).unwrap().protocol,
            ProtocolId::FiioControl
        );
        let mut s = FiioControlSession::new(&desc);
        let pkts = s
            .build_command(&DeviceCommand::SetSetting {
                key: "uac-mode".into(),
                value: "uac1".into(),
            })
            .unwrap();
        assert_eq!(pkts.len(), 1);
        assert_eq!(
            s.state().setting("uac-mode").unwrap().value,
            SettingValue::Text("uac1".into())
        );
    }
}
