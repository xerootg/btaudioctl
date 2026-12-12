# Apple Accessory Protocol (AAP) as btaudioctl uses it

What `vendor/aap.rs` relies on. Everything here comes from public
reverse-engineering notes (the LibrePods protocol docs, zeffd's `airpods`
script) and from captures made with `btaudioctl vendor <device> --dump` on
an AirPods Pro 3. Nothing below was obtained from Apple software.

## Transport

- L2CAP, PSM `0x1001`, over BR/EDR (not LE), `SOCK_SEQPACKET`: one frame per
  datagram. A plain `AF_BLUETOOTH` client socket, no privileges.
- The device accepts one AAP session at a time. A second connect attempt
  fails or stalls until the first closes. The tray holds one session per
  headset for as long as it is connected, so while the tray runs, use its
  menu or the HUD; the CLI's own session works when the tray is stopped.
- Connecting does not touch A2DP/HFP; it is safe during playback and calls.

## Session start

Three packets, in this order, then the device talks on its own:

```
00 00 04 00 01 00 02 00 00 00 00 00 00 00 00 00   handshake
04 00 04 00 4d 00 ff 00 00 00 00 00 00 00         set host features (every flag)
04 00 04 00 0f 00 ff ff ff ff                     request every notification
```

The reply to the handshake starts `01 00 04 00`; everything else is a frame
`04 00 04 00 <opcode LE16> <payload>`.

## Frames the adapter reads

| opcode | meaning | payload |
| --- | --- | --- |
| 0x001D | device info | binary prefix, then NUL-separated strings: name, model (`A####`), "Apple Inc.", serial, firmware, firmware, hardware revision, ... |
| 0x0004 | battery | `<count>` then 5 bytes per part: kind (0x01 single, 0x02 right, 0x04 left, 0x08 case), ?, level %, state (0x01 charging, 0x02 discharging, 0x04 absent), ? |
| 0x0006 | ear detection | two bytes, primary and secondary bud: 0 in ear, 1 out, 2 in case, 3 absent |
| 0x0009 | a setting | `<id> <d1> <d2> <d3> <d4>`; toggles use 0x01 on / 0x02 off |
| 0x002B | features acknowledged | opaque |
| 0x002E, 0x000E, 0x000C | connected devices / audio source | opaque, shown raw in `--dump` |
| 0x0053 | EQ / headphone accommodations | opaque, shown raw |

## Writing

A setting is written with the same 0x0009 frame. The device rarely echoes
it in the same session; the adapter keeps the written value and trusts the
next report on reconnect. Rename is opcode 0x001A:
`04 00 04 00 1a 00 01 <len> 00 <utf-8 name>`.

The listening mode is setting 0x0D: 1 off, 2 noise cancellation,
3 transparency, 4 adaptive. Setting 0x1A is the bitmask of modes in the
stem-press cycle (off 1, ANC 2, transparency 4, adaptive 8); when the device
does not report it, every mode the model has is offered (AirPods Pro 1 and
AirPods Max have no adaptive mode).

## Setting ids

The table in `aap.rs` (`DEFS`) is the source of truth; the key column is
what `btaudioctl set` takes. Ids marked raw have an encoding nobody has
verified yet, so they are shown read-only with their four bytes. A capture
of yours that disagrees with the table is worth an issue.

| id | key | encoding |
| --- | --- | --- |
| 0x01 | mic | 0 auto, 1 right, 2 left |
| 0x0A | ear-detection | on/off |
| 0x12 | hey-siri | on/off |
| 0x14, 0x15 | single-press, double-press | raw |
| 0x16 | hold-right, hold-left | byte 0 right, byte 1 left: 1 noise control, 5 Siri |
| 0x17 | press-speed | 0 default, 1 slower, 2 slowest |
| 0x18 | hold-duration | 0 default, 1 shorter, 2 shortest |
| 0x1A | mode-cycle | bitmask, see above |
| 0x1B | one-bud-anc | on/off |
| 0x1C | crown-direction | 2 default, 1 reversed |
| 0x1E | auto-answer | on/off |
| 0x1F | chime-volume | byte 0: 0..100 (byte 1 kept as reported) |
| 0x20 | connect-automatically | on/off |
| 0x23 | volume-swipe-speed | 0 default, 1 longer, 2 longest |
| 0x24 | call-controls | raw |
| 0x25 | volume-swipe | on/off |
| 0x26 | personalized-volume | on/off |
| 0x27 | software-mute | raw |
| 0x28 | conversation-awareness | on/off |
| 0x29 | loud-sound-reduction | on/off |
| 0x2C | hearing-aid | two bytes (enrolled, enabled), both 0x01 on / 0x02 off |
| 0x2E | adaptive-strength | 0..100 |
| 0x2F | hps-gain-swipe | raw |
| 0x30 | heart-rate | on/off |
| 0x31 | case-tone | on/off |
| 0x33 | hearing-assist | on/off |
| 0x34 | off-in-cycle | on/off |
| 0x35 | sleep-detection | on/off |
| 0x37, 0x38 | hearing-protection, hearing-protection-cap | raw |
| 0x3B | dynamic-end-of-charge | raw |
| 0x3E, 0x3F | uplink-eq-bud, uplink-eq-source | raw |
| 0x40 | case-tone-volume | 0..100 |
| 0x05, 0x06, 0x32, 0x36, 0x39, 0x3A, 0x3C, 0x3D, 0x41 | see table | raw |

## Models

Product names come from the model number in the device-info frame
(`model_name` in `aap.rs`). Unknown models still work: everything above is
driven by what the device reports, the name just falls back to
"Apple A####".
