# aptX Adaptive for PipeWire (Ubuntu), kept upgrade-safe

PipeWire has no aptX Adaptive encoder. [AKS-Logic/aptx-adaptive-linux](https://github.com/AKS-Logic/aptx-adaptive-linux)
(MIT, clean-room Rust, written by an AI agent, tested by its author on one Bose QC Ultra gen 1)
provides one as a PipeWire codec plugin, but its upstream instructions patch PipeWire master and
BlueZ git by hand and pin the files with pacman's `NoUpgrade`. This directory is the Debian/Ubuntu
equivalent, split into what needs root and what does not.

| part | needs sudo | gives | script |
|---|---|---|---|
| codec plugin, per user | no | aptX Adaptive **adaptive** and **low latency** profiles | `install-user-plugin.sh` |
| patched `libspa-bluez5.so` (PipeWire) | yes | the **HQ** profile (needs codec ids PipeWire does not know) | `build-system-overlay.sh` → `.deb` |
| patched `bluetoothd` (BlueZ) | yes | profile switches without dropping the link (the Bose ignores AVDTP Abort) | same `.deb` build |

Everything is built from source on this machine; nothing binary is downloaded.

## Install

```sh
# 1. user-level plugin (no sudo, nothing restarts). Safe to re-run.
contrib/aptx-adaptive/install-user-plugin.sh

# 2. optional: the two system overlays, for HQ + robust profile switching
contrib/aptx-adaptive/build-system-overlay.sh        # builds target/aptx-overlay/out/*.deb, no sudo
sudo apt install ./target/aptx-overlay/out/*.deb     # sudo
contrib/aptx-adaptive/install-user-plugin.sh         # re-run: now turns on the three-profile layout

# 3. codec allowlist, then restart — only when no call or audio is running
btaudioctl doctor --fix          # adds aptx_adaptive{,_ll,_hq} to bluez5.codecs if you filter codecs
sudo systemctl restart bluetooth # only if step 2 was done
systemctl --user restart wireplumber pipewire
# reconnect the headset, then
btaudioctl codecs <device>
```

`btaudioctl doctor` reports a half-installed stack (plugin without `SPA_PLUGIN_DIR`, three-profile
drop-in on a stock plugin, one overlay without the other).

From a packaged install the scripts live in `/usr/share/btaudioctl/aptx-adaptive/` and build under
`~/.cache/btaudioctl/`.

## If it negotiates but plays silence

The transport timing mode is firmware-dependent. Known so far:

| headset | source-timed (`APTX_ADAPTIVE_ST0`) | host-timed |
|---|---|---|
| Bose QuietComfort Ultra Headphones (gen 1, upstream's) | clean | link restarts |
| Bose QuietComfort Ultra Headphones 2nd Gen | **silent** (negotiates, encoder runs, no sound) | clean, HQ at 427 kbps |
| Audio-Technica ATH-TWX9MK2 (upstream community report) | static / popping | clean |

The installer defaults to source-timed like upstream. Switch it and apply when nothing is playing:

```sh
btaudioctl aptx timing <device> host     # or: source | default
btaudioctl aptx --apply                  # restarts WirePlumber, reconnects the headset
btaudioctl codec <device> aptx_adaptive
journalctl --user -u wireplumber | grep 'aptx-adaptive: source-type'
```

The same toggle is in the tray under the headset. `btaudioctl aptx` shows every knob; the drop-in
it edits is `~/.config/systemd/user/wireplumber.service.d/aptx-adaptive.conf`.

## If it plays but drops out (lost frames at the top bitrates)

Upstream's plugin only lowers the bitrate when PipeWire reports the Bluetooth socket full
(`EAGAIN`: four packets of backlog), and raises it every second the socket is empty. A link that
loses packets on the air without ever filling the socket never trips that rule, so the ladder
climbs to the top level and stays there while audio stutters; `journalctl --user -u wireplumber`
shows no `level` lines at all during the dropouts. The ABR patch here makes the plugin adaptive on
the host side too:

* **backlog rule**: before every send the plugin looks at the unsent bytes (`abr_process`); three
  packets queued, or two for three sends in a row, steps the level down at once
  (`reason=queue` / `reason=backlog` in the log line).
* **climb hold**: after any step down the ladder may not climb for 5 s; a relapse within 30 s
  doubles the hold (cap 60 s), 30 s of quiet resets it. PipeWire's one-a-second climb then
  arrives as `reason=drained`.
* **ceiling**: `APTX_ADAPTIVE_MAX_LEVEL=2..7` caps the ladder (an HQ pin above it is clamped).
* **time-to-play**: `APTX_ADAPTIVE_TTP=sink` sends the headset the targets it advertises instead
  of a phone's defaults (the QC Ultra 2 asks for HQ 400 ms, the default is 200 ms), and
  `APTX_ADAPTIVE_TTP_HQ_MS=<ms>` sets HQ's outright. A longer target is more buffer for
  retransmission at the cost of lip-sync.
* `APTX_ADAPTIVE_ABR=0` turns the backlog rule off (the hold still applies);
  `APTX_ADAPTIVE_ABR_HOLD_MS=<ms>` changes the base hold (0: none, upstream's behaviour).

All of it is a `btaudioctl aptx` knob (`max-level`, `adaptation`, `climb-hold`, `ttp`, `ttp-hq`)
and the bitrate cap is in the tray; `--apply` when nothing is playing. To see it work:

```sh
btaudioctl aptx drift-log on && btaudioctl aptx --apply
journalctl --user -fu wireplumber | grep -E 'aptx-adaptive: (level|ttp|drift)'
```

## How it survives Ubuntu updates

There is no DKMS for userspace, so the overlays use the two Debian mechanisms that exist for
exactly this:

* **Exact-version dependency.** `libspa-0.2-bluetooth-aptx-adaptive` depends on
  `libspa-0.2-bluetooth (= <the version it was built from>)`, likewise `bluez-aptx-adaptive` on
  `bluez`. When Ubuntu publishes a new version, `apt upgrade` keeps that package back (it never
  removes packages) and `apt full-upgrade` removes the overlay first. A patched binary can never
  end up running against a newer PipeWire or BlueZ by accident. The cost: a PipeWire or BlueZ
  security update waits until you rebuild. `apt list --upgradable` shows it as kept back.
* **`dpkg-divert`.** The overlay diverts the stock file to `<file>.distrib` and installs its own
  at the real path. dpkg will not overwrite a diverted file, and removing the overlay package puts
  the stock file back. `apt remove libspa-0.2-bluetooth-aptx-adaptive bluez-aptx-adaptive` is the
  full rollback.
* **Rebuild script = the AUR/yay step.** After an update, `build-system-overlay.sh` reads the
  installed package versions, fetches exactly those Ubuntu source packages (with their distro
  patches), applies the patches here, builds only the two files, and packages them again. If a
  patch stops applying, it says so, and `patches/` needs a rebase (see below).

The user-level plugin is independent of all this: it only needs PipeWire 1.6.x. A PipeWire 1.7
would need a new ABI patch (the `media_codec` struct layout and interface version are internal to
PipeWire and change between minor series).

## What was changed relative to upstream aptx-adaptive-linux (commit `f21ecec`)

`patches/aptx-adaptive-linux-pipewire-1.6-abi.patch` (applied to the plugin before building):
the plugin's Rust mirror of PipeWire's `struct media_codec` was written against PipeWire master,
which has two fields (`endpoint_companion`, `combine_caps`) and interface version 17 that 1.6.x
does not have. Loading it unpatched would misalign every function pointer after `fill_caps` and
crash WirePlumber. The patch removes the two fields and sets the version to 16. Verified by loading
the plugin from a standalone C program with 1.6.2's header: codec table, capabilities and the
pass-through of the stock aptX plugin all come out right, including under
`MemoryDenyWriteExecute=yes` as WirePlumber runs.

`patches/aptx-adaptive-linux-abr.patch` (applied after the ABI patch): the host-side adaptation
described above, in a new `abr` module (a pure, clock-injected controller, unit-tested) wired into
the session's `abr_process` / `reduce_bitpool` / `increase_bitpool` paths, the `MAX_LEVEL`, `ABR`,
`ABR_HOLD_MS`, `TTP` and `TTP_HQ_MS` environment knobs, and the reason on every level log line.
The plugin's own test suite (unit + `dlopen` through the C ABI) passes with it; the three ladder
tests that assert upstream's immediate reduce/increase contract run with the hold off.

`patches/pipewire-1.6.2-aptx-adaptive-minimal.patch` (30 lines, against Ubuntu's 1.6.2 tree):
only the parts that make the HQ profile *exist*: the codec ids in `audio.h`, the rows in
`type-info.h` (profiles are enumerated by codec id, so an id without a row is invisible), the
loader's ordering table, and passing the device address to codecs (per-headset transport quirks).
Upstream's patch also rewrites the media-sink/source transport lifecycle (+500 lines against
master) and changes HFP behaviour; none of that applies to 1.6.2 cleanly and none of it is needed
for the profile to appear, so it is left out rather than ported blind.

`patches/bluez-5.85-aptx-adaptive.patch` (against Ubuntu's 5.85 tree): upstream's `0001` with one
hunk rebased (`transport.h`) and one feature removed: a world-writable `/run/aptx-adaptive/request`
file that bluetoothd polled once a second to let any local process trigger an A2DP
re-negotiation (used upstream for 44.1/96 kHz switching on R2 headsets). A root daemon taking
commands from a 0666 file is not something to ship to make a headset sound better. What remains:
keep the session when a sink never answers AVDTP Abort, restore the previous configuration when a
reconfiguration fails, and the endpoint/transport plumbing for the vendor codec. Upstream's `0002`
(HFP HF codec memory) targets a file that does not exist in 5.85 and is dropped.

## Rebasing when a patch stops applying

* PipeWire: compare `spa/plugins/bluez5/{codec-loader.c,bluez5-device.c,bluez5-dbus.c}` and
  `spa/include/spa/param/bluetooth/{audio.h,type-info.h}`; the hunks are small and commented.
* BlueZ: upstream keeps rebasing its patch; take their `0001`, drop the `rate_poll` block in
  `profiles/audio/a2dp.c` and its `a2dp.h` declarations, and re-check `transport.h`.
* Plugin ABI: diff `spa/plugins/bluez5/media-codecs.h` between the PipeWire you run and master,
  then adjust `crates/spa-codec-aptx-adaptive/src/ffi.rs` (struct fields, offset asserts,
  `SPA_VERSION_BLUEZ5_CODEC_MEDIA`).

## Status

Built and verified on Ubuntu 26.04 with PipeWire 1.6.2-1ubuntu1.3, BlueZ 5.85-4ubuntu0.5,
WirePlumber 0.5.13, on air with a QC Ultra Headphones 2nd Gen: clean audio host-timed at HQ level
5 (427 kbps), silence source-timed (see above). The ABR patch is new and its tuning (three packets,
5 s hold) comes from one link; the knobs exist so other links can report what works.
