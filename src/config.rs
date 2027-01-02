//! User settings (config.json). Anything out of range or unknown is refused.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::protocol as p;

/// The "player dots follow the player number" setting.
pub const AUTO_DOTS: u8 = 6;

#[derive(Clone, Serialize, Deserialize)]
pub struct Trigger {
    pub effect: String,
    #[serde(default)]
    pub params: serde_json::Map<String, Value>,
}

impl Trigger {
    pub fn block(&self) -> p::Block {
        p::effect(&self.effect).map_or(p::TRIGGER_OFF, |e| {
            e.build(|n| self.params.get(n).and_then(Value::as_i64).map(|v| v as i32))
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    pub release: bool,
    /// Ask GitHub now and then whether there is a newer version.
    pub check_updates: bool,
    /// Show a wireless controller to Windows as a wired one (needs usbip-win2).
    pub virtual_usb: bool,
    /// Go hands off by itself while a game with its own PS5 support runs.
    pub auto_release: bool,
    pub xbox: bool,
    pub hide_real: bool,
    pub dsx_server: bool,
    pub touch_mouse: bool,
    pub touch_sensitivity: f32,
    pub gyro_mode: String,
    pub gyro_sensitivity: f32,
    pub l2: Trigger,
    pub r2: Trigger,
    pub l2_threshold: u8,
    pub r2_threshold: u8,
    pub trigger_power: u8,
    pub lightbar_mode: String,
    pub lightbar: [u8; 3],
    pub player_leds: u8,
    pub led_brightness: u8,
    /// How strong everything games send feels: rumble and HD haptics.
    pub rumble_strength: f32,
    pub mute_button: bool,
    pub haptic_filter: bool,
    pub bt_speaker: bool,
    /// That plays every program, not just the game.
    pub bt_speaker_all: bool,
    /// Programs you said are games (file names, lower case).
    pub games: Vec<String>,
    /// Headphones plugged into the controller become the PC's speaker.
    pub headphone_takeover: bool,
    pub audio_route: String,
    /// Speaker and headphones share it. Older settings had one each.
    pub volume: u8,
    pub mic_volume: u8,
    pub mic_cleanup: bool,
    pub sound_haptics: bool,
    pub audio_exclusive: bool,
    pub haptics_gain: f32,
}

impl Default for Config {
    fn default() -> Self {
        let off = Trigger { effect: "off".into(), params: Default::default() };
        Config {
            release: false,
            check_updates: true,
            auto_release: true,
            xbox: false,
            hide_real: false,
            dsx_server: true,
            touch_mouse: true,
            touch_sensitivity: 1.0,
            gyro_mode: "off".into(),
            gyro_sensitivity: 1.0,
            l2: off.clone(),
            r2: off,
            l2_threshold: 0,
            r2_threshold: 0,
            trigger_power: 0,
            lightbar_mode: "player".into(),
            lightbar: [0, 40, 160],
            player_leds: AUTO_DOTS,
            led_brightness: 0,
            rumble_strength: 1.0,
            mute_button: true,
            haptic_filter: false,
            bt_speaker: false,
            bt_speaker_all: false,
            games: Vec::new(),
            audio_route: "auto".into(),
            volume: 80,
            mic_volume: 100,
            mic_cleanup: false,
            sound_haptics: false,
            virtual_usb: false,
            headphone_takeover: true,
            audio_exclusive: true,
            haptics_gain: 1.5,
        }
    }
}

fn check(key: &str, value: &Value) -> Option<Value> {
    let number = |lo: f64, hi: f64, whole: bool| {
        let n = value.as_f64()?.clamp(lo, hi);
        Some(if whole { json!(n as i64) } else { json!(n) })
    };
    let choice = |options: &[&str]| value.as_str().filter(|v| options.contains(v)).map(|v| json!(v));
    match key {
        "release" | "check_updates" | "auto_release" | "xbox" | "hide_real" | "dsx_server" | "touch_mouse" | "mute_button" | "mic_cleanup"
        | "sound_haptics" | "audio_exclusive" | "haptic_filter" | "bt_speaker" | "bt_speaker_all" | "virtual_usb" | "headphone_takeover" => value.as_bool().map(|b| json!(b)),
        "touch_sensitivity" | "gyro_sensitivity" => number(0.2, 4.0, false),
        "l2_threshold" | "r2_threshold" => number(0.0, 250.0, true),
        "trigger_power" => number(0.0, 7.0, true),
        "player_leds" => number(0.0, AUTO_DOTS as f64, true),
        "led_brightness" => number(0.0, 2.0, true),
        "rumble_strength" => number(0.0, 1.5, false),
        "volume" | "mic_volume" => number(0.0, 100.0, true),
        "haptics_gain" => number(0.2, 6.0, false),
        "gyro_mode" => choice(&["off", "while_l2", "while_touch", "always"]),
        "lightbar_mode" => choice(&["player", "solid", "battery", "rainbow", "off"]),
        "audio_route" => choice(&["auto", "speaker", "headphones", "leave"]),
        "games" => {
            let names = value.as_array()?.iter().filter_map(Value::as_str).map(str::to_lowercase);
            Some(names.filter(|n| !n.is_empty() && n.len() < 260).take(50).collect())
        }
        "lightbar" => {
            let c = value.as_array()?;
            let byte = |i: usize| Some(c.get(i)?.as_f64()?.clamp(0.0, 255.0) as u8);
            Some(json!([byte(0)?, byte(1)?, byte(2)?]))
        }
        "l2" | "r2" => {
            let effect = p::effect(value["effect"].as_str()?)?;
            let params: serde_json::Map<String, Value> = effect
                .params
                .iter()
                .map(|&(name, lo, hi, default)| {
                    let v = value["params"][name].as_i64().unwrap_or(default as i64);
                    (name.to_string(), json!(v.clamp(lo as i64, hi as i64)))
                })
                .collect();
            Some(json!({"effect": effect.name, "params": params}))
        }
        _ => None,
    }
}

impl Config {
    /// Apply only the valid parts of `changes`.
    pub fn updated(&self, changes: &Value) -> Config {
        let mut all = serde_json::to_value(self).unwrap_or_default();
        for (key, value) in changes.as_object().into_iter().flatten() {
            // Older settings files had a volume each for speaker and headphones.
            let key = if key == "speaker_volume" { "volume" } else { key.as_str() };
            if let Some(ok) = check(key, value) {
                all[key] = ok;
            }
        }
        // They also had "Rumble power", in steps of an eighth, beside the strength.
        if let Some(less) = changes["motor_power"].as_f64() {
            let strength = all["rumble_strength"].as_f64().unwrap_or(1.0);
            all["rumble_strength"] = json!(strength * (1.0 - less.clamp(0.0, 7.0) / 8.0));
        }
        serde_json::from_value(all).unwrap_or_else(|_| self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_speaker_volume_carries_over() {
        let old = Config::default().updated(&json!({"speaker_volume": 35, "headphone_volume": 90}));
        assert_eq!(old.volume, 35);
    }

    #[test]
    fn an_old_rumble_power_becomes_part_of_the_strength() {
        let old = Config::default().updated(&json!({"rumble_strength": 1.2, "motor_power": 6}));
        assert!((old.rumble_strength - 0.3).abs() < 1e-4);
    }

    #[test]
    fn picked_games_are_kept_as_plain_names() {
        let c = Config::default().updated(&json!({"games": ["MyGame.exe", "", 5]}));
        assert_eq!(c.games, ["mygame.exe"]);
        assert_eq!(c.updated(&json!({"games": "x"})).games, ["mygame.exe"]);
    }

    #[test]
    fn clamps_and_filters() {
        let c = Config::default().updated(&json!({
            "volume": 999, "nonsense": 1, "gyro_mode": "bad",
            "r2": {"effect": "weapon", "params": {"end": 99}}, "l2": {"effect": "zzz"},
        }));
        assert_eq!((c.volume, c.gyro_mode.as_str()), (100, "off"));
        assert_eq!(c.r2.params["end"], 8);
        assert_eq!(c.l2.effect, "off");
    }
}
