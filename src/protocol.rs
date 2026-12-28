//! DualSense wire format: input parsing, output building, trigger effects.
//! Byte-by-byte notes are in PROTOCOL.md.

pub const SONY_VID: u16 = 0x054C;
pub const PIDS: [(u16, &str); 2] = [(0x0CE6, "DualSense"), (0x0DF2, "DualSense Edge")];
pub const INPUT_LEN: usize = 63;
pub const COMMON_LEN: usize = 47;

// ----------------------------------------------------------------- input ----

/// (name, byte offset in the input payload, bit mask). Bit i of `State::buttons`.
const BITS: [(&str, usize, u8); 19] = [
    ("square", 7, 0x10), ("cross", 7, 0x20), ("circle", 7, 0x40), ("triangle", 7, 0x80),
    ("l1", 8, 0x01), ("r1", 8, 0x02), ("l2_click", 8, 0x04), ("r2_click", 8, 0x08),
    ("create", 8, 0x10), ("options", 8, 0x20), ("l3", 8, 0x40), ("r3", 8, 0x80),
    ("ps", 9, 0x01), ("touchpad", 9, 0x02), ("mute", 9, 0x04),
    ("fn_left", 9, 0x10), ("fn_right", 9, 0x20), ("paddle_left", 9, 0x40), ("paddle_right", 9, 0x80),
];
const DPAD: [&str; 4] = ["dpad_up", "dpad_right", "dpad_down", "dpad_left"];
/// d-pad hat value -> mask over DPAD
const HAT: [u8; 8] = [0b0001, 0b0011, 0b0010, 0b0110, 0b0100, 0b1100, 0b1000, 0b1001];

pub fn button_names() -> impl Iterator<Item = &'static str> {
    BITS.iter().map(|b| b.0).chain(DPAD)
}

pub fn button_bit(name: &str) -> u32 {
    button_names().position(|n| n == name).map_or(0, |i| 1 << i)
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Touch {
    pub active: bool,
    pub id: u8,
    pub x: u16, // 0..1919
    pub y: u16, // 0..1079
}

#[derive(Clone, Copy, Default, Debug)]
pub struct State {
    pub lx: u8,
    pub ly: u8,
    pub rx: u8,
    pub ry: u8,
    pub l2: u8,
    pub r2: u8,
    pub buttons: u32,
    pub gyro: [f32; 3],  // deg/s: pitch, yaw, roll
    pub accel: [f32; 3], // g
    pub sensor_time_us: f64,
    pub touches: [Touch; 2],
    pub battery: u8,
    pub charge: &'static str,
    pub headphones: bool,
    pub headset_mic: bool,
    pub mic_muted: bool,
    pub r2_effect: u8,
    pub l2_effect: u8,
    /// How far each trigger is through its effect; 2 = past a gun click.
    pub r2_status: u8,
    pub l2_status: u8,
}

impl State {
    pub fn pressed(&self, name: &str) -> bool {
        self.buttons & button_bit(name) != 0
    }
    #[cfg(test)]
    pub fn pressed_names(&self) -> Vec<&'static str> {
        button_names().enumerate().filter(|(i, _)| self.buttons >> i & 1 != 0).map(|(_, n)| n).collect()
    }
}

#[derive(Clone, Copy)]
pub struct Calibration {
    gyro_scale: [f32; 3],
    accel_bias: [f32; 3],
    accel_scale: [f32; 3],
}

impl Default for Calibration {
    fn default() -> Self {
        Calibration { gyro_scale: [2000.0 / 32767.0; 3], accel_bias: [0.0; 3], accel_scale: [1.0 / 8192.0; 3] }
    }
}

impl Calibration {
    /// Feature report 0x05 (data[0] is the report id).
    pub fn from_report(data: &[u8]) -> Self {
        let mut c = Calibration::default();
        if data.len() < 35 {
            return c;
        }
        let v: Vec<f32> = (0..17).map(|i| i16::from_le_bytes([data[1 + i * 2], data[2 + i * 2]]) as f32).collect();
        let speed_2x = v[9] + v[10];
        for i in 0..3 {
            let den = (v[3 + i * 2] - v[i]).abs() + (v[4 + i * 2] - v[i]).abs();
            if den != 0.0 {
                c.gyro_scale[i] = speed_2x / den;
            }
            let (plus, minus) = (v[11 + i * 2], v[12 + i * 2]);
            let range = plus - minus;
            if range != 0.0 {
                c.accel_bias[i] = plus - range / 2.0;
                c.accel_scale[i] = 2.0 / range;
            }
        }
        c
    }
}

pub fn parse_input(p: &[u8], cal: &Calibration) -> State {
    let mut buttons = 0u32;
    for (i, (_, offset, mask)) in BITS.iter().enumerate() {
        if p[*offset] & mask != 0 {
            buttons |= 1 << i;
        }
    }
    if let Some(dirs) = HAT.get((p[7] & 0x0F) as usize) {
        buttons |= (*dirs as u32) << BITS.len();
    }
    let word = |at: usize| i16::from_le_bytes([p[at], p[at + 1]]) as f32;
    let touch = |at: usize| Touch {
        active: p[at] & 0x80 == 0,
        id: p[at] & 0x7F,
        x: (p[at + 2] as u16 & 0x0F) << 8 | p[at + 1] as u16,
        y: (p[at + 3] as u16) << 4 | p[at + 2] as u16 >> 4,
    };
    let (level, charging) = (p[52] & 0x0F, p[52] >> 4);
    State {
        lx: p[0],
        ly: p[1],
        rx: p[2],
        ry: p[3],
        l2: p[4],
        r2: p[5],
        buttons,
        gyro: std::array::from_fn(|i| word(15 + i * 2) * cal.gyro_scale[i]),
        accel: std::array::from_fn(|i| (word(21 + i * 2) - cal.accel_bias[i]) * cal.accel_scale[i]),
        sensor_time_us: u32::from_le_bytes([p[27], p[28], p[29], p[30]]) as f64 / 3.0,
        touches: [touch(32), touch(36)],
        battery: match charging {
            2 => 100,
            0 | 1 => (level * 10 + 5).min(100),
            _ => 0,
        },
        charge: match charging {
            0x0 => "discharging",
            0x1 => "charging",
            0x2 => "full",
            0xA => "not charging (voltage/temperature)",
            0xB => "not charging (temperature)",
            0xF => "charging error",
            _ => "unknown",
        },
        headphones: p[53] & 0x01 != 0,
        headset_mic: p[53] & 0x02 != 0,
        mic_muted: p[53] & 0x04 != 0,
        r2_status: p[41] >> 4,
        l2_status: p[42] >> 4,
        r2_effect: p[47] & 0x0F,
        l2_effect: p[47] >> 4,
    }
}

// ------------------------------------------------------- trigger effects ----
// 11-byte block: mode + 10 parameters. Zones 0 (released) .. 9 (fully pulled).

pub type Block = [u8; 11];
pub const TRIGGER_OFF: Block = [0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

fn block(mode: u8, params: &[u8]) -> Block {
    let mut b = [0; 11];
    b[0] = mode;
    b[1..1 + params.len()].copy_from_slice(params);
    b
}

/// Per-zone strengths (0 = zone inactive, 1..8) packed into bytes 1..6.
fn zones(levels: &[i32; 10]) -> [u8; 6] {
    let (mut active, mut bits) = (0u16, 0u32);
    for (i, &s) in levels.iter().enumerate() {
        if s > 0 {
            active |= 1 << i;
            bits |= ((s.clamp(1, 8) - 1) as u32) << (3 * i);
        }
    }
    let (a, b) = (active.to_le_bytes(), bits.to_le_bytes());
    [a[0], a[1], b[0], b[1], b[2], b[3]]
}

fn from_position(position: i32, strength: i32) -> [i32; 10] {
    std::array::from_fn(|i| if i as i32 >= position { strength } else { 0 })
}

fn pair_of_zones(start: i32, end: i32) -> [u8; 2] {
    (1u16 << start | 1u16 << end).to_le_bytes()
}

/// For a gun-click effect: the trigger positions (0..255) below which it is
/// cocked again, and by which it has surely clicked. None for other effects.
pub fn click_points(block: &Block) -> Option<(u8, u8)> {
    let zones = u16::from_le_bytes([block[1], block[2]]);
    if block[0] != 0x25 || zones == 0 {
        return None;
    }
    let (start, end) = (zones.trailing_zeros(), 15 - zones.leading_zeros());
    let at = |zone: u32| (zone * 255 / 10).min(250) as u8;
    Some((at(end.saturating_sub(1).max(start)), at(end + 1)))
}

/// What a game should see of a trigger with a gun click: nothing until the
/// click gives way, then fully pulled until it is cocked again.
pub fn click_gate(fired: &mut bool, value: u8, status: u8, (cocked, surely): (u8, u8)) -> u8 {
    if value >= surely || (status == 2 && value >= cocked) {
        *fired = true;
    } else if value < cocked {
        *fired = false;
    }
    if *fired {
        255
    } else {
        0
    }
}

pub fn trig_feedback(position: i32, strength: i32) -> Block {
    let (position, strength) = (position.clamp(0, 9), strength.clamp(0, 8));
    if strength == 0 {
        return TRIGGER_OFF;
    }
    block(0x21, &zones(&from_position(position, strength)))
}

pub fn trig_multi_feedback(levels: &[i32; 10]) -> Block {
    if levels.iter().all(|&s| s == 0) {
        return TRIGGER_OFF;
    }
    block(0x21, &zones(levels))
}

pub fn trig_slope(start: i32, end: i32, start_strength: i32, end_strength: i32) -> Block {
    let start = start.clamp(0, 8);
    let end = end.clamp(start + 1, 9);
    let (a, b) = (start_strength.clamp(1, 8), end_strength.clamp(1, 8));
    let levels = std::array::from_fn(|i| {
        let i = i as i32;
        if i < start {
            0
        } else if i > end {
            b
        } else {
            (a as f32 + (b - a) as f32 * (i - start) as f32 / (end - start) as f32).round_ties_even() as i32
        }
    });
    trig_multi_feedback(&levels)
}

pub fn trig_weapon(start: i32, end: i32, strength: i32) -> Block {
    let start = start.clamp(2, 7);
    let end = end.clamp(start + 1, 8);
    let strength = strength.clamp(0, 8);
    if strength == 0 {
        return TRIGGER_OFF;
    }
    let z = pair_of_zones(start, end);
    block(0x25, &[z[0], z[1], strength as u8 - 1])
}

pub fn trig_vibration(position: i32, amplitude: i32, frequency: i32) -> Block {
    let (position, amplitude) = (position.clamp(0, 9), amplitude.clamp(0, 8));
    let frequency = frequency.clamp(0, 255) as u8;
    if amplitude == 0 || frequency == 0 {
        return TRIGGER_OFF;
    }
    let z = zones(&from_position(position, amplitude));
    block(0x26, &[z[0], z[1], z[2], z[3], z[4], z[5], 0, 0, frequency])
}

pub fn trig_bow(start: i32, end: i32, strength: i32, snap: i32) -> Block {
    let start = start.clamp(0, 7);
    let end = end.clamp(start + 1, 8);
    let (strength, snap) = (strength.clamp(0, 8), snap.clamp(0, 8));
    if strength == 0 || snap == 0 {
        return TRIGGER_OFF;
    }
    let z = pair_of_zones(start, end);
    block(0x22, &[z[0], z[1], ((strength - 1) | (snap - 1) << 3) as u8])
}

pub fn trig_galloping(start: i32, end: i32, first_foot: i32, second_foot: i32, frequency: i32) -> Block {
    let start = start.clamp(0, 8);
    let end = end.clamp(start + 1, 9);
    let first = first_foot.clamp(0, 6);
    let second = second_foot.clamp(first + 1, 7);
    let frequency = frequency.clamp(0, 255) as u8;
    if frequency == 0 {
        return TRIGGER_OFF;
    }
    let z = pair_of_zones(start, end);
    block(0x23, &[z[0], z[1], (second | first << 3) as u8, frequency])
}

pub fn trig_machine(start: i32, end: i32, amp_a: i32, amp_b: i32, frequency: i32, period: i32) -> Block {
    let start = start.clamp(0, 8);
    let end = end.clamp(start + 1, 9);
    let frequency = frequency.clamp(0, 255) as u8;
    if frequency == 0 {
        return TRIGGER_OFF;
    }
    let z = pair_of_zones(start, end);
    let pair = (amp_a.clamp(0, 7) | amp_b.clamp(0, 7) << 3) as u8;
    block(0x27, &[z[0], z[1], pair, frequency, period.clamp(0, 255) as u8])
}

/// A named effect with its adjustable numbers: (name, min, max, default).
pub struct Effect {
    pub name: &'static str,
    pub params: &'static [(&'static str, i32, i32, i32)],
    build: fn(&[i32]) -> Block,
}

impl Effect {
    /// `values` in the order of `params`; missing ones take the default.
    pub fn build(&self, value: impl Fn(&str) -> Option<i32>) -> Block {
        let v: Vec<i32> =
            self.params.iter().map(|&(n, lo, hi, d)| value(n).unwrap_or(d).clamp(lo, hi)).collect();
        (self.build)(&v)
    }
}

pub const EFFECTS: [Effect; 8] = [
    Effect { name: "off", params: &[], build: |_| TRIGGER_OFF },
    Effect {
        name: "feedback",
        params: &[("position", 0, 9, 3), ("strength", 0, 8, 5)],
        build: |v| trig_feedback(v[0], v[1]),
    },
    Effect {
        name: "slope",
        params: &[("start", 0, 8, 1), ("end", 1, 9, 8), ("start_strength", 1, 8, 1), ("end_strength", 1, 8, 8)],
        build: |v| trig_slope(v[0], v[1], v[2], v[3]),
    },
    Effect {
        name: "weapon",
        params: &[("start", 2, 7, 2), ("end", 3, 8, 5), ("strength", 0, 8, 8)],
        build: |v| trig_weapon(v[0], v[1], v[2]),
    },
    Effect {
        name: "vibration",
        params: &[("position", 0, 9, 1), ("amplitude", 0, 8, 6), ("frequency", 1, 255, 30)],
        build: |v| trig_vibration(v[0], v[1], v[2]),
    },
    Effect {
        name: "bow",
        params: &[("start", 0, 7, 1), ("end", 1, 8, 6), ("strength", 0, 8, 6), ("snap", 0, 8, 6)],
        build: |v| trig_bow(v[0], v[1], v[2], v[3]),
    },
    Effect {
        name: "galloping",
        params: &[
            ("start", 0, 8, 1), ("end", 1, 9, 9), ("first_foot", 0, 6, 2),
            ("second_foot", 1, 7, 5), ("frequency", 1, 40, 4),
        ],
        build: |v| trig_galloping(v[0], v[1], v[2], v[3], v[4]),
    },
    Effect {
        name: "machine",
        params: &[
            ("start", 0, 8, 1), ("end", 1, 9, 9), ("amp_a", 0, 7, 7),
            ("amp_b", 0, 7, 4), ("frequency", 1, 255, 20), ("period", 0, 20, 3),
        ],
        build: |v| trig_machine(v[0], v[1], v[2], v[3], v[4], v[5]),
    },
];

pub fn effect(name: &str) -> Option<&'static Effect> {
    EFFECTS.iter().find(|e| e.name == name)
}

// ---------------------------------------------------------------- output ----

pub const PLAYER_LEDS: [u8; 6] = [0x00, 0x04, 0x0A, 0x15, 0x1B, 0x1F];

/// Speaker routing and volumes; `None` in `Output` means leave audio alone.
#[derive(Clone, Copy, Debug)]
pub struct Audio {
    pub speaker: bool, // false = headphone jack
    pub speaker_volume: u8,
    pub headphone_volume: u8,
    pub mic_volume: u8,
    pub mic_cleanup: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Output {
    pub rumble_left: u8,  // heavy motor
    pub rumble_right: u8, // light motor
    pub r2: Block,
    pub l2: Block,
    pub lightbar: [u8; 3],
    pub player_leds: u8,
    pub led_brightness: u8, // 0 bright, 1 medium, 2 dim
    pub mute_led: u8,       // 0 off, 1 on, 2 pulsing
    pub mic_mute: bool,
    pub audio: Option<Audio>,
    pub motor_power: u8,   // 0 full .. 7 weakest
    pub trigger_power: u8, // 0 full .. 7 weakest
    pub haptic_filter: bool, // controller's own low-pass on the actuators
    pub light_fade: u8,      // one-shot light bar animation: 1 fade in blue, 2 fade out
}

impl Default for Output {
    fn default() -> Self {
        Output {
            rumble_left: 0,
            rumble_right: 0,
            r2: TRIGGER_OFF,
            l2: TRIGGER_OFF,
            lightbar: [0, 0, 64],
            player_leds: 0,
            led_brightness: 0,
            mute_led: 0,
            mic_mute: false,
            audio: None,
            motor_power: 0,
            trigger_power: 0,
            haptic_filter: false,
            light_fade: 0,
        }
    }
}

impl Output {
    pub fn common(&self) -> [u8; COMMON_LEN] {
        let mut c = [0u8; COMMON_LEN];
        let mut flag0 = 0x04 | 0x08; // both trigger blocks
        let mut flag1 = 0x01 | 0x02 | 0x04 | 0x10 | 0x20 | 0x40; // mute LED, power save, light bar, player LEDs, haptic filter, motor power
        let mut flag2 = 0x01; // LED brightness
        if self.rumble_left > 0 || self.rumble_right > 0 {
            // Leaving these bits off hands the actuators back to audio haptics.
            flag0 |= 0x01 | 0x02;
            flag2 |= 0x04; // improved rumble (firmware 2.21+)
        }
        c[2] = self.rumble_right;
        c[3] = self.rumble_left;
        if let Some(a) = self.audio {
            flag0 |= 0x10 | 0x20 | 0x40 | 0x80;
            flag1 |= 0x80;
            c[4] = a.headphone_volume.min(127);
            c[5] = a.speaker_volume;
            c[6] = a.mic_volume.min(64);
            c[7] = if a.speaker { 3 << 4 } else { 0 } | if a.mic_cleanup { 0x0C } else { 0 };
            c[37] = 2; // speaker preamp gain
        }
        c[8] = self.mute_led;
        c[9] = if self.mic_mute { 0x10 } else { 0 };
        c[10..21].copy_from_slice(&self.r2);
        c[21..32].copy_from_slice(&self.l2);
        c[36] = (self.trigger_power & 7) << 4 | (self.motor_power & 7);
        c[39] = self.haptic_filter as u8;
        if self.light_fade != 0 {
            flag2 |= 0x02;
            c[41] = self.light_fade;
        }
        c[42] = self.led_brightness;
        c[43] = self.player_leds & 0x1F;
        c[44..47].copy_from_slice(&self.lightbar);
        (c[0], c[1], c[38]) = (flag0, flag1, flag2);
        c
    }
}

pub fn usb_report(common: &[u8; COMMON_LEN]) -> Vec<u8> {
    let mut r = vec![0x02];
    r.extend_from_slice(common);
    r
}

pub fn bt_report(common: &[u8; COMMON_LEN], seq: u8) -> Vec<u8> {
    let mut r = vec![0x31, (seq & 0x0F) << 4, 0x10];
    r.extend_from_slice(common);
    r.resize(74, 0);
    r.extend_from_slice(&bt_crc(0xA2, &r).to_le_bytes());
    r
}

pub fn bt_crc(seed: u8, data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(&[seed]);
    h.update(data);
    h.finalize()
}

/// The input payload inside a raw report, or None if it is not a valid one.
pub fn input_payload(report: &[u8], bluetooth: bool) -> Option<&[u8]> {
    if bluetooth {
        let r = report.get(..78)?;
        // While the microphone is on, the same report ID also carries its sound.
        (bt_input_ok(r) && r[1] & MIC_FLAG == 0).then(|| &r[2..2 + INPUT_LEN])
    } else {
        let r = report.get(..64)?;
        (r[0] == 0x01).then(|| &r[1..])
    }
}

const MIC_FLAG: u8 = 0x02;
const MIC_BYTES: usize = 71; // one Opus frame

fn bt_input_ok(r: &[u8]) -> bool {
    r.len() >= 78 && r[0] == 0x31 && bt_crc(0xA1, &r[..74]).to_le_bytes() == r[74..78]
}

/// The Opus-coded microphone sound inside a Bluetooth input report, if that is what it is.
pub fn mic_frame(report: &[u8]) -> Option<&[u8]> {
    (bt_input_ok(report) && report[1] & MIC_FLAG != 0).then(|| &report[3..3 + MIC_BYTES])
}

/// One-off block that ends the Bluetooth pairing light animation.
pub fn bt_lightbar_release() -> [u8; COMMON_LEN] {
    let mut c = [0u8; COMMON_LEN];
    (c[38], c[41]) = (0x02, 0x02);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gun_click_holds_the_shot_until_it_gives_way() {
        let points = click_points(&trig_weapon(2, 5, 6)).unwrap();
        assert_eq!(points, (102, 153));
        assert_eq!(click_points(&trig_feedback(0, 4)), None);
        assert_eq!(click_points(&TRIGGER_OFF), None);
        let mut fired = false;
        let mut see = |value, status| click_gate(&mut fired, value, status, points);
        // Squeezing: nothing until the controller says the click gave way.
        assert_eq!((see(40, 0), see(90, 1), see(125, 1), see(130, 2)), (0, 0, 0, 255));
        // Held, eased a little, then let go far enough to cock it again.
        assert_eq!((see(200, 2), see(110, 1), see(80, 1), see(130, 1)), (255, 255, 0, 0));
        // Without a status from the controller, the position decides.
        assert_eq!(see(160, 0), 255);
    }

    fn idle() -> [u8; INPUT_LEN] {
        let mut p = [0u8; INPUT_LEN];
        p[..4].fill(128);
        p[7] = 8; // d-pad centred
        (p[32], p[36]) = (0x80, 0x80); // no fingers
        p
    }

    fn parse(p: &[u8]) -> State {
        parse_input(p, &Calibration::default())
    }

    #[test]
    fn every_button_bit() {
        for (name, offset, mask) in BITS {
            let mut p = idle();
            p[offset] |= mask;
            assert_eq!(parse(&p).pressed_names(), vec![name]);
        }
    }

    #[test]
    fn dpad_diagonal() {
        let mut p = idle();
        p[7] = 1;
        assert_eq!(parse(&p).pressed_names(), vec!["dpad_up", "dpad_right"]);
    }

    #[test]
    fn touch_battery_and_jack() {
        let mut p = idle();
        p[32..36].copy_from_slice(&[5, 0x34, 0x72, 0x3A]);
        (p[52], p[53]) = (0x14, 0x07);
        let s = parse(&p);
        assert_eq!(s.touches[0], Touch { active: true, id: 5, x: 0x234, y: 0x3A7 });
        assert_eq!((s.battery, s.charge), (45, "charging"));
        assert!(s.headphones && s.headset_mic && s.mic_muted);
    }

    #[test]
    fn output_offsets_and_sizes() {
        let out = Output {
            r2: trig_weapon(2, 5, 8),
            l2: trig_feedback(3, 5),
            lightbar: [1, 2, 3],
            rumble_left: 9,
            rumble_right: 7,
            ..Default::default()
        };
        let c = out.common();
        assert_eq!(usb_report(&c).len(), 48);
        assert_eq!((c[2], c[3], c[10], c[21]), (7, 9, 0x25, 0x21));
        assert_eq!(c[44..47], [1, 2, 3]);
    }

    #[test]
    fn rumble_bits_only_while_rumbling() {
        assert_eq!(Output::default().common()[0] & 0x03, 0);
        assert_eq!(Output { rumble_left: 1, ..Default::default() }.common()[0] & 0x03, 0x03);
    }

    #[test]
    fn bluetooth_framing_and_crc() {
        let r = bt_report(&Output::default().common(), 3);
        assert_eq!((r.len(), r[0], r[1], r[2]), (78, 0x31, 0x30, 0x10));
        let mut input = vec![0x31, 0x01];
        input.extend_from_slice(&idle());
        input.resize(74, 0);
        input.extend_from_slice(&bt_crc(0xA1, &input).to_le_bytes());
        assert!(input_payload(&input, true).is_some());
        assert!(mic_frame(&input).is_none());
        input[77] ^= 1;
        assert!(input_payload(&input, true).is_none());
        // Microphone sound must never be read as sticks and buttons.
        input[1] = 0x03;
        let crc = bt_crc(0xA1, &input[..74]).to_le_bytes();
        input[74..].copy_from_slice(&crc);
        assert!(input_payload(&input, true).is_none());
        assert_eq!(mic_frame(&input).map(<[u8]>::len), Some(71));
    }

    #[test]
    fn known_trigger_encodings() {
        assert_eq!(trig_weapon(2, 5, 8), [0x25, 0x24, 0, 7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(trig_feedback(9, 8), [0x21, 0, 2, 0, 0, 0, 0x38, 0, 0, 0, 0]);
        assert_eq!(trig_vibration(0, 8, 40)[9], 40);
        assert_eq!(trig_feedback(3, 0), TRIGGER_OFF);
        for e in &EFFECTS {
            e.build(|_| Some(-999));
            e.build(|_| Some(999));
        }
    }
}
