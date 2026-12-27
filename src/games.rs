//! Spots a running game that drives the DualSense by itself, so the app can go
//! hands off for as long as it runs. It only lists programs and reads their
//! files on disk; it never touches a game's memory.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::System::ProcessStatus::EnumProcesses;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible};

/// Text that turns up in programs that set the DualSense's triggers themselves.
/// Plain "DualSense" is no use: Steam's and SDL's own files all say it.
const MARKS: [&[u8]; 4] =
    [b"scePadSetTriggerEffect", b"SetAdaptiveTrigger", b"DualSense Trigger Effects", b"DualSense adaptive"];

/// Folders that games are installed in.
const LIBRARIES: [&str; 6] =
    ["\\steamapps\\common\\", "\\epic games\\", "\\games\\", "\\gog games\\", "\\xboxgames\\", "\\rockstar games\\"];

/// Controller tools say the same things and are not games.
const TOOLS: [&str; 5] = ["dualsense", "dsx", "ds4windows", "hidhide", "rewasd"];

/// The game's own folder, if the program sits in a game library.
fn game_folder(program: &str) -> Option<&str> {
    let low = program.to_ascii_lowercase();
    let (at, mark) = LIBRARIES.iter().filter_map(|m| Some((low.find(m)?, m))).min_by_key(|found| found.0)?;
    let start = at + mark.len();
    Some(&program[..start + low[start..].find('\\')?])
}

/// Is Sony's controller library (libScePad) among the files here?
fn ships_sony_library(folder: &Path, depth: u32, left: &mut u32) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else { return false };
    for entry in entries.flatten() {
        if *left == 0 {
            return false;
        }
        *left -= 1;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("libscepad") && name.ends_with(".dll") {
            return true;
        }
        if depth > 0 && entry.file_type().is_ok_and(|t| t.is_dir()) && ships_sony_library(&entry.path(), depth - 1, left) {
            return true;
        }
    }
    false
}

fn contains(text: &[u8], mark: &[u8]) -> bool {
    let mut at = 0;
    while let Some(i) = text[at..].iter().position(|&b| b == mark[0]) {
        if text[at + i..].starts_with(mark) {
            return true;
        }
        at += i + 1;
    }
    false
}

/// Read in pieces, keeping the end of each one so a mark split in two still counts.
fn mentions(mut from: impl Read, piece: usize) -> bool {
    let overlap = MARKS.iter().map(|m| m.len()).max().unwrap_or(1) - 1;
    let mut buffer = vec![0; piece + overlap];
    let mut kept = 0;
    loop {
        let Ok(read) = from.read(&mut buffer[kept..]) else { return false };
        if read == 0 {
            return false;
        }
        let have = kept + read;
        if MARKS.iter().any(|mark| contains(&buffer[..have], mark)) {
            return true;
        }
        kept = have.min(overlap);
        buffer.copy_within(have - kept..have, 0);
    }
}

/// Does this program talk to the DualSense itself?
pub fn drives_dualsense(program: &Path) -> bool {
    let text = program.to_string_lossy();
    let low = text.to_ascii_lowercase();
    if TOOLS.iter().any(|tool| low.contains(tool)) {
        return false;
    }
    if program.parent().is_some_and(|own| ships_sony_library(own, 0, &mut 5_000)) {
        return true;
    }
    game_folder(&text).is_some_and(|game| ships_sony_library(Path::new(game), 6, &mut 30_000))
        || File::open(program).is_ok_and(|f| mentions(f, 1 << 20))
}

/// What to call the game on screen.
fn name_of(program: &Path) -> String {
    let text = program.to_string_lossy();
    let folder = game_folder(&text).and_then(|g| g.rsplit('\\').next());
    folder.map_or_else(|| program.file_stem().unwrap_or_default().to_string_lossy().into_owned(), str::to_string)
}

fn processes() -> Vec<u32> {
    let mut ids = vec![0u32; 4096];
    let mut bytes = 0;
    let listed = unsafe { EnumProcesses(ids.as_mut_ptr(), (ids.len() * 4) as u32, &mut bytes) };
    ids.truncate(if listed.is_ok() { bytes as usize / 4 } else { 0 });
    ids
}

pub(crate) fn program_of(id: u32) -> Option<PathBuf> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        let asked = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length);
        let _ = CloseHandle(process);
        asked.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(&path[..length as usize])))
    }
}

/// The processes that have a window on screen.
fn with_windows() -> HashSet<u32> {
    unsafe extern "system" fn note(window: HWND, found: LPARAM) -> BOOL {
        unsafe {
            if IsWindowVisible(window).as_bool() {
                let mut id = 0;
                GetWindowThreadProcessId(window, Some(&mut id));
                (*(found.0 as *mut HashSet<u32>)).insert(id);
            }
        }
        true.into()
    }
    let mut found = HashSet::new();
    unsafe {
        let _ = EnumWindows(Some(note), LPARAM(&mut found as *mut HashSet<u32> as isize));
    }
    found
}

/// Remembers what it has already looked at, so each look is nearly free.
#[derive(Default)]
pub struct Watcher {
    judged: HashMap<PathBuf, bool>,
    /// Every running process and the program it came from.
    running: HashMap<u32, Option<PathBuf>>,
}

impl Watcher {
    /// The name of a running game with its own PS5 support, if there is one.
    /// A program is read if it sits in a game folder, or once it opens a
    /// window, so games run from anywhere are found too.
    pub fn look(&mut self) -> Option<String> {
        let ids = processes();
        self.running.retain(|id, _| ids.contains(id));
        for id in ids {
            self.running.entry(id).or_insert_with(|| program_of(id));
        }
        let windowed = with_windows();
        let mut games = Vec::new();
        for (id, program) in &self.running {
            let Some(program) = program else { continue };
            let known = self.judged.get(program).copied();
            let ps5 = known.or_else(|| {
                let look = windowed.contains(id) || game_folder(&program.to_string_lossy()).is_some();
                look.then(|| *self.judged.entry(program.clone()).or_insert_with(|| drives_dualsense(program)))
            });
            if ps5 == Some(true) {
                games.push(name_of(program));
            }
        }
        games.into_iter().min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_marks_even_when_split_between_pieces() {
        let text = [&[0u8; 40][..], b"SetAdaptiveTriggerOff", &[0; 40]].concat();
        for piece in 1..80 {
            assert!(mentions(&text[..], piece), "piece {piece}");
        }
        assert!(!mentions(&b"SteamAPI SetDualSenseTriggerEffect, DualSense"[..], 8));
    }

    #[test]
    fn knows_a_games_folder() {
        let exe = r"F:\SteamLibrary\steamapps\common\Some Game\bin\x64\game.exe";
        assert_eq!(game_folder(exe), Some(r"F:\SteamLibrary\steamapps\common\Some Game"));
        assert_eq!(name_of(Path::new(exe)), "Some Game");
        assert_eq!(game_folder(r"C:\Windows\System32\notepad.exe"), None);
        assert!(!drives_dualsense(Path::new(r"F:\SteamLibrary\steamapps\common\DSX\DSX.exe")));
    }

    /// Judges the games named in DS5_GAMES ("yes|path;no|path"), for checking real installs.
    #[test]
    #[ignore]
    fn judges_installed_games() {
        for entry in std::env::var("DS5_GAMES").unwrap_or_default().split(';').filter(|e| !e.is_empty()) {
            let (wanted, path) = entry.split_once('|').unwrap();
            let started = std::time::Instant::now();
            let found = drives_dualsense(Path::new(path));
            println!("{found} in {:?}: {path}", started.elapsed());
            assert_eq!(found, wanted == "yes", "{path}");
        }
    }
}
