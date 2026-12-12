# Hearing aid and audiograms on AirPods: what is known

Research notes behind a future `btaudioctl hearing` command. Facts are
marked verified (from a cited source or a probe on an AirPods Pro 3 from
this repo) or inferred. Nothing here comes from Apple software.

## Summary

- The audiogram does **not** travel over AAP. iOS writes a 104-byte blob
  of little-endian floats to a GATT characteristic (ATT handle 0x002A on
  AirPods Pro 2) over ATT on BR/EDR, L2CAP PSM 0x001F. The buds take raw
  thresholds in dB HL; Apple's fitting formula runs in firmware. Verified
  from iPhone packet captures published by Rithvik Vibhu and from
  LibrePods, which writes it from Android and Linux.
- Enabling is then a short AAP sequence btaudioctl can already send:
  `hps-gain-swipe` 0x2F = 02, `hearing-assist` 0x33 = 01,
  `hearing-aid` 0x2C = 01 01, listening mode 0x0D = 03 (transparency).
- AAP opcode 0x0053 is not the audiogram. The Wireshark dissector names it
  "Personal Medical Equipment Config"; iOS sends a 140-byte frame of
  per-band gains for Media Assist / Headphone Accommodations, and an
  all-zero one after loading an audiogram.
- On the AirPods Pro 3 probed here, the characteristic exists with the
  same UUID family but every read of its service fails with ATT error 0x0E
  while the Device Information service reads fine. The service looks gated
  on the host presenting itself as an Apple device (LibrePods' Linux tool
  requires `DeviceID = bluetooth:004C:0000:0000` in BlueZ main.conf).
  Untested here yet.

## The blob (ATT handle 0x002A, verified on Pro 2)

```
02 02 64 00                   header; 0x0064 = 100 bytes follow (inferred)
8 x f32   left ear dB HL at 250, 500, 1000, 2000, 3000, 4000, 6000, 8000 Hz
f32       left amplification   -1..+1 (balance is encoded by splitting this)
f32       left tone            -1 darker .. +1 brighter
f32       left conversation boost  0 / 1
f32       left ambient noise reduction  0 less .. 1 more
8 x f32   right ear dB HL, same order
4 x f32   right amplification, tone, conversation boost, ambient noise reduction
f32       0.5  ("own voice", no observed effect)
```

iOS fills a missing 3 kHz or 6 kHz point with its neighbour before
writing; 125 Hz and 750 Hz points are dropped. Reads come back with header
`02 02 60 00`; LibrePods reads, patches byte 2 to 0x64 and writes the
value back with ATT Write Request (0x12). iOS uses Write Command (0x52).

Apple's documentation (white paper, FDA De Novo DEN230081): audiograms
must have 250, 500, 1000, 2000, 4000 and 8000 Hz; the fitting is
proprietary ("categorical loudness scaling"); the clinical range excludes
losses above 60 dB HL at 250 to 3000 Hz and 65 dB HL at 4 kHz; settings
persist in the buds.

## GATT layout of an AirPods Pro 3 (probed, firmware 8A356 era)

Discovery over ATT on PSM 0x1F from an unprivileged socket (no Exchange
MTU over BR/EDR; the buds ignore it):

| handles | service | notes |
| --- | --- | --- |
| 0x0001-0x0011 | 9bd708d7-64c7-4e9f-9ded-f6b6c4551967 | 0x0003 reads `01 01 00 04 07 02 01 01`; write/notify chars |
| 0x0012-0x002b | 7798082b-b7b7-45a6-9933-563492efe04e | a4120001..5-95c5-4d6f-9098-0f0b41457e0a; **0x002a = a4120005, props read/write-no-response/notify, CCCD 0x002b**; every read answers error 0x0E |
| 0x002c-0x003b | 0xfd44 (Apple) | five 4f8600xx chars, write/notify |
| 0x003c-0x003e | 0x1804 Tx Power | |
| 0x003f-0x004e | 0x180a Device Information | model reads `A3064`, PnP `01 4c 00 27 20 01 00`; readable |
| 0x004f-0x0052 | 4715650b-5e9d-4ac2-b898-a4fc0aa5df78 | the second AAP service UUID |
| 0x0053-0x0056 | 15190001-12f4-c226-88ed-2ac5579f2a85 | |
| 0x0057 | 0x1801 GATT | |

## Taking an audiogram on Linux

- Method: modified Hughson-Westlake (ISO 8253-1): down 10 dB after a
  response, up 5 dB after none, threshold = lowest level heard on 2 of 3
  ascents; start at 1 kHz around 40 dB; order 1k, 2k, 3k, 4k, 6k, 8k,
  500, 250 per ear; pulsed tones, randomised gaps, catch trials.
- Calibration is the hard part. dB HL needs the transducer's reference
  level per frequency (RETSPL), which Apple has for its buds and nobody has
  published. A test run from Linux produces a *relative* audiogram (dB re
  full scale) with the right shape; an absolute one needs an offset table
  from one iPhone test against ours, or a coupler measurement.

## Plan

1. `vendor/att.rs`: a small ATT client beside `l2cap.rs` (Read 0x0A,
   Read Blob 0x0C, Write Request 0x12, CCCD writes).
2. Find what unlocks the hearing service on the Pro 3: try the BlueZ
   DeviceID spoof, then the first service's write characteristics.
3. `btaudioctl hearing import <file>`: Apple Health export.xml
   (`<Audiogram>`/`<SensitivityPoint frequencyValue leftEarValue
   rightEarValue>`) or CSV `freq_hz,left_dbhl,right_dbhl`; store 0600.
4. `btaudioctl hearing load`: encode, write 0x2A, send the four AAP
   settings, verify by re-reading.
5. `btaudioctl hearing test <device>`: tones through PipeWire with ANC on
   and both buds in ear, keyboard responses, labelled uncalibrated until
   an offset table exists.

## Sources

- Packet captures: https://gist.github.com/rithvikvibhu/45e24bbe5ade30125f152383daf07016
- LibrePods (GPL-3): README, `docs/control_commands.md`, Android
  `HearingAid.kt` / `ATTManager.kt`, `linux/hearing-aid-adjustments.py`
- Wireshark dissector: https://github.com/pabloaul/apple-wireshark
- Apple white paper: https://images.apple.com/health/pdf/Hearing_Health_Features_on_AirPods_Pro_2_October_2024.pdf
- FDA De Novo DEN230081: https://www.accessdata.fda.gov/cdrh_docs/reviews/DEN230081.pdf
- HealthKit: https://developer.apple.com/documentation/healthkit/hkaudiogramsensitivitypoint
- Audiometry: https://www.interacoustics.com/audiometers/ac40/support/hughson-westlake-procedure
