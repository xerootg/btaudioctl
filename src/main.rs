//! btaudioctl: a Bluetooth audio headset manager for Linux.
//!
//! The CLI, the tray and (later) the daemon all share one model: a
//! [`model::Snapshot`] joined from BlueZ (D-Bus) and PipeWire (`pw-dump`),
//! and a set of [`doctor`] checks that turn the snapshot into findings
//! with concrete, categorised fixes.

mod autoconnect;
mod bluez;
mod doctor;
#[cfg(feature = "hud")]
mod hud;
mod model;
mod pw;
mod stats;
mod tray;
mod vendor;
mod wp_config;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "btaudioctl", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show connected and paired Bluetooth audio devices.
    Status,
    /// Run health checks on the Bluetooth audio stack.
    Doctor {
        /// Apply every fix that cannot interrupt audio.
        #[arg(long)]
        fix: bool,
        /// Also apply fixes that drop audio (restart WirePlumber, reconnect
        /// devices). Refused while a stream is active unless --force.
        #[arg(long)]
        allow_disruptive: bool,
        /// Apply disruptive fixes even while audio is playing or a call is up.
        #[arg(long)]
        force: bool,
    },
    /// Run the tray icon (StatusNotifierItem; Plasma, and GNOME with AppIndicator).
    /// A click on the icon opens the HUD window.
    Tray {
        /// Seconds between refreshes.
        #[arg(long, default_value_t = 5)]
        interval: u64,
    },
    /// Open the HUD window on its own (with a tray icon while it is up).
    #[cfg(feature = "hud")]
    Hud {
        /// Page to open on: devices | stats | aptx.
        #[arg(long)]
        page: Option<String>,
    },
    /// Switch a device's card profile (e.g. a2dp-sink, headset-head-unit).
    Profile { device: String, profile: String },
    /// Make a device the default output and input.
    Default { device: String },
    /// Connect a paired device now (lifts an auto-connect block for this session).
    Connect { device: String },
    /// Disconnect a device (drops audio); re-blocks it if its auto-connect is off.
    Disconnect {
        device: String,
        #[arg(long)]
        force: bool,
    },
    /// Whether a headset may connect on its own when it is in range: show, or set on | off.
    /// Off refuses its connection attempts at the host (BlueZ `Blocked`) until you connect it yourself.
    Autoconnect {
        device: Option<String>,
        state: Option<String>,
    },
    /// Disconnect and reconnect a device (drops audio).
    Reconnect {
        device: String,
        #[arg(long)]
        force: bool,
    },
    /// Show which A2DP codecs a device offers and which this host can use.
    Codecs { device: String },
    /// Switch the active A2DP codec (aac, aptx_adaptive, sbc_xq, ...); without a name, list them.
    Codec {
        device: String,
        name: Option<String>,
    },
    /// aptX Adaptive plugin settings (contrib/aptx-adaptive): show, or change one knob.
    /// Changes take effect after --apply (restarts WirePlumber and reconnects headsets).
    Aptx {
        #[command(subcommand)]
        knob: Option<AptxKnob>,
        /// Restart WirePlumber and reconnect connected headsets now (drops audio).
        #[arg(long)]
        apply: bool,
        /// Apply even while audio is playing or a call is up.
        #[arg(long)]
        force: bool,
    },
    /// Link and stream statistics for a headset: codec, bitrate level and its history,
    /// transport delay, PipeWire timing and xruns, HCI counters.
    Stats {
        device: String,
        #[arg(long)]
        json: bool,
    },
    /// Dump the joined BlueZ + PipeWire snapshot as JSON.
    Json,
    /// Vendor settings (battery, mode, ANC, EQ, ...) read over the control channel.
    Vendor {
        device: String,
        /// Print every protocol frame the headset sends, decoded as far as
        /// known, with raw bytes (for reverse engineering).
        #[arg(long)]
        dump: bool,
    },
    /// Show or set the listening mode (e.g. quiet, aware, immersion, cinema, or a custom profile).
    Mode {
        device: String,
        name: Option<String>,
    },
    /// Show or set noise cancelling strength: 0 (off, ambient) to 10 (max).
    Anc { device: String, level: Option<u8> },
    /// Spatial audio: off, room or head.
    Spatial { device: String, mode: String },
    /// Sidetone (hearing your own voice on calls): off, low, medium, high.
    Sidetone { device: String, level: String },
    /// Set any other vendor setting by key (`btaudioctl vendor <device>` lists
    /// them with their current values). Without a value, shows what the key takes.
    Set {
        device: String,
        key: String,
        value: Option<String>,
    },
    /// Toggle a switch: wind, anc, multipoint or autopause.
    Toggle {
        device: String,
        switch: String,
        state: String,
    },
    /// Three-band EQ, each -10..=10.
    Eq {
        device: String,
        bass: i8,
        mid: i8,
        treble: i8,
    },
    /// Set a single equalizer band by id (e.g. bass, mid, treble, or 0..9 for 10-band DACs).
    EqBand {
        device: String,
        band: String,
        #[arg(allow_hyphen_values = true)]
        db: f32,
    },
    /// Print Markdown documentation for all supported audio device protocols.
    Protocols,
}

#[derive(Subcommand)]
enum AptxKnob {
    /// Transport timing for one headset: source (ST0, what a Snapdragon phone sends),
    /// host, or default (follow the global setting). Wrong one: silence, static or link drops.
    Timing { device: String, timing: String },
    /// Global timing for headsets without an override: source | host.
    DefaultTiming { timing: String },
    /// Default profile: hq | ll | adaptive.
    Mode { mode: String },
    /// Ceiling on the bitrate ladder: auto | 2..7. Lower it when a link drops out at the top bitrates.
    MaxLevel { level: String },
    /// Step the bitrate down as soon as packets back up, and hold before climbing: on | off
    /// (off: only PipeWire's socket-full rule, as upstream).
    Adaptation { state: String },
    /// How long the bitrate stays down after a step down before it may climb: default | <ms> (0: no hold).
    ClimbHold { hold: String },
    /// Time-to-play targets sent to the headset: default (a phone's, HQ 200 ms) | sink (what it advertises).
    Ttp { source: String },
    /// HQ time-to-play target in ms, overriding either: default | 2..510. Longer buffers ride out more loss.
    TtpHq { ms: String },
    /// Start at the lowest bitrate and ramp up: on | off.
    StartLow { state: String },
    /// Encoder headroom in dB, 0..12.
    Headroom { db: String },
    /// Periodic drift/backlog line in the WirePlumber journal, for diagnosing silence or stutter: on | off.
    DriftLog { state: String },
}

/// Restart WirePlumber and reconnect every connected headset (or just `only`).
async fn restart_and_reconnect(
    snap: &model::Snapshot,
    only: Option<&str>,
    force: bool,
) -> Result<()> {
    if snap.audio_active() && !force {
        bail!(
            "audio is active ({}); applying would drop it. Pass --force to do it anyway.",
            snap.active_streams_summary()
        );
    }
    doctor::apply_action(&doctor::Action::RestartWirePlumber).await?;
    println!("restarted WirePlumber");
    for h in snap.connected() {
        if only.is_some_and(|a| !a.eq_ignore_ascii_case(&h.address)) {
            continue;
        }
        bluez::reconnect(&h.address).await?;
        println!("reconnected {}", h.label());
    }
    Ok(())
}

async fn with_vendor<R: Send + 'static>(
    device: &str,
    f: impl FnOnce(&mut dyn vendor::VendorControl) -> Result<R> + Send + 'static,
) -> Result<R> {
    let snap = model::Snapshot::capture().await?;
    let hs = snap.find(device)?;
    let kind = hs
        .control
        .with_context(|| format!("{} has no supported control protocol", hs.label()))?;
    if !hs.connected {
        bail!("{} is not connected", hs.label());
    }
    let (address, pid) = (hs.address.clone(), hs.product_id());
    tokio::task::spawn_blocking(move || {
        let mut s = vendor::open(kind, &address, pid)?;
        f(s.as_mut())
    })
    .await?
}

fn parse_onoff(s: &str) -> Result<bool> {
    match s {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => bail!("expected on or off, got '{s}'"),
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    // The HUD's window system wants the main thread, so it builds its own runtime.
    #[cfg(feature = "hud")]
    match &cli.cmd {
        Cmd::Tray { interval } => return hud::run(*interval, false, None),
        Cmd::Hud { page } => return hud::run(3, true, page.as_deref()),
        _ => {}
    }
    tokio::runtime::Runtime::new()?.block_on(async_main(cli))
}

async fn async_main(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Status => {
            let snap = model::Snapshot::capture().await?;
            print!("{}", snap.render_status());
        }
        Cmd::Doctor {
            fix,
            allow_disruptive,
            force,
        } => {
            let snap = model::Snapshot::capture().await?;
            let findings = doctor::run(&snap);
            print!("{}", doctor::render(&findings, &snap));
            if fix || allow_disruptive {
                let report = doctor::apply(&snap, &findings, allow_disruptive, force).await?;
                print!("{report}");
            }
            if findings
                .iter()
                .any(|f| f.severity >= doctor::Severity::Warning)
                && !fix
            {
                std::process::exit(1);
            }
        }
        #[cfg(not(feature = "hud"))]
        Cmd::Tray { interval } => tray::run(interval).await?,
        #[cfg(feature = "hud")]
        Cmd::Tray { .. } | Cmd::Hud { .. } => unreachable!("handled in main"),
        Cmd::Profile { device, profile } => {
            let snap = model::Snapshot::capture().await?;
            let hs = snap.find(&device)?;
            let card = hs
                .card
                .as_ref()
                .with_context(|| format!("{} has no PipeWire card (not connected?)", hs.label()))?;
            let p = card
                .profiles
                .iter()
                .find(|p| p.name == profile || p.name.starts_with(&profile))
                .with_context(|| {
                    format!(
                        "no profile '{profile}' on {}; available: {}",
                        hs.label(),
                        card.profiles
                            .iter()
                            .map(|p| p.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })?;
            pw::set_card_profile(&card.name, &p.name).await?;
            println!("{} -> {} ({})", hs.label(), p.name, p.description);
        }
        Cmd::Default { device } => {
            let snap = model::Snapshot::capture().await?;
            let hs = snap.find(&device)?;
            let (sink, source) = (hs.sink_name(), hs.source_name());
            if sink.is_none() && source.is_none() {
                bail!("{} has no audio nodes right now", hs.label());
            }
            pw::set_defaults(sink.as_deref(), source.as_deref()).await?;
            println!(
                "default sink={} source={}",
                sink.unwrap_or_default(),
                source.unwrap_or_default()
            );
        }
        Cmd::Connect { device } => {
            let snap = model::Snapshot::capture().await?;
            let hs = snap.find(&device)?;
            if hs.connected {
                println!("{} is already connected", hs.label());
            } else {
                autoconnect::connect(&hs.address).await?;
                println!("connected {}", hs.label());
            }
        }
        Cmd::Disconnect { device, force } => {
            let snap = model::Snapshot::capture().await?;
            let hs = snap.find(&device)?;
            if snap.audio_active() && !force {
                bail!(
                    "audio is active ({}); disconnecting would drop it. Pass --force to do it anyway.",
                    snap.active_streams_summary()
                );
            }
            let prefs = autoconnect::Prefs::load()?;
            autoconnect::disconnect(&prefs, &hs.address).await?;
            println!(
                "disconnected {}{}",
                hs.label(),
                if prefs.auto_connect(&hs.address) {
                    ""
                } else {
                    " (blocked until you connect it again)"
                }
            );
        }
        Cmd::Autoconnect { device, state } => {
            let mut snap = model::Snapshot::capture().await?;
            let mut prefs = autoconnect::Prefs::load()?;
            if let Some(device) = device {
                let hs = snap.find(&device)?.clone();
                if let Some(state) = state {
                    prefs.set_auto_connect(&hs.address, parse_onoff(&state)?);
                    prefs.save()?;
                    snap.apply_prefs(&prefs);
                    for d in autoconnect::reconcile(&snap).await? {
                        println!(
                            "{}: {}",
                            d.label,
                            if d.blocked { "blocked" } else { "unblocked" }
                        );
                    }
                }
                let on = prefs.auto_connect(&hs.address);
                println!(
                    "{}: auto-connect {}{}",
                    hs.label(),
                    if on { "on" } else { "off" },
                    if !on && hs.connected {
                        " (takes effect when it disconnects)"
                    } else {
                        ""
                    }
                );
            } else {
                for h in &snap.headsets {
                    println!(
                        "{:<28} auto-connect {}{}",
                        h.label(),
                        if h.auto_connect { "on" } else { "off" },
                        if h.blocked { "  (blocked now)" } else { "" }
                    );
                }
            }
        }
        Cmd::Reconnect { device, force } => {
            let snap = model::Snapshot::capture().await?;
            let hs = snap.find(&device)?;
            if snap.audio_active() && !force {
                bail!(
                    "audio is active ({}); reconnecting would drop it. Pass --force to do it anyway.",
                    snap.active_streams_summary()
                );
            }
            bluez::reconnect(&hs.address).await?;
            println!("reconnected {}", hs.label());
        }
        Cmd::Codecs { device } => {
            let snap = model::Snapshot::capture().await?;
            let hs = snap.find(&device)?;
            print!("{}", hs.render_codecs(&snap.host));
        }
        Cmd::Codec { device, name } => {
            let snap = model::Snapshot::capture().await?;
            let hs = snap.find(&device)?;
            let card = hs
                .card
                .as_ref()
                .with_context(|| format!("{} has no PipeWire card (not connected?)", hs.label()))?;
            // PipeWire exposes one A2DP profile per usable codec; switching
            // profile is the codec switch (no reconnect, ~1 s gap).
            let choices = hs.codec_choices();
            let Some(name) = name else {
                for c in &choices {
                    println!(
                        "{:<18} {}{}",
                        c.pw_name,
                        c.label,
                        if c.active { " <- active" } else { "" }
                    );
                }
                return Ok(());
            };
            let want = name.to_lowercase();
            let c = choices
                .iter()
                .find(|c| c.pw_name.to_lowercase() == want || c.label.to_lowercase() == want)
                .with_context(|| {
                    format!(
                        "no usable codec '{name}' on {}; available: {}",
                        hs.label(),
                        choices
                            .iter()
                            .map(|c| c.pw_name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })?;
            pw::set_card_profile(&card.name, &c.profile).await?;
            println!("{} -> {}", hs.label(), c.label);
        }
        Cmd::Aptx { knob, apply, force } => {
            use wp_config::{AptxConfig, Timing};
            let snap = model::Snapshot::capture().await?;
            let mut cfg = match AptxConfig::load()? {
                Some(c) => c,
                None => bail!(
                    "aptX Adaptive plugin is not installed for this user (no WirePlumber drop-in); run {}/install-user-plugin.sh",
                    wp_config::contrib_aptx_dir()
                ),
            };
            let honoured = wp_config::aptx_overrides_honoured();
            let mut only: Option<String> = None;
            let changed = match knob {
                None => false,
                Some(AptxKnob::Timing { device, timing }) => {
                    let hs = snap.find(&device)?;
                    let t = match timing.to_ascii_lowercase().as_str() {
                        "default" | "auto" => None,
                        s => Some(Timing::parse(s).with_context(|| {
                            format!("timing must be source, host or default, got '{s}'")
                        })?),
                    };
                    cfg.set_override(&hs.address, t);
                    if !honoured {
                        // Record the override for when the overlay arrives, but
                        // make the change take effect today via the default.
                        if let Some(t) = t {
                            cfg.set_default_timing(t);
                        }
                        println!("note: stock PipeWire does not pass the headset address to the plugin, so per-headset timing is applied as the default for every headset until the overlay packages are installed");
                    }
                    only = Some(hs.address.clone());
                    println!(
                        "{}: timing {}",
                        hs.label(),
                        cfg.effective_timing(&hs.address, honoured).label()
                    );
                    true
                }
                Some(AptxKnob::DefaultTiming { timing }) => {
                    let t = Timing::parse(&timing).with_context(|| {
                        format!("timing must be source or host, got '{timing}'")
                    })?;
                    cfg.set_default_timing(t);
                    true
                }
                Some(AptxKnob::Mode { mode }) => {
                    cfg.set_default_mode(&mode)?;
                    true
                }
                Some(AptxKnob::StartLow { state }) => {
                    cfg.set_start_low(parse_onoff(&state)?);
                    true
                }
                Some(AptxKnob::Headroom { db }) => {
                    cfg.set_headroom_db(&db)?;
                    true
                }
                Some(AptxKnob::DriftLog { state }) => {
                    cfg.set_drift_log(parse_onoff(&state)?);
                    true
                }
                Some(AptxKnob::MaxLevel { level }) => {
                    cfg.set_max_level(&level)?;
                    true
                }
                Some(AptxKnob::Adaptation { state }) => {
                    cfg.set_adaptation(parse_onoff(&state)?);
                    true
                }
                Some(AptxKnob::ClimbHold { hold }) => {
                    cfg.set_climb_hold_ms(&hold)?;
                    true
                }
                Some(AptxKnob::Ttp { source }) => {
                    cfg.set_ttp(&source)?;
                    true
                }
                Some(AptxKnob::TtpHq { ms }) => {
                    cfg.set_ttp_hq_ms(&ms)?;
                    true
                }
            };
            if changed {
                cfg.save().await?;
                println!(
                    "saved {}",
                    AptxConfig::dropin_path(wp_config::APTX_DROPIN_UNITS[0])
                        .unwrap_or_default()
                        .display()
                );
            }
            if apply {
                restart_and_reconnect(&snap, only.as_deref(), force).await?;
            } else {
                print!("{}", cfg.render_status(honoured));
                for h in snap.connected() {
                    if h.remote_codecs.iter().any(|c| {
                        c.pw_name
                            .as_deref()
                            .is_some_and(|n| n.starts_with("aptx_adaptive"))
                    }) {
                        println!(
                            "{}: timing {}",
                            h.label(),
                            cfg.effective_timing(&h.address, honoured).label()
                        );
                    }
                }
                if changed {
                    println!("not applied yet: run `btaudioctl aptx --apply` when no audio is playing (restarts WirePlumber, reconnects the headset)");
                }
            }
        }
        Cmd::Stats { device, json } => {
            let snap = model::Snapshot::capture().await?;
            let hs = snap.find(&device)?;
            let st = stats::Stats::gather(&snap, hs).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                print!("{}", st.render());
            }
        }
        Cmd::Json => {
            let snap = model::Snapshot::capture().await?;
            println!("{}", serde_json::to_string_pretty(&snap)?);
        }
        Cmd::Vendor { device, dump } => {
            if dump {
                for line in with_vendor(&device, |s| s.dump()).await? {
                    println!("{line}");
                }
            } else {
                let st = with_vendor(&device, |s| s.status()).await?;
                print!("{}", st.render());
            }
        }
        Cmd::Mode { device, name } => {
            let st = with_vendor(&device, move |s| {
                let st = s.status()?;
                let Some(name) = name else { return Ok(st) };
                let want = name.to_lowercase();
                let mode = st
                    .modes
                    .iter()
                    .find(|m| m.name.to_lowercase() == want || m.idx.to_string() == want)
                    .with_context(|| {
                        format!(
                            "no mode '{name}'; available: {}",
                            st.modes
                                .iter()
                                .map(|m| m.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })?;
                s.apply(&vendor::VendorCommand::SetMode(mode.idx))?;
                s.status()
            })
            .await?;
            println!(
                "mode: {}",
                st.mode_name()
                    .map(vendor::capitalize)
                    .unwrap_or_else(|| "unknown".into())
            );
        }
        Cmd::Anc { device, level } => {
            let st = with_vendor(&device, move |s| {
                if let Some(strength) = level {
                    let st = s.status()?;
                    if strength > st.cnc_max {
                        bail!("level must be 0..={}", st.cnc_max);
                    }
                    s.apply(&vendor::VendorCommand::SetCnc(st.cnc_max - strength))?;
                }
                s.status()
            })
            .await?;
            println!(
                "noise cancelling: {}/{} (ANC {}, wind block {})",
                st.anc_strength().unwrap_or(0),
                st.cnc_max,
                st.anc_on.map(vendor::onoff).unwrap_or("?"),
                st.wind_block.map(vendor::onoff).unwrap_or("?")
            );
        }
        Cmd::Spatial { device, mode } => {
            let v = vendor::spatial_value(&mode)
                .with_context(|| format!("spatial mode must be off, room or head, got '{mode}'"))?;
            with_vendor(&device, move |s| {
                s.apply(&vendor::VendorCommand::SetSpatial(v))
            })
            .await?;
            println!("spatial audio: {mode}");
        }
        Cmd::Sidetone { device, level } => {
            let v = vendor::sidetone_value(&level).with_context(|| {
                format!("sidetone must be off, low, medium or high, got '{level}'")
            })?;
            with_vendor(&device, move |s| {
                s.apply(&vendor::VendorCommand::SetSidetone(v))
            })
            .await?;
            println!("sidetone: {level}");
        }
        Cmd::Toggle {
            device,
            switch,
            state,
        } => {
            let on = parse_onoff(&state)?;
            let cmd = match switch.as_str() {
                "wind" => vendor::VendorCommand::SetWind(on),
                "anc" => vendor::VendorCommand::SetAnc(on),
                "multipoint" => vendor::VendorCommand::SetMultipoint(on),
                "autopause" | "auto-pause" => vendor::VendorCommand::SetAutoPause(on),
                other => bail!("unknown switch '{other}'; use wind, anc, multipoint or autopause"),
            };
            let desc = cmd.describe();
            with_vendor(&device, move |s| s.apply(&cmd)).await?;
            println!("{desc}");
        }
        Cmd::Set { device, key, value } => {
            let Some(value) = value else {
                let st = with_vendor(&device, |s| s.status()).await?;
                let s = st
                    .setting(&key)
                    .with_context(|| format!("{} reports no setting '{key}'", st.product))?;
                println!("{}: {}", s.label, s.display());
                println!("takes: {}", s.accepts());
                if let Some(n) = &s.note {
                    println!("note: {n}");
                }
                return Ok(());
            };
            let cmd = vendor::VendorCommand::Set {
                key: key.clone(),
                value,
            };
            let st = with_vendor(&device, move |s| {
                s.apply(&cmd)?;
                s.status()
            })
            .await?;
            match st.setting(&key) {
                Some(s) => println!("{}: {}", s.label, s.display()),
                None => println!("{key} set"),
            }
        }
        Cmd::Eq {
            device,
            bass,
            mid,
            treble,
        } => {
            with_vendor(&device, move |s| {
                s.apply(&vendor::VendorCommand::SetEq { bass, mid, treble })
            })
            .await?;
            println!("EQ bass {bass:+} mid {mid:+} treble {treble:+}");
        }
        Cmd::EqBand { device, band, db } => {
            let b = band.clone();
            with_vendor(&device, move |s| {
                s.apply(&vendor::VendorCommand::SetEqBand {
                    band_id: b,
                    value_db: db,
                })
            })
            .await?;
            println!("EQ {band} {db:+.1} dB");
        }
        Cmd::Protocols => {
            print!("{}", audiodev::all_protocols_markdown());
        }
    }
    Ok(())
}
