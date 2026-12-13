# Architecture

```
bluez.rs      BlueZ over the system D-Bus (zbus): devices, roles, battery, remote A2DP endpoints, transports
pw.rs         PipeWire graph from `pw-dump` JSON: devices+profiles, nodes, ports, links, default metadata; actions via pactl/pw-metadata/pw-link
wp_config.rs  WirePlumber config: effective `bluez5.codecs`, installed codec plugins, rewrite with backup
model.rs      Snapshot = join of the above into one Headset per device + stream views; pure `build()` for tests
doctor.rs     Checks over a Snapshot -> Findings with Fixes; Actions are data, applied by `apply_action`
tray.rs       ksni StatusNotifierItem; sends messages to a tokio loop that applies actions and refreshes; keeps vendor sessions open
vendor/       VendorControl trait + detect(); rfcomm.rs / l2cap.rs (AF_BLUETOOTH client sockets via libc); bose.rs (BMAP); aap.rs (Apple)
main.rs       clap CLI
```

## Why `pw-dump` rather than libpipewire

Milestone 1 needs device params (EnumProfile/Profile), nodes, ports, links and
metadata. `pw-dump` gives all of it as JSON in one call with no bindgen or
clang in the build, and `pw-dump -m` can stream changes for the daemon later.
Parsing is isolated in `pw::parse`, so a native backend is a drop-in.

## Facts the checks rely on

- `bluez5.codecs` in WirePlumber filters every codec, including HFP ones
  (`cvsd`, `msbc`, `lc3_swb`). SBC, CVSD and LC3 are always enabled. A list
  of only A2DP codecs removes the headset profile (PipeWire logs
  "failed to get HFP codec N" and "failed to create transport").
- When WirePlumber restarts while a headset stays connected, BlueZ unregisters
  the A2DP endpoints and the device's remote SEPs disappear until the next
  connect. The card then shows only headset profiles.
- PipeWire 1.6 keeps one public `bluez_output.<addr>` / `bluez_input.<addr>`
  node across profile switches, with `bluez_*_internal` nodes carrying the
  negotiated codec in `api.bluez5.codec`.
- Some apps (Firefox) create streams with `node.dont-reconnect`. When the
  target node vanishes, WirePlumber will not move them; they sit idle with
  ports but no links. `pw-metadata` retargeting does nothing for those, only
  `pw-link` port by port does, and the app may then tear the stream down and
  make a new one.
- A running `Stream/Input/Audio` node means a call is up. Never restart
  WirePlumber or reconnect the device then.
- Codec plugins are found by file name in `SPA_PLUGIN_DIR` (first hit wins),
  so a per-user `bluez5/libspa-codec-bluez5-aptx.so` shadows the system aptX
  plugin; `wp_config::installed_codecs` walks the dirs in that order and sniffs
  the file for `aptx_adaptive` because the name says nothing. A2DP card
  profiles are enumerated by codec *id* from PipeWire's `type-info` table: a
  codec whose id has no row (aptX Adaptive HQ, 0x303, on a stock 1.6 plugin)
  can never appear as a profile, which is why the HQ layout needs the patched
  system plugin (`APTX_HQ_MARKER`). The plugin's HQ/LL profiles report
  `api.bluez5.codec` as `aptx_adaptive_hq` / `aptx_adaptive_ll` on the same
  endpoint, hence `model::same_codec_family`.

## Shared protocol library (`crates/audiodev` & `crates/audiodev-uniffi`)

Protocol framing, state machines, model tables, multi-band EQ descriptors, and
self-describing `Setting` schemas live in the sans-IO `audiodev` crate with no
Linux or Android dependencies. `btaudioctl` plugs in Linux AF_BLUETOOTH
RFCOMM/L2CAP sockets; Android (`gemstone`) loads `audiodev-uniffi` via UniFFI
Kotlin bindings (`scripts/build-android-uniffi.sh`) and plugs in Android
`BluetoothSocket` / USB host discovery. `btaudioctl protocols` renders the
protocol catalog as Markdown directly from the same definitions (`docs/protocols.md`).

## Vendor adapters

`vendor::detect` delegates to `audiodev::detect_vendor` over the BlueZ record
(vendor/product id, service UUIDs, and device name). `vendor::open` returns a
`Box<dyn VendorControl>` with blocking `status()` / `apply(&VendorCommand)`;
callers run it under `spawn_blocking`. The tray keeps one session per device
open and re-reads settings every 30 s or right after a command.

- **Bose BMAP** (`crates/audiodev/src/protocol/bose_bmap.rs`, `vendor/bose.rs`):
  RFCOMM channel 2 (8/9 probed), 4-byte header `[fblock, func, op, len]`.
  GET/SETGET/START need no auth; SET does and is never used. Verified for the
  QC Ultra 2 family (0x4082/0x4083); exposes full modes, ANC level, ActiveSense,
  spatial, wind block, sidetone, multipoint, auto-pause, and 3-band EQ as both
  typed fields and generic `Setting`s / `EqBand`s.
- **Apple AAP** (`crates/audiodev/src/protocol/apple_aap.rs`, `vendor/aap.rs`):
  L2CAP PSM 0x1001 over BR/EDR, SEQPACKET, unprivileged. Fixed handshake, then
  device info, 40+ settings (including call controls 0x24 and charge limit
  0x3B), battery per part, ear detection, and rename. See `docs/apple-aap.md`.
- **Qualcomm GAIA v3** (`crates/audiodev/src/protocol/gaia_v3.rs`): RFCOMM
  GAIA v3 framing (`0xFF 0x03`) for Sennheiser Momentum 4 / Accentum / MTW and
  other QCC headsets (Core, Audio Curation / ANC, Music Processing 5-band EQ).
- **Bluetooth DACs** (`crates/audiodev/src/protocol/bt_dac.rs`): Qudelix QX and
  FiiO Control adapters exposing Bluetooth codec enable flags (LDAC, aptX
  Adaptive, aptX HD, aptX, AAC, SBC), LDAC quality, 10-band EQ, gain, DAC
  filters, charge limit, and UAC mode.
- **Microsoft Surface Headphones** (`crates/audiodev/src/protocol/surface.rs`):
  13-step ANC dial, modes, 5-band EQ, voice prompts, and auto-pause.

Vendor-specific knobs live in `VendorStatus::settings` as generic `Setting`s
(toggle, choice, range, flags, text, info) with a key, and multi-band EQ lives
in `VendorStatus::eq_bands` (rendered as simple vertical sliders on a
horizontal plane in the HUD and in Gemstone). The CLI exposes `set <device>
<key> <value>` and `eq-band <device> <band> <db>`.

## HUD (`hud`, feature `hud`)

The tray and the HUD are one process. `tray::Engine` is the working half
(refresh the snapshot, keep one vendor control session per headset, carry out
menu actions); `tray::run` drives it from a plain tokio loop when the feature
is off. With it on, `hud::run` owns the main thread with an iced *daemon*
(no window until the tray icon is clicked, no exit when it closes) and the
engine sits behind an async mutex on a tokio runtime the HUD creates, so every
tray message and every HUD action go through the same `Engine::handle`, and
the menu and the window show the same `tray::Shared` picture. The vendor
session is shared for a reason: a headset accepts one RFCOMM control
connection, so a second window-side session would fail. The HUD never talks
to BlueZ or PipeWire directly; it sends `tray::Msg`.

Two ways onto the screen, one `update`/`view`. A Wayland client cannot place
a toplevel window, so where the compositor offers `zwlr_layer_shell_v1`
(probed over a throwaway connection at start, because the layer-shell runtime
aborts without it) the HUD runs on `iced_layershell`: the daemon starts in
`Background` mode with no surface, and a tray click opens one layer surface
anchored to all four edges with no exclusive zone of its own, so it takes the
work area (panels keep their place and stay clickable) and the flyout box is
aligned inside it to the corner the click came from (`activate(x, y)` from
the host, bottom right when it says nothing). The rest of the surface is
clear; it holds the keyboard (`Exclusive`, so Escape works) and a click on it
closes the flyout. Without layer shell, `iced::daemon` opens a borderless
always-on-top window that closes on focus loss. The tray's `ItemIsMenu` is
false only with the feature on, so a left click reaches `activate` instead of
opening the menu.

`Cargo.lock` pins `winit-core`/`winit-common` to 0.31.0-beta.2: the
`iced_exdevtools` that `iced_layershell` 0.19 pulls in does not build against
beta.5 (a non-exhaustive enum). `cargo update` will undo that; keep the pin
until upstream catches up.

## Stats (`stats`)

`btaudioctl stats` and the HUD's stats page read four side channels a normal
user can: the HCI device counters (the `HCIGETDEVINFO` ioctl on a raw
Bluetooth socket, which needs no capability because it never binds),
`pw-top -b` for per-node quantum, rate, wait/busy and xruns (the public bluez
node is a follower; the driver node it runs under carries the numbers), the
A2DP transport's `Delay` and `Volume` from BlueZ, and the aptX Adaptive
plugin's own journal lines (negotiated row, level changes with their reason,
the periodic drift line). Each parser is a pure function with a fixture test.

## Auto-connect (`autoconnect`)

A headset paired to two hosts connects to whichever it last saw. BlueZ has
no "don't accept this device today" switch; the one primitive that refuses
a paired device at the host is `org.bluez.Device1.Blocked`, which the kernel
enforces before any profile comes up. btaudioctl keeps the user's choice in
its own preferences file (`$XDG_CONFIG_HOME/btaudioctl/prefs.json`,
`auto_connect` per address, defaults omitted) and *reconciles* it onto
`Blocked`: off and disconnected means blocked; a hand connection lifts the
block for the session; the tray's refresh loop, `disconnect` and `doctor
--fix` put it back once the link drops. Reconciliation is a pure function
of the snapshot (`autoconnect::drift`) so the doctor check, the tray and
the tests share one rule. The choice never drops a live link: turning it off
while connected takes effect at the next disconnect.

## aptX Adaptive settings (`wp_config::AptxConfig`)

The codec plugin is configured by environment variables of the WirePlumber
user service. `AptxConfig` is the typed model of btaudioctl's one systemd
drop-in per service (`aptx-adaptive.conf`, the same file the installer
writes): an ordered `KEY=VALUE` list with accessors for the managed keys, so
unknown keys survive a round trip. Writes are atomic (temp file + rename) and
followed by `daemon-reload`; nothing restarts. Applying is the same two
`doctor` actions (restart WirePlumber, reconnect) behind the same audio-active
guard. The per-headset timing override uses the plugin's own
`APTX_ADAPTIVE_SOURCE_TYPE_OVERRIDES` format; `APTX_ADAPTIVE_ST0` is handled
as presence-only because the plugin reads it that way. The adaptation knobs
(`max-level`, `adaptation`, `climb-hold`, `ttp`, `ttp-hq`) map one-to-one onto
environment variables that btaudioctl's own patch adds to the plugin
(`contrib/aptx-adaptive/patches/aptx-adaptive-linux-abr.patch`): the policy
lives in the codec, where the backlog is visible per send, and btaudioctl only
configures it. That is the rule for stack components btaudioctl replaces or
patches: the component owns the real-time decision, btaudioctl owns the
configuration surface and the diagnosis.
