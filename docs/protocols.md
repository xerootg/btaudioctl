# Supported Audio Device Protocols

# Bose BMAP

- **Protocol key:** `bose-bmap`
- **Transport:** Bluetooth Classic RFCOMM (SPP UUID `00001101-0000-1000-8000-00805f9b34fb`, channels 2, 8, 9)
- **Detection:** Vendor ID `0x009e` + SPP/BMAP service UUID

## Verified models

- QuietComfort Ultra Headphones (2nd Gen) (`0x4082`)
- QuietComfort Headphones (2nd Gen) (`0x4083`)

## Capabilities

- Listening modes (Quiet, Aware, Immersion, Cinema, plus custom slots)
- Noise cancelling strength (0–10), ANC toggle, ActiveSense / Auto-CNC
- Spatial / Immersive Audio (Off, Still/Room, Motion/Head)
- Wind Block, Sidetone (Off, Low, Medium, High), Multipoint, Auto-pause
- 3-band Equalizer (Bass, Mid, Treble, -10..+10 dB)
- Battery percent, charging state, remaining minutes, firmware, product name

## Notes

- Uses GET, SETGET, and START operations only (no auth required).
- Mode 0xff indicates custom audio settings outside any saved mode slot.
- Headsets may refuse a fresh RFCOMM connection for ~1 s right after closing one.

# Apple AAP

- **Protocol key:** `apple-aap`
- **Transport:** Bluetooth Classic L2CAP SEQPACKET on PSM `0x1001`
- **Detection:** Vendor ID `0x004c` + AAP service UUID

## Verified models

- AirPods Pro 3 (`A3063`/`A3064`/`A3065`)
- AirPods Pro / Pro 2 / AirPods 4 (ANC) / AirPods Max

## Capabilities

- Listening modes (Off, Noise cancellation, Transparency, Adaptive)
- Per-part battery (left, right, case, charging) and ear detection
- 40+ AAP settings including call controls, charge limit, hearing aid, conversation awareness, stem gestures, and device rename

## Notes

- Settings are pushed by the device after the 3-packet handshake; writes are cached optimistically when not echoed.
- Android 17 enforces PSM 128..255 on public L2CAP builder APIs, so Android uses the L2CAP fallback channel.

# Qualcomm GAIA v3

- **Protocol key:** `qualcomm-gaia`
- **Transport:** Bluetooth Classic RFCOMM (GAIA UUID `00001107-d102-11e1-9b23-00025b00a5a5`)
- **Detection:** GAIA SPP UUID, Sennheiser UUID (`63331358-23c1-11e5-b696-feff819cdc9f`), or Sennheiser VID `0x0495`

## Capabilities

- Dynamic GAIA v3 feature discovery (Core, Audio Curation / ANC, Music Processing EQ, Battery)
- ANC state, mode selection, gain slider, and wind noise reduction
- 5-band user equalizer rendered on a horizontal plane
- Full raw GAIA v3 frame dump for capturing vendor-specific extensions

## Notes

- Works across Qualcomm QCC-based Sennheiser (Momentum 4, Accentum, MTW3/4) and other GAIA v3 headphones.

# Qudelix QX

- **Protocol key:** `qudelix-qx`
- **Transport:** Bluetooth Classic RFCOMM SPP (`00001101-0000-1000-8000-00805f9b34fb`) or USB HID (64-byte reports)
- **Detection:** Device name containing `Qudelix` or USB VID `0x04d8` / `0x2fc6`

## Capabilities

- Bluetooth codec enable/disable mask (LDAC, aptX Adaptive, aptX HD, aptX, AAC, SBC)
- LDAC bitrate preference (990 / 660 / 330 kbps / Adaptive)
- 10-band equalizer rendered as horizontal-plane sliders
- DAC output gain (Normal / High), digital filter, and 80% battery charge limit

## Notes

- Codec mask changes take effect on the next Bluetooth reconnect.

# FiiO Control

- **Protocol key:** `fiio-control`
- **Transport:** Bluetooth Classic RFCOMM SPP (`00001101-0000-1000-8000-00805f9b34fb`) or USB HID
- **Detection:** USB VID `0x2972` or device name (`FiiO`, `BTR*`, `UTWS*`)

## Capabilities

- Bluetooth codec enable/disable mask (LDAC, aptX Adaptive, aptX HD, aptX, AAC, SBC)
- 10-band equalizer rendered as horizontal-plane sliders
- Output gain (Low / High), DAC filter, battery charge protection, car mode, UAC 1.0/2.0 switch

# Microsoft Surface

- **Protocol key:** `microsoft-surface`
- **Transport:** Bluetooth Classic RFCOMM (`d4c91000-8e8b-4a30-8f00-1e4a6f470000` / SPP fallback)
- **Detection:** Microsoft VID `0x0006` + Surface Headphones name or service UUID

## Capabilities

- 13-step noise cancelling dial (0..13) and listening mode presets (Ambient / Off / ANC)
- 5-band equalizer (60 Hz, 250 Hz, 1 kHz, 4 kHz, 14 kHz)
- Voice prompts toggle, on-head auto-pause, and raw frame capture

# Generic Audio

- **Protocol key:** `generic-audio`
- **Transport:** System Bluetooth / USB Audio Class metadata (no proprietary side channel)
- **Detection:** Fallback for every connected Bluetooth or USB audio device

## Verified models

- Any Bluetooth A2DP/HFP device or USB Audio Class DAC

## Capabilities

- Standard battery percentage, active Bluetooth codec, or USB sample rate and bit depth
- Vendor/product IDs and advertised service UUIDs for protocol identification

