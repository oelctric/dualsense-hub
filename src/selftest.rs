//! `DualSenseHub selftest`: the controller checks itself with its own sensors.
//! Rumble and haptics are confirmed by the motion sensor, the speaker by the
//! microphone, triggers by the status the controller reports back. Microphone
//! audio is analysed in memory and never saved.

use std::thread;
use std::time::{Duration, Instant};


use crate::audio;
use crate::bt_audio;
use crate::device::DualSense;
use crate::protocol::{self as p, Audio, Output, State};
use crate::system::{self, GyroMouse, Mouse};

#[derive(Default)]
struct Report {
    passed: u32,
    total: u32,
}

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: String) {
        self.total += 1;
        self.passed += ok as u32;
        println!("  [{}] {name}: {detail}", if ok { "PASS" } else { "FAIL" });
    }
}

fn pause(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

fn drain(pad: &DualSense) -> Result<(), String> {
    let limit = Instant::now() + Duration::from_millis(500);
    while pad.read(0)?.is_some() && Instant::now() < limit {}
    Ok(())
}

fn collect(pad: &DualSense, ms: u64) -> Result<Vec<State>, String> {
    let end = Instant::now() + Duration::from_millis(ms);
    let mut states = Vec::new();
    while Instant::now() < end {
        states.extend(pad.read(50)?);
    }
    if states.is_empty() {
        return Err("no input from the controller".into());
    }
    Ok(states)
}

fn settle(pad: &mut DualSense, output: Output, ms: u64) -> Result<(), String> {
    pad.send(&output)?;
    pause(ms);
    drain(pad)
}

/// How much the controller is physically vibrating (accelerometer spread, g).
fn shake(states: &[State]) -> f32 {
    let n = states.len() as f32;
    (0..3)
        .map(|i| {
            let mean = states.iter().map(|s| s.accel[i]).sum::<f32>() / n;
            states.iter().map(|s| (s.accel[i] - mean).powi(2)).sum::<f32>() / n
        })
        .sum::<f32>()
        .sqrt()
}

fn tone_heard(samples: Vec<[f32; 4]>) -> Result<f32, String> {
    let clip = audio::record(1.3, move || {
        audio::init_thread(true);
        pause(200);
        if let Err(e) = audio::play(&samples) {
            println!("  playback: {e}");
        }
    })?;
    Ok(audio::level_at(&clip, 1500.0))
}

pub fn run() -> Result<bool, String> {
    let mut pad = DualSense::open(&mut *crate::device::hid()?)?;
    println!("{}", serde_json::to_string_pretty(&pad.info()?).unwrap_or_default());
    let mut r = Report::default();
    let result = checks(&mut pad, &mut r);
    let _ = pad.send(&Output::default()); // leave the triggers limp
    result?;
    println!("\n{}/{} checks passed", r.passed, r.total);
    Ok(r.passed == r.total)
}

fn checks(pad: &mut DualSense, r: &mut Report) -> Result<(), String> {
    settle(pad, Output::default(), 250)?;

    println!("\nSensors and status");
    let rest = collect(pad, 1000)?;
    r.check("input report rate", rest.len() > 100, format!("{} reports per second", rest.len()));
    let g = rest.iter().map(|s| s.accel.iter().map(|v| v * v).sum::<f32>().sqrt()).sum::<f32>() / rest.len() as f32;
    r.check("accelerometer calibrated (1 g at rest)", (0.93..1.07).contains(&g), format!("{g:.3} g"));
    let w = (0..3)
        .map(|i| (rest.iter().map(|s| s.gyro[i]).sum::<f32>() / rest.len() as f32).powi(2))
        .sum::<f32>()
        .sqrt();
    r.check("gyro calibrated (still = 0 deg/s)", w < 5.0, format!("{w:.2} deg/s"));
    let s = rest[rest.len() - 1];
    r.check("battery readout", s.charge != "unknown", format!("{}% {}", s.battery, s.charge));

    println!("\nAdaptive triggers (controller reports the effect it is running)");
    for effect in &p::EFFECTS[1..] {
        let block = effect.build(|_| None);
        settle(pad, Output { r2: block, ..Default::default() }, 250)?;
        let right = collect(pad, 150)?.pop().map_or(0, |s| s.r2_effect);
        settle(pad, Output { l2: block, ..Default::default() }, 250)?;
        let left = collect(pad, 150)?.pop().map_or(0, |s| s.l2_effect);
        settle(pad, Output::default(), 100)?;
        let want = match effect.name {
            "feedback" | "slope" => Some(1),
            "weapon" => Some(2),
            "vibration" => Some(3),
            _ => None,
        };
        let detail = format!("R2 code {right}, L2 code {left}");
        match want {
            Some(code) => r.check(&format!("trigger {}", effect.name), right == code && left == code, detail),
            None => println!("  [INFO] trigger {}: sent ({detail}; unofficial effect)", effect.name),
        }
    }

    println!("\nRumble motors (felt by the motion sensor)");
    settle(pad, Output::default(), 600)?;
    let base = shake(&collect(pad, 600)?);
    for (label, out) in [
        ("left (heavy) motor", Output { rumble_left: 180, ..Default::default() }),
        ("right (light) motor", Output { rumble_right: 180, ..Default::default() }),
    ] {
        settle(pad, out, 200)?;
        let a = shake(&collect(pad, 500)?);
        settle(pad, Output::default(), 600)?;
        r.check(label, a > base * 3.0, format!("{a:.4} g (quiet {base:.4} g)"));
    }
    let a = shake(&collect(pad, 500)?);
    r.check("motors stop when told", a < (base * 3.0).max(0.02), format!("{a:.4} g"));

    if pad.bluetooth {
        println!("\nBluetooth link: the cable-only audio checks are skipped.");
    } else {
        audio::init_thread(false);
        println!("\nHD haptics (audio channels 3 and 4)");
        for (label, channel) in [("left haptic actuator", 2), ("right haptic actuator", 3)] {
            let player = thread::spawn(move || audio::play(&audio::tone(90.0, 1.0, &[channel], 1.0)));
            pause(300);
            drain(pad)?;
            let a = shake(&collect(pad, 500)?);
            player.join().map_err(|_| "player crashed")??;
            pause(400);
            r.check(label, a > base * 3.0, format!("{a:.4} g"));
        }

        println!("\nSpeaker and microphone (speaker plays, mic listens)");
        let route = Audio { speaker: true, speaker_volume: 0x64, headphone_volume: 0, mic_volume: 64, mic_cleanup: false };
        settle(pad, Output { audio: Some(route), ..Default::default() }, 300)?;
        let quiet = tone_heard(audio::tone(1500.0, 0.8, &[], 0.0))?;
        let heard = tone_heard(audio::tone(1500.0, 0.8, &[0, 1], 0.8))?;
        r.check("speaker + microphone", heard > (quiet * 5.0).max(1e-5), format!("tone {heard:.6} vs silence {quiet:.6}"));

        println!("\nMic mute");
        settle(pad, Output { audio: Some(route), mic_mute: true, mute_led: 1, ..Default::default() }, 400)?;
        let flag = collect(pad, 200)?.pop().is_some_and(|s| s.mic_muted);
        let muted = tone_heard(audio::tone(1500.0, 0.8, &[0, 1], 0.8))?;
        r.check("microphone hardware mute", muted < heard / 5.0, format!("level {muted:.6}, mute flag {flag}"));
    }

    if pad.bluetooth {
        println!("\nHD haptics over Bluetooth (felt by the motion sensor)");
        for (label, channel) in [("left haptic actuator", 2), ("right haptic actuator", 3)] {
            settle(pad, Output::default(), 600)?;
            let base = shake(&collect(pad, 500)?);
            let player = thread::spawn(move || bt_audio::play(&audio::tone(90.0, 1.2, &[channel], 1.0), false));
            pause(400);
            drain(pad)?;
            let a = shake(&collect(pad, 500)?);
            player.join().map_err(|_| "player crashed")??;
            r.check(label, a > (base * 3.0).max(0.02), format!("{a:.4} g (quiet {base:.4} g)"));
        }
        println!("\nSpeaker and microphone over Bluetooth (speaker plays, mic listens)");
        let route = Audio { speaker: true, speaker_volume: 0x64, headphone_volume: 0x60, mic_volume: 64, mic_cleanup: false };
        settle(pad, Output { audio: Some(route), ..Default::default() }, 300)?;
        // (loudness of the tone, the pitch it was heard at, seconds of sound received)
        let listen = |amplitude: f32| -> Result<(f32, f32, f32), String> {
            let clip = bt_audio::record(1.8, move || {
                pause(300);
                if let Err(e) = bt_audio::play(&audio::tone(1500.0, 1.0, &[0, 1], amplitude), false) {
                    println!("  playback: {e}");
                }
            })?;
            let (level, pitch) = (0..=80)
                .map(|i| 1300.0 + 5.0 * i as f32)
                .map(|f| (audio::level_at(&clip, f), f))
                .fold((0.0, 0.0), |best, x| if x.0 > best.0 { x } else { best });
            Ok((level, pitch, clip.len() as f32 / 48_000.0))
        };
        let quiet = listen(0.0)?;
        let heard = listen(0.8)?;
        r.check(
            "wireless speaker + microphone",
            heard.0 > (quiet.0 * 5.0).max(1e-4),
            format!("tone {:.4} at {} Hz vs silence {:.6}, {:.1} s of mic sound in 1.8 s", heard.0, heard.1, quiet.0, heard.2),
        );
        let headphones = collect(pad, 100)?.pop().is_some_and(|s| s.headphones);
        println!("  Listen: three rising notes");
        bt_audio::play(&[523.0, 659.0, 784.0].map(|f| audio::tone(f, 0.4, &[0, 1], 0.6)).concat(), headphones)?;
    }

    println!("\nStrength and volume settings");
    let strength = |pad: &mut DualSense, motor_power: u8| -> Result<f32, String> {
        settle(pad, Output { rumble_left: 200, rumble_right: 200, motor_power, ..Default::default() }, 250)?;
        let a = shake(&collect(pad, 500)?);
        settle(pad, Output { motor_power: 0, ..Default::default() }, 600)?;
        Ok(a)
    };
    let (full, weak) = (strength(pad, 0)?, strength(pad, 6)?);
    r.check("rumble power setting", weak < full * 0.7, format!("full {full:.3} g, light {weak:.3} g"));
    if !pad.bluetooth {
        let route = |speaker_volume, mic_volume, mic_cleanup| Audio {
            speaker: true, speaker_volume, headphone_volume: 0, mic_volume, mic_cleanup,
        };
        let level = |pad: &mut DualSense, audio: Audio| -> Result<f32, String> {
            settle(pad, Output { audio: Some(audio), ..Default::default() }, 400)?;
            tone_heard(audio::tone(1500.0, 0.8, &[0, 1], 0.8))
        };
        let loud = level(pad, route(0x64, 64, false))?;
        let soft = level(pad, route(0x3D, 64, false))?;
        r.check("speaker volume setting", soft < loud * 0.7, format!("loud {loud:.4}, quiet {soft:.4}"));
        let deaf = level(pad, route(0x64, 0, false))?;
        r.check("microphone volume setting", deaf < loud * 0.7, format!("full {loud:.4}, zero {deaf:.4}"));
        let cleaned = level(pad, route(0x64, 64, true))?;
        r.check("microphone noise cancelling", cleaned < loud * 0.5, format!("steady tone {loud:.4} off, {cleaned:.4} on"));

        let buzz = |pad: &mut DualSense, haptic_filter| -> Result<f32, String> {
            settle(pad, Output { haptic_filter, ..Default::default() }, 300)?;
            let player = thread::spawn(|| audio::play(&audio::tone(400.0, 1.0, &[2, 3], 1.0)));
            pause(300);
            drain(pad)?;
            let a = shake(&collect(pad, 500)?);
            player.join().map_err(|_| "player crashed")??;
            pause(400);
            Ok(a)
        };
        let (open, filtered) = (buzz(pad, false)?, buzz(pad, true)?);
        println!("  [INFO] haptic low-pass filter: 400 Hz buzz {open:.3} g off, {filtered:.3} g on");
    }

    println!("\nMouse features");
    let before = system::cursor();
    system::inject(Mouse::Move(40, 40));
    pause(80);
    let after = system::cursor();
    system::inject(Mouse::Move(-40, -40));
    r.check("Windows accepts our mouse moves", after != before, format!("cursor {before:?} -> {after:?}"));
    // Real motion data: the rumble motors shake the gyro, the aiming code turns it into moves.
    let mut gyro = GyroMouse::default();
    let mut moves = 0;
    settle(pad, Output { rumble_left: 255, rumble_right: 255, ..Default::default() }, 150)?;
    for state in collect(pad, 700)? {
        gyro.update(&state, "always", 4.0, &mut |_| moves += 1);
    }
    settle(pad, Output::default(), 300)?;
    r.check("motion aiming turns movement into mouse moves", moves > 0, format!("{moves} moves while shaking"));

    println!("\nLights (only your eyes can check these)");
    for (colour, leds) in [([255, 0, 0], 0x04), ([0, 255, 0], 0x0A), ([0, 0, 255], 0x15), ([255, 0, 255], 0x1F)] {
        pad.send(&Output { lightbar: colour, player_leds: leds, ..Default::default() })?;
        pause(600);
    }
    pad.send(&Output { mute_led: 2, ..Default::default() })?;
    pause(1500);
    Ok(())
}
