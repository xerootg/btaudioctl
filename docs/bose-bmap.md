# Bose BMAP: what btaudioctl understands

BMAP frames are `[function block, function, operator, length, payload...]`.
Operators: 0 SET, 1 GET, 2 SETGET, 3 STATUS, 4 ERROR, 5 START, 6 RESULT,
7 PROCESSING. `btaudioctl vendor <device> --dump` prints every frame the
headset sends while answering the status queries, decoded with one of three
confidence levels, plus the raw bytes, so a capture from a new model is
immediately useful for filling this table in.

Verified on QuietComfort Ultra Headphones (2nd Gen), firmware 10.12.x. Framing
and the known addresses follow the MIT-licensed bosectl project.

| address | name | confidence | payload |
|---|---|---|---|
| 0.5 | firmware version | known | ASCII |
| 1.2 | product name | known | `00` + ASCII |
| 1.5 | noise cancelling (CNC) | known | `steps, level (0 = max ANC), ?` — byte 2 unknown (`03` seen) |
| 1.7 | equaliser | known | 4-byte groups `min, max, value, band id` |
| 1.10 | multipoint | known | bit 0 = enabled; `07` seen, upper bits unknown |
| 1.11 | sidetone | known | `enabled, level (0 off, 1 high, 2 medium, 3 low), supported mask?` |
| 1.24 | auto-pause on removal | known | `00`/`01` |
| 2.2 | battery | known | `percent, minutes-left u16 (0xffff = unknown), charging?` |
| 31.0 | modes block version | tentative | ASCII `1.0.0` |
| 31.1 | get all modes | known | START triggers a burst of 31.x STATUS frames, ends with RESULT |
| 31.2 | mode slot capabilities | tentative | `presets (4), custom slots (7), 0, 0, 0, custom-slot mask (0x7f), ? (0x02)` |
| 31.3 | current mode | known | slot index; `0xff` = no mode active (app shows "custom") |
| 31.6 | mode slot config | known, tail tentative | 48 bytes, see below |
| 31.8 | mode slot usage | tentative | `slots (11), 0, configured mask (0x1f)` |
| 31.10 | audio settings | known | `cnc, auto_cnc, spatial (0 off, 1 room, 2 head), wind_block, anc_on` |
| 31.11 | mode cycle / favourites? | unknown | `1f ff ff ff ff`; first byte matches the configured-slot mask |

Mode slot config (31.6), 48-byte layout:

| offset | field |
|---|---|
| 0 | slot index |
| 1 | 0 |
| 2 | icon id: 0x01 quiet, 0x02 aware, 0x22 immersion, 0x24 cinema, 0x15 walking |
| 3 | custom slot (0 preset, 1 user) |
| 4 | configured |
| 5 | enabled / shown |
| 6..38 | name, NUL padded (presets are localised by the app, the device sends English) |
| 38..41 | 0 |
| 41 | tentative: bitmask of the settings the slot overrides (`0x02` aware, `0x1d` custom) |
| 42..47 | `cnc, auto_cnc, spatial, wind_block, anc_on`, same order as 31.10; presets report zeros and use built-in values |
| 47 | 1 (unknown) |

Older firmware / earlier models (bosectl's layout) send a shorter frame with
the name at offset 3 and no settings; the parser handles both.

Unknown bytes are logged at `debug` level as `unsolicited bmap frame` whenever
the headset volunteers something the current query did not ask for, so
`RUST_LOG=btaudioctl=debug btaudioctl vendor <device>` captures new traffic
without a dump.
