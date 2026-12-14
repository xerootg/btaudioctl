//! The joined view: one [`Headset`] per Bluetooth audio device, built from
//! BlueZ (identity, roles, battery, remote codecs) and PipeWire (card,
//! profiles, nodes, defaults, streams). Everything the checks and the UI need
//! lives here, so they never touch D-Bus or `pw-dump` directly.

use crate::vendor::{self, VendorKind};
use crate::{bluez, pw, wp_config};
use anyhow::{anyhow, Result};
use serde::Serialize;
use std::fmt::Write as _;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RemoteCodec {
    /// Human name, e.g. "AAC", "aptX Adaptive".
    pub label: String,
    /// PipeWire's `bluez5.codecs` name, if PipeWire implements it at all.
    pub pw_name: Option<String>,
}

/// Is the active PipeWire codec `active` the remote codec `pw_name` (or one
/// of its profile variants)? aptX Adaptive's HQ / LL profiles report their
/// own codec names but use the same endpoint.
pub fn same_codec_family(active: &str, pw_name: &str) -> bool {
    active == pw_name
        || (pw_name == "aptx_adaptive" && matches!(active, "aptx_adaptive_ll" | "aptx_adaptive_hq"))
}

/// Human name for a PipeWire codec name (`api.bluez5.codec`).
pub fn pretty_codec(name: &str) -> String {
    match name {
        "sbc" => "SBC".into(),
        "sbc_xq" => "SBC-XQ".into(),
        "aac" | "aac_eld" => "AAC".into(),
        "aptx" => "aptX".into(),
        "aptx_hd" => "aptX HD".into(),
        "aptx_ll" | "aptx_ll_duplex" => "aptX-LL".into(),
        "aptx_adaptive" => "aptX Adaptive".into(),
        "aptx_adaptive_ll" => "aptX Adaptive LL".into(),
        "aptx_adaptive_hq" => "aptX Adaptive HQ".into(),
        "ldac" => "LDAC".into(),
        "cvsd" => "CVSD".into(),
        "msbc" => "mSBC".into(),
        "lc3_swb" => "LC3-SWB".into(),
        "lc3" => "LC3".into(),
        other => other.to_uppercase(),
    }
}

/// Decode an A2DP endpoint's codec id and (for vendor codecs) its
/// vendor/codec ids from the capabilities blob.
pub fn decode_endpoint(ep: &bluez::RemoteEndpoint) -> RemoteCodec {
    let (label, pw_name) = match ep.codec {
        0x00 => ("SBC", Some("sbc")),
        0x01 => ("MPEG-1/2 Audio", None),
        0x02 => ("AAC", Some("aac")),
        0x04 => ("ATRAC", None),
        0xff if ep.capabilities.len() >= 6 => {
            let c = &ep.capabilities;
            let vendor = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let codec = u16::from_le_bytes([c[4], c[5]]);
            match (vendor, codec) {
                (0x004f, 0x0001) => ("aptX", Some("aptx")),
                (0x00d7, 0x0024) => ("aptX HD", Some("aptx_hd")),
                // Implemented by the out-of-tree plugin in contrib/aptx-adaptive;
                // its HQ / LL variants share this endpoint.
                (0x00d7, 0x00ad) => ("aptX Adaptive", Some("aptx_adaptive")),
                (0x000a, 0x0002) => ("aptX Low Latency", Some("aptx_ll")),
                (0x000a, 0x0001) => ("FastStream", Some("faststream")),
                (0x012d, 0x00aa) => ("LDAC", Some("ldac")),
                (0x00e0, 0x0001) => ("Opus (Google)", Some("opus_g")),
                (0x08a9, 0x0001) => ("LC3plus HR", Some("lc3plus_h3")),
                (0x0075, 0x0103) => ("Samsung Scalable", None),
                (0x0075, 0x0102) => ("Samsung HD", None),
                _ => {
                    return RemoteCodec {
                        label: format!("vendor 0x{vendor:04x} codec 0x{codec:04x}"),
                        pw_name: None,
                    }
                }
            }
        }
        other => {
            return RemoteCodec {
                label: format!("codec id 0x{other:02x}"),
                pw_name: None,
            }
        }
    };
    RemoteCodec {
        label: label.into(),
        pw_name: pw_name.map(String::from),
    }
}

pub fn vendor_name(vendor: u16) -> Option<&'static str> {
    Some(match vendor {
        0x004c => "Apple",
        0x009e => "Bose",
        0x0494 | 0x0495 => "Sennheiser",
        0x0075 => "Samsung",
        0x012d => "Sony",
        0x00e0 => "Google",
        0x02e5 => "Nothing",
        0x0310 => "Jabra",
        0x005d => "Beats",
        0x0117 => "Sony Ericsson",
        0x0046 => "Qualcomm",
        0x000a => "Qualcomm (CSR)",
        _ => return None,
    })
}

/// One switchable A2DP codec of a connected headset (see `Headset::codec_choices`).
#[derive(Debug, Clone, Serialize)]
pub struct CodecChoice {
    pub pw_name: String,
    pub label: String,
    pub profile: String,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CardView {
    pub id: u32,
    pub name: String,
    pub profiles: Vec<pw::Profile>,
    pub active: Option<pw::Profile>,
}

impl CardView {
    pub fn has_a2dp(&self) -> bool {
        self.profiles
            .iter()
            .any(|p| p.is_a2dp() && p.available != "no")
    }
    pub fn has_headset(&self) -> bool {
        self.profiles
            .iter()
            .any(|p| p.is_headset() && p.available != "no")
    }
    pub fn headset_codecs(&self) -> Vec<String> {
        self.profiles
            .iter()
            .filter(|p| p.is_headset())
            .filter_map(|p| p.codec())
            .collect()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeRef {
    pub id: u32,
    pub serial: u64,
    pub name: String,
    pub state: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Headset {
    pub address: String,
    pub alias: String,
    pub name: String,
    pub connected: bool,
    pub paired: bool,
    /// BlueZ rejects this device's connection attempts (see `autoconnect`).
    pub blocked: bool,
    /// The user's choice: accept the headset's own connection attempts.
    pub auto_connect: bool,
    pub battery: Option<u8>,
    pub supports_hfp: bool,
    pub supports_a2dp: bool,
    pub vendor_product: Option<(u16, u16)>,
    /// A vendor control adapter can talk to this device.
    pub control: Option<VendorKind>,
    pub remote_codecs: Vec<RemoteCodec>,
    pub card: Option<CardView>,
    pub sink: Option<NodeRef>,
    pub source: Option<NodeRef>,
    pub active_codec: Option<String>,
    pub transport_state: Option<String>,
    /// Sink-reported playback delay in ms (A2DP delay reporting).
    pub transport_delay_ms: Option<f32>,
    /// A2DP absolute volume 0..=127.
    pub transport_volume: Option<u16>,
    /// `/org/bluez/hciN` the device hangs off, as N.
    pub adapter_index: Option<u16>,
    pub is_default_sink: bool,
    pub is_default_source: bool,
}

impl Headset {
    pub fn label(&self) -> String {
        match self.vendor() {
            Some(v) if !self.alias.to_lowercase().contains(&v.to_lowercase()) => {
                format!("{} ({v})", self.alias)
            }
            _ => self.alias.clone(),
        }
    }
    pub fn vendor(&self) -> Option<&'static str> {
        self.vendor_product.and_then(|(v, _)| vendor_name(v))
    }
    pub fn product_id(&self) -> Option<u16> {
        self.vendor_product.map(|(_, p)| p)
    }
    pub fn sink_name(&self) -> Option<String> {
        self.sink.as_ref().map(|n| n.name.clone())
    }
    pub fn source_name(&self) -> Option<String> {
        self.source.as_ref().map(|n| n.name.clone())
    }
    pub fn active_profile_name(&self) -> Option<&str> {
        self.card
            .as_ref()
            .and_then(|c| c.active.as_ref())
            .map(|p| p.name.as_str())
    }
    pub fn short_status(&self) -> String {
        if !self.connected {
            return if self.auto_connect {
                "not connected".into()
            } else {
                "not connected · auto-connect off".into()
            };
        }
        let mut s = String::new();
        if let Some(b) = self.battery {
            let _ = write!(s, "{b}% · ");
        }
        match self.active_profile_name() {
            Some(p) if p.starts_with("a2dp") => s.push_str("music"),
            Some(p) if p.starts_with("headset") => s.push_str("call"),
            Some("off") | None => s.push_str("no audio profile"),
            Some(p) => s.push_str(p),
        }
        if let Some(c) = &self.active_codec {
            let _ = write!(s, " · {}", pretty_codec(c));
        }
        s
    }

    /// The A2DP codecs PipeWire can switch this headset to right now: one
    /// card profile per codec. PipeWire names the profile of the preferred
    /// codec plainly (`a2dp-sink`) and the others `a2dp-sink-<codec>`, so the
    /// PipeWire codec name comes from the profile suffix when there is one
    /// and from the codec label (matched against the remote endpoints) otherwise.
    pub fn codec_choices(&self) -> Vec<CodecChoice> {
        let Some(card) = &self.card else {
            return vec![];
        };
        card.profiles
            .iter()
            .filter(|p| p.is_a2dp() && p.available != "no")
            .map(|p| {
                let label = p.codec().unwrap_or_default();
                let pw_name = p
                    .name
                    .strip_prefix("a2dp-sink-")
                    .map(str::to_string)
                    .or_else(|| {
                        self.remote_codecs
                            .iter()
                            .find(|rc| rc.label.eq_ignore_ascii_case(&label))
                            .and_then(|rc| rc.pw_name.clone())
                    })
                    .unwrap_or_else(|| label.to_lowercase().replace(' ', "_"));
                CodecChoice {
                    pw_name,
                    label,
                    profile: p.name.clone(),
                    active: card.active.as_ref().is_some_and(|a| a.name == p.name),
                }
            })
            .collect()
    }

    pub fn render_codecs(&self, host: &HostInfo) -> String {
        let mut out = format!("{}  {}\n", self.label(), self.address);
        if self.remote_codecs.is_empty() {
            out.push_str("  no A2DP endpoints known (device not connected?)\n");
        }
        for rc in &self.remote_codecs {
            let status = match &rc.pw_name {
                None => "PipeWire has no implementation".to_string(),
                Some(n) => match host.can_use(n) {
                    CodecAvail::Enabled => format!("usable ({n})"),
                    CodecAvail::DisabledByConfig(f) => {
                        format!("excluded by bluez5.codecs in {}", f.display())
                    }
                    CodecAvail::NotInstalled => match wp_config::install_hint(n) {
                        Some(h) => format!("plugin not installed: {h}"),
                        None => "plugin not installed".into(),
                    },
                },
            };
            let active = if self
                .active_codec
                .as_deref()
                .zip(rc.pw_name.as_deref())
                .map(|(a, n)| same_codec_family(a, n))
                .unwrap_or(false)
            {
                " <- active"
            } else {
                ""
            };
            let _ = writeln!(out, "  {:<16} {status}{active}", rc.label);
        }
        if let Some(c) = &self.card {
            let _ = writeln!(
                out,
                "  call codecs: {}",
                if c.headset_codecs().is_empty() {
                    "none (no headset profile)".to_string()
                } else {
                    c.headset_codecs().join(", ")
                }
            );
        }
        out
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamView {
    pub id: u32,
    pub serial: u64,
    pub app: String,
    pub media_name: Option<String>,
    pub direction: &'static str,
    pub state: String,
    pub linked: bool,
    pub dont_reconnect: bool,
    /// The device node the stream is linked to, as the desktop names it
    /// ("Digital Microphone"), and that node's PipeWire name.
    pub peer: Option<String>,
    pub peer_node: Option<String>,
}

#[derive(Debug, Clone)]
pub enum CodecAvail {
    Enabled,
    DisabledByConfig(std::path::PathBuf),
    NotInstalled,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct HostInfo {
    pub installed_codecs: Vec<String>,
    pub codec_config: Option<wp_config::CodecConfig>,
}

impl HostInfo {
    pub fn gather() -> Self {
        HostInfo {
            installed_codecs: wp_config::installed_codecs(),
            codec_config: wp_config::effective_codec_config(),
        }
    }
    pub fn can_use(&self, codec: &str) -> CodecAvail {
        if !self.installed_codecs.iter().any(|c| c == codec)
            && !wp_config::MANDATORY_CODECS.contains(&codec)
        {
            return CodecAvail::NotInstalled;
        }
        match &self.codec_config {
            Some(cfg) if !cfg.allows(codec) => CodecAvail::DisabledByConfig(cfg.file.clone()),
            _ => CodecAvail::Enabled,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub headsets: Vec<Headset>,
    pub host: HostInfo,
    pub defaults: pw::Defaults,
    pub streams: Vec<StreamView>,
    #[serde(skip)]
    pub graph: pw::Graph,
}

impl Snapshot {
    pub async fn capture() -> Result<Self> {
        let (devices, graph) = tokio::try_join!(bluez::list_devices(), pw::capture())?;
        let prefs = match crate::autoconnect::Prefs::load() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("preferences unreadable, using defaults: {e:#}");
                Default::default()
            }
        };
        let mut snap = Self::build(devices, graph, HostInfo::gather());
        snap.apply_prefs(&prefs);
        Ok(snap)
    }

    /// Folds the user's per-device choices into the headsets.
    pub fn apply_prefs(&mut self, prefs: &crate::autoconnect::Prefs) {
        for h in &mut self.headsets {
            h.auto_connect = prefs.auto_connect(&h.address);
        }
    }

    /// Pure join, so it can be unit-tested with fixtures.
    pub fn build(devices: Vec<bluez::Device>, graph: pw::Graph, host: HostInfo) -> Self {
        let headsets = devices
            .into_iter()
            .map(|d| {
                let card = graph
                    .devices
                    .iter()
                    .find(|c| {
                        c.api == "bluez5"
                            && c.bt_address
                                .as_deref()
                                .map(|a| a.eq_ignore_ascii_case(&d.address))
                                .unwrap_or(false)
                    })
                    .map(|c| CardView {
                        id: c.id,
                        name: c.name.clone(),
                        profiles: c.profiles.clone(),
                        active: c.active_profile.clone(),
                    });
                let node_ref = |pred: &dyn Fn(&pw::Node) -> bool| {
                    card.as_ref().and_then(|c| {
                        graph
                            .nodes
                            .iter()
                            .find(|n| n.device_id == Some(c.id) && pred(n))
                            .map(|n| NodeRef {
                                id: n.id,
                                serial: n.serial,
                                name: n.name.clone(),
                                state: n.state.clone(),
                            })
                    })
                };
                let sink = node_ref(&|n| n.is_sink());
                let source = node_ref(&|n| n.is_source());
                let active_codec = card
                    .as_ref()
                    .and_then(|c| {
                        graph
                            .nodes
                            .iter()
                            .find(|n| n.device_id == Some(c.id) && n.codec.is_some())
                            .and_then(|n| n.codec.clone())
                    })
                    .or_else(|| {
                        card.as_ref()
                            .and_then(|c| c.active.as_ref())
                            .and_then(|p| p.codec())
                            .map(|c| c.to_lowercase().replace('-', "_"))
                    });
                let mut remote_codecs: Vec<RemoteCodec> = d
                    .endpoints
                    .iter()
                    .filter(|e| e.uuid.eq_ignore_ascii_case(bluez::UUID_A2DP_SINK))
                    .map(decode_endpoint)
                    .collect();
                remote_codecs.dedup();
                let transport = d
                    .transports
                    .iter()
                    .find(|t| t.state == "active")
                    .or(d.transports.first());
                let transport_state = transport.map(|t| t.state.clone());
                let transport_delay_ms = transport
                    .and_then(|t| t.delay)
                    .filter(|&v| v > 0)
                    .map(|v| f32::from(v) / 10.0);
                let transport_volume = transport.and_then(|t| t.volume);
                let adapter_index = d
                    .path
                    .strip_prefix("/org/bluez/hci")
                    .and_then(|r| r.split('/').next())
                    .and_then(|n| n.parse().ok());
                let is_default_sink = sink
                    .as_ref()
                    .map(|s| graph.defaults.sink.as_deref() == Some(&s.name))
                    .unwrap_or(false);
                let is_default_source = source
                    .as_ref()
                    .map(|s| graph.defaults.source.as_deref() == Some(&s.name))
                    .unwrap_or(false);
                Headset {
                    address: d.address.clone(),
                    alias: d.alias.clone(),
                    name: d.name.clone(),
                    connected: d.connected,
                    paired: d.paired,
                    blocked: d.blocked,
                    auto_connect: true,
                    battery: d.battery,
                    supports_hfp: d.supports_hfp(),
                    supports_a2dp: d.supports_a2dp(),
                    vendor_product: d.vendor_product(),
                    control: vendor::detect(&d),
                    remote_codecs,
                    card,
                    sink,
                    source,
                    active_codec,
                    transport_state,
                    transport_delay_ms,
                    transport_volume,
                    adapter_index,
                    is_default_sink,
                    is_default_source,
                }
            })
            .collect();
        let streams = graph
            .nodes
            .iter()
            .filter(|n| n.is_stream())
            .map(|n| {
                let peer = graph.peers_of(n.id).into_iter().find(|p| !p.is_stream());
                StreamView {
                    id: n.id,
                    serial: n.serial,
                    app: n.display_name().to_string(),
                    media_name: n.media_name.clone(),
                    direction: if n.is_output_stream() {
                        "playback"
                    } else {
                        "capture"
                    },
                    state: n.state.clone(),
                    linked: !graph.links_of(n.id).is_empty(),
                    dont_reconnect: n.dont_reconnect,
                    peer: peer.map(|p| p.label().to_string()),
                    peer_node: peer.map(|p| p.name.clone()),
                }
            })
            .collect();
        Snapshot {
            headsets,
            host,
            defaults: graph.defaults.clone(),
            streams,
            graph,
        }
    }

    /// Find a headset by address, by its exact name, or by a case-insensitive name
    /// fragment; an exact name wins over fragments of longer names ("AirPods Pro"
    /// beside "Someone's AirPods Pro").
    pub fn find(&self, query: &str) -> Result<&Headset> {
        let q = query.to_lowercase();
        if let Some(h) = self.headsets.iter().find(|h| h.address.to_lowercase() == q) {
            return Ok(h);
        }
        let exact: Vec<&Headset> = self
            .headsets
            .iter()
            .filter(|h| h.alias.to_lowercase() == q || h.name.to_lowercase() == q)
            .collect();
        if let [one] = exact.as_slice() {
            return Ok(one);
        }
        let matches: Vec<&Headset> = self
            .headsets
            .iter()
            .filter(|h| h.alias.to_lowercase().contains(&q) || h.name.to_lowercase().contains(&q))
            .collect();
        match matches.as_slice() {
            [one] => Ok(one),
            [] => Err(anyhow!(
                "no Bluetooth audio device matches '{query}'; known: {}",
                self.headsets
                    .iter()
                    .map(|h| format!("{} [{}]", h.alias, h.address))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            many => Err(anyhow!(
                "'{query}' is ambiguous: {}",
                many.iter()
                    .map(|h| h.alias.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    pub fn connected(&self) -> impl Iterator<Item = &Headset> {
        self.headsets.iter().filter(|h| h.connected)
    }

    /// Something is playing or recording right now.
    pub fn audio_active(&self) -> bool {
        !self.graph.active_streams().is_empty()
    }

    /// A capture stream is running: almost certainly a call.
    pub fn call_active(&self) -> bool {
        self.graph
            .active_streams()
            .iter()
            .any(|n| n.is_input_stream())
    }

    /// Running capture streams that record from something other than this
    /// headset's microphone. While one runs, the headset's mic sits idle: an
    /// app only pulls a Bluetooth headset into its call profile by recording
    /// from it, and these apps chose another device.
    pub fn captures_elsewhere(&self, h: &Headset) -> Vec<&StreamView> {
        let own = h.source_name();
        self.streams
            .iter()
            .filter(|s| {
                s.direction == "capture"
                    && s.state == "running"
                    && s.peer_node.is_some()
                    && s.peer_node != own
            })
            .collect()
    }

    pub fn active_streams_summary(&self) -> String {
        let mut parts: Vec<String> = self
            .graph
            .active_streams()
            .iter()
            .map(|n| {
                format!(
                    "{} {}",
                    n.display_name(),
                    if n.is_input_stream() {
                        "capture"
                    } else {
                        "playback"
                    }
                )
            })
            .collect();
        parts.sort();
        parts.dedup();
        parts.join(", ")
    }

    pub fn render_status(&self) -> String {
        let mut out = String::new();
        if self.headsets.is_empty() {
            out.push_str("No paired Bluetooth audio devices.\n");
        }
        for h in &self.headsets {
            let _ = writeln!(
                out,
                "{:<28} {}  {}",
                h.label(),
                h.address,
                if h.connected {
                    "connected"
                } else if h.blocked {
                    "paired, not connected (auto-connect off)"
                } else {
                    "paired, not connected"
                }
            );
            if !h.auto_connect && h.connected {
                out.push_str(
                    "  auto-connect: off (connected by hand; blocked again after it disconnects)\n",
                );
            }
            if !h.connected {
                continue;
            }
            if let Some(b) = h.battery {
                let _ = writeln!(out, "  battery:  {b}%");
            }
            match &h.card {
                None => out.push_str("  profile:  (no PipeWire card yet)\n"),
                Some(c) => {
                    let active = c
                        .active
                        .as_ref()
                        .map(|p| format!("{}  {}", p.name, p.description))
                        .unwrap_or_else(|| "none".into());
                    let mut flags = Vec::new();
                    if h.is_default_sink {
                        flags.push("default output");
                    }
                    if h.is_default_source {
                        flags.push("default input");
                    }
                    let _ = writeln!(
                        out,
                        "  profile:  {active}{}",
                        if flags.is_empty() {
                            String::new()
                        } else {
                            format!("  [{}]", flags.join(", "))
                        }
                    );
                    let elsewhere = self.captures_elsewhere(h);
                    let mic = if !h.supports_hfp {
                        "device has no microphone role".to_string()
                    } else if !c.has_headset() {
                        "MISSING (run `btaudioctl doctor`)".to_string()
                    } else if c.active.as_ref().is_some_and(|p| p.is_headset()) {
                        format!("active ({})", c.headset_codecs().join(", "))
                    } else if let Some(s) = elsewhere.first() {
                        format!(
                            "idle ({}): {} is recording from {}, not this headset",
                            c.headset_codecs().join(", "),
                            s.app,
                            s.peer.as_deref().unwrap_or("another device")
                        )
                    } else {
                        format!("available ({})", c.headset_codecs().join(", "))
                    };
                    let _ = writeln!(out, "  mic:      {mic}");
                    let music = if c.has_a2dp() { "available" } else { "MISSING" };
                    let _ = writeln!(out, "  music:    {music}");
                }
            }
            if !h.remote_codecs.is_empty() {
                let _ = writeln!(
                    out,
                    "  codecs:   {}",
                    h.remote_codecs
                        .iter()
                        .map(|c| c.label.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        if self.streams.is_empty() {
            out.push_str("Streams:  none\n");
        } else {
            out.push_str("Streams:\n");
            for s in &self.streams {
                let _ = writeln!(
                    out,
                    "  {:<20} {:<8} {:<9} {}{}",
                    s.app,
                    s.direction,
                    s.state,
                    match (&s.peer, s.linked) {
                        (Some(p), _) => format!("linked to {p}"),
                        (None, true) => "linked".into(),
                        (None, false) => "NOT LINKED".into(),
                    },
                    s.media_name
                        .as_ref()
                        .map(|m| format!("  ({})", truncate(m, 40)))
                        .unwrap_or_default()
                );
            }
        }
        out
    }
}

pub fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;

    pub const FIXTURE: &str = include_str!("../tests/fixtures/pw-dump-headset-aac.json");

    pub fn headset_device(connected: bool) -> bluez::Device {
        bluez::Device {
            path: "/org/bluez/hci0/dev_00_11_22_33_44_55".into(),
            address: "00:11:22:33:44:55".into(),
            name: "Test Headset".into(),
            alias: "Test Headset".into(),
            icon: "audio-headset".into(),
            class: 0x2c0404,
            connected,
            paired: true,
            trusted: true,
            blocked: false,
            uuids: vec![
                bluez::UUID_A2DP_SINK.into(),
                bluez::UUID_HFP_HF.into(),
                bluez::UUID_HSP_HS.into(),
                vendor::bose::BMAP_UUID.into(),
            ],
            modalias: Some("bluetooth:v009Ep4082d0ACE".into()),
            battery: Some(87),
            endpoints: vec![
                bluez::RemoteEndpoint {
                    path: "/org/bluez/hci0/dev_00_11_22_33_44_55/sep5".into(),
                    uuid: bluez::UUID_A2DP_SINK.into(),
                    codec: 0,
                    capabilities: vec![0xff, 0xff, 2, 53],
                },
                bluez::RemoteEndpoint {
                    path: "/org/bluez/hci0/dev_00_11_22_33_44_55/sep6".into(),
                    uuid: bluez::UUID_A2DP_SINK.into(),
                    codec: 2,
                    capabilities: vec![0x80, 0x01, 0x8c, 0x84, 0xe2],
                },
                bluez::RemoteEndpoint {
                    path: "/org/bluez/hci0/dev_00_11_22_33_44_55/sep10".into(),
                    uuid: bluez::UUID_A2DP_SINK.into(),
                    codec: 0xff,
                    capabilities: vec![0xd7, 0, 0, 0, 0xad, 0, 0xff],
                },
            ],
            transports: vec![],
        }
    }

    pub fn host(installed: &[&str], config: Option<(&str, &[&str])>) -> HostInfo {
        HostInfo {
            installed_codecs: installed.iter().map(|s| s.to_string()).collect(),
            codec_config: config.map(|(f, c)| wp_config::CodecConfig {
                file: f.into(),
                codecs: c.iter().map(|s| s.to_string()).collect(),
            }),
        }
    }

    pub fn snapshot() -> Snapshot {
        snapshot_with(headset_device(true))
    }

    /// The fixture plus a running Firefox capture stream linked to `source`.
    pub fn snapshot_with_capture_from(source: &str) -> Snapshot {
        let mut g = pw::parse(FIXTURE).unwrap();
        let src = g.node_by_name(source).expect("source node").id;
        g.nodes.push(pw::Node {
            id: 9100,
            serial: 9100,
            name: "Firefox".into(),
            app_name: Some("Firefox".into()),
            media_name: Some("Meet - Weekly sync".into()),
            media_class: "Stream/Input/Audio".into(),
            state: "running".into(),
            autoconnect: true,
            target_object: Some(source.into()),
            ..Default::default()
        });
        g.links.push(pw::Link {
            id: 9101,
            output_node: src,
            input_node: 9100,
            output_port: 0,
            input_port: 0,
            state: "active".into(),
        });
        Snapshot::build(
            vec![headset_device(true)],
            g,
            host(&["sbc", "aac", "cvsd", "msbc"], None),
        )
    }

    pub fn snapshot_with(device: bluez::Device) -> Snapshot {
        Snapshot::build(
            vec![device],
            pw::parse(FIXTURE).unwrap(),
            host(
                &[
                    "sbc",
                    "sbc_xq",
                    "aac",
                    "aptx_adaptive",
                    "cvsd",
                    "msbc",
                    "lc3_swb",
                ],
                None,
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exact_name_wins_over_fragment() {
        let mut a = super::testutil::headset_device(false);
        a.address = "AA:BB:CC:DD:EE:01".into();
        a.alias = "AirPods Pro".into();
        a.name = "AirPods Pro".into();
        let mut b = super::testutil::headset_device(false);
        b.address = "AA:BB:CC:DD:EE:02".into();
        b.alias = "Someone's AirPods Pro".into();
        b.name = "Someone's AirPods Pro".into();
        let mut snap = super::testutil::snapshot_with(a);
        let extra = super::testutil::snapshot_with(b).headsets.remove(0);
        snap.headsets.push(extra);
        assert_eq!(
            snap.find("airpods pro").unwrap().address,
            "AA:BB:CC:DD:EE:01"
        );
        assert!(snap.find("airpods").is_err());
        assert_eq!(snap.find("someone").unwrap().address, "AA:BB:CC:DD:EE:02");
    }

    use super::testutil::*;
    use super::*;

    #[test]
    fn joins_bluez_and_pipewire() {
        let snap = snapshot();
        let h = &snap.headsets[0];
        assert_eq!(h.label(), "Test Headset (Bose)");
        assert_eq!(h.control, Some(VendorKind::Bose));
        assert!(h.card.is_some());
        assert_eq!(h.active_codec.as_deref(), Some("aac"));
        assert!(h.is_default_sink && h.is_default_source);
        assert_eq!(
            h.sink_name().as_deref(),
            Some("bluez_output.00:11:22:33:44:55")
        );
        let labels: Vec<&str> = h.remote_codecs.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, vec!["SBC", "AAC", "aptX Adaptive"]);
    }

    #[test]
    fn find_by_address_or_fragment() {
        let snap = snapshot();
        assert!(snap.find("00:11:22:33:44:55").is_ok());
        assert!(snap.find("test").is_ok());
        assert!(snap.find("nope").is_err());
    }

    #[test]
    fn codec_availability() {
        let h = host(&["sbc", "aac"], Some(("/x.conf", &["sbc"])));
        assert!(matches!(h.can_use("aac"), CodecAvail::DisabledByConfig(_)));
        assert!(matches!(h.can_use("ldac"), CodecAvail::NotInstalled));
        assert!(matches!(h.can_use("sbc"), CodecAvail::Enabled));
        assert!(
            matches!(h.can_use("cvsd"), CodecAvail::Enabled),
            "mandatory codec"
        );
    }

    #[test]
    fn status_renders() {
        let s = snapshot().render_status();
        assert!(s.contains("Test Headset (Bose)"));
        assert!(s.contains("mic:      available"));
        assert!(s.contains("linked to Test Headset"), "{s}");
    }

    /// A call recording from the laptop mic leaves the headset's mic idle,
    /// and status says who took it.
    #[test]
    fn mic_idle_names_the_app_and_its_device() {
        let snap = snapshot_with_capture_from(
            "alsa_input.pci-0000_00_1f.3-platform-sof_sdw.HiFi__Mic__source",
        );
        let s = snap.render_status();
        assert!(
            s.contains("mic:      idle (CVSD, MSBC): Firefox is recording from Digital Microphone, not this headset"),
            "{s}"
        );
        assert!(s.contains("linked to Digital Microphone"), "{s}");
        assert_eq!(snap.captures_elsewhere(&snap.headsets[0]).len(), 1);
        // Recording from the headset itself: nothing is idle.
        let snap = snapshot_with_capture_from("bluez_input.00:11:22:33:44:55");
        assert!(snap.captures_elsewhere(&snap.headsets[0]).is_empty());
        assert!(snap.render_status().contains("mic:      available"));
    }
}
