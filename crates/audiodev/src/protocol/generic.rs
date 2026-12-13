//! Generic audio device fallback for any connected Bluetooth headset/DAC or
//! USB Audio Class (UAC) DAC without a dedicated proprietary control protocol.

use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    DeviceCommand, DeviceDescriptor, DeviceState, FeedOutcome, FormFactor, OutgoingPacket,
    ProtocolId, Setting, SettingKind, SettingValue, TransportKind,
};
use anyhow::{bail, Result};

pub fn protocol_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::GenericAudio,
        transport_summary:
            "System Bluetooth / USB Audio Class metadata (no proprietary side channel)".into(),
        detection_summary: "Fallback for every connected Bluetooth or USB audio device".into(),
        verified_models: vec!["Any Bluetooth A2DP/HFP device or USB Audio Class DAC".into()],
        capabilities: vec![
            "Standard battery percentage, active Bluetooth codec, or USB sample rate and bit depth"
                .into(),
            "Vendor/product IDs and advertised service UUIDs for protocol identification".into(),
        ],
        notes: vec![],
    }
}

pub struct GenericAudioSession {
    desc: DeviceDescriptor,
}

impl GenericAudioSession {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        Self { desc: desc.clone() }
    }
}

impl ProtocolSession for GenericAudioSession {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::GenericAudio
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        Vec::new()
    }

    fn feed_bytes(&mut self, _bytes: &[u8]) -> FeedOutcome {
        FeedOutcome {
            state_changed: false,
            outgoing: Vec::new(),
            decoded_frames: Vec::new(),
            error: None,
        }
    }

    fn state(&self) -> DeviceState {
        let is_usb = self.desc.transports.contains(&TransportKind::UsbAudio);
        let mut settings = Vec::new();
        settings.push(Setting {
            key: "transport".into(),
            label: "Connection".into(),
            description: None,
            group: "Device".into(),
            kind: SettingKind::Info,
            value: SettingValue::Text(if is_usb {
                "USB audio".into()
            } else {
                "Bluetooth".into()
            }),
            writable: false,
            blocked_reason: None,
            echoed: true,
            needs_worn: false,
        });
        if let Some(codec) = &self.desc.active_codec {
            settings.push(Setting {
                key: "active-codec".into(),
                label: "Active codec".into(),
                description: None,
                group: "Audio".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(codec.clone()),
                writable: false,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let Some(hz) = self.desc.sample_rate_hz {
            let bits = self
                .desc
                .bit_depth
                .map(|b| format!("{b}-bit / "))
                .unwrap_or_default();
            settings.push(Setting {
                key: "usb-format".into(),
                label: "Audio format".into(),
                description: None,
                group: "Audio".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(format!("{bits}{hz} Hz")),
                writable: false,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        if let (Some(vid), Some(pid)) = (self.desc.vendor_id, self.desc.product_id) {
            settings.push(Setting {
                key: "usb-bt-id".into(),
                label: "Hardware ID".into(),
                description: Some("Vendor and product ID reported by the device.".into()),
                group: "Device".into(),
                kind: SettingKind::Info,
                value: SettingValue::Text(format!("{vid:04x}:{pid:04x}")),
                writable: false,
                blocked_reason: None,
                echoed: true,
                needs_worn: false,
            });
        }
        DeviceState {
            protocol: ProtocolId::GenericAudio,
            vendor: if is_usb { "USB Audio" } else { "Bluetooth" }.into(),
            product: if self.desc.name.is_empty() {
                if is_usb {
                    "USB Audio DAC".into()
                } else {
                    "Bluetooth Audio".into()
                }
            } else {
                self.desc.name.clone()
            },
            model_id: self.desc.product_id.map(|p| format!("0x{p:04x}")),
            firmware: None,
            form_factor: if is_usb {
                FormFactor::UsbDac
            } else {
                FormFactor::Headphones
            },
            battery: self.desc.standard_battery,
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
            eq: None,
            settings,
            active_codec: self.desc.active_codec.clone(),
            ready: true,
        }
    }

    fn build_command(&mut self, _cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>> {
        bail!("this device has no proprietary control protocol")
    }

    fn dump_lines(&self) -> Vec<String> {
        vec![format!(
            "generic device '{}' vid={:?} pid={:?} uuids={:?}",
            self.desc.name, self.desc.vendor_id, self.desc.product_id, self.desc.service_uuids
        )]
    }
}
