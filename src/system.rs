//! The Windows side: mouse injection, virtual Xbox pad, HidHide, autostart.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;
use windows::core::w;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_ANY};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::protocol::State;

const NO_WINDOW: u32 = 0x0800_0000;

// ------------------------------------------------------------------ mouse ----

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mouse {
    Move(i32, i32),
    Button { right: bool, down: bool },
    Wheel(i32, i32), // horizontal, vertical
}

fn send(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    };
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

/// Where the mouse pointer is (used by the self-test).
pub fn cursor() -> (i32, i32) {
    let mut p = windows::Win32::Foundation::POINT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

pub fn inject(event: Mouse) {
    match event {
        Mouse::Move(x, y) => send(MOUSEEVENTF_MOVE, x, y, 0),
        Mouse::Button { right: false, down: true } => send(MOUSEEVENTF_LEFTDOWN, 0, 0, 0),
        Mouse::Button { right: false, down: false } => send(MOUSEEVENTF_LEFTUP, 0, 0, 0),
        Mouse::Button { right: true, down: true } => send(MOUSEEVENTF_RIGHTDOWN, 0, 0, 0),
        Mouse::Button { right: true, down: false } => send(MOUSEEVENTF_RIGHTUP, 0, 0, 0),
        Mouse::Wheel(x, y) => {
            if y != 0 {
                send(MOUSEEVENTF_WHEEL, 0, 0, y);
            }
            if x != 0 {
                send(MOUSEEVENTF_HWHEEL, 0, 0, x);
            }
        }
    }
}

/// Keeps the fractions so slow movements are not rounded away.
#[derive(Default)]
struct Accumulator(f32, f32);

impl Accumulator {
    fn add(&mut self, dx: f32, dy: f32) -> (i32, i32) {
        self.0 += dx;
        self.1 += dy;
        let out = (self.0 as i32, self.1 as i32);
        self.0 -= out.0 as f32;
        self.1 -= out.1 as f32;
        out
    }
}

/// One finger moves, tap or press clicks, two fingers scroll.
#[derive(Default)]
pub struct TouchMouse {
    movement: Accumulator,
    scroll: Accumulator,
    last: [Option<(u8, f32, f32)>; 2], // finger id, x, y
    started: Option<Instant>,
    travel: f32,
    fingers: usize,
    held: Option<bool>, // Some(right) while physically pressed
}

impl TouchMouse {
    pub fn update(&mut self, state: &State, sensitivity: f32, emit: &mut impl FnMut(Mouse)) {
        let active: [Option<(u8, f32, f32)>; 2] =
            state.touches.map(|t| t.active.then_some((t.id, t.x as f32, t.y as f32)));
        let count = active.iter().flatten().count();
        let was_touching = self.last.iter().any(Option::is_some);
        if count > 0 && !was_touching {
            (self.started, self.travel, self.fingers) = (Some(Instant::now()), 0.0, 0);
        }
        self.fingers = self.fingers.max(count);

        let (mut dx, mut dy, mut common) = (0.0, 0.0, 0);
        for &(id, x, y) in active.iter().flatten() {
            if let Some(&(_, px, py)) = self.last.iter().flatten().find(|l| l.0 == id) {
                (dx, dy, common) = (dx + x - px, dy + y - py, common + 1);
            }
        }
        if common > 0 {
            (dx, dy) = (dx / common as f32, dy / common as f32);
            self.travel += dx.abs() + dy.abs();
            if count >= 2 {
                let (x, y) = self.scroll.add(dx * 1.5, -dy * 1.5);
                if x != 0 || y != 0 {
                    emit(Mouse::Wheel(x, y));
                }
            } else {
                let (x, y) = self.movement.add(dx * 0.8 * sensitivity, dy * 0.8 * sensitivity);
                if x != 0 || y != 0 {
                    emit(Mouse::Move(x, y));
                }
            }
        }

        let pressed = state.pressed("touchpad");
        if pressed && self.held.is_none() {
            let right = self.fingers >= 2 || active.iter().flatten().any(|f| f.1 > 1440.0 && f.2 > 540.0);
            self.held = Some(right);
            emit(Mouse::Button { right, down: true });
        } else if !pressed {
            if let Some(right) = self.held.take() {
                emit(Mouse::Button { right, down: false });
                self.travel = f32::MAX; // a press is not also a tap
            }
        }

        if count == 0 && was_touching && self.held.is_none() {
            let quick = self.started.is_some_and(|s| s.elapsed().as_secs_f32() < 0.22);
            if quick && self.travel < 30.0 {
                let right = self.fingers >= 2;
                emit(Mouse::Button { right, down: true });
                emit(Mouse::Button { right, down: false });
            }
        }
        self.last = active;
    }

    pub fn release(&mut self, emit: &mut impl FnMut(Mouse)) {
        if let Some(right) = self.held.take() {
            emit(Mouse::Button { right, down: false });
        }
        self.last = [None, None];
    }
}

/// Turn the controller to move the cursor or camera.
#[derive(Default)]
pub struct GyroMouse {
    movement: Accumulator,
    previous: Option<f64>,
}

impl GyroMouse {
    pub fn update(&mut self, state: &State, mode: &str, sensitivity: f32, emit: &mut impl FnMut(Mouse)) {
        let now = state.sensor_time_us;
        let wrap = (1u64 << 32) as f64 / 3.0;
        let dt = self.previous.map_or(0.004, |p| (now - p).rem_euclid(wrap) / 1e6).min(0.05) as f32;
        self.previous = Some(now);
        let enabled = match mode {
            "always" => true,
            "while_l2" => state.l2 > 30,
            "while_touch" => state.touches.iter().any(|t| t.active),
            _ => false,
        };
        if !enabled {
            return;
        }
        let still = |v: f32| if v.abs() > 1.0 { v } else { 0.0 }; // tremor and drift
        let gain = 12.0 * sensitivity * dt;
        let (x, y) = self.movement.add(-still(state.gyro[1]) * gain, -still(state.gyro[0]) * gain);
        if x != 0 || y != 0 {
            emit(Mouse::Move(x, y));
        }
    }
}

// ------------------------------------------------------- virtual Xbox pad ----

pub fn stick_axis(value: u8, invert: bool) -> i16 {
    let v = (value as f32 - 127.5) / 127.5;
    let v = if invert { -v } else { v };
    (v * 32767.0).round() as i16
}

fn xbox_buttons(state: &State) -> u16 {
    const MAP: [(&str, u16); 15] = [
        ("dpad_up", 0x0001), ("dpad_down", 0x0002), ("dpad_left", 0x0004), ("dpad_right", 0x0008),
        ("options", 0x0010), ("create", 0x0020), ("l3", 0x0040), ("r3", 0x0080),
        ("l1", 0x0100), ("r1", 0x0200), ("ps", 0x0400),
        ("cross", 0x1000), ("circle", 0x2000), ("square", 0x4000), ("triangle", 0x8000),
    ];
    MAP.iter().filter(|(n, _)| state.pressed(n)).fold(0, |all, (_, bit)| all | bit)
}

/// Makes games that only know Xbox controllers see one (via ViGEmBus).
pub struct XboxBridge {
    target: vigem_client::Xbox360Wired<vigem_client::Client>,
    last: Option<(u16, u8, u8, [i16; 4])>,
}

impl XboxBridge {
    /// `rumble` receives large << 8 | small whenever a game asks for it.
    pub fn start(rumble: Arc<AtomicU32>) -> Result<XboxBridge, String> {
        let fail = |e: vigem_client::Error| format!("ViGEmBus: {e:?}");
        let client = vigem_client::Client::connect().map_err(fail)?;
        let mut target = vigem_client::Xbox360Wired::new(client, vigem_client::TargetId::XBOX360_WIRED);
        target.plugin().map_err(fail)?;
        target.wait_ready().map_err(|e| format!("ViGEmBus waiting for the pad: {e:?}"))?;
        // The thread ends by itself when the pad is unplugged.
        target.request_notification().map_err(fail)?.spawn_thread(move |_, n| {
            rumble.store((n.large_motor as u32) << 8 | n.small_motor as u32, Ordering::Relaxed);
        });
        Ok(XboxBridge { target, last: None })
    }

    pub fn update(&mut self, state: &State, l2_threshold: u8, r2_threshold: u8) -> Result<(), String> {
        let gate = |v: u8, t: u8| if v > t { v } else { 0 };
        let report = (
            xbox_buttons(state),
            gate(state.l2, l2_threshold),
            gate(state.r2, r2_threshold),
            [
                stick_axis(state.lx, false), stick_axis(state.ly, true),
                stick_axis(state.rx, false), stick_axis(state.ry, true),
            ],
        );
        if self.last == Some(report) {
            return Ok(());
        }
        let (buttons, left_trigger, right_trigger, [thumb_lx, thumb_ly, thumb_rx, thumb_ry]) = report;
        let pad = vigem_client::XGamepad {
            buttons: buttons.into(),
            left_trigger,
            right_trigger,
            thumb_lx,
            thumb_ly,
            thumb_rx,
            thumb_ry,
        };
        match self.target.update(&pad) {
            Ok(()) => {
                self.last = Some(report);
                Ok(())
            }
            Err(vigem_client::Error::TargetNotReady) => Ok(()),
            // Just plugged in, the driver says "nobody is asking yet" (259).
            // Like Microsoft's own client, ignore it and send again next frame.
            Err(vigem_client::Error::WinError(259)) => Ok(()),
            Err(e) => Err(format!("ViGEmBus: {e:?}")),
        }
    }
}

// ---------------------------------------------------------------- HidHide ----

pub const HIDHIDE: &str = r"C:\Program Files\Nefarius Software Solutions\HidHide\x64\HidHideCLI.exe";

/// Hide the real pad from games so they only see the virtual Xbox one.
/// What we hid is written to disk, so a crash can be undone on the next start.
pub struct HidHide {
    pub hidden: Vec<String>,
    was_cloaked: bool,
    marker: PathBuf,
    /// Where versions up to 1.2.1 kept it: next to the program.
    old_marker: PathBuf,
}

/// Let this copy of the app see hidden controllers. Without this, a controller
/// that another copy left hidden would be invisible to it.
pub fn allow_me() {
    if let (true, Ok(me)) = (Path::new(HIDHIDE).exists(), std::env::current_exe()) {
        let _ = run(HIDHIDE, &["--app-reg", &me.to_string_lossy()]);
    }
}

pub fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !out.status.success() {
        let why = [out.stderr, out.stdout].concat();
        return Err(format!("refused: {}", String::from_utf8_lossy(&why).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl HidHide {
    /// `shared` is the same for every copy of the app, so that any copy can undo
    /// what another left behind. `beside` is the folder of this program.
    pub fn new(shared: &Path, beside: &Path) -> Self {
        let (marker, old_marker) = (shared.join("hidden.json"), beside.join("hidden.json"));
        let saved = std::fs::read(&marker).or_else(|_| std::fs::read(&old_marker));
        let saved: Value = saved.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let hidden = saved["devices"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        HidHide { hidden, was_cloaked: saved["was_cloaked"].as_bool().unwrap_or(false), marker, old_marker }
    }

    /// `present` names the connected controllers. (Asking HidHide to list them
    /// makes it question every gadget on the PC, which can take ten seconds.)
    pub fn hide(&mut self, present: &[String]) -> Result<(), String> {
        let ids: Vec<String> = present.iter().filter(|id| !self.hidden.contains(id)).cloned().collect();
        if ids.is_empty() && self.hidden.is_empty() {
            return Err("could not find the controller to hide".into());
        }
        if self.hidden.is_empty() {
            self.was_cloaked = run(HIDHIDE, &["--cloak-state"])?.contains("--cloak-on");
        }
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        run(HIDHIDE, &["--app-reg", &me.to_string_lossy()])?; // we must still see it
        for id in ids {
            self.hidden.push(id.clone());
            self.save()?;
            run(HIDHIDE, &["--dev-hide", &id])?;
        }
        run(HIDHIDE, &["--cloak-on"])?;
        Ok(())
    }

    fn save(&self) -> Result<(), String> {
        let data = serde_json::json!({"devices": self.hidden, "was_cloaked": self.was_cloaked});
        if let Some(folder) = self.marker.parent() {
            std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        }
        std::fs::write(&self.marker, data.to_string()).map_err(|e| e.to_string())
    }

    pub fn unhide(&mut self) -> Result<(), String> {
        if self.hidden.is_empty() {
            return Ok(());
        }
        for id in &self.hidden {
            run(HIDHIDE, &["--dev-unhide", id])?;
        }
        if !self.was_cloaked {
            run(HIDHIDE, &["--cloak-off"])?;
        }
        self.hidden.clear();
        let _ = std::fs::remove_file(&self.marker);
        let _ = std::fs::remove_file(&self.old_marker);
        Ok(())
    }
}

// -------------------------------------------------------------- autostart ----

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "DualSenseHub";

pub fn autostart_enabled() -> bool {
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            w!("DualSenseHub"),
            RRF_RT_ANY,
            None,
            None,
            None,
        )
    };
    found == ERROR_SUCCESS
}

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    set_autostart_to(enabled, &std::env::current_exe().map_err(|e| e.to_string())?)
}

/// Start `program` quietly by the clock when you sign in, or stop doing so.
pub fn set_autostart_to(enabled: bool, program: &Path) -> Result<(), String> {
    if !enabled {
        if autostart_enabled() {
            run("reg.exe", &["delete", RUN_KEY, "/v", RUN_NAME, "/f"])?;
        }
        return Ok(());
    }
    let command = format!("\"{}\" --hidden", program.display());
    run("reg.exe", &["add", RUN_KEY, "/v", RUN_NAME, "/t", "REG_SZ", "/d", &command, "/f"])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_copy_finds_what_another_left_hidden() {
        let base = std::env::temp_dir().join(format!("ds5hub-hide-{}", std::process::id()));
        let (shared, beside) = (base.join("shared"), base.join("beside"));
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(beside.join("hidden.json"), r#"{"devices":["old"],"was_cloaked":true}"#).unwrap();
        assert_eq!(super::HidHide::new(&shared, &beside).hidden, ["old"]);
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("hidden.json"), r#"{"devices":["new"]}"#).unwrap();
        assert_eq!(super::HidHide::new(&shared, &beside).hidden, ["new"]);
        let _ = std::fs::remove_dir_all(base);
    }

    use super::*;
    use crate::protocol::Touch;

    fn finger(x: u16) -> State {
        State { touches: [Touch { active: true, id: 1, x, y: 500 }, Touch::default()], ..Default::default() }
    }

    #[test]
    fn tap_clicks_and_drag_only_moves() {
        let mut pad = TouchMouse::default();
        let mut events = Vec::new();
        pad.update(&finger(500), 1.0, &mut |e| events.push(e));
        pad.update(&State::default(), 1.0, &mut |e| events.push(e));
        assert_eq!(events, [
            Mouse::Button { right: false, down: true },
            Mouse::Button { right: false, down: false },
        ]);
        events.clear();
        for state in [finger(500), finger(700), State::default()] {
            pad.update(&state, 1.0, &mut |e| events.push(e));
        }
        assert_eq!(events, [Mouse::Move(160, 0)]);
    }

    #[test]
    fn stick_range_is_full() {
        assert_eq!((stick_axis(0, false), stick_axis(255, false), stick_axis(0, true)), (-32767, 32767, 32767));
    }
}
