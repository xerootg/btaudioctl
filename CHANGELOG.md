# Changelog

All notable changes to btaudioctl are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed

- The doctor knows PipeWire's `lc3_a127` call codec (LC3 at 24 kHz, HFP codec
  id 127, what AirPods Pro negotiate): a `bluez5.codecs` allowlist without it
  left those headsets with no microphone ("failed to get HFP codec 127"), and
  the fix now adds it.
- `connect`/`stats`/... lookups: an exact device name wins over fragments of
  longer names.

## [0.2.0] - 2026-12-11

### Added

- `vendor --dump`: every BMAP frame the headset sends, decoded with a
  confidence level and raw bytes; `docs/bose-bmap.md` records the layout,
  including the mode-slot settings, icons and the "no mode active" state.
- Mode slots carry their icon and settings; the tray shows "Custom" when the
  headset reports no active mode instead of "?".
- aptX Adaptive adapts on the host side: a new contrib patch
  (`aptx-adaptive-linux-abr.patch`) steps the bitrate down as soon as packets
  back up in the Bluetooth socket, holds before climbing (doubling on relapse),
  caps the ladder, and can send the headset its own time-to-play targets.
  Knobs: `aptx max-level`, `adaptation`, `climb-hold`, `ttp`, `ttp-hq`;
  `aptx mode adaptive`; a bitrate-cap submenu in the tray.

- Per-device auto-connect: `btaudioctl autoconnect <device> off` refuses the
  headset's own connection attempts (BlueZ `Blocked`, reconciled from
  btaudioctl's preferences) so it stays on your other host; a checkbox in the
  tray, `connect` / `disconnect` commands and tray items, and a doctor check
  (`autoconnect-drift`) that repairs the flag when the tray is not running.

- `btaudioctl stats <device>` (and `--json`): bitrate level with its history
  and reasons, drift and backlog, transport delay and volume, PipeWire quantum
  and xruns, HCI counters.
- A HUD: a click on the tray icon opens a flat, typographic flyout with
  quick-settings tiles (devices, stats, aptX knobs); `btaudioctl hud` opens
  it on its own. On KDE Plasma and wlroots compositors it is a layer surface
  anchored to the tray's corner above the panel (Escape or a click outside
  closes it); elsewhere a borderless window. Cargo feature `hud`, on by
  default.

### Changed

- `install-user-plugin.sh` keeps an existing drop-in on re-run (the settings
  btaudioctl saved) and swaps the library in by rename, so a rebuild never
  truncates the copy a running WirePlumber has mapped.

## [0.1.0] - 2026-12-11

First release.

### Added

- `status`, `json`: joined BlueZ + PipeWire view of paired and connected
  headsets (profile, codec, battery, streams).
- `doctor`: health checks for the Bluetooth audio stack with safe and
  disruptive fixes (`--fix`, `--allow-disruptive`, `--force`). Disruptive
  fixes are held back while audio is playing.
- `codecs`: which A2DP codecs a headset offers and which the host can use,
  with distro-specific install hints.
- `profile`, `default`, `reconnect`, `codec` (switch the A2DP codec in place).
- `aptx`: typed control of the aptX Adaptive plugin settings (per-headset
  transport timing, default timing, profile, start-low, headroom, drift log)
  with `--apply`; the timing toggle is in the tray too.
- Tray icon (StatusNotifierItem) with profile, codec and vendor controls, and
  a systemd user unit to start it with the session.
- Bose vendor controls over the BMAP RFCOMM channel: battery, listening
  modes, ANC strength, spatial audio, sidetone, wind block, multipoint,
  auto-pause, three-band EQ.
- `contrib/aptx-adaptive`: optional aptX Adaptive stack built on
  AKS-Logic/aptx-adaptive-linux, with a PipeWire 1.6 ABI patch, a no-sudo
  user-plugin installer, and a rebuild script that produces exact-version
  overlay packages for Ubuntu's PipeWire and BlueZ.

[0.2.0]: https://github.com/xerootg/btaudioctl/releases/tag/v0.2.0
[0.1.0]: https://github.com/xerootg/btaudioctl/releases/tag/v0.1.0
