//! Generates human-readable Markdown capability and UI documentation straight
//! from live [`DeviceState`] snapshots or static [`ProtocolSummary`] metadata.
//!
//! This keeps device docs, CLI help, and UI copy derived from one source of truth.

use crate::schema::{DeviceState, ProtocolId, SettingKind};
use std::fmt::Write as _;

/// Static documentation record for a protocol family registered in `audiodev`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolDoc {
    pub protocol: ProtocolId,
    pub transport_summary: String,
    pub detection_summary: String,
    pub verified_models: Vec<String>,
    pub capabilities: Vec<String>,
    pub notes: Vec<String>,
}

/// Render a [`ProtocolDoc`] as Markdown.
pub fn render_protocol_markdown(doc: &ProtocolDoc) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# {}\n", doc.protocol.label());
    let _ = writeln!(out, "- **Protocol key:** `{}`", doc.protocol.key());
    let _ = writeln!(out, "- **Transport:** {}", doc.transport_summary);
    let _ = writeln!(out, "- **Detection:** {}", doc.detection_summary);
    if !doc.verified_models.is_empty() {
        let _ = writeln!(out, "\n## Verified models\n");
        for m in &doc.verified_models {
            let _ = writeln!(out, "- {m}");
        }
    }
    if !doc.capabilities.is_empty() {
        let _ = writeln!(out, "\n## Capabilities\n");
        for c in &doc.capabilities {
            let _ = writeln!(out, "- {c}");
        }
    }
    if !doc.notes.is_empty() {
        let _ = writeln!(out, "\n## Notes\n");
        for n in &doc.notes {
            let _ = writeln!(out, "- {n}");
        }
    }
    out
}

/// Render a live [`DeviceState`] as structured Markdown (controls, EQ bands, and settings).
pub fn render_device_markdown(state: &DeviceState) -> String {
    let mut out = String::new();
    let title = if state.product.is_empty() {
        state.protocol.label()
    } else {
        state.product.as_str()
    };
    let _ = writeln!(out, "# {title}\n");
    let _ = writeln!(out, "- **Protocol:** {}", state.protocol.label());
    if let Some(fw) = &state.firmware {
        if !fw.is_empty() {
            let _ = writeln!(out, "- **Firmware:** `{fw}`");
        }
    }
    if !state.battery_parts.is_empty() {
        let parts: Vec<String> = state.battery_parts.iter().map(|p| p.render()).collect();
        let _ = writeln!(out, "- **Battery:** {}", parts.join(" · "));
    } else if let Some(b) = state.battery {
        let _ = writeln!(out, "- **Battery:** {b}%");
    }
    if let Some(codec) = &state.active_codec {
        let _ = writeln!(out, "- **Codec:** `{codec}`");
    }
    if !state.modes.is_empty() {
        let _ = writeln!(out, "\n## Listening modes\n");
        for m in &state.modes {
            let active = if state.active_mode_id == Some(m.id) && !state.mode_custom {
                " *(active)*"
            } else {
                ""
            };
            let kind = if m.preset { "preset" } else { "custom" };
            let _ = writeln!(out, "- **{}** (`{}` · {kind}){active}", m.name, m.id);
        }
    }
    if let Some(eq) = &state.eq {
        if !eq.bands.is_empty() {
            let _ = writeln!(out, "\n## Equalizer\n");
            let _ = writeln!(out, "| Band | Value | Range |");
            let _ = writeln!(out, "|---|---|---|");
            for b in &eq.bands {
                let _ = writeln!(
                    out,
                    "| {} | {:+.1} dB | {:+.0}..{:+.0} dB |",
                    b.label, b.value_db, b.min_db, b.max_db
                );
            }
        }
    }
    if !state.settings.is_empty() {
        let _ = writeln!(out, "\n## Settings\n");
        let mut group = "";
        for s in &state.settings {
            if s.group != group {
                group = &s.group;
                let _ = writeln!(out, "### {group}\n");
                let _ = writeln!(out, "| Key | Label | Kind | Value | Description |");
                let _ = writeln!(out, "|---|---|---|---|---|");
            }
            let kind = match &s.kind {
                SettingKind::Toggle => "toggle",
                SettingKind::Choice { .. } => "choice",
                SettingKind::Range { .. } => "range",
                SettingKind::Flags { .. } => "flags",
                SettingKind::Text { .. } => "text",
                SettingKind::Info => "info",
            };
            let desc = s.description.as_deref().unwrap_or("");
            let ro = if s.writable { "" } else { " *(read-only)*" };
            let _ = writeln!(
                out,
                "| `{}` | {}{} | {} | {} | {} |",
                s.key,
                s.label,
                ro,
                kind,
                s.display(),
                desc
            );
        }
    }
    out
}
