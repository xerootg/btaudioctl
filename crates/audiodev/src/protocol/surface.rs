//! Microsoft Surface Headphones (Gen 1 & Gen 2) sans-IO adapter.
//!
//! Surface Headphones are built on a Qualcomm/CSR chipset (`0x000A`) and advertise the
//! standard Qualcomm GAIA RFCOMM service (`00001107-d102-11e1-9b23-00025b00a5a5`) over
//! Bluetooth Classic. This adapter connects over that GAIA channel and dynamically probes
//! GAIA v1/v2 (EQ presets, 5-band custom EQ, Bass Boost, 3D Enhancement, Voice Prompts,
//! battery, firmware, codec) and GAIA v3 features.

use super::gaia_v3::{GaiaV3Session, GAIA_SPP_UUID};
use super::ProtocolSession;
use crate::markdown::ProtocolDoc;
use crate::schema::{
    ChannelSpec, DeviceCommand, DeviceDescriptor, DeviceState, FeedOutcome, OutgoingPacket,
    ProtocolId, ProtocolMatch,
};
use anyhow::Result;

pub const MICROSOFT_VENDOR_ID: u16 = 0x0006;
pub const SURFACE_AUDIO_UUID: &str = "d4c91000-8e8b-4a30-8f00-1e4a6f470000";

const SURFACE_EQ_FREQS: [(u32, &str); 5] = [
    (60, "60"),
    (250, "250"),
    (1000, "1k"),
    (4000, "4k"),
    (14000, "14k"),
];

pub fn detect(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let lower = desc.name.to_ascii_lowercase();
    let has_surface_uuid = desc
        .service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(SURFACE_AUDIO_UUID));
    let has_gaia_uuid = desc
        .service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(GAIA_SPP_UUID));
    let is_ms_surface = lower.contains("surface headphones")
        || lower.contains("surface earbuds")
        || (desc.vendor_id == Some(MICROSOFT_VENDOR_ID)
            && lower.contains("surface")
            && has_gaia_uuid);
    if !has_surface_uuid && !is_ms_surface {
        return None;
    }
    let uuid = if has_gaia_uuid || !has_surface_uuid {
        GAIA_SPP_UUID
    } else {
        SURFACE_AUDIO_UUID
    };
    Some(ProtocolMatch {
        protocol: ProtocolId::MicrosoftSurface,
        channel: ChannelSpec::Rfcomm {
            uuid: uuid.to_string(),
            channels: vec![1, 2, 4, 6],
        },
        verified: false,
        product_hint: Some(if desc.name.is_empty() {
            "Surface Headphones".into()
        } else {
            desc.name.clone()
        }),
        note: Some(
            "Connects over Surface Headphones' Qualcomm GAIA RFCOMM service and probes supported EQ, prompt, and device controls."
                .into(),
        ),
    })
}

pub fn protocol_doc() -> ProtocolDoc {
    ProtocolDoc {
        protocol: ProtocolId::MicrosoftSurface,
        transport_summary: format!("Bluetooth Classic RFCOMM (Qualcomm GAIA `{GAIA_SPP_UUID}`)"),
        detection_summary: format!(
            "Microsoft VID `0x{MICROSOFT_VENDOR_ID:04x}` + Surface Headphones name or service UUID"
        ),
        verified_models: vec![],
        capabilities: vec![
            "Qualcomm/CSR GAIA v1/v2 & v3 dynamic feature probing over RFCOMM".into(),
            "5-band equalizer (60 Hz, 250 Hz, 1 kHz, 4 kHz, 14 kHz) and EQ presets".into(),
            "Voice prompts, bass boost, 3D audio enhancement, battery, and firmware readout".into(),
        ],
        notes: vec![],
    }
}

pub struct SurfaceHeadphonesSession {
    inner: GaiaV3Session,
}

impl SurfaceHeadphonesSession {
    pub fn new(desc: &DeviceDescriptor) -> Self {
        Self {
            inner: GaiaV3Session::with_profile(
                desc,
                ProtocolId::MicrosoftSurface,
                "Microsoft".into(),
                SURFACE_EQ_FREQS,
                false,
            ),
        }
    }
}

impl ProtocolSession for SurfaceHeadphonesSession {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::MicrosoftSurface
    }

    fn initial_packets(&mut self) -> Vec<OutgoingPacket> {
        self.inner.initial_packets()
    }

    fn refresh_packets(&mut self) -> Vec<OutgoingPacket> {
        self.inner.refresh_packets()
    }

    fn feed_bytes(&mut self, bytes: &[u8]) -> FeedOutcome {
        self.inner.feed_bytes(bytes)
    }

    fn state(&self) -> DeviceState {
        self.inner.state()
    }

    fn build_command(&mut self, cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>> {
        self.inner.build_command(cmd)
    }

    fn dump_lines(&self) -> Vec<String> {
        self.inner.dump_lines()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::gaia_v3::{build_v1_packet, v1_cmd, CSR_VENDOR_ID};

    #[test]
    fn surface_detects_over_gaia_uuid_and_handles_v1_eq() {
        let desc = DeviceDescriptor {
            name: "Surface Headphones".into(),
            service_uuids: vec![GAIA_SPP_UUID.into()],
            ..Default::default()
        };
        let m = detect(&desc).expect("should match Surface Headphones");
        assert_eq!(m.protocol, ProtocolId::MicrosoftSurface);
        assert!(matches!(m.channel, ChannelSpec::Rfcomm { ref uuid, .. } if uuid == GAIA_SPP_UUID));

        let mut s = SurfaceHeadphonesSession::new(&desc);
        let ack = build_v1_packet(
            CSR_VENDOR_ID,
            v1_cmd::GET_EQ_CONTROL | v1_cmd::ACK_MASK,
            &[0x00, 0x01],
        );
        let out = s.feed_bytes(&ack);
        assert!(out.state_changed);
        let st = s.state();
        assert_eq!(st.vendor, "Microsoft");
        assert_eq!(st.eq.unwrap().bands.len(), 5);
    }
}
