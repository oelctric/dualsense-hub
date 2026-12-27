//! The controller picture. The line art in assets/controller.jpg is turned into
//! stencils: its lines, plus the area inside each button, so any part can be
//! drawn in any colour and lit while it is pressed.

use std::collections::HashMap;

use windows::core::Result;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

use crate::gfx::{C, R};
use crate::protocol::{self as p, State};
use crate::widgets::{id, Ui};

const PICTURE: &[u8] = include_bytes!("../assets/controller.jpg");

/// The part of the picture that holds the controller, in picture pixels.
const CROP: (usize, usize, usize, usize) = (48, 300, 1360, 808);
/// Brighter than this counts as part of a line.
const LINE: u8 = 110;

/// A point inside each closed shape that makes up a control.
const SHAPES: [(&str, &[(usize, usize)]); 17] = [
    ("l2", &[(284, 357)]),
    ("r2", &[(1132, 371)]),
    ("l1", &[(376, 426)]),
    ("r1", &[(1187, 408)]),
    ("touchpad", &[(904, 545)]),
    ("create", &[(399, 577)]),
    ("options", &[(1056, 566)]),
    ("triangle", &[(1179, 611), (1154, 619)]),
    ("circle", &[(1225, 701), (1262, 704)]),
    ("square", &[(1076, 704), (1051, 707)]),
    ("cross", &[(1180, 783)]),
    ("dpad_up", &[(287, 665)]),
    ("dpad_left", &[(257, 702)]),
    ("dpad_right", &[(365, 714)]),
    ("dpad_down", &[(300, 775)]),
    // The top of each stick.
    ("l3", &[(567, 918)]),
    ("r3", &[(981, 921)]),
];

/// Where each stick's cap sits, and how big it is.
const STICKS: [(&str, f32, f32); 2] = [("l3", 520.5, 908.5), ("r3", 938.0, 908.5)];
const CAP: f32 = 78.0;
const LOGO: (usize, usize, usize, usize) = (686, 812, 94, 64);

/// Coverage (0..255) for a box of the picture.
#[derive(Default)]
struct Mask {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    data: Vec<u8>,
}

impl Mask {
    fn new(x: usize, y: usize, w: usize, h: usize) -> Mask {
        Mask { x, y, w, h, data: vec![0; w * h] }
    }

    /// Shrink to a new size by averaging, on a grid shared by every mask so
    /// that they stay lined up. Returns the position and size in target pixels.
    fn scaled(&self, s: f32) -> (usize, usize, usize, usize, Vec<u8>) {
        // Positions relative to the crop.
        let (ox, oy) = ((self.x - CROP.0) as f32, (self.y - CROP.1) as f32);
        let x0 = (ox * s).floor() as usize;
        let y0 = (oy * s).floor() as usize;
        let w = (((ox + self.w as f32) * s).ceil() as usize - x0).max(1);
        let h = (((oy + self.h as f32) * s).ceil() as usize - y0).max(1);
        // For each target pixel along one axis: which source pixels, and how much of each.
        let spans = |start: usize, count: usize, offset: f32, limit: usize| -> Vec<Vec<(usize, f32)>> {
            (0..count)
                .map(|i| {
                    let a = (start + i) as f32 / s - offset;
                    let b = a + 1.0 / s;
                    (a.floor() as isize..b.ceil() as isize)
                        .filter(|&k| k >= 0 && (k as usize) < limit)
                        .map(|k| (k as usize, (b.min(k as f32 + 1.0) - a.max(k as f32)) * s))
                        .collect()
                })
                .collect()
        };
        let across = spans(x0, w, ox, self.w);
        let down = spans(y0, h, oy, self.h);
        let mut middle = vec![0f32; w * self.h];
        for y in 0..self.h {
            let row = &self.data[y * self.w..(y + 1) * self.w];
            for (x, span) in across.iter().enumerate() {
                middle[y * w + x] = span.iter().map(|&(k, f)| row[k] as f32 * f).sum();
            }
        }
        let mut out = vec![0u8; w * h];
        for (y, span) in down.iter().enumerate() {
            for x in 0..w {
                let v: f32 = span.iter().map(|&(k, f)| middle[k * w + x] * f).sum();
                out[y * w + x] = v.min(255.0) as u8;
            }
        }
        (x0, y0, w, h, out)
    }
}

struct Picture {
    w: usize,
    h: usize,
    grey: Vec<u8>,
}

fn decode() -> Result<Picture> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(PICTURE)?;
        let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let converter = factory.CreateFormatConverter()?;
        converter.Initialize(
            &decoder.GetFrame(0)?,
            &GUID_WICPixelFormat8bppGray,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )?;
        let (mut w, mut h) = (0, 0);
        converter.GetSize(&mut w, &mut h)?;
        let mut grey = vec![0; (w * h) as usize];
        converter.CopyPixels(std::ptr::null(), w, &mut grey)?;
        Ok(Picture { w: w as usize, h: h as usize, grey })
    }
}

impl Picture {
    /// Mark every pixel reachable from `seed` without crossing a line, and list them.
    fn flood(&self, seed: (usize, usize), marked: &mut [bool], list: &mut Vec<usize>) {
        let mut todo = vec![seed.1 * self.w + seed.0];
        while let Some(i) = todo.pop() {
            if i >= self.grey.len() || marked[i] || self.grey[i] > LINE {
                continue;
            }
            marked[i] = true;
            list.push(i);
            let x = i % self.w;
            if x > 0 {
                todo.push(i - 1);
            }
            if x + 1 < self.w {
                todo.push(i + 1);
            }
            if i >= self.w {
                todo.push(i - self.w);
            }
            todo.push(i + self.w);
        }
    }

    /// Line coverage, keeping the soft edges.
    fn ink(&self, i: usize) -> u8 {
        ((self.grey[i] as i32 - 24) * 255 / 200).clamp(0, 255) as u8
    }

    /// The area a control covers (with any symbol inside it filled in), and the
    /// symbol lines on their own.
    /// `marked` is scratch space, all false on entry and on return.
    fn shape(&self, seeds: &[(usize, usize)], marked: &mut [bool]) -> (Mask, Mask) {
        let mut list = Vec::new();
        for &seed in seeds {
            self.flood(seed, marked, &mut list);
        }
        let (mut x0, mut y0, mut x1, mut y1) = (self.w, self.h, 0, 0);
        for &i in &list {
            let (x, y) = (i % self.w, i / self.w);
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
        if x1 < x0 {
            return Default::default();
        }
        let (bx, by) = (x0.saturating_sub(2), y0.saturating_sub(2));
        let (w, h) = ((x1 + 3).min(self.w) - bx, (y1 + 3).min(self.h) - by);
        let at = |x: usize, y: usize| marked[(by + y) * self.w + bx + x];

        // Whatever the outside of the box cannot reach is inside the control.
        let mut outside = vec![false; w * h];
        let mut todo: Vec<(usize, usize)> = (0..w).flat_map(|x| [(x, 0), (x, h - 1)]).collect();
        todo.extend((0..h).flat_map(|y| [(0, y), (w - 1, y)]));
        while let Some((x, y)) = todo.pop() {
            if x >= w || y >= h || outside[y * w + x] || at(x, y) {
                continue;
            }
            outside[y * w + x] = true;
            todo.extend([(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)]);
        }

        let (mut area, mut detail) = (Mask::new(bx, by, w, h), Mask::new(bx, by, w, h));
        for y in 0..h {
            for x in 0..w {
                if outside[y * w + x] {
                    continue;
                }
                let ink = self.ink((by + y) * self.w + bx + x);
                if !at(x, y) {
                    detail.data[y * w + x] = ink;
                }
                // Reach a little under the surrounding line, so no gap shows.
                for (dx, dy) in [(0, 0), (-2, 0), (2, 0), (0, -2), (0, 2), (-1, -1), (1, 1), (-1, 1), (1, -1)] {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                        area.data[ny as usize * w + nx as usize] = 255;
                    }
                }
            }
        }
        for i in list {
            marked[i] = false;
        }
        (area, detail)
    }

    fn cut(&self, (x, y, w, h): (usize, usize, usize, usize), keep: impl Fn(usize, usize) -> bool) -> Mask {
        let mut m = Mask::new(x, y, w, h);
        for row in 0..h {
            for col in 0..w {
                if keep(x + col, y + row) {
                    m.data[row * w + col] = self.ink((y + row) * self.w + x + col);
                }
            }
        }
        m
    }

    /// The strips beside the touchpad where the light bar shows through: from
    /// the pad's outer edge to the first line inside it.
    fn light_strips(&self, pad: &Mask) -> Mask {
        let mut out = Mask::new(pad.x, pad.y, pad.w, pad.h);
        for row in 0..pad.h {
            let y = pad.y + row;
            if !(528..=712).contains(&y) {
                continue;
            }
            for flip in [false, true] {
                let column = |i: usize| if flip { pad.w - 1 - i } else { i };
                let Some(edge) = (0..pad.w / 2).find(|&i| pad.data[row * pad.w + column(i)] > 0) else { continue };
                let inner = (edge + 6..edge + 48).find(|&i| self.grey[y * self.w + pad.x + column(i)] > LINE);
                let Some(inner) = inner else { continue };
                for i in edge + 2..inner {
                    out.data[row * pad.w + column(i)] = 255;
                }
            }
        }
        out
    }
}

/// The stencils, in picture pixels.
pub struct Art {
    lines: Mask,
    areas: HashMap<&'static str, (Mask, Mask)>,
    caps: [Mask; 2],
    logo: Mask,
    light: Mask,
}

impl Art {
    /// Pure number crunching, so it can run while the graphics driver starts.
    pub fn load() -> Result<Art> {
        let picture = decode()?;
        let mut scratch = vec![false; picture.grey.len()];
        let areas: HashMap<_, _> =
            SHAPES.iter().map(|&(name, seeds)| (name, picture.shape(seeds, &mut scratch))).collect();
        let light = areas.get("touchpad").map(|a| picture.light_strips(&a.0)).unwrap_or_default();

        let in_cap = |x: usize, y: usize, cx: f32, cy: f32| (x as f32 - cx).hypot(y as f32 - cy) <= CAP;
        // The sticks are drawn separately so that they can move.
        let lines = picture.cut(CROP, |x, y| !STICKS.iter().any(|&(_, cx, cy)| in_cap(x, y, cx, cy)));
        let caps = STICKS.map(|(_, cx, cy)| {
            let side = (CAP * 2.0) as usize + 2;
            picture.cut(((cx - CAP) as usize, (cy - CAP) as usize, side, side), |x, y| in_cap(x, y, cx, cy))
        });
        let logo = picture.cut(LOGO, |_, _| true);
        Ok(Art { lines, areas, caps, logo, light })
    }
}

/// A stencil ready to draw, positioned in screen pixels from the picture's corner.
struct Stamp {
    bitmap: ID2D1Bitmap1,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

#[derive(Default)]
pub struct Stamps {
    lines: Option<Stamp>,
    light: Option<Stamp>,
    logo: Option<Stamp>,
    caps: [Option<Stamp>; 2],
    areas: HashMap<&'static str, (Option<Stamp>, Option<Stamp>)>,
}

/// The pictures prepared so far, one per size on screen.
#[derive(Default)]
pub struct Drawn(HashMap<u32, Stamps>);

impl Drawn {
    pub fn forget(&mut self) {
        self.0.clear();
    }
}

fn stamps(ui: &Ui, art: &Art, s: f32) -> Stamps {
    let make = |m: &Mask| {
        let (x, y, w, h, data) = m.scaled(s);
        ui.g.stencil(w as u32, h as u32, &data).map(|bitmap| Stamp {
            bitmap,
            x: x as f32,
            y: y as f32,
            w: w as f32,
            h: h as f32,
        })
    };
    Stamps {
        lines: make(&art.lines),
        light: make(&art.light),
        logo: make(&art.logo),
        caps: [make(&art.caps[0]), make(&art.caps[1])],
        areas: art.areas.iter().map(|(&name, (area, detail))| (name, (make(area), make(detail)))).collect(),
    }
}

/// Draw the controller as large as fits in `r`, showing `state`.
pub fn draw(ui: &mut Ui, r: R, state: Option<State>, light: Option<C>, leds: u8) {
    let Some(art) = ui.art.clone() else { return };
    let dpi = ui.g.scale();
    let fit = (r.w / CROP.2 as f32).min(r.h / CROP.3 as f32);
    // Screen pixels per picture pixel. Stencils are made at exactly this size.
    let s = fit * dpi;
    if s <= 0.0 {
        return;
    }
    let key = (s * CROP.2 as f32).round() as u32;
    if !ui.drawn.0.contains_key(&key) {
        if ui.drawn.0.len() > 3 {
            ui.drawn.0.clear();
        }
        let made = stamps(ui, &art, s);
        ui.drawn.0.insert(key, made);
    }
    // Borrow the stencils while the rest of `ui` stays usable.
    let set = ui.drawn.0.remove(&key).unwrap_or_default();

    // The corner of the picture, snapped to a whole screen pixel so lines stay sharp.
    let left = ((r.x + (r.w - CROP.2 as f32 * fit) / 2.0) * dpi).round() / dpi;
    let top = ((r.y + (r.h - CROP.3 as f32 * fit) / 2.0) * dpi).round() / dpi;
    // Picture coordinates to layout coordinates.
    let px = |x: f32| left + (x - CROP.0 as f32) * fit;
    let py = |y: f32| top + (y - CROP.1 as f32) * fit;
    let paint = |ui: &Ui, stamp: &Option<Stamp>, c: C, dx: f32, dy: f32| {
        if let Some(t) = stamp {
            let to = R::new(left + (t.x + dx) / dpi, top + (t.y + dy) / dpi, t.w / dpi, t.h / dpi);
            ui.g.fill_stencil(&t.bitmap, to, c);
        }
    };

    let th = ui.theme;
    let s_ = state.unwrap_or(State { lx: 128, ly: 128, rx: 128, ry: 128, ..Default::default() });
    let ink = th.text.a(0.9);
    let white = C::hex(0xFFFFFF);

    // How lit a control is: at once when pressed, fading after release.
    let mut lit = HashMap::new();
    let pressed = |name: &str| s_.buttons & p::button_bit(name) != 0;
    for name in [
        "l1", "r1", "touchpad", "create", "options", "triangle", "circle", "square", "cross", "dpad_up",
        "dpad_left", "dpad_right", "dpad_down", "l3", "r3", "ps", "mute",
    ] {
        let key = id(("pad", name));
        let t = if pressed(name) {
            ui.hold(key, 1.0);
            1.0
        } else {
            ui.spring(key, 0.0, (90.0, 19.0)).max(0.0)
        };
        lit.insert(name, t);
    }
    let level = |name: &str| lit.get(name).copied().unwrap_or(0.0);

    // The light bar, with a soft glow, under the line work.
    if let Some(colour) = light {
        for (spread, alpha) in [(7.0, 0.07), (4.5, 0.12), (2.0, 0.2)] {
            for (dx, dy) in [(1.0, 0.0), (-1.0, 0.0), (0.7, 0.7), (-0.7, 0.7), (0.7, -0.7), (-0.7, -0.7)] {
                paint(ui, &set.light, colour.a(alpha), dx * spread * dpi, dy * spread * dpi);
            }
        }
        paint(ui, &set.light, colour, 0.0, 0.0);
    }

    for (name, (area, _)) in &set.areas {
        let t = level(name);
        if t > 0.004 && !matches!(*name, "l3" | "r3") {
            paint(ui, area, th.accent.a(t), 0.0, 0.0);
        }
    }

    // Triggers fill from the bottom as they are pulled.
    for (name, value) in [("l2", s_.l2), ("r2", s_.r2)] {
        if let (Some((Some(area), _)), true) = (set.areas.get(name), value > 0) {
            let full = R::new(left + area.x / dpi, top + area.y / dpi, area.w / dpi, area.h / dpi);
            let part = full.h * value as f32 / 255.0;
            ui.g.clip(R::new(full.x, full.bottom() - part, full.w, part));
            ui.g.fill_stencil(&area.bitmap, full, th.accent);
            ui.g.unclip();
        }
    }

    paint(ui, &set.lines, ink, 0.0, 0.0);

    // Symbols turn white on a lit button.
    for (name, (_, detail)) in &set.areas {
        let t = level(name);
        if t > 0.004 && !matches!(*name, "l3" | "r3") {
            paint(ui, detail, white.a(t), 0.0, 0.0);
        }
    }
    paint(ui, &set.logo, th.accent.a(level("ps")), 0.0, 0.0);

    // Player dots, and the mute button the picture leaves out.
    let mask = p::PLAYER_LEDS[leds.min(5) as usize];
    for i in 0..5 {
        let on = mask >> i & 1 != 0;
        let colour = if on { th.accent.mix(white, th.dark * 0.45) } else { th.text.a(0.16) };
        ui.g.disc(px(680.0 + i as f32 * 24.0), py(787.0), 5.0 * fit, colour);
    }
    let mute = R::new(px(696.0), py(893.0), 64.0 * fit, 20.0 * fit);
    ui.g.fill(mute, mute.h / 2.0, th.accent.a(level("mute")));
    ui.g.stroke(mute, mute.h / 2.0, ink.mix(th.accent, level("mute")), 5.0 * fit);

    // Fingers, on the touchpad's slanted sides.
    for (i, touch) in s_.touches.iter().enumerate() {
        if !touch.active {
            continue;
        }
        let down = touch.y as f32 / 1079.0;
        let from = 478.0 + 30.0 * down;
        let to = 980.0 - 30.0 * down;
        let (x, y) = (px(from + (to - from) * touch.x as f32 / 1919.0), py(468.0 + 262.0 * down));
        let mut colour = if i == 0 { th.accent } else { th.green };
        if level("touchpad") > 0.5 {
            colour = white;
        }
        ui.g.disc(x, y, 34.0 * fit, colour.a(0.25));
        ui.g.disc(x, y, 17.0 * fit, colour);
    }

    // The sticks move with their real position.
    for (i, ((name, cx, cy), (sx, sy))) in STICKS.into_iter().zip([(s_.lx, s_.ly), (s_.rx, s_.ry)]).enumerate() {
        let (mx, my) = ((sx as f32 - 128.0) / 128.0 * 24.0, (sy as f32 - 128.0) / 128.0 * 24.0);
        let t = level(name);
        let (x, y) = (px(cx + mx), py(cy + my));
        ui.g.disc(x, y, (CAP - 4.0) * fit, th.card.mix(th.accent, t));
        paint(ui, &set.caps[i], ink.mix(white, t), mx * s, my * s);
    }

    ui.drawn.0.insert(key, set);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_control_is_found_in_the_picture() {
        let art = Art::load().expect("picture loads");
        for (name, _) in SHAPES {
            let area = &art.areas[name].0;
            let filled = area.data.iter().filter(|&&v| v > 0).count();
            // A seed that missed would find nothing, or leak into the whole body.
            assert!((1_000..200_000).contains(&filled), "{name}: {filled}");
            assert!(area.w < 600 && area.h < 340, "{name}: {}x{}", area.w, area.h);
        }
        assert!(art.light.data.iter().filter(|&&v| v > 0).count() > 2_000);
    }

    #[test]
    fn scaling_keeps_the_average() {
        let mut m = Mask::new(CROP.0, CROP.1, 40, 40);
        m.data.iter_mut().for_each(|v| *v = 200);
        let (_, _, w, h, data) = m.scaled(0.25);
        assert_eq!((w, h), (10, 10));
        assert!(data.iter().all(|&v| (199..=200).contains(&v)));
    }
}
