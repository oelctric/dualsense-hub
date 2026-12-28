//! The installer, updater and uninstaller. They are this same program, drawn
//! with the same controls, so they look like the app. It installs for one user
//! and never asks for administrator rights.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE,
};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, IShellLinkW, SHGetKnownFolderPath, ShellExecuteW, ShellLink, KF_FLAG_DEFAULT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::bridge;
use crate::gfx::{Align, Font, Gfx, Theme, C, R};
use crate::pad::{self, Art};
use crate::widgets::{card, id, Action, Item, Ui, GENTLE};
use crate::{games, system, update, window};

const CLASS: PCWSTR = w!("DualSenseHubSetup");
const NAME: &str = "DualSense Hub";
const PROGRAM: &str = "DualSenseHub.exe";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\DualSenseHub";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const SIZE: (f32, f32) = (460.0, 660.0);

#[derive(Clone, PartialEq, Debug)]
pub enum Mode {
    Install,
    /// Replace the program at this path with this one, then open it.
    Update(PathBuf),
    /// Remove the copy installed in this folder.
    Uninstall(Option<PathBuf>),
}

/// Were we started to install, update or remove?
pub fn mode(args: &[String], me: &Path) -> Option<Mode> {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(PathBuf::from);
    if let Some(target) = after("--update") {
        return Some(Mode::Update(target));
    }
    if has("--uninstall") {
        return Some(Mode::Uninstall(after("--from")));
    }
    // A downloaded "DualSenseHub-Setup (1).exe" still counts.
    let named = me.file_stem().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().contains("setup"));
    (named || has("--setup")).then_some(Mode::Install)
}

// ----------------------------------------------------------------- the work ----

fn folder_from(variable: &str) -> Result<PathBuf, String> {
    std::env::var_os(variable).map(PathBuf::from).ok_or_else(|| format!("Windows has no {variable} folder"))
}

fn install_folder() -> Result<PathBuf, String> {
    Ok(folder_from("LOCALAPPDATA")?.join("Programs").join(NAME))
}

fn start_menu_link() -> Result<PathBuf, String> {
    Ok(folder_from("APPDATA")?.join(r"Microsoft\Windows\Start Menu\Programs").join(format!("{NAME}.lnk")))
}

fn desktop_link() -> Result<PathBuf, String> {
    // Asked of Windows, because OneDrive often moves the desktop.
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None).map_err(|e| e.to_string())?;
        let folder = path.to_string().map_err(|e| e.to_string())?;
        windows::Win32::System::Com::CoTaskMemFree(Some(path.0 as *const _));
        Ok(PathBuf::from(folder).join(format!("{NAME}.lnk")))
    }
}

fn registry_text(root: HKEY, key: &str, name: &str) -> Option<String> {
    let mut text = [0u16; 1024];
    let mut size = std::mem::size_of_val(&text) as u32;
    let read = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    let length = (size as usize / 2).saturating_sub(1);
    (read == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&text[..length.min(text.len())]))
}

fn shortcut(link: &Path, target: &Path) -> Result<(), String> {
    let make = || -> windows::core::Result<()> {
        unsafe {
            let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            shell.SetPath(&HSTRING::from(target.as_os_str()))?;
            if let Some(folder) = target.parent() {
                shell.SetWorkingDirectory(&HSTRING::from(folder.as_os_str()))?;
            }
            shell.SetDescription(w!("Your PS5 controller on Windows"))?;
            shell.cast::<IPersistFile>()?.Save(&HSTRING::from(link.as_os_str()), true)
        }
    };
    make().map_err(|e| format!("could not make a shortcut: {e}"))
}

/// Ask a running copy of the app to quit, and say where it was running from.
fn close_running() -> Option<PathBuf> {
    unsafe {
        let app = FindWindowW(window::CLASS, None).ok()?;
        let mut owner = 0;
        GetWindowThreadProcessId(app, Some(&mut owner));
        let rights = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE;
        let process = OpenProcess(rights, false, owner).ok()?;
        let path = games::program_of(owner);
        let _ = PostMessageW(Some(app), window::QUIT, WPARAM(0), LPARAM(0));
        // Quitting can take a while: it has controllers to unhide first.
        if WaitForSingleObject(process, 20_000) != WAIT_OBJECT_0 {
            // An older copy: let it tidy up as if Windows were shutting down, then stop it.
            SendMessageTimeoutW(app, WM_ENDSESSION, WPARAM(1), LPARAM(0), SMTO_ABORTIFHUNG, 6000, None);
            let _ = TerminateProcess(process, 0);
            WaitForSingleObject(process, 6000);
        }
        let _ = CloseHandle(process);
        path
    }
}

/// Copy the program into place, waiting out the moment Windows still holds the old one.
fn put(from: &Path, to: &Path) -> Result<(), String> {
    if from == to {
        return Ok(());
    }
    let mut last = String::new();
    for _ in 0..40 {
        match std::fs::copy(from, to) {
            Ok(_) => return Ok(()),
            Err(e) => last = e.to_string(),
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!("could not write {}: {last}", to.display()))
}

fn register(folder: &Path, program: &Path) -> Result<(), String> {
    let key = format!(r"HKCU\{UNINSTALL_KEY}");
    let remove = format!("\"{}\" --uninstall", program.display());
    let (folder, program) = (folder.to_string_lossy(), program.to_string_lossy());
    let text = [
        ("DisplayName", NAME),
        ("DisplayVersion", update::CURRENT),
        ("Publisher", "oelctric"),
        ("InstallLocation", &folder),
        ("DisplayIcon", &program),
        ("UninstallString", &remove),
        ("URLInfoAbout", "https://github.com/oelctric/dualsense-hub"),
    ];
    for (name, value) in text {
        system::run("reg.exe", &["add", &key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"])?;
    }
    for name in ["NoModify", "NoRepair"] {
        system::run("reg.exe", &["add", &key, "/v", name, "/t", "REG_DWORD", "/d", "1", "/f"])?;
    }
    Ok(())
}

fn installed_folder() -> Option<PathBuf> {
    registry_text(HKEY_CURRENT_USER, UNINSTALL_KEY, "InstallLocation").map(PathBuf::from)
}

fn install(me: &Path, autostart: bool, desktop: bool) -> Result<PathBuf, String> {
    let folder = install_folder()?;
    let program = folder.join(PROGRAM);
    let old = close_running();
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    put(me, &program)?;
    // Keep the settings of a copy that was run from somewhere else.
    if let Some(from) = old.as_deref().and_then(Path::parent) {
        for name in ["config.json"] {
            if !folder.join(name).exists() {
                let _ = std::fs::copy(from.join(name), folder.join(name));
            }
        }
    }
    shortcut(&start_menu_link()?, &program)?;
    if desktop {
        shortcut(&desktop_link()?, &program)?;
    }
    system::set_autostart_to(autostart, &program)?;
    register(&folder, &program)?;
    Ok(program)
}

fn upgrade(me: &Path, program: &Path) -> Result<PathBuf, String> {
    close_running();
    put(me, program)?;
    if installed_folder().as_deref() == program.parent() {
        if let Some(folder) = program.parent() {
            register(folder, program)?;
        }
    }
    Ok(program.to_path_buf())
}

/// Removes only the files this app makes, never a folder with anything else in it.
fn uninstall(folder: &Path, forget_settings: bool) -> Result<(), String> {
    if installed_folder().as_deref() != Some(folder) {
        return Err("DualSense Hub is not installed in that folder".into());
    }
    close_running();
    let program = folder.join(PROGRAM);
    let starts_it = registry_text(HKEY_CURRENT_USER, RUN_KEY, "DualSenseHub")
        .is_some_and(|command| command.to_lowercase().contains(&program.to_string_lossy().to_lowercase()));
    if starts_it {
        system::set_autostart_to(false, &program)?;
    }
    if Path::new(system::HIDHIDE).exists() {
        let _ = system::run(system::HIDHIDE, &["--app-unreg", &program.to_string_lossy()]);
    }
    for link in [start_menu_link(), desktop_link()].into_iter().flatten() {
        let _ = std::fs::remove_file(link);
    }
    if program.exists() {
        std::fs::remove_file(&program).map_err(|e| format!("could not remove the program: {e}"))?;
    }
    if forget_settings {
        for name in ["config.json", "inputs_tested.json", "hidden.json"] {
            let _ = std::fs::remove_file(folder.join(name));
        }
    }
    let _ = std::fs::remove_dir(folder); // only goes if it is empty
    system::run("reg.exe", &["delete", &format!(r"HKCU\{UNINSTALL_KEY}"), "/f"])?;
    Ok(())
}

/// Drivers the Xbox and hiding features need: (name, is missing, where to get it).
fn missing_drivers() -> Vec<(&'static str, &'static str)> {
    let mut missing = Vec::new();
    if registry_text(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Services\ViGEmBus", "DisplayName").is_none() {
        missing.push(("Get ViGEmBus", "https://github.com/nefarius/ViGEmBus/releases/latest"));
    }
    if !Path::new(system::HIDHIDE).exists() {
        missing.push(("Get HidHide", "https://github.com/nefarius/HidHide/releases/latest"));
    }
    if !bridge::installed() {
        missing.push(("Get USB/IP (wireless mic)", bridge::DRIVER_PAGE));
    }
    missing
}

pub(crate) fn open(url: &str) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(url), None, None, SW_SHOWNORMAL);
    }
}

fn launch(program: &Path) -> Result<(), String> {
    let mut command = Command::new(program);
    if let Some(folder) = program.parent() {
        command.current_dir(folder);
    }
    command.spawn().map(drop).map_err(|e| format!("could not open the app: {e}"))
}

// ------------------------------------------------------------------- window ----

#[derive(Clone)]
enum Stage {
    Ready,
    Working,
    Done(Option<PathBuf>),
    Failed(String),
}

struct Setup {
    mode: Mode,
    stage: Arc<Mutex<Stage>>,
    autostart: bool,
    desktop: bool,
    forget: bool,
    missing: Vec<(&'static str, &'static str)>,
    started: Instant,
    close: bool,
}

impl Setup {
    fn stage(&self) -> Stage {
        self.stage.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn begin(&mut self) {
        let stage = self.stage.clone();
        let set = move |to: Stage| *stage.lock().unwrap_or_else(|e| e.into_inner()) = to;
        set(Stage::Working);
        let (mode, autostart, desktop, forget) = (self.mode.clone(), self.autostart, self.desktop, self.forget);
        thread::spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            let began = Instant::now();
            let result = std::env::current_exe().map_err(|e| e.to_string()).and_then(|me| match &mode {
                Mode::Install => install(&me, autostart, desktop).map(Some),
                Mode::Update(program) => upgrade(&me, program).map(Some),
                Mode::Uninstall(folder) => {
                    let folder = folder.clone().ok_or("nothing to remove")?;
                    uninstall(&folder, forget).map(|()| None)
                }
            });
            // Long enough to be seen, so the window never just flickers.
            thread::sleep(Duration::from_millis(900).saturating_sub(began.elapsed()));
            set(match result {
                Ok(program) => Stage::Done(program),
                Err(e) => Stage::Failed(e),
            });
        });
    }

    fn act(&mut self, what: &str) {
        match what {
            "autostart" => self.autostart = !self.autostart,
            "desktop" => self.desktop = !self.desktop,
            "forget" => self.forget = !self.forget,
            "go" => self.begin(),
            "open" => {
                if let Stage::Done(Some(program)) = self.stage() {
                    match launch(&program) {
                        Ok(()) => self.close = true,
                        Err(e) => *self.stage.lock().unwrap_or_else(|e| e.into_inner()) = Stage::Failed(e),
                    }
                }
            }
            "close" => self.close = true,
            url => open(url),
        }
    }

    fn draw(&mut self, ui: &mut Ui, width: f32, height: f32) {
        let th = ui.theme;
        ui.area = R::new(0.0, 0.0, width, height);
        let stage = self.stage();
        let shown = ui.spring(id("enter"), 1.0, GENTLE).clamp(0.0, 1.0);
        let rise = (1.0 - shown) * 18.0;
        ui.g.alpha = shown;

        let light = match stage {
            Stage::Failed(_) => [220, 40, 40],
            Stage::Done(_) => [40, 200, 90],
            _ => [0, 90, 255],
        };
        pad::draw(ui, R::new(40.0, 22.0 + rise, width - 80.0, 220.0), None, Some(C::rgb(light)), 0b00100);

        let removing = matches!(self.mode, Mode::Uninstall(_));
        let (title, subtitle) = match (&stage, &self.mode) {
            (Stage::Ready, Mode::Uninstall(_)) => ("Remove DualSense Hub?", "Your controller goes back to plain Windows."),
            (Stage::Ready, _) => (NAME, "Every PS5 controller feature on Windows."),
            (Stage::Working, Mode::Install) => ("Installing…", "This takes a few seconds."),
            (Stage::Working, Mode::Update(_)) => ("Updating…", "The app will open again by itself."),
            (Stage::Working, Mode::Uninstall(_)) => ("Removing…", "This takes a few seconds."),
            (Stage::Done(_), Mode::Uninstall(_)) => ("Removed", "Thanks for trying DualSense Hub."),
            (Stage::Done(_), _) => ("All set", "DualSense Hub is installed."),
            (Stage::Failed(_), _) => ("That did not work", "Nothing else was changed after this point."),
        };
        ui.g.label(title, R::new(20.0, 254.0 + rise, width - 40.0, 40.0), Font::Title, th.text, Align::Center);
        ui.g.label(subtitle, R::new(20.0, 296.0 + rise, width - 40.0, 22.0), Font::Body, th.soft, Align::Center);
        let version = format!("Version {}", update::CURRENT);
        ui.g.label(&version, R::new(20.0, 320.0 + rise, width - 40.0, 18.0), Font::Small, th.soft, Align::Center);

        let (x, w) = (28.0, width - 56.0);
        let mut out = Vec::new();
        let switch = |key: &'static str, label: &'static str, on: bool| Item::Switch {
            key,
            label,
            note: "",
            on,
            action: Action::Setup(key),
        };
        let big = R::new(x, height - 108.0, w, 40.0);
        let small = R::new(x, height - 60.0, w, 36.0);
        match &stage {
            Stage::Ready => {
                let items = match self.mode {
                    Mode::Uninstall(_) => vec![switch("forget", "Also delete my settings", self.forget)],
                    _ => vec![
                        switch("autostart", "Start with Windows", self.autostart),
                        switch("desktop", "Add a desktop shortcut", self.desktop),
                        Item::Note("Installs for you only. No administrator password needed.".into()),
                    ],
                };
                card(ui, x, 356.0 + rise, w, "", items, &mut out);
                let word = if removing { "Remove" } else { "Install" };
                if ui.button(id("go"), big, word, true, true) {
                    out.push(Action::Setup("go"));
                }
                if ui.button(id("cancel"), small, "Cancel", false, true) {
                    out.push(Action::Setup("close"));
                }
            }
            Stage::Working => {
                // A short bar that glides from side to side until the work is done.
                let track = R::new(x + 30.0, 388.0, w - 60.0, 6.0);
                let phase = (self.started.elapsed().as_secs_f32() * 2.4).sin() * 0.5 + 0.5;
                ui.g.fill(track, 3.0, th.fill);
                ui.g.fill(R::new(track.x + phase * track.w * 0.7, track.y, track.w * 0.3, 6.0), 3.0, th.accent);
                ui.animating = true;
            }
            Stage::Done(program) => {
                if program.is_some() {
                    if !self.missing.is_empty() {
                        let mut items = vec![Item::Note(
                            "Free drivers add Xbox mode, hiding the controller and a wireless mic. Everything else already works.".into(),
                        )];
                        let buttons = self.missing.iter().map(|&(name, url)| (url, name, true, Action::Setup(url))).collect();
                        items.push(Item::Buttons(buttons));
                        card(ui, x, 356.0, w, "", items, &mut out);
                    }
                    if ui.button(id("open"), big, "Open DualSense Hub", true, true) {
                        out.push(Action::Setup("open"));
                    }
                    if ui.button(id("done"), small, "Close", false, true) {
                        out.push(Action::Setup("close"));
                    }
                } else if ui.button(id("done"), big, "Close", true, true) {
                    out.push(Action::Setup("close"));
                }
            }
            Stage::Failed(why) => {
                card(ui, x, 356.0, w, "", vec![Item::Note(why.clone())], &mut out);
                if ui.button(id("retry"), big, "Try again", true, true) {
                    out.push(Action::Setup("go"));
                }
                if ui.button(id("done"), small, "Close", false, true) {
                    out.push(Action::Setup("close"));
                }
            }
        }
        ui.g.alpha = 1.0;
        for action in out {
            if let Action::Setup(what) = action {
                self.act(what);
            }
        }
        // An update needs no button: it finishes by opening the app again.
        if let (Mode::Update(_), Stage::Done(Some(_))) = (&self.mode, self.stage()) {
            self.act("open");
        }
    }
}

enum Event {
    Move(f32, f32),
    Down(f32, f32),
    Up(f32, f32),
    Theme,
    Redraw,
    Quit,
}

thread_local! {
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

fn note(event: Event) {
    EVENTS.with(|e| e.borrow_mut().push(event));
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let point = || {
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        ((lparam.0 & 0xFFFF) as i16 as f32 / scale, (lparam.0 >> 16 & 0xFFFF) as i16 as f32 / scale)
    };
    match message {
        WM_MOUSEMOVE => {
            let (x, y) = point();
            note(Event::Move(x, y));
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            SetCapture(hwnd);
            let (x, y) = point();
            note(Event::Down(x, y));
        }
        WM_LBUTTONUP => {
            let (x, y) = point();
            note(Event::Up(x, y));
            let _ = ReleaseCapture();
        }
        WM_PAINT => {
            note(Event::Redraw);
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(Some(hwnd), None);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_SETTINGCHANGE => note(Event::Theme),
        WM_CLOSE => {
            note(Event::Quit);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

fn create() -> windows::core::Result<(HWND, Ui, f32)> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: window::make_icon()?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            w!("DualSense Hub Setup"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            100,
            100,
            None,
            None,
            Some(instance),
            None,
        )?;
        let dpi = GetDpiForWindow(hwnd).max(96);
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: (SIZE.0 * dpi as f32 / 96.0) as i32,
            bottom: (SIZE.1 * dpi as f32 / 96.0) as i32,
        };
        AdjustWindowRectExForDpi(&mut frame, style, false, WINDOW_EX_STYLE::default(), dpi)?;
        let mut area = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut area as *mut _ as *mut _), Default::default())?;
        let (w, h) = (frame.right - frame.left, frame.bottom - frame.top);
        let (x, y) = ((area.left + area.right - w) / 2, (area.top + area.bottom - h) / 2);
        SetWindowPos(hwnd, None, x, y.max(area.top), w, h, SWP_NOZORDER | SWP_NOACTIVATE)?;
        let dark = window::system_dark() as u8 as f32;
        window::show_blank(hwnd, Theme::at(dark).bg);

        let art = thread::spawn(|| Art::load().ok().map(Arc::new));
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client)?;
        let gfx = Gfx::new(hwnd, client.right as u32, client.bottom as u32, dpi as f32)?;
        let mut ui = Ui::new(gfx);
        ui.art = art.join().ok().flatten();
        Ok((hwnd, ui, dark))
    }
}

/// Removing the program means it cannot be the one running from that folder.
fn hand_over_removal(folder: &Path) -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let temp = std::env::temp_dir().join("DualSenseHub-Remove");
    std::fs::create_dir_all(&temp).map_err(|e| e.to_string())?;
    let copy = temp.join("DualSenseHub-Remove.exe");
    std::fs::copy(&me, &copy).map_err(|e| e.to_string())?;
    Command::new(&copy).arg("--uninstall").arg("--from").arg(folder).spawn().map(drop).map_err(|e| e.to_string())
}

pub fn run(mode: Mode) -> Result<(), String> {
    if mode == Mode::Uninstall(None) {
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        return hand_over_removal(me.parent().ok_or("no folder to remove")?);
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let (hwnd, mut ui, mut dark) = create().map_err(|e| e.to_string())?;
    let mut setup = Setup {
        // Keep what was chosen before when installing over an old copy.
        autostart: system::autostart_enabled(),
        desktop: true,
        forget: false,
        missing: missing_drivers(),
        stage: Arc::new(Mutex::new(Stage::Ready)),
        started: Instant::now(),
        close: false,
        mode,
    };
    if matches!(setup.mode, Mode::Update(_)) {
        setup.begin();
    }

    let mut queue = std::collections::VecDeque::new();
    let mut last = Instant::now();
    let mut dirty = true;
    let mut seen = 0u8;
    let mut message = MSG::default();
    while !setup.close {
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    setup.close = true;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        queue.extend(EVENTS.with(|e| std::mem::take(&mut *e.borrow_mut())));
        let now = match setup.stage() {
            Stage::Ready => 0,
            Stage::Working => 1,
            Stage::Done(_) => 2,
            Stage::Failed(_) => 3,
        };
        dirty |= now != seen;
        seen = now;
        if !(dirty || ui.animating || !queue.is_empty()) {
            unsafe {
                MsgWaitForMultipleObjectsEx(None, 100, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            continue;
        }
        if unsafe { MsgWaitForMultipleObjectsEx(Some(&[ui.g.ready]), 100, QS_ALLINPUT, MWMO_INPUTAVAILABLE) } != WAIT_OBJECT_0 {
            continue;
        }

        // At most one press or release per frame, so no click is lost.
        (ui.input.pressed, ui.input.released) = (false, false);
        while let Some(event) = queue.pop_front() {
            match event {
                Event::Move(x, y) => ui.input.mouse = (x, y),
                Event::Theme => dark = window::system_dark() as u8 as f32,
                Event::Redraw => {}
                // Closing in the middle of copying would leave half an app.
                Event::Quit => setup.close = !matches!(setup.stage(), Stage::Working),
                Event::Down(x, y) => {
                    (ui.input.mouse, ui.input.down, ui.input.pressed) = ((x, y), true, true);
                    break;
                }
                Event::Up(x, y) => {
                    (ui.input.mouse, ui.input.down, ui.input.released) = ((x, y), false, true);
                    break;
                }
            }
        }
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut client);
        }
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
        let (width, height) = (client.right as u32, client.bottom as u32);
        if width == 0 || height == 0 {
            dirty = false;
            continue;
        }
        ui.frame += 1;
        ui.dt = last.elapsed().as_secs_f32().min(1.0 / 30.0);
        last = Instant::now();
        ui.animating = false;
        dirty = false;
        let released = ui.input.released;
        let theme = ui.spring(id("theme"), dark, GENTLE);
        ui.theme = Theme::at(theme);
        ui.g.resize(width, height, dpi).map_err(|e| e.to_string())?;
        let background = ui.theme.bg;
        window::paint_title(hwnd, background);
        ui.g.begin(background);
        setup.draw(&mut ui, width as f32 * 96.0 / dpi, height as f32 * 96.0 / dpi);
        if released {
            ui.active = None;
            dirty = true;
        }
        ui.g.end().map_err(|e| e.to_string())?;
    }
    drop(ui);
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_when_it_is_the_installer() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let app = Path::new(r"C:\Apps\DualSenseHub.exe");
        assert_eq!(mode(&args(&[]), app), None);
        assert_eq!(mode(&args(&["--hidden"]), app), None);
        assert_eq!(mode(&args(&[]), Path::new(r"C:\Downloads\DualSenseHub-Setup (1).exe")), Some(Mode::Install));
        assert_eq!(
            mode(&args(&["--update", r"C:\Apps\DualSenseHub.exe"]), Path::new(r"C:\t\DualSenseHub-Setup.exe")),
            Some(Mode::Update(app.to_path_buf()))
        );
        assert_eq!(mode(&args(&["--uninstall"]), app), Some(Mode::Uninstall(None)));
    }
}
