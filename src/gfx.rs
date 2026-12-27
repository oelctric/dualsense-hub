//! Drawing: Direct2D and DirectWrite on a low-latency (waitable, flip model) swap chain.

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HMODULE, HWND};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_numerics::Vector2;

#[derive(Clone, Copy, Default, Debug)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl R {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> R {
        R { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, (x, y): (f32, f32)) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn inset(&self, d: f32) -> R {
        R::new(self.x + d, self.y + d, self.w - 2.0 * d, self.h - 2.0 * d)
    }
    fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.right(), bottom: self.bottom() }
    }
}

/// A colour with alpha.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct C(pub f32, pub f32, pub f32, pub f32);

impl C {
    pub const fn hex(v: u32) -> C {
        C((v >> 16 & 255) as f32 / 255.0, (v >> 8 & 255) as f32 / 255.0, (v & 255) as f32 / 255.0, 1.0)
    }
    pub fn rgb(c: [u8; 3]) -> C {
        C(c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0, 1.0)
    }
    pub fn a(self, a: f32) -> C {
        C(self.0, self.1, self.2, self.3 * a)
    }
    pub fn mix(self, to: C, t: f32) -> C {
        let t = t.clamp(0.0, 1.0);
        let m = |a: f32, b: f32| a + (b - a) * t;
        C(m(self.0, to.0), m(self.1, to.1), m(self.2, to.2), m(self.3, to.3))
    }
}

#[derive(Clone, Copy)]
pub struct Theme {
    pub dark: f32,
    pub bg: C,
    pub card: C,
    pub line: C,
    pub text: C,
    pub soft: C,
    pub fill: C,
    pub thumb: C,
    pub accent: C,
    pub green: C,
    pub red: C,
}

impl Theme {
    /// Between light (0) and dark (1), so switching cross-fades.
    pub fn at(t: f32) -> Theme {
        let m = |light: u32, dark: u32| C::hex(light).mix(C::hex(dark), t);
        Theme {
            dark: t,
            bg: m(0xF2F2F7, 0x111113),
            card: m(0xFFFFFF, 0x1C1C1E),
            line: m(0xE5E5EA, 0x2E2E31),
            text: m(0x1C1C1E, 0xF5F5F7),
            soft: m(0x6E6E73, 0x98989F),
            fill: m(0xE9E9EE, 0x2C2C2E),
            thumb: m(0xFFFFFF, 0x636366),
            accent: m(0x007AFF, 0x0A84FF),
            green: m(0x28B24B, 0x30D158),
            red: m(0xE5392F, 0xFF453A),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Font {
    Title,
    Head,
    Body,
    Strong,
    Small,
    Icon,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Align {
    Left,
    Center,
    Right,
}

struct Target {
    swap: Option<IDXGISwapChain2>,
    context: ID2D1DeviceContext,
    brush: ID2D1SolidColorBrush,
    size: (u32, u32),
    dpi: f32,
}

pub struct Gfx {
    t: Target,
    write: IDWriteFactory,
    formats: HashMap<Font, IDWriteTextFormat>,
    layouts: HashMap<(String, Font, u32, Align), (IDWriteTextLayout, f32, f32)>,
    pub ready: HANDLE,
    /// Multiplies every colour; used for fades.
    pub alpha: f32,
}

const SWAP_FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

fn point(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

unsafe fn device() -> Result<ID3D11Device> {
    let mut device = None;
    for kind in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let made = D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            kind,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        );
        if made.is_ok() {
            break;
        }
    }
    device.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}

/// Point the Direct2D context at the swap chain's back buffer.
unsafe fn bind(swap: &IDXGISwapChain2, context: &ID2D1DeviceContext, dpi: f32) -> Result<()> {
    let surface: IDXGISurface = swap.GetBuffer(0)?;
    let properties = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: ManuallyDrop::new(None),
    };
    let bitmap = context.CreateBitmapFromDxgiSurface(&surface, Some(&properties))?;
    context.SetTarget(&bitmap);
    context.SetDpi(dpi, dpi);
    Ok(())
}

impl Gfx {
    pub fn new(hwnd: HWND, width: u32, height: u32, dpi: f32) -> Result<Gfx> {
        unsafe {
            let d3d = device()?;
            let dxgi: IDXGIDevice = d3d.cast()?;
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let context = factory.CreateDevice(&dxgi)?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let parent: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width.max(1),
                Height: height.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: SWAP_FLAGS.0 as u32,
                ..Default::default()
            };
            let swap: IDXGISwapChain2 = parent.CreateSwapChainForHwnd(&d3d, hwnd, &desc, None, None)?.cast()?;
            swap.SetMaximumFrameLatency(1)?;
            let ready = swap.GetFrameLatencyWaitableObject();
            let _ = parent.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            bind(&swap, &context, dpi)?;
            context.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = context.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?;
            Ok(Gfx {
                t: Target { swap: Some(swap), context, brush, size: (width, height), dpi },
                write: DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?,
                formats: HashMap::new(),
                layouts: HashMap::new(),
                ready,
                alpha: 1.0,
            })
        }
    }

    pub fn resize(&mut self, width: u32, height: u32, dpi: f32) -> Result<()> {
        if (width, height) == self.t.size && dpi == self.t.dpi || width == 0 || height == 0 {
            return Ok(());
        }
        let Some(swap) = &self.t.swap else { return Err(windows::Win32::Foundation::E_FAIL.into()) };
        unsafe {
            self.t.context.SetTarget(None::<&ID2D1Image>);
            swap.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, SWAP_FLAGS)?;
            bind(swap, &self.t.context, dpi)?;
        }
        (self.t.size, self.t.dpi) = ((width, height), dpi);
        Ok(())
    }

    pub fn begin(&mut self, background: C) {
        unsafe {
            self.t.context.BeginDraw();
            self.t.context.Clear(Some(&D2D1_COLOR_F { r: background.0, g: background.1, b: background.2, a: 1.0 }));
        }
        self.alpha = 1.0;
    }

    /// Show the frame. An error means the graphics device must be rebuilt.
    pub fn end(&mut self) -> Result<()> {
        unsafe {
            self.t.context.EndDraw(None, None)?;
            match &self.t.swap {
                Some(swap) => swap.Present(1, DXGI_PRESENT(0)).ok(),
                None => Err(windows::Win32::Foundation::E_FAIL.into()),
            }
        }
    }

    /// Let go of the window's swap chain.
    pub fn release(&mut self) {
        unsafe { self.t.context.SetTarget(None::<&ID2D1Image>) };
        self.t.swap = None;
    }

    fn paint(&self, c: C) -> &ID2D1SolidColorBrush {
        unsafe { self.t.brush.SetColor(&D2D1_COLOR_F { r: c.0, g: c.1, b: c.2, a: c.3 * self.alpha }) };
        &self.t.brush
    }

    pub fn fill(&self, r: R, radius: f32, c: C) {
        let radius = radius.min(r.w / 2.0).min(r.h / 2.0).max(0.0);
        let shape = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
        unsafe { self.t.context.FillRoundedRectangle(&shape, self.paint(c)) }
    }

    pub fn stroke(&self, r: R, radius: f32, c: C, width: f32) {
        let shape = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
        unsafe { self.t.context.DrawRoundedRectangle(&shape, self.paint(c), width, None::<&ID2D1StrokeStyle>) }
    }

    /// A soft drop shadow made of a few faint layers; far cheaper than a blur.
    pub fn shadow(&self, r: R, radius: f32, strength: f32) {
        for i in 1..=5 {
            let g = i as f32;
            let layer = R::new(r.x - g, r.y - g + 2.0, r.w + 2.0 * g, r.h + 2.0 * g);
            self.fill(layer, radius + g, C(0.0, 0.0, 0.0, strength * (6.0 - g) / 5.0));
        }
    }

    pub fn disc(&self, x: f32, y: f32, radius: f32, c: C) {
        let shape = D2D1_ELLIPSE { point: point(x, y), radiusX: radius, radiusY: radius };
        unsafe { self.t.context.FillEllipse(&shape, self.paint(c)) }
    }

    pub fn ring(&self, x: f32, y: f32, radius: f32, c: C, width: f32) {
        let shape = D2D1_ELLIPSE { point: point(x, y), radiusX: radius, radiusY: radius };
        unsafe { self.t.context.DrawEllipse(&shape, self.paint(c), width, None::<&ID2D1StrokeStyle>) }
    }

    pub fn line(&self, a: (f32, f32), b: (f32, f32), c: C, width: f32) {
        unsafe {
            self.t.context.DrawLine(point(a.0, a.1), point(b.0, b.1), self.paint(c), width, None::<&ID2D1StrokeStyle>)
        }
    }

    /// Left-to-right colour gradient in a rounded bar.
    pub fn gradient(&self, r: R, radius: f32, colours: &[C]) {
        let stops: Vec<D2D1_GRADIENT_STOP> = colours
            .iter()
            .enumerate()
            .map(|(i, c)| D2D1_GRADIENT_STOP {
                position: i as f32 / (colours.len() - 1).max(1) as f32,
                color: D2D1_COLOR_F { r: c.0, g: c.1, b: c.2, a: c.3 * self.alpha },
            })
            .collect();
        unsafe {
            let context: &ID2D1RenderTarget = &self.t.context;
            let Ok(list) = context.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) else {
                return;
            };
            let ends = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: point(r.x, r.y),
                endPoint: point(r.right(), r.y),
            };
            let Ok(brush) = context.CreateLinearGradientBrush(&ends, None, &list) else { return };
            let shape = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
            self.t.context.FillRoundedRectangle(&shape, &brush);
        }
    }

    /// Screen pixels per layout unit.
    pub fn scale(&self) -> f32 {
        self.t.dpi / 96.0
    }

    /// A one-channel bitmap that says where to put paint.
    pub fn stencil(&self, width: u32, height: u32, coverage: &[u8]) -> Option<ID2D1Bitmap1> {
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let size = D2D_SIZE_U { width, height };
        unsafe {
            self.t.context.CreateBitmap(size, Some(coverage.as_ptr().cast()), width, &properties).ok()
        }
    }

    /// Paint `c` through a stencil.
    pub fn fill_stencil(&self, stencil: &ID2D1Bitmap1, to: R, c: C) {
        unsafe {
            self.t.context.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
            self.t.context.FillOpacityMask(stencil, self.paint(c), Some(&to.d2d()), None);
            self.t.context.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    pub fn clip(&self, r: R) {
        unsafe { self.t.context.PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) }
    }

    pub fn unclip(&self) {
        unsafe { self.t.context.PopAxisAlignedClip() }
    }

    fn format(&mut self, font: Font) -> Result<IDWriteTextFormat> {
        if let Some(f) = self.formats.get(&font) {
            return Ok(f.clone());
        }
        let (family, size, weight): (PCWSTR, f32, DWRITE_FONT_WEIGHT) = match font {
            Font::Title => (w!("Segoe UI Variable Display"), 28.0, DWRITE_FONT_WEIGHT_BOLD),
            Font::Head => (w!("Segoe UI Variable Text"), 15.0, DWRITE_FONT_WEIGHT_SEMI_BOLD),
            Font::Body => (w!("Segoe UI Variable Text"), 14.0, DWRITE_FONT_WEIGHT_NORMAL),
            Font::Strong => (w!("Segoe UI Variable Text"), 13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD),
            Font::Small => (w!("Segoe UI Variable Text"), 12.5, DWRITE_FONT_WEIGHT_NORMAL),
            Font::Icon => (w!("Segoe Fluent Icons"), 16.0, DWRITE_FONT_WEIGHT_NORMAL),
        };
        let format = unsafe {
            self.write.CreateTextFormat(
                family,
                None::<&IDWriteFontCollection>,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )?
        };
        self.formats.insert(font, format.clone());
        Ok(format)
    }

    /// Laid-out text and its size, cached because layout is the slow part.
    fn layout(&mut self, text: &str, font: Font, width: f32, align: Align) -> Option<(IDWriteTextLayout, f32, f32)> {
        let key = (text.to_string(), font, width.max(0.0) as u32, align);
        if let Some(found) = self.layouts.get(&key) {
            return Some(found.clone());
        }
        let format = self.format(font).ok()?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        let made = unsafe {
            let layout = self.write.CreateTextLayout(&wide, &format, key.2 as f32, 2000.0).ok()?;
            let _ = layout.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            let mut m = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut m).ok()?;
            (layout, m.width, m.height)
        };
        if self.layouts.len() > 800 {
            self.layouts.clear();
        }
        self.layouts.insert(key, made.clone());
        Some(made)
    }

    /// (width, height) the text needs when wrapped to `width`.
    pub fn measure(&mut self, text: &str, font: Font, width: f32) -> (f32, f32) {
        self.layout(text, font, width, Align::Left).map_or((0.0, 0.0), |l| (l.1, l.2))
    }

    fn put(&self, layout: &IDWriteTextLayout, x: f32, y: f32, c: C) {
        unsafe {
            self.t.context.DrawTextLayout(point(x, y), layout, self.paint(c), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT)
        }
    }

    /// Text wrapped to the rectangle's width, starting at its top.
    pub fn text(&mut self, text: &str, r: R, font: Font, c: C, align: Align) {
        if let Some((layout, _, _)) = self.layout(text, font, r.w, align) {
            self.put(&layout, r.x, r.y, c);
        }
    }

    /// Text centred vertically in the rectangle.
    pub fn label(&mut self, text: &str, r: R, font: Font, c: C, align: Align) {
        if let Some((layout, _, h)) = self.layout(text, font, r.w, align) {
            self.put(&layout, r.x, r.y + (r.h - h) / 2.0, c);
        }
    }
}
