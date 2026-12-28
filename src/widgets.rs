//! Controls with spring animations: switches, segmented pickers, sliders, buttons, cards.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::gfx::{Align, Font, Gfx, Theme, C, R};
use crate::pad::{Art, Drawn};

/// What the user asked for during a frame.
pub enum Action {
    Set(Value),
    Test(&'static str),
    Colour([f32; 3]), // hue, saturation, brightness
    Autostart(bool),
    ClearMods,
    CheckUpdate,
    InstallUpdate,
    /// Show a web page.
    Open(&'static str),
    /// A button in the installer.
    Setup(&'static str),
    Page(usize),
    Player(usize),
    Quit,
}

#[derive(Default)]
pub struct Input {
    pub mouse: (f32, f32),
    pub down: bool,
    pub pressed: bool,
    pub released: bool,
    pub wheel: f32,
}

struct Spring {
    value: f32,
    speed: f32,
    seen: u64,
}

pub fn id(parts: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

pub struct Ui {
    pub g: Gfx,
    pub theme: Theme,
    pub input: Input,
    /// Only the mouse inside this area can touch controls.
    pub area: R,
    pub animating: bool,
    pub dt: f32,
    pub frame: u64,
    pub active: Option<u64>,
    springs: HashMap<u64, Spring>,
    /// The controller picture, and the copies of it made for the screen.
    pub art: Option<Arc<Art>>,
    pub drawn: Drawn,
}

pub const SNAPPY: (f32, f32) = (480.0, 36.0);
pub const GENTLE: (f32, f32) = (230.0, 28.0);

impl Ui {
    pub fn new(g: Gfx) -> Ui {
        Ui {
            g,
            theme: Theme::at(0.0),
            input: Input::default(),
            area: R::default(),
            animating: false,
            dt: 0.0,
            frame: 0,
            active: None,
            springs: HashMap::new(),
            art: None,
            drawn: Drawn::default(),
        }
    }

    /// A value that follows `target` like a spring. New ids start on the target.
    pub fn spring(&mut self, id: u64, target: f32, (stiffness, damping): (f32, f32)) -> f32 {
        let s = self.springs.entry(id).or_insert(Spring { value: target, speed: 0.0, seen: 0 });
        // Something not drawn last frame (another page) jumps straight there.
        if s.seen + 1 < self.frame {
            (s.value, s.speed) = (target, 0.0);
        }
        if s.seen != self.frame {
            let mut left = self.dt;
            while left > 0.0 {
                let step = left.min(0.004);
                s.speed += (stiffness * (target - s.value) - damping * s.speed) * step;
                s.value += s.speed * step;
                left -= step;
            }
            s.seen = self.frame;
        }
        if (target - s.value).abs() < 0.001 && s.speed.abs() < 0.02 {
            (s.value, s.speed) = (target, 0.0);
        } else {
            self.animating = true;
        }
        s.value
    }

    /// Set a value outright without asking for more frames.
    pub fn hold(&mut self, id: u64, value: f32) {
        self.springs.insert(id, Spring { value, speed: 0.0, seen: self.frame });
    }

    /// Restart an animation from `value`.
    pub fn kick(&mut self, id: u64, value: f32) {
        self.springs.insert(id, Spring { value, speed: 0.0, seen: self.frame });
        self.animating = true;
    }

    pub fn hover(&self, r: R) -> bool {
        r.contains(self.input.mouse) && self.area.contains(self.input.mouse)
    }

    /// (clicked, hovered, held) for a clickable rectangle.
    pub fn press(&mut self, id: u64, r: R) -> (bool, bool, bool) {
        let over = self.hover(r);
        if over && self.input.pressed {
            self.active = Some(id);
        }
        let mine = self.active == Some(id);
        (mine && over && self.input.released, over, mine && over && self.input.down)
    }

    pub fn switch(&mut self, key: u64, x: f32, y: f32, on: bool) -> bool {
        let r = R::new(x, y, 46.0, 28.0);
        let (clicked, _, held) = self.press(key, r);
        let t = self.spring(key, on as u8 as f32, SNAPPY);
        let stretch = self.spring(id((key, "stretch")), held as u8 as f32, SNAPPY) * 5.0;
        let th = self.theme;
        let off = C::hex(0xD9D9DE).mix(C::hex(0x39393D), th.dark);
        self.g.fill(r, 14.0, off.mix(th.green, t));
        let knob = R::new(x + 2.0 + t.clamp(-0.06, 1.06) * (18.0 - stretch), y + 2.0, 24.0 + stretch, 24.0);
        self.g.shadow(knob, 12.0, 0.025);
        self.g.fill(knob, 12.0, C::hex(0xFFFFFF));
        clicked
    }

    /// A segmented picker with a sliding highlight. Returns a newly picked index.
    pub fn segmented(&mut self, key: u64, r: R, options: &[&str], selected: Option<usize>) -> Option<usize> {
        let th = self.theme;
        self.g.fill(r, 9.0, th.fill);
        let each = (r.w - 4.0) / options.len() as f32;
        if let Some(i) = selected {
            let at = self.spring(key, i as f32, SNAPPY);
            let pill = R::new(r.x + 2.0 + at * each, r.y + 2.0, each, r.h - 4.0);
            self.g.shadow(pill, 7.0, 0.018);
            self.g.fill(pill, 7.0, th.thumb);
        }
        let mut picked = None;
        for (i, name) in options.iter().enumerate() {
            let cell = R::new(r.x + 2.0 + i as f32 * each, r.y + 2.0, each, r.h - 4.0);
            let (clicked, over, _) = self.press(id((key, i)), cell);
            let glow = self.spring(id((key, i, "over")), (over && selected != Some(i)) as u8 as f32, SNAPPY);
            if glow > 0.0 {
                self.g.fill(cell, 7.0, th.text.a(0.05 * glow));
            }
            let font = if selected == Some(i) { Font::Strong } else { Font::Small };
            self.g.label(name, cell, font, th.text, Align::Center);
            if clicked && selected != Some(i) {
                picked = Some(i);
            }
        }
        picked
    }

    /// Returns a new value while being dragged.
    #[allow(clippy::too_many_arguments)]
    pub fn slider(&mut self, key: u64, r: R, value: f32, min: f32, max: f32, step: f32, track: Option<&[C]>) -> Option<f32> {
        let (_, over, _) = self.press(key, r);
        let dragging = self.active == Some(key) && self.input.down;
        let th = self.theme;
        let span = r.w - 22.0;
        let fraction = ((value - min) / (max - min)).clamp(0.0, 1.0);
        // While dragging the knob sits under the finger; otherwise it glides.
        let shown = if dragging {
            self.kick(key, fraction);
            fraction
        } else {
            self.spring(key, fraction, SNAPPY)
        };
        let grow = self.spring(id((key, "grow")), if dragging { 1.0 } else if over { 0.5 } else { 0.0 }, SNAPPY);
        let bar = R::new(r.x, r.y + r.h / 2.0 - 3.0, r.w, 6.0);
        let x = r.x + 11.0 + shown * span;
        match track {
            Some(colours) => self.g.gradient(R::new(bar.x, bar.y - 2.0, bar.w, 10.0), 5.0, colours),
            None => {
                self.g.fill(bar, 3.0, th.fill);
                self.g.fill(R::new(bar.x, bar.y, x - bar.x, 6.0), 3.0, th.accent);
            }
        }
        let radius = 10.0 + 2.0 * grow;
        let cy = r.y + r.h / 2.0;
        self.g.shadow(R::new(x - radius, cy - radius, radius * 2.0, radius * 2.0), radius, 0.03);
        self.g.disc(x, cy, radius, C::hex(0xFFFFFF));
        if !dragging {
            return None;
        }
        let raw = min + ((self.input.mouse.0 - r.x - 11.0) / span).clamp(0.0, 1.0) * (max - min);
        let snapped = ((raw / step).round() * step).clamp(min, max);
        ((snapped - value).abs() > step / 2.0).then_some(snapped)
    }

    pub fn button(&mut self, key: u64, r: R, text: &str, filled: bool, enabled: bool) -> bool {
        let (clicked, over, held) = self.press(key, r);
        let th = self.theme;
        let lift = self.spring(id((key, "over")), (over && enabled) as u8 as f32, SNAPPY);
        let squash = self.spring(id((key, "held")), (held && enabled) as u8 as f32, SNAPPY);
        let shape = r.inset(squash * 1.5);
        let (base, ink) = if filled { (th.accent, C::hex(0xFFFFFF)) } else { (th.fill, th.accent) };
        let fade = if enabled { 1.0 } else { 0.4 };
        self.g.fill(shape, 9.0, base.a(fade));
        self.g.fill(shape, 9.0, th.text.a(0.06 * lift + 0.06 * squash));
        self.g.label(text, shape, Font::Strong, ink.a(fade), Align::Center);
        clicked && enabled
    }

    pub fn button_width(&mut self, text: &str) -> f32 {
        self.g.measure(text, Font::Strong, 400.0).0 + 30.0
    }
}

pub type Draw<'a> = Box<dyn FnOnce(&mut Ui, R, &mut Vec<Action>) + 'a>;

/// One row inside a card.
pub enum Item<'a> {
    Note(String),
    Switch { key: &'static str, label: &'a str, note: &'a str, on: bool, action: Action },
    Slider {
        key: (&'static str, &'static str),
        label: &'a str,
        value: f32,
        range: (f32, f32, f32), // min, max, step
        shown: String,
        track: Option<Vec<C>>,
        make: Box<dyn Fn(f64) -> Action + 'a>,
    },
    Choice { key: &'static str, label: &'a str, options: Vec<(&'a str, Value)>, current: Value },
    Buttons(Vec<(&'static str, &'a str, bool, Action)>),
    Custom(f32, Draw<'a>),
}

const PAD: f32 = 18.0;

impl Item<'_> {
    /// Height inside a card `w` wide.
    fn height(&self, ui: &mut Ui, w: f32) -> f32 {
        let inner = w - 2.0 * PAD;
        match self {
            Item::Note(text) => ui.g.measure(text, Font::Small, inner).1 + 16.0,
            Item::Switch { note, .. } if !note.is_empty() => ui.g.measure(note, Font::Small, inner - 64.0).1 + 40.0,
            Item::Switch { label, .. } => (ui.g.measure(label, Font::Body, inner - 64.0).1 + 24.0).max(46.0),
            Item::Slider { .. } => 46.0,
            Item::Choice { label, options, .. } => {
                if label.is_empty() || stacked(inner, options.len()) {
                    if label.is_empty() { 48.0 } else { 70.0 }
                } else {
                    48.0
                }
            }
            Item::Buttons(list) => {
                let mut rows = 1.0;
                let mut x = 0.0;
                for (_, text, _, _) in list {
                    let bw = ui.button_width(text);
                    if x + bw > inner && x > 0.0 {
                        rows += 1.0;
                        x = 0.0;
                    }
                    x += bw + 8.0;
                }
                rows * 40.0 + 10.0
            }
            Item::Custom(h, _) => *h,
        }
    }

    fn draw(self, ui: &mut Ui, r: R, out: &mut Vec<Action>) {
        let th = ui.theme;
        let inner = R::new(r.x + PAD, r.y, r.w - 2.0 * PAD, r.h);
        match self {
            Item::Note(text) => ui.g.text(&text, R::new(inner.x, r.y + 8.0, inner.w, r.h), Font::Small, th.soft, Align::Left),
            Item::Switch { key, label, note, on, action } => {
                let w = inner.w - 64.0;
                if note.is_empty() {
                    ui.g.label(label, R::new(inner.x, r.y, w, r.h), Font::Body, th.text, Align::Left);
                } else {
                    ui.g.text(label, R::new(inner.x, r.y + 11.0, w, 20.0), Font::Body, th.text, Align::Left);
                    ui.g.text(note, R::new(inner.x, r.y + 31.0, w, r.h), Font::Small, th.soft, Align::Left);
                }
                if ui.switch(id(key), inner.right() - 46.0, r.y + (r.h - 28.0) / 2.0, on) {
                    out.push(action);
                }
            }
            Item::Slider { key, label, value, range: (min, max, step), shown, track, make } => {
                let left = (inner.w * 0.34).min(170.0);
                ui.g.label(label, R::new(inner.x, r.y, left, r.h), Font::Body, th.text, Align::Left);
                let bar = R::new(inner.x + left, r.y + 8.0, inner.w - left - 52.0, r.h - 16.0);
                if let Some(v) = ui.slider(id(key), bar, value, min, max, step, track.as_deref()) {
                    // Keep short decimals in the settings file.
                    out.push(make((v as f64 * 100.0).round() / 100.0));
                }
                ui.g.label(&shown, R::new(inner.right() - 46.0, r.y, 46.0, r.h), Font::Small, th.soft, Align::Right);
            }
            Item::Choice { key, label, options, current } => {
                let names: Vec<&str> = options.iter().map(|o| o.0).collect();
                let selected = options.iter().position(|o| o.1 == current);
                let control = if label.is_empty() {
                    R::new(inner.x, r.y + 8.0, inner.w, 32.0)
                } else if stacked(inner.w, options.len()) {
                    ui.g.text(label, R::new(inner.x, r.y + 9.0, inner.w, 20.0), Font::Body, th.text, Align::Left);
                    R::new(inner.x, r.y + 32.0, inner.w, 30.0)
                } else {
                    let w = (options.len() as f32 * 96.0).min(inner.w * 0.66);
                    ui.g.label(label, R::new(inner.x, r.y, inner.w - w, r.h), Font::Body, th.text, Align::Left);
                    R::new(inner.right() - w, r.y + 9.0, w, 30.0)
                };
                if let Some(i) = ui.segmented(id(key), control, &names, selected) {
                    out.push(Action::Set(json!({ key: options[i].1.clone() })));
                }
            }
            Item::Buttons(list) => {
                let (mut x, mut y) = (inner.x, r.y + 9.0);
                for (key, text, enabled, action) in list {
                    let bw = ui.button_width(text);
                    if x + bw > inner.right() && x > inner.x {
                        (x, y) = (inner.x, y + 40.0);
                    }
                    if ui.button(id(key), R::new(x, y, bw, 32.0), text, false, enabled) {
                        out.push(action);
                    }
                    x += bw + 8.0;
                }
            }
            Item::Custom(_, draw) => draw(ui, inner, out),
        }
    }
}

/// Too narrow to put the label beside the picker.
fn stacked(inner: f32, options: usize) -> bool {
    inner < options as f32 * 80.0 + 150.0
}

/// A titled, rounded group of rows. Returns its total height.
pub fn card(ui: &mut Ui, x: f32, y: f32, w: f32, title: &str, items: Vec<Item>, out: &mut Vec<Action>) -> f32 {
    let top = if title.is_empty() { 0.0 } else { 26.0 };
    let heights: Vec<f32> = items.iter().map(|i| i.height(ui, w)).collect();
    let body = R::new(x, y + top, w, heights.iter().sum::<f32>() + 8.0);
    let th = ui.theme;
    if !title.is_empty() {
        ui.g.text(title, R::new(x + 6.0, y, w, 22.0), Font::Head, th.text, Align::Left);
    }
    // Skip rows that are scrolled out of sight.
    if body.bottom() > ui.area.y && body.y < ui.area.bottom() {
        ui.g.shadow(body, 14.0, 0.006 * (1.0 - th.dark));
        ui.g.fill(body, 14.0, th.card);
        let mut at = body.y + 4.0;
        for (n, (item, h)) in items.into_iter().zip(&heights).enumerate() {
            if n > 0 && !matches!(item, Item::Note(_)) {
                ui.g.fill(R::new(x + PAD, at, w - PAD, 1.0), 0.0, th.line);
            }
            item.draw(ui, R::new(x, at, w, *h), out);
            at += h;
        }
    }
    top + body.h + 18.0
}
