# DualSense protocol notes

Unit examined: USB `054C:0CE6`, hardware `0x0514`,
firmware `0x0110002A` (update version `0x0630`, built Jul 4 2025).

Sources: this controller's HID report descriptor, Linux
`hid-playstation.c`, Nielk1's trigger effect notes, the DSX UDP example project.

## USB interfaces

| Interface | What |
|---|---|
| MI_00-02 | USB audio: 4-channel out (1-2 speaker/jack, 3-4 haptics), 2-channel mic, 48 kHz |
| MI_03 | HID gamepad |

## Reports

| Kind | ID | Bytes after ID | Use |
|---|---|---|---|
| Input | 0x01 | 63 | state, ~250 per second here |
| Output | 0x02 | 47 | all host commands |
| Feature (read) | 0x05 | 40 | motion calibration |
| Feature (read) | 0x09 | 19 | pairing info / MAC |
| Feature (read) | 0x20 | 63 | firmware and hardware versions |

Also declared, deliberately not touched (pairing, factory test, firmware update):
`0x08 0x0A 0x0B 0x0C 0x21 0x22 0x80 0x81 0x82 0x83 0x84 0x85 0xA0 0xE0 0xF0 0xF1 0xF2 0xF4 0xF5`.

Bluetooth: full input and output use report `0x31` (78 bytes) ending in a CRC32
(seed byte `0xA1` in, `0xA2` out). Reading feature `0x05` switches the pad to full reports.

## Input report (offset after ID)

| Offset | Field |
|---|---|
| 0-3 | left X, left Y, right X, right Y |
| 4-5 | L2, R2 |
| 7 | d-pad (low nibble, 8 = centered), square 10, cross 20, circle 40, triangle 80 |
| 8 | L1 01, R1 02, L2 04, R2 08, create 10, options 20, L3 40, R3 80 |
| 9 | PS 01, touchpad 02, mute 04 |
| 15-20 | gyro pitch, yaw, roll (int16) |
| 21-26 | accelerometer x, y, z (int16) |
| 27-30 | sensor time, 1/3 µs units |
| 31 | temperature (raw) |
| 32-39 | two touches: id (bit 7 = lifted), 12-bit x (0-1919), 12-bit y (0-1079) |
| 41, 42 | R2, L2 trigger feedback: status (high nibble), stop location (low) |
| 47 | active trigger effect: R2 (low nibble), L2 (high) |
| 52 | battery level (low nibble), charge state (high) |
| 53 | headphones 01, headset mic 02, mic muted 04, USB data 08, USB power 10 |

Effect codes seen on this unit in byte 47: feedback/slope 1, weapon 2, vibration 3,
bow 4, galloping 5, machine 6.

## Output report (offset after ID)

| Offset | Field |
|---|---|
| 0 | enable: rumble 01, rumble-instead-of-haptics 02, R2 04, L2 08, headphone vol 10, speaker vol 20, mic vol 40, audio control 80 |
| 1 | enable: mute LED 01, power save 02, light bar 04, player LEDs 10, haptic filter 20, motor power 40, audio control 2 80 |
| 2-3 | right motor, left motor |
| 4-6 | headphone, speaker, mic volume |
| 7 | echo cancel 04, noise cancel 08, output path (bits 4-5) |
| 8 | mute LED: off, on, pulse |
| 9 | power save / mutes (mic mute 10) |
| 10-20 | R2 effect block |
| 21-31 | L2 effect block |
| 36 | trigger (high nibble) and rumble (low) power reduction |
| 37 | speaker preamp gain |
| 38 | enable: LED brightness 01, light bar setup 02, improved rumble 04 |
| 39 | haptic low-pass filter (no measurable effect on this unit at 400 Hz) |
| 41 | light bar animation: 1 fade in blue, 2 fade out (with byte 38 bit 02) |
| 42-46 | LED brightness, player LEDs, red, green, blue |

Rumble and HD haptics share the actuators: while bits 01/02 of byte 0 are set,
audio haptics are silenced, so the app sets them only while rumbling.

## Trigger effect block (11 bytes)

Byte 0 is the mode; the pull is split into zones 0-9. Code: `src/protocol.rs`.

| Mode | Effect |
|---|---|
| 0x05 | off |
| 0x21 | resistance per zone |
| 0x25 | weapon click |
| 0x26 | vibration per zone |
| 0x22 / 0x23 / 0x27 | bow / galloping / machine (unofficial) |

Modes `0xFC-0xFE` are debug modes that can jam the triggers until reset. Never sent.

## Sound over Bluetooth

One output report every 10.67 ms. CRC32 (seed byte 0xA2) in the last four bytes.
Source: the SAxense and DS5Dongle projects. Code: `src/bt_audio.rs`.

| Bytes | Vibration only, report 0x32 (142) | With speaker, report 0x36 (398) |
|---|---|---|
| 1 | sequence number in the high half | same |
| 2-4 | 0x91, 7, 0xFE | same |
| 5-9 | audio buffer length, five times (16-127; sets the delay) | same |
| 10 | counter | same |
| 11-12 | 0x92, 64 | same |
| 13-76 | 32 haptic frames: left, right, signed 8 bit, 3000 Hz | same |
| 77-78 | | 0x93 speaker or 0x96 headphones, 200 |
| 79-278 | | one Opus frame: CELT, stereo, 10 ms, 160 kbit/s |

The controller plays each 10 ms Opus frame in 10.67 ms, so 512 source samples are
squeezed into 480 before encoding.

### Two blocks in one report

Report 0x39 (547 bytes) carries two blocks of each, one report every 21.3 ms. Bit 0x40 in
the first byte of a section means "two blocks follow"; the size stays that of one. Tried on
a real controller, both halves play. Bytes 1-10 are as above (the counter goes up by 2).

| Bytes | Report 0x39 |
|---|---|
| 11-12 | 0xD2, 64 |
| 13-140 | two haptic blocks |
| 141-142 | 0xD3 speaker or 0xD6 headphones, 200 |
| 143-542 | two Opus frames |

The Opus frame must be 200 bytes; 192 crackles.

The radio is short of turns, not of room. It took about 230 reports a second at any size
from 142 to 398 bytes, but only about 60 in bad moments, and single blocks need 94. A report
can also be held up for 20 ms, so the next ones are sent without waiting for it.

### Microphone over Bluetooth

- On: report 0x32 (142 bytes) with bytes 2-4 = 0x91, 1, 0x03 (off: last byte 0x02).
  While it is on, byte 4 of every audio report has bit 0 set.
- Sound arrives in input report 0x31 with bit 0x02 set in byte 1: one 71-byte Opus
  frame (48 kHz mono) from byte 3. These reports carry no buttons and must be skipped
  by the input parser.

