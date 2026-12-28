//! DualSense Hub: every DualSense feature on Windows, in a small native app.
//!
//!   DualSenseHub.exe               open the window
//!   DualSenseHub.exe --hidden      start quietly, by the clock
//!   DualSenseHub.exe --bench       flip through the pages and report drawing speed
//!   DualSenseHub-Setup.exe         the same program, installing itself
//!   DualSenseHub.exe selftest      check the controller with its own sensors
//!   DualSenseHub.exe audio-info    print the smallest audio delay each device allows

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod bridge;
mod bt_audio;
mod config;
mod device;
mod dsx;
mod engine;
mod games;
mod icon;
mod gfx;
mod pad;
mod pages;
mod protocol;
mod selftest;
mod setup;
mod system;
mod update;
mod usb;
mod widgets;
mod window;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, BOOL};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, LPARAM, WPARAM};
use windows::Win32::System::Console::{AttachConsole, SetConsoleCtrlHandler, ATTACH_PARENT_PROCESS};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, FindWindowW, PostMessageW, ASFW_ANY};

static SHARED: OnceLock<std::sync::Arc<engine::Shared>> = OnceLock::new();

/// Ctrl+C or closing a console must still unhide the pad and relax the triggers.
unsafe extern "system" fn on_console_close(_event: u32) -> BOOL {
    if let Some(shared) = SHARED.get() {
        shared.running.store(false, Ordering::Relaxed);
        for _ in 0..100 {
            if shared.stopped.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }
    true.into()
}

/// Settings live next to the program.
fn folder() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_else(|| ".".into())
}

fn main() {
    let started = Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS); // so messages show in a terminal
    }
    if has("audio-info") {
        if let Err(e) = audio::describe() {
            println!("{e}");
        }
        return;
    }

    // Under a "Setup" name, or told to update or uninstall, we are the installer.
    let me = std::env::current_exe().unwrap_or_default();
    if let Some(mode) = setup::mode(&args, &me) {
        if let Err(e) = setup::run(mode) {
            println!("{e}");
        }
        return;
    }

    // Only one copy may drive the controller.
    let only = unsafe { CreateMutexW(None, false, w!("Local\\DualSenseHub")) };
    let taken = only.is_err() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

    if has("selftest") {
        // Two programs driving one controller would spoil the measurements.
        if taken {
            println!("Quit DualSense Hub first, then run the self-test.");
            std::process::exit(2);
        }
        std::process::exit(match selftest::run() {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(e) => {
                println!("{e}");
                1
            }
        });
    }

    if taken {
        // Already running: just bring its window up.
        unsafe {
            if let Ok(other) = FindWindowW(window::CLASS, None) {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = PostMessageW(Some(other), window::SHOW, WPARAM(0), LPARAM(0));
            }
        }
        return;
    }
    let shared = SHARED.get_or_init(|| engine::Shared::new(folder())).clone();
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(on_console_close), true);
    }
    let engine = engine::start(shared.clone());
    // "--no-browser" is what the old version's Start with Windows entry used.
    let hidden = has("--hidden") || has("--no-browser");
    if let Err(e) = window::run(shared.clone(), &engine, hidden, has("--bench"), started) {
        println!("could not open the window: {e}");
    }
    shared.running.store(false, Ordering::Relaxed);
    let _ = engine.join();
}
