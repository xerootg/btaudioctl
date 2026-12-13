//! `audiodev` — shared sans-IO protocol library and self-describing capability
//! framework for Bluetooth headsets, earbuds, Bluetooth DACs, and USB DACs.
//!
//! Designed to be driven identically from Linux (`btaudioctl`) and Android
//! (`gemstone` via `audiodev-uniffi`) without duplicating binary protocol code
//! or vendor-specific UI logic.

pub mod markdown;
pub mod protocol;
pub mod schema;

use protocol::{
    apple_aap::AppleAapSession,
    bose_bmap::BoseBmapSession,
    bt_dac::{FiioControlSession, QudelixQxSession},
    gaia_v3::GaiaV3Session,
    generic::GenericAudioSession,
    surface::SurfaceHeadphonesSession,
    ProtocolSession,
};
use schema::{ChannelSpec, DeviceDescriptor, ProtocolId, ProtocolMatch};

/// Match a connected audio device against all registered protocol adapters.
///
/// Order prefers explicit vendor UUIDs/VIDs (Bose, Apple, Qualcomm/Sennheiser,
/// Surface, Qudelix, FiiO) before falling back to [`ProtocolId::GenericAudio`].
pub fn detect(desc: &DeviceDescriptor) -> ProtocolMatch {
    if let Some(m) = protocol::bose_bmap::detect(desc) {
        return m;
    }
    if let Some(m) = protocol::apple_aap::detect(desc) {
        return m;
    }
    if let Some(m) = protocol::surface::detect(desc) {
        return m;
    }
    if let Some(m) = protocol::bt_dac::detect_qudelix(desc) {
        return m;
    }
    if let Some(m) = protocol::bt_dac::detect_fiio(desc) {
        return m;
    }
    if let Some(m) = protocol::gaia_v3::detect(desc) {
        return m;
    }
    ProtocolMatch {
        protocol: ProtocolId::GenericAudio,
        channel: ChannelSpec::None,
        verified: true,
        product_hint: (!desc.name.is_empty()).then(|| desc.name.clone()),
        note: None,
    }
}

/// Detect only devices with a proprietary vendor control protocol (returns `None` for generic).
pub fn detect_vendor(desc: &DeviceDescriptor) -> Option<ProtocolMatch> {
    let m = detect(desc);
    (m.protocol != ProtocolId::GenericAudio).then_some(m)
}

/// Create a sans-IO [`ProtocolSession`] for `protocol` and `desc`.
pub fn open_session(protocol: ProtocolId, desc: &DeviceDescriptor) -> Box<dyn ProtocolSession> {
    match protocol {
        ProtocolId::BoseBmap => Box::new(BoseBmapSession::new(desc)),
        ProtocolId::AppleAap => Box::new(AppleAapSession::new(desc)),
        ProtocolId::QualcommGaia => Box::new(GaiaV3Session::new(desc)),
        ProtocolId::QudelixQx => Box::new(QudelixQxSession::new(desc)),
        ProtocolId::FiioControl => Box::new(FiioControlSession::new(desc)),
        ProtocolId::MicrosoftSurface => Box::new(SurfaceHeadphonesSession::new(desc)),
        ProtocolId::GenericAudio => Box::new(GenericAudioSession::new(desc)),
    }
}

/// Render Markdown documentation for one registered protocol family.
pub fn protocol_markdown(protocol: ProtocolId) -> String {
    let docs = protocol::protocol_docs();
    let doc = docs
        .into_iter()
        .find(|d| d.protocol == protocol)
        .expect("every ProtocolId has a doc entry");
    markdown::render_protocol_markdown(&doc)
}

/// Render a combined Markdown catalog of all registered protocols.
pub fn all_protocols_markdown() -> String {
    let mut out = String::from("# Supported Audio Device Protocols\n\n");
    for doc in protocol::protocol_docs() {
        out.push_str(&markdown::render_protocol_markdown(&doc));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_detects_all_major_families_and_falls_back_to_generic() {
        let bose = DeviceDescriptor {
            name: "Bose QC Ultra".into(),
            vendor_id: Some(protocol::bose_bmap::VENDOR_ID),
            product_id: Some(0x4082),
            service_uuids: vec![protocol::bose_bmap::BMAP_UUID.into()],
            ..Default::default()
        };
        assert_eq!(detect(&bose).protocol, ProtocolId::BoseBmap);

        let apple = DeviceDescriptor {
            name: "AirPods Pro 3".into(),
            vendor_id: Some(protocol::apple_aap::VENDOR_ID),
            service_uuids: vec![protocol::apple_aap::UUIDS[0].into()],
            ..Default::default()
        };
        assert_eq!(detect(&apple).protocol, ProtocolId::AppleAap);

        let generic = DeviceDescriptor {
            name: "Sony WH-1000XM5".into(),
            active_codec: Some("LDAC".into()),
            standard_battery: Some(90),
            ..Default::default()
        };
        assert_eq!(detect(&generic).protocol, ProtocolId::GenericAudio);
        let session = open_session(ProtocolId::GenericAudio, &generic);
        let md = session.describe_markdown();
        assert!(md.contains("LDAC") && md.contains("90%"), "{md}");
    }

    #[test]
    fn all_protocols_markdown_contains_every_protocol() {
        let md = all_protocols_markdown();
        for p in [
            ProtocolId::BoseBmap,
            ProtocolId::AppleAap,
            ProtocolId::QualcommGaia,
            ProtocolId::QudelixQx,
            ProtocolId::FiioControl,
            ProtocolId::MicrosoftSurface,
            ProtocolId::GenericAudio,
        ] {
            assert!(md.contains(p.label()), "missing {} in markdown", p.label());
        }
    }
}
