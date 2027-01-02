//! Finds every controller, gives each a player number, and runs one loop per
//! controller: read it, drive Windows features, write back.

use std::collections::{BTreeMap, HashMap};
use std::f32::consts::PI;
use std::ffi::CString;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

use crate::games;
use crate::bridge::{self, Bridge};
use crate::update;
use crate::audio::{self, SoundHaptics};
use crate::bt_audio;
use crate::config::{Config, AUTO_DOTS};
use crate::device::{self, Courier, DualSense, Found};
use crate::dsx::{self, Override};
use crate::protocol::{self as p, Output, State};
use crate::system::{self, GyroMouse, HidHide, TouchMouse, XboxBridge};

/// Windows allows four Xbox-style pads, and a PS5 colours four players.
pub const PLAYERS: usize = 4;

/// The light bar colours a PS5 hands out: blue, red, green, pink.
pub const PLAYER_COLOURS: [[u8; 3]; PLAYERS] = [[0, 50, 255], [255, 20, 20], [20, 255, 60], [255, 30, 160]];

/// Error list entries that belong to no particular controller.
pub const APP: usize = PLAYERS;

/// One connected controller, as the other threads see it.
#[derive(Default)]
pub struct Pad {
    path: CString,
    container: Option<String>,
    mac: String,
    bluetooth: bool,
    pub state: Option<State>,
    pub info: Value,
    pub muted: bool,
    pub xbox_on: bool,
    pub haptics_ms: f32,
    /// The light bar colour last sent to the controller.
    pub lightbar: [u8; 3],
}

/// Everything the panel and the other threads can see.
#[derive(Default)]
pub struct Live {
    /// Index is the player number, counting from 0.
    pub pads: [Option<Pad>; PLAYERS],
    pub errors: BTreeMap<(usize, &'static str), String>,
    pub hidden: bool,
    pub dsx_on: bool,
    pub autostart: bool,
}

/// A copy of everything the window draws, for the selected controller.
pub struct View {
    pub cfg: Config,
    /// The selected player, and (player, battery %) of every controller.
    pub player: usize,
    pub players: Vec<(usize, u8)>,
    pub state: Option<State>,
    pub model: String,
    pub link: String,
    pub firmware: String,
    pub muted: bool,
    pub errors: Vec<String>,
    pub busy: bool,
    pub xbox_on: bool,
    pub hidden: bool,
    pub hands_off: bool,
    pub update: update::State,
    /// The game that switched hands off on by itself.
    pub ps5_game: Option<String>,
    /// The game being played, whose sound the controller can play.
    pub game: Option<String>,
    /// Programs to choose from when none was recognised: (file name, name).
    pub maybe: Vec<(String, String)>,
    /// A cable or plain Bluetooth: games reach the controller past the app.
    pub direct: bool,
    pub dsx_on: bool,
    pub dsx_active: bool,
    pub mods: Vec<&'static str>,
    pub haptics_ms: f32,
    pub autostart: bool,
    pub lightbar: [u8; 3],
    /// How many player dots are lit.
    pub dots: u8,
}

impl View {
    /// Everything that changes rarely, as one comparable line.
    pub fn summary(&self) -> String {
        let battery = self.state.map(|s| (s.battery, s.charge, s.headphones, s.headset_mic, self.muted));
        format!(
            "{:?}|{}{:?}|{}|{:?}|{:?}|{}{}{}{}{}{}|{:?}|{:?}|{}{:?}{:?}{:?}{}{:?}",
            battery, self.player, self.players, self.link, self.errors, self.mods, self.busy,
            self.xbox_on, self.hidden, self.dsx_on, self.dsx_active, self.autostart, self.haptics_ms,
            serde_json::to_string(&self.cfg),
            self.hands_off, self.ps5_game, self.update, self.game, self.direct, self.maybe
        )
    }
}

/// An event that wakes the window when the controller visibly changes.
#[derive(Clone, Copy)]
pub struct Wake(pub isize);

impl Wake {
    fn new() -> Wake {
        Wake(unsafe { CreateEventW(None, false, false, None) }.map_or(0, |h| h.0 as isize))
    }
    pub fn handle(self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
    pub fn signal(self) {
        unsafe {
            let _ = SetEvent(self.handle());
        }
    }
}

/// Worth a redraw? Ignores the jitter of resting sticks and sensors.
fn differs(a: &State, b: &State) -> bool {
    let near = |x: u8, y: u8| x.abs_diff(y) < 2;
    a.buttons != b.buttons
        || a.l2 != b.l2
        || a.r2 != b.r2
        || !(near(a.lx, b.lx) && near(a.ly, b.ly) && near(a.rx, b.rx) && near(a.ry, b.ry))
        || a.touches != b.touches
        || a.gyro.iter().zip(b.gyro).any(|(x, y)| (x - y).abs() > 4.0)
        || a.accel.iter().zip(b.accel).any(|(x, y)| (x - y).abs() > 0.06)
        || (a.battery, a.charge, a.headphones) != (b.battery, b.charge, b.headphones)
}

#[derive(Default, Clone, Copy)]
struct TestOutput {
    player: usize,
    rumble: Option<(u8, u8)>,
    lightbar: Option<[u8; 3]>,
    fade: u8,
}

pub struct Shared {
    pub folder: PathBuf,
    cfg: Mutex<Config>,
    pub live: Mutex<Live>,
    over: Mutex<[Override; PLAYERS]>,
    test: Mutex<TestOutput>,
    busy: Mutex<Option<&'static str>>,
    last_mod: Mutex<Option<Instant>>,
    /// The mod's UDP port, and whether it has been seen staying open.
    mod_port: Mutex<Option<(u16, bool)>>,
    /// Counts "Start over" presses, so every controller loop forgets its progress.
    /// The player the window is showing.
    selected: AtomicUsize,
    pub update: Mutex<update::State>,
    /// The version already mentioned by the clock.
    announced: Mutex<String>,
    /// The running game, and whether it drives the controller itself.
    seen: Mutex<games::Seen>,
    /// Paths of the controllers Windows currently lists.
    present: Mutex<Vec<CString>>,
    /// The pretend wired controller, while one is plugged in.
    bridge: Mutex<Option<Arc<Bridge>>>,
    /// The controller whose headphones have the PC's sound.
    takeover: Mutex<Option<CString>>,
    pub running: AtomicBool,
    pub stopped: AtomicBool,
    pub wake: Wake,
    /// What the window was last woken for.
    shown: Mutex<Option<State>>,
}

/// A panicked thread must not take the whole app down with a poisoned lock.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The player to show: the chosen one if connected, otherwise the first that is.
fn shown_player(connected: &[bool; PLAYERS], chosen: usize) -> usize {
    if connected.get(chosen) == Some(&true) {
        chosen
    } else {
        connected.iter().position(|&c| c).unwrap_or(0)
    }
}

fn player_dots(cfg: &Config, player: usize) -> u8 {
    if cfg.player_leds >= AUTO_DOTS {
        player as u8 + 1
    } else {
        cfg.player_leds
    }
}

impl Shared {
    pub fn new(folder: PathBuf) -> Arc<Shared> {
        let read = |name: &str| -> Value {
            std::fs::read(folder.join(name)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
        };
        let cfg = Config::default().updated(&read("config.json"));
        let live = Live { autostart: system::autostart_enabled(), ..Default::default() };
        Arc::new(Shared {
            folder,
            cfg: Mutex::new(cfg),
            live: Mutex::new(live),
            over: Default::default(),
            test: Default::default(),
            busy: Default::default(),
            last_mod: Default::default(),
            mod_port: Default::default(),
            selected: Default::default(),
            update: Default::default(),
            announced: Default::default(),
            seen: Default::default(),
            present: Default::default(),
            bridge: Default::default(),
            takeover: Default::default(),
            running: AtomicBool::new(true),
            stopped: Default::default(),
            wake: Wake::new(),
            shown: Default::default(),
        })
    }

    /// The pretend wired controller, if it stands in for the one at `path`.
    fn bridge_for(&self, path: &CString) -> Option<Arc<Bridge>> {
        lock(&self.bridge).as_ref().filter(|b| b.path == *path).cloned()
    }

    pub fn config(&self) -> Config {
        lock(&self.cfg).clone()
    }

    /// Leaving the controller to the game: switched by hand, or a game with its
    /// own PS5 support is running. Volume and vibration strength still count.
    pub fn hands_off(&self, cfg: &Config) -> bool {
        cfg.release || (cfg.auto_release && lock(&self.seen).ps5.is_some())
    }

    fn watch_games(&self) {
        audio::init_thread(false);
        let mut watcher = games::Watcher::default();
        while self.running.load(Ordering::Relaxed) {
            let cfg = self.config();
            let seen = watcher.look(&cfg.games, cfg.bt_speaker && !cfg.bt_speaker_all);
            let mut now = lock(&self.seen);
            if *now != seen {
                *now = seen;
                self.wake.signal();
            }
            drop(now);
            thread::sleep(Duration::from_millis(500));
        }
    }

    fn set_update(&self, state: update::State) {
        *lock(&self.update) = state;
        self.wake.signal();
    }

    /// Ask GitHub, on a thread of its own, whether a newer version is out.
    pub fn check_for_update(self: &Arc<Self>) {
        {
            let mut state = lock(&self.update);
            if matches!(*state, update::State::Checking | update::State::Downloading(_)) {
                return;
            }
            // A release already found stays on screen while we look again.
            if !matches!(*state, update::State::Available(_)) {
                *state = update::State::Checking;
            }
        }
        self.wake.signal();
        let shared = self.clone();
        thread::spawn(move || {
            shared.set_update(match update::check() {
                Ok(Some(release)) => update::State::Available(release),
                Ok(None) => update::State::UpToDate,
                Err(e) => update::State::Failed(e),
            })
        });
    }

    pub fn install_update(self: &Arc<Self>) {
        let release = {
            let mut state = lock(&self.update);
            let update::State::Available(release) = state.clone() else { return };
            *state = update::State::Downloading(release.clone());
            release
        };
        self.wake.signal();
        let shared = self.clone();
        thread::spawn(move || {
            if let Err(e) = update::download(&release).and_then(|file| update::install(&file)) {
                shared.set_update(update::State::Failed(e));
            }
        });
    }

    /// A newly found version, the first time it is asked about.
    pub fn version_to_announce(&self) -> Option<String> {
        let update::State::Available(release) = &*lock(&self.update) else { return None };
        let mut announced = lock(&self.announced);
        (*announced != release.version).then(|| {
            announced.clone_from(&release.version);
            release.version.clone()
        })
    }

    /// Look shortly after starting, then every few hours.
    fn watch_updates(self: Arc<Self>) {
        let mut next = Instant::now() + Duration::from_secs(3);
        while self.running.load(Ordering::Relaxed) {
            if Instant::now() >= next && self.config().check_updates {
                self.check_for_update();
                next = Instant::now() + Duration::from_secs(4 * 3600);
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    pub fn update_config(&self, changes: &Value) {
        let mut cfg = lock(&self.cfg);
        *cfg = cfg.updated(changes);
        // A manual change wins over whatever a game mod set earlier.
        let has = |k: &str| changes.get(k).is_some();
        for over in lock(&self.over).iter_mut() {
            if has("l2") {
                over.l2 = None;
            }
            if has("r2") {
                over.r2 = None;
            }
            if has("lightbar") || has("lightbar_mode") {
                over.lightbar = None;
            }
            if has("player_leds") {
                over.player_leds = None;
            }
        }
    }

    pub fn save_config(&self) {
        let text = serde_json::to_string_pretty(&*lock(&self.cfg)).unwrap_or_default();
        let _ = std::fs::write(self.folder.join("config.json"), text);
    }

    pub fn clear_mods(&self) {
        *lock(&self.over) = Default::default();
    }

    /// Choose which controller the window shows and the tests use.
    pub fn select(&self, player: usize) {
        self.selected.store(player, Ordering::Relaxed);
        *lock(&self.shown) = None;
    }

    pub fn view(&self) -> View {
        let cfg = self.config();
        let busy = lock(&self.busy).is_some();
        let dsx_active = lock(&self.last_mod).is_some_and(|t| t.elapsed() < Duration::from_secs(10));
        let live = lock(&self.live);
        let connected = live.pads.each_ref().map(|p| p.as_ref().is_some_and(|p| p.state.is_some()));
        let player = shown_player(&connected, self.selected.load(Ordering::Relaxed));
        let mods = lock(&self.over)[player].names();
        let pad = live.pads[player].as_ref();
        let players: Vec<(usize, u8)> = live
            .pads
            .iter()
            .enumerate()
            .filter_map(|(i, p)| Some((i, p.as_ref()?.state?.battery)))
            .collect();
        let seen = lock(&self.seen).clone();
        let text = |key: &str| pad.and_then(|p| p.info[key].as_str()).unwrap_or_default().to_string();
        let state = pad.and_then(|p| p.state);
        let lightbar = match pad {
            Some(p) if state.is_some() && !self.hands_off(&cfg) => p.lightbar,
            _ if cfg.lightbar_mode == "player" => PLAYER_COLOURS[player],
            _ => cfg.lightbar,
        };
        View {
            player,
            state,
            model: text("model"),
            link: text("link"),
            firmware: text("update_version"),
            muted: pad.is_some_and(|p| p.muted),
            // "No controller" is already plain from the sidebar, so it gets no banner.
            errors: live
                .errors
                .iter()
                .filter(|(_, v)| !v.starts_with("No DualSense"))
                .map(|(&(who, what), v)| match who {
                    APP => format!("{what}: {v}"),
                    _ if players.len() > 1 => format!("Player {} {what}: {v}", who + 1),
                    _ => format!("{what}: {v}"),
                })
                .collect(),
            players,
            busy,
            xbox_on: pad.is_some_and(|p| p.xbox_on),
            hidden: live.hidden,
            hands_off: self.hands_off(&cfg),
            update: lock(&self.update).clone(),
            ps5_game: cfg.auto_release.then(|| lock(&self.seen).ps5.clone()).flatten(),
            game: seen.game.map(|g| g.1),
            maybe: seen.maybe,
            direct: pad.is_some_and(|p| self.bridge_for(&p.path).is_none()),
            dsx_on: live.dsx_on,
            dsx_active,
            mods,
            haptics_ms: pad.map_or(0.0, |p| p.haptics_ms),
            autostart: live.autostart,
            lightbar,
            dots: player_dots(&cfg, player),
            cfg,
        }
    }

    fn error(&self, who: usize, what: &'static str, message: Option<String>) {
        let mut live = lock(&self.live);
        match message {
            Some(m) => live.errors.insert((who, what), m),
            None => live.errors.remove(&(who, what)),
        };
    }

    fn failed(&self, who: usize, what: &'static str) -> bool {
        lock(&self.live).errors.contains_key(&(who, what))
    }

    /// Change one controller's entry, if it is still there.
    fn pad(&self, player: usize, change: impl FnOnce(&mut Pad)) {
        if let Some(pad) = lock(&self.live).pads[player].as_mut() {
            change(pad);
        }
    }

    /// Store the latest input and wake the window if it looks different.
    fn publish(&self, player: usize, state: State) {
        let (first, watched) = {
            let mut live = lock(&self.live);
            let connected = live.pads.each_ref().map(|p| p.as_ref().is_some_and(|p| p.state.is_some()));
            let watched = shown_player(&connected, self.selected.load(Ordering::Relaxed)) == player;
            let Some(pad) = live.pads[player].as_mut() else { return };
            (pad.state.replace(state).is_none(), watched)
        };
        if first {
            self.wake.signal();
        } else if watched {
            let mut shown = lock(&self.shown);
            if shown.as_ref().is_none_or(|old| differs(old, &state)) {
                *shown = Some(state);
                self.wake.signal();
            }
        }
    }

    /// Answer DSX mods on UDP until the flag drops.
    fn serve_mods(self: Arc<Self>, socket: UdpSocket, running: Arc<AtomicBool>) {
        let mut buf = vec![0u8; 65535];
        while running.load(Ordering::Relaxed) {
            let Ok((n, sender)) = socket.recv_from(&mut buf) else { continue };
            let data = buf[..n].strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&buf[..n]);
            let Ok(packet) = serde_json::from_slice::<Value>(data) else { continue };
            dsx::apply(&packet, &mut *lock(&self.over));
            {
                let mut mod_port = lock(&self.mod_port);
                if mod_port.map(|m| m.0) != Some(sender.port()) {
                    *mod_port = Some((sender.port(), false));
                }
            }
            *lock(&self.last_mod) = Some(Instant::now());
            let battery = lock(&self.live).pads.iter().flatten().find_map(|p| p.state.map(|s| s.battery));
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let reply = json!({
                "Status": "DSX Received UDP Instructions", "TimeReceived": now,
                "isControllerConnected": battery.is_some(), "BatteryLevel": battery.unwrap_or(0),
            });
            let _ = socket.send_to(reply.to_string().as_bytes(), sender);
        }
    }

    /// When the game with the mod closes, give back the user's own settings.
    /// A mod that opens a new socket for every message never counts as open,
    /// so it is left alone.
    fn release_closed_mod(&self) {
        let mut mod_port = lock(&self.mod_port);
        match *mod_port {
            Some((port, _)) if dsx::port_in_use(port) => *mod_port = Some((port, true)),
            Some((_, true)) => {
                *mod_port = None;
                self.clear_mods();
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------- tests ----

    pub fn start_test(self: &Arc<Self>, name: &str, player: usize) -> bool {
        let Some(name) = ["rumble", "haptics", "speaker", "mic", "lights", "fade"].into_iter().find(|n| *n == name)
        else {
            return false;
        };
        let haptics_on = {
            let live = lock(&self.live);
            let Some(pad) = live.pads.get(player).and_then(Option::as_ref) else { return false };
            if pad.state.is_none() || self.hands_off(&self.config()) {
                return false;
            }
            live.pads.iter().flatten().any(|p| p.haptics_ms > 0.0)
        };
        {
            let mut busy = lock(&self.busy);
            if busy.is_some() {
                return false;
            }
            *busy = Some(name);
        }
        let shared = self.clone();
        thread::spawn(move || {
            // Audio tests need the sound card to themselves; the players let go of it.
            if haptics_on && matches!(name, "haptics" | "speaker" | "mic") {
                thread::sleep(Duration::from_millis(400));
            }
            let result = shared.run_test(name, player);
            shared.error(APP, "test", result.err().map(|e| format!("{name}: {e}")));
            *lock(&shared.test) = TestOutput::default();
            *lock(&shared.busy) = None;
        });
        true
    }

    fn run_test(&self, name: &str, player: usize) -> Result<(), String> {
        let pause = |ms| thread::sleep(Duration::from_millis(ms));
        let (wireless, headphones, path, container) = {
            let live = lock(&self.live);
            let Some(pad) = live.pads[player].as_ref() else { return Err("the controller left".into()) };
            let headphones = pad.state.is_some_and(|s| s.headphones);
            (pad.bluetooth, headphones, pad.path.clone(), pad.container.clone())
        };
        // Over USB the sound card plays it; over Bluetooth it goes in HID reports.
        let play = |samples: &[[f32; 4]]| {
            if wireless {
                bt_audio::play_on(Some(&path), samples, headphones)
            } else {
                audio::play_on(container.as_deref(), samples)
            }
        };
        let show = |output: TestOutput| *lock(&self.test) = TestOutput { player, ..output };
        match name {
            "rumble" => {
                for rumble in [(200, 0), (0, 0), (0, 200), (0, 0)] {
                    show(TestOutput { rumble: Some(rumble), ..Default::default() });
                    pause(600);
                }
            }
            "lights" => {
                for colour in [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]] {
                    show(TestOutput { lightbar: Some(colour), ..Default::default() });
                    pause(500);
                }
            }
            "fade" => {
                for animation in [2, 1] {
                    show(TestOutput { fade: animation, ..Default::default() });
                    pause(1500);
                }
            }
            "haptics" => {
                play(&[2, 3, 2, 3].map(|c| audio::tone(90.0, 0.35, &[c], 1.0)).concat())?;
            }
            "speaker" => {
                play(&[523.0, 659.0, 784.0].map(|f| audio::tone(f, 0.25, &[0, 1], 0.5)).concat())?;
            }
            "mic" => {
                // Record three seconds, then play it back. Nothing is saved.
                let clip = if wireless {
                    bt_audio::record_on(Some(&path), 3.0, || {})?
                } else {
                    audio::record_on(container.as_deref(), 3.0, || {})?
                };
                let peak = clip.iter().fold(0f32, |m, v| m.max(v.abs()));
                let gain = (0.8 / peak.max(1e-6)).min(8.0);
                let frames: Vec<[f32; 4]> = clip.iter().map(|v| [v * gain, v * gain, 0.0, 0.0]).collect();
                play(&frames)?;
            }
            _ => {}
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ player ----

/// The loop behind one controller, running on its own thread.
struct Player {
    shared: Arc<Shared>,
    number: usize,
    stop: Arc<AtomicBool>,
    pad: DualSense,
    /// Over Bluetooth, sending goes through this so that reading never waits.
    courier: Option<Courier>,
    path: CString,
    container: Option<String>,
    xbox: Option<XboxBridge>,
    /// Whether each gun-click trigger (L2, R2) has given way.
    fired: [bool; 2],
    rumble: Arc<AtomicU32>,
    haptics: Option<SoundHaptics>,
    haptics_retry: Instant,
    touch: TouchMouse,
    gyro: GyroMouse,
    started: Instant,
}

impl Player {
    fn send(&mut self, common: [u8; p::COMMON_LEN]) -> Result<(), String> {
        match &self.courier {
            Some(courier) => {
                courier.send(common);
                Ok(())
            }
            None => self.pad.send_common(common),
        }
    }

    fn error(&self, what: &'static str, message: Option<String>) {
        self.shared.error(self.number, what, message);
    }

    /// Start or stop the optional parts to match the settings.
    fn apply_features(&mut self) {
        let cfg = self.shared.config();
        let active = !self.shared.hands_off(&cfg);

        if active && cfg.xbox {
            if self.xbox.is_none() && !self.shared.failed(self.number, "xbox") {
                match XboxBridge::start(self.rumble.clone()) {
                    Ok(x) => self.xbox = Some(x),
                    Err(e) => self.error("xbox", Some(e)),
                }
            }
        } else {
            self.xbox = None; // dropping it unplugs the virtual pad
            self.rumble.store(0, Ordering::Relaxed);
            self.error("xbox", None);
        }

        self.apply_haptics(&cfg, active);
        let xbox_on = self.xbox.is_some();
        self.shared.pad(self.number, |pad| pad.xbox_on = xbox_on);
    }

    fn apply_haptics(&mut self, cfg: &Config, active: bool) {
        let audio_test = matches!(*lock(&self.shared.busy), Some("haptics" | "speaker" | "mic"));
        let bluetooth = self.pad.bluetooth;
        // Are this controller's headphones the PC's speaker right now?
        let has_sound = lock(&self.shared.takeover).as_ref() == Some(&self.path);
        let bridge = self.shared.bridge_for(&self.path).filter(|_| bluetooth);
        // (Copying the controller's own sound back to it would only echo.)
        let speaker = bluetooth && cfg.bt_speaker && !audio::default_is_controller();
        // With only the game's sound wanted, there is nothing to hear until one runs.
        let game = lock(&self.shared.seen).game.as_ref().map(|g| g.0).filter(|_| speaker && !cfg.bt_speaker_all);
        let route = audio::Route {
            bluetooth,
            // In Hands off the game drives the vibration; the speaker still plays along.
            haptics: cfg.sound_haptics && active,
            speaker: speaker && (cfg.bt_speaker_all || game.is_some()),
            program: game,
            // Taking the sound card for ourselves would silence the headphones.
            exclusive: cfg.audio_exclusive && !has_sound,
            bridge: bridge.as_ref().map(|b| Arc::as_ptr(b) as usize),
        };
        // Over Bluetooth the pretend controller then carries sound and vibration.
        let taken = has_sound && bluetooth;
        let wanted = !audio_test && !taken && (route.haptics || route.speaker);
        if self.haptics.as_ref().is_some_and(|h| h.route != route) {
            self.haptics = None; // a setting changed: reopen with the new one
        }
        if let Some(why) = self.haptics.as_ref().and_then(SoundHaptics::failed) {
            // Usually the default speakers changed: reopen on the new ones.
            self.haptics = None;
            self.error("haptics", (!why.contains("changed")).then_some(why));
            self.haptics_retry = Instant::now() + Duration::from_secs(1);
        }
        if !wanted {
            self.haptics = None;
            if !route.haptics && !route.speaker {
                self.error("haptics", None);
            }
        } else if self.haptics.is_none() && Instant::now() >= self.haptics_retry {
            let target = audio::Target { path: self.path.clone(), container: self.container.clone(), bridge };
            match SoundHaptics::start(cfg.haptics_gain, route, target) {
                Ok(h) => {
                    self.haptics = Some(h);
                    self.error("haptics", None);
                }
                Err(e) => {
                    self.error("haptics", Some(e));
                    self.haptics_retry = Instant::now() + Duration::from_secs(5);
                }
            }
        }
        let mut live = lock(&self.shared.live);
        if let Some(pad) = live.pads[self.number].as_mut() {
            pad.haptics_ms = match &self.haptics {
                Some(h) => {
                    h.set_gain(cfg.haptics_gain);
                    h.set_headphones(pad.state.is_some_and(|s| s.headphones));
                    h.period_ms
                }
                None => 0.0,
            };
        }
    }

    fn lightbar(&self, cfg: &Config, over: &Override, state: &State) -> [u8; 3] {
        if let Some(c) = over.lightbar {
            return c;
        }
        let t = self.started.elapsed().as_secs_f32();
        if state.charge == "discharging" && state.battery <= 15 {
            return [(255.0 * (0.25 + 0.75 * (t * 3.0).sin().abs())) as u8, 0, 0];
        }
        match cfg.lightbar_mode.as_str() {
            "player" => PLAYER_COLOURS[self.number],
            "off" => [0, 0, 0],
            "battery" if state.battery > 50 => [0, 160, 40],
            "battery" if state.battery > 20 => [170, 110, 0],
            "battery" => [200, 0, 0],
            "rainbow" => [0.0, 1.0, 2.0].map(|k: f32| {
                // three sine waves a third of a turn apart
                (100.0 + 100.0 * (t / 8.0 * 2.0 * PI - k * 2.0 * PI / 3.0).cos()) as u8
            }),
            _ => cfg.lightbar,
        }
    }

    fn dot_mask(&self, cfg: &Config) -> u8 {
        p::PLAYER_LEDS[player_dots(cfg, self.number).min(5) as usize]
    }

    /// The "Game vibration" strength as (the controller's own reduction, what to
    /// multiply rumble by). Where games reach the controller past the app, only
    /// the controller itself can weaken what they send.
    fn vibration(&self, cfg: &Config) -> (u8, f32) {
        let through_us = self.xbox.is_some() || self.shared.bridge_for(&self.path).is_some();
        split_strength(cfg.rumble_strength, through_us)
    }

    /// What goes out in Hands off: lights once, triggers limp, and the settings
    /// that go for games too.
    fn hands_off_output(&self, cfg: &Config, state: &State) -> [u8; p::COMMON_LEN] {
        let mut packed = Output {
            lightbar: self.lightbar(cfg, &Override::default(), state),
            player_leds: self.dot_mask(cfg),
            audio: audio_settings(cfg, state.headphones),
            motor_power: self.vibration(cfg).0,
            trigger_power: cfg.trigger_power,
            haptic_filter: cfg.haptic_filter,
            ..Default::default()
        }
        .common();
        // Speaker or headphones is the game's choice, unless you made one, or the
        // speaker plays along and must stay on.
        let playing_along = self.pad.bluetooth && cfg.bt_speaker;
        if !playing_along && !chose_route(cfg) && !cfg.mic_cleanup {
            packed[0] &= !0x80;
            packed[1] &= !0x80;
        }
        packed
    }

    fn build_output(&self, cfg: &Config, state: &State, muted: bool) -> Output {
        let over = lock(&self.shared.over)[self.number];
        let test = *lock(&self.shared.test);
        let test = if test.player == self.number { test } else { TestOutput::default() };
        let rumble = self.rumble.load(Ordering::Relaxed);
        let (motor_power, strength) = self.vibration(cfg);
        let scale = |v: u8| (v as f32 * strength).min(255.0) as u8;
        let (left, right) = test.rumble.unwrap_or(((rumble >> 8) as u8, rumble as u8));
        let audio = audio_settings(cfg, state.headphones);
        Output {
            rumble_left: scale(left),
            rumble_right: scale(right),
            l2: over.l2.unwrap_or_else(|| cfg.l2.block()),
            r2: over.r2.unwrap_or_else(|| cfg.r2.block()),
            lightbar: test.lightbar.unwrap_or_else(|| self.lightbar(cfg, &over, state)),
            player_leds: over.player_leds.unwrap_or_else(|| self.dot_mask(cfg)),
            led_brightness: cfg.led_brightness,
            mute_led: over.mute_led.unwrap_or(muted as u8),
            mic_mute: muted,
            audio,
            motor_power,
            trigger_power: cfg.trigger_power,
            haptic_filter: cfg.haptic_filter,
            light_fade: test.fade,
        }
    }

    /// Only the lowest connected player moves the mouse, so two people can't fight over it.
    fn drives_mouse(&self) -> bool {
        lock(&self.shared.live).pads[..self.number].iter().all(Option::is_none)
    }

    fn run(&mut self) -> Result<(), String> {
        let mut last_sent: Option<[u8; p::COMMON_LEN]> = None;
        let mut sent_at = Instant::now();
        let mut seen_at = Instant::now();
        let mut apply_at = Instant::now();
        let mut mute_was = false;
        // The settings last sent in Hands off.
        let mut released: Option<[u8; p::COMMON_LEN]> = None;

        let mut report = [0u8; 128];
        while self.shared.running.load(Ordering::Relaxed) && !self.stop.load(Ordering::Relaxed) {
            let n = self.pad.read_raw(&mut report, 100)?;
            let read = self.pad.parse(&report[..n]);
            let bridge = self.shared.bridge_for(&self.path);
            if let Some(bridge) = &bridge {
                if let (Some(state), Some(payload)) = (&read, p::input_payload(&report[..n], self.pad.bluetooth)) {
                    bridge.input(payload, state.headphones);
                } else if let Some(frame) = p::mic_frame(&report[..n]) {
                    bridge.mic(frame);
                }
            }
            if Instant::now() >= apply_at {
                apply_at = Instant::now() + Duration::from_millis(300);
                self.apply_features();
            }
            let Some(state) = read else {
                // Silence: leave only if Windows no longer lists the controller.
                if seen_at.elapsed() > Duration::from_secs(3) {
                    seen_at = Instant::now();
                    if !lock(&self.shared.present).contains(&self.path) {
                        return Err("controller disconnected".into());
                    }
                }
                continue;
            };
            seen_at = Instant::now();
            self.shared.publish(self.number, state);
            let cfg = self.shared.config();
            if let Some(bridge) = &bridge {
                bridge.set_wishes(bridge::Wishes {
                    vibration: cfg.rumble_strength,
                    audio: audio_settings(&cfg, state.headphones),
                    route: chose_route(&cfg),
                });
            }

            if self.shared.hands_off(&cfg) {
                let all = self.hands_off_output(&cfg, &state);
                let settings = settings_only(&all);
                if released != Some(settings) {
                    let mut packed = if released.is_none() { all } else { settings };
                    if released.replace(settings).is_none() {
                        self.touch.release(&mut system::inject);
                    }
                    if let Some(bridge) = &bridge {
                        bridge.overlay(&mut packed);
                    }
                    self.send(packed)?;
                }
                continue;
            }
            released = None;

            let pressed = state.pressed("mute");
            let mut muted = lock(&self.shared.live).pads[self.number].as_ref().is_some_and(|p| p.muted);
            if pressed && !mute_was && cfg.mute_button {
                muted = !muted;
                self.shared.pad(self.number, |pad| pad.muted = muted);
                lock(&self.shared.over)[self.number].mute_led = None;
            }
            mute_was = pressed;

            let mouse = self.drives_mouse();
            if mouse && cfg.touch_mouse {
                self.touch.update(&state, cfg.touch_sensitivity, &mut system::inject);
            } else {
                self.touch.release(&mut system::inject);
            }
            if mouse {
                self.gyro.update(&state, &cfg.gyro_mode, cfg.gyro_sensitivity, &mut system::inject);
            }
            let over = lock(&self.shared.over)[self.number];
            if let Some(xbox) = self.xbox.as_mut() {
                let mut l2 = over.l2_threshold.unwrap_or(cfg.l2_threshold);
                let mut r2 = over.r2_threshold.unwrap_or(cfg.r2_threshold);
                // With a gun click on a trigger, the game gets the pull only
                // once the click gives way, not at the first touch.
                let mut seen = state;
                let [left, right] = &mut self.fired;
                match p::click_points(&over.l2.unwrap_or_else(|| cfg.l2.block())) {
                    Some(points) => (seen.l2, l2) = (p::click_gate(left, state.l2, state.l2_status, points), 0),
                    None => *left = false,
                }
                match p::click_points(&over.r2.unwrap_or_else(|| cfg.r2.block())) {
                    Some(points) => (seen.r2, r2) = (p::click_gate(right, state.r2, state.r2_status, points), 0),
                    None => *right = false,
                }
                if let Err(e) = xbox.update(&seen, l2, r2) {
                    self.xbox = None;
                    self.error("xbox", Some(e));
                }
            }

            let output = self.build_output(&cfg, &state, muted);
            let mut packed = output.common();
            if let Some(bridge) = &bridge {
                bridge.overlay(&mut packed);
            }
            self.shared.pad(self.number, |pad| pad.lightbar = output.lightbar);
            // Re-send once a second in case another program overwrote us.
            if last_sent != Some(packed) || sent_at.elapsed() > Duration::from_secs(1) {
                self.send(packed)?;
                (last_sent, sent_at) = (Some(packed), Instant::now());
            }
        }
        Ok(())
    }

    fn close(&mut self) {
        self.touch.release(&mut system::inject);
        self.haptics = None;
        self.xbox = None;
        let _ = self.send(Output::default().common()); // triggers limp, motors off
    }
}

// ----------------------------------------------------------------- manager ----

#[derive(Debug, PartialEq)]
enum Place {
    /// A new controller takes this free player number.
    Take(usize),
    /// The same controller is now on Bluetooth too: move it over from the cable,
    /// because while both are connected it only plays sound sent wirelessly.
    Replace(usize),
    /// Already running, or every player number is taken.
    Skip,
}

/// Where a freshly found controller goes. `taken` holds (address, on Bluetooth)
/// per player; `before` remembers who had which number.
fn place(
    taken: &[Option<(String, bool)>; PLAYERS],
    before: &HashMap<String, usize>,
    mac: &str,
    bluetooth: bool,
) -> Place {
    if let Some(i) = taken.iter().position(|t| t.as_ref().is_some_and(|t| t.0 == mac)) {
        let was_bluetooth = taken[i].as_ref().is_some_and(|t| t.1);
        return if bluetooth && !was_bluetooth { Place::Replace(i) } else { Place::Skip };
    }
    let free = |i: usize| taken[i].is_none();
    // Its old number if possible, then one nobody else has a claim on.
    before
        .get(mac)
        .copied()
        .filter(|&i| free(i))
        .or_else(|| (0..PLAYERS).find(|&i| free(i) && !before.values().any(|&v| v == i)))
        .or_else(|| (0..PLAYERS).find(|&i| free(i)))
        .map_or(Place::Skip, Place::Take)
}

struct Running {
    path: CString,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// Speaker, headphone and mic settings as the controller takes them.
fn audio_settings(cfg: &Config, headphones: bool) -> Option<p::Audio> {
    (cfg.audio_route != "leave").then(|| {
        let v = cfg.volume as u32;
        p::Audio {
            speaker: match cfg.audio_route.as_str() {
                "speaker" => true,
                "headphones" => false,
                _ => !headphones,
            },
            speaker_volume: if v == 0 { 0 } else { (0x3D + v * (0x64 - 0x3D) / 100) as u8 },
            headphone_volume: (v * 127 / 100) as u8,
            mic_volume: (cfg.mic_volume as u32 * 64 / 100) as u8,
            mic_cleanup: cfg.mic_cleanup,
        }
    })
}

/// Speaker or headphones picked by hand, not left to the controller or the game.
fn chose_route(cfg: &Config) -> bool {
    matches!(cfg.audio_route.as_str(), "speaker" | "headphones")
}

/// Split a vibration strength into the controller's own reduction (eighths off)
/// and what is left to multiply by. The first also weakens what we never see.
fn split_strength(strength: f32, through_us: bool) -> (u8, f32) {
    if through_us || strength >= 1.0 {
        return (0, strength);
    }
    let less = ((1.0 - strength) * 8.0).round().clamp(0.0, 7.0);
    (less as u8, strength / (1.0 - less / 8.0))
}

/// Of a whole report, only volume, sound routing and strength: no lights,
/// triggers or rumble, which are the game's in Hands off.
fn settings_only(report: &[u8; p::COMMON_LEN]) -> [u8; p::COMMON_LEN] {
    let mut kept = [0; p::COMMON_LEN];
    (kept[0], kept[1]) = (report[0] & 0xF0, report[1] & 0xE0);
    kept[4..8].copy_from_slice(&report[4..8]);
    kept[36..38].copy_from_slice(&report[36..38]);
    kept[39] = report[39];
    kept
}

struct Manager {
    shared: Arc<Shared>,
    running: [Option<Running>; PLAYERS],
    before: HashMap<String, usize>,
    /// Paths not worth opening again before this time (a second link, or a dead one).
    skipped: HashMap<CString, Instant>,
    hidhide: HidHide,
    hidden_pads: usize,
    mods: Option<Arc<AtomicBool>>,
    game_was_on: bool,
    hide_retry: Instant,
    takeover: audio::Takeover,
    remember_at: Instant,
}

impl Manager {
    /// Stop one controller's loop and forget the controller.
    fn remove(&mut self, player: usize) {
        let was_running = self.running[player].take().map(|running| {
            running.stop.store(true, Ordering::Relaxed);
            let _ = running.thread.join();
        });
        if was_running.is_none() {
            return;
        }
        let mut live = lock(&self.shared.live);
        live.pads[player] = None;
        live.errors.retain(|&(who, _), _| who != player);
        drop(live);
        self.skipped.clear(); // its other link may take over right away
        *lock(&self.shared.shown) = None;
        self.shared.wake.signal();
    }

    /// Start at most one new controller per scan, so players come up in order.
    fn scan(&mut self) {
        for player in 0..PLAYERS {
            if self.running[player].as_ref().is_some_and(|r| r.thread.is_finished()) {
                self.remove(player);
            }
        }
        let Ok(found) = device::hid().map(|mut api| device::list(&mut api)) else { return };
        *lock(&self.shared.present) = found.iter().map(|f| f.path.clone()).collect();
        if found.is_empty() && self.running.iter().all(Option::is_none) {
            let text = "No DualSense found. Plug it in, or pair it over Bluetooth.";
            self.shared.error(APP, "controller", Some(text.into()));
        }
        for candidate in found {
            if self.running.iter().flatten().any(|r| r.path == candidate.path)
                || self.skipped.get(&candidate.path).is_some_and(|&until| Instant::now() < until)
            {
                continue;
            }
            let later = Instant::now() + Duration::from_secs(5);
            match self.start(&candidate) {
                Ok(true) => {
                    self.shared.error(APP, "controller", None);
                    break;
                }
                Ok(false) => {
                    self.skipped.insert(candidate.path, later);
                }
                // Only worth mentioning if no controller works at all.
                Err(e) if self.running.iter().all(Option::is_none) => {
                    self.shared.error(APP, "controller", Some(e));
                }
                Err(_) => {
                    self.skipped.insert(candidate.path, later);
                }
            }
        }
    }

    fn start(&mut self, found: &Found) -> Result<bool, String> {
        let pad = DualSense::open_found(&*device::hid()?, found)?;
        let info = pad.info()?;
        let courier = match found.bluetooth {
            true => Some(Courier::new(DualSense::open_writer(&mut *device::hid()?, Some(&found.path))?)),
            false => None,
        };
        // Windows can list a wireless pad that has gone quiet. Don't give it a
        // player number (or take over its cable) until it actually talks.
        if found.bluetooth && !(0..3).any(|_| matches!(pad.read(100), Ok(Some(_)))) {
            return Ok(false);
        }
        let mac = info["mac"].as_str().unwrap_or_default().to_string();
        let taken = lock(&self.shared.live)
            .pads
            .each_ref()
            .map(|p| p.as_ref().map(|p| (p.mac.clone(), p.bluetooth)));
        let player = match place(&taken, &self.before, &mac, found.bluetooth) {
            Place::Take(i) => i,
            Place::Replace(i) => {
                self.remove(i);
                i
            }
            Place::Skip => return Ok(false),
        };
        self.before.insert(mac.clone(), player);
        let container = device::container_id(&found.path);
        lock(&self.shared.live).pads[player] = Some(Pad {
            path: found.path.clone(),
            container: container.clone(),
            mac,
            bluetooth: found.bluetooth,
            info,
            ..Default::default()
        });
        let stop = Arc::new(AtomicBool::new(false));
        let mut one = Player {
            shared: self.shared.clone(),
            number: player,
            stop: stop.clone(),
            pad,
            courier,
            path: found.path.clone(),
            container,
            xbox: None,
            fired: [false; 2],
            rumble: Default::default(),
            haptics: None,
            haptics_retry: Instant::now(),
            touch: TouchMouse::default(),
            gyro: GyroMouse::default(),
            started: Instant::now(),
        };
        let thread = thread::spawn(move || {
            audio::init_thread(false);
            // An error here just means the controller left; the manager sees the thread end.
            let _ = one.run();
            one.close();
        });
        self.running[player] = Some(Running { path: found.path.clone(), stop, thread });
        Ok(true)
    }

    /// The parts shared by all controllers: hiding the real ones and game mods.
    fn apply_features(&mut self) {
        let cfg = self.shared.config();
        self.apply_mods(cfg.dsx_server);
        let bridged = self.apply_bridge(cfg.virtual_usb, cfg.audio_exclusive);
        self.apply_takeover(&cfg);

        let (pads, emulated) = {
            let live = lock(&self.shared.live);
            (live.pads.iter().flatten().count(), live.pads.iter().flatten().filter(|p| p.xbox_on).count())
        };
        // Hide only once every controller has its stand-in.
        let off = self.shared.hands_off(&cfg);
        let xbox_hides = !off && cfg.hide_real && pads > 0 && emulated == pads;
        let want_hidden = xbox_hides || bridged.is_some();
        if want_hidden {
            if (self.hidhide.hidden.is_empty() || (xbox_hides && pads > self.hidden_pads))
                && Path::new(system::HIDHIDE).exists()
                && Instant::now() >= self.hide_retry
            {
                // With only the pretend controller, hide just the one it stands in for.
                let present: Vec<String> = match &bridged {
                    Some(path) if !xbox_hides => device::instance_id(path).into_iter().collect(),
                    _ => lock(&self.shared.present).iter().filter_map(|path| device::instance_id(path)).collect(),
                };
                match self.hidhide.hide(&present) {
                    Ok(()) => {
                        self.hidden_pads = pads;
                        self.shared.error(APP, "hidhide", None);
                    }
                    Err(e) => {
                        // Often just another program using HidHide right now.
                        self.hide_retry = Instant::now() + Duration::from_secs(10);
                        let _ = self.hidhide.unhide();
                        self.shared.error(APP, "hidhide", Some(e));
                    }
                }
            }
        } else if off || !cfg.hide_real || pads == 0 || emulated == 0 {
            // (A controller that just arrived has no stand-in yet: leave the others hidden.)
            self.hidden_pads = 0;
            if let Err(e) = self.hidhide.unhide() {
                self.shared.error(APP, "hidhide", Some(e));
            } else if !cfg.hide_real {
                self.shared.error(APP, "hidhide", None);
            }
        }

        let mut live = lock(&self.shared.live);
        live.hidden = !self.hidhide.hidden.is_empty();
        live.dsx_on = self.mods.is_some();
    }

    /// Plug the pretend wired controller in or out. Returns the wireless
    /// controller it currently stands in for.
    fn apply_bridge(&mut self, wanted: bool, lowest_delay: bool) -> Option<CString> {
        // The lowest player that is on Bluetooth.
        let target = lock(&self.shared.live)
            .pads
            .iter()
            .flatten()
            .find(|p| p.bluetooth && p.state.is_some())
            .map(|p| p.path.clone())
            .filter(|_| wanted && bridge::installed());
        let current = lock(&self.shared.bridge).clone();
        if current.as_ref().map(|b| &b.path) != target.as_ref() {
            if let Some(old) = current {
                lock(&self.shared.bridge).take();
                old.close();
            }
            if let Some(path) = &target {
                if !self.shared.failed(APP, "usb") {
                    match Bridge::start(path) {
                        Ok(new) => *lock(&self.shared.bridge) = Some(Arc::new(new)),
                        Err(e) => self.shared.error(APP, "usb", Some(e)),
                    }
                }
            }
        }
        if !wanted {
            self.shared.error(APP, "usb", None);
        }
        // Once no game with its own support is left, its lights and triggers go too.
        let game = lock(&self.shared.seen).ps5.is_some();
        let bridge = lock(&self.shared.bridge).clone();
        if let Some(bridge) = &bridge {
            bridge.set_lowest_delay(lowest_delay);
            if self.game_was_on && !game {
                bridge.forget_programs();
            }
        }
        self.game_was_on = game;
        bridge.map(|b| b.path.clone())
    }

    /// Headphones plugged into a controller become the PC's speaker; unplugging
    /// them, or losing the controller, gives the sound back.
    fn apply_takeover(&mut self, cfg: &Config) {
        let wanted = cfg.headphone_takeover && cfg.audio_route != "speaker";
        let bridge = lock(&self.shared.bridge).clone();
        // A wireless controller has a sound card only once the pretend one is up.
        let ready = |p: &Pad| !p.bluetooth || bridge.as_ref().is_some_and(|b| b.path == p.path && b.settled());
        let headset = lock(&self.shared.live)
            .pads
            .iter()
            .flatten()
            .find(|p| wanted && p.state.is_some_and(|s| s.headphones) && ready(p))
            .map(|p| (p.path.clone(), p.container.clone(), p.bluetooth));

        let current = lock(&self.shared.takeover).clone();
        if current.is_some() && current.as_ref() != headset.as_ref().map(|h| &h.0) {
            // With the controller or its sound card gone, Windows has already picked
            // something else by itself; only unplugged headphones leave a choice to respect.
            let unplugged = lock(&self.shared.live).pads.iter().flatten().any(|p| Some(&p.path) == current.as_ref() && ready(p));
            self.takeover.release(unplugged);
            *lock(&self.shared.takeover) = None;
        }
        match &headset {
            Some((path, container, bluetooth)) => {
                // The pretend controller has a container of its own.
                let container = container.as_deref().filter(|_| !bluetooth);
                match self.takeover.claim(container) {
                    Ok(()) => {
                        *lock(&self.shared.takeover) = Some(path.clone());
                        self.shared.error(APP, "takeover", None);
                    }
                    Err(e) => self.shared.error(APP, "takeover", Some(e)),
                }
            }
            None => {
                self.shared.error(APP, "takeover", None);
                if Instant::now() >= self.remember_at {
                    self.remember_at = Instant::now() + Duration::from_secs(2);
                    self.takeover.remember();
                }
            }
        }
        if let Some(bridge) = &bridge {
            let felt = lock(&self.shared.takeover).as_ref() == Some(&bridge.path)
                && cfg.sound_haptics
                && !self.shared.hands_off(cfg);
            bridge.set_shake(if felt { cfg.haptics_gain } else { 0.0 });
        }
    }

    fn apply_mods(&mut self, wanted: bool) {
        if !wanted {
            if let Some(flag) = self.mods.take() {
                flag.store(false, Ordering::Relaxed);
            }
            self.shared.error(APP, "dsx", None);
        } else if self.mods.is_none() && !self.shared.failed(APP, "dsx") {
            let socket = UdpSocket::bind(("127.0.0.1", dsx::PORT))
                .and_then(|s| s.set_read_timeout(Some(Duration::from_millis(200))).map(|_| s));
            match socket {
                Ok(socket) => {
                    dsx::write_port_file();
                    let flag = Arc::new(AtomicBool::new(true));
                    let (shared, running) = (self.shared.clone(), flag.clone());
                    thread::spawn(move || shared.serve_mods(socket, running));
                    self.mods = Some(flag);
                }
                Err(e) => self.shared.error(APP, "dsx", Some(e.to_string())),
            }
        }
    }

    fn run(&mut self) {
        audio::init_thread(false);
        let mut scan_at = Instant::now();
        while self.shared.running.load(Ordering::Relaxed) {
            if Instant::now() >= scan_at {
                self.shared.release_closed_mod();
                self.scan();
                scan_at = Instant::now() + Duration::from_millis(700);
            }
            self.apply_features();
            thread::sleep(Duration::from_millis(150));
        }
        self.takeover.release(false);
        if let Some(bridge) = lock(&self.shared.bridge).take() {
            bridge.close();
        }
        for player in 0..PLAYERS {
            self.remove(player);
        }
        if let Err(e) = self.hidhide.unhide() {
            eprintln!("could not unhide the controller: {e}");
        }
    }
}

/// Run on its own thread until `shared.running` goes false, then clean up.
pub fn start(shared: Arc<Shared>) -> JoinHandle<()> {
    thread::spawn(move || {
        if let Err(e) = device::hid() {
            shared.error(APP, "controller", Some(e));
            shared.stopped.store(true, Ordering::Relaxed);
            return;
        }
        let watched = shared.clone();
        thread::spawn(move || watched.watch_games());
        let updates = shared.clone();
        thread::spawn(move || updates.watch_updates());
        system::allow_me();
        let every_copy = std::env::var_os("LOCALAPPDATA").map(|v| Path::new(&v).join("DualSense Hub"));
        let mut hidhide = HidHide::new(every_copy.as_deref().unwrap_or(&shared.folder), &shared.folder);
        let _ = hidhide.unhide(); // left over from a crash or forced shutdown
        let mut manager = Manager {
            shared: shared.clone(),
            running: Default::default(),
            before: Default::default(),
            skipped: Default::default(),
            hidhide,
            hidden_pads: 0,
            mods: None,
            game_was_on: false,
            takeover: Default::default(),
            remember_at: Instant::now(),
            hide_retry: Instant::now(),
        };
        manager.run();
        shared.stopped.store(true, Ordering::Relaxed);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(entries: &[(usize, &str, bool)]) -> [Option<(String, bool)>; PLAYERS] {
        let mut slots: [Option<(String, bool)>; PLAYERS] = Default::default();
        for &(i, mac, bluetooth) in entries {
            slots[i] = Some((mac.to_string(), bluetooth));
        }
        slots
    }

    #[test]
    fn hands_off_sends_settings_but_no_lights_or_triggers() {
        let cfg = Config { volume: 50, ..Config::default() };
        let full = Output { audio: audio_settings(&cfg, false), motor_power: 3, trigger_power: 2, ..Default::default() };
        let kept = settings_only(&full.common());
        assert_eq!((kept[0], kept[1], kept[38]), (0xF0, 0xE0, 0));
        assert_eq!((kept[5], kept[36]), (full.audio.unwrap().speaker_volume, 0x23));
        let louder = Config { volume: 60, ..cfg };
        let louder = Output { audio: audio_settings(&louder, false), ..full };
        assert_ne!(settings_only(&louder.common()), kept, "a moved slider is sent");
        let recoloured = Output { lightbar: [1, 2, 3], ..full };
        assert_eq!(settings_only(&recoloured.common()), kept);
    }

    #[test]
    fn vibration_strength_is_applied_once() {
        assert_eq!(split_strength(0.5, true), (0, 0.5));
        assert_eq!(split_strength(1.5, false), (0, 1.5));
        for tenth in 0..10 {
            let strength = tenth as f32 / 10.0;
            let (less, rest) = split_strength(strength, false);
            assert!((rest * (1.0 - less as f32 / 8.0) - strength).abs() < 1e-5, "{strength}");
        }
    }

    #[test]
    fn controllers_get_player_numbers_in_order() {
        let none = HashMap::new();
        assert_eq!(place(&taken(&[]), &none, "a", true), Place::Take(0));
        assert_eq!(place(&taken(&[(0, "a", true)]), &none, "b", true), Place::Take(1));
        let full = taken(&[(0, "a", true), (1, "b", true), (2, "c", true), (3, "d", true)]);
        assert_eq!(place(&full, &none, "e", true), Place::Skip);
    }

    #[test]
    fn a_returning_controller_keeps_its_number() {
        let before = HashMap::from([("a".to_string(), 0), ("b".to_string(), 1)]);
        assert_eq!(place(&taken(&[]), &before, "b", true), Place::Take(1));
        // A stranger leaves the others' numbers free for them.
        assert_eq!(place(&taken(&[(0, "a", true)]), &before, "c", true), Place::Take(2));
    }

    #[test]
    fn one_controller_is_never_two_players() {
        let none = HashMap::new();
        // Pairing a plugged-in pad moves it to Bluetooth; plugging in a wireless one changes nothing.
        assert_eq!(place(&taken(&[(0, "a", false)]), &none, "a", true), Place::Replace(0));
        assert_eq!(place(&taken(&[(0, "a", true)]), &none, "a", false), Place::Skip);
    }

    #[test]
    fn the_window_shows_a_connected_player() {
        assert_eq!(shown_player(&[true, true, false, false], 1), 1);
        assert_eq!(shown_player(&[false, false, true, false], 0), 2);
        assert_eq!(shown_player(&[false; PLAYERS], 3), 0);
    }
}
