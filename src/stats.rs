//! Link and stream statistics for one headset, from the sources a normal user can
//! read: the HCI device counters (an ioctl on a raw Bluetooth socket, no capability
//! needed), PipeWire's per-node timing from `pw-top`, the A2DP transport's delay and
//! volume from BlueZ, and the aptX Adaptive plugin's own log lines (level changes with
//! their reason, the periodic drift line) from the WirePlumber journal. Everything is
//! parsed in pure functions over text or bytes so it is testable without the hardware.

use anyhow::{Context, Result};
use serde::Serialize;
use std::fmt::Write as _;
use std::time::Duration;

use crate::model::{pretty_codec, Headset, Snapshot};

/// `struct hci_dev_stats` from the HCI device info ioctl.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct HciStats {
    pub err_rx: u32,
    pub err_tx: u32,
    pub cmd_tx: u32,
    pub evt_rx: u32,
    pub acl_tx: u32,
    pub acl_rx: u32,
    pub sco_tx: u32,
    pub sco_rx: u32,
    pub byte_rx: u32,
    pub byte_tx: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HciInfo {
    pub name: String,
    pub acl_mtu: u16,
    /// Controller-side ACL buffer count: how many packets the host may have in flight.
    pub acl_pkts: u16,
    pub sco_mtu: u16,
    pub sco_pkts: u16,
    pub stats: HciStats,
}

/// `HCIGETDEVINFO`: `_IOR('H', 211, int)`.
const HCIGETDEVINFO: libc::c_ulong = 0x800448d3;
const HCI_DEV_INFO_LEN: usize = 92;

/// Decodes `struct hci_dev_info` (x86_64 / aarch64 layout: `uint16 dev_id; char name[8];
/// bdaddr_t bdaddr; uint32 flags; uint8 type; uint8 features[8]; uint32 pkt_type,
/// link_policy, link_mode; uint16 acl_mtu, acl_pkts, sco_mtu, sco_pkts; struct
/// hci_dev_stats stat` with 10 `uint32`).
pub fn parse_hci_dev_info(buf: &[u8]) -> Option<HciInfo> {
    if buf.len() < HCI_DEV_INFO_LEN {
        return None;
    }
    let u16_at = |i: usize| u16::from_le_bytes([buf[i], buf[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
    let name = buf[2..10]
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as char)
        .collect();
    let st = |n: usize| u32_at(52 + 4 * n);
    Some(HciInfo {
        name,
        acl_mtu: u16_at(44),
        acl_pkts: u16_at(46),
        sco_mtu: u16_at(48),
        sco_pkts: u16_at(50),
        stats: HciStats {
            err_rx: st(0),
            err_tx: st(1),
            cmd_tx: st(2),
            evt_rx: st(3),
            acl_tx: st(4),
            acl_rx: st(5),
            sco_tx: st(6),
            sco_rx: st(7),
            byte_rx: st(8),
            byte_tx: st(9),
        },
    })
}

/// The controller's counters for `hciN`. Opening a raw HCI socket needs no capability;
/// only binding it does, and this never binds.
pub fn hci_info(dev_id: u16) -> Result<HciInfo> {
    // SAFETY: plain libc calls with a buffer we own; the ioctl writes at most
    // `HCI_DEV_INFO_LEN` bytes into it.
    unsafe {
        let fd = libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, 1);
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("opening a raw HCI socket");
        }
        let mut buf = [0u8; HCI_DEV_INFO_LEN];
        buf[..2].copy_from_slice(&dev_id.to_le_bytes());
        let rc = libc::ioctl(fd, HCIGETDEVINFO as _, buf.as_mut_ptr());
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if rc < 0 {
            return Err(err).with_context(|| format!("HCIGETDEVINFO hci{dev_id}"));
        }
        parse_hci_dev_info(&buf).context("short hci_dev_info")
    }
}

/// One node's row from `pw-top -b`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct NodeTiming {
    pub id: u32,
    pub driver: bool,
    /// The driver this follower runs under (`pw-top` lists followers after their driver).
    pub driver_id: Option<u32>,
    pub quantum: u32,
    pub rate: u32,
    pub wait_us: Option<f64>,
    pub busy_us: Option<f64>,
    pub xruns: u32,
    pub format: String,
    pub name: String,
}

fn parse_us(s: &str) -> Option<f64> {
    let s = s.trim();
    let (num, scale) = s
        .strip_suffix("us")
        .map(|n| (n, 1.0))
        .or_else(|| s.strip_suffix("ms").map(|n| (n, 1000.0)))
        .or_else(|| s.strip_suffix('s').map(|n| (n, 1_000_000.0)))?;
    num.parse::<f64>().ok().map(|v| v * scale)
}

/// Parses `pw-top -b` output. With several samples (`-n 2`), the last one wins, which is
/// what you want: the first sample has no timing yet.
pub fn parse_pw_top(text: &str) -> Vec<NodeTiming> {
    let mut rows: Vec<NodeTiming> = Vec::new();
    let mut current_driver: Option<u32> = None;
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 || !matches!(cols[0], "S" | "R" | "C") {
            continue;
        }
        let Ok(id) = cols[1].parse::<u32>() else {
            continue;
        };
        // FORMAT may be empty for a driver-less node; the name is always last, and
        // follower nodes carry a leading "+".
        let name = cols
            .iter()
            .rev()
            .find(|c| **c != "+")
            .map(|c| c.to_string())
            .unwrap_or_default();
        let driver = !cols[9..].contains(&"+");
        if driver {
            current_driver = Some(id);
        }
        let row = NodeTiming {
            id,
            driver,
            driver_id: if driver { None } else { current_driver },
            quantum: cols[2].parse().unwrap_or(0),
            rate: cols[3].parse().unwrap_or(0),
            wait_us: parse_us(cols[4]),
            busy_us: parse_us(cols[5]),
            xruns: cols[8].parse().unwrap_or(0),
            format: if cols.len() > 10 && cols[9] != "+" {
                cols[9..cols.len() - 1]
                    .iter()
                    .filter(|c| **c != "+")
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                String::new()
            },
            name,
        };
        if let Some(existing) = rows.iter_mut().find(|r| r.id == id) {
            *existing = row;
        } else {
            rows.push(row);
        }
    }
    rows
}

pub async fn pw_top() -> Result<Vec<NodeTiming>> {
    let out = tokio::process::Command::new("pw-top")
        .args(["-b", "-n", "2"])
        .output()
        .await
        .context("running pw-top")?;
    Ok(parse_pw_top(&String::from_utf8_lossy(&out.stdout)))
}

/// One `aptx-adaptive: level A -> B (Xk -> Yk) reason=R` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LevelChange {
    /// Journal timestamp text as logged (`HH:MM:SS`), when present.
    pub at: String,
    pub from: u8,
    pub to: u8,
    pub from_kbps: u32,
    pub to_kbps: u32,
    pub reason: String,
}

/// The periodic `aptx-adaptive: drift:` line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DriftLine {
    pub at: String,
    pub ppm: Option<f64>,
    pub backlog_min: u32,
    pub backlog_avg: u32,
    pub backlog_max: u32,
    pub ahead_ms: Option<f64>,
    pub level: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PluginLog {
    /// `profile=Hq period=19ms bitrate=270kbps payload=656B`, the negotiated row.
    pub row: Option<String>,
    pub levels: Vec<LevelChange>,
    pub drift: Option<DriftLine>,
    /// Current level, from the last level change or drift line.
    pub level: Option<u8>,
    pub kbps: Option<u32>,
}

/// Parses `journalctl -o short-iso`-style lines (anything before `aptx-adaptive:` is
/// treated as the timestamp prefix; the time of day is kept when it looks like one).
pub fn parse_plugin_log(text: &str) -> PluginLog {
    let mut log = PluginLog::default();
    for line in text.lines() {
        let Some((prefix, body)) = line.split_once("aptx-adaptive: ") else {
            continue;
        };
        let at = prefix
            .split_whitespace()
            .find(|w| w.len() >= 8 && w.as_bytes()[2] == b':' && w.as_bytes()[5] == b':')
            .map(|w| w[..8].to_string())
            .or_else(|| {
                prefix
                    .split_whitespace()
                    .find_map(|w| w.split('T').nth(1).map(|t| t[..t.len().min(8)].to_string()))
            })
            .unwrap_or_default();
        if let Some(rest) = body.strip_prefix("row ") {
            log.row = Some(rest.trim().to_string());
            log.levels.clear();
            log.drift = None;
        } else if let Some(rest) = body.strip_prefix("level ") {
            // "3 -> 2 (270k -> 204k) reason=drained"
            let mut it = rest.split_whitespace();
            let from = it.next().and_then(|v| v.parse().ok());
            let to = it.nth(1).and_then(|v| v.parse().ok());
            let kb = |s: Option<&str>| {
                s.and_then(|v| v.trim_matches(|c| c == '(' || c == ')').strip_suffix('k'))
                    .and_then(|v| v.parse().ok())
            };
            let from_kbps = kb(it.next());
            let to_kbps = kb(it.nth(1));
            let reason = rest
                .split("reason=")
                .nth(1)
                .map(|r| r.trim().to_string())
                .unwrap_or_default();
            if let (Some(from), Some(to), Some(from_kbps), Some(to_kbps)) =
                (from, to, from_kbps, to_kbps)
            {
                log.level = Some(to);
                log.kbps = Some(to_kbps);
                log.levels.push(LevelChange {
                    at,
                    from,
                    to,
                    from_kbps,
                    to_kbps,
                    reason,
                });
            }
        } else if let Some(rest) = body.strip_prefix("drift: ") {
            let num_before = |marker: &str| -> Option<f64> {
                let i = rest.find(marker)?;
                rest[..i]
                    .split_whitespace()
                    .last()?
                    .trim_start_matches('+')
                    .parse()
                    .ok()
            };
            let backlog = rest
                .split("backlog (PipeWire unsent) ")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .map(|b| {
                    let v: Vec<u32> = b.split('/').filter_map(|x| x.parse().ok()).collect();
                    (
                        v.first().copied().unwrap_or(0),
                        v.get(1).copied().unwrap_or(0),
                        v.get(2).copied().unwrap_or(0),
                    )
                })
                .unwrap_or_default();
            let level = rest
                .rsplit("level ")
                .next()
                .and_then(|l| l.trim().parse().ok())
                .unwrap_or(0);
            log.level = Some(level);
            log.drift = Some(DriftLine {
                at,
                ppm: num_before(" ppm"),
                backlog_min: backlog.0,
                backlog_avg: backlog.1,
                backlog_max: backlog.2,
                ahead_ms: num_before(" ms, level"),
                level,
            });
        }
    }
    log
}

pub async fn plugin_log(window: Duration) -> Result<PluginLog> {
    let since = format!("-{}s", window.as_secs().max(1));
    let out = tokio::process::Command::new("journalctl")
        .args([
            "--user",
            "-u",
            "wireplumber",
            "--since",
            &since,
            "-o",
            "short-iso",
            "--no-pager",
            "-q",
        ])
        .output()
        .await
        .context("running journalctl")?;
    Ok(parse_plugin_log(&String::from_utf8_lossy(&out.stdout)))
}

/// Everything known about one headset's link, at one moment.
#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub address: String,
    pub label: String,
    pub connected: bool,
    pub battery: Option<u8>,
    pub profile: Option<String>,
    pub codec: Option<String>,
    pub transport_state: Option<String>,
    pub transport_delay_ms: Option<f32>,
    pub transport_volume: Option<u16>,
    pub sink: Option<NodeTiming>,
    pub source: Option<NodeTiming>,
    pub hci: Option<HciInfo>,
    pub plugin: Option<PluginLog>,
    pub streams: Vec<String>,
}

impl Stats {
    /// Gathers for `address` from a fresh snapshot plus the side channels. The plugin log
    /// is only read for an aptX Adaptive link.
    pub async fn gather(snap: &Snapshot, h: &Headset) -> Result<Self> {
        let (top, hci, plugin) = tokio::join!(
            async {
                if h.connected {
                    pw_top().await.ok()
                } else {
                    None
                }
            },
            async { h.adapter_index.and_then(|i| hci_info(i).ok()) },
            async {
                if h.active_codec
                    .as_deref()
                    .is_some_and(|c| c.starts_with("aptx_adaptive"))
                {
                    plugin_log(Duration::from_secs(1800)).await.ok()
                } else {
                    None
                }
            }
        );
        // The public bluez node is a follower of PipeWire's internal driver node for the
        // transport; the driver carries the quantum, rate and xruns that matter.
        let timing = |node: &Option<crate::model::NodeRef>| {
            let id = node.as_ref()?.id;
            let rows = top.as_ref()?;
            let own = rows.iter().find(|t| t.id == id)?;
            let driver = own
                .driver_id
                .and_then(|d| rows.iter().find(|t| t.id == d))
                .filter(|d| d.name.contains("bluez"));
            Some(driver.unwrap_or(own).clone())
        };
        Ok(Self {
            address: h.address.clone(),
            label: h.label(),
            connected: h.connected,
            battery: h.battery,
            profile: h.active_profile_name().map(|s| s.to_string()),
            codec: h.active_codec.clone(),
            transport_state: h.transport_state.clone(),
            transport_delay_ms: h.transport_delay_ms,
            transport_volume: h.transport_volume,
            sink: timing(&h.sink),
            source: timing(&h.source),
            hci,
            plugin,
            streams: snap
                .streams
                .iter()
                .filter(|s| s.state == "running")
                .map(|s| {
                    format!(
                        "{} ({}{})",
                        s.app,
                        s.direction,
                        s.media_name
                            .as_deref()
                            .map(|m| format!(", {m}"))
                            .unwrap_or_default()
                    )
                })
                .collect(),
        })
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "{}  {}", self.label, self.address);
        if !self.connected {
            out.push_str("  not connected\n");
            return out;
        }
        if let Some(b) = self.battery {
            let _ = writeln!(out, "  battery:     {b}%");
        }
        let _ = writeln!(
            out,
            "  profile:     {}{}",
            self.profile.as_deref().unwrap_or("none"),
            self.codec
                .as_deref()
                .map(|c| format!("  codec {}", pretty_codec(c)))
                .unwrap_or_default()
        );
        let _ = writeln!(
            out,
            "  transport:   {}{}{}",
            self.transport_state.as_deref().unwrap_or("none"),
            self.transport_delay_ms
                .map(|d| format!("  sink delay {d:.1} ms"))
                .unwrap_or_default(),
            self.transport_volume
                .map(|v| format!("  volume {v}/127"))
                .unwrap_or_default()
        );
        if let Some(p) = &self.plugin {
            if let Some(row) = &p.row {
                let _ = writeln!(out, "  aptx row:    {row}");
            }
            if let (Some(l), Some(k)) = (p.level, p.kbps) {
                let _ = writeln!(out, "  aptx level:  {l} ({k} kbps)");
            } else if let Some(l) = p.level {
                let _ = writeln!(out, "  aptx level:  {l}");
            }
            if let Some(d) = &p.drift {
                let _ = writeln!(
                    out,
                    "  aptx drift:  {} backlog {}/{}/{} B (min/avg/max){}{}",
                    d.at,
                    d.backlog_min,
                    d.backlog_avg,
                    d.backlog_max,
                    d.ppm
                        .map(|p| format!(", clock {p:+.1} ppm"))
                        .unwrap_or_default(),
                    d.ahead_ms
                        .map(|a| format!(", audio ahead {a:+.1} ms"))
                        .unwrap_or_default()
                );
            }
            if !p.levels.is_empty() {
                let _ = writeln!(out, "  aptx level changes (last 30 min):");
                for c in p.levels.iter().rev().take(12) {
                    let _ = writeln!(
                        out,
                        "    {} {} -> {} ({}k -> {}k){}",
                        c.at,
                        c.from,
                        c.to,
                        c.from_kbps,
                        c.to_kbps,
                        if c.reason.is_empty() {
                            String::new()
                        } else {
                            format!("  {}", c.reason)
                        }
                    );
                }
            }
        }
        for (what, t) in [("output", &self.sink), ("input", &self.source)] {
            if let Some(t) = t {
                let _ = writeln!(
                    out,
                    "  pipewire {what}: quantum {} @ {} Hz ({:.1} ms), wait {}, busy {}, xruns {}{}",
                    t.quantum,
                    t.rate,
                    if t.rate > 0 {
                        t.quantum as f64 * 1000.0 / t.rate as f64
                    } else {
                        0.0
                    },
                    t.wait_us.map(|v| format!("{v:.0} us")).unwrap_or("-".into()),
                    t.busy_us.map(|v| format!("{v:.0} us")).unwrap_or("-".into()),
                    t.xruns,
                    if t.format.is_empty() {
                        String::new()
                    } else {
                        format!(", {}", t.format)
                    }
                );
            }
        }
        if let Some(h) = &self.hci {
            let s = &h.stats;
            let _ = writeln!(
                out,
                "  hci {}:        acl mtu {} x{}, sco mtu {} x{}",
                h.name, h.acl_mtu, h.acl_pkts, h.sco_mtu, h.sco_pkts
            );
            let _ = writeln!(
                out,
                "    tx: {} MB, {} acl, {} sco, {} cmds, {} errors",
                s.byte_tx / 1_000_000,
                s.acl_tx,
                s.sco_tx,
                s.cmd_tx,
                s.err_tx
            );
            let _ = writeln!(
                out,
                "    rx: {} MB, {} acl, {} sco, {} events, {} errors",
                s.byte_rx / 1_000_000,
                s.acl_rx,
                s.sco_rx,
                s.evt_rx,
                s.err_rx
            );
        }
        if !self.streams.is_empty() {
            let _ = writeln!(out, "  streams:     {}", self.streams.join("; "));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hci_dev_info_layout() {
        let mut buf = [0u8; 92];
        buf[2..6].copy_from_slice(b"hci0");
        buf[44..52].copy_from_slice(&[0xfd, 0x03, 5, 0, 0xf0, 0, 8, 0]);
        let stats = [
            0u32, 0, 22215, 1819964, 1745098, 55278, 85193, 85225, 30558959, 1293413753,
        ];
        for (i, v) in stats.iter().enumerate() {
            buf[52 + 4 * i..56 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
        let info = parse_hci_dev_info(&buf).unwrap();
        assert_eq!(info.name, "hci0");
        assert_eq!(
            (info.acl_mtu, info.acl_pkts, info.sco_mtu, info.sco_pkts),
            (1021, 5, 240, 8)
        );
        assert_eq!(info.stats.byte_tx, 1293413753);
        assert_eq!(info.stats.acl_rx, 55278);
        assert!(parse_hci_dev_info(&buf[..50]).is_none());
    }

    #[test]
    fn pw_top_rows() {
        let text = "\
S   ID  QUANT   RATE    WAIT    BUSY   W/Q   B/Q  ERR FORMAT           NAME 
C   30      0      0    ---     ---   ---   ---     0                  Dummy-Driver
R  102   2048  48000  77.1us 105.4us  0.00  0.00    3   S24_32 2 48000 bluez_output.00_11_22_33_44_55.1
R  115      0      0   5.3us   9.5us  0.00  0.00    0         F32P 2 0  + bluez_output.00:11:22:33:44:55
R  135   3307  44100  14.7us  40.2us  0.00  0.00    0    F32LE 2 44100  + Firefox
R  102   2048  48000  80.0us 101.0us  0.00  0.00    4   S24_32 2 48000 bluez_output.00_11_22_33_44_55.1
";
        let rows = parse_pw_top(text);
        let sink = rows.iter().find(|r| r.id == 102).unwrap();
        assert!(sink.driver);
        assert_eq!((sink.quantum, sink.rate, sink.xruns), (2048, 48000, 4));
        assert_eq!(sink.wait_us, Some(80.0));
        assert_eq!(sink.format, "S24_32 2 48000");
        let ff = rows.iter().find(|r| r.id == 135).unwrap();
        assert!(!ff.driver);
        assert_eq!(ff.driver_id, Some(102));
        assert_eq!(
            rows.iter().find(|r| r.id == 115).unwrap().driver_id,
            Some(102)
        );
        assert_eq!(ff.name, "Firefox");
        assert_eq!(ff.format, "F32LE 2 44100");
        assert_eq!(rows.iter().find(|r| r.id == 30).unwrap().wait_us, None);
    }

    #[test]
    fn plugin_log_lines() {
        let text = "\
2026-12-11T17:52:37-0800 host wireplumber[1]: aptx-adaptive: row profile=Hq period=19ms bitrate=270kbps payload=656B
2026-12-11T17:52:37-0800 host wireplumber[1]: aptx-adaptive: level 3 -> 2 (270k -> 204k)
2026-12-11T17:52:38-0800 host wireplumber[1]: aptx-adaptive: level 2 -> 3 (204k -> 270k) reason=drained
2026-12-11T17:52:39-0800 host wireplumber[1]: aptx-adaptive: level 3 -> 4 (270k -> 340k) reason=drained
2026-12-11T17:52:57-0800 host wireplumber[1]: aptx-adaptive: drift: host clock +1275.6 ppm vs monotonic, backlog (PipeWire unsent) 0/21/1336 bytes (min/avg/max), audio ahead +12.8 ms, level 4
2026-12-11T17:53:00-0800 host wireplumber[1]: aptx-adaptive: level 4 -> 3 (340k -> 270k) reason=queue
";
        let log = parse_plugin_log(text);
        assert_eq!(
            log.row.as_deref(),
            Some("profile=Hq period=19ms bitrate=270kbps payload=656B")
        );
        assert_eq!(log.levels.len(), 4);
        assert_eq!(log.levels[0].reason, "");
        assert_eq!(log.levels[3].reason, "queue");
        assert_eq!(log.levels[3].at, "17:53:00");
        assert_eq!((log.level, log.kbps), (Some(3), Some(270)));
        let d = log.drift.unwrap();
        assert_eq!(
            (d.backlog_min, d.backlog_avg, d.backlog_max, d.level),
            (0, 21, 1336, 4)
        );
        assert_eq!(d.ppm, Some(1275.6));
        assert_eq!(d.ahead_ms, Some(12.8));
        // A new row (reconnect) starts the timeline over.
        let log = parse_plugin_log(&format!(
            "{text}x aptx-adaptive: row profile=Ll period=10ms bitrate=270kbps payload=348B\n"
        ));
        assert!(log.levels.is_empty() && log.drift.is_none());
    }
}
