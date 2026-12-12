//! StatusNotifierItem tray (Plasma native; GNOME with the AppIndicator
//! extension). Shows each connected headset with battery, profile and codec,
//! lets you switch profile or make it the default, and surfaces doctor
//! findings with their fixes. Disruptive fixes are disabled while audio is
//! playing.

use crate::doctor::{self, Action, Finding, Severity};
use crate::model::{Headset, Snapshot};
use crate::vendor::{self, VendorCommand, VendorControl, VendorStatus};
use crate::{autoconnect, bluez, pw, wp_config};
use anyhow::Result;
use ksni::TrayMethods;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

/// How often vendor settings are re-read when nothing changed them.
const VENDOR_REFRESH: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub(crate) enum Msg {
    SetProfile {
        card: String,
        profile: String,
    },
    SetDefault {
        sink: Option<String>,
        source: Option<String>,
    },
    Reconnect {
        address: String,
    },
    Connect {
        address: String,
    },
    Disconnect {
        address: String,
    },
    /// Let the headset connect on its own when in range, or refuse it.
    AutoConnect {
        address: String,
        on: bool,
    },
    Apply(Action),
    Vendor {
        address: String,
        cmd: VendorCommand,
    },
    /// Set a headset's aptX Adaptive timing override (None = follow default).
    AptxTiming {
        address: String,
        timing: Option<wp_config::Timing>,
    },
    /// Cap the aptX Adaptive bitrate ladder (None = auto, the plugin's top level).
    AptxMaxLevel {
        level: Option<u8>,
    },
    /// Proactive adaptation on or off (HUD only).
    #[allow(dead_code)]
    AptxAdaptation {
        on: bool,
    },
    /// Time-to-play targets from the sink, or the defaults (HUD only).
    #[allow(dead_code)]
    AptxTtp {
        sink: bool,
    },
    /// Restart WirePlumber and reconnect one headset so aptX settings take effect.
    AptxApply {
        address: String,
    },
    Refresh,
    /// Open or close the HUD window (a click on the tray icon).
    /// Open or close the HUD; `at` is where the tray icon was clicked, when the host says.
    ToggleHud {
        #[cfg_attr(not(feature = "hud"), allow(dead_code))]
        at: Option<(i32, i32)>,
    },
    Quit,
}

struct State {
    snap: Option<Snapshot>,
    findings: Vec<Finding>,
    /// Vendor settings per device address, when a control session is up.
    vendor: HashMap<String, VendorStatus>,
    /// aptX Adaptive plugin settings, when the user plugin is installed.
    aptx: Option<wp_config::AptxConfig>,
    /// Per-headset aptX overrides reach the plugin (patched PipeWire).
    aptx_overrides_honoured: bool,
    busy: bool,
    tx: UnboundedSender<Msg>,
}

impl State {
    fn audio_active(&self) -> bool {
        self.snap
            .as_ref()
            .map(|s| s.audio_active())
            .unwrap_or(false)
    }

    fn headset_menu(&self, h: &Headset) -> ksni::MenuItem<Self> {
        use ksni::menu::*;
        let mut items: Vec<ksni::MenuItem<Self>> = Vec::new();
        if let Some(card) = &h.card {
            let profiles: Vec<pw::Profile> = card
                .profiles
                .iter()
                .filter(|p| p.available != "no" && !p.is_off())
                .cloned()
                .collect();
            let selected = card
                .active
                .as_ref()
                .and_then(|a| profiles.iter().position(|p| p.name == a.name))
                .unwrap_or(0);
            let card_name = card.name.clone();
            let names: Vec<String> = profiles.iter().map(|p| p.name.clone()).collect();
            items.push(
                RadioGroup {
                    selected,
                    select: Box::new(move |this: &mut Self, idx| {
                        if let Some(p) = names.get(idx) {
                            let _ = this.tx.send(Msg::SetProfile {
                                card: card_name.clone(),
                                profile: p.clone(),
                            });
                        }
                    }),
                    options: profiles
                        .iter()
                        .map(|p| RadioItem {
                            label: profile_label(p),
                            enabled: !self.busy,
                            ..Default::default()
                        })
                        .collect(),
                }
                .into(),
            );
            items.push(MenuItem::Separator);
        }
        let (sink, source) = (h.sink_name(), h.source_name());
        let is_default = h.is_default_sink && (h.source.is_none() || h.is_default_source);
        items.push(
            StandardItem {
                label: if is_default {
                    "Default output and input".into()
                } else {
                    "Make default output and input".into()
                },
                icon_name: "audio-volume-high".into(),
                enabled: !is_default && (sink.is_some() || source.is_some()),
                activate: Box::new(move |this: &mut Self| {
                    let _ = this.tx.send(Msg::SetDefault {
                        sink: sink.clone(),
                        source: source.clone(),
                    });
                }),
                ..Default::default()
            }
            .into(),
        );
        let addr = h.address.clone();
        let active = self.audio_active();
        items.push(
            StandardItem {
                label: if active {
                    "Reconnect (disabled: audio active)".into()
                } else {
                    "Reconnect".into()
                },
                icon_name: "view-refresh".into(),
                enabled: !active && !self.busy,
                activate: Box::new(move |this: &mut Self| {
                    let _ = this.tx.send(Msg::Reconnect {
                        address: addr.clone(),
                    });
                }),
                ..Default::default()
            }
            .into(),
        );
        let addr = h.address.clone();
        let connected = h.connected;
        items.push(
            StandardItem {
                label: if !connected {
                    "Connect".into()
                } else if active {
                    "Disconnect (disabled: audio active)".into()
                } else {
                    "Disconnect".into()
                },
                icon_name: if connected {
                    "network-disconnect".into()
                } else {
                    "network-connect".into()
                },
                enabled: !self.busy && (!connected || !active),
                activate: Box::new(move |this: &mut Self| {
                    let _ = this.tx.send(if connected {
                        Msg::Disconnect {
                            address: addr.clone(),
                        }
                    } else {
                        Msg::Connect {
                            address: addr.clone(),
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
        );
        let addr = h.address.clone();
        let auto = h.auto_connect;
        items.push(
            CheckmarkItem {
                label: if !auto && connected {
                    "Auto-connect when in range (off after it disconnects)".into()
                } else {
                    "Auto-connect when in range".into()
                },
                checked: auto,
                enabled: !self.busy,
                activate: Box::new(move |this: &mut Self| {
                    let _ = this.tx.send(Msg::AutoConnect {
                        address: addr.clone(),
                        on: !auto,
                    });
                }),
                ..Default::default()
            }
            .into(),
        );
        if let Some(vs) = self.vendor.get(&h.address) {
            items.push(MenuItem::Separator);
            items.extend(self.vendor_items(&h.address, vs));
        } else if h.control.is_some() {
            items.push(MenuItem::Separator);
            items.push(
                StandardItem {
                    label: format!(
                        "{} controls: connecting…",
                        h.control.map(|k| k.label()).unwrap_or("Vendor")
                    ),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        if let Some(cfg) = &self.aptx {
            if h.remote_codecs.iter().any(|c| {
                c.pw_name
                    .as_deref()
                    .is_some_and(|n| n.starts_with("aptx_adaptive"))
            }) {
                items.push(MenuItem::Separator);
                items.extend(self.aptx_items(&h.address, cfg));
            }
        }
        if !h.remote_codecs.is_empty() {
            items.push(MenuItem::Separator);
            items.push(
                StandardItem {
                    label: format!(
                        "Codecs: {}",
                        h.remote_codecs
                            .iter()
                            .map(|c| c.label.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        let mut label = format!("{}  —  {}", h.alias, h.short_status());
        if let Some(vs) = self.vendor.get(&h.address) {
            if let (None, Some(b)) = (h.battery, vs.battery) {
                label = format!("{}  —  {b}% · {}", h.alias, h.short_status());
            }
            let s = vs.summary();
            if !s.is_empty() {
                label.push_str(" · ");
                label.push_str(&s);
            }
        }
        SubMenu {
            label,
            icon_name: "audio-headset".into(),
            submenu: items,
            ..Default::default()
        }
        .into()
    }

    /// aptX Adaptive knobs for one headset. The timing mode is the knob that
    /// decides between sound and silence on a given firmware, so it is the
    /// one in the menu; the rest are `btaudioctl aptx ...`.
    fn aptx_items(&self, address: &str, cfg: &wp_config::AptxConfig) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        use wp_config::Timing;
        let options: Vec<(Option<Timing>, String)> = vec![
            (
                Some(Timing::Source),
                "Source-timed (ST0, phone-style)".into(),
            ),
            (Some(Timing::Host), "Host-timed".into()),
            (None, format!("Default ({})", cfg.default_timing().label())),
        ];
        let timings: Vec<Option<Timing>> = options.iter().map(|(t, _)| *t).collect();
        let selected = match cfg.override_for(address) {
            Some(Timing::Source) => 0,
            Some(Timing::Host) => 1,
            None => 2,
        };
        let addr = address.to_string();
        let addr2 = address.to_string();
        let active = self.audio_active();
        let enabled = !self.busy;
        // Max bitrate level: auto, then the ladder from the top down.
        let levels: Vec<Option<u8>> = std::iter::once(None)
            .chain(wp_config::APTX_LEVELS.rev().map(Some))
            .collect();
        let level_selected = levels
            .iter()
            .position(|l| *l == cfg.max_level())
            .unwrap_or(0);
        let level_options: Vec<RadioItem> = levels
            .iter()
            .map(|l| RadioItem {
                label: match l {
                    None => "Auto (climb to the top)".into(),
                    Some(l) => format!(
                        "Level {l}{}",
                        match l {
                            7 => " (highest)",
                            2 => " (lowest)",
                            _ => "",
                        }
                    ),
                },
                enabled,
                ..Default::default()
            })
            .collect();
        let level_choices = levels.clone();
        vec![
            SubMenu {
                label: format!(
                    "aptX Adaptive bitrate cap: {}",
                    cfg.max_level()
                        .map_or("auto".to_string(), |l| format!("level {l}"))
                ),
                icon_name: "audio-volume-high".into(),
                submenu: vec![RadioGroup {
                    selected: level_selected,
                    select: Box::new(move |this: &mut Self, i| {
                        let level = level_choices.get(i).copied().unwrap_or(None);
                        let _ = this.tx.send(Msg::AptxMaxLevel { level });
                    }),
                    options: level_options,
                }
                .into()],
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: format!(
                    "aptX Adaptive timing: {}{}",
                    cfg.effective_timing(address, self.aptx_overrides_honoured)
                        .label(),
                    if self.aptx_overrides_honoured {
                        ""
                    } else {
                        " (global until overlay)"
                    }
                ),
                icon_name: "preferences-system".into(),
                submenu: vec![RadioGroup {
                    selected,
                    select: Box::new(move |this: &mut Self, i| {
                        let timing = timings.get(i).copied().unwrap_or(None);
                        let _ = this.tx.send(Msg::AptxTiming {
                            address: addr.clone(),
                            timing,
                        });
                    }),
                    options: options
                        .iter()
                        .map(|(_, l)| RadioItem {
                            label: l.clone(),
                            enabled,
                            ..Default::default()
                        })
                        .collect(),
                }
                .into()],
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if active {
                    "Apply aptX settings (disabled: audio active)".into()
                } else {
                    "Apply aptX settings (restarts WirePlumber, reconnects)".into()
                },
                icon_name: "system-reboot".into(),
                enabled: !active && enabled,
                activate: Box::new(move |this: &mut Self| {
                    let _ = this.tx.send(Msg::AptxApply {
                        address: addr2.clone(),
                    });
                }),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn vendor_items(&self, address: &str, vs: &VendorStatus) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        let enabled = !self.busy;
        let mut items: Vec<ksni::MenuItem<Self>> = Vec::new();
        let send = |addr: String, cmd: VendorCommand| -> Box<dyn Fn(&mut Self) + Send> {
            Box::new(move |this: &mut Self| {
                let _ = this.tx.send(Msg::Vendor {
                    address: addr.clone(),
                    cmd: cmd.clone(),
                });
            })
        };

        if !vs.modes.is_empty() {
            let idxs: Vec<u8> = vs.modes.iter().map(|m| m.idx).collect();
            let addr = address.to_string();
            items.push(
                SubMenu {
                    label: format!(
                        "Mode: {}",
                        vs.mode_name().map(vendor::capitalize).unwrap_or_else(|| {
                            if vs.mode_custom {
                                "Custom".into()
                            } else {
                                "?".into()
                            }
                        })
                    ),
                    icon_name: "audio-headphones".into(),
                    submenu: vec![RadioGroup {
                        selected: vs
                            .mode_idx
                            .and_then(|i| idxs.iter().position(|x| *x == i))
                            .unwrap_or(usize::MAX),
                        select: Box::new(move |this: &mut Self, i| {
                            if let Some(idx) = idxs.get(i) {
                                let _ = this.tx.send(Msg::Vendor {
                                    address: addr.clone(),
                                    cmd: VendorCommand::SetMode(*idx),
                                });
                            }
                        }),
                        options: vs
                            .modes
                            .iter()
                            .map(|m| RadioItem {
                                label: if m.preset {
                                    vendor::capitalize(&m.name)
                                } else {
                                    m.name.clone()
                                },
                                enabled,
                                ..Default::default()
                            })
                            .collect(),
                    }
                    .into()],
                    ..Default::default()
                }
                .into(),
            );
        }

        if let Some(cnc) = vs.cnc {
            let max = vs.cnc_max;
            let addr = address.to_string();
            items.push(
                SubMenu {
                    label: format!("Noise cancelling: {}/{max}", vs.anc_strength().unwrap_or(0)),
                    icon_name: "audio-volume-muted".into(),
                    submenu: vec![RadioGroup {
                        selected: cnc.min(max) as usize,
                        select: Box::new(move |this: &mut Self, i| {
                            let _ = this.tx.send(Msg::Vendor {
                                address: addr.clone(),
                                cmd: VendorCommand::SetCnc(i as u8),
                            });
                        }),
                        options: (0..=max)
                            .map(|c| RadioItem {
                                label: match c {
                                    0 => format!("{max} (max)"),
                                    c if c == max => "0 (ambient)".to_string(),
                                    c => (max - c).to_string(),
                                },
                                enabled,
                                ..Default::default()
                            })
                            .collect(),
                    }
                    .into()],
                    ..Default::default()
                }
                .into(),
            );
        }

        if let Some(sp) = vs.spatial {
            let addr = address.to_string();
            items.push(
                SubMenu {
                    label: format!("Spatial audio: {}", vendor::spatial_name(sp)),
                    submenu: vec![RadioGroup {
                        selected: sp.min(2) as usize,
                        select: Box::new(move |this: &mut Self, i| {
                            let _ = this.tx.send(Msg::Vendor {
                                address: addr.clone(),
                                cmd: VendorCommand::SetSpatial(i as u8),
                            });
                        }),
                        options: ["Off", "Room", "Head tracked"]
                            .iter()
                            .map(|l| RadioItem {
                                label: l.to_string(),
                                enabled,
                                ..Default::default()
                            })
                            .collect(),
                    }
                    .into()],
                    ..Default::default()
                }
                .into(),
            );
        }

        if let Some(st) = vs.sidetone {
            let addr = address.to_string();
            // menu order off, low, medium, high <-> device values 0, 3, 2, 1
            let values = [0u8, 3, 2, 1];
            items.push(
                SubMenu {
                    label: format!("Sidetone: {}", vendor::sidetone_name(st)),
                    submenu: vec![RadioGroup {
                        selected: values.iter().position(|v| *v == st).unwrap_or(0),
                        select: Box::new(move |this: &mut Self, i| {
                            let _ = this.tx.send(Msg::Vendor {
                                address: addr.clone(),
                                cmd: VendorCommand::SetSidetone(values[i.min(3)]),
                            });
                        }),
                        options: ["Off", "Low", "Medium", "High"]
                            .iter()
                            .map(|l| RadioItem {
                                label: l.to_string(),
                                enabled,
                                ..Default::default()
                            })
                            .collect(),
                    }
                    .into()],
                    ..Default::default()
                }
                .into(),
            );
        }

        type Toggle = (&'static str, Option<bool>, fn(bool) -> VendorCommand);
        let toggles: [Toggle; 4] = [
            ("ANC enabled", vs.anc_on, VendorCommand::SetAnc),
            ("Wind block", vs.wind_block, VendorCommand::SetWind),
            ("Multipoint", vs.multipoint, VendorCommand::SetMultipoint),
            (
                "Auto-pause on removal",
                vs.auto_pause,
                VendorCommand::SetAutoPause,
            ),
        ];
        for (label, value, mk) in toggles {
            let Some(checked) = value else { continue };
            items.push(
                CheckmarkItem {
                    label: label.into(),
                    checked,
                    enabled,
                    activate: send(address.to_string(), mk(!checked)),
                    ..Default::default()
                }
                .into(),
            );
        }
        if !vs.parts.is_empty() {
            items.insert(
                0,
                StandardItem {
                    label: format!(
                        "Battery: {}",
                        vs.parts
                            .iter()
                            .map(vendor::BatteryPart::render)
                            .collect::<Vec<_>>()
                            .join(" · ")
                    ),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        // The vendor's own long tail of settings: one submenu per group.
        let mut groups: Vec<&str> = Vec::new();
        for s in &vs.settings {
            if !groups.contains(&s.group.as_str()) {
                groups.push(&s.group);
            }
        }
        for g in groups {
            let submenu = vs
                .settings
                .iter()
                .filter(|s| s.group == g)
                .map(|s| self.setting_item(address, s, enabled))
                .collect();
            items.push(
                SubMenu {
                    label: g.to_string(),
                    submenu,
                    ..Default::default()
                }
                .into(),
            );
        }
        if !vs.firmware.is_empty() {
            items.push(
                StandardItem {
                    label: format!("Firmware {}", vs.firmware),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        items
    }

    /// One generic setting as a menu entry: a checkmark, a radio submenu, or
    /// a plain line when it is read-only.
    fn setting_item(
        &self,
        address: &str,
        s: &vendor::Setting,
        enabled: bool,
    ) -> ksni::MenuItem<Self> {
        use ksni::menu::*;
        use vendor::{SettingKind, SettingValue};
        let enabled = enabled && s.writable;
        let addr = address.to_string();
        let key = s.key.clone();
        let set = move |this: &mut Self, value: String| {
            let _ = this.tx.send(Msg::Vendor {
                address: addr.clone(),
                cmd: VendorCommand::Set {
                    key: key.clone(),
                    value,
                },
            });
        };
        let label = format!("{}: {}", s.label, s.display());
        match &s.kind {
            SettingKind::Toggle => {
                let checked = s.as_bool().unwrap_or(false);
                CheckmarkItem {
                    label: s.label.clone(),
                    checked,
                    enabled,
                    activate: Box::new(move |this: &mut Self| {
                        set(this, vendor::onoff(!checked).to_string())
                    }),
                    ..Default::default()
                }
                .into()
            }
            SettingKind::Choice { options } => {
                let values: Vec<String> = options.iter().map(|o| o.value.clone()).collect();
                let current = match &s.value {
                    SettingValue::Text(v) => values.iter().position(|x| x == v),
                    _ => None,
                };
                SubMenu {
                    label,
                    submenu: vec![RadioGroup {
                        selected: current.unwrap_or(usize::MAX),
                        select: Box::new(move |this: &mut Self, i| {
                            if let Some(v) = values.get(i) {
                                set(this, v.clone());
                            }
                        }),
                        options: options
                            .iter()
                            .map(|o| RadioItem {
                                label: o.label.clone(),
                                enabled,
                                ..Default::default()
                            })
                            .collect(),
                    }
                    .into()],
                    ..Default::default()
                }
                .into()
            }
            SettingKind::Range { min, max } => {
                let steps = range_steps(*min, *max);
                let current = match s.value {
                    SettingValue::Int(v) => steps
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, x)| (**x - v).abs())
                        .map(|(i, _)| i),
                    _ => None,
                };
                let values = steps.clone();
                SubMenu {
                    label,
                    submenu: vec![RadioGroup {
                        selected: current.unwrap_or(usize::MAX),
                        select: Box::new(move |this: &mut Self, i| {
                            if let Some(v) = values.get(i) {
                                set(this, v.to_string());
                            }
                        }),
                        options: steps
                            .iter()
                            .map(|v| RadioItem {
                                label: v.to_string(),
                                enabled,
                                ..Default::default()
                            })
                            .collect(),
                    }
                    .into()],
                    ..Default::default()
                }
                .into()
            }
            SettingKind::Flags { options } => {
                let on: Vec<String> = match &s.value {
                    SettingValue::List(l) => l.clone(),
                    _ => Vec::new(),
                };
                let set = std::sync::Arc::new(set);
                let submenu = options
                    .iter()
                    .map(|o| {
                        let checked = on.contains(&o.value);
                        let mut next: Vec<String> =
                            on.iter().filter(|v| **v != o.value).cloned().collect();
                        if !checked {
                            next.push(o.value.clone());
                        }
                        let set = set.clone();
                        CheckmarkItem {
                            label: o.label.clone(),
                            checked,
                            enabled,
                            activate: Box::new(move |this: &mut Self| set(this, next.join(","))),
                            ..Default::default()
                        }
                        .into()
                    })
                    .collect();
                SubMenu {
                    label,
                    submenu,
                    ..Default::default()
                }
                .into()
            }
            SettingKind::Text | SettingKind::Info => StandardItem {
                label,
                enabled: false,
                ..Default::default()
            }
            .into(),
        }
    }

    fn finding_menu(&self, f: &Finding) -> ksni::MenuItem<Self> {
        use ksni::menu::*;
        let active = self.audio_active();
        let mut items: Vec<ksni::MenuItem<Self>> = vec![StandardItem {
            label: crate::model::truncate(&f.detail, 90),
            enabled: false,
            ..Default::default()
        }
        .into()];
        for fix in &f.fixes {
            let action = fix.action.clone();
            let (label, enabled) = match &action {
                Action::Manual { command } => (format!("Manual: {command}"), false),
                a if a.disruptive() => (
                    format!(
                        "{}{}",
                        fix.label,
                        if active {
                            " (disabled: audio active)"
                        } else {
                            " (drops audio)"
                        }
                    ),
                    !active && !self.busy,
                ),
                _ => (fix.label.clone(), !self.busy),
            };
            items.push(
                StandardItem {
                    label,
                    enabled,
                    icon_name: "dialog-ok-apply".into(),
                    activate: Box::new(move |this: &mut Self| {
                        let _ = this.tx.send(Msg::Apply(action.clone()));
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        SubMenu {
            label: format!("[{}] {}", f.severity.glyph(), f.summary),
            icon_name: match f.severity {
                Severity::Error => "dialog-error",
                Severity::Warning => "dialog-warning",
                Severity::Info => "dialog-information",
            }
            .into(),
            submenu: items,
            ..Default::default()
        }
        .into()
    }
}

fn profile_label(p: &pw::Profile) -> String {
    let kind = if p.is_a2dp() {
        "Music"
    } else if p.is_headset() {
        "Call (mic)"
    } else {
        &p.name
    };
    match p.codec() {
        Some(c) => format!("{kind} · {c}"),
        None => kind.to_string(),
    }
}

impl ksni::Tray for State {
    /// With the `hud` feature a left click toggles the HUD window (`activate`);
    /// without it there is nothing but the menu to show, so the host opens
    /// the menu on a left click (`ItemIsMenu`).
    const MENU_ON_ACTIVATE: bool = !cfg!(feature = "hud");

    fn id(&self) -> String {
        env!("CARGO_PKG_NAME").into()
    }
    fn title(&self) -> String {
        "Bluetooth audio".into()
    }
    fn activate(&mut self, x: i32, y: i32) {
        let _ = self.tx.send(Msg::ToggleHud {
            at: (x != 0 || y != 0).then_some((x, y)),
        });
    }
    fn icon_name(&self) -> String {
        match self
            .snap
            .as_ref()
            .map(|s| s.connected().count())
            .unwrap_or(0)
        {
            0 => "audio-headset-symbolic".into(),
            _ => "audio-headset".into(),
        }
    }
    fn status(&self) -> ksni::Status {
        if self.findings.iter().any(|f| f.severity == Severity::Error) {
            ksni::Status::NeedsAttention
        } else {
            ksni::Status::Active
        }
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        let description = match &self.snap {
            None => "collecting…".into(),
            Some(s) => {
                let mut lines: Vec<String> = s
                    .connected()
                    .map(|h| format!("{}: {}", h.alias, h.short_status()))
                    .collect();
                if lines.is_empty() {
                    lines.push("no headset connected".into());
                }
                if !self.findings.is_empty() {
                    lines.push(format!("{} issue(s)", self.findings.len()));
                }
                lines.join("\n")
            }
        };
        ksni::ToolTip {
            title: "btaudioctl".into(),
            description,
            ..Default::default()
        }
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        let mut items: Vec<ksni::MenuItem<Self>> = Vec::new();
        match &self.snap {
            None => items.push(
                StandardItem {
                    label: "Collecting…".into(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            ),
            Some(s) => {
                let mut any = false;
                for h in s.connected() {
                    any = true;
                    items.push(self.headset_menu(h));
                }
                if !any {
                    items.push(
                        StandardItem {
                            label: "No headset connected".into(),
                            enabled: false,
                            ..Default::default()
                        }
                        .into(),
                    );
                }
                if s.audio_active() {
                    items.push(
                        StandardItem {
                            label: format!(
                                "Playing: {}",
                                crate::model::truncate(&s.active_streams_summary(), 60)
                            ),
                            icon_name: "media-playback-start".into(),
                            enabled: false,
                            ..Default::default()
                        }
                        .into(),
                    );
                }
            }
        }
        if !self.findings.is_empty() {
            items.push(MenuItem::Separator);
            for f in &self.findings {
                items.push(self.finding_menu(f));
            }
        }
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Refresh".into(),
                icon_name: "view-refresh".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(Msg::Refresh);
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(Msg::Quit);
                }),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

/// What the tray menu and the HUD both show: one copy per refresh.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shared {
    pub snap: Option<Snapshot>,
    pub findings: Vec<Finding>,
    pub aptx: Option<wp_config::AptxConfig>,
    pub aptx_overrides_honoured: bool,
    pub vendor: HashMap<String, VendorStatus>,
}

/// The tray's working half: refreshes the picture of the stack, keeps the vendor
/// control sessions, and carries out menu actions. Driven by [`run`] (a plain tokio
/// loop) or by the HUD's iced daemon, which shows the same [`Shared`] data in a window.
pub(crate) struct Engine {
    handle: ksni::Handle<State>,
    sessions: HashMap<String, Box<dyn VendorControl>>,
    last_vendor: HashMap<String, Instant>,
    pub shared: Shared,
}

/// What the driver should do after an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Continue,
    ToggleHud,
    Quit,
}

/// Builds the tray icon and its engine. The receiver carries menu activations.
pub(crate) async fn start() -> Result<(Engine, UnboundedReceiver<Msg>)> {
    let (tx, rx) = unbounded_channel();
    let state = State {
        snap: None,
        aptx: None,
        aptx_overrides_honoured: false,
        findings: Vec::new(),
        vendor: HashMap::new(),
        busy: false,
        tx,
    };
    let handle = state.spawn().await?;
    Ok((
        Engine {
            handle,
            sessions: HashMap::new(),
            last_vendor: HashMap::new(),
            shared: Shared::default(),
        },
        rx,
    ))
}

impl Engine {
    pub async fn set_busy(&self, busy: bool) {
        self.handle.update(|t: &mut State| t.busy = busy).await;
    }

    pub async fn shutdown(self) {
        self.handle.shutdown().await;
    }

    /// Carries out one menu action. The caller refreshes afterwards.
    pub async fn handle(&mut self, msg: Msg) -> Result<Flow> {
        let mut force_vendor = false;
        let result: Result<()> = match msg {
            Msg::SetProfile { card, profile } => pw::set_card_profile(&card, &profile).await,
            Msg::SetDefault { sink, source } => {
                pw::set_defaults(sink.as_deref(), source.as_deref()).await
            }
            Msg::Reconnect { address } => bluez::reconnect(&address).await,
            Msg::Connect { address } => autoconnect::connect(&address).await,
            Msg::Disconnect { address } => {
                async {
                    let prefs = autoconnect::Prefs::load()?;
                    autoconnect::disconnect(&prefs, &address).await
                }
                .await
            }
            Msg::AutoConnect { address, on } => {
                async {
                    let mut prefs = autoconnect::Prefs::load()?;
                    prefs.set_auto_connect(&address, on);
                    prefs.save()?;
                    if let Ok(mut snap) = Snapshot::capture().await {
                        snap.apply_prefs(&prefs);
                        autoconnect::reconcile(&snap).await?;
                    }
                    Ok(())
                }
                .await
            }
            Msg::Apply(action) => doctor::apply_action(&action).await,
            Msg::Vendor { address, cmd } => {
                force_vendor = true;
                self.vendor_apply(&address, cmd).await
            }
            Msg::AptxTiming { address, timing } => {
                async {
                    let mut cfg = wp_config::AptxConfig::load()?.unwrap_or_default();
                    cfg.set_override(&address, timing);
                    if !wp_config::aptx_overrides_honoured() {
                        if let Some(t) = timing {
                            cfg.set_default_timing(t);
                        }
                    }
                    cfg.save().await
                }
                .await
            }
            Msg::AptxMaxLevel { level } => {
                async {
                    let mut cfg = wp_config::AptxConfig::load()?.unwrap_or_default();
                    cfg.set_max_level(&level.map_or("auto".to_string(), |l| l.to_string()))?;
                    cfg.save().await
                }
                .await
            }
            Msg::AptxAdaptation { on } => {
                async {
                    let mut cfg = wp_config::AptxConfig::load()?.unwrap_or_default();
                    cfg.set_adaptation(on);
                    cfg.save().await
                }
                .await
            }
            Msg::AptxTtp { sink } => {
                async {
                    let mut cfg = wp_config::AptxConfig::load()?.unwrap_or_default();
                    cfg.set_ttp(if sink { "sink" } else { "default" })?;
                    cfg.save().await
                }
                .await
            }
            Msg::AptxApply { address } => {
                async {
                    doctor::apply_action(&Action::RestartWirePlumber).await?;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    bluez::reconnect(&address).await
                }
                .await
            }
            Msg::Refresh => {
                force_vendor = true;
                Ok(())
            }
            Msg::ToggleHud { .. } => return Ok(Flow::ToggleHud),
            Msg::Quit => return Ok(Flow::Quit),
        };
        result?;
        if force_vendor {
            self.last_vendor.clear();
        }
        Ok(Flow::Continue)
    }

    pub async fn refresh(&mut self, force_vendor: bool) {
        let (snap, findings) = match Snapshot::capture().await {
            Ok(s) => {
                // Keep BlueZ's Blocked flag in step with the auto-connect choices
                // (re-block a headset the user connected by hand once it drops).
                match autoconnect::reconcile(&s).await {
                    Ok(changes) => {
                        for d in changes {
                            tracing::info!(
                                "{}: {}",
                                d.label,
                                if d.blocked {
                                    "blocked (auto-connect off)"
                                } else {
                                    "unblocked"
                                }
                            );
                        }
                    }
                    Err(e) => tracing::warn!("auto-connect reconcile failed: {e:#}"),
                }
                let f = doctor::run(&s);
                (Some(s), f)
            }
            Err(e) => {
                tracing::warn!("snapshot failed: {e:#}");
                (None, Vec::new())
            }
        };
        let targets: Vec<(String, vendor::VendorKind, Option<u16>)> = snap
            .as_ref()
            .map(|s| {
                s.connected()
                    .filter_map(|h| h.control.map(|k| (h.address.clone(), k, h.product_id())))
                    .collect()
            })
            .unwrap_or_default();
        // Drop sessions for devices that went away.
        self.sessions
            .retain(|a, _| targets.iter().any(|(t, _, _)| t == a));
        let aptx = wp_config::AptxConfig::load().unwrap_or_default();
        let honoured = wp_config::aptx_overrides_honoured();
        self.shared.snap = snap;
        self.shared.findings = findings;
        self.shared.aptx = aptx;
        self.shared.aptx_overrides_honoured = honoured;
        self.shared
            .vendor
            .retain(|a, _| targets.iter().any(|(t, _, _)| t == a));
        self.push().await;
        for (address, kind, pid) in targets {
            let due = self
                .last_vendor
                .get(&address)
                .map(|t| t.elapsed() >= VENDOR_REFRESH)
                .unwrap_or(true);
            if !(force_vendor || due) {
                continue;
            }
            match self.vendor_status(&address, kind, pid).await {
                Ok(st) => {
                    self.last_vendor.insert(address.clone(), Instant::now());
                    self.shared.vendor.insert(address.clone(), st);
                    self.push().await;
                }
                Err(e) => {
                    tracing::warn!("{} controls unavailable: {e:#}", kind.label());
                    self.sessions.remove(&address);
                    self.last_vendor.insert(address.clone(), Instant::now());
                    self.shared.vendor.remove(&address);
                    self.push().await;
                }
            }
        }
    }

    /// Copies the shared picture into the tray menu's state.
    async fn push(&self) {
        let shared = self.shared.clone();
        self.handle
            .update(move |t: &mut State| {
                t.snap = shared.snap;
                t.findings = shared.findings;
                t.aptx = shared.aptx;
                t.aptx_overrides_honoured = shared.aptx_overrides_honoured;
                t.vendor = shared.vendor;
            })
            .await;
    }

    async fn session(
        &mut self,
        address: &str,
        kind: vendor::VendorKind,
        pid: Option<u16>,
    ) -> Result<Box<dyn VendorControl>> {
        if let Some(s) = self.sessions.remove(address) {
            return Ok(s);
        }
        let addr = address.to_string();
        tokio::task::spawn_blocking(move || vendor::open(kind, &addr, pid)).await?
    }

    async fn vendor_status(
        &mut self,
        address: &str,
        kind: vendor::VendorKind,
        pid: Option<u16>,
    ) -> Result<VendorStatus> {
        let mut s = self.session(address, kind, pid).await?;
        let (s, r) = tokio::task::spawn_blocking(move || {
            let r = s.status();
            (s, r)
        })
        .await?;
        if r.is_ok() {
            self.sessions.insert(address.to_string(), s);
        }
        r
    }

    async fn vendor_apply(&mut self, address: &str, cmd: VendorCommand) -> Result<()> {
        let (kind, pid) = {
            // Look the device up again so the product id is right.
            let snap = Snapshot::capture().await?;
            let h = snap.find(address)?;
            (
                h.control
                    .ok_or_else(|| anyhow::anyhow!("no control adapter"))?,
                h.product_id(),
            )
        };
        let mut s = self.session(address, kind, pid).await?;
        let (s, r) = tokio::task::spawn_blocking(move || {
            let r = s.apply(&cmd);
            (s, r)
        })
        .await?;
        if r.is_ok() {
            self.sessions.insert(address.to_string(), s);
        }
        r
    }
}

/// The tray without a HUD: a tokio loop over the engine.
#[allow(dead_code)]
pub async fn run(interval_secs: u64) -> Result<()> {
    let (mut engine, mut rx) = start().await?;
    engine.refresh(true).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs.max(1)));
    loop {
        tokio::select! {
            _ = ticker.tick() => engine.refresh(false).await,
            Some(msg) = rx.recv() => {
                engine.set_busy(true).await;
                let flow = match engine.handle(msg).await {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::error!("action failed: {e:#}");
                        Flow::Continue
                    }
                };
                match flow {
                    Flow::Quit => break,
                    Flow::ToggleHud => tracing::info!("no HUD in this build (feature `hud`)"),
                    Flow::Continue => {
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        engine.refresh(false).await;
                    }
                }
                engine.set_busy(false).await;
            }
        }
    }
    engine.shutdown().await;
    Ok(())
}

/// Menu steps for a numeric setting: every value when the span is small,
/// else ten even steps from min to max.
pub fn range_steps(min: i64, max: i64) -> Vec<i64> {
    let span = max - min;
    if span <= 12 {
        (min..=max).collect()
    } else {
        (0..=10).map(|k| min + span * k / 10).collect()
    }
}
