//! WirePlumber configuration that affects Bluetooth: the `bluez5.codecs`
//! allowlist and which codec plugins are installed.
//!
//! The important, non-obvious fact: `bluez5.codecs` filters *every* codec,
//! including the HFP/HSP call codecs (`cvsd`, `msbc`, `lc3_swb`, `lc3_a127`). A list that
//! only names A2DP codecs silently removes the headset profile, and with it
//! the microphone. SBC, CVSD and LC3 are mandatory and always enabled.

use anyhow::{Context, Result};
use regex::Regex;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// `lc3_a127` is LC3 at 24 kHz under HFP codec id 127, what AirPods (Pro 2 and
/// later) negotiate; without it in the allowlist PipeWire picks it and then fails
/// to create the transport ("failed to get HFP codec 127"), so there is no mic.
pub const HFP_CODECS: &[&str] = &["cvsd", "msbc", "lc3_swb", "lc3_a127"];
/// Codecs PipeWire enables regardless of `bluez5.codecs`.
pub const MANDATORY_CODECS: &[&str] = &["sbc", "cvsd", "lc3"];

#[derive(Debug, Clone, Serialize)]
pub struct CodecConfig {
    pub file: PathBuf,
    pub codecs: Vec<String>,
}

impl CodecConfig {
    pub fn allows(&self, codec: &str) -> bool {
        MANDATORY_CODECS.contains(&codec) || self.codecs.iter().any(|c| c == codec)
    }
    pub fn missing_hfp(&self) -> Vec<&'static str> {
        HFP_CODECS
            .iter()
            .copied()
            .filter(|c| !self.allows(c))
            .collect()
    }
}

fn config_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/wireplumber"),
        PathBuf::from("/etc/wireplumber"),
    ];
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    if let Some(x) = xdg {
        dirs.push(x.join("wireplumber"));
    }
    dirs
}

/// Every WirePlumber config file in load order (later overrides earlier).
fn config_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in config_dirs() {
        let main = dir.join("wireplumber.conf");
        if main.is_file() {
            files.push(main);
        }
        let d = dir.join("wireplumber.conf.d");
        if let Ok(rd) = std::fs::read_dir(&d) {
            let mut frags: Vec<PathBuf> = rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().map(|e| e == "conf").unwrap_or(false))
                .collect();
            frags.sort();
            files.extend(frags);
        }
    }
    files
}

fn codecs_re() -> Regex {
    Regex::new(r"(?m)^\s*bluez5\.codecs\s*=\s*\[([^\]]*)\]").unwrap()
}

pub fn parse_codecs(text: &str) -> Option<Vec<String>> {
    let caps = codecs_re().captures(text)?;
    Some(
        caps[1]
            .split(|c: char| c.is_whitespace() || c == ',' || c == '"')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
    )
}

/// The effective `bluez5.codecs` setting, if any file sets one.
pub fn effective_codec_config() -> Option<CodecConfig> {
    let mut found = None;
    for f in config_files() {
        if let Ok(text) = std::fs::read_to_string(&f) {
            if let Some(codecs) = parse_codecs(&text) {
                found = Some(CodecConfig { file: f, codecs });
            }
        }
    }
    found
}

/// Rewrite the `bluez5.codecs` array in `file`, keeping everything else.
/// A backup is written next to it first.
pub fn rewrite_codecs(file: &Path, codecs: &[String]) -> Result<()> {
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let new = rewrite_codecs_text(&text, codecs)?;
    let backup = file.with_extension("conf.bak-btaudioctl");
    std::fs::write(&backup, &text)
        .with_context(|| format!("writing backup {}", backup.display()))?;
    std::fs::write(file, new).with_context(|| format!("writing {}", file.display()))?;
    Ok(())
}

pub fn rewrite_codecs_text(text: &str, codecs: &[String]) -> Result<String> {
    let re = codecs_re();
    anyhow::ensure!(
        re.is_match(text),
        "no bluez5.codecs setting found to rewrite"
    );
    let list = codecs.join(" ");
    Ok(re
        .replace(text, |caps: &regex::Captures| {
            let whole = &caps[0];
            let head = &whole[..whole.find('[').unwrap()];
            format!("{head}[ {list} ]")
        })
        .into_owned())
}

const SYSTEM_SPA_DIRS: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu/spa-0.2",
    "/usr/lib/aarch64-linux-gnu/spa-0.2",
    "/usr/lib64/spa-0.2",
    "/usr/lib/spa-0.2",
];

/// Marker only present in a PipeWire bluez5 plugin built with the aptX
/// Adaptive codec ids (contrib/aptx-adaptive).
pub const APTX_HQ_MARKER: &[u8] = b"aptx_adaptive_hq";
/// Marker only present in a bluetoothd built with the AVDTP abort /
/// reconfiguration patch (contrib/aptx-adaptive).
pub const BLUETOOTHD_PATCH_MARKER: &[u8] = b"Restored previous configuration";

/// Does the file contain this byte string? Used to recognise patched builds
/// without depending on package metadata.
pub fn file_has(path: &Path, needle: &[u8]) -> bool {
    match std::fs::read(path) {
        Ok(data) => data.windows(needle.len()).any(|w| w == needle),
        Err(_) => false,
    }
}

/// Value of `KEY` from `Environment=` lines in the drop-ins of a user unit
/// (`~/.config/systemd/user/<unit>.d/*.conf`). Only the drop-ins are read:
/// that is where a per-user plugin install puts `SPA_PLUGIN_DIR`.
pub fn user_service_env(unit: &str, key: &str) -> Option<String> {
    let dir = config_home()?
        .join("systemd/user")
        .join(format!("{unit}.d"));
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "conf"))
        .collect();
    files.sort();
    let mut found = None;
    for f in files {
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        if let Some(v) = parse_env_value(&text, key) {
            found = Some(v);
        }
    }
    found
}

/// Last `Environment=` assignment of `key` in a unit file fragment.
pub fn parse_env_value(text: &str, key: &str) -> Option<String> {
    let mut out = None;
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("Environment=") else {
            continue;
        };
        let rest = rest.trim().trim_matches('"');
        if let Some(v) = rest.strip_prefix(key).and_then(|r| r.strip_prefix('=')) {
            out = Some(v.trim_matches('"').to_string());
        }
    }
    out
}

fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

fn user_spa_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/lib/spa-0.2"))
}

/// SPA plugin directories in the order WirePlumber's bluez monitor searches
/// them: `SPA_PLUGIN_DIR` from its drop-ins if set, else the per-user dir
/// followed by the distro dirs. The first file of a given name wins.
pub fn plugin_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(v) = user_service_env("wireplumber.service", "SPA_PLUGIN_DIR") {
        dirs.extend(v.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    } else if let Some(u) = user_spa_dir() {
        dirs.push(u);
    }
    for d in SYSTEM_SPA_DIRS {
        dirs.push(PathBuf::from(d));
    }
    dirs.dedup();
    dirs
}

/// The bluez5 SPA plugin PipeWire will load (first match in [`plugin_dirs`]).
pub fn bluez5_plugin_path() -> Option<PathBuf> {
    plugin_dirs()
        .into_iter()
        .map(|d| d.join("bluez5/libspa-bluez5.so"))
        .find(|p| p.is_file())
}

/// Codec names the installed PipeWire can offer, derived from the plugin
/// files on disk. Names follow PipeWire's `bluez5.codecs` vocabulary.
pub fn installed_codecs() -> Vec<String> {
    let hq_possible = bluez5_plugin_path().is_some_and(|p| file_has(&p, APTX_HQ_MARKER));
    let mut seen_stems: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for d in plugin_dirs() {
        let Ok(rd) = std::fs::read_dir(d.join("bluez5")) else {
            continue;
        };
        for e in rd.flatten() {
            let f = e.file_name().to_string_lossy().into_owned();
            let Some(stem) = f
                .strip_prefix("libspa-codec-bluez5-")
                .and_then(|s| s.strip_suffix(".so"))
            else {
                continue;
            };
            if seen_stems.iter().any(|s| s == stem) {
                continue; // shadowed by an earlier directory
            }
            seen_stems.push(stem.to_string());
            let mut codecs: Vec<&str> = plugin_codecs(stem).to_vec();
            // The aptX Adaptive plugin lives in the aptx slot and passes the
            // stock aptX codecs through, so the file name says nothing.
            if stem == "aptx" && file_has(&e.path(), b"aptx_adaptive") {
                codecs.extend(["aptx_adaptive", "aptx_adaptive_ll"]);
                if hq_possible {
                    codecs.push("aptx_adaptive_hq");
                }
            }
            for c in codecs {
                if !out.iter().any(|x| x == c) {
                    out.push(c.to_string());
                }
            }
        }
    }
    out.sort();
    out
}

/// State of the optional aptX Adaptive stack (contrib/aptx-adaptive).
/// Whether per-headset aptX overrides reach the plugin (see
/// `AptxConfig::effective_timing`).
pub fn aptx_overrides_honoured() -> bool {
    AptxStack::probe().system_plugin_patched
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AptxStack {
    /// The user-level codec plugin, when installed.
    pub user_plugin: Option<PathBuf>,
    /// `SPA_PLUGIN_DIR` is set for the user services (so the plugin is found).
    pub plugin_dir_configured: bool,
    /// The drop-ins ask for the HQ/adaptive/LL layout.
    pub three_profiles: bool,
    /// The bluez5 SPA plugin PipeWire loads carries the aptX Adaptive ids.
    pub system_plugin_patched: bool,
    /// bluetoothd carries the AVDTP abort / reconfiguration fixes.
    pub bluetoothd_patched: bool,
    /// Stock files were diverted by the overlay packages.
    pub overlay_installed: bool,
}

impl AptxStack {
    pub fn probe() -> Self {
        let user_plugin = user_spa_dir()
            .map(|d| d.join("bluez5/libspa-codec-bluez5-aptx.so"))
            .filter(|p| file_has(p, b"aptx_adaptive"));
        let plugin_dir_configured =
            user_service_env("wireplumber.service", "SPA_PLUGIN_DIR").is_some();
        let three_profiles =
            user_service_env("wireplumber.service", "APTX_ADAPTIVE_THREE_PROFILES").is_some();
        let system_plugin_patched =
            bluez5_plugin_path().is_some_and(|p| file_has(&p, APTX_HQ_MARKER));
        let bluetoothd = [
            "/usr/libexec/bluetooth/bluetoothd",
            "/usr/lib/bluetooth/bluetoothd",
        ]
        .iter()
        .map(Path::new)
        .find(|p| p.is_file());
        let bluetoothd_patched = bluetoothd.is_some_and(|p| file_has(p, BLUETOOTHD_PATCH_MARKER));
        let overlay_installed = bluetoothd.is_some_and(|p| p.with_extension("distrib").is_file())
            || bluez5_plugin_path().is_some_and(|p| {
                let mut s = p.as_os_str().to_owned();
                s.push(".distrib");
                Path::new(&s).is_file()
            });
        AptxStack {
            user_plugin,
            plugin_dir_configured,
            three_profiles,
            system_plugin_patched,
            bluetoothd_patched,
            overlay_installed,
        }
    }
}

/// Which `bluez5.codecs` names a plugin file provides.
pub fn plugin_codecs(stem: &str) -> &'static [&'static str] {
    match stem {
        "sbc" => &["sbc", "sbc_xq"],
        "aac" => &["aac", "aac_eld"],
        "aptx" => &["aptx", "aptx_hd", "aptx_ll", "aptx_ll_duplex"],
        "ldac" => &["ldac"],
        "lc3" => &["lc3"],
        "lc3plus" => &["lc3plus_h3"],
        "opus" => &[
            "opus_05",
            "opus_05_51",
            "opus_05_71",
            "opus_05_duplex",
            "opus_05_pro",
        ],
        "opus-g" => &["opus_g"],
        "faststream" => &["faststream", "faststream_duplex"],
        "g722" => &["g722"],
        "hfp-cvsd" => &["cvsd"],
        "hfp-msbc" => &["msbc"],
        "hfp-lc3-swb" => &["lc3_swb"],
        "hfp-lc3-a127" => &["lc3_a127"],
        _ => &[],
    }
}

/// Where the aptX Adaptive helper scripts live: the packaged copy under
/// /usr/share when installed from a .deb or pacman package, else the repo path.
pub fn contrib_aptx_dir() -> String {
    const PACKAGED: &str = "/usr/share/btaudioctl/aptx-adaptive";
    if Path::new(PACKAGED).join("install-user-plugin.sh").exists() {
        PACKAGED.to_string()
    } else {
        "contrib/aptx-adaptive (in the btaudioctl repo)".to_string()
    }
}

/// Distro-specific hint for getting a missing codec plugin.
pub fn install_hint(codec: &str) -> Option<String> {
    let os = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let id = os
        .lines()
        .find_map(|l| l.strip_prefix("ID="))
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_default();
    let id_like = os
        .lines()
        .find_map(|l| l.strip_prefix("ID_LIKE="))
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_default();
    let debianish = id == "debian"
        || id == "ubuntu"
        || id_like.contains("debian")
        || id_like.contains("ubuntu");
    match (codec, id.as_str()) {
        ("aptx_adaptive" | "aptx_adaptive_ll", _) => Some(format!(
            "no sudo: {}/install-user-plugin.sh",
            contrib_aptx_dir()
        )),
        ("aptx_adaptive_hq", _) => Some(format!(
            "needs the patched PipeWire bluez5 plugin: {}/build-system-overlay.sh, then sudo apt install the .debs",
            contrib_aptx_dir()
        )),
        ("aac" | "aac_eld", "ubuntu") => Some("sudo apt install libspa-0.2-modules-extra".into()),
        ("aac" | "aac_eld", _) if debianish => {
            Some("Debian builds PipeWire without AAC; use a rebuilt libspa-0.2-bluetooth or a PPA".into())
        }
        ("aac" | "aac_eld", "fedora") => Some("sudo dnf install pipewire-codec-aptx (RPM Fusion ships AAC too)".into()),
        ("aac" | "aac_eld", "arch") => Some("pacman -S libfdk-aac and rebuild pipewire, or install pipewire-full from AUR".into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"# comment
monitor.bluez.properties = {
  bluez5.codecs = [ sbc sbc_xq ]
}
"#;

    #[test]
    fn parses_codec_list() {
        assert_eq!(parse_codecs(SAMPLE).unwrap(), vec!["sbc", "sbc_xq"]);
        assert_eq!(parse_codecs("nothing here"), None);
        assert_eq!(
            parse_codecs("bluez5.codecs = [ \"aac\", \"ldac\" ]").unwrap(),
            vec!["aac", "ldac"]
        );
    }

    #[test]
    fn env_value_from_dropin_text() {
        let t =
            "[Service]\nEnvironment=\"SPA_PLUGIN_DIR=/a:/b\"\nEnvironment=APTX_ADAPTIVE_ST0=1\n";
        assert_eq!(
            parse_env_value(t, "SPA_PLUGIN_DIR").as_deref(),
            Some("/a:/b")
        );
        assert_eq!(
            parse_env_value(t, "APTX_ADAPTIVE_ST0").as_deref(),
            Some("1")
        );
        assert_eq!(parse_env_value(t, "APTX_ADAPTIVE_THREE_PROFILES"), None);
        // a prefix of the key must not match
        assert_eq!(
            parse_env_value("Environment=SPA_PLUGIN_DIRX=1", "SPA_PLUGIN_DIR"),
            None
        );
    }

    #[test]
    fn file_has_finds_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.so");
        std::fs::write(&p, b"\x7fELF....aptx_adaptive_hq....").unwrap();
        assert!(file_has(&p, APTX_HQ_MARKER));
        assert!(!file_has(&p, BLUETOOTHD_PATCH_MARKER));
        assert!(!file_has(&dir.path().join("missing"), b"x"));
    }

    #[test]
    fn hfp_codecs_missing_when_only_a2dp_listed() {
        let c = CodecConfig {
            file: "x".into(),
            codecs: vec!["sbc".into(), "sbc_xq".into()],
        };
        // cvsd is mandatory so only the wideband codecs are missing
        assert_eq!(c.missing_hfp(), vec!["msbc", "lc3_swb", "lc3_a127"]);
        assert!(c.allows("sbc") && c.allows("cvsd") && !c.allows("aac"));
    }

    #[test]
    fn rewrite_keeps_surrounding_text() {
        let out = rewrite_codecs_text(SAMPLE, &["sbc".into(), "msbc".into()]).unwrap();
        assert!(out.starts_with("# comment\n"));
        assert!(out.contains("  bluez5.codecs = [ sbc msbc ]\n}"));
        assert!(rewrite_codecs_text("x = 1", &[]).is_err());
    }

    #[test]
    fn rewrite_file_makes_backup() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("51-codecs.conf");
        std::fs::write(&f, SAMPLE).unwrap();
        rewrite_codecs(&f, &["sbc".into(), "aac".into()]).unwrap();
        assert!(std::fs::read_to_string(&f).unwrap().contains("[ sbc aac ]"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("51-codecs.conf.bak-btaudioctl")).unwrap(),
            SAMPLE
        );
    }

    #[test]
    fn plugin_name_mapping() {
        assert!(plugin_codecs("hfp-msbc").contains(&"msbc"));
        assert!(plugin_codecs("nope").is_empty());
    }
}

// ---------------------------------------------------------------------------
// aptX Adaptive plugin settings
//
// The plugin (contrib/aptx-adaptive) is configured through environment
// variables of the WirePlumber user service. btaudioctl owns exactly one
// systemd drop-in per service, `aptx-adaptive.conf`, the same file the
// installer writes, and never touches any other unit file. Unknown keys in
// that file are preserved verbatim so a hand edit survives a round trip.
// ---------------------------------------------------------------------------

/// Services that get the drop-in. The codec plugin runs inside WirePlumber;
/// PipeWire gets a copy so a monitor moved there later finds the same values.
pub const APTX_DROPIN_UNITS: [&str; 2] = ["wireplumber.service", "pipewire.service"];
pub const APTX_DROPIN_NAME: &str = "aptx-adaptive.conf";

/// A2DP transport timing mode for aptX Adaptive. Which one a headset needs is
/// firmware-dependent; the wrong one plays silence or static or drops the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Timing {
    /// Source-timed (`APTX_ADAPTIVE_ST0`, source type 0x00): what a Snapdragon phone sends.
    Source,
    /// Host-timed (source type 0x02).
    Host,
}

impl Timing {
    pub fn parse(s: &str) -> Option<Timing> {
        match s.to_ascii_lowercase().as_str() {
            "source" | "source-timed" | "st0" | "0" => Some(Timing::Source),
            "host" | "host-timed" | "2" => Some(Timing::Host),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Timing::Source => "source-timed (ST0)",
            Timing::Host => "host-timed",
        }
    }
    fn override_code(self) -> &'static str {
        match self {
            Timing::Source => "0",
            Timing::Host => "2",
        }
    }
}

/// The drop-in as an ordered list of `KEY=VALUE` environment entries plus
/// typed accessors for the keys btaudioctl manages.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AptxConfig {
    pub env: Vec<(String, String)>,
}

const K_ST0: &str = "APTX_ADAPTIVE_ST0";
const K_MODE: &str = "APTX_ADAPTIVE_DEFAULT_MODE";
const K_START_LOW: &str = "APTX_ADAPTIVE_START_LOW";
const K_HEADROOM: &str = "APTX_ADAPTIVE_HEADROOM_DB";
const K_DRIFT: &str = "APTX_ADAPTIVE_DRIFT_LOG";
const K_OVERRIDES: &str = "APTX_ADAPTIVE_SOURCE_TYPE_OVERRIDES";
const K_THREE: &str = "APTX_ADAPTIVE_THREE_PROFILES";
const K_SLOT: &str = "APTX_ADAPTIVE_SLOT";
const K_MAX_LEVEL: &str = "APTX_ADAPTIVE_MAX_LEVEL";
const K_ABR: &str = "APTX_ADAPTIVE_ABR";
const K_ABR_HOLD: &str = "APTX_ADAPTIVE_ABR_HOLD_MS";
const K_TTP: &str = "APTX_ADAPTIVE_TTP";
const K_TTP_HQ: &str = "APTX_ADAPTIVE_TTP_HQ_MS";

/// The aptX Adaptive bitrate ladder: level 2 (lowest) to 7 (highest). What each level
/// carries depends on the link's sample rate and the sink's decoder; "auto" lets the
/// plugin climb all the way.
pub const APTX_LEVELS: std::ops::RangeInclusive<u8> = 2..=7;

impl AptxConfig {
    pub fn dropin_path(unit: &str) -> Option<PathBuf> {
        Some(
            config_home()?
                .join("systemd/user")
                .join(format!("{unit}.d"))
                .join(APTX_DROPIN_NAME),
        )
    }

    /// Parse the drop-in text. Lines other than `Environment=` are dropped
    /// (the file is a plain `[Service]` env block and is regenerated whole).
    pub fn parse(text: &str) -> AptxConfig {
        let mut env = Vec::new();
        for line in text.lines() {
            let Some(rest) = line.trim().strip_prefix("Environment=") else {
                continue;
            };
            let rest = rest.trim().trim_matches('"');
            if let Some((k, v)) = rest.split_once('=') {
                env.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        AptxConfig { env }
    }

    pub fn render(&self) -> String {
        let mut out = String::from("[Service]\n");
        for (k, v) in &self.env {
            out.push_str(&format!("Environment=\"{k}={v}\"\n"));
        }
        out
    }

    /// Read the WirePlumber drop-in; `None` when the plugin was never installed.
    pub fn load() -> Result<Option<AptxConfig>> {
        let Some(path) = Self::dropin_path(APTX_DROPIN_UNITS[0]) else {
            return Ok(None);
        };
        match std::fs::read_to_string(&path) {
            Ok(t) => Ok(Some(Self::parse(&t))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Write both drop-ins atomically and reload the user manager so the next
    /// service start sees them. Nothing is restarted here.
    pub async fn save(&self) -> Result<()> {
        for unit in APTX_DROPIN_UNITS {
            let path = Self::dropin_path(unit).context("no XDG config home")?;
            write_atomic(&path, &self.render())?;
        }
        let st = tokio::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status()
            .await
            .context("running systemctl --user daemon-reload")?;
        if !st.success() {
            anyhow::bail!("systemctl --user daemon-reload failed");
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    fn set(&mut self, key: &str, value: Option<String>) {
        match (self.env.iter().position(|(k, _)| k == key), value) {
            (Some(i), Some(v)) => self.env[i].1 = v,
            (Some(i), None) => {
                self.env.remove(i);
            }
            (None, Some(v)) => self.env.push((key.to_string(), v)),
            (None, None) => {}
        }
    }

    /// Global default timing: source-timed when `APTX_ADAPTIVE_ST0` is present
    /// (the plugin reads it for presence only), host-timed otherwise.
    pub fn default_timing(&self) -> Timing {
        if self.get(K_ST0).is_some() {
            Timing::Source
        } else {
            Timing::Host
        }
    }
    pub fn set_default_timing(&mut self, t: Timing) {
        self.set(K_ST0, (t == Timing::Source).then(|| "1".to_string()));
    }

    /// Per-headset overrides, `ADDR=0;ADDR=2` in the plugin's own format.
    pub fn overrides(&self) -> Vec<(String, Timing)> {
        self.get(K_OVERRIDES)
            .unwrap_or("")
            .split(';')
            .filter_map(|e| {
                let (a, c) = e.split_once('=')?;
                let t = match c.trim() {
                    "0" => Timing::Source,
                    "2" => Timing::Host,
                    _ => return None,
                };
                Some((a.trim().to_ascii_uppercase(), t))
            })
            .collect()
    }
    pub fn override_for(&self, address: &str) -> Option<Timing> {
        let want = address.to_ascii_uppercase();
        self.overrides()
            .into_iter()
            .find(|(a, _)| *a == want)
            .map(|(_, t)| t)
    }
    /// Effective timing for one headset, assuming overrides are honoured.
    pub fn timing_for(&self, address: &str) -> Timing {
        self.override_for(address)
            .unwrap_or_else(|| self.default_timing())
    }
    /// Effective timing for one headset on this system. Stock PipeWire 1.6
    /// hands the plugin an empty settings dict for A2DP (it logs
    /// "source-type N for <unknown device>"), so per-headset overrides are
    /// only honoured once the patched `libspa-bluez5.so` overlay is in; until
    /// then the global default is what every headset gets.
    pub fn effective_timing(&self, address: &str, overrides_honoured: bool) -> Timing {
        if overrides_honoured {
            self.timing_for(address)
        } else {
            self.default_timing()
        }
    }
    /// `None` removes the override so the headset follows the default again.
    pub fn set_override(&mut self, address: &str, t: Option<Timing>) {
        let want = address.to_ascii_uppercase();
        let mut list: Vec<(String, Timing)> = self
            .overrides()
            .into_iter()
            .filter(|(a, _)| *a != want)
            .collect();
        if let Some(t) = t {
            list.push((want, t));
        }
        let value = if list.is_empty() {
            None
        } else {
            Some(
                list.iter()
                    .map(|(a, t)| format!("{a}={}", t.override_code()))
                    .collect::<Vec<_>>()
                    .join(";"),
            )
        };
        self.set(K_OVERRIDES, value);
    }

    pub fn default_mode(&self) -> Option<&str> {
        self.get(K_MODE)
    }
    pub fn set_default_mode(&mut self, mode: &str) -> Result<()> {
        match mode.to_ascii_lowercase().as_str() {
            m @ ("hq" | "ll" | "adaptive") => {
                self.set(K_MODE, Some(m.to_string()));
                Ok(())
            }
            _ => anyhow::bail!("mode must be hq, ll or adaptive"),
        }
    }
    /// The ceiling on the bitrate ladder; `None` is "auto" (the plugin's top level).
    pub fn max_level(&self) -> Option<u8> {
        self.get(K_MAX_LEVEL)
            .and_then(|v| v.parse().ok())
            .filter(|l| APTX_LEVELS.contains(l))
    }
    /// `auto`, or a level in [`APTX_LEVELS`].
    pub fn set_max_level(&mut self, level: &str) -> Result<()> {
        let v = match level.to_ascii_lowercase().as_str() {
            "auto" | "max" | "off" => None,
            s => Some(
                s.parse::<u8>()
                    .ok()
                    .filter(|l| APTX_LEVELS.contains(l))
                    .with_context(|| {
                        format!(
                            "max level must be auto or {}..={}, got '{s}'",
                            APTX_LEVELS.start(),
                            APTX_LEVELS.end()
                        )
                    })?,
            ),
        };
        self.set(K_MAX_LEVEL, v.map(|l| l.to_string()));
        Ok(())
    }
    /// Proactive adaptation from the send backlog (on unless `APTX_ADAPTIVE_ABR=0`).
    pub fn adaptation(&self) -> bool {
        self.get(K_ABR) != Some("0")
    }
    pub fn set_adaptation(&mut self, on: bool) {
        self.set(K_ABR, (!on).then(|| "0".to_string()));
    }
    /// How long the ladder stays down after a step down before it may climb, in ms;
    /// `None` is the plugin's default (5000, doubling on relapse).
    pub fn climb_hold_ms(&self) -> Option<u64> {
        self.get(K_ABR_HOLD).and_then(|v| v.parse().ok())
    }
    /// `default`, or 0..=600000 ms (0: climb as soon as the socket drains).
    pub fn set_climb_hold_ms(&mut self, hold: &str) -> Result<()> {
        let v = match hold.to_ascii_lowercase().as_str() {
            "default" | "auto" => None,
            s => Some(
                s.trim_end_matches("ms")
                    .parse::<u64>()
                    .ok()
                    .filter(|ms| *ms <= 600_000)
                    .with_context(|| {
                        format!("climb hold must be default or 0..=600000 ms, got '{s}'")
                    })?,
            ),
        };
        self.set(K_ABR_HOLD, v.map(|ms| ms.to_string()));
        Ok(())
    }
    /// Where the time-to-play targets come from: `default` (a phone's) or `sink` (what
    /// the headset advertises).
    pub fn ttp(&self) -> &str {
        match self.get(K_TTP) {
            Some("sink") => "sink",
            _ => "default",
        }
    }
    pub fn set_ttp(&mut self, source: &str) -> Result<()> {
        let v = match source.to_ascii_lowercase().as_str() {
            "default" => None,
            "sink" => Some("sink".to_string()),
            s => anyhow::bail!("ttp must be default or sink, got '{s}'"),
        };
        self.set(K_TTP, v);
        Ok(())
    }
    /// The HQ time-to-play target in ms, when overridden (2..=510).
    pub fn ttp_hq_ms(&self) -> Option<u16> {
        self.get(K_TTP_HQ).and_then(|v| v.parse().ok())
    }
    /// `default`, or 2..=510 ms (the plugin rounds to 2 ms).
    pub fn set_ttp_hq_ms(&mut self, ms: &str) -> Result<()> {
        let v = match ms.to_ascii_lowercase().as_str() {
            "default" | "auto" => None,
            s => Some(
                s.trim_end_matches("ms")
                    .parse::<u16>()
                    .ok()
                    .filter(|ms| (2..=510).contains(ms))
                    .with_context(|| format!("ttp-hq must be default or 2..=510 ms, got '{s}'"))?,
            ),
        };
        self.set(K_TTP_HQ, v.map(|ms| ms.to_string()));
        Ok(())
    }
    pub fn start_low(&self) -> bool {
        matches!(self.get(K_START_LOW), Some("1") | Some("true"))
    }
    pub fn set_start_low(&mut self, on: bool) {
        self.set(K_START_LOW, Some(if on { "1" } else { "0" }.to_string()));
    }
    pub fn headroom_db(&self) -> Option<&str> {
        self.get(K_HEADROOM)
    }
    pub fn set_headroom_db(&mut self, db: &str) -> Result<()> {
        let v: f32 = db.parse().context("headroom must be a number of dB")?;
        if !(0.0..=12.0).contains(&v) {
            anyhow::bail!("headroom must be between 0 and 12 dB");
        }
        self.set(K_HEADROOM, Some(db.to_string()));
        Ok(())
    }
    pub fn drift_log(&self) -> bool {
        self.get(K_DRIFT).is_some()
    }
    pub fn set_drift_log(&mut self, on: bool) {
        self.set(K_DRIFT, on.then(|| "1".to_string()));
    }
    pub fn three_profiles(&self) -> bool {
        self.get(K_THREE).is_some()
    }
    pub fn slot(&self) -> Option<&str> {
        self.get(K_SLOT)
    }

    pub fn render_status(&self, overrides_honoured: bool) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "slot:            {}\n",
            self.slot().unwrap_or("aptx")
        ));
        out.push_str(&format!(
            "profiles:        {}\n",
            if self.three_profiles() {
                "hq, adaptive, ll (patched PipeWire)"
            } else {
                "adaptive, ll"
            }
        ));
        out.push_str(&format!(
            "default mode:    {}\n",
            self.default_mode().unwrap_or("hq")
        ));
        out.push_str(&format!(
            "default timing:  {}\n",
            self.default_timing().label()
        ));
        for (a, t) in self.overrides() {
            out.push_str(&format!(
                "  override:      {a} -> {}{}\n",
                t.label(),
                if overrides_honoured {
                    ""
                } else {
                    "  (ignored: stock PipeWire, overlay not installed)"
                }
            ));
        }
        out.push_str(&format!(
            "start low:       {}\n",
            if self.start_low() { "on" } else { "off" }
        ));
        out.push_str(&format!(
            "headroom:        {} dB\n",
            self.headroom_db().unwrap_or("0")
        ));
        out.push_str(&format!(
            "drift log:       {}\n",
            if self.drift_log() { "on" } else { "off" }
        ));
        out.push_str(&format!(
            "adaptation:      {}\n",
            if self.adaptation() {
                "on (steps down on backlog, holds before climbing)"
            } else {
                "socket-full only (PipeWire's rule)"
            }
        ));
        out.push_str(&format!(
            "max level:       {}\n",
            self.max_level()
                .map_or("auto".to_string(), |l| l.to_string())
        ));
        out.push_str(&format!(
            "climb hold:      {}\n",
            self.climb_hold_ms().map_or(
                "default (5 s, doubling on relapse)".to_string(),
                |ms| format!("{ms} ms")
            )
        ));
        out.push_str(&format!(
            "ttp:             {}{}\n",
            self.ttp(),
            self.ttp_hq_ms()
                .map_or(String::new(), |ms| format!(", hq {ms} ms"))
        ));
        out
    }
}

pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("drop-in path has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod aptx_tests {
    use super::*;

    const SAMPLE: &str = "[Service]\nEnvironment=\"SPA_PLUGIN_DIR=/x:/y\"\nEnvironment=\"APTX_ADAPTIVE_SLOT=aptx\"\nEnvironment=\"APTX_ADAPTIVE_DEFAULT_MODE=hq\"\nEnvironment=\"APTX_ADAPTIVE_START_LOW=1\"\nEnvironment=\"APTX_ADAPTIVE_HEADROOM_DB=1\"\nEnvironment=\"APTX_ADAPTIVE_ST0=1\"\n";

    #[test]
    fn round_trips_and_preserves_unknown_keys() {
        let c = AptxConfig::parse(SAMPLE);
        assert_eq!(c.render(), SAMPLE);
        assert_eq!(c.get("SPA_PLUGIN_DIR"), Some("/x:/y"));
        assert_eq!(c.default_timing(), Timing::Source);
        assert!(c.start_low());
    }

    #[test]
    fn override_is_per_device_and_removable() {
        let mut c = AptxConfig::parse(SAMPLE);
        c.set_override("aa:bb:cc:dd:ee:ff", Some(Timing::Host));
        assert_eq!(c.get(K_OVERRIDES), Some("AA:BB:CC:DD:EE:FF=2"));
        assert_eq!(c.timing_for("AA:BB:CC:DD:EE:FF"), Timing::Host);
        assert_eq!(c.timing_for("11:22:33:44:55:66"), Timing::Source);
        c.set_override("11:22:33:44:55:66", Some(Timing::Source));
        assert_eq!(c.overrides().len(), 2);
        c.set_override("aa:bb:cc:dd:ee:ff", None);
        assert_eq!(c.get(K_OVERRIDES), Some("11:22:33:44:55:66=0"));
        c.set_override("11:22:33:44:55:66", None);
        assert_eq!(c.get(K_OVERRIDES), None);
    }

    #[test]
    fn st0_is_presence_only() {
        let mut c = AptxConfig::parse(SAMPLE);
        c.set_default_timing(Timing::Host);
        assert!(
            !c.render().contains("APTX_ADAPTIVE_ST0"),
            "ST0=0 would still enable it"
        );
        c.set_default_timing(Timing::Source);
        assert!(c.render().contains("APTX_ADAPTIVE_ST0=1"));
    }

    #[test]
    fn adaptation_knobs_round_trip() {
        let mut c = AptxConfig::parse(SAMPLE);
        assert!(c.adaptation());
        assert_eq!(c.max_level(), None);
        assert_eq!(c.climb_hold_ms(), None);
        assert_eq!(c.ttp(), "default");
        assert!(c.set_max_level("5").is_ok());
        assert_eq!(c.max_level(), Some(5));
        assert!(c.set_max_level("9").is_err());
        assert!(c.set_max_level("auto").is_ok());
        assert_eq!(c.get(K_MAX_LEVEL), None);
        c.set_adaptation(false);
        assert_eq!(c.get(K_ABR), Some("0"));
        c.set_adaptation(true);
        assert_eq!(c.get(K_ABR), None);
        assert!(c.set_climb_hold_ms("0").is_ok());
        assert_eq!(c.climb_hold_ms(), Some(0));
        assert!(c.set_climb_hold_ms("20s").is_err());
        assert!(c.set_ttp("sink").is_ok());
        assert!(c.set_ttp_hq_ms("400ms").is_ok());
        assert_eq!((c.ttp(), c.ttp_hq_ms()), ("sink", Some(400)));
        assert!(c.set_ttp_hq_ms("600").is_err());
        assert!(c.set_ttp("always").is_err());
        let status = c.render_status(true);
        assert!(status.contains("max level:       auto"), "{status}");
        assert!(
            status.contains("ttp:             sink, hq 400 ms"),
            "{status}"
        );
    }

    #[test]
    fn validates_mode_and_headroom() {
        let mut c = AptxConfig::default();
        assert!(c.set_default_mode("HQ").is_ok());
        assert_eq!(c.default_mode(), Some("hq"));
        assert!(c.set_default_mode("adaptive").is_ok());
        assert!(c.set_default_mode("ultra").is_err());
        assert!(c.set_headroom_db("1.5").is_ok());
        assert!(c.set_headroom_db("99").is_err());
    }
}
