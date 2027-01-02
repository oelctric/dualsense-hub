//! Spots a running game that drives the DualSense by itself, so the app can go
//! hands off for as long as it runs. It only lists programs and reads their
//! files on disk; it never touches a game's memory. It also says which program
//! is the game being played, so that only its sound goes to the controller.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use std::time::{Duration, Instant};

use windows::core::{w, BOOL, HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::System::ProcessStatus::EnumProcesses;
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible,
};

/// Text that turns up in programs that set the DualSense's triggers themselves.
/// Plain "DualSense" is no use: Steam's and SDL's own files all say it.
const MARKS: [&[u8]; 4] =
    [b"scePadSetTriggerEffect", b"SetAdaptiveTrigger", b"DualSense Trigger Effects", b"DualSense adaptive"];

/// Folders that games are installed in.
const LIBRARIES: [&str; 6] =
    ["\\steamapps\\common\\", "\\epic games\\", "\\games\\", "\\gog games\\", "\\xboxgames\\", "\\rockstar games\\"];

/// Controller tools say the same things and are not games.
const TOOLS: [&str; 5] = ["dualsense", "dsx", "ds4windows", "hidhide", "rewasd"];

/// Found in game libraries, but not what you are playing.
const NOT_GAMES: [&str; 8] =
    ["launcher", "wallpaper_engine", "steamvr", "soundpad", "social club", "crashpad", "crashreport", "easyanticheat"];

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

/// The program's file name in lower case: how a picked game is remembered,
/// because some launchers keep theirs in a folder with an ever-changing name.
fn file_name(program: &Path) -> String {
    program.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// Could this be a game you play? `known` are the ones Windows noticed by itself,
/// `picked` the ones you pointed out.
fn playable(program: &Path, known: &HashSet<String>, picked: &[String]) -> bool {
    if picked.contains(&file_name(program)) {
        return true;
    }
    let low = program.to_string_lossy().to_lowercase();
    let folder = game_folder(&low);
    // Look only at the game's folder and the program: "launcher" further up means nothing.
    let names = [folder.and_then(|f| f.rsplit('\\').next()), low.rsplit('\\').next()];
    let other = |name: &str| TOOLS.iter().chain(&NOT_GAMES).any(|n| name.contains(n));
    !names.into_iter().flatten().any(other) && (folder.is_some() || known.contains(&low))
}

/// Which of the running games to listen to: the one in front, or else the one
/// that was, so switching to another window doesn't cut the sound.
fn playing(games: &[u32], front: u32, before: Option<u32>) -> Option<u32> {
    let running = |id: &u32| games.contains(id);
    Some(front).filter(running).or(before.filter(running)).or(games.iter().min().copied())
}

/// The games Windows' own Game Bar has recognised on this PC, wherever they are.
fn known_to_windows() -> HashSet<String> {
    let mut found = HashSet::new();
    unsafe {
        let mut list = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!("System\\GameConfigStore\\Children"), None, KEY_READ, &mut list).is_err() {
            return found;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut length = name.len() as u32;
            if RegEnumKeyExW(list, i, Some(PWSTR(name.as_mut_ptr())), &mut length, None, None, None, None).is_err() {
                break;
            }
            let entry = HSTRING::from_wide(&name[..length as usize]);
            let mut path = [0u16; 1024];
            let mut bytes = size_of_val(&path) as u32;
            let to = Some(path.as_mut_ptr().cast());
            if RegGetValueW(list, &entry, w!("MatchedExeFullPath"), RRF_RT_REG_SZ, None, to, Some(&mut bytes)).is_ok() {
                let text = String::from_utf16_lossy(&path[..bytes as usize / 2]);
                found.insert(text.trim_end_matches('\0').to_lowercase());
            }
        }
        let _ = RegCloseKey(list);
    }
    found
}

fn in_front() -> u32 {
    let mut id = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut id)) };
    id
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

/// What is running right now.
#[derive(Clone, Default, PartialEq)]
pub struct Seen {
    /// A game with its own PS5 support.
    pub ps5: Option<String>,
    /// The game being played: its process and its name.
    pub game: Option<(u32, String)>,
    /// With no game found: programs that could be one, as (file name, what to call it).
    pub maybe: Vec<(String, String)>,
}

/// Remembers what it has already looked at, so each look is nearly free.
#[derive(Default)]
pub struct Watcher {
    /// Windows' own list of games, and when it was read.
    known: Option<(Instant, HashSet<String>)>,
    playing: Option<u32>,
    /// Who was playing sound, and when that was looked up.
    sounding: Option<(Instant, HashSet<u32>)>,
    judged: HashMap<PathBuf, bool>,
    /// Every running process and the program it came from.
    running: HashMap<u32, Option<PathBuf>>,
}

impl Watcher {
    /// The running game with its own PS5 support, and the one being played.
    /// A program is read if it sits in a game folder, or once it opens a
    /// window, so games run from anywhere are found too.
    pub fn look(&mut self, picked: &[String], suggest: bool) -> Seen {
        let ids = processes();
        self.running.retain(|id, _| ids.contains(id));
        for id in ids {
            self.running.entry(id).or_insert_with(|| program_of(id));
        }
        let windowed = with_windows();
        if self.known.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(5)) {
            self.known = Some((Instant::now(), known_to_windows()));
        }
        let known = self.known.as_ref().map(|k| &k.1);
        let (mut games, mut played, mut ps5_ids) = (Vec::new(), Vec::new(), Vec::new());
        for (id, program) in &self.running {
            let Some(program) = program else { continue };
            if windowed.contains(id) && known.is_some_and(|known| playable(program, known, picked)) {
                played.push(*id);
            }
            let judged = self.judged.get(program).copied();
            let ps5 = judged.or_else(|| {
                let look = windowed.contains(id) || game_folder(&program.to_string_lossy()).is_some();
                look.then(|| *self.judged.entry(program.clone()).or_insert_with(|| drives_dualsense(program)))
            });
            if ps5 == Some(true) {
                games.push(name_of(program));
                if windowed.contains(id) {
                    ps5_ids.push(*id);
                }
            }
        }
        if played.is_empty() {
            played = ps5_ids; // in no game folder and new to Windows, but surely a game
        }
        self.playing = playing(&played, in_front(), self.playing);
        let game = self.playing.and_then(|id| Some((id, name_of(self.running.get(&id)?.as_ref()?))));
        let maybe = if suggest && game.is_none() { self.suggestions(&windowed) } else { Vec::new() };
        Seen { ps5: games.into_iter().min(), game, maybe }
    }

    /// Programs with a window that also play sound. Browsers and chat apps play
    /// theirs from a helper without a window, so they stay out of the list.
    fn suggestions(&mut self, windowed: &HashSet<u32>) -> Vec<(String, String)> {
        if self.sounding.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(2)) {
            self.sounding = Some((Instant::now(), crate::audio::programs_with_sound().unwrap_or_default()));
        }
        let sounding = self.sounding.as_ref().map(|s| &s.1);
        let mut found: Vec<(String, String)> = windowed
            .iter()
            .filter(|&&id| id != std::process::id() && sounding.is_some_and(|s| s.contains(&id)))
            .filter_map(|id| self.running.get(id)?.as_ref())
            .map(|program| (file_name(program), program.file_stem().unwrap_or_default().to_string_lossy().into_owned()))
            .collect();
        found.sort();
        found.dedup();
        found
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

    #[test]
    fn tells_games_from_other_programs() {
        let known = HashSet::from([r"c:\emulators\rpcs3.exe".to_string()]);
        let is = |path: &str| playable(Path::new(path), &known, &["mygame.exe".to_string()]);
        assert!(is(r"F:\SteamLibrary\steamapps\common\Some Game\bin\game.exe"));
        assert!(is(r"C:\Emulators\RPCS3.exe"), "Windows knows it, whatever the letter case");
        assert!(is(r"C:\Users\me\AppData\Roaming\cache\000018f6\MyGame.exe"), "picked by hand");
        assert!(!is(r"C:\Users\me\AppData\Local\Discord\app-1.0\Discord.exe"));
        assert!(!is(r"C:\Program Files\Epic Games\Launcher\Portal\EpicGamesLauncher.exe"));
        assert!(!is(r"C:\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe"));
    }

    #[test]
    fn keeps_listening_to_the_game_behind_another_window() {
        assert_eq!(playing(&[10, 20], 20, None), Some(20));
        assert_eq!(playing(&[10, 20], 99, Some(20)), Some(20));
        assert_eq!(playing(&[10], 99, Some(20)), Some(10), "the other one closed");
        assert_eq!(playing(&[], 99, Some(20)), None);
    }

    /// Prints what is running on this PC.
    #[test]
    #[ignore]
    fn looks_around() {
        let mut watcher = Watcher::default();
        let started = Instant::now();
        crate::audio::init_thread(false);
        let picked: Vec<String> = std::env::var("DS5_PICKED").into_iter().collect();
        let seen = watcher.look(&picked, true);
        println!("ps5: {:?}, game: {:?}, maybe: {:?}, in {:?}", seen.ps5, seen.game, seen.maybe, started.elapsed());
        let started = Instant::now();
        watcher.look(&picked, true);
        println!("again in {:?}; Windows knows {}", started.elapsed(), watcher.known.unwrap().1.len());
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
