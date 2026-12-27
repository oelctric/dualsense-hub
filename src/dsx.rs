//! DSX-compatible UDP server, so game mods made for DSX drive the triggers.
//! JSON `{"instructions":[{"type":T,"parameters":[controller, ...]}]}` on 127.0.0.1.

use serde_json::Value;

use crate::protocol::{self as p, Block};

pub const PORT: u16 = 6969;
const PORT_FILE: &str = r"C:\Temp\DualSenseX\DualSenseX_PortNumber.txt";

/// What mods have changed; a `None` field means "use the user's setting".
#[derive(Clone, Copy, Default)]
pub struct Override {
    pub l2: Option<Block>,
    pub r2: Option<Block>,
    pub lightbar: Option<[u8; 3]>,
    pub player_leds: Option<u8>,
    pub mute_led: Option<u8>,
    pub l2_threshold: Option<u8>,
    pub r2_threshold: Option<u8>,
}

impl Override {
    pub fn names(&self) -> Vec<&'static str> {
        [
            ("l2", self.l2.is_some()),
            ("l2_threshold", self.l2_threshold.is_some()),
            ("lightbar", self.lightbar.is_some()),
            ("mute_led", self.mute_led.is_some()),
            ("player_leds", self.player_leds.is_some()),
            ("r2", self.r2.is_some()),
            ("r2_threshold", self.r2_threshold.is_some()),
        ]
        .iter()
        .filter(|(_, on)| *on)
        .map(|(n, _)| *n)
        .collect()
    }
}

/// DSX "custom trigger value": a raw mode byte plus seven forces.
fn custom(mode: i32, forces: &[i32]) -> Block {
    const RAW: [u8; 17] = [0x00, 0x01, 0x21, 0x05, 0x25, 0x02, 0x22, 0x06, 0x26, 0x21, 0x21, 0x21, 0x21, 0x26, 0x26, 0x26, 0x26];
    let f = |i: usize| forces.get(i).copied().unwrap_or(0).clamp(0, 255) as u8;
    let mut b = [0u8; 11];
    b[0] = usize::try_from(mode).ok().and_then(|i| RAW.get(i).copied()).unwrap_or(0);
    for i in 0..6 {
        b[1 + i] = f(i);
    }
    b[9] = f(6);
    b
}

/// DSX TriggerMode number and its arguments -> effect block.
pub fn trigger(mode: i32, args: &[i32]) -> Option<Block> {
    let n = |i: usize, d: i32| args.get(i).copied().unwrap_or(d);
    Some(match mode {
        0 => p::TRIGGER_OFF,
        1 => p::trig_weapon(6, 8, 8), // GameCube
        2 => p::trig_feedback(0, 2),  // VerySoft
        3 => p::trig_feedback(0, 3),  // Soft
        4 => p::trig_feedback(0, 6),  // Hard
        5 => p::trig_feedback(0, 7),  // VeryHard
        6 | 7 => p::trig_feedback(0, 8),
        8 => p::trig_vibration(0, 8, n(0, 30)),
        9 => p::trig_multi_feedback(&[0, 8, 0, 8, 0, 8, 0, 8, 0, 8]), // Choppy
        10 => p::trig_feedback(0, 4),                                 // Medium
        // DSX lists 11 as a buzz with no settings, but some mods (NodixDualSense for
        // Red Dead 2) send start, end and force for their guns: give those a gun click.
        11 if args.len() >= 3 && n(1, 0) > n(0, 0) && n(2, 0) > 0 => p::trig_weapon(n(0, 2), n(1, 7), n(2, 0)),
        11 => p::trig_vibration(2, 8, 6),
        12 if !args.is_empty() => custom(n(0, 0), &args[1..]),
        13 => p::trig_feedback(n(0, 0), n(1, 0)),
        14 => p::trig_bow(n(0, 0), n(1, 8), n(2, 0), n(3, 0)),
        15 => p::trig_galloping(n(0, 0), n(1, 9), n(2, 0), n(3, 4), n(4, 0)),
        16 => p::trig_weapon(n(0, 2), n(1, 7), n(2, 0)),
        17 => p::trig_vibration(n(0, 0), n(1, 0), n(2, 0)),
        18 => p::trig_machine(n(0, 0), n(1, 9), n(2, 0), n(3, 0), n(4, 0), n(5, 0)),
        _ => return None,
    })
}

/// Fold one packet into the overrides (one per player); returns how many
/// instructions applied. Their first parameter says which controller.
pub fn apply(packet: &Value, over: &mut [Override]) -> usize {
    let empty = Vec::new();
    let list = packet["instructions"].as_array().unwrap_or(&empty);
    list.iter()
        .filter(|i| {
            let player = i["parameters"][0].as_u64().unwrap_or(0) as usize;
            over.get_mut(player).and_then(|over| apply_one(i, over)).is_some()
        })
        .count()
}

/// None for anything malformed: a bad instruction must not stop the rest.
fn apply_one(instruction: &Value, over: &mut Override) -> Option<()> {
    let params = instruction["parameters"].as_array()?;
    let number = |v: &Value| v.as_i64().map(|n| n.clamp(-1000, 1000) as i32).or(v.as_bool().map(i32::from));
    let at = |i: usize| params.get(i).and_then(number);
    let byte = |i: usize| at(i).map(|v| v.clamp(0, 255) as u8);
    match instruction["type"].as_i64()? {
        1 => {
            let args: Vec<i32> = params.iter().skip(3).map(|v| number(v).unwrap_or(0)).collect();
            let block = trigger(at(2)?, &args)?;
            match at(1)? {
                1 => over.l2 = Some(block),
                2 => over.r2 = Some(block),
                _ => return None,
            }
        }
        2 => over.lightbar = Some([byte(1)?, byte(2)?, byte(3)?]),
        3 => {
            over.player_leds = Some((0..5).filter(|&i| at(i + 1).unwrap_or(0) != 0).map(|i| 1u8 << i).sum());
        }
        4 => match at(1)? {
            1 => over.l2_threshold = Some(byte(2)?),
            2 => over.r2_threshold = Some(byte(2)?),
            _ => return None,
        },
        5 => over.mute_led = Some(match at(1)? { 0 => 1, 1 => 2, _ => 0 }),
        6 => {
            let n = at(1)?;
            over.player_leds = Some(if (0..5).contains(&n) { p::PLAYER_LEDS[n as usize + 1] } else { 0 });
        }
        7 => *over = Override::default(),
        _ => return None,
    }
    Some(())
}

/// Is some program still holding this local UDP port? A mod keeps its socket
/// while the game runs; once it can be taken again, the game has closed.
pub fn port_in_use(port: u16) -> bool {
    std::net::UdpSocket::bind(("0.0.0.0", port)).is_err()
}

/// Mods read the port number from this file.
pub fn write_port_file() {
    if let Some(dir) = std::path::Path::new(PORT_FILE).parent() {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(PORT_FILE, PORT.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn packet_applies_and_skips_junk() {
        let mut all = [Override::default(); 2];
        let n = apply(
            &json!({"instructions": [
                {"type": 1, "parameters": [0, 2, 16, 2, 7, 8]},
                {"type": 2, "parameters": [0, 0, 300, 5]},
                {"type": 3, "parameters": [0, true, false, true, false, true]},
                {"type": 4, "parameters": [0, 1, 40]},
                {"type": 1, "parameters": []},
                null,
            ]}),
            &mut all,
        );
        let o = all[0];
        assert_eq!(n, 4);
        assert_eq!(o.r2, Some(p::trig_weapon(2, 7, 8)));
        assert_eq!((o.lightbar, o.player_leds, o.l2_threshold), (Some([0, 255, 5]), Some(0x15), Some(40)));
        assert!(all[1].names().is_empty());
        apply(&json!({"instructions": [{"type": 2, "parameters": [1, 9, 9, 9]}]}), &mut all);
        assert_eq!((all[0].lightbar, all[1].lightbar), (Some([0, 255, 5]), Some([9, 9, 9])));
        apply(&json!({"instructions": [{"type": 7, "parameters": [0]}]}), &mut all);
        assert!(all[0].names().is_empty());
    }

    /// The messages NodixDualSense sends while a revolver is drawn.
    #[test]
    fn red_dead_mod_gets_a_gun_click() {
        let mut all = [Override::default(); 1];
        let packet = json!({"instructions": [
            {"type": 1, "parameters": [0, 1, 10, 1, 6]},
            {"type": 1, "parameters": [0, 2, 11, 1, 5, 6, 0]},
            {"type": 2, "parameters": [0, 255, 40, 0]},
        ]});
        assert_eq!(apply(&packet, &mut all), 3);
        assert_eq!(all[0].l2, Some(p::trig_feedback(0, 4)));
        assert_eq!(all[0].r2, Some(p::trig_weapon(2, 5, 6)));
        assert_eq!(all[0].lightbar, Some([255, 40, 0]));
        // Without settings, mode 11 is still the buzz.
        assert_eq!(trigger(11, &[]), Some(p::trig_vibration(2, 8, 6)));
    }

    #[test]
    fn a_closed_mod_frees_its_port() {
        let game = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap();
        let port = game.local_addr().unwrap().port();
        assert!(port_in_use(port));
        drop(game);
        assert!(!port_in_use(port));
    }

    #[test]
    fn every_mode_builds_without_panicking() {
        for mode in 0..19 {
            assert!(trigger(mode, &[8, 0, 101, 255, 255, 0, 0, 0]).is_some(), "{mode}");
            assert!(trigger(mode, &[-1000, 1000, -5, 999, 999, 999]).is_some() || mode == 12, "{mode}");
        }
        assert!(trigger(19, &[]).is_none());
    }
}
