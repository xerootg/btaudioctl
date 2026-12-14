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
    sennheiser_nautilus::SennheiserNautilusSession,
    surface::SurfaceHeadphonesSession,
    ProtocolSession,
};
use schema::{ChannelSpec, DeviceDescriptor, ProtocolId, ProtocolMatch};

/// Match a connected audio device against all registered protocol adapters.
///
/// Order prefers unambiguous vendor UUIDs/names (Sennheiser Nautilus, Apple AAP,
/// Qudelix, FiiO, Microsoft Surface, Qualcomm/Sennheiser GAIA) before Bose BMAP
/// (whose RFCOMM UUID overlaps Apple's MFi iAP2 UUID on Android where VID is unavailable)
/// and finally [`ProtocolId::GenericAudio`].
pub fn detect(desc: &DeviceDescriptor) -> ProtocolMatch {
    if let Some(m) = protocol::sennheiser_nautilus::detect(desc) {
        return m;
    }
    if let Some(m) = protocol::apple_aap::detect(desc) {
        return m;
    }
    if let Some(m) = protocol::bt_dac::detect_qudelix(desc) {
        return m;
    }
    if let Some(m) = protocol::bt_dac::detect_fiio(desc) {
        return m;
    }
    if let Some(m) = protocol::surface::detect(desc) {
        return m;
    }
    if let Some(m) = protocol::gaia_v3::detect(desc) {
        return m;
    }
    if let Some(m) = protocol::bose_bmap::detect(desc) {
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
        ProtocolId::SennheiserNautilus => Box::new(SennheiserNautilusSession::new(desc)),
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
    fn real_android_uuids_do_not_misclassify_momentum3_surface_bose_or_car() {
        // MOMENTUM 3 advertises both iAP2 (00000000-deca-fade-...) and Nautilus SPP.
        let m3 = DeviceDescriptor {
            name: "MOMENTUM 3".into(),
            service_uuids: vec![
                "00000000-deca-fade-deca-deafdecacaff".into(),
                "1ddce62a-ecb1-4455-8153-0743c87aec9f".into(),
                "931c7e8a-540f-4686-b798-e8df0a2ad9f7".into(),
            ],
            ..Default::default()
        };
        assert_eq!(detect(&m3).protocol, ProtocolId::SennheiserNautilus);

        // Surface Headphones advertises Qualcomm GAIA UUID over Classic RFCOMM.
        let surface = DeviceDescriptor {
            name: "Surface Headphones".into(),
            service_uuids: vec!["00001107-d102-11e1-9b23-00025b00a5a5".into()],
            ..Default::default()
        };
        let sm = detect(&surface);
        assert_eq!(sm.protocol, ProtocolId::MicrosoftSurface);
        assert!(
            matches!(sm.channel, ChannelSpec::Rfcomm { ref uuid, .. } if uuid == "00001107-d102-11e1-9b23-00025b00a5a5")
        );

        // Renamed Bose headset without vendor_id still resolves to Bose BMAP and connects over SPP.
        let renamed_bose = DeviceDescriptor {
            name: "Kitchen Cans".into(),
            service_uuids: vec![
                "00000000-deca-fade-deca-deafdecacaff".into(),
                "00001101-0000-1000-8000-00805f9b34fb".into(),
            ],
            ..Default::default()
        };
        let bose_match = detect(&renamed_bose);
        assert_eq!(bose_match.protocol, ProtocolId::BoseBmap);
        assert!(
            matches!(bose_match.channel, ChannelSpec::Rfcomm { ref uuid, .. } if uuid == "00001101-0000-1000-8000-00805f9b34fb")
        );

        // Bose headset advertising only Standard SPP (no iAP2, no vendor_id) still resolves via name.
        let spp_only_bose = DeviceDescriptor {
            name: "Bose QC Ultra".into(),
            service_uuids: vec!["00001101-0000-1000-8000-00805f9b34fb".into()],
            ..Default::default()
        };
        assert_eq!(detect(&spp_only_bose).protocol, ProtocolId::BoseBmap);

        // Alexa-enabled Bose headset (QC35 II / NC 700) without vendor_id still matches Bose.
        let alexa_bose = DeviceDescriptor {
            name: "Bose NC 700".into(),
            service_uuids: vec![
                "00000000-deca-fade-deca-deafdecacaff".into(),
                "931c7e8a-540f-4686-b798-e8df0a2ad9f7".into(),
            ],
            ..Default::default()
        };
        assert_eq!(detect(&alexa_bose).protocol, ProtocolId::BoseBmap);

        // Surface PC with no GAIA UUID does NOT falsely match Surface Headphones.
        let surface_pc = DeviceDescriptor {
            name: "Surface Pro 9".into(),
            vendor_id: Some(0x0006),
            service_uuids: vec!["00001101-0000-1000-8000-00805f9b34fb".into()],
            ..Default::default()
        };
        assert_eq!(detect(&surface_pc).protocol, ProtocolId::GenericAudio);

        // Automotive head unit with iAP2 + Android Auto UUID does NOT falsely match Bose.
        let car = DeviceDescriptor {
            name: "Kia".into(),
            service_uuids: vec![
                "00000000-deca-fade-deca-deafdecacaff".into(),
                "4de17a00-52cb-11e6-bdf4-0800200c9a66".into(),
            ],
            ..Default::default()
        };
        assert_eq!(detect(&car).protocol, ProtocolId::GenericAudio);
    }

    #[test]
    fn all_protocols_markdown_contains_every_protocol() {
        let md = all_protocols_markdown();
        for p in [
            ProtocolId::BoseBmap,
            ProtocolId::AppleAap,
            ProtocolId::QualcommGaia,
            ProtocolId::SennheiserNautilus,
            ProtocolId::QudelixQx,
            ProtocolId::FiioControl,
            ProtocolId::MicrosoftSurface,
            ProtocolId::GenericAudio,
        ] {
            assert!(md.contains(p.label()), "missing {} in markdown", p.label());
        }
    }
}
