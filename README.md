# btaudioctl

Bluetooth audio headset manager for Linux (PipeWire + BlueZ): one place to see
your headsets, catch the ways the stack silently breaks, fix them, and
(coming) tweak vendor settings the way the phone apps do.

Apple, Microsoft and the headset vendors integrate the whole path from radio
to app. On Linux that path is the kernel, BlueZ, PipeWire, WirePlumber, the
desktop and each app's audio layer, with a config seam between each. Most
"Bluetooth audio doesn't work" reports are one of a handful of failures at
those seams. `btaudioctl doctor` recognises them and knows the fix.

## What it does today

```
btaudioctl status              # connected headsets: battery, profile, codec, mic/music availability
btaudioctl doctor              # health checks with explained causes and fixes
btaudioctl doctor --fix        # apply fixes that cannot interrupt audio
btaudioctl doctor --fix --allow-disruptive   # also restart WirePlumber / reconnect (refused mid-call)
btaudioctl codecs <device>     # which A2DP codecs the headset offers and why you aren't using them
btaudioctl profile <device> headset-head-unit   # switch music <-> call profile
btaudioctl default <device>    # make it the default output and input
btaudioctl reconnect <device>  # drop and re-establish the link (refused while audio plays)
btaudioctl connect <device>    # connect now;  disconnect <device>  drops it (refused while audio plays)
btaudioctl autoconnect <device> off   # refuse the headset's own connection attempts (it stays on your other host)
btaudioctl codec <device> aac  # switch the A2DP codec (no reconnect); without a name, list them
btaudioctl stats <device>      # link stats: bitrate level + its history, sink delay, PipeWire timing/xruns, HCI counters
btaudioctl tray                # StatusNotifierItem tray with all of the above; a click opens the HUD
btaudioctl hud                 # the HUD on its own
```

The HUD is a flyout in the corner the tray lives in, flat and typographic
(Metro) with quick-settings tiles: the selected headset with battery and
codec, tiles for noise cancelling, auto-connect and connect / disconnect that
carry their state (and the reason when one is held), the vendor's modes, the
other devices with their own connect buttons, a stats page with the live
bitrate level, backlog and drift, and the aptX knobs. The tray icon toggles
it; Escape or a click outside closes it. On a compositor with the layer-shell
protocol (KDE Plasma, wlroots) it is a layer surface over the work area, so it
sits above the panel like the desktop's own popups; elsewhere (X11, GNOME) it
is a borderless window that closes when it loses focus. `BTAUDIOCTL_HUD=window`
or `=layer` forces one. It is the `hud` cargo feature (on by default);
`--no-default-features` builds the CLI and the context-menu tray alone, with
no GUI toolkit.

aptX Adaptive knobs (once the optional plugin below is installed; the timing
mode is the one that decides between sound and silence on a given firmware,
e.g. the QC Ultra 2nd Gen needs `host`):

```
btaudioctl aptx                               # show settings and each headset's effective timing
btaudioctl aptx timing <device> host          # source | host | default, per headset
btaudioctl aptx default-timing source         # for headsets without an override
btaudioctl aptx mode ll                       # hq | ll | adaptive;  start-low on|off;  headroom <dB>;  drift-log on|off
btaudioctl aptx max-level 5                   # auto | 2..7: cap the bitrate ladder when the top levels drop out
btaudioctl aptx adaptation on                 # step down on backlog + hold before climbing (off: upstream's socket-full rule)
btaudioctl aptx climb-hold 10000              # default | <ms> the ladder stays down after a step down
btaudioctl aptx ttp sink                      # default | sink: time-to-play targets; ttp-hq <ms> overrides HQ's
btaudioctl aptx --apply                       # restart WirePlumber + reconnect so changes take effect
```

Vendor controls, the things the phone app does — backed by the shared sans-IO
`crates/audiodev` library (also exposed to Android/Kotlin via
`crates/audiodev-uniffi`): Bose BMAP (QC Ultra Headphones 2nd Gen), Apple AAP
(AirPods & Beats), Qualcomm GAIA v3 (Sennheiser), Bluetooth DACs (Qudelix QX,
FiiO Control), and Microsoft Surface Headphones:

```
btaudioctl vendor <device>             # battery per bud, mode, ANC, ... and every named setting
btaudioctl vendor <device> --dump      # every protocol frame, decoded as far as known (docs/protocols.md)
btaudioctl mode <device> aware         # Bose: quiet | aware | immersion | cinema | <custom profile>
btaudioctl mode <device> transparency  # Apple: off | noise cancellation | transparency | adaptive
btaudioctl anc <device> 7              # noise cancelling strength 0 (ambient) .. 10 (max)
btaudioctl spatial <device> head       # off | room | head
btaudioctl sidetone <device> high      # off | low | medium | high
btaudioctl toggle <device> wind on     # wind | anc | multipoint | autopause
btaudioctl eq <device> 3 0 -2          # bass mid treble, -10..10
btaudioctl eq-band <device> 0 3.5      # adjust any single band of a 3/5/10-band EQ
btaudioctl set <device> <key> <value>  # anything else the device reports: `vendor` lists the keys
btaudioctl set <device> hold-left siri # e.g. AirPods: conversation-awareness on, chime-volume 60,
                                       #   mode-cycle anc,transparency, name "Buds", ear-detection off
btaudioctl protocols                   # print Markdown protocol & capability catalog
```

All of these are in the tray menu too, under the headset's entry. Left-click
opens the menu.

`<device>` is an address or any unique fragment of the name.

### Checks

| check | what it catches | fix |
|---|---|---|
| `hfp-missing` | headset has a mic role but PipeWire shows no headset profile; usually a `bluez5.codecs` list that forgot the call codecs | rewrite the list, restart WirePlumber, reconnect |
| `hfp-narrowband` | calls stuck on CVSD although mSBC/LC3-SWB are installed but excluded | same |
| `a2dp-missing` | music profile gone after WirePlumber restarted under a connected headset | reconnect |
| `stream-orphaned` | an app's stream points at a device node that vanished; it plays into nothing | retarget via metadata, or link port-by-port for `dont-reconnect` streams |
| `mic-idle` | the headset is the default input, but a running call records from another device (the app picked it itself), so the headset never switched to its call profile | pick the headset as the microphone in the app |
| `defaults` | the only connected headset is not the default device | set defaults |
| `codec-not-installed` / `codec-disabled` | headset supports AAC/aptX/LDAC/aptX Adaptive but the plugin is missing or excluded | distro install hint / rewrite the list |
| `autoconnect-drift` | BlueZ's `Blocked` flag disagrees with the headset's auto-connect setting (the tray keeps them in step; without it, `--fix` does) | set `Blocked` |
| `aptx-*` | the optional aptX Adaptive stack is half installed (plugin without `SPA_PLUGIN_DIR`, HQ layout on a stock PipeWire, one overlay package without the other) | re-run the installer / install both overlays |

Disruptive fixes are never applied while a stream is running unless you pass
`--force`. Nobody wants to be kicked out of a meeting by a fixer.

### aptX Adaptive

PipeWire has no aptX Adaptive encoder, so a headset like the Bose QC Ultra
falls back to AAC. `contrib/aptx-adaptive/` (installed packages: `/usr/share/btaudioctl/aptx-adaptive/`) builds the clean-room encoder from
[aptx-adaptive-linux](https://github.com/AKS-Logic/aptx-adaptive-linux) as a
per-user PipeWire plugin (no sudo; adaptive and low-latency profiles), and
optionally two Ubuntu overlay packages for the HQ profile and link-safe profile
switching. The overlays depend on the exact PipeWire/BlueZ package versions and
divert the stock files, so an Ubuntu update holds them back or removes them
instead of silently mixing versions; one script rebuilds them afterwards. See
[contrib/aptx-adaptive/README.md](contrib/aptx-adaptive/README.md).

## Install

Ubuntu / Debian: the `.deb` from the [latest release](https://github.com/xerootg/btaudioctl/releases/latest).

```sh
sudo apt install ./btaudioctl_*_amd64.deb
```

Arch: the `.pkg.tar.zst` from the same release, or build it yourself from
[`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD) (also published in the
[xerootg/arch](https://github.com/xerootg/arch) `[custom]` pacman repository):

```sh
sudo pacman -U ./btaudioctl-*-x86_64.pkg.tar.zst
```

From source, any distro (the HUD's keymap crate links libxkbcommon, so its
headers must be present: `libxkbcommon-dev` on Debian/Ubuntu, `libxkbcommon`
on Arch; `--no-default-features` needs nothing):

```sh
cargo install --path .
```

Then:

```sh
btaudioctl status
systemctl --user enable --now btaudioctl-tray.service   # tray at login; packaged unit
```

For a `cargo install`, copy `contrib/btaudioctl-tray.service` to
`~/.config/systemd/user/` first; the unit finds the binary in `~/.cargo/bin`
or `/usr/bin`.

Runtime needs: PipeWire with WirePlumber, `pw-dump`/`pw-link`/`pw-metadata`
(pipewire-bin), `pactl` (pulseaudio-utils on Ubuntu, libpulse on Arch),
BlueZ. The HUD renders with wgpu (Vulkan) and falls back to software; it
needs a Wayland or X11 session and libxkbcommon, which every desktop has.
`stats` reads the HCI counters through an unprivileged ioctl and PipeWire's
timing through `pw-top`. No root.

The tray uses the StatusNotifierItem protocol: native on Plasma, needs the
AppIndicator extension on GNOME.

## Design principles

- **Own only your own files.** btaudioctl writes exactly the files it names
  (`51-bluez-codecs.conf` under `wireplumber.conf.d`, the
  `aptx-adaptive.conf` systemd drop-ins) through the stack's own mechanisms,
  never another project's config, and every write is reversible.
- **Never surprise the audio path.** Anything that drops audio is labelled
  disruptive, held back while a stream runs, and done on request.
- **Compatible, not a replacement.** PipeWire, WirePlumber and BlueZ keep
  doing their jobs; btaudioctl adds the view, the diagnosis and the knobs the
  desktop does not have. Where that means replacing a component (the aptX
  Adaptive codec plugin), the replacement is packaged and upgrade-safe.

## Roadmap

1. Health checks, fixes, tray. Done.
2. Vendor controls behind one trait. Bose BMAP (QC Ultra 2 layout) and Apple AAP done; next Sennheiser GAIA v3.
3. Daemon with a D-Bus interface so the tray, the CLI and desktop shells share one state.
4. Event-driven updates (`pw-dump -m`, BlueZ PropertiesChanged) instead of polling.

## Design notes

See [ARCHITECTURE.md](ARCHITECTURE.md).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
