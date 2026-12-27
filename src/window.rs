//! The native window: messages, frame pacing, theme, and the icon by the clock.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::engine::Shared;
use crate::gfx::{Gfx, Theme, C};
use crate::icon;
use crate::pad::Art;
use crate::pages::App;
use crate::widgets::{id, Ui, GENTLE};

pub const CLASS: PCWSTR = w!("DualSenseHubWindow");
/// Posted by a second copy of the program to bring the window up.
pub const SHOW: u32 = WM_APP + 2;
/// Posted by the installer: quit properly, unhiding the controller first.
pub const QUIT: u32 = WM_APP + 3;
/// The balloon by the clock was clicked (NIN_BALLOONUSERCLICK).
const BALLOON_CLICKED: u32 = 0x0405;
const TRAY: u32 = WM_APP + 1;
const MOUSE_LEFT: u32 = 0x02A3; // WM_MOUSELEAVE

enum Event {
    Move(f32, f32),
    Down(f32, f32),
    Up(f32, f32),
    Wheel(f32),
    Leave,
    Page(usize),
}

struct Window {
    hwnd: HWND,
    app: App,
    events: VecDeque<Event>,
    last: Instant,
    dirty: bool,
    dark_target: f32,
    /// What the title bar is currently painted as.
    caption: u32,
    icon: HICON,
    /// (time to first frame, slowest frame) in ms, for `--bench`.
    started: Instant,
    first_frame: Option<f32>,
    slowest: f32,
    frames: u32,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Run `f` on the window unless it is already in use (Windows calls back re-entrantly).
fn with<T>(f: impl FnOnce(&mut Window) -> T) -> Option<T> {
    WINDOW.with(|cell| cell.try_borrow_mut().ok().and_then(|mut w| w.as_mut().map(f)))
}

pub(crate) fn system_dark() -> bool {
    let mut value = 1u32;
    let mut size = 4u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    read == ERROR_SUCCESS && value == 0
}

/// Colour the title bar to match the page.
pub(crate) fn paint_title(hwnd: HWND, c: C) {
    let colour = colour_ref(c);
    let dark = windows::core::BOOL::from(c.0 < 0.5);
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &colour as *const u32 as *const _, 4);
    }
}

pub(crate) fn colour_ref(c: C) -> u32 {
    let byte = |v: f32| (v * 255.0).round() as u32;
    byte(c.0) | byte(c.1) << 8 | byte(c.2) << 16 // 0x00BBGGRR
}

/// The graphics driver takes a moment to start; meanwhile show an empty page
/// in the right colour, so the window appears the instant it is asked for.
pub(crate) fn show_blank(hwnd: HWND, c: C) {
    paint_title(hwnd, c);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let dc = GetDC(Some(hwnd));
        let brush = CreateSolidBrush(COLORREF(colour_ref(c)));
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        FillRect(dc, &client, brush);
        let _ = DeleteObject(brush.into());
        ReleaseDC(Some(hwnd), dc);
    }
}

pub(crate) fn make_icon() -> Result<HICON> {
    const N: i32 = 64;
    unsafe {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: N,
                biHeight: -N,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let colour = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        std::slice::from_raw_parts_mut(bits as *mut u32, (N * N) as usize).copy_from_slice(&icon::pixels(N));
        let mask = CreateBitmap(N, N, 1, 1, None);
        let icon = CreateIconIndirect(&ICONINFO { fIcon: true.into(), hbmMask: mask, hbmColor: colour, ..Default::default() });
        let _ = DeleteObject(colour.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

fn tray(hwnd: HWND, icon: HICON, message: NOTIFY_ICON_MESSAGE) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: TRAY,
        hIcon: icon,
        ..Default::default()
    };
    for (to, from) in data.szTip.iter_mut().zip("DualSense Hub".encode_utf16()) {
        *to = from;
    }
    unsafe {
        let _ = Shell_NotifyIconW(message, &data);
    }
}

fn announce(hwnd: HWND, icon: HICON, version: &str) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_INFO,
        hBalloonIcon: icon,
        ..Default::default()
    };
    let title = format!("DualSense Hub {version} is available");
    for (to, from) in data.szInfoTitle.iter_mut().zip(title.encode_utf16().take(63)) {
        *to = from;
    }
    for (to, from) in data.szInfo.iter_mut().zip("Click to open the app and update.".encode_utf16()) {
        *to = from;
    }
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn show(hwnd: HWND) {
    with(|w| {
        w.app.intro();
        w.dirty = true;
    });
    unsafe {
        let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = SetForegroundWindow(hwnd);
    }
}

fn tray_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, 1, w!("Open DualSense Hub"));
        let _ = AppendMenuW(menu, MF_STRING, 2, w!("Quit"));
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, at.x, at.y, None, hwnd, None).0;
        let _ = DestroyMenu(menu);
        match picked {
            1 => show(hwnd),
            2 => {
                with(|w| w.app.shared.running.store(false, Ordering::Relaxed));
                PostQuitMessage(0);
            }
            _ => {}
        }
    }
}

impl Window {
    fn dpi(&self) -> f32 {
        unsafe { GetDpiForWindow(self.hwnd) as f32 }.max(96.0)
    }

    fn visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() }
    }

    fn wants_frame(&self) -> bool {
        self.dirty || self.app.ui.animating || !self.events.is_empty()
    }

    /// Apply waiting input, at most one press or release per frame so none is lost.
    fn take_input(&mut self) -> bool {
        let input = &mut self.app.ui.input;
        (input.pressed, input.released, input.wheel) = (false, false, 0.0);
        let mut page = None;
        while let Some(event) = self.events.pop_front() {
            match event {
                Event::Move(x, y) => input.mouse = (x, y),
                Event::Wheel(n) => input.wheel += n,
                Event::Leave if !input.down => input.mouse = (-1.0, -1.0),
                Event::Leave => {}
                Event::Page(n) => page = Some(n),
                Event::Down(x, y) => {
                    (input.mouse, input.down, input.pressed) = ((x, y), true, true);
                    break;
                }
                Event::Up(x, y) => {
                    (input.mouse, input.down, input.released) = ((x, y), false, true);
                    break;
                }
            }
        }
        let released = input.released;
        if let Some(n) = page {
            self.app.open_page(n);
        }
        released
    }

    fn frame(&mut self) {
        let began = Instant::now();
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut client);
        }
        let (width, height) = (client.right as u32, client.bottom as u32);
        if width == 0 || height == 0 {
            return;
        }
        let dpi = self.dpi();
        let dt = self.last.elapsed().as_secs_f32().min(1.0 / 30.0);
        self.last = Instant::now();

        let released = self.take_input();
        let ui = &mut self.app.ui;
        ui.frame += 1;
        ui.dt = dt;
        ui.animating = false;
        self.dirty = false;
        let dark = ui.spring(id("theme"), self.dark_target, GENTLE);
        ui.theme = Theme::at(dark);
        if ui.g.resize(width, height, dpi).is_err() {
            return self.rebuild(width, height, dpi);
        }
        let background = self.app.ui.theme.bg;
        self.app.ui.g.begin(background);
        let scale = dpi / 96.0;
        self.app.draw(width as f32 / scale, height as f32 / scale);
        // A click changes things the frame above had already drawn.
        if released {
            self.app.ui.active = None;
            self.dirty = true;
            if std::mem::take(&mut self.app.unsaved) {
                self.app.shared.save_config();
            }
        }
        self.paint_caption(background);
        if self.app.ui.g.end().is_err() {
            return self.rebuild(width, height, dpi);
        }
        self.frames += 1;
        let ms = began.elapsed().as_secs_f32() * 1000.0;
        if self.first_frame.is_none() {
            self.first_frame = Some(self.started.elapsed().as_secs_f32() * 1000.0);
        } else {
            self.slowest = self.slowest.max(ms);
        }
    }

    /// The graphics driver restarted or was swapped: start drawing afresh.
    fn rebuild(&mut self, width: u32, height: u32, dpi: f32) {
        // A window can only have one swap chain, so let go of the old one first.
        self.app.ui.g.release();
        if let Ok(g) = Gfx::new(self.hwnd, width, height, dpi) {
            self.app.ui.g = g;
            self.app.ui.drawn.forget();
        }
        self.dirty = true;
    }

    fn paint_caption(&mut self, c: C) {
        if colour_ref(c) != self.caption {
            self.caption = colour_ref(c);
            paint_title(self.hwnd, c);
        }
    }

    fn mouse(&self, lparam: LPARAM) -> (f32, f32) {
        let scale = self.dpi() / 96.0;
        ((lparam.0 & 0xFFFF) as i16 as f32 / scale, (lparam.0 >> 16 & 0xFFFF) as i16 as f32 / scale)
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_MOUSEMOVE => {
            with(|w| {
                let (x, y) = w.mouse(lparam);
                w.events.push_back(Event::Move(x, y));
            });
            let mut track = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut track);
        }
        MOUSE_LEFT => {
            with(|w| w.events.push_back(Event::Leave));
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            SetCapture(hwnd);
            with(|w| {
                let (x, y) = w.mouse(lparam);
                w.events.push_back(Event::Down(x, y));
            });
        }
        WM_LBUTTONUP => {
            with(|w| {
                let (x, y) = w.mouse(lparam);
                w.events.push_back(Event::Up(x, y));
            });
            let _ = ReleaseCapture();
        }
        WM_MOUSEWHEEL => {
            let notches = (wparam.0 >> 16) as i16 as f32 / 120.0;
            with(|w| w.events.push_back(Event::Wheel(notches)));
        }
        // Keys 1 to 6 switch pages.
        WM_KEYDOWN if (0x31..=0x36).contains(&wparam.0) => {
            with(|w| w.events.push_back(Event::Page(wparam.0 - 0x31)));
        }
        // Dragging the window runs Windows' own loop, so draw from a timer meanwhile.
        WM_ENTERSIZEMOVE => {
            SetTimer(Some(hwnd), 1, 10, None);
        }
        WM_EXITSIZEMOVE => {
            let _ = KillTimer(Some(hwnd), 1);
        }
        WM_TIMER | WM_SIZE => {
            with(|w| {
                if w.visible() {
                    w.frame();
                }
            });
        }
        WM_PAINT => {
            with(|w| w.dirty = true);
            let _ = ValidateRect(Some(hwnd), None);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_GETMINMAXINFO => {
            let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT { x: (880.0 * scale) as i32, y: (560.0 * scale) as i32 };
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let r = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            return LRESULT(0);
        }
        WM_SETTINGCHANGE => {
            with(|w| {
                w.dark_target = system_dark() as u8 as f32;
                w.dirty = true;
            });
        }
        // Closing the window keeps the controller features running.
        WM_CLOSE => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return LRESULT(0);
        }
        TRAY => {
            match lparam.0 as u32 {
                WM_LBUTTONUP | BALLOON_CLICKED => show(hwnd),
                WM_RBUTTONUP => tray_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        SHOW => {
            show(hwnd);
            return LRESULT(0);
        }
        QUIT => {
            with(|w| w.app.shared.running.store(false, Ordering::Relaxed));
            PostQuitMessage(0);
            return LRESULT(0);
        }
        // Signing out or shutting down: unhide the pad and relax the triggers first.
        WM_ENDSESSION if wparam.0 != 0 => {
            if let Some(shared) = with(|w| w.app.shared.clone()) {
                shared.running.store(false, Ordering::Relaxed);
                for _ in 0..100 {
                    if shared.stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
            }
        }
        WM_DESTROY => PostQuitMessage(0),
        // Explorer restarted: put the icon back.
        m if m != 0 && m == TASKBAR_CREATED.get() => {
            with(|w| tray(hwnd, w.icon, NIM_ADD));
        }
        _ => {}
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

fn create(shared: Arc<Shared>, hidden: bool, started: Instant) -> Result<HWND> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let icon = make_icon()?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: icon,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&class);
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            w!("DualSense Hub"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            100,
            100,
            None,
            None,
            Some(instance),
            None,
        )?;

        // Size in real pixels for this monitor's scale, centred on the work area.
        let dpi = GetDpiForWindow(hwnd) as f32;
        let mut area = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut area as *mut _ as *mut _), Default::default())?;
        let w = ((1080.0 * dpi / 96.0) as i32).min(area.right - area.left);
        let h = ((760.0 * dpi / 96.0) as i32).min(area.bottom - area.top);
        let (x, y) = ((area.left + area.right - w) / 2, (area.top + area.bottom - h) / 2);
        SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)?;
        let dark = system_dark() as u8 as f32;
        if !hidden {
            show_blank(hwnd, Theme::at(dark).bg);
        }

        let art = std::thread::spawn(|| Art::load().ok().map(Arc::new));
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client)?;
        let gfx = Gfx::new(hwnd, client.right as u32, client.bottom as u32, dpi)?;
        let mut ui = Ui::new(gfx);
        ui.art = art.join().ok().flatten();
        let mut app = App::new(ui, shared);
        app.intro();
        tray(hwnd, icon, NIM_ADD);
        WINDOW.with(|cell| {
            *cell.borrow_mut() = Some(Window {
                hwnd,
                app,
                events: VecDeque::new(),
                last: Instant::now(),
                dirty: true,
                dark_target: dark,
                caption: u32::MAX,
                icon,
                started,
                first_frame: None,
                slowest: 0.0,
                frames: 0,
            })
        });
        Ok(hwnd)
    }
}

/// Show the window and run until the user quits. `bench` flips through the pages and reports.
pub fn run(shared: Arc<Shared>, engine: &JoinHandle<()>, hidden: bool, bench: bool, started: Instant) -> Result<()> {
    let wake = shared.wake;
    let hwnd = create(shared.clone(), hidden, started)?;
    let began = Instant::now();
    let mut message = MSG::default();
    'running: while shared.running.load(Ordering::Relaxed) && !engine.is_finished() {
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    break 'running;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        if let Some(version) = shared.version_to_announce() {
            with(|w| announce(w.hwnd, w.icon, &version));
        }
        let Some((visible, wants, ready)) = with(|w| (w.visible(), w.wants_frame(), w.app.ui.g.ready)) else { break };
        if bench {
            let page = (began.elapsed().as_millis() / 500) as usize;
            if page >= 6 {
                break;
            }
            with(|w| w.app.open_page(page));
        }
        if visible && (wants || bench) {
            // Wait for the screen to be ready for the next frame, but stay responsive.
            let woke = unsafe { MsgWaitForMultipleObjectsEx(Some(&[ready]), 100, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            if woke == WAIT_OBJECT_0 {
                with(|w| w.frame());
            }
        } else {
            // Nothing is moving: sleep until the mouse or the controller does something.
            let handles = [wake.handle()];
            let timeout = if visible { 250 } else { 1000 };
            let woke = unsafe { MsgWaitForMultipleObjectsEx(Some(&handles), timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            if visible && (woke == WAIT_OBJECT_0 || woke == WAIT_TIMEOUT) {
                // On a plain timeout, only redraw if something really changed.
                with(|w| w.dirty |= woke == WAIT_OBJECT_0 || w.app.stale());
            }
        }
    }
    if bench {
        with(|w| {
            println!(
                "first frame after {:.0} ms; {} frames; slowest later frame {:.1} ms",
                w.first_frame.unwrap_or(0.0),
                w.frames,
                w.slowest
            )
        });
    }
    with(|w| tray(w.hwnd, w.icon, NIM_DELETE));
    shared.save_config();
    // Free the graphics objects while their window still exists.
    drop(WINDOW.with(|cell| cell.borrow_mut().take()));
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}
