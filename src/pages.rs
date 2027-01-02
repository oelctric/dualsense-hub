//! What each page shows, and what the buttons on it do.

use std::f32::consts::TAU;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

use serde_json::{json, Value};

use crate::engine::{lock, Shared, View, APP, PLAYER_COLOURS};
use crate::gfx::{Align, Font, C, R};
use crate::config::AUTO_DOTS;
use crate::pad;
use crate::protocol as p;
use crate::system;
use crate::update;
use crate::widgets::{card, id, Action, Item, Ui, GENTLE, SNAPPY};

const SIDE: f32 = 208.0;

const PAGES: [(&str, &str, &str); 6] = [
    ("\u{E7FC}", "Controller", "Everything the PC sees, live."),
    ("\u{E9E9}", "Triggers", "Pick a feel, then squeeze the trigger."),
    ("\u{EA80}", "Lights", "Light bar, player dots and the mute light."),
    ("\u{E767}", "Sound", "Speaker, microphone and vibration."),
    ("\u{E962}", "Motion", "Use the touchpad and motion sensor as a mouse."),
    ("\u{E7F4}", "Games", "How games see the controller."),
];

const EFFECT_NAMES: [&str; 8] =
    ["Normal", "Stiff wall", "Gets stiffer", "Gun click", "Buzz", "Bow string", "Galloping", "Machine"];

const SWATCHES: [[u8; 3]; 10] = [
    [0, 40, 160], [0, 140, 255], [0, 220, 180], [40, 220, 60], [255, 200, 0],
    [255, 100, 0], [255, 30, 30], [255, 40, 140], [150, 40, 255], [255, 255, 255],
];

fn param_name(p: &str) -> &'static str {
    match p {
        "position" => "Starts at",
        "start" => "Start",
        "end" => "End",
        "start_strength" => "Start force",
        "end_strength" => "End force",
        "frequency" => "Speed",
        "snap" => "Snap",
        "first_foot" => "First step",
        "second_foot" => "Second step",
        "amp_a" => "Force A",
        "amp_b" => "Force B",
        "period" => "Rhythm",
        _ => "Strength",
    }
}

fn presets() -> [(&'static str, Value); 5] {
    let t = |effect: &str, params: Value| json!({"effect": effect, "params": params});
    let pair = |l2: Value, r2: Value| json!({"l2": l2, "r2": r2});
    [
        ("Normal", pair(t("off", json!({})), t("off", json!({})))),
        ("Shooter", pair(
            t("feedback", json!({"position": 2, "strength": 3})),
            t("weapon", json!({"start": 2, "end": 5, "strength": 8})),
        )),
        ("Racing", pair(
            t("slope", json!({"start": 1, "end": 8, "start_strength": 2, "end_strength": 8})),
            t("feedback", json!({"position": 0, "strength": 3})),
        )),
        ("Archer", pair(
            t("feedback", json!({"position": 3, "strength": 4})),
            t("bow", json!({"start": 1, "end": 7, "strength": 7, "snap": 7})),
        )),
        ("Machine gun", pair(
            t("feedback", json!({"position": 2, "strength": 4})),
            t("vibration", json!({"position": 4, "amplitude": 8, "frequency": 14})),
        )),
    ]
}

fn to_hsv([r, g, b]: [u8; 3]) -> [f32; 3] {
    let [r, g, b] = [r, g, b].map(|v| v as f32 / 255.0);
    let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
    let d = hi - lo;
    let h = if d == 0.0 {
        0.0
    } else if hi == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if hi == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    [h * 60.0, if hi == 0.0 { 0.0 } else { d / hi }, hi]
}

fn to_rgb([h, s, v]: [f32; 3]) -> [u8; 3] {
    [5.0, 3.0, 1.0].map(|n| {
        let k = (n + h / 60.0) % 6.0;
        ((v - v * s * k.min(4.0 - k).clamp(0.0, 1.0)) * 255.0).round() as u8
    })
}

pub struct App {
    pub ui: Ui,
    pub shared: Arc<Shared>,
    pub view: View,
    pub page: usize,
    scroll: [f32; 6],
    content: f32,
    /// Keeps hue and saturation while the colour passes through black or grey.
    hsv: Option<([u8; 3], [f32; 3])>,
    /// Settings changed but not yet written to disk.
    pub unsaved: bool,
}

impl App {
    pub fn new(ui: Ui, shared: Arc<Shared>) -> App {
        let view = shared.view();
        App { ui, shared, view, page: 0, scroll: [0.0; 6], content: 0.0, hsv: None, unsaved: false }
    }

    /// Has anything besides the live input changed since the last frame?
    pub fn stale(&self) -> bool {
        self.shared.view().summary() != self.view.summary()
    }

    pub fn open_page(&mut self, page: usize) {
        if page < PAGES.len() && page != self.page {
            self.page = page;
            self.scroll[page] = 0.0;
            self.ui.kick(id("page"), 0.0);
            self.ui.kick(id("scroll"), 0.0);
        }
    }

    /// Replay the entrance animation, e.g. when the window is shown.
    pub fn intro(&mut self) {
        self.ui.kick(id("page"), 0.0);
    }

    pub fn draw(&mut self, width: f32, height: f32) {
        self.view = self.shared.view();
        let mut out = Vec::new();
        let th = self.ui.theme;

        self.ui.area = R::new(0.0, 0.0, SIDE, height);
        self.sidebar(height, &mut out);

        let area = R::new(SIDE, 0.0, width - SIDE, height);
        self.ui.area = area;
        let max = (self.content - area.h).max(0.0);
        // Only the page scrolls, so the wheel always belongs to it.
        self.scroll[self.page] -= self.ui.input.wheel * 90.0;
        self.scroll[self.page] = self.scroll[self.page].clamp(0.0, max);
        let scroll = self.ui.spring(id("scroll"), self.scroll[self.page], (300.0, 34.0));
        let shown = self.ui.spring(id("page"), 1.0, GENTLE).clamp(0.0, 1.0);

        let w = (area.w - 48.0).min(760.0);
        let x = SIDE + (area.w - w) / 2.0;
        let top = 22.0 - scroll + (1.0 - shown) * 22.0;
        self.ui.g.clip(area);
        self.ui.g.alpha = shown;
        let (_, title, subtitle) = PAGES[self.page];
        self.ui.g.text(title, R::new(x + 4.0, top, w, 40.0), Font::Title, th.text, Align::Left);
        self.ui.g.text(subtitle, R::new(x + 6.0, top + 40.0, w, 20.0), Font::Body, th.soft, Align::Left);
        let mut y = top + 76.0;
        y += self.errors(x, y, w);
        y += match self.page {
            0 => self.controller_page(x, y, w, &mut out),
            1 => self.triggers_page(x, y, w, &mut out),
            2 => self.lights_page(x, y, w, &mut out),
            3 => self.sound_page(x, y, w, &mut out),
            4 => self.motion_page(x, y, w, &mut out),
            _ => self.games_page(x, y, w, &mut out),
        };
        self.content = y + scroll - (1.0 - shown) * 22.0 + 8.0;
        self.ui.g.alpha = 1.0;
        self.ui.g.unclip();

        // A thin scroll position marker.
        if max > 0.0 {
            let len = (area.h * area.h / self.content).max(40.0);
            let at = (scroll / max).clamp(0.0, 1.0) * (area.h - len - 8.0);
            self.ui.g.fill(R::new(width - 8.0, 4.0 + at, 4.0, len), 2.0, th.soft.a(0.45));
        }

        for action in out {
            self.apply(action);
        }
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Set(change) => {
                self.shared.update_config(&change);
                self.unsaved = true;
            }
            Action::Colour(hsv) => {
                let rgb = to_rgb(hsv);
                self.hsv = Some((rgb, hsv));
                self.apply(Action::Set(json!({"lightbar": rgb, "lightbar_mode": "solid"})));
            }
            Action::Test(name) => {
                self.shared.start_test(name, self.view.player);
            }
            Action::Autostart(on) => {
                // Runs a Windows tool, so keep it off the drawing thread.
                let shared = self.shared.clone();
                thread::spawn(move || {
                    let result = system::set_autostart(on);
                    let now = system::autostart_enabled();
                    let mut live = lock(&shared.live);
                    live.autostart = now;
                    match result {
                        Ok(()) => live.errors.remove(&(APP, "autostart")),
                        Err(e) => live.errors.insert((APP, "autostart"), e),
                    };
                });
            }
            Action::ClearMods => self.shared.clear_mods(),
            Action::CheckUpdate => self.shared.check_for_update(),
            Action::InstallUpdate => self.shared.install_update(),
            Action::Open(url) => crate::setup::open(url),
            Action::Setup(_) => {}
            Action::Page(page) => self.open_page(page),
            Action::Player(player) => self.shared.select(player),
            Action::Quit => self.shared.running.store(false, Ordering::Relaxed),
        }
    }

    // ---------------------------------------------------------- sidebar ----

    fn sidebar(&mut self, height: f32, out: &mut Vec<Action>) {
        let th = self.ui.theme;
        let v = &self.view;
        self.ui.g.fill(R::new(SIDE - 1.0, 0.0, 1.0, height), 0.0, th.line);
        self.ui.g.text("DualSense Hub", R::new(20.0, 14.0, SIDE, 24.0), Font::Head, th.text, Align::Left);

        let box_ = R::new(12.0, 48.0, SIDE - 24.0, 88.0);
        self.ui.g.fill(box_, 12.0, th.card);
        let on = v.state.is_some();
        let several = v.players.len() > 1;
        self.ui.g.disc(28.0, 68.0, 4.5, if on { th.green } else { th.soft });
        let status = match (on, several) {
            (false, _) => "No controller".to_string(),
            (true, false) => "Connected".to_string(),
            (true, true) => format!("Player {} of {}", v.player + 1, v.players.len()),
        };
        self.ui.g.text(&status, R::new(40.0, 59.0, 140.0, 20.0), Font::Strong, th.text, Align::Left);
        let detail = match &v.state {
            Some(s) => format!("{} · {}%", v.link, s.battery),
            None => "Plug in or pair it".into(),
        };
        self.ui.g.text(&detail, R::new(24.0, 79.0, 160.0, 20.0), Font::Small, th.soft, Align::Left);
        if let Some(s) = &v.state {
            let (words, ink) = match s.charge {
                "charging" => ("⚡ Charging", th.green),
                "full" => ("⚡ Fully charged", th.green),
                "discharging" => ("Not charging", th.soft),
                "charging error" => ("Charging problem", th.red),
                "unknown" => ("Charging: unknown", th.soft),
                _ => ("Charging paused (heat or power)", th.red),
            };
            self.ui.g.text(words, R::new(24.0, 97.0, 170.0, 20.0), Font::Small, ink, Align::Left);
        }
        let level = v.state.map_or(0.0, |s| s.battery as f32 / 100.0);
        let level = self.ui.spring(id("battery"), level, GENTLE);
        let bar = R::new(24.0, 121.0, SIDE - 48.0, 5.0);
        self.ui.g.fill(bar, 2.5, th.fill);
        self.ui.g.fill(R::new(bar.x, bar.y, bar.w * level, bar.h), 2.5, if level > 0.2 { th.green } else { th.red });

        // With several controllers, a row to choose which one the pages show.
        let mut top = 152.0;
        if several {
            let (players, selected) = (v.players.clone(), v.player);
            let cell = (SIDE - 24.0) / players.len() as f32;
            let strip = R::new(12.0, 144.0, SIDE - 24.0, 32.0);
            self.ui.g.fill(strip, 9.0, th.fill);
            let here = players.iter().position(|p| p.0 == selected).unwrap_or(0);
            let slide = self.ui.spring(id("player"), here as f32, SNAPPY);
            self.ui.g.fill(R::new(strip.x + slide * cell + 2.0, strip.y + 2.0, cell - 4.0, strip.h - 4.0), 7.0, th.card);
            for (i, (player, _)) in players.iter().enumerate() {
                let spot = R::new(strip.x + i as f32 * cell, strip.y, cell, strip.h);
                let (clicked, _, _) = self.ui.press(id(("player", *player)), spot);
                self.ui.g.disc(spot.x + spot.w / 2.0 - 11.0, spot.y + spot.h / 2.0, 4.0, C::rgb(PLAYER_COLOURS[*player]));
                let name = format!("P{}", player + 1);
                self.ui.g.label(&name, R::new(spot.x + spot.w / 2.0 - 3.0, spot.y, 30.0, spot.h), Font::Small, th.text, Align::Left);
                if clicked {
                    out.push(Action::Player(*player));
                }
            }
            top = 188.0;
        }
        let at = self.ui.spring(id("nav"), self.page as f32, SNAPPY);
        self.ui.g.fill(R::new(12.0, top + at * 40.0, SIDE - 24.0, 36.0), 9.0, th.accent);
        for (i, (icon, name, _)) in PAGES.iter().enumerate() {
            let row = R::new(12.0, top + i as f32 * 40.0, SIDE - 24.0, 36.0);
            let (clicked, over, _) = self.ui.press(id(("nav", i)), row);
            let glow = self.ui.spring(id(("nav", i, "over")), (over && i != self.page) as u8 as f32, SNAPPY);
            self.ui.g.fill(row, 9.0, th.text.a(0.06 * glow));
            // White on the highlight, fading as it slides away.
            let lit = (1.0 - (at - i as f32).abs()).clamp(0.0, 1.0);
            let ink = th.text.mix(C::hex(0xFFFFFF), lit);
            self.ui.g.label(icon, R::new(row.x + 8.0, row.y, 24.0, row.h), Font::Icon, th.accent.mix(C::hex(0xFFFFFF), lit), Align::Center);
            self.ui.g.label(name, R::new(row.x + 40.0, row.y, 130.0, row.h), Font::Body, ink, Align::Left);
            if clicked {
                out.push(Action::Page(i));
            }
        }

        if self.ui.button(id("quit"), R::new(16.0, height - 48.0, SIDE - 32.0, 32.0), "Quit", false, true) {
            out.push(Action::Quit);
        }
        // A waiting update takes the note's place, so it is seen on every page.
        let waiting = match &self.view.update {
            update::State::Available(r) => Some((format!("Update to {}", r.version), true)),
            update::State::Downloading(_) => Some(("Downloading…".to_string(), false)),
            _ => None,
        };
        if let Some((text, ready)) = waiting {
            if self.ui.button(id("update"), R::new(16.0, height - 88.0, SIDE - 32.0, 32.0), &text, true, ready) {
                out.push(Action::InstallUpdate);
            }
        } else if height > 500.0 {
            let note = "Closing the window keeps it running by the clock.";
            self.ui.g.text(note, R::new(20.0, height - 92.0, SIDE - 36.0, 40.0), Font::Small, th.soft, Align::Left);
        }
    }

    /// Says why nothing on a page does anything while a game has the controller.
    fn hands_off_note(&mut self, x: f32, y: f32, w: f32, what: &str, rest: &str, out: &mut Vec<Action>) -> f32 {
        if !self.view.hands_off {
            return 0.0;
        }
        let who = self.view.ps5_game.as_deref().unwrap_or("the game");
        let text = format!("Hands off is on, so {who} controls the {what}. {rest}");
        card(&mut self.ui, x, y, w, "", vec![Item::Note(text)], out)
    }

    fn errors(&mut self, x: f32, y: f32, w: f32) -> f32 {
        let th = self.ui.theme;
        let mut used = 0.0;
        for text in &self.view.errors {
            let h = self.ui.g.measure(text, Font::Body, w - 36.0).1 + 24.0;
            let r = R::new(x, y + used, w, h);
            self.ui.g.fill(r, 12.0, th.red.a(0.14));
            self.ui.g.label(text, r.inset(18.0), Font::Body, th.red, Align::Left);
            used += h + 10.0;
        }
        used
    }

    // ------------------------------------------------------------ pages ----

    fn controller_page(&mut self, x: f32, y: f32, w: f32, out: &mut Vec<Action>) -> f32 {
        let v = &self.view;
        let (state, colour, leds) = (v.state, self.light_colour(), v.dots);
        let pad_h = ((w - 36.0) * 808.0 / 1360.0).min(440.0) + 16.0;
        let numbers = match &state {
            Some(s) => format!(
                "L2 {}   R2 {}      Sticks {}, {}  ·  {}, {}\nTurning {:.0} / {:.0} / {:.0} °/s      Tilt {:.2} / {:.2} / {:.2} g",
                s.l2, s.r2, s.lx, s.ly, s.rx, s.ry, s.gyro[0], s.gyro[1], s.gyro[2], s.accel[0], s.accel[1], s.accel[2]
            ),
            None => "Connect a controller to see it move.".into(),
        };
        let hero = vec![
            Item::Custom(pad_h, Box::new(move |ui, r, _| pad::draw(ui, r.inset(8.0), state, colour, leds))),
            Item::Custom(50.0, Box::new(move |ui, r, _| {
                let soft = ui.theme.soft;
                ui.g.label(&numbers, r, Font::Small, soft, Align::Center);
            })),
        ];
        card(&mut self.ui, x, y, w, "", hero, out)
    }

    fn light_colour(&self) -> Option<C> {
        let v = &self.view;
        if v.cfg.lightbar_mode == "off" {
            return None;
        }
        Some(C::rgb(v.lightbar))
    }

    fn triggers_page(&mut self, x: f32, y: f32, w: f32, out: &mut Vec<Action>) -> f32 {
        let quick: Vec<(&'static str, &str, bool, Action)> =
            presets().into_iter().map(|(name, change)| (name, name, true, Action::Set(change))).collect();
        let mut used = self.hands_off_note(x, y, w, "triggers", "Only Force works until it's off.", out);
        used += card(&mut self.ui, x, y + used, w, "Quick set", vec![Item::Buttons(quick)], out);

        let two = w >= 600.0;
        let each = if two { (w - 16.0) / 2.0 } else { w };
        let mut tallest: f32 = 0.0;
        for (n, (side, title)) in [("l2", "L2  ·  left trigger"), ("r2", "R2  ·  right trigger")].into_iter().enumerate() {
            let cfg = if n == 0 { self.view.cfg.l2.clone() } else { self.view.cfg.r2.clone() };
            let pull = self.view.state.map_or(0.0, |s| if n == 0 { s.l2 } else { s.r2 } as f32 / 255.0);
            let effect = p::effect(&cfg.effect).unwrap_or(&p::EFFECTS[0]);
            let value = |name: &str| {
                let fallback = effect.params.iter().find(|p| p.0 == name).map_or(0, |p| p.3);
                cfg.params.get(name).and_then(Value::as_i64).map_or(fallback, |v| v as i32)
            };
            let values: Vec<(&'static str, i32)> = effect.params.iter().map(|p| (p.0, value(p.0))).collect();

            let graph_values = values.clone();
            let name = effect.name;
            let current = p::EFFECTS.iter().position(|e| e.name == name).unwrap_or(0);
            let mut rows = vec![
                Item::Custom(100.0, Box::new(move |ui, r, _| curve(ui, r, side, name, &graph_values, pull))),
                Item::Custom(4.0 * 34.0 + 12.0, Box::new(move |ui, r, out| {
                    let th = ui.theme;
                    let cell = r.w / 2.0;
                    let spot = |i: usize| R::new(r.x + (i % 2) as f32 * cell + 2.0, r.y + 8.0 + (i / 2) as f32 * 34.0, cell - 4.0, 30.0);
                    for i in 0..8 {
                        ui.g.fill(spot(i), 8.0, th.fill);
                    }
                    let column = ui.spring(id((side, "tile-x")), (current % 2) as f32, SNAPPY);
                    let row = ui.spring(id((side, "tile-y")), (current / 2) as f32, SNAPPY);
                    let mark = R::new(r.x + column * cell + 2.0, r.y + 8.0 + row * 34.0, cell - 4.0, 30.0);
                    ui.g.fill(mark, 8.0, th.accent);
                    for (i, label) in EFFECT_NAMES.iter().enumerate() {
                        let (clicked, over, _) = ui.press(id((side, "tile", i)), spot(i));
                        if over && i != current {
                            ui.g.fill(spot(i), 8.0, th.text.a(0.06));
                        }
                        let ink = if i == current { C::hex(0xFFFFFF) } else { th.text };
                        ui.g.label(label, spot(i), Font::Small, ink, Align::Center);
                        if clicked {
                            out.push(Action::Set(json!({ side: {"effect": p::EFFECTS[i].name, "params": {}} })));
                        }
                    }
                })),
            ];
            for &(param, lo, hi, _) in effect.params {
                let values = values.clone();
                let now = value(param);
                rows.push(Item::Slider {
                    key: (side, param),
                    label: param_name(param),
                    value: now as f32,
                    range: (lo as f32, hi as f32, 1.0),
                    shown: now.to_string(),
                    track: None,
                    make: Box::new(move |v| {
                        let mut params: serde_json::Map<String, Value> =
                            values.iter().map(|&(k, v)| (k.to_string(), json!(v))).collect();
                        params.insert(param.to_string(), json!(v as i64));
                        Action::Set(json!({ side: {"effect": name, "params": params} }))
                    }),
                });
            }
            let left = if two { x + n as f32 * (each + 16.0) } else { x };
            let top = y + used + if two { 0.0 } else { tallest };
            let h = card(&mut self.ui, left, top, each, title, rows, out);
            tallest = if two { tallest.max(h) } else { tallest + h };
        }
        used += tallest;

        let force = vec![Item::Choice {
            key: "trigger_power",
            label: "Force",
            options: vec![("Full", json!(0)), ("Medium", json!(2)), ("Light", json!(4))],
            current: json!(self.view.cfg.trigger_power),
        }];
        used + card(&mut self.ui, x, y + used, w, "", force, out)
    }

    fn lights_page(&mut self, x: f32, y: f32, w: f32, out: &mut Vec<Action>) -> f32 {
        let cfg = self.view.cfg.clone();
        let (state, colour, dots) = (self.view.state, self.light_colour(), self.view.dots);
        if cfg.lightbar_mode == "rainbow" {
            self.ui.animating = true;
        }
        let preview = vec![Item::Custom(230.0, Box::new(move |ui, r, _| pad::draw(ui, r.inset(10.0), state, colour, dots)))];
        let mut used = self.hands_off_note(x, y, w, "lights", "Changes here show once it's off.", out);
        used += card(&mut self.ui, x, y + used, w, "", preview, out);

        let hsv = match self.hsv {
            Some((rgb, hsv)) if rgb == cfg.lightbar => hsv,
            _ => to_hsv(cfg.lightbar),
        };
        let chosen = cfg.lightbar;
        let solid = cfg.lightbar_mode == "solid";
        let mut rows = vec![
            Item::Choice {
                key: "lightbar_mode",
                label: "Shows",
                options: vec![("Player", json!("player")), ("One color", json!("solid")), ("Battery", json!("battery")), ("Rainbow", json!("rainbow")), ("Off", json!("off"))],
                current: json!(cfg.lightbar_mode),
            },
            Item::Custom(52.0, Box::new(move |ui, r, out| {
                let cell = r.w / SWATCHES.len() as f32;
                for (i, rgb) in SWATCHES.iter().enumerate() {
                    let (cx, cy) = (r.x + (i as f32 + 0.5) * cell, r.y + r.h / 2.0);
                    let (clicked, over, _) = ui.press(id(("swatch", i)), R::new(cx - 17.0, cy - 17.0, 34.0, 34.0));
                    let grow = ui.spring(id(("swatch", i, "over")), over as u8 as f32, SNAPPY);
                    let picked = ui.spring(id(("swatch", i, "picked")), (solid && *rgb == chosen) as u8 as f32, SNAPPY);
                    ui.g.disc(cx, cy, 12.0 + grow * 1.5, C::rgb(*rgb));
                    ui.g.ring(cx, cy, 12.0 + grow * 1.5, ui.theme.text.a(0.15), 1.0);
                    if picked > 0.01 {
                        ui.g.ring(cx, cy, 13.0 + 4.0 * picked, C::rgb(*rgb).a(picked), 2.0);
                    }
                    if clicked {
                        out.push(Action::Set(json!({"lightbar": rgb, "lightbar_mode": "solid"})));
                    }
                }
            })),
        ];
        let rainbow: Vec<C> = (0..=6).map(|i| C::rgb(to_rgb([(i % 6) as f32 * 60.0, 1.0, 1.0]))).collect();
        let sliders = [
            ("Hue", 0, 359.0, 1.0, rainbow),
            ("Saturation", 1, 1.0, 0.01, vec![C::hex(0xFFFFFF), C::rgb(to_rgb([hsv[0], 1.0, 1.0]))]),
            ("Brightness", 2, 1.0, 0.01, vec![C::hex(0x000000), C::rgb(to_rgb([hsv[0], hsv[1], 1.0]))]),
        ];
        for (label, part, max, step, track) in sliders {
            let shown = if part == 0 { format!("{:.0}°", hsv[0]) } else { format!("{:.0}%", hsv[part] * 100.0) };
            rows.push(Item::Slider {
                key: ("colour", label),
                label,
                value: hsv[part],
                range: (0.0, max, step),
                shown,
                track: Some(track),
                make: Box::new(move |v| {
                    let mut next = hsv;
                    next[part] = v as f32;
                    Action::Colour(next)
                }),
            });
        }
        used += card(&mut self.ui, x, y + used, w, "Light bar", rows, out);

        let dots = vec![
            Item::Choice {
                key: "player_leds",
                label: "Player dots",
                options: [("Player", AUTO_DOTS), ("0", 0), ("1", 1), ("2", 2), ("3", 3), ("4", 4), ("5", 5)]
                    .into_iter()
                    .map(|(name, value)| (name, json!(value)))
                    .collect(),
                current: json!(cfg.player_leds),
            },
            Item::Choice {
                key: "led_brightness",
                label: "Dot brightness",
                options: vec![("Bright", json!(0)), ("Medium", json!(1)), ("Dim", json!(2))],
                current: json!(cfg.led_brightness),
            },
            switch("mute_button", "Mute button turns the controller mic off and on", "", cfg.mute_button),
            Item::Buttons(vec![
                ("lights", "Test light bar", self.can_test(), Action::Test("lights")),
                ("fade", "Play fade animation", self.can_test(), Action::Test("fade")),
            ]),
        ];
        used + card(&mut self.ui, x, y + used, w, "Dots and mute", dots, out)
    }

    fn can_test(&self) -> bool {
        !self.view.busy && self.view.state.is_some() && !self.view.hands_off
    }

    fn sound_page(&mut self, x: f32, y: f32, w: f32, out: &mut Vec<Action>) -> f32 {
        let cfg = self.view.cfg.clone();
        let ok = self.can_test();
        let mut tests = vec![Item::Buttons(vec![
            ("rumble", "Test rumble", ok, Action::Test("rumble")),
            ("haptics", "Test HD haptics", ok, Action::Test("haptics")),
            ("speaker", "Test speaker", ok, Action::Test("speaker")),
            ("mic", "Record 3s, then play it back", ok, Action::Test("mic")),
        ])];
        if let Some(s) = self.view.state {
            let plugged = match (s.headphones, s.headset_mic) {
                (true, true) => "A headset with a mic is plugged in.",
                (true, false) => "Headphones are plugged in.",
                _ => "Nothing is plugged into the headphone jack.",
            };
            let mic = if self.view.muted { " The controller mic is muted." } else { "" };
            tests.push(Item::Note(format!("{plugged}{mic}")));
        }
        if self.view.haptics_ms > 0.0 {
            tests.push(Item::Note(format!("Sound haptics is running with {:.0} ms of audio buffering.", self.view.haptics_ms)));
        }
        let mut wireless = vec![switch(
            "virtual_usb",
            "Speaker and mic for every program",
            "Bluetooth only. Windows sees the controller as plugged in with a cable.",
            cfg.virtual_usb,
        )];
        if !crate::bridge::installed() {
            wireless.push(Item::Note("This needs the free USB/IP driver. Install it, then switch this on.".into()));
            wireless.push(Item::Buttons(vec![("driver", "Get the driver", true, Action::Open(crate::bridge::DRIVER_PAGE))]));
        } else if cfg.virtual_usb {
            wireless.push(Item::Note("Pick \"DualSense Wireless Controller\" as speaker or microphone in Windows or your chat app.".into()));
        }
        let top = card(&mut self.ui, x, y, w, "Wireless", wireless, out);
        let y = y + top;
        let mut used = card(&mut self.ui, x, y, w, "Try it", tests, out);

        let percent = |key: &'static str, label, value: u8| {
            slider(key, label, value as f32, (0.0, 100.0, 1.0), format!("{value}%"))
        };
        let mut sound = vec![
            Item::Choice {
                key: "audio_route",
                label: "Sound goes to",
                options: vec![("Auto", json!("auto")), ("Speaker", json!("speaker")), ("Headphones", json!("headphones")), ("Don't touch", json!("leave"))],
                current: json!(cfg.audio_route),
            },
            percent("volume", "Volume", cfg.volume),
            percent("mic_volume", "Mic volume", cfg.mic_volume),
            switch("mic_cleanup", "Mic noise and echo cancelling", "Done inside the controller.", cfg.mic_cleanup),
            switch("headphone_takeover", "Headphones replace the TV", "Plugged into the controller, they get the PC's sound. Wireless needs the switch above.", cfg.headphone_takeover),
            switch("bt_speaker", "TV and controller speaker together", "The controller plays along with your normal speakers. Bluetooth only.", cfg.bt_speaker),
        ];
        if cfg.bt_speaker {
            sound.push(Item::Choice {
                key: "bt_speaker_all",
                label: "Controller plays",
                options: vec![("Game only", json!(false)), ("Everything", json!(true))],
                current: json!(cfg.bt_speaker_all),
            });
            if !cfg.bt_speaker_all {
                sound.push(Item::Note(match &self.view.game {
                    Some(game) => format!("Game: {game}. Other programs stay on your speakers."),
                    None if self.view.maybe.is_empty() => "No game is running, so the controller is quiet.".into(),
                    None => "No game found, so the controller is quiet. If one of these is your game, click it:".into(),
                }));
                const KEYS: [&str; 4] = ["pick-0", "pick-1", "pick-2", "pick-3"];
                let maybe = KEYS.into_iter().zip(&self.view.maybe).map(|(key, (file, name))| {
                    let games: Vec<&String> = cfg.games.iter().chain([file]).collect();
                    (key, name.as_str(), true, Action::Set(json!({ "games": games })))
                });
                let maybe: Vec<_> = maybe.collect();
                if !maybe.is_empty() {
                    sound.push(Item::Buttons(maybe));
                }
                if !cfg.games.is_empty() {
                    sound.push(Item::Note(format!("Games you picked: {}.", cfg.games.join(", "))));
                    sound.push(Item::Buttons(vec![("unpick", "Forget picked games", true, Action::Set(json!({ "games": [] })))]));
                }
            }
        }
        used += card(&mut self.ui, x, y + used, w, "Sound", sound, out);

        let times = |v: f32| format!("{v:.1}×");
        let hands_off = self.view.hands_off;
        let mut shake = vec![
            slider("rumble_strength", "Game vibration", cfg.rumble_strength, (0.0, 1.5, 0.1), times(cfg.rumble_strength)),
            Item::Note(if self.view.direct && !self.view.xbox_on {
                "The vibration games send. On this connection it can be turned down, but not above 1×.".into()
            } else {
                "The vibration games send.".into()
            }),
            switch(
                "sound_haptics",
                "Feel any game or music",
                if hands_off { "Paused while Hands off is on: the game does its own vibration." } else { "Turns bass in the sound into vibration." },
                cfg.sound_haptics,
            ),
        ];
        if cfg.sound_haptics {
            shake.push(slider("haptics_gain", "Bass vibration", cfg.haptics_gain, (0.2, 6.0, 0.2), times(cfg.haptics_gain)));
        }
        shake.extend([
            switch("haptic_filter", "Soften HD haptics", "The controller's own filter.", cfg.haptic_filter),
            switch("audio_exclusive", "Lowest delay", "Untick if the sound crackles. Over USB the app keeps the controller speaker to itself.", cfg.audio_exclusive),
        ]);
        top + used + card(&mut self.ui, x, y + used, w, "Vibration", shake, out)
    }

    fn motion_page(&mut self, x: f32, y: f32, w: f32, out: &mut Vec<Action>) -> f32 {
        let cfg = self.view.cfg.clone();
        let times = |v: f32| format!("{v:.1}×");
        let touch = vec![
            switch("touch_mouse", "Touchpad moves the mouse", "Tap to click. Two fingers to scroll.", cfg.touch_mouse),
            slider("touch_sensitivity", "Pointer speed", cfg.touch_sensitivity, (0.2, 4.0, 0.1), times(cfg.touch_sensitivity)),
        ];
        let used = card(&mut self.ui, x, y, w, "Touchpad", touch, out);
        let aim = vec![
            Item::Choice {
                key: "gyro_mode",
                label: "",
                options: vec![("Off", json!("off")), ("While holding L2", json!("while_l2")), ("While touching pad", json!("while_touch")), ("Always", json!("always"))],
                current: json!(cfg.gyro_mode),
            },
            slider("gyro_sensitivity", "Motion speed", cfg.gyro_sensitivity, (0.2, 4.0, 0.1), times(cfg.gyro_sensitivity)),
        ];
        used + card(&mut self.ui, x, y + used, w, "Motion aiming", aim, out)
    }

    fn games_page(&mut self, x: f32, y: f32, w: f32, out: &mut Vec<Action>) -> f32 {
        let cfg = self.view.cfg.clone();
        let mut games = vec![
            switch("xbox", "Pretend to be an Xbox controller", "For games that only know Xbox.", cfg.xbox),
            switch("hide_real", "Hide the PlayStation controller while pretending", "So games don't see two controllers.", cfg.hide_real),
            switch("dsx_server", "Let game mods made for DSX control the triggers", "", cfg.dsx_server),
            switch("auto_release", "Hands off by itself", "While a game with its own PS5 support is running.", cfg.auto_release),
            switch("release", "Hands off now", "Leave the controller to the game, until you switch this off.", cfg.release),
        ];
        if let Some(game) = &self.view.ps5_game {
            games.push(Item::Note(format!("Hands off: {game} has its own PS5 support.")));
        }
        let mut used = card(&mut self.ui, x, y, w, "Games", games, out);

        let v = &self.view;
        let status: Vec<String> = [
            v.xbox_on.then(|| "Xbox controller is active.".to_string()),
            v.hidden.then(|| "Real controller is hidden from other programs.".to_string()),
            v.dsx_on.then(|| if v.dsx_active { "A mod is talking to the triggers now." } else { "Waiting for mods on port 6969." }.to_string()),
            (!v.mods.is_empty()).then(|| format!("A mod changed: {}.", v.mods.join(", "))),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut app = vec![Item::Switch {
            key: "autostart",
            label: "Start with Windows",
            note: "Starts quietly by the clock.",
            on: v.autostart,
            action: Action::Autostart(!v.autostart),
        }];
        if v.state.is_some() {
            app.push(Item::Note(format!("{}  ·  firmware {}", v.model, v.firmware)));
        }
        if !status.is_empty() {
            app.push(Item::Note(status.join(" ")));
        }
        app.push(Item::Buttons(vec![("mods", "Undo mod changes", true, Action::ClearMods)]));
        used += card(&mut self.ui, x, y + used, w, "App", app, out);

        let found = match &v.update {
            update::State::Unknown => "Not checked yet.".to_string(),
            update::State::Checking => "Checking…".to_string(),
            update::State::UpToDate => "You have the newest version.".to_string(),
            update::State::Available(r) => format!("Version {} is ready to install.", r.version),
            update::State::Downloading(r) => format!("Downloading version {}…", r.version),
            update::State::Failed(e) => format!("Could not update: {e}"),
        };
        let busy = matches!(v.update, update::State::Checking | update::State::Downloading(_));
        let mut buttons = vec![("check", "Check for updates", !busy, Action::CheckUpdate)];
        if matches!(v.update, update::State::Available(_)) {
            buttons.push(("install", "Update now", true, Action::InstallUpdate));
        }
        let updates = vec![
            switch("check_updates", "Check for updates by itself", "Asks GitHub a few times a day.", cfg.check_updates),
            Item::Note(format!("Version {}  ·  {found}", update::CURRENT)),
            Item::Buttons(buttons),
        ];
        used += card(&mut self.ui, x, y + used, w, "Updates", updates, out);
        used
    }
}

fn switch<'a>(key: &'static str, label: &'a str, note: &'a str, on: bool) -> Item<'a> {
    Item::Switch { key, label, note, on, action: Action::Set(json!({ key: !on })) }
}

fn slider<'a>(key: &'static str, label: &'a str, value: f32, range: (f32, f32, f32), shown: String) -> Item<'a> {
    let make = Box::new(move |v: f64| Action::Set(json!({ key: v })));
    Item::Slider { key: ("setting", key), label, value, range, shown, track: None, make }
}

// ------------------------------------------------------------- drawings ----

/// A sketch of how hard a trigger pushes back along its travel.
fn curve(ui: &mut Ui, r: R, side: &str, effect: &str, values: &[(&str, i32)], pull: f32) {
    let th = ui.theme;
    let v = |name: &str| values.iter().find(|p| p.0 == name).map_or(0, |p| p.1) as f32;
    let force = |at: f32| -> f32 {
        let inside = at >= v("start") && at <= v("end");
        match effect {
            "feedback" if at >= v("position") => v("strength") / 8.0,
            "slope" if at >= v("start") => {
                let t = ((at - v("start")) / (v("end") - v("start")).max(1.0)).clamp(0.0, 1.0);
                (v("start_strength") + t * (v("end_strength") - v("start_strength"))) / 8.0
            }
            "weapon" if inside => v("strength") / 8.0,
            "vibration" if at >= v("position") => v("amplitude") / 8.0 * (0.55 + 0.45 * (at * TAU * 1.6).sin()),
            "bow" if inside => v("strength") / 8.0 * ((at - v("start")) / (v("end") - v("start")).max(1.0)).clamp(0.0, 1.0),
            "galloping" if inside => {
                let beat = (at * 0.8).fract() * 8.0;
                let hit = |foot: f32| (beat - foot).abs() < 0.6;
                if hit(v("first_foot")) || hit(v("second_foot")) { 0.8 } else { 0.08 }
            }
            "machine" if inside => v(if (at * 1.5).fract() < 0.5 { "amp_a" } else { "amp_b" }) / 7.0,
            _ => 0.0,
        }
    };
    let plot = R::new(r.x, r.y + 12.0, r.w, r.h - 24.0);
    ui.g.fill(R::new(plot.x, plot.bottom(), plot.w, 1.0), 0.0, th.line);
    let bars = 64;
    let each = plot.w / bars as f32;
    for i in 0..bars {
        let along = (i as f32 + 0.5) / bars as f32;
        let height = ui.spring(id((side, "bar", i)), force(along * 9.0).clamp(0.0, 1.0), SNAPPY).max(0.0) * plot.h;
        let ink = if along <= pull { th.accent } else { th.accent.a(0.28) };
        ui.g.fill(R::new(plot.x + i as f32 * each + 0.5, plot.bottom() - height.max(2.0), each - 1.0, height.max(2.0)), 1.5, ink);
    }
    if effect == "off" {
        ui.g.label("No push back", plot, Font::Small, th.soft, Align::Center);
    }
    let x = plot.x + pull * plot.w;
    ui.g.line((x, plot.y - 4.0), (x, plot.bottom() + 4.0), th.text.a(0.5), 1.5);
}

