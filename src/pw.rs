//! PipeWire view of the audio graph, read from `pw-dump` JSON.
//!
//! Using `pw-dump` instead of libpipewire bindings keeps the build free of
//! bindgen/clang and still gives everything needed here: devices with their
//! profile params, nodes, ports, links and the default-device metadata. A
//! native backend can replace [`capture`] later without touching callers.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::Value;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Profile {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub available: String,
    pub priority: u32,
}

impl Profile {
    pub fn is_a2dp(&self) -> bool {
        self.name.starts_with("a2dp-sink")
    }
    pub fn is_headset(&self) -> bool {
        self.name.starts_with("headset-head-unit")
    }
    pub fn is_off(&self) -> bool {
        self.name == "off"
    }
    /// "High Fidelity Playback (A2DP Sink, codec AAC)" -> Some("AAC")
    pub fn codec(&self) -> Option<String> {
        let i = self.description.find("codec ")?;
        let rest = &self.description[i + 6..];
        // One closing paren belongs to "(A2DP Sink, codec X)"; a codec label
        // may itself end in one, e.g. "aptX Adaptive (Low Latency)".
        Some(rest.strip_suffix(')').unwrap_or(rest).to_string())
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Device {
    pub id: u32,
    pub serial: u64,
    pub name: String,
    pub alias: String,
    pub api: String,
    pub bt_address: Option<String>,
    pub profiles: Vec<Profile>,
    pub active_profile: Option<Profile>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Node {
    pub id: u32,
    pub serial: u64,
    pub name: String,
    pub media_class: String,
    pub state: String,
    pub device_id: Option<u32>,
    pub client_id: Option<u32>,
    pub app_name: Option<String>,
    pub media_name: Option<String>,
    /// `node.nick`: the short device label a desktop shows ("Digital Microphone").
    pub nick: Option<String>,
    pub description: Option<String>,
    pub target_object: Option<String>,
    pub dont_reconnect: bool,
    pub autoconnect: bool,
    pub codec: Option<String>,
    pub bt_profile: Option<String>,
}

impl Node {
    /// A client stream (not PipeWire's own internal bluez/loopback streams).
    pub fn is_stream(&self) -> bool {
        self.media_class.starts_with("Stream/") && !self.media_class.ends_with("/Internal")
    }
    pub fn is_output_stream(&self) -> bool {
        self.is_stream() && self.media_class.starts_with("Stream/Output/Audio")
    }
    pub fn is_input_stream(&self) -> bool {
        self.is_stream() && self.media_class.starts_with("Stream/Input/Audio")
    }
    pub fn is_sink(&self) -> bool {
        self.media_class == "Audio/Sink"
    }
    pub fn is_source(&self) -> bool {
        self.media_class == "Audio/Source"
    }
    pub fn is_running(&self) -> bool {
        self.state == "running"
    }
    pub fn display_name(&self) -> &str {
        self.app_name.as_deref().unwrap_or(&self.name)
    }
    /// What a desktop would call this node: the nick, else the description,
    /// else the raw name.
    pub fn label(&self) -> &str {
        self.nick
            .as_deref()
            .or(self.description.as_deref())
            .unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Port {
    pub id: u32,
    pub node_id: u32,
    pub name: String,
    pub direction: String,
    pub channel: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Link {
    pub id: u32,
    pub output_node: u32,
    pub input_node: u32,
    pub output_port: u32,
    pub input_port: u32,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Defaults {
    pub configured_sink: Option<String>,
    pub configured_source: Option<String>,
    pub sink: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Graph {
    pub devices: Vec<Device>,
    pub nodes: Vec<Node>,
    pub ports: Vec<Port>,
    pub links: Vec<Link>,
    pub defaults: Defaults,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| match x {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    })
}
fn u(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(|x| match x {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    })
}
fn b(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(|x| match x {
        Value::Bool(b) => Some(*b),
        Value::String(s) => Some(s == "true"),
        _ => None,
    })
}

fn parse_profile(v: &Value) -> Option<Profile> {
    Some(Profile {
        index: u(v, "index")? as u32,
        name: s(v, "name")?,
        description: s(v, "description").unwrap_or_default(),
        available: s(v, "available").unwrap_or_else(|| "unknown".into()),
        priority: u(v, "priority").unwrap_or(0) as u32,
    })
}

/// Parse `pw-dump` output.
pub fn parse(json: &str) -> Result<Graph> {
    let objs: Vec<Value> = serde_json::from_str(json).context("pw-dump output is not JSON")?;
    let mut g = Graph::default();
    for o in &objs {
        let Some(t) = o.get("type").and_then(Value::as_str) else {
            continue;
        };
        let id = u(o, "id").unwrap_or(0) as u32;
        let info = o.get("info").cloned().unwrap_or(Value::Null);
        let props = info.get("props").cloned().unwrap_or(Value::Null);
        match t {
            "PipeWire:Interface:Device" => {
                let params = info.get("params").cloned().unwrap_or(Value::Null);
                let profiles = params
                    .get("EnumProfile")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(parse_profile).collect())
                    .unwrap_or_default();
                let active_profile = params
                    .get("Profile")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(parse_profile);
                g.devices.push(Device {
                    id,
                    serial: u(&props, "object.serial").unwrap_or(0),
                    name: s(&props, "device.name").unwrap_or_default(),
                    alias: s(&props, "device.alias")
                        .or_else(|| s(&props, "device.description"))
                        .unwrap_or_default(),
                    api: s(&props, "device.api").unwrap_or_default(),
                    bt_address: s(&props, "api.bluez5.address"),
                    profiles,
                    active_profile,
                });
            }
            "PipeWire:Interface:Node" => {
                g.nodes.push(Node {
                    id,
                    serial: u(&props, "object.serial").unwrap_or(0),
                    name: s(&props, "node.name").unwrap_or_default(),
                    media_class: s(&props, "media.class").unwrap_or_default(),
                    state: s(&info, "state").unwrap_or_default(),
                    device_id: u(&props, "device.id").map(|x| x as u32),
                    client_id: u(&props, "client.id").map(|x| x as u32),
                    app_name: s(&props, "application.name"),
                    media_name: s(&props, "media.name"),
                    nick: s(&props, "node.nick"),
                    description: s(&props, "node.description"),
                    target_object: s(&props, "target.object"),
                    dont_reconnect: b(&props, "node.dont-reconnect").unwrap_or(false),
                    autoconnect: b(&props, "node.autoconnect").unwrap_or(false),
                    codec: s(&props, "api.bluez5.codec"),
                    bt_profile: s(&props, "api.bluez5.profile"),
                });
            }
            "PipeWire:Interface:Port" => {
                g.ports.push(Port {
                    id,
                    node_id: u(&props, "node.id").unwrap_or(0) as u32,
                    name: s(&props, "port.name").unwrap_or_default(),
                    direction: match s(&info, "direction")
                        .or_else(|| s(&props, "port.direction"))
                        .unwrap_or_default()
                        .to_lowercase()
                        .as_str()
                    {
                        "input" | "in" => "in".into(),
                        "output" | "out" => "out".into(),
                        other => other.into(),
                    },
                    channel: s(&props, "audio.channel"),
                });
            }
            "PipeWire:Interface:Link" => {
                g.links.push(Link {
                    id,
                    output_node: u(&info, "output-node-id").unwrap_or(0) as u32,
                    input_node: u(&info, "input-node-id").unwrap_or(0) as u32,
                    output_port: u(&info, "output-port-id").unwrap_or(0) as u32,
                    input_port: u(&info, "input-port-id").unwrap_or(0) as u32,
                    state: s(&info, "state").unwrap_or_default(),
                });
            }
            "PipeWire:Interface:Metadata" => {
                let is_default = o
                    .get("props")
                    .and_then(|p| p.get("metadata.name"))
                    .and_then(Value::as_str)
                    == Some("default");
                if !is_default {
                    continue;
                }
                for m in o
                    .get("metadata")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let key = s(m, "key").unwrap_or_default();
                    let name = m
                        .get("value")
                        .and_then(|v| v.get("name"))
                        .and_then(Value::as_str)
                        .map(String::from);
                    match key.as_str() {
                        "default.configured.audio.sink" => g.defaults.configured_sink = name,
                        "default.configured.audio.source" => g.defaults.configured_source = name,
                        "default.audio.sink" => g.defaults.sink = name,
                        "default.audio.source" => g.defaults.source = name,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(g)
}

/// Snapshot the live graph.
pub async fn capture() -> Result<Graph> {
    let out = Command::new("pw-dump")
        .output()
        .await
        .context("running pw-dump (is pipewire-bin installed and PipeWire running?)")?;
    if !out.status.success() {
        bail!(
            "pw-dump failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse(&String::from_utf8_lossy(&out.stdout))
}

impl Graph {
    pub fn node_by_name(&self, name: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.name == name)
    }
    pub fn ports_of(&self, node_id: u32) -> Vec<&Port> {
        self.ports.iter().filter(|p| p.node_id == node_id).collect()
    }
    pub fn links_of(&self, node_id: u32) -> Vec<&Link> {
        self.links
            .iter()
            .filter(|l| l.output_node == node_id || l.input_node == node_id)
            .collect()
    }
    /// The nodes on the far side of a node's links, each once.
    pub fn peers_of(&self, node_id: u32) -> Vec<&Node> {
        let mut out: Vec<&Node> = Vec::new();
        for l in self.links_of(node_id) {
            let other = if l.output_node == node_id {
                l.input_node
            } else {
                l.output_node
            };
            if let Some(n) = self.nodes.iter().find(|n| n.id == other) {
                if !out.iter().any(|p| p.id == n.id) {
                    out.push(n);
                }
            }
        }
        out
    }
    /// Client streams in the running state: music playing, a call up, etc.
    pub fn active_streams(&self) -> Vec<&Node> {
        self.nodes
            .iter()
            .filter(|n| n.is_stream() && n.is_running())
            .collect()
    }
    /// Client streams that asked to be connected but have no links. This is
    /// what a stream looks like after its device vanished: the app keeps
    /// writing into it and hears nothing.
    pub fn orphan_streams(&self) -> Vec<&Node> {
        self.nodes
            .iter()
            .filter(|n| {
                n.is_stream()
                    && n.autoconnect
                    && n.state != "error"
                    && !self.ports_of(n.id).is_empty()
                    && self.links_of(n.id).is_empty()
            })
            .collect()
    }
    pub fn default_sink(&self) -> Option<&Node> {
        self.defaults
            .sink
            .as_deref()
            .and_then(|n| self.node_by_name(n))
    }
    pub fn default_source(&self) -> Option<&Node> {
        self.defaults
            .source
            .as_deref()
            .and_then(|n| self.node_by_name(n))
    }
}

async fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .await
        .with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!(
            "{cmd} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub async fn set_card_profile(card: &str, profile: &str) -> Result<()> {
    run("pactl", &["set-card-profile", card, profile])
        .await
        .map(|_| ())
}

pub async fn set_defaults(sink: Option<&str>, source: Option<&str>) -> Result<()> {
    if let Some(s) = sink {
        run("pactl", &["set-default-sink", s]).await?;
    }
    if let Some(s) = source {
        run("pactl", &["set-default-source", s]).await?;
    }
    Ok(())
}

/// Point a stream at a node by object serial through the session metadata;
/// WirePlumber relinks it immediately.
pub async fn retarget(node_id: u32, target_serial: u64) -> Result<()> {
    run(
        "pw-metadata",
        &[
            &node_id.to_string(),
            "target.object",
            &target_serial.to_string(),
        ],
    )
    .await
    .map(|_| ())
}

pub async fn link_ports(output_port: u32, input_port: u32) -> Result<()> {
    match run(
        "pw-link",
        &[&output_port.to_string(), &input_port.to_string()],
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("File exists") => Ok(()),
        Err(e) => Err(e),
    }
}

pub async fn restart_wireplumber() -> Result<()> {
    run("systemctl", &["--user", "restart", "wireplumber"]).await?;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/pw-dump-headset-aac.json");

    #[test]
    fn parses_bluez_card_profiles() {
        let g = parse(FIXTURE).unwrap();
        let card = g
            .devices
            .iter()
            .find(|d| d.api == "bluez5")
            .expect("bluez card");
        assert_eq!(card.bt_address.as_deref(), Some("00:11:22:33:44:55"));
        assert!(card.profiles.iter().any(|p| p.is_a2dp()));
        assert!(card.profiles.iter().any(|p| p.is_headset()));
        let active = card.active_profile.as_ref().unwrap();
        assert_eq!(active.name, "a2dp-sink");
        assert_eq!(active.codec().as_deref(), Some("AAC"));
    }

    #[test]
    fn defaults_and_nodes() {
        let g = parse(FIXTURE).unwrap();
        assert_eq!(
            g.defaults.sink.as_deref(),
            Some("bluez_output.00:11:22:33:44:55")
        );
        let sink = g.default_sink().expect("default sink node");
        assert!(sink.is_sink());
        assert!(!g.ports_of(sink.id).is_empty());
        // the internal bluez node carries the negotiated codec
        assert!(g.nodes.iter().any(|n| n.codec.as_deref() == Some("aac")));
    }

    #[test]
    fn orphan_detection_uses_links_not_state() {
        let mut g = parse(FIXTURE).unwrap();
        assert!(g.orphan_streams().is_empty(), "fixture has no orphans");
        // Synthesize a stream whose device went away: ports but no links.
        g.nodes.push(Node {
            id: 9001,
            serial: 9001,
            name: "Firefox".into(),
            media_class: "Stream/Output/Audio".into(),
            state: "idle".into(),
            autoconnect: true,
            dont_reconnect: true,
            ..Default::default()
        });
        g.ports.push(Port {
            id: 9002,
            node_id: 9001,
            name: "output_MONO".into(),
            direction: "out".into(),
            channel: Some("MONO".into()),
        });
        let orphans = g.orphan_streams();
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].id, 9001);
    }

    #[test]
    fn profile_codec_parsing() {
        let p = Profile {
            index: 1,
            name: "headset-head-unit".into(),
            description: "Headset Head Unit (HSP/HFP, codec MSBC)".into(),
            available: "yes".into(),
            priority: 1,
        };
        assert_eq!(p.codec().as_deref(), Some("MSBC"));
        assert!(p.is_headset() && !p.is_a2dp());
    }
}
