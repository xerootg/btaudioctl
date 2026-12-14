//! Health checks over a [`Snapshot`], each producing findings with concrete
//! fixes. Fixes are classified: *safe* ones never interrupt audio (metadata,
//! links, defaults, config files); *disruptive* ones drop the audio path
//! (restart WirePlumber, reconnect a device) and are refused while a stream
//! is running unless forced.

use crate::model::{CodecAvail, Snapshot};
use crate::{bluez, pw, wp_config};
use anyhow::Result;
use serde::Serialize;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn glyph(self) -> &'static str {
        match self {
            Severity::Info => "i",
            Severity::Warning => "!",
            Severity::Error => "X",
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub enum Action {
    SetDefaults {
        sink: Option<String>,
        source: Option<String>,
    },
    RetargetStream {
        node_id: u32,
        target_serial: u64,
    },
    LinkPorts {
        pairs: Vec<(u32, u32)>,
    },
    WriteCodecConfig {
        file: PathBuf,
        codecs: Vec<String>,
    },
    RestartWirePlumber,
    ReconnectDevice {
        address: String,
    },
    /// Set BlueZ's `Blocked` on a device (the auto-connect switch; safe, nothing
    /// connected is touched because the check only fires on disconnected devices).
    BlockDevice {
        address: String,
        blocked: bool,
    },
    /// Something only the user can do (needs root, or a judgement call).
    Manual {
        command: String,
    },
}

impl Action {
    pub fn disruptive(&self) -> bool {
        matches!(
            self,
            Action::RestartWirePlumber | Action::ReconnectDevice { .. }
        )
    }
    pub fn is_manual(&self) -> bool {
        matches!(self, Action::Manual { .. })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Fix {
    pub label: String,
    pub action: Action,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub check: &'static str,
    pub severity: Severity,
    pub device: Option<String>,
    pub summary: String,
    pub detail: String,
    pub fixes: Vec<Fix>,
}

pub fn run(snap: &Snapshot) -> Vec<Finding> {
    run_with(snap, &wp_config::AptxStack::probe())
}

/// `run` with the aptX Adaptive stack state supplied (tests use a blank one
/// so the developer machine's own install does not leak into results).
pub fn run_with(snap: &Snapshot, aptx: &wp_config::AptxStack) -> Vec<Finding> {
    let mut f = Vec::new();
    f.extend(check_hfp_missing(snap));
    f.extend(check_hfp_narrowband(snap));
    f.extend(check_a2dp_missing(snap));
    f.extend(check_orphan_streams(snap));
    f.extend(check_mic_idle(snap));
    f.extend(check_defaults(snap));
    f.extend(check_codecs(snap));
    f.extend(check_aptx_stack(snap, aptx));
    f.extend(check_autoconnect(snap));
    f.sort_by_key(|x| std::cmp::Reverse(x.severity));
    f
}

/// BlueZ's `Blocked` flag must follow the user's auto-connect choice, and the
/// tray keeps it so; without the tray, this is where a stale block (or a
/// missing one, after a hand connection ended) gets put right.
fn check_autoconnect(snap: &Snapshot) -> Vec<Finding> {
    crate::autoconnect::drift(snap)
        .into_iter()
        .filter(|d| !snap.headsets.iter().any(|h| h.address == d.address && h.connected))
        .map(|d| Finding {
            check: "autoconnect-drift",
            severity: Severity::Info,
            device: Some(d.address.clone()),
            summary: if d.blocked {
                format!("{}: auto-connect is off but BlueZ would still accept it", d.label)
            } else {
                format!("{}: auto-connect is on but BlueZ blocks it", d.label)
            },
            detail: "btaudioctl keeps org.bluez.Device1.Blocked in step with its auto-connect setting; the tray does this on every refresh.".into(),
            fixes: vec![Fix {
                label: if d.blocked {
                    "block the device's connection attempts".into()
                } else {
                    "unblock the device".into()
                },
                action: Action::BlockDevice {
                    address: d.address,
                    blocked: d.blocked,
                },
            }],
        })
        .collect()
}

/// The optional aptX Adaptive stack (contrib/aptx-adaptive) has three parts
/// that must agree: the user-level codec plugin, the patched system bluez5
/// plugin (HQ profile) and the patched bluetoothd (profile switches). Only
/// reported when a connected headset offers aptX Adaptive or something is
/// half-installed.
fn check_aptx_stack(snap: &Snapshot, st: &wp_config::AptxStack) -> Vec<Finding> {
    let mut out = Vec::new();
    let wanted = snap.connected().any(|h| {
        h.remote_codecs
            .iter()
            .any(|c| c.pw_name.as_deref() == Some("aptx_adaptive"))
    });
    let anything = st.user_plugin.is_some() || st.system_plugin_patched || st.bluetoothd_patched;
    if !wanted && !anything {
        return out;
    }
    let manual = |label: &str, command: &str| Fix {
        label: label.into(),
        action: Action::Manual {
            command: command.into(),
        },
    };
    if st.user_plugin.is_some() && !st.plugin_dir_configured {
        out.push(Finding {
            check: "aptx-plugin-not-loaded",
            severity: Severity::Warning,
            device: None,
            summary: "aptX Adaptive plugin is installed but SPA_PLUGIN_DIR is not set for WirePlumber".into(),
            detail: "PipeWire only searches its system plugin dir; the user plugin needs the service drop-in.".into(),
            fixes: vec![manual("Re-run the installer (writes the drop-ins)", "contrib/aptx-adaptive/install-user-plugin.sh")],
        });
    }
    if st.three_profiles && !st.system_plugin_patched {
        out.push(Finding {
            check: "aptx-three-profiles-unsupported",
            severity: Severity::Warning,
            device: None,
            summary: "aptX Adaptive drop-in asks for three profiles but the system bluez5 plugin is stock".into(),
            detail: "With APTX_ADAPTIVE_THREE_PROFILES the plugin uses codec ids the stock plugin cannot list, so no aptX Adaptive profile appears at all.".into(),
            fixes: vec![
                manual("Install the patched plugin", "sudo apt install ./target/aptx-overlay/out/*.deb"),
                manual("Or fall back to two profiles", "contrib/aptx-adaptive/install-user-plugin.sh   # auto-detects"),
            ],
        });
    }
    if st.system_plugin_patched && st.user_plugin.is_some() && !st.three_profiles {
        out.push(Finding {
            check: "aptx-hq-available",
            severity: Severity::Info,
            device: None,
            summary: "patched bluez5 plugin present; the HQ profile is not enabled in the drop-in"
                .into(),
            detail: "Re-running the installer turns on the HQ/adaptive/LL layout.".into(),
            fixes: vec![manual(
                "Re-run the installer",
                "contrib/aptx-adaptive/install-user-plugin.sh",
            )],
        });
    }
    if st.system_plugin_patched != st.bluetoothd_patched {
        let (have, missing) = if st.system_plugin_patched {
            ("the PipeWire plugin", "bluez-aptx-adaptive (bluetoothd)")
        } else {
            (
                "bluetoothd",
                "libspa-0.2-bluetooth-aptx-adaptive (PipeWire plugin)",
            )
        };
        out.push(Finding {
            check: "aptx-overlay-partial",
            severity: Severity::Info,
            device: None,
            summary: format!("aptX Adaptive overlay: {have} is patched but {missing} is not"),
            detail: "Both overlay packages are built together; profile switches may drop the link until both are in.".into(),
            fixes: vec![manual("Install both", "sudo apt install ./target/aptx-overlay/out/*.deb")],
        });
    }
    // A headset that offers aptX Adaptive with nothing installed is covered by
    // the generic codec-not-installed finding, which points at the installer.
    out
}

fn codec_config_fixes(snap: &Snapshot, add: &[&str], address: &str) -> Vec<Fix> {
    let Some(cfg) = &snap.host.codec_config else {
        return vec![];
    };
    let mut codecs = cfg.codecs.clone();
    for c in add {
        if !codecs.iter().any(|x| x == c) {
            codecs.push(c.to_string());
        }
    }
    vec![
        Fix {
            label: format!(
                "Add {} to bluez5.codecs in {}",
                add.join(", "),
                cfg.file.display()
            ),
            action: Action::WriteCodecConfig {
                file: cfg.file.clone(),
                codecs,
            },
        },
        Fix {
            label: "Restart WirePlumber to load the new codec list".into(),
            action: Action::RestartWirePlumber,
        },
        Fix {
            label: "Reconnect the headset so BlueZ re-advertises its endpoints".into(),
            action: Action::ReconnectDevice {
                address: address.to_string(),
            },
        },
    ]
}

/// Headset advertises a microphone role but PipeWire has no headset profile.
fn check_hfp_missing(snap: &Snapshot) -> Vec<Finding> {
    let mut out = Vec::new();
    for h in snap.connected() {
        let Some(card) = &h.card else { continue };
        if !h.supports_hfp || card.has_headset() {
            continue;
        }
        let mut detail = String::from(
            "BlueZ says this headset offers the Handsfree/Headset role, but PipeWire exposes no \
             headset-head-unit profile, so there is no microphone.",
        );
        let mut fixes = Vec::new();
        match &snap.host.codec_config {
            Some(cfg) if !cfg.missing_hfp().is_empty() => {
                let missing = cfg.missing_hfp();
                let _ = write!(
                    detail,
                    " Cause: {} restricts bluez5.codecs to [{}]. That list also filters the \
                     call codecs, so PipeWire cannot create the HFP transport (WirePlumber logs \
                     \"failed to get HFP codec\"). Missing: {}.",
                    cfg.file.display(),
                    cfg.codecs.join(" "),
                    missing.join(", ")
                );
                fixes = codec_config_fixes(snap, &missing, &h.address);
            }
            _ => {
                if !snap.host.installed_codecs.iter().any(|c| c == "msbc")
                    && !snap.host.installed_codecs.iter().any(|c| c == "cvsd")
                {
                    detail.push_str(" The HFP codec plugins are not installed (libspa bluetooth package incomplete).");
                }
                fixes.push(Fix {
                    label: "Inspect WirePlumber's Bluetooth log".into(),
                    action: Action::Manual {
                        command: "journalctl --user -u wireplumber -b | grep -i bluez5".into(),
                    },
                });
                fixes.push(Fix {
                    label: "Reconnect the headset".into(),
                    action: Action::ReconnectDevice {
                        address: h.address.clone(),
                    },
                });
            }
        }
        out.push(Finding {
            check: "hfp-missing",
            severity: Severity::Error,
            device: Some(h.address.clone()),
            summary: format!("{}: no microphone profile", h.label()),
            detail,
            fixes,
        });
    }
    out
}

/// Headset profile exists but only the narrowband CVSD codec is offered
/// although wideband is installed.
fn check_hfp_narrowband(snap: &Snapshot) -> Vec<Finding> {
    let mut out = Vec::new();
    for h in snap.connected() {
        let Some(card) = &h.card else { continue };
        if !card.has_headset() {
            continue;
        }
        let codecs: Vec<String> = card
            .headset_codecs()
            .iter()
            .map(|c| c.to_lowercase())
            .collect();
        if codecs.iter().any(|c| c != "cvsd") {
            continue;
        }
        let wideband: Vec<&str> = ["msbc", "lc3_swb", "lc3_a127"]
            .into_iter()
            .filter(|c| snap.host.installed_codecs.iter().any(|i| i == c))
            .collect();
        if wideband.is_empty() {
            continue;
        }
        let excluded: Vec<&str> = wideband
            .iter()
            .copied()
            .filter(|c| matches!(snap.host.can_use(c), CodecAvail::DisabledByConfig(_)))
            .collect();
        if excluded.is_empty() {
            continue; // the headset itself only does CVSD
        }
        out.push(Finding {
            check: "hfp-narrowband",
            severity: Severity::Warning,
            device: Some(h.address.clone()),
            summary: format!("{}: calls limited to narrowband (CVSD)", h.label()),
            detail: format!(
                "Wideband call codecs {} are installed but excluded by bluez5.codecs.",
                excluded.join(", ")
            ),
            fixes: codec_config_fixes(snap, &excluded, &h.address),
        });
    }
    out
}

/// Headset advertises A2DP but PipeWire has no music profile.
fn check_a2dp_missing(snap: &Snapshot) -> Vec<Finding> {
    let mut out = Vec::new();
    for h in snap.connected() {
        let Some(card) = &h.card else { continue };
        if !h.supports_a2dp || card.has_a2dp() {
            continue;
        }
        out.push(Finding {
            check: "a2dp-missing",
            severity: Severity::Error,
            device: Some(h.address.clone()),
            summary: format!("{}: no music (A2DP) profile", h.label()),
            detail: "The headset supports A2DP but PipeWire offers no a2dp-sink profile. This \
                     happens when WirePlumber restarts while the device stays connected: BlueZ \
                     drops the remote endpoints until the next connect."
                .into(),
            fixes: vec![Fix {
                label: "Reconnect the headset".into(),
                action: Action::ReconnectDevice {
                    address: h.address.clone(),
                },
            }],
        });
    }
    out
}

/// Client streams with ports but no links: their target vanished.
fn check_orphan_streams(snap: &Snapshot) -> Vec<Finding> {
    let g = &snap.graph;
    let mut out = Vec::new();
    for n in g.orphan_streams() {
        let (target, dir) = if n.is_input_stream() {
            (g.default_source(), "capture")
        } else {
            (g.default_sink(), "playback")
        };
        let mut fixes = Vec::new();
        match target {
            None => fixes.push(Fix {
                label: format!("No default {dir} device to attach to; set one first"),
                action: Action::Manual {
                    command: "btaudioctl default <device>".into(),
                },
            }),
            Some(t) if n.dont_reconnect => {
                let pairs = port_pairs(g, n, t);
                if !pairs.is_empty() {
                    fixes.push(Fix {
                        label: format!("Link it to {} port by port", t.name),
                        action: Action::LinkPorts { pairs },
                    });
                }
            }
            Some(t) => fixes.push(Fix {
                label: format!("Retarget it at {}", t.name),
                action: Action::RetargetStream {
                    node_id: n.id,
                    target_serial: t.serial,
                },
            }),
        }
        out.push(Finding {
            check: "stream-orphaned",
            severity: Severity::Warning,
            device: None,
            summary: format!(
                "{} {dir} stream is connected to nothing{}",
                n.display_name(),
                n.media_name
                    .as_ref()
                    .map(|m| format!(" ({})", crate::model::truncate(m, 40)))
                    .unwrap_or_default()
            ),
            detail: format!(
                "The app keeps writing into it and hears nothing. It pointed at '{}', which no \
                 longer exists.{}",
                n.target_object.as_deref().unwrap_or("(no target)"),
                if n.dont_reconnect {
                    " The stream is flagged node.dont-reconnect, so WirePlumber will not move \
                     it; it has to be linked by hand."
                } else {
                    ""
                }
            ),
            fixes,
        });
    }
    out
}

/// The headset is the default input and has a microphone, but a running
/// capture stream records from some other device. WirePlumber only switches
/// a headset to its call profile when an app records *from it*, so the app's
/// own device choice (its `target.object`) is what keeps the mic idle.
fn check_mic_idle(snap: &Snapshot) -> Vec<Finding> {
    let mut out = Vec::new();
    for h in snap.connected() {
        let Some(card) = &h.card else { continue };
        if !h.supports_hfp
            || !h.is_default_source
            || !card.has_headset()
            || card.active.as_ref().is_some_and(|p| p.is_headset())
        {
            continue;
        }
        for s in snap.captures_elsewhere(h) {
            let peer = s.peer.as_deref().unwrap_or("another device");
            out.push(Finding {
                check: "mic-idle",
                severity: Severity::Warning,
                device: Some(h.alias.clone()),
                summary: format!(
                    "{} is recording from {peer}, not {}{}",
                    s.app,
                    h.alias,
                    s.media_name
                        .as_ref()
                        .map(|m| format!(" ({})", crate::model::truncate(m, 40)))
                        .unwrap_or_default()
                ),
                detail: format!(
 "{} is the default input and offers a microphone over its headset profile, but {} picked {peer} itself, so WirePlumber never switched the headset to its call profile and the mic sits idle. Choosing the headset in the app switches it (playback drops to call quality while the app records).",
                    h.alias, s.app
                ),
                fixes: vec![Fix {
                    label: format!("Pick '{}' as the microphone in {}", h.alias, s.app),
                    action: Action::Manual {
                        command: format!(
                            "in {}'s audio settings choose '{}' (or the system default) as the microphone",
                            s.app, h.alias
                        ),
                    },
                }],
            });
        }
    }
    out
}

/// Pair a stream's ports with a device's ports by channel; a mono stream
/// fans out to every channel.
fn port_pairs(g: &pw::Graph, stream: &pw::Node, target: &pw::Node) -> Vec<(u32, u32)> {
    let out_stream = stream.is_output_stream();
    let (sdir, tdir) = if out_stream {
        ("out", "in")
    } else {
        ("in", "out")
    };
    let sports: Vec<&pw::Port> = g
        .ports_of(stream.id)
        .into_iter()
        .filter(|p| p.direction == sdir)
        .collect();
    let tports: Vec<&pw::Port> = g
        .ports_of(target.id)
        .into_iter()
        .filter(|p| p.direction == tdir)
        .collect();
    let mut pairs = Vec::new();
    let mono = sports.len() == 1;
    for (i, sp) in sports.iter().enumerate() {
        let matched: Vec<&pw::Port> = if mono {
            tports.clone()
        } else {
            let by_channel: Vec<&pw::Port> = tports
                .iter()
                .copied()
                .filter(|tp| tp.channel.is_some() && tp.channel == sp.channel)
                .collect();
            if by_channel.is_empty() {
                tports.get(i).copied().into_iter().collect()
            } else {
                by_channel
            }
        };
        for tp in matched {
            pairs.push(if out_stream {
                (sp.id, tp.id)
            } else {
                (tp.id, sp.id)
            });
        }
    }
    pairs
}

/// The only connected headset is not the default device.
fn check_defaults(snap: &Snapshot) -> Vec<Finding> {
    let with_nodes: Vec<_> = snap.connected().filter(|h| h.sink.is_some()).collect();
    let [h] = with_nodes.as_slice() else {
        return vec![];
    };
    if h.is_default_sink && (h.source.is_none() || h.is_default_source) {
        return vec![];
    }
    vec![Finding {
        check: "defaults",
        severity: Severity::Info,
        device: Some(h.address.clone()),
        summary: format!("{} is connected but not the default device", h.label()),
        detail: format!(
            "Default output is {}, default input is {}.",
            snap.defaults.sink.as_deref().unwrap_or("unset"),
            snap.defaults.source.as_deref().unwrap_or("unset")
        ),
        fixes: vec![Fix {
            label: "Make it the default output and input".into(),
            action: Action::SetDefaults {
                sink: h.sink_name(),
                source: h.source_name(),
            },
        }],
    }]
}

/// Better codecs the headset offers but this host does not use.
fn check_codecs(snap: &Snapshot) -> Vec<Finding> {
    let mut out = Vec::new();
    for h in snap.connected() {
        let mut seen = HashSet::new();
        for rc in &h.remote_codecs {
            let Some(name) = &rc.pw_name else { continue };
            if name == "sbc" || !seen.insert(name.clone()) {
                continue;
            }
            // A family member (aptx_adaptive_ll next to aptx_adaptive) may be
            // installed but filtered out even when the headline name passes.
            let family = codec_family_names(name);
            let disabled: Vec<(String, std::path::PathBuf)> = family
                .iter()
                .filter_map(|n| match snap.host.can_use(n) {
                    CodecAvail::DisabledByConfig(file) => Some((n.clone(), file)),
                    _ => None,
                })
                .collect();
            match snap.host.can_use(name) {
                CodecAvail::Enabled if disabled.is_empty() => {}
                CodecAvail::NotInstalled => out.push(Finding {
                    check: "codec-not-installed",
                    severity: Severity::Info,
                    device: Some(h.address.clone()),
                    summary: format!("{}: supports {} but the codec plugin is not installed", h.label(), rc.label),
                    detail: if name.starts_with("aptx_adaptive") {
                        format!("PipeWire has no {name} encoder; an out-of-tree plugin provides it (contrib/aptx-adaptive).")
                    } else {
                        format!("PipeWire implements {name} but this distro ships it separately or not at all.")
                    },
                    fixes: vec![Fix {
                        label: "Install the codec plugin".into(),
                        action: Action::Manual {
                            command: wp_config::install_hint(name)
                                .unwrap_or_else(|| format!("install the PipeWire {name} codec plugin")),
                        },
                    }],
                }),
                CodecAvail::Enabled | CodecAvail::DisabledByConfig(_) => {
                    let add: Vec<&str> = disabled.iter().map(|(n, _)| n.as_str()).collect();
                    let file = &disabled[0].1;
                    out.push(Finding {
                        check: "codec-disabled",
                        severity: Severity::Info,
                        device: Some(h.address.clone()),
                        summary: format!("{}: supports {} but bluez5.codecs excludes it", h.label(), rc.label),
                        detail: format!("{} does not list {}.", file.display(), add.join(", ")),
                        fixes: codec_config_fixes(snap, &add, &h.address),
                    })
                }
            }
        }
    }
    out
}

/// Names to list in `bluez5.codecs` for one remote codec. The filter matches
/// each plugin codec by its own name, and aptX Adaptive is three of them
/// (adaptive, low-latency alias, HQ with the patched plugin), so enabling one
/// enables the family. Listing a name the plugin does not provide is harmless.
fn codec_family_names(name: &str) -> Vec<String> {
    match name {
        "aptx_adaptive" | "aptx_adaptive_ll" | "aptx_adaptive_hq" => {
            ["aptx_adaptive", "aptx_adaptive_ll", "aptx_adaptive_hq"]
                .into_iter()
                .map(String::from)
                .collect()
        }
        other => vec![other.to_string()],
    }
}

pub fn render(findings: &[Finding], snap: &Snapshot) -> String {
    let mut out = String::new();
    if findings.is_empty() {
        out.push_str("No problems found.\n");
    }
    for f in findings {
        let _ = writeln!(out, "[{}] {}", f.severity.glyph(), f.summary);
        let _ = writeln!(out, "    {}", f.detail);
        for fix in &f.fixes {
            let tag = match &fix.action {
                Action::Manual { command } => format!("manual: {command}"),
                a if a.disruptive() => "disruptive".into(),
                _ => "safe".into(),
            };
            let _ = writeln!(out, "    -> {} [{tag}]", fix.label);
        }
    }
    if snap.audio_active() {
        let _ = writeln!(
            out,
            "{} ({}); disruptive fixes are held back unless --force.",
            if snap.call_active() {
                "A call appears to be in progress"
            } else {
                "Audio is active"
            },
            snap.active_streams_summary()
        );
    }
    out
}

/// Apply fixes. Safe fixes run for every finding, Info ones included (an Info
/// finding is optional, but its safe fix is still a pure config/metadata edit
/// the user asked for with `--fix`). Disruptive fixes need `allow_disruptive`,
/// and `force` while audio is active. Returns a human-readable report.
pub async fn apply(
    snap: &Snapshot,
    findings: &[Finding],
    allow_disruptive: bool,
    force: bool,
) -> Result<String> {
    apply_with(snap, findings, allow_disruptive, force, true).await
}

pub async fn apply_with(
    snap: &Snapshot,
    findings: &[Finding],
    allow_disruptive: bool,
    force: bool,
    include_info: bool,
) -> Result<String> {
    let mut report = String::new();
    let mut safe = Vec::new();
    let mut disruptive = Vec::new();
    for f in findings {
        if f.severity == Severity::Info && !include_info {
            continue;
        }
        for fix in &f.fixes {
            if fix.action.is_manual() {
                continue;
            }
            let bucket = if fix.action.disruptive() {
                &mut disruptive
            } else {
                &mut safe
            };
            if !bucket
                .iter()
                .any(|(_, a): &(String, Action)| *a == fix.action)
            {
                bucket.push((fix.label.clone(), fix.action.clone()));
            }
        }
    }
    for (label, action) in &safe {
        match apply_action(action).await {
            Ok(()) => {
                let _ = writeln!(report, "applied: {label}");
            }
            Err(e) => {
                let _ = writeln!(report, "FAILED:  {label}: {e:#}");
            }
        }
    }
    if disruptive.is_empty() {
        return Ok(report);
    }
    if !allow_disruptive {
        let _ = writeln!(
            report,
            "{} disruptive fix(es) not applied (pass --allow-disruptive).",
            disruptive.len()
        );
        return Ok(report);
    }
    if snap.audio_active() && !force {
        let _ = writeln!(
            report,
            "audio is active ({}); refusing disruptive fixes without --force.",
            snap.active_streams_summary()
        );
        return Ok(report);
    }
    // Restart once, then reconnect each device once, in that order.
    disruptive.sort_by_key(|(_, a)| matches!(a, Action::ReconnectDevice { .. }));
    for (label, action) in &disruptive {
        match apply_action(action).await {
            Ok(()) => {
                let _ = writeln!(report, "applied: {label}");
            }
            Err(e) => {
                let _ = writeln!(report, "FAILED:  {label}: {e:#}");
            }
        }
    }
    Ok(report)
}

pub async fn apply_action(action: &Action) -> Result<()> {
    match action {
        Action::SetDefaults { sink, source } => {
            pw::set_defaults(sink.as_deref(), source.as_deref()).await
        }
        Action::RetargetStream {
            node_id,
            target_serial,
        } => pw::retarget(*node_id, *target_serial).await,
        Action::LinkPorts { pairs } => {
            for (o, i) in pairs {
                pw::link_ports(*o, *i).await?;
            }
            Ok(())
        }
        Action::WriteCodecConfig { file, codecs } => wp_config::rewrite_codecs(file, codecs),
        Action::RestartWirePlumber => pw::restart_wireplumber().await,
        Action::ReconnectDevice { address } => bluez::reconnect(address).await,
        Action::BlockDevice { address, blocked } => bluez::set_blocked(address, *blocked).await,
        Action::Manual { .. } => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autoconnect_drift_is_an_info_with_a_safe_fix() {
        use crate::model::testutil::*;
        let mut snap = snapshot_with(headset_device(false));
        snap.headsets[0].auto_connect = false;
        let f: Vec<_> = check_autoconnect(&snap);
        assert_eq!(f.len(), 1);
        assert_eq!(
            (f[0].check, f[0].severity),
            ("autoconnect-drift", Severity::Info)
        );
        assert!(matches!(
            f[0].fixes[0].action,
            Action::BlockDevice { blocked: true, .. }
        ));
        assert!(!f[0].fixes[0].action.disruptive());
        // Connected by hand: nothing to report until it drops.
        snap.headsets[0].connected = true;
        assert!(check_autoconnect(&snap).is_empty());
    }
    use crate::model::testutil::*;
    use crate::model::Snapshot;

    fn names(f: &[Finding]) -> Vec<&'static str> {
        f.iter().map(|f| f.check).collect()
    }

    #[test]
    fn healthy_snapshot_is_clean() {
        let snap = snapshot();
        let f = run_with(&snap, &wp_config::AptxStack::default());
        assert!(f.is_empty(), "unexpected findings: {:?}", names(&f));
    }

    #[test]
    fn aptx_adaptive_enables_whole_family() {
        assert_eq!(
            codec_family_names("aptx_adaptive_ll"),
            vec!["aptx_adaptive", "aptx_adaptive_ll", "aptx_adaptive_hq"]
        );
        assert_eq!(codec_family_names("ldac"), vec!["ldac"]);
    }

    #[test]
    fn aptx_adaptive_offered_but_plugin_missing() {
        let g = pw::parse(FIXTURE).unwrap();
        let snap = Snapshot::build(
            vec![headset_device(true)],
            g,
            host(&["sbc", "sbc_xq", "aac", "cvsd", "msbc", "lc3_swb"], None),
        );
        let f = run_with(&snap, &wp_config::AptxStack::default());
        let x = f
            .iter()
            .find(|x| x.check == "codec-not-installed")
            .expect("finding");
        assert!(x.summary.contains("aptX Adaptive"), "{}", x.summary);
        assert!(
            matches!(&x.fixes[0].action, Action::Manual { command } if command.contains("install-user-plugin.sh"))
        );
    }

    #[test]
    fn aptx_stack_half_installed() {
        let snap = snapshot();
        let st = wp_config::AptxStack {
            user_plugin: Some("/x/libspa-codec-bluez5-aptx.so".into()),
            plugin_dir_configured: false,
            three_profiles: true,
            system_plugin_patched: false,
            bluetoothd_patched: true,
            overlay_installed: false,
        };
        let f = run_with(&snap, &st);
        let n = names(&f);
        assert!(n.contains(&"aptx-plugin-not-loaded"), "{n:?}");
        assert!(n.contains(&"aptx-three-profiles-unsupported"), "{n:?}");
        assert!(n.contains(&"aptx-overlay-partial"), "{n:?}");
        // fully consistent install: nothing to say
        let ok = wp_config::AptxStack {
            user_plugin: Some("/x".into()),
            plugin_dir_configured: true,
            three_profiles: true,
            system_plugin_patched: true,
            bluetoothd_patched: true,
            overlay_installed: true,
        };
        assert!(run_with(&snap, &ok).is_empty());
    }

    #[test]
    fn missing_hfp_blamed_on_codec_list() {
        let mut g = pw::parse(FIXTURE).unwrap();
        let card = g.devices.iter_mut().find(|d| d.api == "bluez5").unwrap();
        card.profiles.retain(|p| !p.is_headset());
        let snap = Snapshot::build(
            vec![headset_device(true)],
            g,
            host(
                &["sbc", "aac", "cvsd", "msbc"],
                Some(("/tmp/51.conf", &["sbc", "sbc_xq", "aac"])),
            ),
        );
        let f = run_with(&snap, &wp_config::AptxStack::default());
        let hfp = f
            .iter()
            .find(|f| f.check == "hfp-missing")
            .expect("hfp-missing");
        assert_eq!(hfp.severity, Severity::Error);
        assert!(hfp.detail.contains("filters the call codecs"));
        match &hfp.fixes[0].action {
            Action::WriteCodecConfig { codecs, .. } => {
                assert_eq!(
                    codecs,
                    &["sbc", "sbc_xq", "aac", "msbc", "lc3_swb", "lc3_a127"]
                );
            }
            other => panic!("expected config fix, got {other:?}"),
        }
        assert!(hfp
            .fixes
            .iter()
            .any(|x| x.action == Action::RestartWirePlumber));
    }

    #[test]
    fn a2dp_missing_wants_reconnect() {
        let mut g = pw::parse(FIXTURE).unwrap();
        let card = g.devices.iter_mut().find(|d| d.api == "bluez5").unwrap();
        card.profiles.retain(|p| !p.is_a2dp());
        let snap = Snapshot::build(vec![headset_device(true)], g, host(&["sbc"], None));
        let f = run_with(&snap, &wp_config::AptxStack::default());
        let a = f.iter().find(|f| f.check == "a2dp-missing").unwrap();
        assert!(matches!(a.fixes[0].action, Action::ReconnectDevice { .. }));
    }

    #[test]
    fn mic_idle_when_a_call_records_elsewhere() {
        let laptop_mic = "alsa_input.pci-0000_00_1f.3-platform-sof_sdw.HiFi__Mic__source";
        let snap = snapshot_with_capture_from(laptop_mic);
        let f = run_with(&snap, &wp_config::AptxStack::default());
        let m = f.iter().find(|f| f.check == "mic-idle").expect("mic-idle");
        assert_eq!(m.severity, Severity::Warning);
        assert_eq!(
            m.summary,
            "Firefox is recording from Digital Microphone, not Test Headset (Meet - Weekly sync)"
        );
        assert!(m.fixes.iter().all(|x| x.action.is_manual()));
        // The app records from the headset: nothing to say.
        let snap = snapshot_with_capture_from("bluez_input.00:11:22:33:44:55");
        assert!(check_mic_idle(&snap).is_empty());
        // Another device is the chosen default input: the user's call, not a fault.
        let mut snap = snapshot_with_capture_from(laptop_mic);
        snap.headsets[0].is_default_source = false;
        assert!(check_mic_idle(&snap).is_empty());
        // Already on the call profile: the mic is in use, whoever records.
        let mut snap = snapshot_with_capture_from(laptop_mic);
        let card = snap.headsets[0].card.as_mut().unwrap();
        card.active = card.profiles.iter().find(|p| p.is_headset()).cloned();
        assert!(check_mic_idle(&snap).is_empty());
    }

    #[test]
    fn orphan_mono_stream_links_to_both_channels() {
        let mut g = pw::parse(FIXTURE).unwrap();
        g.nodes.push(pw::Node {
            id: 9001,
            serial: 9001,
            name: "Firefox".into(),
            app_name: Some("Firefox".into()),
            media_class: "Stream/Output/Audio".into(),
            state: "idle".into(),
            autoconnect: true,
            dont_reconnect: true,
            target_object: Some("bluez_output.old.1".into()),
            ..Default::default()
        });
        g.ports.push(pw::Port {
            id: 9002,
            node_id: 9001,
            name: "output_MONO".into(),
            direction: "out".into(),
            channel: Some("MONO".into()),
        });
        let snap = Snapshot::build(vec![headset_device(true)], g, host(&["sbc", "aac"], None));
        let f = run_with(&snap, &wp_config::AptxStack::default());
        let o = f.iter().find(|f| f.check == "stream-orphaned").unwrap();
        let sink = snap.graph.default_sink().unwrap();
        let sink_in: Vec<u32> = snap
            .graph
            .ports_of(sink.id)
            .iter()
            .filter(|p| p.direction == "in")
            .map(|p| p.id)
            .collect();
        match &o.fixes[0].action {
            Action::LinkPorts { pairs } => {
                assert_eq!(pairs.len(), sink_in.len());
                assert!(pairs.iter().all(|(o, i)| *o == 9002 && sink_in.contains(i)));
            }
            other => panic!("expected LinkPorts, got {other:?}"),
        }
        assert!(!o.fixes[0].action.disruptive());
    }

    #[test]
    fn orphan_reconnectable_stream_is_retargeted() {
        let mut g = pw::parse(FIXTURE).unwrap();
        g.nodes.push(pw::Node {
            id: 9001,
            serial: 9001,
            name: "App".into(),
            media_class: "Stream/Input/Audio".into(),
            state: "running".into(),
            autoconnect: true,
            ..Default::default()
        });
        g.ports.push(pw::Port {
            id: 9002,
            node_id: 9001,
            name: "input_MONO".into(),
            direction: "in".into(),
            channel: Some("MONO".into()),
        });
        let snap = Snapshot::build(vec![headset_device(true)], g, host(&["sbc", "aac"], None));
        let f = run_with(&snap, &wp_config::AptxStack::default());
        let o = f.iter().find(|f| f.check == "stream-orphaned").unwrap();
        let src = snap.graph.default_source().unwrap();
        assert_eq!(
            o.fixes[0].action,
            Action::RetargetStream {
                node_id: 9001,
                target_serial: src.serial
            }
        );
    }

    #[test]
    fn codec_findings() {
        let snap = Snapshot::build(
            vec![headset_device(true)],
            pw::parse(FIXTURE).unwrap(),
            host(&["sbc"], None),
        );
        let f = run_with(&snap, &wp_config::AptxStack::default());
        assert!(names(&f).contains(&"codec-not-installed"));
        let snap = Snapshot::build(
            vec![headset_device(true)],
            pw::parse(FIXTURE).unwrap(),
            host(
                &["sbc", "aac", "msbc", "cvsd", "lc3_swb"],
                Some(("/x", &["sbc", "msbc", "lc3_swb"])),
            ),
        );
        let f = run_with(&snap, &wp_config::AptxStack::default());
        assert!(names(&f).contains(&"codec-disabled"));
        assert!(!names(&f).contains(&"hfp-missing"));
    }

    #[test]
    fn narrowband_detected_when_wideband_excluded() {
        let mut g = pw::parse(FIXTURE).unwrap();
        let card = g.devices.iter_mut().find(|d| d.api == "bluez5").unwrap();
        card.profiles
            .retain(|p| !(p.is_headset() && p.codec().as_deref() != Some("CVSD")));
        let snap = Snapshot::build(
            vec![headset_device(true)],
            g,
            host(
                &["sbc", "aac", "msbc", "cvsd"],
                Some(("/x", &["sbc", "aac"])),
            ),
        );
        let f = run_with(&snap, &wp_config::AptxStack::default());
        assert!(names(&f).contains(&"hfp-narrowband"));
    }
}
